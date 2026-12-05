// Copyright (c) 2019-2022 Alibaba Cloud
// Copyright (c) 2019-2022 Ant Group
//
// SPDX-License-Identifier: Apache-2.0
//

use crate::health_check::HealthCheck;
use crate::oom::CrioOomNotifier;
use agent::kata::KataAgent;
use agent::types::{KernelModule, SetPolicyRequest};
use agent::{
    self, Agent, GetGuestDetailsRequest, GetIPTablesRequest, SetIPTablesRequest, VolumeStatsRequest,
};
use anyhow::{anyhow, Context, Result};
use async_trait::async_trait;
use common::error::is_normal_oom_shutdown_error;
use common::types::utils::option_system_time_into;
use common::types::ContainerProcess;
use common::{
    message::{Action, Message},
    types::DEFAULT_SHM_SIZE,
};
use common::{
    types::{SandboxConfig, SandboxExitInfo, SandboxStatus},
    ContainerManager, Sandbox, SandboxNetworkEnv,
};

use containerd_shim_protos::events::task::{TaskExit, TaskOOM};
#[cfg(all(
    feature = "cloud-hypervisor",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
use hypervisor::ch::CloudHypervisor;
use hypervisor::device::topology::PCIePort;
use hypervisor::device::util::{get_host_path, DEVICE_TYPE_CHAR};
use hypervisor::remote::Remote;
use hypervisor::VmmNotSpawned;
use hypervisor::VsockConfig;
use hypervisor::HYPERVISOR_REMOTE;
#[cfg(all(
    feature = "dragonball",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
use hypervisor::{dragonball::Dragonball, HYPERVISOR_DRAGONBALL};
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
use hypervisor::{firecracker::Firecracker, HYPERVISOR_FIRECRACKER};
use hypervisor::{is_vfio_ap_device, BlockConfigModern, Hypervisor, VfioDeviceBase};
#[cfg(all(
    feature = "openvmm",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
use hypervisor::{openvmm::OpenVmm, HYPERVISOR_NAME_OPENVMM};
use hypervisor::{qemu::Qemu, HYPERVISOR_QEMU};
use hypervisor::{
    utils::{
        authorize_rootless_device, authorize_rootless_socket, get_hvsock_path,
        remove_vmm_user_runtime_dir, uses_native_ccw_bus, vmm_user_runtime_dir,
        vmm_user_runtime_dir_is_recorded,
    },
    HybridVsockConfig, DEFAULT_GUEST_VSOCK_CID,
};
use hypervisor::{BlockDeviceAio, PortDeviceConfig};
use hypervisor::{ProtectionDeviceConfig, SevSnpConfig, TdxConfig};
use kata_sys_util::hooks::HookStates;
use kata_sys_util::netns::{
    is_host_netns, is_pinned_netns, is_proc_pid_netns, pin_netns, remove_netns,
};
use kata_sys_util::protection::{available_guest_protection, GuestProtection};
use kata_sys_util::spec::load_oci_spec;
use kata_types::capabilities::CapabilityBits;
use kata_types::config::hypervisor::Hypervisor as HypervisorConfig;
#[cfg(all(
    feature = "cloud-hypervisor",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
use kata_types::config::hypervisor::HYPERVISOR_NAME_CH;
use kata_types::config::hypervisor::{VIRTIO_BLK_CCW, VIRTIO_BLK_PCI};
use kata_types::config::{hypervisor::Factory, TomlConfig};
use kata_types::initdata::{calculate_initdata_digest, ProtectedPlatform};
use kata_types::rootless::is_rootless;
use oci_spec::runtime as oci;
use persist::{self, sandbox_persist::Persist};
use pod_resources_rs::handle_cdi_devices;
use protobuf::SpecialFields;
use resource::coco_data::initdata::{
    kata_shared_init_data_path, remove_initdata_dir, InitDataConfig, KATA_INIT_DATA_IMAGE,
};
use resource::coco_data::initdata_block;
use resource::manager::ManagerArgs;
use resource::network::{
    dan_config_path, remove_kata_links, DanNetworkConfig, NetworkConfig, NetworkWithNetNsConfig,
};
use resource::{ResourceConfig, ResourceManager};
use runtime_spec as spec;
use std::collections::HashSet;
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use strum::Display;
use tokio::sync::{mpsc::Sender, watch, Mutex, RwLock};
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;
use tracing::instrument;

use crate::vmm_process::VmmProcessIdentity;
use crate::UNKNOWN_EXIT_STATUS;

pub(crate) const VIRTCONTAINER: &str = "virt_container";

const STOP_VM_TIMEOUT: Duration = Duration::from_secs(15);
const LATE_VM_EXIT_TIMEOUT: Duration = Duration::from_secs(90);
const CLEANUP_RETRY_DELAY: Duration = Duration::from_secs(5);
const CLEANUP_TIMEOUT: Duration = Duration::from_secs(120);

// Failed Cloud Hypervisor stops may never report an exit, so keep this short.
const VMM_EXIT_RECORD_GRACE: Duration = Duration::from_millis(500);

pub struct SandboxRestoreArgs {
    pub sid: String,
    pub toml_config: TomlConfig,
    pub sender: Sender<Message>,
}

#[derive(Clone, Copy, PartialEq, Debug, Display)]
pub enum SandboxState {
    Init,
    Running,
    Stopped,
}

impl SandboxState {
    fn to_cri_state(self) -> &'static str {
        match self {
            SandboxState::Running => "SANDBOX_READY",
            SandboxState::Init | SandboxState::Stopped => "SANDBOX_NOTREADY",
        }
    }
}

struct SandboxInner {
    state: SandboxState,
    exit_info: Option<SandboxExitInfo>,
    created_at: Option<SystemTime>,
    /// start_vm() can fail after creating a process, before a watcher exists.
    vmm_start_attempted: bool,
    vmm_exit_watched: bool,
}

impl SandboxInner {
    pub fn new() -> Self {
        Self {
            state: SandboxState::Init,
            exit_info: None,
            created_at: None,
            vmm_start_attempted: false,
            vmm_exit_watched: false,
        }
    }
}

/// Announces that the sandbox has stopped.
///
/// The sandbox holds no receiver of its own, and `watch::Sender::send()`
/// drops the value when no receiver exists at that moment. A waiter that
/// found the sandbox running and subscribes only after the stop was recorded
/// would then wait for a notification that never comes. `send_replace()`
/// stores the value whether or not anybody is listening.
fn notify_sandbox_exit(exit_notify_tx: &watch::Sender<bool>) {
    exit_notify_tx.send_replace(true);
}

/// Returns once the stop of the sandbox has been announced, be it before or
/// after the call.
async fn wait_sandbox_exit(exit_notify_tx: &watch::Sender<bool>) -> Result<()> {
    let mut exit_notify_rx = exit_notify_tx.subscribe();
    while !*exit_notify_rx.borrow() {
        exit_notify_rx
            .changed()
            .await
            .context("wait for sandbox stop notification")?;
    }

    Ok(())
}

#[derive(Clone)]
pub struct VirtSandbox {
    sid: String,
    msg_sender: Arc<Mutex<Sender<Message>>>,
    inner: Arc<RwLock<SandboxInner>>,
    resource_manager: Arc<ResourceManager>,
    agent: Arc<dyn Agent>,
    hypervisor: Arc<dyn Hypervisor>,
    monitor: Arc<HealthCheck>,
    exit_notify_tx: watch::Sender<bool>,
    sandbox_config: Option<SandboxConfig>,
    shm_size: u64,
    factory: Option<Factory>,
    cancel_token: CancellationToken,
    oom_notifier: Arc<CrioOomNotifier>,
    // Held for the whole teardown, so a second caller waits instead of racing.
    stopping: Arc<Mutex<()>>,
    // One network rescan at a time: every container start triggers one, and
    // two interleaved would race the netns pin and the create.
    rescan_lock: Arc<Mutex<()>>,
    cleanup_steps: Arc<Mutex<CleanupSteps>>,
    shutdown_started: Arc<AtomicBool>,
    // Cancelled when the teardown spawned by shutdown() is done and
    // Action::Shutdown is queued.
    shutdown_done: CancellationToken,
    teardown_started: Arc<AtomicBool>,
    // Held until the container exit is on the channel, which shutdown() waits
    // for before it breaks the service loop.
    publishing_exit: Arc<Mutex<()>>,
    // True while the sandbox container exit is watched but its TaskExit is
    // not sent yet. Wait for the sandbox container is held back until then.
    exit_pending: Arc<watch::Sender<bool>>,
    // Resource cleanup waits for this confirmation after VM startup.
    vmm_exit_confirmed: CancellationToken,
    vmm_process: Arc<RwLock<Option<VmmProcessIdentity>>>,
    config_path: Option<PathBuf>,
    // Network namespace the runtime created for the sandbox and has to remove.
    created_netns: Option<String>,
    // Held from the snapshot to the write, so an older snapshot cannot
    // replace a newer one.
    saving_state: Arc<Mutex<()>>,
    // What the state recorded for keep_abnormal when this sandbox was
    // restored. A failed cleanup saves the state again for its retry, and
    // sampling the configuration there would launder the reloaded file's
    // current value back into the record the cleanup exists to trust.
    restored_keep_abnormal: Option<bool>,
}

#[derive(Default)]
struct CleanupSteps {
    hypervisor: bool,
    resources: bool,
    netns: bool,
    rootless_runtime_dir: bool,
}

// Clears exit_pending on drop, so an error path cannot leave Wait hanging.
struct PendingExit<'a>(&'a watch::Sender<bool>);

impl<'a> PendingExit<'a> {
    fn new(exit_pending: &'a watch::Sender<bool>) -> Self {
        exit_pending.send_replace(true);
        Self(exit_pending)
    }
}

impl Drop for PendingExit<'_> {
    fn drop(&mut self) {
        self.0.send_replace(false);
    }
}

async fn wait_until_not_pending(mut exit_pending: watch::Receiver<bool>) {
    // The sender lives as long as the sandbox, so this cannot fail early.
    let _ = exit_pending.wait_for(|pending| !pending).await;
}

async fn stop_vm_with_confirmation(
    stop: impl std::future::Future<Output = Result<()>>,
    confirmed: &CancellationToken,
    identity: Option<VmmProcessIdentity>,
    exit_watched: bool,
    stop_timeout: Duration,
) -> bool {
    let reason = match timeout(stop_timeout, stop).await {
        Ok(Ok(())) => {
            if exit_watched && timeout(stop_timeout, confirmed.cancelled()).await.is_ok() {
                return true;
            }
            "still running after stop".to_string()
        }
        Ok(Err(e)) => format!("{:?}", e),
        Err(_) => format!("still running after {:?}", stop_timeout),
    };

    if exit_watched
        && timeout(VMM_EXIT_RECORD_GRACE, confirmed.cancelled())
            .await
            .is_ok()
    {
        info!(
            sl!(),
            "VMM exit was confirmed after stop failed: {}", reason
        );
        return true;
    }

    // A failed hypervisor stop may leave a VMM alive even with a watcher.
    // The saved identity can signal it without stealing the child reap.
    if let Some(identity) = identity {
        match identity.terminate_and_wait(stop_timeout).await {
            Ok(()) => {
                confirmed.cancel();
                return true;
            }
            Err(err) => warn!(sl!(), "VMM stop fallback failed: {err:#}"),
        }
    }
    if confirmed.is_cancelled() {
        return true;
    }

    error!(
        sl!(),
        "VMM exit was not confirmed, sandbox resources stay in place: {}", reason
    );
    false
}

/// The shim must exit eventually even when a step keeps failing, e.g. a
/// mount held by a process stuck in D state. Cleanup is idempotent, so a
/// teardown that already succeeded costs one extra call.
async fn finish_cleanup<F, Fut>(
    confirmed: &CancellationToken,
    mut cleanup: F,
    delay: Duration,
    exit_wait: Duration,
    cleanup_wait: Duration,
) -> Result<()>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<()>>,
{
    if timeout(exit_wait, confirmed.cancelled()).await.is_err() {
        return Err(anyhow!("VMM exit was not confirmed within {exit_wait:?}"));
    }

    let mut last_err = None;
    let retry = async {
        loop {
            match cleanup().await {
                Ok(()) => return,
                Err(err) => {
                    warn!(sl!(), "sandbox cleanup failed, retrying: {err:#}");
                    last_err = Some(err);
                    tokio::time::sleep(delay).await;
                }
            }
        }
    };
    if timeout(cleanup_wait, retry).await.is_ok() {
        return Ok(());
    }
    Err(last_err
        .unwrap_or_else(|| anyhow!("a cleanup attempt is still blocked"))
        .context(format!(
            "sandbox cleanup did not finish within {cleanup_wait:?}"
        )))
}

/// Where a rescan pins the VMM's network namespace for recovery: under the
/// sandbox's state directory, which outlives everything but the final
/// cleanup. remove_netns() releases it after the links are swept.
fn netns_pin_path(sid: &str) -> PathBuf {
    Path::new(kata_types::config::KATA_PATH)
        .join(sid)
        .join("netns-pin")
}

/// Verify a freshly pinned network namespace does not point at the host
/// network namespace. Releases the pin immediately if it matches the host
/// namespace or cannot be verified, closing the TOCTOU window where a
/// `/proc/<pid>/ns/net` PID was reused by a host-netns process right before
/// `pin_netns()` bind-mounted it.
fn verify_pinned_netns_not_host(pin: &Path, source: &str) -> Result<()> {
    match is_host_netns(pin) {
        Ok(false) => Ok(()),
        Ok(true) => {
            if let Err(err) = remove_netns(pin) {
                warn!(
                    sl!(),
                    "failed to release rejected host netns pin {}: {:#}",
                    pin.display(),
                    err
                );
            }
            Err(anyhow!(
                "Host networking requested ({source}), not supported by runtime"
            ))
        }
        Err(err) => {
            if let Err(rm_err) = remove_netns(pin) {
                warn!(
                    sl!(),
                    "failed to release unverified netns pin {}: {:#}",
                    pin.display(),
                    rm_err
                );
            }
            Err(err).with_context(|| format!("verify pinned netns {} for {source}", pin.display()))
        }
    }
}

/// The namespace path a network records. A /proc/<pid>/ns/net reference
/// dies with its process and recovery refuses to enter it, so pin it under
/// the sandbox's state directory; every other path is recorded as handed
/// over. A namespace that cannot be pinned gets no network rather than an
/// unrecoverable one, so this fails instead of falling back. Rejects a
/// `/proc/<pid>/ns/net` that resolves to the host network namespace both
/// before and after pinning so a reused PID can never leave a host pin
/// behind for teardown to sweep.
fn recordable_netns_path(sid: &str, netns_path: &str) -> Result<String> {
    if !is_proc_pid_netns(netns_path) {
        return Ok(netns_path.to_owned());
    }
    if is_host_netns(Path::new(netns_path))
        .with_context(|| format!("check whether netns {netns_path} is the host netns"))?
    {
        return Err(anyhow!(
            "Host networking requested ({netns_path}), not supported by runtime"
        ));
    }
    let pin = netns_pin_path(sid);
    pin_netns(Path::new(netns_path), &pin).with_context(|| format!("pin {netns_path}"))?;
    verify_pinned_netns_not_host(&pin, netns_path)?;
    Ok(pin.to_string_lossy().into_owned())
}

/// A state saved before prepare_vm() has no hypervisor id yet. QEMU builds the
/// directory its cleanup removes from the id, so an empty one would remove
/// all of /run/kata.
fn restored_hypervisor_id(sid: &str, saved: &str) -> Result<String> {
    if saved.is_empty() || saved == sid {
        Ok(sid.to_string())
    } else {
        Err(anyhow!("state of sandbox {sid} names hypervisor {saved}"))
    }
}

async fn wait_for_exit_record(
    wait: impl std::future::Future<Output = Result<SandboxExitInfo>>,
    grace: Duration,
) -> Result<bool> {
    match timeout(grace, wait).await {
        Ok(result) => {
            result?;
            Ok(true)
        }
        Err(_) => Ok(false),
    }
}

impl std::fmt::Debug for VirtSandbox {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VirtSandbox")
            .field("sid", &self.sid)
            .field("msg_sender", &self.msg_sender)
            .field("inner", &"<SandboxInner>")
            .field("resource_manager", &self.resource_manager)
            .field("agent", &"<Agent>")
            .field("hypervisor", &self.hypervisor)
            .field("monitor", &"<HealthCheck>")
            .field("exit_notify_tx", &"<watch::Sender<bool>>")
            .field("sandbox_config", &self.sandbox_config)
            .field("factory", &self.factory)
            .finish()
    }
}

impl VirtSandbox {
    pub async fn new(
        sid: &str,
        msg_sender: Sender<Message>,
        agent: Arc<dyn Agent>,
        hypervisor: Arc<dyn Hypervisor>,
        resource_manager: Arc<ResourceManager>,
        sandbox_config: SandboxConfig,
        factory: Factory,
    ) -> Result<Self> {
        let config = resource_manager.config().await;
        let keep_abnormal = config.runtime.keep_abnormal;
        let (exit_notify_tx, _) = watch::channel(false);
        let cancel_token = CancellationToken::new();
        Ok(Self {
            sid: sid.to_string(),
            msg_sender: Arc::new(Mutex::new(msg_sender)),
            inner: Arc::new(RwLock::new(SandboxInner::new())),
            agent,
            hypervisor,
            resource_manager,
            monitor: Arc::new(HealthCheck::new(true, keep_abnormal)),
            exit_notify_tx,
            shm_size: sandbox_config.shm_size,
            config_path: sandbox_config.config_path.clone(),
            created_netns: sandbox_config.network_env.created_netns(),
            saving_state: Arc::new(Mutex::new(())),
            sandbox_config: Some(sandbox_config),
            factory: Some(factory),
            cancel_token,
            oom_notifier: Arc::new(CrioOomNotifier::default()),
            stopping: Arc::new(Mutex::new(())),
            rescan_lock: Arc::new(Mutex::new(())),
            cleanup_steps: Arc::new(Mutex::new(CleanupSteps::default())),
            shutdown_started: Arc::new(AtomicBool::new(false)),
            shutdown_done: CancellationToken::new(),
            teardown_started: Arc::new(AtomicBool::new(false)),
            publishing_exit: Arc::new(Mutex::new(())),
            exit_pending: Arc::new(watch::channel(false).0),
            vmm_exit_confirmed: CancellationToken::new(),
            vmm_process: Arc::new(RwLock::new(None)),
            restored_keep_abnormal: None,
        })
    }

    /// The sandbox watches for OOM events but only the container manager knows
    /// the bundle each container was created with, which is where CRI-O looks
    /// for word of one.
    pub fn oom_notifier(&self) -> Arc<CrioOomNotifier> {
        self.oom_notifier.clone()
    }

    pub fn get_agent(&self) -> Arc<dyn Agent> {
        self.agent.clone()
    }

    pub fn get_sid(&self) -> String {
        self.sid.clone()
    }

    pub fn get_hypervisor(&self) -> Arc<dyn Hypervisor> {
        self.hypervisor.clone()
    }

    async fn remember_vmm_process(&self) {
        let identity = match self.hypervisor.get_vmm_master_tid().await {
            Ok(pid) => VmmProcessIdentity::capture(pid),
            Err(err) => Err(err).context("get VMM PID"),
        };
        match identity {
            Ok(identity) => *self.vmm_process.write().await = Some(identity),
            Err(err) => warn!(sl!(), "could not record VMM process identity: {err:#}"),
        }
    }

    /// A step can leave host resources behind whether it succeeds or not, so
    /// save the state after it either way. A later recovery only cleans up
    /// what the state records.
    async fn save_after<T>(&self, step: Result<T>) -> Result<T> {
        let saved = self.save().await.context("save sandbox state");
        match (step, saved) {
            (Ok(value), saved) => saved.map(|_| value),
            (Err(e), Err(save_err)) => {
                warn!(sl!(), "failed to save the sandbox state: {save_err:#}");
                Err(e)
            }
            (Err(e), Ok(_)) => Err(e),
        }
    }

    /// A fresh shim has no child handle for the VMM created by the old shim.
    /// Confirm its exit before releasing devices and mounts during recovery.
    pub async fn confirm_restored_vmm_exit(&self) -> Result<()> {
        if self.vmm_exit_confirmed.is_cancelled() {
            return Ok(());
        }
        self.resource_manager
            .kill_sandbox_processes(STOP_VM_TIMEOUT)
            .await
            .context("stop the processes left by the previous shim")?;
        self.vmm_exit_confirmed.cancel();
        Ok(())
    }

    async fn record_stop(
        &self,
        exit_status: u32,
        exited_at: std::time::SystemTime,
        vmm_exited: bool,
    ) {
        let mut inner = self.inner.write().await;
        // A watcher can confirm exit after stop() has already recorded a
        // synthetic status. Keep that confirmation without replacing the
        // container's first exit status.
        if vmm_exited {
            self.vmm_exit_confirmed.cancel();
        }
        if inner.state == SandboxState::Stopped {
            return;
        }

        inner.state = SandboxState::Stopped;
        inner.exit_info = Some(SandboxExitInfo {
            exit_status,
            exited_at: Some(exited_at),
        });
        notify_sandbox_exit(&self.exit_notify_tx);
    }

    /// Sending a kill signal does not confirm exit. Wait for the watcher (or
    /// the saved process identity before a watcher exists) before cleanup.
    async fn stop_vm(&self, exit_watched: bool) -> bool {
        let identity = self.vmm_process.read().await.clone();
        stop_vm_with_confirmation(
            self.hypervisor.stop_vm(),
            &self.vmm_exit_confirmed,
            identity,
            exit_watched,
            STOP_VM_TIMEOUT,
        )
        .await
    }

    async fn teardown(&self) {
        self.teardown_started.store(true, Ordering::Release);
        if let Err(e) = self.stop().await {
            error!(sl!(), "failed to stop sandbox: {:?}", e);
        }
        if let Err(e) = self.cleanup().await {
            error!(sl!(), "failed to cleanup sandbox: {:?}", e);
        }
    }

    async fn finish_vm_exit(&self, result: Result<i32>) {
        match result {
            Ok(exit_code) => {
                self.record_stop(exit_code as u32, SystemTime::now(), true)
                    .await;
            }
            Err(err) => {
                warn!(sl!(), "failed waiting for sandbox VM exit: {:?}", err);
                self.record_stop(UNKNOWN_EXIT_STATUS as u32, SystemTime::now(), false)
                    .await;
            }
        }

        // A slow device reset can finish after stop() has timed out. The
        // watcher is then the only caller that can complete guarded cleanup.
        if self.teardown_started.load(Ordering::Acquire) && self.vmm_exit_confirmed.is_cancelled() {
            if let Err(err) = self.cleanup().await {
                error!(sl!(), "failed to cleanup sandbox after VM exit: {err:#}");
            }
        }
    }

    #[instrument]
    async fn prepare_for_start_sandbox(
        &self,
        id: &str,
        sandbox_config: &SandboxConfig,
    ) -> Result<Vec<ResourceConfig>> {
        let mut resource_configs = vec![];

        info!(sl!(), "prepare vm socket config for sandbox.");
        let vm_socket_config = self
            .prepare_vm_socket_config()
            .await
            .context("failed to prepare vm socket config")?;
        resource_configs.push(vm_socket_config);

        // The network is not part of this batch: setup_network_before_start_vm()
        // creates it, saves the state and only then attaches, so recovery
        // knows the endpoints before the attaching acts on the host.

        // prepare sharefs device config
        let shared_fs = self.hypervisor.hypervisor_config().await.shared_fs;
        if shared_fs.shared_fs.is_some() {
            resource_configs.push(ResourceConfig::ShareFs(shared_fs));
        }

        // prepare VM rootfs device config
        if let Some(block_config) = self
            .prepare_rootfs_config()
            .await
            .context("failed to prepare rootfs device config")?
        {
            let vm_rootfs = ResourceConfig::VmRootfs(block_config);
            resource_configs.push(vm_rootfs);
        }

        // prepare extra extension image device configs (e.g. CoCo extension)
        let extra_configs = self
            .prepare_guest_extension_images_config()
            .await
            .context("failed to prepare extra images device config")?;
        for block_config in extra_configs {
            resource_configs.push(ResourceConfig::GuestExtensionImage(block_config));
        }

        // prepare protection device config
        let init_data = if let Some(initdata) = self
            .prepare_initdata_device_config(&self.hypervisor.hypervisor_config().await)
            .await
            .context("failed to prepare initdata device config")?
        {
            resource_configs.push(ResourceConfig::InitData(initdata.0));

            Some(initdata.1)
        } else {
            None
        };

        // Cold-plug VFIO devices using two mutually exclusive paths:
        // 1. CDI path: Query Kubernetes Pod Resources API for devices managed by device plugins
        //    (typical in K8s environments with device plugins)
        // 2. Raw VFIO path: Parse OCI spec's linux.devices for directly specified VFIO devices
        //    (typical in standalone containers like `ctr --device /dev/vfio/0`)
        //
        // These paths are mutually exclusive from a user perspective:
        // - In K8s, devices come through device plugins, not raw OCI device specs
        // - In standalone containers, there's no Pod Resources API available
        //
        // Therefore, we only attempt the raw VFIO path if CDI finds no devices,
        // avoiding unnecessary file I/O and OCI spec parsing in the common K8s case.
        let mut vfio_devices = self.prepare_coldplug_cdi_devices(sandbox_config).await?;
        if vfio_devices.is_empty() {
            let raw_vfio = self
                .prepare_coldplug_raw_vfio_devices(sandbox_config)
                .await?;
            vfio_devices.extend(raw_vfio);
        }
        if !vfio_devices.is_empty() {
            info!(
                sl!(),
                "prepare pod devices {vfio_devices:?} for sandbox done."
            );
            resource_configs.extend(vfio_devices);
        } else {
            info!(sl!(), "no pod devices to prepare for sandbox.");
        }

        // prepare protection device config
        if let Some(protection_dev_config) = self
            .prepare_protection_device_config(&self.hypervisor.hypervisor_config().await, init_data)
            .await
            .context("failed to prepare protection device config")?
        {
            self.prepare_rootless_protection_access(&protection_dev_config)
                .await
                .context("failed to prepare rootless protection access")?;
            resource_configs.push(ResourceConfig::Protection(protection_dev_config));
        }

        // prepare pcie port device config
        if let Some(port_dev_config) = self.prepare_pcie_port_devices().await {
            resource_configs.push(ResourceConfig::PortDevice(port_dev_config));
        }

        Ok(resource_configs)
    }

    async fn prepare_pcie_port_devices(&self) -> Option<PortDeviceConfig> {
        // Fetch the device manager and read the PCIe topology
        let device_manager = self.resource_manager.get_device_manager().await;
        let dm = device_manager.read().await;

        // Get the PCIe topology and port information
        match dm.get_pcie_topology().and_then(|t| t.get_pcie_port()) {
            Some((port_type, total_ports)) if total_ports > 0 => {
                info!(
                    sl!(),
                    "Preparing PCIe {:?} with {} devices for VM.", port_type, total_ports
                );
                Some(PortDeviceConfig::new(port_type, total_ports))
            }
            Some((_, 0)) => {
                info!(sl!(), "No PCIe ports available for VM.");
                None
            }
            _ => {
                info!(
                    sl!(),
                    "Invalid PCIe configuration or no topology available."
                );
                None
            }
        }
    }

    async fn prepare_coldplug_cdi_devices(
        &self,
        sandbox_config: &SandboxConfig,
    ) -> Result<Vec<ResourceConfig>> {
        let hypervisor_config = self.hypervisor.hypervisor_config().await;
        let cold_plug_vfio = &hypervisor_config.device_info.cold_plug_vfio;
        if cold_plug_vfio.is_empty() || cold_plug_vfio == "no-port" {
            return Ok(Vec::new());
        }

        let port = match cold_plug_vfio.as_str() {
            "root-port" => PCIePort::RootPort,
            other => {
                return Err(anyhow!(
                    "unsupported cold_plug_vfio value {:?}; only \"root-port\" is supported",
                    other
                ))
            }
        };

        let config = self.resource_manager.config().await;

        // Collect the VFIO device nodes to cold-plug from two sources so that Kubernetes, docker,
        // and nerdctl are handled by the same path:
        //
        //   1. Kubernetes: the kubelet PodResources API enumerates the CDI devices allocated to the
        //      pod.
        //   2. Docker/nerdctl: the CDI runtime applies the device's containerEdits directly to the
        //      OCI spec, so the VFIO nodes show up in linux.devices (e.g. /dev/vfio/devices/vfio0).
        let mut paths: Vec<String> = Vec::new();

        let pod_resource_socket = &config.runtime.pod_resource_api_sock;
        info!(
            sl!(),
            "sandbox pod_resource_socket: {:?}", pod_resource_socket
        );
        if !pod_resource_socket.is_empty() && Path::new(pod_resource_socket).exists() {
            let annotations = &sandbox_config.annotations;
            debug!(
                sl!(),
                "cold-plug: sandbox-name={:?} sandbox-namespace={:?}",
                annotations.get("io.kubernetes.cri.sandbox-name"),
                annotations.get("io.kubernetes.cri.sandbox-namespace")
            );

            let cdi_devices = pod_resources_rs::pod_resources::get_pod_cdi_devices(
                pod_resource_socket,
                annotations,
            )
            .await
            .context("failed to query Pod Resources CDI devices")?;
            info!(sl!(), "pod cdi devices: {:?}", cdi_devices);

            let device_nodes = handle_cdi_devices(&cdi_devices).await?;
            paths.extend(
                device_nodes
                    .iter()
                    .filter_map(pod_resources_rs::device_node_host_path),
            );
        }

        paths.extend(oci_spec_vfio_device_paths());

        // De-duplicate while preserving discovery order.
        let mut seen = HashSet::new();
        paths.retain(|path| seen.insert(path.clone()));

        if paths.is_empty() {
            return Ok(Vec::new());
        }

        let mut vfio_configs = Vec::new();
        for path in paths.iter() {
            let dev_info = VfioDeviceBase {
                host_path: path.clone(),
                iommu_group_devnode: PathBuf::from(path),
                dev_type: "c".to_string(),
                port,
                hostdev_prefix: "vfio_device".to_owned(),
                ..Default::default()
            };
            vfio_configs.push(dev_info);
        }

        Ok(vfio_configs
            .into_iter()
            .map(ResourceConfig::VfioDeviceModern)
            .collect())
    }

    // Fallback cold-plug path for standalone containers (e.g. `ctr --device /dev/vfio/0`).
    // Reads the OCI spec from the bundle and cold-plugs any VFIO char devices found in
    // linux.devices before VM boot, mirroring Go's coldOrHotPlugVFIO().
    // Returns empty when the pod resources API path already handles devices (K8s) or
    // when cold_plug_vfio is not configured.
    async fn prepare_coldplug_raw_vfio_devices(
        &self,
        sandbox_config: &SandboxConfig,
    ) -> Result<Vec<ResourceConfig>> {
        let hypervisor_config = self.hypervisor.hypervisor_config().await;
        let cold_plug_vfio = &hypervisor_config.device_info.cold_plug_vfio;
        if cold_plug_vfio.is_empty() || cold_plug_vfio == "no-port" {
            return Ok(Vec::new());
        }

        let port = match cold_plug_vfio.as_str() {
            "root-port" => PCIePort::RootPort,
            other => {
                return Err(anyhow!(
                    "unsupported cold_plug_vfio value {:?}; only \"root-port\" is supported",
                    other
                ))
            }
        };

        let bundle = &sandbox_config.state.bundle;
        if bundle.is_empty() {
            return Ok(Vec::new());
        }

        let spec_path = format!("{}/{}", bundle, spec::OCI_SPEC_CONFIG_FILE_NAME);
        let oci_spec = match oci::Spec::load(&spec_path) {
            Ok(s) => s,
            Err(e) => {
                info!(
                    sl!(),
                    "no OCI spec at {:?}: {:?}, skipping raw VFIO cold-plug", spec_path, e
                );
                return Ok(Vec::new());
            }
        };

        let linux_devices = oci_spec
            .linux()
            .as_ref()
            .and_then(|l| l.devices().as_ref())
            .cloned()
            .unwrap_or_default();

        let mut vfio_configs = Vec::new();
        for d in linux_devices.iter() {
            if d.typ() != oci::LinuxDeviceType::C {
                continue;
            }
            let host_path =
                match get_host_path(DEVICE_TYPE_CHAR, d.major(), d.minor(), Some(d.path())) {
                    Ok(p) => p,
                    Err(e) => {
                        warn!(
                            sl!(),
                            "failed to resolve host path for {:?}: {:?}",
                            d.path(),
                            e
                        );
                        continue;
                    }
                };
            // Only process VFIO passthrough devices under /dev/vfio/*.
            // Skip non-VFIO devices and the legacy VFIO control node (/dev/vfio/vfio).
            if !host_path.starts_with("/dev/vfio/") || host_path == "/dev/vfio/vfio" {
                continue;
            }
            let device_port = if is_vfio_ap_device(Path::new(&host_path)) {
                PCIePort::NoPort
            } else {
                port
            };
            vfio_configs.push(VfioDeviceBase {
                host_path: host_path.clone(),
                iommu_group_devnode: PathBuf::from(&host_path),
                dev_type: "c".to_string(),
                port: device_port,
                hostdev_prefix: "vfio_device".to_owned(),
                ..Default::default()
            });
        }
        info!(sl!(), "raw VFIO cold-plug candidates: {:?}", vfio_configs);

        Ok(vfio_configs
            .into_iter()
            .map(ResourceConfig::VfioDeviceModern)
            .collect())
    }

    /// Set up the network that must exist before the VM starts: create it,
    /// save the state so everything construction made is recorded, then
    /// attach, which acts on the host and primes the cold-plugged devices.
    async fn setup_network_before_start_vm(&self, sandbox_config: &SandboxConfig) -> Result<()> {
        let network_env = sandbox_config.network_env.clone();
        if network_env.network_created || self.should_defer_network().await? {
            return Ok(());
        }
        let Some(ResourceConfig::Network(network_resource)) =
            self.prepare_network_resource(&network_env).await?
        else {
            return Ok(());
        };
        let created = self
            .resource_manager
            .create_network(network_resource)
            .await
            .context("create the network");
        self.save_after(created).await?;
        let attached = self
            .resource_manager
            .attach_network()
            .await
            .context("set up the network before start vm");
        self.save_after(attached).await
    }

    async fn prepare_network_resource(
        &self,
        network_env: &SandboxNetworkEnv,
    ) -> Result<Option<ResourceConfig>> {
        let config = self.resource_manager.config().await;
        let dan_path = dan_config_path(&config, &self.sid);

        // Network priority: DAN > NetNS
        if dan_path.exists() {
            Ok(Some(ResourceConfig::Network(NetworkConfig::Dan(
                DanNetworkConfig {
                    dan_conf_path: dan_path,
                    network_queues: self
                        .hypervisor
                        .hypervisor_config()
                        .await
                        .network_info
                        .network_queues as usize,
                },
            ))))
        } else if let Some(netns_path) = network_env.netns.as_ref() {
            Ok(Some(ResourceConfig::Network(NetworkConfig::NetNs(
                NetworkWithNetNsConfig {
                    network_model: config.runtime.internetworking_model.clone(),
                    netns_path: recordable_netns_path(&self.sid, netns_path)?,
                    queues: self
                        .hypervisor
                        .hypervisor_config()
                        .await
                        .network_info
                        .network_queues as usize,
                    network_created: network_env.network_created,
                },
            ))))
        } else {
            Ok(None)
        }
    }

    async fn execute_oci_hook_functions(
        &self,
        prestart_hooks: &[oci::Hook],
        create_runtime_hooks: &[oci::Hook],
        state: &spec::State,
    ) -> Result<()> {
        let mut st = state.clone();
        // for dragonball, we use vmm_master_tid
        let vmm_pid = self
            .hypervisor
            .get_vmm_master_tid()
            .await
            .context("get vmm master tid")?;
        st.pid = vmm_pid as i32;

        // Prestart Hooks [DEPRECATED in newest oci spec]:
        // * should be run in runtime namespace
        // * should be run after vm is started, but before container is created
        //      if Prestart Hook and CreateRuntime Hook are both supported
        // * spec details: https://github.com/opencontainers/runtime-spec/blob/c1662686cff159595277b79322d0272f5182941b/config.md#prestart
        let mut prestart_hook_states = HookStates::new();
        prestart_hook_states.execute_hooks(prestart_hooks, Some(st.clone()))?;

        // CreateRuntime Hooks:
        // * should be run in runtime namespace
        // * should be run when creating the runtime
        // * spec details: https://github.com/opencontainers/runtime-spec/blob/c1662686cff159595277b79322d0272f5182941b/config.md#createruntime-hooks
        let mut create_runtime_hook_states = HookStates::new();
        create_runtime_hook_states.execute_hooks(create_runtime_hooks, Some(st.clone()))?;
        Ok(())
    }

    // store_guest_details will get the information from the guest OS, like memory block size, agent details and is memory hotplug probe support
    async fn store_guest_details(&self) -> Result<()> {
        // get the information from agent
        let guest_details = self
            .agent
            .get_guest_details(GetGuestDetailsRequest {
                mem_block_size: true,
                mem_hotplug_probe: true,
            })
            .await
            .context("failed to store guest details")?;

        // set memory block size
        self.hypervisor
            .set_guest_memory_block_size(guest_details.mem_block_size_bytes as u32)
            .await;

        // set memory hotplug probe
        if guest_details.support_mem_hotplug_probe {
            self.hypervisor
                .set_capabilities(CapabilityBits::GuestMemoryProbe)
                .await;
        }
        info!(
            sl!(),
            "memory block size is {}, memory probe support {}",
            self.hypervisor.guest_memory_block_size().await,
            self.hypervisor
                .capabilities()
                .await?
                .is_mem_hotplug_probe_supported()
        );
        Ok(())
    }

    async fn prepare_rootfs_config(&self) -> Result<Option<BlockConfigModern>> {
        let boot_info = self.hypervisor.hypervisor_config().await.boot_info;
        let security_info = self.hypervisor.hypervisor_config().await.security_info;

        if !boot_info.initrd.is_empty() {
            return Ok(None);
        }

        if boot_info.image.is_empty() {
            let is_remote_hypervisor = Arc::clone(&self.resource_manager.config().await)
                .runtime
                .hypervisor_name
                == "remote";
            if (uses_native_ccw_bus() && security_info.confidential_guest) || is_remote_hypervisor {
                return Ok(None);
            } else {
                return Err(anyhow!("both of image and initrd isn't set"));
            }
        }

        Ok(Some(BlockConfigModern {
            path_on_host: boot_info.image.clone(),
            is_readonly: true,
            driver_option: boot_info.vm_rootfs_driver,
            ..Default::default()
        }))
    }

    async fn prepare_guest_extension_images_config(&self) -> Result<Vec<BlockConfigModern>> {
        let hv_config = self.hypervisor.hypervisor_config().await;
        let mut configs = Vec::new();

        // Extension images must be cold-plugged as virtio-blk, because the
        // guest discovers each extension by its deterministic serial
        // (extension-<name>), and only virtio-blk devices carry that serial.
        // We therefore always enforce a virtio-blk transport here (the
        // architecture's virtio-blk-ccw on s390x, virtio-blk-pci elsewhere)
        // rather than reusing vm_rootfs_driver or block_device_driver: those
        // may resolve to a non-virtio-blk transport such as virtio-pmem
        // (NVDIMM, no serial) or virtio-scsi, which would leave the extension
        // undiscoverable and its mount unit would fail closed.
        let block_driver = if uses_native_ccw_bus() {
            VIRTIO_BLK_CCW.to_string()
        } else {
            VIRTIO_BLK_PCI.to_string()
        };
        for extra in &hv_config.guest_extension_images {
            if extra.path.is_empty() {
                continue;
            }
            configs.push(BlockConfigModern {
                path_on_host: extra.path.clone(),
                is_readonly: true,
                driver_option: block_driver.clone(),
                serial_override: format!("extension-{}", extra.name),
                ..Default::default()
            });
        }

        Ok(configs)
    }

    /// Reseeds a template-restored guest's RNG, which clones share with the snapshot.
    async fn reseed_rng(agent: &dyn Agent, config: &HypervisorConfig) -> Result<()> {
        if !config.vm_template.boot_from_template {
            return Ok(());
        }
        if config.security_info.confidential_guest {
            return Err(anyhow!(
                "VM templating is not supported for confidential guests"
            ));
        }
        let mut data = vec![0; 512];
        File::open("/dev/urandom")
            .context("open host entropy source")?
            .read_exact(&mut data)
            .context("read host entropy")?;
        agent
            .reseed_random_dev(agent::ReseedRandomDevRequest { data })
            .await
            .context("reseed guest RNG")?;
        Ok(())
    }

    /// Sets a template-restored guest's clock, which stops while the template is paused.
    async fn sync_time(agent: &dyn Agent, config: &HypervisorConfig) -> Result<()> {
        if !config.vm_template.boot_from_template {
            return Ok(());
        }
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .context("read host time")?;
        agent
            .set_guest_date_time(agent::SetGuestDateTimeRequest {
                sec: now.as_secs() as i64,
                usec: now.subsec_micros() as i64,
            })
            .await
            .context("sync guest time")?;
        Ok(())
    }

    async fn set_agent_policy(&self) -> Result<()> {
        // TODO: Exclude policy-related items from the annotations.
        let toml_config = self.resource_manager.config().await;
        if let Some(agent_config) = toml_config.agent.get(&toml_config.runtime.agent_name) {
            // If a Policy has been specified, send it to the agent.
            if !agent_config.policy.is_empty() {
                info!(
                    sl!(),
                    "Setting Agent Policy with {:?}.", &agent_config.policy
                );
                self.agent
                    .set_policy(SetPolicyRequest {
                        policy: agent_config.policy.clone(),
                    })
                    .await
                    .context("sandbox: set policy failed")?;
            }
        }

        Ok(())
    }

    async fn prepare_vm_socket_config(&self) -> Result<ResourceConfig> {
        // It will check the hypervisor's capabilities to see if it supports hybrid-vsock.
        // If it does not, it'll assume that it only supports legacy vsock.
        let vm_socket = if self
            .hypervisor
            .capabilities()
            .await?
            .is_hybrid_vsock_supported()
        {
            // Firecracker/Dragonball/CLH use the hybrid-vsock device model.
            ResourceConfig::HybridVsock(HybridVsockConfig {
                guest_cid: DEFAULT_GUEST_VSOCK_CID,
                uds_path: get_hvsock_path(&self.sid),
            })
        } else {
            // Qemu uses the vsock device model.
            ResourceConfig::Vsock(VsockConfig {
                guest_cid: libc::VMADDR_CID_ANY,
            })
        };

        Ok(vm_socket)
    }

    async fn prepare_protection_device_config(
        &self,
        hypervisor_config: &HypervisorConfig,
        init_data: Option<String>,
    ) -> Result<Option<ProtectionDeviceConfig>> {
        // No guest protection requested: skip host detection and run without
        // a protection device (also avoids failing on hosts that advertise a
        // protection they cannot use, e.g. SEV without SEV-SNP).
        if !hypervisor_config.security_info.confidential_guest {
            return Ok(None);
        }

        let available_protection = available_guest_protection()?;
        info!(
            sl!(),
            "sandbox: available protection: {:?}", available_protection
        );

        match available_protection {
            GuestProtection::Sev(details) => {
                if hypervisor_config.boot_info.firmware.is_empty() {
                    return Err(anyhow!("SEV protection requires a path to firmaware"));
                }

                Ok(Some(ProtectionDeviceConfig::SevSnp(SevSnpConfig {
                    is_snp: false,
                    cbitpos: details.cbitpos,
                    phys_addr_reduction: details.phys_addr_reduction,
                    firmware: hypervisor_config.boot_info.firmware.clone(),
                    host_data: None,
                })))
            }
            GuestProtection::Snp(details) => {
                if hypervisor_config.boot_info.firmware.is_empty() {
                    return Err(anyhow!("SEV-SNP protection requires a path to firmaware"));
                }

                // If we got here SEV-SNP is available.  However, if
                // 'sev_snp_guest' is 'false' in the configuration file we
                // still have to revert to SEV.
                let is_snp = hypervisor_config.security_info.sev_snp_guest;
                if !is_snp {
                    info!(sl!(), "reverting to SEV even though SEV-SNP is available as requested by 'sev_snp_guest'");
                }

                Ok(Some(ProtectionDeviceConfig::SevSnp(SevSnpConfig {
                    is_snp,
                    cbitpos: details.cbitpos,
                    phys_addr_reduction: details.phys_addr_reduction,
                    firmware: hypervisor_config.boot_info.firmware.clone(),
                    host_data: init_data,
                })))
            }
            GuestProtection::Se => {
                Ok(Some(ProtectionDeviceConfig::Se))
            }
            GuestProtection::Tdx => {
                Ok(Some(ProtectionDeviceConfig::Tdx(TdxConfig {
                    id: "tdx".to_owned(),
                    firmware: hypervisor_config.boot_info.firmware.clone(),
                    qgs_port: hypervisor_config.security_info.qgs_port,
                    mrconfigid: init_data,
                    debug: false,
                })))
            },
            GuestProtection::NoProtection => Ok(None),
            _ => Err(anyhow!("confidential_guest requested by configuration but no supported protection available"))
        }
    }

    async fn prepare_rootless_protection_access(
        &self,
        protection: &ProtectionDeviceConfig,
    ) -> Result<()> {
        // Protection-specific host resources are known only after the host
        // protection mechanism has been detected.
        if !is_rootless() {
            return Ok(());
        }

        let mut user = self
            .hypervisor
            .hypervisor_config()
            .await
            .security_info
            .rootless_user
            .ok_or_else(|| anyhow!("rootless user must be specified for a rootless VMM"))?;

        match protection {
            ProtectionDeviceConfig::SevSnp(config) if config.is_snp => {
                authorize_rootless_device(Path::new("/dev/sev"), &mut user, 0o6)?;
            }
            ProtectionDeviceConfig::Se => {
                authorize_rootless_device(Path::new("/dev/uv"), &mut user, 0o6)?;
            }
            ProtectionDeviceConfig::Tdx(config) => {
                if let Some(path) = self.hypervisor.tdx_quote_socket_path(config).await? {
                    authorize_rootless_socket(&path, &mut user, 0o2)?;
                } else {
                    return Ok(());
                }
            }
            _ => return Ok(()),
        }

        // Update the user with groups discovered after initial rootless setup.
        self.hypervisor.set_rootless_user(user).await
    }

    async fn prepare_initdata_device_config(
        &self,
        hypervisor_config: &HypervisorConfig,
    ) -> Result<Option<InitDataConfig>> {
        let initdata = hypervisor_config.security_info.initdata.clone();
        if initdata.is_empty() {
            return Ok(None);
        }
        debug!(sl!(), "Init Data Content String: {:?}", &initdata);
        let available_protection = available_guest_protection()?;
        info!(
            sl!(),
            "sandbox: available protection: {:?}", available_protection
        );
        let initdata_digest = match available_protection {
            GuestProtection::Tdx => calculate_initdata_digest(&initdata, ProtectedPlatform::Tdx)?,
            GuestProtection::Snp(_details) => {
                calculate_initdata_digest(&initdata, ProtectedPlatform::Snp)?
            }
            GuestProtection::Se => calculate_initdata_digest(&initdata, ProtectedPlatform::Se)?,
            GuestProtection::NoProtection => {
                calculate_initdata_digest(&initdata, ProtectedPlatform::NoProtection)?
            }
            // TODO: there's more `GuestProtection` types to be supported.
            _ => return Ok(None),
        };
        info!(sl!(), "initdata  digest {:?}", &initdata_digest);

        // initdata within compressed rawblock
        let image_path = Path::new(kata_shared_init_data_path().as_str())
            .join(&self.sid)
            .join(KATA_INIT_DATA_IMAGE);
        initdata_block::push_data(&image_path, &initdata)?;
        info!(
            sl!(),
            "initdata push data into compressed block: {:?}", &image_path
        );
        let block_driver = &hypervisor_config.blockdev_info.block_device_driver;
        let block_config = BlockConfigModern {
            path_on_host: image_path.display().to_string(),
            is_readonly: true,
            driver_option: block_driver.clone(),
            blkdev_aio: BlockDeviceAio::Native,
            num_queues: hypervisor_config.blockdev_info.num_queues,
            queue_size: hypervisor_config.blockdev_info.queue_size,
            ..Default::default()
        };
        let initdata_config = InitDataConfig(block_config, initdata_digest);
        info!(sl!(), "initdata config: {:?}", initdata_config.clone());

        Ok(Some(initdata_config))
    }

    fn has_prestart_hooks(
        &self,
        prestart_hooks: &[oci::Hook],
        create_runtime_hooks: &[oci::Hook],
    ) -> bool {
        !prestart_hooks.is_empty() || !create_runtime_hooks.is_empty()
    }

    fn is_factory_enabled(&self) -> bool {
        self.factory
            .as_ref()
            .map(|factory| factory.enable_template)
            .unwrap_or(false)
    }

    async fn should_defer_network(&self) -> Result<bool> {
        if !self.is_factory_enabled() {
            return Ok(false);
        }

        Ok(self
            .hypervisor
            .capabilities()
            .await?
            .is_network_device_hotplug_supported())
    }

    async fn setup_deferred_network_after_start(
        &self,
        sandbox_config: &SandboxConfig,
    ) -> Result<()> {
        if let Some(ResourceConfig::Network(network_resource)) = self
            .prepare_network_resource(&sandbox_config.network_env)
            .await?
        {
            // As on the ordinary path: what creating the network made must
            // reach the saved state before attaching acts on it.
            let created = self
                .resource_manager
                .create_network(network_resource)
                .await
                .context("create the factory network after start vm");
            self.save_after(created).await?;
            self.resource_manager
                .attach_network()
                .await
                .context("set up factory network after start vm")?;
        }

        Ok(())
    }

    /// Sweep the pinned namespace of Kata's links and release the pin. The
    /// recorded network sweeps what the saved state knows; this reaches the
    /// pin the state may not have caught up with, by its deterministic
    /// path. A path that holds no namespace — never pinned, or already
    /// released — has nothing to sweep, and the release ignores it.
    async fn sweep_and_release_netns_pin(&self) -> Result<()> {
        let pin = netns_pin_path(&self.sid);
        if is_pinned_netns(&pin) {
            // The sweep enters the namespace per thread; keep it off the
            // multi-threaded runtime's workers, as the other sweeps do.
            let path = pin.to_string_lossy().into_owned();
            let (tx, rx) = tokio::sync::oneshot::channel();
            std::thread::spawn(move || {
                let sweep = || -> Result<()> {
                    let rt = tokio::runtime::Builder::new_current_thread()
                        .enable_io()
                        .build()?;
                    rt.block_on(remove_kata_links(&path))
                };
                let _ = tx.send(sweep());
            });
            rx.await
                .unwrap_or_else(|e| Err(e.into()))
                .with_context(|| format!("sweep the pinned netns {}", pin.display()))?;
        }
        remove_netns(&pin).context("release the netns pin")
    }

    /// Build a network rescan config targeting the hypervisor's network
    /// namespace.  Docker 26+ bind-mounts `/proc/<vmm_pid>/ns/net` and
    /// configures veth pairs there between Create and Start, so the
    /// hypervisor netns is where the interfaces will appear — regardless
    /// of whether we earlier created a placeholder netns (network_created)
    /// or not.  This mirrors the Go shim's `detectHypervisorNetns` logic
    /// inside `addAllEndpoints` (commit f7878cc).
    async fn netns_rescan_config(&self) -> Option<NetworkWithNetNsConfig> {
        let toml = self.resource_manager.config().await;
        if toml.runtime.disable_new_netns {
            return None;
        }
        if dan_config_path(&toml, &self.sid).exists() {
            return None;
        }
        self.sandbox_config.as_ref()?;

        let vmm_pid = match self.hypervisor.get_vmm_master_tid().await {
            Ok(pid) => pid,
            Err(e) => {
                warn!(sl!(), "netns_rescan_config: cannot get VMM PID: {:?}", e);
                return None;
            }
        };
        // The /proc reference dies with the VMM; rescan_network() pins the
        // namespace before it creates a network from this config, so the
        // recorded path outlives the VMM.
        let netns_path = format!("/proc/{}/ns/net", vmm_pid);
        if !should_rescan_netns(&netns_path) {
            return None;
        }

        let queues = self
            .hypervisor
            .hypervisor_config()
            .await
            .network_info
            .network_queues as usize;
        Some(NetworkWithNetNsConfig {
            network_model: toml.runtime.internetworking_model.clone(),
            netns_path,
            queues,
            network_created: false,
        })
    }
}

/// Returns `true` only when `netns_path` is verified to be distinct from the
/// host (shim) network namespace. Fails closed when the VMM shares the host
/// network namespace (e.g. `--net-host` / `hostNetwork`) or when the namespace
/// cannot be inspected, so `rescan_network()` never scans or reconfigures host
/// network interfaces.
fn should_rescan_netns(netns_path: &str) -> bool {
    match is_host_netns(Path::new(netns_path)) {
        Ok(true) => {
            warn!(
                sl!(),
                "netns_rescan_config: skipping rescan because {} is the host network namespace",
                netns_path
            );
            false
        }
        Ok(false) => true,
        Err(e) => {
            warn!(
                sl!(),
                "netns_rescan_config: cannot verify netns {}: {:?}; skipping rescan", netns_path, e
            );
            false
        }
    }
}

/// Collect VFIO character device nodes (e.g. /dev/vfio/devices/vfio0) that a CDI
/// runtime injected directly into the OCI spec for the Docker/nerdctl/podman
/// flow, where there is no kubelet PodResources API to query. The legacy
/// `/dev/vfio/vfio` control node is skipped as it is not a pass-through device.
fn oci_spec_vfio_device_paths() -> Vec<String> {
    let Ok(spec) = load_oci_spec() else {
        return Vec::new();
    };
    let Some(linux) = spec.linux() else {
        return Vec::new();
    };
    let Some(devices) = linux.devices() else {
        return Vec::new();
    };

    devices
        .iter()
        .filter(|dev| dev.typ() == oci::LinuxDeviceType::C)
        .map(|dev| dev.path().display().to_string())
        .filter(|path| path.starts_with("/dev/vfio") && path != "/dev/vfio/vfio")
        .collect()
}

#[async_trait]
impl Sandbox for VirtSandbox {
    #[instrument(name = "sb: start")]
    async fn start(&self) -> Result<()> {
        let id = &self.sid;

        if self.sandbox_config.is_none() {
            return Err(anyhow!("sandbox config is missing"));
        }
        let sandbox_config = self.sandbox_config.as_ref().unwrap();

        // if sandbox is not in SandboxState::Init then return,
        // otherwise try to create sandbox

        let mut inner = self.inner.write().await;
        if inner.state != SandboxState::Init {
            warn!(sl!(), "sandbox is started");
            return Ok(());
        }
        let selinux_label = load_oci_spec().ok().and_then(|spec| {
            spec.process()
                .as_ref()
                .and_then(|process| process.selinux_label().clone())
        });

        let prepared = self
            .hypervisor
            .prepare_vm(
                id,
                sandbox_config.network_env.netns.clone(),
                &sandbox_config.annotations,
                selinux_label,
            )
            .await
            .context("prepare vm");
        self.save_after(prepared).await?;

        let defer_network = self.should_defer_network().await?;

        // generate device and setup before start vm
        // should after hypervisor.prepare_vm
        self.setup_network_before_start_vm(sandbox_config).await?;
        let resources = self.prepare_for_start_sandbox(id, sandbox_config).await?;

        let set_up = self
            .resource_manager
            .prepare_before_start_vm(resources)
            .await
            .context("set up device before start vm");
        self.save_after(set_up).await?;

        // start vm
        inner.vmm_start_attempted = true;
        let started = self.hypervisor.start_vm(10_000).await.context("start vm");
        // Cleanup waits for a VMM's exit to be confirmed, and one that was
        // never spawned has none.
        if started.as_ref().is_err_and(|err| err.is::<VmmNotSpawned>()) {
            inner.vmm_start_attempted = false;
        }
        // A start that fails after spawning the VMM gets no exit watcher.
        // stop() then needs the identity to confirm the exit, or cleanup
        // never runs.
        self.remember_vmm_process().await;
        self.save_after(started).await?;
        info!(sl!(), "start vm");

        let sandbox = self.clone();
        // wait for vm exit in background, and record the exit status and time when vm exited.
        tokio::spawn(async move {
            sandbox
                .finish_vm_exit(sandbox.hypervisor.wait_vm().await)
                .await;
        });
        inner.vmm_exit_watched = true;

        // execute pre-start hook functions, including Prestart Hooks and CreateRuntime Hooks
        let (prestart_hooks, create_runtime_hooks) =
            if let Some(hooks) = sandbox_config.hooks.as_ref() {
                (
                    hooks.prestart().clone().unwrap_or_default(),
                    hooks.create_runtime().clone().unwrap_or_default(),
                )
            } else {
                (Vec::new(), Vec::new())
            };

        self.execute_oci_hook_functions(
            &prestart_hooks,
            &create_runtime_hooks,
            &sandbox_config.state,
        )
        .await?;

        // 1. if there are pre-start hook functions, network config might have been changed.
        //    We need to rescan the netns to handle the change.
        // 2. Do not scan the netns if we want no network for the VM.
        // QEMU and Cloud Hypervisor advertise network hotplug support, so
        // factory VMs using them defer network setup until after VM startup.
        // Backends without this capability retain pre-start setup.
        let config = self.resource_manager.config().await;
        if self.has_prestart_hooks(&prestart_hooks, &create_runtime_hooks)
            && !defer_network
            && !config.runtime.disable_new_netns
            && !dan_config_path(&config, &self.sid).exists()
        {
            if let Some(netns_path) = &sandbox_config.network_env.netns {
                let network_resource = NetworkConfig::NetNs(NetworkWithNetNsConfig {
                    network_model: config.runtime.internetworking_model.clone(),
                    netns_path: recordable_netns_path(&self.sid, netns_path)?,
                    queues: self
                        .hypervisor
                        .hypervisor_config()
                        .await
                        .network_info
                        .network_queues as usize,
                    network_created: sandbox_config.network_env.network_created,
                });
                // Creating the network already makes host artifacts (the
                // TAPs of pair-based endpoints), and attaching acts on the
                // host and the VM endpoint by endpoint, so the created
                // endpoints must reach the saved state before the attaching
                // starts: recovery undoes a recorded endpoint however far it
                // got, but cannot undo one it never heard of.
                let created = self
                    .resource_manager
                    .create_network(network_resource)
                    .await
                    .context("create the network");
                self.save_after(created).await?;
                let set_up = self
                    .resource_manager
                    .attach_network()
                    .await
                    .context("set up device after start vm");
                self.save_after(set_up).await?;
            }
        }

        if defer_network {
            let set_up = self
                .setup_deferred_network_after_start(sandbox_config)
                .await;
            self.save_after(set_up).await?;
        }

        // connect agent
        // set agent socket
        let address = self
            .hypervisor
            .get_agent_socket()
            .await
            .context("get agent socket")?;
        self.agent
            .start(&address)
            .await
            .context(format!("connect to address {:?}", address))?;
        let hypervisor_config = self.hypervisor.hypervisor_config().await;
        Self::reseed_rng(self.agent.as_ref(), &hypervisor_config).await?;
        Self::sync_time(self.agent.as_ref(), &hypervisor_config).await?;
        self.set_agent_policy().await.context("set agent policy")?;

        self.resource_manager
            .setup_after_start_vm()
            .await
            .context("setup device after start vm")?;

        // create sandbox in vm
        let agent_config = self.agent.agent_config().await;
        let kernel_modules = KernelModule::set_kernel_modules(agent_config.kernel_modules)?;
        let req = agent::CreateSandboxRequest {
            hostname: sandbox_config.hostname.clone(),
            dns: sandbox_config.dns.clone(),
            storages: self
                .resource_manager
                .get_storage_for_sandbox(self.shm_size)
                .await
                .context("get storages for sandbox")?,
            sandbox_pidns: false,
            sandbox_id: id.to_string(),
            guest_hook_path: self
                .hypervisor
                .hypervisor_config()
                .await
                .security_info
                .guest_hook_path,
            kernel_modules,
        };

        self.agent
            .create_sandbox(req)
            .await
            .context("create sandbox")?;

        inner.state = SandboxState::Running;
        inner.created_at = Some(std::time::SystemTime::now());

        // get and store guest details
        self.store_guest_details()
            .await
            .context("failed to store guest details")?;

        let agent = self.agent.clone();
        let sender = self.msg_sender.clone();
        let cancel_token = self.cancel_token.clone();
        let oom_notifier = self.oom_notifier.clone();

        info!(sl!(), "oom watcher start");
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = cancel_token.cancelled() => {
                        // Sandbox or VM is shutting down, gracefully exit watcher
                        info!(sl!(), "oom watcher cancelled, sandbox is stopping");
                        break;
                    }
                    res = agent.get_oom_event(agent::Empty::new()) => {
                        match res.context("get oom event") {
                            Ok(resp) => {
                                let cid = &resp.container_id;
                                warn!(sl!(), "send oom event for container {}", &cid);
                                // CRI-O reads a file rather than the event below.
                                oom_notifier.notify(cid).await;
                                let event = TaskOOM {
                                    container_id: cid.to_string(),
                                    ..Default::default()
                                };
                                let msg = Message::new(Action::Event(Arc::new(event)));
                                let lock_sender = sender.lock().await;
                                if let Err(err) = lock_sender.send(msg).await.context("send event") {
                                    error!(
                                        sl!(),
                                        "failed to send oom event for {} error {:?}", cid, err
                                    );
                                }
                            }
                            Err(err) => {
                                // Handle errors by type
                                if is_normal_oom_shutdown_error(&err) {
                                    info!(sl!(), "oom watcher exit on sandbox shutdown: {:?}", err);
                                    break;
                                } else {
                                    warn!(sl!(), "failed to get oom event error {:?}", err);
                                    continue;
                                }
                            }
                        }
                    }
                }
            }
        });

        let sandbox = self.clone();
        self.monitor
            .start(id, self.agent.clone(), move || async move {
                // Report the failure now: the stop waits for the VMM to exit,
                // which a VMM stuck in uninterruptible sleep can hold back.
                sandbox
                    .record_stop(UNKNOWN_EXIT_STATUS as u32, SystemTime::now(), false)
                    .await;
                if let Err(e) = sandbox.stop().await {
                    error!(sl!(), "failed to stop sandbox: {:?}", e);
                }
                sandbox.vmm_exit_confirmed.is_cancelled()
            });
        self.save().await.context("save state")?;

        Ok(())
    }

    /// Core function for starting a VM from a template
    ///
    /// This function is responsible for creating and starting a VM sandbox from a predefined template,
    /// serving as the core implementation of the template mechanism.
    async fn start_template(&self) -> Result<()> {
        info!(sl!(), "sandbox::start_template()"; "sandbox:" => format!("{:?}", self));
        let id = &self.sid;

        let sandbox_config = self.sandbox_config.as_ref().unwrap();

        // if sandbox is not in SandboxState::Init then return,
        // otherwise try to create sandbox
        let mut inner = self.inner.write().await;
        if inner.state != SandboxState::Init {
            return Ok(());
        }
        let selinux_label = load_oci_spec().ok().and_then(|spec| {
            spec.process()
                .as_ref()
                .and_then(|process| process.selinux_label().clone())
        });

        self.hypervisor
            .prepare_vm(
                id,
                sandbox_config.network_env.netns.clone(),
                &sandbox_config.annotations,
                selinux_label,
            )
            .await
            .context("prepare vm")?;

        // generate device and setup before start vm
        // should after hypervisor.prepare_vm
        self.setup_network_before_start_vm(sandbox_config).await?;
        let resources = self
            .prepare_for_start_sandbox(id, sandbox_config)
            .await
            .context("prepare resources before start vm")?;

        self.resource_manager
            .prepare_before_start_vm(resources)
            .await
            .context("set up device before start vm")?;

        inner.vmm_start_attempted = true;
        let started = self
            .hypervisor
            .start_vm(10_000)
            .await
            .context("start template vm");
        // Cleanup waits for a VMM's exit to be confirmed, and one that was
        // never spawned has none.
        if started.as_ref().is_err_and(|err| err.is::<VmmNotSpawned>()) {
            inner.vmm_start_attempted = false;
        }
        self.remember_vmm_process().await;
        started?;
        info!(sl!(), "vm started from template");

        let sandbox = self.clone();
        tokio::spawn(async move {
            sandbox
                .finish_vm_exit(sandbox.hypervisor.wait_vm().await)
                .await;
        });
        inner.vmm_exit_watched = true;

        Ok(())
    }

    async fn status(&self) -> Result<SandboxStatus> {
        let inner = self.inner.read().await;
        let state = inner.state.to_cri_state().to_string();

        Ok(SandboxStatus {
            sandbox_id: self.sid.clone(),
            pid: std::process::id(),
            state,
            info: std::collections::HashMap::new(),
            created_at: inner.created_at,
        })
    }

    async fn save_state(&self) -> Result<()> {
        self.save().await.map(|_| ())
    }

    async fn save_container_intents(&self, spec: &oci::Spec) -> Result<()> {
        let generation = self
            .resource_manager
            .register_container_intents(spec)
            .await
            .context("register container intents")?;
        // Only hit the disk when the spec adds something a recovery would
        // otherwise not know to remove, or an earlier save of such a record
        // failed. The confirmation is what lets the next registration skip
        // the save: a record alone could be a save that never happened. It
        // names the generation this save covers, so creates that overlap
        // confirm only their own records.
        if generation > 0 {
            self.save().await.context("save container intents")?;
            self.resource_manager
                .container_intents_saved(generation)
                .await;
        }
        Ok(())
    }

    async fn wait(&self) -> Result<SandboxExitInfo> {
        info!(sl!(), "wait sandbox");
        {
            let inner = self.inner.read().await;
            if inner.state == SandboxState::Stopped {
                return Ok(inner.exit_info.clone().unwrap_or_default());
            }
        }

        wait_sandbox_exit(&self.exit_notify_tx).await?;

        let inner = self.inner.read().await;
        Ok(inner.exit_info.clone().unwrap_or_default())
    }

    async fn stop(&self) -> Result<()> {
        // Both teardown paths reach this, and the loser would ask an already
        // reaped hypervisor to stop.
        let _stopping = self.stopping.lock().await;

        let (state, vmm_start_attempted, vmm_exit_watched) = {
            let sandbox_inner = self.inner.read().await;
            (
                sandbox_inner.state,
                sandbox_inner.vmm_start_attempted,
                sandbox_inner.vmm_exit_watched,
            )
        };

        if state == SandboxState::Stopped && self.vmm_exit_confirmed.is_cancelled() {
            return Ok(());
        }

        // Cancel the OOM watcher before tearing down the VM so it exits
        // cleanly instead of hitting ECONNRESET/EOF on a closed channel.
        self.cancel_token.cancel();

        info!(sl!(), "begin stop sandbox");
        if !vmm_start_attempted {
            // Start failed before start_vm(), so there is no VMM to stop.
            self.record_stop(0, SystemTime::now(), true).await;
            info!(sl!(), "sandbox stopped before VM start");
            return Ok(());
        }

        if state == SandboxState::Init {
            let confirmed = self.stop_vm(vmm_exit_watched).await;
            let exit_status = if confirmed {
                0
            } else {
                UNKNOWN_EXIT_STATUS as u32
            };
            self.record_stop(exit_status, SystemTime::now(), false)
                .await;
            info!(sl!(), "sandbox stopped during Init");
            return Ok(());
        }

        if !self.stop_vm(vmm_exit_watched).await {
            self.record_stop(UNKNOWN_EXIT_STATUS as u32, SystemTime::now(), false)
                .await;
            return Ok(());
        }

        // A verified exit may lack a watcher notification after identity fallback.
        if !wait_for_exit_record(self.wait(), VMM_EXIT_RECORD_GRACE)
            .await
            .context("wait for vm exit after stop")?
        {
            info!(
                sl!(),
                "no exit status from the VMM watcher within {:?}, recording {}",
                VMM_EXIT_RECORD_GRACE,
                UNKNOWN_EXIT_STATUS
            );
            self.record_stop(UNKNOWN_EXIT_STATUS as u32, SystemTime::now(), true)
                .await;
        }
        info!(sl!(), "sandbox stopped");

        Ok(())
    }

    async fn shutdown(&self) -> Result<()> {
        info!(sl!(), "shutdown");
        // The RPC has a short deadline. Keep the finalizer owned by the shim
        // so cancellation of the request cannot strand the service loop.
        if !self.shutdown_started.swap(true, Ordering::AcqRel) {
            let sandbox = self.clone();
            tokio::spawn(async move {
                // Release shutdown() waiters however this task ends.
                let _done = sandbox.shutdown_done.clone().drop_guard();
                sandbox.monitor.stop().await;
                sandbox.teardown().await;
                if let Err(err) = finish_cleanup(
                    &sandbox.vmm_exit_confirmed,
                    || {
                        let sandbox = sandbox.clone();
                        async move { sandbox.cleanup().await }
                    },
                    CLEANUP_RETRY_DELAY,
                    LATE_VM_EXIT_TIMEOUT,
                    CLEANUP_TIMEOUT,
                )
                .await
                {
                    error!(
                        sl!(),
                        "shutting down with sandbox {} resources left on the host: {err:#}",
                        sandbox.sid
                    );
                }
                sandbox.agent.stop().await;

                // The service loop must see a queued exit before Shutdown.
                drop(sandbox.publishing_exit.lock().await);
                let sender = sandbox.msg_sender.lock().await;
                if let Err(e) = sender.send(Message::new(Action::Shutdown)).await {
                    error!(sl!(), "failed to send shutdown message: {:?}", e);
                }
            });
        }
        // `shim delete` follows the reply and kills what is left in the
        // sandbox cgroup, this shim included, so reply after the teardown.
        self.shutdown_done.cancelled().await;
        Ok(())
    }

    async fn cleanup(&self) -> Result<()> {
        // Container exit and shutdown can invoke cleanup repeatedly. Completed
        // stages are skipped, and finish_cleanup() retries failures during shutdown.
        // A stop timeout does not prove that the VMM released its mounts,
        // cgroup, or rootless user. Leave them in place while it may be alive.
        if self.inner.read().await.vmm_start_attempted && !self.vmm_exit_confirmed.is_cancelled() {
            return Err(anyhow!(
                "VMM exit unconfirmed; refusing unsafe sandbox cleanup"
            ));
        }
        // Both the container exit and the shutdown RPC get here, and the one
        // that arrives later blocks rather than skipping, so the shim does not
        // exit on top of a teardown that is still running.
        let mut steps = self.cleanup_steps.lock().await;
        if steps.hypervisor && steps.resources && steps.netns && steps.rootless_runtime_dir {
            return Ok(());
        }

        let security_info = self.hypervisor.hypervisor_config().await.security_info;
        let has_initdata = !security_info.initdata.is_empty();
        let rootless_user = security_info
            .rootless_user
            .map(|user| (user.uid, user.user_name));

        let mut errors = Vec::new();
        info!(sl!(), "resource clean up");
        if !steps.resources {
            match self
                .resource_manager
                .cleanup()
                .await
                .context("resource clean up")
            {
                // A pin made before the created network reached the saved
                // state is unknown to the sweep that just ran, so sweep the
                // pin directly: the path is deterministic, and removing
                // Kata's links twice removes them once. Then release the
                // pin before the hypervisor step removes the VM directory
                // it lives in, retrying the step until both happened. A
                // sandbox that never pinned has nothing here.
                Ok(()) => match self
                    .sweep_and_release_netns_pin()
                    .await
                    .context("sweep and release the netns pin")
                {
                    Ok(()) => steps.resources = true,
                    Err(e) => errors.push(e),
                },
                Err(e) => errors.push(e),
            }
        }

        if steps.resources && !steps.hypervisor {
            info!(sl!(), "delete hypervisor");
            // The initdata image was the VM's disk and goes with it: its
            // directory is named after the sandbox, apart from the VM's own.
            // Only a sandbox configured with initdata has one.
            match self
                .hypervisor
                .cleanup()
                .await
                .context("delete hypervisor")
                .and_then(|()| {
                    if has_initdata {
                        remove_initdata_dir(&self.sid).context("remove the initdata directory")
                    } else {
                        Ok(())
                    }
                }) {
                Ok(()) => steps.hypervisor = true,
                Err(e) => errors.push(e),
            }
        }

        // A mounted rootless namespace prevents removal of the runtime directory.
        if steps.resources && steps.hypervisor && !steps.netns {
            match self.created_netns.as_deref() {
                Some(path) => match remove_netns(Path::new(path)) {
                    Ok(()) => steps.netns = true,
                    Err(e) => errors.push(e),
                },
                None => steps.netns = true,
            }
        }

        if steps.netns && !steps.rootless_runtime_dir {
            if let Some((uid, ref user_name)) = rootless_user {
                let path = vmm_user_runtime_dir(uid);
                // The hypervisor step removed the user, and a UID another
                // account holds by now is not ours to clean behind; see
                // vmm_user_runtime_dir_is_recorded().
                match vmm_user_runtime_dir_is_recorded(uid, user_name)
                    .and_then(|recorded| {
                        if recorded {
                            remove_vmm_user_runtime_dir(uid)
                        } else {
                            info!(sl!(), "uid {uid} was reassigned; {path:?} is not swept");
                            Ok(())
                        }
                    })
                    .with_context(|| {
                        format!("remove rootless runtime directory {}", path.display())
                    }) {
                    Ok(()) => steps.rootless_runtime_dir = true,
                    Err(e) => errors.push(e),
                }
            } else {
                steps.rootless_runtime_dir = true;
            }
        }

        if errors.is_empty() {
            // Everything the state recorded is gone now.
            if let Err(e) = persist::remove_from_disk(&self.sid) {
                warn!(sl!(), "failed to remove the sandbox state: {e:#}");
            }
            Ok(())
        } else {
            for error in &errors {
                error!(sl!(), "sandbox cleanup step failed: {error:#}");
            }
            // A later recovery retries from what the state records.
            if let Err(e) = self.save().await {
                warn!(sl!(), "failed to keep the sandbox state for a retry: {e:#}");
            }
            Err(anyhow!("{} sandbox cleanup step(s) failed", errors.len()))
        }
    }

    async fn rescan_network(&self) -> Result<()> {
        // One rescan at a time: every container start triggers one, and two
        // interleaved would race the netns pin below and the create.
        let _rescan = self.rescan_lock.lock().await;
        let Some(mut net_cfg) = self.netns_rescan_config().await else {
            return Ok(());
        };

        // A failed rescan step leaves the container without networking,
        // which the caller tolerates. The saves are another matter: what
        // creating the network made must reach the saved state before
        // attaching acts on the host, nothing is attached without that, and
        // a save that fails fails the start, since recovery would otherwise
        // be blind to what the rescan did.
        let mut rescan: Result<()> = Ok(());
        let mut created = false;
        if self.resource_manager.network_pending_attach().await {
            // An earlier rescan created this network and then could not save
            // or attach it. It is not replaced, since it holds the only
            // record of endpoints that may already have acted on the host;
            // resume it instead, retrying the save and the attach, so a
            // tolerated failure does not end with a running workload that
            // silently never gets its network.
            info!(sl!(), "rescan_network: resuming the created network");
            created = true;
        } else {
            match self
                .resource_manager
                .rescan_found_interfaces(&net_cfg)
                .await
            {
                Ok(false) => {}
                Err(e) => rescan = Err(e.context("network rescan poll")),
                Ok(true) => {
                    info!(
                        sl!(),
                        "rescan_network: scanning netns={}", net_cfg.netns_path
                    );
                    // The /proc reference dies with the VMM, and reused, its
                    // pid can name an unrelated process: recovery refuses to
                    // enter it. Record the namespace through a pin instead,
                    // as for an initial /proc reference; cleanup releases
                    // the pin after the sweep. A namespace that cannot be
                    // pinned gets no network: links made behind a /proc
                    // reference would outlive a recovery that cannot reach
                    // them, and the caller tolerates a failed rescan.
                    rescan = match recordable_netns_path(&self.sid, &net_cfg.netns_path) {
                        Ok(recorded) => {
                            net_cfg.netns_path = recorded;
                            self.resource_manager
                                .create_network(NetworkConfig::NetNs(net_cfg))
                                .await
                                .context("create the rescanned network")
                        }
                        Err(e) => Err(e),
                    };
                    created = rescan.is_ok();
                }
            }
        }

        self.save().await.context("save sandbox state")?;

        if created {
            rescan = async {
                self.resource_manager
                    .attach_network()
                    .await
                    .context("attach the rescanned network")?;
                self.resource_manager
                    .apply_rescanned_network()
                    .await
                    .context("apply the rescanned network to the agent")
            }
            .await;
        }
        if let Err(e) = rescan {
            error!(
                sl!(),
                "network rescan failed; container may lack networking: {:?}", e
            );
        }
        if created {
            // The attach moved the recorded endpoints past construction;
            // the state must say so, however the attach went.
            self.save().await.context("save sandbox state")?;
        }
        Ok(())
    }

    async fn wait_process(
        &self,
        cm: Arc<dyn ContainerManager>,
        process_id: ContainerProcess,
        shim_pid: u32,
    ) -> Result<()> {
        let is_sandbox_container = cm.is_sandbox_container(&process_id).await;
        let pending_exit = is_sandbox_container.then(|| PendingExit::new(&self.exit_pending));
        // Keep Shutdown behind the sandbox exit even while the agent wait is
        // pending. Other container waits must remain independent.
        let publishing_exit = if is_sandbox_container {
            Some(self.publishing_exit.lock().await)
        } else {
            None
        };
        let exit_status = cm.wait_process(&process_id).await?;
        info!(sl!(), "container process exited with {:?}", exit_status);

        let cid = process_id.container_id();
        if cid.is_empty() {
            return Err(anyhow!("container id is empty"));
        }
        let eid = process_id.exec_id();
        let id = if eid.is_empty() {
            cid.to_string()
        } else {
            eid.to_string()
        };

        // Stop health checks before teardown so VM exit does not trigger another stop.
        if is_sandbox_container {
            info!(sl!(), "stop monitor");
            self.monitor.stop().await;
        }

        // Publishing first lets containerd remove a CNI netns before a
        // rootless sandbox can detach its interfaces and remove its user.
        // For passed-through devices, it can also cut short host driver
        // restoration and leave the device on vfio-pci.
        let cleanup_before_exit = is_sandbox_container
            && (self
                .resource_manager
                .has_passthrough_network_devices()
                .await
                || self
                    .hypervisor
                    .hypervisor_config()
                    .await
                    .security_info
                    .rootless);

        if cleanup_before_exit {
            self.teardown().await;
        }

        // Otherwise publish before the teardown: containerd acts on this event,
        // and a slow guest shutdown in front of it gets the shim SIGKILLed and
        // a clean exit reported as 255.
        let event = TaskExit {
            container_id: cid.to_string(),
            id,
            pid: shim_pid,
            exit_status: exit_status.exit_code as u32,
            exited_at: option_system_time_into(exit_status.exit_time),
            special_fields: SpecialFields::new(),
        };
        let msg = Message::new(Action::Event(Arc::new(event)));
        {
            let lock_sender = self.msg_sender.lock().await;
            lock_sender.send(msg).await.context("send exit event")?;
        }
        drop(pending_exit);
        // Docker only sends ShutdownContainer once the container is removed, so
        // release everything here instead of leaking it until then.
        if is_sandbox_container && !cleanup_before_exit {
            self.teardown().await;
        }
        drop(publishing_exit);

        Ok(())
    }

    async fn wait_exit_published(&self) {
        wait_until_not_pending(self.exit_pending.subscribe()).await;
    }

    async fn agent_sock(&self) -> Result<String> {
        self.agent.agent_sock().await
    }

    async fn direct_volume_stats(&self, volume_guest_path: &str) -> Result<String> {
        let req: agent::VolumeStatsRequest = VolumeStatsRequest {
            volume_guest_path: volume_guest_path.to_string(),
        };
        let result = self
            .agent
            .get_volume_stats(req)
            .await
            .context("sandbox: failed to process direct volume stats query")?;
        Ok(result.data)
    }

    async fn direct_volume_resize(&self, resize_req: agent::ResizeVolumeRequest) -> Result<()> {
        self.agent
            .resize_volume(resize_req)
            .await
            .context("sandbox: failed to resize direct-volume")?;
        Ok(())
    }

    async fn set_iptables(&self, is_ipv6: bool, data: Vec<u8>) -> Result<Vec<u8>> {
        info!(sl!(), "sb: set_iptables invoked");
        let req = SetIPTablesRequest { is_ipv6, data };
        let resp = self
            .agent
            .set_ip_tables(req)
            .await
            .context("sandbox: failed to set iptables")?;
        Ok(resp.data)
    }

    async fn get_iptables(&self, is_ipv6: bool) -> Result<Vec<u8>> {
        info!(sl!(), "sb: get_iptables invoked");
        let req = GetIPTablesRequest { is_ipv6 };
        let resp = self
            .agent
            .get_ip_tables(req)
            .await
            .context("sandbox: failed to get iptables")?;
        Ok(resp.data)
    }

    async fn agent_metrics(&self) -> Result<String> {
        self.agent
            .get_metrics(agent::Empty::new())
            .await
            .map_err(|err| anyhow!("failed to get agent metrics {:?}", err))
            .map(|resp| resp.metrics)
    }

    async fn hypervisor_metrics(&self) -> Result<String> {
        self.hypervisor.get_hypervisor_metrics().await
    }

    async fn set_policy(&self, policy: &str) -> Result<()> {
        if policy.is_empty() {
            debug!(sl!(), "sb: set_policy skipped without policy");
            return Ok(());
        }

        info!(sl!(), "sb: set_policy invoked");
        let policy_req = SetPolicyRequest {
            policy: policy.to_string(),
        };
        self.agent
            .set_policy(policy_req)
            .await
            .context("sandbox: failed to set policy")?;

        Ok(())
    }
}

#[async_trait]
impl Persist for VirtSandbox {
    type State = crate::sandbox_persist::SandboxState;
    type ConstructorArgs = SandboxRestoreArgs;

    /// Save a state of Sandbox
    async fn save(&self) -> Result<Self::State> {
        let _saving = self.saving_state.lock().await;
        // A restored sandbox re-saves what the state said; see the field.
        let keep_abnormal = match self.restored_keep_abnormal {
            Some(recorded) => recorded,
            None => self.resource_manager.config().await.runtime.keep_abnormal,
        };
        let hypervisor_state = self.hypervisor.save_state().await?;
        let mut resource_state = self.resource_manager.save().await?;
        if resource_state.netns_path.is_none() {
            // The network is created late; until then the namespace the
            // sandbox was given is still the record's to keep, for the TAP
            // sweep of a death mid-construction.
            resource_state.netns_path = self
                .sandbox_config
                .as_ref()
                .and_then(|config| config.network_env.netns.clone());
        }
        let sandbox_state = crate::sandbox_persist::SandboxState {
            sandbox_type: VIRTCONTAINER.to_string(),
            resource: Some(resource_state),
            vmm_exit_confirmed: self.vmm_exit_confirmed.is_cancelled(),
            config_path: self.config_path.clone(),
            created_netns: self.created_netns.clone(),
            bootstrap: false,
            keep_abnormal: Some(keep_abnormal),
            hypervisor: match hypervisor_state.hypervisor_type.as_str() {
                #[cfg(all(
                    feature = "dragonball",
                    any(target_arch = "x86_64", target_arch = "aarch64")
                ))]
                HYPERVISOR_DRAGONBALL => Ok(Some(hypervisor_state)),
                #[cfg(all(
                    feature = "cloud-hypervisor",
                    any(target_arch = "x86_64", target_arch = "aarch64")
                ))]
                HYPERVISOR_NAME_CH => Ok(Some(hypervisor_state)),
                #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
                HYPERVISOR_FIRECRACKER => Ok(Some(hypervisor_state)),
                HYPERVISOR_QEMU => Ok(Some(hypervisor_state)),
                HYPERVISOR_REMOTE => Ok(Some(hypervisor_state)),
                #[cfg(all(
                    feature = "openvmm",
                    any(target_arch = "x86_64", target_arch = "aarch64")
                ))]
                HYPERVISOR_NAME_OPENVMM => Ok(Some(hypervisor_state)),
                _ => Err(anyhow!(
                    "Unsupported hypervisor {}",
                    hypervisor_state.hypervisor_type
                )),
            }?,
        };
        persist::to_disk(&sandbox_state, &self.sid)?;
        Ok(sandbox_state)
    }
    /// Restore Sandbox
    async fn restore(
        sandbox_args: Self::ConstructorArgs,
        sandbox_state: Self::State,
    ) -> Result<Self> {
        let config = sandbox_args.toml_config;
        let r = sandbox_state.resource.unwrap_or_default();
        let mut h = sandbox_state.hypervisor.unwrap_or_default();
        h.id = restored_hypervisor_id(&sandbox_args.sid, &h.id)?;
        let hypervisor = match h.hypervisor_type.as_str() {
            #[cfg(all(
                feature = "dragonball",
                any(target_arch = "x86_64", target_arch = "aarch64")
            ))]
            HYPERVISOR_DRAGONBALL => {
                let hypervisor = Arc::new(Dragonball::restore((), h).await?) as Arc<dyn Hypervisor>;
                Ok(hypervisor)
            }
            #[cfg(all(
                feature = "cloud-hypervisor",
                any(target_arch = "x86_64", target_arch = "aarch64")
            ))]
            HYPERVISOR_NAME_CH => {
                let hypervisor =
                    Arc::new(CloudHypervisor::restore((), h).await?) as Arc<dyn Hypervisor>;
                Ok(hypervisor)
            }
            #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
            HYPERVISOR_FIRECRACKER => {
                let hypervisor =
                    Arc::new(Firecracker::restore((), h).await?) as Arc<dyn Hypervisor>;
                Ok(hypervisor)
            }
            HYPERVISOR_QEMU => {
                let hypervisor = Arc::new(Qemu::restore((), h).await?) as Arc<dyn Hypervisor>;
                Ok(hypervisor)
            }
            HYPERVISOR_REMOTE => {
                let hypervisor = Arc::new(Remote::restore((), h).await?) as Arc<dyn Hypervisor>;
                Ok(hypervisor)
            }
            #[cfg(all(
                feature = "openvmm",
                any(target_arch = "x86_64", target_arch = "aarch64")
            ))]
            HYPERVISOR_NAME_OPENVMM => {
                let hypervisor = Arc::new(OpenVmm::restore((), h).await?) as Arc<dyn Hypervisor>;
                Ok(hypervisor)
            }
            _ => Err(anyhow!("Unsupported hypervisor {}", h.hypervisor_type)),
        }?;
        let agent = Arc::new(KataAgent::new(kata_types::config::Agent::default()));
        let sid = sandbox_args.sid;
        let keep_abnormal = config.runtime.keep_abnormal;
        let args = ManagerArgs {
            sid: sid.clone(),
            agent: agent.clone(),
            hypervisor: hypervisor.clone(),
            config,
        };
        let resource_manager = Arc::new(ResourceManager::restore(args, r).await?);
        let mut inner = SandboxInner::new();
        inner.vmm_start_attempted = true;
        let vmm_exit_confirmed = CancellationToken::new();
        if sandbox_state.vmm_exit_confirmed {
            vmm_exit_confirmed.cancel();
        }
        Ok(Self {
            sid: sid.to_string(),
            msg_sender: Arc::new(Mutex::new(sandbox_args.sender)),
            inner: Arc::new(RwLock::new(inner)),
            agent,
            hypervisor,
            resource_manager,
            monitor: Arc::new(HealthCheck::new(true, keep_abnormal)),
            exit_notify_tx: watch::channel(false).0,
            sandbox_config: None,
            shm_size: DEFAULT_SHM_SIZE,
            factory: None,
            cancel_token: CancellationToken::default(),
            // A restored sandbox is handed back its containers by the shim, so
            // this starts out empty and fills up as they are created again.
            oom_notifier: Arc::new(CrioOomNotifier::default()),
            stopping: Arc::new(Mutex::new(())),
            rescan_lock: Arc::new(Mutex::new(())),
            cleanup_steps: Arc::new(Mutex::new(CleanupSteps::default())),
            shutdown_started: Arc::new(AtomicBool::new(false)),
            shutdown_done: CancellationToken::new(),
            teardown_started: Arc::new(AtomicBool::new(false)),
            publishing_exit: Arc::new(Mutex::new(())),
            exit_pending: Arc::new(watch::channel(false).0),
            vmm_exit_confirmed,
            vmm_process: Arc::new(RwLock::new(None)),
            config_path: sandbox_state.config_path,
            created_netns: sandbox_state.created_netns,
            saving_state: Arc::new(Mutex::new(())),
            restored_keep_abnormal: sandbox_state.keep_abnormal,
        })
    }
}

#[cfg(test)]
mod netns_pin_tests {
    use super::*;

    #[test]
    fn a_path_that_outlives_its_process_is_recorded_as_given() {
        for path in ["/run/netns/cni-1", "/proc/self/ns/net", ""] {
            assert_eq!(recordable_netns_path("sid", path).unwrap(), path);
        }
    }

    #[test]
    fn a_proc_reference_is_recorded_through_a_pin() {
        if !nix::unistd::geteuid().is_root() {
            // Pinning takes a bind mount and unshare(CLONE_NEWNET).
            return;
        }
        let sid = format!("netns-pin-test-{}", std::process::id());
        let pin = netns_pin_path(&sid);
        std::fs::create_dir_all(pin.parent().unwrap()).unwrap();

        let (path_tx, path_rx) = std::sync::mpsc::channel();
        let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
        let handle = std::thread::spawn(move || {
            nix::sched::unshare(nix::sched::CloneFlags::CLONE_NEWNET).unwrap();
            let proc_tid_netns = format!("/proc/{}/ns/net", nix::unistd::gettid());
            path_tx.send(proc_tid_netns).unwrap();
            let _ = done_rx.recv();
        });

        let proc_netns = path_rx.recv().unwrap();
        let res = recordable_netns_path(&sid, &proc_netns);
        drop(done_tx);
        handle.join().unwrap();

        let recorded = res.unwrap();
        assert_eq!(recorded, pin.to_string_lossy());
        assert!(is_pinned_netns(&pin));
        assert!(!is_host_netns(&pin).unwrap());

        remove_netns(&pin).unwrap();
        std::fs::remove_dir(pin.parent().unwrap()).unwrap();
    }

    #[test]
    fn a_proc_reference_to_host_netns_is_rejected_without_pinning() {
        let sid = format!("netns-pin-host-reject-{}", std::process::id());
        let pin = netns_pin_path(&sid);
        let host_proc_netns = format!("/proc/{}/ns/net", std::process::id());

        let err = recordable_netns_path(&sid, &host_proc_netns).unwrap_err();
        assert!(
            err.to_string().contains("Host networking requested"),
            "unexpected error: {:#}",
            err
        );
        assert!(!is_pinned_netns(&pin));
        assert!(!pin.exists());
    }

    #[test]
    fn verify_pinned_netns_not_host_releases_host_pin() {
        if !nix::unistd::geteuid().is_root() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let pin = dir.path().join("netns-pin");
        pin_netns(Path::new("/proc/self/ns/net"), &pin).unwrap();
        assert!(is_pinned_netns(&pin));

        let err = verify_pinned_netns_not_host(&pin, "/proc/1/ns/net").unwrap_err();
        assert!(
            err.to_string().contains("Host networking requested"),
            "unexpected error: {:#}",
            err
        );
        assert!(!is_pinned_netns(&pin));
        assert!(!pin.exists());
    }

    #[test]
    fn should_rescan_netns_rejects_host_and_missing_paths() {
        assert!(!should_rescan_netns("/proc/self/ns/net"));
        assert!(!should_rescan_netns(&format!(
            "/proc/{}/ns/net",
            std::process::id()
        )));
        assert!(!should_rescan_netns("/proc/0/ns/net"));
    }

    #[test]
    fn should_rescan_netns_allows_isolated_namespace() {
        if !nix::unistd::geteuid().is_root() {
            return;
        }
        let allowed = std::thread::spawn(|| {
            nix::sched::unshare(nix::sched::CloneFlags::CLONE_NEWNET).unwrap();
            let thread_netns = format!(
                "/proc/{}/task/{}/ns/net",
                nix::unistd::getpid(),
                nix::unistd::gettid()
            );
            should_rescan_netns(&thread_netns)
        })
        .join()
        .unwrap();
        assert!(allowed);
    }
}

#[cfg(test)]
mod pending_exit_tests {
    use super::*;

    #[rstest::rstest]
    #[case::saved_before_prepare_vm("", Some("sid"))]
    #[case::saved_after_prepare_vm("sid", Some("sid"))]
    #[case::another_sandbox("other", None)]
    fn restored_hypervisor_id_is_never_empty(#[case] saved: &str, #[case] expected: Option<&str>) {
        assert_eq!(
            restored_hypervisor_id("sid", saved).ok().as_deref(),
            expected
        );
    }

    #[tokio::test]
    async fn wait_does_not_block_without_a_watched_exit() {
        let (exit_pending, _) = watch::channel(false);
        timeout(
            Duration::from_secs(1),
            wait_until_not_pending(exit_pending.subscribe()),
        )
        .await
        .expect("nothing is pending");
    }

    #[tokio::test]
    async fn wait_is_held_until_the_exit_is_published() {
        let (exit_pending, _) = watch::channel(false);
        let pending_exit = PendingExit::new(&exit_pending);
        let wait = tokio::spawn(wait_until_not_pending(exit_pending.subscribe()));

        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!wait.is_finished(), "wait ran ahead of the exit");

        drop(pending_exit);
        timeout(Duration::from_secs(1), wait)
            .await
            .expect("wait released once the exit is published")
            .unwrap();
    }

    #[tokio::test]
    async fn failed_exit_publication_still_releases_wait() {
        async fn fails(exit_pending: &watch::Sender<bool>) -> Result<()> {
            let _pending_exit = PendingExit::new(exit_pending);
            Err(anyhow!("send exit event"))
        }

        let (exit_pending, _) = watch::channel(false);
        assert!(fails(&exit_pending).await.is_err());
        timeout(
            Duration::from_secs(1),
            wait_until_not_pending(exit_pending.subscribe()),
        )
        .await
        .expect("error path released the wait");
    }
}

#[cfg(test)]
mod stop_vm_tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    fn counting_cleanup(
        attempts: &Arc<AtomicUsize>,
        failures: usize,
    ) -> impl FnMut() -> std::future::Ready<Result<()>> {
        let attempts = attempts.clone();
        move || {
            std::future::ready(if attempts.fetch_add(1, Ordering::AcqRel) < failures {
                Err(anyhow!("temporary cleanup failure"))
            } else {
                Ok(())
            })
        }
    }

    #[tokio::test]
    async fn cleanup_retries_until_it_succeeds() {
        let confirmed = CancellationToken::new();
        confirmed.cancel();
        let attempts = Arc::new(AtomicUsize::new(0));

        finish_cleanup(
            &confirmed,
            counting_cleanup(&attempts, 2),
            Duration::from_millis(1),
            Duration::from_secs(1),
            Duration::from_secs(1),
        )
        .await
        .unwrap();
        assert_eq!(attempts.load(Ordering::Acquire), 3);
    }

    #[tokio::test]
    async fn persistent_cleanup_failure_gives_up_with_the_last_error() {
        let confirmed = CancellationToken::new();
        confirmed.cancel();
        let attempts = Arc::new(AtomicUsize::new(0));

        let err = timeout(
            Duration::from_secs(1),
            finish_cleanup(
                &confirmed,
                counting_cleanup(&attempts, usize::MAX),
                Duration::from_millis(1),
                Duration::from_secs(1),
                Duration::from_millis(50),
            ),
        )
        .await
        .expect("cleanup retries must be bounded")
        .unwrap_err();
        assert!(format!("{err:#}").contains("temporary cleanup failure"));
        assert!(attempts.load(Ordering::Acquire) > 1);
    }

    #[tokio::test]
    async fn blocked_cleanup_attempt_is_bounded() {
        let confirmed = CancellationToken::new();
        confirmed.cancel();

        let err = timeout(
            Duration::from_secs(1),
            finish_cleanup(
                &confirmed,
                std::future::pending::<Result<()>>,
                Duration::from_millis(1),
                Duration::from_secs(1),
                Duration::from_millis(50),
            ),
        )
        .await
        .expect("a blocked cleanup must not hold the shim")
        .unwrap_err();
        assert!(format!("{err:#}").contains("still blocked"));
    }

    #[tokio::test]
    async fn late_exit_runs_cleanup_only_after_confirmation() {
        let confirmed = CancellationToken::new();
        let attempts = Arc::new(AtomicUsize::new(0));
        let pending = finish_cleanup(
            &confirmed,
            counting_cleanup(&attempts, 0),
            Duration::from_millis(1),
            Duration::from_secs(1),
            Duration::from_secs(1),
        );
        tokio::pin!(pending);

        assert!(timeout(Duration::from_millis(20), &mut pending)
            .await
            .is_err());
        assert_eq!(attempts.load(Ordering::Acquire), 0);
        confirmed.cancel();
        pending.await.unwrap();
        assert_eq!(attempts.load(Ordering::Acquire), 1);
    }

    #[tokio::test]
    async fn late_exit_timeout_leaves_cleanup_unstarted() {
        let confirmed = CancellationToken::new();
        let attempts = Arc::new(AtomicUsize::new(0));

        assert!(finish_cleanup(
            &confirmed,
            counting_cleanup(&attempts, 0),
            Duration::from_millis(1),
            Duration::from_millis(20),
            Duration::from_secs(1),
        )
        .await
        .is_err());
        assert_eq!(attempts.load(Ordering::Acquire), 0);
    }

    #[tokio::test]
    async fn confirmed_exit_does_not_wait_forever_for_watcher_record() {
        let recorded = timeout(
            Duration::from_secs(1),
            wait_for_exit_record(
                std::future::pending::<Result<SandboxExitInfo>>(),
                Duration::from_millis(20),
            ),
        )
        .await
        .expect("watcher wait must remain bounded")
        .unwrap();
        assert!(!recorded);
    }

    #[tokio::test]
    async fn confirmed_exit_keeps_watcher_record_when_available() {
        assert!(wait_for_exit_record(
            async { Ok(SandboxExitInfo::default()) },
            Duration::from_secs(1),
        )
        .await
        .unwrap());
    }

    #[tokio::test]
    async fn successful_stop_waits_for_watcher_confirmation() {
        let confirmed = CancellationToken::new();
        let stop = stop_vm_with_confirmation(
            async { Ok(()) },
            &confirmed,
            None,
            true,
            Duration::from_millis(100),
        );
        tokio::pin!(stop);

        assert!(timeout(Duration::from_millis(20), &mut stop).await.is_err());
        assert!(!confirmed.is_cancelled());
        confirmed.cancel();
        assert!(stop.await);
    }

    #[tokio::test]
    async fn successful_stop_without_confirmed_exit_is_not_safe_for_cleanup() {
        let confirmed = CancellationToken::new();
        assert!(
            !stop_vm_with_confirmation(
                async { Ok(()) },
                &confirmed,
                None,
                true,
                Duration::from_millis(20),
            )
            .await
        );
        assert!(!confirmed.is_cancelled());
    }

    #[tokio::test]
    async fn failed_stop_without_watcher_uses_saved_process_identity() {
        let mut child = tokio::process::Command::new("sleep")
            .arg("60")
            .spawn()
            .unwrap();
        let identity = VmmProcessIdentity::capture(child.id().unwrap()).unwrap();
        let confirmed = CancellationToken::new();

        assert!(
            stop_vm_with_confirmation(
                async { Err(anyhow!("no child handle")) },
                &confirmed,
                Some(identity),
                false,
                Duration::from_secs(2),
            )
            .await
        );
        assert!(confirmed.is_cancelled());
        child.wait().await.unwrap();
    }

    #[tokio::test]
    async fn unreaped_vmm_from_failed_start_is_confirmed_through_identity() {
        let mut child = tokio::process::Command::new("true").spawn().unwrap();
        let pid = child.id().unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !std::fs::read_to_string(format!("/proc/{pid}/stat"))
            .unwrap()
            .contains(") Z ")
        {
            assert!(std::time::Instant::now() < deadline, "VMM did not exit");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let identity = VmmProcessIdentity::capture(pid).unwrap();
        let confirmed = CancellationToken::new();

        assert!(
            stop_vm_with_confirmation(
                async { Ok(()) },
                &confirmed,
                Some(identity),
                false,
                Duration::from_secs(2),
            )
            .await
        );
        assert!(confirmed.is_cancelled());
        child.wait().await.unwrap();
    }

    #[tokio::test]
    async fn failed_stop_with_watcher_uses_saved_process_identity() {
        let mut child = tokio::process::Command::new("sleep")
            .arg("60")
            .spawn()
            .unwrap();
        let identity = VmmProcessIdentity::capture(child.id().unwrap()).unwrap();
        let confirmed = CancellationToken::new();

        assert!(
            stop_vm_with_confirmation(
                async { Err(anyhow!("hypervisor stop failed")) },
                &confirmed,
                Some(identity),
                true,
                Duration::from_secs(2),
            )
            .await
        );
        assert!(confirmed.is_cancelled());
        child.wait().await.unwrap();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    const NOTIFY_TIMEOUT: Duration = Duration::from_secs(5);

    #[test]
    fn a_start_that_spawned_no_vmm_is_told_apart_under_its_context() {
        let not_spawned = Err::<(), _>(anyhow::Error::new(VmmNotSpawned(anyhow!("held"))))
            .context("start vm")
            .unwrap_err();
        let failed = anyhow!("held").context("start vm");

        assert!(not_spawned.is::<VmmNotSpawned>());
        assert!(!failed.is::<VmmNotSpawned>());
    }

    #[tokio::test]
    async fn test_sandbox_exit_reaches_a_waiter_that_subscribes_afterwards() {
        // As in VirtSandbox::new(): nobody holds a receiver when the stop is
        // announced.
        let (exit_notify_tx, _) = watch::channel(false);

        notify_sandbox_exit(&exit_notify_tx);

        tokio::time::timeout(NOTIFY_TIMEOUT, wait_sandbox_exit(&exit_notify_tx))
            .await
            .expect("a stop announced before the waiter subscribed is lost")
            .unwrap();
    }

    #[tokio::test]
    async fn test_sandbox_exit_wakes_a_waiter_that_subscribed_before() {
        let (exit_notify_tx, _) = watch::channel(false);

        let waiter = {
            let exit_notify_tx = exit_notify_tx.clone();
            tokio::spawn(async move { wait_sandbox_exit(&exit_notify_tx).await })
        };
        while exit_notify_tx.receiver_count() == 0 {
            tokio::task::yield_now().await;
        }

        notify_sandbox_exit(&exit_notify_tx);

        tokio::time::timeout(NOTIFY_TIMEOUT, waiter)
            .await
            .expect("the waiter was not woken by the stop")
            .unwrap()
            .unwrap();
    }
}
