// Copyright (c) 2019-2022 Alibaba Cloud
// Copyright (c) 2019-2022 Ant Group
//
// SPDX-License-Identifier: Apache-2.0
//

#[macro_use]
extern crate slog;

logging::logger_with_subsystem!(sl, "hypervisor");

pub mod device;
pub mod hypervisor_persist;
pub use device::driver::*;
pub use device::pci_path::PciPath;
use device::DeviceType;
#[cfg(has_dragonball)]
pub mod dragonball;
// Firecracker upstream only releases binaries for x86_64 and aarch64
// (see https://github.com/firecracker-microvm/firecracker/releases), so there
// is no point compiling the in-tree driver on other architectures. Use the
// same architecture gate as `ch` (further down in this file) for consistency.
#[cfg(has_firecracker)]
pub mod firecracker;
mod kernel_param;
#[cfg(has_openvmm)]
pub mod openvmm;
#[cfg(feature = "qemu")]
pub mod qemu;
#[cfg(feature = "remote")]
pub mod remote;
pub mod selinux;
pub use kernel_param::Param;
pub mod utils;
use std::{collections::HashMap, path::PathBuf, time::Duration};

#[cfg(has_cloud_hypervisor)]
pub mod ch;

use anyhow::Result;
use async_trait::async_trait;
use hypervisor_persist::HypervisorState;
use kata_types::capabilities::{Capabilities, CapabilityBits};
use kata_types::config::hypervisor::{
    Hypervisor as HypervisorConfig, RootlessUser, MAX_NETWORK_QUEUES,
};

pub use kata_types::config::hypervisor::HYPERVISOR_NAME_CH;

#[cfg(has_openvmm)]
pub use kata_types::config::hypervisor::HYPERVISOR_NAME_OPENVMM;

/// A start that fails with this spawned no VMM, so its caller has no exit
/// to confirm before it cleans up.
#[derive(Debug, thiserror::Error)]
#[error("{0:#}")]
pub struct VmmNotSpawned(pub anyhow::Error);

// Config which driver to use as vm root dev
const VM_ROOTFS_DRIVER_BLK: &str = "virtio-blk-pci";
const VM_ROOTFS_DRIVER_BLK_CCW: &str = "virtio-blk-ccw";
const VM_ROOTFS_DRIVER_PMEM: &str = "virtio-pmem";
const VM_ROOTFS_DRIVER_MMIO: &str = "virtio-blk-mmio";

//Configure the root corresponding to the driver
const VM_ROOTFS_ROOT_BLK: &str = "/dev/vda1";
const VM_ROOTFS_ROOT_PMEM: &str = "/dev/pmem0p1";

// before using hugepages for VM, we need to mount hugetlbfs
// /dev/hugepages will be the mount point
// mkdir -p /dev/hugepages
// mount -t hugetlbfs none /dev/hugepages
pub const HUGETLBFS: &str = "hugetlbfs";
// Constants required for Dragonball VMM when enabled.
// Gated on both feature and arch so they activate together with `pub mod
// dragonball;` above (the dragonball crate only builds on x86_64/aarch64).
#[cfg(has_dragonball)]
const DEV_HUGEPAGES: &str = "/dev/hugepages";
#[cfg(has_dragonball)]
const SHMEM: &str = "shmem";
#[cfg(has_dragonball)]
const HUGE_SHMEM: &str = "hugeshmem";

pub const HYPERVISOR_DRAGONBALL: &str = "dragonball";
pub const HYPERVISOR_QEMU: &str = "qemu";
pub const HYPERVISOR_FIRECRACKER: &str = "firecracker";
pub const HYPERVISOR_REMOTE: &str = "remote";

pub const DEFAULT_HYBRID_VSOCK_NAME: &str = "kata.hvsock";
pub const JAILER_ROOT: &str = "root";

/// default hotplug timeout
#[allow(dead_code)]
const DEFAULT_HOTPLUG_TIMEOUT: u64 = 250;

// Used only by the dragonball, cloud-hypervisor and firecracker drivers, all
// of which are gated to `target_arch = "x86_64"|"aarch64"`. Without the gate
// here, `cargo clippy --all-features -- -D warnings` (i.e. what `make check`
// runs via utils.mk's `standard_rust_check`) fails on s390x/ppc64le/riscv64gc
// with `enum VmmState is never used`.
#[cfg(any(has_dragonball, has_firecracker, has_cloud_hypervisor, has_openvmm))]
#[derive(PartialEq, Debug, Clone)]
pub(crate) enum VmmState {
    NotReady,
    #[cfg(any(
        feature = "dragonball",
        feature = "firecracker",
        feature = "cloud-hypervisor"
    ))]
    VmmServerReady,
    VmRunning,
}

// vcpu mapping from vcpu number to thread number
#[derive(Debug, Default)]
pub struct VcpuThreadIds {
    pub vcpus: HashMap<u32, u32>,
}

#[derive(Debug, Default)]
pub struct MemoryConfig {
    pub slot: u32,
    pub size_mb: u32,
    pub addr: u64,
    pub probe: bool,
}

#[derive(Debug, thiserror::Error)]
#[error("VM checkpoint timed out after {0:?}")]
pub struct VmCheckpointTimeout(pub Duration);

#[derive(Debug)]
pub enum VmSaveOptions {
    Template,
    Workload {
        /// Private directory in which the VMM stores its native checkpoint
        /// files. The directory exists and is empty when `save_vm` is called.
        state_path: PathBuf,
        timeout: Option<Duration>,
    },
}

#[derive(Debug, Default)]
pub struct VmSaveResult {
    pub transient_memory: Option<std::fs::File>,
    pub delta_ranges: Option<Vec<VmMemoryRange>>,
    /// Actual mapping backing for a delta, including template-backed VMs.
    pub memory_base: Option<std::sync::Arc<std::fs::File>>,
    /// Actual VM CPU and memory topology captured with a workload snapshot.
    pub resource_topology: Option<VmResourceTopology>,
}

impl VmSaveResult {
    /// A template save must publish persistent files instead of a memory capture.
    pub fn validate_template(&self) -> Result<()> {
        if self.transient_memory.is_some() {
            return Err(anyhow::anyhow!(
                "template save unexpectedly returned transient memory"
            ));
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VmResourceTopology {
    /// Total online vCPUs present in the checkpointed VM.
    pub vcpus: u32,
    /// Total guest memory, including hotplugged memory, in MiB.
    pub memory_mb: u32,
}

/// A memory-file range shared with native snapshot codecs.
pub use dbs_snapshot::MemoryRange as VmMemoryRange;

#[derive(Clone, Debug)]
pub struct VmRestoreOptions {
    /// Private directory containing the verified native VMM checkpoint files.
    pub state_path: PathBuf,
    /// Guest-visible MAC addresses in stable virtual network-device order. The
    /// current workload checkpoint/restore profile supports one network device.
    pub network_macs: Vec<[u8; 6]>,
    /// Resource topology including VM memory and vcpus.
    pub resource_topology: VmResourceTopology,
}

impl From<&VmRestoreOptions> for VmResourceTopology {
    fn from(options: &VmRestoreOptions) -> Self {
        options.resource_topology
    }
}

impl VmResourceTopology {
    /// Reject an impossible memory size before handing the snapshot to the VMM.
    /// The backend still checks KVM limits and allocates the requested memory.
    pub(crate) fn validate_host_memory(self) -> Result<()> {
        let host_mib = nix::sys::sysinfo::sysinfo()?.ram_total() / (1024 * 1024);
        if self.memory_mb == 0 || u64::from(self.memory_mb) > host_mib {
            return Err(anyhow::anyhow!(
                "checkpoint requires {} MiB of guest memory, target host has {host_mib} MiB",
                self.memory_mb
            ));
        }
        Ok(())
    }

    pub fn validate_restored(self, actual: Self) -> Result<()> {
        if self != actual {
            return Err(anyhow::anyhow!(
                "restored VM resource topology mismatch: expected {:?}, actual {:?}",
                self,
                actual
            ));
        }
        Ok(())
    }
}

#[derive(Debug)]
pub struct VmStartOptions {
    pub timeout: i32,
    pub restore: Option<VmRestoreOptions>,
}

impl VmStartOptions {
    pub fn is_restore(&self) -> bool {
        self.restore.is_some()
    }

    pub(crate) fn normalize_config(&self, config: &mut HypervisorConfig) {
        if self.is_restore() {
            config.vm_template = Default::default();
        }
    }

    pub fn regular_timeout(self) -> Result<i32> {
        if self.restore.is_some() {
            return Err(anyhow::anyhow!(
                "VM checkpoint/restore is unsupported by this hypervisor"
            ));
        }
        Ok(self.timeout)
    }
}

impl VmSaveOptions {
    pub fn require_template(&self) -> Result<()> {
        match self {
            Self::Template => Ok(()),
            Self::Workload { .. } => Err(anyhow::anyhow!(
                "VM checkpoint/restore is unsupported by this hypervisor"
            )),
        }
    }
}

#[async_trait]
pub trait Hypervisor: std::fmt::Debug + Send + Sync {
    // vm manager
    async fn prepare_vm(
        &self,
        id: &str,
        netns: Option<String>,
        annotations: &HashMap<String, String>,
        selinux_label: Option<String>,
        options: &VmStartOptions,
    ) -> Result<()>;
    async fn start_vm(&self, options: VmStartOptions) -> Result<()>;
    async fn stop_vm(&self) -> Result<()>;
    async fn wait_vm(&self) -> Result<i32>;
    async fn pause_vm(&self) -> Result<()>;
    async fn save_vm(&self, options: VmSaveOptions) -> Result<VmSaveResult>;

    async fn resume_vm(&self) -> Result<()>;
    async fn resize_vcpu(&self, old_vcpus: u32, new_vcpus: u32) -> Result<(u32, u32)>; // returns (old_vcpus, new_vcpus)
    async fn resize_memory(&self, new_mem_mb: u32) -> Result<(u32, MemoryConfig)>;

    // device manager
    async fn add_device(&self, device: DeviceType) -> Result<DeviceType>;
    async fn remove_device(&self, device: DeviceType) -> Result<()>;
    async fn update_device(&self, device: DeviceType) -> Result<()>;

    // utils
    async fn get_agent_socket(&self) -> Result<String>;
    async fn disconnect(&self);
    async fn hypervisor_config(&self) -> HypervisorConfig;
    /// Queue-pair limit applied before endpoint creation.
    /// Backends may override this with a stricter limit.
    async fn network_queue_limit(&self) -> usize {
        MAX_NETWORK_QUEUES as usize
    }
    async fn get_thread_ids(&self) -> Result<VcpuThreadIds>;
    async fn get_pids(&self) -> Result<Vec<u32>>;
    async fn get_vmm_master_tid(&self) -> Result<u32>;
    async fn get_ns_path(&self) -> Result<String>;
    async fn cleanup(&self) -> Result<()>;
    async fn check(&self) -> Result<()>;
    async fn get_jailer_root(&self) -> Result<String>;
    async fn save_state(&self) -> Result<HypervisorState>;
    async fn capabilities(&self) -> Result<Capabilities>;
    async fn get_hypervisor_metrics(&self) -> Result<String>;
    async fn set_capabilities(&self, flag: CapabilityBits);
    async fn set_guest_memory_block_size(&self, size: u32);
    async fn guest_memory_block_size(&self) -> u32;
    async fn get_passfd_listener_addr(&self) -> Result<(String, u32)>;

    async fn set_rootless_user(&self, _user: RootlessUser) -> Result<()> {
        Err(anyhow::anyhow!(
            "updating the rootless user is not supported for this hypervisor"
        ))
    }

    /// Return the host Unix socket used by this VMM for TDX quote generation.
    /// A VMM that uses another transport, or does not support guest quote
    /// generation, returns `None`.
    async fn tdx_quote_socket_path(&self, _config: &TdxConfig) -> Result<Option<PathBuf>> {
        Ok(None)
    }

    /// Resolve the in-guest PCIe path for a cold-plugged physical-endpoint VF
    /// by querying QMP (query-pci + device search by QEMU device ID).
    /// Only meaningful after the VM has started and QMP is initialised.
    /// Default: Err (non-QEMU hypervisors do not support this).
    async fn resolve_vfio_device_pci_path(&self, hostdev_id: &str) -> Result<PciPath> {
        Err(anyhow::anyhow!(
            "resolve_vfio_device_pci_path not supported for this hypervisor (device: {})",
            hostdev_id
        ))
    }
}
