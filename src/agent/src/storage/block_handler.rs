// Copyright (c) 2019 Ant Financial
// Copyright (c) 2023 Alibaba Cloud
//
// SPDX-License-Identifier: Apache-2.0
//

use crate::linux_abi::pcipath_from_dev_tree_path;
use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::Path;
use std::sync::Arc;

use anyhow::{anyhow, Context, Result};
#[cfg(target_arch = "s390x")]
use kata_types::device::DRIVER_BLK_CCW_TYPE;
use kata_types::device::{
    DRIVER_BLK_MMIO_TYPE, DRIVER_BLK_PCI_TYPE, DRIVER_NVDIMM_TYPE, DRIVER_SCSI_TYPE,
};
use kata_types::mount::{StorageDevice, KATA_BLOCK_VOLUME_CREATE_FS};
use nix::sys::stat::{major, minor};
use protocols::agent::Storage;
use tracing::instrument;

#[cfg(target_arch = "s390x")]
use crate::ccw;
#[cfg(target_arch = "s390x")]
use crate::device::block_device_handler::get_virtio_blk_ccw_device_name;
use crate::device::block_device_handler::{
    get_virtio_blk_mmio_device_name, get_virtio_blk_pci_device_name,
};
use crate::device::nvdimm_device_handler::wait_for_pmem_device;
use crate::device::scsi_device_handler::get_scsi_device_name;
#[cfg(feature = "devicemapper")]
use crate::guest_volumes::{check_guest_volume_tree, is_guest_volume};
use crate::storage::multi_layer_erofs::is_dmverity_enabled;
#[cfg(feature = "devicemapper")]
use crate::storage::multi_layer_erofs::parse_dmverity_options;
use crate::storage::{
    common_storage_handler, mount_rollback_guard, new_device, set_ownership, MountGuard,
    StorageContext, StorageHandler,
};
#[cfg(feature = "devicemapper")]
use crate::storage::{StorageDeviceGeneric, X_KATA_PREFIX};
#[cfg(feature = "devicemapper")]
use kata_types::dmverity::{create_dmverity_device, destroy_partition_dmverity_device};
use slog::Logger;
#[cfg(target_arch = "s390x")]
use std::str::FromStr;

const EPHEMERAL_ENCRYPTION_DRIVER_OPTION: &str = "encryption_key=ephemeral";

const MKFS_EXT4: &str = "mkfs.ext4";
const BLOCK_EMPTYDIR_EXT4_MKFS_OPTS: [&str; 8] =
    ["-O", "^has_journal", "-m", "0", "-i", "163840", "-I", "128"];

#[derive(Debug, Eq, PartialEq)]
struct BlockStorageDriverOptions {
    has_ephemeral_encryption: bool,
    should_create_filesystem: bool,
}

fn get_device_number(dev_path: &str, metadata: Option<&fs::Metadata>) -> Result<String> {
    let dev_id = match metadata {
        Some(m) => m.rdev(),
        None => {
            let m =
                fs::metadata(dev_path).context(format!("get metadata on file {:?}", dev_path))?;
            m.rdev()
        }
    };
    Ok(format!("{}:{}", major(dev_id), minor(dev_id)))
}

async fn handle_block_storage(
    logger: &Logger,
    storage: &Storage,
    dev_num: &str,
    rollback: &mut Option<MountGuard>,
) -> Result<Arc<dyn StorageDevice>> {
    let options = block_storage_driver_options(storage)?;

    if is_dmverity_enabled(storage) {
        if options.should_create_filesystem {
            return Err(anyhow!(
                "dm-verity cannot be used with block filesystem creation"
            ));
        }
        return mount_verified(logger, storage, rollback).await;
    }

    let mount = if options.has_ephemeral_encryption {
        let mkfs_opts = BLOCK_EMPTYDIR_EXT4_MKFS_OPTS.join(" ");
        crate::rpc::cdh_secure_mount(
            "block-device",
            dev_num,
            "luks2",
            &storage.mount_point,
            &mkfs_opts,
        )
        .await?;
        let mount = mount_rollback_guard(
            logger,
            Some(storage.mount_point.clone()),
            nix::mount::MsFlags::empty(),
        );
        set_ownership(logger, storage)?;
        mount
    } else {
        if options.should_create_filesystem {
            ensure_block_filesystem(logger, storage).await?;
        }
        common_storage_handler(logger, storage)?
    };
    let device = new_device(storage.mount_point.clone())?;
    *rollback = Some(mount);
    Ok(device)
}

/// Mount the storage through dm-verity, so that every block read is checked
/// against the root hash rather than taken on trust from the device.
#[cfg(feature = "devicemapper")]
async fn mount_verified(
    logger: &Logger,
    storage: &Storage,
    rollback: &mut Option<MountGuard>,
) -> Result<Arc<dyn StorageDevice>> {
    let info = parse_dmverity_options(storage).context("parse dm-verity options")?;
    let verity_device = create_dmverity_device(&info, Path::new(&storage.source))
        .await
        .context("create dm-verity device")?;

    // Mount the verified device rather than the bare one, and keep the
    // X-kata options away from mount(2), which knows nothing about them.
    let mut verified = storage.clone();
    verified.source = verity_device.clone();
    verified
        .options
        .retain(|o| !o.starts_with(X_KATA_PREFIX) && o != "rw");
    if !verified.options.iter().any(|o| o == "ro") {
        verified.options.push("ro".to_string());
    }

    let mut mount = match common_storage_handler(logger, &verified) {
        Ok(mount) => mount,
        Err(e) => {
            if let Err(err) = destroy_partition_dmverity_device(&verity_device, logger) {
                error!(logger, "failed to roll back dm-verity device";
                    "device" => &verity_device, "error" => ?err);
            }
            return Err(e);
        }
    };
    mount.verity_device = Some(verity_device.clone());

    if is_guest_volume(&storage.mount_point) {
        check_guest_volume_tree(Path::new(&storage.mount_point))?;
    }

    *rollback = Some(mount);
    Ok(Arc::new(VerityStorageDevice {
        inner: StorageDeviceGeneric::new(verified.mount_point),
        verity_device,
        logger: logger.clone(),
    }))
}

/// Refusing is the point: mounting the image unverified would quietly give
/// back exactly the guarantee the root hash was there to provide.
#[cfg(not(feature = "devicemapper"))]
async fn mount_verified(
    _logger: &Logger,
    storage: &Storage,
    _rollback: &mut Option<MountGuard>,
) -> Result<Arc<dyn StorageDevice>> {
    Err(anyhow!(
        "storage {} asks for dm-verity, but this agent was built without devicemapper support",
        storage.source
    ))
}

/// Unmounting is not enough for verified storage; the device mapper device
/// outlives it and has to be torn down too.
#[cfg(feature = "devicemapper")]
struct VerityStorageDevice {
    inner: StorageDeviceGeneric,
    verity_device: String,
    logger: Logger,
}

#[cfg(feature = "devicemapper")]
impl StorageDevice for VerityStorageDevice {
    fn path(&self) -> Option<&str> {
        self.inner.path()
    }

    fn cleanup(&self) -> Result<()> {
        self.inner.cleanup()?;
        destroy_partition_dmverity_device(&self.verity_device, &self.logger)
    }
}

fn block_storage_driver_options(storage: &Storage) -> Result<BlockStorageDriverOptions> {
    let has_ephemeral_encryption = storage
        .driver_options
        .iter()
        .any(|opt| opt == EPHEMERAL_ENCRYPTION_DRIVER_OPTION);
    let should_create_filesystem = should_create_block_filesystem(storage);

    if has_ephemeral_encryption && !should_create_filesystem {
        return Err(anyhow!(
            "{} requires {} for block storage",
            EPHEMERAL_ENCRYPTION_DRIVER_OPTION,
            KATA_BLOCK_VOLUME_CREATE_FS
        ));
    }

    Ok(BlockStorageDriverOptions {
        has_ephemeral_encryption,
        should_create_filesystem,
    })
}

fn should_create_block_filesystem(storage: &Storage) -> bool {
    storage
        .driver_options
        .iter()
        .any(|opt| opt == KATA_BLOCK_VOLUME_CREATE_FS)
}

async fn ensure_block_filesystem(logger: &Logger, storage: &Storage) -> Result<()> {
    match storage.fstype.as_str() {
        "ext4" => ensure_ext4_filesystem(logger, &storage.source).await,
        _ => Err(anyhow!(
            "creating filesystem {} for block storage is unsupported",
            storage.fstype
        )),
    }
}

async fn ensure_ext4_filesystem(logger: &Logger, source: &str) -> Result<()> {
    // This option is emitted for block emptyDir volumes, whose backing device
    // is ephemeral and freshly allocated for the pod.
    info!(logger, "creating ext4 filesystem"; "source" => source);
    let output = {
        // Keep the agent SIGCHLD handler from reaping this child before
        // tokio::process observes it.
        let _locker = rustjail::container::WAIT_PID_LOCKER.lock().await;
        // BLOCK_EMPTYDIR_EXT4_MKFS_OPTS mirrors CDH's EXT4_INTEGRITY_MKFS_OPTS
        // from confidential-data-hub/hub/src/storage/volume_type/blockdevice/mod.rs.
        // CDH's FsFormatter adds "-F" and its mapped device path separately in
        // confidential-data-hub/hub/src/storage/drivers/filesystem.rs; here the
        // agent invokes mkfs.ext4 directly, so add "-F" and source below.
        tokio::process::Command::new(MKFS_EXT4)
            .arg("-F")
            .args(BLOCK_EMPTYDIR_EXT4_MKFS_OPTS)
            .arg(source)
            .output()
            .await
            .with_context(|| format!("run {MKFS_EXT4} for {source}"))?
    };

    if output.status.success() {
        return Ok(());
    }

    Err(anyhow!(
        "{} failed for {}: status={}, stdout={}, stderr={}",
        MKFS_EXT4,
        source,
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_verified_storage_rejects_filesystem_creation() {
        let logger = Logger::root(slog::Discard, o!());
        let mut storage = storage_with_driver_options(&[KATA_BLOCK_VOLUME_CREATE_FS]);
        storage.options = vec!["X-kata.dmverity-enabled=true".to_string()];
        let mut rollback = None;
        let result = handle_block_storage(&logger, &storage, "0:0", &mut rollback).await;
        assert!(
            matches!(result, Err(e) if e.to_string().contains("cannot be used with block filesystem creation"))
        );
        assert!(rollback.is_none());
    }

    #[cfg(not(feature = "devicemapper"))]
    #[tokio::test]
    async fn test_verified_storage_requires_devicemapper() {
        let logger = Logger::root(slog::Discard, o!());
        let mut storage = storage_with_driver_options(&[]);
        storage.options = vec!["X-kata.dmverity-enabled=true".to_string()];
        let mut rollback = None;
        let result = handle_block_storage(&logger, &storage, "0:0", &mut rollback).await;
        assert!(matches!(result, Err(e) if e.to_string().contains("without devicemapper support")));
        assert!(rollback.is_none());
    }

    #[cfg(feature = "devicemapper")]
    #[tokio::test]
    async fn test_verified_storage_rejects_missing_verity_metadata() {
        let logger = Logger::root(slog::Discard, o!());
        let mut storage = storage_with_driver_options(&[]);
        storage.options = vec!["X-kata.dmverity-enabled=true".to_string()];
        let mut rollback = None;
        let result = handle_block_storage(&logger, &storage, "0:0", &mut rollback).await;
        assert!(matches!(result, Err(e) if e.to_string().contains("parse dm-verity options")));
        assert!(rollback.is_none());
    }

    struct TestSecureMountService;

    #[async_trait::async_trait]
    impl protocols::confidential_data_hub_ttrpc_async::SecureMountService for TestSecureMountService {
        async fn secure_mount(
            &self,
            _ctx: &ttrpc::asynchronous::TtrpcContext,
            req: protocols::confidential_data_hub::SecureMountRequest,
        ) -> ttrpc::Result<protocols::confidential_data_hub::SecureMountResponse> {
            nix::mount::mount(
                Some("tmpfs"),
                req.mount_point.as_str(),
                Some("tmpfs"),
                nix::mount::MsFlags::MS_RDONLY,
                None::<&str>,
            )
            .map_err(|error| ttrpc::Error::Others(format!("mock secure mount failed: {error}")))?;
            Ok(protocols::confidential_data_hub::SecureMountResponse::new())
        }
    }

    fn run_in_fresh_process(test_name: &str) -> bool {
        // Other tests initialize the global CDH OnceCell, so isolate each client state.
        if std::env::var_os("KATA_TEST_SECURE_MOUNT_PROCESS").as_deref()
            == Some(std::ffi::OsStr::new(test_name))
        {
            return false;
        }
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", test_name, "--nocapture"])
            .env("KATA_TEST_SECURE_MOUNT_PROCESS", test_name)
            .status()
            .unwrap();
        assert!(status.success());
        true
    }

    #[tokio::test]
    async fn test_secure_mount_unavailable_preserves_existing_mount() {
        test_utils::skip_if_not_root!();

        if run_in_fresh_process(
            "storage::block_handler::tests::test_secure_mount_unavailable_preserves_existing_mount",
        ) {
            return;
        }

        assert!(!crate::confidential_data_hub::is_cdh_client_initialized());
        let logger = slog::Logger::root(slog::Discard, o!());
        let root = tempfile::tempdir().unwrap();
        let mount_point = root.path().join("mount");
        fs::create_dir(&mount_point).unwrap();
        nix::mount::mount(
            Some("tmpfs"),
            &mount_point,
            Some("tmpfs"),
            nix::mount::MsFlags::MS_RDONLY,
            None::<&str>,
        )
        .unwrap();
        scopeguard::defer! {
            if crate::mount::is_mounted(mount_point.to_str().unwrap()).unwrap() {
                nix::mount::umount(&mount_point).unwrap();
            }
        }
        let storage = Storage {
            mount_point: mount_point.to_str().unwrap().to_string(),
            ..storage_with_driver_options(&[
                EPHEMERAL_ENCRYPTION_DRIVER_OPTION,
                KATA_BLOCK_VOLUME_CREATE_FS,
            ])
        };

        let error = handle_block_storage(&logger, &storage, "1:3", &mut None)
            .await
            .err()
            .expect("secure mounting without a CDH client should fail");
        assert!(error.to_string().contains("CDH client not initialized"));
        assert!(crate::mount::is_mounted(&storage.mount_point).unwrap());
    }

    #[tokio::test]
    async fn test_secure_mount_acquired_mount_rollback_and_success() {
        test_utils::skip_if_not_root!();

        if run_in_fresh_process(
            "storage::block_handler::tests::test_secure_mount_acquired_mount_rollback_and_success",
        ) {
            return;
        }

        let logger = slog::Logger::root(slog::Discard, o!());
        let root = tempfile::tempdir().unwrap();
        let socket_uri = format!("unix://{}", root.path().join("cdh.sock").display());
        let service = protocols::confidential_data_hub_ttrpc_async::create_secure_mount_service(
            Arc::new(TestSecureMountService),
        );
        let mut server = ttrpc::asynchronous::Server::new()
            .bind(&socket_uri)
            .unwrap()
            .register_service(service);
        server.start().await.unwrap();
        crate::confidential_data_hub::init_cdh_client(&socket_uri)
            .await
            .unwrap();

        for fail_ownership in [true, false] {
            let mount_point = root.path().join(format!("mount-{fail_ownership}"));
            scopeguard::defer! {
                if crate::mount::is_mounted(mount_point.to_str().unwrap()).unwrap() {
                    nix::mount::umount(&mount_point).unwrap();
                }
            }
            let storage = Storage {
                mount_point: mount_point.to_str().unwrap().to_string(),
                fs_group: fail_ownership
                    .then_some(protocols::agent::FSGroup {
                        group_id: 1234,
                        ..Default::default()
                    })
                    .into(),
                ..storage_with_driver_options(&[
                    EPHEMERAL_ENCRYPTION_DRIVER_OPTION,
                    KATA_BLOCK_VOLUME_CREATE_FS,
                ])
            };

            let mut rollback = None;
            let result = handle_block_storage(&logger, &storage, "1:3", &mut rollback).await;
            if fail_ownership {
                let error = result
                    .err()
                    .expect("ownership change on the acquired read-only mount should fail");
                assert_eq!(
                    error.downcast_ref::<nix::errno::Errno>(),
                    Some(&nix::errno::Errno::EROFS)
                );
                assert!(!crate::mount::is_mounted(&storage.mount_point).unwrap());
            } else {
                let device = result.unwrap();
                assert_eq!(device.path(), Some(storage.mount_point.as_str()));
                assert!(crate::mount::is_mounted(&storage.mount_point).unwrap());
            }
        }

        server.shutdown().await.unwrap();
    }

    fn storage_with_driver_options(options: &[&str]) -> Storage {
        Storage {
            driver_options: options.iter().map(|opt| opt.to_string()).collect(),
            ..Default::default()
        }
    }

    #[test]
    fn block_storage_options_allow_normal_existing_storage() {
        let storage = storage_with_driver_options(&[]);

        let options = block_storage_driver_options(&storage).unwrap();

        assert_eq!(
            options,
            BlockStorageDriverOptions {
                has_ephemeral_encryption: false,
                should_create_filesystem: false,
            }
        );
    }

    #[test]
    fn block_storage_options_allow_plain_fresh_storage() {
        let storage = storage_with_driver_options(&[KATA_BLOCK_VOLUME_CREATE_FS]);

        let options = block_storage_driver_options(&storage).unwrap();

        assert_eq!(
            options,
            BlockStorageDriverOptions {
                has_ephemeral_encryption: false,
                should_create_filesystem: true,
            }
        );
    }

    #[test]
    fn block_storage_options_allow_encrypted_fresh_storage() {
        let storage = storage_with_driver_options(&[
            EPHEMERAL_ENCRYPTION_DRIVER_OPTION,
            KATA_BLOCK_VOLUME_CREATE_FS,
        ]);

        let options = block_storage_driver_options(&storage).unwrap();

        assert_eq!(
            options,
            BlockStorageDriverOptions {
                has_ephemeral_encryption: true,
                should_create_filesystem: true,
            }
        );
    }

    #[test]
    fn block_storage_options_reject_encryption_without_filesystem_creation() {
        let storage = storage_with_driver_options(&[EPHEMERAL_ENCRYPTION_DRIVER_OPTION]);

        let err = block_storage_driver_options(&storage).unwrap_err();

        assert!(err.to_string().contains(KATA_BLOCK_VOLUME_CREATE_FS));
    }
}

#[derive(Debug)]
pub struct VirtioBlkMmioHandler {}

#[async_trait::async_trait]
impl StorageHandler for VirtioBlkMmioHandler {
    #[instrument]
    fn driver_types(&self) -> &[&str] {
        &[DRIVER_BLK_MMIO_TYPE]
    }

    #[instrument]
    async fn create_device(
        &self,
        storage: Storage,
        ctx: &mut StorageContext,
    ) -> Result<Arc<dyn StorageDevice>> {
        if !Path::new(&storage.source).exists() {
            get_virtio_blk_mmio_device_name(ctx.sandbox, &storage.source)
                .await
                .context("failed to get mmio device name")?;
        }
        let dev_num = get_device_number(&storage.source, None)?;
        handle_block_storage(ctx.logger, &storage, &dev_num, ctx.mount).await
    }
}

#[derive(Debug)]
pub struct VirtioBlkPciHandler {}

#[async_trait::async_trait]
impl StorageHandler for VirtioBlkPciHandler {
    #[instrument]
    fn driver_types(&self) -> &[&str] {
        &[DRIVER_BLK_PCI_TYPE]
    }

    #[instrument]
    async fn create_device(
        &self,
        mut storage: Storage,
        ctx: &mut StorageContext,
    ) -> Result<Arc<dyn StorageDevice>> {
        // If hot-plugged, get the device node path based on the PCI path
        // otherwise use the virt path provided in Storage Source
        let dev_num: String = if storage.source.starts_with("/dev") {
            let metadata = fs::metadata(&storage.source)
                .context(format!("get metadata on file {:?}", storage.source))?;
            let mode = metadata.permissions().mode();
            if mode & libc::S_IFBLK == 0 {
                return Err(anyhow!("Invalid device {}", storage.source));
            }
            get_device_number(&storage.source, Some(&metadata))?
        } else {
            let (root_complex, pcipath) = pcipath_from_dev_tree_path(&storage.source)?;
            let dev_path =
                get_virtio_blk_pci_device_name(ctx.sandbox, root_complex, &pcipath).await?;
            storage.source = dev_path;
            get_device_number(&storage.source, None)?
        };

        handle_block_storage(ctx.logger, &storage, &dev_num, ctx.mount).await
    }
}

#[cfg(target_arch = "s390x")]
#[derive(Debug)]
pub struct VirtioBlkCcwHandler {}

#[cfg(target_arch = "s390x")]
#[async_trait::async_trait]
impl StorageHandler for VirtioBlkCcwHandler {
    #[instrument]
    fn driver_types(&self) -> &[&str] {
        &[DRIVER_BLK_CCW_TYPE]
    }

    #[cfg(target_arch = "s390x")]
    #[instrument]
    async fn create_device(
        &self,
        mut storage: Storage,
        ctx: &mut StorageContext,
    ) -> Result<Arc<dyn StorageDevice>> {
        let ccw_device = ccw::Device::from_str(&storage.source)?;
        let dev_path = get_virtio_blk_ccw_device_name(ctx.sandbox, &ccw_device).await?;
        storage.source = dev_path;
        let dev_num = get_device_number(&storage.source, None)?;
        handle_block_storage(ctx.logger, &storage, &dev_num, ctx.mount).await
    }

    #[cfg(not(target_arch = "s390x"))]
    #[instrument]
    async fn create_device(
        &self,
        _storage: Storage,
        _ctx: &mut StorageContext,
    ) -> Result<Arc<dyn StorageDevice>> {
        Err(anyhow!("CCW is only supported on s390x"))
    }
}

#[derive(Debug)]
pub struct ScsiHandler {}

#[async_trait::async_trait]
impl StorageHandler for ScsiHandler {
    #[instrument]
    fn driver_types(&self) -> &[&str] {
        &[DRIVER_SCSI_TYPE]
    }

    #[instrument]
    async fn create_device(
        &self,
        mut storage: Storage,
        ctx: &mut StorageContext,
    ) -> Result<Arc<dyn StorageDevice>> {
        // Retrieve the device path from SCSI address.
        let dev_path = get_scsi_device_name(ctx.sandbox, &storage.source).await?;
        storage.source = dev_path.clone();

        let dev_num = get_device_number(&dev_path, None)?;
        handle_block_storage(ctx.logger, &storage, &dev_num, ctx.mount).await
    }
}

#[derive(Debug)]
pub struct PmemHandler {}

#[async_trait::async_trait]
impl StorageHandler for PmemHandler {
    #[instrument]
    fn driver_types(&self) -> &[&str] {
        &[DRIVER_NVDIMM_TYPE]
    }

    #[instrument]
    async fn create_device(
        &self,
        storage: Storage,
        ctx: &mut StorageContext,
    ) -> Result<Arc<dyn StorageDevice>> {
        // Retrieve the device for pmem storage
        wait_for_pmem_device(ctx.sandbox, &storage.source).await?;

        let mount = common_storage_handler(ctx.logger, &storage)?;
        let device = new_device(storage.mount_point.clone())?;
        *ctx.mount = Some(mount);
        Ok(device)
    }
}
