// Copyright (c) 2023 Alibaba Cloud
// Copyright (c) 2023 Ant Group
//
// SPDX-License-Identifier: Apache-2.0
//

use std::path::PathBuf;

use anyhow::{anyhow, Context, Result};
use async_trait::async_trait;
use hypervisor::{
    device::{
        device_manager::{do_handle_device, get_block_device_info, DeviceManager},
        DeviceConfig, DeviceType,
    },
    VhostUserConfig, VhostUserType, KATA_BLK_DEV_TYPE,
};
use kata_sys_util::mount::{get_mount_options, get_mount_path, get_mount_type};
use kata_types::mount::DirectVolumeMountInfo;
use nix::sys::{stat, stat::SFlag};
use oci_spec::runtime as oci;
use tokio::sync::RwLock;

use crate::volume::{
    direct_volumes::{KATA_SPDK_VOLUME_TYPE, KATA_SPOOL_VOLUME_TYPE},
    utils::{
        build_bind_mount_options, filter_block_storage_options, generate_shared_path,
        DEFAULT_VOLUME_FS_TYPE, KATA_MOUNT_BIND_TYPE,
    },
    Volume,
};

/// SPDKVolume: spdk block device volume
#[derive(Clone)]
pub(crate) struct SPDKVolume {
    storage: Option<agent::Storage>,
    mount: oci::Mount,
    device_id: String,
}

impl SPDKVolume {
    pub(crate) async fn new(
        d: &RwLock<DeviceManager>,
        m: &oci::Mount,
        mount_info: &DirectVolumeMountInfo,
        read_only: bool,
        sid: &str,
    ) -> Result<Self> {
        let device = match mount_info.volume_type.as_str() {
            KATA_SPDK_VOLUME_TYPE => {
                if mount_info.device.starts_with("spdk://") {
                    mount_info.device.clone()
                } else {
                    format!("spdk://{}", mount_info.device.as_str())
                }
            }
            KATA_SPOOL_VOLUME_TYPE => {
                if mount_info.device.starts_with("spool://") {
                    mount_info.device.clone()
                } else {
                    format!("spool://{}", mount_info.device.as_str())
                }
            }
            _ => return Err(anyhow!("mountinfo.json is invalid")),
        };

        // device format: X:///x/y/z.sock,so just unwrap it.
        // if file is not S_IFSOCK, return error.
        {
            // device tokens: (Type, Socket)
            let device_tokens = device.split_once("://").unwrap();

            let fstat = stat::stat(device_tokens.1).context("stat socket failed")?;
            let s_flag = SFlag::from_bits_truncate(fstat.st_mode);
            if s_flag != SFlag::S_IFSOCK {
                return Err(anyhow!("device {:?} is not valid", device));
            }
        }

        let block_driver = get_block_device_info(d).await.block_device_driver;

        let vhu_blk_config = &mut VhostUserConfig {
            socket_path: device,
            device_type: VhostUserType::Blk,
            driver_option: block_driver,
            is_readonly: read_only,
            ..Default::default()
        };

        if let Some(num) = mount_info.metadata.get("num_queues") {
            vhu_blk_config.num_queues = num
                .parse::<usize>()
                .context("num queues parse usize failed.")?;
        }
        if let Some(size) = mount_info.metadata.get("queue_size") {
            vhu_blk_config.queue_size = size
                .parse::<u32>()
                .context("num queues parse u32 failed.")?;
        }

        // create and insert block device into Kata VM
        let device_info =
            do_handle_device(d, &DeviceConfig::VhostUserBlkCfg(vhu_blk_config.clone()))
                .await
                .context("do handle device failed.")?;

        let oci_opts = get_mount_options(m.options());
        let mut storage_options: Vec<String> =
            filter_block_storage_options(if !mount_info.options.is_empty() {
                &mount_info.options
            } else {
                &oci_opts
            });

        if read_only && !storage_options.iter().any(|o| o == "ro") {
            storage_options.push("ro".to_string());
        }

        let mut storage = agent::Storage {
            options: storage_options,
            ..Default::default()
        };

        let mut device_id = String::new();
        if let DeviceType::VhostUserBlk(device) = device_info {
            // blk, mmioblk
            storage.driver = device.config.driver_option.clone();
            storage.source = agent_storage_source(&device.config);
            device_id = device.device_id;
        }

        // generate host guest shared path
        let guest_path = match generate_shared_path(m.destination().clone(), &device_id, sid).await
        {
            Ok(guest_path) => guest_path,
            Err(e) => {
                // Release the acquired device reference; if the release fails,
                // the device manager keeps the entry for a later cleanup retry.
                if let Err(clean_err) = d.write().await.try_remove_device(&device_id).await {
                    warn!(
                        sl!(),
                        "failed to release vhost-user-blk device {}: {:?}", device_id, clean_err
                    );
                }
                return Err(e.context("generate host-guest shared path failed"));
            }
        };
        storage.mount_point = guest_path.clone();

        if get_mount_type(m).as_str() != "bind" {
            storage.fs_type = mount_info.fs_type.clone();
        } else {
            storage.fs_type = DEFAULT_VOLUME_FS_TYPE.to_string();
        }

        if get_mount_path(&Some(m.destination().clone())).starts_with("/dev") {
            storage.fs_type = "bind".to_string();
            storage.options.append(&mut get_mount_options(m.options()));
        }

        storage.fs_group = None;
        let mut oci_mount = oci::Mount::default();
        oci_mount.set_destination(m.destination().clone());
        oci_mount.set_typ(Some(KATA_MOUNT_BIND_TYPE.to_string()));
        oci_mount.set_source(Some(PathBuf::from(&guest_path)));
        oci_mount.set_options(Some(build_bind_mount_options(
            &mount_info.options,
            m.options(),
        )));

        Ok(Self {
            storage: Some(storage),
            mount: oci_mount,
            device_id,
        })
    }
}

// Blocks with the PCI driver report the PCI path assigned by the hypervisor
// (for example Cloud Hypervisor's hot-plugged vhost-user-blk). The guest
// agent resolves that PCI path to the matching /dev/vdX node. Other drivers
// keep using the static virt_path.
fn agent_storage_source(config: &VhostUserConfig) -> String {
    if config.driver_option == KATA_BLK_DEV_TYPE {
        if let Some(pci_path) = &config.pci_path {
            return pci_path.to_string();
        }
    }
    config.virt_path.clone()
}

#[async_trait]
impl Volume for SPDKVolume {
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

#[cfg(test)]
mod tests {
    use super::*;
    use hypervisor::PciPath;
    use std::convert::TryFrom;

    #[test]
    fn test_agent_storage_source_prefers_pci_path() {
        let config = VhostUserConfig {
            driver_option: KATA_BLK_DEV_TYPE.to_string(),
            pci_path: Some(PciPath::try_from("06").unwrap()),
            virt_path: "/dev/vdb".to_string(),
            ..Default::default()
        };

        assert_eq!(agent_storage_source(&config), "06");
    }

    #[test]
    fn test_agent_storage_source_falls_back_to_virt_path() {
        for driver in [KATA_BLK_DEV_TYPE, hypervisor::KATA_MMIO_BLK_DEV_TYPE] {
            let config = VhostUserConfig {
                driver_option: driver.to_string(),
                virt_path: "/dev/vdb".to_string(),
                ..Default::default()
            };

            assert_eq!(agent_storage_source(&config), "/dev/vdb");
        }
    }
}
