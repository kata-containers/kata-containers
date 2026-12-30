// Copyright (c) 2023 Intel Corporation
//
// SPDX-License-Identifier: Apache-2.0

use crate::HotplugMethod;
use crate::NamedHypervisorConfig;
use crate::ProtectionDevConfig;
use crate::VmConfig;
use crate::{
    ConsoleConfig, ConsoleOutputMode, CpuFeatures, CpuTopology, CpusConfig, DiskConfig, ImageType,
    MemoryConfig, MemoryZoneConfig, PayloadConfig, PmemConfig, RngConfig, VsockConfig,
};
use anyhow::Result;
use kata_types::config::default::DEFAULT_CH_ENTROPY_SOURCE;
use kata_types::config::hypervisor::Hypervisor as HypervisorConfig;
use kata_types::config::hypervisor::{CpuInfo, MachineInfo, MemoryInfo};
use kata_types::config::BootInfo;
use std::convert::TryFrom;
use std::fs;
use std::path::PathBuf;

use crate::errors::*;

// 1 MiB
const MIB: u64 = 1024 * 1024;

// Cloud Hypervisor needs virtio-mem regions to be a multiple of 128 MiB.
const VIRTIO_MEM_ALIGN_BYTES: u64 = 128 * MIB;

const DEFAULT_CH_MAX_PHYS_BITS: u8 = 46;

const DEFAULT_VSOCK_CID: u32 = 3;

pub const DEFAULT_NUM_PCI_SEGMENTS: u16 = 1;

pub const DEFAULT_DISK_QUEUES: usize = 1;
pub const DEFAULT_DISK_QUEUE_SIZE: u16 = 128;

impl TryFrom<NamedHypervisorConfig> for VmConfig {
    type Error = VmConfigError;

    fn try_from(n: NamedHypervisorConfig) -> Result<Self, Self::Error> {
        let kernel_params = if n.kernel_params.is_empty() {
            None
        } else {
            Some(n.kernel_params)
        };

        let cfg = n.cfg;

        let debug = cfg.debug_info.enable_debug;

        let vsock_socket_path = n.vsock_socket_path;

        let sandbox_path = if n.sandbox_path.is_empty() {
            return Err(VmConfigError::EmptySandboxPath);
        } else {
            n.sandbox_path
        };

        let fs = n.shared_fs_devices;
        let net = n.network_devices;
        let host_devices = n.host_devices;
        let boot_disks = n.boot_disks;
        let protection_dev = n.protection_device;

        let template_memory = if cfg.vm_template.boot_to_be_template {
            Some(template_memory_config(&cfg).map_err(VmConfigError::MemoryError)?)
        } else {
            None
        };

        let cpus = CpusConfig::try_from(cfg.cpu_info).map_err(VmConfigError::CPUError)?;

        let rng = RngConfig::from(cfg.machine_info);

        // Note how CH handles the different image types:
        //
        // - An initrd/initramfs is specified in PayloadConfig.
        // - An image is specified in DiskConfig.
        //   Note: pmem is not used as it's not properly supported by Cloud Hypervisor.
        let boot_info = cfg.boot_info;

        let use_initrd = !boot_info.initrd.is_empty();
        let use_image = !boot_info.image.is_empty();

        if use_initrd && use_image {
            return Err(VmConfigError::MultipleBootFiles);
        }

        if !use_initrd && !use_image {
            return Err(VmConfigError::NoBootFile);
        }

        let payload = Some(
            PayloadConfig::try_from((boot_info.clone(), kernel_params, protection_dev))
                .map_err(VmConfigError::PayloadError)?,
        );

        let mut disks: Vec<DiskConfig> = vec![];

        if use_image {
            let disk = DiskConfig::try_from(boot_info).map_err(VmConfigError::DiskError)?;

            disks.push(disk);
        };

        // Append the cold-plugged block devices (such as the initdata image)
        // after the VM rootfs so that the rootfs keeps the first slot.
        if let Some(boot_disks) = boot_disks {
            disks.extend(boot_disks);
        }

        let disks = if !disks.is_empty() { Some(disks) } else { None };

        let serial = get_serial_cfg(debug);
        let console = get_console_cfg();

        let memory = match template_memory {
            Some(memory) => memory,
            None => MemoryConfig::try_from(cfg.memory_info).map_err(VmConfigError::MemoryError)?,
        };

        std::fs::create_dir_all(sandbox_path.clone())
            .map_err(|e| VmConfigError::SandboxError(sandbox_path, e.to_string()))?;

        let vsock = VsockConfig::try_from((vsock_socket_path, DEFAULT_VSOCK_CID))
            .map_err(VmConfigError::VsockError)?;

        let balloon = if cfg.device_info.reclaim_guest_freed_memory {
            Some(crate::BalloonConfig {
                free_page_reporting: true,
                ..Default::default()
            })
        } else {
            None
        };

        let cfg = VmConfig {
            cpus,
            memory,
            serial,
            console,
            payload,
            fs,
            net,
            devices: host_devices,
            disks,
            vsock: Some(vsock),
            rng,
            balloon,

            ..Default::default()
        };

        Ok(cfg)
    }
}

impl TryFrom<(String, u32)> for VsockConfig {
    type Error = VsockConfigError;

    fn try_from(args: (String, u32)) -> Result<Self, Self::Error> {
        let vsock_socket_path = args.0;
        let cid = args.1;

        let path = if vsock_socket_path.is_empty() {
            return Err(VsockConfigError::NoVsockSocketPath);
        } else {
            vsock_socket_path
        };

        let cfg = VsockConfig {
            cid,
            socket: PathBuf::from(path),

            ..Default::default()
        };

        Ok(cfg)
    }
}

impl TryFrom<MemoryInfo> for MemoryConfig {
    type Error = MemoryConfigError;

    fn try_from(mem: MemoryInfo) -> Result<Self, Self::Error> {
        if mem.default_memory == 0 {
            return Err(MemoryConfigError::NoDefaultMemory);
        }

        // Cloud Hypervisor prefaults the whole virtio-mem region, i.e. all host memory.
        if mem.enable_virtio_mem && mem.enable_mem_prealloc {
            return Err(MemoryConfigError::VirtioMemPrefaultUnsupported);
        }

        let sysinfo = nix::sys::sysinfo::sysinfo().map_err(MemoryConfigError::SysInfoFail)?;

        let max_mem_bytes = sysinfo.ram_total();

        let mem_bytes: u64 = MIB
            .checked_mul(mem.default_memory as u64)
            .ok_or(())
            .map_err(|_| MemoryConfigError::BadDefaultMemSize(mem.default_memory))?;

        if mem_bytes > max_mem_bytes {
            return Err(MemoryConfigError::DefaultMemSizeTooBig);
        }

        // The amount of memory that can be hot-plugged is the total less the
        // amount allocated at VM start.
        let hotplug_size_bytes = max_mem_bytes
            .checked_sub(mem_bytes)
            .ok_or(())
            .map_err(|_| MemoryConfigError::BadMemSizeForHotplug(max_mem_bytes))?;

        // Cloud Hypervisor needs the region aligned to VIRTIO_MEM_ALIGN_BYTES,
        // and no region when less than one alignment unit is free.
        let hotplug_size = if hotplug_size_bytes < VIRTIO_MEM_ALIGN_BYTES {
            None
        } else {
            Some(
                hotplug_size_bytes
                    .checked_next_multiple_of(VIRTIO_MEM_ALIGN_BYTES)
                    .ok_or(())
                    .map_err(|_| MemoryConfigError::BadHotplugAlign(hotplug_size_bytes))?,
            )
        };

        // ACPI is Cloud Hypervisor's default hotplug method.
        let hotplug_method = if mem.enable_virtio_mem {
            HotplugMethod::VirtioMem
        } else {
            HotplugMethod::Acpi
        };

        let cfg = MemoryConfig {
            size: mem_bytes,

            // Required
            shared: true,
            hotplug_method,
            hotplug_size,

            prefault: mem.enable_mem_prealloc,

            ..Default::default()
        };

        Ok(cfg)
    }
}

/// Builds the file-backed memory configuration for creating a source template VM.
fn template_memory_config(cfg: &HypervisorConfig) -> Result<MemoryConfig, MemoryConfigError> {
    let mem = cfg.memory_info.clone();

    if mem.default_memory == 0 {
        return Err(MemoryConfigError::NoDefaultMemory);
    }

    if cfg.vm_template.memory_path.is_empty() {
        return Err(MemoryConfigError::NoTemplateMemoryPath);
    }

    fs::metadata(&cfg.vm_template.memory_path).map_err(|e| {
        MemoryConfigError::TemplateMemoryPathNotAccessible(format!(
            "{}: {}",
            cfg.vm_template.memory_path, e
        ))
    })?;

    if cfg.shared_fs.shared_fs.is_some() {
        return Err(MemoryConfigError::TemplateRequiresNoSharedFs);
    }

    let mem_bytes = MIB
        .checked_mul(u64::from(mem.default_memory))
        .ok_or(MemoryConfigError::BadDefaultMemSize(mem.default_memory))?;
    let zone = MemoryZoneConfig {
        id: "mem0".to_string(),
        size: mem_bytes,
        file: Some(PathBuf::from(&cfg.vm_template.memory_path)),
        shared: true,
        prefault: mem.enable_mem_prealloc,
        ..Default::default()
    };

    Ok(MemoryConfig {
        size: 0,
        shared: true,
        prefault: mem.enable_mem_prealloc,
        zones: Some(vec![zone]),
        ..Default::default()
    })
}

// Return the next multiple of 'multiple' starting from the specified value
// (aka align value to multiple).
//
// This is a temporary solution until checked_next_multiple_of() integer
// method is available in the rust language.
//
// See: https://github.com/rust-lang/rust/issues/88581
pub fn checked_next_multiple_of(value: u64, multiple: u64) -> Option<u64> {
    match value.checked_rem(multiple) {
        None => Some(value),
        Some(r) => value.checked_add(multiple - r),
    }
}

impl TryFrom<CpuInfo> for CpusConfig {
    type Error = CpusConfigError;

    fn try_from(cpu: CpuInfo) -> Result<Self, Self::Error> {
        // This can only happen if runtime-rs fails to set default values.
        if cpu.default_vcpus <= 0.0 {
            return Err(CpusConfigError::BootVCPUsTooSmall);
        }

        let default_vcpus = cpu.default_vcpus.ceil() as u32;

        // This can only happen if runtime-rs fails to set default values.
        if cpu.default_maxvcpus == 0 {
            return Err(CpusConfigError::MaxVCPUsTooSmall);
        }

        let boot_vcpus = default_vcpus;

        let max_vcpus = cpu.default_maxvcpus;

        if boot_vcpus > max_vcpus {
            return Err(CpusConfigError::BootVPUsGtThanMaxVCPUs);
        }

        let cores_per_die =
            u16::try_from(max_vcpus).map_err(CpusConfigError::MaxVCPUsTooBigForTopology)?;

        let topology = CpuTopology {
            cores_per_die,
            threads_per_core: 1,
            dies_per_package: 1,
            packages: 1,
        };

        let max_phys_bits = DEFAULT_CH_MAX_PHYS_BITS;

        let features = CpuFeatures::from(cpu.cpu_features);

        let cfg = CpusConfig {
            boot_vcpus,
            max_vcpus,
            nested: cpu.disable_nested_virtualization.map(|value| !value),
            max_phys_bits,
            topology: Some(topology),
            features,

            ..Default::default()
        };

        Ok(cfg)
    }
}

impl From<String> for CpuFeatures {
    #[cfg(target_arch = "x86_64")]
    fn from(s: String) -> Self {
        let amx = s.split(',').any(|x| x == "amx");

        CpuFeatures { amx }
    }

    #[cfg(not(target_arch = "x86_64"))]
    fn from(_s: String) -> Self {
        CpuFeatures::default()
    }
}

// - The 2nd tuple element is the space separated final kernel parameters list.
//   It is made up of both the CH specific kernel parameters and the user
//   specified parameters from BootInfo.
//
//   The kernel params cannot be created only from BootInfo since that contains
//   the user-specified kernel parameters only.
//
// - The 3rd tuple element is the optional protection device configuration.
//
impl TryFrom<(BootInfo, Option<String>, Option<ProtectionDevConfig>)> for PayloadConfig {
    type Error = PayloadConfigError;

    fn try_from(
        args: (BootInfo, Option<String>, Option<ProtectionDevConfig>),
    ) -> Result<Self, Self::Error> {
        let boot_info = args.0;
        let cmdline = args.1;
        let protection_device = args.2;

        // The kernel is always specified here,
        // not in the top level VmConfig.kernel.
        let kernel = if boot_info.kernel.is_empty() {
            return Err(PayloadConfigError::NoKernel);
        } else {
            PathBuf::from(boot_info.kernel)
        };

        let initramfs = if boot_info.initrd.is_empty() {
            None
        } else {
            Some(PathBuf::from(boot_info.initrd))
        };

        let firmware = if boot_info.firmware.is_empty() {
            None
        } else {
            Some(PathBuf::from(boot_info.firmware))
        };

        let host_data = if let Some(ref data) = protection_device {
            data.host_data.clone()
        } else {
            None
        };

        let payload = PayloadConfig {
            kernel: Some(kernel),
            initramfs,
            cmdline,
            firmware,
            host_data,
        };

        Ok(payload)
    }
}

impl TryFrom<BootInfo> for DiskConfig {
    type Error = DiskConfigError;

    fn try_from(boot_info: BootInfo) -> Result<Self, Self::Error> {
        let path = if boot_info.image.is_empty() {
            return Err(DiskConfigError::MissingPath);
        } else {
            PathBuf::from(boot_info.image)
        };

        let disk = DiskConfig {
            path: Some(path),
            readonly: true,
            image_type: ImageType::Raw,
            num_queues: DEFAULT_DISK_QUEUES,
            queue_size: DEFAULT_DISK_QUEUE_SIZE,

            ..Default::default()
        };

        Ok(disk)
    }
}

impl From<MachineInfo> for RngConfig {
    fn from(m: MachineInfo) -> Self {
        let entropy_source = if !m.entropy_source.is_empty() {
            m.entropy_source
        } else {
            DEFAULT_CH_ENTROPY_SOURCE.to_string()
        };

        RngConfig {
            src: PathBuf::from(entropy_source),

            ..Default::default()
        }
    }
}

impl TryFrom<&BootInfo> for PmemConfig {
    type Error = PmemConfigError;

    fn try_from(b: &BootInfo) -> Result<Self, Self::Error> {
        let file = if b.image.is_empty() {
            return Err(PmemConfigError::MissingImage);
        } else {
            b.image.clone()
        };

        let cfg = PmemConfig {
            file: PathBuf::from(file),
            discard_writes: true,

            ..Default::default()
        };

        Ok(cfg)
    }
}

fn get_serial_cfg(debug: bool) -> ConsoleConfig {
    let mode = if debug {
        ConsoleOutputMode::Tty
    } else {
        ConsoleOutputMode::Off
    };

    ConsoleConfig {
        file: None,
        mode,
        iommu: false.into(),
    }
}

fn get_console_cfg() -> ConsoleConfig {
    ConsoleConfig {
        file: None,
        mode: ConsoleOutputMode::Off,
        iommu: false.into(),
    }
}

#[cfg(test)]
mod tests {
    use crate::HotplugMethod;

    use super::*;
    use kata_types::config::default::MAX_CH_VCPUS;
    use kata_types::config::hypervisor::Hypervisor as HypervisorConfig;

    // Generate a valid generic memory info object and a valid CH specific
    // memory config object.
    fn make_memory_objects(
        default_memory_mib: u32,
        max_mem_bytes: u64,
    ) -> (MemoryInfo, MemoryConfig) {
        let mem_info = MemoryInfo {
            default_memory: default_memory_mib,

            ..Default::default()
        };

        let mem_cfg = MemoryConfig {
            size: default_memory_mib as u64 * MIB,
            shared: true,
            hotplug_method: HotplugMethod::Acpi,
            hotplug_size: Some(
                (max_mem_bytes - u64::from(default_memory_mib) * MIB)
                    .next_multiple_of(VIRTIO_MEM_ALIGN_BYTES),
            ),

            ..Default::default()
        };

        (mem_info, mem_cfg)
    }

    // The "default" sent to CH but without "cores_per_die"
    // to allow the tests to set that value explicitly.
    fn make_bare_topology() -> CpuTopology {
        CpuTopology {
            threads_per_core: 1,
            dies_per_package: 1,
            packages: 1,

            ..Default::default()
        }
    }

    fn make_cpu_objects(cpu_default: u32, cpu_max: u32) -> (CpuInfo, CpusConfig) {
        let cpu_info = CpuInfo {
            default_vcpus: cpu_default as f32,
            default_maxvcpus: cpu_max,

            ..Default::default()
        };

        let max_vcpus = cpu_max;

        let cpus_config = CpusConfig {
            boot_vcpus: cpu_default,
            max_vcpus,
            nested: None,
            topology: Some(CpuTopology {
                cores_per_die: u16::try_from(max_vcpus).unwrap(),

                ..make_bare_topology()
            }),
            max_phys_bits: DEFAULT_CH_MAX_PHYS_BITS,

            ..Default::default()
        };

        (cpu_info, cpus_config)
    }

    fn make_bootinfo_pmemconfig_objects(image: &str) -> (BootInfo, PmemConfig) {
        let boot_info = BootInfo {
            image: image.to_string(),

            ..Default::default()
        };

        let pmem_config = PmemConfig {
            file: PathBuf::from(image),
            discard_writes: true,

            ..Default::default()
        };

        (boot_info, pmem_config)
    }

    fn make_bootinfo_diskconfig_objects(path: &str) -> (BootInfo, DiskConfig) {
        let boot_info = BootInfo {
            image: path.to_string(),

            ..Default::default()
        };

        let disk_config = DiskConfig {
            path: Some(PathBuf::from(path)),
            readonly: true,
            image_type: ImageType::Raw,
            num_queues: DEFAULT_DISK_QUEUES,
            queue_size: DEFAULT_DISK_QUEUE_SIZE,

            ..Default::default()
        };

        (boot_info, disk_config)
    }

    // Create BootInfo and PayloadConfig objects.
    fn make_bootinfo_payloadconfig_objects(
        kernel: &str,
        initramfs: &str,
        firmware: Option<&str>,
        cmdline: Option<String>,
    ) -> (BootInfo, PayloadConfig) {
        let boot_info = if let Some(firmware) = firmware {
            BootInfo {
                kernel: kernel.into(),
                initrd: initramfs.into(),
                firmware: firmware.into(),

                ..Default::default()
            }
        } else {
            BootInfo {
                kernel: kernel.into(),
                initrd: initramfs.into(),

                ..Default::default()
            }
        };

        let payload_firmware = firmware.map(PathBuf::from);

        let payload_config = PayloadConfig {
            kernel: Some(PathBuf::from(kernel)),
            initramfs: Some(PathBuf::from(initramfs)),
            firmware: payload_firmware,
            cmdline,
            host_data: None,
        };

        (boot_info, payload_config)
    }

    fn make_machineinfo_rngconfig_objects(entropy_source: &str) -> (MachineInfo, RngConfig) {
        let machine_info = MachineInfo {
            entropy_source: entropy_source.to_string(),

            ..Default::default()
        };

        let rng_config = RngConfig {
            src: PathBuf::from(entropy_source.to_string()),

            ..Default::default()
        };

        (machine_info, rng_config)
    }

    #[test]
    fn test_get_serial_cfg() {
        #[derive(Debug)]
        struct TestData {
            debug: bool,
            result: ConsoleConfig,
        }

        let tests = &[
            TestData {
                debug: false,
                result: ConsoleConfig {
                    file: None,
                    mode: ConsoleOutputMode::Off,
                    iommu: false.into(),
                },
            },
            TestData {
                debug: true,
                result: ConsoleConfig {
                    file: None,
                    mode: ConsoleOutputMode::Tty,
                    iommu: false.into(),
                },
            },
        ];

        for (i, d) in tests.iter().enumerate() {
            let msg = format!("test[{}]: {:?}", i, d);

            let result = get_serial_cfg(d.debug);

            let msg = format!("{}: actual result: {:?}", msg, result);

            if std::env::var("DEBUG").is_ok() {
                eprintln!("DEBUG: {}", msg);
            }

            assert_eq!(result.file, d.result.file, "{}", msg);
            assert_eq!(result.iommu, d.result.iommu, "{}", msg);
            assert_eq!(result.mode, d.result.mode, "{}", msg);
        }
    }

    #[test]
    fn test_get_console_cfg() {
        assert_eq!(
            get_console_cfg(),
            ConsoleConfig {
                file: None,
                mode: ConsoleOutputMode::Off,
                iommu: false.into(),
            }
        );
    }

    #[test]
    fn test_bootinfo_to_pmemconfig() {
        #[derive(Debug)]
        struct TestData {
            boot_info: BootInfo,
            result: Result<PmemConfig, PmemConfigError>,
        }

        let image = "/an/image";

        let (boot_info_with_image, pmem_config) = make_bootinfo_pmemconfig_objects(image);

        let tests = &[
            TestData {
                boot_info: BootInfo::default(),
                result: Err(PmemConfigError::MissingImage),
            },
            TestData {
                boot_info: boot_info_with_image,
                result: Ok(pmem_config),
            },
        ];

        for (i, d) in tests.iter().enumerate() {
            let msg = format!("test[{}]: {:?}", i, d);

            let result = PmemConfig::try_from(&d.boot_info);

            let msg = format!("{}: actual result: {:?}", msg, result);

            if std::env::var("DEBUG").is_ok() {
                eprintln!("DEBUG: {}", msg);
            }

            if let Err(expected_err) = &d.result {
                assert!(result.is_err(), "{}", msg);

                assert_eq!(&result.unwrap_err(), expected_err, "{}", msg);

                continue;
            }

            assert!(result.is_ok(), "{}", msg);
            assert_eq!(&result.unwrap(), d.result.as_ref().unwrap(), "{}", msg);
        }
    }

    #[test]
    fn test_machineinfo_to_rngconfig() {
        #[derive(Debug)]
        struct TestData {
            machine_info: MachineInfo,
            result: RngConfig,
        }

        let entropy_source = "/dev/foo";

        let (machine_info, rng_config) = make_machineinfo_rngconfig_objects(entropy_source);

        let tests = &[
            TestData {
                machine_info: MachineInfo::default(),
                result: RngConfig {
                    src: PathBuf::from(DEFAULT_CH_ENTROPY_SOURCE.to_string()),

                    ..Default::default()
                },
            },
            TestData {
                machine_info: MachineInfo {
                    entropy_source: DEFAULT_CH_ENTROPY_SOURCE.to_string(),

                    ..Default::default()
                },
                result: RngConfig {
                    src: PathBuf::from(DEFAULT_CH_ENTROPY_SOURCE.to_string()),

                    ..Default::default()
                },
            },
            TestData {
                machine_info: MachineInfo {
                    entropy_source: entropy_source.to_string(),

                    ..Default::default()
                },
                result: RngConfig {
                    src: PathBuf::from(entropy_source.to_string()),

                    ..Default::default()
                },
            },
            TestData {
                machine_info,
                result: rng_config,
            },
        ];

        for (i, d) in tests.iter().enumerate() {
            let msg = format!("test[{}]: {:?}", i, d);

            let result = RngConfig::from(d.machine_info.clone());

            let msg = format!("{}: actual result: {:?}", msg, result);

            if std::env::var("DEBUG").is_ok() {
                eprintln!("DEBUG: {}", msg);
            }

            assert_eq!(result, d.result, "{}", msg);
        }
    }

    #[test]
    fn test_string_to_cpufeatures() {
        #[derive(Debug)]
        struct TestData<'a> {
            s: &'a str,
            result: CpuFeatures,
        }

        let tests = &[
            TestData {
                s: "",
                result: CpuFeatures::default(),
            },
            #[cfg(target_arch = "x86_64")]
            TestData {
                s: "amx",
                result: CpuFeatures { amx: true },
            },
            #[cfg(target_arch = "x86_64")]
            TestData {
                s: "amxyz",
                result: CpuFeatures { amx: false },
            },
            #[cfg(target_arch = "x86_64")]
            TestData {
                s: "aamx",
                result: CpuFeatures { amx: false },
            },
            #[cfg(not(target_arch = "x86_64"))]
            TestData {
                s: "amx",
                result: CpuFeatures::default(),
            },
        ];

        for (i, d) in tests.iter().enumerate() {
            let msg = format!("test[{}]: {:?}", i, d);

            let result = CpuFeatures::from(d.s.to_string());

            let msg = format!("{}: actual result: {:?}", msg, result);

            if std::env::var("DEBUG").is_ok() {
                eprintln!("DEBUG: {}", msg);
            }

            assert_eq!(result, d.result, "{}", msg);
        }
    }

    #[test]
    fn test_bootinfo_to_diskconfig() {
        #[derive(Debug)]
        struct TestData {
            boot_info: BootInfo,
            result: Result<DiskConfig, DiskConfigError>,
        }

        let path = "/some/where";

        let (boot_info, disk_config) = make_bootinfo_diskconfig_objects(path);

        let tests = &[
            TestData {
                boot_info: BootInfo::default(),
                result: Err(DiskConfigError::MissingPath),
            },
            TestData {
                boot_info,
                result: Ok(disk_config),
            },
        ];

        for (i, d) in tests.iter().enumerate() {
            let msg = format!("test[{}]: {:?}", i, d);

            let result = DiskConfig::try_from(d.boot_info.clone());

            let msg = format!("{}: actual result: {:?}", msg, result);

            if std::env::var("DEBUG").is_ok() {
                eprintln!("DEBUG: {}", msg);
            }

            assert_eq!(result, d.result, "{}", msg);
        }
    }

    #[test]
    fn test_cpuinfo_to_cpusconfig() {
        #[derive(Debug)]
        struct TestData {
            cpu_info: CpuInfo,
            result: Result<CpusConfig, CpusConfigError>,
        }

        let topology = make_bare_topology();

        let tests = &[
            TestData {
                cpu_info: CpuInfo::default(),
                result: Err(CpusConfigError::BootVCPUsTooSmall),
            },
            TestData {
                cpu_info: CpuInfo {
                    default_vcpus: -1.0,

                    ..Default::default()
                },
                result: Err(CpusConfigError::BootVCPUsTooSmall),
            },
            TestData {
                cpu_info: CpuInfo {
                    default_vcpus: 1.0,
                    default_maxvcpus: 0,

                    ..Default::default()
                },
                result: Err(CpusConfigError::MaxVCPUsTooSmall),
            },
            TestData {
                cpu_info: CpuInfo {
                    default_vcpus: 9.0,
                    default_maxvcpus: 7,

                    ..Default::default()
                },
                result: Err(CpusConfigError::BootVPUsGtThanMaxVCPUs),
            },
            TestData {
                cpu_info: CpuInfo {
                    default_vcpus: 1.0,
                    default_maxvcpus: 1,
                    ..Default::default()
                },
                result: Ok(CpusConfig {
                    boot_vcpus: 1,
                    max_vcpus: 1,
                    nested: None,
                    topology: Some(CpuTopology {
                        cores_per_die: 1,

                        ..topology
                    }),
                    max_phys_bits: DEFAULT_CH_MAX_PHYS_BITS,

                    ..Default::default()
                }),
            },
            TestData {
                cpu_info: CpuInfo {
                    default_vcpus: 1.0,
                    default_maxvcpus: 3,
                    disable_nested_virtualization: Some(false),
                    ..Default::default()
                },
                result: Ok(CpusConfig {
                    boot_vcpus: 1,
                    max_vcpus: 3,
                    nested: Some(true),
                    topology: Some(CpuTopology {
                        cores_per_die: 3,

                        ..topology
                    }),
                    max_phys_bits: DEFAULT_CH_MAX_PHYS_BITS,

                    ..Default::default()
                }),
            },
            TestData {
                cpu_info: CpuInfo {
                    default_vcpus: 1.0,
                    default_maxvcpus: 3,
                    disable_nested_virtualization: Some(true),
                    ..Default::default()
                },
                result: Ok(CpusConfig {
                    boot_vcpus: 1,
                    max_vcpus: 3,
                    nested: Some(false),
                    topology: Some(CpuTopology {
                        cores_per_die: 3,

                        ..topology
                    }),
                    max_phys_bits: DEFAULT_CH_MAX_PHYS_BITS,

                    ..Default::default()
                }),
            },
            TestData {
                cpu_info: CpuInfo {
                    default_vcpus: 512.0,
                    default_maxvcpus: 512,
                    ..Default::default()
                },
                result: Ok(CpusConfig {
                    boot_vcpus: 512,
                    max_vcpus: 512,
                    nested: None,
                    topology: Some(CpuTopology {
                        cores_per_die: 512,

                        ..topology
                    }),
                    max_phys_bits: DEFAULT_CH_MAX_PHYS_BITS,

                    ..Default::default()
                }),
            },
        ];

        for (i, d) in tests.iter().enumerate() {
            let msg = format!("test[{}]: {:?}", i, d);

            let result = CpusConfig::try_from(d.cpu_info.clone());

            let msg = format!("{}: actual result: {:?}", msg, result);

            if std::env::var("DEBUG").is_ok() {
                eprintln!("DEBUG: {}", msg);
            }

            if let Err(expected_err) = &d.result {
                assert!(result.is_err(), "{}", msg);

                assert_eq!(&result.unwrap_err(), expected_err, "{}", msg);
                continue;
            }

            assert!(result.is_ok(), "{}", msg);
            assert_eq!(&result.unwrap(), d.result.as_ref().unwrap(), "{}", msg);
        }
    }

    #[test]
    fn test_bootinfo_to_payloadconfig() {
        #[derive(Debug)]
        struct TestData {
            boot_info: BootInfo,
            cmdline: Option<String>,
            protection_device: Option<ProtectionDevConfig>,
            result: Result<PayloadConfig, PayloadConfigError>,
        }

        let cmdline = "debug foo a=b c=d";
        let kernel = "kernel";
        let firmware = "firmware";
        let initramfs = "initramfs";

        let (boot_info_with_initrd, payload_config_with_initrd) =
            make_bootinfo_payloadconfig_objects(
                kernel,
                initramfs,
                Some(firmware),
                Some(cmdline.to_string()),
            );

        let boot_info_without_initrd = BootInfo {
            kernel: kernel.into(),
            firmware: firmware.into(),

            ..Default::default()
        };

        let payload_config_without_initrd = PayloadConfig {
            kernel: Some(PathBuf::from(kernel)),
            firmware: Some(PathBuf::from(firmware)),
            cmdline: Some(cmdline.into()),

            ..Default::default()
        };

        let tests = &[
            TestData {
                boot_info: BootInfo::default(),
                cmdline: None,
                protection_device: None,
                result: Err(PayloadConfigError::NoKernel),
            },
            TestData {
                boot_info: BootInfo {
                    kernel: kernel.into(),
                    kernel_params: String::new(),
                    initrd: initramfs.into(),

                    ..Default::default()
                },
                cmdline: None,
                protection_device: None,
                result: Ok(PayloadConfig {
                    kernel: Some(PathBuf::from(kernel)),
                    cmdline: None,
                    initramfs: Some(PathBuf::from(initramfs)),

                    ..Default::default()
                }),
            },
            TestData {
                boot_info: BootInfo {
                    kernel: kernel.into(),
                    kernel_params: String::new(),
                    initrd: initramfs.into(),
                    firmware: firmware.into(),

                    ..Default::default()
                },
                cmdline: None,
                protection_device: None,
                result: Ok(PayloadConfig {
                    kernel: Some(PathBuf::from(kernel)),
                    cmdline: None,
                    initramfs: Some(PathBuf::from(initramfs)),
                    firmware: Some(PathBuf::from(firmware)),
                    host_data: None,
                }),
            },
            TestData {
                boot_info: BootInfo {
                    kernel: kernel.into(),
                    kernel_params: cmdline.to_string(),
                    initrd: initramfs.into(),

                    ..Default::default()
                },
                cmdline: Some(cmdline.to_string()),
                protection_device: None,
                result: Ok(PayloadConfig {
                    kernel: Some(PathBuf::from(kernel)),
                    initramfs: Some(PathBuf::from(initramfs)),
                    cmdline: Some(cmdline.to_string()),

                    ..Default::default()
                }),
            },
            TestData {
                boot_info: boot_info_with_initrd,
                cmdline: Some(cmdline.to_string()),
                protection_device: None,
                result: Ok(payload_config_with_initrd),
            },
            TestData {
                boot_info: boot_info_without_initrd,
                cmdline: Some(cmdline.to_string()),
                protection_device: None,
                result: Ok(payload_config_without_initrd),
            },
        ];

        for (i, d) in tests.iter().enumerate() {
            let msg = format!("test[{}]: {:?}", i, d);

            let result = PayloadConfig::try_from((
                d.boot_info.clone(),
                d.cmdline.clone(),
                d.protection_device.clone(),
            ));

            let msg = format!("{}: actual result: {:?}", msg, result);

            if std::env::var("DEBUG").is_ok() {
                eprintln!("DEBUG: {}", msg);
            }

            if let Err(expected_err) = &d.result {
                assert!(result.is_err(), "{}", msg);

                assert_eq!(&result.unwrap_err(), expected_err, "{}", msg);
                continue;
            }

            assert!(result.is_ok(), "{}", msg);
            assert_eq!(&result.unwrap(), d.result.as_ref().unwrap(), "{}", msg);
        }
    }

    #[test]
    fn test_memoryinfo_to_memoryconfig() {
        #[derive(Debug)]
        struct TestData {
            mem_info: MemoryInfo,
            result: Result<MemoryConfig, MemoryConfigError>,
        }

        let sysinfo = nix::sys::sysinfo::sysinfo().unwrap();

        let actual_max_mem_bytes = sysinfo.ram_total();

        // Calculate the available MiB value
        let max_mem_mib = actual_max_mem_bytes.checked_div(MIB).unwrap();

        // Undo the operation to get back to the usable amount of max memory
        // bytes.
        let usable_max_mem_bytes = MIB.checked_mul(max_mem_mib).unwrap();

        // The expectations below need one alignment unit of free memory.
        assert!(actual_max_mem_bytes > 1024 * MIB + VIRTIO_MEM_ALIGN_BYTES);

        let (mem_info_std, mem_cfg_std) = make_memory_objects(79, actual_max_mem_bytes);

        let tests = &[
            TestData {
                mem_info: MemoryInfo::default(),
                result: Err(MemoryConfigError::NoDefaultMemory),
            },
            TestData {
                mem_info: MemoryInfo {
                    default_memory: (max_mem_mib + 1) as u32,

                    ..Default::default()
                },
                result: Err(MemoryConfigError::DefaultMemSizeTooBig),
            },
            TestData {
                mem_info: MemoryInfo {
                    default_memory: 1024,

                    ..Default::default()
                },
                result: Ok(MemoryConfig {
                    size: 1024_u64 * MIB,
                    shared: true,
                    hotplug_size: Some(
                        (actual_max_mem_bytes - 1024 * MIB)
                            .next_multiple_of(VIRTIO_MEM_ALIGN_BYTES),
                    ),

                    ..Default::default()
                }),
            },
            TestData {
                mem_info: MemoryInfo {
                    default_memory: 1024,
                    enable_virtio_mem: true,

                    ..Default::default()
                },
                result: Ok(MemoryConfig {
                    size: 1024_u64 * MIB,
                    shared: true,
                    hotplug_method: HotplugMethod::VirtioMem,
                    hotplug_size: Some(
                        (actual_max_mem_bytes - 1024 * MIB)
                            .next_multiple_of(VIRTIO_MEM_ALIGN_BYTES),
                    ),

                    ..Default::default()
                }),
            },
            TestData {
                // Cloud Hypervisor prefaults the whole virtio-mem region.
                mem_info: MemoryInfo {
                    default_memory: 1024,
                    enable_virtio_mem: true,
                    enable_mem_prealloc: true,

                    ..Default::default()
                },
                result: Err(MemoryConfigError::VirtioMemPrefaultUnsupported),
            },
            TestData {
                // No memory left to hot-plug: don't advertise a region.
                mem_info: MemoryInfo {
                    default_memory: max_mem_mib as u32,

                    ..Default::default()
                },
                result: Ok(MemoryConfig {
                    size: usable_max_mem_bytes,
                    shared: true,
                    hotplug_size: None,

                    ..Default::default()
                }),
            },
            TestData {
                mem_info: mem_info_std,
                result: Ok(mem_cfg_std),
            },
        ];

        for (i, d) in tests.iter().enumerate() {
            let msg = format!("test[{}]: {:?}", i, d);

            let result = MemoryConfig::try_from(d.mem_info.clone());

            let msg = format!("{}: actual result: {:?}", msg, result);

            if std::env::var("DEBUG").is_ok() {
                eprintln!("DEBUG: {}", msg);
            }

            if let Err(expected_err) = &d.result {
                assert!(result.is_err(), "{}", msg);

                assert_eq!(&result.unwrap_err(), expected_err, "{}", msg);
                continue;
            }

            assert!(result.is_ok(), "{}", msg);
            assert_eq!(&result.unwrap(), d.result.as_ref().unwrap(), "{}", msg);
        }
    }

    #[test]
    fn test_hotplug_size_is_virtio_mem_aligned() {
        let sysinfo = nix::sys::sysinfo::sysinfo().unwrap();

        let actual_max_mem_bytes = sysinfo.ram_total();
        let max_mem_mib = actual_max_mem_bytes.checked_div(MIB).unwrap();

        for default_memory in [512, 1024, 2048, 4096] {
            if u64::from(default_memory) > max_mem_mib {
                continue;
            }

            let mem = MemoryInfo {
                default_memory,
                enable_virtio_mem: true,

                ..Default::default()
            };

            let cfg = MemoryConfig::try_from(mem).unwrap();

            assert_eq!(cfg.hotplug_method, HotplugMethod::VirtioMem);

            let usable = actual_max_mem_bytes - u64::from(default_memory) * MIB;

            // A region exists as soon as one alignment unit is free.
            assert_eq!(cfg.hotplug_size.is_some(), usable >= VIRTIO_MEM_ALIGN_BYTES);

            if let Some(hotplug_size) = cfg.hotplug_size {
                // Aligned, and covering the free memory plus the slack.
                assert_eq!(hotplug_size % VIRTIO_MEM_ALIGN_BYTES, 0);
                assert!(hotplug_size >= usable);
                assert!(hotplug_size <= usable + VIRTIO_MEM_ALIGN_BYTES);
            }
        }
    }

    #[test]
    fn test_template_memory_config() {
        let memory_path =
            std::env::temp_dir().join(format!("kata-clh-template-memory-{}", std::process::id()));
        fs::write(&memory_path, []).unwrap();

        let mut cfg = HypervisorConfig {
            memory_info: MemoryInfo {
                default_memory: 512,
                default_maxmemory: 0,
                enable_hugepages: true,
                ..Default::default()
            },
            ..Default::default()
        };
        cfg.vm_template.boot_to_be_template = true;
        cfg.vm_template.memory_path = memory_path.to_string_lossy().to_string();

        let memory = template_memory_config(&cfg).unwrap();
        let zones = memory.zones.as_ref().unwrap();

        assert_eq!(memory.size, 0);
        assert_eq!(memory.hotplug_method, HotplugMethod::Acpi);
        assert!(memory.hotplug_size.is_none());
        assert!(memory.shared);
        assert!(!memory.hugepages);
        assert_eq!(zones.len(), 1);
        assert_eq!(zones[0].id, "mem0");
        assert_eq!(zones[0].size, 512 * MIB);
        assert_eq!(zones[0].file, Some(memory_path.clone()));
        assert!(zones[0].shared);
        assert!(!zones[0].hugepages);
        assert!(zones[0].hotplug_size.is_none());

        fs::remove_file(memory_path).unwrap();
    }

    #[test]
    fn test_vsock_config() {
        #[derive(Debug)]
        struct TestData<'a> {
            vsock_socket_path: &'a str,
            cid: u32,
            result: Result<VsockConfig, VsockConfigError>,
        }

        let tests = &[
            TestData {
                vsock_socket_path: "",
                cid: 0,
                result: Err(VsockConfigError::NoVsockSocketPath),
            },
            TestData {
                vsock_socket_path: "vsock_socket_path",
                cid: DEFAULT_VSOCK_CID,
                result: Ok(VsockConfig {
                    socket: PathBuf::from("vsock_socket_path"),
                    cid: DEFAULT_VSOCK_CID,

                    ..Default::default()
                }),
            },
        ];

        for (i, d) in tests.iter().enumerate() {
            let msg = format!("test[{}]: {:?}", i, d);

            let result = VsockConfig::try_from((d.vsock_socket_path.to_string(), d.cid));

            let msg = format!("{}: actual result: {:?}", msg, result);

            if std::env::var("DEBUG").is_ok() {
                eprintln!("DEBUG: {}", msg);
            }

            if let Err(expected_err) = &d.result {
                assert!(result.is_err(), "{}", msg);

                assert_eq!(&result.unwrap_err(), expected_err, "{}", msg);
                continue;
            }

            assert!(result.is_ok(), "{}", msg);
            assert_eq!(&result.unwrap(), d.result.as_ref().unwrap(), "{}", msg);
        }
    }

    #[test]
    fn test_named_hypervisor_config_to_vmconfig() {
        #[derive(Debug)]
        struct TestData {
            cfg: NamedHypervisorConfig,
            result: Result<VmConfig, VmConfigError>,
        }

        let sysinfo = nix::sys::sysinfo::sysinfo().unwrap();

        let actual_max_mem_bytes = sysinfo.ram_total();

        // Calculate the available MiB value
        let max_mem_mib = actual_max_mem_bytes.checked_div(MIB).unwrap();

        // Undo the operation to get back to the usable amount of max memory
        // bytes.
        let usable_max_mem_bytes = MIB.checked_mul(max_mem_mib).unwrap();

        let image = "image";
        let initramfs = "initramfs";
        let kernel = "kernel";

        let kernel_params = "foo bar baz=true wibble=1234 a=b:c:d:e moo=0xf00f hello=world quoted_string='a list of stuff' comma-list=a,b,c,d,e";

        let entropy_source = "entropy_source";
        let sandbox_path = "sandbox_path";
        let vsock_socket_path = "vsock_socket_path";

        let valid_vsock =
            VsockConfig::try_from((vsock_socket_path.to_string(), DEFAULT_VSOCK_CID)).unwrap();

        let (cpu_info, cpus_config) = make_cpu_objects(7, MAX_CH_VCPUS);

        let (memory_info_std, mem_config_std) = make_memory_objects(79, usable_max_mem_bytes);

        let (machine_info, rng_config) = make_machineinfo_rngconfig_objects(entropy_source);

        let payload_firmware = None;

        let (boot_info_with_initrd, payload_config_with_initrd) =
            make_bootinfo_payloadconfig_objects(kernel, initramfs, payload_firmware, None);

        let (_, disk_config_with_image) = make_bootinfo_diskconfig_objects(image);
        //------------------------------

        let hypervisor_cfg_with_image_and_kernel = HypervisorConfig {
            cpu_info: cpu_info.clone(),
            memory_info: memory_info_std.clone(),
            boot_info: BootInfo {
                image: image.to_string(),
                kernel: kernel.to_string(),
                kernel_params: kernel_params.to_string(),

                ..Default::default()
            },
            machine_info: machine_info.clone(),

            ..Default::default()
        };

        let hypervisor_cfg_with_initrd = HypervisorConfig {
            cpu_info: cpu_info.clone(),
            memory_info: memory_info_std,
            boot_info: boot_info_with_initrd,
            machine_info: machine_info.clone(),

            ..Default::default()
        };

        //------------------------------

        let vmconfig_with_image_and_kernel = VmConfig {
            cpus: cpus_config.clone(),
            memory: mem_config_std.clone(),
            rng: rng_config.clone(),
            vsock: Some(valid_vsock.clone()),

            // rootfs image specific
            disks: Some(vec![disk_config_with_image]),

            payload: Some(PayloadConfig {
                kernel: Some(PathBuf::from(kernel)),
                cmdline: Some(kernel_params.to_string()),

                ..Default::default()
            }),

            ..Default::default()
        };

        let vmconfig_with_initrd = VmConfig {
            cpus: cpus_config.clone(),
            memory: mem_config_std,
            rng: rng_config.clone(),
            vsock: Some(valid_vsock.clone()),

            // initrd/initramfs specific
            payload: Some(payload_config_with_initrd),

            ..Default::default()
        };

        //------------------------------

        let named_hypervisor_cfg_with_image_and_kernel = NamedHypervisorConfig {
            kernel_params: kernel_params.to_string(),
            sandbox_path: sandbox_path.into(),
            vsock_socket_path: vsock_socket_path.into(),

            cfg: hypervisor_cfg_with_image_and_kernel.clone(),

            ..Default::default()
        };

        let named_hypervisor_cfg_with_image_and_kernel_bad_cpu = NamedHypervisorConfig {
            kernel_params: kernel_params.to_string(),
            sandbox_path: sandbox_path.into(),
            vsock_socket_path: vsock_socket_path.into(),

            cfg: HypervisorConfig {
                cpu_info: CpuInfo {
                    default_vcpus: 0.0,

                    ..cpu_info.clone()
                },

                ..hypervisor_cfg_with_image_and_kernel.clone()
            },

            ..Default::default()
        };

        let named_hypervisor_cfg_with_image_and_kernel_bad_payload = NamedHypervisorConfig {
            kernel_params: kernel_params.to_string(),
            sandbox_path: sandbox_path.into(),
            vsock_socket_path: vsock_socket_path.into(),

            cfg: HypervisorConfig {
                boot_info: BootInfo {
                    kernel: String::new(),
                    image: image.to_string(),

                    ..Default::default()
                },

                ..hypervisor_cfg_with_image_and_kernel.clone()
            },

            ..Default::default()
        };

        let named_hypervisor_cfg_with_image_and_kernel_bad_memory = NamedHypervisorConfig {
            kernel_params: kernel_params.to_string(),
            sandbox_path: sandbox_path.into(),
            vsock_socket_path: vsock_socket_path.into(),

            cfg: HypervisorConfig {
                memory_info: MemoryInfo {
                    default_memory: 0,

                    ..Default::default()
                },

                ..hypervisor_cfg_with_image_and_kernel.clone()
            },

            ..Default::default()
        };

        let named_hypervisor_cfg_with_image_and_kernel_bad_vsock = NamedHypervisorConfig {
            kernel_params: kernel_params.to_string(),
            sandbox_path: sandbox_path.into(),
            vsock_socket_path: String::new(),

            cfg: hypervisor_cfg_with_image_and_kernel.clone(),

            ..Default::default()
        };

        let named_hypervisor_cfg_with_initrd = NamedHypervisorConfig {
            sandbox_path: sandbox_path.into(),
            vsock_socket_path: vsock_socket_path.into(),

            cfg: hypervisor_cfg_with_initrd,

            ..Default::default()
        };

        //------------------------------

        let tests = &[
            TestData {
                cfg: NamedHypervisorConfig::default(),
                result: Err(VmConfigError::EmptySandboxPath),
            },
            TestData {
                cfg: NamedHypervisorConfig {
                    vsock_socket_path: "vsock_socket_path".into(),

                    ..Default::default()
                },
                result: Err(VmConfigError::EmptySandboxPath),
            },
            TestData {
                cfg: NamedHypervisorConfig {
                    sandbox_path: "sandbox_path".into(),

                    ..Default::default()
                },
                result: Err(VmConfigError::CPUError(CpusConfigError::BootVCPUsTooSmall)),
            },
            TestData {
                cfg: NamedHypervisorConfig {
                    sandbox_path: "sandbox_path".into(),
                    vsock_socket_path: "vsock_socket_path".into(),
                    cfg: HypervisorConfig {
                        cpu_info: CpuInfo {
                            default_vcpus: 1.0,
                            default_maxvcpus: 1,

                            ..Default::default()
                        },
                        ..Default::default()
                    },

                    ..Default::default()
                },
                result: Err(VmConfigError::NoBootFile),
            },
            TestData {
                cfg: NamedHypervisorConfig {
                    sandbox_path: "sandbox_path".into(),
                    vsock_socket_path: "vsock_socket_path".into(),
                    cfg: HypervisorConfig {
                        boot_info: BootInfo {
                            initrd: "initrd".into(),
                            image: "image".into(),

                            ..Default::default()
                        },
                        cpu_info: CpuInfo {
                            default_vcpus: 1.0,
                            default_maxvcpus: 1,

                            ..Default::default()
                        },

                        ..Default::default()
                    },

                    ..Default::default()
                },
                result: Err(VmConfigError::MultipleBootFiles),
            },
            TestData {
                cfg: named_hypervisor_cfg_with_image_and_kernel_bad_cpu,
                result: Err(VmConfigError::CPUError(CpusConfigError::BootVCPUsTooSmall)),
            },
            TestData {
                cfg: named_hypervisor_cfg_with_image_and_kernel_bad_payload,
                result: Err(VmConfigError::PayloadError(PayloadConfigError::NoKernel)),
            },
            TestData {
                cfg: named_hypervisor_cfg_with_image_and_kernel_bad_memory,
                result: Err(VmConfigError::MemoryError(
                    MemoryConfigError::NoDefaultMemory,
                )),
            },
            TestData {
                cfg: named_hypervisor_cfg_with_image_and_kernel_bad_vsock,
                result: Err(VmConfigError::VsockError(
                    VsockConfigError::NoVsockSocketPath,
                )),
            },
            TestData {
                cfg: named_hypervisor_cfg_with_image_and_kernel,
                result: Ok(vmconfig_with_image_and_kernel),
            },
            TestData {
                cfg: named_hypervisor_cfg_with_initrd,
                result: Ok(vmconfig_with_initrd),
            },
        ];

        for (i, d) in tests.iter().enumerate() {
            let msg = format!("test[{}]: {:?}", i, d);

            let result = VmConfig::try_from(d.cfg.clone());

            if !d.cfg.cfg.boot_info.image.is_empty() {
                if let Ok(config) = &result {
                    // CLH v54.0 rejects boot disks without an explicit format.
                    let json = serde_json::to_value(config).unwrap();
                    assert_eq!(json["disks"][0]["image_type"], "Raw", "{}", msg);
                }
            }

            let msg = format!("{}: actual result: {:?}", msg, result);

            if std::env::var("DEBUG").is_ok() {
                eprintln!("DEBUG: {}", msg);
            }

            if let Err(expected_err) = &d.result {
                assert!(result.is_err(), "{}", msg);

                assert_eq!(&result.unwrap_err(), expected_err, "{}", msg);
                continue;
            }

            assert!(result.is_ok(), "{}", msg);
            assert_eq!(&result.unwrap(), d.result.as_ref().unwrap(), "{}", msg);
        }
    }

    #[test]
    fn test_checked_next_multiple() {
        #[derive(Debug)]
        struct TestData {
            value: u64,
            multiple: u64,
            result: Option<u64>,
        }

        let tests = &[
            TestData {
                value: 0,
                multiple: 0,
                result: Some(0),
            },
            TestData {
                value: 1,
                multiple: 8,
                result: Some(8),
            },
            TestData {
                value: 0,
                multiple: 1,
                result: Some(1),
            },
            TestData {
                value: 1,
                multiple: 0,
                result: Some(1),
            },
            TestData {
                value: 2,
                multiple: 8,
                result: Some(8),
            },
            TestData {
                value: 7,
                multiple: 8,
                result: Some(8),
            },
            TestData {
                value: 8,
                multiple: 8,
                result: Some(16),
            },
            TestData {
                value: 9,
                multiple: 8,
                result: Some(16),
            },
            // Test odd multiples
            TestData {
                value: 1,
                multiple: 3,
                result: Some(3),
            },
            TestData {
                value: 2,
                multiple: 3,
                result: Some(3),
            },
            TestData {
                value: 3,
                multiple: 3,
                result: Some(6),
            },
            // Test very large values
            TestData {
                value: u64::MAX - 2,
                multiple: 2,
                result: Some(18_446_744_073_709_551_614),
            },
            // Test values that are too big
            TestData {
                value: u64::MAX - 1,
                multiple: 2,
                result: None,
            },
            TestData {
                value: u64::MAX,
                multiple: 2,
                result: None,
            },
        ];

        for (i, d) in tests.iter().enumerate() {
            let msg = format!("test[{}]: {:?}", i, d);

            let result = checked_next_multiple_of(d.value, d.multiple);

            let msg = format!("{}: actual result: {:?}", msg, result);

            if std::env::var("DEBUG").is_ok() {
                eprintln!("DEBUG: {}", msg);
            }

            assert_eq!(result, d.result, "{}", msg);
        }
    }
}
