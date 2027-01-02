// Copyright (c) 2019-2021 Alibaba Cloud
//
// SPDX-License-Identifier: Apache-2.0
//

//! Configuration information for hypervisors.
//!
//! The configuration information for hypervisors is complex, and different hypervisors require
//! different configuration information. To make it flexible and extensible, we build a multi-layer
//! architecture to manipulate hypervisor configuration information.
//!
//! - **Vendor layer**: The `HypervisorVendor` structure provides hook points for vendors to
//!   customize the configuration for its deployment.
//! - **Hypervisor plugin layer**: Provides hook points for different hypervisors to manipulate
//!   the configuration information.
//! - **Hypervisor common layer**: Handles generic logic for all types of hypervisors.
//!
//! These three layers are applied in order. Changes made by the vendor layer will be visible
//! to the hypervisor plugin layer and the common layer. Changes made by the plugin layer will
//! only be visible to the common layer.
//!
//! Ideally the hypervisor configuration information should be split into hypervisor specific
//! part and common part. But the Kata 2.0 has adopted a policy to build a superset for all
//! hypervisors, so let's contain it...

use super::{default, ConfigOps, ConfigPlugin, TomlConfig};
use crate::annotations::KATA_ANNO_CFG_HYPERVISOR_PREFIX;
use crate::{resolve_path, sl, validate_path};
use lazy_static::lazy_static;
use regex::RegexSet;
use serde_enum_str::{Deserialize_enum_str, Serialize_enum_str};
use std::collections::HashMap;
use std::io::{self, Result};
use std::path::Path;
use std::sync::{Arc, Mutex};

mod dragonball;
pub use self::dragonball::{DragonballConfig, HYPERVISOR_NAME_DRAGONBALL};

mod qemu;
pub use self::qemu::{QemuConfig, HYPERVISOR_NAME_QEMU};

mod ch;
pub use self::ch::{CloudHypervisorConfig, HYPERVISOR_NAME_CH};

mod remote;
pub use self::remote::{RemoteConfig, HYPERVISOR_NAME_REMOTE};

mod openvmm;
pub use self::openvmm::{OpenVmmConfig, HYPERVISOR_NAME_OPENVMM};

mod rate_limiter;
pub use self::rate_limiter::{RateLimiterConfig, DEFAULT_RATE_LIMITER_REFILL_TIME};

/// Virtual PCI block device driver.
pub const VIRTIO_BLK_PCI: &str = "virtio-blk-pci";

/// Virtual MMIO block device driver.
pub const VIRTIO_BLK_MMIO: &str = "virtio-blk-mmio";

/// Virtual CCW block device driver.
pub const VIRTIO_BLK_CCW: &str = "virtio-blk-ccw";

/// Virtual SCSI block device driver.
pub const VIRTIO_SCSI: &str = "virtio-scsi";

/// Virtual PMEM device driver.
pub const VIRTIO_PMEM: &str = "virtio-pmem";

mod firecracker;
pub use self::firecracker::{
    FirecrackerConfig, FIRECRACKER_DISK_POOL_SIZE, HYPERVISOR_NAME_FIRECRACKER,
};

const NO_VIRTIO_FS: &str = "none";
const VIRTIO_FS: &str = "virtio-fs";
const VIRTIO_FS_INLINE: &str = "inline-virtio-fs";
const VIRTIO_FS_NYDUS: &str = "virtio-fs-nydus";
const MAX_BRIDGE_SIZE: u32 = 5;
/// Maximum number of RX/TX queue pairs per network device.
pub const MAX_NETWORK_QUEUES: u32 = 256;

const KERNEL_PARAM_DELIMITER: &str = " ";
/// Block size (in bytes) used by dm-verity block size validation.
pub const VERITY_BLOCK_SIZE_BYTES: u64 = 512;
/// Parsed kernel dm-verity parameters.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct KernelVerityParams {
    /// Root hash value.
    pub root_hash: String,
    /// Salt used to generate verity hash tree.
    pub salt: String,
    /// Number of data blocks in the verity mapping.
    pub data_blocks: u64,
    /// Data block size in bytes.
    pub data_block_size: u64,
    /// Hash block size in bytes.
    pub hash_block_size: u64,
}

/// Parse and validate kernel dm-verity parameters.
pub fn parse_kernel_verity_params(params: &str) -> Result<Option<KernelVerityParams>> {
    if params.trim().is_empty() {
        return Ok(None);
    }

    let mut values = HashMap::new();
    for field in params.split(',') {
        let field = field.trim();
        if field.is_empty() {
            continue;
        }
        let mut parts = field.splitn(2, '=');
        let key = parts.next().unwrap_or("");
        let value = parts.next().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("Invalid kernel_verity_params entry: {field}"),
            )
        })?;
        if key.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("Invalid kernel_verity_params entry: {field}"),
            ));
        }
        values.insert(key.to_string(), value.to_string());
    }

    let root_hash = values
        .get("root_hash")
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "Missing kernel_verity_params root_hash",
            )
        })?
        .to_string();

    let salt = values.get("salt").cloned().unwrap_or_default();

    let parse_uint_field = |name: &str| -> Result<u64> {
        match values.get(name) {
            Some(value) if !value.is_empty() => value.parse::<u64>().map_err(|e| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("Invalid kernel_verity_params {} '{}': {}", name, value, e),
                )
            }),
            _ => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("Missing kernel_verity_params {name}"),
            )),
        }
    };

    let data_blocks = parse_uint_field("data_blocks")?;
    let data_block_size = parse_uint_field("data_block_size")?;
    let hash_block_size = parse_uint_field("hash_block_size")?;

    if salt.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Missing kernel_verity_params salt",
        ));
    }
    if data_blocks == 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Invalid kernel_verity_params data_blocks: must be non-zero",
        ));
    }
    if data_block_size == 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Invalid kernel_verity_params data_block_size: must be non-zero",
        ));
    }
    if hash_block_size == 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Invalid kernel_verity_params hash_block_size: must be non-zero",
        ));
    }
    if data_block_size % VERITY_BLOCK_SIZE_BYTES != 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "Invalid kernel_verity_params data_block_size: must be multiple of {}",
                VERITY_BLOCK_SIZE_BYTES
            ),
        ));
    }
    if hash_block_size % VERITY_BLOCK_SIZE_BYTES != 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "Invalid kernel_verity_params hash_block_size: must be multiple of {}",
                VERITY_BLOCK_SIZE_BYTES
            ),
        ));
    }

    Ok(Some(KernelVerityParams {
        root_hash,
        salt,
        data_blocks,
        data_block_size,
        hash_block_size,
    }))
}

lazy_static! {
    static ref HYPERVISOR_PLUGINS: Mutex<HashMap<String, Arc<dyn ConfigPlugin>>> =
        Mutex::new(HashMap::new());
}

/// Register a hypervisor plugin with `name`.
pub fn register_hypervisor_plugin(name: &str, plugin: Arc<dyn ConfigPlugin>) {
    let mut hypervisors = HYPERVISOR_PLUGINS.lock().unwrap();
    hypervisors.insert(name.to_string(), plugin);
}

/// Get the hypervisor plugin with `name`.
pub fn get_hypervisor_plugin(name: &str) -> Option<Arc<dyn ConfigPlugin>> {
    let hypervisors = HYPERVISOR_PLUGINS.lock().unwrap();
    hypervisors.get(name).cloned()
}

/// Configuration information for block device.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct BlockDeviceInfo {
    /// Block storage driver to be used for the hypervisor in case the container rootfs is backed
    /// by a block device. Options include:
    /// - `virtio-scsi`
    /// - `virtio-blk`
    /// - `nvdimm`
    #[serde(default)]
    pub block_device_driver: String,

    /// Block device AIO is the I/O mechanism specially for Qemu
    /// Options:
    ///
    ///   - threads
    ///     Pthread based disk I/O.
    ///
    ///   - native
    ///     Native Linux I/O.
    ///
    ///   - io_uring
    ///     Linux io_uring API. This provides the fastest I/O operations on Linux, requires kernel > 5.1 and
    ///     qemu >= 5.0.
    #[serde(default)]
    pub block_device_aio: String,

    /// Specifies cache-related options will be set to block devices or not.
    #[serde(default)]
    pub block_device_cache_set: bool,

    /// Specifies cache-related options for block devices.
    ///
    /// Denotes whether use of O_DIRECT (bypass the host page cache) is enabled.
    #[serde(default)]
    pub block_device_cache_direct: bool,

    /// Specifies cache-related options for read-only block devices.
    ///
    /// Denotes whether use of O_DIRECT (bypass the host page cache) is enabled
    /// for read-only block devices. When unset, read-only devices inherit
    /// `block_device_cache_direct`, which preserves the behaviour of existing
    /// configurations. This allows, for example, buffered I/O for read-only
    /// devices (so the host page cache of immutable image layers can be shared
    /// across VMs) while writable devices keep using direct I/O.
    #[serde(default)]
    pub block_device_cache_direct_readonly: Option<bool>,

    /// Specifies cache-related options for block devices.
    ///
    /// Denotes whether flush requests for the device are ignored.
    #[serde(default)]
    pub block_device_cache_noflush: bool,

    /// Number of Firecracker block-device slots reserved for read-only disks.
    /// Firecracker cannot change a drive's read-only setting with a post-boot
    /// PATCH, so read-only disks must use slots configured read-only before
    /// the guest starts. Defaults to one slot; zero disables the read-only pool.
    #[serde(default = "default_block_device_read_only_slots")]
    pub block_device_read_only_slots: u32,

    /// Specifies the logical sector size, in bytes, reported by block devices to the guest.
    /// Common values are 512 and 4096. Set to 0 to use the hypervisor default.
    /// Must be 0 or a power of 2 between 512 and 65536.
    #[serde(default)]
    pub block_device_logical_sector_size: u32,

    /// Specifies the physical sector size, in bytes, reported by block devices to the guest.
    /// Common values are 512 and 4096. Set to 0 to use the hypervisor default.
    /// Must be 0 or a power of 2 between 512 and 65536.
    #[serde(default)]
    pub block_device_physical_sector_size: u32,

    /// If false and nvdimm is supported, use nvdimm device to plug guest image.
    #[serde(default)]
    pub disable_image_nvdimm: bool,

    /// The size in MiB will be plused to max memory of hypervisor.
    ///
    /// It is the memory address space for the NVDIMM device. If set block storage driver
    /// (`block_device_driver`) to `nvdimm`, should set `memory_offset` to the size of block device.
    #[serde(default)]
    pub memory_offset: u64,

    /// Enable vhost-user storage device, default false.
    ///
    /// Enabling this will result in some Linux reserved block type major range 240-254 being
    /// chosen to represent vhost-user devices.
    #[serde(default)]
    pub enable_vhost_user_store: bool,

    /// The base directory specifically used for vhost-user devices.
    ///
    /// Its sub-path `block` is used for block devices; `block/sockets` is where we expect
    /// vhost-user sockets to live; `block/devices` is where simulated block device nodes for
    /// vhost-user devices to live.
    #[serde(default)]
    pub vhost_user_store_path: String,

    /// List of valid annotations values for the vhost user store path.
    ///
    /// The default if not set is empty (all annotations rejected.)
    #[serde(default)]
    pub valid_vhost_user_store_paths: Vec<String>,

    /// controls disk I/O bandwidth (size in bits/sec)
    #[serde(default)]
    pub disk_rate_limiter_bw_max_rate: u64,
    /// increases the initial max rate
    #[serde(default)]
    pub disk_rate_limiter_bw_one_time_burst: Option<u64>,
    /// controls disk I/O bandwidth (size in ops/sec)
    #[serde(default)]
    pub disk_rate_limiter_ops_max_rate: u64,
    /// increases the initial max rate
    #[serde(default)]
    pub disk_rate_limiter_ops_one_time_burst: Option<u64>,

    /// virtio queue size. Size: byte
    #[serde(default)]
    pub queue_size: u32,
    /// block device multi-queue
    #[serde(default)]
    pub num_queues: usize,
}

fn default_block_device_read_only_slots() -> u32 {
    1
}

impl Default for BlockDeviceInfo {
    fn default() -> Self {
        Self {
            block_device_driver: String::new(),
            block_device_aio: String::new(),
            block_device_cache_set: false,
            block_device_cache_direct: false,
            block_device_cache_direct_readonly: None,
            block_device_cache_noflush: false,
            block_device_read_only_slots: default_block_device_read_only_slots(),
            block_device_logical_sector_size: 0,
            block_device_physical_sector_size: 0,
            disable_image_nvdimm: false,
            memory_offset: 0,
            enable_vhost_user_store: false,
            vhost_user_store_path: String::new(),
            valid_vhost_user_store_paths: Vec::new(),
            disk_rate_limiter_bw_max_rate: 0,
            disk_rate_limiter_bw_one_time_burst: None,
            disk_rate_limiter_ops_max_rate: 0,
            disk_rate_limiter_ops_one_time_burst: None,
            queue_size: 0,
            num_queues: 0,
        }
    }
}

impl BlockDeviceInfo {
    /// Adjust the configuration information after loading from configuration file.
    pub fn adjust_config(&mut self) -> Result<()> {
        if self.block_device_driver.is_empty() {
            self.block_device_driver = default::DEFAULT_BLOCK_DEVICE_TYPE.to_string();
        }
        if self.block_device_aio.is_empty() {
            self.block_device_aio = default::DEFAULT_BLOCK_DEVICE_AIO.to_string();
        } else {
            const VALID_BLOCK_DEVICE_AIO: &[&str] = &[
                default::DEFAULT_BLOCK_DEVICE_AIO,
                default::DEFAULT_BLOCK_DEVICE_AIO_NATIVE,
                default::DEFAULT_BLOCK_DEVICE_AIO_THREADS,
            ];
            if !VALID_BLOCK_DEVICE_AIO.contains(&self.block_device_aio.as_str()) {
                return Err(std::io::Error::other(format!(
                    "{} is unsupported block device AIO mode.",
                    self.block_device_aio,
                )));
            }
        }

        if self.num_queues == 0 {
            self.num_queues = default::DEFAULT_BLOCK_DEVICE_NUM_QUEUES as usize;
        }

        if self.queue_size == 0 {
            self.queue_size = default::DEFAULT_BLOCK_DEVICE_QUEUE_SIZE;
        }

        if self.memory_offset == 0 {
            self.memory_offset = default::DEFAULT_BLOCK_NVDIMM_MEM_OFFSET;
        }
        if !self.enable_vhost_user_store {
            self.vhost_user_store_path = String::new();
        } else if self.vhost_user_store_path.is_empty() {
            self.vhost_user_store_path = default::DEFAULT_VHOST_USER_STORE_PATH.to_string();
        }
        resolve_path!(
            self.vhost_user_store_path,
            "Invalid vhost-user-store-path {}: {}"
        )?;

        Ok(())
    }

    /// Validate the configuration information.
    pub fn validate(&self) -> Result<()> {
        let l = [
            VIRTIO_BLK_PCI,
            VIRTIO_BLK_CCW,
            VIRTIO_BLK_MMIO,
            VIRTIO_PMEM,
            VIRTIO_SCSI,
        ];
        if !l.contains(&self.block_device_driver.as_str()) {
            return Err(std::io::Error::other(format!(
                "{} is unsupported block device type.",
                self.block_device_driver,
            )));
        }
        validate_path!(
            self.vhost_user_store_path,
            "Invalid vhost-user-store-path {}: {}"
        )?;

        validate_block_device_sector_size(self.block_device_logical_sector_size)?;
        validate_block_device_sector_size(self.block_device_physical_sector_size)?;
        let logical = self.block_device_logical_sector_size;
        let physical = self.block_device_physical_sector_size;
        if logical != 0 && physical != 0 && logical > physical {
            return Err(std::io::Error::other(format!(
                "invalid sector sizes: logical ({logical}) must not be larger than physical ({physical})"
            )));
        }

        Ok(())
    }

    /// Validate path of vhost-user storage backend.
    pub fn validate_vhost_user_store_path<P: AsRef<Path>>(&self, path: P) -> Result<()> {
        validate_path_pattern(&self.valid_vhost_user_store_paths, path)
    }

    /// Resolve the effective direct I/O setting for a block device.
    ///
    /// A per-device override takes precedence when set. Read-only devices use
    /// [`Self::block_device_cache_direct_readonly`] when configured, so they
    /// can follow a different caching policy than writable devices.
    /// Everything else falls back to [`Self::block_device_cache_direct`],
    /// which keeps the behaviour unchanged for configurations that do not set
    /// the read-only override.
    pub fn block_device_cache_direct_for_device(
        &self,
        is_readonly: bool,
        per_device_direct: Option<bool>,
    ) -> bool {
        if let Some(direct) = per_device_direct {
            return direct;
        }
        if is_readonly {
            self.block_device_cache_direct_readonly
                .unwrap_or(self.block_device_cache_direct)
        } else {
            self.block_device_cache_direct
        }
    }
}

/// Validate that a block device sector size is 0 or a power of 2 in [512, 65536].
pub fn validate_block_device_sector_size(size: u32) -> Result<()> {
    if size == 0 {
        return Ok(());
    }
    if !(512..=65536).contains(&size) || (size & (size - 1)) != 0 {
        return Err(std::io::Error::other(format!(
            "invalid sector size {size}: must be 0 or a power of 2 between 512 and 65536"
        )));
    }
    Ok(())
}

/// Extra block device image to attach to the VM (e.g. CoCo extension, GPU extension).
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct GuestExtensionImage {
    /// Short name for this extension (e.g. "coco", "gpu"). Used as the virtio-blk
    /// serial so the guest can discover the device via
    /// `/dev/disk/by-id/virtio-extension-<name>` and match kernel cmdline verity
    /// params `kata.extension.<name>.verity_params=...`.
    pub name: String,

    /// Path to the extension image file on the host.
    #[serde(default)]
    pub path: String,

    /// DM-verity parameters for this extension image (root_hash, salt, etc.).
    /// Populated at install time from the image build artifacts.
    #[serde(default)]
    pub verity_params: String,
}

/// Guest kernel boot information.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct BootInfo {
    /// Path to guest kernel file on host.
    #[serde(default)]
    pub kernel: String,

    /// Guest kernel commandline.
    #[serde(default)]
    pub kernel_params: String,

    /// Guest kernel dm-verity parameters.
    #[serde(default)]
    pub kernel_verity_params: String,

    /// Path to initrd file on host.
    #[serde(default)]
    pub initrd: String,

    /// Path to root device on host.
    #[serde(default)]
    pub image: String,

    /// Rootfs filesystem type.
    #[serde(default)]
    pub rootfs_type: String,

    /// Path to the firmware.
    ///
    /// If you want that qemu uses the default firmware, leave this option empty.
    #[serde(default)]
    pub firmware: String,

    /// Block storage driver to be used for the VM rootfs when backed by a block device.
    /// Options include:
    /// - `virtio-pmem`
    /// - `virtio-blk-pci`
    /// - `virtio-blk-mmio`
    #[serde(default)]
    pub vm_rootfs_driver: String,
}

impl BootInfo {
    /// Adjust the configuration information after loading from configuration file.
    pub fn adjust_config(&mut self) -> Result<()> {
        resolve_path!(self.kernel, "guest kernel image file {} is invalid: {}")?;
        resolve_path!(self.image, "guest boot image file {} is invalid: {}")?;
        resolve_path!(self.initrd, "guest initrd image file {} is invalid: {}")?;
        resolve_path!(self.firmware, "firmware image file {} is invalid: {}")?;

        if self.vm_rootfs_driver.is_empty() {
            self.vm_rootfs_driver = default::DEFAULT_BLOCK_DEVICE_TYPE.to_string();
        }

        Ok(())
    }

    /// Validate the configuration information.
    pub fn validate(&self) -> Result<()> {
        validate_path!(self.kernel, "guest kernel image file {} is invalid: {}")?;
        validate_path!(self.image, "guest boot image file {} is invalid: {}")?;
        validate_path!(self.initrd, "guest initrd image file {} is invalid: {}")?;
        validate_path!(self.firmware, "firmware image file {} is invalid: {}")?;
        if !self.image.is_empty() && !self.initrd.is_empty() {
            return Err(std::io::Error::other(
                "Can not configure both initrd and image for boot",
            ));
        }

        let l = [
            VIRTIO_BLK_PCI,
            VIRTIO_BLK_CCW,
            VIRTIO_BLK_MMIO,
            VIRTIO_PMEM,
            VIRTIO_SCSI,
        ];
        if !l.contains(&self.vm_rootfs_driver.as_str()) {
            return Err(std::io::Error::other(format!(
                "{} is unsupported block device type.",
                self.vm_rootfs_driver,
            )));
        }

        Ok(())
    }

    /// Add kernel parameters to bootinfo.
    ///
    /// New parameters are added before the original to let the original ones take priority.
    pub fn add_kernel_params(&mut self, params: Vec<String>) {
        let mut p = params;
        if !self.kernel_params.is_empty() {
            p.push(self.kernel_params.clone());
        }
        self.kernel_params = p.join(KERNEL_PARAM_DELIMITER);
    }

    /// Replace kernel parameters with the same key.
    ///
    /// For each parameter in the new_params string, if a parameter with the same key
    /// already exists in kernel_params, it will be removed before adding the new one.
    /// This allows selective parameter override from annotations without replacing
    /// the entire kernel command line.
    pub fn replace_kernel_params(&mut self, new_params: &str) {
        if new_params.is_empty() {
            return;
        }

        // Parse existing kernel parameters into a map
        let mut existing_params: Vec<(String, String)> = Vec::new();
        for param in self.kernel_params.split(KERNEL_PARAM_DELIMITER) {
            let param = param.trim();
            if param.is_empty() {
                continue;
            }
            // Split by '=' to get key and value
            if let Some(eq_pos) = param.find('=') {
                let key = param[..eq_pos].to_string();
                let value = param[eq_pos + 1..].to_string();
                existing_params.push((key, value));
            } else {
                // Parameter without value (like "quiet")
                existing_params.push((param.to_string(), String::new()));
            }
        }

        // Parse new parameters and collect keys to replace
        let mut new_param_keys: Vec<String> = Vec::new();
        let mut new_param_list: Vec<String> = Vec::new();
        for param in new_params.split(KERNEL_PARAM_DELIMITER) {
            let param = param.trim();
            if param.is_empty() {
                continue;
            }
            if let Some(eq_pos) = param.find('=') {
                let key = param[..eq_pos].to_string();
                new_param_keys.push(key);
            } else {
                new_param_keys.push(param.to_string());
            }
            new_param_list.push(param.to_string());
        }

        // Remove existing parameters that will be replaced
        existing_params.retain(|(key, _)| !new_param_keys.contains(key));

        // Reconstruct kernel_params: existing params + new params
        let mut all_params: Vec<String> = existing_params
            .iter()
            .map(|(key, value)| {
                if value.is_empty() {
                    key.clone()
                } else {
                    format!("{key}={value}")
                }
            })
            .collect();
        all_params.extend(new_param_list);

        self.kernel_params = all_params.join(KERNEL_PARAM_DELIMITER);
    }

    /// Replace kernel dm-verity parameters after validation.
    pub fn replace_kernel_verity_params(&mut self, new_params: &str) -> Result<()> {
        if new_params.trim().is_empty() {
            return Ok(());
        }

        parse_kernel_verity_params(new_params)?;
        self.kernel_verity_params = new_params.to_string();
        Ok(())
    }

    /// Validate guest kernel image annotation.
    pub fn validate_boot_path(&self, path: &str) -> Result<()> {
        validate_path!(path, "path {} is invalid{}")?;
        Ok(())
    }
}

/// Virtual CPU configuration information.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct CpuInfo {
    /// CPU features, comma-separated list of cpu features to pass to the cpu.
    ///
    /// Example: `cpu_features = "pmu=off,vmx=off"`
    #[serde(default)]
    pub cpu_features: String,

    /// CPU model to pass to QEMU's `-cpu` option.
    /// If unspecified, QEMU uses `host`.
    #[serde(default)]
    pub cpu_model: String,

    /// Default number of vCPUs per SB/VM:
    /// - Unspecified or `0`: Set to `@DEFVCPUS@`
    /// - `< 0`: Set to the actual number of physical cores
    /// - `> 0` and `<= number of physical cores`: Set to specified number
    /// - `> number of physical cores`: Set to actual number of physical cores
    #[serde(default)]
    pub default_vcpus: f32,
    /// vCPU overhead to be added when sandbox/container CPU limits are provided.
    ///
    /// This value is used by runtime-rs static sandbox sizing as:
    /// - if no CPU limits are provided: use `default_vcpus`
    /// - if CPU limits are provided: use `overhead_vcpus + workload_vcpus`
    #[serde(default)]
    pub overhead_vcpus: f32,

    /// Default maximum number of vCPUs per SB/VM:
    /// - Unspecified or `0`: Set to actual number of physical cores or
    ///   maximum vCPUs supported by KVM if exceeded
    /// - `> 0` and `<= number of physical cores`: Set to specified number
    /// - `> number of physical cores`: Set to actual number of physical cores or
    ///   maximum vCPUs supported by KVM if exceeded
    ///
    /// # WARNING
    ///
    /// - This impacts memory footprint and CPU hotplug functionality
    /// - On ARM with GICv2, max is 8
    #[serde(default)]
    pub default_maxvcpus: u32,

    /// Disables nested virtualization in the guest for Cloud Hypervisor.
    ///
    /// If unspecified, the option is omitted from the Cloud Hypervisor configuration.
    #[serde(default)]
    pub disable_nested_virtualization: Option<bool>,
}

impl CpuInfo {
    /// Adjust the configuration information after loading from configuration file.
    pub fn adjust_config(&mut self) -> Result<()> {
        let features: Vec<&str> = self.cpu_features.split(',').map(|v| v.trim()).collect();
        self.cpu_features = features.join(",");

        let cpus = num_cpus::get() as f32;

        // adjust default_maxvcpus
        if self.default_maxvcpus == 0 || self.default_maxvcpus as f32 > cpus {
            self.default_maxvcpus = cpus as u32;
        }

        // adjust default_vcpus
        if self.default_vcpus < 0.0 || self.default_vcpus > cpus {
            self.default_vcpus = cpus;
        } else if self.default_vcpus == 0.0 {
            self.default_vcpus = default::DEFAULT_GUEST_VCPUS as f32;
        }

        if self.default_vcpus > self.default_maxvcpus as f32 {
            self.default_vcpus = self.default_maxvcpus as f32;
        }

        Ok(())
    }

    /// Validate the configuration information.
    pub fn validate(&self) -> Result<()> {
        if self.default_vcpus > self.default_maxvcpus as f32 {
            return Err(std::io::Error::other(format!(
                "The default_vcpus({}) is greater than default_maxvcpus({})",
                self.default_vcpus, self.default_maxvcpus,
            )));
        }
        Ok(())
    }
}

/// Configuration information for debug
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct DebugInfo {
    /// Enable debug output for hypervisor and kernel parameters.
    #[serde(default)]
    pub enable_debug: bool,

    /// Log level for hypervisor. Possible values:
    /// - `trace`
    /// - `debug`
    /// - `info`
    /// - `warn`
    /// - `error`
    /// - `critical`
    #[serde(default = "default_hypervisor_log_level")]
    pub log_level: String,

    /// Enable dumping information about guest page structures.
    #[serde(default)]
    pub guest_memory_dump_paging: bool,

    /// Path to save guest memory dump files.
    ///
    /// When `GUEST_PANICKED` event occurs, guest memory will be dumped here.
    ///
    /// # WARNING
    ///
    /// Dumping guest memory can be time-consuming and use significant disk space.
    #[serde(default)]
    pub guest_memory_dump_path: String,

    /// Add a debug monitor socket when `enable_debug = true`.
    ///
    /// # WARNING
    ///
    /// Anyone with access to the monitor socket can take full control of Qemu.
    /// **Never** use in production.
    ///
    /// Valid values:
    /// - `"hmp"`
    /// - `"qmp"`
    /// - `"qmp-pretty"` (formatted JSON)
    ///
    /// Empty string disables this feature (default).
    ///
    /// Example usage in configuration:
    /// ```toml
    /// extra_monitor_socket = "hmp"
    /// ```
    #[serde(default, alias = "dbg_monitor_socket")]
    pub extra_monitor_socket: String,
}

impl DebugInfo {
    /// Adjust the configuration information after loading from configuration file.
    pub fn adjust_config(&mut self) -> Result<()> {
        Ok(())
    }

    /// Validate the configuration information.
    pub fn validate(&self) -> Result<()> {
        Ok(())
    }
}

fn default_hypervisor_log_level() -> String {
    String::from("info")
}

/// Virtual machine device configuration information.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct DeviceInfo {
    /// Number of bridges for hot plugging devices.
    ///
    /// # Limitations
    ///
    /// - Only PCI bridges supported
    /// - Max 30 devices per bridge
    /// - Max 5 PCI bridges per VM
    ///
    /// # Configuration
    ///
    /// - Unspecified or `0`: Set to `@DEFBRIDGES@`
    /// - `> 1` and `<= 5`: Set to specified number
    /// - `> 5`: Set to 5
    #[serde(default)]
    pub default_bridges: u32,

    /// Cold-plug VFIO devices to a PCIe port type.
    ///
    /// Accepted values: `"no-port"` (default, disabled), `"root-port"`.
    /// In confidential compute environments hot-plugging can compromise
    /// security, so devices are cold-plugged instead.
    #[serde(default)]
    pub cold_plug_vfio: String,

    /// Number of PCIe root ports to create during VM creation.
    ///
    /// Valid when `machine_type = "q35"`.
    #[serde(default)]
    pub pcie_root_port: u32,

    /// Number of PCIe switch ports to create during VM creation.
    ///
    /// Valid when `machine_type = "q35"`.
    #[serde(default)]
    pub pcie_switch_port: u32,

    /// Enable vIOMMU device.
    ///
    /// Adds kernel parameters: `intel_iommu=on,iommu=pt`
    #[serde(default)]
    pub enable_iommu: bool,

    /// Set `iommu_platform=on` for VM devices.
    #[serde(default)]
    pub enable_iommu_platform: bool,

    /// Enable balloon device reporting.
    #[serde(default)]
    pub reclaim_guest_freed_memory: bool,
}

impl DeviceInfo {
    /// Adjust the configuration information after loading from configuration file.
    pub fn adjust_config(&mut self) -> Result<()> {
        if self.default_bridges > MAX_BRIDGE_SIZE {
            self.default_bridges = MAX_BRIDGE_SIZE;
        }

        Ok(())
    }

    /// Validate the configuration information.
    pub fn validate(&self) -> Result<()> {
        if self.default_bridges > MAX_BRIDGE_SIZE {
            return Err(std::io::Error::other(format!(
                "The configured PCI bridges {} are too many",
                self.default_bridges,
            )));
        }
        // Root Port and Switch Port cannot be set simultaneously
        if self.pcie_root_port > 0 && self.pcie_switch_port > 0 {
            return Err(std::io::Error::other(
                "Root Port and Switch Port set at the same time is forbidden.",
            ));
        }

        Ok(())
    }
}

/// Virtual machine PCIe Topology configuration.
#[derive(Clone, Debug, Default)]
pub struct TopologyConfigInfo {
    /// Hypervisor name.
    pub hypervisor_name: String,

    /// Device information.
    pub device_info: DeviceInfo,
}

impl TopologyConfigInfo {
    /// Initialize the topology config info from TOML config.
    pub fn new(toml_config: &TomlConfig) -> Option<Self> {
        // Firecracker does not support PCIe Devices, so we should not initialize such a PCIe topology for it.
        // If the case of fc hit, just return None.
        let hypervisor_names = [
            HYPERVISOR_NAME_QEMU,
            HYPERVISOR_NAME_CH,
            HYPERVISOR_NAME_DRAGONBALL,
            HYPERVISOR_NAME_FIRECRACKER,
            HYPERVISOR_NAME_REMOTE,
        ];
        let hypervisor_name = toml_config.runtime.hypervisor_name.as_str();
        if !hypervisor_names.contains(&hypervisor_name) {
            return None;
        }

        let hv = toml_config.hypervisor.get(hypervisor_name)?;
        Some(Self {
            hypervisor_name: hypervisor_name.to_string(),
            device_info: hv.device_info.clone(),
        })
    }
}

/// Configuration information for virtual machine.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct MachineInfo {
    /// Virtual machine model/type.
    #[serde(default)]
    pub machine_type: String,

    /// Machine accelerators as comma-separated list.
    ///
    /// Example: `machine_accelerators = "nosmm,nosmbus,nosata,nopit,static-prt,nofw"`
    #[serde(default)]
    pub machine_accelerators: String,

    /// Flash image files for VM.
    ///
    /// Format: `["/path/to/flash0.img", "/path/to/flash1.img"]`
    #[serde(default)]
    pub pflashes: Vec<String>,

    /// Default entropy source path.
    ///
    /// Options:
    /// - `/dev/urandom` (non-blocking, recommended)
    /// - `/dev/random` (blocking, may cause boot delays)
    #[serde(default)]
    pub entropy_source: String,

    /// List of valid entropy source paths for annotations.
    ///
    /// Default: empty (all annotations rejected)
    #[serde(default)]
    pub valid_entropy_sources: Vec<String>,
}

impl MachineInfo {
    /// Adjust the configuration information after loading from configuration file.
    pub fn adjust_config(&mut self) -> Result<()> {
        let accelerators: Vec<&str> = self
            .machine_accelerators
            .split(',')
            .map(|v| v.trim())
            .collect();
        self.machine_accelerators = accelerators.join(",");

        for pflash in self.pflashes.iter_mut() {
            resolve_path!(*pflash, "Flash image file {} is invalid: {}")?;
        }
        resolve_path!(self.entropy_source, "Entropy source {} is invalid: {}")?;

        Ok(())
    }

    /// Validate the configuration information.
    pub fn validate(&self) -> Result<()> {
        for pflash in self.pflashes.iter() {
            validate_path!(*pflash, "Flash image file {} is invalid: {}")?;
        }
        validate_path!(self.entropy_source, "Entropy source {} is invalid: {}")?;
        Ok(())
    }

    /// Validate path of entropy source.
    pub fn validate_entropy_source<P: AsRef<Path>>(&self, path: P) -> Result<()> {
        validate_path_pattern(&self.valid_entropy_sources, path)
    }
}

/// Huge page type for VM RAM backend
#[derive(Clone, Debug, Deserialize_enum_str, Serialize_enum_str, PartialEq, Eq, Default)]
pub enum HugePageType {
    /// Memory allocated using hugetlbfs backend
    #[serde(rename = "hugetlbfs")]
    #[default]
    Hugetlbfs,

    /// Memory allocated using transparent huge pages
    #[serde(rename = "thp")]
    THP,
}

/// Virtual machine memory configuration information.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct MemoryInfo {
    /// Default memory size in MiB for SB/VM.
    #[serde(default)]
    pub default_memory: u32,
    /// Memory overhead in MiB to be added when sandbox/container memory
    /// limits are provided.
    ///
    /// This value is used by runtime-rs static sandbox sizing as:
    /// - if no memory limits are provided: use `default_memory`
    /// - if memory limits are provided: use `overhead_memory + workload_memory`
    #[serde(default)]
    pub overhead_memory: u32,

    /// Default maximum memory in MiB per SB/VM:
    /// - Unspecified or `0`: Set to actual physical RAM
    /// - `> 0` and `<= physical RAM`: Set to specified number
    /// - `> physical RAM`: Set to actual physical RAM
    #[serde(default)]
    pub default_maxmemory: u32,

    /// Default memory slots per SB/VM.
    ///
    /// Determines how many times memory can be hot-added.
    #[serde(default)]
    pub memory_slots: u32,

    /// Pre-allocate VM RAM (reduces container density).
    #[serde(default)]
    pub enable_mem_prealloc: bool,

    /// Use huge pages for VM RAM.
    #[serde(default)]
    pub enable_hugepages: bool,

    /// Huge page type:
    /// - `hugetlbfs`
    /// - `thp`
    #[serde(default)]
    pub hugepage_type: HugePageType,

    /// Enable virtio-mem.
    ///
    /// Requires `echo 1 > /proc/sys/vm/overcommit_memory`
    #[serde(default)]
    pub enable_virtio_mem: bool,

    /// Enable swap in guest.
    #[serde(default)]
    pub enable_guest_swap: bool,

    /// Swap device path in guest (when `enable_guest_swap = true`).
    #[serde(default = "default_guest_swap_path")]
    pub guest_swap_path: String,

    /// Swap size as percentage of total memory.
    #[serde(default = "default_guest_swap_size_percent")]
    pub guest_swap_size_percent: u64,

    /// Threshold in seconds before creating swap device.
    #[serde(default = "default_guest_swap_create_threshold_secs")]
    pub guest_swap_create_threshold_secs: u64,
}

fn default_guest_swap_size_percent() -> u64 {
    100
}

fn default_guest_swap_path() -> String {
    "/run/kata-containers/swap".to_string()
}

fn default_guest_swap_create_threshold_secs() -> u64 {
    60
}

/// Get host memory size in MiB.
/// Retrieves the total physical memory of the host across different platforms.
pub fn host_memory_mib() -> io::Result<u64> {
    // Select a platform-specific implementation via a function pointer.
    let get_memory: fn() -> io::Result<u64> = {
        #[cfg(target_os = "linux")]
        {
            || {
                let info = nix::sys::sysinfo::sysinfo().map_err(io::Error::other)?;
                Ok(info.ram_total() / (1024 * 1024)) // MiB
            }
        }

        #[cfg(target_os = "macos")]
        {
            || {
                use sysctl::{Ctl, CtlValue, Sysctl};

                let v = Ctl::new("hw.memsize")
                    .map_err(io::Error::other)?
                    .value()
                    .map_err(io::Error::other)?;

                let bytes = match v {
                    CtlValue::S64(x) if x >= 0 => x as u64,
                    other => {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            format!("unexpected sysctl hw.memsize value type: {:?}", other),
                        ));
                    }
                };

                Ok(bytes / (1024 * 1024)) // MiB
            }
        }

        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            || {
                Err(io::Error::new(
                    io::ErrorKind::Unsupported,
                    "host memory query not implemented on this platform",
                ))
            }
        }
    };

    get_memory()
}

impl MemoryInfo {
    /// Adjusts the configuration information after loading from a configuration file.
    ///
    /// This method sets `default_maxmemory` if it's currently zero,
    /// calculating it from the total system memory.
    pub fn adjust_config(&mut self) -> Result<()> {
        let host_memory = host_memory_mib()?;

        if u64::from(self.default_memory) > host_memory {
            self.default_memory = host_memory as u32;
        }

        if self.default_maxmemory == 0 || u64::from(self.default_maxmemory) > host_memory {
            self.default_maxmemory = host_memory as u32;
        }

        // Apply PowerPC64 memory alignment
        #[cfg(all(target_arch = "powerpc64", target_endian = "little"))]
        self.adjust_ppc64_memory_alignment()?;

        Ok(())
    }

    /// Adjusts memory values for PowerPC64 little-endian systems to meet
    /// QEMU's 256MB block size alignment requirement.
    ///
    /// Ensures default_memory is at least 1024MB and both default_memory
    /// and default_maxmemory are aligned to 256MB boundaries.
    /// Returns an error if aligned values would be equal.
    #[cfg(all(target_arch = "powerpc64", target_endian = "little"))]
    fn adjust_ppc64_memory_alignment(&mut self) -> Result<()> {
        const PPC64_MEM_BLOCK_SIZE: u64 = 256;
        const MIN_MEMORY_MB: u64 = 1024;

        fn align_memory(value: u64) -> u64 {
            (value / PPC64_MEM_BLOCK_SIZE) * PPC64_MEM_BLOCK_SIZE
        }

        let mut mem_size = u64::from(self.default_memory);
        let max_mem_size = u64::from(self.default_maxmemory);

        // Ensure minimum memory size
        if mem_size < MIN_MEMORY_MB {
            info!(
                sl!(),
                "PowerPC: Increasing default_memory from {}MB to minimum {}MB",
                mem_size,
                MIN_MEMORY_MB
            );
            mem_size = MIN_MEMORY_MB;
        }

        // Align both values to 256MB boundaries
        let aligned_mem = align_memory(mem_size);
        let aligned_max_mem = align_memory(max_mem_size);

        if aligned_mem != mem_size {
            info!(
                sl!(),
                "PowerPC: Aligned default_memory from {}MB to {}MB", mem_size, aligned_mem
            );
        }

        if aligned_max_mem != max_mem_size {
            info!(
                sl!(),
                "PowerPC: Aligned default_maxmemory from {}MB to {}MB",
                max_mem_size,
                aligned_max_mem
            );
        }

        // Check if aligned values are equal
        if aligned_max_mem != 0 && aligned_max_mem <= aligned_mem {
            return Err(std::io::Error::other(format!(
                "PowerPC: default_maxmemory ({}MB) <= default_memory ({}MB) after alignment. \
                Requires maxmemory > memory. Please increase default_maxmemory.",
                aligned_max_mem, aligned_mem
            )));
        }
        info!(
            sl!(),
            "PowerPC: Memory alignment applied - memory: {}MB, max_memory: {}MB",
            aligned_mem,
            aligned_max_mem
        );

        self.default_memory = aligned_mem as u32;
        self.default_maxmemory = aligned_max_mem as u32;

        Ok(())
    }

    /// Validates the memory configuration information.
    ///
    /// This ensures that critical memory parameters like `default_memory`
    /// and `memory_slots` are non-zero.
    pub fn validate(&self) -> Result<()> {
        if self.default_memory == 0 {
            return Err(std::io::Error::other(
                "Configured memory size for guest VM is zero",
            ));
        }
        if self.memory_slots == 0 {
            return Err(std::io::Error::other(
                "Configured memory slots for guest VM are zero",
            ));
        }

        Ok(())
    }
}

/// Configuration information for network settings.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct NetworkInfo {
    /// Include one virtio-net interface in Dragonball templates.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub preplug_network: bool,

    /// If set to `true`, disables the `vhost-net` backend for `virtio-net`.
    ///
    /// The default is `false`, which prioritizes network I/O performance
    /// over security (as `vhost-net` runs in ring0).
    #[serde(default)]
    pub disable_vhost_net: bool,

    /// Sets the maximum inbound bandwidth for network I/O in bits/sec for the sandbox/VM.
    ///
    /// In QEMU, this is implemented using classful `qdiscs HTB` (Hierarchy Token Bucket)
    /// to manage traffic. A value of `0` indicates an unlimited rate (default).
    #[serde(default)]
    pub rx_rate_limiter_max_rate: u64,

    /// Sets the maximum outbound bandwidth for network I/O in bits/sec for the sandbox/VM.
    ///
    /// In QEMU, this is implemented using classful `qdiscs HTB` (Hierarchy Token Bucket)
    /// and `ifb` (Intermediate Functional Block) to manage traffic. A value of `0`
    /// indicates an unlimited rate (default).
    #[serde(default)]
    pub tx_rate_limiter_max_rate: u64,

    /// Configures the number of network queues.
    #[serde(default)]
    pub network_queues: u32,

    /// Enables checksum offload, TSO and UFO on virtio-net devices.
    ///
    /// Only used by Cloud Hypervisor, which turns these offloads off by
    /// default since v54.0. Enable them only on host kernels that include
    /// Linux commit 6785011f8b16 (CVE-2026-99999). When false, Kata does not
    /// set them, so Cloud Hypervisor's own default applies.
    #[serde(default)]
    pub enable_network_offloads: bool,
}

impl NetworkInfo {
    /// Adjusts the network configuration information after loading from a configuration file.
    /// (Currently, this method performs no adjustments.)
    pub fn adjust_config(&mut self) -> Result<()> {
        if self.network_queues == 0 {
            self.network_queues = 1;
        }
        if self.network_queues > MAX_NETWORK_QUEUES {
            self.network_queues = MAX_NETWORK_QUEUES;
        }

        Ok(())
    }

    /// Validates the network configuration information.
    /// (Currently, this method performs no specific validations beyond basic type checks.)
    pub fn validate(&self) -> Result<()> {
        Ok(())
    }
}

/// Configuration information for rootless user.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RootlessUser {
    /// The UID of the rootless user.
    #[serde(default)]
    pub uid: u32,

    /// The GID of the rootless user.
    #[serde(default)]
    pub gid: u32,

    /// The supplementary groups of the rootless user.
    #[serde(default)]
    pub groups: Vec<u32>,

    /// The username of the rootless user.
    #[serde(default)]
    pub user_name: String,
}

/// Configuration information for security settings.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct SecurityInfo {
    /// Enables running the QEMU VMM as a non-root user.
    ///
    /// By default, the QEMU VMM runs as root. When this is set to `true`,
    /// the QEMU VMM process runs as a non-root, randomly generated user.
    /// Refer to the documentation for limitations of this mode.
    #[serde(default)]
    pub rootless: bool,

    /// Configuration information for rootless user.
    ///
    /// This field must be set if the `rootless` configuration above is enabled.
    /// It contains the UID, GID, supplementary groups, and the user name of the non-root user
    /// that will be used to run the VMM process.
    #[serde(default)]
    pub rootless_user: Option<RootlessUser>,

    /// Disables `seccomp` for the guest VM.
    #[serde(default)]
    pub disable_seccomp: bool,

    /// Enables confidential guest support.
    ///
    /// Toggling this setting may activate different hardware features, ranging from
    /// memory encryption to both memory and CPU-state encryption and integrity.
    /// The Kata Containers runtime dynamically detects the available feature set
    /// and aims to enable the largest possible one.
    #[serde(default)]
    pub confidential_guest: bool,

    /// If `false`, SEV (Secure Encrypted Virtualization) is preferred even if
    /// SEV-SNP (Secure Nested Paging) is also available.
    #[serde(default)]
    pub sev_snp_guest: bool,

    /// SNP 'ID Block' and 'ID Authentication Information Structure'.
    /// If one of snp_id_block or snp_id_auth is specified, the other must be specified, too.
    /// Notice that the default SNP policy of QEMU (0x30000) is used by Kata, if not explicitly
    /// set via 'snp_guest_policy' option. The IDBlock contains the guest policy as field, and
    /// it must match the value from 'snp_guest_policy' or, if unset, the QEMU default policy.
    /// 96-byte, base64-encoded blob to provide the 'ID Block' structure for the
    /// SNP_LAUNCH_FINISH command defined in the SEV-SNP firmware ABI (QEMU default: all-zero)
    #[serde(default)]
    pub snp_id_block: String,

    /// 4096-byte, base64-encoded blob to provide the 'ID Authentication Information Structure'
    /// for the SNP_LAUNCH_FINISH command defined in the SEV-SNP firmware ABI (QEMU default: all-zero)
    #[serde(default)]
    pub snp_id_auth: String,

    /// SNP Guest Policy, the 'POLICY' parameter to the SNP_LAUNCH_START command.
    /// If unset, the QEMU default policy (0x30000) will be used.
    /// Notice that the guest policy is enforced at VM launch, and your pod VMs
    /// won't start at all if the policy denys it. This will be indicated by a
    /// 'SNP_LAUNCH_START' error.
    #[serde(default = "default_snp_guest_policy")]
    pub snp_guest_policy: u32,

    /// Path to OCI hook binaries in the *guest rootfs*.
    ///
    /// This setting does not affect host-side hooks, which must instead be
    /// added to the OCI spec passed to the runtime.
    ///
    /// To create a rootfs with hooks, you can customize the osbuilder scripts:
    /// <https://github.com/kata-containers/kata-containers/tree/main/tools/osbuilder>
    ///
    /// Hooks must be stored in a subdirectory of `guest_hook_path` according to
    /// their hook type, e.g., `guest_hook_path/{prestart,poststart,poststop}`.
    /// The agent will scan these directories for executable files and add them,
    /// in lexicographical order, to the lifecycle of the guest container.
    ///
    /// Hooks are executed in the runtime namespace of the guest. See the official
    /// Open Containers Initiative (OCI) documentation for more details:
    /// <https://github.com/opencontainers/runtime-spec/blob/v1.0.1/config.md#posix-platform-hooks>
    ///
    /// Warnings will be logged if any error is encountered while scanning for hooks,
    /// but it will not abort container execution.
    #[serde(default)]
    pub guest_hook_path: String,

    /// Initdata provides dynamic configuration (such as policies, configs, and identity files)
    /// in an encoded format that users inject into the TEE Guest upon CVM launch.
    ///
    /// It is implemented based on the `InitData Specification`:
    /// <https://github.com/confidential-containers/trustee/blob/61c1dc60ee1f926c2eb95d69666c2430c3fea808/kbs/docs/initdata.md>
    #[serde(default)]
    pub initdata: String,

    /// List of valid annotation names for the hypervisor.
    ///
    /// Each member of the list is a regular expression, representing the base name
    /// of the annotation (e.g., "path" for "io.katacontainers.config.hypervisor.path").
    #[serde(default)]
    pub enable_annotations: Vec<String>,

    /// Defines the Intel Quote Generation Service (QGS) port exposed from the host.
    #[serde(
        default = "default_qgs_port",
        rename = "tdx_quote_generation_service_socket_port"
    )]
    pub qgs_port: u32,

    /// Qemu seccomp sandbox feature
    /// comma-separated list of seccomp sandbox features to control the syscall access.
    /// For example, `seccomp_sandbox = "on,obsolete=deny,elevateprivileges=deny,spawn=deny,resourcecontrol=deny"`
    /// Another note: enabling this feature may reduce performance, you may enable
    /// /proc/sys/net/core/bpf_jit_enable to reduce the impact. see https://man7.org/linux/man-pages/man8/bpfc.8.html
    pub seccomp_sandbox: Option<String>,

    /// selinux_label defines SELinux label for the guest
    #[serde(default)]
    pub selinux_label: Option<String>,
}

fn default_qgs_port() -> u32 {
    4050
}

fn default_snp_guest_policy() -> u32 {
    0x30000
}

impl SecurityInfo {
    /// Adjusts the security configuration information after loading from a configuration file.
    ///
    /// Sets `guest_hook_path` to its default value if it is empty.
    pub fn adjust_config(&mut self) -> Result<()> {
        Ok(())
    }

    /// Validates the security configuration information.
    /// (Currently, this method performs no specific validations.)
    pub fn validate(&self) -> Result<()> {
        Ok(())
    }

    /// Checks whether a given annotation key is enabled based on the `enable_annotations` list.
    ///
    /// Returns `true` if the annotation key (after removing the `KATA_ANNO_CFG_HYPERVISOR_PREFIX`)
    /// matches any of the regular expressions in `enable_annotations`.
    pub fn is_annotation_enabled(&self, path: &str) -> bool {
        if !path.starts_with(KATA_ANNO_CFG_HYPERVISOR_PREFIX) {
            return false;
        }
        let pos = KATA_ANNO_CFG_HYPERVISOR_PREFIX.len();
        let key = &path[pos..];
        if let Ok(set) = RegexSet::new(&self.enable_annotations) {
            return set.is_match(key);
        }
        false
    }

    /// Validates a given file system path.
    pub fn validate_path(&self, path: &str) -> Result<()> {
        validate_path!(path, "path {} is invalid{}")?;
        Ok(())
    }
}

/// Configuration information for shared filesystems, such as virtio-fs-nydus and virtio-fs.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct SharedFsInfo {
    /// Type of shared file system to use:
    /// - `virtio-fs` (default)
    /// - `inline-virtio-fs`
    /// - `virtio-fs-nydus`
    /// - `none` (disables shared filesystem)
    pub shared_fs: Option<String>,

    /// Path to the `vhost-user-fs` daemon executable.
    #[serde(default)]
    pub virtio_fs_daemon: String,

    /// List of valid annotation values for the `virtiofsd` daemon.
    ///
    /// If not set, the default is an empty list, meaning all annotations are rejected.
    #[serde(default)]
    pub valid_virtio_fs_daemon_paths: Vec<String>,

    /// Extra arguments for the `virtiofsd` daemon.
    ///
    /// Format example: `["-o", "arg1=xxx,arg2", "-o", "hello world", "--arg3=yyy"]`
    ///
    /// Refer to `virtiofsd -h` for possible options.
    #[serde(default)]
    pub virtio_fs_extra_args: Vec<String>,

    /// Cache mode for `virtio-fs`:
    /// - `never`: Metadata, data, and pathname lookups are not cached in the guest.
    ///   They are always fetched from the host, and any changes are immediately pushed to the host.
    /// - `auto`: Metadata and pathname lookup cache expires after a configured amount of time
    ///   (default is 1 second). Data is cached while the file is open (close-to-open consistency).
    /// - `always`: Metadata, data, and pathname lookups are cached in the guest and never expire.
    #[serde(default)]
    pub virtio_fs_cache: String,

    /// Default size of the DAX cache in MiB for `virtio-fs`.
    #[serde(default)]
    pub virtio_fs_cache_size: u32,

    /// Default size of virtqueues for `virtio-fs`.
    #[serde(default)]
    pub virtio_fs_queue_size: u32,

    /// Enables `virtio-fs` DAX (Direct Access) window if `true`.
    #[serde(default)]
    pub virtio_fs_is_dax: bool,
}

impl SharedFsInfo {
    /// Adjusts the shared filesystem configuration after loading from a configuration file.
    ///
    /// Handles default values for `shared_fs` type, `virtio-fs` specific settings
    /// (daemon path, cache mode, DAX) or `inline-virtio-fs` settings.
    pub fn adjust_config(&mut self) -> Result<()> {
        if self.shared_fs.as_deref() == Some(NO_VIRTIO_FS) {
            self.shared_fs = None;
            return Ok(());
        }

        if self.shared_fs.as_deref() == Some("") {
            self.shared_fs = Some(default::DEFAULT_SHARED_FS_TYPE.to_string());
        }
        match self.shared_fs.as_deref() {
            Some(VIRTIO_FS) => self.adjust_virtio_fs(false)?,
            Some(VIRTIO_FS_INLINE) => self.adjust_virtio_fs(true)?,
            Some(VIRTIO_FS_NYDUS) => self.adjust_virtio_fs(false)?,
            _ => {}
        }

        Ok(())
    }

    /// Validates the shared filesystem configuration.
    ///
    /// Checks the validity of the selected `shared_fs` type and
    /// performs specific validations for `virtio-fs` and `inline-virtio-fs` settings.
    pub fn validate(&self) -> Result<()> {
        match self.shared_fs.as_deref() {
            None => Ok(()),
            Some(VIRTIO_FS) => self.validate_virtio_fs(false),
            Some(VIRTIO_FS_INLINE) => self.validate_virtio_fs(true),
            Some(VIRTIO_FS_NYDUS) => self.validate_virtio_fs(false),
            Some(v) => Err(std::io::Error::other(format!("Invalid shared_fs type {v}"))),
        }
    }

    /// Validates the path of the virtio-fs daemon, especially for annotations.
    pub fn validate_virtiofs_daemon_path<P: AsRef<Path>>(&self, path: P) -> Result<()> {
        validate_path_pattern(&self.valid_virtio_fs_daemon_paths, path)
    }

    /// Adjusts virtio-fs specific configuration settings.
    ///
    /// Handles `virtio_fs_daemon` path resolution (unless in inline mode),
    /// default `virtio_fs_cache` mode, and `virtio_fs_is_dax` with `virtio_fs_cache_size`.
    fn adjust_virtio_fs(&mut self, inline: bool) -> Result<()> {
        // inline mode doesn't need external virtiofsd daemon
        if !inline {
            resolve_path!(
                self.virtio_fs_daemon,
                "Virtio-fs daemon path {} is invalid: {}"
            )?;
        }

        if self.virtio_fs_cache.is_empty() {
            self.virtio_fs_cache = default::DEFAULT_VIRTIO_FS_CACHE_MODE.to_string();
        }
        if self.virtio_fs_cache == *"none" {
            warn!(sl!(), "virtio-fs cache mode `none` is deprecated since Kata Containers 2.5.0 and will be removed in the future release, please use `never` instead. For more details please refer to https://github.com/kata-containers/kata-containers/issues/4234.");
            self.virtio_fs_cache = default::DEFAULT_VIRTIO_FS_CACHE_MODE.to_string();
        }
        if self.virtio_fs_is_dax && self.virtio_fs_cache_size == 0 {
            self.virtio_fs_cache_size = default::DEFAULT_VIRTIO_FS_DAX_SIZE_MB;
        }
        if !self.virtio_fs_is_dax && self.virtio_fs_cache_size != 0 {
            self.virtio_fs_is_dax = true;
        }
        Ok(())
    }

    /// Validates virtio-fs specific configuration settings.
    ///
    /// Checks the validity of the `virtio_fs_daemon` path (unless in inline mode),
    /// `virtio_fs_cache` mode, and `virtio_fs_is_dax` with `virtio_fs_cache_size`.
    fn validate_virtio_fs(&self, inline: bool) -> Result<()> {
        // inline mode doesn't need external virtiofsd daemon
        if !inline {
            validate_path!(
                self.virtio_fs_daemon,
                "Virtio-fs daemon path {} is invalid: {}"
            )?;
        }

        let l = ["never", "auto", "always"];

        if !l.contains(&self.virtio_fs_cache.as_str()) {
            return Err(std::io::Error::other(format!(
                "Invalid virtio-fs cache mode: {}",
                self.virtio_fs_cache,
            )));
        }
        if self.virtio_fs_is_dax && self.virtio_fs_cache_size == 0 {
            return Err(std::io::Error::other(format!(
                "Invalid virtio-fs DAX window size: {}",
                self.virtio_fs_cache_size,
            )));
        }
        Ok(())
    }
}

/// Configuration information for a remote hypervisor type.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct RemoteInfo {
    /// Socket path for the remote hypervisor.
    #[serde(default)]
    pub hypervisor_socket: String,

    /// Timeout (in seconds) for creating the remote hypervisor.
    #[serde(default)]
    pub hypervisor_timeout: i32,

    /// GPU specific annotations (currently only applicable for Remote Hypervisor).
    /// Specifies the number of GPUs required for the Kata VM.
    #[serde(default)]
    pub default_gpus: u32,
    /// Specifies the GPU model, e.g., "tesla", "h100", "a100", "radeon", etc.
    #[serde(default)]
    pub default_gpu_model: String,
}

/// Configuration information for vm template.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct VmTemplateInfo {
    /// Indicate whether the VM is being created as a template VM.
    #[serde(default)]
    pub boot_to_be_template: bool,

    /// Indicate whether the VM should be created from an existing template VM.
    #[serde(default)]
    pub boot_from_template: bool,

    /// memory_path is the memory file path of VM memory.
    #[serde(default)]
    pub memory_path: String,

    /// device_state_path is the VM device state file path.
    #[serde(default)]
    pub device_state_path: String,
}

impl VmTemplateInfo {
    /// Adjust the configuration information after loading from configuration file.
    pub fn adjust_config(&mut self) -> Result<()> {
        Ok(())
    }

    /// Validate the configuration information.
    pub fn validate(&self) -> Result<()> {
        Ok(())
    }
}

/// Configuration information for VM factory (templating, caches, etc.).
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Factory {
    /// Enable VM templating support.
    /// When enabled, new VMs may be created from a template to speed up creation.
    #[serde(default, rename = "enable_template")]
    pub enable_template: bool,

    /// Specifies the path of template.
    /// Example: "/run/vc/vm/template"
    #[serde(default)]
    pub template_path: String,

    /// Optional absolute directory holding templates keyed by effective VM configuration.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub template_pool: Option<String>,
}

/// Common configuration information for hypervisors.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct Hypervisor {
    /// Path to the hypervisor executable.
    #[serde(default)]
    pub path: String,
    /// List of valid annotation values for the hypervisor path.
    ///
    /// Each member of the list is a path pattern as described by `glob(3)`.
    /// The default is an empty list (all annotations rejected) if not set.
    #[serde(default)]
    pub valid_hypervisor_paths: Vec<String>,

    /// Hypervisor control executable path.
    #[serde(default)]
    pub ctlpath: String,
    /// List of valid annotation values for the hypervisor control executable path.
    ///
    /// Each member of the list is a path pattern as described by `glob(3)`.
    /// The default is an empty list (all annotations rejected) if not set.
    #[serde(default)]
    pub valid_ctlpaths: Vec<String>,

    /// Path to the jailer executable.
    #[serde(default)]
    pub jailer_path: String,
    /// List of valid annotation values for the hypervisor jailer path.
    ///
    /// Each member of the list is a path pattern as described by `glob(3)`.
    /// The default is an empty list (all annotations rejected) if not set.
    #[serde(default)]
    pub valid_jailer_paths: Vec<String>,

    /// Disables the runtime customizations applied when running on top of a VMM.
    ///
    /// Setting this to `true` will make the runtime behave as it would when running on bare metal.
    #[serde(default)]
    pub disable_nesting_checks: bool,

    /// Enables the use of iothreads (data-plane).
    ///
    /// This is currently implemented for SCSI devices and for virtio-blk-pci devices
    /// that support hotplug when `indep_iothreads` is greater than 0.
    /// When enabled, I/O operations are handled in a separate I/O thread.
    #[serde(default)]
    pub enable_iothreads: bool,

    /// Number of independent IO threads for virtio-blk-pci devices.
    ///
    /// When set to a value greater than 0, creates independent IO threads
    /// that can be attached to virtio-blk-pci devices during hotplug.
    /// Requires enable_iothreads to be true for virtio-blk-pci devices to use these threads.
    #[serde(default)]
    pub indep_iothreads: u32,

    /// Block device configuration information.
    #[serde(default, flatten)]
    pub blockdev_info: BlockDeviceInfo,

    /// Guest system boot information.
    #[serde(default, flatten)]
    pub boot_info: BootInfo,

    /// Additional block device images to attach to the VM (e.g. CoCo extension).
    /// Each image is cold-plugged as a read-only virtio-blk device.
    #[serde(default)]
    pub guest_extension_images: Vec<GuestExtensionImage>,

    /// Guest virtual CPU configuration information.
    #[serde(default, flatten)]
    pub cpu_info: CpuInfo,

    /// Debug configuration information.
    #[serde(default, flatten)]
    pub debug_info: DebugInfo,

    /// Device configuration information.
    #[serde(default, flatten)]
    pub device_info: DeviceInfo,

    /// Virtual machine configuration information.
    #[serde(default, flatten)]
    pub machine_info: MachineInfo,

    /// Virtual machine memory configuration information.
    #[serde(default, flatten)]
    pub memory_info: MemoryInfo,

    /// Network configuration information.
    #[serde(default, flatten)]
    pub network_info: NetworkInfo,

    /// Security configuration information.
    #[serde(default, flatten)]
    pub security_info: SecurityInfo,

    /// Shared file system configuration information.
    #[serde(default, flatten)]
    pub shared_fs: SharedFsInfo,

    /// Remote hypervisor configuration information.
    #[serde(default, flatten)]
    pub remote_info: RemoteInfo,

    /// vm template configuration information.
    #[serde(default, flatten)]
    pub vm_template: VmTemplateInfo,

    /// VM factory configuration information.
    #[serde(default)]
    pub factory: Factory,

    /// A sandbox annotation used to specify the host path to the `prefetch_files.list`
    /// for the container image being used. The runtime will pass this path to the
    /// Hypervisor to search for the corresponding prefetch list file.
    ///
    /// Example: `/path/to/<uid>/xyz.com/fedora:36/prefetch_file.list`
    #[serde(default)]
    pub prefetch_list_path: String,

    /// Vendor customized runtime configuration.
    #[serde(default, flatten)]
    pub vendor: HypervisorVendor,

    /// Disables applying SELinux on the container process within the guest.
    #[serde(default = "yes")]
    pub disable_guest_selinux: bool,

    /// Disable applying SELinux on the VMM process.
    #[serde(default)]
    pub disable_selinux: bool,
}

fn yes() -> bool {
    true
}

impl Hypervisor {
    /// The sandbox must supply the template NIC's TAP before the VM resumes.
    pub fn restores_preplugged_network(&self) -> bool {
        self.vm_template.boot_from_template && self.network_info.preplug_network
    }

    /// Validates the path of the hypervisor executable against configured patterns.
    pub fn validate_hypervisor_path<P: AsRef<Path>>(&self, path: P) -> Result<()> {
        validate_path_pattern(&self.valid_hypervisor_paths, path)
    }

    /// Validates the path of the hypervisor control executable against configured patterns.
    pub fn validate_hypervisor_ctlpath<P: AsRef<Path>>(&self, path: P) -> Result<()> {
        validate_path_pattern(&self.valid_ctlpaths, path)
    }

    /// Validates the path of the jailer executable against configured patterns.
    pub fn validate_jailer_path<P: AsRef<Path>>(&self, path: P) -> Result<()> {
        validate_path_pattern(&self.valid_jailer_paths, path)
    }

    /// Record the SELinux label for the VM's host processes. The label is
    /// ignored when SELinux handling is disabled.
    pub fn set_selinux_label(&mut self, label: Option<String>) {
        if !self.disable_selinux {
            self.security_info.selinux_label = label;
        }
    }

    /// SELinux label to apply to the VM's host processes, or `None` when
    /// SELinux handling is disabled or no label has been assigned.
    pub fn effective_selinux_label(&self) -> Option<&str> {
        if self.disable_selinux {
            None
        } else {
            self.security_info.selinux_label.as_deref()
        }
    }
}

impl ConfigOps for Hypervisor {
    /// Adjusts the overall hypervisor configuration after loading from the configuration file.
    ///
    /// This method iterates through configured hypervisors, calls their respective
    /// plugin adjustments, and then recursively adjusts nested configuration structs
    /// like `blockdev_info`, `boot_info`, etc. It also resolves paths for
    /// `prefetch_list_path`.
    fn adjust_config(conf: &mut TomlConfig) -> Result<()> {
        HypervisorVendor::adjust_config(conf)?;
        let hypervisors: Vec<String> = conf.hypervisor.keys().cloned().collect();
        info!(
            sl!(),
            "Adjusting hypervisor configuration {:?}", hypervisors
        );
        for hypervisor in hypervisors.iter() {
            if let Some(plugin) = get_hypervisor_plugin(hypervisor) {
                plugin.adjust_config(conf)?;
                // Safe to unwrap() because `hypervisor` is a valid key in the hash map.
                let hv = conf.hypervisor.get_mut(hypervisor).ok_or_else(|| {
                    io::Error::new(io::ErrorKind::NotFound, "hypervisor not found".to_string())
                })?;
                hv.blockdev_info.adjust_config()?;
                hv.boot_info.adjust_config()?;
                for extra in &mut hv.guest_extension_images {
                    resolve_path!(extra.path, "extra image file {} is invalid: {}")?;
                }
                hv.cpu_info.adjust_config()?;
                hv.debug_info.adjust_config()?;
                hv.device_info.adjust_config()?;
                hv.machine_info.adjust_config()?;
                hv.memory_info.adjust_config()?;
                hv.network_info.adjust_config()?;
                hv.security_info.adjust_config()?;
                hv.shared_fs.adjust_config()?;
                hv.vm_template.adjust_config()?;
                resolve_path!(
                    hv.prefetch_list_path,
                    "prefetch_list_path `{}` is invalid: {}"
                )?;
            } else {
                return Err(std::io::Error::other(format!(
                    "Can not find plugin for hypervisor {hypervisor}",
                )));
            }
        }

        Ok(())
    }

    /// Validates the overall hypervisor configuration.
    ///
    /// This method iterates through configured hypervisors, calls their respective
    /// plugin validations, and then recursively validates nested configuration structs
    /// and various paths (`path`, `ctlpath`, `jailer_path`, `prefetch_list_path`).
    fn validate(conf: &TomlConfig) -> Result<()> {
        HypervisorVendor::validate(conf)?;

        let hypervisors: Vec<String> = conf.hypervisor.keys().cloned().collect();
        for hypervisor in hypervisors.iter() {
            if let Some(plugin) = get_hypervisor_plugin(hypervisor) {
                plugin.validate(conf)?;

                // Safe to unwrap() because `hypervisor` is a valid key in the hash map.
                let hv = conf.hypervisor.get(hypervisor).unwrap();
                hv.blockdev_info.validate()?;
                hv.boot_info.validate()?;
                for extra in &hv.guest_extension_images {
                    validate_path!(extra.path, "extra image file {} is invalid: {}")?;
                    if extra.name.is_empty() {
                        return Err(std::io::Error::other(
                            "guest_extension_images entry is missing required 'name' field",
                        ));
                    }
                    if !extra
                        .name
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
                    {
                        return Err(std::io::Error::other(format!(
                            "guest_extension_images '{}' has an invalid name: only ASCII \
                             alphanumerics, '-' and '_' are allowed (the name is used in the \
                             virtio-blk serial and in the kata.extension.<name>.verity_params \
                             kernel parameter)",
                            extra.name
                        )));
                    }
                    if !extra.verity_params.trim().is_empty() {
                        parse_kernel_verity_params(&extra.verity_params).map_err(|e| {
                            std::io::Error::other(format!(
                                "guest_extension_images '{}' has invalid verity_params: {}",
                                extra.name, e
                            ))
                        })?;
                    }
                }
                hv.cpu_info.validate()?;
                hv.debug_info.validate()?;
                hv.device_info.validate()?;
                hv.machine_info.validate()?;
                hv.memory_info.validate()?;

                let net = &hv.network_info;
                net.validate()?;
                if net.preplug_network
                    && (hypervisor != HYPERVISOR_NAME_DRAGONBALL || !net.disable_vhost_net)
                {
                    return Err(io::Error::other(
                        "preplug_network requires Dragonball with disable_vhost_net = true",
                    ));
                }

                hv.security_info.validate()?;
                hv.shared_fs.validate()?;
                hv.vm_template.validate()?;
                validate_path!(hv.path, "Hypervisor binary path `{}` is invalid: {}")?;
                validate_path!(
                    hv.ctlpath,
                    "Hypervisor control executable `{}` is invalid: {}"
                )?;
                validate_path!(hv.jailer_path, "Hypervisor jailer path `{}` is invalid: {}")?;
                validate_path!(
                    hv.prefetch_list_path,
                    "prefetch_files.list path `{}` is invalid: {}"
                )?;
            } else {
                return Err(std::io::Error::other(format!(
                    "Can not find plugin for hypervisor {hypervisor}",
                )));
            }
        }

        Ok(())
    }
}

#[cfg(not(feature = "enable-vendor"))]
mod vendor {
    use super::*;

    /// Vendor customization runtime configuration.
    #[derive(Clone, Debug, Default, Deserialize, Serialize)]
    pub struct HypervisorVendor {}

    impl ConfigOps for HypervisorVendor {}
}

#[cfg(feature = "enable-vendor")]
#[path = "vendor.rs"]
mod vendor;

pub use self::vendor::HypervisorVendor;
use crate::config::validate_path_pattern;
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_register_plugin() {
        let db = DragonballConfig::new();
        db.register();

        let db = Arc::new(DragonballConfig::new());
        register_hypervisor_plugin("dragonball", db);

        assert!(get_hypervisor_plugin("dragonball").is_some());
        assert!(get_hypervisor_plugin("dragonball2").is_none());
    }

    #[test]
    fn test_effective_selinux_label() {
        let mut hypervisor = Hypervisor::default();
        assert_eq!(hypervisor.effective_selinux_label(), None);

        hypervisor.security_info.selinux_label = Some("label".to_string());
        assert_eq!(hypervisor.effective_selinux_label(), Some("label"));

        hypervisor.disable_selinux = true;
        assert_eq!(hypervisor.effective_selinux_label(), None);
    }

    #[test]
    fn test_set_selinux_label() {
        let mut hypervisor = Hypervisor::default();
        hypervisor.set_selinux_label(Some("label".to_string()));
        assert_eq!(
            hypervisor.security_info.selinux_label.as_deref(),
            Some("label")
        );

        let mut hypervisor = Hypervisor {
            disable_selinux: true,
            ..Default::default()
        };
        hypervisor.set_selinux_label(Some("label".to_string()));
        assert_eq!(hypervisor.security_info.selinux_label, None);
    }

    #[test]
    fn test_add_kernel_params() {
        let mut boot_info = BootInfo {
            ..Default::default()
        };
        let params = vec![
            String::from("foo"),
            String::from("bar"),
            String::from("baz=faz"),
        ];
        boot_info.add_kernel_params(params);

        assert_eq!(boot_info.kernel_params, String::from("foo bar baz=faz"));

        let new_params = vec![
            String::from("boo=far"),
            String::from("a"),
            String::from("b=c"),
        ];
        boot_info.add_kernel_params(new_params);

        assert_eq!(
            boot_info.kernel_params,
            String::from("boo=far a b=c foo bar baz=faz")
        );
    }

    #[test]
    fn test_cpu_info_adjust_config() {
        // get CPU cores of the test node
        let node_cpus = num_cpus::get() as f32;
        let default_vcpus = default::DEFAULT_GUEST_VCPUS as f32;

        struct TestData<'a> {
            desc: &'a str,
            input: &'a mut CpuInfo,
            output: CpuInfo,
        }

        let tests = &mut [
            TestData {
                desc: "all with default values",
                input: &mut CpuInfo {
                    cpu_features: "".to_string(),
                    cpu_model: "".to_string(),
                    default_vcpus: 0.0,
                    overhead_vcpus: 0.0,
                    default_maxvcpus: 0,
                    disable_nested_virtualization: None,
                },
                output: CpuInfo {
                    cpu_features: "".to_string(),
                    cpu_model: "".to_string(),
                    default_vcpus,
                    overhead_vcpus: 0.0,
                    default_maxvcpus: node_cpus as u32,
                    disable_nested_virtualization: None,
                },
            },
            TestData {
                desc: "all with big values",
                input: &mut CpuInfo {
                    cpu_features: "a,b,c".to_string(),
                    cpu_model: "EPYC-Genoa".to_string(),
                    default_vcpus: 9999999.0,
                    overhead_vcpus: 0.0,
                    default_maxvcpus: 9999999,
                    disable_nested_virtualization: None,
                },
                output: CpuInfo {
                    cpu_features: "a,b,c".to_string(),
                    cpu_model: "EPYC-Genoa".to_string(),
                    default_vcpus: node_cpus,
                    overhead_vcpus: 0.0,
                    default_maxvcpus: node_cpus as u32,
                    disable_nested_virtualization: None,
                },
            },
            TestData {
                desc: "default_vcpus lager than default_maxvcpus",
                input: &mut CpuInfo {
                    cpu_features: "a, b ,c".to_string(),
                    cpu_model: "".to_string(),
                    default_vcpus: -1.0,
                    overhead_vcpus: 0.0,
                    default_maxvcpus: 1,
                    disable_nested_virtualization: None,
                },
                output: CpuInfo {
                    cpu_features: "a,b,c".to_string(),
                    cpu_model: "".to_string(),
                    default_vcpus: 1.0,
                    overhead_vcpus: 0.0,
                    default_maxvcpus: 1,
                    disable_nested_virtualization: None,
                },
            },
            TestData {
                desc: "overhead_vcpus explicitly set keeps value",
                input: &mut CpuInfo {
                    cpu_features: "x, y".to_string(),
                    cpu_model: "".to_string(),
                    default_vcpus: 0.0,
                    overhead_vcpus: 0.5,
                    default_maxvcpus: 2,
                    disable_nested_virtualization: None,
                },
                output: CpuInfo {
                    cpu_features: "x,y".to_string(),
                    cpu_model: "".to_string(),
                    default_vcpus,
                    overhead_vcpus: 0.5,
                    default_maxvcpus: 2,
                    disable_nested_virtualization: None,
                },
            },
        ];

        for tc in tests.iter_mut() {
            // we can ensure that unwrap will not panic
            tc.input.adjust_config().unwrap();

            assert_eq!(
                tc.input.cpu_features, tc.output.cpu_features,
                "test[{}] cpu_features",
                tc.desc
            );
            assert_eq!(
                tc.input.default_vcpus, tc.output.default_vcpus,
                "test[{}] default_vcpus",
                tc.desc
            );
            assert_eq!(
                tc.input.default_maxvcpus, tc.output.default_maxvcpus,
                "test[{}] default_maxvcpus",
                tc.desc
            );
            assert_eq!(
                tc.input.overhead_vcpus, tc.output.overhead_vcpus,
                "test[{}] overhead_vcpus",
                tc.desc
            );
            assert_eq!(
                tc.input.cpu_model, tc.output.cpu_model,
                "test[{}] cpu_model",
                tc.desc
            );
        }
    }

    #[test]
    fn test_memory_info_adjust_config_keeps_explicit_overhead_memory() {
        let mut mem = MemoryInfo {
            default_memory: 1024,
            overhead_memory: 512,
            default_maxmemory: 4096,
            ..Default::default()
        };

        mem.adjust_config().unwrap();

        assert_eq!(mem.overhead_memory, 512);
        assert_eq!(mem.default_memory, 1024);
        assert_eq!(mem.default_maxmemory, 4096);
    }

    #[cfg(all(target_arch = "powerpc64", target_endian = "little"))]
    use rstest::rstest;

    #[rstest]
    #[case::memory_below_minimum(512, 2048, 1024, 2048)]
    #[case::already_aligned(1024, 2048, 1024, 2048)]
    #[case::unaligned_rounds_down(1100, 2100, 1024, 2048)]
    #[cfg(all(target_arch = "powerpc64", target_endian = "little"))]
    fn test_adjust_ppc64_memory_alignment_success(
        #[case] input_memory: u32,
        #[case] input_maxmemory: u32,
        #[case] expected_memory: u32,
        #[case] expected_maxmemory: u32,
    ) {
        let mut mem = MemoryInfo {
            default_memory: input_memory,
            default_maxmemory: input_maxmemory,
            ..Default::default()
        };

        let result = mem.adjust_ppc64_memory_alignment();
        assert!(
            result.is_ok(),
            "Expected success but got error: {:?}",
            result.err()
        );
        assert_eq!(
            mem.default_memory, expected_memory,
            "Memory not aligned correctly"
        );
        assert_eq!(
            mem.default_maxmemory, expected_maxmemory,
            "Max memory not aligned correctly"
        );
    }

    #[rstest]
    #[case::equal_after_alignment(1024, 1100, "Requires maxmemory > memory")]
    #[case::maxmemory_less_than_memory(2048, 1500, "Requires maxmemory > memory")]
    #[cfg(all(target_arch = "powerpc64", target_endian = "little"))]
    fn test_adjust_ppc64_memory_alignment_errors(
        #[case] input_memory: u32,
        #[case] input_maxmemory: u32,
        #[case] expected_error_msg: &str,
    ) {
        let mut mem = MemoryInfo {
            default_memory: input_memory,
            default_maxmemory: input_maxmemory,
            ..Default::default()
        };

        let result = mem.adjust_ppc64_memory_alignment();
        assert!(
            result.is_err(),
            "Expected error but got success for memory={}, maxmemory={}",
            input_memory,
            input_maxmemory
        );

        let error_msg = result.unwrap_err().to_string();
        assert!(
            error_msg.contains(expected_error_msg),
            "Error message '{}' does not contain expected text '{}'",
            error_msg,
            expected_error_msg
        );
    }

    #[test]
    fn test_block_device_read_only_slots_config_defaults() {
        for (input, expected) in [
            ("", 1),
            ("block_device_read_only_slots = 0", 0),
            ("block_device_read_only_slots = 3", 3),
        ] {
            // Exercise the flattened configuration used by existing TOML files.
            let config: Hypervisor = toml::from_str(input).unwrap();
            assert_eq!(config.blockdev_info.block_device_read_only_slots, expected);
        }
        assert_eq!(BlockDeviceInfo::default().block_device_read_only_slots, 1);
    }

    #[rstest::rstest]
    #[case::omitted("", false)]
    #[case::explicit_false("enable_network_offloads = false", false)]
    #[case::explicit_true("enable_network_offloads = true", true)]
    fn test_enable_network_offloads_config(#[case] input: &str, #[case] expected: bool) {
        let config: Hypervisor = toml::from_str(input).unwrap();
        assert_eq!(config.network_info.enable_network_offloads, expected);
    }

    #[test]
    fn test_validate_block_device_sector_size_valid() {
        for size in [0, 512, 1024, 2048, 4096, 8192, 16384, 32768, 65536] {
            assert!(
                validate_block_device_sector_size(size).is_ok(),
                "expected size {} to be accepted",
                size
            );
        }
    }

    #[test]
    fn test_validate_block_device_sector_size_not_power_of_two() {
        for size in [3, 100, 1000, 3000, 5000] {
            assert!(
                validate_block_device_sector_size(size).is_err(),
                "expected non-power-of-2 size {} to be rejected",
                size
            );
        }
    }

    #[test]
    fn test_validate_block_device_sector_size_below_minimum() {
        for size in [1, 256] {
            assert!(
                validate_block_device_sector_size(size).is_err(),
                "expected below-minimum size {} to be rejected",
                size
            );
        }
    }

    #[test]
    fn test_validate_block_device_sector_size_above_maximum() {
        for size in [131072, 1048576] {
            assert!(
                validate_block_device_sector_size(size).is_err(),
                "expected above-maximum size {} to be rejected",
                size
            );
        }
    }

    fn blockdev_info_with_sectors(logical: u32, physical: u32) -> BlockDeviceInfo {
        BlockDeviceInfo {
            block_device_driver: VIRTIO_BLK_PCI.to_string(),
            block_device_logical_sector_size: logical,
            block_device_physical_sector_size: physical,
            ..Default::default()
        }
    }

    #[test]
    fn test_validate_block_device_sector_sizes_valid() {
        assert!(blockdev_info_with_sectors(0, 0).validate().is_ok());
        assert!(blockdev_info_with_sectors(512, 0).validate().is_ok());
        assert!(blockdev_info_with_sectors(0, 4096).validate().is_ok());
        assert!(blockdev_info_with_sectors(512, 4096).validate().is_ok());
        assert!(blockdev_info_with_sectors(4096, 4096).validate().is_ok());
        assert!(blockdev_info_with_sectors(512, 512).validate().is_ok());
    }

    #[test]
    fn test_validate_block_device_sector_sizes_logical_exceeds_physical() {
        assert!(
            blockdev_info_with_sectors(4096, 512).validate().is_err(),
            "logical > physical should be rejected"
        );
        assert!(
            blockdev_info_with_sectors(4096, 1024).validate().is_err(),
            "logical > physical should be rejected"
        );
        assert!(
            blockdev_info_with_sectors(65536, 512).validate().is_err(),
            "logical > physical should be rejected"
        );
    }

    #[test]
    fn test_block_device_cache_direct_for_device() {
        struct TestData {
            desc: &'static str,
            direct: bool,
            direct_readonly: Option<bool>,
            is_readonly: bool,
            per_device_direct: Option<bool>,
            expect_direct: bool,
        }

        let tests = vec![
            // Without the read-only override, read-only devices inherit
            // block_device_cache_direct.
            TestData {
                desc: "unset readonly override inherits direct=false",
                direct: false,
                direct_readonly: None,
                is_readonly: true,
                per_device_direct: None,
                expect_direct: false,
            },
            TestData {
                desc: "unset readonly override inherits direct=true",
                direct: true,
                direct_readonly: None,
                is_readonly: true,
                per_device_direct: None,
                expect_direct: true,
            },
            // Writable devices always follow block_device_cache_direct.
            TestData {
                desc: "writable device keeps direct=true despite readonly override",
                direct: true,
                direct_readonly: Some(false),
                is_readonly: false,
                per_device_direct: None,
                expect_direct: true,
            },
            TestData {
                desc: "writable device keeps direct=false despite readonly override",
                direct: false,
                direct_readonly: Some(true),
                is_readonly: false,
                per_device_direct: None,
                expect_direct: false,
            },
            // With the override set, read-only devices follow it.
            TestData {
                desc: "readonly override=false disables direct I/O for read-only device",
                direct: true,
                direct_readonly: Some(false),
                is_readonly: true,
                per_device_direct: None,
                expect_direct: false,
            },
            TestData {
                desc: "readonly override=true enables direct I/O for read-only device",
                direct: false,
                direct_readonly: Some(true),
                is_readonly: true,
                per_device_direct: None,
                expect_direct: true,
            },
            // An explicit per-device override wins over everything.
            TestData {
                desc: "per-device override wins over readonly override",
                direct: true,
                direct_readonly: Some(false),
                is_readonly: true,
                per_device_direct: Some(true),
                expect_direct: true,
            },
            TestData {
                desc: "per-device override wins over direct",
                direct: false,
                direct_readonly: None,
                is_readonly: false,
                per_device_direct: Some(true),
                expect_direct: true,
            },
        ];

        for t in tests {
            let blockdev_info = BlockDeviceInfo {
                block_device_cache_direct: t.direct,
                block_device_cache_direct_readonly: t.direct_readonly,
                ..Default::default()
            };
            assert_eq!(
                blockdev_info
                    .block_device_cache_direct_for_device(t.is_readonly, t.per_device_direct),
                t.expect_direct,
                "test case: {}",
                t.desc
            );
        }
    }
}
