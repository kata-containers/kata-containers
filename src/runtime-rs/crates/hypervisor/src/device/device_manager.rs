// Copyright (c) 2019-2023 Alibaba Cloud
// Copyright (c) 2019-2023 Ant Group
//
// SPDX-License-Identifier: Apache-2.0
//

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::Arc,
};

use anyhow::{anyhow, bail, Context, Result};
use kata_sys_util::rand::RandomBytes;
use kata_types::config::hypervisor::{
    BlockDeviceInfo, SharedFsInfo, TopologyConfigInfo, VIRTIO_SCSI,
};
use tokio::sync::{Mutex, RwLock};

use crate::{
    vfio_device::{VfioDeviceModernHandle, VfioDeviceType},
    vhost_user_blk::VhostUserBlkDevice,
    BlockConfigModern, BlockDeviceModernHandle, HybridVsockDevice, Hypervisor, NetworkDevice,
    PCIePortDevice, ProtectionDevice, ShareFsDevice, VhostUserConfig, VhostUserNetDevice,
    VsockDevice, KATA_BLK_DEV_TYPE, KATA_CCW_DEV_TYPE, KATA_MMIO_BLK_DEV_TYPE,
    KATA_NVDIMM_DEV_TYPE, KATA_SCSI_DEV_TYPE, VIRTIO_BLOCK_CCW, VIRTIO_BLOCK_MMIO,
    VIRTIO_BLOCK_PCI, VIRTIO_PMEM,
};

use super::{
    topology::PCIeTopology,
    util::{get_host_path, get_virt_drive_name, DEVICE_TYPE_BLOCK},
    Device, DeviceConfig, DeviceType,
};

pub type ArcMutexDevice = Arc<Mutex<dyn Device>>;

macro_rules! declare_index {
    ($self:ident, $index:ident, $released_index:ident) => {{
        let current_index = if let Some(index) = $self.$released_index.pop() {
            index
        } else {
            $self.$index
        };
        $self.$index += 1;
        Ok(current_index)
    }};
}

macro_rules! release_index {
    ($self:ident, $index:ident, $released_index:ident) => {{
        $self.$released_index.push($index);
        $self.$released_index.sort_by(|a, b| b.cmp(a));
    }};
}

/// block_index and released_block_index are used to search an available block index
/// in Sandbox.
/// pmem_index and released_pmem_index are used to search an available pmem index
/// in Sandbox.
///
/// @pmem_index generally default is 0 for <pmem0>;
/// @block_index generally default is 0 for <vda>;
/// @released_pmem_index for pmem devices removed and indexes will released at the same time.
/// @released_block_index for blk devices removed and indexes will released at the same time.
#[derive(Clone, Debug, Default)]
struct SharedInfo {
    pmem_index: u64,
    block_index: u64,
    released_pmem_index: Vec<u64>,
    released_block_index: Vec<u64>,
}

impl SharedInfo {
    async fn new() -> Self {
        SharedInfo {
            pmem_index: 0,
            block_index: 0,
            released_pmem_index: vec![],
            released_block_index: vec![],
        }
    }

    fn declare_device_index(&mut self, is_pmem: bool) -> Result<u64> {
        if is_pmem {
            declare_index!(self, pmem_index, released_pmem_index)
        } else {
            declare_index!(self, block_index, released_block_index)
        }
    }

    fn release_device_index(&mut self, index: u64, is_pmem: bool) {
        if is_pmem {
            release_index!(self, index, released_pmem_index);
        } else {
            release_index!(self, index, released_block_index);
        }
    }
}

// Device manager will manage the lifecycle of sandbox device
#[derive(Debug)]
pub struct DeviceManager {
    devices: HashMap<String, ArcMutexDevice>,
    hypervisor: Arc<dyn Hypervisor>,
    shared_info: SharedInfo,
    pcie_topology: Option<PCIeTopology>,
}

impl DeviceManager {
    pub async fn new(
        hypervisor: Arc<dyn Hypervisor>,
        topo_config: Option<&TopologyConfigInfo>,
    ) -> Result<Self> {
        let devices = HashMap::<String, ArcMutexDevice>::new();
        Ok(DeviceManager {
            devices,
            hypervisor,
            shared_info: SharedInfo::new().await,
            pcie_topology: PCIeTopology::new(topo_config),
        })
    }

    pub fn get_pcie_topology(&self) -> Option<PCIeTopology> {
        self.pcie_topology.clone()
    }

    /// Resolve the requested queue pairs before creating the NIC and its TAP.
    pub async fn network_queue_pairs(&self, requested: usize) -> usize {
        let pairs = requested.clamp(1, self.hypervisor.network_queue_limit().await);
        if pairs < requested {
            info!(
                sl!(),
                "Reducing network queue pairs from {requested} to {pairs}"
            );
        }
        pairs
    }

    async fn get_block_device_info(&self) -> BlockDeviceInfo {
        self.hypervisor.hypervisor_config().await.blockdev_info
    }

    async fn get_shared_fs_info(&self) -> SharedFsInfo {
        self.hypervisor.hypervisor_config().await.shared_fs
    }

    async fn try_add_device(&mut self, device_id: &str) -> Result<()> {
        // find the device
        let device = self
            .devices
            .get(device_id)
            .context("failed to find device")?;

        let mut device_guard = device.lock().await;
        // attach device
        let result = device_guard
            .attach(&mut self.pcie_topology.as_mut(), self.hypervisor.as_ref())
            .await;
        // handle attach error
        if let Err(e) = result {
            match device_guard.get_device_info().await {
                DeviceType::VfioModern(device) => {
                    let config = &device.lock().await.config;
                    if config.dev_type == DEVICE_TYPE_BLOCK {
                        if let Some((index, _)) = config.virt_path.as_ref() {
                            self.shared_info.release_device_index(*index, false);
                        }
                    }
                }
                DeviceType::VhostUserBlk(device) => {
                    self.shared_info
                        .release_device_index(device.config.index, false);
                }
                DeviceType::BlockModern(device) => {
                    let (index, is_pmem) = {
                        let cfg = &device.lock().await.config;
                        (cfg.index, cfg.driver_option == *KATA_NVDIMM_DEV_TYPE)
                    };
                    self.shared_info.release_device_index(index, is_pmem);
                }
                _ => {
                    debug!(sl!(), "no need to do release device index.");
                }
            }

            drop(device_guard);
            self.devices.remove(device_id);

            return Err(e);
        }

        Ok(())
    }

    pub async fn try_remove_device(&mut self, device_id: &str) -> Result<()> {
        if let Some(dev) = self.devices.get(device_id) {
            let mut device_guard = dev.lock().await;

            // Snapshot all state needed after detach before changing the reference count.
            let device_info = device_guard.get_device_info().await;
            let (still_in_use, is_pmem) = detach_metadata(&device_info).await;
            let index = device_guard
                .detach(&mut self.pcie_topology.as_mut(), self.hypervisor.as_ref())
                .await?;

            // If it's still in use, it should be just skipped.
            if still_in_use {
                return Ok(());
            }

            if let Some(i) = index {
                self.shared_info.release_device_index(i, is_pmem);
            }

            drop(device_guard);
            self.devices.remove(device_id);

            return Ok(());
        }

        Err(anyhow!(
            "device with specified ID hasn't been created. {}",
            device_id
        ))
    }

    async fn get_device_info(&self, device_id: &str) -> Result<DeviceType> {
        if let Some(dev) = self.devices.get(device_id) {
            return Ok(dev.lock().await.get_device_info().await);
        }

        Err(anyhow!(
            "device with specified ID hasn't been created. {}",
            device_id
        ))
    }

    /// Find a registered VFIO device with the same host BDF as `device`.
    ///
    /// A physical PCI device can be addressed through both its legacy IOMMU
    /// group node and its IOMMUFD cdev; both discover to the same host BDF.
    async fn find_vfio_device_by_host_bdf(
        &self,
        device: &VfioDeviceModernHandle,
    ) -> Option<String> {
        let host_bdf = device.with(|d| d.config.host_bdf.clone()).await;
        if host_bdf.is_empty() {
            return None;
        }

        for (device_id, dev) in &self.devices {
            if let DeviceType::VfioModern(existing) = dev.lock().await.get_device_info().await {
                if existing.lock().await.config.host_bdf == host_bdf {
                    return Some(device_id.to_string());
                }
            }
        }

        None
    }

    async fn find_device(&self, host_path: String) -> Option<String> {
        for (device_id, dev) in &self.devices {
            match dev.lock().await.get_device_info().await {
                DeviceType::VhostUserBlk(device) => {
                    if device.config.socket_path == host_path {
                        return Some(device_id.to_string());
                    }
                }
                DeviceType::Network(device) => {
                    if device.config.host_dev_name == host_path {
                        return Some(device_id.to_string());
                    }
                }
                DeviceType::ShareFs(device) => {
                    if device.config.host_shared_path == host_path {
                        return Some(device_id.to_string());
                    }
                }
                DeviceType::VhostUserNetwork(device) => {
                    if device.config.socket_path == host_path {
                        return Some(device_id.to_string());
                    }
                }
                DeviceType::VfioModern(device) => {
                    if device.lock().await.config.iommu_group_devnode == Path::new(&host_path) {
                        return Some(device_id.to_string());
                    }
                }
                DeviceType::BlockModern(device) => {
                    if device.lock().await.config.path_on_host == host_path {
                        return Some(device_id.to_string());
                    }
                }
                DeviceType::HybridVsock(_)
                | DeviceType::Vsock(_)
                | DeviceType::Protection(_)
                | DeviceType::PortDevice(_) => {
                    continue;
                }
            }
        }

        None
    }

    fn get_dev_virt_path(
        &mut self,
        dev_type: &str,
        is_pmem: bool,
    ) -> Result<Option<(u64, String)>> {
        let virt_path = if dev_type == DEVICE_TYPE_BLOCK {
            let current_index = self.shared_info.declare_device_index(is_pmem)?;
            let drive_name = if is_pmem {
                format!("pmem{current_index}")
            } else {
                get_virt_drive_name(current_index as i32)?
            };
            let virt_path_name = format!("/dev/{drive_name}");
            Some((current_index, virt_path_name))
        } else {
            // only dev_type is block, otherwise, it's None.
            None
        };

        Ok(virt_path)
    }

    async fn new_device(&mut self, device_config: &DeviceConfig) -> Result<String> {
        // device ID must be generated by manager instead of device itself
        // in case of ID collision
        let device_id = self.new_device_id()?;
        let dev: ArcMutexDevice = match device_config {
            DeviceConfig::BlockCfgModern(config) => {
                if let Some(device_matched_id) = self.find_device(config.path_on_host.clone()).await
                {
                    let requested_pmem = config.driver_option == VIRTIO_PMEM;
                    match self.get_device_info(&device_matched_id).await? {
                        DeviceType::BlockModern(device) => {
                            let device = device.lock().await;
                            let attached_pmem = device.config.driver_option == KATA_NVDIMM_DEV_TYPE;
                            if (attached_pmem || requested_pmem)
                                && (attached_pmem != requested_pmem
                                    || device.config.is_readonly != config.is_readonly)
                            {
                                bail!("backing file is already attached with an incompatible PMEM configuration");
                            }
                        }
                        _ if requested_pmem => {
                            bail!("PMEM backing path is already attached as another device type");
                        }
                        _ => {}
                    }
                    return Ok(device_matched_id);
                }

                self.create_block_device_modern(config, device_id.clone())
                    .await
                    .context("failed to create block device modern")?
            }
            DeviceConfig::VfioModernCfg(config) => {
                let dev_host_path = config.host_path.clone();
                if let Some(device_matched_id) = self.find_device(dev_host_path.clone()).await {
                    return Ok(device_matched_id);
                }

                let virt_path = self.get_dev_virt_path(&config.dev_type, false)?;
                let mut vfio_base = config.clone();
                vfio_base.iommu_group_devnode = PathBuf::from(dev_host_path);
                vfio_base.virt_path = virt_path;

                let vfio_device = match VfioDeviceModernHandle::new(device_id.clone(), &vfio_base) {
                    Ok(device) => device,
                    Err(err) => {
                        if let Some((index, _)) = vfio_base.virt_path.as_ref() {
                            self.shared_info.release_device_index(*index, false);
                        }
                        return Err(err);
                    }
                };

                // One physical device can be reached through more than one
                // node: the legacy IOMMU group (`/dev/vfio/N`) and its
                // IOMMUFD cdev (`/dev/vfio/devices/vfioX`). Both discover to
                // the same host BDF, so reuse the device already registered
                // under either alias. Otherwise the hypervisor is asked to
                // assign the same host device twice and fails with
                // `DeviceAlreadyInUse`.
                if let Some(device_matched_id) =
                    self.find_vfio_device_by_host_bdf(&vfio_device).await
                {
                    if let Some((index, _)) = vfio_base.virt_path.as_ref() {
                        self.shared_info.release_device_index(*index, false);
                    }
                    info!(
                        sl!(),
                        "vfio device with host BDF {:?} is already registered as {:?}, reusing it",
                        vfio_device.with(|d| d.config.host_bdf.clone()).await,
                        device_matched_id
                    );
                    return Ok(device_matched_id);
                }

                Arc::new(Mutex::new(vfio_device))
            }
            DeviceConfig::VhostUserBlkCfg(config) => {
                // try to find the device, found and just return id.
                if let Some(dev_id_matched) = self.find_device(config.socket_path.clone()).await {
                    info!(
                        sl!(),
                        "vhost blk device with path:{:?} found. just return device id: {:?}",
                        config.socket_path.clone(),
                        dev_id_matched
                    );

                    return Ok(dev_id_matched);
                }

                self.create_vhost_blk_device(config, device_id.clone())
                    .await
                    .context("failed to create vhost blk device")?
            }
            DeviceConfig::NetworkCfg(config) => {
                // try to find the device, found and just return id.
                let host_path = config.host_dev_name.as_str();
                if let Some(dev_id_matched) = self.find_device(host_path.to_owned()).await {
                    info!(
                        sl!(),
                        "network device with path:{:?} found. return network device id: {:?}",
                        host_path,
                        dev_id_matched
                    );

                    return Ok(dev_id_matched);
                }

                Arc::new(Mutex::new(NetworkDevice::new(device_id.clone(), config)))
            }
            DeviceConfig::VhostUserNetworkCfg(config) => {
                if let Some(dev_id) = self.find_device(config.socket_path.clone()).await {
                    info!(
                        sl!(),
                        "vhost-user-net device {} found, just return device id {}",
                        config.socket_path,
                        dev_id
                    );
                    return Ok(dev_id);
                }

                Arc::new(Mutex::new(VhostUserNetDevice::new(
                    device_id.clone(),
                    config.clone(),
                )))
            }
            DeviceConfig::HybridVsockCfg(hvconfig) => {
                // No need to do find device for hybrid vsock device.
                Arc::new(Mutex::new(HybridVsockDevice::new(&device_id, hvconfig)))
            }
            DeviceConfig::VsockCfg(vconfig) => {
                // No need to do find device for vsock device.
                Arc::new(Mutex::new(
                    VsockDevice::new(device_id.clone(), vconfig).await?,
                ))
            }
            DeviceConfig::ShareFsCfg(config) => {
                // Try to find the sharefs device. If found, just return matched device id.
                if let Some(device_id_matched) =
                    self.find_device(config.host_shared_path.clone()).await
                {
                    info!(
                        sl!(),
                        "share-fs device with path:{:?} found, device id: {:?}",
                        config.host_shared_path,
                        device_id_matched
                    );
                    return Ok(device_id_matched);
                }

                Arc::new(Mutex::new(ShareFsDevice::new(&device_id, config)))
            }
            DeviceConfig::ProtectionDevCfg(pconfig) => {
                // No need to do find device for protection device.
                Arc::new(Mutex::new(ProtectionDevice::new(
                    device_id.clone(),
                    pconfig,
                )))
            }
            DeviceConfig::PortDeviceCfg(config) => {
                Arc::new(Mutex::new(PCIePortDevice::new(&device_id, config)))
            }
        };

        // register device to devices
        self.devices.insert(device_id.clone(), dev.clone());

        Ok(device_id)
    }

    async fn create_vhost_blk_device(
        &mut self,
        config: &VhostUserConfig,
        device_id: String,
    ) -> Result<ArcMutexDevice> {
        // TODO virtio-scsi
        let mut vhu_blk_config = config.clone();

        match vhu_blk_config.driver_option.as_str() {
            // convert the block driver to kata type
            VIRTIO_BLOCK_MMIO => {
                vhu_blk_config.driver_option = KATA_MMIO_BLK_DEV_TYPE.to_string();
            }
            VIRTIO_BLOCK_PCI => {
                vhu_blk_config.driver_option = KATA_BLK_DEV_TYPE.to_string();
            }
            _ => {
                return Err(anyhow!(
                    "unsupported driver type {}",
                    vhu_blk_config.driver_option
                ));
            }
        };

        // generate block device index and virt path
        // safe here, Block device always has virt_path.
        if let Some(virt_path) = self.get_dev_virt_path(DEVICE_TYPE_BLOCK, false)? {
            vhu_blk_config.index = virt_path.0;
            vhu_blk_config.virt_path = virt_path.1;
        }

        Ok(Arc::new(Mutex::new(VhostUserBlkDevice::new(
            device_id,
            vhu_blk_config,
        ))))
    }

    async fn create_block_device_modern(
        &mut self,
        config: &BlockConfigModern,
        device_id: String,
    ) -> Result<ArcMutexDevice> {
        let mut block_config = config.clone();
        let mut is_pmem = false;

        match block_config.driver_option.as_str() {
            VIRTIO_BLOCK_MMIO => {
                block_config.driver_option = KATA_MMIO_BLK_DEV_TYPE.to_string();
            }
            VIRTIO_BLOCK_PCI => {
                block_config.driver_option = KATA_BLK_DEV_TYPE.to_string();
            }
            VIRTIO_BLOCK_CCW => {
                block_config.driver_option = KATA_CCW_DEV_TYPE.to_string();
            }
            VIRTIO_PMEM => {
                block_config.driver_option = KATA_NVDIMM_DEV_TYPE.to_string();
                is_pmem = true;
            }
            VIRTIO_SCSI => {
                block_config.driver_option = KATA_SCSI_DEV_TYPE.to_string();
            }
            _ => {
                return Err(anyhow!(
                    "unsupported driver type {}",
                    block_config.driver_option
                ));
            }
        };

        if let Some(virt_path) = self.get_dev_virt_path(DEVICE_TYPE_BLOCK, is_pmem)? {
            block_config.index = virt_path.0;
            block_config.virt_path = virt_path.1;
        }

        if block_config.path_on_host.is_empty() {
            block_config.path_on_host =
                get_host_path(DEVICE_TYPE_BLOCK, config.major, config.minor, None)
                    .context("failed to get host path")?;
        }

        Ok(Arc::new(Mutex::new(BlockDeviceModernHandle::new(
            device_id,
            block_config,
        ))))
    }

    // device ID must be generated by device manager instead of device itself
    // in case of ID collision
    fn new_device_id(&self) -> Result<String> {
        for _ in 0..5 {
            let rand_bytes = RandomBytes::new(8);
            // Keep the "dev_" prefix so the ID always starts with an alphabetic
            // character. Some hypervisors, e.g. QEMU (see id_wellformed() in
            // util/id.c), reject IDs starting with a digit, which would make
            // device_add intermittently fail with "Invalid qdev ID '<id>'".
            let id = format!("dev_{rand_bytes:x}");

            // check collision in devices
            if !self.devices.contains_key(&id) {
                return Ok(id);
            }
        }

        Err(anyhow!("ID are exhausted"))
    }

    async fn try_update_device(&mut self, updated_config: &DeviceConfig) -> Result<()> {
        let device_id = match updated_config {
            DeviceConfig::ShareFsCfg(config) => {
                // Try to find the sharefs device.
                // If found, just return the matched device id, otherwise return an error.
                if let Some(device_id_matched) =
                    self.find_device(config.host_shared_path.clone()).await
                {
                    device_id_matched
                } else {
                    return Err(anyhow!(
                        "no matching device was found to do the update operation"
                    ));
                }
            }
            // TODO for other Device Type
            _ => {
                return Err(anyhow!("update device with unsupported device type"));
            }
        };

        // get the original device
        let target_device = self
            .get_device_info(&device_id)
            .await
            .context("get device failed")?;

        // update device with the updated configuration.
        let updated_device: ArcMutexDevice = match target_device {
            DeviceType::ShareFs(mut device) => {
                if let DeviceConfig::ShareFsCfg(config) = updated_config {
                    // update the mount_config.
                    device.config.mount_config = config.mount_config.clone();
                }
                Arc::new(Mutex::new(device))
            }
            _ => return Err(anyhow!("update unsupported device type")),
        };

        // do handle update
        if let Err(e) = updated_device
            .lock()
            .await
            .update(self.hypervisor.as_ref())
            .await
        {
            debug!(sl!(), "update device with device id: {:?}", &device_id);
            return Err(e);
        }

        // Finally, we update the Map in Device Manager
        self.devices.insert(device_id, updated_device);

        Ok(())
    }
}

// Many scenarios have similar steps when adding devices. so to reduce duplicated code,
// we should create a common method abstracted and use it in various scenarios.
// do_handle_device:
// (1) new_device with DeviceConfig and return device_id;
// (2) try_add_device with device_id and do really add device;
// (3) return device info of device's info;
pub async fn do_handle_device(
    d: &RwLock<DeviceManager>,
    dev_info: &DeviceConfig,
) -> Result<DeviceType> {
    // One lock for all three steps: new_device() may hand back the id of a
    // device another owner is detaching, and the final detach removes it.
    let mut device_manager = d.write().await;
    let device_id = device_manager
        .new_device(dev_info)
        .await
        .context("failed to create device")?;

    device_manager
        .try_add_device(&device_id)
        .await
        .context("failed to add device")?;

    device_manager
        .get_device_info(&device_id)
        .await
        .context("failed to get device info")
}

pub async fn do_update_device(
    d: &RwLock<DeviceManager>,
    updated_config: &DeviceConfig,
) -> Result<()> {
    d.write()
        .await
        .try_update_device(updated_config)
        .await
        .context("failed to update device")?;

    Ok(())
}

pub async fn get_block_device_info(d: &RwLock<DeviceManager>) -> BlockDeviceInfo {
    d.read().await.get_block_device_info().await
}

pub async fn get_shared_fs_info(d: &RwLock<DeviceManager>) -> SharedFsInfo {
    d.read().await.get_shared_fs_info().await
}

async fn detach_metadata(device_info: &DeviceType) -> (bool, bool) {
    match device_info {
        DeviceType::VhostUserBlk(device) => (device.attach_count > 1, false),
        DeviceType::BlockModern(device) => {
            let device = device.lock().await;
            (
                device.attach_count > 1,
                device.config.driver_option == *KATA_NVDIMM_DEV_TYPE,
            )
        }
        DeviceType::VfioModern(device) => (device.lock().await.attach_count > 1, false),
        _ => (false, false),
    }
}

/// Returns the APQN list for a cold-plugged VFIO-AP device whose
/// `iommu_group_devnode` matches `host_path`, or `None` if no such device is
/// registered in the device manager.
///
/// Used by `handler_devices` to bypass `do_handle_device` for VFIO-AP devices
/// that were cold-plugged before VM boot.  VFIO-AP devices have no PCIe BDF so
/// the BDF-keyed `cold_plug_bdfs` map cannot catch them; this lookup fills that
/// gap without touching reference counts or the QMP hot-plug path.
pub async fn find_cold_plugged_vfio_ap(
    d: &RwLock<DeviceManager>,
    host_path: &str,
) -> Option<Vec<String>> {
    // Avoid holding the DeviceManager read-lock across .await points.
    let devices: Vec<ArcMutexDevice> = {
        let dm = d.read().await;
        dm.devices.values().cloned().collect()
    };
    for dev in devices {
        if let DeviceType::VfioModern(inner) = dev.lock().await.get_device_info().await {
            let guard = inner.lock().await;
            if guard.is_cold_plugged
                && guard.device.device_type == VfioDeviceType::MediatedAp
                && guard.config.iommu_group_devnode == Path::new(host_path)
            {
                return Some(guard.config.ap_devices.clone());
            }
        }
    }
    None
}

/// A PCI function of a sandbox-level cold-plugged VFIO device together with
/// the device metadata needed to build the agent/CDI entry.
#[derive(Clone, Debug, Default)]
pub struct ColdPluggedVfioDevice {
    pub host_bdf: String,
    pub guest_pci_path: Option<String>,
    pub vendor_id: Option<String>,
    pub class_code: Option<u32>,
}

/// Returns every PCI function actually attached by a sandbox-level
/// cold-plugged VFIO device.
///
/// These devices are injected before VM boot (so they are already present in
/// the guest) and their slots are read back after boot. `handler_devices` uses
/// this to skip `do_handle_device` for a container's `/dev/vfio/*` node that
/// belongs to such a device, mirroring the network-endpoint cold-plug skip,
/// while preserving the registered device metadata for CDI annotation.
/// Only functions with an actual guest slot assignment are returned, so a
/// multi-function host group never advertises a secondary function at the
/// primary function's slot.
pub async fn list_cold_plugged_vfio_devices(
    d: &RwLock<DeviceManager>,
) -> Vec<ColdPluggedVfioDevice> {
    // Avoid holding the DeviceManager read-lock across .await points.
    let devices: Vec<ArcMutexDevice> = {
        let dm = d.read().await;
        dm.devices.values().cloned().collect()
    };
    let mut result = Vec::new();
    for dev in devices {
        if let DeviceType::VfioModern(inner) = dev.lock().await.get_device_info().await {
            let guard = inner.lock().await;
            if !guard.is_cold_plugged || guard.device.device_type != VfioDeviceType::Normal {
                continue;
            }
            for (host_bdf, guest_pci_path) in guard.guest_pci_path_assignments() {
                result.push(ColdPluggedVfioDevice {
                    host_bdf,
                    guest_pci_path,
                    vendor_id: guard.device.primary.vendor_id.clone(),
                    class_code: guard.device.primary.class_code,
                });
            }
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::{do_handle_device, Device, DeviceManager, PCIeTopology};
    use crate::{
        device::{device_manager::get_block_device_info, DeviceConfig, DeviceType},
        qemu::Qemu,
        BlockConfigModern, KATA_BLK_DEV_TYPE, VIRTIO_PMEM,
    };
    use anyhow::{anyhow, Context, Result};
    use kata_types::config::hypervisor::TopologyConfigInfo;
    use std::sync::Arc;
    use tests_utils::load_test_config;
    use tokio::sync::{Mutex, RwLock};

    #[derive(Debug)]
    struct SharedTestDevice(Arc<Mutex<crate::BlockDeviceModern>>);

    #[async_trait::async_trait]
    impl Device for SharedTestDevice {
        async fn attach(
            &mut self,
            _: &mut Option<&mut PCIeTopology>,
            _: &dyn crate::Hypervisor,
        ) -> Result<()> {
            self.0.lock().await.attach_count += 1;
            Ok(())
        }

        async fn detach(
            &mut self,
            _: &mut Option<&mut PCIeTopology>,
            _: &dyn crate::Hypervisor,
        ) -> Result<Option<u64>> {
            let mut device = self.0.lock().await;
            device.attach_count -= 1;
            Ok((device.attach_count == 0).then_some(device.config.index))
        }

        async fn update(&mut self, _: &dyn crate::Hypervisor) -> Result<()> {
            unreachable!()
        }

        async fn get_device_info(&self) -> DeviceType {
            DeviceType::BlockModern(self.0.clone())
        }

        async fn increase_attach_count(&mut self) -> Result<bool> {
            unreachable!()
        }

        async fn decrease_attach_count(&mut self) -> Result<bool> {
            unreachable!()
        }
    }

    #[tokio::test]
    async fn attach_keeps_shared_device_alive_during_another_owners_detach() {
        let config = BlockConfigModern {
            path_on_host: "/dev/shared-attach-race-test".into(),
            driver_option: "virtio-blk-pci".into(),
            ..Default::default()
        };
        let block = Arc::new(Mutex::new(crate::BlockDeviceModern {
            device_id: "shared".into(),
            attach_count: 1,
            config: config.clone(),
        }));
        let mut manager = DeviceManager::new(Arc::new(Qemu::new()), None)
            .await
            .unwrap();
        manager.devices.insert(
            "shared".into(),
            Arc::new(Mutex::new(SharedTestDevice(block.clone()))),
        );
        let manager = RwLock::new(manager);
        let device_config = DeviceConfig::BlockCfgModern(config);

        // Pause lookup at the shared device while it holds the manager lock.
        let block_guard = block.lock().await;
        let attach = do_handle_device(&manager, &device_config);
        tokio::pin!(attach);
        tokio::select! {
            biased;
            result = &mut attach => panic!("lookup should be pending: {:?}", result),
            _ = std::future::ready(()) => {}
        }

        // Queue the other owner's final detach before allowing lookup to finish.
        let detach = async { manager.write().await.try_remove_device("shared").await };
        tokio::pin!(detach);
        tokio::select! {
            biased;
            result = &mut detach => panic!("detach should be pending: {:?}", result),
            _ = std::future::ready(()) => {}
        }
        drop(block_guard);

        let (attached, detached) = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            tokio::join!(attach, detach)
        })
        .await
        .unwrap();
        assert!(
            matches!(attached.unwrap(), DeviceType::BlockModern(device) if Arc::ptr_eq(&device, &block))
        );
        detached.unwrap();
        assert_eq!(block.lock().await.attach_count, 1);
        assert!(manager.read().await.devices.contains_key("shared"));
    }

    #[cfg(has_cloud_hypervisor)]
    #[tokio::test]
    async fn test_network_queue_pairs() {
        use crate::{ch::CloudHypervisor, Hypervisor};
        use kata_types::config::hypervisor::Hypervisor as HypervisorConfig;

        let clh = Arc::new(CloudHypervisor::new());
        let dm = DeviceManager::new(clh.clone(), None).await.unwrap();
        for (cpus, requested, expected) in [
            (1.0, 8, 1),
            (4.0, 8, 4),
            (4.0, 2, 2),
            (4.0, 4, 4),
            (1.5, 8, 2),
            (4.0, 0, 1),
            (128.0, 512, 128),
            (512.0, 256, 256),
            (512.0, 512, 256),
        ] {
            let mut config = HypervisorConfig::default();
            config.cpu_info.default_vcpus = cpus;
            config.network_info.network_queues = requested as u32;
            clh.set_hypervisor_config(config).await;
            assert_eq!(dm.network_queue_pairs(requested).await, expected);
            assert_eq!(
                clh.hypervisor_config().await.network_info.network_queues,
                requested as u32
            );
        }

        let dm = DeviceManager::new(Arc::new(Qemu::new()), None)
            .await
            .unwrap();
        assert_eq!(dm.network_queue_pairs(8).await, 8);
        assert_eq!(dm.network_queue_pairs(256).await, 256);
        assert_eq!(dm.network_queue_pairs(512).await, 256);
    }

    async fn new_device_manager() -> Result<Arc<RwLock<DeviceManager>>> {
        let hypervisor_name: &str = "qemu";
        let toml_config = load_test_config(hypervisor_name.to_owned())?;
        let topo_config = TopologyConfigInfo::new(&toml_config);
        let hypervisor_config = toml_config
            .hypervisor
            .get(hypervisor_name)
            .ok_or_else(|| anyhow!("failed to get hypervisor for {}", hypervisor_name))?;

        let hypervisor = Qemu::new();
        hypervisor
            .set_hypervisor_config(hypervisor_config.clone())
            .await;

        let dm = Arc::new(RwLock::new(
            DeviceManager::new(Arc::new(hypervisor), topo_config.as_ref())
                .await
                .context("device manager")?,
        ));

        Ok(dm)
    }

    #[actix_rt::test]
    async fn test_new_block_device() {
        let dm = new_device_manager().await;
        assert!(dm.is_ok());

        let d = dm.unwrap();
        let block_driver = get_block_device_info(&d).await.block_device_driver;
        let dev_info = DeviceConfig::BlockCfgModern(BlockConfigModern {
            path_on_host: "/dev/dddzzz".to_string(),
            driver_option: block_driver,
            ..Default::default()
        });
        let new_device_result = d.write().await.new_device(&dev_info).await;
        assert!(new_device_result.is_ok());

        let device_id = new_device_result.unwrap();
        let devices_info_result = d.read().await.get_device_info(&device_id).await;
        assert!(devices_info_result.is_ok());

        let device_info = devices_info_result.unwrap();
        if let DeviceType::BlockModern(device_lock) = device_info {
            let device = device_lock.lock().await;
            assert_eq!(device.config.driver_option, KATA_BLK_DEV_TYPE);
        } else {
            assert_eq!(1, 0)
        }
    }

    #[actix_rt::test]
    async fn test_shared_block_device_is_retained_until_last_detach() {
        let d = new_device_manager().await.unwrap();
        let block_driver = get_block_device_info(&d).await.block_device_driver;
        let dev_info = DeviceConfig::BlockCfgModern(BlockConfigModern {
            path_on_host: "/dev/shared-test-device".to_string(),
            driver_option: block_driver,
            ..Default::default()
        });

        let device_id = d.write().await.new_device(&dev_info).await.unwrap();
        d.write().await.try_add_device(&device_id).await.unwrap();
        let matched_id = d.write().await.new_device(&dev_info).await.unwrap();
        assert_eq!(device_id, matched_id);
        d.write().await.try_add_device(&matched_id).await.unwrap();

        d.write().await.try_remove_device(&device_id).await.unwrap();

        let device_info = d.read().await.get_device_info(&device_id).await.unwrap();
        assert!(
            matches!(device_info, DeviceType::BlockModern(device) if device.lock().await.attach_count == 1)
        );
    }

    #[actix_rt::test]
    async fn test_pinned_pmem_survives_mount_cleanup_and_reuse() {
        let d = new_device_manager().await.unwrap();
        let config = DeviceConfig::BlockCfgModern(BlockConfigModern {
            path_on_host: "/dev/pinned-pmem-test".to_string(),
            driver_option: VIRTIO_PMEM.to_string(),
            ..Default::default()
        });
        let device_id = d.write().await.new_device(&config).await.unwrap();
        for _ in 0..3 {
            d.write().await.try_add_device(&device_id).await.unwrap();
        }
        for _ in 0..2 {
            d.write().await.try_remove_device(&device_id).await.unwrap();
        }
        let info = d.read().await.get_device_info(&device_id).await.unwrap();
        assert!(
            matches!(info, DeviceType::BlockModern(device) if device.lock().await.attach_count == 1)
        );
        assert_eq!(
            d.write().await.new_device(&config).await.unwrap(),
            device_id
        );
        d.write().await.try_add_device(&device_id).await.unwrap();
        d.write().await.try_remove_device(&device_id).await.unwrap();
        assert!(d.read().await.get_device_info(&device_id).await.is_ok());
    }

    #[actix_rt::test]
    async fn test_pmem_reuse_requires_matching_config() {
        let d = new_device_manager().await.unwrap();
        let block_driver = get_block_device_info(&d).await.block_device_driver;
        let config = |driver_option: &str, is_readonly| {
            DeviceConfig::BlockCfgModern(BlockConfigModern {
                path_on_host: "/dev/pmem-reuse-test".to_string(),
                driver_option: driver_option.to_string(),
                is_readonly,
                ..Default::default()
            })
        };

        let pmem = config(VIRTIO_PMEM, true);
        let device_id = d.write().await.new_device(&pmem).await.unwrap();
        assert_eq!(d.write().await.new_device(&pmem).await.unwrap(), device_id);
        for incompatible in [config(VIRTIO_PMEM, false), config(&block_driver, true)] {
            assert!(d.write().await.new_device(&incompatible).await.is_err());
        }

        let d = new_device_manager().await.unwrap();
        d.write()
            .await
            .new_device(&config(&block_driver, true))
            .await
            .unwrap();
        assert!(d.write().await.new_device(&pmem).await.is_err());
    }

    #[tokio::test]
    async fn test_new_device_id_format() {
        let dm = new_device_manager().await.unwrap();
        let guard = dm.read().await;
        for _ in 0..100 {
            let id = guard.new_device_id().unwrap();
            assert!(id.starts_with("dev_"));
            assert!(
                id.chars().next().unwrap().is_ascii_alphabetic(),
                "qdev ID must start with an ASCII alphabetic character for QEMU"
            );
        }
    }

    #[tokio::test]
    async fn cold_plug_queries_ignore_hot_plugged_vfio_devices() {
        use super::{find_cold_plugged_vfio_ap, list_cold_plugged_vfio_devices};
        use crate::vfio_device::{
            VfioDevice, VfioDeviceBase, VfioDeviceModern, VfioDeviceModernHandle, VfioDeviceType,
        };
        use std::path::PathBuf;

        let vfio_handle = |device: VfioDeviceModern| {
            Arc::new(Mutex::new(VfioDeviceModernHandle {
                inner: Arc::new(Mutex::new(device)),
            }))
        };

        let mut manager = DeviceManager::new(Arc::new(Qemu::new()), None)
            .await
            .unwrap();

        let hot_pci = VfioDeviceModern {
            device_id: "hot_pci".into(),
            config: VfioDeviceBase {
                host_bdf: "0000:01:00.0".into(),
                host_bdfs: vec!["0000:01:00.0".into()],
                ..Default::default()
            },
            ..Default::default()
        };
        manager
            .devices
            .insert("hot_pci".into(), vfio_handle(hot_pci));

        let cold_pci = VfioDeviceModern {
            device_id: "cold_pci".into(),
            config: VfioDeviceBase {
                host_bdf: "0000:02:00.0".into(),
                host_bdfs: vec!["0000:02:00.0".into()],
                ..Default::default()
            },
            is_cold_plugged: true,
            ..Default::default()
        };
        manager
            .devices
            .insert("cold_pci".into(), vfio_handle(cold_pci));

        let hot_ap = VfioDeviceModern {
            device_id: "hot_ap".into(),
            device: VfioDevice {
                device_type: VfioDeviceType::MediatedAp,
                ..Default::default()
            },
            config: VfioDeviceBase {
                iommu_group_devnode: PathBuf::from("/dev/vfio/hot_ap"),
                ap_devices: vec!["0a.0001".into()],
                ..Default::default()
            },
            ..Default::default()
        };
        manager.devices.insert("hot_ap".into(), vfio_handle(hot_ap));

        let cold_ap = VfioDeviceModern {
            device_id: "cold_ap".into(),
            device: VfioDevice {
                device_type: VfioDeviceType::MediatedAp,
                ..Default::default()
            },
            config: VfioDeviceBase {
                iommu_group_devnode: PathBuf::from("/dev/vfio/cold_ap"),
                ap_devices: vec!["0b.0002".into()],
                ..Default::default()
            },
            is_cold_plugged: true,
            ..Default::default()
        };
        manager
            .devices
            .insert("cold_ap".into(), vfio_handle(cold_ap));

        let manager = RwLock::new(manager);

        let devices = list_cold_plugged_vfio_devices(&manager).await;
        assert_eq!(devices.len(), 1);
        assert_eq!(devices[0].host_bdf, "0000:02:00.0");

        assert_eq!(
            find_cold_plugged_vfio_ap(&manager, "/dev/vfio/hot_ap").await,
            None
        );
        assert_eq!(
            find_cold_plugged_vfio_ap(&manager, "/dev/vfio/cold_ap").await,
            Some(vec!["0b.0002".to_string()])
        );
    }

    #[tokio::test]
    async fn cold_plug_queries_preserve_per_function_guest_paths() {
        use super::list_cold_plugged_vfio_devices;
        use crate::device::pci_path::PciPath;
        use crate::vfio_device::{VfioDeviceBase, VfioDeviceModern, VfioDeviceModernHandle};
        use std::convert::TryFrom;

        let mut manager = DeviceManager::new(Arc::new(Qemu::new()), None)
            .await
            .unwrap();
        let cold_pci = VfioDeviceModern {
            device_id: "cold_group".into(),
            config: VfioDeviceBase {
                host_bdf: "0000:01:00.0".into(),
                host_bdfs: vec!["0000:01:00.0".into(), "0000:01:00.1".into()],
                guest_pci_path: Some(PciPath::try_from("0b/00").unwrap()),
                ..Default::default()
            },
            device_options: vec!["0000:01:00.0=0b/00.0".into(), "0000:01:00.1=0b/00.1".into()],
            is_cold_plugged: true,
            ..Default::default()
        };
        manager.devices.insert(
            "cold_group".into(),
            Arc::new(Mutex::new(VfioDeviceModernHandle {
                inner: Arc::new(Mutex::new(cold_pci)),
            })),
        );

        let manager = RwLock::new(manager);
        let devices = list_cold_plugged_vfio_devices(&manager).await;
        assert_eq!(devices.len(), 2);
        assert_eq!(devices[0].host_bdf, "0000:01:00.0");
        assert_eq!(devices[0].guest_pci_path.as_deref(), Some("0b/00.0"));
        assert_eq!(devices[1].host_bdf, "0000:01:00.1");
        assert_eq!(devices[1].guest_pci_path.as_deref(), Some("0b/00.1"));
    }
}
