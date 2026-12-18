// Copyright (c) 2019-2021 Alibaba Cloud
//
// SPDX-License-Identifier: Apache-2.0
//

use std::io::Result;
use std::path::Path;
use std::sync::Arc;

use super::{default, register_hypervisor_plugin};
use crate::config::default::MAX_DRAGONBALL_VCPUS;
use crate::config::default::MIN_DRAGONBALL_MEMORY_SIZE_MB;
use crate::config::hypervisor::{
    VIRTIO_BLK_MMIO, VIRTIO_BLK_PCI, VIRTIO_FS, VIRTIO_FS_INLINE, VIRTIO_PMEM,
};
use crate::config::{ConfigPlugin, TomlConfig};
use crate::{resolve_path, validate_path};

/// Hypervisor name for dragonball, used to index `TomlConfig::hypervisor`.
pub const HYPERVISOR_NAME_DRAGONBALL: &str = "dragonball";

/// Configuration information for dragonball.
#[derive(Default, Debug)]
pub struct DragonballConfig {}

impl DragonballConfig {
    /// Create a new instance of `DragonballConfig`.
    pub fn new() -> Self {
        DragonballConfig {}
    }

    /// Register the dragonball plugin.
    pub fn register(self) {
        let plugin = Arc::new(self);
        register_hypervisor_plugin(HYPERVISOR_NAME_DRAGONBALL, plugin);
    }
}

impl ConfigPlugin for DragonballConfig {
    fn get_max_cpus(&self) -> u32 {
        MAX_DRAGONBALL_VCPUS
    }
    fn get_min_memory(&self) -> u32 {
        MIN_DRAGONBALL_MEMORY_SIZE_MB
    }
    fn name(&self) -> &str {
        HYPERVISOR_NAME_DRAGONBALL
    }

    /// Adjust the configuration information after loading from configuration file.
    fn adjust_config(&self, conf: &mut TomlConfig) -> Result<()> {
        if let Some(db) = conf.hypervisor.get_mut(HYPERVISOR_NAME_DRAGONBALL) {
            resolve_path!(db.jailer_path, "dragonball jailer path {} is invalid: {}")?;

            if db.boot_info.kernel.is_empty() {
                db.boot_info.kernel = default::DEFAULT_DRAGONBALL_GUEST_KERNEL_IMAGE.to_string();
            }
            if db.boot_info.kernel_params.is_empty() {
                db.boot_info.kernel_params =
                    default::DEFAULT_DRAGONBALL_GUEST_KERNEL_PARAMS.to_string();
            }

            if db.cpu_info.default_maxvcpus > default::MAX_DRAGONBALL_VCPUS {
                db.cpu_info.default_maxvcpus = default::MAX_DRAGONBALL_VCPUS;
            }

            if db.cpu_info.default_vcpus as u32 > db.cpu_info.default_maxvcpus {
                db.cpu_info.default_vcpus = db.cpu_info.default_maxvcpus as f32;
            }

            if db.machine_info.entropy_source.is_empty() {
                db.machine_info.entropy_source =
                    default::DEFAULT_DRAGONBALL_ENTROPY_SOURCE.to_string();
            }

            if db.memory_info.default_memory == 0 {
                db.memory_info.default_memory = default::DEFAULT_DRAGONBALL_MEMORY_SIZE_MB;
            }
            if db.memory_info.memory_slots == 0 {
                db.memory_info.memory_slots = default::DEFAULT_DRAGONBALL_MEMORY_SLOTS;
            }
            if db.factory.template_path.is_empty() {
                db.factory.template_path = default::DEFAULT_TEMPLATE_PATH.to_string();
            }
        }
        Ok(())
    }

    /// Validate the configuration information.
    fn validate(&self, conf: &TomlConfig) -> Result<()> {
        if let Some(db) = conf.hypervisor.get(HYPERVISOR_NAME_DRAGONBALL) {
            if !db.path.is_empty() {
                return Err(std::io::Error::other(
                    "Path for dragonball hypervisor should be empty",
                ));
            }
            if !db.valid_hypervisor_paths.is_empty() {
                return Err(std::io::Error::other(
                    "Valid hypervisor path for dragonball hypervisor should be empty",
                ));
            }
            if !db.ctlpath.is_empty() {
                return Err(std::io::Error::other(
                    "CtlPath for dragonball hypervisor should be empty",
                ));
            }
            if !db.valid_ctlpaths.is_empty() {
                return Err(std::io::Error::other(
                    "CtlPath for dragonball hypervisor should be empty",
                ));
            }
            validate_path!(db.jailer_path, "dragonball jailer path {} is invalid: {}")?;
            if db.enable_iothreads {
                return Err(std::io::Error::other(
                    "dragonball hypervisor doesn't support IO threads.",
                ));
            }

            if db.blockdev_info.block_device_driver != VIRTIO_BLK_PCI
                && db.blockdev_info.block_device_driver != VIRTIO_BLK_MMIO
                && db.blockdev_info.block_device_driver != VIRTIO_PMEM
            {
                return Err(std::io::Error::other(format!(
                    "{} is unsupported block device type.",
                    db.blockdev_info.block_device_driver,
                )));
            }

            if db.boot_info.kernel.is_empty() {
                return Err(std::io::Error::other(
                    "Guest kernel image for dragonball hypervisor is empty",
                ));
            }

            if db.boot_info.image.is_empty() && db.boot_info.initrd.is_empty() {
                return Err(std::io::Error::other(
                    "Both of guest boot image and initrd for dragonball hypervisor is empty",
                ));
            }

            if !db.boot_info.firmware.is_empty() {
                return Err(std::io::Error::other(
                    "Firmware for dragonball hypervisor should be empty",
                ));
            }

            if (db.cpu_info.default_vcpus > 0.0
                && db.cpu_info.default_vcpus as u32 > default::MAX_DRAGONBALL_VCPUS)
                || db.cpu_info.default_maxvcpus > default::MAX_DRAGONBALL_VCPUS
            {
                return Err(std::io::Error::other(format!(
                    "dragonball hypervisor can not support {} vCPUs",
                    db.cpu_info.default_maxvcpus,
                )));
            }

            if db.device_info.enable_iommu || db.device_info.enable_iommu_platform {
                return Err(std::io::Error::other(
                    "dragonball hypervisor does not support vIOMMU",
                ));
            }
            if db.device_info.default_bridges > 0
                || db.device_info.pcie_root_port > 0
                || db.device_info.pcie_switch_port > 0
            {
                return Err(std::io::Error::other(
                    "dragonball hypervisor does not support PCI hotplug options",
                ));
            }
            // Dragonball uses a flat PCI root bus by default and cold-plugs
            // VFIO devices without requiring cold_plug_vfio to be set. Keep
            // "no-port" accepted for compatibility, but reject values that
            // assume PCIe port topology.
            if !db.device_info.cold_plug_vfio.is_empty()
                && db.device_info.cold_plug_vfio != "no-port"
            {
                return Err(std::io::Error::other(format!(
                    "dragonball hypervisor does not support cold_plug_vfio \"{}\"; leave it unset or use \"no-port\"",
                    db.device_info.cold_plug_vfio,
                )));
            }

            if !db.machine_info.machine_type.is_empty() {
                return Err(std::io::Error::other(
                    "dragonball hypervisor does not support machine_type",
                ));
            }
            if !db.machine_info.pflashes.is_empty() {
                return Err(std::io::Error::other(
                    "dragonball hypervisor does not support pflashes",
                ));
            }

            if db.security_info.rootless {
                return Err(std::io::Error::other(
                    "dragonball hypervisor does not support rootless mode",
                ));
            }

            if let Some(v) = db.shared_fs.shared_fs.as_ref() {
                if v != VIRTIO_FS && v != VIRTIO_FS_INLINE {
                    return Err(std::io::Error::other(format!(
                        "dragonball hypervisor doesn't support {v}",
                    )));
                }
            }

            if db.memory_info.default_memory < MIN_DRAGONBALL_MEMORY_SIZE_MB {
                return Err(std::io::Error::other(format!(
                    "dragonball hypervisor has minimal memory limitation {MIN_DRAGONBALL_MEMORY_SIZE_MB}",
                )));
            }
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::hypervisor::Hypervisor;

    #[test]
    fn test_adjust_config_sets_factory_template_path() {
        let mut config = TomlConfig::default();
        config.hypervisor.insert(
            HYPERVISOR_NAME_DRAGONBALL.to_string(),
            Hypervisor::default(),
        );

        DragonballConfig::new().adjust_config(&mut config).unwrap();

        assert_eq!(
            config
                .hypervisor
                .get(HYPERVISOR_NAME_DRAGONBALL)
                .unwrap()
                .factory
                .template_path,
            default::DEFAULT_TEMPLATE_PATH
        );
    }

    fn dragonball_config() -> Hypervisor {
        let mut hv = Hypervisor::default();
        // Fill in the minimal required fields so validation gets past boot checks.
        hv.boot_info.kernel = "vmlinux".to_string();
        hv.boot_info.initrd = "initrd".to_string();
        hv.memory_info.default_memory = MIN_DRAGONBALL_MEMORY_SIZE_MB;
        hv.blockdev_info.block_device_driver = VIRTIO_BLK_PCI.to_string();
        hv
    }

    fn validate_with_cold_plug(cold_plug_vfio: &str) -> std::io::Result<()> {
        let mut config = TomlConfig::default();
        let mut hv = dragonball_config();
        hv.device_info.cold_plug_vfio = cold_plug_vfio.to_string();
        config
            .hypervisor
            .insert(HYPERVISOR_NAME_DRAGONBALL.to_string(), hv);
        DragonballConfig::new().validate(&config)
    }

    #[test]
    fn test_validate_accepts_no_port_cold_plug_vfio() {
        validate_with_cold_plug("").unwrap();
        validate_with_cold_plug("no-port").unwrap();
    }

    #[test]
    fn test_validate_rejects_root_port_cold_plug_vfio() {
        assert!(validate_with_cold_plug("root-port").is_err());
    }
}
