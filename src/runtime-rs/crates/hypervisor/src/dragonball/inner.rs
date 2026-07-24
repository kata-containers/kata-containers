// Copyright (c) 2019-2022 Alibaba Cloud
// Copyright (c) 2019-2022 Ant Group
//
// SPDX-License-Identifier: Apache-2.0
//

use super::vmm_instance::VmmInstance;
#[cfg(target_arch = "x86_64")]
use crate::ANON;
use crate::{
    device::DeviceType, hypervisor_persist::HypervisorState, kernel_param::KernelParams,
    MemoryConfig, VmmState, DEV_HUGEPAGES, HUGETLBFS, HUGE_SHMEM, HYPERVISOR_DRAGONBALL, SHMEM,
};
use anyhow::{anyhow, Context, Result};
use async_trait::async_trait;
#[cfg(target_arch = "x86_64")]
use dragonball::api::v1::ConfidentialVmType;
use dragonball::{
    api::v1::{BootSourceConfig, VcpuResizeInfo},
    device_manager::{
        balloon_dev_mgr::BalloonDeviceConfigInfo, mem_dev_mgr::MemDeviceConfigInfo,
        rng_dev_mgr::RngDeviceConfigInfo,
    },
    vm::VmConfigInfo,
};

use crate::DEFAULT_HOTPLUG_TIMEOUT;
use kata_sys_util::mount;
use kata_types::{
    capabilities::{Capabilities, CapabilityBits},
    config::{
        hypervisor::{HugePageType, Hypervisor as HypervisorConfig},
        KATA_PATH, PASSFD_LISTENER_PORT,
    },
};
use nix::mount::MsFlags;
use persist::sandbox_persist::Persist;
use std::{cmp::Ordering, time::Duration};
use std::{collections::HashSet, fs::create_dir_all};
use tokio::sync::mpsc;

const DRAGONBALL_KERNEL: &str = "vmlinux";
const DRAGONBALL_INITRD: &str = "initrd";
const DRAGONBALL_ROOT_FS: &str = "rootfs";
const BALLOON_DEVICE_ID: &str = "balloon0";
const MEM_DEVICE_ID: &str = "memmr0";

fn should_insert_host_rng(entropy_source: &str, confidential_guest: bool) -> bool {
    !entropy_source.is_empty() && !confidential_guest
}

#[derive(Debug)]
pub struct DragonballInner {
    /// sandbox id
    pub(crate) id: String,

    /// vm path
    pub(crate) vm_path: String,

    /// jailed flag
    pub(crate) jailed: bool,

    /// chroot base for the jailer
    pub(crate) jailer_root: String,

    /// netns
    pub(crate) netns: Option<String>,

    /// hypervisor config
    pub(crate) config: HypervisorConfig,

    /// vmm state
    pub(crate) state: VmmState,

    /// vmm instance
    pub(crate) vmm_instance: VmmInstance,

    /// hypervisor run dir
    pub(crate) run_dir: String,

    /// pending device
    pub(crate) pending_devices: Vec<DeviceType>,

    /// cached block device
    pub(crate) cached_block_devices: HashSet<String>,

    /// dragonball capabilities
    pub(crate) capabilities: Capabilities,

    /// the size of memory block of guest OS
    pub(crate) guest_memory_block_size_mb: u32,

    /// the hotplug memory size
    pub(crate) mem_hotplug_size_mb: u32,

    /// the balloon size
    pub(crate) balloon_size: u32,

    /// guest-side fd passthrough io listener port, used to initialize
    /// connections for io
    pub(crate) passfd_listener_port: Option<u32>,
}

impl DragonballInner {
    pub fn new(exit_notify: mpsc::Sender<i32>) -> DragonballInner {
        Self::new_with_hypervisor_config(exit_notify, HypervisorConfig::default())
    }

    pub fn new_with_hypervisor_config(
        exit_notify: mpsc::Sender<i32>,
        config: HypervisorConfig,
    ) -> DragonballInner {
        let mut capabilities = Capabilities::new();
        capabilities.set(
            CapabilityBits::BlockDeviceSupport
                | CapabilityBits::BlockDeviceHotplugSupport
                | CapabilityBits::BlockDeviceDiscardSupport
                | CapabilityBits::FsSharingSupport
                | CapabilityBits::HybridVsockSupport
                | CapabilityBits::GuestMemoryProbe
                | CapabilityBits::NetworkDeviceHotplugSupport,
        );

        #[cfg(target_arch = "x86_64")]
        let confidential_vm_type = Self::confidential_vm_type(&config);

        DragonballInner {
            id: "".to_string(),
            vm_path: "".to_string(),
            jailer_root: "".to_string(),
            netns: None,
            config,
            pending_devices: vec![],
            state: VmmState::NotReady,
            jailed: false,
            vmm_instance: VmmInstance::new(
                "",
                exit_notify,
                #[cfg(target_arch = "x86_64")]
                confidential_vm_type,
            ),
            run_dir: "".to_string(),
            cached_block_devices: Default::default(),
            capabilities,
            guest_memory_block_size_mb: 0,
            mem_hotplug_size_mb: 0,
            balloon_size: 0,
            passfd_listener_port: None,
        }
    }

    pub(crate) async fn try_insert_balloon_f_reporting(&mut self) {
        let balloon_config = BalloonDeviceConfigInfo {
            balloon_id: BALLOON_DEVICE_ID.to_owned(),
            size_mib: 0,
            use_shared_irq: None,
            use_generic_irq: None,
            f_deflate_on_oom: false,
            f_reporting: true,
        };
        if let Err(e) = self.vmm_instance.insert_balloon_device(balloon_config) {
            error!(
                sl!(),
                "failed to insert f_reporting balloon device: {:?}", e
            );
        }
    }

    #[cfg(target_arch = "x86_64")]
    fn confidential_vm_type(config: &HypervisorConfig) -> Option<ConfidentialVmType> {
        config
            .security_info
            .confidential_guest
            .then_some(ConfidentialVmType::TDX)
    }

    pub(crate) async fn cold_start_vm(&mut self, timeout: i32) -> Result<()> {
        info!(sl!(), "start sandbox cold");

        self.set_vm_base_config().context("set vm base config")?;
        self.configure_boot_source()?;

        // insert the virtio-rng device before boot: it is cold-plug only
        let entropy_source = &self.config.machine_info.entropy_source;
        let confidential_guest = self.config.security_info.confidential_guest;
        if should_insert_host_rng(entropy_source, confidential_guest) {
            // The VMM opens the entropy source while creating the devices and
            // reports a failure there as a fatal boot error. Probe it first so
            // that a source which is configured but not readable at runtime
            // only costs the VM its virtio-rng device instead of preventing
            // every container on the host from starting.
            match std::fs::File::open(entropy_source) {
                Ok(_) => {
                    let rng_config = RngDeviceConfigInfo {
                        src: entropy_source.clone(),
                        use_shared_irq: None,
                        use_generic_irq: None,
                    };
                    self.vmm_instance
                        .insert_rng_device(rng_config)
                        .context("insert rng device")?;
                }
                Err(e) => warn!(
                    sl!(),
                    "skip virtio-rng, entropy source {} is not readable: {}", entropy_source, e
                ),
            }
        } else if confidential_guest && !entropy_source.is_empty() {
            warn!(sl!(), "skip host-backed virtio-rng for confidential guest");
        }

        // add pending devices
        while let Some(dev) = self.pending_devices.pop() {
            self.add_device(dev).await.context("add_device")?;
        }

        // start vmm and wait ready
        self.start_vmm_instance().context("start vmm instance")?;
        self.wait_vmm_ready(timeout).context("wait vmm")?;

        Ok(())
    }

    fn configure_boot_source(&mut self) -> Result<()> {
        if self.config.vm_template.boot_from_template {
            return Ok(());
        }

        let kernel_params = self.get_kernel_params()?;
        self.set_boot_source(&kernel_params)
            .context("set_boot_source")
    }

    fn get_kernel_params(&self) -> Result<String> {
        let mut kernel_params = KernelParams::new(self.config.debug_info.enable_debug);

        if self.config.boot_info.initrd.is_empty() {
            // When booting from the image, add rootfs and verity parameters here.
            let mut rootfs_params = KernelParams::new_image_rootfs_kernel_params(
                &self.config.boot_info.image,
                &self.config.boot_info.kernel_verity_params,
                &self.config.boot_info.vm_rootfs_driver,
                &self.config.boot_info.rootfs_type,
                true,
            )?;
            kernel_params.append(&mut rootfs_params);
        }

        kernel_params.append(&mut KernelParams::from_string(
            &self.config.boot_info.kernel_params,
        ));
        // A bare key still activates extensions that do not use dm-verity.
        for extra in &self.config.guest_extension_images {
            kernel_params.append(&mut KernelParams::from_string(&format!(
                "kata.extension.{}.verity_params={}",
                extra.name, extra.verity_params
            )));
        }
        if let Some(passfd_listener_port) = self.passfd_listener_port {
            kernel_params.append(&mut KernelParams::from_string(&format!(
                "{PASSFD_LISTENER_PORT}={passfd_listener_port}"
            )));
        }
        info!(sl!(), "prepared kernel_params={:?}", kernel_params);

        kernel_params.to_string().context("kernel params to string")
    }

    pub(crate) fn run_vmm_server(&mut self) -> Result<()> {
        if !self.config.jailer_path.is_empty() {
            self.jailed = true;
        }

        // create jailer root
        create_dir_all(self.jailer_root.as_str())
            .map_err(|e| anyhow!("Failed to create dir {} err : {:?}", self.jailer_root, e))?;

        // create run dir
        self.run_dir = [KATA_PATH, self.id.as_str()].join("/");
        create_dir_all(self.run_dir.as_str())
            .with_context(|| format!("failed to create dir {}", self.run_dir.as_str()))?;

        // run vmm server
        self.vmm_instance
            .run_vmm_server(&self.id, self.netns.clone())
            .context("run vmm server")?;
        self.state = VmmState::VmmServerReady;

        Ok(())
    }

    pub(crate) fn cleanup_resource(&self) -> Result<()> {
        if self.jailed {
            // A failed unjail must fail the step too: the directory removal
            // below must never walk over something still mounted.
            self.umount_jail_resource(DRAGONBALL_KERNEL)?;
            self.umount_jail_resource(DRAGONBALL_ROOT_FS)?;
            for id in &self.cached_block_devices {
                self.umount_jail_resource(id.as_str())?;
            }
        }

        // A removal that failed must fail the step: the state is only kept
        // for a retry while the cleanup reports what it could not do.
        crate::utils::remove_vm_dir(&self.id, &self.vm_path)
            .with_context(|| format!("remove the VM directory {}", self.vm_path))
    }

    fn set_vm_base_config(&mut self) -> Result<()> {
        let serial_path = [&self.run_dir, "console.sock"].join("/");
        let (mem_type, mem_file_path) = if self.config.memory_info.enable_hugepages {
            match self.config.memory_info.hugepage_type {
                HugePageType::THP => (String::from(HUGE_SHMEM), String::from("")),
                HugePageType::Hugetlbfs => (String::from(HUGETLBFS), String::from(DEV_HUGEPAGES)),
            }
        } else {
            #[cfg(target_arch = "x86_64")]
            if self.config.security_info.confidential_guest {
                (String::from(ANON), String::from(""))
            } else {
                (String::from(SHMEM), String::from(""))
            }

            #[cfg(not(target_arch = "x86_64"))]
            (String::from(SHMEM), String::from(""))
        };
        let vm_config = VmConfigInfo {
            serial_path: Some(serial_path),
            mem_size_mib: self.config.memory_info.default_memory as usize,
            vcpu_count: self.config.cpu_info.default_vcpus.ceil() as u8,
            max_vcpu_count: self.config.cpu_info.default_maxvcpus as u8,
            mem_type,
            mem_file_path,
            pci_hotplug_enabled: true,
            ..Default::default()
        };
        info!(sl!(), "vm config: {:?}", vm_config);

        self.vmm_instance
            .set_vm_configuration(vm_config)
            .context("set vm configuration")
    }

    pub(crate) fn umount_jail_resource(&self, jailed_path: &str) -> Result<()> {
        let path = [self.jailer_root.as_str(), jailed_path].join("/");
        // Lazy, and tolerant of a resource that is not mounted any more: a
        // retried cleanup meets its own earlier work.
        match nix::mount::umount2(path.as_str(), nix::mount::MntFlags::MNT_DETACH) {
            Ok(()) | Err(nix::errno::Errno::EINVAL | nix::errno::Errno::ENOENT) => Ok(()),
            Err(e) => Err(e).with_context(|| format!("umount path {}", path)),
        }
    }

    pub(crate) fn get_resource(&self, src: &str, dst: &str) -> Result<String> {
        if self.jailed {
            self.jail_resource(src, dst)
        } else {
            Ok(src.to_string())
        }
    }

    fn jail_resource(&self, src: &str, dst: &str) -> Result<String> {
        info!(sl!(), "jail resource: src {} dst {}", src, dst);
        if src.is_empty() || dst.is_empty() {
            return Err(anyhow!("invalid param src {} dst {}", src, dst));
        }

        let jailed_location = [self.jailer_root.as_str(), dst].join("/");
        mount::bind_mount_unchecked(src, jailed_location.as_str(), false, MsFlags::MS_SLAVE)
            .context("bind_mount")?;

        let mut abs_path = String::from("/");
        abs_path.push_str(dst);
        Ok(abs_path)
    }

    fn set_boot_source(&mut self, kernel_params: &str) -> Result<()> {
        // set boot source
        let kernel_path = self.config.boot_info.kernel.as_str();
        let initrd_path = self.config.boot_info.initrd.as_str();
        #[cfg(target_arch = "x86_64")]
        let firmware_path = self.config.boot_info.firmware.as_str();

        info!(
            sl!(),
            "kernel path {}, initrd path {}, kernel params {}",
            kernel_path,
            initrd_path,
            kernel_params
        );

        let mut initrd = None;

        if !initrd_path.is_empty() {
            initrd = Some(
                self.get_resource(initrd_path, DRAGONBALL_INITRD)
                    .context("get initrd resource")?,
            );
        }

        #[cfg(target_arch = "x86_64")]
        let firmware = if self.config.security_info.confidential_guest && !firmware_path.is_empty()
        {
            Some(firmware_path.to_string())
        } else {
            None
        };
        #[cfg(not(target_arch = "x86_64"))]
        let firmware = None;

        let mut boot_cfg = BootSourceConfig {
            kernel_path: self
                .get_resource(kernel_path, DRAGONBALL_KERNEL)
                .context("get kernel resource")?,
            initrd_path: initrd,
            firmware_path: firmware,
            ..Default::default()
        };

        if !kernel_params.is_empty() {
            boot_cfg.boot_args = Some(kernel_params.to_string());
        }

        self.vmm_instance
            .put_boot_source(boot_cfg)
            .context("put boot source")
    }

    fn start_vmm_instance(&mut self) -> Result<()> {
        info!(sl!(), "Starting VM");
        // Boot from a VM template snapshot instead of cold booting when
        // configured (mirrors the QEMU boot_from_template flow).
        #[cfg(target_arch = "x86_64")]
        if self.config.vm_template.boot_from_template {
            let template = &self.config.vm_template;
            if template.device_state_path.is_empty() || template.memory_path.is_empty() {
                return Err(anyhow!(
                    "vm_template memory_path/device_state_path are not configured"
                ));
            }
            info!(
                sl!(),
                "Starting VM from template snapshot";
                "device_state_path" => &template.device_state_path,
                "memory_path" => &template.memory_path,
            );
            self.vmm_instance
                .instance_start_from_snapshot(
                    template.device_state_path.clone(),
                    template.memory_path.clone(),
                )
                .context("Failed to start vmm from template snapshot")?;
            self.state = VmmState::VmRunning;
            return Ok(());
        }
        #[cfg(not(target_arch = "x86_64"))]
        if self.config.vm_template.boot_from_template {
            return Err(anyhow!(
                "boot_from_template is not supported on this architecture"
            ));
        }
        if self.config.vm_template.boot_to_be_template {
            self.vmm_instance
                .instance_start_for_template()
                .context("Failed to start template vmm")?;
        } else {
            self.vmm_instance
                .instance_start()
                .context("Failed to start vmm")?;
        }
        self.state = VmmState::VmRunning;
        Ok(())
    }

    // wait_vmm_ready will wait for timeout seconds for the VMM to be up and running.
    // This does not mean that the VM is up and running. It only indicates that the VMM is up and
    // running and able to handle commands to setup and launch a VM
    fn wait_vmm_ready(&mut self, timeout: i32) -> Result<()> {
        if timeout < 0 {
            return Err(anyhow!("Invalid param timeout {}", timeout));
        }

        let time_start = std::time::Instant::now();
        loop {
            match self.vmm_instance.is_running() {
                Ok(_) => return Ok(()),
                Err(err) => {
                    let time_now = std::time::Instant::now();
                    if time_now.duration_since(time_start).as_millis() > timeout as u128 {
                        return Err(anyhow!(
                            "waiting vmm ready timeout {} err: {:?}",
                            timeout,
                            err
                        ));
                    }
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
            }
        }
    }

    // check if resizing info is valid
    // the error in this function is not ok to be tolerated, the container boot will fail
    fn precheck_resize_vcpus(&self, old_vcpus: u32, new_vcpus: u32) -> Result<(u32, u32)> {
        // old_vcpus > 0, safe for conversion
        let current_vcpus = old_vcpus;

        // a non-zero positive is required
        if new_vcpus == 0 {
            return Err(anyhow!("resize vcpu error: 0 vcpu resizing is invalid"));
        }

        // cannot exceed maximum value
        if new_vcpus > self.config.cpu_info.default_maxvcpus {
            warn!(
                sl!(),
                "Cannot allocate more vcpus than the max allowed number of vcpus. The maximum allowed amount of vcpus will be used instead.");
            return Ok((current_vcpus, self.config.cpu_info.default_maxvcpus));
        }

        Ok((current_vcpus, new_vcpus))
    }

    // do the check before resizing, returns Result<(old, new)>
    pub(crate) async fn resize_vcpu(&self, old_vcpus: u32, new_vcpus: u32) -> Result<(u32, u32)> {
        if old_vcpus == new_vcpus {
            info!(
                sl!(),
                "resize_vcpu: no need to resize vcpus because old_vcpus is equal to new_vcpus"
            );
            return Ok((new_vcpus, new_vcpus));
        }

        let (old_vcpus, new_vcpus) = self.precheck_resize_vcpus(old_vcpus, new_vcpus)?;
        info!(
            sl!(),
            "check_resize_vcpus passed, passing new_vcpus = {:?} to vmm", new_vcpus
        );

        let cpu_resize_info = VcpuResizeInfo {
            vcpu_count: Some(new_vcpus as u8),
        };
        self.vmm_instance
            .resize_vcpu(
                &cpu_resize_info,
                Some(Duration::from_millis(DEFAULT_HOTPLUG_TIMEOUT)),
            )
            .context(format!(
                "failed to do_resize_vcpus on new_vcpus={new_vcpus:?}"
            ))?;
        Ok((old_vcpus, new_vcpus))
    }

    pub(crate) fn resize_memory(&mut self, new_mem_mb: u32) -> Result<(u32, MemoryConfig)> {
        // check the invalid request memory
        if new_mem_mb > self.hypervisor_config().memory_info.default_maxmemory {
            warn!(
                sl!(),
                "memory size unchanged, the request memory size {} is greater than the max memory size {}",
                new_mem_mb, self.hypervisor_config().memory_info.default_maxmemory
            );

            return Ok((
                0,
                MemoryConfig {
                    ..Default::default()
                },
            ));
        }

        let had_mem_mb = self.config.memory_info.default_memory + self.mem_hotplug_size_mb;
        match new_mem_mb.cmp(&had_mem_mb) {
            Ordering::Greater => {
                // clean virtio-ballon device before hotplug memory, resize to 0
                if self.balloon_size > 0 {
                    let balloon_config = BalloonDeviceConfigInfo {
                        balloon_id: BALLOON_DEVICE_ID.to_owned(),
                        size_mib: 0,
                        use_shared_irq: None,
                        use_generic_irq: None,
                        f_deflate_on_oom: false,
                        f_reporting: self.config.device_info.reclaim_guest_freed_memory,
                    };
                    self.vmm_instance
                        .insert_balloon_device(balloon_config)
                        .context("failed to insert balloon device")?;
                }

                // update the hotplug size
                self.mem_hotplug_size_mb = new_mem_mb - self.config.memory_info.default_memory;
                self.balloon_size = 0;

                let add_mem_mb = new_mem_mb - had_mem_mb;
                self.vmm_instance.insert_mem_device(MemDeviceConfigInfo {
                    mem_id: MEM_DEVICE_ID.to_owned(),
                    size_mib: add_mem_mb as u64,
                    capacity_mib: self.hypervisor_config().memory_info.default_maxmemory as u64,
                    multi_region: true,
                    host_numa_node_id: None,
                    guest_numa_node_id: None,
                    use_shared_irq: None,
                    use_generic_irq: None,
                })?;
            }
            Ordering::Less => {
                // we only use one balloon device here, and resize it to release memory
                // the operation we do here is inserting a new BALLOON_DEVICE_ID device or resizing it
                let balloon_config = BalloonDeviceConfigInfo {
                    balloon_id: BALLOON_DEVICE_ID.to_owned(),
                    size_mib: (had_mem_mb - new_mem_mb) as u64,
                    use_shared_irq: None,
                    use_generic_irq: None,
                    f_deflate_on_oom: false,
                    f_reporting: self.config.device_info.reclaim_guest_freed_memory,
                };
                self.balloon_size = had_mem_mb - new_mem_mb;
                self.vmm_instance
                    .insert_balloon_device(balloon_config)
                    .context("failed to insert balloon device")?;
            }
            Ordering::Equal => {
                // Everything is already set up
                info!(
                    sl!(),
                    "memory size unchanged, no need to do memory resizing"
                );
            }
        };

        Ok((
            new_mem_mb,
            MemoryConfig {
                ..Default::default()
            },
        ))
    }

    pub fn set_hypervisor_config(&mut self, config: HypervisorConfig) {
        self.config = config;
    }

    pub fn hypervisor_config(&self) -> HypervisorConfig {
        self.config.clone()
    }

    pub(crate) fn set_capabilities(&mut self, flag: CapabilityBits) {
        self.capabilities.add(flag);
    }

    pub(crate) fn set_guest_memory_block_size(&mut self, size: u32) {
        self.guest_memory_block_size_mb = size;
    }

    pub(crate) fn guest_memory_block_size_mb(&self) -> u32 {
        self.guest_memory_block_size_mb
    }

    pub fn set_passfd_listener_port(&mut self, port: u32) {
        self.passfd_listener_port = Some(port);
    }
}

#[async_trait]
impl Persist for DragonballInner {
    type State = HypervisorState;
    type ConstructorArgs = mpsc::Sender<i32>;

    /// Save a state of hypervisor
    async fn save(&self) -> Result<Self::State> {
        Ok(HypervisorState {
            hypervisor_type: HYPERVISOR_DRAGONBALL.to_string(),
            id: self.id.clone(),
            vm_path: self.vm_path.clone(),
            jailed: self.jailed,
            jailer_root: self.jailer_root.clone(),
            config: self.hypervisor_config(),
            cached_block_devices: self.cached_block_devices.clone(),
        })
    }

    /// Restore hypervisor
    async fn restore(
        hypervisor_args: Self::ConstructorArgs,
        hypervisor_state: Self::State,
    ) -> Result<Self> {
        #[cfg(target_arch = "x86_64")]
        let confidential_vm_type = Self::confidential_vm_type(&hypervisor_state.config);

        Ok(DragonballInner {
            id: hypervisor_state.id,
            vm_path: hypervisor_state.vm_path,
            jailed: hypervisor_state.jailed,
            jailer_root: hypervisor_state.jailer_root,
            netns: None,
            config: hypervisor_state.config,
            state: VmmState::NotReady,
            vmm_instance: VmmInstance::new(
                "",
                hypervisor_args,
                #[cfg(target_arch = "x86_64")]
                confidential_vm_type,
            ),
            run_dir: String::new(),
            pending_devices: vec![],
            cached_block_devices: hypervisor_state.cached_block_devices,
            capabilities: Capabilities::new(),
            guest_memory_block_size_mb: 0,
            mem_hotplug_size_mb: 0,
            balloon_size: 0,
            passfd_listener_port: None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_rootfs_partition_identity() {
        let image = crate::kernel_param::tests::rootfs_image();
        let (tx, _) = mpsc::channel(1);
        let mut inner = DragonballInner::new(tx);
        inner.config.boot_info.image = image.path().to_str().unwrap().into();
        inner.config.boot_info.rootfs_type = "ext4".into();
        // Match the VM rootfs driver even when container disks use a different
        // transport. Both Dragonball rootfs transports need stable identities.
        inner.config.blockdev_info.block_device_driver = "virtio-scsi".into();
        for driver in [crate::VM_ROOTFS_DRIVER_BLK, crate::VM_ROOTFS_DRIVER_MMIO] {
            inner.config.boot_info.vm_rootfs_driver = driver.into();
            for verity in [
                "",
                "root_hash=abc,salt=def,data_blocks=1,data_block_size=4096,hash_block_size=4096",
            ] {
                inner.config.boot_info.kernel_verity_params = verity.into();
                let params = inner.get_kernel_params().unwrap();
                assert!(!params.contains("/dev/vda"));
                if verity.is_empty() {
                    assert!(params.contains("root=PARTUUID=603f58ab-01"));
                    assert!(params.split_whitespace().any(|param| param == "rootwait"));
                } else {
                    assert!(params.contains("root=/dev/dm-0"));
                    assert!(params.contains("verity 1 PARTUUID=603f58ab-01 PARTUUID=603f58ab-02 "));
                    assert!(
                        params.contains("dm-mod.waitfor=PARTUUID=603f58ab-01,PARTUUID=603f58ab-02")
                    );
                }
            }
        }
    }

    #[test]
    fn test_initrd_skips_rootfs_partition_identity() {
        let (tx, _) = mpsc::channel(1);
        let mut inner = DragonballInner::new(tx);
        inner.config.boot_info.initrd = "/initrd.img".into();
        inner.config.boot_info.image = "/image-must-not-be-opened".into();
        let params = inner.get_kernel_params().unwrap();
        assert!(!params.contains("root="));
        assert!(!params.contains("PARTUUID"));
        assert!(!params.contains("dm-mod."));
    }

    #[test]
    fn test_guest_extension_kernel_params() {
        use kata_types::config::hypervisor::GuestExtensionImage;

        let (tx, _) = mpsc::channel(1);
        let mut inner = DragonballInner::new(tx);
        inner.config.boot_info.initrd = "/initrd.img".into();
        inner.config.guest_extension_images = vec![
            GuestExtensionImage {
                name: "coco".into(),
                path: "/coco.img".into(),
                verity_params: "root_hash=abc,salt=def,data_blocks=1234".into(),
            },
            GuestExtensionImage {
                name: "devkit".into(),
                path: "/devkit.img".into(),
                verity_params: String::new(),
            },
        ];
        inner.passfd_listener_port = Some(1234);

        // Exercise both initrd and image boot paths without starting a VMM.
        for initrd in ["/initrd.img", ""] {
            inner.config.boot_info.initrd = initrd.into();
            inner.config.boot_info.rootfs_type = "erofs".into();
            inner.config.boot_info.vm_rootfs_driver = crate::VM_ROOTFS_DRIVER_PMEM.into();
            inner.config.blockdev_info.block_device_driver = crate::VM_ROOTFS_DRIVER_BLK.into();
            let params = inner.get_kernel_params().unwrap();
            let tokens: Vec<&str> = params.split_whitespace().collect();
            if initrd.is_empty() {
                assert!(tokens.contains(&"root=/dev/pmem0p1"));
            }
            assert!(tokens.contains(
                &"kata.extension.coco.verity_params=root_hash=abc,salt=def,data_blocks=1234"
            ));
            assert!(tokens.contains(&"kata.extension.devkit.verity_params"));
            assert!(tokens.contains(&format!("{PASSFD_LISTENER_PORT}=1234").as_str()));
        }

        inner.config.guest_extension_images.clear();
        assert!(!inner
            .get_kernel_params()
            .unwrap()
            .contains("kata.extension."));
    }

    #[test]
    fn test_template_restore_skips_boot_source_configuration() {
        let (tx, _) = mpsc::channel(1);
        let mut inner = DragonballInner::new(tx);
        inner.config.vm_template.boot_from_template = true;
        inner.config.boot_info.kernel = "/kernel-must-not-be-opened".to_string();

        inner.configure_boot_source().unwrap();
    }

    #[tokio::test]
    async fn test_network_hotplug_is_advertised_for_cold_boot_and_template_restore() {
        let (tx, _) = mpsc::channel(1);
        let mut inner = DragonballInner::new(tx);
        assert!(inner
            .capabilities()
            .await
            .unwrap()
            .is_network_device_hotplug_supported());

        inner.config.vm_template.boot_from_template = true;
        assert!(inner
            .capabilities()
            .await
            .unwrap()
            .is_network_device_hotplug_supported());
    }

    #[test]
    fn test_should_insert_host_rng() {
        assert!(should_insert_host_rng("/dev/urandom", false));
        assert!(!should_insert_host_rng("", false));
        assert!(!should_insert_host_rng("/dev/urandom", true));
    }
}
