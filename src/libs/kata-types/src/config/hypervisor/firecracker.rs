// Copyright (c) 2019-2021 Alibaba Cloud
// Copyright (c) 2022-2023 Nubificus LTD
//
// SPDX-License-Identifier: Apache-2.0
//

use std::io::Result;
use std::path::Path;
use std::sync::Arc;

use super::{default, register_hypervisor_plugin};

use crate::config::default::MAX_FIRECRACKER_VCPUS;
use crate::config::default::MIN_FIRECRACKER_MEMORY_SIZE_MB;

use crate::config::{ConfigPlugin, TomlConfig};
use crate::validate_path;

/// Hypervisor name for firecracker, used to index `TomlConfig::hypervisor`.
pub const HYPERVISOR_NAME_FIRECRACKER: &str = "firecracker";

/// Attachment slots, excluding the guest OS root disk. Keep in sync with the Go runtime.
pub const FIRECRACKER_DISK_POOL_SIZE: u32 = 8;
const MAX_READ_ONLY_SLOTS: u32 = FIRECRACKER_DISK_POOL_SIZE - 1;

/// Configuration information for firecracker.
#[derive(Default, Debug)]
pub struct FirecrackerConfig {}

impl FirecrackerConfig {
    /// Create a new instance of `FirecrackerConfig`.
    pub fn new() -> Self {
        FirecrackerConfig {}
    }

    /// Register the firecracker plugin.
    pub fn register(self) {
        let plugin = Arc::new(self);
        register_hypervisor_plugin(HYPERVISOR_NAME_FIRECRACKER, plugin);
    }

    /// Validate the read-only placeholder pool before creating VMM resources.
    pub fn validate_read_only_slots(slots: u32) -> Result<()> {
        if slots > MAX_READ_ONLY_SLOTS {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!(
                    "block_device_read_only_slots must be between 0 and {MAX_READ_ONLY_SLOTS}, got {slots}"
                ),
            ));
        }
        Ok(())
    }
}

impl ConfigPlugin for FirecrackerConfig {
    fn get_max_cpus(&self) -> u32 {
        MAX_FIRECRACKER_VCPUS
    }

    fn get_min_memory(&self) -> u32 {
        MIN_FIRECRACKER_MEMORY_SIZE_MB
    }

    fn name(&self) -> &str {
        HYPERVISOR_NAME_FIRECRACKER
    }

    /// Adjust the configuration information after loading from configuration file.
    fn adjust_config(&self, conf: &mut TomlConfig) -> Result<()> {
        if let Some(firecracker) = conf.hypervisor.get_mut(HYPERVISOR_NAME_FIRECRACKER) {
            if firecracker.boot_info.kernel.is_empty() {
                firecracker.boot_info.kernel =
                    default::DEFAULT_FIRECRACKER_GUEST_KERNEL_IMAGE.to_string();
            }
            if firecracker.boot_info.kernel_params.is_empty() {
                firecracker.boot_info.kernel_params =
                    default::DEFAULT_FIRECRACKER_GUEST_KERNEL_PARAMS.to_string();
            }
            if firecracker.machine_info.entropy_source.is_empty() {
                firecracker.machine_info.entropy_source =
                    default::DEFAULT_FIRECRACKER_ENTROPY_SOURCE.to_string();
            }

            if firecracker.memory_info.default_memory == 0 {
                firecracker.memory_info.default_memory =
                    default::DEFAULT_FIRECRACKER_MEMORY_SIZE_MB;
            }

            // Zero means "as many as the host has", which a large host turns
            // into more vCPUs than Firecracker supports.
            if firecracker.cpu_info.default_maxvcpus == 0
                || firecracker.cpu_info.default_maxvcpus > MAX_FIRECRACKER_VCPUS
            {
                firecracker.cpu_info.default_maxvcpus = MAX_FIRECRACKER_VCPUS;
            }
        }

        Ok(())
    }

    /// Validate the configuration information.
    fn validate(&self, conf: &TomlConfig) -> Result<()> {
        if let Some(firecracker) = conf.hypervisor.get(HYPERVISOR_NAME_FIRECRACKER) {
            Self::validate_read_only_slots(firecracker.blockdev_info.block_device_read_only_slots)?;
            if firecracker.path.is_empty() {
                return Err(std::io::Error::other("Firecracker path is empty"));
            }
            validate_path!(
                firecracker.path,
                "FIRECRACKER binary path `{}` is invalid: {}"
            )?;
            if firecracker.boot_info.kernel.is_empty() {
                return Err(std::io::Error::other(
                    "Guest kernel image for firecracker is empty",
                ));
            }
            if firecracker.boot_info.image.is_empty() {
                return Err(std::io::Error::other(
                    "Both guest boot image and initrd for firecracker are empty",
                ));
            }

            if (firecracker.cpu_info.default_vcpus > 0.0
                && firecracker.cpu_info.default_vcpus as u32 > default::MAX_FIRECRACKER_VCPUS)
                || firecracker.cpu_info.default_maxvcpus > default::MAX_FIRECRACKER_VCPUS
            {
                return Err(std::io::Error::other(format!(
                    "Firecracker hypervisor can not support {} vCPUs",
                    firecracker.cpu_info.default_maxvcpus,
                )));
            }

            if firecracker.memory_info.default_memory < MIN_FIRECRACKER_MEMORY_SIZE_MB {
                return Err(std::io::Error::other(format!(
                    "Firecracker hypervisor has minimal memory limitation {MIN_FIRECRACKER_MEMORY_SIZE_MB}",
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
    fn test_validate_read_only_slots() {
        let image = tempfile::NamedTempFile::new().unwrap();
        let path = image.path().to_str().unwrap().to_string();
        for slots in [0, 1, 7, 8, u32::MAX] {
            let mut hypervisor = Hypervisor {
                path: path.clone(),
                ..Default::default()
            };
            hypervisor.boot_info.kernel = path.clone();
            hypervisor.boot_info.image = path.clone();
            hypervisor.memory_info.default_memory = MIN_FIRECRACKER_MEMORY_SIZE_MB;
            hypervisor.blockdev_info.block_device_read_only_slots = slots;
            let mut config = TomlConfig::default();
            config
                .hypervisor
                .insert(HYPERVISOR_NAME_FIRECRACKER.to_string(), hypervisor);

            let result = FirecrackerConfig::new().validate(&config);
            if slots <= MAX_READ_ONLY_SLOTS {
                result.unwrap();
            } else {
                let error = result.unwrap_err();
                assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
                assert!(error.to_string().contains("block_device_read_only_slots"));
            }
        }
    }

    fn adjusted(default_maxvcpus: u32) -> u32 {
        let mut conf = TomlConfig::default();
        let mut hv = Hypervisor::default();
        hv.cpu_info.default_maxvcpus = default_maxvcpus;
        conf.hypervisor
            .insert(HYPERVISOR_NAME_FIRECRACKER.to_string(), hv);
        FirecrackerConfig::new().adjust_config(&mut conf).unwrap();
        conf.hypervisor[HYPERVISOR_NAME_FIRECRACKER]
            .cpu_info
            .default_maxvcpus
    }

    #[test]
    fn test_adjust_config_caps_max_vcpus() {
        assert_eq!(adjusted(0), MAX_FIRECRACKER_VCPUS);
        assert_eq!(adjusted(MAX_FIRECRACKER_VCPUS + 1), MAX_FIRECRACKER_VCPUS);
        assert_eq!(adjusted(4), 4);
    }
}
