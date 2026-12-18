// Copyright (c) 2019 Ant Financial
// Copyright (c) 2023 Alibaba Cloud
//
// SPDX-License-Identifier: Apache-2.0
//

use std::collections::{HashMap, HashSet};
use std::fs;
use std::os::fd::AsFd;
use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Weak};

use anyhow::{anyhow, Context, Result};
use kata_sys_util::mount::{
    create_mount_destination, parse_mount_flags, parse_mount_options, Error as MountError,
};
use kata_types::mount::{StorageDevice, StorageHandlerManager, KATA_SHAREDFS_GUEST_PREMOUNT_TAG};
use nix::mount::MsFlags;
use nix::unistd::{Gid, Uid};
use protocols::agent::Storage;
use protocols::types::FSGroupChangePolicy;
use rustix::fs::CWD;
use rustix::mount::{
    fsconfig_create, fsconfig_set_flag, fsconfig_set_string, fsmount, fsopen, move_mount,
    FsMountFlags, FsOpenFlags, MountAttrFlags, MoveMountFlags,
};
use slog::Logger;
use tokio::sync::{Mutex, OwnedMutexGuard};
use tracing::instrument;

use self::bind_watcher_handler::BindWatcherHandler;
use self::block_handler::{PmemHandler, ScsiHandler, VirtioBlkMmioHandler, VirtioBlkPciHandler};
pub use self::ephemeral_handler::update_ephemeral_mounts;
use self::ephemeral_handler::EphemeralHandler;
use self::fs_handler::{OverlayfsHandler, VirtioFsHandler};
use self::image_pull_handler::ImagePullHandler;
use self::local_handler::LocalHandler;
use self::multi_layer_erofs::{handle_multi_layer_erofs_group, is_multi_layer_storage};
use crate::mount::{baremount_with_result, is_mounted, remove_mounts, MountResult};
use crate::sandbox::Sandbox;

mod bind_watcher_handler;
mod block_handler;
pub(crate) mod device_claims;
mod ephemeral_handler;
mod fs_handler;
mod image_pull_handler;
mod local_handler;
pub mod multi_layer_erofs;

const RW_MASK: u32 = 0o660;
const RO_MASK: u32 = 0o440;
const EXEC_MASK: u32 = 0o110;
const MODE_SETGID: u32 = 0o2000;

lazy_static! {
    static ref STORAGE_MOUNT_LOCKS: std::sync::Mutex<HashMap<PathBuf, Weak<Mutex<()>>>> =
        std::sync::Mutex::new(HashMap::new());
}

#[derive(Debug)]
pub struct StorageContext<'a> {
    cid: &'a Option<String>,
    is_pod_sandbox: bool,
    logger: &'a Logger,
    sandbox: &'a Arc<Mutex<Sandbox>>,
}

/// An implementation of generic storage device.
#[derive(Default, Debug)]
pub struct StorageDeviceGeneric {
    path: Option<String>,
    mount_cleanup: Option<MountCleanup>,
}

impl StorageDeviceGeneric {
    /// Create a new instance of `StorageStateCommon`.
    pub fn new(path: String) -> Self {
        StorageDeviceGeneric {
            path: Some(path),
            mount_cleanup: None,
        }
    }
}

impl StorageDevice for StorageDeviceGeneric {
    fn path(&self) -> Option<&str> {
        self.path.as_deref()
    }

    fn cleanup(&self) -> Result<()> {
        if let Some(cleanup) = &self.mount_cleanup {
            cleanup.run()?;
            let Some(path) = &cleanup.path else {
                return Ok(());
            };
            // An underlying mount is borrowed, not part of this acquisition.
            if is_mounted(path)? {
                return Ok(());
            }
            return remove_storage_directory(path);
        }
        let path = match self.path() {
            None => return Ok(()),
            Some(v) => {
                if v.is_empty() {
                    // TODO: Bind watch, local, ephemeral volume has empty path, which will get leaked.
                    return Ok(());
                } else {
                    v
                }
            }
        };
        if !Path::new(path).exists() {
            return Ok(());
        }

        if matches!(is_mounted(path), Ok(true)) {
            let mounts = vec![path.to_string()];
            remove_mounts(&mounts)?;
        }
        if matches!(is_mounted(path), Ok(true)) {
            return Err(anyhow!("failed to umount mountpoint {}", path));
        }

        remove_storage_directory(path)
    }
}

fn remove_storage_directory(path: &str) -> Result<()> {
    let p = Path::new(path);
    if !p.exists() {
        return Ok(());
    }
    if p.is_dir() {
        let is_empty = p.read_dir()?.next().is_none();
        if !is_empty {
            return Err(anyhow!("directory is not empty when clean up storage"));
        }
        // "remove_dir" will fail if the mount point is backed by a read-only filesystem.
        // This is the case with the device mapper snapshotter, where we mount the block device
        // directly at the underlying sandbox path which was provided from the base RO kataShared
        // path from the host.
        let _ = fs::remove_dir(p);
    } else if !p.is_file() {
        // TODO: should we remove the file for bind mount?
        return Err(anyhow!(
            "storage path {} is neither directory nor file",
            path
        ));
    }

    Ok(())
}

/// Trait object to handle storage device.
#[async_trait::async_trait]
pub trait StorageHandler: Send + Sync {
    /// Create a new storage device.
    async fn create_device(
        &self,
        storage: Storage,
        ctx: &mut StorageContext,
    ) -> Result<Arc<dyn StorageDevice>>;

    /// Return the driver types that the handler manages.
    fn driver_types(&self) -> &[&str];
}

#[rustfmt::skip]
lazy_static! {
    pub static ref STORAGE_HANDLERS: StorageHandlerManager<Arc<dyn StorageHandler>> = {
        let mut manager: StorageHandlerManager<Arc<dyn StorageHandler>> = StorageHandlerManager::new();
        let handlers: Vec<Arc<dyn StorageHandler>> = vec![
            Arc::new(VirtioBlkMmioHandler {}),
            Arc::new(VirtioBlkPciHandler {}),
            Arc::new(EphemeralHandler {}),
            Arc::new(LocalHandler {}),
            Arc::new(PmemHandler {}),
            Arc::new(OverlayfsHandler {}),
            Arc::new(ScsiHandler {}),
            Arc::new(VirtioFsHandler {}),
            Arc::new(BindWatcherHandler {}),
            #[cfg(target_arch = "s390x")]
            Arc::new(self::block_handler::VirtioBlkCcwHandler {}),
            Arc::new(ImagePullHandler {}),
            Arc::new(self::multi_layer_erofs::MultiLayerErofsHandler {}),
        ];

        for handler in handlers {
            manager.add_handler(handler.driver_types(), handler.clone()).unwrap();
        }

        manager
    };
}

/// Result of multi-layer storage handling
struct MultiLayerProcessResult {
    /// The primary device created
    device: Arc<dyn StorageDevice>,
    /// All mount points that were processed as part of this group
    processed_mount_points: Vec<String>,
    /// Temporary mount points (upper/lower) backing the overlay, needed for
    /// container-scoped cleanup via `container_mounts`.
    temp_mount_points: Vec<String>,
    /// dm-verity device paths that need to be destroyed during cleanup
    verity_devices: Vec<String>,
}

/// Handle multi-layer storage by creating the overlay device.
/// Returns None if the storage is not a multi-layer storage.
/// Returns Some(Ok(result)) if successfully processed.
/// Returns Some(Err(e)) if there was an error.
async fn handle_multi_layer_storage(
    logger: &Logger,
    storage: &Storage,
    storages: &[Storage],
    sandbox: &Arc<Mutex<Sandbox>>,
    cid: &Option<String>,
    processed_mount_points: &HashSet<String>,
) -> Result<Option<MultiLayerProcessResult>> {
    if !is_multi_layer_storage(storage) {
        return Ok(None);
    }

    // Skip if already processed as part of a previous multi-layer group
    if processed_mount_points.contains(&storage.mount_point) {
        return Ok(None);
    }

    info!(
        logger,
        "Processing multi-layer EROFS storage";
        "mount-point" => &storage.mount_point,
        "source" => &storage.source,
        "driver" => &storage.driver,
        "fstype" => &storage.fstype,
    );

    let result = handle_multi_layer_erofs_group(storage, storages, cid, sandbox, logger).await?;

    // Create device for the mount point
    let device = new_device(result.mount_point.clone())?;

    Ok(Some(MultiLayerProcessResult {
        device,
        processed_mount_points: result.processed_mount_points,
        temp_mount_points: result.temp_mount_points,
        verity_devices: result.verity_devices,
    }))
}

/// Update sandbox storage with the created device.
/// Handles cleanup on failure.
async fn update_storage_device(
    sandbox: &Arc<Mutex<Sandbox>>,
    mount_point: &str,
    device: Arc<dyn StorageDevice>,
    logger: &Logger,
) -> Result<()> {
    if let Err(device) = sandbox
        .lock()
        .await
        .update_sandbox_storage(mount_point, device)
    {
        error!(logger, "failed to update device for storage"; "mount-point" => mount_point);
        if let Err(e) = sandbox
            .lock()
            .await
            .remove_sandbox_storage(mount_point)
            .await
        {
            warn!(logger, "failed to remove dummy sandbox storage"; "error" => ?e);
        }
        if let Err(e) = device.cleanup() {
            error!(logger, "failed to clean state for storage device"; "mount-point" => mount_point, "error" => ?e);
        }
        return Err(anyhow!(
            "failed to update device for storage: {}",
            mount_point
        ));
    }
    Ok(())
}

// add_storages takes a list of storages passed by the caller, and perform the
// associated operations such as waiting for the device to show up, and mount
// it to a specific location, according to the type of handler chosen, and for
// each storage.
#[instrument]
pub async fn add_storages(
    logger: Logger,
    storages: Vec<Storage>,
    sandbox: &Arc<Mutex<Sandbox>>,
    cid: Option<String>,
    is_pod_sandbox: bool,
) -> Result<Vec<String>> {
    add_storages_with_hardening(
        logger,
        storages,
        sandbox,
        cid,
        is_pod_sandbox,
        crate::AGENT_CONFIG.guest_device_hardening,
    )
    .await
}

async fn add_storages_with_hardening(
    logger: Logger,
    storages: Vec<Storage>,
    sandbox: &Arc<Mutex<Sandbox>>,
    cid: Option<String>,
    is_pod_sandbox: bool,
    hardened: bool,
) -> Result<Vec<String>> {
    add_storages_validated(
        logger,
        storages,
        sandbox,
        cid,
        is_pod_sandbox,
        hardened,
        &[],
    )
    .await
}

pub(crate) async fn add_storages_with_assigned_devices(
    logger: Logger,
    storages: Vec<Storage>,
    sandbox: &Arc<Mutex<Sandbox>>,
    cid: Option<String>,
    is_pod_sandbox: bool,
    assigned_devices: &[oci_spec::runtime::LinuxDevice],
) -> Result<Vec<String>> {
    add_storages_validated(
        logger,
        storages,
        sandbox,
        cid,
        is_pod_sandbox,
        crate::AGENT_CONFIG.guest_device_hardening,
        assigned_devices,
    )
    .await
}

async fn add_storages_validated(
    logger: Logger,
    mut storages: Vec<Storage>,
    sandbox: &Arc<Mutex<Sandbox>>,
    cid: Option<String>,
    is_pod_sandbox: bool,
    hardened: bool,
    assigned_devices: &[oci_spec::runtime::LinuxDevice],
) -> Result<Vec<String>> {
    for storage in &mut storages {
        storage.mount_point = storage_target_key(&storage.mount_point)?;
        block_handler::validate_pmem_storage(storage, hardened)?;
    }
    let mut acquired = StorageBatch::default();
    let result = setup_storages(
        &logger,
        &storages,
        sandbox,
        &cid,
        is_pod_sandbox,
        hardened,
        &mut acquired,
    )
    .await
    .and_then(|mounts| {
        rustjail::guest_hardening::validate_assigned_block_devices(assigned_devices)?;
        Ok(mounts)
    });
    if result.is_err() {
        let remaining = acquired.rollback(&logger, sandbox).await;
        if !remaining.is_empty() {
            let mut state = sandbox.lock().await;
            let owner = cid.unwrap_or_else(|| state.id.clone());
            state
                .container_verity_devices
                .entry(owner)
                .or_default()
                .extend(remaining);
        }
    } else {
        let mut state = sandbox.lock().await;
        for acquisition in &acquired.mounts {
            state.commit_sandbox_storage(&acquisition.path)?;
        }
        if let Some(cid) = cid {
            state
                .container_verity_devices
                .entry(cid)
                .or_default()
                .extend(acquired.verity_devices);
        }
    }
    result
}

struct StorageAcquisition {
    path: String,
}

#[derive(Default)]
struct StorageBatch {
    mounts: Vec<StorageAcquisition>,
    verity_devices: Vec<String>,
    verity_mounts: HashSet<String>,
}

impl StorageBatch {
    fn record_backing_mounts(
        &mut self,
        result: &MultiLayerProcessResult,
        existing: &HashSet<String>,
    ) {
        if !result.verity_devices.is_empty() {
            self.verity_mounts.extend(result.temp_mount_points.clone());
            self.verity_mounts
                .extend(result.processed_mount_points.clone());
        }
        for path in result.temp_mount_points.iter().rev() {
            if !existing.contains(path) {
                self.push(path.clone());
            }
        }
        self.verity_devices.extend(result.verity_devices.clone());
    }

    fn push(&mut self, path: String) {
        self.mounts.push(StorageAcquisition { path });
    }

    async fn rollback(&self, logger: &Logger, sandbox: &Arc<Mutex<Sandbox>>) -> Vec<String> {
        let mut verity_in_use = false;
        for acquisition in self.mounts.iter().rev() {
            let _setup_lock = match lock_storage_target(&acquisition.path).await {
                Ok(lock) => lock,
                Err(error) => {
                    error!(logger, "failed to lock storage for rollback"; "error" => ?error);
                    verity_in_use |= self.verity_mounts.contains(&acquisition.path);
                    continue;
                }
            };
            match sandbox
                .lock()
                .await
                .rollback_sandbox_storage(&acquisition.path)
                .await
            {
                Ok(true) => {}
                Ok(false) => verity_in_use |= self.verity_mounts.contains(&acquisition.path),
                Err(error) => {
                    error!(logger, "failed to roll back storage reference"; "mount-point" => &acquisition.path, "error" => ?error);
                    verity_in_use |= self.verity_mounts.contains(&acquisition.path);
                }
            }
        }
        if verity_in_use {
            return self.verity_devices.clone();
        }
        #[cfg(feature = "devicemapper")]
        return kata_types::dmverity::cleanup_dmverity_devices(&self.verity_devices, logger);
        #[cfg(not(feature = "devicemapper"))]
        self.verity_devices.clone()
    }
}

async fn setup_storages(
    logger: &Logger,
    storages: &[Storage],
    sandbox: &Arc<Mutex<Sandbox>>,
    cid: &Option<String>,
    is_pod_sandbox: bool,
    hardened: bool,
    acquired: &mut StorageBatch,
) -> Result<Vec<String>> {
    let mut mount_list = Vec::new();
    let mut processed_mount_points = HashSet::new();

    for storage in storages {
        let existing_backing: HashSet<String> = if is_multi_layer_storage(storage) {
            sandbox.lock().await.storages.keys().cloned().collect()
        } else {
            HashSet::new()
        };
        // Try multi-layer storage handling first
        if let Some(result) = handle_multi_layer_storage(
            logger,
            storage,
            storages,
            sandbox,
            cid,
            &processed_mount_points,
        )
        .await?
        {
            acquired.record_backing_mounts(&result, &existing_backing);
            // Register all processed mount points
            for mp in &result.processed_mount_points {
                processed_mount_points.insert(mp.clone());
            }

            // Add sandbox storage for each mount point in the group.
            // Derive the shared flag from the matching storage in the
            // group rather than assuming all members share the trigger's
            // flag.
            for mp in &result.processed_mount_points {
                let shared = storages
                    .iter()
                    .find(|s| s.mount_point == *mp)
                    .map_or(storage.shared, |s| s.shared);
                let state = sandbox.lock().await.add_sandbox_storage(mp, shared).await?;

                // Only update device for the first occurrence
                if state.ref_count().await == 1 {
                    update_storage_device(sandbox, mp, result.device.clone(), logger).await?;
                }
                acquired.push(mp.clone());
            }

            // Add the primary mount point to the list first, followed by
            // the temporary backing mounts (upper, lower-*).  Cleanup
            // iterates in order, so the overlay target is unmounted before
            // the mounts it depends on.
            mount_list.extend(result.processed_mount_points.clone());
            mount_list.extend(result.temp_mount_points);
            mount_list.extend(result.verity_devices.clone());

            continue;
        }

        // Skip if already processed as part of multi-layer group
        if processed_mount_points.contains(&storage.mount_point) {
            continue;
        }

        // Standard storage handling
        let path = storage.mount_point.clone();
        // Wait before reserving storage so cancellation cannot leave a placeholder.
        let _setup_lock = lock_storage_target(&path).await?;
        sandbox.lock().await.retry_storage_cleanup(&path)?;
        if hardened {
            if let Some(state) = sandbox.lock().await.storages.get(&path) {
                let required = storage.driver == kata_types::device::DRIVER_NVDIMM_TYPE;
                match state.path().filter(|path| !path.is_empty()) {
                    Some(mounted) => block_handler::validate_pmem_mount(
                        storage,
                        mounted,
                        required,
                        hardened,
                        Path::new("/sys"),
                    )?,
                    None if required => {
                        return Err(anyhow!("reused pmem storage has no mount path"))
                    }
                    None => {}
                }
            }
        }
        let state = sandbox
            .lock()
            .await
            .add_sandbox_storage(&path, storage.shared)
            .await?;
        if state.ref_count().await > 1 {
            acquired.push(path.clone());
            mount_list.push(path.clone());
            // The device already exists.
            continue;
        }

        // Create device using handler
        let device = if let Some(handler) = STORAGE_HANDLERS.handler(&storage.driver) {
            let logger =
                logger.new(o!("subsystem" => "storage", "storage-type" => storage.driver.clone()));
            let mut ctx = StorageContext {
                cid,
                is_pod_sandbox,
                logger: &logger,
                sandbox,
            };
            handler.create_device(storage.clone(), &mut ctx).await
        } else {
            Err(anyhow!(
                "Failed to find the storage handler {}",
                storage.driver
            ))
        };

        match device {
            Ok(device) => {
                update_storage_device(sandbox, &path, device.clone(), logger).await?;
                acquired.push(path.clone());
                mount_list.push(path.clone());
            }
            Err(e) => {
                error!(logger, "failed to create device for storage"; "error" => ?e);
                if let Err(e) = sandbox.lock().await.remove_sandbox_storage(&path).await {
                    warn!(logger, "failed to remove dummy sandbox storage"; "error" => ?e);
                }
                return Err(e);
            }
        }
    }

    Ok(mount_list)
}

pub(crate) fn new_device(path: String) -> Result<Arc<dyn StorageDevice>> {
    let device = StorageDeviceGeneric::new(path);
    Ok(Arc::new(device))
}

#[instrument]
pub(crate) async fn common_storage_handler(
    ctx: &StorageContext<'_>,
    storage: &Storage,
) -> Result<Arc<dyn StorageDevice>> {
    let claim = reserve_storage_source(&storage.source, ctx.sandbox, ctx.logger).await?;
    let device = common_storage_handler_with_hardening(
        ctx.logger,
        storage,
        crate::AGENT_CONFIG.guest_device_hardening,
    )?;
    Ok(device_claims::protect(device, claim))
}

pub(super) async fn reserve_storage_source(
    source: &str,
    sandbox: &Arc<Mutex<Sandbox>>,
    logger: &Logger,
) -> Result<Option<device_claims::BlockDeviceClaim>> {
    if !crate::AGENT_CONFIG.guest_device_hardening {
        return Ok(None);
    }
    let metadata = match fs::metadata(source) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error).context("inspect storage source"),
    };
    if !metadata.file_type().is_block_device() {
        return Ok(None);
    }
    reserve_block_storage(
        &format!(
            "{}:{}",
            nix::sys::stat::major(metadata.rdev()),
            nix::sys::stat::minor(metadata.rdev())
        ),
        sandbox,
        logger,
    )
    .await
}

async fn reserve_block_storage(
    number: &str,
    sandbox: &Arc<Mutex<Sandbox>>,
    logger: &Logger,
) -> Result<Option<device_claims::BlockDeviceClaim>> {
    if !crate::AGENT_CONFIG.guest_device_hardening {
        return Ok(None);
    }
    sandbox
        .lock()
        .await
        .block_devices
        .storage(number, Path::new("/sys"), logger)
        .map(Some)
}

fn common_storage_handler_with_hardening(
    logger: &Logger,
    storage: &Storage,
    hardened: bool,
) -> Result<Arc<dyn StorageDevice>> {
    let pmem = block_handler::validate_pmem_source(storage, hardened)?;
    let mount = mount_storage(logger, storage)?;
    if hardened {
        block_handler::validate_pmem_mount(
            storage,
            &storage.mount_point,
            pmem,
            hardened,
            Path::new("/sys"),
        )?;
    }
    set_ownership(logger, storage)?;
    Ok(finish_mount_device(storage.mount_point.clone(), mount))
}

#[derive(Debug)]
struct MountCleanup {
    path: Option<String>,
    recursive: bool,
    complete: std::sync::atomic::AtomicBool,
}

impl MountCleanup {
    fn run(&self) -> Result<()> {
        use std::sync::atomic::Ordering;
        if self.complete.load(Ordering::Acquire) {
            return Ok(());
        }
        if let Some(path) = &self.path {
            if self.recursive {
                detach_recursive_mount(path)?;
            } else {
                remove_mounts(std::slice::from_ref(path))?;
            }
        }
        self.complete.store(true, Ordering::Release);
        Ok(())
    }
}

fn finish_mount_device(
    path: String,
    mount: scopeguard::ScopeGuard<MountCleanup, impl FnOnce(MountCleanup)>,
) -> Arc<dyn StorageDevice> {
    Arc::new(StorageDeviceGeneric {
        path: Some(path),
        mount_cleanup: Some(scopeguard::ScopeGuard::into_inner(mount)),
    })
}

fn mount_rollback_guard(
    logger: &Logger,
    path: Option<String>,
    flags: MsFlags,
) -> scopeguard::ScopeGuard<MountCleanup, impl FnOnce(MountCleanup)> {
    let logger = logger.clone();
    scopeguard::guard(
        MountCleanup {
            path,
            recursive: flags.contains(MsFlags::MS_BIND | MsFlags::MS_REC),
            complete: std::sync::atomic::AtomicBool::new(false),
        },
        move |cleanup| {
            if let Err(e) = cleanup.run() {
                error!(logger, "failed to roll back storage mount";
                    "mount-point" => ?cleanup.path, "error" => ?e);
            }
        },
    )
}

pub(crate) fn detach_recursive_mount(path: &str) -> Result<()> {
    nix::mount::mount(
        None::<&str>,
        path,
        None::<&str>,
        MsFlags::MS_PRIVATE | MsFlags::MS_REC,
        None::<&str>,
    )
    .and_then(|_| nix::mount::umount2(path, nix::mount::MntFlags::MNT_DETACH))
    .context("failed to detach recursive bind mount")
}

fn split_lowerdirs(lowerdirs: &str) -> Vec<String> {
    let mut dirs = vec![String::new()];
    let mut chars = lowerdirs.chars().peekable();

    while let Some(ch) = chars.next() {
        if ch == '\\' {
            if let Some(next @ (':' | '\\')) = chars.peek().copied() {
                dirs.last_mut().unwrap().push(next);
                chars.next();
                continue;
            }
        } else if ch == ':' {
            dirs.push(String::new());
            continue;
        }
        dirs.last_mut().unwrap().push(ch);
    }

    dirs
}

fn mount_overlay_new_api(storage: &Storage) -> Result<()> {
    let fs_fd = fsopen("overlay", FsOpenFlags::FSOPEN_CLOEXEC)?;
    let mut flags = MsFlags::empty();

    for option in &storage.options {
        if let Some(lowerdirs) = option.strip_prefix("lowerdir=") {
            for lowerdir in split_lowerdirs(lowerdirs) {
                fsconfig_set_string(fs_fd.as_fd(), "lowerdir+", lowerdir)?;
            }
        } else if !option.contains('=') {
            if let Some(next) = parse_mount_flags(flags, option) {
                flags = next;
            } else {
                fsconfig_set_flag(fs_fd.as_fd(), option)?;
            }
        } else if let Some((key, value)) = option.split_once('=') {
            fsconfig_set_string(fs_fd.as_fd(), key, value)?;
        }
    }

    let mut attrs = MountAttrFlags::empty();
    if flags.contains(MsFlags::MS_RDONLY) {
        attrs.insert(MountAttrFlags::MOUNT_ATTR_RDONLY);
    }
    if flags.contains(MsFlags::MS_NOSUID) {
        attrs.insert(MountAttrFlags::MOUNT_ATTR_NOSUID);
    }
    if flags.contains(MsFlags::MS_NODEV) {
        attrs.insert(MountAttrFlags::MOUNT_ATTR_NODEV);
    }
    if flags.contains(MsFlags::MS_NOEXEC) {
        attrs.insert(MountAttrFlags::MOUNT_ATTR_NOEXEC);
    }
    if flags.contains(MsFlags::MS_NODIRATIME) {
        attrs.insert(MountAttrFlags::MOUNT_ATTR_NODIRATIME);
    }
    if flags.contains(MsFlags::MS_STRICTATIME) {
        attrs.insert(MountAttrFlags::MOUNT_ATTR_STRICTATIME);
    } else if flags.contains(MsFlags::MS_NOATIME) {
        attrs.insert(MountAttrFlags::MOUNT_ATTR_NOATIME);
    } else if flags.contains(MsFlags::MS_RELATIME) {
        attrs.insert(MountAttrFlags::MOUNT_ATTR_RELATIME);
    }

    fsconfig_create(fs_fd.as_fd())?;
    let mount_fd = fsmount(fs_fd.as_fd(), FsMountFlags::FSMOUNT_CLOEXEC, attrs)?;
    move_mount(
        mount_fd.as_fd(),
        "",
        CWD,
        storage.mount_point.as_str(),
        MoveMountFlags::MOVE_MOUNT_F_EMPTY_PATH,
    )?;
    Ok(())
}

pub(crate) fn storage_target_key(path: &str) -> Result<String> {
    let absolute_path = std::path::absolute(path).context("Could not resolve mountpoint")?;
    let path =
        safe_path::scoped_join("/", absolute_path).context("Could not resolve mountpoint")?;
    Ok(path
        .to_str()
        .context("mountpoint is not valid UTF-8")?
        .to_owned())
}

pub(crate) async fn lock_storage_target(path: &str) -> Result<OwnedMutexGuard<()>> {
    let canonical_path = PathBuf::from(storage_target_key(path)?);
    let lock = {
        let mut locks = STORAGE_MOUNT_LOCKS
            .lock()
            .map_err(|e| anyhow!("storage mount lock registry poisoned: {}", e))?;
        locks.retain(|_, lock| lock.strong_count() != 0);
        let lock = locks
            .get(&canonical_path)
            .and_then(Weak::upgrade)
            .unwrap_or_else(|| Arc::new(Mutex::new(())));
        locks.insert(canonical_path, Arc::downgrade(&lock));
        lock
    };
    Ok(lock.lock_owned().await)
}

// mount_storage performs the mount described by the storage structure.
#[instrument]
fn mount_storage(
    logger: &Logger,
    storage: &Storage,
) -> Result<scopeguard::ScopeGuard<MountCleanup, impl FnOnce(MountCleanup)>> {
    let logger = logger.new(o!("subsystem" => "mount"));

    // There's a special mechanism to create mountpoint from a `sharedfs` instance before
    // starting the kata-agent. Check for such cases.
    if storage.source == KATA_SHAREDFS_GUEST_PREMOUNT_TAG && is_mounted(&storage.mount_point)? {
        warn!(
            logger,
            "{} already mounted on {}, ignoring...",
            KATA_SHAREDFS_GUEST_PREMOUNT_TAG,
            &storage.mount_point
        );
        return Ok(mount_rollback_guard(&logger, None, MsFlags::empty()));
    }

    let mount_path = Path::new(&storage.mount_point);
    let src_path = Path::new(&storage.source);
    create_mount_destination(src_path, mount_path, "", &storage.fstype)
        .context("Could not create mountpoint")?;

    let mount_options = parse_mount_options(&storage.options);
    if storage.fstype == "overlay"
        && matches!(&mount_options, Err(MountError::MountOptionTooBig))
        && storage.options.iter().any(|option| {
            option
                .strip_prefix("lowerdir=")
                .is_some_and(|lowerdirs| split_lowerdirs(lowerdirs).len() > 1)
        })
    {
        mount_overlay_new_api(storage).context("failed to mount overlay with new mount API")?;
        return Ok(mount_rollback_guard(
            &logger,
            Some(storage.mount_point.clone()),
            MsFlags::empty(),
        ));
    }

    let (flags, options) = mount_options?;
    // Remount and bind operations take precedence over propagation changes.
    let propagation_only = flags.intersects(
        MsFlags::MS_SHARED | MsFlags::MS_PRIVATE | MsFlags::MS_SLAVE | MsFlags::MS_UNBINDABLE,
    ) && !flags.intersects(MsFlags::MS_REMOUNT | MsFlags::MS_BIND);
    info!(logger, "mounting storage";
        "mount-source" => src_path.display(),
        "mount-destination" => mount_path.display(),
        "mount-fstype"  => storage.fstype.as_str(),
        "mount-options" => options.as_str(),
    );

    let mount_result = baremount_with_result(
        src_path,
        mount_path,
        storage.fstype.as_str(),
        flags,
        options.as_str(),
        &logger,
    )?;
    Ok(mount_rollback_guard(
        &logger,
        (mount_result == MountResult::Mounted
            && !flags.contains(MsFlags::MS_REMOUNT)
            && !propagation_only)
            .then(|| storage.mount_point.clone()),
        flags,
    ))
}

#[instrument]
pub(crate) fn parse_options(option_list: &[String]) -> HashMap<String, String> {
    let mut options = HashMap::new();
    for opt in option_list {
        let fields: Vec<&str> = opt.split('=').collect();
        if fields.len() == 2 {
            options.insert(fields[0].to_string(), fields[1].to_string());
        }
    }
    options
}

#[instrument]
pub fn set_ownership(logger: &Logger, storage: &Storage) -> Result<()> {
    let logger = logger.new(o!("subsystem" => "mount", "fn" => "set_ownership"));

    // If fsGroup is not set, skip performing ownership change
    if storage.fs_group.is_none() {
        return Ok(());
    }

    let fs_group = storage.fs_group();
    let read_only = storage.options.contains(&String::from("ro"));
    let mount_path = Path::new(&storage.mount_point);
    let metadata = mount_path.metadata().inspect_err(|err| {
        error!(logger, "failed to obtain metadata for mount path";
            "mount-path" => mount_path.to_str(),
            "error" => err.to_string(),
        )
    })?;

    if fs_group.group_change_policy == FSGroupChangePolicy::OnRootMismatch.into()
        && metadata.gid() == fs_group.group_id
    {
        let mut mask = if read_only { RO_MASK } else { RW_MASK };
        mask |= EXEC_MASK;

        // With fsGroup change policy to OnRootMismatch, if the current
        // gid of the mount path root directory matches the desired gid
        // and the current permission of mount path root directory is correct,
        // then ownership change will be skipped.
        let current_mode = metadata.permissions().mode();
        if (mask & current_mode == mask) && (current_mode & MODE_SETGID != 0) {
            info!(logger, "skipping ownership change for volume";
                "mount-path" => mount_path.to_str(),
                "fs-group" => fs_group.group_id.to_string(),
            );
            return Ok(());
        }
    }

    info!(logger, "performing recursive ownership change";
        "mount-path" => mount_path.to_str(),
        "fs-group" => fs_group.group_id.to_string(),
    );
    recursive_ownership_change(
        mount_path,
        None,
        Some(Gid::from_raw(fs_group.group_id)),
        read_only,
    )
}

#[instrument]
pub fn recursive_ownership_change(
    path: &Path,
    uid: Option<Uid>,
    gid: Option<Gid>,
    read_only: bool,
) -> Result<()> {
    let mut mask = if read_only { RO_MASK } else { RW_MASK };
    if path.is_dir() {
        for entry in fs::read_dir(path)? {
            recursive_ownership_change(entry?.path().as_path(), uid, gid, read_only)?;
        }
        mask |= EXEC_MASK;
        mask |= MODE_SETGID;
    }

    // We do not want to change the permission of the underlying file
    // using symlink. Hence we skip symlinks from recursive ownership
    // and permission changes.
    if path.is_symlink() {
        return Ok(());
    }

    nix::unistd::chown(path, uid, gid)?;

    if gid.is_some() {
        let metadata = path.metadata()?;
        let mut permission = metadata.permissions();
        let target_mode = metadata.mode() | mask;
        permission.set_mode(target_mode);
        fs::set_permissions(path, permission)?;
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mount::baremount;
    use anyhow::Error;
    use nix::mount::MsFlags;
    use protocols::agent::FSGroup;
    use std::fs::File;
    use tempfile::{tempdir, Builder};
    use test_utils::{
        skip_if_not_root, skip_loop_by_user, skip_loop_if_not_root, skip_loop_if_root, TestUserType,
    };

    pub(super) fn run_in_mount_namespace(test_name: &str) -> bool {
        if std::env::var("KATA_PMEM_TEST_PROCESS").as_deref() != Ok(test_name) {
            use std::os::unix::process::CommandExt;
            let mut command = std::process::Command::new(std::env::current_exe().unwrap());
            command
                .args(["--exact", test_name, "--nocapture"])
                .env("KATA_PMEM_TEST_PROCESS", test_name);
            // SAFETY: only namespace syscalls run after fork. Isolate before
            // exec so /proc/mounts and test threads share the same namespace.
            unsafe {
                command.pre_exec(|| {
                    nix::sched::unshare(nix::sched::CloneFlags::CLONE_NEWNS)?;
                    nix::mount::mount(
                        None::<&str>,
                        "/",
                        None::<&str>,
                        MsFlags::MS_REC | MsFlags::MS_PRIVATE,
                        None::<&str>,
                    )?;
                    Ok(())
                });
            }
            let status = command.status().unwrap();
            assert!(status.success());
            return true;
        }
        false
    }

    #[tokio::test]
    async fn hardened_pmem_reuse_checks_options_and_actual_mount() {
        skip_if_not_root!();
        if run_in_mount_namespace(
            "storage::tests::hardened_pmem_reuse_checks_options_and_actual_mount",
        ) {
            return;
        }
        let logger = slog::Logger::root(slog::Discard, o!());
        let sandbox = Arc::new(Mutex::new(Sandbox::new(&logger).unwrap()));
        let root = tempdir().unwrap();
        let path = root.path().to_str().unwrap();
        let mut storage = Storage {
            driver: kata_types::device::DRIVER_NVDIMM_TYPE.into(),
            mount_point: path.into(),
            options: vec!["ro".into()],
            shared: true,
            ..Default::default()
        };
        let state = sandbox
            .lock()
            .await
            .add_sandbox_storage(path, true)
            .await
            .unwrap();
        assert!(sandbox
            .lock()
            .await
            .update_sandbox_storage(path, new_device(path.into()).unwrap())
            .is_ok());

        for options in [vec![], vec!["ro".into(), "rw".into()]] {
            storage.options = options;
            let error = add_storages_with_hardening(
                logger.clone(),
                vec![storage.clone()],
                &sandbox,
                None,
                false,
                true,
            )
            .await
            .unwrap_err();
            assert!(error.to_string().contains("pmem storage must"));
            assert_eq!(state.ref_count().await, 1);
        }
        storage.options = vec!["ro".into()];
        let earlier = tempdir().unwrap();
        let earlier_path = earlier.path().to_str().unwrap();
        let earlier_state = sandbox
            .lock()
            .await
            .add_sandbox_storage(earlier_path, false)
            .await
            .unwrap();
        assert!(sandbox
            .lock()
            .await
            .update_sandbox_storage(earlier_path, new_device(earlier_path.into()).unwrap())
            .is_ok());
        let earlier_storage = Storage {
            driver: "local".into(),
            mount_point: earlier_path.into(),
            ..Default::default()
        };
        for _ in 0..2 {
            assert!(add_storages_with_hardening(
                logger.clone(),
                vec![earlier_storage.clone(), storage.clone()],
                &sandbox,
                None,
                false,
                true
            )
            .await
            .is_err());
            assert_eq!(earlier_state.ref_count().await, 1);
            assert_eq!(state.ref_count().await, 1);
        }
        assert!(add_storages_with_hardening(
            logger.clone(),
            vec![storage.clone()],
            &sandbox,
            None,
            false,
            true
        )
        .await
        .is_err());
        assert_eq!(state.ref_count().await, 1);

        nix::mount::mount(
            Some("tmpfs"),
            root.path(),
            Some("tmpfs"),
            MsFlags::empty(),
            None::<&str>,
        )
        .unwrap();
        assert!(add_storages_with_hardening(
            logger.clone(),
            vec![storage.clone()],
            &sandbox,
            None,
            false,
            true
        )
        .await
        .is_err());
        assert_eq!(state.ref_count().await, 1);
        add_storages_with_hardening(
            logger.clone(),
            vec![storage.clone()],
            &sandbox,
            None,
            false,
            false,
        )
        .await
        .unwrap();
        assert_eq!(state.ref_count().await, 2);

        nix::mount::mount(
            None::<&str>,
            root.path(),
            None::<&str>,
            MsFlags::MS_REMOUNT | MsFlags::MS_RDONLY,
            None::<&str>,
        )
        .unwrap();
        assert_eq!(
            add_storages_with_hardening(logger, vec![storage.clone()], &sandbox, None, false, true)
                .await
                .unwrap(),
            vec![path]
        );
        assert_eq!(state.ref_count().await, 3);
        nix::mount::umount2(root.path(), nix::mount::MntFlags::MNT_DETACH).unwrap();

        let acquired = tempdir().unwrap();
        let acquired_path = acquired.path().join("mount");
        let acquired_storage = Storage {
            driver: "local".into(),
            mount_point: acquired_path.to_str().unwrap().into(),
            ..Default::default()
        };
        // A newly acquired local storage reference must also disappear on failure.
        storage.mount_point = "/missing-pmem-mount".into();
        sandbox
            .lock()
            .await
            .add_sandbox_storage(&storage.mount_point, false)
            .await
            .unwrap();
        let error = add_storages_with_hardening(
            slog::Logger::root(slog::Discard, o!()),
            vec![acquired_storage.clone(), storage],
            &sandbox,
            None,
            false,
            true,
        )
        .await
        .unwrap_err();
        assert!(error
            .to_string()
            .contains("reused pmem storage has no mount path"));
        assert!(
            acquired_path.is_dir(),
            "the earlier local handler must have run"
        );
        assert!(!sandbox
            .lock()
            .await
            .storages
            .contains_key(&acquired_storage.mount_point));
    }

    #[test]
    fn pmem_validation_keeps_mount_rollback_ownership() {
        skip_if_not_root!();
        let logger = slog::Logger::root(slog::Discard, o!());
        let root = tempdir().unwrap();
        let source = root.path().join("source");
        let target = root.path().join("target");
        fs::create_dir(&source).unwrap();
        let storage = Storage {
            driver: kata_types::device::DRIVER_NVDIMM_TYPE.into(),
            source: source.to_str().unwrap().into(),
            mount_point: target.to_str().unwrap().into(),
            fstype: "bind".into(),
            options: vec!["ro".into(), "bind".into()],
            ..Default::default()
        };
        for _ in 0..2 {
            let error = common_storage_handler_with_hardening(&logger, &storage, true)
                .err()
                .unwrap();
            assert!(
                error.to_string().contains("not mounted read-only"),
                "{:#}",
                error
            );
            assert!(!is_mounted(&storage.mount_point).unwrap());
        }

        nix::mount::mount(
            Some(&source),
            &target,
            None::<&str>,
            MsFlags::MS_BIND,
            None::<&str>,
        )
        .unwrap();
        let guard =
            mount_rollback_guard(&logger, Some(storage.mount_point.clone()), MsFlags::empty());
        assert!(common_storage_handler_with_hardening(&logger, &storage, true).is_err());
        assert!(
            is_mounted(&storage.mount_point).unwrap(),
            "pre-existing mount must survive"
        );
        drop(guard);
        assert!(!is_mounted(&storage.mount_point).unwrap());
    }

    #[tokio::test]
    async fn post_storage_device_validation_failure_rolls_back_the_batch() {
        skip_if_not_root!();
        if run_in_mount_namespace(
            "storage::tests::post_storage_device_validation_failure_rolls_back_the_batch",
        ) {
            return;
        }
        let logger = slog::Logger::root(slog::Discard, o!());
        let sandbox = Arc::new(Mutex::new(Sandbox::new(&logger).unwrap()));
        let root = tempdir().unwrap();
        let source = root.path().join("source");
        fs::create_dir(&source).unwrap();
        let target = root.path().join("target");
        let storage = Storage {
            driver: kata_types::device::DRIVER_VIRTIOFS_TYPE.into(),
            source: source.to_str().unwrap().into(),
            mount_point: target.to_str().unwrap().into(),
            fstype: "bind".into(),
            options: vec!["bind".into()],
            ..Default::default()
        };
        let device = oci_spec::runtime::LinuxDeviceBuilder::default()
            .path("/dev/unresolved-test-volume")
            .typ(oci_spec::runtime::LinuxDeviceType::B)
            .major(0i64)
            .minor(0i64)
            .build()
            .unwrap();
        let error = add_storages_validated(
            logger,
            vec![storage],
            &sandbox,
            Some("test-container".into()),
            false,
            true,
            &[device],
        )
        .await
        .unwrap_err();
        assert!(
            error.to_string().contains("/dev/unresolved-test-volume"),
            "{:#}",
            error
        );
        assert!(sandbox.lock().await.storages.is_empty());
        assert!(!is_mounted(target.to_str().unwrap()).unwrap());
        assert!(source.is_dir());
    }

    #[tokio::test]
    async fn batch_failure_preserves_recursive_mount_ownership() {
        skip_if_not_root!();
        if run_in_mount_namespace(
            "storage::tests::batch_failure_preserves_recursive_mount_ownership",
        ) {
            return;
        }
        let logger = slog::Logger::root(slog::Discard, o!());
        let sandbox = Arc::new(Mutex::new(Sandbox::new(&logger).unwrap()));
        let root = tempdir().unwrap();
        let source = root.path().join("source");
        let child = source.join("child");
        fs::create_dir_all(&child).unwrap();
        nix::mount::mount(
            Some("tmpfs"),
            &child,
            Some("tmpfs"),
            MsFlags::empty(),
            None::<&str>,
        )
        .unwrap();
        let target = root.path().join("target");
        let first = Storage {
            driver: kata_types::device::DRIVER_VIRTIOFS_TYPE.into(),
            source: source.to_str().unwrap().into(),
            mount_point: target.to_str().unwrap().into(),
            fstype: "bind".into(),
            options: vec!["rbind".into()],
            shared: true,
            ..Default::default()
        };
        let invalid = Storage {
            driver: "invalid-hardening-test-driver".into(),
            mount_point: root.path().join("invalid").to_str().unwrap().into(),
            ..Default::default()
        };
        for _ in 0..2 {
            let error = add_storages_with_hardening(
                logger.clone(),
                vec![first.clone(), invalid.clone()],
                &sandbox,
                None,
                false,
                false,
            )
            .await
            .unwrap_err();
            assert!(error.to_string().contains("invalid-hardening-test-driver"));
            assert!(!sandbox
                .lock()
                .await
                .storages
                .contains_key(&first.mount_point));
            assert!(!is_mounted(target.to_str().unwrap()).unwrap());
            assert!(!is_mounted(target.join("child").to_str().unwrap()).unwrap());
            assert!(is_mounted(child.to_str().unwrap()).unwrap());
        }
        fs::create_dir(&target).unwrap();
        nix::mount::mount(
            Some(&source),
            &target,
            None::<&str>,
            MsFlags::MS_BIND | MsFlags::MS_REC,
            None::<&str>,
        )
        .unwrap();
        let mount_id = || {
            fs::read_to_string("/proc/thread-self/mountinfo")
                .unwrap()
                .lines()
                .filter_map(|line| {
                    let fields: Vec<_> = line.split_whitespace().collect();
                    (kata_sys_util::mount::unescape_mount_field(fields[4])
                        == target.to_str().unwrap())
                    .then(|| fields[0].to_owned())
                })
                .next_back()
                .unwrap()
        };
        let original_mount_id = mount_id();
        add_storages_with_hardening(
            logger.clone(),
            vec![first.clone(), invalid.clone()],
            &sandbox,
            None,
            false,
            false,
        )
        .await
        .unwrap_err();
        assert!(!sandbox
            .lock()
            .await
            .storages
            .contains_key(&first.mount_point));
        assert!(is_mounted(target.to_str().unwrap()).unwrap());
        assert!(is_mounted(target.join("child").to_str().unwrap()).unwrap());
        assert_eq!(mount_id(), original_mount_id);
        nix::mount::umount2(&target, nix::mount::MntFlags::MNT_DETACH).unwrap();

        add_storages_with_hardening(
            logger.clone(),
            vec![first.clone()],
            &sandbox,
            None,
            false,
            false,
        )
        .await
        .unwrap();
        add_storages_with_hardening(
            logger,
            vec![first.clone(), invalid],
            &sandbox,
            None,
            false,
            false,
        )
        .await
        .unwrap_err();
        assert!(is_mounted(target.to_str().unwrap()).unwrap());
        assert_eq!(
            sandbox.lock().await.storages[&first.mount_point]
                .ref_count()
                .await,
            1
        );
        detach_recursive_mount(target.to_str().unwrap()).unwrap();
        nix::mount::umount(&child).unwrap();
    }

    #[tokio::test]
    async fn pmem_cleanup_tombstone_is_retried_before_mount_reuse_validation() {
        skip_if_not_root!();
        if run_in_mount_namespace(
            "storage::tests::pmem_cleanup_tombstone_is_retried_before_mount_reuse_validation",
        ) {
            return;
        }
        let logger = slog::Logger::root(slog::Discard, o!());
        let sandbox = Arc::new(Mutex::new(Sandbox::new(&logger).unwrap()));
        let root = tempdir().unwrap();
        let target = root.path().join("target");
        fs::create_dir(&target).unwrap();
        fs::write(target.join("underlying-file"), "keep").unwrap();
        let storage = Storage {
            driver: kata_types::device::DRIVER_NVDIMM_TYPE.into(),
            source: "/dev/null".into(),
            mount_point: target.to_str().unwrap().into(),
            fstype: "tmpfs".into(),
            options: vec!["ro".into()],
            ..Default::default()
        };
        let mounted = common_storage_handler_with_hardening(
            &logger,
            &Storage {
                source: "tmpfs".into(),
                fstype: "tmpfs".into(),
                ..storage.clone()
            },
            true,
        )
        .unwrap();
        {
            let mut state = sandbox.lock().await;
            // Exercise the NVDIMM handler with tmpfs rather than requiring pmem hardware.
            let mut event = crate::uevent::Uevent::default();
            event.subsystem = "block".into();
            event.devpath = format!("{}/test/block/null", crate::linux_abi::ACPI_DEV_PATH);
            event.devname = "null".into();
            state.uevent_map.insert(event.devpath.clone(), event);
            state
                .add_sandbox_storage(&storage.mount_point, false)
                .await
                .unwrap();
            assert!(state
                .update_sandbox_storage(&storage.mount_point, mounted)
                .is_ok());
            assert!(state
                .rollback_sandbox_storage(&storage.mount_point)
                .await
                .is_err());
        }
        let acquire = || {
            add_storages_with_hardening(
                logger.clone(),
                vec![storage.clone()],
                &sandbox,
                None,
                false,
                true,
            )
        };
        assert!(acquire()
            .await
            .unwrap_err()
            .to_string()
            .contains("pending storage cleanup"));
        fs::remove_file(target.join("underlying-file")).unwrap();
        acquire().await.unwrap();
        block_handler::validate_reused_pmem_mount(&storage.mount_point).unwrap();
        acquire().await.unwrap();
        let mut state = sandbox.lock().await;
        assert_eq!(state.storages[&storage.mount_point].ref_count().await, 2);
        state
            .remove_sandbox_storage(&storage.mount_point)
            .await
            .unwrap();
        state
            .remove_sandbox_storage(&storage.mount_point)
            .await
            .unwrap();
        assert!(state.storages.is_empty());
        assert!(!target.exists());
    }

    #[tokio::test]
    async fn failed_cleanup_cannot_reuse_an_unmounted_directory() {
        skip_if_not_root!();
        if run_in_mount_namespace(
            "storage::tests::failed_cleanup_cannot_reuse_an_unmounted_directory",
        ) {
            return;
        }
        let logger = slog::Logger::root(slog::Discard, o!());
        let mut sandbox = Sandbox::new(&logger).unwrap();
        let root = tempdir().unwrap();
        let source = root.path().join("source");
        let target = root.path().join("target");
        fs::create_dir(&source).unwrap();
        fs::create_dir(&target).unwrap();
        fs::write(target.join("underlying-file"), "not a mounted volume").unwrap();
        nix::mount::mount(
            Some(&source),
            &target,
            None::<&str>,
            MsFlags::MS_BIND,
            None::<&str>,
        )
        .unwrap();
        let path = target.to_str().unwrap();
        sandbox.add_sandbox_storage(path, false).await.unwrap();
        assert!(sandbox
            .update_sandbox_storage(path, new_device(path.into()).unwrap())
            .is_ok());
        assert!(sandbox.remove_sandbox_storage(path).await.is_err());
        assert!(!is_mounted(path).unwrap());
        let error = sandbox.add_sandbox_storage(path, false).await.unwrap_err();
        assert!(error.to_string().contains("pending storage cleanup"));
        assert_eq!(sandbox.storages[path].ref_count().await, 0);
        fs::remove_file(target.join("underlying-file")).unwrap();
        let fresh = sandbox.add_sandbox_storage(path, false).await.unwrap();
        assert_eq!(fresh.ref_count().await, 1);
        assert_eq!(fresh.path(), None);
    }

    #[tokio::test]
    async fn alias_references_retain_the_original_cleanup_strategy() {
        skip_if_not_root!();
        if run_in_mount_namespace(
            "storage::tests::alias_references_retain_the_original_cleanup_strategy",
        ) {
            return;
        }
        let logger = slog::Logger::root(slog::Discard, o!());
        let root = tempdir().unwrap();
        let source = root.path().join("source");
        fs::create_dir_all(source.join("child")).unwrap();
        nix::mount::mount(
            Some("tmpfs"),
            &source.join("child"),
            Some("tmpfs"),
            MsFlags::empty(),
            None::<&str>,
        )
        .unwrap();
        for adopted in [false, true] {
            let sandbox = Arc::new(Mutex::new(Sandbox::new(&logger).unwrap()));
            let target = root.path().join("target");
            let alias = root.path().join("./target");
            let storage = Storage {
                driver: kata_types::device::DRIVER_VIRTIOFS_TYPE.into(),
                source: source.to_str().unwrap().into(),
                mount_point: target.to_str().unwrap().into(),
                fstype: "bind".into(),
                options: vec!["rbind".into()],
                ..Default::default()
            };
            let mut first = StorageBatch::default();
            setup_storages(
                &logger,
                &[storage],
                &sandbox,
                &None,
                false,
                false,
                &mut first,
            )
            .await
            .unwrap();
            let mut state = sandbox.lock().await;
            state
                .add_sandbox_storage(alias.to_str().unwrap(), false)
                .await
                .unwrap();
            assert_eq!(state.storages.len(), 1);
            if adopted {
                state
                    .commit_sandbox_storage(alias.to_str().unwrap())
                    .unwrap();
            }
            drop(state);
            first.rollback(&logger, &sandbox).await;
            assert!(is_mounted(target.to_str().unwrap()).unwrap());
            sandbox
                .lock()
                .await
                .rollback_sandbox_storage(alias.to_str().unwrap())
                .await
                .unwrap();
            assert!(!is_mounted(target.to_str().unwrap()).unwrap());
            assert!(!is_mounted(target.join("child").to_str().unwrap()).unwrap());
            assert!(is_mounted(source.join("child").to_str().unwrap()).unwrap());
        }
        nix::mount::umount(&source.join("child")).unwrap();
    }

    #[test]
    fn owned_mount_cleanup_removes_empty_targets_but_preserves_borrowed_targets() {
        skip_if_not_root!();
        if run_in_mount_namespace(
            "storage::tests::owned_mount_cleanup_removes_empty_targets_but_preserves_borrowed_targets",
        ) {
            return;
        }
        let logger = slog::Logger::root(slog::Discard, o!());
        let root = tempdir().unwrap();
        let target = root.path().join("target");
        let storage = Storage {
            source: "tmpfs".into(),
            mount_point: target.to_str().unwrap().into(),
            fstype: "tmpfs".into(),
            ..Default::default()
        };
        let owned = common_storage_handler_with_hardening(&logger, &storage, false).unwrap();
        let borrowed = common_storage_handler_with_hardening(&logger, &storage, false).unwrap();
        borrowed.cleanup().unwrap();
        assert!(is_mounted(target.to_str().unwrap()).unwrap());
        owned.cleanup().unwrap();
        assert!(!target.exists());
        owned.cleanup().unwrap();
        fs::create_dir(&target).unwrap();
        fs::write(target.join("keep"), "underlying data").unwrap();
        let owned = common_storage_handler_with_hardening(&logger, &storage, false).unwrap();
        assert!(owned.cleanup().is_err());
        assert!(!is_mounted(target.to_str().unwrap()).unwrap());
        assert!(target.join("keep").exists());
        fs::remove_file(target.join("keep")).unwrap();
        owned.cleanup().unwrap();
        assert!(!target.exists());
    }

    #[tokio::test]
    async fn oversized_overlay_options_reach_the_new_mount_api() {
        skip_if_not_root!();
        if run_in_mount_namespace(
            "storage::tests::oversized_overlay_options_reach_the_new_mount_api",
        ) {
            return;
        }
        let logger = slog::Logger::root(slog::Discard, o!());
        let root = tempdir().unwrap();
        let mut lowerdirs = Vec::new();
        let page_size = nix::unistd::sysconf(nix::unistd::SysconfVar::PAGE_SIZE)
            .unwrap()
            .unwrap() as usize;
        for n in 0..(page_size / 150 + 2) {
            let path = root.path().join(format!("{n}-{}", "x".repeat(150)));
            fs::create_dir(&path).unwrap();
            lowerdirs.push(path.to_str().unwrap().to_owned());
        }
        fs::write(Path::new(&lowerdirs[0]).join("marker"), "visible").unwrap();
        let storage = Storage {
            driver: kata_types::device::DRIVER_OVERLAYFS_TYPE.into(),
            source: "overlay".into(),
            mount_point: root.path().join("overlay").to_str().unwrap().into(),
            fstype: "overlay".into(),
            options: vec!["ro".into(), format!("lowerdir={}", lowerdirs.join(":"))],
            ..Default::default()
        };
        assert!(matches!(
            parse_mount_options(&storage.options),
            Err(MountError::MountOptionTooBig)
        ));
        let sandbox = Arc::new(Mutex::new(Sandbox::new(&logger).unwrap()));
        add_storages_with_hardening(logger, vec![storage.clone()], &sandbox, None, false, false)
            .await
            .unwrap();
        assert_eq!(
            fs::read_to_string(Path::new(&storage.mount_point).join("marker")).unwrap(),
            "visible"
        );
        sandbox
            .lock()
            .await
            .remove_sandbox_storage(&storage.mount_point)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn failed_shared_acquisitions_do_not_become_a_successful_cache() {
        let logger = slog::Logger::root(slog::Discard, o!());
        let mut sandbox = Sandbox::new(&logger).unwrap();
        let root = tempdir().unwrap();
        let path = root.path().to_str().unwrap();
        for adopted in [false, true] {
            sandbox.add_sandbox_storage(path, true).await.unwrap();
            assert!(sandbox
                .update_sandbox_storage(path, new_device("".into()).unwrap())
                .is_ok());
            sandbox.add_sandbox_storage(path, true).await.unwrap();
            assert!(!sandbox.rollback_sandbox_storage(path).await.unwrap());
            if adopted {
                sandbox.commit_sandbox_storage(path).unwrap();
            }
            assert_eq!(
                sandbox.rollback_sandbox_storage(path).await.unwrap(),
                !adopted
            );
            assert_eq!(sandbox.storages.contains_key(path), adopted);
        }
    }

    #[tokio::test]
    async fn batch_rollback_releases_overlay_before_all_backing_mounts() {
        struct RecordingDevice(String, Arc<std::sync::Mutex<Vec<String>>>);
        impl StorageDevice for RecordingDevice {
            fn path(&self) -> Option<&str> {
                Some(&self.0)
            }
            fn cleanup(&self) -> Result<()> {
                self.1.lock().unwrap().push(self.0.clone());
                Ok(())
            }
        }
        let logger = slog::Logger::root(slog::Discard, o!());
        let sandbox = Arc::new(Mutex::new(Sandbox::new(&logger).unwrap()));
        let root = tempdir().unwrap();
        let paths: Vec<String> = ["overlay", "upper", "lower", "base"]
            .iter()
            .map(|name| root.path().join(name).to_str().unwrap().to_owned())
            .collect();
        let cleaned = Arc::new(std::sync::Mutex::new(Vec::new()));
        for path in &paths {
            sandbox
                .lock()
                .await
                .add_sandbox_storage(path, false)
                .await
                .unwrap();
            assert!(sandbox
                .lock()
                .await
                .update_sandbox_storage(
                    path,
                    Arc::new(RecordingDevice(path.clone(), cleaned.clone()))
                )
                .is_ok());
        }
        let group = MultiLayerProcessResult {
            device: new_device(paths[0].clone()).unwrap(),
            processed_mount_points: vec![paths[0].clone()],
            temp_mount_points: paths[1..].to_vec(),
            verity_devices: Vec::new(),
        };
        let mut batch = StorageBatch::default();
        batch.record_backing_mounts(&group, &HashSet::new());
        batch.push(paths[0].clone());
        assert!(batch.rollback(&logger, &sandbox).await.is_empty());
        assert_eq!(*cleaned.lock().unwrap(), paths);
        assert!(sandbox.lock().await.storages.is_empty());
    }
    #[tokio::test]
    async fn test_failed_shared_storage_retry() {
        let logger = slog::Logger::root(slog::Discard, o!());
        for (driver, expected_error) in [
            ("missing-handler", "Failed to find the storage handler"),
            (
                kata_types::device::DRIVER_VIRTIOFS_TYPE,
                "need mount FS type",
            ),
        ] {
            let sandbox = Arc::new(Mutex::new(Sandbox::new(&logger).unwrap()));
            let root = tempdir().unwrap();
            let storage = Storage {
                driver: driver.to_string(),
                source: "tmpfs".to_string(),
                mount_point: root.path().join("mount").display().to_string(),
                shared: true,
                ..Default::default()
            };

            for _ in 0..2 {
                let error =
                    add_storages(logger.clone(), vec![storage.clone()], &sandbox, None, false)
                        .await
                        .unwrap_err();
                assert!(error.to_string().contains(expected_error), "{:#}", error);
                assert!(!sandbox
                    .lock()
                    .await
                    .storages
                    .contains_key(&storage.mount_point));
            }
        }
    }

    #[tokio::test]
    async fn test_shared_storage_mount_rollback_retry() {
        skip_if_not_root!();

        let logger = slog::Logger::root(slog::Discard, o!());
        let sandbox = Arc::new(Mutex::new(Sandbox::new(&logger).unwrap()));
        let root = tempdir().unwrap();
        let storage = Storage {
            driver: kata_types::device::DRIVER_VIRTIOFS_TYPE.to_string(),
            source: "tmpfs".to_string(),
            fstype: "tmpfs".to_string(),
            mount_point: root.path().join("mount").to_str().unwrap().to_string(),
            options: vec!["ro".to_string()],
            fs_group: Some(FSGroup {
                group_id: 1234,
                ..Default::default()
            })
            .into(),
            shared: true,
            ..Default::default()
        };
        scopeguard::defer! {
            if is_mounted(&storage.mount_point).unwrap() {
                nix::mount::umount(Path::new(&storage.mount_point)).unwrap();
            }
        }

        let error = add_storages(logger.clone(), vec![storage.clone()], &sandbox, None, false)
            .await
            .unwrap_err();
        assert_eq!(
            error.downcast_ref::<nix::errno::Errno>(),
            Some(&nix::errno::Errno::EROFS)
        );
        assert!(!is_mounted(&storage.mount_point).unwrap());
        assert!(!sandbox
            .lock()
            .await
            .storages
            .contains_key(&storage.mount_point));

        let writable_storage = Storage {
            options: vec![],
            ..storage.clone()
        };
        let mounts = add_storages(
            logger.clone(),
            vec![writable_storage],
            &sandbox,
            None,
            false,
        )
        .await
        .unwrap();
        assert_eq!(mounts, vec![storage.mount_point.clone()]);
        assert!(is_mounted(&storage.mount_point).unwrap());
        assert_eq!(fs::metadata(&storage.mount_point).unwrap().gid(), 1234);

        assert!(!sandbox
            .lock()
            .await
            .remove_sandbox_storage(&storage.mount_point)
            .await
            .unwrap());
        assert!(is_mounted(&storage.mount_point).unwrap());
        let mounts = add_storages(logger, vec![storage.clone()], &sandbox, None, false)
            .await
            .unwrap();
        assert_eq!(mounts, vec![storage.mount_point.clone()]);
        assert!(is_mounted(&storage.mount_point).unwrap());
    }

    #[tokio::test]
    async fn test_storage_mount_rollback_on_ownership_error() {
        skip_if_not_root!();

        let logger = slog::Logger::root(slog::Discard, o!());
        let root = tempdir().unwrap();
        let mount_point = root.path().join("mount");
        let storage = Storage {
            source: "tmpfs".to_string(),
            fstype: "tmpfs".to_string(),
            mount_point: mount_point.to_str().unwrap().to_string(),
            options: vec!["ro".to_string()],
            fs_group: Some(FSGroup {
                group_id: 1234,
                ..Default::default()
            })
            .into(),
            ..Default::default()
        };
        scopeguard::defer! {
            if is_mounted(&storage.mount_point).unwrap() {
                nix::mount::umount(&mount_point).unwrap();
            }
        }

        let error = common_storage_handler_with_hardening(
            &logger,
            &storage,
            crate::AGENT_CONFIG.guest_device_hardening,
        )
        .err()
        .unwrap();
        assert_eq!(
            error.downcast_ref::<nix::errno::Errno>(),
            Some(&nix::errno::Errno::EROFS)
        );
        assert!(!is_mounted(&storage.mount_point).unwrap());

        nix::mount::mount(
            Some("tmpfs"),
            &mount_point,
            Some("tmpfs"),
            MsFlags::MS_RDONLY,
            None::<&str>,
        )
        .unwrap();
        for (source, options) in [
            ("tmpfs", vec!["ro".to_string()]),
            (KATA_SHAREDFS_GUEST_PREMOUNT_TAG, vec!["ro".to_string()]),
            ("tmpfs", vec!["ro".to_string(), "remount".to_string()]),
        ] {
            let storage = Storage {
                source: source.to_string(),
                options,
                ..storage.clone()
            };
            let error = common_storage_handler_with_hardening(
                &logger,
                &storage,
                crate::AGENT_CONFIG.guest_device_hardening,
            )
            .err()
            .unwrap();
            assert_eq!(
                error.downcast_ref::<nix::errno::Errno>(),
                Some(&nix::errno::Errno::EROFS)
            );
            assert!(is_mounted(&storage.mount_point).unwrap());
        }

        for option in [
            "private",
            "rprivate",
            "shared",
            "rshared",
            "slave",
            "rslave",
            "unbindable",
            "runbindable",
        ] {
            let storage = Storage {
                source: "none".to_string(),
                fstype: "none".to_string(),
                options: vec![option.to_string()],
                ..storage.clone()
            };
            let error = common_storage_handler_with_hardening(
                &logger,
                &storage,
                crate::AGENT_CONFIG.guest_device_hardening,
            )
            .err()
            .unwrap();
            assert_eq!(
                error.downcast_ref::<nix::errno::Errno>(),
                Some(&nix::errno::Errno::EROFS),
                "{option}: {error:#}"
            );
            assert!(is_mounted(&storage.mount_point).unwrap(), "{}", option);
        }
    }

    #[tokio::test]
    async fn test_storage_mount_rollback_on_bind_with_propagation() {
        skip_if_not_root!();

        let logger = slog::Logger::root(slog::Discard, o!());
        let root = tempdir().unwrap();
        let source = root.path().join("source");
        let mount_point = root.path().join("mount");
        fs::create_dir(&source).unwrap();
        nix::mount::mount(
            Some("tmpfs"),
            &source,
            Some("tmpfs"),
            MsFlags::MS_RDONLY,
            None::<&str>,
        )
        .unwrap();
        scopeguard::defer! {
            if is_mounted(mount_point.to_str().unwrap()).unwrap() {
                nix::mount::umount(&mount_point).unwrap();
            }
            nix::mount::umount(&source).unwrap();
        }

        for (bind, propagation) in [("bind", "private"), ("rbind", "rshared")] {
            let storage = Storage {
                source: source.to_str().unwrap().to_string(),
                fstype: "none".to_string(),
                mount_point: mount_point.to_str().unwrap().to_string(),
                options: vec![bind.to_string(), propagation.to_string()],
                fs_group: Some(FSGroup {
                    group_id: 1234,
                    ..Default::default()
                })
                .into(),
                ..Default::default()
            };
            let error = common_storage_handler_with_hardening(
                &logger,
                &storage,
                crate::AGENT_CONFIG.guest_device_hardening,
            )
            .err()
            .unwrap();
            assert_eq!(
                error.downcast_ref::<nix::errno::Errno>(),
                Some(&nix::errno::Errno::EROFS),
                "{bind},{propagation}: {error:#}"
            );
            assert!(!is_mounted(&storage.mount_point).unwrap());
            assert!(is_mounted(source.to_str().unwrap()).unwrap());
        }
    }

    #[rstest::rstest]
    #[case::private(false)]
    #[case::shared(true)]
    #[tokio::test]
    async fn test_storage_mount_rollback_recursive_bind_tree(#[case] shared: bool) {
        skip_if_not_root!();

        let logger = slog::Logger::root(slog::Discard, o!());
        let root = tempdir().unwrap();
        let source = root.path().join("source");
        let mount_point = root.path().join("mount");
        fs::create_dir(&source).unwrap();
        nix::mount::mount(
            Some("tmpfs"),
            &source,
            Some("tmpfs"),
            MsFlags::empty(),
            None::<&str>,
        )
        .unwrap();
        scopeguard::defer! {
            if is_mounted(mount_point.to_str().unwrap()).unwrap() {
                nix::mount::mount(
                    None::<&str>,
                    &mount_point,
                    None::<&str>,
                    MsFlags::MS_PRIVATE | MsFlags::MS_REC,
                    None::<&str>,
                ).unwrap();
                nix::mount::umount2(&mount_point, nix::mount::MntFlags::MNT_DETACH).unwrap();
            }
            nix::mount::umount2(&source, nix::mount::MntFlags::MNT_DETACH).unwrap();
        }

        for relative in ["child", "child/grandchild"] {
            let child = source.join(relative);
            fs::create_dir(&child).unwrap();
            nix::mount::mount(
                Some("tmpfs"),
                &child,
                Some("tmpfs"),
                MsFlags::empty(),
                None::<&str>,
            )
            .unwrap();
        }
        for relative in ["child/grandchild", "child", ""] {
            nix::mount::mount(
                None::<&str>,
                &source.join(relative),
                None::<&str>,
                MsFlags::MS_REMOUNT | MsFlags::MS_RDONLY,
                None::<&str>,
            )
            .unwrap();
        }
        let propagation = if shared {
            MsFlags::MS_SHARED
        } else {
            MsFlags::MS_PRIVATE
        };
        nix::mount::mount(
            None::<&str>,
            &source,
            None::<&str>,
            propagation | MsFlags::MS_REC,
            None::<&str>,
        )
        .unwrap();

        let storage = Storage {
            source: source.display().to_string(),
            fstype: "tmpfs".to_string(),
            mount_point: mount_point.display().to_string(),
            options: vec!["rbind".to_string()],
            fs_group: Some(FSGroup {
                group_id: 1234,
                ..Default::default()
            })
            .into(),
            ..Default::default()
        };
        for _ in 0..2 {
            let error = common_storage_handler_with_hardening(
                &logger,
                &storage,
                crate::AGENT_CONFIG.guest_device_hardening,
            )
            .err()
            .unwrap();
            assert_eq!(
                error.downcast_ref::<nix::errno::Errno>(),
                Some(&nix::errno::Errno::EROFS),
                "{error:#}"
            );
            for relative in ["", "child", "child/grandchild"] {
                assert!(!is_mounted(mount_point.join(relative).to_str().unwrap()).unwrap());
                assert!(is_mounted(source.join(relative).to_str().unwrap()).unwrap());
            }
        }

        let without_ownership = Storage {
            fs_group: None.into(),
            ..storage.clone()
        };
        common_storage_handler_with_hardening(
            &logger,
            &without_ownership,
            crate::AGENT_CONFIG.guest_device_hardening,
        )
        .unwrap();
        let error = common_storage_handler_with_hardening(
            &logger,
            &storage,
            crate::AGENT_CONFIG.guest_device_hardening,
        )
        .err()
        .unwrap();
        assert_eq!(
            error.downcast_ref::<nix::errno::Errno>(),
            Some(&nix::errno::Errno::EROFS)
        );
        for relative in ["", "child", "child/grandchild"] {
            assert!(is_mounted(mount_point.join(relative).to_str().unwrap()).unwrap());
            assert!(is_mounted(source.join(relative).to_str().unwrap()).unwrap());
        }
    }

    #[rstest::rstest]
    #[case::ownership(false, true, false, false)]
    #[case::ephemeral_fsgid(true, true, false, false)]
    #[case::independent_target(false, false, false, false)]
    #[case::cancelled_waiter(false, true, true, false)]
    #[case::cancelled_symlink_waiter(false, true, true, true)]
    #[tokio::test]
    async fn test_storage_mount_rollback_with_concurrent_alias_setup(
        #[case] ephemeral: bool,
        #[case] aliased: bool,
        #[case] cancel_waiter: bool,
        #[case] symlink: bool,
    ) {
        struct PauseOwnership {
            ready: std::sync::mpsc::Sender<()>,
            resume: std::sync::Mutex<std::sync::mpsc::Receiver<()>>,
        }

        impl slog::Drain for PauseOwnership {
            type Ok = ();
            type Err = slog::Never;

            fn log(
                &self,
                record: &slog::Record,
                _values: &slog::OwnedKVList,
            ) -> std::result::Result<(), slog::Never> {
                if record.msg().to_string() == "performing recursive ownership change" {
                    self.ready.send(()).unwrap();
                    self.resume
                        .lock()
                        .unwrap()
                        .recv_timeout(std::time::Duration::from_secs(10))
                        .unwrap();
                }
                Ok(())
            }
        }

        skip_if_not_root!();

        let logger = Logger::root(slog::Discard, o!());
        let sandbox = Arc::new(Mutex::new(Sandbox::new(&logger).unwrap()));
        let root = tempdir().unwrap();
        let mount_point = root.path().join("mount");
        let storage = Storage {
            driver: if ephemeral {
                kata_types::device::DRIVER_EPHEMERAL_TYPE
            } else {
                kata_types::device::DRIVER_VIRTIOFS_TYPE
            }
            .to_string(),
            source: "tmpfs".to_string(),
            fstype: "tmpfs".to_string(),
            mount_point: mount_point.to_str().unwrap().to_string(),
            options: vec![if ephemeral { "fsgid=invalid" } else { "ro" }.to_string()],
            fs_group: Some(FSGroup {
                group_id: 1234,
                ..Default::default()
            })
            .into(),
            shared: true,
            ..Default::default()
        };
        scopeguard::defer! {
            if is_mounted(&storage.mount_point).unwrap() {
                nix::mount::umount(&mount_point).unwrap();
            }
        }

        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let (resume_tx, resume_rx) = std::sync::mpsc::channel();
        let failing_logger = Logger::root(
            PauseOwnership {
                ready: ready_tx,
                resume: std::sync::Mutex::new(resume_rx),
            },
            o!(),
        );
        let failing_sandbox = sandbox.clone();
        let failing_storage = storage.clone();
        let failing_setup = std::thread::spawn(move || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(add_storages(
                    failing_logger,
                    vec![failing_storage],
                    &failing_sandbox,
                    None,
                    false,
                ))
        });
        ready_rx
            .recv_timeout(std::time::Duration::from_secs(10))
            .unwrap();

        let alias = if symlink {
            let parent_alias = root.path().join("parent-alias");
            std::os::unix::fs::symlink(root.path(), &parent_alias).unwrap();
            parent_alias.join("mount")
        } else if aliased {
            root.path().join(".").join("mount")
        } else {
            root.path().join("other")
        }
        .display()
        .to_string();
        scopeguard::defer! {
            if is_mounted(&alias).unwrap() {
                nix::mount::umount(alias.as_str()).unwrap();
            }
        }
        let adopting_storage = Storage {
            driver: kata_types::device::DRIVER_VIRTIOFS_TYPE.to_string(),
            mount_point: alias.clone(),
            options: if ephemeral {
                vec![]
            } else {
                vec!["ro".to_string()]
            },
            fs_group: None.into(),
            ..storage.clone()
        };
        let mut adopting_setup = Box::pin(add_storages(
            logger.clone(),
            vec![adopting_storage.clone()],
            &sandbox,
            None,
            false,
        ));
        let first_poll = futures::poll!(adopting_setup.as_mut());
        let was_pending = first_poll.is_pending();
        if cancel_waiter {
            drop(adopting_setup);
            resume_tx.send(()).unwrap();
            assert!(failing_setup.join().unwrap().is_err());
            assert!(was_pending);
            assert!(!sandbox.lock().await.storages.contains_key(&alias));
            assert!(!is_mounted(&alias).unwrap());
            let mounts = add_storages(logger, vec![adopting_storage], &sandbox, None, false)
                .await
                .unwrap();
            assert_eq!(mounts, vec![storage_target_key(&alias).unwrap()]);
            assert!(is_mounted(&alias).unwrap());
            return;
        }
        resume_tx.send(()).unwrap();
        let error = failing_setup.join().unwrap().unwrap_err();
        if ephemeral {
            assert!(error.downcast_ref::<std::num::ParseIntError>().is_some());
        } else {
            assert_eq!(
                error.downcast_ref::<nix::errno::Errno>(),
                Some(&nix::errno::Errno::EROFS)
            );
        }
        assert_eq!(was_pending, aliased);
        let mounts = match first_poll {
            std::task::Poll::Ready(result) => result,
            std::task::Poll::Pending => adopting_setup.await,
        }
        .unwrap();
        assert_eq!(mounts, vec![storage_target_key(&alias).unwrap()]);
        assert!(sandbox
            .lock()
            .await
            .storages
            .contains_key(&storage_target_key(&alias).unwrap()));
        assert!(is_mounted(&alias).unwrap());
    }

    #[rstest::rstest]
    #[case::new_mount(false)]
    #[case::remount(true)]
    #[tokio::test]
    async fn test_storage_mount_rollback_preserves_interleaved_alias_mount(#[case] remount: bool) {
        struct MountBeforeBaremount {
            mount_point: std::path::PathBuf,
        }

        impl slog::Drain for MountBeforeBaremount {
            type Ok = ();
            type Err = slog::Never;

            fn log(
                &self,
                record: &slog::Record,
                _values: &slog::OwnedKVList,
            ) -> std::result::Result<(), slog::Never> {
                // Reproduce another request mounting an alias between the two lookups.
                if record.msg().to_string() == "mounting storage" {
                    nix::mount::mount(
                        Some("tmpfs"),
                        &self.mount_point,
                        Some("tmpfs"),
                        MsFlags::MS_RDONLY,
                        None::<&str>,
                    )
                    .unwrap();
                }
                Ok(())
            }
        }

        skip_if_not_root!();

        let root = tempdir().unwrap();
        let mount_point = root.path().join("mount");
        let logger = Logger::root(
            MountBeforeBaremount {
                mount_point: root.path().join(".").join("mount"),
            },
            o!(),
        );
        let mut options = vec!["ro".to_string()];
        if remount {
            options.push("remount".to_string());
        }
        let storage = Storage {
            source: "tmpfs".to_string(),
            fstype: "tmpfs".to_string(),
            mount_point: mount_point.to_str().unwrap().to_string(),
            options,
            fs_group: Some(FSGroup {
                group_id: 1234,
                ..Default::default()
            })
            .into(),
            ..Default::default()
        };
        scopeguard::defer! {
            if is_mounted(&storage.mount_point).unwrap() {
                nix::mount::umount(&mount_point).unwrap();
            }
        }

        let error = common_storage_handler_with_hardening(
            &logger,
            &storage,
            crate::AGENT_CONFIG.guest_device_hardening,
        )
        .err()
        .unwrap();
        assert_eq!(
            error.downcast_ref::<nix::errno::Errno>(),
            Some(&nix::errno::Errno::EROFS)
        );
        assert!(is_mounted(&storage.mount_point).unwrap());
    }

    #[tokio::test]
    async fn test_mount_storage() {
        #[derive(Debug)]
        struct TestData<'a> {
            test_user: TestUserType,
            storage: Storage,
            error_contains: &'a str,

            make_source_dir: bool,
            make_mount_dir: bool,
            deny_mount_permission: bool,
        }

        impl Default for TestData<'_> {
            fn default() -> Self {
                TestData {
                    test_user: TestUserType::Any,
                    storage: Storage {
                        mount_point: "mnt".to_string(),
                        source: "src".to_string(),
                        fstype: "tmpfs".to_string(),
                        ..Default::default()
                    },
                    make_source_dir: true,
                    make_mount_dir: false,
                    deny_mount_permission: false,
                    error_contains: "",
                }
            }
        }

        let tests = &[
            TestData {
                test_user: TestUserType::NonRootOnly,
                error_contains: "EPERM: Operation not permitted",
                ..Default::default()
            },
            TestData {
                test_user: TestUserType::RootOnly,
                ..Default::default()
            },
            TestData {
                storage: Storage {
                    mount_point: "mnt".to_string(),
                    source: "src".to_string(),
                    fstype: "bind".to_string(),
                    ..Default::default()
                },
                make_source_dir: false,
                make_mount_dir: true,
                error_contains: "Could not create mountpoint",
                ..Default::default()
            },
            TestData {
                test_user: TestUserType::NonRootOnly,
                deny_mount_permission: true,
                error_contains: "Could not create mountpoint",
                ..Default::default()
            },
        ];

        for (i, d) in tests.iter().enumerate() {
            let msg = format!("test[{i}]: {d:?}");

            skip_loop_by_user!(msg, d.test_user);

            let drain = slog::Discard;
            let logger = slog::Logger::root(drain, o!());

            let tempdir = tempdir().unwrap();

            let source = tempdir.path().join(&d.storage.source);
            let mount_point = tempdir.path().join(&d.storage.mount_point);

            let storage = Storage {
                source: source.to_str().unwrap().to_string(),
                mount_point: mount_point.to_str().unwrap().to_string(),
                ..d.storage.clone()
            };

            if d.make_source_dir {
                fs::create_dir_all(&storage.source).unwrap();
            }
            if d.make_mount_dir {
                fs::create_dir_all(&storage.mount_point).unwrap();
            }

            if d.deny_mount_permission {
                fs::set_permissions(
                    mount_point.parent().unwrap(),
                    fs::Permissions::from_mode(0o000),
                )
                .unwrap();
            }

            let result = mount_storage(&logger, &storage);

            // restore permissions so tempdir can be cleaned up
            if d.deny_mount_permission {
                fs::set_permissions(
                    mount_point.parent().unwrap(),
                    fs::Permissions::from_mode(0o755),
                )
                .unwrap();
            }

            let result = result.map(scopeguard::ScopeGuard::into_inner);
            if result.is_ok() {
                nix::mount::umount(&mount_point).unwrap();
            }

            let msg = format!("{msg}: result: {result:?}");
            if d.error_contains.is_empty() {
                assert!(result.is_ok(), "{}", msg);
            } else {
                assert!(result.is_err(), "{}", msg);
                let error_msg = format!("{}", result.unwrap_err());
                assert!(error_msg.contains(d.error_contains), "{}", msg);
            }
        }
    }

    #[test]
    fn test_set_ownership() {
        skip_if_not_root!();

        let logger = slog::Logger::root(slog::Discard, o!());

        #[derive(Debug)]
        struct TestData<'a> {
            mount_path: &'a str,
            fs_group: Option<FSGroup>,
            read_only: bool,
            expected_group_id: u32,
            expected_permission: u32,
        }

        let tests = &[
            TestData {
                mount_path: "foo",
                fs_group: None,
                read_only: false,
                expected_group_id: 0,
                expected_permission: 0,
            },
            TestData {
                mount_path: "rw_mount",
                fs_group: Some(FSGroup {
                    group_id: 3000,
                    group_change_policy: FSGroupChangePolicy::Always.into(),
                    ..Default::default()
                }),
                read_only: false,
                expected_group_id: 3000,
                expected_permission: RW_MASK | EXEC_MASK | MODE_SETGID,
            },
            TestData {
                mount_path: "ro_mount",
                fs_group: Some(FSGroup {
                    group_id: 3000,
                    group_change_policy: FSGroupChangePolicy::OnRootMismatch.into(),
                    ..Default::default()
                }),
                read_only: true,
                expected_group_id: 3000,
                expected_permission: RO_MASK | EXEC_MASK | MODE_SETGID,
            },
        ];

        let tempdir = tempdir().expect("failed to create tmpdir");

        for (i, d) in tests.iter().enumerate() {
            let msg = format!("test[{i}]: {d:?}");

            let mount_dir = tempdir.path().join(d.mount_path);
            fs::create_dir(&mount_dir)
                .unwrap_or_else(|_| panic!("{}: failed to create root directory", msg));

            let directory_mode = mount_dir.as_path().metadata().unwrap().permissions().mode();
            let mut storage_data = Storage::new();
            if d.read_only {
                storage_data.set_options(vec!["foo".to_string(), "ro".to_string()]);
            }
            if let Some(fs_group) = d.fs_group.clone() {
                storage_data.set_fs_group(fs_group);
            }
            storage_data.mount_point = mount_dir.clone().into_os_string().into_string().unwrap();

            let result = set_ownership(&logger, &storage_data);
            assert!(result.is_ok());

            assert_eq!(
                mount_dir.as_path().metadata().unwrap().gid(),
                d.expected_group_id
            );
            assert_eq!(
                mount_dir.as_path().metadata().unwrap().permissions().mode(),
                (directory_mode | d.expected_permission)
            );
        }
    }

    #[test]
    fn test_recursive_ownership_change() {
        skip_if_not_root!();

        const COUNT: usize = 5;

        #[derive(Debug)]
        struct TestData<'a> {
            // Directory where the recursive ownership change should be performed on
            path: &'a str,

            // User ID for ownership change
            uid: u32,

            // Group ID for ownership change
            gid: u32,

            // Set when the permission should be read-only
            read_only: bool,

            // The expected permission of all directories after ownership change
            expected_permission_directory: u32,

            // The expected permission of all files after ownership change
            expected_permission_file: u32,
        }

        let tests = &[
            TestData {
                path: "no_gid_change",
                uid: 0,
                gid: 0,
                read_only: false,
                expected_permission_directory: 0,
                expected_permission_file: 0,
            },
            TestData {
                path: "rw_gid_change",
                uid: 0,
                gid: 3000,
                read_only: false,
                expected_permission_directory: RW_MASK | EXEC_MASK | MODE_SETGID,
                expected_permission_file: RW_MASK,
            },
            TestData {
                path: "ro_gid_change",
                uid: 0,
                gid: 3000,
                read_only: true,
                expected_permission_directory: RO_MASK | EXEC_MASK | MODE_SETGID,
                expected_permission_file: RO_MASK,
            },
        ];

        let tempdir = tempdir().expect("failed to create tmpdir");

        for (i, d) in tests.iter().enumerate() {
            let msg = format!("test[{i}]: {d:?}");

            let mount_dir = tempdir.path().join(d.path);
            fs::create_dir(&mount_dir)
                .unwrap_or_else(|_| panic!("{}: failed to create root directory", msg));

            let directory_mode = mount_dir.as_path().metadata().unwrap().permissions().mode();
            let mut file_mode: u32 = 0;

            // create testing directories and files
            for n in 1..COUNT {
                let nest_dir = mount_dir.join(format!("nested{n}"));
                fs::create_dir(&nest_dir)
                    .unwrap_or_else(|_| panic!("{}: failed to create nest directory", msg));

                for f in 1..COUNT {
                    let filename = nest_dir.join(format!("file{f}"));
                    File::create(&filename)
                        .unwrap_or_else(|_| panic!("{}: failed to create file", msg));
                    file_mode = filename.as_path().metadata().unwrap().permissions().mode();
                }
            }

            let uid = if d.uid > 0 {
                Some(Uid::from_raw(d.uid))
            } else {
                None
            };
            let gid = if d.gid > 0 {
                Some(Gid::from_raw(d.gid))
            } else {
                None
            };
            let result = recursive_ownership_change(&mount_dir, uid, gid, d.read_only);

            assert!(result.is_ok());

            assert_eq!(mount_dir.as_path().metadata().unwrap().gid(), d.gid);
            assert_eq!(
                mount_dir.as_path().metadata().unwrap().permissions().mode(),
                (directory_mode | d.expected_permission_directory)
            );

            for n in 1..COUNT {
                let nest_dir = mount_dir.join(format!("nested{n}"));
                for f in 1..COUNT {
                    let filename = nest_dir.join(format!("file{f}"));
                    let file = Path::new(&filename);

                    assert_eq!(file.metadata().unwrap().gid(), d.gid);
                    assert_eq!(
                        file.metadata().unwrap().permissions().mode(),
                        (file_mode | d.expected_permission_file)
                    );
                }

                let dir = Path::new(&nest_dir);
                assert_eq!(dir.metadata().unwrap().gid(), d.gid);
                assert_eq!(
                    dir.metadata().unwrap().permissions().mode(),
                    (directory_mode | d.expected_permission_directory)
                );
            }
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn cleanup_storage() {
        skip_if_not_root!();

        let logger = slog::Logger::root(slog::Discard, o!());

        let tmpdir = Builder::new().tempdir().unwrap();
        let tmpdir_path = tmpdir.path().to_str().unwrap();

        let srcdir = Builder::new()
            .prefix("src")
            .tempdir_in(tmpdir_path)
            .unwrap();
        let srcdir_path = srcdir.path().to_str().unwrap();
        let empty_file = Path::new(srcdir_path).join("emptyfile");
        fs::write(&empty_file, "test").unwrap();

        let destdir = Builder::new()
            .prefix("dest")
            .tempdir_in(tmpdir_path)
            .unwrap();
        let destdir_path = destdir.path().to_str().unwrap();

        let emptydir = Builder::new()
            .prefix("empty")
            .tempdir_in(tmpdir_path)
            .unwrap();

        let s = StorageDeviceGeneric::default();
        assert!(s.cleanup().is_ok());

        let s = StorageDeviceGeneric::new("".to_string());
        assert!(s.cleanup().is_ok());

        let invalid_dir = emptydir
            .path()
            .join("invalid")
            .to_str()
            .unwrap()
            .to_string();
        let s = StorageDeviceGeneric::new(invalid_dir);
        assert!(s.cleanup().is_ok());

        assert!(bind_mount(srcdir_path, destdir_path, &logger).is_ok());

        let s = StorageDeviceGeneric::new(destdir_path.to_string());
        assert!(s.cleanup().is_ok());

        // fail to remove non-empty directory
        let s = StorageDeviceGeneric::new(srcdir_path.to_string());
        s.cleanup().unwrap_err();

        // remove a directory without umount
        fs::remove_file(&empty_file).unwrap();
        s.cleanup().unwrap();
    }

    fn bind_mount(src: &str, dst: &str, logger: &Logger) -> Result<(), Error> {
        let src_path = Path::new(src);
        let dst_path = Path::new(dst);

        baremount(src_path, dst_path, "bind", MsFlags::MS_BIND, "", logger)
    }
}
