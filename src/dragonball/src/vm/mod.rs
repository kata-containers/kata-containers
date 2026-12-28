// Copyright (C) 2021 Alibaba Cloud. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use std::collections::HashMap;
use std::io::{self, Read, Seek, SeekFrom};
use std::ops::Deref;
use std::os::unix::io::RawFd;
#[cfg(target_arch = "x86_64")]
use std::os::unix::io::{AsRawFd, FromRawFd};

use std::sync::{Arc, Mutex, RwLock};

use dbs_address_space::AddressSpace;
#[cfg(target_arch = "aarch64")]
use dbs_arch::gic::GICDevice;
#[cfg(target_arch = "aarch64")]
use dbs_arch::pmu::PmuError;
use dbs_boot::{FirmwareType, InitrdConfig};
use dbs_utils::epoll_manager::EpollManager;
use dbs_utils::time::TimestampUs;
use kvm_ioctls::VmFd;
use linux_loader::loader::{KernelLoader, KernelLoaderResult};
use seccompiler::BpfProgram;
use seccompiler::{apply_filter_all_threads, Error as SecError};
use serde_derive::{Deserialize, Serialize};
use slog::{error, info};
#[cfg(target_arch = "x86_64")]
use tdx::launch::*;
use vm_memory::{Bytes, GuestAddress, GuestAddressSpace};
use vmm_sys_util::eventfd::EventFd;

#[cfg(all(feature = "hotplug", feature = "dbs-upcall"))]
use dbs_upcall::{DevMgrService, UpcallClient};
#[cfg(feature = "hotplug")]
use std::sync::mpsc::Sender;

use crate::address_space_manager::{
    AddressManagerError, AddressSpaceMgr, AddressSpaceMgrBuilder, GuestAddressSpaceImpl,
    GuestMemoryImpl,
};
use crate::api::v1::ConfidentialVmType;
use crate::api::v1::{InstanceInfo, InstanceState, SnapshotMemory, SnapshotMemoryMode};
use crate::device_manager::console_manager::DmesgWriter;
use crate::device_manager::{DeviceManager, DeviceMgrError, DeviceOpContext};
use crate::error::{Error, LoadInitrdError, Result, StartMicroVmError, StopMicrovmError};
use crate::event_manager::EventManager;
use crate::kvm_context::KvmContext;
use crate::resource_manager::ResourceManager;
use crate::vcpu::{VcpuManager, VcpuManagerError};
#[cfg(feature = "hotplug")]
use crate::vcpu::{VcpuResizeError, VcpuResizeInfo};
use crate::{ALL_THREADS, VCPU_THREAD, VMM_THREAD};
#[cfg(target_arch = "aarch64")]
use dbs_arch::gic::Error as GICError;

mod kernel_config;
pub use self::kernel_config::KernelConfigInfo;

#[cfg(target_arch = "aarch64")]
#[path = "aarch64.rs"]
mod aarch64;

#[cfg(target_arch = "x86_64")]
#[path = "x86_64.rs"]
mod x86_64;

/// Errors associated with virtual machine instance related operations.
#[derive(Debug, thiserror::Error)]
pub enum VmError {
    /// Cannot configure the IRQ.
    #[error("failed to configure IRQ fot the virtual machine: {0}")]
    Irq(#[source] kvm_ioctls::Error),

    /// Cannot configure the microvm.
    #[error("failed to initialize the virtual machine: {0}")]
    VmSetup(#[source] kvm_ioctls::Error),

    /// Cannot setup GIC
    #[cfg(target_arch = "aarch64")]
    #[error("failed to configure GIC")]
    SetupGIC(GICError),

    /// Cannot setup pmu device
    #[cfg(target_arch = "aarch64")]
    #[error("failed to setup pmu device")]
    SetupPmu(#[source] PmuError),
}

/// Configuration information for user defined NUMA nodes.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct NumaRegionInfo {
    /// memory size for this region (unit: MiB)
    pub size: u64,
    /// numa node id on host for this region
    pub host_numa_node_id: Option<u32>,
    /// numa node id on guest for this region
    pub guest_numa_node_id: Option<u32>,
    /// vcpu ids belonging to this region
    pub vcpu_ids: Vec<u32>,
}

/// Information for cpu topology to guide guest init
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct CpuTopology {
    /// threads per core to indicate hyperthreading is enabled or not
    pub threads_per_core: u8,
    /// cores per die to guide guest cpu topology init
    pub cores_per_die: u8,
    /// dies per socket to guide guest cpu topology
    pub dies_per_socket: u8,
    /// number of sockets
    pub sockets: u8,
}

impl Default for CpuTopology {
    fn default() -> Self {
        CpuTopology {
            threads_per_core: 1,
            cores_per_die: 1,
            dies_per_socket: 1,
            sockets: 1,
        }
    }
}

/// Configuration information for virtual machine instance.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VmConfigInfo {
    /// Number of vcpu to start.
    pub vcpu_count: u8,
    /// Max number of vcpu can be added
    pub max_vcpu_count: u8,
    /// cpu power management.
    pub cpu_pm: String,
    /// cpu topology information
    pub cpu_topology: CpuTopology,
    /// vpmu support level
    pub vpmu_feature: u8,

    /// Memory type that can be either hugetlbfs or shmem, default is shmem
    pub mem_type: String,
    /// Memory file path
    pub mem_file_path: String,
    /// The memory size in MiB.
    pub mem_size_mib: usize,

    /// sock path
    pub serial_path: Option<String>,

    /// Enable PCI device hotplug or not
    pub pci_hotplug_enabled: bool,
}

impl Default for VmConfigInfo {
    fn default() -> Self {
        VmConfigInfo {
            vcpu_count: 1,
            max_vcpu_count: 1,
            cpu_pm: String::from("on"),
            cpu_topology: CpuTopology {
                threads_per_core: 1,
                cores_per_die: 1,
                dies_per_socket: 1,
                sockets: 1,
            },
            vpmu_feature: 0,
            mem_type: String::from("shmem"),
            mem_file_path: String::from(""),
            mem_size_mib: 128,
            serial_path: None,
            pci_hotplug_enabled: false,
        }
    }
}

/// Struct to manage resources and control states of an virtual machine instance.
///
/// An `Vm` instance holds a resources assigned to a virtual machine instance, such as CPU, memory,
/// devices etc. When an `Vm` instance gets deconstructed, all resources assigned should be
/// released.
///
/// We have explicit build the object model as:
///  |---Vmm API Server--<-1:1-> HTTP API Server
///  |        |----------<-1:1-> Shimv2/CRI API Server
///  |
/// Vmm <-1:N-> Vm <-1:1-> Address Space Manager <-1:N-> GuestMemory
///  ^           ^---1:1-> Device Manager <-1:N-> Device
///  |           ^---1:1-> Resource Manager
///  |           ^---1:N-> Vcpu
///  |---<-1:N-> Event Manager
pub struct Vm {
    epoll_manager: EpollManager,
    kvm: KvmContext,
    shared_info: Arc<RwLock<InstanceInfo>>,

    address_space: AddressSpaceMgr,
    // Keep the actual mmap backing, including a factory template, for delta saves.
    #[cfg(target_arch = "x86_64")]
    restore_memory_base: Option<Arc<std::fs::File>>,
    /// device manager for Dragonball
    pub device_manager: DeviceManager,
    dmesg_fifo: Option<Box<dyn io::Write + Send>>,
    kernel_config: Option<KernelConfigInfo>,
    logger: slog::Logger,
    reset_eventfd: Option<EventFd>,
    resource_manager: Arc<ResourceManager>,
    vcpu_manager: Option<Arc<Mutex<VcpuManager>>>,
    vm_config: VmConfigInfo,
    vm_fd: Arc<VmFd>,

    start_instance_request_ts: u64,
    start_instance_request_cpu_ts: u64,
    start_instance_downtime: u64,

    // Arm specific fields.
    // On aarch64 we need to keep around the fd obtained by creating the VGIC device.
    #[cfg(target_arch = "aarch64")]
    irqchip_handle: Option<Box<dyn GICDevice>>,

    #[cfg(all(feature = "hotplug", feature = "dbs-upcall"))]
    upcall_client: Option<Arc<UpcallClient<DevMgrService>>>,

    firmware_type: Option<FirmwareType>,

    #[cfg(target_arch = "x86_64")]
    tdx_launcher: Option<Launcher>,
    #[cfg(target_arch = "x86_64")]
    tdx_capabilities: Option<TdxCapabilities>,
}

impl Vm {
    /// Constructs a new `Vm` instance using the given `Kvm` instance.
    pub fn new(
        kvm_fd: Option<RawFd>,
        api_shared_info: Arc<RwLock<InstanceInfo>>,
        epoll_manager: EpollManager,
    ) -> Result<Self> {
        let id = api_shared_info.read().unwrap().id.clone();
        let logger = slog_scope::logger().new(slog::o!("id" => id));
        let kvm = KvmContext::new(kvm_fd)?;
        #[cfg(target_arch = "x86_64")]
        let tdx_enabled =
            api_shared_info.read().unwrap().confidential_vm_type == Some(ConfidentialVmType::TDX);
        #[cfg(target_arch = "x86_64")]
        let vm_fd = if tdx_enabled {
            Arc::new(kvm.create_vm_with_type(KVM_X86_TDX_VM)?)
        } else {
            Arc::new(kvm.create_vm()?)
        };
        #[cfg(not(target_arch = "x86_64"))]
        let vm_fd = Arc::new(kvm.create_vm()?);
        let resource_manager = Arc::new(ResourceManager::new(Some(kvm.max_memslots())));
        let device_manager = DeviceManager::new(
            vm_fd.clone(),
            resource_manager.clone(),
            epoll_manager.clone(),
            &logger,
            api_shared_info.clone(),
        )
        .map_err(Error::DeviceMgrError)?;

        #[cfg(target_arch = "x86_64")]
        let firmware_type = if tdx_enabled {
            Some(FirmwareType::Tdshim)
        } else {
            None
        };

        #[cfg(not(target_arch = "x86_64"))]
        let firmware_type = None;

        #[cfg(target_arch = "x86_64")]
        let (tdx_launcher, tdx_capabilities) = if tdx_enabled {
            let mut launcher = Launcher::new(vm_fd.as_raw_fd());
            let capabilities = launcher.get_capabilities().map_err(Error::TdxError)?;
            (Some(launcher), Some(capabilities))
        } else {
            (None, None)
        };

        Ok(Vm {
            epoll_manager,
            kvm,
            shared_info: api_shared_info,

            address_space: AddressSpaceMgr::default(),
            #[cfg(target_arch = "x86_64")]
            restore_memory_base: None,
            device_manager,
            dmesg_fifo: None,
            kernel_config: None,
            logger,
            reset_eventfd: None,
            resource_manager,
            vcpu_manager: None,
            vm_config: Default::default(),
            vm_fd,

            start_instance_request_ts: 0,
            start_instance_request_cpu_ts: 0,
            start_instance_downtime: 0,

            #[cfg(target_arch = "aarch64")]
            irqchip_handle: None,
            #[cfg(all(feature = "hotplug", feature = "dbs-upcall"))]
            upcall_client: None,

            firmware_type,

            #[cfg(target_arch = "x86_64")]
            tdx_launcher,
            #[cfg(target_arch = "x86_64")]
            tdx_capabilities,
        })
    }

    /// Gets a reference to the device manager by this VM.
    pub fn device_manager(&self) -> &DeviceManager {
        &self.device_manager
    }

    /// Gets a mutable reference to the device manager by this VM.
    pub fn device_manager_mut(&mut self) -> &mut DeviceManager {
        &mut self.device_manager
    }

    /// Get a reference to EpollManager.
    pub fn epoll_manager(&self) -> &EpollManager {
        &self.epoll_manager
    }

    /// Get eventfd for exit notification.
    pub fn get_reset_eventfd(&self) -> Option<&EventFd> {
        self.reset_eventfd.as_ref()
    }

    /// Set guest kernel boot configurations.
    pub fn set_kernel_config(&mut self, kernel_config: KernelConfigInfo) {
        self.kernel_config = Some(kernel_config);
    }

    /// Get virtual machine shared instance information.
    pub fn shared_info(&self) -> &Arc<RwLock<InstanceInfo>> {
        &self.shared_info
    }

    /// Gets a reference to the address_space.address_space for guest memory owned by this VM.
    pub fn vm_address_space(&self) -> Option<&AddressSpace> {
        self.address_space.get_address_space()
    }

    /// Gets a reference to the address space for guest memory owned by this VM.
    ///
    /// Note that `GuestMemory` does not include any device memory that may have been added after
    /// this VM was constructed.
    pub fn vm_as(&self) -> Option<&GuestAddressSpaceImpl> {
        self.address_space.get_vm_as()
    }

    /// Get a immutable reference to the virtual machine configuration information.
    pub fn vm_config(&self) -> &VmConfigInfo {
        &self.vm_config
    }

    /// Set the virtual machine configuration information.
    pub fn set_vm_config(&mut self, config: VmConfigInfo) {
        self.vm_config = config;
    }

    /// Gets a reference to the kvm file descriptor owned by this VM.
    pub fn vm_fd(&self) -> &VmFd {
        &self.vm_fd
    }

    /// returns true if system upcall service is ready
    pub fn is_upcall_client_ready(&self) -> bool {
        #[cfg(all(feature = "hotplug", feature = "dbs-upcall"))]
        {
            if let Some(upcall_client) = self.upcall_client() {
                return upcall_client.is_ready();
            }
        }

        false
    }

    /// Check whether the VM has been initialized.
    pub fn is_vm_initialized(&self) -> bool {
        let instance_state = {
            // Use expect() to crash if the other thread poisoned this lock.
            let shared_info = self.shared_info.read()
                .expect("Failed to determine if instance is initialized because shared info couldn't be read due to poisoned lock");
            shared_info.state
        };
        instance_state != InstanceState::Uninitialized
    }

    /// Check whether the VM instance is running.
    pub fn is_vm_running(&self) -> bool {
        self.instance_state() == InstanceState::Running
    }

    /// Return the current VM instance state.
    pub fn instance_state(&self) -> InstanceState {
        self.shared_info
            .read()
            .expect(
                "Failed to determine instance state because shared info couldn't be read due to poisoned lock",
            )
            .state
    }

    /// Save VM instance exit state
    pub fn vm_exit(&self, exit_code: i32) {
        if let Ok(mut info) = self.shared_info.write() {
            info.state = InstanceState::Exited(exit_code);
        } else {
            error!(
                self.logger,
                "Failed to save exit state, couldn't be written due to poisoned lock"
            );
        }
    }

    /// Create device operation context.
    /// vm is not running, return false
    /// vm is running, but hotplug feature is not enable, return error
    /// vm is running, but upcall initialize failed, return error
    /// vm is running, upcall initialize OK, return true
    pub fn create_device_op_context(
        &mut self,
        epoll_mgr: Option<EpollManager>,
    ) -> std::result::Result<DeviceOpContext, StartMicroVmError> {
        if !self.is_vm_initialized() {
            Ok(DeviceOpContext::create_boot_ctx(self, epoll_mgr))
        } else {
            self.create_device_hotplug_context(epoll_mgr)
        }
    }

    pub(crate) fn check_health(&self) -> std::result::Result<(), StartMicroVmError> {
        if self.kernel_config.is_none() {
            return Err(StartMicroVmError::MissingKernelConfig);
        }
        Ok(())
    }

    pub(crate) fn get_dragonball_info(&self) -> (String, String) {
        let guard = self.shared_info.read().unwrap();
        let instance_id = guard.id.clone();
        let dragonball_version = guard.vmm_version.clone();

        (dragonball_version, instance_id)
    }

    pub(crate) fn stop_prealloc(&mut self) -> std::result::Result<(), StartMicroVmError> {
        if self.address_space.is_initialized() {
            return self
                .address_space
                .wait_prealloc(true)
                .map_err(StartMicroVmError::AddressManagerError);
        }

        Err(StartMicroVmError::AddressManagerError(
            AddressManagerError::GuestMemoryNotInitialized,
        ))
    }

    /// Get confidential VM type for micro VM, if any
    pub fn confidential_vm_type(&self) -> Option<ConfidentialVmType> {
        self.shared_info
            .read()
            .unwrap()
            .confidential_vm_type
            .clone()
    }
}

impl Vm {
    pub(crate) fn init_vcpu_manager(
        &mut self,
        vm_as: GuestAddressSpaceImpl,
        vcpu_seccomp_filter: BpfProgram,
    ) -> std::result::Result<(), VcpuManagerError> {
        let vcpu_manager = VcpuManager::new(
            self.vm_fd.clone(),
            &self.kvm,
            &self.vm_config,
            vm_as,
            vcpu_seccomp_filter,
            self.shared_info.clone(),
            self.device_manager.io_manager(),
            self.epoll_manager.clone(),
            #[cfg(target_arch = "x86_64")]
            self.device_manager.irq_manager(),
        )?;
        self.vcpu_manager = Some(vcpu_manager);

        Ok(())
    }

    /// get the cpu manager's reference
    pub(crate) fn vcpu_manager(
        &self,
    ) -> std::result::Result<std::sync::MutexGuard<'_, VcpuManager>, VcpuManagerError> {
        self.vcpu_manager
            .as_ref()
            .ok_or(VcpuManagerError::VcpuManagerNotInitialized)
            .map(|mgr| mgr.lock().unwrap())
    }

    /// Pause all vcpus and record the instance downtime
    pub fn pause_all_vcpus_with_downtime(&mut self) -> std::result::Result<(), VcpuManagerError> {
        let ts = TimestampUs::default();
        self.start_instance_downtime = ts.time_us;

        self.vcpu_manager()?.pause_all_vcpus()?;
        self.shared_info
            .write()
            .expect("Failed to pause microVM because shared info couldn't be written")
            .state = InstanceState::Paused;

        Ok(())
    }

    /// Resume all vcpus and calc the intance downtime
    pub fn resume_all_vcpus_with_downtime(&mut self) -> std::result::Result<(), VcpuManagerError> {
        self.vcpu_manager()?.resume_all_vcpus()?;
        self.shared_info
            .write()
            .expect("Failed to resume microVM because shared info couldn't be written")
            .state = InstanceState::Running;

        if self.start_instance_downtime != 0 {
            let now = TimestampUs::default();
            let downtime = now.time_us - self.start_instance_downtime;
            info!(self.logger, "VM: instance downtime: {} us", downtime);
            self.start_instance_downtime = 0;
            if let Ok(mut info) = self.shared_info.write() {
                info.last_instance_downtime = downtime;
            } else {
                error!(self.logger, "Failed to update live upgrade downtime, couldn't be written due to poisoned lock");
            }
        }

        Ok(())
    }

    pub(crate) fn init_devices(
        &mut self,
        epoll_manager: EpollManager,
    ) -> std::result::Result<(), StartMicroVmError> {
        info!(self.logger, "VM: initializing devices ...");

        let kernel_config = self
            .kernel_config
            .as_mut()
            .ok_or(StartMicroVmError::MissingKernelConfig)?;

        info!(self.logger, "VM: create interrupt manager");
        self.device_manager
            .create_interrupt_manager()
            .map_err(StartMicroVmError::DeviceManager)?;

        info!(self.logger, "VM: create devices");
        let vm_as =
            self.address_space
                .get_vm_as()
                .ok_or(StartMicroVmError::AddressManagerError(
                    AddressManagerError::GuestMemoryNotInitialized,
                ))?;
        let dmesg_fifo = self.dmesg_fifo.take();
        self.device_manager.create_devices(
            vm_as.clone(),
            epoll_manager,
            kernel_config,
            dmesg_fifo,
            self.address_space.address_space(),
            &self.vm_config,
        )?;

        info!(self.logger, "VM: start devices");
        self.device_manager.start_devices(vm_as)?;

        info!(self.logger, "VM: initializing devices done");
        Ok(())
    }

    #[cfg(target_arch = "x86_64")]
    pub(crate) fn init_devices_from_snapshot(
        &mut self,
        epoll_manager: EpollManager,
    ) -> std::result::Result<(), StartMicroVmError> {
        info!(self.logger, "VM: initializing devices from snapshot ...");

        info!(self.logger, "VM: create interrupt manager");
        self.device_manager
            .create_interrupt_manager()
            .map_err(StartMicroVmError::DeviceManager)?;

        info!(self.logger, "VM: create devices");
        let vm_as =
            self.address_space
                .get_vm_as()
                .ok_or(StartMicroVmError::AddressManagerError(
                    AddressManagerError::GuestMemoryNotInitialized,
                ))?;
        let dmesg_fifo = self.dmesg_fifo.take();
        self.device_manager.create_devices_from_snapshot(
            vm_as.clone(),
            epoll_manager,
            dmesg_fifo,
            self.address_space.address_space(),
            &self.vm_config,
        )?;

        info!(self.logger, "VM: start devices");
        self.device_manager.start_devices(vm_as)?;

        info!(self.logger, "VM: initializing devices from snapshot done");
        Ok(())
    }

    /// Remove devices when shutdown vm
    pub fn remove_devices(&mut self) -> std::result::Result<(), StopMicrovmError> {
        info!(self.logger, "VM: remove devices");
        let vm_as = self
            .address_space
            .get_vm_as()
            .ok_or(StopMicrovmError::GuestMemoryNotInitialized)?;

        self.device_manager
            .remove_devices(
                vm_as.clone(),
                self.epoll_manager.clone(),
                self.address_space.address_space(),
            )
            .map_err(StopMicrovmError::DeviceManager)
    }

    /// Remove upcall client when the VM is destoryed.
    #[cfg(feature = "dbs-upcall")]
    pub fn remove_upcall(&mut self) -> std::result::Result<(), StopMicrovmError> {
        self.upcall_client = None;
        Ok(())
    }

    /// Reset the console into canonical mode.
    pub fn reset_console(&self) -> std::result::Result<(), DeviceMgrError> {
        self.device_manager.reset_console()
    }

    pub(crate) fn init_dmesg_logger(&mut self) {
        let writer = self.dmesg_logger();
        self.dmesg_fifo = Some(writer);
    }

    /// dmesg write to logger
    fn dmesg_logger(&self) -> Box<dyn io::Write + Send> {
        Box::new(DmesgWriter::new(&self.logger))
    }

    pub(crate) fn init_guest_memory(&mut self) -> std::result::Result<(), StartMicroVmError> {
        info!(self.logger, "VM: initializing guest memory...");
        // We are not allowing reinitialization of vm guest memory.
        if self.address_space.is_initialized() {
            return Ok(());
        }

        // vcpu boot up require local memory. reserve 100 MiB memory
        let mem_size = (self.vm_config.mem_size_mib as u64) << 20;

        let mem_type = self.vm_config.mem_type.clone();
        let mut mem_file_path = String::from("");
        if mem_type == "hugetlbfs" {
            mem_file_path = self.vm_config.mem_file_path.clone();
            let shared_info = self.shared_info.read()
                    .expect("Failed to determine if instance is initialized because shared info couldn't be read due to poisoned lock");
            mem_file_path.push_str("/dragonball/");
            mem_file_path.push_str(shared_info.id.as_str());
        }

        let mut vcpu_ids: Vec<u32> = Vec::new();
        for i in 0..self.vm_config().max_vcpu_count {
            vcpu_ids.push(i as u32);
        }

        // init default regions.
        let mut numa_regions = Vec::with_capacity(1);
        let numa_node = NumaRegionInfo {
            size: self.vm_config.mem_size_mib as u64,
            host_numa_node_id: None,
            guest_numa_node_id: Some(0),
            vcpu_ids,
        };
        numa_regions.push(numa_node);

        info!(
            self.logger,
            "VM: mem_type:{} mem_file_path:{}, mem_size:{}, numa_regions:{:?}",
            mem_type,
            mem_file_path,
            mem_size,
            numa_regions,
        );

        let mut address_space_param = AddressSpaceMgrBuilder::new(&mem_type, &mem_file_path)
            .map_err(StartMicroVmError::AddressManagerError)?;
        address_space_param.set_kvm_vm_fd(self.vm_fd.clone());
        address_space_param.toggle_use_firmware(self.firmware_type.is_some());
        #[cfg(target_arch = "x86_64")]
        address_space_param.toggle_kvm_mem_attr_private(self.kvm_mem_attr_private());
        self.address_space
            .create_address_space(&self.resource_manager, &numa_regions, address_space_param)
            .map_err(StartMicroVmError::AddressManagerError)?;

        info!(self.logger, "VM: initializing guest memory done");
        Ok(())
    }

    fn init_configure_system(
        &mut self,
        vm_as: &GuestAddressSpaceImpl,
    ) -> std::result::Result<(), StartMicroVmError> {
        let vm_memory = vm_as.memory();
        let kernel_config = self
            .kernel_config
            .as_ref()
            .ok_or(StartMicroVmError::MissingKernelConfig)?;
        //let cmdline = kernel_config.cmdline.clone();
        let initrd: Option<InitrdConfig> = match kernel_config.initrd_file() {
            Some(f) => {
                let initrd_file = f.try_clone();
                if initrd_file.is_err() {
                    return Err(StartMicroVmError::InitrdLoader(
                        LoadInitrdError::ReadInitrd(io::Error::from(io::ErrorKind::InvalidData)),
                    ));
                }
                let res = self.load_initrd(vm_memory.deref(), &mut initrd_file.unwrap())?;
                Some(res)
            }
            None => None,
        };

        self.configure_system_arch(vm_memory.deref(), kernel_config.kernel_cmdline(), initrd)
    }

    /// Loads the initrd from a file into the given memory slice.
    ///
    /// * `vm_memory` - The guest memory the initrd is written to.
    /// * `image` - The initrd image.
    ///
    /// Returns the result of initrd loading
    fn load_initrd<F>(
        &self,
        vm_memory: &GuestMemoryImpl,
        image: &mut F,
    ) -> std::result::Result<InitrdConfig, LoadInitrdError>
    where
        F: Read + Seek + vm_memory::ReadVolatile,
    {
        use crate::error::LoadInitrdError::*;

        let size: usize;
        // Get the image size
        match image.seek(SeekFrom::End(0)) {
            Err(e) => return Err(ReadInitrd(e)),
            Ok(0) => {
                return Err(ReadInitrd(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "Initrd image seek returned a size of zero",
                )))
            }
            Ok(s) => size = s as usize,
        };
        // Go back to the image start
        image.seek(SeekFrom::Start(0)).map_err(ReadInitrd)?;

        // Get the target address
        let address = dbs_boot::initrd_load_addr(vm_memory, size as u64).map_err(|_| LoadInitrd)?;

        // Load the image into memory
        vm_memory
            .read_volatile_from(GuestAddress(address), image, size)
            .map_err(|_| LoadInitrd)?;

        Ok(InitrdConfig {
            address: GuestAddress(address),
            size,
        })
    }

    fn load_kernel(
        &mut self,
        vm_memory: &GuestMemoryImpl,
    ) -> std::result::Result<KernelLoaderResult, StartMicroVmError> {
        // This is the easy way out of consuming the value of the kernel_cmdline.
        let kernel_config = self
            .kernel_config
            .as_mut()
            .ok_or(StartMicroVmError::MissingKernelConfig)?;
        let high_mem_addr = GuestAddress(dbs_boot::get_kernel_start());

        #[cfg(target_arch = "x86_64")]
        return linux_loader::loader::elf::Elf::load(
            vm_memory,
            None,
            kernel_config.kernel_file_mut(),
            Some(high_mem_addr),
        )
        .map_err(StartMicroVmError::KernelLoader);

        #[cfg(target_arch = "aarch64")]
        return linux_loader::loader::pe::PE::load(
            vm_memory,
            Some(GuestAddress(dbs_boot::get_kernel_start())),
            kernel_config.kernel_file_mut(),
            Some(high_mem_addr),
        )
        .map_err(StartMicroVmError::KernelLoader);
    }

    /// Set up the initial microVM state and start the vCPU threads.
    ///
    /// This is the main entrance of the Vm object, to bring up the virtual machine instance into
    /// running state.
    pub fn start_microvm(
        &mut self,
        event_mgr: &mut EventManager,
        seccomp_filters: HashMap<String, BpfProgram>,
        initialize_upcall: bool,
    ) -> std::result::Result<(), StartMicroVmError> {
        #[cfg(not(feature = "dbs-upcall"))]
        let _ = initialize_upcall;

        info!(self.logger, "VM: received instance start command");

        if let Some(process_seccomp_filter) = seccomp_filters.get(ALL_THREADS) {
            // Load seccomp filters for the whole process.
            // Execution panics if filters cannot be loaded, use --seccomp-level=0 if skipping filters
            // altogether is the desired behaviour.
            if let Err(e) = apply_filter_all_threads(process_seccomp_filter) {
                if !matches!(e, SecError::EmptyFilter) {
                    error!(
                        self.logger,
                        "VM: failed to apply process-wide seccomp filters: {}", e
                    );
                    return Err(StartMicroVmError::SeccompFilters(e));
                }
            } else {
                info!(self.logger, "VM: process-wide seccomp filters applied");
            }
        }

        if self.is_vm_initialized() {
            return Err(StartMicroVmError::MicroVMAlreadyRunning);
        }

        let request_ts = TimestampUs::default();
        self.start_instance_request_ts = request_ts.time_us;
        self.start_instance_request_cpu_ts = request_ts.cputime_us;

        self.init_dmesg_logger();
        self.check_health()?;

        // Use expect() to crash if the other thread poisoned this lock.
        self.shared_info
            .write()
            .expect("Failed to start microVM because shared info couldn't be written due to poisoned lock")
            .state = InstanceState::Starting;

        self.init_guest_memory()?;
        let vm_as = self
            .vm_as()
            .cloned()
            .ok_or(StartMicroVmError::AddressManagerError(
                AddressManagerError::GuestMemoryNotInitialized,
            ))?;

        #[cfg(target_arch = "x86_64")]
        if self.confidential_vm_type() == Some(ConfidentialVmType::TDX) {
            self.tdx_init_vm()?;
        }

        self.init_vcpu_manager(
            vm_as.clone(),
            seccomp_filters
                .get(VCPU_THREAD)
                .cloned()
                .unwrap_or_default(),
        )
        .map_err(StartMicroVmError::Vcpu)?;
        self.init_microvm(event_mgr.epoll_manager(), vm_as.clone(), request_ts)?;
        self.init_configure_system(&vm_as)?;
        #[cfg(feature = "dbs-upcall")]
        if initialize_upcall {
            self.init_upcall()?;
        }

        info!(self.logger, "VM: register events");
        self.register_events(event_mgr)?;

        info!(self.logger, "VM: start vcpus");
        self.vcpu_manager()
            .map_err(StartMicroVmError::Vcpu)?
            .start_boot_vcpus(seccomp_filters.get(VMM_THREAD).cloned().unwrap_or_default())
            .map_err(StartMicroVmError::Vcpu)?;

        // Use expect() to crash if the other thread poisoned this lock.
        self.shared_info
            .write()
            .expect("Failed to start microVM because shared info couldn't be written due to poisoned lock")
            .state = InstanceState::Running;

        info!(self.logger, "VM started");
        Ok(())
    }

    /// Start a microVM by restoring it from a snapshot (see
    /// [`Vm::save_microvm`]) instead of cold booting.
    ///
    /// The VM must have been configured with the same machine and devices the
    /// snapshot was taken with. A boot source is not required: this mirrors
    /// [`Vm::start_microvm`] but skips kernel loading and boot-time system
    /// configuration, then applies the snapshot before the vCPUs start. The
    /// snapshot restores guest memory contents, device runtime state
    /// (replaying virtio activation) and vCPU register state.
    #[cfg(target_arch = "x86_64")]
    pub fn start_microvm_from_snapshot(
        &mut self,
        event_mgr: &mut EventManager,
        seccomp_filters: HashMap<String, BpfProgram>,
        state_path: &std::path::Path,
        mem_path: &std::path::Path,
        reset_vsock_pending: bool,
    ) -> std::result::Result<(), StartMicroVmError> {
        info!(self.logger, "VM: received restore-from-snapshot command");

        if let Some(process_seccomp_filter) = seccomp_filters.get(ALL_THREADS) {
            if let Err(e) = apply_filter_all_threads(process_seccomp_filter) {
                if !matches!(e, SecError::EmptyFilter) {
                    error!(
                        self.logger,
                        "VM: failed to apply process-wide seccomp filters: {}", e
                    );
                    return Err(StartMicroVmError::SeccompFilters(e));
                }
            }
        }

        if self.is_vm_initialized() {
            return Err(StartMicroVmError::MicroVMAlreadyRunning);
        }

        let request_ts = TimestampUs::default();
        self.start_instance_request_ts = request_ts.time_us;
        self.start_instance_request_cpu_ts = request_ts.cputime_us;

        self.init_dmesg_logger();

        let state = self
            .load_snapshot_for_restore(state_path)
            .map_err(|e| StartMicroVmError::RestoreMicroVm(e.to_string()))?;

        // Use expect() to crash if the other thread poisoned this lock.
        self.shared_info
            .write()
            .expect("Failed to start microVM because shared info couldn't be written due to poisoned lock")
            .state = InstanceState::Starting;

        self.init_guest_memory()?;
        let vm_as = self
            .vm_as()
            .cloned()
            .ok_or(StartMicroVmError::AddressManagerError(
                AddressManagerError::GuestMemoryNotInitialized,
            ))?;

        self.init_vcpu_manager(
            vm_as.clone(),
            seccomp_filters
                .get(VCPU_THREAD)
                .cloned()
                .unwrap_or_default(),
        )
        .map_err(StartMicroVmError::Vcpu)?;

        // Restore the attachment order before assigning guest-visible MMIO addresses and IRQs.
        #[cfg(feature = "virtio-blk")]
        if let Some(block_state) = &state.device_states.block {
            self.device_manager
                .block_manager
                .prepare_restore_layout(block_state)
                .map_err(|e| StartMicroVmError::RestoreMicroVm(e.to_string()))?;
        }

        // Recreate host-side devices and fresh vCPU objects without loading a
        // kernel or constructing throwaway cold-boot register state. Guest
        // memory and every vCPU register are replaced by the snapshot below.
        self.init_microvm_from_snapshot(event_mgr.epoll_manager(), vm_as.clone(), request_ts)?;

        #[cfg(feature = "dbs-upcall")]
        self.init_upcall()?;

        info!(self.logger, "VM: restoring snapshot state");
        self.restore_microvm_from_state(&state, mem_path, reset_vsock_pending)
            .map_err(|e| StartMicroVmError::RestoreMicroVm(e.to_string()))?;

        info!(self.logger, "VM: register events");
        self.register_events(event_mgr)?;

        info!(self.logger, "VM: start vcpus");
        self.vcpu_manager()
            .map_err(StartMicroVmError::Vcpu)?
            .start_boot_vcpus(seccomp_filters.get(VMM_THREAD).cloned().unwrap_or_default())
            .map_err(StartMicroVmError::Vcpu)?;

        // Use expect() to crash if the other thread poisoned this lock.
        self.shared_info
            .write()
            .expect("Failed to start microVM because shared info couldn't be written due to poisoned lock")
            .state = InstanceState::Running;

        info!(self.logger, "VM restored from snapshot");
        Ok(())
    }
}

#[cfg(feature = "hotplug")]
impl Vm {
    #[cfg(feature = "dbs-upcall")]
    /// initialize upcall client for guest os
    fn new_upcall(&mut self) -> std::result::Result<(), StartMicroVmError> {
        // get vsock inner connector for upcall
        let inner_connector = self
            .device_manager
            .get_vsock_inner_connector()
            .ok_or(StartMicroVmError::UpcallMissVsock)?;
        let mut upcall_client = UpcallClient::new(
            inner_connector,
            self.epoll_manager.clone(),
            DevMgrService::default(),
        )
        .map_err(StartMicroVmError::UpcallInitError)?;

        upcall_client
            .connect()
            .map_err(StartMicroVmError::UpcallConnectError)?;
        self.upcall_client = Some(Arc::new(upcall_client));

        info!(self.logger, "upcall client init success");
        Ok(())
    }

    #[cfg(feature = "dbs-upcall")]
    fn init_upcall(&mut self) -> std::result::Result<(), StartMicroVmError> {
        info!(self.logger, "VM upcall init");
        if let Err(e) = self.new_upcall() {
            info!(
                self.logger,
                "VM upcall init failed, no support hotplug: {}", e
            );
            Err(e)
        } else {
            self.vcpu_manager()
                .map_err(StartMicroVmError::Vcpu)?
                .set_upcall_channel(self.upcall_client().clone());
            Ok(())
        }
    }

    #[cfg(feature = "dbs-upcall")]
    /// Get upcall client.
    pub fn upcall_client(&self) -> &Option<Arc<UpcallClient<DevMgrService>>> {
        &self.upcall_client
    }

    #[cfg(feature = "dbs-upcall")]
    fn create_device_hotplug_context(
        &self,
        epoll_mgr: Option<EpollManager>,
    ) -> std::result::Result<DeviceOpContext, StartMicroVmError> {
        if self.upcall_client().is_none() {
            Err(StartMicroVmError::UpcallMissVsock)
        } else if self.is_upcall_client_ready() {
            Ok(DeviceOpContext::create_hotplug_ctx(self, epoll_mgr))
        } else {
            Err(StartMicroVmError::UpcallServerNotReady)
        }
    }

    /// Resize MicroVM vCPU number
    #[cfg(feature = "dbs-upcall")]
    pub fn resize_vcpu(
        &mut self,
        config: VcpuResizeInfo,
        sync_tx: Option<Sender<Option<i32>>>,
    ) -> std::result::Result<(), VcpuResizeError> {
        if self.upcall_client().is_none() {
            Err(VcpuResizeError::UpcallClientMissing)
        } else if self.is_upcall_client_ready() {
            if let Some(vcpu_count) = config.vcpu_count {
                self.vcpu_manager()
                    .map_err(VcpuResizeError::Vcpu)?
                    .resize_vcpu(vcpu_count, sync_tx)?;

                self.vm_config.vcpu_count = vcpu_count;
            }
            Ok(())
        } else {
            Err(VcpuResizeError::UpcallServerNotReady)
        }
    }

    // We will support hotplug without upcall in future stages.
    #[cfg(not(feature = "dbs-upcall"))]
    fn create_device_hotplug_context(
        &self,
        _epoll_mgr: Option<EpollManager>,
    ) -> std::result::Result<DeviceOpContext, StartMicroVmError> {
        Err(StartMicroVmError::MicroVMAlreadyRunning)
    }
}

#[cfg(not(feature = "hotplug"))]
impl Vm {
    fn init_upcall(&mut self) -> std::result::Result<(), StartMicroVmError> {
        Ok(())
    }

    fn create_device_hotplug_context(
        &self,
        _epoll_mgr: Option<EpollManager>,
    ) -> std::result::Result<DeviceOpContext, StartMicroVmError> {
        Err(StartMicroVmError::MicroVMAlreadyRunning)
    }
}

#[cfg(target_arch = "x86_64")]
impl Vm {
    /// Save the state of the running microVM into a snapshot: a state file
    /// at `state_path` (vCPU/device metadata state, JSON) plus a memory file
    /// at `mem_path` (guest RAM contents).
    ///
    /// A running VM is paused while the state is captured and resumed
    /// afterwards (branch semantics). An already-paused VM remains paused,
    /// which lets the common VM factory preserve its pause-save contract.
    /// Saving stops in-kernel vhost rings on the source (a
    /// VHOST_GET_VRING_BASE side effect), so its vhost devices stay quiesced.
    /// The boot-to-be-template flow tears the source VM down afterwards.
    pub fn save_microvm(
        &mut self,
        state_path: &std::path::Path,
        mem_path: &std::path::Path,
        memory_mode: SnapshotMemoryMode,
        reset_vsock_transport: bool,
    ) -> std::result::Result<Option<SnapshotMemory>, crate::snapshot::SnapshotError> {
        use crate::snapshot::SnapshotError;

        let msr_list = self.kvm.supported_msrs(0).map_err(SnapshotError::Kvm)?;

        let initial_state = self.instance_state();
        let resume_after_save = match initial_state {
            InstanceState::Running => true,
            InstanceState::Paused => false,
            state => return Err(SnapshotError::InvalidState(format!("{state:?}"))),
        };
        let mut mem_file = match memory_mode {
            SnapshotMemoryMode::PersistentPath => std::fs::File::create(mem_path)?,
            SnapshotMemoryMode::TransientUnlinked => {
                let name = std::ffi::CString::new("dragonball-memory-snapshot")
                    .expect("static memfd name has no NUL bytes");
                // SAFETY: memfd_create copies the NUL-terminated name and
                // returns a new owned descriptor on success.
                let fd = unsafe { libc::memfd_create(name.as_ptr(), libc::MFD_CLOEXEC) };
                if fd < 0 {
                    return Err(SnapshotError::Io(std::io::Error::last_os_error()));
                }
                // SAFETY: memfd_create returned a new descriptor that this
                // File takes ownership of exactly once.
                unsafe { std::fs::File::from_raw_fd(fd) }
            }
        };
        if resume_after_save {
            self.pause_all_vcpus_with_downtime()?;
        }

        let save_result = self.save_microvm_paused(
            state_path,
            &mut mem_file,
            msr_list.as_slice(),
            memory_mode == SnapshotMemoryMode::TransientUnlinked
                && self.restore_memory_base.is_some(),
            reset_vsock_transport,
        );

        let transient_memory =
            if save_result.is_ok() && memory_mode == SnapshotMemoryMode::TransientUnlinked {
                Some(mem_file)
            } else {
                drop(mem_file);
                None
            };

        let resume_result = if resume_after_save {
            self.resume_all_vcpus_with_downtime()
        } else {
            Ok(())
        };
        match (save_result, resume_result) {
            (Ok(delta_ranges), Ok(())) => Ok(transient_memory.map(|file| SnapshotMemory {
                file,
                base: delta_ranges.as_ref().and(self.restore_memory_base.clone()),
                delta_ranges,
            })),
            (Err(save_err), Ok(())) => Err(save_err),
            (Ok(_), Err(resume_err)) => {
                drop(transient_memory);
                Err(SnapshotError::Vcpu(resume_err))
            }
            (Err(save_err), Err(resume_err)) => {
                drop(transient_memory);
                // Both failed: the vCPUs may be left paused, which is the more
                // urgent condition to surface, but don't silently lose the
                // save error that is the actual root cause.
                error!(
                    self.logger,
                    "snapshot save failed and vCPUs could not be resumed, \
                     VM may be left paused: {}",
                    save_err
                );
                Err(SnapshotError::Vcpu(resume_err))
            }
        }
    }

    /// Capture the microVM state while all vCPUs are paused.
    ///
    /// Device (queue) state is captured *before* guest memory: the vCPUs are
    /// paused and userspace virtio backends run on the VMM event-loop thread
    /// executing this action, so captured queue state cannot change
    /// afterwards, and saving a vhost device stops its in-kernel rings (a
    /// VHOST_GET_VRING_BASE side effect), so kernel backends stop writing
    /// guest memory before the dump below. Backends processing queues on
    /// other threads must be idle; the boot-to-be-template flow quiesces
    /// guest I/O before saving.
    fn save_microvm_paused(
        &mut self,
        state_path: &std::path::Path,
        mem_file: &mut std::fs::File,
        msr_list: &[u32],
        save_delta: bool,
        #[allow(unused_variables)] reset_vsock_transport: bool,
    ) -> std::result::Result<
        Option<Vec<crate::address_space_manager::GuestMemoryDeltaRange>>,
        crate::snapshot::SnapshotError,
    > {
        use crate::snapshot::{DeviceManagerState, MicrovmState, SnapshotError};
        use dbs_snapshot::Persist;

        #[cfg(feature = "virtio-pmem")]
        if !self.device_manager.pmem_manager.is_empty() {
            return Err(SnapshotError::InvalidState(
                "virtio-pmem devices do not support snapshots".into(),
            ));
        }

        let vcpu_states = self.vcpu_manager()?.save_state(msr_list)?;

        // VM-scoped KVM state, captured while the vCPUs are paused.
        let vm_kvm_state = {
            let vm_fd = self.vm_fd();
            let pit = vm_fd.get_pit2().map_err(SnapshotError::Kvm)?;
            let mut clock = vm_fd.get_clock().map_err(SnapshotError::Kvm)?;
            // Per the KVM API, the KVM_CLOCK_TSC_STABLE flag returned by
            // KVM_GET_CLOCK must not be fed back into KVM_SET_CLOCK.
            clock.flags = 0;
            let mut pic_master = kvm_bindings::kvm_irqchip {
                chip_id: kvm_bindings::KVM_IRQCHIP_PIC_MASTER,
                ..Default::default()
            };
            vm_fd
                .get_irqchip(&mut pic_master)
                .map_err(SnapshotError::Kvm)?;
            let mut pic_slave = kvm_bindings::kvm_irqchip {
                chip_id: kvm_bindings::KVM_IRQCHIP_PIC_SLAVE,
                ..Default::default()
            };
            vm_fd
                .get_irqchip(&mut pic_slave)
                .map_err(SnapshotError::Kvm)?;
            let mut ioapic = kvm_bindings::kvm_irqchip {
                chip_id: kvm_bindings::KVM_IRQCHIP_IOAPIC,
                ..Default::default()
            };
            vm_fd.get_irqchip(&mut ioapic).map_err(SnapshotError::Kvm)?;
            crate::snapshot::VmKvmState {
                pit,
                clock,
                pic_master,
                pic_slave,
                ioapic,
            }
        };

        #[allow(unused_mut)]
        let mut device_states = DeviceManagerState::default();
        #[cfg(feature = "virtio-blk")]
        {
            device_states.block = Some(self.device_manager.block_manager.save_state(())?);
        }
        // TODO: this is gated on `virtio-net`, but `net_manager` also holds
        // vhost-net and vhost-user-net devices. With `virtio-net` enabled they
        // are refused loudly by `save_state` (`UnsupportedBackend`); in a build
        // with only the vhost backends this block is compiled out entirely, so
        // such devices are silently omitted from the snapshot. Gate the net
        // snapshot on `any(virtio-net, vhost-net, vhost-user-net)` and keep the
        // per-backend refuse so the guard holds in every build configuration.
        #[cfg(feature = "virtio-net")]
        {
            device_states.virtio_net = Some(self.device_manager.net_manager.save_state(())?);
        }
        #[cfg(feature = "virtio-vsock")]
        {
            device_states.vsock = Some(
                self.device_manager
                    .vsock_manager
                    .save_state(reset_vsock_transport)?,
            );
        }
        #[cfg(any(feature = "virtio-fs", feature = "vhost-user-fs"))]
        {
            device_states.fs = Some(
                self.device_manager
                    .fs_manager
                    .lock()
                    .unwrap()
                    .save_state(())?,
            );
        }
        // TODO: balloon, virtio-mem, vhost-net and vhost-user-net are not yet
        // snapshotted; kata-dragonball does not instantiate them.

        let delta = if save_delta {
            self.address_space.save_delta(mem_file)?
        } else {
            None
        };
        let (memory_state, delta_ranges) = match delta {
            Some((state, ranges)) => (state, Some(ranges)),
            None => (self.address_space.save_state(mem_file)?, None),
        };

        let state = MicrovmState {
            vm_kvm_state: Some(vm_kvm_state),
            vcpu_states,
            memory_state: Some(memory_state),
            device_states,
            ..Default::default()
        };
        state.save_to_file(state_path)?;

        drop(state);

        Ok(delta_ranges)
    }

    fn load_snapshot_for_restore(
        &self,
        state_path: &std::path::Path,
    ) -> std::result::Result<crate::snapshot::MicrovmState, crate::snapshot::SnapshotError> {
        let state = crate::snapshot::MicrovmState::load_from_file(state_path)?;
        state.validate_for_restore(self.vm_config.vcpu_count)?;
        Ok(state)
    }

    /// Restore the runtime state of a freshly built microVM from a snapshot.
    ///
    /// Expected calling sequence (mirroring the normal boot flow, driven by
    /// the VMM/API layer):
    /// 1. Create the VM from the *same configuration* the snapshot was taken
    ///    with: address space, devices and vCPUs are created (but the vCPUs
    ///    not yet started, and no boot code runs).
    /// 2. Call this method: it loads guest RAM from `mem_path` and applies
    ///    the vCPU and device states from `state_path`, replaying virtio
    ///    device activation.
    /// 3. Start the vCPU threads and resume execution.
    pub fn restore_microvm(
        &mut self,
        state_path: &std::path::Path,
        mem_path: &std::path::Path,
        reset_vsock_pending: bool,
    ) -> std::result::Result<(), crate::snapshot::SnapshotError> {
        let state = self.load_snapshot_for_restore(state_path)?;
        self.restore_microvm_from_state(&state, mem_path, reset_vsock_pending)
    }

    fn restore_microvm_from_state(
        &mut self,
        state: &crate::snapshot::MicrovmState,
        mem_path: &std::path::Path,
        #[allow(unused_variables)] reset_vsock_pending: bool,
    ) -> std::result::Result<(), crate::snapshot::SnapshotError> {
        use dbs_snapshot::Persist;

        // Restore the VM-scoped KVM state first: interrupt delivery for
        // everything below depends on the IOAPIC/PIC redirection tables the
        // guest had programmed.
        if let Some(kvm_state) = &state.vm_kvm_state {
            let vm_fd = self.vm_fd();
            vm_fd
                .set_pit2(&kvm_state.pit)
                .map_err(crate::snapshot::SnapshotError::Kvm)?;
            vm_fd
                .set_clock(&kvm_state.clock)
                .map_err(crate::snapshot::SnapshotError::Kvm)?;
            vm_fd
                .set_irqchip(&kvm_state.pic_master)
                .map_err(crate::snapshot::SnapshotError::Kvm)?;
            vm_fd
                .set_irqchip(&kvm_state.pic_slave)
                .map_err(crate::snapshot::SnapshotError::Kvm)?;
            vm_fd
                .set_irqchip(&kvm_state.ioapic)
                .map_err(crate::snapshot::SnapshotError::Kvm)?;
        }

        if let Some(memory_state) = &state.memory_state {
            let mut mem_file = std::fs::File::open(mem_path)?;
            self.address_space
                .restore_state(memory_state, &mut mem_file)?;
            self.restore_memory_base = Some(Arc::new(mem_file));
        }

        // Restore vCPU/LAPIC state before device activation can replay an
        // interrupt from a snapshotted virtio queue.
        dbs_snapshot::Persist::restore_state(&mut *self.vcpu_manager()?, &state.vcpu_states, ())?;

        #[cfg(feature = "virtio-blk")]
        if let Some(block_state) = &state.device_states.block {
            self.device_manager
                .block_manager
                .restore_state(block_state, ())?;
        }
        #[cfg(feature = "virtio-net")]
        if let Some(net_state) = &state.device_states.virtio_net {
            self.device_manager
                .net_manager
                .restore_state(net_state, ())?;
        }
        #[cfg(feature = "virtio-vsock")]
        if let Some(vsock_state) = &state.device_states.vsock {
            self.device_manager
                .vsock_manager
                .restore_state(vsock_state, reset_vsock_pending)?;
        }
        #[cfg(any(feature = "virtio-fs", feature = "vhost-user-fs"))]
        if let Some(fs_state) = &state.device_states.fs {
            self.device_manager
                .fs_manager
                .lock()
                .unwrap()
                .restore_state(fs_state, ())?;
        }
        // TODO: balloon, virtio-mem, vhost-net and vhost-user-net are not yet
        // snapshotted; kata-dragonball does not instantiate them.

        // TODO(security): the guest's RNG/entropy state lives in the restored
        // memory, so every VM restored from the same template starts with
        // identical randomness and can emit identical secrets (crypto keys,
        // UUIDs, nonces) until its pool refreshes. Reseed after restore --
        // e.g. inject fresh entropy through a virtio-rng device. vmgenid is
        // not usable here: its Linux guest driver is ACPI-only and Dragonball
        // exposes no ACPI (MP table on x86_64, FDT on aarch64).
        Ok(())
    }
}

/// Unit test module for methods of struct Vm, and helper functions to shorten
/// test code.
#[cfg(test)]
pub mod tests {
    #[cfg(target_arch = "aarch64")]
    use dbs_boot::layout::GUEST_MEM_START;
    #[cfg(target_arch = "x86_64")]
    use kvm_ioctls::VcpuExit;
    use linux_loader::cmdline::Cmdline;
    use test_utils::skip_if_kvm_unaccessable;
    #[cfg(target_arch = "x86_64")]
    use vm_memory::Address;
    use vm_memory::GuestMemory;
    use vmm_sys_util::tempfile::TempFile;

    use super::*;
    use crate::test_utils::tests::create_vm_for_test;

    impl Vm {
        /// Helper function to forch change `mstate` of Vms
        pub fn set_instance_state(&mut self, mstate: InstanceState) {
            self.shared_info
            .write()
            .expect("Failed to start microVM because shared info couldn't be written due to poisoned lock")
            .state = mstate;
        }
    }

    /// Helper function to create dummy Vm instance for testing purpose
    pub fn create_vm_instance() -> Vm {
        let instance_info = Arc::new(RwLock::new(InstanceInfo::default()));
        let epoll_manager = EpollManager::default();
        Vm::new(None, instance_info, epoll_manager).unwrap()
    }

    #[test]
    fn test_create_vm_instance() {
        skip_if_kvm_unaccessable!();
        let vm = create_vm_instance();
        assert!(vm.check_health().is_err());
        assert!(vm.kernel_config.is_none());
        assert!(vm.get_reset_eventfd().is_none());
        assert!(!vm.is_vm_initialized());
        assert!(!vm.is_vm_running());
        assert!(vm.reset_console().is_ok());
    }

    #[cfg(target_arch = "x86_64")]
    #[test]
    fn test_restore_initialization_without_kernel_config() {
        skip_if_kvm_unaccessable!();

        let vm_config = VmConfigInfo {
            vcpu_count: 1,
            max_vcpu_count: 1,
            cpu_pm: "off".to_string(),
            mem_type: "shmem".to_string(),
            mem_file_path: "".to_string(),
            mem_size_mib: 16,
            serial_path: None,
            cpu_topology: CpuTopology {
                threads_per_core: 1,
                cores_per_die: 1,
                dies_per_socket: 1,
                sockets: 1,
            },
            vpmu_feature: 0,
            pci_hotplug_enabled: false,
        };

        let restore_epoll = EpollManager::default();
        let mut restore_vm = create_vm_instance();
        restore_vm.set_vm_config(vm_config.clone());
        restore_vm.init_guest_memory().unwrap();
        let restore_vm_as = restore_vm.vm_as().cloned().unwrap();
        restore_vm
            .init_vcpu_manager(restore_vm_as.clone(), Default::default())
            .unwrap();

        restore_vm
            .init_microvm_from_snapshot(restore_epoll, restore_vm_as, TimestampUs::default())
            .unwrap();

        assert!(restore_vm.kernel_config.is_none());
        assert_eq!(restore_vm.vcpu_manager().unwrap().vcpus().len(), 1);

        let cold_epoll = EpollManager::default();
        let mut cold_vm = create_vm_instance();
        cold_vm.set_vm_config(vm_config);
        cold_vm.init_guest_memory().unwrap();
        let cold_vm_as = cold_vm.vm_as().cloned().unwrap();
        cold_vm
            .init_vcpu_manager(cold_vm_as.clone(), Default::default())
            .unwrap();

        let err = cold_vm
            .init_microvm(cold_epoll, cold_vm_as, TimestampUs::default())
            .unwrap_err();
        assert!(matches!(err, StartMicroVmError::MissingKernelConfig));
    }

    #[cfg(target_arch = "x86_64")]
    #[test]
    fn test_restore_valid_snapshot_without_kernel_config() {
        use crate::snapshot::{MicrovmState, SnapshotError};
        use dbs_snapshot::Persist;

        skip_if_kvm_unaccessable!();

        const CODE_ADDRESS: GuestAddress = GuestAddress(0x1000);
        const MARKER_ADDRESS: GuestAddress = GuestAddress(0x2000);
        const MEMORY_MARKER: u64 = 0xdbdb_1375_2db0_0bad;

        let vm_config = VmConfigInfo {
            vcpu_count: 1,
            max_vcpu_count: 1,
            cpu_pm: "off".to_string(),
            mem_type: "shmem".to_string(),
            mem_file_path: "".to_string(),
            mem_size_mib: 16,
            serial_path: None,
            cpu_topology: CpuTopology {
                threads_per_core: 1,
                cores_per_die: 1,
                dies_per_socket: 1,
                sockets: 1,
            },
            vpmu_feature: 0,
            pci_hotplug_enabled: false,
        };
        let state_file = TempFile::new().unwrap();
        let memory_file = TempFile::new().unwrap();

        // Build a complete snapshot without configuring a boot source. The
        // two-byte loop gives the restored vCPU safe code to execute until the
        // test shuts it down, while the marker verifies guest-memory restore.
        let source_epoll = EpollManager::default();
        let mut source = create_vm_instance();
        source.set_vm_config(vm_config.clone());
        source.init_guest_memory().unwrap();
        let source_vm_as = source.vm_as().cloned().unwrap();
        source
            .init_vcpu_manager(source_vm_as.clone(), Default::default())
            .unwrap();
        source
            .init_microvm_from_snapshot(source_epoll, source_vm_as, TimestampUs::default())
            .unwrap();

        let source_memory = source.address_space.vm_memory().unwrap();
        source_memory
            .write_slice(&[0xeb, 0xfe], CODE_ADDRESS)
            .unwrap();
        source_memory
            .write_obj(MEMORY_MARKER, MARKER_ADDRESS)
            .unwrap();

        let msr_list = source.kvm.supported_msrs(0).unwrap();
        let mut vcpu_states = {
            let mut manager = source.vcpu_manager().unwrap();
            manager
                .vcpus_mut()
                .into_iter()
                .map(|vcpu| Persist::save_state(vcpu, msr_list.as_slice()).unwrap())
                .collect::<Vec<_>>()
        };
        vcpu_states[0].regs.rip = CODE_ADDRESS.raw_value();
        vcpu_states[0].regs.rflags = 2;
        vcpu_states[0].regs.rbx = MEMORY_MARKER;
        vcpu_states[0].sregs.cs.base = 0;
        vcpu_states[0].sregs.cs.selector = 0;

        {
            let mut manager = source.vcpu_manager().unwrap();
            Persist::restore_state(&mut *manager, &vcpu_states, ()).unwrap();
            manager
                .start_vcpus(vm_config.vcpu_count, Default::default(), false)
                .unwrap();
        }
        source.set_instance_state(InstanceState::Paused);
        assert!(source
            .save_microvm(
                state_file.as_path(),
                memory_file.as_path(),
                SnapshotMemoryMode::PersistentPath,
                false,
            )
            .unwrap()
            .is_none());

        let snapshot = MicrovmState::load_from_file(state_file.as_path()).unwrap();
        snapshot.validate_for_restore(vm_config.vcpu_count).unwrap();

        let mut incomplete: MicrovmState =
            serde_json::from_value(serde_json::to_value(&snapshot).unwrap()).unwrap();
        incomplete.vcpu_states.clear();
        assert!(matches!(
            incomplete.validate_for_restore(vm_config.vcpu_count),
            Err(SnapshotError::InvalidSnapshot(message))
                if message == "expected 1 vCPU states, found 0"
        ));

        let mut duplicate_json = serde_json::to_value(&snapshot).unwrap();
        let states = duplicate_json["vcpu_states"].as_array_mut().unwrap();
        states.push(states[0].clone());
        let duplicate: MicrovmState = serde_json::from_value(duplicate_json).unwrap();
        assert!(matches!(
            duplicate.validate_for_restore(2),
            Err(SnapshotError::InvalidSnapshot(message))
                if message == "duplicate vCPU state id 0"
        ));

        source.vcpu_manager().unwrap().exit_all_vcpus().unwrap();
        drop(source);

        // Inspect a fresh target before vCPU launch so both memory and register
        // markers can be checked deterministically.
        let inspect_epoll = EpollManager::default();
        let mut inspected = create_vm_instance();
        inspected.set_vm_config(vm_config.clone());
        inspected.init_guest_memory().unwrap();
        let inspected_vm_as = inspected.vm_as().cloned().unwrap();
        inspected
            .init_vcpu_manager(inspected_vm_as.clone(), Default::default())
            .unwrap();
        inspected
            .init_microvm_from_snapshot(inspect_epoll, inspected_vm_as, TimestampUs::default())
            .unwrap();
        inspected
            .restore_microvm(state_file.as_path(), memory_file.as_path(), false)
            .unwrap();
        assert_eq!(
            inspected
                .address_space
                .vm_memory()
                .unwrap()
                .read_obj::<u64>(MARKER_ADDRESS)
                .unwrap(),
            MEMORY_MARKER
        );
        let inspected_msrs = inspected.kvm.supported_msrs(0).unwrap();
        let inspected_vcpu_states = {
            let mut manager = inspected.vcpu_manager().unwrap();
            manager
                .vcpus_mut()
                .into_iter()
                .map(|vcpu| Persist::save_state(vcpu, inspected_msrs.as_slice()).unwrap())
                .collect::<Vec<_>>()
        };
        assert_eq!(inspected_vcpu_states[0].regs.rbx, MEMORY_MARKER);

        // A template restore has no workload restore directory. Its delta must
        // carry the original mapped backing, even if the pathname is replaced.
        inspected
            .vcpu_manager()
            .unwrap()
            .start_vcpus(vm_config.vcpu_count, Default::default(), false)
            .unwrap();
        inspected.set_instance_state(InstanceState::Paused);
        let backing = inspected.restore_memory_base.as_ref().unwrap().clone();
        let retained_path = TempFile::new().unwrap();
        std::fs::rename(memory_file.as_path(), retained_path.as_path()).unwrap();
        std::fs::write(memory_file.as_path(), b"replacement").unwrap();
        for value in [0_u64, MEMORY_MARKER + 1] {
            inspected
                .address_space
                .vm_memory()
                .unwrap()
                .write_obj(value, MARKER_ADDRESS)
                .unwrap();
            let checkpoint_state = TempFile::new().unwrap();
            let memory = inspected
                .save_microvm(
                    checkpoint_state.as_path(),
                    memory_file.as_path(),
                    SnapshotMemoryMode::TransientUnlinked,
                    false,
                )
                .unwrap()
                .unwrap();
            assert!(Arc::ptr_eq(memory.base.as_ref().unwrap(), &backing));
            let offset = MARKER_ADDRESS.raw_value();
            assert!(memory.delta_ranges.as_ref().unwrap().iter().any(|range| {
                range.file_offset <= offset && offset + 8 <= range.file_offset + range.length
            }));
            let mut bytes = [0_u8; 8];
            std::os::unix::fs::FileExt::read_exact_at(&memory.file, &mut bytes, offset).unwrap();
            assert_eq!(u64::from_ne_bytes(bytes), value);
            std::os::unix::fs::FileExt::read_exact_at(&*backing, &mut bytes, offset).unwrap();
            assert_eq!(u64::from_ne_bytes(bytes), MEMORY_MARKER);
        }

        std::fs::rename(retained_path.as_path(), memory_file.as_path()).unwrap();
        inspected.vcpu_manager().unwrap().exit_all_vcpus().unwrap();
        drop(inspected);

        let target_epoll = EpollManager::default();
        let vmm = Arc::new(Mutex::new(crate::vmm::tests::create_vmm_instance(
            target_epoll.clone(),
        )));
        let mut event_manager = EventManager::new(&vmm, target_epoll).unwrap();
        let mut vmm = vmm.lock().unwrap();
        let target = vmm.get_vm_mut().unwrap();
        target.set_vm_config(vm_config);

        target
            .start_microvm_from_snapshot(
                &mut event_manager,
                Default::default(),
                state_file.as_path(),
                memory_file.as_path(),
                false,
            )
            .unwrap();

        assert!(target.kernel_config.is_none());
        assert_eq!(target.instance_state(), InstanceState::Running);
        assert_eq!(
            target
                .address_space
                .vm_memory()
                .unwrap()
                .read_obj::<u64>(MARKER_ADDRESS)
                .unwrap(),
            MEMORY_MARKER
        );

        target.vcpu_manager().unwrap().exit_all_vcpus().unwrap();
    }

    #[test]
    fn test_vm_init_guest_memory() {
        skip_if_kvm_unaccessable!();
        let vm_config = VmConfigInfo {
            vcpu_count: 1,
            max_vcpu_count: 3,
            cpu_pm: "off".to_string(),
            mem_type: "shmem".to_string(),
            mem_file_path: "".to_string(),
            mem_size_mib: 16,
            serial_path: None,
            cpu_topology: CpuTopology {
                threads_per_core: 1,
                cores_per_die: 1,
                dies_per_socket: 1,
                sockets: 1,
            },
            vpmu_feature: 0,
            pci_hotplug_enabled: false,
        };

        let mut vm = create_vm_instance();
        vm.set_vm_config(vm_config);
        assert!(vm.init_guest_memory().is_ok());
        let vm_memory = vm.address_space.vm_memory().unwrap();

        assert_eq!(vm_memory.num_regions(), 1);
        #[cfg(target_arch = "x86_64")]
        assert_eq!(vm_memory.last_addr(), GuestAddress(0xffffff));
        #[cfg(target_arch = "aarch64")]
        assert_eq!(
            vm_memory.last_addr(),
            GuestAddress(GUEST_MEM_START + 0xffffff)
        );

        // Reconfigure an already configured vm will be ignored and just return OK.
        let vm_config = VmConfigInfo {
            vcpu_count: 1,
            max_vcpu_count: 3,
            cpu_pm: "off".to_string(),
            mem_type: "shmem".to_string(),
            mem_file_path: "".to_string(),
            mem_size_mib: 16,
            serial_path: None,
            cpu_topology: CpuTopology {
                threads_per_core: 1,
                cores_per_die: 1,
                dies_per_socket: 1,
                sockets: 1,
            },
            vpmu_feature: 0,
            pci_hotplug_enabled: false,
        };
        vm.set_vm_config(vm_config);
        assert!(vm.init_guest_memory().is_ok());
        let vm_memory = vm.address_space.vm_memory().unwrap();
        assert_eq!(vm_memory.num_regions(), 1);
        #[cfg(target_arch = "x86_64")]
        assert_eq!(vm_memory.last_addr(), GuestAddress(0xffffff));
        #[cfg(target_arch = "aarch64")]
        assert_eq!(
            vm_memory.last_addr(),
            GuestAddress(GUEST_MEM_START + 0xffffff)
        );

        #[cfg(target_arch = "x86_64")]
        let obj_addr = GuestAddress(0xf0);
        #[cfg(target_arch = "aarch64")]
        let obj_addr = GuestAddress(GUEST_MEM_START + 0xf0);
        vm_memory.write_obj(67u8, obj_addr).unwrap();
        let read_val: u8 = vm_memory.read_obj(obj_addr).unwrap();
        assert_eq!(read_val, 67u8);
    }

    #[test]
    fn test_vm_create_devices() {
        skip_if_kvm_unaccessable!();
        let epoll_mgr = EpollManager::default();
        let vmm = Arc::new(Mutex::new(crate::vmm::tests::create_vmm_instance(
            epoll_mgr.clone(),
        )));

        let mut guard = vmm.lock().unwrap();
        let vm = guard.get_vm_mut().unwrap();

        let vm_config = VmConfigInfo {
            vcpu_count: 1,
            max_vcpu_count: 3,
            cpu_pm: "off".to_string(),
            mem_type: "shmem".to_string(),
            mem_file_path: "".to_string(),
            mem_size_mib: 16,
            serial_path: None,
            cpu_topology: CpuTopology {
                threads_per_core: 1,
                cores_per_die: 1,
                dies_per_socket: 1,
                sockets: 1,
            },
            vpmu_feature: 0,
            pci_hotplug_enabled: false,
        };

        vm.set_vm_config(vm_config);
        assert!(vm.init_guest_memory().is_ok());
        assert!(vm.setup_interrupt_controller().is_ok());

        let vm_memory = vm.address_space.vm_memory().unwrap();
        assert_eq!(vm_memory.num_regions(), 1);
        #[cfg(target_arch = "x86_64")]
        assert_eq!(vm_memory.last_addr(), GuestAddress(0xffffff));
        #[cfg(target_arch = "aarch64")]
        assert_eq!(
            vm_memory.last_addr(),
            GuestAddress(GUEST_MEM_START + 0xffffff)
        );

        let kernel_file = TempFile::new().unwrap();
        let cmd_line = Cmdline::new(64).unwrap();

        vm.set_kernel_config(KernelConfigInfo::new(
            kernel_file.into_file(),
            None,
            cmd_line,
            None,
        ));

        vm.init_devices(epoll_mgr).unwrap();
    }

    #[test]
    fn test_vm_delete_devices() {
        skip_if_kvm_unaccessable!();
        let mut vm = create_vm_for_test();
        let epoll_mgr = EpollManager::default();

        vm.setup_interrupt_controller().unwrap();
        vm.init_devices(epoll_mgr).unwrap();
        assert!(vm.remove_devices().is_ok());
    }

    #[cfg(target_arch = "x86_64")]
    #[test]
    fn test_run_code() {
        skip_if_kvm_unaccessable!();

        use std::io::{self, Write};
        // This example is based on https://lwn.net/Articles/658511/
        let code = [
            0xba, 0xf8, 0x03, /* mov $0x3f8, %dx */
            0x00, 0xd8, /* add %bl, %al */
            0x04, b'0', /* add $'0', %al */
            0xee, /* out %al, (%dx) */
            0xb0, b'\n', /* mov $'\n', %al */
            0xee,  /* out %al, (%dx) */
            0xf4,  /* hlt */
        ];
        let load_addr = GuestAddress(0x1000);
        let instance_info = Arc::new(RwLock::new(InstanceInfo::default()));
        let epoll_manager = EpollManager::default();
        let mut vm = Vm::new(None, instance_info, epoll_manager).unwrap();

        let vcpu_count = 1;
        let vm_config = VmConfigInfo {
            vcpu_count,
            max_vcpu_count: 1,
            cpu_pm: "off".to_string(),
            mem_type: "shmem".to_string(),
            mem_file_path: "".to_string(),
            mem_size_mib: 10,
            serial_path: None,
            cpu_topology: CpuTopology {
                threads_per_core: 1,
                cores_per_die: 1,
                dies_per_socket: 1,
                sockets: 1,
            },
            vpmu_feature: 0,
            pci_hotplug_enabled: false,
        };

        vm.set_vm_config(vm_config);
        vm.init_guest_memory().unwrap();

        let vm_memory = vm.address_space.vm_memory().unwrap();
        vm_memory.write_obj(code, load_addr).unwrap();

        let mut vcpu_fd = vm.vm_fd().create_vcpu(0).unwrap();
        let mut vcpu_sregs = vcpu_fd.get_sregs().unwrap();
        assert_ne!(vcpu_sregs.cs.base, 0);
        assert_ne!(vcpu_sregs.cs.selector, 0);
        vcpu_sregs.cs.base = 0;
        vcpu_sregs.cs.selector = 0;
        vcpu_fd.set_sregs(&vcpu_sregs).unwrap();

        let mut vcpu_regs = vcpu_fd.get_regs().unwrap();

        vcpu_regs.rip = 0x1000;
        vcpu_regs.rax = 2;
        vcpu_regs.rbx = 3;
        vcpu_regs.rflags = 2;
        vcpu_fd.set_regs(&vcpu_regs).unwrap();

        match vcpu_fd.run().expect("run failed") {
            VcpuExit::IoOut(0x3f8, data) => {
                assert_eq!(data.len(), 1);
                io::stdout().write_all(data).unwrap();
            }
            VcpuExit::Hlt => {
                io::stdout().write_all(b"KVM_EXIT_HLT\n").unwrap();
            }
            r => panic!("unexpected exit reason: {:?}", r),
        }
    }
}
