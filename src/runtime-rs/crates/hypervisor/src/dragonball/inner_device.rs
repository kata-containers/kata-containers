// Copyright (c) 2019-2022 Alibaba Cloud
// Copyright (c) 2019-2022 Ant Group
//
// SPDX-License-Identifier: Apache-2.0
//

use std::convert::TryFrom;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use super::{build_dragonball_network_config, DragonballInner};
use crate::vfio_device::{DeviceAddress, VfioDeviceModern, VfioDeviceType};
use crate::VhostUserConfig;
use crate::{
    device::DeviceType, HybridVsockConfig, NetworkConfig, ShareFsConfig, ShareFsMountConfig,
    ShareFsMountOperation, ShareFsMountType, VmmState, DEFAULT_HOTPLUG_TIMEOUT, JAILER_ROOT,
};
use crate::{
    device::{driver::virtio_blk_modern::BlockSourceFormat, pci_path::PciPath},
    KATA_BLK_DEV_TYPE, KATA_NVDIMM_DEV_TYPE,
};
use anyhow::{anyhow, bail, Context, Result};
use dbs_utils::net::MacAddr;
use dragonball::api::v1::VhostUserConfig as DragonballVhostUserConfig;
use dragonball::api::v1::{
    BlockDeviceConfigInfo, FsDeviceConfigInfo, FsMountConfigInfo, NetworkInterfaceConfig,
    VsockDeviceConfigInfo,
};
use dragonball::config_manager::{RateLimiterConfigInfo, TokenBucketConfigInfo};
use dragonball::device_manager::{
    blk_dev_mgr::BlockDeviceType,
    pmem_dev_mgr::PmemDeviceConfigInfo,
    vfio_dev_mgr::{HostDeviceConfig, VfioPciDeviceConfig},
};
use kata_types::config::hypervisor::DEFAULT_RATE_LIMITER_REFILL_TIME;
use tokio::sync::Mutex;
use virtio_bindings::bindings::virtio_blk::VIRTIO_BLK_ID_BYTES;

const MB_TO_B: u32 = 1024 * 1024;
const DEFAULT_VIRTIO_FS_NUM_QUEUES: i32 = 1;
const DEFAULT_VIRTIO_FS_QUEUE_SIZE: i32 = 1024;

const VIRTIO_FS: &str = "virtio-fs";
const INLINE_VIRTIO_FS: &str = "inline-virtio-fs";

impl DragonballInner {
    pub(crate) async fn add_device(&mut self, device: DeviceType) -> Result<DeviceType> {
        if self.config.security_info.confidential_guest
            && matches!(device, DeviceType::VhostUserNetwork(_))
        {
            return Err(anyhow!(
                "vhost-user networking is not supported for confidential guests"
            ));
        }

        if self.state == VmmState::NotReady {
            info!(sl!(), "VMM not ready, queueing device {}", device);

            // add the pending device by reverse order, thus the
            // start_vm would pop the devices in an right order
            // to add the devices.
            self.pending_devices.insert(0, device.clone());
            return Ok(device);
        }

        info!(sl!(), "dragonball add device {:?}", &device);
        match device {
            DeviceType::Network(network) => {
                self.add_net_device(&network.config)
                    .context("add net device")?;
                Ok(DeviceType::Network(network))
            }
            DeviceType::VfioModern(hostdev) => {
                self.add_vfio_device(&hostdev)
                    .await
                    .context("add vfio device")?;
                Ok(DeviceType::VfioModern(hostdev))
            }
            DeviceType::BlockModern(block_device) => {
                let (
                    device_id,
                    path_on_host,
                    is_readonly,
                    no_drop,
                    is_direct,
                    driver_option,
                    sparse,
                    serial_override,
                ) = {
                    let dev = block_device.lock().await;
                    let cfg = &dev.config;
                    if cfg.driver_option == KATA_NVDIMM_DEV_TYPE {
                        if self.state == VmmState::VmRunning {
                            bail!("virtio-pmem does not support hotplug");
                        }
                        if self.config.vm_template.boot_from_template {
                            bail!("virtio-pmem does not support VM templates");
                        }
                        if !matches!(cfg.source, BlockSourceFormat::Raw) {
                            bail!("virtio-pmem requires a raw backing file");
                        }
                        let path = self
                            .get_resource(&cfg.path_on_host, &dev.device_id)
                            .context("get pmem resource")?;
                        self.cached_block_devices.insert(dev.device_id.clone());
                        self.vmm_instance
                            .insert_pmem_device(PmemDeviceConfigInfo {
                                id: dev.device_id.clone(),
                                path,
                                read_only: cfg.is_readonly,
                                ..Default::default()
                            })
                            .context("add pmem device")?;
                        drop(dev);
                        return Ok(DeviceType::BlockModern(block_device));
                    }
                    (
                        dev.device_id.clone(),
                        cfg.path_on_host.clone(),
                        cfg.is_readonly,
                        cfg.no_drop,
                        cfg.is_direct,
                        cfg.driver_option.clone(),
                        cfg.discard_unmap,
                        cfg.serial_override.clone(),
                    )
                };

                let use_pci_bus = if driver_option == KATA_BLK_DEV_TYPE {
                    Some(true)
                } else {
                    None
                };

                info!(
                    sl!(),
                    "BlockModern hotplug: device_id={}, path={}, driver={}, readonly={}",
                    device_id,
                    path_on_host,
                    driver_option,
                    is_readonly,
                );

                let guest_device_id = self
                    .add_block_device(
                        &path_on_host,
                        &device_id,
                        is_readonly,
                        no_drop,
                        is_direct,
                        use_pci_bus,
                        sparse,
                        if serial_override.is_empty() {
                            None
                        } else {
                            Some(serial_override.as_str())
                        },
                    )
                    .context("add block modern device")?;

                info!(
                    sl!(),
                    "BlockModern hotplug result: device_id={}, guest_device_id={:?}",
                    device_id,
                    guest_device_id
                );

                if let Some(slot) = guest_device_id {
                    if slot > 0 {
                        let mut dev = block_device.lock().await;
                        dev.config.pci_path = Some(PciPath::try_from(slot as u32)?);
                    }
                }

                Ok(DeviceType::BlockModern(block_device))
            }
            DeviceType::VhostUserBlk(block) => {
                self.add_block_device(
                    block.config.socket_path.as_str(),
                    block.device_id.as_str(),
                    block.is_readonly,
                    block.no_drop,
                    None,
                    None,
                    false,
                    None,
                )
                .context("add vhost user based block device")?;
                Ok(DeviceType::VhostUserBlk(block))
            }
            DeviceType::HybridVsock(hvsock) => {
                self.add_hvsock(&hvsock.config).context("add vsock")?;
                Ok(DeviceType::HybridVsock(hvsock))
            }
            DeviceType::ShareFs(sharefs) => {
                self.add_share_fs_device(&sharefs.config)
                    .context("add share fs device")?;
                Ok(DeviceType::ShareFs(sharefs))
            }
            DeviceType::VhostUserNetwork(dev) => {
                self.add_vhost_user_net_device(&dev.config)
                    .context("add vhost-user-net device")?;
                Ok(DeviceType::VhostUserNetwork(dev))
            }
            #[cfg(target_arch = "x86_64")]
            DeviceType::Protection(dev) => Ok(DeviceType::Protection(dev)),
            _ => Err(anyhow!("unsupported device {:?}", device)),
        }
    }

    pub(crate) async fn remove_device(&mut self, device: DeviceType) -> Result<()> {
        info!(sl!(), "remove device {} ", device);

        match device {
            DeviceType::Network(network) => {
                // Dragonball doesn't support remove network device, just print message.
                info!(
                    sl!(),
                    "dragonball remove network device: {:?}.", network.config
                );

                Ok(())
            }
            DeviceType::BlockModern(block_device) => {
                let dev = block_device.lock().await;
                if dev.config.driver_option == KATA_NVDIMM_DEV_TYPE {
                    bail!("virtio-pmem does not support unplug");
                }
                let device_id = dev.device_id.clone();
                drop(dev);
                self.remove_block_drive(&device_id)
                    .context("remove block modern drive")
            }
            DeviceType::VfioModern(hostdev) => {
                let hostdev_id = hostdev.lock().await.device_id.clone();
                self.remove_vfio_device(hostdev_id)
            }
            _ => Err(anyhow!("unsupported device {:?}", device)),
        }
    }

    pub(crate) async fn update_device(&mut self, device: DeviceType) -> Result<()> {
        info!(sl!(), "dragonball update device {:?}", &device);
        match device {
            DeviceType::ShareFs(sharefs_mount) => {
                // It's safe to unwrap mount config as mount_config is always there.
                self.add_share_fs_mount(&sharefs_mount.config.mount_config.unwrap())
                    .context("update share-fs device with mount operation.")
            }
            _ => Err(anyhow!("unsupported device {:?} to update.", device)),
        }
    }

    async fn add_vfio_device(&mut self, device: &Arc<Mutex<VfioDeviceModern>>) -> Result<()> {
        let (hostdev_id, bus_slot_func, vendor_device_id, sysfs_path) = {
            let vfio = device.lock().await;
            if vfio.device.device_type != VfioDeviceType::Normal {
                return Err(anyhow!("dragonball does not support such vfio devices"));
            }
            let primary = &vfio.device.primary;
            let bus_slot_func = match &primary.addr {
                DeviceAddress::Pci(bdf) => bdf.to_short_string(),
                address => return Err(anyhow!("invalid VFIO PCI address {address}")),
            };
            (
                vfio.device_id.clone(),
                bus_slot_func,
                primary.vendor_device_id()?,
                primary.sysfs_path.display().to_string(),
            )
        };

        info!(
            sl!(),
            "insert host device.
            host device id: {:?},
            bus_slot_func: {:?},
            vendor/device id: {:?}",
            hostdev_id,
            bus_slot_func,
            vendor_device_id,
        );

        let vfio_dev_config = VfioPciDeviceConfig {
            bus_slot_func,
            vendor_device_id,
            ..Default::default()
        };
        let host_dev_config = HostDeviceConfig {
            hostdev_id,
            sysfs_path,
            dev_config: vfio_dev_config,
        };

        let guest_device_id = self
            .vmm_instance
            .insert_host_device(host_dev_config)
            .context("insert host device failed")?;

        if let Some(slot) = guest_device_id {
            device.lock().await.config.guest_pci_path = Some(PciPath::try_from(slot as u32)?);
        } else if self.state == VmmState::VmRunning {
            return Err(anyhow!("VFIO hotplug returned no guest PCI slot"));
        }

        Ok(())
    }

    fn remove_vfio_device(&mut self, hostdev_id: String) -> Result<()> {
        info!(sl!(), "remove host_device with hostdev id {:?}", hostdev_id);

        self.vmm_instance
            .prepare_remove_host_device(&hostdev_id)
            .context("prepare to remove host device failed")?;
        self.vmm_instance
            .remove_host_device(&hostdev_id)
            .context("remove host device failed")?;

        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn add_block_device(
        &mut self,
        path: &str,
        id: &str,
        read_only: bool,
        no_drop: bool,
        is_direct: Option<bool>,
        use_pci_bus: Option<bool>,
        sparse: bool,
        serial: Option<&str>,
    ) -> Result<Option<i32>> {
        if serial.is_some_and(|serial| serial.len() > VIRTIO_BLK_ID_BYTES as usize) {
            return Err(anyhow!(
                "virtio-blk serial must not exceed {VIRTIO_BLK_ID_BYTES} bytes"
            ));
        }
        let jailed_drive = self.get_resource(path, id).context("get resource")?;
        self.cached_block_devices.insert(id.to_string());

        let bandwidth = TokenBucketConfigInfo {
            size: self.config.blockdev_info.disk_rate_limiter_bw_max_rate,
            one_time_burst: self
                .config
                .blockdev_info
                .disk_rate_limiter_bw_one_time_burst
                .unwrap_or(0),
            refill_time: DEFAULT_RATE_LIMITER_REFILL_TIME,
        };

        let ops = TokenBucketConfigInfo {
            size: self.config.blockdev_info.disk_rate_limiter_ops_max_rate,
            one_time_burst: self
                .config
                .blockdev_info
                .disk_rate_limiter_ops_one_time_burst
                .unwrap_or(0),
            refill_time: DEFAULT_RATE_LIMITER_REFILL_TIME,
        };
        let block_rate_limit = RateLimiterConfigInfo { bandwidth, ops };

        let blk_cfg = BlockDeviceConfigInfo {
            drive_id: id.to_string(),
            serial: serial.map(str::to_owned),
            device_type: BlockDeviceType::get_type(path),
            path_on_host: PathBuf::from(jailed_drive.clone()),
            is_direct: is_direct.unwrap_or(self.config.blockdev_info.block_device_cache_direct),
            no_drop,
            is_read_only: read_only,
            use_pci_bus,
            sparse,
            rate_limiter: Some(block_rate_limit),
            ..Default::default()
        };
        info!(
            sl!(),
            "add_block_device: id={}, path={}, device_type={:?}, use_pci_bus={:?}, vm_running={}",
            id,
            jailed_drive,
            BlockDeviceType::get_type(path),
            use_pci_bus,
            self.state == VmmState::VmRunning
        );
        let result = self
            .vmm_instance
            .insert_block_device(blk_cfg, Duration::from_millis(DEFAULT_HOTPLUG_TIMEOUT))
            .context("insert block device");
        match &result {
            Ok(guest_id) => info!(
                sl!(),
                "add_block_device success: id={}, guest_id={:?}", id, guest_id
            ),
            Err(e) => error!(sl!(), "add_block_device failed: id={}, error={:?}", id, e),
        }
        result
    }

    fn remove_block_drive(&mut self, id: &str) -> Result<()> {
        self.vmm_instance
            .remove_block_device(id, Duration::from_millis(DEFAULT_HOTPLUG_TIMEOUT))
            .context("remove block device")?;

        if self.cached_block_devices.contains(id) && self.jailed {
            self.umount_jail_resource(id)
                .context("umount jail resource")?;
            self.cached_block_devices.remove(id);
        }
        Ok(())
    }

    fn add_net_device(&mut self, config: &NetworkConfig) -> Result<()> {
        let net_cfg = build_dragonball_network_config(&self.config, config);
        self.vmm_instance
            .insert_network_device(net_cfg)
            .context("insert network device")
    }

    /// Add vhost-user-net device to Dragonball
    fn add_vhost_user_net_device(&mut self, config: &VhostUserConfig) -> Result<()> {
        let guest_mac = MacAddr::parse_str(&config.mac_address).ok();
        // `config.num_queues` is a queue *pair* count (1 RX + 1 TX per pair).
        // Convert pairs into the actual queue count.
        let num_queues = config.num_queues.max(1) * 2;
        let net_cfg = NetworkInterfaceConfig {
            num_queues: Some(num_queues),
            queue_size: Some(config.queue_size as u16),
            backend: dragonball::api::v1::Backend::VhostUser(DragonballVhostUserConfig {
                iface_id: config.dev_id.clone(),
                sock_path: config.socket_path.clone(),
            }),
            guest_mac,
            use_shared_irq: None,
            use_generic_irq: None,
        };

        self.vmm_instance
            .insert_network_device(net_cfg)
            .context("insert vhost-user-net device")
    }

    fn add_hvsock(&mut self, config: &HybridVsockConfig) -> Result<()> {
        let vsock_cfg = VsockDeviceConfigInfo {
            id: String::from(JAILER_ROOT),
            guest_cid: config.guest_cid,
            uds_path: Some(config.uds_path.clone()),
            ..Default::default()
        };
        debug!(sl!(), "HybridVsock configure: {:?}", &vsock_cfg);

        self.vmm_instance
            .insert_vsock(vsock_cfg)
            .context("insert vsock")
    }

    fn parse_inline_virtiofs_args(
        &self,
        fs_cfg: &mut FsDeviceConfigInfo,
        options: &mut Vec<String>,
    ) -> Result<()> {
        let mut debug = false;
        let mut opt_list = String::new();

        fs_cfg.mode = String::from("virtio");
        fs_cfg.cache_policy = self.config.shared_fs.virtio_fs_cache.clone();
        fs_cfg.fuse_killpriv_v2 = true;

        info!(
            sl!(),
            "args: {:?}", &self.config.shared_fs.virtio_fs_extra_args
        );
        let mut args = self.config.shared_fs.virtio_fs_extra_args.clone();
        let _ = go_flag::parse_args_with_warnings::<String, _, _>(&args, None, |flags| {
            flags.add_flag("d", &mut debug);
            flags.add_flag("thread-pool-size", &mut fs_cfg.thread_pool_size);
            flags.add_flag("drop-sys-resource", &mut fs_cfg.drop_sys_resource);
            flags.add_flag("o", &mut opt_list);
        })
        .with_context(|| format!("parse args: {args:?}"))?;

        // more options parsed for inline virtio-fs' custom config
        args.append(options);

        if debug {
            warn!(
                sl!(),
                "Inline virtiofs \"-d\" option not implemented, ignore"
            );
        }

        // Parse comma separated option list
        if !opt_list.is_empty() {
            let args: Vec<&str> = opt_list.split(',').collect();
            for arg in args {
                match arg {
                    "cache=none" => fs_cfg.cache_policy = String::from("none"),
                    "cache=auto" => fs_cfg.cache_policy = String::from("auto"),
                    "cache=always" => fs_cfg.cache_policy = String::from("always"),
                    "no_open" => fs_cfg.no_open = true,
                    "open" => fs_cfg.no_open = false,
                    "writeback_cache" => fs_cfg.writeback_cache = true,
                    "no_writeback_cache" => fs_cfg.writeback_cache = false,
                    "writeback" => fs_cfg.writeback_cache = true,
                    "no_writeback" => fs_cfg.writeback_cache = false,
                    "xattr" => fs_cfg.xattr = true,
                    "no_xattr" => fs_cfg.xattr = false,
                    "cache_symlinks" => {} // inline virtiofs always cache symlinks
                    "no_readdir" => fs_cfg.no_readdir = true,
                    "trace" => warn!(
                        sl!(),
                        "Inline virtiofs \"-o trace\" option not supported yet, ignored."
                    ),
                    _ => warn!(sl!(), "Inline virtiofs unsupported option: {}", arg),
                }
            }
        }

        debug!(sl!(), "Inline virtiofs config {:?}", fs_cfg);
        Ok(())
    }

    fn add_share_fs_device(&self, config: &ShareFsConfig) -> Result<()> {
        let mut fs_cfg = FsDeviceConfigInfo {
            sock_path: config.sock_path.clone(),
            tag: config.mount_tag.clone(),
            num_queues: if config.queue_num > 0 {
                config.queue_num as usize
            } else {
                DEFAULT_VIRTIO_FS_NUM_QUEUES as usize
            },
            queue_size: if config.queue_size > 0 {
                config.queue_size as u16
            } else {
                DEFAULT_VIRTIO_FS_QUEUE_SIZE as u16
            },
            cache_size: (self.config.shared_fs.virtio_fs_cache_size as u64)
                .saturating_mul(MB_TO_B as u64),
            xattr: true,
            ..Default::default()
        };

        let mut options = config.options.clone();
        self.do_add_fs_device(&config.fs_type, &mut fs_cfg, &mut options)
    }

    fn do_add_fs_device(
        &self,
        fs_type: &str,
        fs_cfg: &mut FsDeviceConfigInfo,
        options: &mut Vec<String>,
    ) -> Result<()> {
        match fs_type {
            VIRTIO_FS => {
                fs_cfg.mode = String::from("vhostuser");
            }
            INLINE_VIRTIO_FS => {
                // All parameters starting with --patch-fs do not need to be processed, these are the parameters required by patch fs
                options.retain(|x| !x.starts_with("--patch-fs"));
                self.parse_inline_virtiofs_args(fs_cfg, options)?;
            }
            _ => {
                return Err(anyhow!(
                    "hypervisor isn't configured with shared_fs supported"
                ));
            }
        }
        self.vmm_instance
            .insert_fs(fs_cfg)
            .map_err(|e| anyhow!("insert {} fs error. {:?}", fs_cfg.mode, e))
    }

    fn add_share_fs_mount(&mut self, config: &ShareFsMountConfig) -> Result<()> {
        let ops = match config.op {
            ShareFsMountOperation::Mount => "mount",
            ShareFsMountOperation::Umount => "umount",
            ShareFsMountOperation::Update => "update",
        };

        let fstype = match config.fstype {
            ShareFsMountType::PASSTHROUGH => "passthroughfs",
            ShareFsMountType::RAFS => "rafs",
        };

        let cfg = FsMountConfigInfo {
            ops: ops.to_string(),
            fstype: Some(fstype.to_string()),
            source: Some(config.source.clone()),
            mountpoint: config.mount_point.clone(),
            config: config.config.clone(),
            tag: config.tag.clone(),
            prefetch_list_path: config.prefetch_list_path.clone(),
            dax_threshold_size_kb: None,
        };

        self.vmm_instance.patch_fs(&cfg, config.op).map_err(|e| {
            anyhow!(
                "{:?} {} at {} error: {:?}",
                config.op,
                fstype,
                config.mount_point.clone(),
                e
            )
        })
    }
}

#[cfg(test)]
mod tests {
    use dragonball::api::v1::FsDeviceConfigInfo;
    use tokio::sync::mpsc;

    use crate::dragonball::DragonballInner;

    #[actix_rt::test]
    async fn test_queue_guest_extension_images_before_boot() {
        use crate::{BlockConfigModern, BlockDeviceModern, DeviceType};
        use std::sync::Arc;
        use tokio::sync::Mutex;

        let (tx, _) = mpsc::channel(1);
        let mut dragonball = DragonballInner::new(tx);
        for name in ["coco", "devkit"] {
            let device = BlockDeviceModern {
                device_id: name.into(),
                attach_count: 0,
                config: BlockConfigModern {
                    path_on_host: format!("/{name}.img"),
                    is_readonly: true,
                    driver_option: crate::KATA_BLK_DEV_TYPE.into(),
                    serial_override: format!("extension-{name}"),
                    ..Default::default()
                },
            };
            dragonball
                .add_device(DeviceType::BlockModern(Arc::new(Mutex::new(device))))
                .await
                .unwrap();
        }
        for name in ["coco", "devkit"] {
            let DeviceType::BlockModern(device) = dragonball.pending_devices.pop().unwrap() else {
                panic!("expected a cold-plugged block device");
            };
            let device = device.lock().await;
            assert_eq!(device.config.path_on_host, format!("/{name}.img"));
            assert_eq!(device.config.serial_override, format!("extension-{name}"));
            assert!(device.config.is_readonly);
            assert_eq!(device.config.driver_option, crate::KATA_BLK_DEV_TYPE);
        }
        assert!(dragonball.pending_devices.is_empty());
    }

    #[actix_rt::test]
    async fn test_reject_vhost_user_network_for_confidential_guest() {
        use crate::{DeviceType, VhostUserConfig, VhostUserNetDevice};

        let (tx, _) = mpsc::channel(1);
        let mut dragonball = DragonballInner::new(tx);
        let device = DeviceType::VhostUserNetwork(VhostUserNetDevice {
            device_id: "eth0".into(),
            config: VhostUserConfig {
                dev_id: "eth0".into(),
                socket_path: "/tmp/vhost-user.sock".into(),
                mac_address: "00:11:22:33:44:55".into(),
                ..Default::default()
            },
        });

        dragonball.add_device(device.clone()).await.unwrap();
        assert_eq!(dragonball.pending_devices.len(), 1);

        dragonball.config.security_info.confidential_guest = true;
        let err = dragonball.add_device(device).await.unwrap_err();
        assert!(err.to_string().contains("confidential"));
        assert_eq!(dragonball.pending_devices.len(), 1);
    }

    #[test]
    fn test_parse_inline_virtiofs_args() {
        let (tx, _) = mpsc::channel(1);
        let mut dragonball = DragonballInner::new(tx);
        let mut fs_cfg = FsDeviceConfigInfo::default();

        // no_open and writeback_cache is the default, so test open and no_writeback_cache. "-d"
        // and "trace" are ignored for now, but should not return error.
        dragonball.config.shared_fs.virtio_fs_extra_args = vec![
            "-o".to_string(),
            "open,no_writeback_cache,xattr,trace".to_string(),
            "--thread-pool-size=128".to_string(),
            "--drop-sys-resource".to_string(),
            "-d".to_string(),
        ];

        let mut options: Vec<String> = Vec::new();
        dragonball.config.shared_fs.virtio_fs_cache = "auto".to_string();
        dragonball
            .parse_inline_virtiofs_args(&mut fs_cfg, &mut options)
            .unwrap();

        assert!(!fs_cfg.no_open);
        assert!(fs_cfg.xattr);
        assert!(fs_cfg.fuse_killpriv_v2);
        assert!(!fs_cfg.writeback_cache);
        assert_eq!(fs_cfg.cache_policy, "auto".to_string());
        assert!(fs_cfg.drop_sys_resource);
        assert!(fs_cfg.thread_pool_size == 128);
    }
}
