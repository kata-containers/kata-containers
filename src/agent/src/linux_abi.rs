// Copyright (c) 2019 Ant Financial
//
// SPDX-License-Identifier: Apache-2.0
//

use crate::pci;
use anyhow::{Context, Result};
use cfg_if::cfg_if;
use std::str::FromStr;
// Linux ABI related constants.

#[cfg(target_arch = "aarch64")]
use std::fs;

pub const SYSFS_DIR: &str = "/sys";
// The platform devices, relative to SYSFS_DIR. The PCI host bridge of a device
// tree is one of them.
#[cfg(target_arch = "aarch64")]
const PLATFORM_DEVICES_PATH: &str = "/devices/platform/";
#[cfg(any(
    all(target_arch = "powerpc64", target_endian = "little"),
    target_arch = "riscv64",
    target_arch = "s390x",
    target_arch = "x86_64",
    target_arch = "x86"
))]
// With NUMA, we need to make sure we use the correct root complex which is
// defined by the pxb-pcie driver.
pub fn create_pci_root_bus_path(root_complex: &str) -> String {
    format!("/devices/pci0000:{root_complex}")
}

/// Minimum guest PCI bus number used by pxb-pcie NUMA expander bridges in the
/// runtime (see `busNrSpacing` in createNUMAPCIeTopology).
const PXB_PCIE_ROOT_BUS_MIN: u8 = 0x20;

fn is_pxb_pcie_root_complex(segment: &str) -> bool {
    u8::from_str_radix(segment, 16)
        .map(|bus| bus >= PXB_PCIE_ROOT_BUS_MIN)
        .unwrap_or(false)
}

// Parses a device tree path into a (root_complex, PCI path) pair.
//
// Supports three formats:
//   - NUMA pxb-pcie path: "root_complex/bus/device" (e.g. "20/00/02") where
//     the first segment is a pxb-pcie guest bus number (>= 0x20) and the rest
//     form the PCI path under that root complex.
//   - Nested hot-plug path on pci0000:00: "parent/bridge/device" (e.g.
//     "02/00/01") used by OVMF Q35 networking; stays on root complex "00".
//   - Legacy path: "bus/device" (e.g. "00/02") which defaults to root complex
//     "00".
pub fn pcipath_from_dev_tree_path(dev_tree_path: &str) -> Result<(&str, pci::Path)> {
    let segments: Vec<&str> = dev_tree_path.split('/').collect();
    if segments.len() >= 3 && is_pxb_pcie_root_complex(segments[0]) {
        let root_complex = segments[0];
        let pci_part = &dev_tree_path[root_complex.len() + 1..];
        let pci_path = pci::Path::from_str(pci_part).with_context(|| {
            format!(
                "Failed to parse PCI path from NUMA path '{}'",
                dev_tree_path
            )
        })?;
        Ok((root_complex, pci_path))
    } else {
        let pci_path = pci::Path::from_str(dev_tree_path)
            .with_context(|| format!("Failed to parse PCI path from '{}'", dev_tree_path))?;
        Ok(("00", pci_path))
    }
}

#[cfg(target_arch = "aarch64")]
pub fn create_pci_root_bus_path(root_complex: &str) -> String {
    create_pci_root_bus_path_in(SYSFS_DIR, root_complex)
}

// Looks for the platform device that holds the PCI root bus of `root_complex`
// in the sysfs tree at `sysfs_root`. This is the host bridge that the kernel
// found in a device tree. The device has the name of its device tree node,
// which differs between hypervisors: "4010000000.pcie" on QEMU, "30000000.pci"
// on Cloud Hypervisor.
#[cfg(target_arch = "aarch64")]
fn find_device_tree_pci_root_bus_path(sysfs_root: &str, root_complex: &str) -> Option<String> {
    let entries = fs::read_dir(format!("{sysfs_root}{PLATFORM_DEVICES_PATH}")).ok()?;

    for entry in entries.flatten() {
        if let Some(dir_name) = entry.file_name().to_str() {
            let root_bus_path = format!("{PLATFORM_DEVICES_PATH}{dir_name}/pci0000:{root_complex}");
            if fs::metadata(format!("{sysfs_root}{root_bus_path}")).is_ok() {
                return Some(root_bus_path);
            }
        }
    }

    None
}

// Does the work of create_pci_root_bus_path() in the sysfs tree at `sysfs_root`
#[cfg(target_arch = "aarch64")]
fn create_pci_root_bus_path_in(sysfs_root: &str, root_complex: &str) -> String {
    let ret = format!("/devices/platform/4010000000.pcie/pci0000:{root_complex}");

    let acpi_root_bus_path = format!("/devices/pci0000:{root_complex}");
    let mut acpi_sysfs_dir = String::from(sysfs_root);
    let mut sysfs_dir = String::from(sysfs_root);
    let mut start_root_bus_path = String::from("/devices/platform/");
    let end_root_bus_path = format!("/pci0000:{root_complex}");

    // check if there is pci bus path for acpi
    acpi_sysfs_dir.push_str(&acpi_root_bus_path);
    if fs::metadata(&acpi_sysfs_dir).is_ok() {
        return acpi_root_bus_path;
    }

    // check if a host bridge of a device tree holds the pci bus
    if let Some(root_bus_path) = find_device_tree_pci_root_bus_path(sysfs_root, root_complex) {
        return root_bus_path;
    }

    sysfs_dir.push_str(&start_root_bus_path);
    let entries = match fs::read_dir(sysfs_dir) {
        Ok(e) => e,
        Err(_) => return ret,
    };
    for entry in entries {
        let pathname = match entry {
            Ok(p) => p.path(),
            Err(_) => return ret,
        };
        let dir_name = match pathname.file_name() {
            Some(p) => p.to_str(),
            None => return ret,
        };
        let dir_name = match dir_name {
            Some(p) => p,
            None => return ret,
        };
        let dir_name = String::from(dir_name);
        if dir_name.ends_with(".pcie") {
            start_root_bus_path.push_str(&dir_name);
            start_root_bus_path.push_str(&end_root_bus_path);
            return start_root_bus_path;
        }
    }

    ret
}

// Tells whether a root bus path from create_pci_root_bus_path() is below a
// host bridge from a device tree. The guest of such a root bus runs with ACPI
// off.
#[cfg(target_arch = "aarch64")]
pub fn is_device_tree_pci_root_bus(root_bus_path: &str) -> bool {
    root_bus_path.starts_with(PLATFORM_DEVICES_PATH)
}

cfg_if! {
    if #[cfg(target_arch = "s390x")] {
        pub const CCW_ROOT_BUS_PATH: &str = "/devices/css0";
        pub const AP_ROOT_BUS_PATH: &str = "/devices/ap";
        pub const AP_SCANS_PATH: &str = "/sys/bus/ap/scans";
        pub const Z9_CRYPT_DEV_PATH: &str = "/dev/z90crypt";
    }
}

// From https://www.kernel.org/doc/Documentation/acpi/namespace.txt
// The Linux kernel's core ACPI subsystem creates struct acpi_device
// objects for ACPI namespace objects representing devices, power resources
// processors, thermal zones. Those objects are exported to user space via
// sysfs as directories in the subtree under /sys/devices/LNXSYSTM:00
pub const ACPI_DEV_PATH: &str = "/devices/LNXSYSTM";

pub const SYSFS_CPU_PATH: &str = "/sys/devices/system/cpu";
pub const SYSFS_CPU_ONLINE_PATH: &str = "/sys/devices/system/cpu/online";

pub const SYSFS_MEMORY_BLOCK_SIZE_PATH: &str = "/sys/devices/system/memory/block_size_bytes";
pub const SYSFS_MEMORY_HOTPLUG_PROBE_PATH: &str = "/sys/devices/system/memory/probe";
pub const SYSFS_MEMORY_ONLINE_PATH: &str = "/sys/devices/system/memory";

pub const SYSFS_SCSI_HOST_PATH: &str = "/sys/class/scsi_host";
pub const SYSFS_NET_PATH: &str = "/sys/class/net";

pub const SYSFS_BUS_PCI_PATH: &str = "/sys/bus/pci";
// Relative to SYSFS_DIR, like the path from create_pci_root_bus_path()
#[cfg(target_arch = "aarch64")]
pub const PCI_BUS_RESCAN_PATH: &str = "/bus/pci/rescan";
// The PCI devices of each bus, relative to SYSFS_DIR
#[cfg(target_arch = "aarch64")]
pub const PCI_BUS_DEVICES_PATH: &str = "/bus/pci/devices";

pub const SYSFS_CGROUPPATH: &str = "/sys/fs/cgroup";
pub const SYSFS_ONLINE_FILE: &str = "online";

pub const PROC_MOUNTSTATS: &str = "/proc/self/mountstats";
pub const PROC_CGROUPS: &str = "/proc/cgroups";

pub const SYSTEM_DEV_PATH: &str = "/dev";

// Linux UEvent related consts.
pub const U_EVENT_ACTION: &str = "ACTION";
pub const U_EVENT_ACTION_ADD: &str = "add";
pub const U_EVENT_ACTION_REMOVE: &str = "remove";
pub const U_EVENT_DEV_PATH: &str = "DEVPATH";
pub const U_EVENT_SUB_SYSTEM: &str = "SUBSYSTEM";
pub const U_EVENT_SEQ_NUM: &str = "SEQNUM";
pub const U_EVENT_DEV_NAME: &str = "DEVNAME";
pub const U_EVENT_INTERFACE: &str = "INTERFACE";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_pcipath_from_dev_tree_path_legacy() {
        let (root, path) = pcipath_from_dev_tree_path("02/01").unwrap();
        assert_eq!(root, "00");
        assert_eq!(path.len(), 2);
        assert_eq!(path[0].slot(), 0x02);
        assert_eq!(path[1].slot(), 0x01);
    }

    #[test]
    fn test_pcipath_from_dev_tree_path_nested_ovmf() {
        let (root, path) = pcipath_from_dev_tree_path("02/00/01").unwrap();
        assert_eq!(root, "00");
        assert_eq!(path.len(), 3);
        assert_eq!(path[0].slot(), 0x02);
        assert_eq!(path[1].slot(), 0x00);
        assert_eq!(path[2].slot(), 0x01);
    }

    #[test]
    fn test_pcipath_from_dev_tree_path_numa_pxb() {
        let (root, path) = pcipath_from_dev_tree_path("20/00/02").unwrap();
        assert_eq!(root, "20");
        assert_eq!(path.len(), 2);
        assert_eq!(path[0].slot(), 0x00);
        assert_eq!(path[1].slot(), 0x02);
    }

    #[cfg(target_arch = "aarch64")]
    #[test]
    fn test_is_device_tree_pci_root_bus() {
        // Root bus of a host bridge from ACPI
        assert!(!is_device_tree_pci_root_bus("/devices/pci0000:00"));
        assert!(!is_device_tree_pci_root_bus("/devices/pci0000:20"));

        // Root bus of a host bridge from a device tree
        assert!(is_device_tree_pci_root_bus(
            "/devices/platform/4010000000.pcie/pci0000:00"
        ));
        assert!(is_device_tree_pci_root_bus(
            "/devices/platform/30000000.pci/pci0000:00"
        ));
    }

    // Creates a mock /sys with the given directories
    #[cfg(target_arch = "aarch64")]
    fn mock_sysfs(dirs: &[&str]) -> tempfile::TempDir {
        let sysfs = tempfile::tempdir().expect("failed to create tmpdir");
        for dir in dirs {
            fs::create_dir_all(sysfs.path().join(dir)).unwrap();
        }
        sysfs
    }

    #[cfg(target_arch = "aarch64")]
    #[test]
    fn test_create_pci_root_bus_path_acpi() {
        // The root bus from ACPI wins over a host bridge of a device tree
        let sysfs = mock_sysfs(&[
            "devices/pci0000:00",
            "devices/pci0000:20",
            "devices/platform/4010000000.pcie/pci0000:00",
        ]);
        let sysfs = sysfs.path().to_str().unwrap();

        assert_eq!(
            create_pci_root_bus_path_in(sysfs, "00"),
            "/devices/pci0000:00"
        );
        assert_eq!(
            create_pci_root_bus_path_in(sysfs, "20"),
            "/devices/pci0000:20"
        );
    }

    #[cfg(target_arch = "aarch64")]
    #[test]
    fn test_create_pci_root_bus_path_device_tree_qemu() {
        let sysfs = mock_sysfs(&[
            "devices/platform/9000000.pl011",
            "devices/platform/4010000000.pcie/pci0000:00",
        ]);
        let sysfs = sysfs.path().to_str().unwrap();

        assert_eq!(
            create_pci_root_bus_path_in(sysfs, "00"),
            "/devices/platform/4010000000.pcie/pci0000:00"
        );
        // No root bus for this root complex: the ".pcie" device is taken
        assert_eq!(
            create_pci_root_bus_path_in(sysfs, "20"),
            "/devices/platform/4010000000.pcie/pci0000:20"
        );
    }

    #[cfg(target_arch = "aarch64")]
    #[test]
    fn test_create_pci_root_bus_path_device_tree_cloud_hypervisor() {
        // One host bridge for each PCI segment, the first one holds pci0000:00
        let sysfs = mock_sysfs(&[
            "devices/platform/9010000.rtc",
            "devices/platform/30100000.pci/pci0001:00",
            "devices/platform/30000000.pci/pci0000:00",
        ]);
        let sysfs = sysfs.path().to_str().unwrap();

        assert_eq!(
            create_pci_root_bus_path_in(sysfs, "00"),
            "/devices/platform/30000000.pci/pci0000:00"
        );
    }

    #[cfg(target_arch = "aarch64")]
    #[test]
    fn test_create_pci_root_bus_path_no_root_bus() {
        let qemu_virt_root_bus = "/devices/platform/4010000000.pcie/pci0000:00";

        // Platform devices, but none of them holds a PCI root bus
        let sysfs = mock_sysfs(&[
            "devices/platform/9000000.pl011",
            "devices/platform/30000000.pci",
        ]);
        assert_eq!(
            create_pci_root_bus_path_in(sysfs.path().to_str().unwrap(), "00"),
            qemu_virt_root_bus
        );

        // A ".pcie" device is taken even if it holds no root bus
        let sysfs = mock_sysfs(&[
            "devices/platform/9000000.pl011",
            "devices/platform/3f000000.pcie",
        ]);
        assert_eq!(
            create_pci_root_bus_path_in(sysfs.path().to_str().unwrap(), "00"),
            "/devices/platform/3f000000.pcie/pci0000:00"
        );

        // No platform device at all
        let sysfs = mock_sysfs(&["devices"]);
        assert_eq!(
            create_pci_root_bus_path_in(sysfs.path().to_str().unwrap(), "00"),
            qemu_virt_root_bus
        );
    }
}
