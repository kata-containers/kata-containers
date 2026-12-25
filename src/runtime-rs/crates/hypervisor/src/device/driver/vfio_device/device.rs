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
    VfioDevice, VfioDeviceType,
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

    /// Options passed to the vfio-pci handler in kata-agent, one
    /// "<host BDF>=<guest PCI path>" entry per assigned function. Only set by
    /// hypervisors that place VFIO devices themselves, which must then map
    /// every function of the device; see agent_options().
    pub device_options: Vec<String>,

    /// Indicates if the host device has been allocated to a specific guest
    pub is_allocated: bool,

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
        Ok(Self {
            device_id,
            device,
            config: base.clone(),
            device_options: Vec::new(),
            is_allocated: false,
            attach_count: 0,
        })
    }

    /// Returns the options for the vfio-pci handler in kata-agent: the
    /// hypervisor-provided device_options or, when there are none, the primary
    /// function mapped to its guest PCI path.
    pub fn agent_options(&self) -> Result<Vec<String>> {
        if !self.device_options.is_empty() {
            return Ok(self.device_options.clone());
        }

        let guest_pci_path = self
            .config
            .guest_pci_path
            .as_ref()
            .context("VFIO device has no guest PCI path assigned")?;
        Ok(vec![format!(
            "{}={}",
            self.device.primary.addr, guest_pci_path
        )])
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

    /// Registers the device in runtime-rs's shared PCIe topology, unless it is
    /// an AP device, which has no PCIe topology, or the hypervisor places VFIO
    /// devices itself, as OpenVMM does. Then hands it to the hypervisor,
    /// releasing the registration if that fails.
    async fn add_to_hypervisor(
        &mut self,
        pcie_topo: &mut Option<&mut PCIeTopology>,
        h: &dyn Hypervisor,
    ) -> Result<()> {
        let is_ap = self
            .with(|d| d.device.device_type == VfioDeviceType::MediatedAp)
            .await;
        if is_ap || h.capabilities().await?.is_vfio_placement_supported() {
            h.add_device(DeviceType::VfioModern(self.arc())).await?;
            return Ok(());
        }

        let topo = pcie_topo
            .as_deref_mut()
            .context("VFIO device requires a PCIe topology but none was provided")?;
        self.register(topo).await?;
        if let Err(e) = h.add_device(DeviceType::VfioModern(self.arc())).await {
            self.unregister(topo).await?;
            return Err(e);
        }

        Ok(())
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

        if let Err(e) = self.add_to_hypervisor(pcie_topo, h).await {
            error!(sl!(), "failed to attach vfio device: {:?}", e);
            self.decrease_attach_count().await?;
            return Err(e);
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
        // Only release a topology reservation that attach made: capabilities
        // can change after attach.
        let uses_pcie_topology = self.with(|d| d.is_allocated).await;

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

        if uses_pcie_topology {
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
        })
        .await;

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::qemu::Qemu;
    use crate::remote::Remote;
    use crate::vfio_device::core::{BdfAddress, DeviceAddress};
    use std::convert::TryFrom;

    fn test_handle() -> VfioDeviceModernHandle {
        VfioDeviceModernHandle {
            inner: Arc::new(Mutex::new(VfioDeviceModern {
                device_id: "vfio-test".to_string(),
                ..Default::default()
            })),
        }
    }

    #[tokio::test]
    async fn generic_attach_without_topology_rolls_back_reference() {
        let mut handle = test_handle();
        let mut topology = None;

        let error = handle
            .attach(&mut topology, &Qemu::new())
            .await
            .unwrap_err();

        assert!(error.to_string().contains("requires a PCIe topology"));
        assert_eq!(handle.attach_count().await, 0);
        assert!(!handle.with(|device| device.is_allocated).await);
    }

    #[tokio::test]
    async fn detach_only_unregisters_devices_that_attach_registered() {
        for registered in [false, true] {
            let mut handle = test_handle();
            handle
                .with_mut(|device| {
                    device.attach_count = 1;
                    device.is_allocated = registered;
                    device.config.guest_pci_path = PciPath::try_from("08/00").ok();
                })
                .await;
            let mut topology = PCIeTopology::default();

            handle
                .detach(&mut Some(&mut topology), &Remote::new())
                .await
                .unwrap();

            assert_eq!(handle.attach_count().await, 0);
            assert!(!handle.with(|device| device.is_allocated).await);
            let guest_pci_path = handle
                .with(|device| device.config.guest_pci_path.clone())
                .await;
            assert_eq!(guest_pci_path.is_none(), registered);
        }
    }

    #[test]
    fn agent_options_default_to_the_primary_function() {
        let mut device = VfioDeviceModern::default();
        assert!(device.agent_options().is_err());

        device.device.primary.addr = DeviceAddress::Pci(BdfAddress::new(0, 3, 0, 0));
        device.config.guest_pci_path = PciPath::try_from("09/00").ok();
        assert_eq!(device.agent_options().unwrap(), ["0000:03:00.0=09/00"]);
    }

    #[test]
    fn agent_options_prefer_hypervisor_provided_options() {
        let device = VfioDeviceModern {
            device_options: vec![
                "0000:02:00.0=08/00".to_string(),
                "0000:02:00.1=08/01".to_string(),
            ],
            ..Default::default()
        };
        assert_eq!(device.agent_options().unwrap(), device.device_options);
    }
}
