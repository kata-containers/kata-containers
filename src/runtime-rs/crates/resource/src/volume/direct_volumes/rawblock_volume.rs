// Copyright (c) 2023 Alibaba Cloud
// Copyright (c) 2023 Ant Group
//
// SPDX-License-Identifier: Apache-2.0
//

use anyhow::{anyhow, Context, Result};
use async_trait::async_trait;
use hypervisor::{
    device::{
        device_manager::{do_handle_device, get_block_device_info, DeviceManager},
        DeviceConfig,
    },
    BlockConfigModern, BlockDeviceAio,
};
use kata_types::{config::hypervisor::BlockDeviceInfo, mount::DirectVolumeMountInfo};
use nix::sys::{stat, stat::SFlag};
use oci_spec::runtime as oci;
use tokio::sync::RwLock;

use crate::volume::{
    direct_volumes::KATA_DIRECT_VOLUME_TYPE,
    utils::{handle_block_volume, is_block_device_readonly},
    Volume,
};

#[derive(Clone)]
pub(crate) struct RawblockVolume {
    storage: Option<agent::Storage>,
    mount: oci::Mount,
    device_id: String,
}

impl RawblockVolume {
    fn block_device_config(
        blkdev_info: &BlockDeviceInfo,
        mount_info: &DirectVolumeMountInfo,
        read_only: bool,
    ) -> Result<BlockConfigModern> {
        // check volume type
        if mount_info.volume_type != KATA_DIRECT_VOLUME_TYPE {
            return Err(anyhow!(
                "volume type {:?} is invalid",
                mount_info.volume_type
            ));
        }

        let fstat = stat::stat(mount_info.device.as_str())
            .with_context(|| format!("stat volume device file: {}", mount_info.device.clone()))?;
        if SFlag::from_bits_truncate(fstat.st_mode) != SFlag::S_IFREG
            && SFlag::from_bits_truncate(fstat.st_mode) != SFlag::S_IFBLK
        {
            return Err(anyhow!(
                "invalid volume device {:?} for volume type {:?}",
                mount_info.device,
                mount_info.volume_type
            ));
        }

        // For a real block device, honor its host read-only flag (BLKROGET) in
        // addition to the mount-derived intent, so a device marked read-only on
        // the host is exposed read-only to the guest. (Not applicable to
        // regular-file backed images.)
        let read_only = read_only
            || (SFlag::from_bits_truncate(fstat.st_mode) == SFlag::S_IFBLK
                && is_block_device_readonly(mount_info.device.as_str()).unwrap_or_else(|e| {
                    warn!(
                        sl!(),
                        "could not query block device read-only flag for {}: {:?}",
                        mount_info.device,
                        e
                    );
                    false
                }));

        Ok(BlockConfigModern {
            path_on_host: mount_info.device.clone(),
            is_readonly: read_only,
            driver_option: blkdev_info.block_device_driver.clone(),
            blkdev_aio: BlockDeviceAio::new(&blkdev_info.block_device_aio),
            num_queues: blkdev_info.num_queues,
            queue_size: blkdev_info.queue_size,
            logical_sector_size: blkdev_info.block_device_logical_sector_size,
            physical_sector_size: blkdev_info.block_device_physical_sector_size,
            ..Default::default()
        })
    }

    pub(crate) async fn new(
        d: &RwLock<DeviceManager>,
        m: &oci::Mount,
        mount_info: &DirectVolumeMountInfo,
        read_only: bool,
        sid: &str,
    ) -> Result<Self> {
        let blkdev_info = get_block_device_info(d).await;
        let block_config = Self::block_device_config(&blkdev_info, mount_info, read_only)?;

        // create and insert block device into Kata VM
        let device_info = do_handle_device(d, &DeviceConfig::BlockCfgModern(block_config.clone()))
            .await
            .context("do handle device failed.")?;

        let (mut storage, mount, device_id) = handle_block_volume(
            device_info,
            m,
            read_only,
            sid,
            &mount_info.fs_type,
            Some(&mount_info.options),
        )
        .await
        .context("do handle block volume failed")?;

        if let Some(value) = mount_info.metadata.get("fsGroup") {
            let group_id = value.parse::<u32>().context("parse fsGroup metadata")?;

            storage.fs_group = Some(agent::FSGroup {
                group_id,
                group_change_policy: agent::FSGroupChangePolicy::Always,
            });
        }

        Ok(Self {
            storage: Some(storage),
            mount,
            device_id,
        })
    }
}

pub fn pmem_volume_configs(
    mounts: &[oci::Mount],
    blkdev_info: &BlockDeviceInfo,
) -> Result<Vec<BlockConfigModern>> {
    let mut configs = Vec::new();
    for mount in mounts {
        if !crate::volume::direct_volume::is_direct_volume(mount)? {
            continue;
        }
        let mount_info =
            super::volume_mount_info(&kata_sys_util::mount::get_mount_path(mount.source()))?;
        if mount_info.volume_type != KATA_DIRECT_VOLUME_TYPE {
            continue;
        }
        let read_only = kata_sys_util::mount::get_mount_options(mount.options())
            .iter()
            .any(|option| option == "ro");
        configs.push(RawblockVolume::block_device_config(
            blkdev_info,
            &mount_info,
            read_only,
        )?);
    }
    Ok(configs)
}

#[async_trait]
impl Volume for RawblockVolume {
    fn get_volume_mount(&self) -> Result<Vec<oci::Mount>> {
        Ok(vec![self.mount.clone()])
    }

    fn get_storage(&self) -> Result<Vec<agent::Storage>> {
        let s = if let Some(s) = self.storage.as_ref() {
            vec![s.clone()]
        } else {
            vec![]
        };

        Ok(s)
    }

    async fn cleanup(&self, device_manager: &RwLock<DeviceManager>) -> Result<()> {
        device_manager
            .write()
            .await
            .try_remove_device(&self.device_id)
            .await
    }

    fn get_device_id(&self) -> Result<Option<String>> {
        Ok(Some(self.device_id.clone()))
    }
}
