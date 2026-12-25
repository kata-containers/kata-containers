// Copyright (c) 2019 Ant Financial
//
// SPDX-License-Identifier: Apache-2.0
//

use async_trait::async_trait;
#[cfg(feature = "agent-policy")]
use kata_agent_policy::policy::PolicyCopyFileRequest;
use pathrs::flags::OpenFlags;
use rustjail::process::StreamType;
use tokio::io::AsyncWriteExt;
use tokio::sync::Mutex;
use tokio::time::{timeout, Duration};

use std::convert::TryFrom;
#[cfg(feature = "agent-policy")]
use std::convert::TryInto as _;
use std::ffi::{CString, OsStr};
use std::fmt::Debug;
use std::future::{poll_fn, Future};
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
#[cfg(target_arch = "s390x")]
use std::str::FromStr;
use std::sync::Arc;
use ttrpc::{
    self,
    error::get_rpc_status,
    r#async::{Server as TtrpcServer, TtrpcContext},
};

use anyhow::{anyhow, bail, Context, Result};
use cgroups::FreezerState;
use oci::{Hooks, LinuxNamespace, Spec};
use oci_spec::runtime as oci;
#[cfg(feature = "agent-policy")]
use protobuf::MessageDyn;
use protobuf::MessageField;
use protocols::agent::{
    AddSwapPathRequest, AddSwapRequest, AgentDetails, CopyFileRequest, GetIPTablesRequest,
    GetIPTablesResponse, GuestDetailsResponse, Interfaces, Metrics, OOMEvent, ReadStreamResponse,
    ResizeVolumeRequest, Routes, SetIPTablesRequest, SetIPTablesResponse, StatsContainerResponse,
    VolumeStatsRequest, WaitProcessResponse, WriteStreamResponse,
};
use protocols::csi::{
    volume_usage::Unit as VolumeUsage_Unit, VolumeCondition, VolumeStatsResponse, VolumeUsage,
};
use protocols::empty::Empty;
use protocols::health::{
    health_check_response::ServingStatus as HealthCheckResponse_ServingStatus, HealthCheckResponse,
    VersionCheckResponse,
};
use protocols::types::Interface;
use protocols::{agent_ttrpc_async as agent_ttrpc, health_ttrpc_async as health_ttrpc};
use rustjail::cgroups::notifier;
use rustjail::container::{BaseContainer, Container, LinuxContainer, SYSTEMD_CGROUP_PATH_FORMAT};
use rustjail::mount::parse_mount_table;
use rustjail::process::Process;
use rustjail::specconv::CreateOpts;

use nix::errno::Errno;
use nix::mount::MsFlags;
use nix::sys::{stat, statfs};
use nix::unistd::{self, Pid};
use rustjail::process::ProcessOperations;
#[cfg(all(test, not(target_arch = "powerpc64")))]
use std::os::fd::AsRawFd;

#[cfg(target_arch = "s390x")]
use crate::ccw;
use crate::confidential_data_hub::image::KATA_IMAGE_WORK_DIR;
use crate::device::block_device_handler::get_virtio_blk_pci_device_name;
#[cfg(target_arch = "s390x")]
use crate::device::network_device_handler::wait_for_ccw_net_interface;
#[cfg(not(target_arch = "s390x"))]
use crate::device::network_device_handler::wait_for_pci_net_interface;
use crate::device::{
    add_devices, cdi_devices_from_visible_devices, dump_nvidia_cdi_yaml, handle_cdi_devices,
    update_env_pci,
};
use crate::features::get_build_features;
use crate::metrics::{get_metrics, is_collection_in_progress};
use crate::mount::baremount;
use crate::namespace::{NSTYPEIPC, NSTYPEPID, NSTYPEUTS};
use crate::network::{
    copy_sandbox_files, remove_sandbox_files, setup_guest_dns, setup_guest_hostname,
};
use crate::passfd_io;
use crate::pci;
use crate::random;
use crate::sandbox::{Sandbox, SandboxError};
use crate::storage::{add_storages, update_ephemeral_mounts, STORAGE_HANDLERS};
use crate::util;
use crate::version::{AGENT_VERSION, API_VERSION};
use crate::vsock;
use crate::AGENT_CONFIG;
use crate::{confidential_data_hub, linux_abi::*};
#[cfg(feature = "devicemapper")]
use kata_types::dmverity::cleanup_dmverity_devices;

use crate::trace_rpc_call;
use crate::tracer::extract_carrier_from_ttrpc;

#[cfg(feature = "agent-policy")]
use crate::policy::{do_set_policy, is_allowed, is_allowed_stateful, is_allowed_with_entrypoint};

use opentelemetry::global;
use tracing::span;
use tracing_opentelemetry::OpenTelemetrySpanExt;

use tracing::instrument;

use libc::{self, c_char, c_ushort, winsize, TIOCSWINSZ};
use std::fs;
use std::os::unix::prelude::PermissionsExt;
use std::process::{Command, Stdio};

use nix::unistd::{Gid, Uid};
use std::fs::File;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::FileExt;
use std::path::PathBuf;

use kata_types::k8s;

pub const CONTAINER_BASE: &str = "/run/kata-containers";
const MODPROBE_PATH: &str = "/sbin/modprobe";
const TRUSTED_IMAGE_STORAGE_DEVICE: &str = "/dev/trusted_store";
/// the iptables seriers binaries could appear either in /sbin
/// or /usr/sbin, we need to check both of them
const USR_IPTABLES_SAVE: &str = "/usr/sbin/iptables-save";
const IPTABLES_SAVE: &str = "/sbin/iptables-save";
const USR_IPTABLES_RESTORE: &str = "/usr/sbin/iptables-restore";
const IPTABLES_RESTORE: &str = "/sbin/iptables-restore";
const USR_IP6TABLES_SAVE: &str = "/usr/sbin/ip6tables-save";
const IP6TABLES_SAVE: &str = "/sbin/ip6tables-save";
const USR_IP6TABLES_RESTORE: &str = "/usr/sbin/ip6tables-restore";
const IP6TABLES_RESTORE: &str = "/sbin/ip6tables-restore";
const KATA_GUEST_SHARE_DIR: &str = "/run/kata-containers/shared/containers/";

const ERR_CANNOT_GET_WRITER: &str = "Cannot get writer";
const ERR_INVALID_BLOCK_SIZE: &str = "Invalid block size";
const ERR_NO_LINUX_FIELD: &str = "Spec does not contain linux field";
const ERR_NO_SANDBOX_PIDNS: &str = "Sandbox does not have sandbox_pidns";

// IPTABLES_RESTORE_WAIT_SEC is the timeout value provided to iptables-restore --wait. Since we
// don't expect other writers to iptables, we don't expect contention for grabbing the iptables
// filesystem lock. Based on this, 5 seconds seems a resonable timeout period in case the lock is
// not available.
const IPTABLES_RESTORE_WAIT_SEC: u64 = 5;

/// This mask is applied to parent directories implicitly created for CopyFile requests.
const IMPLICIT_DIRECTORY_PERMISSION_MASK: u32 = 0o777;

/// This mask is applied to files and directories created for CopyFile requests.
/// In addition to the permissions, it allows setuid/setgid/sticky bits.
/// Note that the setuid bit does not have an effect on Linux, though.
const FILE_PERMISSION_MASK: u32 = 0o7777;

// Convenience function to obtain the scope logger.
fn sl() -> slog::Logger {
    slog_scope::logger()
}

// Convenience function to wrap an error and response to ttrpc client
pub fn ttrpc_error(code: ttrpc::Code, err: impl Debug) -> ttrpc::Error {
    get_rpc_status(code, format!("{err:?}"))
}

/// Convert SandboxError to ttrpc error with appropriate code.
/// Process not found errors map to NOT_FOUND, others to INVALID_ARGUMENT.
fn sandbox_err_to_ttrpc(err: SandboxError) -> ttrpc::Error {
    let code = match &err {
        SandboxError::InitProcessNotFound | SandboxError::InvalidExecId => ttrpc::Code::NOT_FOUND,
        SandboxError::InvalidContainerId => ttrpc::Code::INVALID_ARGUMENT,
    };
    ttrpc_error(code, err)
}

#[cfg(not(feature = "agent-policy"))]
async fn is_allowed(_req: &impl serde::Serialize) -> ttrpc::Result<()> {
    Ok(())
}

#[cfg(not(feature = "agent-policy"))]
struct PolicyStateGuard;

#[cfg(not(feature = "agent-policy"))]
impl PolicyStateGuard {
    async fn commit(self) -> ttrpc::Result<()> {
        Ok(())
    }
}

#[cfg(not(feature = "agent-policy"))]
async fn is_allowed_stateful(_req: &impl serde::Serialize) -> ttrpc::Result<PolicyStateGuard> {
    Ok(PolicyStateGuard)
}

fn same<E>(e: E) -> E {
    e
}

trait ResultToTtrpcResult<T, E: Debug>: Sized {
    fn map_ttrpc_err<R: Debug>(self, msg_builder: impl FnOnce(E) -> R) -> ttrpc::Result<T>;
    fn map_ttrpc_err_do(self, doer: impl FnOnce(&E)) -> ttrpc::Result<T> {
        self.map_ttrpc_err(|e| {
            doer(&e);
            e
        })
    }
}

impl<T> ResultToTtrpcResult<T, anyhow::Error> for anyhow::Result<T> {
    fn map_ttrpc_err<R: Debug>(
        self,
        msg_builder: impl FnOnce(anyhow::Error) -> R,
    ) -> ttrpc::Result<T> {
        self.map_err(|e| match e.downcast::<ttrpc::error::Error>() {
            Ok(ttrpc_err) => ttrpc_err,
            Err(e) => ttrpc_error(ttrpc::Code::INTERNAL, msg_builder(e)),
        })
    }
}

macro_rules! impl_ttrpc_result_simple {
    ($($err_ty:ty),* $(,)?) => {
        $(
            impl<T> ResultToTtrpcResult<T, $err_ty> for Result<T, $err_ty> {
                fn map_ttrpc_err<R: Debug>(self, msg_builder: impl FnOnce($err_ty) -> R) -> ttrpc::Result<T> {
                    self.map_err(|e| ttrpc_error(ttrpc::Code::INTERNAL, msg_builder(e)))
                }
            }
        )*
    };
}

impl_ttrpc_result_simple!(
    nix::errno::Errno,
    tokio::time::error::Elapsed,
    tokio::task::JoinError,
    i32,
    std::io::Error,
);

trait OptionToTtrpcResult<T>: Sized {
    fn map_ttrpc_err(self, code: ttrpc::Code, msg: &str) -> ttrpc::Result<T>;
}

impl<T> OptionToTtrpcResult<T> for Option<T> {
    fn map_ttrpc_err(self, code: ttrpc::Code, msg: &str) -> ttrpc::Result<T> {
        self.ok_or_else(|| ttrpc_error(code, msg))
    }
}

#[derive(Clone, Debug)]
pub struct AgentService {
    sandbox: Arc<Mutex<Sandbox>>,
    init_mode: bool,
    oma: Option<mem_agent::agent::MemAgent>,
}

impl AgentService {
    #[instrument]
    async fn do_create_container(
        &self,
        req: protocols::agent::CreateContainerRequest,
    ) -> Result<()> {
        // create the proc_io first, in case there's some error occur below, thus we can make sure
        // the io stream closed when error occur.
        let proc_io = if AGENT_CONFIG.passfd_listener_port != 0 {
            Some(passfd_io::take_io_streams(req.stdin_port, req.stdout_port, req.stderr_port).await)
        } else {
            None
        };

        let cid = req.container_id.clone();

        kata_sys_util::validate::verify_id(&cid)?;
        let _reservation = {
            let mut sandbox = self.sandbox.lock().await;
            check_container_id(&sandbox, &cid)?;
            sandbox.reserve_create(&cid)?
        };

        let use_sandbox_pidns = req.sandbox_pidns();

        let mut oci = match req.OCI.into_option() {
            Some(spec) => spec.into(),
            None => {
                error!(sl(), "no oci spec in the create container request!");
                return Err(anyhow!(nix::Error::EINVAL));
            }
        };

        let container_name = k8s::container_name(&oci);
        let is_pod_sandbox = k8s::container_type(&oci).is_pod_sandbox();

        info!(sl(), "receive createcontainer, spec: {:?}", &oci);
        info!(
            sl(),
            "receive createcontainer, storages: {:?}", &req.storages
        );

        // Some devices need some extra processing (the ones invoked with
        // --device for instance), and that's what this call is doing. It
        // updates the devices listed in the OCI spec, so that they actually
        // match real devices inside the VM. This step is necessary since we
        // cannot predict everything from the caller.
        add_devices(&cid, &sl(), &req.devices, &mut oci, &self.sandbox).await?;

        // In guest-kernel mode some devices need extra handling. Taking the
        // GPU as an example the shim will inject CDI annotations that will
        // be used by the kata-agent to do containerEdits according to the
        // CDI spec coming from a registry that is created on the fly by UDEV
        // or other entities for a specifc device.
        // In Kata we only consider the directory "/var/run/cdi", "/etc" may be
        // readonly
        dump_nvidia_cdi_yaml(&sl())?;
        // When enabled, translate the container's VISIBLE_CDI_DEVICES
        // environment variable into CDI GPU device requests, so that a
        // container can select which of the VM's GPUs it sees at runtime.
        let visible_cdi_devices = if AGENT_CONFIG.visible_cdi_devices {
            cdi_devices_from_visible_devices(&oci)?
        } else {
            Vec::new()
        };
        handle_cdi_devices(
            &sl(),
            &mut oci,
            "/var/run/cdi",
            AGENT_CONFIG.cdi_timeout,
            &visible_cdi_devices,
        )
        .await?;

        // Handle trusted storage configuration before mounting any storage
        cdh_handler_trusted_storage(&mut oci)
            .await
            .map_err(|e| anyhow!("failed to handle trusted storage: {}", e))?;

        // Both rootfs and volumes (invoked with --volume for instance) will
        // be processed the same way. The idea is to always mount any provided
        // storage to the specified MountPoint, so that it will match what's
        // inside oci.Mounts.
        // After all those storages have been processed, no matter the order
        // here, the agent will rely on rustjail (using the oci.Mounts
        // list) to bind mount all of them inside the container.
        let m = add_storages(
            sl(),
            req.storages.clone(),
            &self.sandbox,
            Some(req.container_id),
            is_pod_sandbox,
        )
        .await?;

        // Handle sealed secrets after storage is mounted
        cdh_handler_sealed_secrets(&mut oci)
            .await
            .map_err(|e| anyhow!("failed to handle sealed secrets: {}", e))?;

        let mut s = self.sandbox.lock().await;
        s.container_mounts.insert(cid.clone(), m);

        if use_sandbox_pidns {
            s.ensure_shared_pidns().await?;
        }
        update_container_namespaces(&s, &mut oci, use_sandbox_pidns)?;

        // Append guest hooks
        append_guest_hooks(&s, &mut oci)?;

        // write spec to bundle path, hooks might
        // read ocispec
        let (olddir, sandbox_files) = setup_bundle(&cid, &mut oci)?;
        // restore the cwd for kata-agent process.
        defer!(unistd::chdir(&olddir).unwrap());
        let sandbox_files = scopeguard::guard(sandbox_files, |files| remove_sandbox_files(&files));

        // determine which cgroup driver to take and then assign to use_systemd_cgroup
        // systemd: "[slice]:[prefix]:[name]"
        // fs: "/path_a/path_b"
        // If agent is init we can't use systemd cgroup mode, no matter what the host tells us
        let cgroups_path = &oci
            .linux()
            .as_ref()
            .and_then(|linux| linux.cgroups_path().as_ref())
            .map(|cgrps_path| cgrps_path.display().to_string())
            .unwrap_or_default();

        let use_systemd_cgroup = if self.init_mode {
            false
        } else {
            SYSTEMD_CGROUP_PATH_FORMAT.is_match(cgroups_path)
        };

        let opts = CreateOpts {
            cgroup_name: "".to_string(),
            use_systemd_cgroup,
            no_pivot_root: s.no_pivot_root,
            no_new_keyring: false,
            spec: Some(oci.clone()),
            rootless_euid: false,
            rootless_cgroup: false,
            container_name,
        };

        let mut ctr: LinuxContainer = LinuxContainer::new(
            cid.as_str(),
            CONTAINER_BASE,
            Some(s.devcg_info.clone()),
            opts,
            &sl(),
        )?;

        let pipe_size = AGENT_CONFIG.container_pipe_size;

        let Some(p) = oci.process() else {
            info!(sl(), "no process configurations!");
            return Err(anyhow!(nix::Error::EINVAL));
        };

        let new_p = confidential_data_hub::image::get_process(p, is_pod_sandbox, &req.storages)?;
        let p = Process::new(&sl(), &new_p, cid.as_str(), true, pipe_size, proc_io)?;

        // if starting container failed, we will do some rollback work
        // to ensure no resources are leaked.
        if let Err(err) = ctr.start(p).await {
            error!(sl(), "failed to start container: {:?}", err);
            if let Err(e) = ctr.destroy().await {
                error!(sl(), "failed to destroy container: {:?}", e);
            }
            if let Err(e) = remove_container_resources(&mut s, &cid).await {
                error!(sl(), "failed to remove container resources: {:?}", e);
            }
            return Err(err);
        }

        s.update_shared_pidns(&ctr)?;
        s.setup_shared_mounts(&ctr, &req.shared_mounts)?;
        s.add_container(ctr);
        scopeguard::ScopeGuard::into_inner(sandbox_files);
        info!(sl(), "created container!");

        Ok(())
    }

    #[instrument]
    async fn do_start_container(&self, req: protocols::agent::StartContainerRequest) -> Result<()> {
        let mut s = self.sandbox.lock().await;
        let sid = s.id.clone();
        let cid = req.container_id.clone();

        let ctr = s
            .get_container(&cid)
            .ok_or_else(|| anyhow!("Invalid container id"))?;

        if sid != cid {
            // start oom event loop
            if let Ok(cg_path) = ctr.cgroup_manager.as_ref().get_cgroup_path("memory") {
                let rx = notifier::notify_oom(cid.as_str(), cg_path.to_string()).await?;
                s.run_oom_event_monitor(rx, cid.clone()).await;
            }
        }

        let ctr = s
            .get_container(&cid)
            .ok_or_else(|| anyhow!("Invalid container id"))?;

        ctr.exec().await
    }

    #[instrument]
    async fn do_remove_container(
        &self,
        req: protocols::agent::RemoveContainerRequest,
    ) -> Result<()> {
        let cid = req.container_id;
        kata_sys_util::validate::verify_id(&cid)?;

        let mut sandbox = self.sandbox.lock().await;
        sandbox.bind_watcher.remove_container(&cid).await;
        // Creation can fail before registration but after recording guest resources.
        // Repeated removal must also tolerate an already removed container.
        if let Some(container) = sandbox.get_container(&cid) {
            container.destroy().await?;
        } else {
            warn!(
                sl(),
                "container is not registered, cleaning up remaining resources";
                "container_id" => &cid,
            );
        }
        remove_container_resources(&mut sandbox, &cid).await?;
        Ok(())
    }

    #[instrument]
    async fn do_exec_process(&self, req: protocols::agent::ExecProcessRequest) -> Result<()> {
        let cid = req.container_id;
        let exec_id = req.exec_id;

        info!(sl(), "do_exec_process cid: {} eid: {}", cid, exec_id);

        // create the proc_io first, in case there's some error occur below, thus we can make sure
        // the io stream closed when error occur.
        let proc_io = if AGENT_CONFIG.passfd_listener_port != 0 {
            Some(passfd_io::take_io_streams(req.stdin_port, req.stdout_port, req.stderr_port).await)
        } else {
            None
        };

        let mut sandbox = self.sandbox.lock().await;
        let mut process = req
            .process
            .into_option()
            .ok_or_else(|| anyhow!("Unable to parse process from ExecProcessRequest"))?;

        // Apply any necessary corrections for PCI addresses
        update_env_pci(&cid, &mut process.Env, &sandbox.pcimap)?;

        if confidential_data_hub::is_cdh_client_initialized() {
            unseal_envs(&mut process.Env).await;
        }

        let pipe_size = AGENT_CONFIG.container_pipe_size;
        let ocip = process.into();
        let p = Process::new(&sl(), &ocip, exec_id.as_str(), false, pipe_size, proc_io)?;

        let ctr = sandbox
            .get_container(&cid)
            .ok_or_else(|| anyhow!("Invalid container id"))?;

        ctr.run(p).await
    }

    #[instrument]
    async fn do_signal_process(&self, req: protocols::agent::SignalProcessRequest) -> Result<()> {
        let cid = req.container_id;
        let eid = req.exec_id;
        let mut sig: libc::c_int = req.signal as libc::c_int;

        let all = eid.is_empty() && sig == libc::SIGKILL;
        // NOTE: kata runtime encodes all = true by setting eid = "".
        // However, containerd can send eid = "", sig = SIGTERM, all = false when deleting containers
        // (and containerd will send eid = "", sig = SIGKILL, all = true when forcefully deleting containers)
        // Luckily, containerd never sends eid = "", sig = SIGKILL, all = false outside of ctr
        // So we can recover the original value of all here by checking eid and sig

        info!(
            sl(),
            "signal process";
            "container-id" => &cid,
            "exec-id" => &eid,
            "signal" => req.signal,
            "all" => all,
        );

        if !all {
            let mut sandbox = self.sandbox.lock().await;
            let p = sandbox
                .find_container_process(cid.as_str(), eid.as_str())
                .map_err(sandbox_err_to_ttrpc)?;
            // For container initProcess, if it hasn't installed handler for "SIGTERM" signal,
            // it will ignore the "SIGTERM" signal sent to it, thus send it "SIGKILL" signal
            // instead of "SIGTERM" to terminate it.
            let proc_status_file = format!("/proc/{}/status", p.pid);
            if p.init && sig == libc::SIGTERM && !is_signal_handled(&proc_status_file, sig as u32) {
                sig = libc::SIGKILL;
            }

            debug!(
                sl(),
                "signaling a container process";
                "container-id" => &cid,
                "exec-id" => &eid,
                "pid" => p.pid,
                "signal" => sig,
            );

            match p.signal(sig) {
                Err(Errno::ESRCH) => {
                    info!(
                        sl(),
                        "signal encounter ESRCH, continue";
                        "container-id" => &cid,
                        "exec-id" => &eid,
                        "pid" => p.pid,
                        "signal" => sig,
                    );
                }
                Err(err) => return Err(anyhow!(err)),
                Ok(()) => (),
            }
        } else {
            // Signalling all processes in the cgroup
            info!(
                sl(),
                "signal all the remaining processes";
                "container-id" => &cid,
                "exec-id" => &eid,
            );

            if let Err(err) = self.freeze_cgroup(&cid, FreezerState::Frozen).await {
                warn!(
                    sl(),
                    "freeze cgroup failed";
                    "container-id" => &cid,
                    "exec-id" => &eid,
                    "error" => format!("{:?}", err),
                );
            }

            let pids = self.get_pids(&cid).await?;
            for pid in pids.iter() {
                let res = unsafe { libc::kill(*pid, sig) };
                if let Err(err) = Errno::result(res).map(drop) {
                    warn!(
                        sl(),
                        "signal failed";
                        "container-id" => &cid,
                        "exec-id" => &eid,
                        "pid" => pid,
                        "error" => format!("{:?}", err),
                    );
                }
            }
            if let Err(err) = self.freeze_cgroup(&cid, FreezerState::Thawed).await {
                warn!(
                    sl(),
                    "unfreeze cgroup failed";
                    "container-id" => &cid,
                    "exec-id" => &eid,
                    "error" => format!("{:?}", err),
                );
            }
        }

        Ok(())
    }

    async fn freeze_cgroup(&self, cid: &str, state: FreezerState) -> Result<()> {
        let mut sandbox = self.sandbox.lock().await;
        let ctr = sandbox
            .get_container(cid)
            .ok_or_else(|| anyhow!("Invalid container id {}", cid))?;
        ctr.cgroup_manager.as_ref().freeze(state)
    }

    async fn get_pids(&self, cid: &str) -> Result<Vec<i32>> {
        let mut sandbox = self.sandbox.lock().await;
        let ctr = sandbox
            .get_container(cid)
            .ok_or_else(|| anyhow!("Invalid container id {}", cid))?;
        ctr.cgroup_manager.as_ref().get_pids()
    }

    #[instrument]
    async fn do_wait_process(
        &self,
        req: protocols::agent::WaitProcessRequest,
    ) -> Result<protocols::agent::WaitProcessResponse> {
        let cid = req.container_id;
        let mut eid = req.exec_id;
        let mut resp = WaitProcessResponse::new();

        info!(
            sl(),
            "wait process";
            "container-id" => &cid,
            "exec-id" => &eid
        );

        let (exit_send, mut exit_recv) = tokio::sync::mpsc::channel(100);
        let mut exit_rx = {
            let mut sandbox = self.sandbox.lock().await;
            if eid.is_empty() {
                if let Some(status) = sandbox
                    .containers
                    .get(&cid)
                    .and_then(|c| c.init_exit_status)
                {
                    resp.status = status;
                    return Ok(resp);
                }
            }

            let p = sandbox
                .find_container_process(cid.as_str(), eid.as_str())
                .map_err(sandbox_err_to_ttrpc)?;

            eid = p.exec_id.clone();
            p.exit_watchers.push(exit_send);
            p.exit_rx.clone().context("missing process exit channel")?
        };

        info!(sl(), "cid {} eid {} waiting for exit signal", &cid, &eid);
        while exit_rx.changed().await.is_ok() {}
        info!(sl(), "cid {} eid {} received exit signal", &cid, &eid);

        let mut sandbox = self.sandbox.lock().await;
        // Rebind can change the container ID while we wait. The exit channel
        // identifies this process even if its PID or exec ID has been reused.
        let owns_process = |ctr: &LinuxContainer| {
            ctr.processes
                .get(&eid)
                .and_then(|p| p.exit_rx.as_ref())
                .is_some_and(|rx| rx.same_channel(&exit_rx))
        };
        let containers = &mut sandbox.containers;
        let ctr = if containers.get(&cid).is_some_and(owns_process) {
            containers.get_mut(&cid)
        } else {
            containers.values_mut().find(|ctr| owns_process(ctr))
        };
        let Some(ctr) = ctr else {
            // A concurrent waiter already broadcast the status and removed the process.
            drop(sandbox);
            resp.status = exit_recv
                .recv()
                .await
                .context("Failed to receive exit code")?;
            return Ok(resp);
        };
        let p = ctr.get_process(&eid)?;

        // need to close all fd
        // ignore errors for some fd might be closed by stream
        p.cleanup_process_stream();

        resp.status = p.exit_code;
        // broadcast exit code to all parallel watchers
        for s in p.exit_watchers.iter_mut() {
            // Just ignore errors in case any watcher quits unexpectedly
            let _ = s.send(p.exit_code).await;
        }

        if p.init {
            ctr.init_exit_status = Some(resp.status);
        }
        ctr.processes.remove(&eid);

        Ok(resp)
    }

    async fn do_read_termination_log(
        &self,
        container_id: &str,
    ) -> Result<protocols::agent::GetDiagnosticDataResponse> {
        let host_path = {
            let sandbox = self.sandbox.lock().await;
            let ctr = sandbox
                .containers
                .get(container_id)
                .ok_or_else(|| anyhow!("Invalid container id: {}", container_id))?;

            let spec = ctr
                .config
                .spec
                .as_ref()
                .ok_or_else(|| anyhow!("No OCI spec for container {}", container_id))?;

            let annotations = spec.annotations().as_ref();
            let termination_path = annotations
                .and_then(|a| a.get("io.kubernetes.container.terminationMessagePath"))
                .ok_or_else(|| anyhow!("No terminationMessagePath annotation"))?;

            // The path is the *container* destination (e.g. /dev/termination-log). The agent
            // runs outside the container mount namespace; the file is on the guest at the
            // bind-mount source (e.g. /run/kata-containers/shared/containers/...-termination-log).
            let term_dest = Path::new(termination_path.as_str());
            spec.mounts()
                .as_ref()
                .and_then(|mounts| {
                    mounts.iter().find_map(|m| {
                        if m.destination() == term_dest {
                            m.source().clone()
                        } else {
                            None
                        }
                    })
                })
                .ok_or_else(|| {
                    anyhow!(
                        "termination message mount not found for {}",
                        termination_path
                    )
                })?
        };

        // Kubernetes caps termination messages at 4 KiB; read raw bytes with
        // the same limit so a malicious workload cannot exhaust agent memory,
        // and handle non-UTF-8 content gracefully.
        const MAX_TERMINATION_MSG: usize = 4096;
        let contents = match tokio::fs::read(&host_path).await {
            Ok(mut buf) => {
                buf.truncate(MAX_TERMINATION_MSG);
                String::from_utf8_lossy(&buf).into_owned()
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
            Err(e) => return Err(anyhow!("Failed to read termination log: {}", e)),
        };

        let mut resp = protocols::agent::GetDiagnosticDataResponse::new();
        resp.data = contents;
        Ok(resp)
    }

    async fn do_write_stream(
        &self,
        req: protocols::agent::WriteStreamRequest,
    ) -> Result<protocols::agent::WriteStreamResponse> {
        let cid = req.container_id;
        let eid = req.exec_id;

        let mut resp = WriteStreamResponse::new();
        resp.set_len(req.data.len() as u32);

        // EOF of stdin
        if req.data.is_empty() {
            let mut sandbox = self.sandbox.lock().await;
            let p = sandbox.find_container_process(cid.as_str(), eid.as_str())?;
            p.close_stdin().await;
        } else {
            let writer = {
                let mut sandbox = self.sandbox.lock().await;
                let p = sandbox.find_container_process(cid.as_str(), eid.as_str())?;

                // use ptmx io
                if p.term_master.is_some() {
                    p.get_writer(StreamType::TermMaster)
                } else {
                    // use piped io
                    p.get_writer(StreamType::ParentStdin)
                }
            };

            let writer = writer.ok_or_else(|| anyhow!(ERR_CANNOT_GET_WRITER))?;
            writer.lock().await.write_all(req.data.as_slice()).await?;
        }

        Ok(resp)
    }

    async fn do_read_stream(
        &self,
        req: &protocols::agent::ReadStreamRequest,
        stdout: bool,
    ) -> Result<protocols::agent::ReadStreamResponse> {
        let cid = &req.container_id;
        let eid = &req.exec_id;

        let term_exit_notifier;
        let mut output_generation;
        let reader = {
            let mut sandbox = self.sandbox.lock().await;
            let p = sandbox
                .find_container_process(cid.as_str(), eid.as_str())
                .map_err(sandbox_err_to_ttrpc)?;

            term_exit_notifier = p.term_exit_notifier.clone();
            output_generation = p.subscribe_output_generation();

            if p.term_master.is_some() {
                p.get_reader(StreamType::TermMaster)
            } else if stdout {
                if p.parent_stdout.is_some() {
                    p.get_reader(StreamType::ParentStdout)
                } else {
                    None
                }
            } else {
                p.get_reader(StreamType::ParentStderr)
            }
        };

        let reader = reader.ok_or_else(|| anyhow!("cannot get stream reader"))?;

        // Keep the guard until any synthetic EOF has been recorded. The same
        // read future covers lock acquisition, normal reads and exit drain.
        let mut locked = None;
        let result = {
            let read_fut = read_current_output(output_generation.clone(), async {
                let stream = locked.insert(reader.lock().await);
                Ok(stream
                    .read_replayable(req.len as usize, req.read_session_id, req.read_request_id)
                    .await?)
            });
            tokio::pin!(read_fut);

            // Cancellation and polling model: Rust async is polled, not preempted.
            // `Future::poll()` is a synchronous function call that runs to completion and
            // returns Ready or Pending (`std::future::Future`).
            // Readiness notifications (Waker::wake / Tokio Notify) only schedule the task
            // to be polled again later; they do not interrupt an in-progress poll.
            // Therefore, a Notify becoming ready while `poll_read()` is executing cannot cause
            // the read future to be dropped mid-way; cancellation can only happen when the branch
            // is still pending between polls (Tokio `select!` cancels by dropping non-selected futures).
            // Detailed information, please refer to Tokio doc for more information:
            // - Future::poll: https://doc.rust-lang.org/std/future/trait.Future.html
            // - Waker: https://doc.rust-lang.org/std/task/struct.Waker.html
            // - Tokio select!: https://docs.rs/tokio/latest/tokio/macro.select.html
            tokio::select! {
                // Use `biased` to make the polling order deterministic (top-to-bottom).
                // This ensures that *when multiple branches are ready at the same time*,
                // we prefer reading pending output over reacting to the exit notification.
                //
                // Note: `biased` does NOT guarantee that we won't lose output. If the exit
                // notification becomes ready while `read_stream` is still pending, the
                // exit branch may be selected and we may stop reading before draining the
                // remaining buffered data.
                //
                // Detailed information, please refer to Tokio doc for more information:
                // https://docs.rs/tokio/latest/src/tokio/macros/select.rs.html#67
                biased;

                Ok(()) = output_generation.changed() => {
                    return Err(anyhow!("stale process output request invalidated by sandbox restore (phase=read)"));
                }

                v = &mut read_fut => Ok(v),
                _ = term_exit_notifier.notified() => {
                    // Drain-after-exit rationale:
                    // The process has exited, but the data may still be buffered in the pipe/pty.
                    // We should keep waiting for the same in-flight read for a bounded window to drain the data.
                    //
                    // It enters this branch only if `term_exit_notifier.notified()` fires. It then try to "drain"
                    // any remaining buffered output for a short, bounded time window:
                    // - If non-empty data is read: return immediately.
                    // - else then return empty data as EOF.

                    const DRAIN_DEADLINE_MS: u64 = 500; // 500ms
                    let deadline = Duration::from_millis(DRAIN_DEADLINE_MS);

                    // Attempt to drain remaining buffered output after process exit
                    // Try reading with timeout
                    tokio::select! {
                        biased;
                        Ok(()) = output_generation.changed() => {
                            return Err(anyhow!("stale process output request invalidated by sandbox restore (phase=exit-drain)"));
                        }
                        result = timeout(deadline, &mut read_fut) => result,
                    }
                }
            }
        };
        let data = match result {
            Ok(data) => data?,
            Err(_) => {
                if req.read_session_id != 0 {
                    let current = output_generation.borrow();
                    if current.has_changed() {
                        bail!("stale process output request invalidated by sandbox restore (phase=exit-drain)");
                    }
                    // A queued request must not overwrite another reader's reply.
                    locked
                        .as_mut()
                        .context("exit-drain timed out waiting for the reader")?
                        .record_output(req.read_session_id, req.read_request_id, &[]);
                }
                warn!(sl(), "exit-drain timeout, return EOF"; "container-id" => cid, "exec-id" => eid);
                Vec::new()
            }
        };

        let mut resp = ReadStreamResponse::new();
        resp.set_data(data);

        Ok(resp)
    }
}

fn mem_agent_memcgconfig_to_memcg_optionconfig(
    mc: &protocols::agent::MemAgentMemcgConfig,
) -> mem_agent::memcg::OptionConfig {
    mem_agent::memcg::OptionConfig {
        default: mem_agent::memcg::SingleOptionConfig {
            disabled: mc.disabled,
            swap: mc.swap,
            swappiness_max: mc.swappiness_max.map(|x| x as u8),
            period_secs: mc.period_secs,
            period_psi_percent_limit: mc.period_psi_percent_limit.map(|x| x as u8),
            eviction_psi_percent_limit: mc.eviction_psi_percent_limit.map(|x| x as u8),
            eviction_run_aging_count_min: mc.eviction_run_aging_count_min,
        },
        ..Default::default()
    }
}

fn mem_agent_compactconfig_to_compact_optionconfig(
    cc: &protocols::agent::MemAgentCompactConfig,
) -> mem_agent::compact::OptionConfig {
    mem_agent::compact::OptionConfig {
        disabled: cc.disabled,
        period_secs: cc.period_secs,
        period_psi_percent_limit: cc.period_psi_percent_limit.map(|x| x as u8),
        compact_psi_percent_limit: cc.compact_psi_percent_limit.map(|x| x as u8),
        compact_sec_max: cc.compact_sec_max,
        compact_order: cc.compact_order.map(|x| x as u8),
        compact_threshold: cc.compact_threshold,
        compact_force_times: cc.compact_force_times,
        ..Default::default()
    }
}

#[async_trait]
impl agent_ttrpc::AgentService for AgentService {
    async fn rebind_sandbox(
        &self,
        ctx: &TtrpcContext,
        req: protocols::agent::RebindSandboxRequest,
    ) -> ttrpc::Result<Empty> {
        trace_rpc_call!(ctx, "rebind_sandbox", req);
        let policy_state = is_allowed_stateful(&req).await?;
        self.sandbox
            .lock()
            .await
            .rebind_sandbox(&req.sandbox_id, &req.containers, &req.hostname, req.dns)
            .await
            .map_err(|err| ttrpc_error(ttrpc::Code::FAILED_PRECONDITION, err))?;
        policy_state.commit().await?;
        Ok(Empty::new())
    }

    async fn create_container(
        &self,
        ctx: &TtrpcContext,
        req: protocols::agent::CreateContainerRequest,
    ) -> ttrpc::Result<Empty> {
        trace_rpc_call!(ctx, "create_container", req);
        let policy_state = is_allowed_stateful(&req).await?;
        self.do_create_container(req).await.map_ttrpc_err(same)?;
        policy_state.commit().await?;
        Ok(Empty::new())
    }

    async fn start_container(
        &self,
        ctx: &TtrpcContext,
        req: protocols::agent::StartContainerRequest,
    ) -> ttrpc::Result<Empty> {
        trace_rpc_call!(ctx, "start_container", req);
        is_allowed(&req).await?;
        self.do_start_container(req).await.map_ttrpc_err(same)?;
        Ok(Empty::new())
    }

    async fn remove_container(
        &self,
        ctx: &TtrpcContext,
        req: protocols::agent::RemoveContainerRequest,
    ) -> ttrpc::Result<Empty> {
        trace_rpc_call!(ctx, "remove_container", req);
        let policy_state = is_allowed_stateful(&req).await?;
        self.do_remove_container(req).await.map_ttrpc_err(same)?;
        policy_state.commit().await?;
        Ok(Empty::new())
    }

    async fn exec_process(
        &self,
        ctx: &TtrpcContext,
        req: protocols::agent::ExecProcessRequest,
    ) -> ttrpc::Result<Empty> {
        trace_rpc_call!(ctx, "exec_process", req);
        let policy_state = is_allowed_stateful(&req).await?;
        self.do_exec_process(req).await.map_ttrpc_err(same)?;
        policy_state.commit().await?;
        Ok(Empty::new())
    }

    async fn signal_process(
        &self,
        ctx: &TtrpcContext,
        req: protocols::agent::SignalProcessRequest,
    ) -> ttrpc::Result<Empty> {
        trace_rpc_call!(ctx, "signal_process", req);
        is_allowed(&req).await?;
        self.do_signal_process(req).await.map_ttrpc_err(same)?;
        Ok(Empty::new())
    }

    async fn wait_process(
        &self,
        ctx: &TtrpcContext,
        req: protocols::agent::WaitProcessRequest,
    ) -> ttrpc::Result<WaitProcessResponse> {
        trace_rpc_call!(ctx, "wait_process", req);
        is_allowed(&req).await?;
        self.do_wait_process(req).await.map_ttrpc_err(same)
    }

    async fn update_container(
        &self,
        ctx: &TtrpcContext,
        req: protocols::agent::UpdateContainerRequest,
    ) -> ttrpc::Result<Empty> {
        trace_rpc_call!(ctx, "update_container", req);
        is_allowed(&req).await?;

        let mut sandbox = self.sandbox.lock().await;
        let ctr = sandbox
            .get_container(&req.container_id)
            .map_ttrpc_err(ttrpc::Code::INVALID_ARGUMENT, "invalid container id")?;
        if let Some(res) = req.resources.as_ref() {
            let oci_res = res.clone().into();
            ctr.set(oci_res).map_ttrpc_err(same)?;
        }

        Ok(Empty::new())
    }

    async fn stats_container(
        &self,
        ctx: &TtrpcContext,
        req: protocols::agent::StatsContainerRequest,
    ) -> ttrpc::Result<StatsContainerResponse> {
        trace_rpc_call!(ctx, "stats_container", req);
        is_allowed(&req).await?;

        // Clone the container's cgroup manager (an Arc) while holding the sandbox lock, then
        // release the lock BEFORE the blocking cgroup read below.
        //
        // The sandbox lock is a single global mutex taken by nearly every agent RPC,
        // including the signal_process/kill path. Previously stats_container held it across
        // the synchronous get_stats() cgroup read; if that read blocked on a container whose
        // cgroup is being torn down (e.g. during pod termination), it serialized the whole
        // agent and starved the kill RPC, leaving the pod stuck Terminating with the host
        // seeing ttrpc "Receive packet timeout". Cloning the Arc lets stats read the cgroup
        // without blocking any other RPC.
        let cgroup_manager = {
            let mut sandbox = self.sandbox.lock().await;
            let ctr = sandbox
                .get_container(&req.container_id)
                .map_ttrpc_err(ttrpc::Code::INVALID_ARGUMENT, "invalid container id")?;
            ctr.cgroup_manager.clone()
        };

        // get_stats() performs blocking synchronous cgroup file reads; run it on the blocking
        // thread pool so a slow/stuck read cannot park an async reactor worker.
        let cgroup_stats = tokio::task::spawn_blocking(move || cgroup_manager.get_stats())
            .await
            .map_ttrpc_err(same)?
            .map_ttrpc_err(same)?;

        Ok(StatsContainerResponse {
            cgroup_stats: MessageField::some(cgroup_stats),
            ..Default::default()
        })
    }

    async fn pause_container(
        &self,
        ctx: &TtrpcContext,
        req: protocols::agent::PauseContainerRequest,
    ) -> ttrpc::Result<protocols::empty::Empty> {
        trace_rpc_call!(ctx, "pause_container", req);
        is_allowed(&req).await?;

        let mut sandbox = self.sandbox.lock().await;
        let ctr = sandbox
            .get_container(&req.container_id)
            .map_ttrpc_err(ttrpc::Code::INVALID_ARGUMENT, "invalid container id")?;
        ctr.pause().map_ttrpc_err(same)?;
        Ok(Empty::new())
    }

    async fn resume_container(
        &self,
        ctx: &TtrpcContext,
        req: protocols::agent::ResumeContainerRequest,
    ) -> ttrpc::Result<protocols::empty::Empty> {
        trace_rpc_call!(ctx, "resume_container", req);
        is_allowed(&req).await?;

        let mut sandbox = self.sandbox.lock().await;
        let ctr = sandbox
            .get_container(&req.container_id)
            .map_ttrpc_err(ttrpc::Code::INVALID_ARGUMENT, "invalid container id")?;
        ctr.resume().map_ttrpc_err(same)?;
        Ok(Empty::new())
    }

    async fn remove_stale_virtiofs_share_mounts(
        &self,
        ctx: &TtrpcContext,
        req: protocols::agent::RemoveStaleVirtiofsShareMountsRequest,
    ) -> ttrpc::Result<Empty> {
        trace_rpc_call!(ctx, "remove_stale_virtiofs_share_mounts", req);
        is_allowed(&req).await?;
        let mount_infos = parse_mount_table("/proc/self/mountinfo").map_ttrpc_err(same)?;
        for m in &mount_infos {
            if m.mount_point.starts_with(KATA_GUEST_SHARE_DIR) {
                // stat the mount point, virtiofs daemon will remove the stale cache and release the fds if the mount point doesn't exist any more.
                // More details in https://github.com/kata-containers/kata-containers/issues/6455#issuecomment-1477137277
                match stat::stat(Path::new(&m.mount_point)) {
                    Ok(_) => info!(sl(), "stat {} success", m.mount_point),
                    Err(e) => info!(sl(), "stat {} failed: {}", m.mount_point, e),
                }
            }
        }

        Ok(Empty::new())
    }

    async fn write_stdin(
        &self,
        _ctx: &TtrpcContext,
        req: protocols::agent::WriteStreamRequest,
    ) -> ttrpc::Result<WriteStreamResponse> {
        is_allowed(&req).await?;
        self.do_write_stream(req).await.map_ttrpc_err(same)
    }

    async fn read_stdout(
        &self,
        _ctx: &TtrpcContext,
        req: protocols::agent::ReadStreamRequest,
    ) -> ttrpc::Result<ReadStreamResponse> {
        let mut response = self.do_read_stream(&req, true).await.map_ttrpc_err(same)?;
        if is_allowed(&req).await.is_err() {
            // Policy does not allow reading logs, so we redact the log messages.
            response.clear_data();
        }
        Ok(response)
    }

    async fn read_stderr(
        &self,
        _ctx: &TtrpcContext,
        req: protocols::agent::ReadStreamRequest,
    ) -> ttrpc::Result<ReadStreamResponse> {
        let mut response = self.do_read_stream(&req, false).await.map_ttrpc_err(same)?;
        if is_allowed(&req).await.is_err() {
            // Policy does not allow reading logs, so we redact the log messages.
            response.clear_data();
        }
        Ok(response)
    }

    async fn close_stdin(
        &self,
        ctx: &TtrpcContext,
        req: protocols::agent::CloseStdinRequest,
    ) -> ttrpc::Result<Empty> {
        // The stdin will be closed when EOF is got in rpc `write_stdin`[runtime-rs]
        // so this rpc will not be called anymore by runtime-rs.

        trace_rpc_call!(ctx, "close_stdin", req);
        is_allowed(&req).await?;

        let cid = req.container_id;
        let eid = req.exec_id;
        let mut sandbox = self.sandbox.lock().await;

        let p = sandbox
            .find_container_process(cid.as_str(), eid.as_str())
            .map_err(sandbox_err_to_ttrpc)?;

        p.close_stdin().await;

        Ok(Empty::new())
    }

    async fn tty_win_resize(
        &self,
        ctx: &TtrpcContext,
        req: protocols::agent::TtyWinResizeRequest,
    ) -> ttrpc::Result<Empty> {
        trace_rpc_call!(ctx, "tty_win_resize", req);
        is_allowed(&req).await?;

        let mut sandbox = self.sandbox.lock().await;
        let p = sandbox
            .find_container_process(req.container_id(), req.exec_id())
            .map_err(sandbox_err_to_ttrpc)?;

        let fd = p
            .term_master
            .map_ttrpc_err(ttrpc::Code::UNAVAILABLE, "no tty")?;
        let win = winsize {
            ws_row: req.row as c_ushort,
            ws_col: req.column as c_ushort,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };

        let err = unsafe { libc::ioctl(fd, TIOCSWINSZ, &win) };
        Errno::result(err)
            .map(drop)
            .map_ttrpc_err(|e| format!("ioctl error: {e:?}"))?;

        Ok(Empty::new())
    }

    async fn update_interface(
        &self,
        ctx: &TtrpcContext,
        req: protocols::agent::UpdateInterfaceRequest,
    ) -> ttrpc::Result<Interface> {
        trace_rpc_call!(ctx, "update_interface", req);
        is_allowed(&req).await?;

        let interface = req.interface.into_option().map_ttrpc_err(
            ttrpc::Code::INVALID_ARGUMENT,
            "empty update interface request",
        )?;

        // For network devices passed, check for the network interface
        // to be available first.
        if !interface.devicePath.is_empty() {
            #[cfg(not(target_arch = "s390x"))]
            {
                let (root_complex, pcipath) = pcipath_from_dev_tree_path(&interface.devicePath)
                    .map_ttrpc_err(|e| {
                        format!("Invalid PCI path for network interface: {:?}", e)
                    })?;
                wait_for_pci_net_interface(&self.sandbox, root_complex, &pcipath)
                    .await
                    .map_ttrpc_err(|e| format!("interface not available: {e:?}"))?;
            }
            #[cfg(target_arch = "s390x")]
            {
                let ccw_dev = ccw::Device::from_str(&interface.devicePath).map_ttrpc_err(|e| {
                    format!("Unexpected CCW path for network interface: {e:?}")
                })?;
                wait_for_ccw_net_interface(&self.sandbox, &ccw_dev)
                    .await
                    .map_ttrpc_err(|e| format!("interface not available: {e:?}"))?;
            }
        }

        let mut sandbox = self.sandbox.lock().await;

        #[cfg(not(target_arch = "s390x"))]
        if !interface.devicePath.is_empty() && !interface.hwAddr.is_empty() {
            match sandbox
                .rtnl
                .netdev_name_from_pci_path(&interface.devicePath)
            {
                Ok(Some(netdev_name)) => {
                    if let Err(err) = sandbox
                        .rtnl
                        .set_link_mac_by_name(&netdev_name, &interface.hwAddr)
                        .await
                    {
                        warn!(
                            sl(),
                            "update_interface: VFIO MAC reconciliation failed, fallback to by-MAC lookup";
                            "device-path" => interface.devicePath.as_str(),
                            "target-mac" => interface.hwAddr.as_str(),
                            "netdev" => netdev_name.as_str(),
                            "error" => format!("{:?}", err),
                        );
                    }
                }
                Ok(None) => {
                    info!(
                        sl(),
                        "update_interface: no netdev found for PCI path before by-MAC lookup";
                        "device-path" => interface.devicePath.as_str(),
                        "target-mac" => interface.hwAddr.as_str(),
                    );
                }
                Err(err) => {
                    warn!(
                        sl(),
                        "update_interface: unable to resolve netdev from PCI path, fallback to by-MAC lookup";
                        "device-path" => interface.devicePath.as_str(),
                        "target-mac" => interface.hwAddr.as_str(),
                        "error" => format!("{:?}", err),
                    );
                }
            }
        }

        sandbox
            .rtnl
            .update_interface(&interface)
            .await
            .map_ttrpc_err(|e| format!("update interface: {e:?}"))?;

        Ok(interface)
    }

    async fn update_routes(
        &self,
        ctx: &TtrpcContext,
        req: protocols::agent::UpdateRoutesRequest,
    ) -> ttrpc::Result<Routes> {
        trace_rpc_call!(ctx, "update_routes", req);
        is_allowed(&req).await?;

        let new_routes = req
            .routes
            .into_option()
            .map(|r| r.Routes)
            .map_ttrpc_err(ttrpc::Code::INVALID_ARGUMENT, "empty update routes request")?;

        let mut sandbox = self.sandbox.lock().await;

        sandbox
            .rtnl
            .update_routes(new_routes)
            .await
            .map_ttrpc_err(|e| format!("Failed to update routes: {e:?}"))?;

        let list = sandbox
            .rtnl
            .list_routes()
            .await
            .map_ttrpc_err(|e| format!("Failed to list routes after update: {e:?}"))?;

        Ok(protocols::agent::Routes {
            Routes: list,
            ..Default::default()
        })
    }

    async fn update_ephemeral_mounts(
        &self,
        ctx: &TtrpcContext,
        req: protocols::agent::UpdateEphemeralMountsRequest,
    ) -> ttrpc::Result<Empty> {
        trace_rpc_call!(ctx, "update_mounts", req);
        is_allowed(&req).await?;

        update_ephemeral_mounts(sl(), &req.storages, &self.sandbox)
            .await
            .map_ttrpc_err(|e| format!("Failed to update mounts: {e:?}"))?;
        Ok(Empty::new())
    }

    async fn get_ip_tables(
        &self,
        ctx: &TtrpcContext,
        req: GetIPTablesRequest,
    ) -> ttrpc::Result<GetIPTablesResponse> {
        trace_rpc_call!(ctx, "get_iptables", req);
        is_allowed(&req).await?;

        info!(sl(), "get_ip_tables: request received");

        // the binary could exists in either /usr/sbin or /sbin
        // here check both of the places and return the one exists
        // if none exists, return the /sbin one, and the rpc will
        // returns an internal error
        let cmd = if req.is_ipv6 {
            if Path::new(USR_IP6TABLES_SAVE).exists() {
                USR_IP6TABLES_SAVE
            } else {
                IP6TABLES_SAVE
            }
        } else if Path::new(USR_IPTABLES_SAVE).exists() {
            USR_IPTABLES_SAVE
        } else {
            IPTABLES_SAVE
        }
        .to_string();

        let output = Command::new(cmd.clone())
            .output()
            .map_ttrpc_err_do(|e| warn!(sl(), "failed to run {}: {:?}", cmd, e.kind()))?;
        Ok(GetIPTablesResponse {
            data: output.stdout,
            ..Default::default()
        })
    }

    async fn set_ip_tables(
        &self,
        ctx: &TtrpcContext,
        req: SetIPTablesRequest,
    ) -> ttrpc::Result<SetIPTablesResponse> {
        trace_rpc_call!(ctx, "set_iptables", req);
        is_allowed(&req).await?;

        info!(sl(), "set_ip_tables request received");

        // the binary could exists in both /usr/sbin and /sbin
        // here check both of the places and return the one exists
        // if none exists, return the /sbin one, and the rpc will
        // returns an internal error
        let cmd = if req.is_ipv6 {
            if Path::new(USR_IP6TABLES_RESTORE).exists() {
                USR_IP6TABLES_RESTORE
            } else {
                IP6TABLES_RESTORE
            }
        } else if Path::new(USR_IPTABLES_RESTORE).exists() {
            USR_IPTABLES_RESTORE
        } else {
            IPTABLES_RESTORE
        }
        .to_string();

        let mut child = Command::new(cmd.clone())
            .arg("--wait")
            .arg(IPTABLES_RESTORE_WAIT_SEC.to_string())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_ttrpc_err_do(|e| warn!(sl(), "failure to spawn {}: {:?}", cmd, e.kind()))?;

        let mut stdin = match child.stdin.take() {
            Some(si) => si,
            None => {
                println!("failed to get stdin from child");
                return Err(ttrpc_error(
                    ttrpc::Code::INTERNAL,
                    "failed to take stdin from child",
                ));
            }
        };

        let (tx, rx) = tokio::sync::oneshot::channel::<i32>();
        let handle = tokio::spawn(async move {
            let _ = match stdin.write_all(&req.data) {
                Ok(o) => o,
                Err(e) => {
                    warn!(sl(), "error writing stdin: {:?}", e.kind());
                    return;
                }
            };
            if tx.send(1).is_err() {
                warn!(sl(), "stdin writer thread receiver dropped");
            };
        });

        let _ = tokio::time::timeout(Duration::from_secs(IPTABLES_RESTORE_WAIT_SEC), rx)
            .await
            .map_ttrpc_err(|_| "timeout waiting for stdin writer to complete")?;

        handle
            .await
            .map_ttrpc_err(|_| "stdin writer thread failure")?;

        let output = child.wait_with_output().map_ttrpc_err_do(|e| {
            warn!(
                sl(),
                "failure waiting for spawned {} to complete: {:?}",
                cmd,
                e.kind()
            )
        })?;

        if !output.status.success() {
            warn!(sl(), "{} failed: {:?}", cmd, output.stderr);
            return Err(ttrpc_error(
                ttrpc::Code::INTERNAL,
                format!(
                    "{} failed: {:?}",
                    cmd,
                    String::from_utf8_lossy(&output.stderr)
                ),
            ));
        }

        Ok(SetIPTablesResponse {
            data: output.stdout,
            ..Default::default()
        })
    }

    async fn list_interfaces(
        &self,
        ctx: &TtrpcContext,
        req: protocols::agent::ListInterfacesRequest,
    ) -> ttrpc::Result<Interfaces> {
        trace_rpc_call!(ctx, "list_interfaces", req);
        is_allowed(&req).await?;

        let list = self
            .sandbox
            .lock()
            .await
            .rtnl
            .list_interfaces()
            .await
            .map_ttrpc_err(|e| format!("Failed to list interfaces: {e:?}"))?;

        Ok(protocols::agent::Interfaces {
            Interfaces: list,
            ..Default::default()
        })
    }

    async fn list_routes(
        &self,
        ctx: &TtrpcContext,
        req: protocols::agent::ListRoutesRequest,
    ) -> ttrpc::Result<Routes> {
        trace_rpc_call!(ctx, "list_routes", req);
        is_allowed(&req).await?;

        let list = self
            .sandbox
            .lock()
            .await
            .rtnl
            .list_routes()
            .await
            .map_ttrpc_err(|e| format!("list routes: {e:?}"))?;

        Ok(protocols::agent::Routes {
            Routes: list,
            ..Default::default()
        })
    }

    async fn create_sandbox(
        &self,
        ctx: &TtrpcContext,
        req: protocols::agent::CreateSandboxRequest,
    ) -> ttrpc::Result<Empty> {
        trace_rpc_call!(ctx, "create_sandbox", req);
        let policy_state = is_allowed_stateful(&req).await?;

        {
            let mut s = self.sandbox.lock().await;

            let _ = fs::remove_dir_all(CONTAINER_BASE);
            let _ = fs::create_dir_all(CONTAINER_BASE);

            s.hostname = req.hostname.clone();
            s.running = true;

            if !req.sandbox_id.is_empty() {
                s.id = req.sandbox_id.clone();
            }

            for m in req.kernel_modules.iter() {
                load_kernel_module(m).map_ttrpc_err(same)?;
            }

            s.setup_shared_namespaces().await.map_ttrpc_err(same)?;
        }

        let m = add_storages(sl(), req.storages.clone(), &self.sandbox, None, false)
            .await
            .map_ttrpc_err(same)?;
        self.sandbox.lock().await.mounts = m;

        // Scan guest hooks upon creating new sandbox and append
        // them to guest OCI spec before running containers.
        {
            let mut s = self.sandbox.lock().await;
            if !req.guest_hook_path.is_empty() {
                let _ = s.add_hooks(&req.guest_hook_path).map_err(|e| {
                    error!(
                        sl(),
                        "add guest hook {} failed: {:?}", req.guest_hook_path, e
                    );
                });
            }
        }

        setup_guest_hostname(&req.hostname).map_ttrpc_err(same)?;
        setup_guest_dns(sl(), &req.dns).map_ttrpc_err(same)?;
        {
            let mut s = self.sandbox.lock().await;
            for dns in req.dns {
                s.network.set_dns(dns);
            }
        }

        policy_state.commit().await?;
        Ok(Empty::new())
    }

    async fn destroy_sandbox(
        &self,
        ctx: &TtrpcContext,
        req: protocols::agent::DestroySandboxRequest,
    ) -> ttrpc::Result<Empty> {
        trace_rpc_call!(ctx, "destroy_sandbox", req);
        is_allowed(&req).await?;

        let mut sandbox = self.sandbox.lock().await;
        // destroy all containers, clean up, notify agent to exit etc.
        sandbox.destroy().await.map_ttrpc_err(same)?;
        // Close get_oom_event connection,
        // otherwise it will block the shutdown of ttrpc.
        drop(sandbox.event_tx.take());

        sandbox
            .sender
            .take()
            .map_ttrpc_err(
                ttrpc::Code::INTERNAL,
                "failed to get sandbox sender channel",
            )?
            .send(1)
            .map_ttrpc_err(same)?;

        Ok(Empty::new())
    }

    async fn add_arp_neighbors(
        &self,
        ctx: &TtrpcContext,
        req: protocols::agent::AddARPNeighborsRequest,
    ) -> ttrpc::Result<Empty> {
        trace_rpc_call!(ctx, "add_arp_neighbors", req);
        is_allowed(&req).await?;

        let neighs = req
            .neighbors
            .into_option()
            .map(|n| n.ARPNeighbors)
            .map_ttrpc_err(
                ttrpc::Code::INVALID_ARGUMENT,
                "empty add arp neighbours request",
            )?;

        self.sandbox
            .lock()
            .await
            .rtnl
            .add_arp_neighbors(neighs)
            .await
            .map_ttrpc_err(|e| format!("Failed to add ARP neighbours: {e:?}"))?;

        Ok(Empty::new())
    }

    async fn online_cpu_mem(
        &self,
        ctx: &TtrpcContext,
        req: protocols::agent::OnlineCPUMemRequest,
    ) -> ttrpc::Result<Empty> {
        trace_rpc_call!(ctx, "online_cpu_mem", req);
        is_allowed(&req).await?;
        let sandbox = self.sandbox.lock().await;

        sandbox.online_cpu_memory(&req).map_ttrpc_err(same)?;

        Ok(Empty::new())
    }

    async fn reseed_random_dev(
        &self,
        ctx: &TtrpcContext,
        req: protocols::agent::ReseedRandomDevRequest,
    ) -> ttrpc::Result<Empty> {
        trace_rpc_call!(ctx, "reseed_random_dev", req);
        is_allowed(&req).await?;

        random::reseed_rng(req.data.as_slice()).map_ttrpc_err(same)?;

        Ok(Empty::new())
    }

    async fn get_guest_details(
        &self,
        ctx: &TtrpcContext,
        req: protocols::agent::GuestDetailsRequest,
    ) -> ttrpc::Result<GuestDetailsResponse> {
        trace_rpc_call!(ctx, "get_guest_details", req);
        is_allowed(&req).await?;

        info!(sl(), "get guest details!");
        let mut resp = GuestDetailsResponse::new();
        // to get memory block size
        let (u, v) = get_memory_info(
            req.mem_block_size,
            req.mem_hotplug_probe,
            SYSFS_MEMORY_BLOCK_SIZE_PATH,
            SYSFS_MEMORY_HOTPLUG_PROBE_PATH,
        )
        .map_ttrpc_err_do(|_| info!(sl(), "fail to get memory info!"))?;

        resp.mem_block_size_bytes = u;
        resp.support_mem_hotplug_probe = v;

        // to get agent details
        let detail = get_agent_details();
        resp.agent_details = MessageField::some(detail);

        Ok(resp)
    }

    async fn mem_hotplug_by_probe(
        &self,
        ctx: &TtrpcContext,
        req: protocols::agent::MemHotplugByProbeRequest,
    ) -> ttrpc::Result<Empty> {
        trace_rpc_call!(ctx, "mem_hotplug_by_probe", req);
        is_allowed(&req).await?;

        do_mem_hotplug_by_probe(&req.memHotplugProbeAddr).map_ttrpc_err(same)?;

        Ok(Empty::new())
    }

    async fn set_guest_date_time(
        &self,
        ctx: &TtrpcContext,
        req: protocols::agent::SetGuestDateTimeRequest,
    ) -> ttrpc::Result<Empty> {
        trace_rpc_call!(ctx, "set_guest_date_time", req);
        is_allowed(&req).await?;

        do_set_guest_date_time(req.Sec, req.Usec).map_ttrpc_err(same)?;

        Ok(Empty::new())
    }

    async fn copy_file(
        &self,
        ctx: &TtrpcContext,
        req: protocols::agent::CopyFileRequest,
    ) -> ttrpc::Result<Empty> {
        trace_rpc_call!(ctx, "copy_file", req);
        #[cfg(feature = "agent-policy")]
        {
            let req_for_policy: PolicyCopyFileRequest = (&req)
                .try_into()
                .context("parsing CopyFileRequest for policy")
                .map_ttrpc_err(same)?;
            is_allowed_with_entrypoint(req.descriptor_dyn().name(), &req_for_policy).await?;
        }
        #[cfg(not(feature = "agent-policy"))]
        is_allowed(&req).await?;

        // Potentially untrustworthy data from the host needs to go into the shared dir.
        let root_path = PathBuf::from(KATA_GUEST_SHARE_DIR);
        do_copy_file(&req, &root_path).map_ttrpc_err(same)?;

        Ok(Empty::new())
    }

    async fn get_metrics(
        &self,
        ctx: &TtrpcContext,
        req: protocols::agent::GetMetricsRequest,
    ) -> ttrpc::Result<Metrics> {
        trace_rpc_call!(ctx, "get_metrics", req);
        is_allowed(&req).await?;

        let result = get_metrics(&req).await;
        if let Err(err) = &result {
            if is_collection_in_progress(err) {
                return Err(ttrpc_error(ttrpc::Code::UNAVAILABLE, err));
            }
        }
        let s = result.map_ttrpc_err(same)?;
        let mut metrics = Metrics::new();
        metrics.set_metrics(s);
        Ok(metrics)
    }

    async fn get_oom_event(
        &self,
        _ctx: &TtrpcContext,
        req: protocols::agent::GetOOMEventRequest,
    ) -> ttrpc::Result<OOMEvent> {
        is_allowed(&req).await?;
        let event_rx = {
            let s = self.sandbox.lock().await;
            s.event_rx.clone()
        };
        let mut event_rx = event_rx.lock().await;

        let container_id = event_rx
            .recv()
            .await
            .map_ttrpc_err(ttrpc::Code::INTERNAL, "")?;

        let container_id = container_id
            .read()
            .map_err(|_| ttrpc_error(ttrpc::Code::INTERNAL, "OOM identity lock poisoned"))?
            .clone();
        info!(sl(), "get_oom_event return {}", &container_id);

        let mut resp = OOMEvent::new();
        resp.container_id = container_id;
        Ok(resp)
    }

    async fn get_volume_stats(
        &self,
        ctx: &TtrpcContext,
        req: VolumeStatsRequest,
    ) -> ttrpc::Result<VolumeStatsResponse> {
        trace_rpc_call!(ctx, "get_volume_stats", req);
        is_allowed(&req).await?;

        info!(sl(), "get volume stats!");
        let mut resp = VolumeStatsResponse::new();
        let mut condition = VolumeCondition::new();

        File::open(&req.volume_guest_path)
            .map_ttrpc_err_do(|_| info!(sl(), "failed to open the volume"))?;

        condition.abnormal = false;
        condition.message = String::from("OK");

        let mut usage_vec = Vec::new();

        // to get volume capacity stats
        get_volume_capacity_stats(&req.volume_guest_path)
            .map(|u| usage_vec.push(u))
            .map_ttrpc_err(same)?;

        // to get volume inode stats
        get_volume_inode_stats(&req.volume_guest_path)
            .map(|u| usage_vec.push(u))
            .map_ttrpc_err(same)?;

        resp.usage = usage_vec;
        resp.volume_condition = MessageField::some(condition);
        Ok(resp)
    }

    async fn resize_volume(
        &self,
        ctx: &TtrpcContext,
        req: ResizeVolumeRequest,
    ) -> ttrpc::Result<Empty> {
        trace_rpc_call!(ctx, "resize_volume", req);
        is_allowed(&req).await?;

        Err(ttrpc_error(
            ttrpc::Code::UNIMPLEMENTED,
            "resize_volume is not implemented in kata-agent",
        ))
    }

    async fn add_swap(
        &self,
        ctx: &TtrpcContext,
        req: protocols::agent::AddSwapRequest,
    ) -> ttrpc::Result<Empty> {
        trace_rpc_call!(ctx, "add_swap", req);
        is_allowed(&req).await?;

        do_add_swap(&self.sandbox, &req).await.map_ttrpc_err(same)?;

        Ok(Empty::new())
    }

    async fn add_swap_path(
        &self,
        ctx: &TtrpcContext,
        req: protocols::agent::AddSwapPathRequest,
    ) -> ttrpc::Result<Empty> {
        trace_rpc_call!(ctx, "add_swap_path", req);
        is_allowed(&req).await?;

        do_add_swap_path(&req).await.map_ttrpc_err(same)?;

        Ok(Empty::new())
    }

    #[cfg(feature = "agent-policy")]
    async fn set_policy(
        &self,
        ctx: &TtrpcContext,
        req: protocols::agent::SetPolicyRequest,
    ) -> ttrpc::Result<Empty> {
        trace_rpc_call!(ctx, "set_policy", req);

        do_set_policy(&req).await?;

        Ok(Empty::new())
    }

    async fn get_diagnostic_data(
        &self,
        ctx: &TtrpcContext,
        req: protocols::agent::GetDiagnosticDataRequest,
    ) -> ttrpc::Result<protocols::agent::GetDiagnosticDataResponse> {
        trace_rpc_call!(ctx, "get_diagnostic_data", req);
        is_allowed(&req).await?;

        match req.log_type.as_str() {
            "termination_log" => self
                .do_read_termination_log(&req.container_id)
                .await
                .map_ttrpc_err(same),
            other => Err(ttrpc_error(
                ttrpc::Code::INVALID_ARGUMENT,
                format!("unsupported diagnostic log_type: {other}"),
            )),
        }
    }

    async fn mem_agent_memcg_set(
        &self,
        _ctx: &::ttrpc::r#async::TtrpcContext,
        config: protocols::agent::MemAgentMemcgConfig,
    ) -> ::ttrpc::Result<Empty> {
        is_allowed(&config).await?;
        if let Some(ma) = &self.oma {
            ma.memcg_set_config_async(mem_agent_memcgconfig_to_memcg_optionconfig(&config))
                .await
                .map_err(|e| {
                    let estr = format!("ma.memcg_set_config_async fail: {e}");
                    error!(sl(), "{}", estr);
                    ttrpc::Error::RpcStatus(ttrpc::get_status(ttrpc::Code::INTERNAL, estr))
                })?;
        } else {
            let estr = "mem-agent is disabled";
            error!(sl(), "{}", estr);
            return Err(ttrpc::Error::RpcStatus(ttrpc::get_status(
                ttrpc::Code::INTERNAL,
                estr,
            )));
        }
        Ok(Empty::new())
    }

    async fn mem_agent_compact_set(
        &self,
        _ctx: &::ttrpc::r#async::TtrpcContext,
        config: protocols::agent::MemAgentCompactConfig,
    ) -> ::ttrpc::Result<Empty> {
        is_allowed(&config).await?;
        if let Some(ma) = &self.oma {
            ma.compact_set_config_async(mem_agent_compactconfig_to_compact_optionconfig(&config))
                .await
                .map_err(|e| {
                    let estr = format!("ma.compact_set_config_async fail: {e}");
                    error!(sl(), "{}", estr);
                    ttrpc::Error::RpcStatus(ttrpc::get_status(ttrpc::Code::INTERNAL, estr))
                })?;
        } else {
            let estr = "mem-agent is disabled";
            error!(sl(), "{}", estr);
            return Err(ttrpc::Error::RpcStatus(ttrpc::get_status(
                ttrpc::Code::INTERNAL,
                estr,
            )));
        }
        Ok(Empty::new())
    }
}

#[derive(Clone)]
struct HealthService;

#[async_trait]
impl health_ttrpc::Health for HealthService {
    async fn check(
        &self,
        _ctx: &TtrpcContext,
        _req: protocols::health::CheckRequest,
    ) -> ttrpc::Result<HealthCheckResponse> {
        let mut resp = HealthCheckResponse::new();
        resp.set_status(HealthCheckResponse_ServingStatus::SERVING);

        Ok(resp)
    }

    async fn version(
        &self,
        _ctx: &TtrpcContext,
        req: protocols::health::CheckRequest,
    ) -> ttrpc::Result<VersionCheckResponse> {
        info!(sl(), "version {:?}", req);
        let mut rep = protocols::health::VersionCheckResponse::new();
        rep.agent_version = AGENT_VERSION.to_string();
        rep.grpc_version = API_VERSION.to_string();

        Ok(rep)
    }
}

fn get_memory_info(
    block_size: bool,
    hotplug: bool,
    block_size_path: &str,
    hotplug_probe_path: &str,
) -> Result<(u64, bool)> {
    let mut size: u64 = 0;
    let mut plug: bool = false;
    if block_size {
        match fs::read_to_string(block_size_path) {
            Ok(v) => {
                if v.is_empty() {
                    warn!(sl(), "file {} is empty", block_size_path);
                    return Err(anyhow!(ERR_INVALID_BLOCK_SIZE));
                }

                size = u64::from_str_radix(v.trim(), 16).map_err(|_| {
                    warn!(sl(), "failed to parse the str {} to hex", size);
                    anyhow!(ERR_INVALID_BLOCK_SIZE)
                })?;
            }
            Err(e) => {
                warn!(sl(), "memory block size error: {:?}", e.kind());
                if e.kind() != std::io::ErrorKind::NotFound {
                    return Err(anyhow!(e));
                }
            }
        }
    }

    if hotplug {
        match stat::stat(hotplug_probe_path) {
            Ok(_) => plug = true,
            Err(e) => {
                warn!(sl(), "hotplug memory error: {:?}", e);
                match e {
                    nix::Error::ENOENT => plug = false,
                    _ => return Err(anyhow!(e)),
                }
            }
        }
    }

    Ok((size, plug))
}

fn get_volume_capacity_stats(path: &str) -> Result<VolumeUsage> {
    let mut usage = VolumeUsage::new();

    let stat = statfs::statfs(path)?;
    let block_size = stat.block_size() as u64;
    usage.total = stat.blocks() * block_size;
    usage.available = stat.blocks_free() * block_size;
    usage.used = usage.total - usage.available;
    usage.unit = VolumeUsage_Unit::BYTES.into();

    Ok(usage)
}

fn get_volume_inode_stats(path: &str) -> Result<VolumeUsage> {
    let mut usage = VolumeUsage::new();

    let stat = statfs::statfs(path)?;
    usage.total = stat.files();
    usage.available = stat.files_free();
    usage.used = usage.total - usage.available;
    usage.unit = VolumeUsage_Unit::INODES.into();

    Ok(usage)
}

pub fn have_seccomp() -> bool {
    if cfg!(feature = "seccomp") {
        return true;
    }

    false
}

fn get_agent_details() -> AgentDetails {
    let mut detail = AgentDetails::new();

    detail.set_version(AGENT_VERSION.to_string());
    detail.set_supports_seccomp(have_seccomp());
    detail.init_daemon = unistd::getpid() == Pid::from_raw(1);

    detail.device_handlers = Vec::new();
    detail.storage_handlers = STORAGE_HANDLERS.get_handlers();
    detail.extra_features = get_build_features();
    detail.extra_features.push("output-replay".into());

    detail
}

// A restore can run between the two polls of a biased select. Hold the
// generation read lock only for this poll, never while waiting for I/O.
async fn read_current_output(
    generation: tokio::sync::watch::Receiver<u64>,
    read: impl Future<Output = Result<Vec<u8>>>,
) -> Result<Vec<u8>> {
    tokio::pin!(read);
    poll_fn(|cx| {
        let current = generation.borrow();
        if current.has_changed() {
            return std::task::Poll::Ready(Err(anyhow!(
                "stale process output request invalidated by sandbox restore (phase=poll)"
            )));
        }
        read.as_mut().poll(cx)
    })
    .await
}

pub async fn start(
    s: Arc<Mutex<Sandbox>>,
    server_address: &str,
    init_mode: bool,
    oma: Option<mem_agent::agent::MemAgent>,
) -> Result<TtrpcServer> {
    let agent_service = Box::new(AgentService {
        sandbox: s,
        init_mode,
        oma,
    });
    let aservice = agent_ttrpc::create_agent_service(Arc::new(*agent_service));

    let health_service = Box::new(HealthService {});
    let hservice = health_ttrpc::create_health(Arc::new(*health_service));

    let listener = vsock::create_listener(server_address)
        .await
        .context("creating listener")?;

    let server = TtrpcServer::new()
        .add_listener(listener)
        .register_service(aservice)
        .register_service(hservice);

    info!(sl(), "ttRPC server started"; "address" => server_address);

    Ok(server)
}

// This function updates the container namespaces configuration based on the
// sandbox information. When the sandbox is created, it can be setup in a way
// that all containers will share some specific namespaces. This is the agent
// responsibility to create those namespaces so that they can be shared across
// several containers.
// If the sandbox has not been setup to share namespaces, then we assume all
// containers will be started in their own new namespace.
// The value of a.sandbox.sharedPidNs.path will always override the namespace
// path set by the spec, since we will always ignore it. Indeed, it makes no
// sense to rely on the namespace path provided by the host since namespaces
// are different inside the guest.
fn update_container_namespaces(
    sandbox: &Sandbox,
    spec: &mut Spec,
    sandbox_pidns: bool,
) -> Result<()> {
    let linux = spec
        .linux_mut()
        .as_mut()
        .ok_or_else(|| anyhow!(ERR_NO_LINUX_FIELD))?;

    if let Some(namespaces) = linux.namespaces_mut() {
        for namespace in namespaces.iter_mut() {
            if namespace.typ().to_string() == NSTYPEIPC {
                namespace.set_path(if !sandbox.shared_ipcns.path.is_empty() {
                    Some(PathBuf::from(&sandbox.shared_ipcns.path))
                } else {
                    None
                });
                continue;
            }
            if namespace.typ().to_string() == NSTYPEUTS {
                namespace.set_path(if !sandbox.shared_utsns.path.is_empty() {
                    Some(PathBuf::from(&sandbox.shared_utsns.path))
                } else {
                    None
                });
                continue;
            }
        }

        // update pid namespace
        let mut pid_ns = LinuxNamespace::default();
        pid_ns.set_typ(oci::LinuxNamespaceType::try_from(NSTYPEPID).unwrap());

        // Use shared pid ns if useSandboxPidns has been set in either
        // the create_sandbox request or create_container request.
        // Else set this to empty string so that a new pid namespace is
        // created for the container.
        if sandbox_pidns {
            if let Some(ref pidns) = &sandbox.sandbox_pidns {
                if !pidns.path.is_empty() {
                    pid_ns.set_path(Some(PathBuf::from(&pidns.path)));
                }
            } else if !sandbox.containers.is_empty() {
                return Err(anyhow!(ERR_NO_SANDBOX_PIDNS));
            }
        }

        namespaces.push(pid_ns);
    }

    Ok(())
}

async fn remove_container_resources(sandbox: &mut Sandbox, cid: &str) -> Result<()> {
    let mut cmounts: Vec<String> = vec![];

    // Find the sandbox storage used by this container
    let mounts = sandbox.container_mounts.get(cid);
    if let Some(mounts) = mounts {
        for m in mounts.iter() {
            if sandbox.storages.contains_key(m) {
                cmounts.push(m.to_string());
            }
        }
    }

    for m in cmounts.iter() {
        if let Err(err) = sandbox.remove_sandbox_storage(m).await {
            error!(
                sl(),
                "failed to unset_and_remove_sandbox_storage for container {}, error: {:?}",
                cid,
                err
            );
        }
    }

    // Cleanup dm-verity devices for this container (after all mounts are unmounted)
    if let Some(verity_devices) = sandbox.container_verity_devices.remove(cid) {
        #[cfg(feature = "devicemapper")]
        if !verity_devices.is_empty() {
            cleanup_dmverity_devices(&verity_devices, &sandbox.logger);
        }
        let _ = verity_devices;
    }

    sandbox.container_mounts.remove(cid);
    sandbox.oom_ids.remove(cid);
    sandbox.containers.remove(cid);
    // Remove any host -> guest mappings for this container
    sandbox.pcimap.remove(cid);
    Ok(())
}

fn append_guest_hooks(s: &Sandbox, oci: &mut Spec) -> Result<()> {
    if let Some(ref guest_hooks) = s.hooks {
        if let Some(hooks) = oci.hooks_mut() {
            util::merge(hooks.poststart_mut(), guest_hooks.prestart());
            util::merge(hooks.poststart_mut(), guest_hooks.poststart());
            util::merge(hooks.poststop_mut(), guest_hooks.poststop());
        } else {
            let _oci_hooks = oci.set_hooks(Some(Hooks::default()));
            if let Some(hooks) = oci.hooks_mut() {
                hooks.set_prestart(guest_hooks.prestart().clone());
                hooks.set_poststart(guest_hooks.poststart().clone());
                hooks.set_poststop(guest_hooks.poststop().clone());
            }
        }
    }

    Ok(())
}

// Check if the container process installed the
// handler for specific signal.
fn is_signal_handled(proc_status_file: &str, signum: u32) -> bool {
    let shift_count: u64 = if signum == 0 {
        // signum 0 is used to check for process liveness.
        // Since that signal is not part of the mask in the file, we only need
        // to know if the file (and therefore) process exists to handle
        // that signal.
        return fs::metadata(proc_status_file).is_ok();
    } else if signum > 64 {
        // Ensure invalid signum won't break bit shift logic
        warn!(sl(), "received invalid signum {}", signum);
        return false;
    } else {
        (signum - 1).into()
    };

    // Open the file in read-only mode (ignoring errors).
    let file = match File::open(proc_status_file) {
        Ok(f) => f,
        Err(_) => {
            warn!(sl(), "failed to open file {}", proc_status_file);
            return false;
        }
    };

    let sig_mask: u64 = 1 << shift_count;
    let reader = BufReader::new(file);

    // read lines start with SigBlk/SigIgn/SigCgt and check any match the signal mask
    reader
        .lines()
        .map_while(Result::ok)
        .filter(|line| {
            line.starts_with("SigBlk:")
                || line.starts_with("SigIgn:")
                || line.starts_with("SigCgt:")
        })
        .any(|line| {
            let mask_vec: Vec<&str> = line.split(':').collect();
            if mask_vec.len() == 2 {
                let sig_str = mask_vec[1].trim();
                if let Ok(sig) = u64::from_str_radix(sig_str, 16) {
                    return sig & sig_mask == sig_mask;
                }
            }
            false
        })
}

fn do_mem_hotplug_by_probe(addrs: &[u64]) -> Result<()> {
    for addr in addrs.iter() {
        fs::write(SYSFS_MEMORY_HOTPLUG_PROBE_PATH, format!("{:#X}", *addr))?;
    }
    Ok(())
}

fn do_set_guest_date_time(sec: i64, usec: i64) -> Result<()> {
    let tv = libc::timeval {
        tv_sec: sec,
        tv_usec: usec,
    };

    let ret = unsafe {
        libc::settimeofday(
            &tv as *const libc::timeval,
            std::ptr::null::<libc::timezone>(),
        )
    };

    Errno::result(ret).map(drop)?;

    Ok(())
}

/// do_copy_file creates a file, directory or symlink beneath the provided directory.
///
/// The function guarantees that no content is written outside of the directory. However, a symlink
/// created by this function might point outside the shared directory. Other users of that
/// directory need to consider whether they trust the host, or handle the directory with the same
/// care as do_copy_file.
///
/// Parent directories are created, if they don't exist already. For these implicit operations, the
/// permissions are set with req.dir_mode. The actual target is created with permissions from
/// req.file_mode, even if it's a directory.
///
/// If req.file_mode requests a symbolic link, the link is created pointing to the path in
/// req.data. In that case, req.file_mode is ignored because symlinks don't have permissions on
/// Linux.
///
/// If this function returns an error, the filesystem may be in an unexpected state. This is not
/// significant for the caller, since errors are almost certainly not retriable. The runtime should
/// abandon this VM instead.
fn do_copy_file(req: &CopyFileRequest, shared_dir: &PathBuf) -> Result<()> {
    let insecure_full_path = PathBuf::from(req.path.as_str());
    let path = insecure_full_path
        .strip_prefix(shared_dir)
        .context(format!(
            "removing {:?} prefix from {}",
            shared_dir, req.path
        ))?;

    // The shared directory might not exist yet, but we need to create it in order to open the root.
    std::fs::create_dir_all(shared_dir)?;
    let root = pathrs::Root::open(shared_dir)?;

    // Create parent directories if missing
    if let Some(parent) = path.parent() {
        let dir = root
            .mkdir_all(
                parent,
                &std::fs::Permissions::from_mode(req.dir_mode & IMPLICIT_DIRECTORY_PERMISSION_MASK),
            )
            .context("mkdir_all parent")?
            .reopen(OpenFlags::O_DIRECTORY)
            .context("reopen parent")?;

        // TODO(burgerdev): why are we only applying this to the immediate parent?
        unistd::fchown(
            dir,
            Some(Uid::from_raw(req.uid as u32)),
            Some(Gid::from_raw(req.gid as u32)),
        )
        .context("fchown parent")?
    }

    let sflag = stat::SFlag::from_bits_truncate(req.file_mode);

    if sflag.contains(stat::SFlag::S_IFDIR) {
        // Directories are somewhat special: for backwards compatibility, we need to preserve an
        // existing directory at path, so we can't just remove_all. Instead, we try to remove a
        // file and just don't propagate the error if it's a directory or doesn't exist.
        root.remove_file(path).or_else(|e| match e.kind() {
            pathrs::error::ErrorKind::OsError(Some(errno))
                if errno == libc::ENOENT || errno == libc::EISDIR =>
            {
                Ok(())
            }
            _ => Err(e),
        })?;

        // mkdir_all does not support the setuid/setgid/sticky bits, so we first create the
        // directory with the stricter mask and then change permissions with the correct mask.
        let dir = root
            .mkdir_all(
                path,
                &std::fs::Permissions::from_mode(
                    req.file_mode & IMPLICIT_DIRECTORY_PERMISSION_MASK,
                ),
            )
            .context("mkdir_all dir")?
            .reopen(OpenFlags::O_DIRECTORY)
            .context("reopen dir")?;
        dir.set_permissions(std::fs::Permissions::from_mode(
            req.file_mode & FILE_PERMISSION_MASK,
        ))?;

        unistd::fchown(
            dir,
            Some(Uid::from_raw(req.uid as u32)),
            Some(Gid::from_raw(req.gid as u32)),
        )
        .context("fchown dir")?;

        return Ok(());
    }

    // Remove any existing file if we're not resuming a chunked upload.
    if req.offset == 0 {
        // Remove anything that might already exist at the target location.
        // This is safe even for a symlink leaf, remove_all removes the named inode in its parent dir.
        root.remove_all(path).or_else(|e| match e.kind() {
            pathrs::error::ErrorKind::OsError(Some(errno)) if errno == libc::ENOENT => Ok(()),
            _ => Err(e),
        })?;
    }

    // Handle symlink creation
    if sflag.contains(stat::SFlag::S_IFLNK) {
        // Create new symbolic link
        let symlink_target = PathBuf::from(OsStr::from_bytes(&req.data));
        root.create(path, &pathrs::InodeType::Symlink(symlink_target))
            .context("create symlink")?;

        // Set symlink ownership.
        // At the time of writing this, there was no API for creating the symlink and opening a
        // handle to the created inode. Best we can do is to resolve it again under the root and
        // hope that its still the same inode, but at least we guarantee that we're changing
        // ownership only within the shared directory.
        nix::unistd::fchownat(
            root,
            path,
            Some(Uid::from_raw(req.uid as u32)),
            Some(Gid::from_raw(req.gid as u32)),
            nix::fcntl::AtFlags::AT_SYMLINK_NOFOLLOW,
        )
        .context("fchownat")?;

        // Symlinks don't have permissions on Linux!
        return Ok(());
    }

    let mut tmpfile = path.to_path_buf();
    tmpfile.set_extension("tmp");

    // Write file content.
    let flags = if req.offset == 0 {
        OpenFlags::O_RDWR | OpenFlags::O_CREAT | OpenFlags::O_TRUNC
    } else {
        OpenFlags::O_RDWR | OpenFlags::O_CREAT
    };
    let file = root
        .create_file(
            &tmpfile,
            flags,
            &std::fs::Permissions::from_mode(req.file_mode & FILE_PERMISSION_MASK),
        )
        .context("create_file")?;
    file.write_all_at(req.data.as_slice(), req.offset as u64)
        .context("write_all_at")?;

    // Check whether we're waiting for more data.

    let st = nix::sys::stat::fstat(&file).context("fstat")?;
    if st.st_size != req.file_size {
        return Ok(());
    }

    // Things like umask can change the permissions after create, make sure that they stay
    file.set_permissions(std::fs::Permissions::from_mode(
        req.file_mode & FILE_PERMISSION_MASK,
    ))
    .context("set_permissions")?;

    unistd::fchown(
        file,
        Some(Uid::from_raw(req.uid as u32)),
        Some(Gid::from_raw(req.gid as u32)),
    )
    .context("fchown")?;

    nix::fcntl::renameat(&root, &tmpfile, &root, path).context("renameat")?;

    Ok(())
}

async fn do_add_swap(sandbox: &Arc<Mutex<Sandbox>>, req: &AddSwapRequest) -> Result<()> {
    let mut slots = Vec::new();
    for slot in &req.PCIPath {
        slots.push(pci::SlotFn::new(*slot, 0)?);
    }
    let pcipath = pci::Path::new(slots)?;
    // Default all virtio devices to root_complex 00 aka pcie.0
    let root_complex = "00";
    let dev_name = get_virtio_blk_pci_device_name(sandbox, root_complex, &pcipath).await?;

    let c_str = CString::new(dev_name)?;
    let ret = unsafe { libc::swapon(c_str.as_ptr() as *const c_char, 0) };
    if ret != 0 {
        return Err(anyhow!(
            "libc::swapon get error {}",
            io::Error::last_os_error()
        ));
    }

    Ok(())
}

async fn do_add_swap_path(req: &AddSwapPathRequest) -> Result<()> {
    let c_str = CString::new(req.path.clone())?;
    let ret = unsafe { libc::swapon(c_str.as_ptr() as *const c_char, 0) };
    if ret != 0 {
        return Err(anyhow!(
            "libc::swapon get error {}",
            io::Error::last_os_error()
        ));
    }

    Ok(())
}

// Rebinding changes the public ID but keeps the original bundle mounted.
fn check_container_id(sandbox: &Sandbox, cid: &str) -> Result<()> {
    let bundle = Path::new(CONTAINER_BASE).join(cid);
    if sandbox.containers.contains_key(cid)
        || sandbox
            .containers
            .values()
            .any(|c| Path::new(&c.root) == bundle)
    {
        bail!("container ID or bundle {cid} is already in use");
    }
    Ok(())
}

// Setup container bundle under CONTAINER_BASE, which is cleaned up
// before removing a container.
// - bundle path is /<CONTAINER_BASE>/<cid>/
// - config.json at /<CONTAINER_BASE>/<cid>/config.json
// - container rootfs bind mounted at /<CONTAINER_BASE>/<cid>/rootfs
// - modify container spec root to point to /<CONTAINER_BASE>/<cid>/rootfs
// Returns the previous cwd and the private sandbox files created in the
// bundle, which the caller must remove if the container is not created.
pub fn setup_bundle(cid: &str, spec: &mut Spec) -> Result<(PathBuf, Vec<PathBuf>)> {
    let spec_root = if let Some(sr) = &spec.root() {
        sr
    } else {
        return Err(anyhow!(nix::Error::EINVAL));
    };

    let bundle_path = Path::new(CONTAINER_BASE).join(cid);
    let config_path = bundle_path.join("config.json");
    let rootfs_path = bundle_path.join("rootfs");
    let spec_root_path = spec_root.path();

    let rootfs_exists = Path::new(&rootfs_path).exists();
    info!(
        sl(),
        "The rootfs_path is {:?} and exists: {}", rootfs_path, rootfs_exists
    );

    if !rootfs_exists {
        fs::create_dir_all(&rootfs_path)?;
        baremount(
            spec_root_path,
            &rootfs_path,
            "bind",
            MsFlags::MS_BIND,
            "",
            &sl(),
        )?;
    }

    let mut oci_root = oci::Root::default();
    oci_root.set_path(rootfs_path);
    oci_root.set_readonly(spec_root.readonly());
    spec.set_root(Some(oci_root));

    let sandbox_files = copy_sandbox_files(spec, &bundle_path)?;

    let enter_bundle = || -> Result<PathBuf> {
        let _ = spec.save(
            config_path
                .to_str()
                .ok_or_else(|| anyhow!("cannot convert path to unicode"))?,
        );

        let olddir = unistd::getcwd().context("cannot getcwd")?;
        unistd::chdir(
            bundle_path
                .to_str()
                .ok_or_else(|| anyhow!("cannot convert bundle path to unicode"))?,
        )?;
        Ok(olddir)
    };
    let olddir = enter_bundle().inspect_err(|_| remove_sandbox_files(&sandbox_files))?;

    Ok((olddir, sandbox_files))
}

fn load_kernel_module(module: &protocols::agent::KernelModule) -> Result<()> {
    if module.name.is_empty() {
        return Err(anyhow!("Kernel module name is empty"));
    }

    info!(
        sl(),
        "load_kernel_module {}: {:?}", module.name, module.parameters
    );

    if !module
        .name
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
        || module.name.starts_with('-')
    {
        return Err(anyhow!("invalid kernel module name: {}", module.name));
    }
    let mut args = vec!["-v", "--", &module.name];

    if !module.parameters.is_empty() {
        args.extend(module.parameters.iter().map(String::as_str));
    }

    let output = Command::new(MODPROBE_PATH)
        .args(args.as_slice())
        .stdout(Stdio::piped())
        .output()?;

    let status = output.status;
    if status.success() {
        return Ok(());
    }

    match status.code() {
        Some(code) => {
            let std_out = String::from_utf8_lossy(&output.stdout);
            let std_err = String::from_utf8_lossy(&output.stderr);
            let msg =
                format!("load_kernel_module return code: {code} stdout:{std_out} stderr:{std_err}");
            Err(anyhow!(msg))
        }
        None => Err(anyhow!("Process terminated by signal")),
    }
}

fn is_sealed_secret_path(source_path: &str) -> bool {
    // Base path to check
    let base_path = "/run/kata-containers/shared/containers";
    // Paths to exclude
    let excluded_suffixes = [
        "resolv.conf",
        "termination-log",
        "hostname",
        "hosts",
        "serviceaccount",
    ];

    // Ensure the path starts with the base path and does not end with any excluded suffix
    source_path.starts_with(base_path)
        && !excluded_suffixes
            .iter()
            .any(|suffix| source_path.ends_with(suffix))
}

async fn cdh_handler_trusted_storage(oci: &mut Spec) -> Result<()> {
    let linux = oci
        .linux()
        .as_ref()
        .ok_or_else(|| anyhow!("Spec didn't contain linux field"))?;

    if let Some(devices) = linux.devices() {
        for specdev in devices.iter() {
            if specdev.path().as_path().to_str() == Some(TRUSTED_IMAGE_STORAGE_DEVICE) {
                let dev_major_minor = format!("{}:{}", specdev.major(), specdev.minor());
                cdh_secure_mount(
                    "block-device",
                    &dev_major_minor,
                    "luks2",
                    KATA_IMAGE_WORK_DIR,
                    "-E lazy_journal_init",
                )
                .await?;
                break;
            }
        }
    }
    Ok(())
}

pub(crate) async fn cdh_secure_mount(
    device_type: &str,
    device_id: &str,
    encrypt_type: &str,
    mount_point: &str,
    mkfs_opts: &str,
) -> Result<()> {
    if !confidential_data_hub::is_cdh_client_initialized() {
        bail!(
            "cannot securely mount device {device_id} at {mount_point}: CDH client not initialized"
        );
    }

    let integrity = AGENT_CONFIG.secure_storage_integrity.to_string();

    info!(
        sl(),
        "cdh_secure_mount: device_type {}, device_id {}, encrypt_type {}, integrity {}, mkfs_opts {}",
        device_type,
        device_id,
        encrypt_type,
        integrity,
        mkfs_opts
    );

    let options = std::collections::HashMap::from([
        ("deviceId".to_string(), device_id.to_string()),
        ("sourceType".to_string(), "empty".to_string()),
        ("targetType".to_string(), "fileSystem".to_string()),
        ("filesystemType".to_string(), "ext4".to_string()),
        ("mkfsOpts".to_string(), mkfs_opts.to_string()),
        ("encryptionType".to_string(), encrypt_type.to_string()),
        ("dataIntegrity".to_string(), integrity),
    ]);

    std::fs::create_dir_all(mount_point).inspect_err(|e| {
        error!(
            sl(),
            "Failed to create mount point directory {}: {:?}", mount_point, e
        );
    })?;

    confidential_data_hub::secure_mount(device_type, &options, vec![], mount_point).await?;

    Ok(())
}

async fn unseal_envs(envs: &mut [String]) {
    for env in envs.iter_mut() {
        match confidential_data_hub::unseal_env(env).await {
            Ok(unsealed_env) => *env = unsealed_env.to_string(),
            Err(e) => {
                warn!(sl(), "Failed to unseal secret: {}", e)
            }
        }
    }
}

async fn cdh_handler_sealed_secrets(oci: &mut Spec) -> Result<()> {
    if !confidential_data_hub::is_cdh_client_initialized() {
        return Ok(());
    }
    let process = oci
        .process_mut()
        .as_mut()
        .ok_or_else(|| anyhow!("Spec didn't contain process field"))?;
    if let Some(envs) = process.env_mut().as_mut() {
        unseal_envs(envs).await;
    }

    let mounts = oci
        .mounts_mut()
        .as_mut()
        .ok_or_else(|| anyhow!("Spec didn't contain mounts field"))?;

    for m in mounts.iter_mut() {
        let Some(source_path) = m.source().as_ref().and_then(|p| p.to_str()) else {
            warn!(sl(), "Mount source is None or invalid");
            continue;
        };

        // Check if source_path starts with "/run/kata-containers/shared/containers"
        // For a volume mount path /mydir,
        // the secret file path will be like this under the /run/kata-containers/shared/containers dir
        // a128482812bad768f404e063f225decd425fc94a673aec4add45a9caa1122ccb-75490e32e51da3ff-mydir
        // We can ignore few paths like: resolv.conf, termination-log, hostname,hosts,serviceaccount
        if is_sealed_secret_path(source_path) {
            debug!(
                sl(),
                "Calling unseal_file for - source: {:?} destination: {:?}",
                source_path,
                m.destination()
            );
            // Call unseal_file. This function checks the files under the source_path
            // for the sealed secret header and unseal it if the header is present.
            // This is suboptimal as we are going through every file under the source_path.
            // But currently there is no quick way to determine which volume-mount is referring
            // to a sealed secret without reading the file.
            // And relying on file naming heuristic is inflexible. So we are going with this approach.
            if let Err(e) = confidential_data_hub::unseal_file(source_path).await {
                warn!(
                    sl(),
                    "Failed to unseal file: {:?}, Error: {:?}", source_path, e
                );
            }
        }
    }

    Ok(())
}

#[cfg(test)]
#[allow(dead_code)]
mod tests {
    use std::time::{SystemTime, UNIX_EPOCH};

    use super::*;
    use crate::{
        metrics::{get_metrics_with_filesystem_collector, MetricsState},
        namespace::Namespace,
        protocols::{agent_ttrpc_async::AgentService as _, health_ttrpc_async::Health as _},
    };
    use anyhow::{bail, ensure};
    use nix::mount;
    use nix::sched::{unshare, CloneFlags};
    use oci::{
        HookBuilder, HooksBuilder, Linux, LinuxBuilder, LinuxDeviceCgroupBuilder, LinuxNamespace,
        LinuxNamespaceBuilder, LinuxResourcesBuilder, SpecBuilder,
    };
    use oci_spec::runtime::{LinuxNamespaceType, Root};
    use serial_test::serial;
    use tempfile::{tempdir, TempDir};
    use test_utils::{assert_result, skip_if_not_root};
    use ttrpc::{r#async::TtrpcContext, MessageHeader};
    use which::which;

    const CGROUP_PARENT: &str = "kata.agent.test.k8s.io";

    fn check_command(cmd: &str) -> bool {
        which(cmd).is_ok()
    }

    fn mk_ttrpc_context() -> TtrpcContext {
        TtrpcContext {
            mh: MessageHeader::default(),
            metadata: std::collections::HashMap::new(),
            timeout_nano: 0,
        }
    }

    fn create_dummy_opts() -> CreateOpts {
        let start = SystemTime::now();
        let since_the_epoch = start
            .duration_since(UNIX_EPOCH)
            .expect("Time went backwards");

        let mut root = Root::default();
        root.set_path(PathBuf::from("/"));

        let linux_resources = LinuxResourcesBuilder::default()
            .devices(vec![LinuxDeviceCgroupBuilder::default()
                .allow(true)
                .access("rwm")
                .build()
                .unwrap()])
            .build()
            .unwrap();

        let cgroups_path = format!(
            "/{}/dummycontainer{}",
            CGROUP_PARENT,
            since_the_epoch.as_micros()
        );

        let spec = SpecBuilder::default()
            .linux(
                LinuxBuilder::default()
                    .cgroups_path(cgroups_path)
                    .resources(linux_resources)
                    .build()
                    .unwrap(),
            )
            .root(root)
            .build()
            .unwrap();

        CreateOpts {
            cgroup_name: "".to_string(),
            use_systemd_cgroup: false,
            no_pivot_root: false,
            no_new_keyring: false,
            spec: Some(spec),
            rootless_euid: false,
            rootless_cgroup: false,
            container_name: "".to_string(),
        }
    }

    #[tokio::test]
    async fn rebound_container_keeps_its_bundle_until_removal() {
        skip_if_not_root!();
        let mut sandbox = Sandbox::new(&slog_scope::logger()).unwrap();
        let (mut ctr, _dir) = create_linuxcontainer();
        ctr.root = format!("{CONTAINER_BASE}/source");
        ctr.id = "target".into();
        sandbox.add_container(ctr);

        assert!(check_container_id(&sandbox, "source").is_err());
        assert!(check_container_id(&sandbox, "target").is_err());
        check_container_id(&sandbox, "other").unwrap();

        sandbox.containers.remove("target");
        check_container_id(&sandbox, "source").unwrap();
    }

    #[tokio::test]
    async fn rebind_rejects_a_pending_create_until_cancelled() {
        skip_if_not_root!();
        let mut sandbox = Sandbox::new(&slog_scope::logger()).unwrap();
        let (ctr, _dir) = create_linuxcontainer();
        let mapping = protocols::agent::ContainerIDMapping {
            old_id: ctr.id.clone(),
            new_id: "target".into(),
            ..Default::default()
        };
        sandbox.add_container(ctr);
        let token = sandbox.reserve_create("target").unwrap();
        let mut pending = Box::pin(async move {
            let _token = token;
            std::future::pending::<()>().await;
        });
        assert!(futures::poll!(pending.as_mut()).is_pending());
        assert!(sandbox.reserve_create("target").is_err());
        let err = sandbox
            .rebind_sandbox("sandbox", &[mapping], "", vec![])
            .await
            .unwrap_err();
        assert!(err.to_string().contains("being created"));
        drop(pending);
        sandbox.reserve_create("target").unwrap();
    }

    fn create_linuxcontainer() -> (LinuxContainer, TempDir) {
        let dir = tempdir().expect("failed to make tempdir");

        (
            LinuxContainer::new(
                "some_id",
                dir.path().join("rootfs").to_str().unwrap(),
                None,
                create_dummy_opts(),
                &slog_scope::logger(),
            )
            .unwrap(),
            dir,
        )
    }

    #[tokio::test]
    async fn invalidation_between_select_branches_prevents_the_read() {
        let (tx, mut generation) = tokio::sync::watch::channel(0);
        let read = read_current_output(generation.clone(), async {
            panic!("a stale request must not poll the pipe");
        });
        assert!(futures::poll!(Box::pin(generation.changed())).is_pending());
        tx.send_modify(|value| *value += 1);
        assert!(read
            .await
            .unwrap_err()
            .to_string()
            .contains("stale process output"));
    }

    #[tokio::test]
    async fn invalidating_pending_stdout_preserves_output_for_the_next_reader() {
        skip_if_not_root!();
        let logger = slog::Logger::root(slog::Discard, o!());
        let mut sandbox = Sandbox::new(&logger).unwrap();
        let (mut ctr, _dir) = create_linuxcontainer();
        let cid = ctr.id.clone();
        let mut init =
            Process::new(&logger, &oci::Process::default(), &cid, true, 4096, None).unwrap();
        let stdout = init.get_writer(StreamType::Stdout).unwrap();
        ctr.init_process_pid = init.pid;
        ctr.processes.insert(cid.clone(), init);
        sandbox.add_container(ctr);
        let service = AgentService {
            sandbox: Arc::new(Mutex::new(sandbox)),
            init_mode: true,
            oma: None,
        };
        let req = protocols::agent::ReadStreamRequest {
            container_id: cid.clone(),
            len: 4,
            ..Default::default()
        };

        // Poll the old request on an empty pipe before invalidating it.
        let (old, ()) = tokio::join!(
            biased;
            timeout(Duration::from_secs(2), service.do_read_stream(&req, true)),
            async {
                let sandbox = service.sandbox.lock().await;
                sandbox.containers[&cid].processes[&cid].invalidate_output_readers();
            },
        );
        assert!(old
            .unwrap()
            .unwrap_err()
            .to_string()
            .contains("stale process output"));

        stdout.lock().await.write_all(b"next").await.unwrap();
        let next = timeout(Duration::from_secs(2), service.do_read_stream(&req, true))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(next.data, b"next");
    }

    #[tokio::test]
    async fn replay_completed_output_without_consuming_the_next_chunk() {
        skip_if_not_root!();
        let logger = slog::Logger::root(slog::Discard, o!());
        let mut sandbox = Sandbox::new(&logger).unwrap();
        let (mut ctr, _dir) = create_linuxcontainer();
        let cid = ctr.id.clone();
        let mut init =
            Process::new(&logger, &oci::Process::default(), &cid, true, 4096, None).unwrap();
        let stdout = init.get_writer(StreamType::Stdout).unwrap();
        let stderr = init.get_writer(StreamType::Stderr).unwrap();
        let reader = init.get_reader(StreamType::ParentStdout).unwrap();
        ctr.init_process_pid = init.pid;
        ctr.processes.insert(cid.clone(), init);
        sandbox.add_container(ctr);
        let service = AgentService {
            sandbox: Arc::new(Mutex::new(sandbox)),
            init_mode: true,
            oma: None,
        };

        stdout
            .lock()
            .await
            .write_all(b"AAAABBBBCCCCDDDDEEEE")
            .await
            .unwrap();
        stderr.lock().await.write_all(b"11112222").await.unwrap();
        let read = |stdout, read_session_id, read_request_id| {
            let req = protocols::agent::ReadStreamRequest {
                container_id: cid.clone(),
                len: 4,
                read_session_id,
                read_request_id,
                ..Default::default()
            };
            let service = &service;
            async move {
                timeout(Duration::from_secs(2), service.do_read_stream(&req, stdout))
                    .await
                    .unwrap()
                    .unwrap()
                    .data
            }
        };

        // Simulate lost replies by repeating the completed reads.
        assert_eq!(read(true, 1, 1).await, b"AAAA");
        assert_eq!(read(false, 1, 1).await, b"1111");
        assert_eq!(read(true, 1, 1).await, b"AAAA");
        assert_eq!(read(false, 1, 1).await, b"1111");
        // A second disconnect must not consume the cached reply either.
        assert_eq!(read(true, 1, 1).await, b"AAAA");
        assert_eq!(read(true, 1, 2).await, b"BBBB");
        assert_eq!(read(false, 1, 2).await, b"2222");

        // A new session must not inherit a previous reader's cached reply.
        assert_eq!(read(true, 2, 2).await, b"CCCC");
        assert_eq!(read(true, 0, 0).await, b"DDDD");
        assert_eq!(read(true, 0, 0).await, b"EEEE");

        // The writers stay open past exit. A lost timeout EOF must replay
        // without consuming bytes written afterwards.
        let (out, err, ()) = tokio::join!(
            biased;
            read(true, 3, 1),
            read(false, 3, 1),
            async {
                service.sandbox.lock().await.find_container_process(&cid, "").unwrap().notify_term_close();
            }
        );
        assert!(out.is_empty() && err.is_empty());
        stdout.lock().await.write_all(b"late").await.unwrap();
        stderr.lock().await.write_all(b"more").await.unwrap();
        assert!(read(true, 3, 1).await.is_empty());
        assert!(read(false, 3, 1).await.is_empty());
        assert_eq!(read(true, 3, 2).await, b"late");
        assert_eq!(read(false, 3, 2).await, b"more");

        // A queued read cannot cache EOF while another reader owns the lock.
        let guard = reader.lock().await;
        let queued = protocols::agent::ReadStreamRequest {
            container_id: cid.clone(),
            len: 4,
            read_session_id: 3,
            read_request_id: 3,
            ..Default::default()
        };
        let (result, legacy, ()) = tokio::join!(
            biased;
            timeout(Duration::from_secs(2), service.do_read_stream(&queued, true)),
            read(true, 0, 0),
            async {
                service.sandbox.lock().await.find_container_process(&cid, "").unwrap().notify_term_close();
            }
        );
        let err = result.unwrap().unwrap_err();
        assert!(err
            .to_string()
            .contains("exit-drain timed out waiting for the reader"));
        assert!(legacy.is_empty());
        drop(guard);
        assert_eq!(read(true, 3, 2).await, b"late");
    }

    #[tokio::test]
    async fn wait_process_replays_only_the_current_containers_init_status() {
        skip_if_not_root!();
        let logger = slog::Logger::root(slog::Discard, o!());
        let mut sandbox = Sandbox::new(&logger).unwrap();
        let (mut ctr, _dir) = create_linuxcontainer();
        let cid = ctr.id.clone();
        let mut init =
            Process::new(&logger, &oci::Process::default(), &cid, true, 4096, None).unwrap();
        init.exit_code = 17;
        ctr.init_process_pid = init.pid;
        let exit = init.exit_tx.take();
        ctr.processes.insert(cid.clone(), init);
        sandbox.add_container(ctr);
        let service = AgentService {
            sandbox: Arc::new(Mutex::new(sandbox)),
            init_mode: true,
            oma: None,
        };
        let req = protocols::agent::WaitProcessRequest {
            container_id: cid.clone(),
            ..Default::default()
        };
        let (first, second, _) = tokio::join!(
            biased;
            service.do_wait_process(req.clone()),
            service.do_wait_process(req.clone()),
            async {
                let mut sandbox = service.sandbox.lock().await;
                let mut ctr = sandbox.containers.remove(&cid).unwrap();
                ctr.id = "target".into();
                sandbox.add_container(ctr);
                // Reuse the old key and PID with a different exit channel.
                let (mut other, _dir) = create_linuxcontainer();
                let mut process = Process::new(&logger, &oci::Process::default(), &cid, true, 4096, None).unwrap();
                process.pid = sandbox.containers["target"].init_process_pid;
                other.processes.insert(cid.clone(), process);
                sandbox.add_container(other);
                drop(exit);
            },
        );
        assert_eq!(first.unwrap().status, 17);
        assert_eq!(second.unwrap().status, 17);
        assert!(service.sandbox.lock().await.containers[&cid]
            .processes
            .contains_key(&cid));
        let cid = "target".to_string();
        let req = protocols::agent::WaitProcessRequest {
            container_id: cid.clone(),
            ..req
        };
        assert!(service.sandbox.lock().await.containers[&cid]
            .processes
            .is_empty());
        assert_eq!(
            service.do_wait_process(req.clone()).await.unwrap().status,
            17
        );
        let exec = protocols::agent::WaitProcessRequest {
            exec_id: "other".into(),
            ..req.clone()
        };
        assert!(service.do_wait_process(exec).await.is_err());
        service.sandbox.lock().await.containers.remove(&cid);
        assert!(service.do_wait_process(req.clone()).await.is_err());
        let (mut replacement, _dir2) = create_linuxcontainer();
        replacement.id = cid;
        service.sandbox.lock().await.add_container(replacement);
        assert!(service.do_wait_process(req).await.is_err());
    }

    #[tokio::test]
    async fn test_do_remove_container_after_failed_create() {
        let logger = slog::Logger::root(slog::Discard, o!());
        let mut sandbox = Sandbox::new(&logger).unwrap();
        let cid = "failed-create";
        let other_cid = "other-container";
        let private_storage = "/test/failed-create/private";
        let shared_storage = "/test/shared";
        sandbox.add_sandbox_storage(private_storage, false).await;
        sandbox.add_sandbox_storage(shared_storage, false).await;
        let shared_state = sandbox.add_sandbox_storage(shared_storage, false).await;
        sandbox.container_mounts.insert(
            cid.to_string(),
            vec![private_storage.to_string(), shared_storage.to_string()],
        );
        sandbox
            .container_mounts
            .insert(other_cid.to_string(), vec![shared_storage.to_string()]);
        let mapping = std::collections::HashMap::from([(
            "0000:01:00.0".parse().unwrap(),
            "0000:00:06.0".parse().unwrap(),
        )]);
        sandbox.pcimap.insert(cid.to_string(), mapping);
        sandbox.pcimap.entry(other_cid.to_string()).or_default();
        sandbox
            .container_verity_devices
            .entry(cid.to_string())
            .or_default();
        let agent_service = AgentService {
            sandbox: Arc::new(Mutex::new(sandbox)),
            init_mode: true,
            oma: None,
        };

        for _ in 0..2 {
            agent_service
                .do_remove_container(protocols::agent::RemoveContainerRequest {
                    container_id: cid.to_string(),
                    ..Default::default()
                })
                .await
                .unwrap();

            let sandbox = agent_service.sandbox.lock().await;
            assert!(!sandbox.containers.contains_key(cid));
            assert!(!sandbox.container_mounts.contains_key(cid));
            assert!(!sandbox.pcimap.contains_key(cid));
            assert!(!sandbox.container_verity_devices.contains_key(cid));
            assert!(!sandbox.storages.contains_key(private_storage));
            assert!(sandbox.storages.contains_key(shared_storage));
            assert_eq!(shared_state.ref_count().await, 1);
            assert_eq!(
                sandbox.container_mounts[other_cid],
                vec![shared_storage.to_string()]
            );
            assert!(sandbox.pcimap.contains_key(other_cid));
        }
    }

    #[tokio::test]
    async fn test_do_remove_container_rejects_invalid_id() {
        let logger = slog::Logger::root(slog::Discard, o!());
        let agent_service = AgentService {
            sandbox: Arc::new(Mutex::new(Sandbox::new(&logger).unwrap())),
            init_mode: true,
            oma: None,
        };

        for cid in ["", "../container", "/container"] {
            let mut sandbox = agent_service.sandbox.lock().await;
            sandbox.pcimap.entry(cid.to_string()).or_default();
            drop(sandbox);

            agent_service
                .do_remove_container(protocols::agent::RemoveContainerRequest {
                    container_id: cid.to_string(),
                    ..Default::default()
                })
                .await
                .expect_err("invalid container id was accepted");
            assert!(agent_service.sandbox.lock().await.pcimap.contains_key(cid));
        }
    }

    #[tokio::test]
    #[serial]
    async fn test_do_remove_container_preserves_destroy_error() {
        skip_if_not_root!();

        let logger = slog::Logger::root(slog::Discard, o!());
        let mut sandbox = Sandbox::new(&logger).unwrap();
        let (mut container, _root) = create_linuxcontainer();
        let cid = container.id.clone();
        container.config.spec.as_mut().unwrap().set_root(None);
        sandbox.add_container(container);
        sandbox.pcimap.entry(cid.clone()).or_default();
        let agent_service = AgentService {
            sandbox: Arc::new(Mutex::new(sandbox)),
            init_mode: true,
            oma: None,
        };

        let err = agent_service
            .do_remove_container(protocols::agent::RemoveContainerRequest {
                container_id: cid.clone(),
                ..Default::default()
            })
            .await
            .expect_err("container destruction error was hidden");
        assert!(err.to_string().contains("oci.root is none"));
        let sandbox = agent_service.sandbox.lock().await;
        assert!(sandbox.containers.contains_key(&cid));
        assert!(sandbox.pcimap.contains_key(&cid));
        sandbox.containers[&cid].cgroup_manager.destroy().unwrap();
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn blocking_metrics_do_not_block_control_handlers() {
        let logger = slog::Logger::root(slog::Discard, o!());
        let sandbox = Sandbox::new(&logger).unwrap();
        let agent_service = AgentService {
            sandbox: Arc::new(Mutex::new(sandbox)),
            init_mode: true,
            oma: None,
        };

        let state = Arc::new(MetricsState::default());
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();

        let blocked_metrics =
            tokio::spawn(get_metrics_with_filesystem_collector(state, move || {
                let _ = started_tx.send(());
                let _ = release_rx.recv();
            }));

        tokio::time::timeout(std::time::Duration::from_secs(1), started_rx)
            .await
            .expect("filesystem collector did not start")
            .expect("filesystem collector dropped its start notification");

        let ctx = mk_ttrpc_context();
        let health = tokio::time::timeout(
            std::time::Duration::from_millis(250),
            HealthService.check(&ctx, protocols::health::CheckRequest::default()),
        )
        .await
        .expect("health check was blocked by metrics collection")
        .unwrap();
        assert_eq!(health.status(), HealthCheckResponse_ServingStatus::SERVING);

        let signal = tokio::time::timeout(
            std::time::Duration::from_millis(250),
            agent_service.signal_process(&ctx, protocols::agent::SignalProcessRequest::default()),
        )
        .await
        .expect("signal handler was blocked by metrics collection");
        assert!(signal.is_err(), "the test request has no matching process");

        release_tx.send(()).unwrap();

        tokio::time::timeout(std::time::Duration::from_secs(1), blocked_metrics)
            .await
            .expect("metrics collection did not finish after release")
            .unwrap()
            .unwrap();
    }

    #[test]
    fn test_load_kernel_module() {
        let mut m = protocols::agent::KernelModule {
            name: "module_not_exists".to_string(),
            ..Default::default()
        };

        // case 1: module not exists
        let result = load_kernel_module(&m);
        assert!(result.is_err(), "load module should failed");

        // case 2: module name is empty
        m.name = "".to_string();
        let result = load_kernel_module(&m);
        assert!(result.is_err(), "load module should failed");

        skip_if_not_root!();
        // case 3: normal module.
        // normally this module should eixsts...
        m.name = "bridge".to_string();
        let result = load_kernel_module(&m);

        // Skip test if loading kernel modules is not permitted
        // or kernel module is not found
        if let Err(e) = &result {
            let error_string = format!("{e:?}");
            // Let's print out the error message first
            println!("DEBUG: error: {error_string}");
            if error_string.contains("Operation not permitted")
                || error_string.contains("EPERM")
                || error_string.contains("Permission denied")
            {
                println!("INFO: skipping test - loading kernel modules is not permitted in this environment");
                return;
            }
            if error_string.contains("not found") {
                println!("INFO: skipping test - kernel module is not found in this environment");
                return;
            }
        }

        assert!(result.is_ok(), "load module should success");
    }

    #[tokio::test]
    async fn test_append_guest_hooks() {
        let logger = slog::Logger::root(slog::Discard, o!());
        let mut s = Sandbox::new(&logger).unwrap();
        let hooks = HooksBuilder::default()
            .prestart(vec![HookBuilder::default()
                .path(PathBuf::from("foo"))
                .build()
                .unwrap()])
            .build()
            .unwrap();
        s.hooks = Some(hooks);

        let mut oci = Spec::default();
        append_guest_hooks(&s, &mut oci).unwrap();
        assert_eq!(s.hooks, oci.hooks().clone());
    }

    #[tokio::test]
    async fn test_update_interface() {
        let logger = slog::Logger::root(slog::Discard, o!());
        let sandbox = Sandbox::new(&logger).unwrap();

        let agent_service = Box::new(AgentService {
            sandbox: Arc::new(Mutex::new(sandbox)),
            init_mode: true,
            oma: None,
        });

        let req = protocols::agent::UpdateInterfaceRequest::default();
        let ctx = mk_ttrpc_context();

        let result = agent_service.update_interface(&ctx, req).await;

        assert!(result.is_err(), "expected update interface to fail");
    }

    #[tokio::test]
    async fn test_update_routes() {
        let logger = slog::Logger::root(slog::Discard, o!());
        let sandbox = Sandbox::new(&logger).unwrap();
        let agent_service = Box::new(AgentService {
            sandbox: Arc::new(Mutex::new(sandbox)),
            init_mode: true,
            oma: None,
        });

        let req = protocols::agent::UpdateRoutesRequest::default();
        let ctx = mk_ttrpc_context();

        let result = agent_service.update_routes(&ctx, req).await;

        assert!(result.is_err(), "expected update routes to fail");
    }

    #[tokio::test]
    async fn test_add_arp_neighbors() {
        let logger = slog::Logger::root(slog::Discard, o!());
        let sandbox = Sandbox::new(&logger).unwrap();
        let agent_service = Box::new(AgentService {
            sandbox: Arc::new(Mutex::new(sandbox)),
            init_mode: true,
            oma: None,
        });

        let req = protocols::agent::AddARPNeighborsRequest::default();
        let ctx = mk_ttrpc_context();

        let result = agent_service.add_arp_neighbors(&ctx, req).await;

        assert!(result.is_err(), "expected add arp neighbors to fail");
    }

    #[tokio::test]
    #[cfg(not(target_arch = "powerpc64"))]
    #[serial]
    async fn test_do_write_stream() {
        skip_if_not_root!();

        #[derive(Debug)]
        struct TestData<'a> {
            create_container: bool,
            has_fd: bool,
            has_tty: bool,
            break_pipe: bool,

            container_id: &'a str,
            exec_id: &'a str,
            data: Vec<u8>,
            result: Result<protocols::agent::WriteStreamResponse>,
        }

        impl Default for TestData<'_> {
            fn default() -> Self {
                TestData {
                    create_container: true,
                    has_fd: true,
                    has_tty: true,
                    break_pipe: false,

                    container_id: "1",
                    exec_id: "2",
                    data: vec![1, 2, 3],
                    result: Ok(WriteStreamResponse {
                        len: 3,
                        ..WriteStreamResponse::default()
                    }),
                }
            }
        }

        let tests = &[
            TestData {
                ..Default::default()
            },
            TestData {
                has_tty: false,
                ..Default::default()
            },
            TestData {
                break_pipe: true,
                result: Err(anyhow!(std::io::Error::from_raw_os_error(libc::EPIPE))),
                ..Default::default()
            },
            TestData {
                create_container: false,
                result: Err(anyhow!(crate::sandbox::SandboxError::InvalidContainerId)),
                ..Default::default()
            },
            TestData {
                container_id: "8181",
                result: Err(anyhow!(crate::sandbox::SandboxError::InvalidContainerId)),
                ..Default::default()
            },
            TestData {
                data: vec![],
                result: Ok(WriteStreamResponse {
                    len: 0,
                    ..WriteStreamResponse::default()
                }),
                ..Default::default()
            },
        ];

        for (i, d) in tests.iter().enumerate() {
            let msg = format!("test[{i}]: {d:?}");

            let logger = slog::Logger::root(slog::Discard, o!());
            let mut sandbox = Sandbox::new(&logger).unwrap();

            let (rfd, wfd) = unistd::pipe().unwrap();
            let rfd = if d.break_pipe {
                drop(rfd); // OwnedFd closes automatically on drop
                None
            } else {
                Some(rfd)
            };

            if d.create_container {
                let (mut linux_container, _root) = create_linuxcontainer();
                let exec_process_id = 2;

                linux_container.id = "1".to_string();

                let mut exec_process = Process::new(
                    &logger,
                    &oci::Process::default(),
                    &exec_process_id.to_string(),
                    false,
                    1,
                    None,
                )
                .unwrap();

                let fd = if d.has_fd {
                    let raw_fd = wfd.as_raw_fd();
                    std::mem::forget(wfd); // Prevent OwnedFd from closing the fd
                    Some(raw_fd)
                } else {
                    // Let wfd drop naturally to close the fd
                    drop(wfd);
                    None
                };

                if d.has_tty {
                    exec_process.parent_stdin = None;
                    exec_process.term_master = fd;
                } else {
                    exec_process.parent_stdin = fd;
                    exec_process.term_master = None;
                }
                linux_container
                    .processes
                    .insert(exec_process.exec_id.clone(), exec_process);

                sandbox.add_container(linux_container);
            }

            let agent_service = Box::new(AgentService {
                sandbox: Arc::new(Mutex::new(sandbox)),
                init_mode: true,
                oma: None,
            });

            let result = agent_service
                .do_write_stream(protocols::agent::WriteStreamRequest {
                    container_id: d.container_id.to_string(),
                    exec_id: d.exec_id.to_string(),
                    data: d.data.clone(),
                    ..Default::default()
                })
                .await;

            drop(rfd);
            // XXX: Do not close wfd.
            // the fd will be closed on Process's dropping.
            // unistd::close(wfd).unwrap();

            let msg = format!("{msg}, result: {result:?}");
            assert_result!(d.result, result, msg);
        }
    }
    #[tokio::test]
    async fn test_update_container_namespaces() {
        #[derive(Debug)]
        struct TestData<'a> {
            has_linux_in_spec: bool,
            sandbox_pidns_path: Option<&'a str>,

            namespaces: Vec<LinuxNamespace>,
            use_sandbox_pidns: bool,
            result: Result<()>,
            expected_namespaces: Vec<LinuxNamespace>,
        }

        impl Default for TestData<'_> {
            fn default() -> Self {
                TestData {
                    has_linux_in_spec: true,
                    sandbox_pidns_path: Some("sharedpidns"),
                    namespaces: vec![
                        LinuxNamespaceBuilder::default()
                            .typ(LinuxNamespaceType::Ipc)
                            .path("ipcpath")
                            .build()
                            .unwrap(),
                        LinuxNamespaceBuilder::default()
                            .typ(LinuxNamespaceType::Uts)
                            .path("utspath")
                            .build()
                            .unwrap(),
                    ],
                    use_sandbox_pidns: false,
                    result: Ok(()),
                    expected_namespaces: vec![
                        LinuxNamespaceBuilder::default()
                            .typ(LinuxNamespaceType::Ipc)
                            .build()
                            .unwrap(),
                        LinuxNamespaceBuilder::default()
                            .typ(LinuxNamespaceType::Uts)
                            .build()
                            .unwrap(),
                        LinuxNamespaceBuilder::default()
                            .typ(LinuxNamespaceType::Pid)
                            .build()
                            .unwrap(),
                    ],
                }
            }
        }

        let tests = &[
            TestData {
                ..Default::default()
            },
            TestData {
                use_sandbox_pidns: true,
                expected_namespaces: vec![
                    LinuxNamespaceBuilder::default()
                        .typ(LinuxNamespaceType::Ipc)
                        .build()
                        .unwrap(),
                    LinuxNamespaceBuilder::default()
                        .typ(LinuxNamespaceType::Uts)
                        .build()
                        .unwrap(),
                    LinuxNamespaceBuilder::default()
                        .typ(LinuxNamespaceType::Pid)
                        .path("sharedpidns")
                        .build()
                        .unwrap(),
                ],
                ..Default::default()
            },
            TestData {
                namespaces: vec![],
                use_sandbox_pidns: true,
                expected_namespaces: vec![LinuxNamespaceBuilder::default()
                    .typ(LinuxNamespaceType::Pid)
                    .path("sharedpidns")
                    .build()
                    .unwrap()],
                ..Default::default()
            },
            TestData {
                namespaces: vec![],
                use_sandbox_pidns: false,
                expected_namespaces: vec![LinuxNamespaceBuilder::default()
                    .typ(LinuxNamespaceType::Pid)
                    .build()
                    .unwrap()],
                ..Default::default()
            },
            TestData {
                has_linux_in_spec: false,
                result: Err(anyhow!(ERR_NO_LINUX_FIELD)),
                ..Default::default()
            },
        ];

        for (i, d) in tests.iter().enumerate() {
            let msg = format!("test[{i}]: {d:?}");

            let logger = slog::Logger::root(slog::Discard, o!());
            let mut sandbox = Sandbox::new(&logger).unwrap();
            if let Some(pidns_path) = d.sandbox_pidns_path {
                let mut sandbox_pidns = Namespace::new(&logger);
                sandbox_pidns.path = pidns_path.to_string();
                sandbox.sandbox_pidns = Some(sandbox_pidns);
            }

            let mut oci = Spec::default();
            oci.set_linux(None);
            if d.has_linux_in_spec {
                let mut linux = Linux::default();
                linux.set_namespaces(Some(d.namespaces.clone()));
                oci.set_linux(Some(linux));
            }

            let result = update_container_namespaces(&sandbox, &mut oci, d.use_sandbox_pidns);

            let msg = format!("{msg}, result: {result:?}");

            assert_result!(d.result, result, msg);
            if let Some(linux) = oci.linux() {
                assert_eq!(
                    d.expected_namespaces,
                    linux.namespaces().clone().unwrap(),
                    "{msg}"
                );
            }
        }
    }

    #[tokio::test]
    async fn test_get_memory_info() {
        #[derive(Debug)]
        struct TestData<'a> {
            // if None is provided, no file will be generated, else the data in the Option will populate the file
            block_size_data: Option<&'a str>,

            hotplug_probe_data: bool,
            get_block_size: bool,
            get_hotplug: bool,
            result: Result<(u64, bool)>,
        }

        let tests = &[
            TestData {
                block_size_data: Some("10000000"),
                hotplug_probe_data: true,
                get_block_size: true,
                get_hotplug: true,
                result: Ok((268435456, true)),
            },
            TestData {
                block_size_data: Some("100"),
                hotplug_probe_data: false,
                get_block_size: true,
                get_hotplug: true,
                result: Ok((256, false)),
            },
            TestData {
                block_size_data: None,
                hotplug_probe_data: false,
                get_block_size: true,
                get_hotplug: true,
                result: Ok((0, false)),
            },
            TestData {
                block_size_data: Some(""),
                hotplug_probe_data: false,
                get_block_size: true,
                get_hotplug: false,
                result: Err(anyhow!(ERR_INVALID_BLOCK_SIZE)),
            },
            TestData {
                block_size_data: Some("-1"),
                hotplug_probe_data: false,
                get_block_size: true,
                get_hotplug: false,
                result: Err(anyhow!(ERR_INVALID_BLOCK_SIZE)),
            },
            TestData {
                block_size_data: Some("    "),
                hotplug_probe_data: false,
                get_block_size: true,
                get_hotplug: false,
                result: Err(anyhow!(ERR_INVALID_BLOCK_SIZE)),
            },
            TestData {
                block_size_data: Some("some data"),
                hotplug_probe_data: false,
                get_block_size: true,
                get_hotplug: false,
                result: Err(anyhow!(ERR_INVALID_BLOCK_SIZE)),
            },
            TestData {
                block_size_data: Some("some data"),
                hotplug_probe_data: true,
                get_block_size: false,
                get_hotplug: false,
                result: Ok((0, false)),
            },
            TestData {
                block_size_data: Some("100"),
                hotplug_probe_data: true,
                get_block_size: false,
                get_hotplug: false,
                result: Ok((0, false)),
            },
            TestData {
                block_size_data: Some("100"),
                hotplug_probe_data: true,
                get_block_size: false,
                get_hotplug: true,
                result: Ok((0, true)),
            },
        ];

        for (i, d) in tests.iter().enumerate() {
            let msg = format!("test[{i}]: {d:?}");

            let dir = tempdir().expect("failed to make tempdir");
            let block_size_path = dir.path().join("block_size_bytes");
            let hotplug_probe_path = dir.path().join("probe");

            if let Some(block_size_data) = d.block_size_data {
                fs::write(&block_size_path, block_size_data).unwrap();
            }
            if d.hotplug_probe_data {
                fs::write(&hotplug_probe_path, []).unwrap();
            }

            let result = get_memory_info(
                d.get_block_size,
                d.get_hotplug,
                block_size_path.to_str().unwrap(),
                hotplug_probe_path.to_str().unwrap(),
            );

            let msg = format!("{msg}, result: {result:?}");

            assert_result!(d.result, result, msg);
        }
    }

    #[tokio::test]
    async fn test_is_signal_handled() {
        #[derive(Debug)]
        struct TestData<'a> {
            status_file_data: Option<&'a str>,
            signum: u32,
            result: bool,
        }

        let tests = &[
            TestData {
                status_file_data: Some(
                    r#"
SigBlk:0000000000010000
SigCgt:0000000000000001
OtherField:other
                "#,
                ),
                signum: 1,
                result: true,
            },
            TestData {
                status_file_data: Some("SigCgt:000000004b813efb"),
                signum: 4,
                result: true,
            },
            TestData {
                status_file_data: Some("SigCgt:\t000000004b813efb"),
                signum: 4,
                result: true,
            },
            TestData {
                status_file_data: Some("SigCgt: 000000004b813efb"),
                signum: 4,
                result: true,
            },
            TestData {
                status_file_data: Some("SigCgt:000000004b813efb "),
                signum: 4,
                result: true,
            },
            TestData {
                status_file_data: Some("SigCgt:\t000000004b813efb "),
                signum: 4,
                result: true,
            },
            TestData {
                status_file_data: Some("SigCgt:000000004b813efb"),
                signum: 3,
                result: false,
            },
            TestData {
                status_file_data: Some("SigCgt:000000004b813efb"),
                signum: 65,
                result: false,
            },
            TestData {
                status_file_data: Some("SigCgt:000000004b813efb"),
                signum: 0,
                result: true,
            },
            TestData {
                status_file_data: Some("SigCgt:ZZZZZZZZ"),
                signum: 1,
                result: false,
            },
            TestData {
                status_file_data: Some("SigCgt:-1"),
                signum: 1,
                result: false,
            },
            TestData {
                status_file_data: Some("SigCgt"),
                signum: 1,
                result: false,
            },
            TestData {
                status_file_data: Some("any data"),
                signum: 0,
                result: true,
            },
            TestData {
                status_file_data: Some("SigBlk:0000000000000001"),
                signum: 1,
                result: true,
            },
            TestData {
                status_file_data: Some("SigIgn:0000000000000001"),
                signum: 1,
                result: true,
            },
            TestData {
                status_file_data: None,
                signum: 1,
                result: false,
            },
            TestData {
                status_file_data: None,
                signum: 0,
                result: false,
            },
        ];

        for (i, d) in tests.iter().enumerate() {
            let msg = format!("test[{i}]: {d:?}");

            let dir = tempdir().expect("failed to make tempdir");
            let proc_status_file_path = dir.path().join("status");

            if let Some(file_data) = d.status_file_data {
                fs::write(&proc_status_file_path, file_data).unwrap();
            }

            let result = is_signal_handled(proc_status_file_path.to_str().unwrap(), d.signum);

            let msg = format!("{msg}, result: {result:?}");

            assert_eq!(d.result, result, "{msg}");
        }
    }

    #[tokio::test]
    async fn test_volume_capacity_stats() {
        skip_if_not_root!();

        // Verify error if path does not exist
        assert!(get_volume_capacity_stats("/does-not-exist").is_err());

        // Create a new tmpfs mount, and verify the initial values
        let mount_dir = tempfile::tempdir().unwrap();
        mount::mount(
            Some("tmpfs"),
            mount_dir.path().to_str().unwrap(),
            Some("tmpfs"),
            mount::MsFlags::empty(),
            None::<&str>,
        )
        .unwrap();
        let mut stats = get_volume_capacity_stats(mount_dir.path().to_str().unwrap()).unwrap();
        assert_eq!(stats.used, 0);
        assert_ne!(stats.available, 0);
        let available = stats.available;

        // Verify that writing a file will result in increased utilization
        fs::write(mount_dir.path().join("file.dat"), "foobar").unwrap();
        stats = get_volume_capacity_stats(mount_dir.path().to_str().unwrap()).unwrap();

        let size = get_block_size(mount_dir.path().to_str().unwrap()).unwrap();

        assert_eq!(stats.used, size);
        assert_eq!(stats.available, available - size);
    }

    fn get_block_size(path: &str) -> Result<u64, Errno> {
        let stat = statfs::statfs(path)?;
        let block_size = stat.block_size() as u64;
        Ok(block_size)
    }

    #[tokio::test]
    async fn test_get_volume_inode_stats() {
        skip_if_not_root!();

        // Verify error if path does not exist
        assert!(get_volume_inode_stats("/does-not-exist").is_err());

        // Create a new tmpfs mount, and verify the initial values
        let mount_dir = tempfile::tempdir().unwrap();
        mount::mount(
            Some("tmpfs"),
            mount_dir.path().to_str().unwrap(),
            Some("tmpfs"),
            mount::MsFlags::empty(),
            None::<&str>,
        )
        .unwrap();
        let mut stats = get_volume_inode_stats(mount_dir.path().to_str().unwrap()).unwrap();
        assert_eq!(stats.used, 1);
        assert_ne!(stats.available, 0);
        let available = stats.available;

        // Verify that creating a directory and writing a file will result in increased utilization
        let dir = mount_dir.path().join("foobar");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.as_path().join("file.dat"), "foobar").unwrap();
        stats = get_volume_inode_stats(mount_dir.path().to_str().unwrap()).unwrap();

        assert_eq!(stats.used, 3);
        assert_eq!(stats.available, available - 2);
    }

    #[tokio::test]
    async fn test_ip_tables() {
        skip_if_not_root!();

        let iptables_cmd_pairs = [
            (USR_IPTABLES_SAVE, IPTABLES_SAVE),
            (USR_IP6TABLES_SAVE, IP6TABLES_SAVE),
            (USR_IPTABLES_RESTORE, IPTABLES_RESTORE),
            (USR_IP6TABLES_RESTORE, IP6TABLES_RESTORE),
        ];

        for (usr_sbin_cmd, sbin_cmd) in iptables_cmd_pairs {
            if !check_command(usr_sbin_cmd) && !check_command(sbin_cmd) {
                warn!(
                    sl(),
                    "one or more commands for ip tables test are missing, skip it"
                );
                return;
            }
        }

        let logger = slog::Logger::root(slog::Discard, o!());
        let sandbox = Sandbox::new(&logger).unwrap();
        let agent_service = Box::new(AgentService {
            sandbox: Arc::new(Mutex::new(sandbox)),
            init_mode: true,
            oma: None,
        });

        let ctx = mk_ttrpc_context();

        // Move to a new netns in order to ensure we don't trash the hosts' iptables
        unshare(CloneFlags::CLONE_NEWNET).unwrap();

        // Get initial iptables, we expect to be empty:
        let result = agent_service
            .get_ip_tables(
                &ctx,
                GetIPTablesRequest {
                    is_ipv6: false,
                    ..Default::default()
                },
            )
            .await;
        assert!(result.is_ok(), "get ip tables should succeed");
        assert_eq!(
            result.unwrap().data.len(),
            0,
            "ip tables should be empty initially"
        );

        // Initial ip6 ip tables should also be empty:
        let result = agent_service
            .get_ip_tables(
                &ctx,
                GetIPTablesRequest {
                    is_ipv6: true,
                    ..Default::default()
                },
            )
            .await;
        assert!(result.is_ok(), "get ip6 tables should succeed");
        assert_eq!(
            result.unwrap().data.len(),
            0,
            "ip tables should be empty initially"
        );

        // Verify that attempting to write 'empty' iptables results in no error:
        let empty_rules = "";
        let result = agent_service
            .set_ip_tables(
                &ctx,
                SetIPTablesRequest {
                    is_ipv6: false,
                    data: empty_rules.as_bytes().to_vec(),
                    ..Default::default()
                },
            )
            .await;
        assert!(result.is_ok(), "set ip tables with no data should succeed");

        // Verify that attempting to write "garbage" iptables results in an error:
        let garbage_rules = r#"
this
is
just garbage
"#;
        let result = agent_service
            .set_ip_tables(
                &ctx,
                SetIPTablesRequest {
                    is_ipv6: false,
                    data: garbage_rules.as_bytes().to_vec(),
                    ..Default::default()
                },
            )
            .await;
        assert!(result.is_err(), "set iptables with garbage should fail");

        // Verify setup of valid iptables:Setup  valid set of iptables:
        let valid_rules = r#"
*nat
-A PREROUTING -d 192.168.103.153/32 -j DNAT --to-destination 192.168.188.153

COMMIT

"#;
        let result = agent_service
            .set_ip_tables(
                &ctx,
                SetIPTablesRequest {
                    is_ipv6: false,
                    data: valid_rules.as_bytes().to_vec(),
                    ..Default::default()
                },
            )
            .await;
        assert!(result.is_ok(), "set ip tables should succeed");

        let result = agent_service
            .get_ip_tables(
                &ctx,
                GetIPTablesRequest {
                    is_ipv6: false,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert!(!result.data.is_empty(), "we should have non-zero output:");
        assert!(
            std::str::from_utf8(&result.data).unwrap().contains(
                "PREROUTING -d 192.168.103.153/32 -j DNAT --to-destination 192.168.188.153"
            ),
            "We should see the resulting rule"
        );

        // Verify setup of valid ip6tables:
        let valid_ipv6_rules = r#"
*filter
-A INPUT -s 2001:db8:100::1/128 -i sit+ -p tcp -m tcp --sport 512:65535

COMMIT

"#;
        let result = agent_service
            .set_ip_tables(
                &ctx,
                SetIPTablesRequest {
                    is_ipv6: true,
                    data: valid_ipv6_rules.as_bytes().to_vec(),
                    ..Default::default()
                },
            )
            .await;
        assert!(result.is_ok(), "set ip6 tables should succeed");

        let result = agent_service
            .get_ip_tables(
                &ctx,
                GetIPTablesRequest {
                    is_ipv6: true,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert!(!result.data.is_empty(), "we should have non-zero output:");
        assert!(
            std::str::from_utf8(&result.data)
                .unwrap()
                .contains("INPUT -s 2001:db8:100::1/128 -i sit+ -p tcp -m tcp --sport 512:65535"),
            "We should see the resulting rule"
        );
    }

    #[tokio::test]
    async fn test_is_sealed_secret_path() {
        #[derive(Debug)]
        struct TestData<'a> {
            source_path: &'a str,
            result: bool,
        }

        let tests = &[
            TestData {
                source_path: "/run/kata-containers/shared/containers/somefile",
                result: true,
            },
            TestData {
                source_path: "/run/kata-containers/shared/containers/a128482812bad768f404e063f225decd425fc94a673aec4add45a9caa1122ccb-75490e32e51da3ff-resolv.conf",
                result: false,
            },
            TestData {
                source_path: "/run/kata-containers/shared/containers/a128482812bad768f404e063f225decd425fc94a673aec4add45a9caa1122ccb-75490e32e51da3ff-termination-log",
                result: false,
            },
            TestData {
                source_path: "/run/kata-containers/shared/containers/a128482812bad768f404e063f225decd425fc94a673aec4add45a9caa1122ccb-75490e32e51da3ff-hostname",
                result: false,
            },
            TestData {
                source_path: "/run/kata-containers/shared/containers/a128482812bad768f404e063f225decd425fc94a673aec4add45a9caa1122ccb-75490e32e51da3ff-hosts",
                result: false,
            },
            TestData {
                source_path: "/run/kata-containers/shared/containers/a128482812bad768f404e063f225decd425fc94a673aec4add45a9caa1122ccb-75490e32e51da3ff-serviceaccount",
                result: false,
            },
            TestData {
                source_path: "/run/kata-containers/shared/containers/a128482812bad768f404e063f225decd425fc94a673aec4add45a9caa1122ccb-75490e32e51da3ff-mysecret",
                result: true,
            },
            TestData {
                source_path: "/some/other/path",
                result: false,
            },
        ];

        for (i, d) in tests.iter().enumerate() {
            let msg = format!("test[{i}]: {d:?}");
            let result = is_sealed_secret_path(d.source_path);
            assert_eq!(d.result, result, "{msg}");
        }
    }

    #[tokio::test]
    async fn test_get_oom_event_no_deadlock() {
        let logger = slog::Logger::root(slog::Discard, o!());
        let sandbox = Sandbox::new(&logger).unwrap();

        let agent_service = Arc::new(AgentService {
            sandbox: Arc::new(Mutex::new(sandbox)),
            init_mode: true,
            oma: None,
        });

        let svc1 = agent_service.clone();
        let handle1 = tokio::spawn(async move {
            let ctx = mk_ttrpc_context();
            let req = protocols::agent::GetOOMEventRequest::default();
            svc1.get_oom_event(&ctx, req).await
        });

        // Yield until handler #1 has released the sandbox lock (entered recv()).
        // Each yield_now() gives the spawned task a chance to make progress.
        tokio::time::timeout(std::time::Duration::from_secs(1), async {
            loop {
                tokio::task::yield_now().await;
                if agent_service.sandbox.try_lock().is_ok() {
                    return;
                }
            }
        })
        .await
        .expect("sandbox lock should be free while get_oom_event waits");

        let svc2 = agent_service.clone();
        let handle2 = tokio::spawn(async move {
            let ctx = mk_ttrpc_context();
            let req = protocols::agent::GetOOMEventRequest::default();
            svc2.get_oom_event(&ctx, req).await
        });

        // Yield until handler #2 has also released the sandbox lock (entered recv()).
        tokio::time::timeout(std::time::Duration::from_secs(1), async {
            loop {
                tokio::task::yield_now().await;
                if agent_service.sandbox.try_lock().is_ok() {
                    return;
                }
            }
        })
        .await
        .expect("sandbox lock should be free with two concurrent get_oom_event handlers");

        let tx = {
            let s = agent_service.sandbox.lock().await;
            s.event_tx.as_ref().unwrap().clone()
        };
        tx.send(Arc::new(std::sync::RwLock::new("container-1".to_string())))
            .await
            .unwrap();
        tx.send(Arc::new(std::sync::RwLock::new("container-2".to_string())))
            .await
            .unwrap();

        let result1 = tokio::time::timeout(std::time::Duration::from_secs(5), handle1).await;
        let result2 = tokio::time::timeout(std::time::Duration::from_secs(5), handle2).await;

        assert!(result1.is_ok(), "handler #1 timed out — possible deadlock");
        assert!(result2.is_ok(), "handler #2 timed out — possible deadlock");

        let resp1 = result1.unwrap().unwrap().unwrap();
        let resp2 = result2.unwrap().unwrap().unwrap();

        let mut ids: Vec<String> = vec![resp1.container_id, resp2.container_id];
        ids.sort();
        assert_eq!(ids, vec!["container-1", "container-2"]);
    }

    #[tokio::test]
    async fn test_do_copy_file() {
        let temp_dir = tempdir().expect("creating temp dir failed");
        // We start one directory deeper such that we catch problems when the shared directory does
        // not exist yet.
        let base = temp_dir.path().join("shared");

        type Assertions = Box<dyn Fn(&Path) -> Result<()>>;
        struct TestCase {
            name: String,
            request: CopyFileRequest,
            assertions: Assertions,
            should_fail: bool,
        }

        // Attention: these test cases depend on each other and can't be reordered.
        // The first few cases build up a directory structure that the subsequent tests then rely
        // on or try to exploit.
        // TODO(burgerdev): define a common  directory structure for all tests up front.
        let tests = [
            TestCase {
                name: "Create a top-level file".into(),
                request: CopyFileRequest {
                    path: base.join("f").to_string_lossy().into(),
                    file_mode: 0o644 | libc::S_IFREG,
                    ..Default::default()
                },
                should_fail: false,
                assertions: Box::new(|base| -> Result<()> {
                    let f = base.join("f");
                    let f_stat = fs::metadata(&f).context("stat ./f failed")?;
                    ensure!(f_stat.is_file());
                    ensure!(0o644 == f_stat.permissions().mode() & 0o777);
                    let content = std::fs::read_to_string(&f).context("read ./f failed")?;
                    ensure!(content.is_empty());
                    Ok(())
                }),
            },
            TestCase {
                name: "Writing a file onto an existing file replaces it".into(),
                request: CopyFileRequest {
                    path: base.join("f").to_string_lossy().into(),
                    file_mode: 0o600 | libc::S_IFREG,
                    data: b"Hello!".to_vec(),
                    file_size: 6,
                    ..Default::default()
                },
                should_fail: false,
                assertions: Box::new(|base| -> Result<()> {
                    let f = base.join("f");
                    let f_stat = fs::metadata(&f).context("stat ./f failed")?;
                    ensure!(f_stat.is_file());
                    ensure!(0o600 == f_stat.permissions().mode() & 0o777);
                    let content = std::fs::read_to_string(&f).context("read ./f failed")?;
                    ensure!("Hello!" == content);
                    Ok(())
                }),
            },
            TestCase {
                name: "Creating a file implicitly creates parent directories".into(),
                request: CopyFileRequest {
                    path: base.join("a/b").to_string_lossy().into(),
                    dir_mode: 0o755 | libc::S_IFDIR,
                    file_mode: 0o644 | libc::S_IFREG,
                    ..Default::default()
                },
                should_fail: false,
                assertions: Box::new(|base| -> Result<()> {
                    let a_stat = fs::metadata(base.join("a")).context("stat ./a failed")?;
                    ensure!(a_stat.is_dir());
                    ensure!(0o755 == a_stat.permissions().mode() & 0o777);
                    let b_stat = fs::metadata(base.join("a/b")).context("stat ./a/b failed")?;
                    ensure!(b_stat.is_file());
                    ensure!(0o644 == b_stat.permissions().mode() & 0o777);
                    Ok(())
                }),
            },
            TestCase {
                name: "Create a file within an existing directory".into(),
                request: CopyFileRequest {
                    path: base.join("a/c").to_string_lossy().into(),
                    dir_mode: 0o700 | libc::S_IFDIR, // Test that existing directories are not touched - we expect this to stay 0o755.
                    file_mode: 0o621 | libc::S_IFREG,
                    ..Default::default()
                },
                should_fail: false,
                assertions: Box::new(|base| -> Result<()> {
                    let a_stat = fs::metadata(base.join("a")).context("stat ./a failed")?;
                    ensure!(a_stat.is_dir());
                    ensure!(0o755 == a_stat.permissions().mode() & 0o777);
                    let c_stat = fs::metadata(base.join("a/c")).context("stat ./a/c failed")?;
                    ensure!(c_stat.is_file());
                    ensure!(0o621 == c_stat.permissions().mode() & 0o777);
                    Ok(())
                }),
            },
            TestCase {
                name: "Create a directory".into(),
                request: CopyFileRequest {
                    path: base.join("a/d").to_string_lossy().into(),
                    dir_mode: 0o700 | libc::S_IFDIR, // Test that the permissions are taken from file_mode.
                    file_mode: 0o755 | libc::S_IFDIR,
                    ..Default::default()
                },
                should_fail: false,
                assertions: Box::new(|base| -> Result<()> {
                    let a_stat = fs::metadata(base.join("a")).context("stat ./a failed")?;
                    ensure!(a_stat.is_dir());
                    ensure!(0o755 == a_stat.permissions().mode() & 0o777);
                    let d_stat = fs::metadata(base.join("a/d")).context("stat ./a/d failed")?;
                    ensure!(d_stat.is_dir());
                    ensure!(0o755 == d_stat.permissions().mode() & 0o777);
                    Ok(())
                }),
            },
            TestCase {
                name: "Creating a dir onto an existing file replaces the file".into(),
                request: CopyFileRequest {
                    path: base.join("a/b").to_string_lossy().into(),
                    dir_mode: 0o700 | libc::S_IFDIR, // Test that the permissions are taken from file_mode.
                    file_mode: 0o755 | libc::S_IFDIR,
                    ..Default::default()
                },
                should_fail: false,
                assertions: Box::new(|base| -> Result<()> {
                    let b_stat = fs::metadata(base.join("a/b")).context("stat ./a/b failed")?;
                    ensure!(b_stat.is_dir());
                    ensure!(0o755 == b_stat.permissions().mode() & 0o777);
                    Ok(())
                }),
            },
            TestCase {
                name: "Creating a file onto an existing dir replaces the dir".into(),
                request: CopyFileRequest {
                    path: base.join("a/b").to_string_lossy().into(),
                    dir_mode: 0o755 | libc::S_IFDIR,
                    file_mode: 0o644 | libc::S_IFREG,
                    ..Default::default()
                },
                should_fail: false,
                assertions: Box::new(|base| -> Result<()> {
                    let b_stat = fs::metadata(base.join("a/b")).context("stat ./a/b failed")?;
                    ensure!(b_stat.is_file());
                    ensure!(0o644 == b_stat.permissions().mode() & 0o777);
                    Ok(())
                }),
            },
            TestCase {
                name: "Creating a dir onto an existing dir does not replace that dir".into(),
                request: CopyFileRequest {
                    path: base.join("a").to_string_lossy().into(),
                    dir_mode: 0o755 | libc::S_IFDIR,
                    file_mode: 0o751 | libc::S_IFDIR,
                    ..Default::default()
                },
                should_fail: false,
                assertions: Box::new(|base| -> Result<()> {
                    // Check that a/b still exists
                    let b_stat = fs::metadata(base.join("a/b")).context("stat ./a/b failed")?;
                    ensure!(b_stat.is_file());
                    let a_stat = fs::metadata(base.join("a")).context("stat ./a failed")?;
                    ensure!(0o751 == a_stat.permissions().mode() & 0o777);
                    Ok(())
                }),
            },
            TestCase {
                name: "Create a symlink".into(),
                request: CopyFileRequest {
                    path: base.join("a/link").to_string_lossy().into(),
                    dir_mode: 0o700 | libc::S_IFDIR, // Test that the permissions are taken from file_mode.
                    file_mode: 0o755 | libc::S_IFLNK,
                    data: b"/etc/passwd".to_vec(),
                    ..Default::default()
                },
                should_fail: false,
                assertions: Box::new(|base| -> Result<()> {
                    let link = base.join("a/link");
                    let link_stat = nix::sys::stat::lstat(&link).context("stat ./a/link failed")?;
                    // Linux symlinks have no permissions!
                    ensure!(0o777 | libc::S_IFLNK == link_stat.st_mode);
                    let target = fs::read_link(&link).context("read_link ./a/link failed")?;
                    ensure!(target.to_string_lossy() == "/etc/passwd");
                    Ok(())
                }),
            },
            TestCase {
                name: "Create a directory with setgid and sticky bit".into(),
                request: CopyFileRequest {
                    path: base.join("x/y").to_string_lossy().into(),
                    dir_mode: 0o3755 | libc::S_IFDIR,
                    file_mode: 0o3770 | libc::S_IFDIR,
                    ..Default::default()
                },
                should_fail: false,
                assertions: Box::new(|base| -> Result<()> {
                    // Implicitly created directories should not get a sticky bit.
                    let x_stat = fs::metadata(base.join("x")).context("stat ./x failed")?;
                    ensure!(x_stat.is_dir());
                    ensure!(0o755 == x_stat.permissions().mode() & 0o7777);
                    // Explicitly created directories should.
                    let y_stat = fs::metadata(base.join("x/y")).context("stat ./x/y failed")?;
                    ensure!(y_stat.is_dir());
                    ensure!(0o3770 == y_stat.permissions().mode() & 0o7777);
                    Ok(())
                }),
            },
            TestCase {
                name: "Chunked upload 1".into(),
                request: CopyFileRequest {
                    path: base.join("x/chunked").to_string_lossy().into(),
                    dir_mode: 0o755 | libc::S_IFDIR,
                    file_mode: 0o644 | libc::S_IFREG,
                    offset: 0,
                    file_size: 11,
                    data: b"Hello ".to_vec(),
                    ..Default::default()
                },
                should_fail: false,
                assertions: Box::new(|base| -> Result<()> {
                    ensure!(
                        !(fs::exists(base.join("x/chunked"))
                            .context("exists ./x/chunked failed")?)
                    );
                    Ok(())
                }),
            },
            TestCase {
                name: "Chunked upload 2".into(),
                request: CopyFileRequest {
                    path: base.join("x/chunked").to_string_lossy().into(),
                    dir_mode: 0o755 | libc::S_IFDIR,
                    file_mode: 0o644 | libc::S_IFREG,
                    offset: 6,
                    file_size: 11,
                    data: b"World".to_vec(),
                    ..Default::default()
                },
                should_fail: false,
                assertions: Box::new(|base| -> Result<()> {
                    let content = std::fs::read(base.join("x/chunked"))?;
                    println!("{:?}", content);
                    ensure!(b"Hello World".to_vec() == content);
                    Ok(())
                }),
            },
            // =================================
            // Below are some adversarial tests.
            // =================================
            TestCase {
                name: "Malicious intermediate directory is a symlink".into(),
                request: CopyFileRequest {
                    path: base
                        .join("a/link/this-could-just-be-shadow-but-I-am-not-risking-it")
                        .to_string_lossy()
                        .into(),
                    dir_mode: 0o700 | libc::S_IFDIR, // Test that the permissions are taken from file_mode.
                    file_mode: 0o755 | libc::S_IFLNK,
                    data: b"root:password:19000:0:99999:7:::\n".to_vec(),
                    file_size: 33,
                    ..Default::default()
                },
                should_fail: true,
                assertions: Box::new(|base| -> Result<()> {
                    let link_stat = nix::sys::stat::lstat(&base.join("a/link"))
                        .context("stat ./a/link failed")?;
                    ensure!(0o777 | libc::S_IFLNK == link_stat.st_mode);
                    Ok(())
                }),
            },
            TestCase {
                name: "Creating a symlink onto an existing symlink should replace the symlink, not follow it".into(),
                request: CopyFileRequest {
                    path: base.join("a/link").to_string_lossy().into(),
                    dir_mode: 0o700 | libc::S_IFDIR, // Test that the permissions are taken from file_mode.
                    file_mode: 0o755 | libc::S_IFLNK,
                    data: b"/etc".to_vec(),
                    ..Default::default()
                },
                should_fail: false,
                assertions: Box::new(|base| -> Result<()> {
                    // The symlink should be created at the same place (not followed), with the new content.
                    let a_stat = fs::metadata(base.join("a")).context("stat ./a failed")?;
                    ensure!(a_stat.is_dir());
                    ensure!(0o751 == a_stat.permissions().mode() & 0o777);
                    let link = base.join("a/link");
                    let link_stat = nix::sys::stat::lstat(&link).context("stat ./a/link failed")?;
                    // Linux symlinks have no permissions!
                    ensure!(0o777 | libc::S_IFLNK == link_stat.st_mode);
                    let target = fs::read_link(&link).context("read_link ./a/link failed")?;
                    ensure!(target.to_string_lossy() == "/etc");
                    Ok(())
                }),
            },
            TestCase {
                name: "Creating a file at an existing symlink replaces the link and does not follow it".into(),
                request: CopyFileRequest {
                    path: base.join("a/link").to_string_lossy().into(),
                    file_mode: 0o600 | libc::S_IFREG,
                    data: b"Hello!".to_vec(),
                    file_size: 6,
                    ..Default::default()
                },
                should_fail: false,
                assertions: Box::new(|base| -> Result<()> {
                    // The symlink itself should be replaced with the file, not followed.
                    let link = base.join("a/link");
                    let link_stat = nix::sys::stat::lstat(&link).context("stat ./a/link failed")?;
                    ensure!(0o600 | libc::S_IFREG == link_stat.st_mode);
                    let content = std::fs::read_to_string(&link).context("read ./a/link failed")?;
                    ensure!("Hello!" == content);
                    Ok(())
                }),
            },
            TestCase {
                name: "Writing outside the shared directory is rejected".into(),
                request: CopyFileRequest {
                    path: base.parent().unwrap().join("not-shared").to_string_lossy().into(),
                    file_mode: 0o600 | libc::S_IFREG,
                    ..Default::default()
                },
                should_fail: true,
                assertions: Box::new(|base| -> Result<()> {
                    match fs::metadata(base.parent().unwrap().join("not-shared")) {
                        Ok(_) => bail!("successful write outside shared directory"),
                        Err(_) => Ok(())
                    }
                }),
            },
            TestCase {
                name: "Traversal outside shared directory is rejected".into(),
                request: CopyFileRequest {
                    path: base.join("../not-shared").to_string_lossy().into(),
                    file_mode: 0o600 | libc::S_IFREG,
                    ..Default::default()
                },
                should_fail: true,
                assertions: Box::new(|base| -> Result<()> {
                    match fs::metadata(base.join("../not-shared")) {
                        Ok(_) => bail!("successful write outside shared directory"),
                        Err(_) => Ok(())
                    }
                }),
            },
        ];

        let uid = unistd::getuid().as_raw() as i32;
        let gid = unistd::getgid().as_raw() as i32;

        for mut tc in tests {
            println!("Running test case: {}", tc.name);
            // Since we're in a unit test, using root ownership causes issues with cleaning the temp dir.
            tc.request.uid = uid;
            tc.request.gid = gid;

            let res = do_copy_file(&tc.request, &base);
            if tc.should_fail != res.is_err() {
                panic!("{}: unexpected do_copy_file result: {:?}", tc.name, res)
            }
            (tc.assertions)(&base).context(tc.name).unwrap()
        }
    }

    #[test]
    fn test_map_ttrpc_err_preserves_not_found() {
        let not_found_err = ttrpc_error(ttrpc::Code::NOT_FOUND, "process not found");
        let anyhow_err: anyhow::Result<()> = Err(not_found_err.into());

        let result = anyhow_err.map_ttrpc_err(same);

        match &result.unwrap_err() {
            ttrpc::Error::RpcStatus(status) => {
                assert_eq!(status.code(), ttrpc::Code::NOT_FOUND);
            }
            other => panic!("expected RpcStatus, got: {:?}", other),
        }
    }

    #[test]
    fn test_map_ttrpc_err_wraps_non_ttrpc_as_internal() {
        let plain_err: anyhow::Result<()> = Err(anyhow!("something went wrong"));

        let result = plain_err.map_ttrpc_err(same);

        match &result.unwrap_err() {
            ttrpc::Error::RpcStatus(status) => {
                assert_eq!(status.code(), ttrpc::Code::INTERNAL);
            }
            other => panic!("expected RpcStatus, got: {:?}", other),
        }
    }

    // A cgroup Manager whose get_stats() blocks until released, used to prove that
    // stats_container does not hold the global sandbox lock across the (blocking) cgroup
    // read.
    struct BlockingStatsManager {
        started: Arc<std::sync::atomic::AtomicBool>,
        release: Arc<std::sync::atomic::AtomicBool>,
    }

    impl rustjail::cgroups::Manager for BlockingStatsManager {
        fn get_stats(&self) -> anyhow::Result<protocols::agent::CgroupStats> {
            self.started
                .store(true, std::sync::atomic::Ordering::SeqCst);
            while !self.release.load(std::sync::atomic::Ordering::SeqCst) {
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            Ok(protocols::agent::CgroupStats::default())
        }

        fn name(&self) -> &str {
            "blocking-stats-test"
        }
    }

    // Regression test for the stats_container / kill starvation deadlock: while
    // stats_container is reading a container's cgroup stats (a blocking operation), the
    // global sandbox lock must remain free so other RPCs — crucially signal_process/kill —
    // can proceed. Previously the lock was held across get_stats(), so a stats read that
    // blocked on a torn-down cgroup during teardown wedged the whole agent and left the pod
    // stuck Terminating.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[serial]
    async fn test_stats_container_does_not_hold_sandbox_lock() {
        skip_if_not_root!();

        use std::sync::atomic::{AtomicBool, Ordering};

        let logger = slog::Logger::root(slog::Discard, o!());
        let (mut linux_container, _root) = create_linuxcontainer();
        linux_container.id = "1".to_string();

        let started = Arc::new(AtomicBool::new(false));
        let release = Arc::new(AtomicBool::new(false));

        // Always release the blocking get_stats() thread, even if the test panics before the
        // explicit release below. Tokio cannot cancel spawn_blocking tasks, so a still-looping
        // thread would otherwise hang the whole test binary at runtime shutdown.
        struct ReleaseOnDrop(Arc<AtomicBool>);
        impl Drop for ReleaseOnDrop {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }
        let _release_guard = ReleaseOnDrop(release.clone());

        linux_container.cgroup_manager = Arc::new(BlockingStatsManager {
            started: started.clone(),
            release: release.clone(),
        });

        let mut sandbox = Sandbox::new(&logger).unwrap();
        sandbox.add_container(linux_container);

        let agent_service = Arc::new(AgentService {
            sandbox: Arc::new(Mutex::new(sandbox)),
            init_mode: true,
            oma: None,
        });

        // Fire stats_container; get_stats() will block on the blocking thread pool.
        let svc = agent_service.clone();
        let handle = tokio::spawn(async move {
            svc.stats_container(
                &mk_ttrpc_context(),
                protocols::agent::StatsContainerRequest {
                    container_id: "1".to_string(),
                    ..Default::default()
                },
            )
            .await
        });

        // Wait until get_stats() is actually executing.
        for _ in 0..500 {
            if started.load(Ordering::SeqCst) {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(started.load(Ordering::SeqCst), "get_stats never started");

        // The regression assertion: the sandbox lock must be acquirable while stats is
        // mid-read. With the old code (lock held across get_stats) this times out — exactly
        // the condition that starves the kill and wedges pod teardown.
        let lock_res = tokio::time::timeout(
            std::time::Duration::from_secs(3),
            agent_service.sandbox.lock(),
        )
        .await;
        assert!(
            lock_res.is_ok(),
            "sandbox lock held during stats_container get_stats: signal_process/kill would be starved"
        );
        drop(lock_res);

        // Unblock the read and confirm the RPC completes successfully.
        release.store(true, Ordering::SeqCst);
        let res = handle.await.unwrap();
        assert!(res.is_ok(), "stats_container returned error: {:?}", res);
    }
}
