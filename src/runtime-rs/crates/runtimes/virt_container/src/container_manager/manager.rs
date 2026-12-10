// Copyright (c) 2019-2022 Alibaba Cloud
// Copyright (c) 2019-2022 Ant Group
//
// SPDX-License-Identifier: Apache-2.0
//

mod checkpoint_restore;

#[cfg(test)]
use checkpoint_restore::validate_reconnect_only_host_directory_mount_options;
use checkpoint_restore::{ColdRestoreState, PendingRestoredTask};

use anyhow::{anyhow, Context, Result};
use async_trait::async_trait;

use std::{collections::HashMap, sync::Arc};

use agent::Agent;
use common::{
    error::Error,
    types::{
        ContainerConfig, ContainerID, ContainerProcess, ExecProcessRequest, KillRequest,
        ProcessExitStatus, ProcessStateInfo, ProcessStatus, ProcessType,
        ReconnectOnlyHostDirectory, ResizePTYRequest, ShutdownRequest, StatsInfo, UpdateRequest,
        PID,
    },
    ContainerManager,
};
use hypervisor::Hypervisor;
use oci::Process as OCIProcess;
use oci_spec::runtime as oci;
use resource::ResourceManager;
use runtime_spec as spec;
use tokio::sync::{OnceCell, RwLock};
use tracing::instrument;

use kata_sys_util::{hooks::HookStates, netns::NetnsGuard};
use kata_types::annotations::KATA_ANNO_CFG_RUNTIME_ENVD;

use crate::container_manager::{is_termination_signal, restoring_container_error};
use crate::oom::CrioOomNotifier;

use super::{logger_with_process, Container};

pub struct VirtContainerManager {
    sid: String,
    pid: u32,
    containers: Arc<RwLock<HashMap<String, Container>>>,
    pending_restored_tasks: Arc<RwLock<HashMap<String, PendingRestoredTask>>>,
    resource_manager: Arc<ResourceManager>,
    agent: Arc<dyn Agent>,
    hypervisor: Arc<dyn Hypervisor>,
    vmm_master_tid: OnceCell<u32>,
    oom_notifier: Arc<CrioOomNotifier>,
    sandbox_annotations: HashMap<String, String>,
    sandbox_files: Vec<&'static str>,
}

impl std::fmt::Debug for VirtContainerManager {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VirtContainerManager")
            .field("sid", &self.sid)
            .field("pid", &self.pid)
            .finish()
    }
}

fn from_hooks(hooks: &Option<Vec<oci::Hook>>) -> &[oci::Hook] {
    match hooks {
        Some(hooks_vec) => hooks_vec.as_slice(),
        None => &[],
    }
}

impl VirtContainerManager {
    pub fn new(
        sid: &str,
        pid: u32,
        agent: Arc<dyn Agent>,
        hypervisor: Arc<dyn Hypervisor>,
        resource_manager: Arc<ResourceManager>,
        oom_notifier: Arc<CrioOomNotifier>,
        sandbox_annotations: HashMap<String, String>,
    ) -> Self {
        Self {
            sid: sid.to_string(),
            pid,
            containers: Default::default(),
            pending_restored_tasks: Default::default(),
            resource_manager,
            agent,
            hypervisor,
            vmm_master_tid: OnceCell::new(),
            oom_notifier,
            sandbox_annotations,
            sandbox_files: Vec::new(),
        }
    }

    pub fn with_sandbox_files(mut self, sandbox_files: Vec<&'static str>) -> Self {
        self.sandbox_files = sandbox_files;
        self
    }

    async fn get_vmm_master_tid(&self) -> Result<u32> {
        self.vmm_master_tid
            .get_or_try_init(|| self.hypervisor.get_vmm_master_tid())
            .await
            .copied()
    }
}

#[async_trait]
impl ContainerManager for VirtContainerManager {
    #[instrument]
    async fn create_container(
        &self,
        mut config: ContainerConfig,
        mut spec: oci::Spec,
    ) -> Result<PID> {
        // RestoreSandbox records the exact new task IDs. Bind an ordinary
        // Task.Create only when its ID is in that pending restore inventory.
        let (pending_cold, pending_writable, pending_host_directories, has_pending_restore) = {
            let pending = self.pending_restored_tasks.read().await;
            let has_pending_restore = !pending.is_empty();
            match pending.get(&config.container_id) {
                Some(PendingRestoredTask::FullVm { .. }) => {
                    (Some(false), None, Vec::new(), has_pending_restore)
                }
                Some(PendingRestoredTask::ColdRootfs {
                    state:
                        ColdRestoreState::Ready {
                            prepared,
                            reconnect_only_host_directories,
                        },
                }) => (
                    Some(true),
                    Some(prepared.clone()),
                    reconnect_only_host_directories.clone(),
                    has_pending_restore,
                ),
                Some(PendingRestoredTask::ColdRootfs {
                    state: ColdRestoreState::Applying,
                }) => {
                    return Err(anyhow!(
                        "writable-rootfs restore task {} is already applying",
                        config.container_id
                    ));
                }
                Some(PendingRestoredTask::ColdRootfs {
                    state: ColdRestoreState::Failed(reason),
                }) => {
                    return Err(anyhow!(
                        "writable-rootfs restore task {} failed: {reason}",
                        config.container_id
                    ));
                }
                None => (None, None, Vec::new(), has_pending_restore),
            }
        };
        if pending_cold == Some(false) {
            return self.bind_restored_container(config, spec).await;
        }
        if pending_cold.is_none() && has_pending_restore {
            return Err(anyhow!(
                "container {} is not in the pending restore inventory",
                config.container_id
            ));
        }
        if pending_cold != Some(true)
            && self
                .containers
                .read()
                .await
                .contains_key(&config.container_id)
        {
            return Err(anyhow!("container {} already exists", config.container_id));
        }

        let result: Result<PID> = async {
            if let Some(backing) = pending_writable.as_ref() {
                self.apply_cold_restore_before_create(
                    &mut config,
                    &spec,
                    backing,
                    &pending_host_directories,
                )
                .await?;
            }
            let vmm_master_tid = self.get_vmm_master_tid().await?;

            let mut container = Container::new(
                vmm_master_tid,
                config.clone(),
                spec.clone(),
                self.agent.clone(),
                self.resource_manager.clone(),
                self.hypervisor.get_passfd_listener_addr().await.ok(),
            )
            .await
            .context("new container")?;

            // CreateContainer Hooks:
            // * should be run in vmm namespace (hook path in runtime namespace)
            // * should be run after the vm is started, before container is created, and after CreateRuntime Hooks
            // * spec details: https://github.com/opencontainers/runtime-spec/blob/c1662686cff159595277b79322d0272f5182941b/config.md#createcontainer-hooks
            let hook_result: Result<()> = async {
                let vmm_ns_path = self.hypervisor.get_ns_path().await?;
                let vmm_netns_path = format!("{}/{}", vmm_ns_path, "net");
                let state = spec::State {
                    version: spec.version().clone(),
                    id: config.container_id.clone(),
                    status: spec::ContainerState::Creating,
                    pid: vmm_master_tid as i32,
                    bundle: config.bundle.clone(),
                    annotations: spec.annotations().clone().unwrap_or_default(),
                };
                let _netns_guard = NetnsGuard::new(&vmm_netns_path).context("vmm netns guard")?;
                if let Some(hooks) = spec.hooks().as_ref() {
                    let mut create_container_hook_states = HookStates::new();
                    create_container_hook_states
                        .execute_hooks(from_hooks(hooks.create_container()), Some(state))?;
                }
                Ok(())
            }
            .await;
            if let Err(error) = hook_result {
                if let Err(cleanup_error) = container.cleanup().await {
                    warn!(
                        sl!(),
                        "failed to cleanup container after create hook: {:?}", cleanup_error
                    );
                }
                return Err(error);
            }

            self.oom_notifier
                .track(&config.container_id, &config.bundle, &spec)
                .await;

            let envd_request = self
                .sandbox_annotations
                .get(KATA_ANNO_CFG_RUNTIME_ENVD)
                .map(String::as_str);
            crate::envd::inject_if_enabled(&mut spec, envd_request);

            let mut containers = self.containers.write().await;
            let create_result = container.create(spec, &self.sandbox_files).await;
            if let Err(e) = create_result {
                if let Err(inner_e) = container.cleanup().await {
                    warn!(sl!(), "failed to cleanup container {:?}", inner_e);
                }
                self.oom_notifier.forget(&config.container_id).await;

                return Err(e);
            }

            if pending_cold == Some(true) {
                let mut pending = self.pending_restored_tasks.write().await;
                if !matches!(
                    pending.get(&config.container_id),
                    Some(PendingRestoredTask::ColdRootfs {
                        state: ColdRestoreState::Applying
                    })
                ) {
                    return Err(anyhow!("writable-rootfs restore task left applying state"));
                }
                containers.insert(container.container_id.to_string(), container);
                pending.remove(&config.container_id);
            } else {
                containers.insert(container.container_id.to_string(), container);
            }
            Ok(PID {
                pid: vmm_master_tid,
            })
        }
        .await;
        if let Err(ref error) = result {
            if pending_cold == Some(true) {
                if let Some(PendingRestoredTask::ColdRootfs { state }) = self
                    .pending_restored_tasks
                    .write()
                    .await
                    .get_mut(&config.container_id)
                {
                    state.fail(format!("{error:#}"));
                }
            }
        }
        result
    }

    #[instrument]
    async fn close_process_io(&self, process: &ContainerProcess) -> Result<()> {
        let containers = self.containers.read().await;
        let container_id = &process.container_id.to_string();
        let c = containers
            .get(container_id)
            .ok_or_else(|| Error::ContainerNotFound(container_id.clone()))?;

        c.close_io(process).await.context("close io")?;
        Ok(())
    }

    #[instrument]
    async fn delete_process(&self, process: &ContainerProcess) -> Result<ProcessStateInfo> {
        let container_id = &process.container_id.container_id;
        match process.process_type {
            ProcessType::Container => {
                let mut containers = self.containers.write().await;
                let c = match containers.get_mut(container_id) {
                    Some(container) => container,
                    None => {
                        let pending = self
                            .pending_restored_tasks
                            .read()
                            .await
                            .contains_key(container_id);
                        return Err(restoring_container_error(container_id, pending).into());
                    }
                };

                c.discard_unstarted_restored()
                    .await
                    .context("discard unstarted VM-restored container")?;

                let mut c = containers
                    .remove(container_id)
                    .ok_or_else(|| Error::ContainerNotFound(container_id.to_string()))?;
                // Returning an error here blocks containerd from processing the exit
                // and reaching sandbox teardown, so report the cleanup failure and continue.
                if let Err(e) = c.finish_cleanup().await {
                    error!(
                        sl!(),
                        "failed to finish cleanup of container {}: {:?}", container_id, e
                    );
                }

                // A task that never started has no exit-driven cleanup to release its mounts.
                let status = c.state_process(process).await.context("state process")?;
                if status.status == ProcessStatus::Created {
                    if let Err(e) = c.cleanup().await {
                        warn!(
                            logger_with_process(process),
                            "failed to clean up container deleted before start: {:?}", e
                        );
                    }
                }

                // Poststop Hooks:
                // * should be run in runtime namespace
                // * should be run after the container is deleted but before delete operation returns
                // * spec details: https://github.com/opencontainers/runtime-spec/blob/c1662686cff159595277b79322d0272f5182941b/config.md#poststop
                let c_spec = c.spec().await;

                let vmm_pid = self.get_vmm_master_tid().await?;
                let state = spec::State {
                    version: c_spec.version().clone(),
                    id: c.container_id.to_string(),
                    status: spec::ContainerState::Stopped,
                    pid: vmm_pid as i32,
                    bundle: c.config().await.bundle,
                    annotations: c_spec.annotations().clone().unwrap_or_default(),
                };
                if let Some(hooks) = c_spec.hooks().as_ref() {
                    let mut poststop_hook_states = HookStates::new();
                    poststop_hook_states
                        .execute_hooks(from_hooks(hooks.poststop()), Some(state))?;
                }

                let state = c.state_process(process).await.context("state process")?;
                containers.remove(container_id);

                Ok(state)
            }
            ProcessType::Exec => {
                let containers = self.containers.read().await;
                let c = containers
                    .get(container_id)
                    .ok_or_else(|| Error::ContainerNotFound(container_id.to_string()))?;
                let state = c.state_process(process).await.context("state process");
                c.delete_exec_process(process)
                    .await
                    .context("delete process")?;
                return state;
            }
        }
    }

    #[instrument]
    async fn exec_process(&self, req: ExecProcessRequest) -> Result<()> {
        if req.spec_type_url.is_empty() {
            return Err(anyhow!("invalid type url"));
        }
        let mut oci_process: OCIProcess =
            serde_json::from_slice(&req.spec_value).context("serde from slice")?;

        oci_process.set_apparmor_profile(None);
        oci_process.set_capabilities(None);

        // CRI-O derives an exec's process from the container's, so a container
        // declaring tty: true asks for a terminal the exec never wanted. Only
        // req.terminal says how the streams are copied, so it decides here too.
        oci_process.set_terminal(Some(req.terminal));

        let containers = self.containers.read().await;
        let container_id = &req.process.container_id.container_id;
        let c = containers
            .get(container_id)
            .ok_or_else(|| Error::ContainerNotFound(container_id.clone()))?;
        c.exec_process(
            &req.process,
            req.stdin,
            req.stdout,
            req.stderr,
            req.terminal,
            oci_process,
        )
        .await
        .context("container exec")
    }

    #[instrument]
    async fn kill_process(&self, req: &KillRequest) -> Result<()> {
        let containers = self.containers.read().await;
        let container_id = &req.process.container_id.container_id;

        // According to CRI specs, kubelet will call StopPodSandbox()
        // at least once before calling RemovePodSandbox and this call
        // is idempotent. It must not return an error if all relevant
        // resources have already been reclaimed
        let c = match containers.get(container_id) {
            Some(c) => c,
            None => {
                // Container already removed - this is OK for SIGKILL/SIGTERM
                if is_termination_signal(req.signal) {
                    warn!(
                        sl!(),
                        "Signal {} ignored due to container not existing", req.signal;
                        "container" => container_id,
                        "signal" => req.signal
                    );
                    return Ok(());
                }
                return Err(Error::ContainerNotFound(container_id.clone()).into());
            }
        };

        // According to CRI specs, kubelet will call StopPodSandbox()
        // at least once before calling RemovePodSandbox, and this call
        // is idempotent, and must not return an error if all relevant
        // resources have already been reclaimed. And in that call it will
        // send a SIGKILL signal first to try to stop the container, thus
        // once the container has terminated, here should ignore this signal
        // and return directly.
        //
        // When the VM/agent is dead (e.g., QEMU killed externally), the ttrpc
        // connection will fail with AgentConnectionClosed error.
        // Additionally, if the container's init process is already gone, the
        // agent returns ProcessAlreadyTerminated error.
        // For SIGKILL/SIGTERM, we should treat these as success since the
        // container is effectively terminated.
        c.kill_process(self.containers.clone(), &req.process, req.signal, req.all)
            .await
            .or_else(|err| {
                let is_term_signal = is_termination_signal(req.signal);

                // Check for typed errors using downcast_ref
                let is_expected_error = matches!(
                    err.downcast_ref::<Error>(),
                    Some(Error::AgentConnectionClosed) | Some(Error::ProcessAlreadyTerminated)
                );

                if is_term_signal && is_expected_error {
                    warn!(
                        sl!(),
                        "Signal encounters expected error, VM/process already terminated";
                        "container" => container_id,
                        "process" => ?&req.process,
                        "signal" => req.signal,
                    );
                    Ok(())
                } else {
                    Err(err)
                }
            })
    }

    #[instrument]
    async fn wait_process(&self, process: &ContainerProcess) -> Result<ProcessExitStatus> {
        let logger = logger_with_process(process);

        let containers = self.containers.read().await;
        let container_id = &process.container_id.container_id;
        let c = containers
            .get(container_id)
            .ok_or_else(|| Error::ContainerNotFound(container_id.clone()))?;
        let (watcher, status) = c.wait_process(process).await.context("wait")?;
        drop(containers);

        match watcher {
            Some(mut watcher) => {
                info!(logger, "begin wait exit");
                while watcher.changed().await.is_ok() {}
                info!(logger, "end wait exited");
            }
            None => {
                warn!(logger, "failed to find watcher for wait process");
            }
        }

        let status = status.read().await;

        info!(logger, "wait process exit status {:?}", status);

        Ok(status.clone())
    }

    #[instrument]
    async fn start_process(&self, process: &ContainerProcess) -> Result<PID> {
        let containers = self.containers.read().await;
        let container_id = &process.container_id.container_id;
        let c = containers
            .get(container_id)
            .ok_or_else(|| Error::ContainerNotFound(container_id.clone()))?;
        c.start(self.containers.clone(), process)
            .await
            .context("start")?;

        // Poststart Hooks:
        // * should be run in runtime namespace
        // * should be run after user-specific command is executed but before start operation returns
        // * spec details: https://github.com/opencontainers/runtime-spec/blob/c1662686cff159595277b79322d0272f5182941b/config.md#poststart
        let c_spec = c.spec().await;
        let vmm_master_tid = self.get_vmm_master_tid().await?;
        let state = spec::State {
            version: c_spec.version().clone(),
            id: c.container_id.to_string(),
            status: spec::ContainerState::Running,
            pid: vmm_master_tid as i32,
            bundle: c.config().await.bundle,
            annotations: c_spec.annotations().clone().unwrap_or_default(),
        };
        if let Some(hooks) = c_spec.hooks().as_ref() {
            let mut poststart_hook_states = HookStates::new();
            poststart_hook_states.execute_hooks(from_hooks(hooks.poststart()), Some(state))?;
        }

        Ok(PID {
            pid: vmm_master_tid,
        })
    }

    #[instrument]
    async fn state_process(&self, process: &ContainerProcess) -> Result<ProcessStateInfo> {
        let containers = self.containers.read().await;
        let container_id = &process.container_id.container_id;

        // When using Sandbox API, the sandbox container (container_id == sandbox_id)
        // is not stored in the containers map. Return a synthetic state for it.
        if let Some(c) = containers.get(container_id) {
            c.state_process(process).await.context("state process")
        } else if container_id == &self.sid {
            let vmm_pid = self.get_vmm_master_tid().await?;
            Ok(ProcessStateInfo {
                container_id: self.sid.clone(),
                exec_id: String::new(),
                pid: PID { pid: vmm_pid },
                bundle: String::new(),
                stdin: None,
                stdout: None,
                stderr: None,
                terminal: false,
                status: ProcessStatus::Running,
                exit_status: 0,
                exited_at: None,
            })
        } else {
            Err(Error::ContainerNotFound(container_id.clone()).into())
        }
    }

    #[instrument]
    async fn pause_container(&self, id: &ContainerID) -> Result<()> {
        let containers = self.containers.read().await;
        let c = containers
            .get(&id.container_id)
            .ok_or_else(|| Error::ContainerNotFound(id.container_id.clone()))?;
        c.pause().await.context("pause")?;
        Ok(())
    }

    #[instrument]
    async fn resume_container(&self, id: &ContainerID) -> Result<()> {
        let containers = self.containers.read().await;
        let c = containers
            .get(&id.container_id)
            .ok_or_else(|| Error::ContainerNotFound(id.container_id.clone()))?;
        c.resume().await.context("resume")?;
        Ok(())
    }

    #[instrument]
    async fn resize_process_pty(&self, req: &ResizePTYRequest) -> Result<()> {
        let containers = self.containers.read().await;
        let c = containers
            .get(&req.process.container_id.container_id)
            .ok_or_else(|| {
                Error::ContainerNotFound(req.process.container_id.container_id.clone())
            })?;
        c.resize_pty(&req.process, req.width, req.height)
            .await
            .context("resize pty")?;
        Ok(())
    }

    #[instrument]
    async fn stats_container(&self, id: &ContainerID) -> Result<StatsInfo> {
        let containers = self.containers.read().await;
        let c = containers
            .get(&id.container_id)
            .ok_or_else(|| Error::ContainerNotFound(id.container_id.clone()))?;
        let stats = c.stats().await.context("stats")?;
        Ok(StatsInfo::from(stats))
    }

    #[instrument]
    async fn update_container(&self, req: UpdateRequest) -> Result<()> {
        let resource = serde_json::from_slice::<oci::LinuxResources>(&req.value)
            .context("deserialize LinuxResource")?;
        let containers = self.containers.read().await;
        let container_id = &req.container_id;
        let c = containers
            .get(container_id)
            .ok_or_else(|| Error::ContainerNotFound(container_id.to_string()))?;
        c.update(&resource).await.context("update_container")
    }

    #[instrument]
    async fn pid(&self) -> Result<PID> {
        let vmm_pid = self.get_vmm_master_tid().await?;
        Ok(PID { pid: vmm_pid })
    }

    #[instrument]
    async fn connect_container(&self, _id: &ContainerID) -> Result<PID> {
        let vmm_pid = self.get_vmm_master_tid().await?;
        Ok(PID { pid: vmm_pid })
    }

    #[instrument]
    async fn need_shutdown_sandbox(&self, req: &ShutdownRequest) -> bool {
        req.is_now || self.sid == req.container_id
    }

    #[instrument]
    async fn is_sandbox_container(&self, process: &ContainerProcess) -> bool {
        process.process_type == ProcessType::Container
            && process.container_id.container_id == self.sid
    }
}

#[cfg(test)]
mod reconnect_mount_tests {
    use super::*;
    use std::path::Path;

    fn spec_with_mount(destination: &str, options: Vec<&str>) -> oci::Spec {
        let mut mount = oci::Mount::default();
        mount.set_destination(Path::new(destination).to_path_buf());
        mount.set_options(Some(options.into_iter().map(str::to_string).collect()));
        let mut spec = oci::Spec::default();
        spec.set_mounts(Some(vec![mount]));
        spec
    }

    #[test]
    fn reconnect_only_mount_options_are_canonicalized_and_checked() {
        let mut directories = vec![ReconnectOnlyHostDirectory {
            destination: "/data".to_string(),
            readonly: false,
            propagation: 0,
            selinux_relabel: false,
            recursive_read_only: false,
            mount_options: Vec::new(),
        }];
        let spec = spec_with_mount("/data", vec!["nodev", "nosuid"]);

        checkpoint_restore::record_reconnect_only_host_directory_mount_options(
            &mut directories,
            &spec,
        )
        .unwrap();
        assert_eq!(directories[0].mount_options, vec!["nodev", "nosuid"]);
        assert!(validate_reconnect_only_host_directory_mount_options(&directories, &spec).is_ok());

        let changed = spec_with_mount("/data", vec!["nosuid"]);
        assert!(
            validate_reconnect_only_host_directory_mount_options(&directories, &changed).is_err()
        );
    }
}
