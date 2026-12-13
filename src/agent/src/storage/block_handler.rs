// Copyright (c) 2019 Ant Financial
// Copyright (c) 2023 Alibaba Cloud
//
// SPDX-License-Identifier: Apache-2.0
//

use crate::linux_abi::pcipath_from_dev_tree_path;
use std::fs;
use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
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
use crate::storage::{
    common_storage_handler, mount_rollback_guard, set_ownership, StorageContext, StorageHandler,
};
use slog::Logger;
#[cfg(target_arch = "s390x")]
use std::str::FromStr;

const EPHEMERAL_ENCRYPTION_DRIVER_OPTION: &str = "encryption_key=ephemeral";
const MKFS_EXT4: &str = "mkfs.ext4";
const BLOCK_EMPTYDIR_EXT4_MKFS_OPTS: [&str; 8] =
    ["-O", "^has_journal", "-m", "0", "-i", "163840", "-I", "128"];

pub(crate) fn validate_pmem_storage(storage: &Storage, hardened: bool) -> Result<()> {
    validate_pmem_options(storage, hardened && storage.driver == DRIVER_NVDIMM_TYPE)
}

fn validate_pmem_options(storage: &Storage, pmem: bool) -> Result<()> {
    if pmem {
        let (flags, _) = kata_sys_util::mount::parse_mount_options(&storage.options)?;
        if !flags.contains(nix::mount::MsFlags::MS_RDONLY) {
            return Err(anyhow!("pmem storage must be mounted read-only"));
        }
        let options = block_storage_driver_options(storage)?;
        if options.has_ephemeral_encryption || options.should_create_filesystem {
            return Err(anyhow!("pmem storage must not be formatted or encrypted"));
        }
    }
    Ok(())
}

use kata_sys_util::device::is_pmem_device;

fn path_is_pmem(path: &Path, sysfs: &Path) -> Result<bool> {
    let metadata =
        fs::metadata(path).with_context(|| format!("inspect storage {}", path.display()))?;
    let dev = if metadata.file_type().is_block_device() {
        metadata.rdev()
    } else {
        metadata.dev()
    };
    Ok(is_pmem_device(
        &format!("{}:{}", major(dev), minor(dev)),
        sysfs,
    )?)
}

pub(crate) fn validate_pmem_source(storage: &Storage, hardened: bool) -> Result<bool> {
    let pmem = hardened
        && (storage.driver == DRIVER_NVDIMM_TYPE
            || (Path::new(&storage.source).is_absolute()
                && path_is_pmem(Path::new(&storage.source), Path::new("/sys"))?));
    validate_pmem_options(storage, pmem)?;
    Ok(pmem)
}

pub(crate) fn validate_pmem_mount(
    storage: &Storage,
    path: &str,
    required: bool,
    hardened: bool,
    sysfs: &Path,
) -> Result<()> {
    if !hardened {
        return Ok(());
    }
    validate_pmem_mount_tree(storage, path, required, sysfs, path_is_pmem)
}

fn validate_pmem_mount_tree(
    storage: &Storage,
    path: &str,
    required: bool,
    sysfs: &Path,
    is_pmem: fn(&Path, &Path) -> Result<bool>,
) -> Result<()> {
    validate_pmem_mount_path(storage, path, required, sysfs, is_pmem)?;
    let root = fs::canonicalize(path)?;
    for mount in rustjail::mount::parse_mount_table("/proc/thread-self/mountinfo")? {
        let mount = kata_sys_util::mount::unescape_mount_field(&mount.mount_point);
        let mount = Path::new(&mount);
        if mount != root && mount.starts_with(&root) {
            validate_pmem_mount_path(
                storage,
                mount.to_str().context("non-UTF8 mount path")?,
                false,
                sysfs,
                is_pmem,
            )?;
        }
    }
    Ok(())
}

fn validate_pmem_mount_path(
    storage: &Storage,
    path: &str,
    required: bool,
    sysfs: &Path,
    is_pmem: fn(&Path, &Path) -> Result<bool>,
) -> Result<()> {
    let pmem = required || is_pmem(Path::new(path), sysfs)?;
    validate_pmem_options(storage, pmem)?;
    if pmem {
        validate_reused_pmem_mount(path)?;
    }
    Ok(())
}

fn validate_resolved_block_storage(
    storage: &Storage,
    dev_num: &str,
    hardened: bool,
    sysfs: &Path,
) -> Result<()> {
    validate_pmem_options(storage, hardened && is_pmem_device(dev_num, sysfs)?)
}

pub(crate) fn validate_reused_pmem_mount(path: &str) -> Result<()> {
    use nix::sys::statvfs::{statvfs, FsFlags};
    kata_sys_util::mount::get_linux_mount_info(path)
        .with_context(|| format!("inspect reused pmem mount {path}"))?;
    if !statvfs(path)
        .with_context(|| format!("inspect reused pmem mount {path}"))?
        .flags()
        .contains(FsFlags::ST_RDONLY)
    {
        return Err(anyhow!(
            "reused pmem storage {path} is not mounted read-only"
        ));
    }
    Ok(())
}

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
    ctx: &StorageContext<'_>,
    storage: &Storage,
    dev_num: &str,
) -> Result<Arc<dyn StorageDevice>> {
    let logger = ctx.logger;
    validate_resolved_block_storage(
        storage,
        dev_num,
        crate::AGENT_CONFIG.guest_device_hardening,
        Path::new("/sys"),
    )?;
    let claim = super::reserve_block_storage(dev_num, ctx.sandbox, logger).await?;
    let options = block_storage_driver_options(storage)?;

    let device = if options.has_ephemeral_encryption {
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
        super::finish_mount_device(storage.mount_point.clone(), mount)
    } else {
        if options.should_create_filesystem {
            ensure_block_filesystem(logger, storage).await?;
        }
        super::common_storage_handler_with_hardening(
            logger,
            storage,
            crate::AGENT_CONFIG.guest_device_hardening,
        )?
    };
    Ok(super::device_claims::protect(device, claim))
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

    #[test]
    fn pmem_validation_checks_nested_mount_flags() {
        test_utils::skip_if_not_root!();
        if crate::storage::tests::run_in_mount_namespace(
            "storage::block_handler::tests::pmem_validation_checks_nested_mount_flags",
        ) {
            return;
        }
        fn fixture_pmem(path: &Path, _: &Path) -> Result<bool> {
            Ok(path.ends_with("nested pmem"))
        }
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("source");
        let child = source.join("nested pmem");
        let target = root.path().join("target");
        fs::create_dir_all(&child).unwrap();
        fs::create_dir(&target).unwrap();
        use nix::mount::{mount, umount, MsFlags};
        mount(
            Some("tmpfs"),
            &child,
            Some("tmpfs"),
            MsFlags::empty(),
            None::<&str>,
        )
        .unwrap();
        mount(
            Some(&source),
            &target,
            None::<&str>,
            MsFlags::MS_BIND | MsFlags::MS_REC,
            None::<&str>,
        )
        .unwrap();
        let logger = slog::Logger::root(slog::Discard, o!());
        let guard = mount_rollback_guard(
            &logger,
            Some(target.to_str().unwrap().into()),
            MsFlags::MS_BIND | MsFlags::MS_REC,
        );
        let storage = Storage {
            options: vec!["ro".into(), "rbind".into()],
            ..Default::default()
        };
        assert!(validate_pmem_mount_tree(
            &storage,
            target.to_str().unwrap(),
            false,
            root.path(),
            fixture_pmem
        )
        .unwrap_err()
        .to_string()
        .contains("not mounted read-only"));
        mount(
            None::<&str>,
            &target.join("nested pmem"),
            None::<&str>,
            MsFlags::MS_BIND | MsFlags::MS_REMOUNT | MsFlags::MS_RDONLY,
            None::<&str>,
        )
        .unwrap();
        validate_pmem_mount_tree(
            &storage,
            target.to_str().unwrap(),
            false,
            root.path(),
            fixture_pmem,
        )
        .unwrap();
        assert!(!nix::sys::statvfs::statvfs(&child)
            .unwrap()
            .flags()
            .contains(nix::sys::statvfs::FsFlags::ST_RDONLY));
        drop(guard);
        umount(&child).unwrap();
    }

    #[test]
    fn pmem_mount_requires_effective_readonly_flags() {
        test_utils::skip_if_not_root!();
        let sysfs = tempfile::tempdir().unwrap();
        let sysfs_path = sysfs.path().canonicalize().unwrap();
        let node = sysfs.path().join("renamed-device");
        fs::File::create(&node).unwrap();
        let target = sysfs.path().join("mount");
        fs::File::create(&target).unwrap();
        nix::mount::mount(
            Some(&node),
            &target,
            None::<&str>,
            nix::mount::MsFlags::MS_BIND,
            None::<&str>,
        )
        .unwrap();
        let guard = mount_rollback_guard(
            &slog::Logger::root(slog::Discard, o!()),
            Some(target.to_str().unwrap().into()),
            nix::mount::MsFlags::empty(),
        );
        let mut storage = Storage {
            driver: DRIVER_BLK_PCI_TYPE.into(),
            options: vec!["ro".into()],
            ..Default::default()
        };
        assert!(
            validate_pmem_mount(&storage, target.to_str().unwrap(), true, true, &sysfs_path)
                .unwrap_err()
                .to_string()
                .contains("not mounted read-only")
        );
        validate_pmem_mount(&storage, target.to_str().unwrap(), true, false, &sysfs_path).unwrap();
        nix::mount::mount(
            None::<&str>,
            &target,
            None::<&str>,
            nix::mount::MsFlags::MS_BIND
                | nix::mount::MsFlags::MS_REMOUNT
                | nix::mount::MsFlags::MS_RDONLY,
            None::<&str>,
        )
        .unwrap();
        validate_pmem_mount(&storage, target.to_str().unwrap(), true, true, &sysfs_path).unwrap();
        storage.options = vec!["rw".into()];
        assert!(
            validate_pmem_mount(&storage, target.to_str().unwrap(), true, true, &sysfs_path)
                .is_err()
        );
        drop(guard);
    }

    #[test]
    fn pmem_identity_follows_partitions_and_device_mapper_backing_devices() {
        let sysfs = tempfile::tempdir().unwrap();
        let sysfs_path = sysfs.path().canonicalize().unwrap();
        let sysfs = sysfs_path.as_path();
        let nd = sysfs.join("bus/nd");
        let namespace = sysfs.join("devices/namespace");
        let disk = namespace.join("block/renamed-disk");
        let partition = disk.join("partition");
        let ordinary = sysfs.join("devices/ordinary");
        let mapper = sysfs.join("devices/mapper");
        let mapper_partition = mapper.join("partition");
        for path in [
            &nd,
            &partition,
            &ordinary,
            &mapper.join("slaves"),
            &mapper_partition,
            &sysfs.join("dev/block"),
        ] {
            fs::create_dir_all(path).unwrap();
        }
        std::os::unix::fs::symlink(&nd, namespace.join("subsystem")).unwrap();
        fs::write(partition.join("dev"), "259:3\n").unwrap();
        fs::write(mapper.join("dev"), "253:0\n").unwrap();
        for (number, target) in [
            ("259:2", &disk),
            ("259:3", &partition),
            ("8:0", &ordinary),
            ("253:0", &mapper),
            ("259:4", &mapper_partition),
        ] {
            std::os::unix::fs::symlink(target, sysfs.join("dev/block").join(number)).unwrap();
        }
        std::os::unix::fs::symlink(&partition, mapper.join("slaves/backing")).unwrap();
        std::os::unix::fs::symlink(&mapper, mapper.join("slaves/cycle")).unwrap();
        for number in ["259:2", "259:3", "253:0", "259:4"] {
            assert!(is_pmem_device(number, sysfs).unwrap());
            for options in [vec![], vec!["ro", "rw"], vec!["rw", "ro"]] {
                let readonly = options.last() == Some(&"ro");
                let storage = Storage {
                    driver: DRIVER_BLK_PCI_TYPE.into(),
                    source: "/dev/not-named-pmem".into(),
                    options: options.into_iter().map(String::from).collect(),
                    ..Default::default()
                };
                assert_eq!(
                    validate_resolved_block_storage(&storage, number, true, sysfs).is_ok(),
                    readonly
                );
                validate_resolved_block_storage(&storage, number, false, sysfs).unwrap();
                if readonly {
                    let storage = Storage {
                        driver_options: vec![KATA_BLOCK_VOLUME_CREATE_FS.into()],
                        ..storage
                    };
                    assert!(
                        validate_resolved_block_storage(&storage, number, true, sysfs)
                            .unwrap_err()
                            .to_string()
                            .contains("formatted")
                    );
                }
            }
        }
        assert!(!is_pmem_device("8:0", sysfs).unwrap());
        assert!(!is_pmem_device("0:23", sysfs).unwrap());
        assert!(is_pmem_device("259:99", sysfs).is_err());
        fs::remove_file(mapper.join("slaves/backing")).unwrap();
        assert!(!is_pmem_device("253:0", sysfs).unwrap());
    }

    #[test]
    fn pmem_requires_effective_readonly_options_only_when_enabled() {
        for driver in [DRIVER_NVDIMM_TYPE, DRIVER_BLK_PCI_TYPE] {
            for hardened in [false, true] {
                for (options, readonly) in [
                    (vec![], false),
                    (vec!["rw"], false),
                    (vec!["ro", "rw"], false),
                    (vec!["rw", "ro", "dax"], true),
                ] {
                    let storage = Storage {
                        driver: driver.into(),
                        options: options.into_iter().map(String::from).collect(),
                        ..Default::default()
                    };
                    assert_eq!(
                        validate_pmem_storage(&storage, hardened).is_ok(),
                        !hardened || driver != DRIVER_NVDIMM_TYPE || readonly
                    );
                }
            }
        }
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

        let sandbox = Arc::new(tokio::sync::Mutex::new(
            crate::sandbox::Sandbox::new(&logger).unwrap(),
        ));
        let ctx = StorageContext {
            cid: &None,
            is_pod_sandbox: false,
            logger: &logger,
            sandbox: &sandbox,
        };
        let error = handle_block_storage(&ctx, &storage, "1:3")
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

            let sandbox = Arc::new(tokio::sync::Mutex::new(
                crate::sandbox::Sandbox::new(&logger).unwrap(),
            ));
            let ctx = StorageContext {
                cid: &None,
                is_pod_sandbox: false,
                logger: &logger,
                sandbox: &sandbox,
            };
            let result = handle_block_storage(&ctx, &storage, "1:3").await;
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
        handle_block_storage(ctx, &storage, &dev_num).await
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

        handle_block_storage(ctx, &storage, &dev_num).await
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
        handle_block_storage(ctx, &storage, &dev_num).await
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
        handle_block_storage(ctx, &storage, &dev_num).await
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
        validate_pmem_storage(&storage, crate::AGENT_CONFIG.guest_device_hardening)?;
        // Retrieve the device for pmem storage
        wait_for_pmem_device(ctx.sandbox, &storage.source).await?;

        common_storage_handler(ctx, &storage).await
    }
}
