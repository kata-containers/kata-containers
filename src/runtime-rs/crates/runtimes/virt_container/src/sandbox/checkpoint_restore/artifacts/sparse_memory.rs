// Copyright (c) 2026 Ant Group
//
// SPDX-License-Identifier: Apache-2.0

//! Sparse-memory snapshot artifacts using the Dragonball memory codecs.

use super::vm::{EncodedArtifact, VmArtifacts, VmCheckpointArtifact, VM_ARTIFACT_RAW_FORMAT};
use super::{run_artifact_worker, ArtifactError, RestoreArtifact};
use anyhow::{anyhow, Context, Result};
use dragonball::snapshot::memory::{
    copy_flat_sparse_file, encode_memory_overlay, memory_overlay_size, merge_flat_sparse_file,
    CodecError, SparseArtifact, SparseEncodeStats, FLAT_SPARSE_FORMAT, OVERLAY_FORMAT,
};
use hypervisor::{VmMemoryRange, VmResourceTopology, VmSaveResult};
use std::os::{
    fd::AsRawFd,
    unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt},
};
use std::{
    collections::HashMap,
    fs,
    path::{Path, PathBuf},
    time::Instant,
};

fn map_memory_error(error: anyhow::Error) -> anyhow::Error {
    match error.downcast_ref::<CodecError>() {
        Some(CodecError::Invalid(message)) => {
            let message = message.clone();
            error.context(ArtifactError::Invalid(message))
        }
        None => error,
    }
}

pub(super) struct SparseMeta {
    pub(super) encoded_size: u64,
    pub(super) logical_size: u64,
}

pub(super) fn validate_artifacts(
    topology: VmResourceTopology,
    artifacts: &[VmCheckpointArtifact],
) -> Result<()> {
    VmArtifacts::validate_metadata(artifacts)?;

    let expected_size = u64::from(topology.memory_mb) * 1024 * 1024;
    let mut memory = false;
    let mut state = false;
    let mut overlay = false;
    let mut boot_layout = false;

    for artifact in artifacts {
        match (artifact.file.as_str(), artifact.format.as_str()) {
            ("memory", FLAT_SPARSE_FORMAT)
                if artifact.logical_size == expected_size
                    && artifact.encoded_size == expected_size =>
            {
                memory = true
            }
            ("state", VM_ARTIFACT_RAW_FORMAT) if artifact.logical_size == artifact.encoded_size => {
                state = true
            }
            (dragonball::snapshot::BOOT_LAYOUT_FILE, VM_ARTIFACT_RAW_FORMAT)
                if artifact.logical_size == artifact.encoded_size
                    && (1..=4096).contains(&artifact.encoded_size) =>
            {
                boot_layout = true
            }
            ("memory.overlay", OVERLAY_FORMAT)
                if artifact.logical_size == expected_size
                    && artifact.encoded_size <= expected_size =>
            {
                overlay = true
            }
            _ => {
                return Err(ArtifactError::Invalid(
                    "Dragonball checkpoint has an unexpected VM artifact".into(),
                )
                .into())
            }
        }
    }

    if !memory || !state || artifacts.len() != 2 + usize::from(overlay) + usize::from(boot_layout) {
        return Err(ArtifactError::Invalid(
            "Dragonball checkpoint requires memory and state artifacts".into(),
        )
        .into());
    }

    Ok(())
}

/// Finalize captured memory on the caller's blocking worker after VM recovery.
pub(super) fn finalize_checkpoint_memory(
    mut saved: VmSaveResult,
    state_dir: &Path,
) -> Result<HashMap<PathBuf, EncodedArtifact>> {
    let mut source = saved
        .transient_memory
        .take()
        .ok_or_else(|| anyhow!("Dragonball workload save returned no transient memory"))?;
    let layout = state_dir.join(dragonball::snapshot::BOOT_LAYOUT_FILE);
    match fs::File::open(layout) {
        Ok(file) => {
            let layout: dragonball::snapshot::BootLayout = serde_json::from_reader(&file)?;
            let topology = VmResourceTopology {
                vcpus: u32::from(layout.vcpus),
                memory_mb: layout.memory_mb,
            };
            if saved.resource_topology != Some(topology) {
                return Err(ArtifactError::Invalid(
                    "Dragonball boot layout disagrees with saved VM topology".into(),
                )
                .into());
            }
            file.sync_all()?;
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => return Err(err.into()),
    }
    let started = Instant::now();
    let sparse = checkpoint_memory(
        &mut source,
        saved.delta_ranges.as_deref(),
        saved.memory_base.as_deref(),
        state_dir,
    )
    .map_err(map_memory_error)?;
    drop(source);
    fs::File::open(state_dir)?.sync_all()?;
    debug!(sl!(), "published Dragonball VM memory artifacts";
        "artifact_count" => sparse.len(),
        "encoded_bytes" => sparse.values().map(|(_, value)| value.encoded_size).sum::<u64>(),
        "written_bytes" => sparse.values().map(|(_, value)| value.stats.written_bytes).sum::<u64>(),
        "elapsed_us" => started.elapsed().as_micros()
    );

    Ok(sparse
        .into_iter()
        .map(|(path, (format, value))| {
            (
                path,
                EncodedArtifact {
                    format,
                    logical_size: value.logical_size,
                    encoded_size: value.encoded_size,
                },
            )
        })
        .collect())
}

/// Prepare native memory after the caller has copied raw state files.
pub(super) async fn prepare_restore_memory(
    source_dir: PathBuf,
    destination_dir: PathBuf,
    artifacts: Vec<VmCheckpointArtifact>,
) -> Result<()> {
    let mut state = false;
    let mut memory = None;
    let mut overlay = None;

    for artifact in artifacts {
        let source = artifact.inspect_source(&source_dir)?;
        let destination = destination_dir.join(&artifact.file);

        match (artifact.file.as_str(), artifact.format.as_str()) {
            ("memory", FLAT_SPARSE_FORMAT) if artifact.logical_size == artifact.encoded_size => {
                memory = Some((source, destination, artifact))
            }
            ("memory.overlay", OVERLAY_FORMAT)
                if artifact.encoded_size <= artifact.logical_size =>
            {
                overlay = Some((source, destination, artifact))
            }
            ("state", VM_ARTIFACT_RAW_FORMAT) if artifact.logical_size == artifact.encoded_size => {
                state = true;
            }
            (dragonball::snapshot::BOOT_LAYOUT_FILE, VM_ARTIFACT_RAW_FORMAT) => {
                // Raw artifacts have already been copied by the caller.
            }
            _ => {
                return Err(ArtifactError::Invalid(
                    "Dragonball checkpoint has an unexpected VM artifact".into(),
                )
                .into())
            }
        }
    }

    let (source, destination, artifact) = memory.ok_or_else(|| {
        ArtifactError::Invalid("Dragonball checkpoint has no sparse VM memory artifact".into())
    })?;

    if !state
        || overlay
            .as_ref()
            .is_some_and(|(_, _, value)| value.logical_size != artifact.logical_size)
    {
        return Err(ArtifactError::Invalid(
            "Dragonball checkpoint requires matching memory and state artifacts".into(),
        )
        .into());
    }

    let logical_size = artifact.logical_size;
    run_artifact_worker(move || restore_memory(&source, &destination, logical_size)).await?;

    if let Some((source, destination, artifact)) = overlay {
        run_artifact_worker(move || {
            restore_overlay(
                &source,
                &destination,
                SparseMeta {
                    logical_size: artifact.logical_size,
                    encoded_size: artifact.encoded_size,
                },
            )
        })
        .await?;
    }
    fs::File::open(destination_dir)?.sync_all()?;

    Ok(())
}

pub(super) fn restore_memory(source: &Path, destination: &Path, logical_size: u64) -> Result<()> {
    inspect_memory_source(source, logical_size)?;

    restore_memory_artifact(source, destination, logical_size, "memory")
}

pub(super) fn restore_overlay(
    source: &Path,
    destination: &Path,
    expected: SparseMeta,
) -> Result<()> {
    inspect_memory_source(source, expected.encoded_size)?;

    if expected.logical_size == 0 {
        return Err(ArtifactError::Invalid(
            "Dragonball memory overlay has no logical size".to_string(),
        )
        .into());
    }

    restore_memory_artifact(source, destination, expected.encoded_size, "overlay")
}

fn inspect_memory_source(source: &Path, expected_size: u64) -> Result<()> {
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(source)?;
    let metadata = file.metadata()?;
    if !metadata.is_file()
        || metadata.len() != expected_size
        || metadata.permissions().mode() & 0o222 != 0
    {
        return Err(ArtifactError::Invalid(format!(
            "Dragonball memory artifact {} is invalid",
            source.display()
        ))
        .into());
    }

    Ok(())
}

fn restore_memory_artifact(source: &Path, destination: &Path, size: u64, kind: &str) -> Result<()> {
    match fs::hard_link(source, destination) {
        Ok(()) => {}
        Err(err) if err.raw_os_error() == Some(libc::EXDEV) => {
            return RestoreArtifact {
                source: source.to_path_buf(),
                destination: destination.to_path_buf(),
                expected_size: size,
                mode: 0o400,
                // A later checkpoint can publish this base via another hard link.
                sync_destination: true,
            }
            .copy_private(true)
            .with_context(|| format!("copy Dragonball {kind} artifact across filesystems"));
        }
        Err(err) => return Err(err).with_context(|| format!("link Dragonball {kind} artifact")),
    }

    let source = fs::metadata(source)?;
    let destination = fs::metadata(destination)?;
    if source.dev() != destination.dev() || source.ino() != destination.ino() {
        return Err(ArtifactError::Invalid(format!(
            "Dragonball restore {kind} link changed inode"
        ))
        .into());
    }

    Ok(())
}

// These inputs describe either a full memory save or a base plus dirty ranges.
enum MemorySnapshot<'a> {
    Full,
    Delta {
        base: &'a fs::File,
        ranges: &'a [VmMemoryRange],
    },
}

pub(super) fn checkpoint_memory(
    source: &mut fs::File,
    ranges: Option<&[VmMemoryRange]>,
    base: Option<&fs::File>,
    state_dir: &Path,
) -> Result<HashMap<PathBuf, (String, SparseArtifact)>> {
    let snapshot = match (ranges, base) {
        (None, None) => MemorySnapshot::Full,
        (Some(ranges), Some(base)) => MemorySnapshot::Delta { base, ranges },
        _ => {
            return Err(anyhow!(
                "Dragonball checkpoint base and delta ranges are inconsistent"
            ))
        }
    };

    let mut artifacts = HashMap::new();
    match snapshot {
        MemorySnapshot::Full => {
            let partial = state_dir.join("memory.partial");
            let destination = state_dir.join("memory");
            let encoded = copy_flat_sparse_file(source, &partial)
                .context("copy Dragonball flat sparse VM memory artifact")?;

            fs::rename(&partial, &destination)?;

            artifacts.insert(destination, (FLAT_SPARSE_FORMAT.to_string(), encoded));
        }
        MemorySnapshot::Delta { base, ranges } => {
            let destination = state_dir.join("memory");
            let partial = state_dir.join("memory.overlay.partial");
            let overlay = state_dir.join("memory.overlay");
            let base_path = fs::read_link(format!("/proc/self/fd/{}", base.as_raw_fd()))?;

            let base_metadata = base.metadata()?;
            let path_metadata = fs::metadata(&base_path)?;
            let base_size = base_metadata.len();
            if !base_metadata.is_file()
                || base_size != source.metadata()?.len()
                || base_metadata.dev() != path_metadata.dev()
                || base_metadata.ino() != path_metadata.ino()
            {
                return Err(anyhow!("invalid Dragonball memory base metadata"));
            }

            let publish = (|| -> Result<()> {
                let predicted_size = memory_overlay_size(ranges)?;
                let merge = predicted_size >= base_size;
                if merge {
                    let flat_partial = state_dir.join("memory.partial");
                    let flat = merge_flat_sparse_file(base, source, ranges, &flat_partial)?;
                    fs::rename(&flat_partial, &destination)?;
                    artifacts.insert(destination.clone(), (FLAT_SPARSE_FORMAT.to_string(), flat));
                } else {
                    let base_artifact = SparseArtifact {
                        logical_size: base_size,
                        encoded_size: base_size,
                        non_zero_chunks: 0,
                        stats: SparseEncodeStats {
                            candidate_chunks: 0,
                            candidate_bytes: 0,
                            written_bytes: 0,
                        },
                    };

                    let base_artifact = match fs::hard_link(&base_path, &destination) {
                        Ok(()) => base_artifact,
                        Err(err) if err.raw_os_error() == Some(libc::EXDEV) => {
                            let before = (
                                base_metadata.dev(),
                                base_metadata.ino(),
                                base_metadata.len(),
                                base_metadata.ctime(),
                                base_metadata.ctime_nsec(),
                            );
                            let copied =
                                copy_flat_sparse_file(&mut base.try_clone()?, &destination)?;
                            let after = base.metadata()?;
                            if copied.logical_size != base_size
                                || before
                                    != (
                                        after.dev(),
                                        after.ino(),
                                        after.len(),
                                        after.ctime(),
                                        after.ctime_nsec(),
                                    )
                            {
                                return Err(ArtifactError::Invalid(
                                    "Dragonball memory base changed while copying".into(),
                                )
                                .into());
                            }
                            copied
                        }
                        Err(err) => return Err(err).context("link Dragonball memory base"),
                    };
                    let encoded = encode_memory_overlay(source, ranges, &partial, &sl!())?;
                    fs::rename(&partial, &overlay)?;

                    artifacts.insert(
                        destination.clone(),
                        (FLAT_SPARSE_FORMAT.to_string(), base_artifact),
                    );
                    artifacts.insert(overlay, (OVERLAY_FORMAT.to_string(), encoded));
                }

                Ok(())
            })();

            if let Err(err) = publish {
                let _ = fs::remove_file(&destination);
                let _ = fs::remove_file(&partial);
                return Err(err).context("publish Dragonball base and overlay artifacts");
            }
        }
    }

    Ok(artifacts)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::OpenOptions;
    use std::os::unix::fs::{FileExt, PermissionsExt};

    #[test]
    fn restore_rejects_invalid_memory_sizes() {
        let directory = tempfile::tempdir().unwrap();
        let source = directory.path().join("source");
        fs::write(&source, b"guest-memory").unwrap();
        fs::set_permissions(&source, fs::Permissions::from_mode(0o400)).unwrap();
        let memory = directory.path().join("memory");
        let invalid = restore_memory(&source, &memory, 11).unwrap_err();
        assert!(matches!(
            invalid.downcast_ref::<ArtifactError>(),
            Some(ArtifactError::Invalid(_))
        ));
        assert!(!memory.exists());

        let overlay = directory.path().join("memory.overlay");
        assert!(restore_overlay(
            &source,
            &overlay,
            SparseMeta {
                logical_size: 4096,
                encoded_size: 11,
            }
        )
        .is_err());
        assert!(!overlay.exists());

        restore_memory(&source, &memory, 12).unwrap();
    }

    #[test]
    fn oversized_invalid_ranges_do_not_publish_memory() {
        let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) } as u64;
        let directory = tempfile::tempdir().unwrap();
        let state_dir = directory.path().join("state");
        fs::create_dir(&state_dir).unwrap();
        let base_path = directory.path().join("memory");
        let base = fs::File::create(&base_path).unwrap();
        base.set_len(page * 2).unwrap();
        let mut delta = tempfile::tempfile().unwrap();
        delta.set_len(page * 2).unwrap();
        let ranges = [VmMemoryRange {
            file_offset: page,
            length: page * 2,
        }];
        assert!(checkpoint_memory(&mut delta, Some(&ranges), Some(&base), &state_dir).is_err());
        assert_eq!(fs::read_dir(&state_dir).unwrap().count(), 0);
    }

    #[test]
    fn delta_publishes_overlay_or_merges_when_overlay_is_larger() {
        let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) } as u64;
        for size in [page, page * 256] {
            let directory = tempfile::tempdir().unwrap();
            let base_dir = directory.path().join("base");
            let state_dir = directory.path().join("checkpoint");
            fs::create_dir(&base_dir).unwrap();
            fs::create_dir(&state_dir).unwrap();
            let base_path = base_dir.join("memory");
            let base = fs::OpenOptions::new()
                .read(true)
                .write(true)
                .create_new(true)
                .open(&base_path)
                .unwrap();
            base.set_len(size).unwrap();
            base.write_all_at(&vec![0xa5; page as usize], 0).unwrap();
            let mut delta = tempfile::tempfile().unwrap();
            delta.set_len(size).unwrap();
            let ranges = [VmMemoryRange {
                file_offset: 0,
                length: page,
            }];
            let artifacts =
                checkpoint_memory(&mut delta, Some(&ranges), Some(&base), &state_dir).unwrap();
            assert_eq!(fs::read(&base_path).unwrap()[0], 0xa5);
            if size == page {
                assert_eq!(artifacts.len(), 1);
                assert!(!state_dir.join("memory.overlay").exists());
                assert!(fs::read(state_dir.join("memory"))
                    .unwrap()
                    .iter()
                    .all(|byte| *byte == 0));
            } else {
                assert_eq!(artifacts.len(), 2);
                let overlay = fs::read(state_dir.join("memory.overlay")).unwrap();
                assert_eq!(&overlay[..8], b"DBOVLY01");
                assert!(overlay[48..].iter().all(|byte| *byte == 0));
                let restored = directory.path().join("restored");
                restore_overlay(
                    &state_dir.join("memory.overlay"),
                    &restored,
                    SparseMeta {
                        logical_size: size,
                        encoded_size: overlay.len() as u64,
                    },
                )
                .unwrap();
                assert_eq!(fs::read(restored).unwrap(), overlay);
            }
        }
    }
    #[test]
    fn delta_checkpoint_supports_cross_filesystem_output() {
        let source_dir = tempfile::tempdir().unwrap();
        let Ok(output_dir) = tempfile::tempdir_in("/dev/shm") else {
            eprintln!("skip cross-filesystem test: /dev/shm is unavailable");
            return;
        };
        if fs::metadata(source_dir.path()).unwrap().dev()
            == fs::metadata(output_dir.path()).unwrap().dev()
        {
            eprintln!("skip cross-filesystem test: temporary directories share a filesystem");
            return;
        }

        let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) } as u64;
        for size in [page, page * 256] {
            let base_dir = source_dir.path().join(size.to_string());
            let state_dir = output_dir.path().join(size.to_string());
            fs::create_dir(&base_dir).unwrap();
            fs::create_dir(&state_dir).unwrap();
            let base_path = base_dir.join("memory");
            let base = fs::OpenOptions::new()
                .read(true)
                .write(true)
                .create_new(true)
                .open(&base_path)
                .unwrap();
            base.set_len(size).unwrap();
            base.write_all_at(&vec![0xa5; page as usize], 0).unwrap();
            let mut delta = tempfile::tempfile().unwrap();
            delta.set_len(size).unwrap();
            let ranges = [VmMemoryRange {
                file_offset: 0,
                length: page,
            }];

            let artifacts =
                checkpoint_memory(&mut delta, Some(&ranges), Some(&base), &state_dir).unwrap();
            let memory = state_dir.join("memory");
            assert_eq!(fs::metadata(&memory).unwrap().len(), size);
            if size == page {
                assert_eq!(artifacts.len(), 1);
                assert!(fs::read(&memory).unwrap().iter().all(|byte| *byte == 0));
            } else {
                assert_eq!(artifacts.len(), 2);
                assert_ne!(
                    fs::metadata(&memory).unwrap().dev(),
                    base.metadata().unwrap().dev()
                );
                assert_eq!(fs::read(&memory).unwrap(), fs::read(&base_path).unwrap());
            }
        }
    }

    #[test]
    fn dragonball_memory_and_overlay_restore_across_filesystems() {
        let source_dir = tempfile::tempdir().unwrap();
        let Ok(restore_dir) = tempfile::tempdir_in("/dev/shm") else {
            eprintln!("skip cross-filesystem test: /dev/shm is unavailable");
            return;
        };
        if fs::metadata(source_dir.path()).unwrap().dev()
            == fs::metadata(restore_dir.path()).unwrap().dev()
        {
            eprintln!("skip cross-filesystem test: temporary directories share a filesystem");
            return;
        }

        let size = 4 * 1024 * 1024;
        let source = source_dir.path().join("memory");
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&source)
            .unwrap();
        file.set_len(size).unwrap();
        file.write_all_at(b"guest memory", size - 12).unwrap();
        fs::set_permissions(&source, fs::Permissions::from_mode(0o400)).unwrap();

        let restored = restore_dir.path().join("memory");
        restore_memory(&source, &restored, size).unwrap();
        let metadata = restored.metadata().unwrap();
        assert_eq!(metadata.permissions().mode() & 0o222, 0);
        assert!(metadata.blocks() * 512 < size);

        let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) } as u64;
        let ranges = [VmMemoryRange {
            file_offset: size - page,
            length: page,
        }];
        let overlay_source = source_dir.path().join("memory.overlay");
        let encoded = encode_memory_overlay(&file, &ranges, &overlay_source, &sl!()).unwrap();
        let overlay = restore_dir.path().join("memory.overlay");
        restore_overlay(
            &overlay_source,
            &overlay,
            SparseMeta {
                logical_size: size,
                encoded_size: encoded.encoded_size,
            },
        )
        .unwrap();
        assert_eq!(
            fs::read(&overlay).unwrap(),
            fs::read(&overlay_source).unwrap()
        );
        assert_eq!(overlay.metadata().unwrap().permissions().mode() & 0o222, 0);

        let next = restore_dir.path().join("next");
        fs::create_dir(&next).unwrap();
        let base = fs::File::open(&restored).unwrap();
        let mut memory = fs::File::open(&source).unwrap();
        let artifacts = checkpoint_memory(&mut memory, Some(&ranges), Some(&base), &next).unwrap();
        assert_eq!(artifacts[&next.join("memory")].1.logical_size, size);
        assert_eq!(artifacts.len(), 2);
    }

    #[tokio::test]
    async fn dragonball_boot_layout_and_sparse_memory_round_trip() {
        use super::super::vm::finalize_checkpoint_artifacts;
        use std::os::unix::fs::FileExt;

        let directory = tempfile::tempdir().unwrap();
        let checkpoint_root = directory.path().join("checkpoint");
        let state_dir = checkpoint_root.join("vm");
        fs::create_dir_all(&state_dir).unwrap();
        let memory_file = tempfile::tempfile_in(&state_dir).unwrap();
        memory_file.set_len(2 * 1024 * 1024).unwrap();
        memory_file
            .write_at(b"guest-memory", 1024 * 1024 + 7)
            .unwrap();
        let layout = br#"{"vcpus":1,"max_vcpus":2,"memory_mb":2,"template_device_order":true}"#;
        let layout_file = dragonball::snapshot::BOOT_LAYOUT_FILE;
        fs::write(state_dir.join("state"), b"dragonball-state").unwrap();
        fs::write(state_dir.join(layout_file), layout).unwrap();

        let topology = VmResourceTopology {
            vcpus: 1,
            memory_mb: 2,
        };
        let hypervisor_name = hypervisor::HYPERVISOR_DRAGONBALL;
        let artifacts = finalize_checkpoint_artifacts(
            hypervisor_name,
            VmSaveResult {
                transient_memory: Some(memory_file),
                resource_topology: Some(topology),
                ..Default::default()
            },
            state_dir,
        )
        .await
        .unwrap();
        assert_eq!(artifacts.len(), 3);
        let inventory = VmArtifacts {
            hypervisor_name,
            artifacts,
            topology,
        };
        assert!(VmArtifacts::validate_source_layout(hypervisor_name, &[], true).is_err());
        assert!(
            VmArtifacts::validate_source_layout(hypervisor_name, &inventory.artifacts, false)
                .is_err()
        );
        VmArtifacts::validate_source_layout(hypervisor_name, &inventory.artifacts, true).unwrap();
        let restore_root = directory.path().join("restore");
        fs::create_dir(&restore_root).unwrap();
        let restored = inventory
            .validate()
            .await
            .unwrap()
            .prepare_restore(&checkpoint_root, &restore_root)
            .await
            .unwrap();
        assert_eq!(fs::read(restored.join(layout_file)).unwrap(), layout);
        let restored_memory = fs::read(restored.join("memory")).unwrap();
        assert_eq!(restored_memory.len(), 2 * 1024 * 1024);
        assert!(restored_memory[..1024 * 1024].iter().all(|byte| *byte == 0));
        assert_eq!(
            &restored_memory[1024 * 1024 + 7..1024 * 1024 + 19],
            b"guest-memory"
        );
    }
    #[test]
    fn dragonball_manifest_requires_flat_sparse_memory_and_raw_state() {
        let memory = VmCheckpointArtifact {
            file: "memory".to_string(),
            format: FLAT_SPARSE_FORMAT.to_string(),
            logical_size: 128 << 20,
            encoded_size: 128 << 20,
        };
        let state = VmCheckpointArtifact {
            file: "state".to_string(),
            format: VM_ARTIFACT_RAW_FORMAT.to_string(),
            logical_size: 128,
            encoded_size: 128,
        };
        super::validate_artifacts(
            VmResourceTopology {
                vcpus: 1,
                memory_mb: 128,
            },
            &[memory.clone(), state.clone()],
        )
        .unwrap();
        assert!(super::validate_artifacts(
            VmResourceTopology {
                vcpus: 1,
                memory_mb: 64
            },
            &[memory.clone(), state.clone()]
        )
        .is_err());
        assert!(super::validate_artifacts(
            VmResourceTopology {
                vcpus: 1,
                memory_mb: 128
            },
            std::slice::from_ref(&memory)
        )
        .is_err());
        assert!(super::validate_artifacts(
            VmResourceTopology {
                vcpus: 1,
                memory_mb: 128
            },
            &[memory.clone(), state.clone(), state]
        )
        .is_err());
    }
    #[test]
    fn native_codec_errors_keep_artifact_categories() {
        let invalid = map_memory_error(CodecError::Invalid("bad digest".into()).into());
        assert!(matches!(
            invalid.downcast_ref::<ArtifactError>(),
            Some(ArtifactError::Invalid(_))
        ));
        let io =
            map_memory_error(std::io::Error::from(std::io::ErrorKind::PermissionDenied).into());
        assert!(io.downcast_ref::<std::io::Error>().is_some());
    }
}
