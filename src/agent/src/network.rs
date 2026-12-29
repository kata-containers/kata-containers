// Copyright (c) 2019 Ant Financial
//
// SPDX-License-Identifier: Apache-2.0
//

use anyhow::{anyhow, Context, Result};
use nix::mount::{self, MsFlags};
use oci_spec::runtime::{Mount, Spec};
use slog::Logger;
use std::fs;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path;

pub(crate) const KATA_GUEST_SANDBOX_DNS_FILE: &str = "/run/kata-containers/sandbox/resolv.conf";
const GUEST_DNS_FILE: &str = "/etc/resolv.conf";
pub(crate) const KATA_GUEST_SANDBOX_DIR: &str = "/run/kata-containers/sandbox";

fn sl() -> slog::Logger {
    slog_scope::logger().new(o!("subsystem" => "network"))
}

// Validate the incoming mount against policy before replacing its source with
// a private file in the container bundle. A workload may write its own copy,
// but must not modify the sandbox template or another workload's resolver.
//
// The returned files must be passed to remove_sandbox_files() if the container
// is not created: the bundle is only removed when a registered container is
// destroyed.
pub fn copy_sandbox_files(spec: &mut Spec, bundle: &path::Path) -> Result<Vec<path::PathBuf>> {
    copy_sandbox_files_from(spec, bundle, path::Path::new(KATA_GUEST_SANDBOX_DIR))
}

pub fn remove_sandbox_files(paths: &[path::PathBuf]) {
    for path in paths {
        let result = fs::remove_file(path).or_else(|err| {
            if err.kind() == std::io::ErrorKind::IsADirectory {
                fs::remove_dir(path)
            } else {
                Err(err)
            }
        });
        if let Err(err) = result {
            if err.kind() != std::io::ErrorKind::NotFound {
                warn!(
                    sl(),
                    "failed to remove private sandbox mount source {}: {:?}",
                    path.display(),
                    err
                );
            }
        }
    }
}

fn copy_sandbox_files_from(
    spec: &mut Spec,
    bundle: &path::Path,
    sandbox: &path::Path,
) -> Result<Vec<path::PathBuf>> {
    let mut created = Vec::new();
    copy_sandbox_files_into(spec, bundle, sandbox, &mut created).inspect_err(|_| {
        remove_sandbox_files(&created);
    })?;
    Ok(created)
}

// MS_BIND makes mount(2) ignore the file system type, so a bind option turns
// a mount of any type into a bind mount of the template.
fn is_bind_mount(mount: &Mount) -> bool {
    mount.typ().as_deref() == Some("bind")
        || mount
            .options()
            .as_ref()
            .is_some_and(|options| options.iter().any(|o| o == "bind" || o == "rbind"))
}

fn copy_sandbox_files_into(
    spec: &mut Spec,
    bundle: &path::Path,
    sandbox: &path::Path,
    created: &mut Vec<path::PathBuf>,
) -> Result<()> {
    if let Some(mounts) = spec.mounts_mut() {
        for mount in mounts {
            for filename in ["resolv.conf", "hostname", "hosts"] {
                let source = sandbox.join(filename);
                let destination = path::Path::new("/etc").join(filename);
                if mount.source().as_ref() != Some(&source)
                    || mount.destination() != &destination
                    || !is_bind_mount(mount)
                {
                    continue;
                }
                let target = crate::guest_files::random_mount_source(bundle)?;
                let mut input = fs::File::open(&source).context("open sandbox file template")?;
                let mut output = fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .mode(0o644)
                    .open(&target)
                    .context("create private sandbox file")?;
                created.push(target.clone());
                // The umask of the agent must not decide whether an unprivileged
                // workload can read its resolver.
                output
                    .set_permissions(fs::Permissions::from_mode(0o644))
                    .context("set private sandbox file permissions")?;
                std::io::copy(&mut input, &mut output).context("copy sandbox file template")?;
                mount.set_source(Some(target));
            }
        }
    }
    Ok(())
}

// Network describes a sandbox network, includings its dns
// related information.
#[derive(Debug, Default)]
pub struct Network {
    dns: Vec<String>,
}

impl Network {
    pub fn new() -> Network {
        Network { dns: Vec::new() }
    }

    pub fn set_dns(&mut self, dns: String) {
        self.dns.push(dns);
    }
}

pub fn setup_guest_dns(logger: Logger, dns_list: &[String]) -> Result<()> {
    do_setup_guest_dns(
        logger,
        dns_list,
        KATA_GUEST_SANDBOX_DNS_FILE,
        GUEST_DNS_FILE,
    )
}

fn do_setup_guest_dns(logger: Logger, dns_list: &[String], src: &str, dst: &str) -> Result<()> {
    let logger = logger.new(o!( "subsystem" => "network"));

    if dns_list.is_empty() {
        info!(
            logger,
            "Did not set sandbox DNS as DNS not received as part of request."
        );
        return Ok(());
    }

    // write DNS to file
    let content = dns_list
        .iter()
        .map(|x| x.trim())
        .collect::<Vec<&str>>()
        .join("\n");

    // make sure the src file's parent path exist.
    let file_path = path::Path::new(src);
    if let Some(p) = file_path.parent() {
        fs::create_dir_all(p)?;
    }
    // Containers get their resolver from this file even when the guest has
    // no /etc/resolv.conf of its own to mount it on.
    fs::write(src, content)?;

    match fs::metadata(dst) {
        Ok(metadata) if metadata.is_dir() => return Err(anyhow!("{dst} is a directory")),
        Ok(_) => (),
        // A guest without a resolver file has nothing to mount this on.
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e).with_context(|| format!("check {dst}")),
    }

    // bind mount to /etc/resolv.conf
    mount::mount(Some(src), dst, Some("bind"), MsFlags::MS_BIND, None::<&str>)
        .map_err(|err| anyhow!(err).context("failed to setup guest DNS"))?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use nix::mount;
    use std::fs::File;
    use std::io::Write;
    use tempfile::tempdir;
    use test_utils::skip_if_not_root;

    #[test]
    fn sandbox_file_copies_are_private_and_preserve_mount_options() {
        let sandbox = tempdir().unwrap();
        let first = tempdir().unwrap();
        let second = tempdir().unwrap();
        let mut spec = Spec::default();
        let mut mounts = Vec::new();
        let filenames = ["resolv.conf", "hostname", "hosts"];
        for filename in filenames {
            fs::write(sandbox.path().join(filename), "original\n").unwrap();
            mounts.push(
                oci_spec::runtime::MountBuilder::default()
                    .destination(path::Path::new("/etc").join(filename))
                    .source(sandbox.path().join(filename))
                    .typ("bind")
                    .options(vec!["rbind".to_string(), "rprivate".into(), "rw".into()])
                    .build()
                    .unwrap(),
            );
        }
        spec.set_mounts(Some(mounts));
        let mut sibling = spec.clone();
        let first_copies =
            copy_sandbox_files_from(&mut spec, first.path(), sandbox.path()).unwrap();
        let second_copies =
            copy_sandbox_files_from(&mut sibling, second.path(), sandbox.path()).unwrap();
        for (index, filename) in filenames.iter().enumerate() {
            fs::write(&first_copies[index], "changed\n").unwrap();
            assert_eq!(
                fs::read_to_string(sandbox.path().join(filename)).unwrap(),
                "original\n"
            );
            assert_eq!(
                fs::read_to_string(&second_copies[index]).unwrap(),
                "original\n"
            );
            let copy = fs::metadata(&second_copies[index]).unwrap();
            assert_eq!(copy.permissions().mode() & 0o777, 0o644);
            let mount = &spec.mounts().as_ref().unwrap()[index];
            assert_eq!(mount.source().as_ref(), Some(&first_copies[index]));
            assert_eq!(
                mount.options().as_ref().unwrap(),
                &vec!["rbind", "rprivate", "rw"]
            );
        }
    }

    #[test]
    fn sandbox_file_copy_covers_bind_options_of_any_type() {
        for typ in [Some("none"), None, Some("ext4")] {
            let sandbox = tempdir().unwrap();
            let bundle = tempdir().unwrap();
            fs::write(sandbox.path().join("resolv.conf"), "template").unwrap();
            let mut mount = oci_spec::runtime::MountBuilder::default()
                .destination("/etc/resolv.conf")
                .source(sandbox.path().join("resolv.conf"))
                .options(vec!["bind".to_string(), "rw".into()])
                .build()
                .unwrap();
            mount.set_typ(typ.map(str::to_string));
            let mut spec = Spec::default();
            spec.set_mounts(Some(vec![mount]));
            let files = copy_sandbox_files_from(&mut spec, bundle.path(), sandbox.path()).unwrap();
            assert_eq!(files.len(), 1);
            assert_eq!(
                spec.mounts().as_ref().unwrap()[0]
                    .source()
                    .as_ref()
                    .unwrap(),
                &files[0]
            );
        }
    }

    #[test]
    fn sandbox_file_copy_preserves_explicit_mounts() {
        let sandbox = tempdir().unwrap();
        let bundle = tempdir().unwrap();
        let mount = oci_spec::runtime::MountBuilder::default()
            .destination("/etc/resolv.conf")
            .source("/custom/resolv.conf")
            .typ("bind")
            .build()
            .unwrap();
        let mut spec = Spec::default();
        spec.set_mounts(Some(vec![mount.clone()]));
        copy_sandbox_files_from(&mut spec, bundle.path(), sandbox.path()).unwrap();
        assert_eq!(spec.mounts().as_ref().unwrap(), &vec![mount]);
        assert_eq!(fs::read_dir(bundle.path()).unwrap().count(), 0);
    }

    #[test]
    fn sandbox_file_copy_does_not_use_legacy_target() {
        let sandbox = tempdir().unwrap();
        let bundle = tempdir().unwrap();
        fs::write(sandbox.path().join("resolv.conf"), "template").unwrap();
        let protected = bundle.path().join("protected");
        fs::write(&protected, "preserve").unwrap();
        std::os::unix::fs::symlink(&protected, bundle.path().join("resolv.conf")).unwrap();
        let mut spec = Spec::default();
        spec.set_mounts(Some(vec![oci_spec::runtime::MountBuilder::default()
            .destination("/etc/resolv.conf")
            .source(sandbox.path().join("resolv.conf"))
            .typ("bind")
            .build()
            .unwrap()]));
        let files = copy_sandbox_files_from(&mut spec, bundle.path(), sandbox.path()).unwrap();
        assert_eq!(files.len(), 1);
        assert_ne!(files[0], bundle.path().join("resolv.conf"));
        assert_eq!(fs::read_to_string(protected).unwrap(), "preserve");
    }

    fn sandbox_file_mounts(sandbox: &path::Path) -> Spec {
        let mut spec = Spec::default();
        spec.set_mounts(Some(
            ["resolv.conf", "hostname"]
                .iter()
                .map(|filename| {
                    oci_spec::runtime::MountBuilder::default()
                        .destination(path::Path::new("/etc").join(filename))
                        .source(sandbox.join(filename))
                        .typ("bind")
                        .build()
                        .unwrap()
                })
                .collect(),
        ));
        spec
    }

    #[test]
    fn sandbox_file_copy_rolls_back_partial_copies() {
        let sandbox = tempdir().unwrap();
        let bundle = tempdir().unwrap();
        fs::write(sandbox.path().join("resolv.conf"), "template").unwrap();
        let mut spec = sandbox_file_mounts(sandbox.path());
        assert!(copy_sandbox_files_from(&mut spec, bundle.path(), sandbox.path()).is_err());
        assert_eq!(fs::read_dir(bundle.path()).unwrap().count(), 0);

        fs::write(sandbox.path().join("hostname"), "template").unwrap();
        let mut spec = sandbox_file_mounts(sandbox.path());
        let files = copy_sandbox_files_from(&mut spec, bundle.path(), sandbox.path()).unwrap();
        assert_eq!(files.len(), 2);
    }

    #[test]
    fn sandbox_file_removal_preserves_other_copies() {
        let sandbox = tempdir().unwrap();
        let bundle = tempdir().unwrap();
        for filename in ["resolv.conf", "hostname"] {
            fs::write(sandbox.path().join(filename), "template").unwrap();
        }
        let mut spec = sandbox_file_mounts(sandbox.path());
        let files = copy_sandbox_files_from(&mut spec, bundle.path(), sandbox.path()).unwrap();
        assert_eq!(files.len(), 2);
        assert!(files
            .iter()
            .all(|path| path.parent() == Some(bundle.path())));

        let mut retry = sandbox_file_mounts(sandbox.path());
        let retry_files =
            copy_sandbox_files_from(&mut retry, bundle.path(), sandbox.path()).unwrap();
        assert_eq!(retry_files.len(), 2);
        assert!(retry_files.iter().all(|path| !files.contains(path)));

        remove_sandbox_files(&files);
        assert!(files.iter().all(|path| !path.exists()));
        assert!(retry_files.iter().all(|path| path.is_file()));
    }

    #[test]
    fn guest_dns_template_is_written_without_a_guest_resolver() {
        let dir = tempdir().unwrap();
        let src = dir.path().join("sandbox/resolv.conf");
        let dst = dir.path().join("missing/resolv.conf");
        let logger = slog::Logger::root(slog::Discard, o!());
        do_setup_guest_dns(
            logger,
            &["nameserver 1.2.3.4".to_string()],
            src.to_str().unwrap(),
            dst.to_str().unwrap(),
        )
        .unwrap();
        assert_eq!(fs::read_to_string(src).unwrap(), "nameserver 1.2.3.4");
    }

    #[test]
    fn guest_dns_reports_an_unusable_guest_resolver() {
        let dir = tempdir().unwrap();
        let src = dir.path().join("sandbox/resolv.conf");
        let not_a_dir = dir.path().join("etc");
        File::create(&not_a_dir).unwrap();
        let dst = not_a_dir.join("resolv.conf");
        let logger = slog::Logger::root(slog::Discard, o!());
        let error = do_setup_guest_dns(
            logger,
            &["nameserver 1.2.3.4".to_string()],
            src.to_str().unwrap(),
            dst.to_str().unwrap(),
        )
        .unwrap_err();
        assert!(format!("{error:#}").contains(dst.to_str().unwrap()));
    }

    #[test]
    fn guest_dns_rejects_a_directory_as_guest_resolver() {
        skip_if_not_root!();
        let dir = tempdir().unwrap();
        let src = dir.path().join("sandbox/resolv.conf");
        let dst = dir.path().join("resolv.conf");
        fs::create_dir(&dst).unwrap();
        let logger = slog::Logger::root(slog::Discard, o!());
        let result = do_setup_guest_dns(
            logger,
            &["nameserver 1.2.3.4".to_string()],
            src.to_str().unwrap(),
            dst.to_str().unwrap(),
        );
        assert!(result.is_err());
    }

    #[test]
    fn test_setup_guest_dns() {
        skip_if_not_root!();

        let drain = slog::Discard;
        let logger = slog::Logger::root(drain, o!());

        // create temp for /run/kata-containers/sandbox/resolv.conf
        let src_dir = tempdir().expect("failed to create tmpdir");
        let tmp = src_dir.path().join("resolv.conf");
        let src_filename = tmp.to_str().expect("failed to get resolv file filename");

        // create temp for /etc/resolv.conf
        let dst_dir = tempdir().expect("failed to create tmpdir");
        let tmp = dst_dir.path().join("resolv.conf");
        let dst_filename = tmp.to_str().expect("failed to get resolv file filename");
        {
            let _file = File::create(dst_filename).unwrap();
        }

        // test DNS
        let dns = vec![
            "nameserver 1.2.3.4".to_string(),
            "nameserver 5.6.7.8".to_string(),
        ];

        // write to /run/kata-containers/sandbox/resolv.conf
        let mut src_file = File::create(src_filename)
            .unwrap_or_else(|_| panic!("failed to create file {:?}", src_filename));
        let content = dns.join("\n");
        src_file
            .write_all(content.as_bytes())
            .expect("failed to write file contents");

        // call do_setup_guest_dns
        let result = do_setup_guest_dns(logger, &dns, src_filename, dst_filename);

        assert!(result.is_ok(), "result should be ok, but {:?}", result);

        // get content of /etc/resolv.conf
        let content = fs::read_to_string(dst_filename);
        assert!(content.is_ok());
        let content = content.unwrap();

        let expected_dns: Vec<&str> = content.split('\n').collect();

        // assert the data are the same as /run/kata-containers/sandbox/resolv.conf
        assert_eq!(dns, expected_dns);

        // umount /etc/resolv.conf
        let _ = mount::umount(dst_filename);
    }
}
