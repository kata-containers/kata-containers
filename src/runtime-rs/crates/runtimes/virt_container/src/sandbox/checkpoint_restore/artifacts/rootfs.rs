// Copyright (c) 2026 Ant Group
//
// SPDX-License-Identifier: Apache-2.0

use super::super::ensure_artifact_deadline;
use super::super::{
    manifest::{
        CheckpointRootfs, CheckpointTask, ImmutableRootfs, ImmutableRootfsSource,
        WORKLOAD_CHECKPOINT_STORAGE,
    },
    sparse::{decode_sparse_artifact, encode_sparse_artifact, SparseMeta, SPARSE_FORMAT},
};
use super::{publish_noreplace, remove_owned_file, run_artifact_worker};
use crate::sandbox::VirtSandbox;
use anyhow::{Context, Result};
use common::{error::Error as CommonError, types::SandboxCheckpointTask};
use hypervisor::{BlockConfigModern, BlockDeviceAio, BlockDeviceModern, BlockSourceFormat};
use kata_types::config::CheckpointImmutableRootfsMode;
use resource::rootfs::writable_snapshot::{VerifiedArtifact, VerifiedArtifactIdentity};
use std::{
    collections::HashMap,
    fs::{self, File, OpenOptions},
    io::{Read, Seek, SeekFrom, Write},
    os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::Arc,
    time::Instant,
};

pub(in crate::sandbox::checkpoint_restore) struct ImmutableRootfsResolution {
    path: String,
}

impl ImmutableRootfsResolution {
    pub(in crate::sandbox::checkpoint_restore) fn new(path: String) -> Self {
        Self { path }
    }
}

fn rootfs_artifact_name(task_count: usize, position: usize) -> String {
    if task_count == 1 {
        "rootfs-base.sparse".to_string()
    } else {
        format!("rootfs-{position}-base.sparse")
    }
}

fn immutable_rootfs_artifact_name(task_count: usize, position: usize) -> String {
    if task_count == 1 {
        "rootfs-lower.raw".to_string()
    } else {
        format!("rootfs-{position}-lower.raw")
    }
}

#[derive(Clone, Copy, Eq, PartialEq)]
struct FileIdentity {
    device: u64,
    inode: u64,
    size: u64,
    ctime: i64,
    ctime_nsec: i64,
}

impl FileIdentity {
    fn from_file(file: &File) -> Result<Self> {
        let metadata = file.metadata()?;
        Ok(Self {
            device: metadata.dev(),
            inode: metadata.ino(),
            size: metadata.len(),
            ctime: metadata.ctime(),
            ctime_nsec: metadata.ctime_nsec(),
        })
    }
}

struct PinnedImmutableRootfs {
    file: File,
    identity: FileIdentity,
}

struct PendingImmutableRootfs {
    pinned: PinnedImmutableRootfs,
    destination: PathBuf,
}

/// Rootfs artifacts captured while the VM was paused. Large immutable lowers
/// are published only after the VM has resumed.
pub(in crate::sandbox::checkpoint_restore) struct SavedRootfs {
    artifacts: Vec<CheckpointRootfs>,
    pending_lowers: Vec<PendingImmutableRootfs>,
}

impl SavedRootfs {
    pub(in crate::sandbox::checkpoint_restore) fn finalize(self) -> Result<Vec<CheckpointRootfs>> {
        for pending in self.pending_lowers {
            copy_pinned_immutable_rootfs(pending.pinned, &pending.destination)?;
        }
        Ok(self.artifacts)
    }
}

fn copy_file(input: &mut File, output: &mut File) -> Result<u64> {
    let mut buffer = vec![0_u8; 1024 * 1024];
    let mut size = 0_u64;
    loop {
        let count = input.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        output.write_all(&buffer[..count])?;
        size = size
            .checked_add(count as u64)
            .ok_or_else(|| anyhow::anyhow!("immutable rootfs size overflow"))?;
    }
    Ok(size)
}

fn flush_managed_rootfs(source: &Path) -> Result<()> {
    OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(source)
        .context(format!(
            "open managed rootfs block file {} for flush",
            source.display()
        ))?
        .sync_all()
        .with_context(|| format!("flush managed rootfs block file {}", source.display()))?;

    Ok(())
}

fn copy_pinned_immutable_rootfs(
    mut pinned: PinnedImmutableRootfs,
    destination: &Path,
) -> Result<u64> {
    let partial = destination.with_extension("raw.partial");
    let mut partial_identity = None;
    let result = (|| -> Result<u64> {
        let mut output = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&partial)?;
        let metadata = output.metadata()?;
        partial_identity = Some((metadata.dev(), metadata.ino()));
        pinned.file.seek(SeekFrom::Start(0))?;
        let size = copy_file(&mut pinned.file, &mut output)?;

        if size != pinned.identity.size || FileIdentity::from_file(&pinned.file)? != pinned.identity
        {
            return Err(CommonError::SandboxOperationPrecondition(
                "immutable rootfs changed while saving the checkpoint".to_string(),
            )
            .into());
        }

        output.sync_all()?;
        fs::set_permissions(&partial, fs::Permissions::from_mode(0o400))?;
        output.sync_all()?;
        // Close the partial before unlinking its name during publication.
        // Otherwise NFS may retain the open dentry as a temporary .nfs file.
        drop(output);
        publish_noreplace(&partial, destination)?;
        Ok(size)
    })();

    if result.is_err() {
        if let Some(identity) = partial_identity {
            remove_owned_file(&partial, identity);
        }
    }
    result
}

impl VirtSandbox {
    pub(in crate::sandbox::checkpoint_restore) async fn verify_cold_restore_artifact(
        path: PathBuf,
        expected_size: u64,
        deadline: Option<Instant>,
    ) -> Result<VerifiedArtifact> {
        tokio::task::spawn_blocking(move || {
            ensure_artifact_deadline(deadline, "cold restore artifact verification")?;
            let file = OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NOFOLLOW)
                .open(&path)
                .with_context(|| format!("open cold restore artifact {}", path.display()))?;
            let before = file.metadata()?;
            if !before.is_file()
                || before.len() != expected_size
                || before.permissions().mode() & 0o222 != 0
            {
                return Err(CommonError::InvalidSandboxOperation(format!(
                    "cold restore artifact {} is invalid",
                    path.display()
                ))
                .into());
            }

            let after = file.metadata()?;
            if after.len() != expected_size
                || before.dev() != after.dev()
                || before.ino() != after.ino()
                || before.ctime() != after.ctime()
                || before.ctime_nsec() != after.ctime_nsec()
            {
                return Err(CommonError::InvalidSandboxOperation(format!(
                    "cold restore artifact {} changed during metadata validation",
                    path.display()
                ))
                .into());
            }
            Ok(VerifiedArtifact {
                path,
                file: Arc::new(file),
                size: after.len(),
                identity: VerifiedArtifactIdentity {
                    device: after.dev(),
                    inode: after.ino(),
                    ctime_seconds: after.ctime(),
                    ctime_nanoseconds: after.ctime_nsec(),
                },
                deadline,
            })
        })
        .await
        .context("cold restore artifact worker failed")?
    }
}

/// Prepared inputs for saving managed task rootfs devices into a checkpoint.
pub(in crate::sandbox::checkpoint_restore) struct RootfsCheckpoint {
    checkpoint_root: PathBuf,
    tasks: Vec<SandboxCheckpointTask>,
    blocks: Vec<BlockDeviceModern>,
    mode: CheckpointImmutableRootfsMode,
    pinned_lowers: HashMap<String, PinnedImmutableRootfs>,
}

impl RootfsCheckpoint {
    pub(in crate::sandbox::checkpoint_restore) fn prepare(
        checkpoint_root: PathBuf,
        tasks: Vec<SandboxCheckpointTask>,
        blocks: Vec<BlockDeviceModern>,
        mode: CheckpointImmutableRootfsMode,
    ) -> Result<Self> {
        let mut pinned_lowers = HashMap::new();
        if mode == CheckpointImmutableRootfsMode::Bundled {
            let blocks_by_id = blocks
                .iter()
                .map(|block| (block.device_id.as_str(), block))
                .collect::<HashMap<_, _>>();
            for task in &tasks {
                for device_id in &task.rootfs_device_ids {
                    let Some(block) = blocks_by_id.get(device_id.as_str()) else {
                        continue;
                    };
                    if !block.config.is_readonly {
                        continue;
                    }
                    let source = Path::new(&block.config.path_on_host);
                    if !source.is_absolute()
                        || !matches!(block.config.source, BlockSourceFormat::Raw)
                    {
                        return Err(CommonError::SandboxOperationPrecondition(format!(
                            "immutable rootfs {} is not an absolute raw file",
                            source.display()
                        ))
                        .into());
                    }
                    let file = OpenOptions::new()
                        .read(true)
                        .custom_flags(libc::O_NOFOLLOW)
                        .open(source)
                        .with_context(|| format!("open immutable rootfs {}", source.display()))?;
                    if !file.metadata()?.is_file() {
                        return Err(CommonError::SandboxOperationPrecondition(format!(
                            "immutable rootfs {} is not a regular file",
                            source.display()
                        ))
                        .into());
                    }
                    let identity = FileIdentity::from_file(&file)?;
                    pinned_lowers
                        .insert(device_id.clone(), PinnedImmutableRootfs { file, identity });
                }
            }
        }

        Ok(Self {
            checkpoint_root,
            tasks,
            blocks,
            mode,
            pinned_lowers,
        })
    }

    pub(in crate::sandbox::checkpoint_restore) fn write(mut self) -> Result<SavedRootfs> {
        let blocks = std::mem::take(&mut self.blocks);
        let mut blocks_by_id = blocks
            .into_iter()
            .map(|block| (block.device_id.clone(), block))
            .collect::<HashMap<_, _>>();

        let storage_dir = self.checkpoint_root.join(WORKLOAD_CHECKPOINT_STORAGE);
        fs::create_dir(&storage_dir).context("create checkpoint rootfs storage directory")?;

        let task_count = self.tasks.len();
        let mut artifacts = Vec::with_capacity(task_count);
        let mut pending_lowers = Vec::new();

        for position in 0..task_count {
            let task = self.tasks[position].clone();
            artifacts.push(self.write_task(
                &task,
                position,
                &mut blocks_by_id,
                &mut pending_lowers,
            )?);
        }

        fs::File::open(&storage_dir)?.sync_all()?;

        Ok(SavedRootfs {
            artifacts,
            pending_lowers,
        })
    }

    fn write_task(
        &mut self,
        task: &SandboxCheckpointTask,
        position: usize,
        blocks_by_id: &mut HashMap<String, BlockDeviceModern>,
        pending_lowers: &mut Vec<PendingImmutableRootfs>,
    ) -> Result<CheckpointRootfs> {
        let checkpoint_root = &self.checkpoint_root;
        let task_count = self.tasks.len();
        if task.rootfs_device_ids.is_empty() || task.rootfs_device_ids.len() > 2 {
            return Err(CommonError::SandboxOperationUnsupported(format!(
                "checkpoint task {} requires one writable rootfs and at most one immutable lower",
                task.task_id
            ))
            .into());
        }

        let mut task_blocks = Vec::with_capacity(task.rootfs_device_ids.len());
        for device_id in &task.rootfs_device_ids {
            let Some(block) = blocks_by_id.remove(device_id) else {
                return Err(CommonError::SandboxOperationPrecondition(format!(
                    "checkpoint task {} rootfs device {} is absent",
                    task.task_id, device_id
                ))
                .into());
            };
            task_blocks.push(block);
        }

        let writable_position = task_blocks
            .iter()
            .position(|block| !block.config.is_readonly)
            .ok_or_else(|| {
                CommonError::SandboxOperationPrecondition(format!(
                    "checkpoint task {} has no writable rootfs device",
                    task.task_id
                ))
            })?;

        if task_blocks
            .iter()
            .filter(|block| !block.config.is_readonly)
            .count()
            != 1
        {
            return Err(CommonError::SandboxOperationUnsupported(format!(
                "checkpoint task {} has multiple writable rootfs devices",
                task.task_id
            ))
            .into());
        }

        let block = task_blocks.remove(writable_position);
        let immutable_lower = match task_blocks.pop() {
            None => None,
            Some(lower) if lower.config.is_readonly => {
                let source = match self.mode {
                    CheckpointImmutableRootfsMode::Reference => {
                        let source = Path::new(&lower.config.path_on_host);
                        let metadata = fs::symlink_metadata(source)
                            .context(format!("inspect immutable rootfs {}", source.display()))?;
                        if !source.is_absolute()
                            || metadata.file_type().is_symlink()
                            || !metadata.is_file()
                            || !matches!(lower.config.source, BlockSourceFormat::Raw)
                        {
                            return Err(CommonError::SandboxOperationPrecondition(format!(
                                "task {} immutable rootfs is not an absolute raw file",
                                task.task_id
                            ))
                            .into());
                        }

                        ImmutableRootfsSource::Reference {
                            size: metadata.len(),
                        }
                    }
                    CheckpointImmutableRootfsMode::Bundled => {
                        let pinned =
                            self.pinned_lowers.remove(&lower.device_id).ok_or_else(|| {
                                CommonError::SandboxOperationPrecondition(format!(
                                    "task {} immutable rootfs was not pinned before VM save",
                                    task.task_id
                                ))
                            })?;
                        let relative = format!(
                            "{WORKLOAD_CHECKPOINT_STORAGE}/{}",
                            immutable_rootfs_artifact_name(task_count, position)
                        );
                        let size = pinned.identity.size;
                        pending_lowers.push(PendingImmutableRootfs {
                            pinned,
                            destination: checkpoint_root.join(&relative),
                        });
                        ImmutableRootfsSource::Bundled {
                            file: relative,
                            format: "raw".to_string(),
                            size,
                        }
                    }
                };

                Some(ImmutableRootfs {
                    device_id: lower.device_id,
                    index: lower.config.index,
                    driver_option: lower.config.driver_option,
                    virt_path: lower.config.virt_path,
                    is_direct: lower.config.is_direct,
                    discard_unmap: lower.config.discard_unmap,
                    aio: lower.config.blkdev_aio.to_string(),
                    queue_size: lower.config.queue_size,
                    num_queues: lower.config.num_queues,
                    logical_sector_size: lower.config.logical_sector_size,
                    physical_sector_size: lower.config.physical_sector_size,
                    serial_override: lower.config.serial_override,
                    source,
                })
            }
            Some(_) => {
                return Err(CommonError::SandboxOperationUnsupported(format!(
                    "checkpoint task {} has multiple writable rootfs devices",
                    task.task_id
                ))
                .into())
            }
        };

        let source = Path::new(&block.config.path_on_host);
        let metadata = fs::symlink_metadata(source)?;

        if !source.is_absolute()
            || metadata.file_type().is_symlink()
            || !metadata.is_file()
            || !matches!(block.config.source, BlockSourceFormat::Raw)
        {
            return Err(CommonError::SandboxOperationPrecondition(format!(
                "managed rootfs block file {} is not a regular raw file",
                source.display()
            ))
            .into());
        }

        flush_managed_rootfs(source)?;

        let relative = format!(
            "{WORKLOAD_CHECKPOINT_STORAGE}/{}",
            rootfs_artifact_name(task_count, position)
        );
        let destination = checkpoint_root.join(&relative);
        let partial = destination.with_extension("sparse.partial");

        let encode_started = Instant::now();
        let encoded = match encode_sparse_artifact(source, &partial) {
            Ok(encoded) => encoded,
            Err(err) => {
                let _ = fs::remove_file(&partial);
                return Err(err);
            }
        };

        publish_noreplace(&partial, &destination)?;
        debug!(
            sl!(),
            "encoded canonical sparse rootfs artifact";
            "logical_bytes" => encoded.logical_size,
            "encoded_bytes" => encoded.encoded_size,
            "non_zero_chunks" => encoded.non_zero_chunks,
            "candidate_chunks" => encoded.stats.candidate_chunks,
            "candidate_bytes" => encoded.stats.candidate_bytes,
            "written_bytes" => encoded.stats.written_bytes,
            "elapsed_us" => encode_started.elapsed().as_micros(),
        );

        Ok(CheckpointRootfs {
            checkpoint_key: task.checkpoint_key.clone(),
            file: relative,
            format: SPARSE_FORMAT.to_string(),
            device_id: block.device_id.clone(),
            index: block.config.index,
            driver_option: block.config.driver_option.clone(),
            virt_path: block.config.virt_path.clone(),
            is_direct: block.config.is_direct,
            discard_unmap: block.config.discard_unmap,
            aio: block.config.blkdev_aio.to_string(),
            queue_size: block.config.queue_size,
            num_queues: block.config.num_queues,
            logical_sector_size: block.config.logical_sector_size,
            physical_sector_size: block.config.physical_sector_size,
            serial_override: block.config.serial_override.clone(),
            logical_size: encoded.logical_size,
            encoded_size: encoded.encoded_size,
            immutable_lower,
        })
    }
}

fn restore_bundled_rootfs(source: &Path, destination: &Path, expected_size: u64) -> Result<()> {
    let mut input = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(source)?;
    let metadata = input.metadata()?;
    if !metadata.is_file() || metadata.len() != expected_size {
        return Err(CommonError::InvalidSandboxOperation(format!(
            "bundled immutable rootfs {} is invalid",
            source.display()
        ))
        .into());
    }
    let source_identity = FileIdentity::from_file(&input)?;
    let partial = destination.with_extension("raw.partial");
    let mut partial_identity = None;
    let result = (|| -> Result<()> {
        let mut output = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&partial)?;
        let metadata = output.metadata()?;
        partial_identity = Some((metadata.dev(), metadata.ino()));
        let size = copy_file(&mut input, &mut output)?;
        if size != expected_size || FileIdentity::from_file(&input)? != source_identity {
            return Err(CommonError::InvalidSandboxOperation(
                "bundled immutable rootfs changed while restoring the checkpoint".to_string(),
            )
            .into());
        }

        output.sync_all()?;
        fs::set_permissions(&partial, fs::Permissions::from_mode(0o400))?;
        output.sync_all()?;
        // Close the partial before unlinking its name during publication.
        // Otherwise NFS may retain the open dentry as a temporary .nfs file.
        drop(output);
        publish_noreplace(&partial, destination)?;
        Ok(())
    })();
    if result.is_err() {
        if let Some(identity) = partial_identity {
            remove_owned_file(&partial, identity);
        }
    }
    result
}

fn resolve_reference_rootfs(
    resolution: ImmutableRootfsResolution,
    expected_size: u64,
) -> Result<String> {
    let source = Path::new(&resolution.path);
    let metadata = fs::symlink_metadata(source)?;
    if !source.is_absolute()
        || metadata.file_type().is_symlink()
        || !metadata.is_file()
        || metadata.len() != expected_size
    {
        return Err(CommonError::InvalidSandboxOperation(
            "immutable lower does not match checkpoint".to_string(),
        )
        .into());
    }
    Ok(resolution.path)
}

/// Inputs for decoding rootfs artifacts and rebuilding their device configurations.
pub(in crate::sandbox::checkpoint_restore) struct RootfsRestore<'a> {
    pub(in crate::sandbox::checkpoint_restore) checkpoint_root: &'a Path,
    pub(in crate::sandbox::checkpoint_restore) tasks: &'a [CheckpointTask],
    pub(in crate::sandbox::checkpoint_restore) immutable_resolutions:
        Option<HashMap<String, ImmutableRootfsResolution>>,
    pub(in crate::sandbox::checkpoint_restore) rootfs: &'a [CheckpointRootfs],
    pub(in crate::sandbox::checkpoint_restore) restore_dir: &'a Path,
    pub(in crate::sandbox::checkpoint_restore) sync_private_copy: bool,
}

impl RootfsRestore<'_> {
    pub(in crate::sandbox::checkpoint_restore) async fn restore(
        mut self,
    ) -> Result<Vec<BlockDeviceModern>> {
        let tasks = self.tasks;
        let rootfs = self.rootfs;
        let restore_dir = self.restore_dir;
        if rootfs.len() != tasks.len() {
            return Err(CommonError::InvalidSandboxOperation(
                "restore rootfs inventory does not match tasks".to_string(),
            )
            .into());
        }

        let tasks = tasks
            .iter()
            .map(|task| (task.checkpoint_key.as_str(), task))
            .collect::<HashMap<_, _>>();

        let has_bundled_lower = rootfs.iter().any(|artifact| {
            artifact
                .immutable_lower
                .as_ref()
                .is_some_and(|lower| matches!(&lower.source, ImmutableRootfsSource::Bundled { .. }))
        });
        if has_bundled_lower && self.immutable_resolutions.is_some() {
            return Err(CommonError::InvalidSandboxOperation(
                "bundled immutable rootfs mode conflicts with caller resolution".to_string(),
            )
            .into());
        }
        let mut immutable_resolutions = self.immutable_resolutions.take().unwrap_or_default();
        let mut blocks = Vec::with_capacity(rootfs.len() * 2);

        for (position, artifact) in rootfs.iter().enumerate() {
            let task = tasks.get(artifact.checkpoint_key.as_str()).ok_or_else(|| {
                CommonError::InvalidSandboxOperation(format!(
                    "rootfs checkpoint key {} has no restored task",
                    artifact.checkpoint_key
                ))
            })?;
            self.restore_one(
                artifact,
                position,
                task,
                &mut immutable_resolutions,
                &mut blocks,
            )
            .await?;
        }

        if !immutable_resolutions.is_empty() {
            return Err(CommonError::InvalidSandboxOperation(
                "immutable rootfs resolution contains unknown tasks".to_string(),
            )
            .into());
        }

        fs::File::open(restore_dir)?.sync_all()?;

        Ok(blocks)
    }

    async fn restore_one(
        &self,
        artifact: &CheckpointRootfs,
        position: usize,
        task: &CheckpointTask,
        immutable_resolutions: &mut HashMap<String, ImmutableRootfsResolution>,
        blocks: &mut Vec<BlockDeviceModern>,
    ) -> Result<()> {
        let checkpoint_root = self.checkpoint_root;
        let restore_dir = self.restore_dir;
        let sync_private_copy = self.sync_private_copy;
        let task_count = self.rootfs.len();
        let expected = format!(
            "{WORKLOAD_CHECKPOINT_STORAGE}/{}",
            rootfs_artifact_name(task_count, position)
        );

        if artifact.file != expected
            || artifact.format != SPARSE_FORMAT
            || task.checkpoint_key.is_empty()
        {
            return Err(CommonError::InvalidSandboxOperation(
                "invalid rootfs artifact path or task key".to_string(),
            )
            .into());
        }

        let source = checkpoint_root.join(&artifact.file);
        let metadata = fs::symlink_metadata(&source)?;

        if metadata.file_type().is_symlink()
            || !metadata.is_file()
            || metadata.permissions().mode() & 0o222 != 0
        {
            return Err(CommonError::InvalidSandboxOperation(format!(
                "checkpoint rootfs artifact {} is invalid",
                source.display()
            ))
            .into());
        }

        let private = if task_count == 1 {
            restore_dir.join("rootfs.raw")
        } else {
            restore_dir.join(format!("rootfs-{position}.raw"))
        };

        let source_clone = source.clone();
        let private_clone = private.clone();
        let encoded_size = artifact.encoded_size;
        let logical_size = artifact.logical_size;

        run_artifact_worker(move || {
            let decode_started = Instant::now();
            let decoded = decode_sparse_artifact(
                &source_clone,
                &private_clone,
                SparseMeta {
                    encoded_size,
                    logical_size,
                },
                0o600,
                sync_private_copy,
            )?;

            info!(
                sl!(),
                "decoded canonical sparse rootfs artifact";
                "logical_bytes" => logical_size,
                "encoded_bytes" => encoded_size,
                "records" => decoded.records,
                "written_bytes" => decoded.written_bytes,
                "elapsed_us" => decode_started.elapsed().as_micros(),
            );

            Ok(())
        })
        .await?;

        let block = BlockDeviceModern {
            device_id: artifact.device_id.clone(),
            config: BlockConfigModern {
                path_on_host: private.display().to_string(),
                is_readonly: false,
                discard_unmap: artifact.discard_unmap,
                source: BlockSourceFormat::Raw,
                is_direct: artifact.is_direct,
                index: artifact.index,
                blkdev_aio: BlockDeviceAio::new(&artifact.aio),
                driver_option: artifact.driver_option.clone(),
                virt_path: artifact.virt_path.clone(),
                queue_size: artifact.queue_size,
                num_queues: artifact.num_queues,
                logical_sector_size: artifact.logical_sector_size,
                physical_sector_size: artifact.physical_sector_size,
                serial_override: artifact.serial_override.clone(),
                ..Default::default()
            },
            ..Default::default()
        };
        blocks.push(block);

        if let Some(lower) = &artifact.immutable_lower {
            let path_on_host = match &lower.source {
                ImmutableRootfsSource::Reference { size } => {
                    let resolution = immutable_resolutions
                        .remove(&artifact.checkpoint_key)
                        .ok_or_else(|| {
                            CommonError::InvalidSandboxOperation(format!(
                                "rootfs {} is missing immutable lower resolution",
                                artifact.checkpoint_key
                            ))
                        })?;

                    resolve_reference_rootfs(resolution, *size).map_err(|err| {
                        err.context(format!(
                            "rootfs {} immutable lower does not match checkpoint",
                            artifact.checkpoint_key
                        ))
                    })?
                }
                ImmutableRootfsSource::Bundled { file, format, size } => {
                    let expected = format!(
                        "{WORKLOAD_CHECKPOINT_STORAGE}/{}",
                        immutable_rootfs_artifact_name(task_count, position)
                    );
                    if file != &expected || format != "raw" {
                        return Err(CommonError::InvalidSandboxOperation(format!(
                            "rootfs {} has an invalid bundled lower artifact",
                            artifact.checkpoint_key
                        ))
                        .into());
                    }
                    let private_lower = if task_count == 1 {
                        restore_dir.join("rootfs-lower.raw")
                    } else {
                        restore_dir.join(format!("rootfs-{position}-lower.raw"))
                    };
                    let bundled_source = checkpoint_root.join(file);
                    let bundled_destination = private_lower.clone();
                    let bundled_size = *size;
                    run_artifact_worker(move || {
                        restore_bundled_rootfs(&bundled_source, &bundled_destination, bundled_size)
                    })
                    .await?;
                    private_lower.display().to_string()
                }
            };

            blocks.push(BlockDeviceModern {
                device_id: lower.device_id.clone(),
                config: BlockConfigModern {
                    path_on_host,
                    is_readonly: true,
                    discard_unmap: lower.discard_unmap,
                    source: BlockSourceFormat::Raw,
                    is_direct: lower.is_direct,
                    index: lower.index,
                    blkdev_aio: BlockDeviceAio::new(&lower.aio),
                    driver_option: lower.driver_option.clone(),
                    virt_path: lower.virt_path.clone(),
                    queue_size: lower.queue_size,
                    num_queues: lower.num_queues,
                    logical_sector_size: lower.logical_sector_size,
                    physical_sector_size: lower.physical_sector_size,
                    serial_override: lower.serial_override.clone(),
                    ..Default::default()
                },
                ..Default::default()
            });
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn rootfs_round_trip_uses_only_artifact_inputs() {
        let directory = tempfile::tempdir().unwrap();
        let checkpoint_root = directory.path().join("checkpoint");
        let restore_root = directory.path().join("restore");
        fs::create_dir(&checkpoint_root).unwrap();
        fs::create_dir(&restore_root).unwrap();
        let source = directory.path().join("writable.raw");
        let mut contents = vec![0; 128 * 1024];
        contents[65536..65548].copy_from_slice(b"rootfs-state");
        fs::write(&source, &contents).unwrap();
        let tasks = vec![SandboxCheckpointTask {
            checkpoint_key: "app".into(),
            task_id: "old-app".into(),
            rootfs_device_ids: vec!["rootfs-device".into()],
            rootfs_external_device_ids: vec!["rootfs-device".into()],
            writable_layer: None,
            base_image: None,
            reconnect_only_host_directories: Vec::new(),
            has_undeclared_mounts: false,
        }];
        let block = BlockDeviceModern {
            device_id: "rootfs-device".into(),
            config: BlockConfigModern {
                path_on_host: source.display().to_string(),
                source: BlockSourceFormat::Raw,
                index: 3,
                driver_option: "virtio-blk".into(),
                virt_path: "/dev/vdd".into(),
                ..Default::default()
            },
            ..Default::default()
        };
        let artifacts = RootfsCheckpoint::prepare(
            checkpoint_root.clone(),
            tasks,
            vec![block],
            CheckpointImmutableRootfsMode::Reference,
        )
        .unwrap()
        .write()
        .unwrap()
        .finalize()
        .unwrap();

        let error = RootfsRestore {
            checkpoint_root: &checkpoint_root,
            tasks: &[],
            immutable_resolutions: None,
            rootfs: &artifacts,
            restore_dir: &restore_root,
            sync_private_copy: true,
        }
        .restore()
        .await
        .expect_err("task inventory mismatch must fail");
        assert!(matches!(
            error.downcast_ref::<CommonError>(),
            Some(CommonError::InvalidSandboxOperation(message))
                if message == "restore rootfs inventory does not match tasks"
        ));
        assert!(!restore_root.join("rootfs.raw").exists());

        let restored = RootfsRestore {
            checkpoint_root: &checkpoint_root,
            tasks: &[CheckpointTask {
                checkpoint_key: "app".into(),
                task_id: "old-app".into(),
                ..Default::default()
            }],
            immutable_resolutions: None,
            rootfs: &artifacts,
            restore_dir: &restore_root,
            sync_private_copy: true,
        }
        .restore()
        .await
        .unwrap();
        assert_eq!(restored.len(), 1);
        let block = &restored[0];
        assert_eq!(block.device_id, "rootfs-device");
        assert_eq!(block.config.index, 3);
        assert_eq!(block.config.driver_option, "virtio-blk");
        assert_eq!(block.config.virt_path, "/dev/vdd");
        assert!(!block.config.is_readonly);
        assert_eq!(fs::read(&block.config.path_on_host).unwrap(), contents);
    }

    #[test]
    fn reference_rootfs_resolution_accepts_owner_writable_file() {
        let directory = tempfile::tempdir().unwrap();
        let lower = directory.path().join("layer.erofs");
        fs::write(&lower, vec![0_u8; 4096]).unwrap();
        fs::set_permissions(&lower, fs::Permissions::from_mode(0o644)).unwrap();

        let resolution = ImmutableRootfsResolution::new(lower.display().to_string());

        assert_eq!(
            resolve_reference_rootfs(resolution, 4096).unwrap(),
            lower.display().to_string()
        );
    }

    #[test]
    fn reference_checkpoint_needs_no_inventory_and_accepts_owner_writable_lower() {
        let directory = tempfile::tempdir().unwrap();
        let checkpoint_root = directory.path().join("checkpoint");
        fs::create_dir(&checkpoint_root).unwrap();
        let writable = directory.path().join("writable.raw");
        let lower = directory.path().join("layer.erofs");
        fs::write(&writable, vec![0_u8; 4096]).unwrap();
        fs::write(&lower, b"immutable erofs bytes").unwrap();
        fs::set_permissions(&lower, fs::Permissions::from_mode(0o644)).unwrap();

        let task = SandboxCheckpointTask {
            checkpoint_key: "app".into(),
            task_id: "old-app".into(),
            rootfs_device_ids: vec!["writable".into(), "lower".into()],
            rootfs_external_device_ids: Vec::new(),
            writable_layer: None,
            base_image: None,
            reconnect_only_host_directories: Vec::new(),
            has_undeclared_mounts: false,
        };
        let block = |device_id: &str, path: &Path, is_readonly: bool| BlockDeviceModern {
            device_id: device_id.into(),
            config: BlockConfigModern {
                path_on_host: path.display().to_string(),
                source: BlockSourceFormat::Raw,
                is_readonly,
                ..Default::default()
            },
            ..Default::default()
        };

        let artifacts = RootfsCheckpoint::prepare(
            checkpoint_root.clone(),
            vec![task],
            vec![
                block("writable", &writable, false),
                block("lower", &lower, true),
            ],
            CheckpointImmutableRootfsMode::Reference,
        )
        .unwrap()
        .write()
        .unwrap()
        .finalize()
        .unwrap();

        assert!(matches!(
            &artifacts[0].immutable_lower.as_ref().unwrap().source,
            ImmutableRootfsSource::Reference { size } if *size == 21
        ));
        assert!(!checkpoint_root.join("storage/rootfs-lower.raw").exists());
    }

    #[tokio::test]
    async fn bundled_lower_round_trips_without_caller_identity() {
        let directory = tempfile::tempdir().unwrap();
        let checkpoint_root = directory.path().join("checkpoint");
        let restore_root = directory.path().join("restore");
        fs::create_dir(&checkpoint_root).unwrap();
        fs::create_dir(&restore_root).unwrap();
        let writable = directory.path().join("writable.raw");
        let lower = directory.path().join("layer.erofs");
        fs::write(&writable, vec![0_u8; 4096]).unwrap();
        fs::write(&lower, b"immutable erofs bytes").unwrap();
        fs::set_permissions(&lower, fs::Permissions::from_mode(0o644)).unwrap();

        let tasks = vec![SandboxCheckpointTask {
            checkpoint_key: "app".into(),
            task_id: "old-app".into(),
            rootfs_device_ids: vec!["writable".into(), "lower".into()],
            rootfs_external_device_ids: Vec::new(),
            writable_layer: None,
            base_image: None,
            reconnect_only_host_directories: Vec::new(),
            has_undeclared_mounts: false,
        }];
        let block = |device_id: &str, path: &Path, is_readonly: bool, index| BlockDeviceModern {
            device_id: device_id.into(),
            config: BlockConfigModern {
                path_on_host: path.display().to_string(),
                source: BlockSourceFormat::Raw,
                is_readonly,
                index,
                ..Default::default()
            },
            ..Default::default()
        };
        let saved = RootfsCheckpoint::prepare(
            checkpoint_root.clone(),
            tasks,
            vec![
                block("writable", &writable, false, 1),
                block("lower", &lower, true, 2),
            ],
            CheckpointImmutableRootfsMode::Bundled,
        )
        .unwrap()
        .write()
        .unwrap();

        let bundled = checkpoint_root.join("storage/rootfs-lower.raw");
        assert!(!bundled.exists());
        let artifacts = saved.finalize().unwrap();
        assert_eq!(fs::read(&bundled).unwrap(), b"immutable erofs bytes");
        assert_eq!(
            fs::metadata(&bundled).unwrap().permissions().mode() & 0o777,
            0o400
        );
        assert!(matches!(
            &artifacts[0].immutable_lower.as_ref().unwrap().source,
            ImmutableRootfsSource::Bundled { .. }
        ));

        let restored = RootfsRestore {
            checkpoint_root: &checkpoint_root,
            tasks: &[CheckpointTask {
                checkpoint_key: "app".into(),
                task_id: "old-app".into(),
                ..Default::default()
            }],
            immutable_resolutions: None,
            rootfs: &artifacts,
            restore_dir: &restore_root,
            sync_private_copy: true,
        }
        .restore()
        .await
        .unwrap();
        let restored_lower = restored
            .iter()
            .find(|block| block.config.is_readonly)
            .unwrap();
        assert_eq!(
            fs::read(&restored_lower.config.path_on_host).unwrap(),
            b"immutable erofs bytes"
        );
        assert_eq!(
            fs::metadata(&restored_lower.config.path_on_host)
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o400
        );
    }

    #[test]
    fn bundled_lower_rejects_changes_after_it_is_pinned() {
        let directory = tempfile::tempdir().unwrap();
        let checkpoint_root = directory.path().join("checkpoint");
        fs::create_dir(&checkpoint_root).unwrap();
        let writable = directory.path().join("writable.raw");
        let lower = directory.path().join("layer.erofs");
        fs::write(&writable, vec![0_u8; 4096]).unwrap();
        fs::write(&lower, b"original lower").unwrap();
        let tasks = vec![SandboxCheckpointTask {
            checkpoint_key: "app".into(),
            task_id: "old-app".into(),
            rootfs_device_ids: vec!["writable".into(), "lower".into()],
            rootfs_external_device_ids: Vec::new(),
            writable_layer: None,
            base_image: None,
            reconnect_only_host_directories: Vec::new(),
            has_undeclared_mounts: false,
        }];
        let make_block = |device_id: &str, path: &Path, is_readonly: bool| BlockDeviceModern {
            device_id: device_id.into(),
            config: BlockConfigModern {
                path_on_host: path.display().to_string(),
                source: BlockSourceFormat::Raw,
                is_readonly,
                ..Default::default()
            },
            ..Default::default()
        };
        let checkpoint = RootfsCheckpoint::prepare(
            checkpoint_root.clone(),
            tasks,
            vec![
                make_block("writable", &writable, false),
                make_block("lower", &lower, true),
            ],
            CheckpointImmutableRootfsMode::Bundled,
        )
        .unwrap();

        fs::write(&lower, b"changed lower contents").unwrap();
        let saved = checkpoint.write().unwrap();
        assert!(saved.finalize().is_err());
        assert!(!checkpoint_root.join("storage/rootfs-lower.raw").exists());
        assert!(!checkpoint_root
            .join("storage/rootfs-lower.raw.partial")
            .exists());
    }

    #[test]
    fn managed_rootfs_flushes_a_regular_file() {
        let directory = tempfile::tempdir().unwrap();
        let rootfs = directory.path().join("rootfs.raw");
        fs::write(&rootfs, b"rootfs contents").unwrap();

        flush_managed_rootfs(&rootfs).unwrap();
    }
}
