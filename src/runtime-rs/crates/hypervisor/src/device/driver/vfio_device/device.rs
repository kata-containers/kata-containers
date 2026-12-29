// Copyright (c) 2026 Ant Group
//
// SPDX-License-Identifier: Apache-2.0
//

use anyhow::{Context, Result};
use async_trait::async_trait;
use std::path::PathBuf;
use std::sync::Arc;
use tokio::sync::Mutex;

use crate::device::pci_path::PciPath;
use crate::device::topology::{PCIePort, PCIeTopology};
use crate::device::util::{do_decrease_count, do_increase_count};
use crate::device::{Device, DeviceType, PCIeDevice};
use crate::vfio_device::core::{
    discover_vfio_ap_device, discover_vfio_device, discover_vfio_group_device, is_vfio_ap_device,
    DeviceAddress, VfioDevice, VfioDeviceType,
};
use crate::Hypervisor;

/// Identifies a specific port on a PCI bus: (bus_name, bus_slot, port_id)
/// bus_name = rp<port_id>
pub type BusPortId = (String, u32, u32);

#[derive(Debug, Default, Clone)]
pub struct VfioDeviceBase {
    /// Host device path: /dev/vfio/N (legacy) or /dev/vfio/devices/vfioN (IOMMUFD cdev)
    pub host_path: String,

    /// Primary PCI Bus-Device-Function (BDF) address
    pub host_bdf: String,

    /// All BDFs belonging to the same logical device or IOMMU group
    pub host_bdfs: Vec<String>,

    /// The bus and port ID to which the device is attached (e.g., ("pci.1", 2))
    pub bus_port_id: BusPortId,

    /// Specifies the PCIe port type (e.g., Root Port, Downstream Port)
    pub port: PCIePort,

    /// Character device node for the IOMMU group (/dev/vfio/X); for IOMMUFD-only
    /// devices (including VFIO-AP) this is the cdev (/dev/vfio/devices/vfioX)
    pub iommu_group_devnode: PathBuf,

    /// Character device node for the specific VFIO device (/dev/vfio/devices/vfioX)
    pub iommu_device_node: Option<PathBuf>,

    /// The guest-side PCI path representing the device's BDF address in the VM
    pub guest_pci_path: Option<PciPath>,

    /// Device classification: "block" or "char"
    pub dev_type: String,

    /// Underlying bus architecture: "pci" or "ccw"
    pub bus_type: String,

    /// Represents the device's path as it appears inside the VM guest,
    /// independent of the host container's mount namespace.
    /// format: Option<(device_index, path_name)>
    pub virt_path: Option<(u64, String)>,

    /// Prefix used for host device identification. Examples:
    /// - Physical Endpoint: "physical_nic_"
    /// - Mediated Device:  "vfio_mdev_"
    /// - PCI Passthrough:  "vfio_device_"
    /// - VFIO Volume:     "vfio_vol_"
    /// - VFIO NVMe:       "vfio_nvme_"
    pub hostdev_prefix: String,

    /// APQNs assigned to this device (s390x VFIO-AP only).
    /// Each entry is a string like "0a.0001" read from the mdev matrix sysfs file.
    /// Empty for all non-AP device types.
    pub ap_devices: Vec<String>,
}

#[derive(Debug, Default, Clone)]
pub struct VfioDeviceModern {
    pub device_id: String,
    pub device: VfioDevice,
    pub config: VfioDeviceBase,

    /// Configuration options passed to the vfio-pci handler in kata-agent
    pub device_options: Vec<String>,

    /// Indicates if the host device has been allocated to a specific guest
    pub is_allocated: bool,

    /// Whether this device was registered as a sandbox-level cold-plug device
    /// before the VM started.
    pub is_cold_plugged: bool,

    /// Reference count for active attachments
    pub attach_count: u64,
}

/// Path used for [`discover_vfio_group_device`] when `iommu_device_node` is unset.
/// CDI cold-plug often only fills `host_path`; `iommu_group_devnode` may still be empty until
/// device_manager copies `host_path` — treat those as the same node.
fn vfio_modern_group_discovery_path(base: &VfioDeviceBase) -> PathBuf {
    if !base.iommu_group_devnode.as_os_str().is_empty() {
        base.iommu_group_devnode.clone()
    } else {
        PathBuf::from(base.host_path.trim())
    }
}

impl VfioDeviceModern {
    /// Returns the guest PCI path assignments for the PCI functions actually
    /// attached to the hypervisor, as `(host_bdf, Option<guest_pci_path>)`.
    pub fn guest_pci_path_assignments(&self) -> Vec<(String, Option<String>)> {
        let parsed: Vec<(String, Option<String>)> = self
            .device_options
            .iter()
            .filter_map(|option| {
                option
                    .split_once('=')
                    .map(|(bdf, path)| (bdf.to_string(), Some(path.to_string())))
            })
            .collect();
        if !parsed.is_empty() {
            return parsed;
        }

        if self.config.host_bdf.is_empty() {
            return Vec::new();
        }
        vec![(
            self.config.host_bdf.clone(),
            self.config.guest_pci_path.as_ref().map(ToString::to_string),
        )]
    }

    /// Record the guest PCI slot assigned to the primary PCI function.
    pub fn set_primary_guest_pci_path(&mut self, path: PciPath) {
        self.device_options = vec![format!("{}={}", self.device.primary.addr, path)];
        self.config.guest_pci_path = Some(path);
    }

    pub fn new(device_id: String, base: &VfioDeviceBase) -> Result<Self> {
        let group_path = vfio_modern_group_discovery_path(base);

        // s390x VFIO-AP: mediated AP devices have no PCI BDF; discover them separately.
        // The AP node is either the legacy group (`/dev/vfio/N`) or an IOMMUFD cdev
        // (`/dev/vfio/devices/vfioN`), which may come from `iommu_device_node`.
        let ap_path = base
            .iommu_device_node
            .iter()
            .chain(std::iter::once(&group_path))
            .find(|p| is_vfio_ap_device(p));
        if let Some(ap_path) = ap_path {
            let device = discover_vfio_ap_device(ap_path)?;
            let mut config = base.clone();
            config.ap_devices = device.ap_devices.clone();
            return Ok(Self {
                device_id,
                device,
                config,
                device_options: Vec::new(),
                is_allocated: false,
                is_cold_plugged: false,
                attach_count: 0,
            });
        }

        // PCI / iommufd path: use the iommu_device_node cdev when available, otherwise
        // fall back to group-device discovery.
        let device = if let Some(ref node) = base.iommu_device_node {
            if !node.as_os_str().is_empty() {
                discover_vfio_device(node)?
            } else {
                discover_vfio_group_device(group_path)?
            }
        } else {
            discover_vfio_group_device(group_path)?
        };

        // Record the host BDF(s) so callers can recognise the same physical
        // device regardless of which node named it (legacy `/dev/vfio/N`
        // group node or its IOMMUFD cdev).
        let mut config = base.clone();
        let pci_bdf = |addr: &DeviceAddress| match addr {
            DeviceAddress::Pci(bdf) => Some(bdf.to_string()),
            DeviceAddress::Ccw(_) | DeviceAddress::Mmio(_) | DeviceAddress::MdevUuid(_) => None,
        };
        if let Some(host_bdf) = pci_bdf(&device.primary.addr) {
            config.host_bdfs = device
                .devices
                .iter()
                .filter_map(|dev| pci_bdf(&dev.addr))
                .collect();
            if config.host_bdfs.is_empty() {
                config.host_bdfs.push(host_bdf.clone());
            }
            config.host_bdf = host_bdf;
        }

        Ok(Self {
            device_id,
            device,
            config,
            device_options: Vec::new(),
            is_allocated: false,
            is_cold_plugged: false,
            attach_count: 0,
        })
    }
}

/// Thread-safe handle for managing modern VFIO devices using asynchronous locking.
#[derive(Clone, Debug)]
pub struct VfioDeviceModernHandle {
    pub inner: Arc<Mutex<VfioDeviceModern>>,
}

impl VfioDeviceModernHandle {
    pub fn new(device_id: String, base: &VfioDeviceBase) -> Result<Self> {
        let vfio_device = VfioDeviceModern::new(device_id, base)?;
        Ok(Self {
            inner: Arc::new(Mutex::new(vfio_device)),
        })
    }

    pub fn arc(&self) -> Arc<Mutex<VfioDeviceModern>> {
        self.inner.clone()
    }

    /// Scoped read access: Executes a closure within the device lock.
    pub async fn with<R>(&self, f: impl FnOnce(&VfioDeviceModern) -> R) -> R {
        let guard = self.inner.lock().await;
        f(&guard)
    }

    /// Scoped write access: Executes a mutating closure within the device lock.
    pub async fn with_mut<R>(&self, f: impl FnOnce(&mut VfioDeviceModern) -> R) -> R {
        let mut guard = self.inner.lock().await;
        f(&mut guard)
    }

    pub async fn device_id(&self) -> String {
        self.inner.lock().await.device_id.clone()
    }

    pub async fn vfio_config(&self) -> VfioDeviceBase {
        self.inner.lock().await.config.clone()
    }

    pub async fn vfio_device(&self) -> VfioDevice {
        self.inner.lock().await.device.clone()
    }

    pub async fn attach_count(&self) -> u64 {
        self.inner.lock().await.attach_count
    }

    pub async fn set_allocated(&self, allocated: bool) {
        self.inner.lock().await.is_allocated = allocated;
    }

    pub async fn update_config(&self, cfg: VfioDeviceBase) {
        self.inner.lock().await.config = cfg;
    }
}

#[async_trait]
impl Device for VfioDeviceModernHandle {
    /// Attaches the VFIO device to the hypervisor and registers it in the PCIe topology.
    async fn attach(
        &mut self,
        pcie_topo: &mut Option<&mut PCIeTopology>,
        h: &dyn Hypervisor,
    ) -> Result<()> {
        // Check if device is already attached
        if self
            .increase_attach_count()
            .await
            .context("failed to increase attach count")?
        {
            warn!(
                sl!(),
                "The device {:?} is already attached; multi-attach is not allowed.",
                self.device_id().await
            );
            return Ok(());
        }

        let is_ap = self
            .with(|d| d.device.device_type == VfioDeviceType::MediatedAp)
            .await;

        // Attach directly to the flat PCI root bus (no root/switch port) when
        // the hypervisor exposes one and the selected topology is NoPort.
        // QEMU/CH rely on root/switch ports and keep the default capability.
        let flat_root = !is_ap
            && h.supports_flat_pci_root()
            && pcie_topo
                .as_deref()
                .and_then(|t| t.get_pcie_port())
                .map(|(p, _)| p == PCIePort::NoPort)
                .unwrap_or(true);

        if is_ap {
            // AP devices have no PCIe topology; call the hypervisor directly.
            if let Err(e) = h.add_device(DeviceType::VfioModern(self.arc())).await {
                error!(sl!(), "failed to attach vfio-ap device: {:?}", e);
                self.decrease_attach_count().await?;
                return Err(e);
            }
        } else if flat_root {
            // The hypervisor exposes a flat PCI root bus (e.g. Dragonball) and
            // registers pass-through devices directly on it. No root/switch
            // port needs to be reserved, so skip topology registration. The
            // guest PCI slot is assigned by the VMM at boot (cold-plug) and
            // read back afterwards.
            if let Err(e) = h.add_device(DeviceType::VfioModern(self.arc())).await {
                error!(sl!(), "failed to attach vfio device: {:?}", e);
                self.decrease_attach_count().await?;
                return Err(e);
            }
        } else {
            // PCI devices must be registered in the topology first.
            let topo = pcie_topo.as_deref_mut().ok_or_else(|| {
                anyhow::anyhow!("VFIO device requires a PCIe topology but none was provided")
            })?;
            self.register(topo).await?;
            if let Err(e) = h.add_device(DeviceType::VfioModern(self.arc())).await {
                error!(sl!(), "failed to attach vfio device: {:?}", e);
                self.decrease_attach_count().await?;
                self.unregister(topo).await?;
                return Err(e);
            }
        }

        info!(
            sl!(),
            "vfio device {:?} attached successfully",
            self.device_id().await
        );
        Ok(())
    }

    /// Detaches the VFIO device from the hypervisor and releases topology resources.
    async fn detach(
        &mut self,
        pcie_topo: &mut Option<&mut PCIeTopology>,
        h: &dyn Hypervisor,
    ) -> Result<Option<u64>> {
        // Only proceed with detachment if reference count reaches zero
        if self
            .decrease_attach_count()
            .await
            .context("failed to decrease attach count")?
        {
            return Ok(None);
        }

        if let Err(e) = h
            .remove_device(DeviceType::VfioModern(self.inner.clone()))
            .await
        {
            // Rollback: increment count if hypervisor fails to remove the device
            self.increase_attach_count().await?;
            return Err(e);
        }

        // Retrieve device index if a virtual path exists
        let virt = self.with(|d| d.config.virt_path.clone()).await;
        let device_index = virt.map(|(idx, _)| idx);

        // AP devices have no PCIe topology to unregister from.
        let is_ap = self
            .with(|d| d.device.device_type == VfioDeviceType::MediatedAp)
            .await;
        if !is_ap {
            if let Some(topo) = pcie_topo {
                self.unregister(topo).await?;
            }
        }

        Ok(device_index)
    }

    async fn update(&mut self, _h: &dyn Hypervisor) -> Result<()> {
        // Updates are typically not required for VFIO passthrough devices
        Ok(())
    }

    async fn increase_attach_count(&mut self) -> Result<bool> {
        let mut guard = self.inner.lock().await;
        do_increase_count(&mut guard.attach_count)
    }

    async fn decrease_attach_count(&mut self) -> Result<bool> {
        let mut guard = self.inner.lock().await;
        do_decrease_count(&mut guard.attach_count)
    }

    async fn get_device_info(&self) -> DeviceType {
        DeviceType::VfioModern(self.arc())
    }
}

#[async_trait]
impl PCIeDevice for VfioDeviceModernHandle {
    /// Reserves a bus and port in the PCIe topology for this device.
    async fn register(&mut self, topo: &mut PCIeTopology) -> Result<()> {
        // AP devices have no PCIe topology.
        if self
            .with(|d| d.device.device_type == VfioDeviceType::MediatedAp)
            .await
        {
            return Ok(());
        }

        let device_id = self.device_id().await;
        let configured_port = self.with(|d| d.config.port).await;
        // Legacy Vfio selected the active topology mode at registration time.
        let port_type = if configured_port == PCIePort::NoPort {
            topo.get_pcie_port()
                .map(|(port, _)| port)
                .unwrap_or(PCIePort::NoPort)
        } else {
            configured_port
        };

        // Reserve the bus based on the specified port type
        let bus_port_id = match topo.reserve_bus_for_device(&device_id, port_type)? {
            Some(id) => id,
            None => return Err(anyhow::anyhow!("can not get bus port")),
        };

        self.with_mut(|d| {
            d.config.bus_port_id = bus_port_id;
            d.is_allocated = true;
        })
        .await;

        Ok(())
    }

    /// Releases the reserved PCIe resources and resets attachment state.
    async fn unregister(&mut self, topo: &mut PCIeTopology) -> Result<()> {
        // AP devices have no PCIe topology.
        if self
            .with(|d| d.device.device_type == VfioDeviceType::MediatedAp)
            .await
        {
            return Ok(());
        }

        let device_id = self.device_id().await;
        topo.release_bus_for_device(&device_id)?;

        self.with_mut(|d| {
            d.is_allocated = false;
            d.config.bus_port_id.0.clear();
            d.config.guest_pci_path = None;
            d.device_options.clear();
        })
        .await;

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::convert::TryFrom;

    #[test]
    fn test_guest_pci_path_assignments_uses_per_function_options() {
        let mut device = VfioDeviceModern::default();
        device.config.host_bdf = "0000:01:00.0".to_string();
        device.config.host_bdfs = vec!["0000:01:00.0".to_string(), "0000:01:00.1".to_string()];
        device.config.guest_pci_path = Some(PciPath::try_from("05").unwrap());
        device.device_options = vec![
            "0000:01:00.0=05/00.0".to_string(),
            "0000:01:00.1=05/00.1".to_string(),
        ];

        assert_eq!(
            device.guest_pci_path_assignments(),
            vec![
                ("0000:01:00.0".to_string(), Some("05/00.0".to_string())),
                ("0000:01:00.1".to_string(), Some("05/00.1".to_string())),
            ]
        );
    }

    #[test]
    fn test_guest_pci_path_assignments_falls_back_to_primary_only() {
        let mut device = VfioDeviceModern::default();
        device.config.host_bdf = "0000:01:00.0".to_string();
        device.config.host_bdfs = vec!["0000:01:00.0".to_string(), "0000:01:00.1".to_string()];
        device.config.guest_pci_path = Some(PciPath::try_from("05").unwrap());

        assert_eq!(
            device.guest_pci_path_assignments(),
            vec![("0000:01:00.0".to_string(), Some("05".to_string()))]
        );
    }

    #[test]
    fn test_set_primary_guest_pci_path_records_agent_option() {
        let mut device = VfioDeviceModern::default();
        device.device.primary.addr = DeviceAddress::Pci(Default::default());
        let path = PciPath::try_from(5u32).unwrap();

        device.set_primary_guest_pci_path(path.clone());

        assert_eq!(device.config.guest_pci_path, Some(path));
        assert_eq!(device.device_options, vec!["0000:00:00.0=05".to_string()]);
    }
}
