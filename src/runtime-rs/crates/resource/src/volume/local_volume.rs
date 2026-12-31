// Copyright (c) 2025 Ant Group
//
// SPDX-License-Identifier: Apache-2.0
//

use std::path::{Path, PathBuf};

use crate::{rootfs::ROOTFS, share_fs::do_get_guest_local_path};

use super::Volume;
use anyhow::{anyhow, Context, Result};
use async_trait::async_trait;
use hypervisor::device::device_manager::DeviceManager;
use kata_sys_util::mount::get_mount_path;
use kata_types::mount::KATA_K8S_LOCAL_STORAGE_TYPE;
use nix::sys::stat::stat;
use oci_spec::runtime as oci;
use tokio::sync::RwLock;

/// Allocating an FSGroup that owns the pod's volumes
const FS_GID: &str = "fsgid";

#[derive(Debug)]
pub(crate) struct LocalStorage {
    mounts: Vec<oci::Mount>,
    storage: Option<agent::Storage>,
}

impl LocalStorage {
    pub(crate) fn new(m: &oci::Mount, sid: &str, cid: &str) -> Result<Self> {
        if m.source().is_none() {
            return Err(anyhow!(format!(
                "got a wrong volume without source: {:?}",
                m
            )));
        }

        let source = &get_mount_path(m.source());
        let file_stat = stat(Path::new(source))?;
        let mut dir_options = vec!["mode=0777".to_string()];

        // if volume's gid isn't root group(default group), this means there's
        // an specific fsGroup is set on this local volume, then it should pass
        // to guest.
        if file_stat.st_gid != 0 {
            dir_options.push(format!("{}={}", FS_GID, file_stat.st_gid));
        }

        let file_name = Path::new(source)
            .file_name()
            .context(format!("get file name from {:?}", m.source()))?;

        // Set the mount source path to a the desired directory point in the VM.
        // In this case it is located in the sandbox directory.
        // We rely on the fact that the first container in the VM has the same ID as the sandbox ID.
        // In Kubernetes, this is usually the pause container and we depend on it existing for
        // local directories to work.
        let source = PathBuf::from(do_get_guest_local_path(ROOTFS, sid, false, false))
            .join(KATA_K8S_LOCAL_STORAGE_TYPE)
            .join(file_name)
            .into_os_string()
            .into_string()
            .map_err(|e| anyhow!("failed to get local path {:?}", e))?;

        // Create a storage struct so that kata agent is able to create
        // tmpfs backed volume inside the VM
        let local_storage = agent::Storage {
            driver: String::from(KATA_K8S_LOCAL_STORAGE_TYPE),
            driver_options: Vec::new(),
            source: String::from(KATA_K8S_LOCAL_STORAGE_TYPE),
            fs_type: String::from(KATA_K8S_LOCAL_STORAGE_TYPE),
            fs_group: None,
            options: dir_options,
            mount_point: source.clone(),
            shared: false,
        };

        let mounts: Vec<oci::Mount> = if sid != cid {
            let mut mount = oci::Mount::default();
            mount.set_destination(m.destination().clone());
            mount.set_typ(Some(KATA_K8S_LOCAL_STORAGE_TYPE.to_string()));
            mount.set_source(Some(PathBuf::from(&source)));
            mount.set_options(m.options().clone());
            vec![mount]
        } else {
            vec![]
        };

        Ok(Self {
            mounts,
            storage: Some(local_storage),
        })
    }
}

#[async_trait]
impl Volume for LocalStorage {
    fn get_volume_mount(&self) -> anyhow::Result<Vec<oci::Mount>> {
        Ok(self.mounts.clone())
    }

    fn get_storage(&self) -> Result<Vec<agent::Storage>> {
        let s = if let Some(s) = self.storage.as_ref() {
            vec![s.clone()]
        } else {
            vec![]
        };
        Ok(s)
    }

    async fn cleanup(&self, _device_manager: &RwLock<DeviceManager>) -> Result<()> {
        // TODO: Clean up LocalStorage
        warn!(sl!(), "Cleaning up LocalStorage is no need.");
        Ok(())
    }

    fn get_device_id(&self) -> Result<Option<String>> {
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ROOTLESS_LOCAL_STORAGE_TEST_ENV: &str = "KATA_TEST_ROOTLESS_LOCAL_STORAGE";

    #[test]
    fn test_rootless_local_storage_uses_guest_rootfs_path() {
        if std::env::var_os(ROOTLESS_LOCAL_STORAGE_TEST_ENV).is_some() {
            kata_types::rootless::set_rootless(true);

            let volume_dir = tempfile::tempdir().unwrap();
            let source = volume_dir.path().join("scratch");
            std::fs::create_dir(&source).unwrap();
            let mut mount = oci::Mount::default();
            mount.set_source(Some(source));

            let volume = LocalStorage::new(&mount, "test-sandbox", "test-container").unwrap();
            let expected =
                "/run/kata-containers/shared/containers/passthrough/test-sandbox/rootfs/local/scratch";

            let mounts = volume.get_volume_mount().unwrap();
            assert_eq!(mounts[0].source().as_deref(), Some(Path::new(expected)));

            let storages = volume.get_storage().unwrap();
            assert_eq!(storages[0].mount_point, expected);
            return;
        }

        // Rootless state is process-global, so isolate it from parallel tests.
        let runtime_dir = tempfile::tempdir().unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .arg("test_rootless_local_storage_uses_guest_rootfs_path")
            .arg("--test-threads=1")
            .env(ROOTLESS_LOCAL_STORAGE_TEST_ENV, "1")
            .env("XDG_RUNTIME_DIR", runtime_dir.path())
            .output()
            .unwrap();

        assert!(
            output.status.success(),
            "isolated local storage test failed:\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }
}
