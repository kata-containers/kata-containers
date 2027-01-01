// Copyright (c) 2025 Ant Group
//
// SPDX-License-Identifier: Apache-2.0
//

use agent::Agent;
use anyhow::{anyhow, Context, Error, Result};
use hypervisor::{
    device::{
        device_manager::{do_handle_device, get_block_device_info, DeviceManager},
        DeviceConfig, DeviceType,
    },
    BlockConfigModern,
};
use kata_types::config::hypervisor::BlockDeviceInfo;
use nix::sched::sched_yield;
use nix::sys::statvfs::statvfs;
use std::fmt;
use std::fs::Permissions;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::fs;
use tokio::fs::File;
use tokio::io::AsyncWriteExt;
use tokio::process::Command;
use tokio::sync::mpsc;
use tokio::sync::Mutex;
use tokio::sync::RwLock;
use tokio::task;
use tokio::task::spawn_blocking;
use tokio::time::sleep;

use crate::cpu_mem::mem::MemResource;

const CHUNK_SIZE: usize = 1024 * 1024;
const ERROR_WAIT_SECS: u64 = 120;
const ONE_MB: usize = 1024 * 1024;
const ERROR_RETRY_TIMES_MAX: usize = 2;

// Build the block device config for a swap file. The queue settings come
// from the hypervisor block device info, as for the block rootfs: Cloud
// Hypervisor rejects a disk whose queue_size is 0.
fn swap_block_config(swap_path: &str, blkdev_info: &BlockDeviceInfo) -> DeviceConfig {
    DeviceConfig::BlockCfgModern(BlockConfigModern {
        path_on_host: swap_path.to_string(),
        driver_option: blkdev_info.block_device_driver.clone(),
        num_queues: blkdev_info.num_queues,
        queue_size: blkdev_info.queue_size,
        is_direct: Some(true),
        ..Default::default()
    })
}

async fn check_disk_size(path: &Path, mut size: usize) -> Result<()> {
    let task_path = path.to_path_buf();

    let stat = spawn_blocking(move || statvfs(&task_path))
        .await
        .context("spawn_blocking")?
        .context("statvfs")?;

    let available_space = stat.blocks_available() * stat.block_size();

    size += ONE_MB * 1024;

    if available_space < size as u64 {
        Err(anyhow::anyhow!(
            "Not enough space on disk to create swap file {:?}",
            path.to_path_buf()
        ))
    } else {
        Ok(())
    }
}

async fn check_mkswap() -> Result<()> {
    Command::new("mkswap").arg("--help").output().await?;

    Ok(())
}

#[derive(Debug, Clone)]
struct Core {
    current_swap_size: usize,
    next_swap_id: usize,
    stopped: bool,
}

impl Core {
    fn new() -> Self {
        Self {
            current_swap_size: 0,
            next_swap_id: 0,
            stopped: false,
        }
    }

    fn update_next_swap_id(&mut self) {
        self.next_swap_id += 1;
    }

    fn plus_swap_size(&mut self, size: usize) {
        self.current_swap_size += size;
    }

    fn stop(&mut self) {
        self.stopped = true;
    }
}

#[derive(Clone)]
pub struct SwapTask {
    path: PathBuf,
    size_percent: usize,
    create_threshold_secs: u64,
    core: Arc<Mutex<Core>>,
    wake_rx: Arc<Mutex<mpsc::Receiver<()>>>,
    mem: MemResource,
    agent: Arc<dyn Agent>,
    device_manager: Arc<RwLock<DeviceManager>>,
}

#[derive(Debug, PartialEq)]
struct StStop {
    need_remove: bool,
}
impl StStop {
    fn get_error(need_remove: bool) -> Error {
        Self { need_remove }.into()
    }
}
impl fmt::Display for StStop {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "swap_task stop.  Need remove {}", self.need_remove)
    }
}
impl std::error::Error for StStop {}

impl SwapTask {
    // Return true if need remove runtime_path.join(format!("swap{}", core.lock().unwrap().next_swap_id))
    async fn run(&mut self) -> Result<()> {
        sleep(Duration::from_secs(self.create_threshold_secs)).await;

        if self.should_stop(true).await {
            return Err(StStop::get_error(false));
        }

        let current_size = self.mem.get_current_mb().await.context("get_current_mb")? as usize
            * ONE_MB
            * self.size_percent
            / 100;
        let current_swap_size = { self.core.lock().await.current_swap_size };

        if current_size <= current_swap_size {
            debug!(
                sl!(),
                "swap_task: current memory {} current swap {}, stop",
                current_size,
                current_swap_size
            );
            return Err(StStop::get_error(false));
        }

        let swap_size = current_size - current_swap_size;
        let swap_path = self.get_swap_path().await;

        self.create_disk(swap_size, &swap_path).await?;

        let swap_path = swap_path.to_string_lossy().to_string();

        // Add swap file to sandbox
        let blkdev_info = get_block_device_info(&self.device_manager).await;
        let dev_info = swap_block_config(&swap_path, &blkdev_info);

        if self.should_stop(false).await {
            return Err(StStop::get_error(true));
        }

        let device_info = do_handle_device(&self.device_manager.clone(), &dev_info)
            .await
            .context("do_handle_device")?;
        let device_id = match device_info {
            DeviceType::BlockModern(ref device_mod) => {
                let device = device_mod.lock().await.clone();
                device.device_id.clone()
            }
            _ => return Err(anyhow!("swap_task: device_info {} is not Block", swap_path)),
        };

        sleep(Duration::from_secs(1)).await;

        if self.should_stop(false).await {
            if let Err(e1) = self
                .device_manager
                .write()
                .await
                .try_remove_device(&device_id)
                .await
            {
                error!(
                    sl!(),
                    "swap_task: try_remove_device {} fail: {:?}", swap_path, e1
                );
            }

            return Err(StStop::get_error(true));
        }

        if let DeviceType::BlockModern(device_mod) = device_info {
            let device = device_mod.lock().await.clone();

            let ret = if let Some(pci_path) = device.config.pci_path.clone() {
                self.agent.add_swap(agent::types::AddSwapRequest {
                    pci_path: pci_path.slots.iter().map(|slot| slot.0 as u32).collect(),
                })
            } else if !device.config.virt_path.is_empty() {
                self.agent.add_swap_path(agent::types::AddSwapPathRequest {
                    path: device.config.virt_path.clone(),
                })
            } else {
                return Err(anyhow!(
                    "swap_task: device_info {} pci_path is None",
                    swap_path
                ));
            };

            if let Err(e) = ret.await {
                if let Err(e1) = self
                    .device_manager
                    .write()
                    .await
                    .try_remove_device(&device_id)
                    .await
                {
                    error!(
                        sl!(),
                        "swap_task: try_remove_device {} fail: {:?}", swap_path, e1
                    );
                }

                return Err(anyhow!("swap_task: agent.swap_add failed: {:?}", e));
            }
        } else {
            return Err(anyhow!("swap_task: device_info {} is not Block", swap_path));
        }

        let mut core_lock = self.core.lock().await;
        core_lock.update_next_swap_id();
        core_lock.plus_swap_size(swap_size);

        info!(
            sl!(),
            "swap_task: swap file {:?} {} inserted", swap_path, swap_size
        );

        Ok(())
    }

    async fn create_disk(&mut self, swap_size: usize, swap_path: &PathBuf) -> Result<()> {
        debug!(
            sl!(),
            "swap_task: create_disk {:?} {} start", swap_path, swap_size
        );

        check_disk_size(&self.path, swap_size)
            .await
            .context("check_disk_size")?;

        debug!(
            sl!(),
            "swap_task: create swap file {:?} {}", swap_path, swap_size
        );
        let mut file = File::create(swap_path)
            .await
            .context(format!("swap: File::create {swap_path:?}"))?;
        fs::set_permissions(swap_path, Permissions::from_mode(0o700))
            .await
            .context(format!("swap: File::set_permissions {swap_path:?}"))?;

        let buffer = vec![0; CHUNK_SIZE];
        let mut total_written = 0;
        while total_written < swap_size {
            spawn_blocking(sched_yield)
                .await
                .context("swap_task: task::spawn_blocking")?
                .context("swap_task: sched_yield")?;

            if self.should_stop(false).await {
                return Err(StStop::get_error(true));
            }

            let remaining = swap_size - total_written;
            let write_size = std::cmp::min(remaining, CHUNK_SIZE);
            file.write_all(&buffer[..write_size])
                .await
                .context("file.write_all")?;
            total_written += write_size;
        }

        if self.should_stop(false).await {
            return Err(StStop::get_error(true));
        }

        file.flush().await.context("file.flush")?;
        drop(file);

        if self.should_stop(false).await {
            return Err(StStop::get_error(true));
        }

        let output = Command::new("mkswap")
            .arg(swap_path)
            .output()
            .await
            .context("mkswap command")?;

        if !output.status.success() {
            return Err(anyhow::anyhow!(
                "mkswap command fail: {}",
                String::from_utf8(output.stdout).unwrap_or_default()
            ));
        }

        debug!(
            sl!(),
            "swap_task: created swap file {:?} {}", swap_path, swap_size
        );

        Ok(())
    }

    async fn should_stop(&self, clear_wake: bool) -> bool {
        if clear_wake {
            if let Err(e) = self.wake_rx.lock().await.try_recv() {
                error!(
                    sl!(),
                    "swap_task: should_keep_run wake_rx.try_recv() {:?}", e
                );
            }
        }
        self.core.lock().await.stopped
    }

    // Return true if thread should stop
    async fn wait_wake(&self) -> bool {
        {
            if self.core.lock().await.stopped {
                return true;
            }
        }

        {
            if self.wake_rx.lock().await.recv().await.is_none() {
                return true;
            }
        }

        self.core.lock().await.stopped
    }

    async fn get_swap_path(&self) -> PathBuf {
        let id = self.core.lock().await.next_swap_id;
        self.path.join(format!("swap{id}"))
    }
}

#[derive(Debug, Clone)]
struct SwapResourceInner {
    wake_tx: mpsc::Sender<()>,
    core: Arc<Mutex<Core>>,
    swap_task_handle: Arc<Mutex<Option<task::JoinHandle<()>>>>,
}

#[derive(Debug, Clone)]
pub struct SwapResource {
    runtime_path: PathBuf,
    inner: Option<SwapResourceInner>,
}

impl SwapResource {
    async fn new_inner(
        core: Arc<Mutex<Core>>,
        runtime_path: PathBuf,
        size_percent: u64,
        create_threshold_secs: u64,
        mem: MemResource,
        agent: Arc<dyn Agent>,
        device_manager: Arc<RwLock<DeviceManager>>,
    ) -> Result<Self> {
        check_mkswap().await.context("check_mkswap")?;

        fs::create_dir_all(&runtime_path)
            .await
            .context(format!("fs::create_dir_all {:?}", runtime_path))?;
        match fs::set_permissions(&runtime_path, Permissions::from_mode(0o700)).await {
            Ok(_) => Ok(()),
            Err(e) => {
                if let Err(e2) = fs::remove_dir_all(&runtime_path).await {
                    error!(
                        sl!(),
                        "swap: fs::remove_dir_all {:?} fail: {:?}", &runtime_path, e2
                    );
                }
                Err(anyhow!(
                    "swap: set_permissions {:?} failed: {:?}",
                    runtime_path,
                    e
                ))
            }
        }?;

        let (wake_tx, wake_rx) = mpsc::channel(1);

        let mut st = SwapTask {
            path: runtime_path.clone(),
            size_percent: size_percent as usize,
            create_threshold_secs,
            core: core.clone(),
            wake_rx: Arc::new(Mutex::new(wake_rx)),
            mem,
            agent,
            device_manager,
        };
        let swap_task_handle = task::spawn(async move {
            info!(sl!(), "swap_task {:?} start", st.path);

            loop {
                if st.wait_wake().await {
                    break;
                }

                let mut error_retry_times = 0;
                let mut keep_run = true;

                while keep_run {
                    keep_run = false;

                    let need_remove = match st.run().await {
                        Ok(_) => false,
                        Err(e) => {
                            error!(sl!(), "swap_task in {:?} fail: {:?}", st.path, e);
                            if let Some(custom_error) = e.downcast_ref::<StStop>() {
                                custom_error.need_remove
                            } else {
                                keep_run = true;
                                true
                            }
                        }
                    };
                    debug!(sl!(), "swap_task: run stop");

                    if need_remove {
                        let swap_path = st.get_swap_path().await;
                        if swap_path.exists() {
                            if let Err(e) = fs::remove_file(&swap_path).await {
                                error!(
                                    sl!(),
                                    "swap_task error handler remove_file {:?} fail: {:?}",
                                    swap_path,
                                    e
                                );
                                st.core.lock().await.update_next_swap_id();
                            }
                        }
                    }

                    if keep_run {
                        error_retry_times += 1;
                        if error_retry_times > ERROR_RETRY_TIMES_MAX {
                            error!(sl!(), "swap_task {:?} error retry times exceed", st.path);
                            keep_run = false;
                        } else {
                            sleep(Duration::from_secs(ERROR_WAIT_SECS)).await;
                        }
                    }
                }
            }

            info!(sl!(), "swap_task {:?} stop", st.path);
        });

        Ok(Self {
            runtime_path,
            inner: Some(SwapResourceInner {
                wake_tx,
                core,
                swap_task_handle: Arc::new(Mutex::new(Some(swap_task_handle))),
            }),
        })
    }

    pub(crate) async fn new(
        runtime_path: PathBuf,
        size_percent: u64,
        create_threshold_secs: u64,
        mem: MemResource,
        agent: Arc<dyn Agent>,
        device_manager: Arc<RwLock<DeviceManager>>,
    ) -> Result<Self> {
        let core = Arc::new(Mutex::new(Core::new()));
        Self::new_inner(
            core,
            runtime_path,
            size_percent,
            create_threshold_secs,
            mem,
            agent,
            device_manager,
        )
        .await
    }

    pub(crate) async fn restore(runtime_path: PathBuf) -> Self {
        Self {
            runtime_path,
            inner: None,
        }
    }

    fn wakeup_thread(&self) {
        if let Some(inner) = &self.inner {
            if let Err(e) = inner.wake_tx.try_send(()) {
                error!(sl!(), "swap wakeup_thread wake_tx try_send fail: {:?}", e);
            }
        } else {
            error!(sl!(), "swap wakeup_thread no inner");
        }
    }

    pub async fn update(&self) {
        self.wakeup_thread();
    }

    async fn stop(&self) -> Result<()> {
        if let Some(inner) = &self.inner {
            inner.core.lock().await.stop();
            let mut handle = inner.swap_task_handle.lock().await;
            if let Some(join_handle) = handle.as_mut() {
                self.wakeup_thread();
                let result = join_handle.await.context("wait for swap task");
                *handle = None;
                result?;
            }
        }
        Ok(())
    }

    pub async fn clean(&self) -> Result<()> {
        self.stop().await?;

        match fs::remove_dir_all(&self.runtime_path).await {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e).with_context(|| {
                format!(
                    "remove swap runtime directory {}",
                    self.runtime_path.display()
                )
            }),
        }
    }
}

#[cfg(test)]
mod cleanup_tests {
    use super::*;
    use tokio::sync::oneshot;
    use tokio::time::timeout;

    #[tokio::test]
    async fn stop_keeps_task_handle_after_cancellation() {
        let (release_tx, release_rx) = oneshot::channel::<()>();
        let (wake_tx, _wake_rx) = mpsc::channel(1);
        let swap = SwapResource {
            runtime_path: PathBuf::new(),
            inner: Some(SwapResourceInner {
                wake_tx,
                core: Arc::new(Mutex::new(Core::new())),
                swap_task_handle: Arc::new(Mutex::new(Some(task::spawn(async move {
                    let _ = release_rx.await;
                })))),
            }),
        };

        assert!(timeout(Duration::from_millis(10), swap.stop())
            .await
            .is_err());
        assert!(swap
            .inner
            .as_ref()
            .unwrap()
            .swap_task_handle
            .lock()
            .await
            .is_some());
        release_tx.send(()).unwrap();
        swap.stop().await.unwrap();
        assert!(swap
            .inner
            .as_ref()
            .unwrap()
            .swap_task_handle
            .lock()
            .await
            .is_none());
    }

    #[tokio::test]
    async fn failed_swap_directory_removal_can_be_retried() {
        let dir = tempfile::tempdir().unwrap();
        let runtime_path = dir.path().join("swap");
        fs::write(&runtime_path, b"not a directory").await.unwrap();
        let swap = SwapResource {
            runtime_path: runtime_path.clone(),
            inner: None,
        };

        assert!(swap.clean().await.is_err());
        fs::remove_file(&runtime_path).await.unwrap();
        swap.clean().await.unwrap();
    }
}

#[cfg(test)]
mod block_config_tests {
    use super::*;

    #[test]
    fn swap_block_config_uses_hypervisor_queue_settings() {
        let blkdev_info: BlockDeviceInfo = serde_json::from_value(serde_json::json!({
            "block_device_driver": "virtio-blk-pci",
            "num_queues": 2,
            "queue_size": 128,
        }))
        .unwrap();

        match swap_block_config("/tmp/swap0", &blkdev_info) {
            DeviceConfig::BlockCfgModern(cfg) => {
                assert_eq!(cfg.path_on_host, "/tmp/swap0");
                assert_eq!(cfg.driver_option, "virtio-blk-pci");
                assert_eq!(cfg.num_queues, 2);
                assert_eq!(cfg.queue_size, 128);
                assert_eq!(cfg.is_direct, Some(true));
            }
            _ => panic!("swap device must be a BlockCfgModern"),
        }
    }
}
