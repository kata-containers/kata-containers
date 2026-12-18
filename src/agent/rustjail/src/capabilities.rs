// Copyright (c) 2019 Ant Financial
//
// SPDX-License-Identifier: Apache-2.0
//

// looks like we can use caps to manipulate capabilities
// conveniently, use caps to do it directly.. maybe

use crate::log_child;
use crate::sync::write_count;
use anyhow::{anyhow, Result};
use caps::{self, runtime, CapSet, Capability, CapsHashSet};
use oci::{Capability as LinuxCapability, LinuxCapabilities, Process};
use oci_spec::runtime as oci;
use std::collections::HashSet;
use std::os::unix::io::RawFd;
use std::str::FromStr;

fn allowed_container_capability(cap: &LinuxCapability) -> bool {
    matches!(
        cap,
        LinuxCapability::AuditWrite
            | LinuxCapability::Chown
            | LinuxCapability::DacOverride
            | LinuxCapability::Fowner
            | LinuxCapability::Fsetid
            | LinuxCapability::Kill
            | LinuxCapability::NetBindService
            | LinuxCapability::Setfcap
            | LinuxCapability::Setgid
            | LinuxCapability::Setpcap
            | LinuxCapability::Setuid
            | LinuxCapability::SysChroot
    )
}

pub fn harden_process(process: &mut Process) {
    fn filter(
        set: Option<&HashSet<LinuxCapability>>,
        removed: &mut HashSet<LinuxCapability>,
    ) -> Option<HashSet<LinuxCapability>> {
        set.map(|set| {
            set.iter()
                .copied()
                .filter(|cap| {
                    if allowed_container_capability(cap) {
                        true
                    } else {
                        removed.insert(*cap);
                        false
                    }
                })
                .collect()
        })
    }

    let requested = process.capabilities().as_ref();
    let mut caps = LinuxCapabilities::default();
    let mut removed = HashSet::new();
    caps.set_bounding(filter(
        requested.and_then(|c| c.bounding().as_ref()),
        &mut removed,
    ));
    caps.set_effective(filter(
        requested.and_then(|c| c.effective().as_ref()),
        &mut removed,
    ));
    caps.set_permitted(filter(
        requested.and_then(|c| c.permitted().as_ref()),
        &mut removed,
    ));
    caps.set_inheritable(filter(
        requested.and_then(|c| c.inheritable().as_ref()),
        &mut removed,
    ));
    caps.set_ambient(filter(
        requested.and_then(|c| c.ambient().as_ref()),
        &mut removed,
    ));
    if !removed.is_empty() {
        warn!(slog_scope::logger(), "removing disallowed container capabilities";
            "capabilities" => format!("{removed:?}"));
    }
    process.set_capabilities(Some(caps));
}

fn to_capshashset(cfd_log: RawFd, capabilities: &Option<HashSet<LinuxCapability>>) -> CapsHashSet {
    let mut r = CapsHashSet::new();
    let binding: HashSet<LinuxCapability> = HashSet::new();
    let caps = capabilities.as_ref().unwrap_or(&binding);
    for cap in caps.iter() {
        match Capability::from_str(&format!("CAP_{cap}")) {
            Err(_) => {
                log_child!(cfd_log, "{} is not a cap", &cap.to_string());
                continue;
            }
            Ok(c) => r.insert(c),
        };
    }

    r
}

pub fn get_all_caps() -> Result<CapsHashSet> {
    // This runs after joining the container mount namespace, so procfs may be
    // controlled by the workload. Query the kernel directly before installing
    // the workload seccomp filter, which may reject selected PR_CAPBSET_READ calls.
    let caps_set = runtime::thread_all_supported();
    if caps_set.is_empty() {
        return Err(anyhow!(
            "failed to enumerate supported capabilities with PR_CAPBSET_READ"
        ));
    }
    Ok(caps_set)
}

pub fn reset_effective() -> Result<()> {
    let all = get_all_caps()?;
    caps::set(None, CapSet::Effective, &all).map_err(|e| anyhow!(e.to_string()))?;
    Ok(())
}

pub fn restrict_bounding_set(cfd_log: RawFd, caps: &LinuxCapabilities) -> Result<()> {
    let all = get_all_caps()?;
    let allowed_bounding = to_capshashset(cfd_log, caps.bounding());

    for c in all.difference(&allowed_bounding) {
        caps::drop(None, CapSet::Bounding, *c).map_err(|e| anyhow!(e.to_string()))?;
    }

    // Verify the kernel's post-drop bounding set is no broader than the OCI allowlist.
    let remaining_bounding =
        caps::read(None, CapSet::Bounding).map_err(|e| anyhow!(e.to_string()))?;
    if !remaining_bounding.is_subset(&allowed_bounding) {
        return Err(anyhow!(
            "failed to remove disallowed capabilities from the bounding set"
        ));
    }

    Ok(())
}

pub fn drop_privileges(cfd_log: RawFd, caps: &LinuxCapabilities) -> Result<()> {
    caps::set(
        None,
        CapSet::Effective,
        &to_capshashset(cfd_log, caps.effective()),
    )
    .map_err(|e| anyhow!(e.to_string()))?;
    caps::set(
        None,
        CapSet::Permitted,
        &to_capshashset(cfd_log, caps.permitted()),
    )
    .map_err(|e| anyhow!(e.to_string()))?;
    caps::set(
        None,
        CapSet::Inheritable,
        &to_capshashset(cfd_log, caps.inheritable()),
    )
    .map_err(|e| anyhow!(e.to_string()))?;

    caps::set(
        None,
        CapSet::Ambient,
        &to_capshashset(cfd_log, caps.ambient()),
    )
    .map_err(|e| anyhow!("failed to set ambient capability: {e}"))?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kernel_enforces_capability_restrictions() {
        test_utils::skip_if_not_root!();
        if crate::run_in_fresh_process(
            "capabilities::tests::kernel_enforces_capability_restrictions",
        ) {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let mut process = Process::default();
        let mut requested = LinuxCapabilities::default();
        let set = HashSet::from([
            LinuxCapability::Chown,
            LinuxCapability::Mknod,
            LinuxCapability::SysAdmin,
        ]);
        requested.set_bounding(Some(set.clone()));
        requested.set_effective(Some(set.clone()));
        requested.set_permitted(Some(set.clone()));
        requested.set_inheritable(Some(set));
        requested.set_ambient(None);
        process.set_capabilities(Some(requested));
        harden_process(&mut process);
        let caps = process.capabilities().as_ref().unwrap();
        use std::os::fd::AsRawFd;
        let logfd = std::io::stdout().as_raw_fd();
        restrict_bounding_set(logfd, caps).unwrap();
        drop_privileges(logfd, caps).unwrap();
        for set in [
            CapSet::Bounding,
            CapSet::Effective,
            CapSet::Permitted,
            CapSet::Inheritable,
            CapSet::Ambient,
        ] {
            let remaining = caps::read(None, set).unwrap();
            assert!(!remaining.contains(&Capability::CAP_MKNOD));
            assert!(!remaining.contains(&Capability::CAP_SYS_ADMIN));
        }
        assert_eq!(
            nix::sys::stat::mknod(
                &dir.path().join("forbidden"),
                nix::sys::stat::SFlag::S_IFCHR,
                nix::sys::stat::Mode::S_IRUSR,
                nix::sys::stat::makedev(1, 3),
            ),
            Err(nix::errno::Errno::EPERM)
        );
    }

    #[test]
    fn hardening_filters_every_capability_set() {
        let requested = HashSet::from([
            LinuxCapability::Chown,
            LinuxCapability::NetBindService,
            LinuxCapability::Mknod,
            LinuxCapability::SysAdmin,
            LinuxCapability::SysRawio,
            LinuxCapability::DacReadSearch,
        ]);
        let mut caps = LinuxCapabilities::default();
        caps.set_bounding(Some(requested.clone()));
        caps.set_effective(Some(requested.clone()));
        caps.set_permitted(Some(requested.clone()));
        caps.set_inheritable(Some(requested.clone()));
        caps.set_ambient(Some(requested));
        let mut process = Process::default();
        process.set_capabilities(Some(caps));

        harden_process(&mut process);

        let caps = process.capabilities().as_ref().unwrap();
        let expected = HashSet::from([LinuxCapability::Chown, LinuxCapability::NetBindService]);
        for set in [
            caps.bounding(),
            caps.effective(),
            caps.permitted(),
            caps.inheritable(),
            caps.ambient(),
        ] {
            assert_eq!(set.as_ref().unwrap(), &expected);
        }
    }

    #[test]
    fn hardening_missing_capabilities_does_not_inherit_agent_privileges() {
        let mut process = Process::default();
        process.set_capabilities(None);
        harden_process(&mut process);
        let caps = process.capabilities().as_ref().unwrap();
        assert!(caps.bounding().as_ref().is_none_or(HashSet::is_empty));
        assert!(caps.permitted().as_ref().is_none_or(HashSet::is_empty));
    }
}
