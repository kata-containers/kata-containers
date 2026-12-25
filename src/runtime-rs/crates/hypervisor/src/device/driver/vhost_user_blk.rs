// Copyright (c) 2023 Alibaba Cloud
// Copyright (c) 2023 Ant Group
//
// SPDX-License-Identifier: Apache-2.0
//

use anyhow::{bail, Context, Result};
use async_trait::async_trait;

use super::VhostUserConfig;
use crate::{
    device::{
        topology::PCIeTopology,
        util::{do_decrease_count, do_increase_count},
        Device, DeviceType,
    },
    Hypervisor as hypervisor,
};

#[derive(Debug, Clone, Default)]
pub struct VhostUserBlkDevice {
    pub device_id: String,

    /// Don't close `path_on_host` file when dropping the device.
    pub no_drop: bool,

    /// driver type for block device
    pub driver_option: String,

    pub attach_count: u64,
    pub config: VhostUserConfig,
}

impl VhostUserBlkDevice {
    // new creates a new VhostUserBlkDevice
    pub fn new(device_id: String, config: VhostUserConfig) -> Self {
        VhostUserBlkDevice {
            device_id,
            attach_count: 0,
            config,
            ..Default::default()
        }
    }

    fn update_config(&mut self, updated: DeviceType) -> Result<()> {
        match updated {
            DeviceType::VhostUserBlk(device) => {
                self.config = device.config;
                Ok(())
            }
            _ => bail!(
                "hypervisor returned an unexpected device for {}",
                self.device_id
            ),
        }
    }
}

#[async_trait]
impl Device for VhostUserBlkDevice {
    async fn attach(
        &mut self,
        _pcie_topo: &mut Option<&mut PCIeTopology>,
        h: &dyn hypervisor,
    ) -> Result<()> {
        // increase attach count, skip attach the device if the device is already attached
        if self
            .increase_attach_count()
            .await
            .context("failed to increase attach count")?
        {
            return Ok(());
        }

        let updated = match h.add_device(DeviceType::VhostUserBlk(self.clone())).await {
            Ok(updated) => updated,
            Err(e) => {
                self.decrease_attach_count().await?;
                return Err(e);
            }
        };

        if let Err(e) = self.update_config(updated) {
            self.decrease_attach_count().await?;
            return Err(e);
        }

        Ok(())
    }

    async fn detach(
        &mut self,
        _pcie_topo: &mut Option<&mut PCIeTopology>,
        h: &dyn hypervisor,
    ) -> Result<Option<u64>> {
        // get the count of device detached, and detach once it reaches 0
        if self
            .decrease_attach_count()
            .await
            .context("failed to decrease attach count")?
        {
            return Ok(None);
        }

        if let Err(e) = h
            .remove_device(DeviceType::VhostUserBlk(self.clone()))
            .await
        {
            self.increase_attach_count().await?;

            return Err(e);
        }

        Ok(Some(self.config.index))
    }

    async fn update(&mut self, _h: &dyn hypervisor) -> Result<()> {
        // There's no need to do update for vhost-user-blk
        Ok(())
    }

    async fn get_device_info(&self) -> DeviceType {
        DeviceType::VhostUserBlk(self.clone())
    }

    async fn increase_attach_count(&mut self) -> Result<bool> {
        do_increase_count(&mut self.attach_count)
    }

    async fn decrease_attach_count(&mut self) -> Result<bool> {
        do_decrease_count(&mut self.attach_count)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{PciPath, VhostUserType};
    use std::convert::TryFrom;

    fn test_config() -> VhostUserConfig {
        VhostUserConfig {
            socket_path: "spdk:///run/vhu/vhost-blk.sock".to_string(),
            device_type: VhostUserType::Blk,
            driver_option: "virtio-blk-pci".to_string(),
            virt_path: "/dev/vdb".to_string(),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn test_attach_count() {
        let mut device = VhostUserBlkDevice::new("vhu-blk".to_string(), test_config());

        assert!(!device.increase_attach_count().await.unwrap());
        assert!(device.increase_attach_count().await.unwrap());
        assert_eq!(device.attach_count, 2);
        assert!(device.decrease_attach_count().await.unwrap());
        assert!(!device.decrease_attach_count().await.unwrap());
        assert_eq!(device.attach_count, 0);
        assert!(device.decrease_attach_count().await.is_err());
    }

    #[cfg(has_cloud_hypervisor)]
    #[tokio::test]
    async fn test_attach_failure_restores_attach_count() {
        let hypervisor = crate::ch::CloudHypervisor::new();
        let mut device = VhostUserBlkDevice::new("vhu-blk".to_string(), test_config());

        let err = device.attach(&mut None, &hypervisor).await.unwrap_err();
        assert!(
            err.to_string().contains("before the VM is running"),
            "{:?}",
            err
        );
        assert_eq!(device.attach_count, 0);
    }

    #[test]
    fn test_update_config_keeps_hypervisor_pci_path() {
        let mut device = VhostUserBlkDevice::new("vhu-blk".to_string(), test_config());
        let mut updated = device.clone();
        updated.config.pci_path = Some(PciPath::try_from("06").unwrap());

        device
            .update_config(DeviceType::VhostUserBlk(updated))
            .unwrap();

        assert_eq!(
            device.config.pci_path,
            Some(PciPath::try_from("06").unwrap())
        );
        assert_eq!(device.attach_count, 0);
    }

    #[test]
    fn test_update_config_rejects_unexpected_device() {
        let mut device = VhostUserBlkDevice::new("vhu-blk".to_string(), test_config());
        let err = device
            .update_config(DeviceType::Network(Default::default()))
            .unwrap_err();
        assert!(err.to_string().contains("unexpected device"), "{:?}", err);
    }
}
