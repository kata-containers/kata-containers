// Copyright (c) 2019 Ant Financial
// Copyright (c) 2023 Alibaba Cloud
//
// SPDX-License-Identifier: Apache-2.0
//

use std::fs;
use std::fs::OpenOptions;
use std::io::Write;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::Path;
use std::sync::Arc;

use anyhow::{anyhow, Context, Result};
use kata_sys_util::mount::parse_mount_options;
use kata_types::mount::{StorageDevice, KATA_MOUNT_OPTION_FS_GID};
use nix::unistd::Gid;
use protocols::agent::Storage;
use slog::Logger;
use tokio::sync::Mutex;
use tracing::instrument;

use crate::mount::baremount;
use crate::sandbox::Sandbox;
use crate::storage::{
    mount_storage, new_device, parse_options, set_ownership, StorageContext, StorageHandler,
    MODE_SETGID,
};
use kata_types::device::DRIVER_EPHEMERAL_TYPE;

const FS_TYPE_HUGETLB: &str = "hugetlbfs";
const FS_GID_EQ: &str = "fsgid=";
const SYS_FS_HUGEPAGES_PREFIX: &str = "/sys/kernel/mm/hugepages";

// Mount options may arrive as individual entries ("noexec", "mode=1777")
// or as a single comma-separated entry ("noexec,nosuid,mode=1777"), as
// produced for the sandbox /dev/shm. Expand them so that each option can
// be handled on its own.
fn expand_mount_options(options: &[String]) -> Vec<String> {
    options
        .iter()
        .flat_map(|option| option.split(','))
        .map(str::trim)
        .filter(|option| !option.is_empty())
        .map(ToOwned::to_owned)
        .collect()
}

// "fsgid" is a Kata-specific option used to set the mount point group; it
// is not a valid mount option for the filesystem itself. Remove only that
// option and preserve everything else (noexec, nosuid, nodev, mode, size,
// ...) so it reaches the mount syscall.
fn mount_options_without_fsgid(options: &[String]) -> Vec<String> {
    expand_mount_options(options)
        .into_iter()
        .filter(|option| option != KATA_MOUNT_OPTION_FS_GID && !option.starts_with(FS_GID_EQ))
        .collect()
}

#[derive(Debug)]
pub struct EphemeralHandler {}

#[async_trait::async_trait]
impl StorageHandler for EphemeralHandler {
    #[instrument]
    fn driver_types(&self) -> &[&str] {
        &[DRIVER_EPHEMERAL_TYPE]
    }

    #[instrument]
    async fn create_device(
        &self,
        mut storage: Storage,
        ctx: &mut StorageContext,
    ) -> Result<Arc<dyn StorageDevice>> {
        // hugetlbfs
        let opts = if storage.fstype == FS_TYPE_HUGETLB {
            info!(ctx.logger, "handle hugetlbfs storage");
            // Allocate hugepages before mount
            // /sys/kernel/mm/hugepages/hugepages-1048576kB/nr_hugepages
            // /sys/kernel/mm/hugepages/hugepages-2048kB/nr_hugepages
            // options eg "pagesize=2097152,size=524288000"(2M, 500M)
            Self::allocate_hugepages(ctx.logger, &storage.options.to_vec())
                .context("allocate hugepages")?;
            Default::default()
        } else if !storage.options.is_empty() {
            // Extract "fsgid" for the ownership handling below, but keep
            // the remaining mount options instead of dropping them all.
            let expanded_options = expand_mount_options(&storage.options);
            let opts = parse_options(&expanded_options);
            storage.options = mount_options_without_fsgid(&storage.options).into();
            opts
        } else {
            Default::default()
        };

        let mount = mount_storage(ctx.logger, &storage)?;
        set_ownership(ctx.logger, &storage)?;

        if let Some(fsgid) = opts.get(KATA_MOUNT_OPTION_FS_GID) {
            let gid = fsgid.parse::<u32>()?;

            nix::unistd::chown(storage.mount_point.as_str(), None, Some(Gid::from_raw(gid)))?;

            let meta = fs::metadata(&storage.mount_point)?;
            let mut permission = meta.permissions();

            let o_mode = meta.mode() | MODE_SETGID;
            permission.set_mode(o_mode);
            fs::set_permissions(&storage.mount_point, permission)?;
        }

        let device = new_device("".to_string())?;
        *ctx.mount = Some(mount);
        Ok(device)
    }
}

impl EphemeralHandler {
    // Allocate hugepages by writing to sysfs
    fn allocate_hugepages(logger: &Logger, options: &[String]) -> Result<()> {
        info!(logger, "mounting hugePages storage options: {:?}", options);

        let (pagesize, size) = Self::get_pagesize_and_size_from_option(options)
            .context(format!("parse mount options: {:?}", options))?;

        info!(
            logger,
            "allocate hugepages. pageSize: {}, size: {}", pagesize, size
        );

        // sysfs entry is always of the form hugepages-${pagesize}kB
        // Ref: https://www.kernel.org/doc/Documentation/vm/hugetlbpage.txt
        let path = Path::new(SYS_FS_HUGEPAGES_PREFIX)
            .join(format!("hugepages-{}kB", pagesize / 1024))
            .join("nr_hugepages");

        // write numpages to nr_hugepages file.
        let numpages = format!("{}", size / pagesize);
        info!(logger, "write {} pages to {:?}", &numpages, &path);

        let mut file = OpenOptions::new()
            .write(true)
            .open(&path)
            .context(format!("open nr_hugepages directory {:?}", path))?;

        file.write_all(numpages.as_bytes())
            .context(format!("write nr_hugepages failed: {:?}", path))?;

        // Even if the write succeeds, the kernel isn't guaranteed to be
        // able to allocate all the pages we requested.  Verify that it
        // did.
        let verify = fs::read_to_string(&path).context(format!("reading {:?}", path))?;
        let allocated = verify
            .trim_end()
            .parse::<u64>()
            .map_err(|_| anyhow!("Unexpected text {:?} in {:?}", verify, path))?;
        if allocated != size / pagesize {
            return Err(anyhow!(
                "Only allocated {} of {} hugepages of size {}",
                allocated,
                numpages,
                pagesize
            ));
        }

        Ok(())
    }

    // Parse filesystem options string to retrieve hugepage details
    // options eg "pagesize=2048,size=107374182"
    fn get_pagesize_and_size_from_option(options: &[String]) -> Result<(u64, u64)> {
        let mut pagesize_str: Option<&str> = None;
        let mut size_str: Option<&str> = None;

        for option in options {
            let vars: Vec<&str> = option.trim().split(',').collect();

            for var in vars {
                if let Some(stripped) = var.strip_prefix("pagesize=") {
                    pagesize_str = Some(stripped);
                } else if let Some(stripped) = var.strip_prefix("size=") {
                    size_str = Some(stripped);
                }

                if pagesize_str.is_some() && size_str.is_some() {
                    break;
                }
            }
        }

        if pagesize_str.is_none() || size_str.is_none() {
            return Err(anyhow!("no pagesize/size options found"));
        }

        let pagesize = pagesize_str
            .unwrap()
            .parse::<u64>()
            .context(format!("parse pagesize: {:?}", pagesize_str))?;
        let size = size_str
            .unwrap()
            .parse::<u64>()
            .context(format!("parse size: {:?}", size_str))?;

        Ok((pagesize, size))
    }
}

// update_ephemeral_mounts takes a list of ephemeral mounts and remounts them
// with mount options passed by the caller
#[instrument]
pub async fn update_ephemeral_mounts(
    logger: Logger,
    storages: &[Storage],
    _sandbox: &Arc<Mutex<Sandbox>>,
) -> Result<()> {
    for storage in storages {
        let handler_name = &storage.driver;
        let logger = logger.new(o!(
            "msg" => "updating tmpfs storage",
            "subsystem" => "storage",
            "storage-type" => handler_name.to_owned()));

        match handler_name.as_str() {
            DRIVER_EPHEMERAL_TYPE => {
                fs::create_dir_all(&storage.mount_point)?;

                if storage.options.is_empty() {
                    continue;
                } else {
                    // assume that fsGid has already been set; remove it
                    // wherever it appears, including inside a
                    // comma-separated option entry, and keep the rest
                    let mount_path = Path::new(&storage.mount_point);
                    let src_path = Path::new(&storage.source);
                    let mount_options = mount_options_without_fsgid(&storage.options);
                    let opts: Vec<&String> = mount_options.iter().collect();
                    let (flags, options) = parse_mount_options(&opts)?;

                    info!(logger, "mounting storage";
                        "mount-source" => src_path.display(),
                        "mount-destination" => mount_path.display(),
                        "mount-fstype"  => storage.fstype.as_str(),
                        "mount-options" => options.as_str(),
                    );

                    baremount(
                        src_path,
                        mount_path,
                        storage.fstype.as_str(),
                        flags,
                        options.as_str(),
                        &logger,
                    )?;
                }
            }
            _ => {
                return Err(anyhow!(
                    "Unsupported storage type for syncing mounts {}. Only ephemeral storage update is supported",
                    storage.driver
                ));
            }
        };
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_mount_options_without_fsgid() {
        let cases: Vec<(Vec<&str>, Vec<&str>)> = vec![
            // Composite entry, as produced for the sandbox /dev/shm
            (
                vec!["noexec,nosuid,nodev,mode=1777,size=65536k"],
                vec!["noexec", "nosuid", "nodev", "mode=1777", "size=65536k"],
            ),
            // fsgid inside a composite entry
            (
                vec!["fsgid=1234,noexec", "nosuid,mode=1777"],
                vec!["noexec", "nosuid", "mode=1777"],
            ),
            (
                vec!["mode=1777,fsgid=1234,size=65536k,nodev"],
                vec!["mode=1777", "size=65536k", "nodev"],
            ),
            // Individual entries
            (
                vec!["noexec", "fsgid=1234", "size=1g"],
                vec!["noexec", "size=1g"],
            ),
            (vec!["fsgid=1234"], vec![]),
            (vec!["fsgid", "noexec"], vec!["noexec"]),
            // Empty segments are dropped
            (vec!["", ",", "noexec,,nosuid,"], vec!["noexec", "nosuid"]),
        ];

        for (input, expected) in cases {
            let input: Vec<String> = input.into_iter().map(ToOwned::to_owned).collect();
            assert_eq!(mount_options_without_fsgid(&input), expected);
        }

        // fsgid must still be extractable from a composite entry
        let expanded = expand_mount_options(&["noexec,fsgid=1234,mode=1777".to_string()]);
        assert_eq!(
            parse_options(&expanded)
                .get(KATA_MOUNT_OPTION_FS_GID)
                .map(String::as_str),
            Some("1234")
        );
    }

    #[tokio::test]
    async fn test_ephemeral_mount_rollback_on_invalid_fsgid() {
        test_utils::skip_if_not_root!();

        let logger = slog::Logger::root(slog::Discard, o!());
        let sandbox = Arc::new(Mutex::new(Sandbox::new(&logger).unwrap()));
        let root = tempfile::tempdir().unwrap();
        let mount_point = root.path().join("mount").to_str().unwrap().to_string();
        let storage = Storage {
            driver: DRIVER_EPHEMERAL_TYPE.to_string(),
            source: "tmpfs".to_string(),
            fstype: "tmpfs".to_string(),
            mount_point: mount_point.clone(),
            options: vec!["fsgid=invalid".to_string()],
            ..Default::default()
        };
        scopeguard::defer! {
            if crate::mount::is_mounted(&mount_point).unwrap() {
                nix::mount::umount(mount_point.as_str()).unwrap();
            }
        }

        let error = crate::storage::add_storages(logger, vec![storage], &sandbox, None, false)
            .await
            .unwrap_err();
        assert!(error.downcast_ref::<std::num::ParseIntError>().is_some());
        assert!(!crate::mount::is_mounted(&mount_point).unwrap());
        assert!(!sandbox.lock().await.storages.contains_key(&mount_point));
    }

    #[test]
    fn test_get_pagesize_and_size_from_option() {
        let expected_pagesize = 2048;
        let expected_size = 107374182;
        let expected = (expected_pagesize, expected_size);

        let data = vec![
            // (input, expected, is_ok)
            ("size-1=107374182,pagesize-1=2048", expected, false),
            ("size-1=107374182,pagesize=2048", expected, false),
            ("size=107374182,pagesize-1=2048", expected, false),
            ("size=107374182,pagesize=abc", expected, false),
            ("size=abc,pagesize=2048", expected, false),
            ("size=,pagesize=2048", expected, false),
            ("size=107374182,pagesize=", expected, false),
            ("size=107374182,pagesize=2048", expected, true),
            ("pagesize=2048,size=107374182", expected, true),
            ("foo=bar,pagesize=2048,size=107374182", expected, true),
            (
                "foo=bar,pagesize=2048,foo1=bar1,size=107374182",
                expected,
                true,
            ),
            (
                "pagesize=2048,foo1=bar1,foo=bar,size=107374182",
                expected,
                true,
            ),
            (
                "foo=bar,pagesize=2048,foo1=bar1,size=107374182,foo2=bar2",
                expected,
                true,
            ),
            (
                "foo=bar,size=107374182,foo1=bar1,pagesize=2048",
                expected,
                true,
            ),
        ];

        for case in data {
            let input = case.0;
            let r = EphemeralHandler::get_pagesize_and_size_from_option(&[input.to_string()]);

            let is_ok = case.2;
            if is_ok {
                let expected = case.1;
                let (pagesize, size) = r.unwrap();
                assert_eq!(expected.0, pagesize);
                assert_eq!(expected.1, size);
            } else {
                assert!(r.is_err());
            }
        }
    }
}
