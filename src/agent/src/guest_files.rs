// Copyright (c) 2026 Microsoft Corporation
// Copyright (c) 2026 NVIDIA Corporation
//
// SPDX-License-Identifier: Apache-2.0
//

//! Without a shared filesystem, the host used to send these files with
//! CopyFile, choosing their guest paths and contents. Instead, the host now
//! leaves the mount source empty and the agent picks the source:
//!
//! - /etc/hosts, /etc/hostname and /etc/resolv.conf use private copies of
//!   sandbox templates written from SetSandboxHostsRequest and CreateSandboxRequest.
//! - Any other such mount gets a new, empty file, owned by the container.
//!
//! The final mount sources have random names chosen by the agent.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use anyhow::{anyhow, bail, Context, Result};
use oci_spec::runtime::Spec;
use rand::{rngs::SysRng, TryRng};

use crate::network::{KATA_GUEST_SANDBOX_DIR, KATA_GUEST_SANDBOX_DNS_FILE};

const HOSTS_FILE: &str = "hosts";
const HOSTNAME_FILE: &str = "hostname";
const EMPTY_FILES_DIR: &str = "empty-files";

// Matches the mode kubelet gives the termination log, so that containers
// running as any user can write their termination message.
const EMPTY_FILE_MODE: u32 = 0o666;

const SANDBOX_FILE_MODE: u32 = 0o644;

/// Writes the sandbox hostname file, from the hostname in
/// CreateSandboxRequest.
pub fn setup_guest_hostname(hostname: &str) -> Result<()> {
    if hostname.is_empty() {
        return Ok(());
    }

    // Trailing newline, matching the file containerd writes on the host.
    write_sandbox_file(
        &Path::new(KATA_GUEST_SANDBOX_DIR).join(HOSTNAME_FILE),
        &format!("{hostname}\n"),
    )
}

/// Writes the sandbox hosts file, from the lines in SetSandboxHostsRequest.
pub fn setup_guest_hosts(hosts: &[String]) -> Result<()> {
    do_setup_guest_hosts(&Path::new(KATA_GUEST_SANDBOX_DIR).join(HOSTS_FILE), hosts)
}

fn do_setup_guest_hosts(path: &Path, hosts: &[String]) -> Result<()> {
    if hosts.is_empty() {
        bail!("no hosts file lines");
    }

    if hosts.iter().any(|line| line.contains(['\n', '\r'])) {
        bail!("hosts file lines cannot contain line breaks");
    }

    let mut content = hosts.join("\n");
    content.push('\n');

    write_sandbox_file(path, &content)
}

fn write_sandbox_file(path: &Path, content: &str) -> Result<()> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir).with_context(|| format!("create {dir:?}"))?;
    }

    fs::write(path, content).with_context(|| format!("write {path:?}"))?;
    fs::set_permissions(path, fs::Permissions::from_mode(SANDBOX_FILE_MODE))
        .with_context(|| format!("set permissions of {path:?}"))
}

/// Resolves source-less bind mounts before the sandbox templates are copied.
///
/// `bundle_dir` is the directory of the container, where the new empty files
/// get created. The caller tracks them in `created` for cleanup on failure.
pub fn setup_guest_file_mounts(
    bundle_dir: &Path,
    spec: &mut Spec,
    created: &mut Vec<PathBuf>,
) -> Result<()> {
    do_setup_guest_file_mounts(
        Path::new(KATA_GUEST_SANDBOX_DIR),
        Path::new(KATA_GUEST_SANDBOX_DNS_FILE),
        bundle_dir,
        spec,
        created,
    )
}

fn do_setup_guest_file_mounts(
    sandbox_dir: &Path,
    resolv_conf: &Path,
    bundle_dir: &Path,
    spec: &mut Spec,
    created: &mut Vec<PathBuf>,
) -> Result<()> {
    let Some(mounts) = spec.mounts_mut().as_mut() else {
        return Ok(());
    };

    for m in mounts {
        if m.typ().as_deref() != Some("bind") {
            continue;
        }

        if m.source()
            .as_ref()
            .is_some_and(|s| !s.as_os_str().is_empty())
        {
            continue;
        }

        let destination = m.destination();
        let sandbox_file = if destination == Path::new("/etc/hosts") {
            Some(sandbox_dir.join(HOSTS_FILE))
        } else if destination == Path::new("/etc/hostname") {
            Some(sandbox_dir.join(HOSTNAME_FILE))
        } else if destination == Path::new("/etc/resolv.conf") {
            Some(resolv_conf.to_path_buf())
        } else {
            None
        };

        let source = match sandbox_file {
            Some(file) => {
                if !file.is_file() {
                    return Err(anyhow!(
                        "the host did not provide the contents of {destination:?}"
                    ));
                }
                file
            }
            None => create_empty_file(&bundle_dir.join(EMPTY_FILES_DIR), created)
                .with_context(|| format!("create empty file for {destination:?}"))?,
        };

        m.set_source(Some(source));
    }

    Ok(())
}

pub(crate) fn random_mount_source(dir: &Path) -> Result<PathBuf> {
    let mut bytes = [0; 16];
    SysRng
        .try_fill_bytes(&mut bytes)
        .context("generate guest mount source name")?;
    Ok(dir.join(format!("{:032x}", u128::from_be_bytes(bytes))))
}

fn create_empty_file(dir: &Path, created: &mut Vec<PathBuf>) -> Result<PathBuf> {
    fs::create_dir_all(dir)?;

    let path = random_mount_source(dir)?;
    let file = fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(&path)?;
    created.push(path.clone());

    // Explicitly, because the mode used when creating the file is subject to
    // the umask.
    file.set_permissions(fs::Permissions::from_mode(EMPTY_FILE_MODE))?;

    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use oci_spec::runtime::Mount;
    use tempfile::tempdir;

    fn mount(destination: &str, typ: &str, source: Option<&str>) -> Mount {
        let mut m = Mount::default();
        m.set_destination(PathBuf::from(destination));
        m.set_typ(Some(typ.to_string()));
        m.set_source(source.map(PathBuf::from));
        m
    }

    fn spec_with(mounts: Vec<Mount>) -> Spec {
        let mut spec = Spec::default();
        spec.set_mounts(Some(mounts));
        spec
    }

    fn sources(spec: &Spec) -> Vec<Option<PathBuf>> {
        spec.mounts()
            .as_ref()
            .unwrap()
            .iter()
            .map(|m| m.source().clone())
            .collect()
    }

    #[test]
    fn test_setup_guest_hosts() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("sandbox").join(HOSTS_FILE);

        let hosts = vec![
            "127.0.0.1\tlocalhost".to_string(),
            String::new(),
            "10.0.0.1\tpod1".to_string(),
        ];
        do_setup_guest_hosts(&path, &hosts).unwrap();

        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "127.0.0.1\tlocalhost\n\n10.0.0.1\tpod1\n"
        );
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            SANDBOX_FILE_MODE
        );
    }

    #[test]
    fn test_setup_guest_hosts_rejects_bad_lines() {
        let dir = tempdir().unwrap();
        let path = dir.path().join(HOSTS_FILE);

        assert!(do_setup_guest_hosts(&path, &[]).is_err());
        assert!(do_setup_guest_hosts(&path, &["1.2.3.4\ta\n5.6.7.8\tb".to_string()]).is_err());
        assert!(do_setup_guest_hosts(&path, &["1.2.3.4\ta\r".to_string()]).is_err());
        assert!(!path.exists());
    }

    #[test]
    fn test_setup_guest_file_mounts_uses_sandbox_files() {
        let dir = tempdir().unwrap();
        let sandbox_dir = dir.path().join("sandbox");
        let resolv_conf = sandbox_dir.join("resolv.conf");
        let bundle_dir = dir.path().join("bundle");

        fs::create_dir_all(&sandbox_dir).unwrap();
        for name in [HOSTS_FILE, HOSTNAME_FILE, "resolv.conf"] {
            fs::write(sandbox_dir.join(name), "x\n").unwrap();
        }

        let mut spec = spec_with(vec![
            mount("/etc/hosts", "bind", None),
            mount("/etc/hostname", "bind", Some("")),
            mount("/etc/resolv.conf", "bind", None),
        ]);
        do_setup_guest_file_mounts(
            &sandbox_dir,
            &resolv_conf,
            &bundle_dir,
            &mut spec,
            &mut Vec::new(),
        )
        .unwrap();

        assert_eq!(
            sources(&spec),
            vec![
                Some(sandbox_dir.join(HOSTS_FILE)),
                Some(sandbox_dir.join(HOSTNAME_FILE)),
                Some(resolv_conf),
            ]
        );
        assert!(!bundle_dir.exists());
    }

    #[test]
    fn test_setup_guest_file_mounts_needs_sandbox_files() {
        let dir = tempdir().unwrap();
        let sandbox_dir = dir.path().join("sandbox");
        let resolv_conf = sandbox_dir.join("resolv.conf");
        let bundle_dir = dir.path().join("bundle");

        for destination in ["/etc/hosts", "/etc/hostname", "/etc/resolv.conf"] {
            let mut spec = spec_with(vec![mount(destination, "bind", None)]);
            assert!(
                do_setup_guest_file_mounts(
                    &sandbox_dir,
                    &resolv_conf,
                    &bundle_dir,
                    &mut spec,
                    &mut Vec::new(),
                )
                .is_err(),
                "{} without a sandbox file",
                destination
            );
        }
    }

    #[test]
    fn test_setup_guest_file_mounts_creates_empty_files() {
        let dir = tempdir().unwrap();
        let sandbox_dir = dir.path().join("sandbox");
        let resolv_conf = sandbox_dir.join("resolv.conf");
        let bundle_dir = dir.path().join("bundle");
        let empty_dir = bundle_dir.join(EMPTY_FILES_DIR);

        let mut spec = spec_with(vec![
            mount("/proc", "proc", Some("proc")),
            mount("/dev/termination-log", "bind", None),
            mount("/data/empty", "bind", Some("")),
        ]);
        let mut retry = spec.clone();
        let mut created = Vec::new();
        do_setup_guest_file_mounts(
            &sandbox_dir,
            &resolv_conf,
            &bundle_dir,
            &mut spec,
            &mut created,
        )
        .unwrap();

        assert_eq!(
            sources(&spec),
            vec![
                Some(PathBuf::from("proc")),
                Some(created[0].clone()),
                Some(created[1].clone()),
            ]
        );
        for path in &created {
            assert_eq!(path.parent(), Some(empty_dir.as_path()));
            let metadata = fs::metadata(path).unwrap();
            assert!(metadata.is_file());
            assert_eq!(metadata.len(), 0);
            assert_eq!(metadata.permissions().mode() & 0o777, EMPTY_FILE_MODE);
        }
        assert_ne!(created[0], created[1]);

        fs::write(&created[0], "preserve existing data").unwrap();
        let mut retry_files = Vec::new();
        do_setup_guest_file_mounts(
            &sandbox_dir,
            &resolv_conf,
            &bundle_dir,
            &mut retry,
            &mut retry_files,
        )
        .unwrap();
        assert_eq!(retry_files.len(), 2);
        assert!(retry_files.iter().all(|path| !created.contains(path)));
        assert_eq!(
            fs::read_to_string(&created[0]).unwrap(),
            "preserve existing data"
        );
    }

    #[test]
    fn test_setup_guest_file_mounts_keeps_host_sources() {
        let dir = tempdir().unwrap();
        let sandbox_dir = dir.path().join("sandbox");
        let resolv_conf = sandbox_dir.join("resolv.conf");
        let bundle_dir = dir.path().join("bundle");

        let shared = "/run/kata-containers/shared/containers/abc-resolv.conf";
        let mut spec = spec_with(vec![
            mount("/etc/resolv.conf", "bind", Some(shared)),
            mount("/dev/shm", "bind", Some("/run/kata-containers/sandbox/shm")),
        ]);
        let expected = sources(&spec);
        do_setup_guest_file_mounts(
            &sandbox_dir,
            &resolv_conf,
            &bundle_dir,
            &mut spec,
            &mut Vec::new(),
        )
        .unwrap();

        assert_eq!(sources(&spec), expected);
        assert!(!bundle_dir.exists());
    }
}
