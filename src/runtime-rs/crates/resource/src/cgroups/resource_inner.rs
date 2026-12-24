// Copyright (c) 2019-2022 Alibaba Cloud
// Copyright (c) 2019-2025 Ant Group
//
// SPDX-License-Identifier: Apache-2.0
//

use std::collections::{HashMap, HashSet};
use std::error::Error as _;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process;
use std::str::FromStr;
use std::time::Duration;

use anyhow::{anyhow, Context, Result};
use cgroups::fs::{hierarchies, Cgroup, Subsystem};
use cgroups::manager::is_systemd_cgroup;
use cgroups::{CgroupPid, FreezerState, FsManager, Manager, SystemdManager};
use hypervisor::{Hypervisor, VcpuThreadIds};
use kata_types::cpu::CpuSet;
use nix::errno::Errno;
use nix::sched::{sched_setaffinity, CpuSet as NixCpuSet};
use nix::sys::signal::{kill, Signal};
use nix::unistd::Pid;
use oci_spec::runtime::{LinuxCpu, LinuxCpuBuilder, LinuxResources, LinuxResourcesBuilder};
use tokio::time::sleep;

use crate::cgroups::utils::get_tgid_from_pid;
use crate::cgroups::CgroupConfig;
use crate::ResourceUpdateOp;

pub type CgroupManager = Box<dyn Manager>;

const CGROUP_V2_ROOT: &str = "/sys/fs/cgroup";
const KILL_POLL_INTERVAL: Duration = Duration::from_millis(50);
const UNPOPULATED_POLL_INTERVAL: Duration = Duration::from_millis(10);
const POPULATED_WAIT_TIMEOUT: Duration = Duration::from_secs(2);

fn procs_dir(cgroup: &dyn Manager) -> Option<PathBuf> {
    // The unified hierarchy ignores the subsystem, while every v1 hierarchy
    // lists the same processes.
    [
        None,
        Some("freezer"),
        Some("pids"),
        Some("memory"),
        Some("cpu"),
    ]
    .iter()
    .find_map(|subsystem| cgroup.cgroup_path(*subsystem).ok())
    .map(PathBuf::from)
}

fn read_procs(dir: &Path) -> Result<Vec<i32>> {
    let procs = match fs::read_to_string(dir.join("cgroup.procs")) {
        Ok(procs) => procs,
        // destroy() moves stragglers out before removing the cgroup, but
        // cleanup only reaches it once the VMM exit is confirmed.
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(vec![]),
        Err(err) => return Err(err).with_context(|| format!("read {}", dir.display())),
    };
    procs
        .lines()
        .map(|pid| pid.parse().context("parse cgroup.procs"))
        .collect()
}

fn parse_cgroup2_mount_root(mountinfo: &str) -> Option<&str> {
    // Iterate in reverse so stacked mounts resolve to the active top mount.
    for line in mountinfo.lines().rev() {
        let Some((left, right)) = line.split_once(" - ") else {
            continue;
        };
        if right.split_whitespace().next() != Some("cgroup2") {
            continue;
        }
        let mut left_fields = left.split_whitespace();
        let Some(mount_root) = left_fields.nth(3) else {
            continue;
        };
        let Some(mount_point) = left_fields.next() else {
            continue;
        };
        if mount_point == CGROUP_V2_ROOT {
            return Some(mount_root);
        }
    }
    None
}

fn resolve_cgroup_v2_dir(
    cgroup_root: &Path,
    proc_cgroup: &str,
    mount_root: Option<&str>,
) -> Option<PathBuf> {
    let raw_rel = proc_cgroup
        .lines()
        .find_map(|line| line.strip_prefix("0::"))?
        .trim();

    let mount_root = mount_root.unwrap_or("/");
    let rel = if mount_root != "/" {
        raw_rel
            .strip_prefix(mount_root.trim_end_matches('/'))
            .filter(|rest| rest.is_empty() || rest.starts_with('/'))
            .unwrap_or(raw_rel)
    } else {
        raw_rel
    };

    let rel_path = Path::new(rel.trim_start_matches('/'));
    if rel_path
        .components()
        .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return None;
    }

    Some(cgroup_root.join(rel_path))
}

fn proc_cgroup_v2_dir(pid: i32) -> Option<PathBuf> {
    let proc_cgroup = fs::read_to_string(format!("/proc/{pid}/cgroup")).ok()?;
    let mountinfo = fs::read_to_string("/proc/self/mountinfo").ok();
    let mount_root = mountinfo.as_deref().and_then(parse_cgroup2_mount_root);
    resolve_cgroup_v2_dir(Path::new(CGROUP_V2_ROOT), &proc_cgroup, mount_root)
}

fn pid_in_cgroup_v2(dir: &Path, pid: i32) -> Result<bool> {
    if !dir.exists() {
        return Ok(false);
    }
    if let Some(pid_dir) = proc_cgroup_v2_dir(pid) {
        return Ok(pid_dir.starts_with(dir));
    }
    Ok(read_procs(dir)?.contains(&pid))
}

/// Ordered existing cgroups to move the runtime process into before removing `dir`.
///
/// Creating a synthetic sibling leaf (such as `kata-cgroupv2-cleanup`) leaks an
/// untracked child cgroup inside `kata_overhead` or the pod cgroup (preventing
/// parent `rmdir` with EBUSY) and violates systemd's single-writer rule inside
/// `.slice` units. Instead, prefer returning the runtime to the exact leaf
/// cgroup it started in before `CgroupsResourceInner::new()` moved it (for
/// example `containerd.service` or `/init`), falling back to writable ancestors
/// up to `/sys/fs/cgroup` and finally PID 1's leaf cgroup inside a cgroup
/// namespace if the original caller scope was removed.
fn evacuation_candidates_v2(
    cgroup_root: &Path,
    dir: &Path,
    origin_cgroup: Option<&Path>,
    pid1_cgroup: Option<&Path>,
    excluded: &[PathBuf],
) -> Vec<PathBuf> {
    if dir == cgroup_root {
        return Vec::new();
    }

    let mut candidates = Vec::new();
    let mut push = |candidate: &Path| {
        if !candidate.starts_with(cgroup_root) {
            return;
        }
        if candidate.starts_with(dir)
            || excluded
                .iter()
                .any(|ex| ex.as_path() != cgroup_root && candidate.starts_with(ex))
        {
            return;
        }
        let owned = candidate.to_path_buf();
        if !candidates.contains(&owned) {
            candidates.push(owned);
        }
    };

    if let Some(origin) = origin_cgroup {
        push(origin);
    }
    for ancestor in dir.ancestors().skip(1) {
        if !ancestor.starts_with(cgroup_root) {
            break;
        }
        push(ancestor);
    }
    if let Some(pid1) = pid1_cgroup {
        push(pid1);
    }

    candidates
}

fn write_cgroup_procs(procs_path: &Path, pid: i32) -> std::io::Result<()> {
    use std::io::Write;
    let mut file = fs::OpenOptions::new().write(true).open(procs_path)?;
    file.write_all(format!("{pid}\n").as_bytes())
}

fn move_pid_to_first_writable(dir: &Path, pid: i32, candidates: &[PathBuf]) -> Result<PathBuf> {
    let mut attempt_errors = Vec::new();
    for target in candidates {
        let procs = target.join("cgroup.procs");
        match write_cgroup_procs(&procs, pid) {
            Ok(()) => return Ok(target.clone()),
            Err(err) => attempt_errors.push(format!("{}: {err}", procs.display())),
        }
    }

    Err(anyhow!(
        "failed to move runtime pid {} out of {} (tried [{}])",
        pid,
        dir.display(),
        attempt_errors.join(", ")
    ))
}

fn evacuate_pid_from_cgroup_v2(
    cgroup: &dyn Manager,
    pid: i32,
    origin_cgroup: Option<&Path>,
    excluded: &[PathBuf],
) -> Result<()> {
    if !cgroup.v2() {
        return Ok(());
    }

    let dir = procs_dir(cgroup).context("no cgroup.procs for the runtime cgroup")?;
    let cgroup_root = Path::new(CGROUP_V2_ROOT);
    if dir == cgroup_root || !pid_in_cgroup_v2(&dir, pid)? {
        return Ok(());
    }

    let pid1_cgroup = proc_cgroup_v2_dir(1);
    let candidates = evacuation_candidates_v2(
        cgroup_root,
        &dir,
        origin_cgroup,
        pid1_cgroup.as_deref(),
        excluded,
    );
    let target = move_pid_to_first_writable(&dir, pid, &candidates)?;
    info!(
        sl!(),
        "moved runtime (pid {}) out of {} to {}",
        pid,
        dir.display(),
        target.display()
    );
    Ok(())
}

/// An empty cgroup.procs does not imply populated 0: exiting threads can still
/// hold memory and keep the cgroup busy. Cgroup v1 has no cgroup.events.
fn is_populated(dir: &Path) -> Result<bool> {
    let events = match fs::read_to_string(dir.join("cgroup.events")) {
        Ok(events) => events,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(false),
        Err(err) => return Err(err).with_context(|| format!("read {}", dir.display())),
    };
    Ok(events
        .lines()
        .any(|line| line.split_whitespace().eq(["populated", "1"])))
}

async fn wait_unpopulated_if_procs_empty(dir: &Path, timeout: Duration) -> Result<()> {
    if !read_procs(dir)?.is_empty() {
        return Ok(());
    }
    let deadline = tokio::time::Instant::now() + timeout;
    while is_populated(dir)? && tokio::time::Instant::now() < deadline {
        sleep(UNPOPULATED_POLL_INTERVAL).await;
    }
    Ok(())
}

async fn empty_cgroup(cgroup: &dyn Manager, deadline: tokio::time::Instant) -> Result<()> {
    let dir = procs_dir(cgroup).context("no cgroup.procs for the sandbox cgroup")?;
    let self_pid = process::id() as i32;
    loop {
        if cgroup.v2() && pid_in_cgroup_v2(&dir, self_pid)? {
            return Err(anyhow!(
                "refusing to kill {}, the runtime runs in it",
                dir.display()
            ));
        }
        let procs = read_procs(&dir)?;
        if procs.is_empty() {
            if !is_populated(&dir)? {
                return Ok(());
            }
            if tokio::time::Instant::now() >= deadline {
                return Err(anyhow!("{} is still populated", dir.display()));
            }
            sleep(KILL_POLL_INTERVAL).await;
            continue;
        }
        if procs.contains(&self_pid) {
            return Err(anyhow!(
                "refusing to kill {}, the runtime runs in it",
                dir.display()
            ));
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(anyhow!("{} still holds {:?}", dir.display(), procs));
        }
        kill_procs(cgroup, &dir)?;
        sleep(KILL_POLL_INTERVAL).await;
    }
}

fn kill_procs(cgroup: &dyn Manager, dir: &Path) -> Result<()> {
    let kill_file = dir.join("cgroup.kill");
    if kill_file.exists() {
        return match fs::write(&kill_file, "1") {
            // The cgroup went away with its last process.
            Err(err) if err.kind() == ErrorKind::NotFound => Ok(()),
            written => written.with_context(|| format!("write {}", kill_file.display())),
        };
    }

    // Like runc without cgroup.kill: a frozen process can neither fork nor
    // exit, so its PID cannot be reused before SIGKILL reaches it.
    let frozen = match cgroup.freeze(FreezerState::Frozen) {
        Ok(()) => true,
        Err(err) => {
            warn!(
                sl!(),
                "cannot freeze {}, killing unfrozen: {err}",
                dir.display()
            );
            false
        }
    };
    let result = read_procs(dir).and_then(|procs| {
        for pid in procs {
            match kill(Pid::from_raw(pid), Signal::SIGKILL) {
                Ok(()) | Err(Errno::ESRCH) => {}
                Err(err) => return Err(err).with_context(|| format!("kill {pid}")),
            }
        }
        Ok(())
    });
    if frozen {
        cgroup
            .freeze(FreezerState::Thawed)
            .with_context(|| format!("thaw {}", dir.display()))?;
    }
    result
}

pub(crate) struct CgroupsResourceInner {
    /// Container resources, key is container id, and value is resources.
    resources: HashMap<String, LinuxResources>,
    sandbox_cgroup: CgroupManager,
    overhead_cgroup: Option<CgroupManager>,
    /// The cgroup v2 directory the runtime belonged to before joining the
    /// overhead or sandbox cgroup (`None` on cgroup v1 or after `restore`).
    runtime_cgroup: Option<PathBuf>,
    /// User-facing config knob: whether vCPU pinning is allowed at all.
    /// Comes from TOML `enable_vcpus_pinning` or the per-pod annotation.
    enable_vcpus_pinning: bool,
    /// Runtime state: whether pinning is currently active. Pinning is only
    /// turned on when `enable_vcpus_pinning` is true *and* the vCPU count
    /// matches the sandbox cpuset size. Tracked so we know when to reset
    /// threads back to the full cpuset after a mismatch.
    is_vcpus_pinning_on: bool,
    sandbox_cgroup_deleted: bool,
    overhead_cgroup_deleted: bool,
}

impl CgroupsResourceInner {
    // cgroups-rs considers a v1 cgroup present if any controller exists.
    // A Kubernetes parent may exist in memory/cpu but not devices, so create
    // each missing controller before attaching any processes or threads.
    fn ensure_cgroup_subsystem(subsystems: &[Subsystem]) -> Result<()> {
        // Controllers can share a v1 mount, and creating one of them makes
        // the others look present without having been initialized. Decide
        // what is missing before creating anything.
        let missing: Vec<_> = subsystems
            .iter()
            .map(|subsystem| subsystem.to_controller())
            .filter(|controller| !controller.exists())
            .collect();
        for controller in missing {
            controller.create().with_context(|| {
                format!("create cgroup controller {}", controller.path().display())
            })?;
        }
        Ok(())
    }

    fn is_already_exists_error(err: &cgroups::manager::Error) -> bool {
        let mut source = err.source();

        while let Some(inner_err) = source {
            if let Some(io_err) = inner_err.downcast_ref::<std::io::Error>() {
                if io_err.kind() == std::io::ErrorKind::AlreadyExists {
                    return true;
                }
            }

            source = inner_err.source();
        }

        false
    }

    fn add_proc_with_existing_retry(
        cgroup: &mut CgroupManager,
        pid: CgroupPid,
        context: &str,
    ) -> Result<()> {
        match cgroup.add_proc(pid) {
            Ok(_) => Ok(()),
            Err(err) if Self::is_already_exists_error(&err) => cgroup
                .add_proc(pid)
                .with_context(|| format!("{context} (retry after pre-existing cgroup)")),
            Err(err) => Err(err).context(context.to_string()),
        }
    }

    /// Synchronously write the runtime's own pid into the sandbox cgroup's
    /// `cgroup.procs` (cgroup v2 only; a no-op otherwise).
    ///
    /// `add_proc` already places the runtime, but on the systemd driver that
    /// is an asynchronous call: the runtime may fork virtiofsd and the
    /// VMM before systemd has moved it, so those children inherit its original
    /// cgroup (e.g. `system.slice/containerd.service`). Under cgroup v2
    /// first-touch accounting the guest RAM is then charged there, not to the
    /// pod. A direct write is synchronous, so children forked afterwards
    /// inherit the sandbox cgroup.
    fn place_runtime_in_sandbox_cgroup_v2_sync(cgroup: &CgroupManager) -> Result<()> {
        if !cgroup.v2() {
            return Ok(());
        }
        let dir = cgroup
            .cgroup_path(None)
            .context("resolve sandbox cgroup path for runtime placement")?;
        let procs_path = format!("{}/cgroup.procs", dir.trim_end_matches('/'));
        let pid = process::id();
        write_cgroup_procs(Path::new(&procs_path), pid as i32)
            .with_context(|| format!("move runtime pid {pid} into sandbox cgroup {procs_path}"))?;
        info!(
            sl!(),
            "synchronously placed runtime (pid {}) into sandbox cgroup: {}", pid, procs_path
        );
        Ok(())
    }

    /// Create cgroup managers according to the cgroup configuration.
    ///
    /// # Returns
    ///
    /// - `Ok((CgroupManager, Option<CgroupManager>))`: A tuple containing
    ///   the sandbox cgroup manager and an optional overhead cgroup
    ///   manager.
    ///
    /// `restoring` is true when the units already exist (`restore`). systemd
    /// accepts `TimeoutStopUSec` only when a transient unit is created, and
    /// refuses it on an existing scope with `PropertyReadOnly`, so the timeout
    /// is set on creation only. The restored scope keeps the one it was
    /// created with.
    fn new_cgroup_managers(
        config: &CgroupConfig,
        restoring: bool,
    ) -> Result<(CgroupManager, Option<CgroupManager>)> {
        let use_systemd = is_systemd_cgroup(&config.path);
        let sandbox_cgroup = if use_systemd {
            let mut manager = SystemdManager::new(&config.path).context("new systemd manager")?;
            // Set SIGTERM timeout to 5mins, so that the runtime has up to
            // 5mins to do graceful shutdown. Exceeding this timeout, the
            // systemd will forcibly kill the runtime by sending SIGKILL.
            if !restoring {
                manager.set_term_timeout(300).context("set term timeout")?;
            }
            Box::new(manager) as Box<dyn Manager>
        } else {
            let manager = FsManager::new(&config.path).context("new fs manager")?;
            Box::new(manager) as Box<dyn Manager>
        };

        let overhead_cgroup = if config.sandbox_cgroup_only {
            None
        } else if use_systemd {
            let mut manager = SystemdManager::new(&config.overhead_path)
                .context("new systemd manager for overhead")?;
            if !restoring {
                manager
                    .set_term_timeout(300)
                    .context("set term timeout for overhead")?;
            }
            Some(Box::new(manager) as Box<dyn Manager>)
        } else {
            let manager =
                FsManager::new(&config.overhead_path).context("new fs manager for overhead")?;
            Some(Box::new(manager) as Box<dyn Manager>)
        };

        Ok((sandbox_cgroup, overhead_cgroup))
    }

    /// Create a new `CgroupsResourceInner` instance.
    pub(crate) fn new(config: &CgroupConfig, attach_runtime: bool) -> Result<Self> {
        let (mut sandbox_cgroup, mut overhead_cgroup) =
            Self::new_cgroup_managers(config, false).context("create new cgroups")?;

        if !sandbox_cgroup.v2() && !sandbox_cgroup.systemd() {
            let cgroup = Cgroup::load(hierarchies::auto(), &config.path);
            Self::ensure_cgroup_subsystem(cgroup.subsystems())?;
        }

        let runtime_cgroup = ((overhead_cgroup.is_some() || attach_runtime) && sandbox_cgroup.v2())
            .then(|| proc_cgroup_v2_dir(process::id() as i32))
            .flatten();

        // The runtime is prioritized to be added to the overhead cgroup.
        let pid = CgroupPid::from(process::id() as u64);
        if let Some(overhead_cgroup) = overhead_cgroup.as_mut() {
            Self::add_proc_with_existing_retry(
                overhead_cgroup,
                pid,
                "add runtime to overhead cgroup",
            )?;
        } else if attach_runtime {
            Self::add_proc_with_existing_retry(
                &mut sandbox_cgroup,
                pid,
                "add runtime to sandbox cgroup",
            )?;
            // The systemd add_proc above is asynchronous; make sure we have
            // really joined the sandbox cgroup before forking any child.
            Self::place_runtime_in_sandbox_cgroup_v2_sync(&sandbox_cgroup)
                .context("synchronously place runtime in sandbox cgroup")?;
        }

        Ok(Self {
            resources: HashMap::new(),
            sandbox_cgroup,
            overhead_cgroup,
            runtime_cgroup,
            enable_vcpus_pinning: config.enable_vcpus_pinning,
            is_vcpus_pinning_on: false,
            sandbox_cgroup_deleted: false,
            overhead_cgroup_deleted: false,
        })
    }

    pub(crate) fn restore(config: &CgroupConfig) -> Result<Self> {
        let (sandbox_cgroup, overhead_cgroup) =
            Self::new_cgroup_managers(config, true).context("restore cgroups")?;

        Ok(Self {
            resources: HashMap::new(),
            sandbox_cgroup,
            overhead_cgroup,
            runtime_cgroup: None,
            enable_vcpus_pinning: config.enable_vcpus_pinning,
            is_vcpus_pinning_on: false,
            sandbox_cgroup_deleted: false,
            overhead_cgroup_deleted: false,
        })
    }
}

impl CgroupsResourceInner {
    /// Add cpuset resources of all containers to the sandbox cgroup.
    fn collect_resources(&self) -> Result<LinuxResources> {
        let mut cpu_cpus = HashSet::new();
        let mut cpu_mems = HashSet::new();

        for res in self.resources.values() {
            if let Some(cpu) = res.cpu() {
                if let Some(cpus) = cpu.cpus() {
                    cpu_cpus.insert(cpus.to_string());
                }
                if let Some(mems) = cpu.mems() {
                    cpu_mems.insert(mems.to_string());
                }
            }
        }

        let mut resources_builder = LinuxResourcesBuilder::default();

        let mut cpu_builder = LinuxCpuBuilder::default();
        if !cpu_cpus.is_empty() {
            cpu_builder = cpu_builder.cpus(cpu_cpus.into_iter().collect::<Vec<_>>().join(","));
        }
        if !cpu_mems.is_empty() {
            cpu_builder = cpu_builder.mems(cpu_mems.into_iter().collect::<Vec<_>>().join(","));
        }
        let cpu = cpu_builder.build().context("build linux cpu")?;
        if cpu != LinuxCpu::default() {
            resources_builder = resources_builder.cpu(cpu);
        }

        let resources = resources_builder.build().context("build linux resources")?;

        Ok(resources)
    }

    async fn move_vcpus_to_sandbox_cgroup(&mut self, hv_pids: &VcpuThreadIds) -> Result<usize> {
        let mut pids = hv_pids.vcpus.values();

        // Use threaded mode only in cgroup v1 + cgroupfs
        if !self.sandbox_cgroup.systemd() && !self.sandbox_cgroup.v2() {
            for pid in pids {
                let pid = CgroupPid::from(*pid as u64);
                self.sandbox_cgroup
                    .add_thread(pid)
                    .with_context(|| format!("add vcpu pid {}", pid.pid))?
            }
        } else {
            // No vCPU, exits early
            let vcpu = match pids.next() {
                Some(pid) => *pid,
                None => return Ok(0),
            };

            let tgid = get_tgid_from_pid(vcpu as i32).context("get tgid from vCPU thread")? as u64;
            self.sandbox_cgroup
                .add_proc(CgroupPid::from(tgid))
                .with_context(|| format!("add vcpu tgid {tgid}"))?;
        }

        Ok(hv_pids.vcpus.len())
    }

    async fn update_sandbox_cgroups(&mut self, hypervisor: &dyn Hypervisor) -> Result<bool> {
        let needs_thread_ids = self.overhead_cgroup.is_some() || self.enable_vcpus_pinning;

        let thread_ids = if needs_thread_ids {
            let mut tids = hypervisor
                .get_thread_ids()
                .await
                .context("get vCPU thread IDs")?;

            // QEMU may not have spawned all vCPU threads yet. Retry with
            // exponential backoff until we see the expected count.
            let expected = hypervisor
                .hypervisor_config()
                .await
                .cpu_info
                .default_vcpus
                .ceil() as usize;
            if expected > 0 && tids.vcpus.len() < expected {
                const MAX_ATTEMPTS: u32 = 10;
                let mut backoff = Duration::from_millis(50);
                for attempt in 2..=MAX_ATTEMPTS {
                    if tids.vcpus.len() >= expected {
                        break;
                    }
                    info!(
                        sl!(),
                        "waiting for all vCPU threads: have {}, want {}, attempt {}",
                        tids.vcpus.len(),
                        expected,
                        attempt
                    );
                    sleep(backoff).await;
                    backoff *= 2;
                    tids = hypervisor
                        .get_thread_ids()
                        .await
                        .context("get vCPU thread IDs (retry)")?;
                }
                if tids.vcpus.len() < expected {
                    warn!(
                        sl!(),
                        "not all vCPU threads available after retries: have {}, want {}; pinning available ones",
                        tids.vcpus.len(),
                        expected
                    );
                }
            }

            Some(tids)
        } else {
            None
        };

        // The runtime is under overhead cgroup if available. The
        // hypervisor as a child of the runtime is under the overhead
        // cgroup by default. We should move VMM process/vCPU threads to
        // the sandbox cgroup to prevent them from consuming excessive
        // resources.
        if self.overhead_cgroup.is_some() {
            let vcpu_num = self
                .move_vcpus_to_sandbox_cgroup(thread_ids.as_ref().unwrap())
                .await
                .context("move vcpus to sandbox cgroup")?;
            // The cgroup managers will not create cgroups if no processes
            // are added to it. `vcpu_num == 0` reflects that the
            // hypervisor hasn't been started yet. We skip resource
            // setting, as the sandbox cgroup might not be created yet.
            if vcpu_num == 0 {
                return Ok(false);
            }
        }

        let sandbox_resources = self.collect_resources().context("collect resources")?;
        self.sandbox_cgroup.set(&sandbox_resources).context("set")?;

        if let Some(thread_ids) = thread_ids {
            self.check_vcpus_pinning(thread_ids)
                .context("check vCPUs pinning")?;
        }

        Ok(true)
    }

    fn collect_sandbox_cpuset(&self) -> CpuSet {
        let mut cpuset = CpuSet::new();
        for res in self.resources.values() {
            let Some(cpus_str) = res.cpu().as_ref().and_then(|c| c.cpus().as_deref()) else {
                continue;
            };
            match CpuSet::from_str(cpus_str) {
                Ok(parsed) => cpuset.extend(&parsed),
                Err(e) => warn!(
                    sl!(),
                    "vCPU pinning: failed to parse cpuset \"{}\": {}", cpus_str, e
                ),
            }
        }
        cpuset
    }

    fn set_thread_affinity(tid: u32, cpus: &[u32]) -> Result<()> {
        let nix_cpuset = build_nix_cpuset(cpus)?;
        sched_setaffinity(Pid::from_raw(tid as i32), &nix_cpuset).map_err(|e| {
            anyhow!(
                "sched_setaffinity failed for thread {} to cpus {:?}: {}",
                tid,
                cpus,
                e
            )
        })
    }

    fn check_vcpus_pinning(&mut self, thread_ids: VcpuThreadIds) -> Result<()> {
        if !self.enable_vcpus_pinning {
            return Ok(());
        }

        let cpuset = self.collect_sandbox_cpuset();
        let cpuset_slice: Vec<u32> = cpuset.iter().copied().collect();

        let num_vcpus = thread_ids.vcpus.len();
        let num_cpus = cpuset_slice.len();

        if num_vcpus == 0 || num_cpus == 0 || num_vcpus != num_cpus {
            if num_vcpus == 0 {
                info!(sl!(), "vCPU pinning: no vCPU threads found, skipping");
            } else if num_cpus == 0 {
                info!(sl!(), "vCPU pinning: no cpuset configured, skipping");
            } else {
                info!(
                    sl!(),
                    "vCPU pinning: vCPU count ({}) != cpuset size ({}), pinning not possible",
                    num_vcpus,
                    num_cpus
                );
            }
            if self.is_vcpus_pinning_on && num_vcpus > 0 {
                info!(sl!(), "vCPU pinning: resetting previous pinning");
                self.reset_vcpus_pinning(&thread_ids.vcpus, &cpuset_slice)?;
                self.is_vcpus_pinning_on = false;
            }
            return Ok(());
        }

        // Pin vCPU i to cpuset_slice[i] (both sorted by index)
        let mut sorted_vcpus: Vec<(u32, u32)> = thread_ids.vcpus.into_iter().collect();
        sorted_vcpus.sort_by_key(|(idx, _)| *idx);

        for (i, (_vcpu_idx, tid)) in sorted_vcpus.iter().enumerate() {
            if let Err(e) = Self::set_thread_affinity(*tid, &cpuset_slice[i..i + 1]) {
                // On failure, reset all pinning and propagate the error
                let all_vcpus: HashMap<u32, u32> = sorted_vcpus.iter().copied().collect();
                let _ = self.reset_vcpus_pinning(&all_vcpus, &cpuset_slice);
                return Err(e).context(format!(
                    "failed to pin vCPU thread {} to CPU {}",
                    tid, cpuset_slice[i]
                ));
            }
        }

        self.is_vcpus_pinning_on = true;
        info!(
            sl!(),
            "vCPU pinning: pinned {} vCPU threads to cpuset {:?}", num_vcpus, cpuset_slice
        );
        Ok(())
    }

    fn reset_vcpus_pinning(&self, vcpus: &HashMap<u32, u32>, cpuset_slice: &[u32]) -> Result<()> {
        if cpuset_slice.is_empty() {
            return Ok(());
        }
        for tid in vcpus.values() {
            Self::set_thread_affinity(*tid, cpuset_slice)
                .with_context(|| format!("failed to reset vCPU thread {} affinity", tid))?;
        }
        Ok(())
    }
}

impl CgroupsResourceInner {
    /// A restored shim holds no child handles. The runtime joins these
    /// cgroups before it forks the VMM and its daemons, and an in-process VMM
    /// runs in the runtime itself, so an empty cgroup is the kernel's word
    /// that the VMM is gone. Must not run in a shim that lives in them.
    pub(crate) async fn kill_all_processes(&self, wait: Duration) -> Result<()> {
        let cgroups: Vec<&dyn Manager> = std::iter::once(self.sandbox_cgroup.as_ref())
            .chain(self.overhead_cgroup.as_deref())
            .collect();
        let deadline = tokio::time::Instant::now() + wait;
        for cgroup in cgroups {
            empty_cgroup(cgroup, deadline).await?;
        }
        Ok(())
    }

    async fn destroy_cgroup(
        cgroup: &mut CgroupManager,
        pid: i32,
        origin_cgroup: Option<&Path>,
        excluded: &[PathBuf],
    ) -> Result<()> {
        evacuate_pid_from_cgroup_v2(cgroup.as_ref(), pid, origin_cgroup, excluded)?;

        if cgroup.v2() && !cgroup.systemd() {
            if let Some(dir) = procs_dir(cgroup.as_ref()) {
                let init_dir = dir.join("init");
                if init_dir.exists() && read_procs(&init_dir)?.is_empty() {
                    wait_unpopulated_if_procs_empty(&init_dir, POPULATED_WAIT_TIMEOUT).await?;
                    let _ = fs::remove_dir(&init_dir);
                }
                wait_unpopulated_if_procs_empty(&dir, POPULATED_WAIT_TIMEOUT).await?;
            }
        }

        cgroup.destroy().map_err(Into::into)
    }

    pub(crate) async fn delete(&mut self) -> Result<()> {
        let mut errors = Vec::new();
        let pid = process::id() as i32;
        let cgroup_root = Path::new(CGROUP_V2_ROOT);
        let excluded: Vec<PathBuf> = std::iter::once(self.sandbox_cgroup.as_ref())
            .chain(self.overhead_cgroup.as_deref())
            .filter(|cg| cg.v2())
            .filter_map(procs_dir)
            .filter(|dir| dir.as_path() != cgroup_root)
            .collect();
        let origin_cgroup = self.runtime_cgroup.as_deref();

        if !self.sandbox_cgroup_deleted {
            match Self::destroy_cgroup(&mut self.sandbox_cgroup, pid, origin_cgroup, &excluded)
                .await
                .context("destroy sandbox cgroup")
            {
                Ok(()) => self.sandbox_cgroup_deleted = true,
                Err(e) => errors.push(e),
            }
        }

        if !self.overhead_cgroup_deleted {
            if let Some(overhead_cgroup) = self.overhead_cgroup.as_mut() {
                match Self::destroy_cgroup(overhead_cgroup, pid, origin_cgroup, &excluded)
                    .await
                    .context("destroy overhead cgroup")
                {
                    Ok(()) => self.overhead_cgroup_deleted = true,
                    Err(e) => errors.push(e),
                }
            } else {
                self.overhead_cgroup_deleted = true;
            }
        }

        if errors.is_empty() {
            Ok(())
        } else {
            for error in &errors {
                warn!(sl!(), "cgroup cleanup step failed: {error:#}");
            }
            Err(anyhow!("{} cgroup cleanup step(s) failed", errors.len()))
        }
    }

    pub(crate) async fn update(
        &mut self,
        cid: &str,
        resources: Option<&LinuxResources>,
        op: ResourceUpdateOp,
        hypervisor: &dyn Hypervisor,
    ) -> Result<()> {
        let old = match op {
            ResourceUpdateOp::Add | ResourceUpdateOp::Update => {
                let resources = resources.ok_or_else(|| {
                    anyhow::anyhow!("resources should not be empty for Add or Update operation")
                })?;
                let new = new_cpuset_resources(resources).context("new cpuset resources")?;
                let old = self.resources.insert(cid.to_string(), new.clone());
                // If the new resources are the same as the old ones, we
                // can skip the update.
                if let Some(old) = old.as_ref() {
                    if old == &new {
                        return Ok(());
                    }
                }
                old
            }
            ResourceUpdateOp::Del => self.resources.remove(cid),
        };

        let ret = self
            .update_sandbox_cgroups(hypervisor)
            .await
            .context("update sandbox cgroups");

        // Rollback if the update fails
        if ret.is_err() {
            match op {
                ResourceUpdateOp::Add => {
                    self.resources.remove(cid);
                }
                ResourceUpdateOp::Update | ResourceUpdateOp::Del => {
                    if let Some(old) = old {
                        self.resources.insert(cid.to_string(), old);
                    }
                }
            }
        }

        ret.map(|_| ())
    }

    pub(crate) async fn setup_after_start_vm(&mut self, hypervisor: &dyn Hypervisor) -> Result<()> {
        let updated = self
            .update_sandbox_cgroups(hypervisor)
            .await
            .context("update sandbox cgroups after start vm")?;

        // There is an overhead cgroup and we are falling to move the vCPUs
        // to the sandbox cgroup, it results in those threads being under
        // the overhead cgroup, and allowing them to consume more resources
        // than we have allocated for the sandbox.
        if self.overhead_cgroup.is_some() && !updated {
            return Err(anyhow!("hypervisor cannot be moved to sandbox cgroup"));
        }

        Ok(())
    }
}

/// Build a `NixCpuSet` from a slice of CPU ids.
fn build_nix_cpuset(cpus: &[u32]) -> Result<NixCpuSet> {
    let mut nix_cpuset = NixCpuSet::new();
    for cpu_id in cpus {
        nix_cpuset
            .set(*cpu_id as usize)
            .map_err(|e| anyhow!("failed to set CPU {} in cpuset: {}", cpu_id, e))?;
    }
    Ok(nix_cpuset)
}

/// Copy cpu.cpus and cpu.mems from the given resources to new resources.
fn new_cpuset_resources(resources: &LinuxResources) -> Result<LinuxResources> {
    let cpu = resources.cpu();
    let cpus = cpu.as_ref().and_then(|c| c.cpus().clone());
    let mems = cpu.as_ref().and_then(|c| c.mems().clone());

    let mut builder = LinuxCpuBuilder::default();
    if let Some(cpus) = cpus {
        builder = builder.cpus(cpus);
    }
    if let Some(mems) = mems {
        builder = builder.mems(mems);
    }
    let linux_cpu = builder.build().context("build linux cpu")?;

    let builder = LinuxResourcesBuilder::default().cpu(linux_cpu);
    let resources = builder.build().context("build linux resources")?;

    Ok(resources)
}

#[cfg(test)]
mod tests {
    use super::*;
    use cgroups::fs::{devices::DevicesController, memory::MemController};
    use rstest::rstest;

    #[test]
    fn test_create_missing_cgroup_controllers() {
        let dir = tempfile::tempdir().unwrap();
        let memory_path = dir.path().join("memory/pod-id");
        let devices_path = dir.path().join("devices/pod-id");
        std::fs::create_dir_all(&memory_path).unwrap();
        let memory_limit = memory_path.join("memory.limit_in_bytes");
        std::fs::write(&memory_limit, "536870912").unwrap();

        let subsystems = [
            Subsystem::Mem(MemController::new(
                memory_path.clone(),
                dir.path().join("memory"),
                false,
            )),
            Subsystem::Devices(DevicesController::new(
                devices_path.clone(),
                dir.path().join("devices"),
            )),
        ];
        assert!(subsystems.iter().any(|s| s.to_controller().exists()));
        assert!(!devices_path.exists());

        // Missing controllers are created without changing existing limits,
        // and repeating initialization is harmless.
        for _ in 0..2 {
            CgroupsResourceInner::ensure_cgroup_subsystem(&subsystems).unwrap();
            assert!(memory_path.is_dir());
            assert!(devices_path.is_dir());
            assert_eq!(std::fs::read_to_string(&memory_limit).unwrap(), "536870912");
        }
    }

    fn make_resources_with_cpus(cpus: &str) -> LinuxResources {
        let cpu = LinuxCpuBuilder::default()
            .cpus(cpus.to_string())
            .build()
            .unwrap();
        LinuxResourcesBuilder::default().cpu(cpu).build().unwrap()
    }

    fn make_inner_for_test(enable_pinning: bool) -> CgroupsResourceInner {
        CgroupsResourceInner {
            resources: HashMap::new(),
            sandbox_cgroup: Box::new(FsManager::new("test_sandbox_cgroup_pinning").unwrap()),
            overhead_cgroup: None,
            runtime_cgroup: None,
            enable_vcpus_pinning: enable_pinning,
            is_vcpus_pinning_on: false,
            sandbox_cgroup_deleted: false,
            overhead_cgroup_deleted: false,
        }
    }

    #[rstest]
    #[case::empty(vec![], vec![])]
    #[case::single_range(vec![("c1", "0-3")], vec![0, 1, 2, 3])]
    #[case::single_list(vec![("c1", "0,2,4")], vec![0, 2, 4])]
    #[case::multi_container_disjoint(
        vec![("c1", "0,1"), ("c2", "2,3")],
        vec![0, 1, 2, 3]
    )]
    #[case::multi_container_overlapping(
        vec![("c1", "0-2"), ("c2", "1-3")],
        vec![0, 1, 2, 3]
    )]
    #[case::three_containers(
        vec![("c1", "0"), ("c2", "4-6"), ("c3", "2")],
        vec![0, 2, 4, 5, 6]
    )]
    fn test_collect_sandbox_cpuset(
        #[case] containers: Vec<(&str, &str)>,
        #[case] expected: Vec<u32>,
    ) {
        let mut inner = make_inner_for_test(true);
        for (cid, cpus) in containers {
            inner
                .resources
                .insert(cid.to_string(), make_resources_with_cpus(cpus));
        }
        let cpuset = inner.collect_sandbox_cpuset();
        let cpus: Vec<u32> = cpuset.iter().copied().collect();
        assert_eq!(cpus, expected);
    }

    #[test]
    fn test_collect_sandbox_cpuset_no_cpu_field() {
        let mut inner = make_inner_for_test(true);
        let resources = LinuxResourcesBuilder::default().build().unwrap();
        inner.resources.insert("c1".to_string(), resources);
        let cpuset = inner.collect_sandbox_cpuset();
        assert!(cpuset.is_empty());
    }

    #[rstest]
    #[case::specific_cpus(&[0, 2, 4], &[0, 2, 4], &[1, 3])]
    #[case::contiguous(&[0, 1, 2, 3], &[0, 1, 2, 3], &[4, 5])]
    #[case::single(&[7], &[7], &[0, 6])]
    fn test_build_nix_cpuset(
        #[case] input: &[u32],
        #[case] expected_set: &[u32],
        #[case] expected_unset: &[u32],
    ) {
        let cpuset = build_nix_cpuset(input).unwrap();
        for cpu in expected_set {
            assert!(
                cpuset.is_set(*cpu as usize).unwrap(),
                "CPU {} should be set",
                cpu
            );
        }
        for cpu in expected_unset {
            assert!(
                !cpuset.is_set(*cpu as usize).unwrap(),
                "CPU {} should not be set",
                cpu
            );
        }
    }

    #[test]
    fn test_build_nix_cpuset_empty() {
        let cpuset = build_nix_cpuset(&[]).unwrap();
        assert!(!cpuset.is_set(0).unwrap());
    }

    #[rstest]
    #[case::disabled(false, false)]
    #[case::enabled(true, false)]
    fn test_pinning_initial_state(#[case] enable: bool, #[case] expected_on: bool) {
        let inner = make_inner_for_test(enable);
        assert_eq!(inner.enable_vcpus_pinning, enable);
        assert_eq!(inner.is_vcpus_pinning_on, expected_on);
    }

    /// A sibling of the test's own cgroup, which root can always create and
    /// an unprivileged user can under a `systemd-run --user --scope`.
    fn sibling_cgroup(name: &str) -> Option<String> {
        if !Path::new("/sys/fs/cgroup/cgroup.controllers").exists() {
            return None;
        }
        let own = fs::read_to_string("/proc/self/cgroup").ok()?;
        let own = own.lines().find_map(|line| line.strip_prefix("0::"))?;
        let parent = Path::new(own).parent()?;
        let relative = parent.join(name);
        let relative = relative.to_str()?.trim_start_matches('/').to_string();
        fs::create_dir(Path::new("/sys/fs/cgroup").join(&relative)).ok()?;
        Some(relative)
    }

    #[tokio::test]
    async fn restored_shim_empties_the_sandbox_cgroup() {
        let name = format!("kata-kill-test-{}", process::id());
        let Some(relative) = sibling_cgroup(&name) else {
            eprintln!("skipping: cannot create a cgroup v2 sibling");
            return;
        };
        let dir = Path::new("/sys/fs/cgroup").join(&relative);
        let mut child = std::process::Command::new("sleep")
            .arg("60")
            .spawn()
            .unwrap();
        fs::write(dir.join("cgroup.procs"), child.id().to_string()).unwrap();
        let cgroup = FsManager::new(&relative).unwrap();

        let result = empty_cgroup(
            &cgroup,
            tokio::time::Instant::now() + Duration::from_secs(5),
        )
        .await;
        let status = child.wait().unwrap();
        fs::remove_dir(&dir).unwrap();

        result.unwrap();
        assert!(!status.success());
        assert!(read_procs(&dir).unwrap().is_empty());
    }

    const VMM_LIKE_ENV: &str = "KATA_CGROUP_TEST_VMM_LIKE";

    fn run_vmm_like() -> ! {
        use std::io::Write;
        let mut memory = vec![0u8; 3 << 30];
        for byte in memory.iter_mut().step_by(4096) {
            *byte = 1;
        }
        for _ in 0..8 {
            std::thread::spawn(|| std::thread::sleep(Duration::from_secs(600)));
        }
        println!("ready");
        std::io::stdout().flush().unwrap();
        std::thread::sleep(Duration::from_secs(600));
        std::hint::black_box(&memory);
        process::exit(0);
    }

    #[tokio::test]
    #[ignore = "needs root, cgroup v2 and 3 GiB of free memory"]
    async fn emptied_cgroup_of_a_vmm_like_process_can_be_removed() {
        use std::io::BufRead;
        if std::env::var_os(VMM_LIKE_ENV).is_some() {
            run_vmm_like();
        }
        let test = "cgroups::resource_inner::tests::\
                    emptied_cgroup_of_a_vmm_like_process_can_be_removed";
        let mut busy = 0;
        // Repeat to catch the short interval between procs becoming empty and populated 0.
        for i in 0..5 {
            let name = format!("kata-exit-test-{}-{i}", process::id());
            let Some(relative) = sibling_cgroup(&name) else {
                eprintln!("skipping: cannot create a cgroup v2 sibling");
                return;
            };
            let dir = Path::new("/sys/fs/cgroup").join(&relative);
            let mut child = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", test, "--ignored", "--nocapture"])
                .env(VMM_LIKE_ENV, "1")
                .stdout(std::process::Stdio::piped())
                .spawn()
                .unwrap();
            let stdout = std::io::BufReader::new(child.stdout.take().unwrap());
            assert!(stdout.lines().any(|line| line.unwrap() == "ready"));
            fs::write(dir.join("cgroup.procs"), child.id().to_string()).unwrap();
            let cgroup = FsManager::new(&relative).unwrap();

            let result = empty_cgroup(
                &cgroup,
                tokio::time::Instant::now() + Duration::from_secs(5),
            )
            .await;
            let removed = fs::remove_dir(&dir);
            child.wait().unwrap();
            if removed.is_err() {
                busy += 1;
                fs::remove_dir(&dir).unwrap();
            }
            result.unwrap();
        }
        assert_eq!(
            busy, 0,
            "cgroup busy after empty_cgroup() in {busy} of 5 runs"
        );
    }

    #[tokio::test]
    async fn never_kills_the_cgroup_the_runtime_runs_in() {
        if !Path::new("/sys/fs/cgroup/cgroup.controllers").exists() {
            eprintln!("skipping: needs cgroup v2");
            return;
        }
        let own = fs::read_to_string("/proc/self/cgroup").unwrap();
        let own = own
            .lines()
            .find_map(|line| line.strip_prefix("0::"))
            .unwrap();
        let cgroup = FsManager::new(own.trim_start_matches('/')).unwrap();

        let err = empty_cgroup(&cgroup, tokio::time::Instant::now())
            .await
            .unwrap_err();
        assert!(err.to_string().contains("the runtime runs in it"));
    }

    #[rstest]
    #[case::standard_root(
        "34 21 0:28 / /sys/fs/cgroup rw,relatime shared:8 - cgroup2 none rw\n",
        Some("/")
    )]
    #[case::bind_mounted_subtree(
        "99 80 0:28 /docker/abc123 /sys/fs/cgroup rw,relatime - cgroup2 cgroup2 rw\n",
        Some("/docker/abc123")
    )]
    #[case::stacked_mounts_pick_topmost(
        "34 21 0:28 / /sys/fs/cgroup rw,relatime - cgroup2 none rw\n\
         99 80 0:28 /kubepods/pod1 /sys/fs/cgroup rw,relatime - cgroup2 cgroup2 rw\n",
        Some("/kubepods/pod1")
    )]
    #[case::v1_only(
        "29 26 0:26 / /sys/fs/cgroup/memory rw,relatime - cgroup cgroup rw,memory\n",
        None
    )]
    #[case::malformed_ignored(
        "corrupt line without separator\n34 21 0:28 / /sys/fs/cgroup rw - cgroup2 none rw\n",
        Some("/")
    )]
    fn test_parse_cgroup2_mount_root(#[case] mountinfo: &str, #[case] expected: Option<&str>) {
        assert_eq!(parse_cgroup2_mount_root(mountinfo), expected);
    }

    #[rstest]
    #[case::systemd_service(
        "0::/system.slice/containerd.service\n",
        Some("/"),
        Some("/sys/fs/cgroup/system.slice/containerd.service")
    )]
    #[case::root_cgroup("0::/\n", Some("/"), Some("/sys/fs/cgroup"))]
    #[case::dind_init("0::/init\n", Some("/"), Some("/sys/fs/cgroup/init"))]
    #[case::bind_mount_subpath(
        "0::/docker/abc/init\n",
        Some("/docker/abc"),
        Some("/sys/fs/cgroup/init")
    )]
    #[case::bind_mount_exact_root("0::/docker/abc\n", Some("/docker/abc"), Some("/sys/fs/cgroup"))]
    #[case::bind_mount_prefix_not_boundary(
        "0::/docker/abcdef/init\n",
        Some("/docker/abc"),
        Some("/sys/fs/cgroup/docker/abcdef/init")
    )]
    #[case::outside_cgroupns("0::/../../init.scope\n", Some("/"), None)]
    #[case::v1_only("10:memory:/kubepods\n5:cpu:/kubepods\n", None, None)]
    fn test_resolve_cgroup_v2_dir(
        #[case] proc_cgroup: &str,
        #[case] mount_root: Option<&str>,
        #[case] expected: Option<&str>,
    ) {
        let actual = resolve_cgroup_v2_dir(Path::new(CGROUP_V2_ROOT), proc_cgroup, mount_root);
        assert_eq!(actual, expected.map(PathBuf::from));
    }

    #[test]
    fn test_evacuation_candidates_v2_ordering_and_exclusions() {
        let root = Path::new("/sys/fs/cgroup");
        let sandbox = PathBuf::from("/sys/fs/cgroup/kubepods/pod1/sb1");
        let overhead = PathBuf::from("/sys/fs/cgroup/kata_overhead/sb1");
        let origin = PathBuf::from("/sys/fs/cgroup/system.slice/containerd.service");
        let pid1 = PathBuf::from("/sys/fs/cgroup/init.scope");
        let excluded = vec![sandbox.clone(), overhead.clone()];

        let candidates =
            evacuation_candidates_v2(root, &sandbox, Some(&origin), Some(&pid1), &excluded);
        assert_eq!(
            candidates,
            vec![
                PathBuf::from("/sys/fs/cgroup/system.slice/containerd.service"),
                PathBuf::from("/sys/fs/cgroup/kubepods/pod1"),
                PathBuf::from("/sys/fs/cgroup/kubepods"),
                PathBuf::from("/sys/fs/cgroup"),
                PathBuf::from("/sys/fs/cgroup/init.scope"),
            ]
        );

        // An origin inside an excluded cgroup (or its DinD `init` child) is skipped.
        let bad_origin = overhead.join("init");
        let filtered =
            evacuation_candidates_v2(root, &sandbox, Some(&bad_origin), Some(&sandbox), &excluded);
        assert!(!filtered.contains(&bad_origin));
        assert!(!filtered.contains(&sandbox));

        // Passing the cgroup root itself in `excluded` must not wipe out valid targets,
        // and trying to evacuate the cgroup root itself yields no candidates.
        let with_root_excluded = vec![root.to_path_buf(), sandbox.clone()];
        let kept = evacuation_candidates_v2(
            root,
            &overhead,
            Some(&origin),
            Some(&pid1),
            &with_root_excluded,
        );
        assert!(kept.contains(&origin));
        assert!(evacuation_candidates_v2(root, root, Some(&origin), Some(&pid1), &[]).is_empty());
    }

    #[tokio::test]
    async fn never_kills_ancestor_cgroup_containing_runtime() {
        if !Path::new("/sys/fs/cgroup/cgroup.controllers").exists() {
            eprintln!("skipping: needs cgroup v2");
            return;
        }
        let Some(own_dir) = proc_cgroup_v2_dir(process::id() as i32) else {
            eprintln!("skipping: cannot resolve own cgroup v2 dir");
            return;
        };
        let Some(parent_dir) = own_dir.parent() else {
            return;
        };
        let Ok(rel) = parent_dir.strip_prefix(CGROUP_V2_ROOT) else {
            return;
        };
        let cgroup = FsManager::new(&rel.to_string_lossy()).unwrap();

        let err = empty_cgroup(&cgroup, tokio::time::Instant::now())
            .await
            .unwrap_err();
        assert!(err.to_string().contains("the runtime runs in it"));
    }

    #[test]
    fn test_move_pid_to_first_writable_fallback_and_failure() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = tempfile::tempdir().unwrap();
        let sandbox_dir = tmp.path().join("kubepods/pod1/sb1");
        let missing_origin = tmp.path().join("deleted.scope");
        let readonly_parent = tmp.path().join("kubepods/pod1");
        let writable_leaf = tmp.path().join("init.scope");

        fs::create_dir_all(&sandbox_dir).unwrap();
        fs::create_dir_all(&writable_leaf).unwrap();

        let readonly_procs = readonly_parent.join("cgroup.procs");
        fs::write(&readonly_procs, "").unwrap();
        let mut perms = fs::metadata(&readonly_procs).unwrap().permissions();
        perms.set_mode(0o444);
        fs::set_permissions(&readonly_procs, perms).unwrap();

        let writable_procs = writable_leaf.join("cgroup.procs");
        fs::write(&writable_procs, "").unwrap();

        // If running as non-root, readonly_procs fails with EACCES and falls back to writable_leaf.
        // If running as root (DAC_OVERRIDE), omit readonly_parent to test NotFound fallback cleanly.
        let candidates = if nix::unistd::Uid::effective().is_root() {
            vec![missing_origin.clone(), writable_leaf.clone()]
        } else {
            vec![
                missing_origin.clone(),
                readonly_parent,
                writable_leaf.clone(),
            ]
        };

        let chosen = move_pid_to_first_writable(&sandbox_dir, 4242, &candidates).unwrap();
        assert_eq!(chosen, writable_leaf);
        assert_eq!(fs::read_to_string(&writable_procs).unwrap(), "4242\n");
        assert!(!missing_origin.join("cgroup.procs").exists());

        let err = move_pid_to_first_writable(&sandbox_dir, 4242, &[missing_origin]).unwrap_err();
        assert!(err.to_string().contains("failed to move runtime pid 4242"));
    }

    fn enable_first_subtree_controller(dir: &Path) {
        if let Ok(controllers) = fs::read_to_string(dir.join("cgroup.controllers")) {
            if let Some(ctrl) = controllers
                .split_whitespace()
                .find(|c| matches!(*c, "pids" | "memory" | "cpu"))
            {
                let _ = fs::write(dir.join("cgroup.subtree_control"), format!("+{ctrl}"));
            }
        }
    }

    #[tokio::test]
    async fn cleanup_returns_runtime_to_origin_without_leaking_sibling_cgroups() {
        let name = format!("kata-leave-test-{}", process::id());
        let Some(relative) = sibling_cgroup(&name) else {
            eprintln!("skipping: cannot create a cgroup v2 sibling");
            return;
        };
        let test_root = Path::new(CGROUP_V2_ROOT).join(&relative);
        let caller_dir = test_root.join("caller");
        let pod_dir = test_root.join("pod");
        let sandbox_rel = format!("{relative}/pod/sandbox");
        let sandbox_dir = Path::new(CGROUP_V2_ROOT).join(&sandbox_rel);

        fs::create_dir_all(&caller_dir).unwrap();
        fs::create_dir_all(&sandbox_dir).unwrap();

        // Enable a subtree controller on `test_root` and `pod_dir` so `pod_dir`
        // enforces the cgroup v2 no-internal-process rule (writing to
        // `pod_dir/cgroup.procs` fails with EBUSY).
        enable_first_subtree_controller(&test_root);
        enable_first_subtree_controller(&pod_dir);

        let mut child = std::process::Command::new("sleep")
            .arg("60")
            .spawn()
            .unwrap();
        let pid = child.id() as i32;
        write_cgroup_procs(&caller_dir.join("cgroup.procs"), pid).unwrap();
        write_cgroup_procs(&sandbox_dir.join("cgroup.procs"), pid).unwrap();

        let mut sandbox_cgroup: CgroupManager = Box::new(FsManager::new(&sandbox_rel).unwrap());
        let excluded = vec![sandbox_dir.clone()];

        let destroy_res = CgroupsResourceInner::destroy_cgroup(
            &mut sandbox_cgroup,
            pid,
            Some(&caller_dir),
            &excluded,
        )
        .await;

        let caller_procs = read_procs(&caller_dir).unwrap();
        // Removing `pod_dir` immediately proves no sibling cleanup cgroup was leaked inside it.
        let remove_pod = fs::remove_dir(&pod_dir);

        child.kill().unwrap();
        child.wait().unwrap();
        let _ = fs::remove_dir(&caller_dir);
        let _ = fs::remove_dir(&sandbox_dir);
        let _ = fs::remove_dir(&pod_dir);
        fs::remove_dir(&test_root).unwrap();

        destroy_res.unwrap();
        assert!(!sandbox_dir.exists());
        assert!(caller_procs.contains(&pid));
        remove_pod.unwrap();
    }

    #[tokio::test]
    async fn dind_init_subcgroup_is_evacuated_and_removed() {
        let name = format!("kata-dind-init-test-{}", process::id());
        let Some(relative) = sibling_cgroup(&name) else {
            eprintln!("skipping: cannot create a cgroup v2 sibling");
            return;
        };
        let test_root = Path::new(CGROUP_V2_ROOT).join(&relative);
        let caller_dir = test_root.join("caller");
        let pod_dir = test_root.join("pod");
        let sandbox_rel = format!("{relative}/pod/sandbox");
        let sandbox_dir = Path::new(CGROUP_V2_ROOT).join(&sandbox_rel);
        let init_dir = sandbox_dir.join("init");

        fs::create_dir_all(&caller_dir).unwrap();
        fs::create_dir_all(&init_dir).unwrap();
        enable_first_subtree_controller(&test_root);
        enable_first_subtree_controller(&pod_dir);

        let mut child = std::process::Command::new("sleep")
            .arg("60")
            .spawn()
            .unwrap();
        let pid = child.id() as i32;
        write_cgroup_procs(&init_dir.join("cgroup.procs"), pid).unwrap();

        let mut sandbox_cgroup: CgroupManager = Box::new(FsManager::new(&sandbox_rel).unwrap());
        let excluded = vec![sandbox_dir.clone()];

        let destroy_res = CgroupsResourceInner::destroy_cgroup(
            &mut sandbox_cgroup,
            pid,
            Some(&caller_dir),
            &excluded,
        )
        .await;

        let caller_procs = read_procs(&caller_dir).unwrap();
        let remove_pod = fs::remove_dir(&pod_dir);

        child.kill().unwrap();
        child.wait().unwrap();
        let _ = fs::remove_dir(&init_dir);
        let _ = fs::remove_dir(&sandbox_dir);
        let _ = fs::remove_dir(&pod_dir);
        let _ = fs::remove_dir(&caller_dir);
        fs::remove_dir(&test_root).unwrap();

        destroy_res.unwrap();
        assert!(!sandbox_dir.exists());
        assert!(caller_procs.contains(&pid));
        remove_pod.unwrap();
    }

    #[tokio::test]
    async fn concurrent_sandboxes_evacuate_and_cleanup_without_races() {
        let name = format!("kata-concurrent-test-{}", process::id());
        let Some(relative) = sibling_cgroup(&name) else {
            eprintln!("skipping: cannot create a cgroup v2 sibling");
            return;
        };
        let test_root = Path::new(CGROUP_V2_ROOT).join(&relative);
        let caller_dir = test_root.join("caller");
        let pod_dir = test_root.join("pod");
        fs::create_dir_all(&caller_dir).unwrap();
        fs::create_dir_all(&pod_dir).unwrap();
        enable_first_subtree_controller(&test_root);
        enable_first_subtree_controller(&pod_dir);

        const CONCURRENCY: usize = 10;
        let mut children = Vec::with_capacity(CONCURRENCY);
        let mut tasks = Vec::with_capacity(CONCURRENCY);

        for i in 0..CONCURRENCY {
            let sb_rel = format!("{relative}/pod/sb-{i}");
            let sb_dir = Path::new(CGROUP_V2_ROOT).join(&sb_rel);
            fs::create_dir_all(&sb_dir).unwrap();

            let child = std::process::Command::new("sleep")
                .arg("60")
                .spawn()
                .unwrap();
            let pid = child.id() as i32;
            write_cgroup_procs(&sb_dir.join("cgroup.procs"), pid).unwrap();
            children.push((child, sb_dir.clone()));

            let caller = caller_dir.clone();
            tasks.push(tokio::spawn(async move {
                let mut cg: CgroupManager = Box::new(FsManager::new(&sb_rel).unwrap());
                let excluded = vec![sb_dir];
                CgroupsResourceInner::destroy_cgroup(&mut cg, pid, Some(&caller), &excluded).await
            }));
        }

        let mut results = Vec::with_capacity(CONCURRENCY);
        for task in tasks {
            results.push(task.await.unwrap());
        }
        let remove_pod = fs::remove_dir(&pod_dir);

        for (mut child, sb_dir) in children {
            let _ = child.kill();
            let _ = child.wait();
            let _ = fs::remove_dir(&sb_dir);
        }
        let _ = fs::remove_dir(&pod_dir);
        let _ = fs::remove_dir(&caller_dir);
        fs::remove_dir(&test_root).unwrap();

        for res in results {
            res.unwrap();
        }
        remove_pod.unwrap();
    }

    const SELF_EVACUATE_ENV: &str = "KATA_CGROUP_TEST_SELF_EVACUATE";

    fn spawn_and_join_vmm_threads(count: usize) {
        let mut handles = Vec::with_capacity(count);
        for _ in 0..count {
            handles.push(std::thread::spawn(|| {
                let mut mem = vec![0u8; 256 * 1024];
                for page in mem.iter_mut().step_by(4096) {
                    *page = 1;
                }
                std::hint::black_box(&mem);
            }));
        }
        for handle in handles {
            handle.join().unwrap();
        }
    }

    async fn run_self_evacuate_child(relative: &str) {
        use std::sync::{
            atomic::{AtomicBool, Ordering},
            Arc,
        };

        let self_pid = process::id() as i32;
        let test_root = Path::new(CGROUP_V2_ROOT).join(relative);
        let caller_dir = test_root.join("caller");
        fs::create_dir_all(&caller_dir).unwrap();
        write_cgroup_procs(&caller_dir.join("cgroup.procs"), self_pid).unwrap();
        enable_first_subtree_controller(&test_root);

        // Keep live background OS threads inside the process TGID across cgroup
        // joins and evacuations, mirroring runtime-rs worker threads.
        let stop_bg = Arc::new(AtomicBool::new(false));
        let mut bg_threads = Vec::with_capacity(2);
        for _ in 0..2 {
            let stop = stop_bg.clone();
            bg_threads.push(std::thread::spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    std::thread::sleep(Duration::from_millis(5));
                }
            }));
        }

        // 1. Stress Dragonball mode (`sandbox_cgroup_only = true`) across 20 iterations.
        for i in 0..20 {
            let pod_dir = test_root.join("pod");
            fs::create_dir_all(&pod_dir).unwrap();
            enable_first_subtree_controller(&pod_dir);

            let sb_rel = format!("{relative}/pod/sb-{i}");
            let sb_dir = Path::new(CGROUP_V2_ROOT).join(&sb_rel);
            let cfg = CgroupConfig {
                path: sb_rel,
                overhead_path: String::new(),
                sandbox_cgroup_only: true,
                enable_vcpus_pinning: false,
            };
            let mut inner = CgroupsResourceInner::new(&cfg, true).unwrap();
            assert_eq!(
                proc_cgroup_v2_dir(self_pid).as_deref(),
                Some(sb_dir.as_path())
            );

            spawn_and_join_vmm_threads(8);
            inner.delete().await.unwrap();

            assert!(!sb_dir.exists());
            assert_eq!(
                proc_cgroup_v2_dir(self_pid).as_deref(),
                Some(caller_dir.as_path())
            );
            fs::remove_dir(&pod_dir).unwrap();
        }

        // 2. Stress `overhead_cgroup` mode (`sandbox_cgroup_only = false`, s390x regression check).
        for i in 0..15 {
            let pod_dir = test_root.join("pod");
            let ov_parent = test_root.join("kata_overhead");
            fs::create_dir_all(&pod_dir).unwrap();
            fs::create_dir_all(&ov_parent).unwrap();
            enable_first_subtree_controller(&pod_dir);
            enable_first_subtree_controller(&ov_parent);

            let sb_rel = format!("{relative}/pod/sb-ov-{i}");
            let ov_rel = format!("{relative}/kata_overhead/sb-ov-{i}");
            let sb_dir = Path::new(CGROUP_V2_ROOT).join(&sb_rel);
            let ov_dir = Path::new(CGROUP_V2_ROOT).join(&ov_rel);
            fs::create_dir_all(&sb_dir).unwrap();

            let cfg = CgroupConfig {
                path: sb_rel,
                overhead_path: ov_rel,
                sandbox_cgroup_only: false,
                enable_vcpus_pinning: false,
            };
            let mut inner = CgroupsResourceInner::new(&cfg, true).unwrap();
            assert_eq!(
                proc_cgroup_v2_dir(self_pid).as_deref(),
                Some(ov_dir.as_path())
            );

            spawn_and_join_vmm_threads(4);
            inner.delete().await.unwrap();

            assert!(!sb_dir.exists());
            assert!(!ov_dir.exists());
            assert_eq!(
                proc_cgroup_v2_dir(self_pid).as_deref(),
                Some(caller_dir.as_path())
            );
            fs::remove_dir(&pod_dir).unwrap();
            fs::remove_dir(&ov_parent).unwrap();
        }

        // 3. Fallback when a transient caller cgroup was removed while the sandbox ran.
        let transient_caller = test_root.join("transient_caller");
        let pod_dir = test_root.join("pod");
        fs::create_dir_all(&transient_caller).unwrap();
        fs::create_dir_all(&pod_dir).unwrap();
        enable_first_subtree_controller(&pod_dir);
        write_cgroup_procs(&transient_caller.join("cgroup.procs"), self_pid).unwrap();

        let sb_rel = format!("{relative}/pod/sb-fallback");
        let sb_dir = Path::new(CGROUP_V2_ROOT).join(&sb_rel);
        let cfg = CgroupConfig {
            path: sb_rel,
            overhead_path: String::new(),
            sandbox_cgroup_only: true,
            enable_vcpus_pinning: false,
        };
        let mut inner = CgroupsResourceInner::new(&cfg, true).unwrap();
        fs::remove_dir(&transient_caller).unwrap();

        inner.delete().await.unwrap();
        assert!(!sb_dir.exists());
        fs::remove_dir(&pod_dir).unwrap();

        stop_bg.store(true, Ordering::Relaxed);
        for handle in bg_threads {
            handle.join().unwrap();
        }
    }

    #[tokio::test]
    async fn in_process_vmm_self_evacuation_and_overhead_stress() {
        if let Ok(relative) = std::env::var(SELF_EVACUATE_ENV) {
            run_self_evacuate_child(&relative).await;
            process::exit(0);
        }

        let name = format!("kata-self-evac-test-{}", process::id());
        let Some(relative) = sibling_cgroup(&name) else {
            eprintln!("skipping: cannot create a cgroup v2 sibling");
            return;
        };
        let test_root = Path::new(CGROUP_V2_ROOT).join(&relative);
        let test_fn = "cgroups::resource_inner::tests::\
                       in_process_vmm_self_evacuation_and_overhead_stress";

        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", test_fn, "--nocapture"])
            .env(SELF_EVACUATE_ENV, &relative)
            .status()
            .unwrap();

        let _ = fs::remove_dir(test_root.join("caller"));
        let _ = fs::remove_dir(test_root.join("transient_caller"));
        let _ = fs::remove_dir(test_root.join("pod"));
        let _ = fs::remove_dir(test_root.join("kata_overhead"));
        fs::remove_dir(&test_root).unwrap();

        assert!(
            status.success(),
            "self-evacuation stress child failed: {}",
            status
        );
    }
}
