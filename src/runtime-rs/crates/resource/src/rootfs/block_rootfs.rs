// Copyright (c) 2019-2022 Alibaba Cloud
// Copyright (c) 2019-2022 Ant Group
//
// SPDX-License-Identifier: Apache-2.0
//

use super::{Rootfs, ROOTFS};
use crate::{
    block_device::agent_storage_source_from_block_config,
    share_fs::{do_get_guest_path, do_get_host_path},
};
use agent::Storage;
use anyhow::{anyhow, Context, Result};
use async_trait::async_trait;
use hypervisor::{
    device::{
        device_manager::{do_handle_device, get_block_device_info, DeviceManager},
        DeviceConfig, DeviceType,
    },
    BlockConfigModern, BlockDeviceAio,
};
use kata_types::config::hypervisor::VIRTIO_PMEM;
use kata_types::fs::VM_ROOTFS_FILESYSTEM_XFS;
use kata_types::mount::{Mount, KATA_VIRTUAL_VOLUME_PREFIX};
use nix::sys::stat::{self, SFlag};
use oci_spec::runtime as oci;
use std::fs;
use tokio::sync::RwLock;

use super::virtual_volume::get_raw_block_virtual_volume;

const BLOCKFILE_ROOTFS_FLAG: &str = "loop";

pub(crate) struct BlockRootfs {
    guest_path: String,
    device_id: String,
    mount: oci::Mount,
    storage: Option<agent::Storage>,
}

impl BlockRootfs {
    pub async fn new(
        d: &RwLock<DeviceManager>,
        sid: &str,
        cid: &str,
        dev_id: u64,
        rootfs: &Mount,
    ) -> Result<Self> {
        let container_path = do_get_guest_path(ROOTFS, cid, false, false);
        let host_path = do_get_host_path(ROOTFS, sid, cid, false, false);
        // Create rootfs dir on host to make sure mount point in guest exists, as readonly dir is
        // shared to guest via virtiofs, and guest is unable to create rootfs dir.
        fs::create_dir_all(&host_path)
            .map_err(|e| anyhow!("failed to create rootfs dir {}: {:?}", host_path, e))?;

        let blkdev_info = get_block_device_info(d).await;
        let block_driver = blkdev_info.block_device_driver.clone();
        let block_device_config = &mut BlockConfigModern {
            major: stat::major(dev_id) as i64,
            minor: stat::minor(dev_id) as i64,
            driver_option: block_driver.clone(),
            path_on_host: rootfs.source.clone(),
            blkdev_aio: BlockDeviceAio::new(&blkdev_info.block_device_aio),
            num_queues: blkdev_info.num_queues,
            queue_size: blkdev_info.queue_size,
            logical_sector_size: blkdev_info.block_device_logical_sector_size,
            physical_sector_size: blkdev_info.block_device_physical_sector_size,
            ..Default::default()
        };

        // create and insert block device into Kata VM
        let device_info = do_handle_device(
            d,
            &DeviceConfig::BlockCfgModern(block_device_config.clone()),
        )
        .await
        .context("do handle device failed.")?;

        let mut storage = Storage {
            fs_type: rootfs.fs_type.clone(),
            mount_point: container_path.clone(),
            options: rootfs.options.clone(),
            ..Default::default()
        };

        // XFS rootfs: add 'nouuid' to avoid UUID conflicts when the same
        // disk image is mounted across multiple VMs/containers.
        // This allows mounting XFS volumes that share the same UUID.
        if rootfs.fs_type == VM_ROOTFS_FILESYSTEM_XFS {
            // Add nouuid to existing options if not already present
            if !storage.options.iter().any(|opt| opt == "nouuid") {
                storage.options.push("nouuid".to_string());
            }
        }

        let mut device_id: String = "".to_owned();
        if let DeviceType::BlockModern(device_mod) = device_info {
            let device = device_mod.lock().await.clone();
            if block_driver == VIRTIO_PMEM {
                return Err(anyhow!(
                    "Complete support for block driver {} has not been implemented yet",
                    block_driver
                ));
            }

            storage.driver = device.config.driver_option.clone();
            storage.source = agent_storage_source_from_block_config(&device.config)?;
            device_id = device.device_id;
        }

        Ok(Self {
            guest_path: container_path.clone(),
            device_id,
            mount: oci::Mount::default(),
            storage: Some(storage),
        })
    }
}

#[async_trait]
impl Rootfs for BlockRootfs {
    async fn get_guest_rootfs_path(&self) -> Result<String> {
        Ok(self.guest_path.clone())
    }

    async fn get_rootfs_mount(&self) -> Result<Vec<oci::Mount>> {
        Ok(vec![self.mount.clone()])
    }

    async fn get_storage(&self) -> Option<Vec<Storage>> {
        self.storage.clone().map(|s| vec![s])
    }

    async fn get_device_ids(&self) -> Result<Vec<String>> {
        Ok(vec![self.device_id.clone()])
    }

    async fn cleanup(&self, device_manager: &RwLock<DeviceManager>) -> Result<()> {
        device_manager
            .write()
            .await
            .try_remove_device(&self.device_id)
            .await
    }
}

pub(crate) fn is_block_rootfs(m: &Mount) -> Option<(u64, Mount)> {
    // A raw block Kata virtual volume (e.g. a nydus tarfs block export
    // carrying the `layer_raw_block` volume type) embeds the real block file
    // path in the volume metadata, while the presented mount may be an
    // overlay placeholder whose own source does not point at the block file.
    // Resolve the block file from the volume metadata and attach it through
    // the regular file path below, without requiring the "loop" option: the
    // volume metadata already states the filesystem type and mount options.
    if let Some(virt_volume) = get_raw_block_virtual_volume(m) {
        if virt_volume.source.is_empty() {
            return None;
        }

        return match stat::stat(virt_volume.source.as_str()) {
            Ok(fstat) if SFlag::from_bits_truncate(fstat.st_mode) == SFlag::S_IFREG => {
                // Use the block file's inode as the device id, which can make sure it's unique.
                let dev_id = fstat.st_ino;

                // Build the rootfs mount from the volume metadata: the real
                // block file as source, with the volume's filesystem type and
                // mount options. The host-side virtual volume metadata option
                // is dropped, so the guest only sees the real mount options.
                let mut volume = m.clone();
                volume.source = virt_volume.source.clone();
                volume.fs_type = virt_volume.fs_type.clone();
                volume.options = virt_volume
                    .options
                    .iter()
                    .filter(|o| !o.starts_with(KATA_VIRTUAL_VOLUME_PREFIX))
                    .cloned()
                    .collect();

                Some((dev_id, volume))
            }
            _ => None,
        };
    }

    if m.source.is_empty() {
        return None;
    }

    match stat::stat(m.source.as_str()) {
        Ok(fstat) => {
            if SFlag::from_bits_truncate(fstat.st_mode) == SFlag::S_IFBLK {
                let dev_id = fstat.st_rdev;
                let mut volume = m.clone();

                //clear the volume resource thus the block device will use the dev_id
                //to find the device's host path;
                volume.source = String::new();
                return Some((dev_id, volume));
            }

            if SFlag::from_bits_truncate(fstat.st_mode) == SFlag::S_IFREG
                && m.options.contains(&BLOCKFILE_ROOTFS_FLAG.to_string())
            {
                //use the block file's inode as the device id, which can make sure it's unique.
                let dev_id = fstat.st_ino;
                let options = m
                    .options
                    .clone()
                    .into_iter()
                    .filter(|o| !o.eq(BLOCKFILE_ROOTFS_FLAG))
                    .collect();

                //discard the blockfile rootfs's mount option "loop"
                let mut volume = m.clone();
                volume.options = options;

                return Some((dev_id, volume));
            }
        }
        Err(_) => return None,
    };
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use kata_types::mount::{KataVirtualVolume, KATA_VIRTUAL_VOLUME_LAYER_RAW_BLOCK};
    use std::io::Write;
    use std::path::PathBuf;

    /// Create a regular file standing in for a raw block image and return
    /// its path together with its inode number.
    fn create_block_file(name: &str) -> (tempfile::NamedTempFile, u64) {
        let file = tempfile::Builder::new().prefix(name).tempfile().unwrap();
        file.as_file().write_all(b"raw block image").unwrap();
        let dev_id = stat::stat(file.path()).unwrap().st_ino;
        (file, dev_id)
    }

    /// Build the base64 encoded `layer_raw_block` volume metadata option as
    /// nydus-snapshotter's tarfs block export embeds it in the mount options.
    fn raw_block_volume_option(source: &str, options: &[&str]) -> String {
        let virt_volume = KataVirtualVolume {
            volume_type: KATA_VIRTUAL_VOLUME_LAYER_RAW_BLOCK.to_string(),
            source: source.to_string(),
            fs_type: "erofs".to_string(),
            options: options.iter().map(|o| (*o).to_string()).collect(),
            ..Default::default()
        };
        format!(
            "{}{}",
            KATA_VIRTUAL_VOLUME_PREFIX,
            virt_volume.to_base64().unwrap()
        )
    }

    #[test]
    fn test_is_block_rootfs_raw_block_volume_direct() {
        let (file, dev_id) = create_block_file("kata-block-rootfs-direct");
        let source = file.path().display().to_string();
        let mount = Mount {
            source: source.clone(),
            destination: PathBuf::from("/"),
            fs_type: "erofs".to_string(),
            options: vec![raw_block_volume_option(&source, &["ro"])],
            ..Default::default()
        };

        let result = is_block_rootfs(&mount).unwrap();
        assert_eq!(result.0, dev_id);
        assert_eq!(result.1.source, source);
        assert_eq!(result.1.fs_type, "erofs");
        assert_eq!(result.1.options, vec!["ro".to_string()]);
    }

    #[test]
    fn test_is_block_rootfs_raw_block_volume_overlay_placeholder() {
        // With nydus-snapshotter tarfs block export, the mount presented to
        // Kata is an overlay placeholder: the block file path only exists in
        // the embedded volume metadata.
        let (file, dev_id) = create_block_file("kata-block-rootfs-placeholder");
        let source = file.path().display().to_string();
        let mount = Mount {
            source: "overlay".to_string(),
            destination: PathBuf::from("/"),
            fs_type: "fuse.nydus-overlayfs".to_string(),
            options: vec![
                "workdir=/var/lib/containerd/io.containerd.snapshotter.v1.nydus/work".to_string(),
                "upperdir=/var/lib/containerd/nydus/upper".to_string(),
                "lowerdir=/var/lib/containerd/nydus/lower".to_string(),
                raw_block_volume_option(&source, &["ro"]),
            ],
            ..Default::default()
        };

        let result = is_block_rootfs(&mount).unwrap();
        assert_eq!(result.0, dev_id);
        // The block mount is built from the volume metadata.
        assert_eq!(result.1.source, source);
        assert_eq!(result.1.fs_type, "erofs");
        // The host-side virtual volume metadata option is stripped, and the
        // real mount options from the volume metadata are preserved.
        assert!(result
            .1
            .options
            .iter()
            .all(|o| !o.starts_with(KATA_VIRTUAL_VOLUME_PREFIX)));
        assert_eq!(result.1.options, vec!["ro".to_string()]);
    }

    #[test]
    fn test_is_block_rootfs_raw_block_volume_missing_file() {
        let mount = Mount {
            source: "overlay".to_string(),
            destination: PathBuf::from("/"),
            fs_type: "fuse.nydus-overlayfs".to_string(),
            options: vec![raw_block_volume_option("/nonexistent/layer.disk", &["ro"])],
            ..Default::default()
        };
        assert!(is_block_rootfs(&mount).is_none());
    }

    #[test]
    fn test_is_block_rootfs_loop_option_regression() {
        let (file, dev_id) = create_block_file("kata-block-rootfs-loop");

        // A regular file with the "loop" option is still accepted, and the
        // "loop" option is discarded.
        let source = file.path().display().to_string();
        let mount = Mount {
            source: source.clone(),
            destination: PathBuf::from("/"),
            fs_type: "ext4".to_string(),
            options: vec!["loop".to_string()],
            ..Default::default()
        };
        let result = is_block_rootfs(&mount).unwrap();
        assert_eq!(result.0, dev_id);
        assert_eq!(result.1.source, source);
        assert_eq!(result.1.fs_type, "ext4");
        assert!(!result.1.options.contains(&"loop".to_string()));

        // A regular file without the "loop" option and without a raw block
        // volume metadata is still rejected.
        let mount = Mount {
            source,
            destination: PathBuf::from("/"),
            fs_type: "ext4".to_string(),
            ..Default::default()
        };
        assert!(is_block_rootfs(&mount).is_none());
    }
}
