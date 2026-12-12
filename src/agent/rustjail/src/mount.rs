// Copyright (c) 2019 Ant Financial
//
// SPDX-License-Identifier: Apache-2.0
//

use anyhow::{anyhow, Context, Result};
use libc::uid_t;
use nix::errno::Errno;
use nix::fcntl::{self, OFlag};
#[cfg(not(test))]
use nix::mount;
use nix::mount::{MntFlags, MsFlags};
use nix::sys::stat::{self, Mode, SFlag};
use nix::sys::statfs::{statfs, SYSFS_MAGIC};
use nix::unistd::{self, Gid, Uid};
use nix::NixPath;
use oci::{LinuxDevice, Mount, Process, Spec};
use oci_spec::runtime as oci;
use std::collections::{HashMap, HashSet};
use std::ffi::CString;
use std::fs::{self, OpenOptions};
use std::mem::MaybeUninit;
use std::os::unix;
use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
use std::os::unix::io::{AsRawFd, OwnedFd, RawFd};
use std::path::{Component, Path, PathBuf};

use path_absolutize::*;
use std::fs::File;
use std::io::{BufRead, BufReader, ErrorKind};

use crate::container::DEFAULT_DEVICES;
use crate::selinux;
use crate::sync::write_count;
use std::string::ToString;

use crate::cgroups_rs as cgroups;
use crate::log_child;
use safe_path::scoped_join;

// Info reveals information about a particular mounted filesystem. This
// struct is populated from the content in the /proc/<pid>/mountinfo file.
#[derive(std::fmt::Debug, PartialEq)]
pub struct Info {
    pub mount_point: String,
    optional: String,
    fstype: String,
}

const MOUNTINFO_FORMAT: &str = "{d} {d} {d}:{d} {} {} {} {}";
const MOUNTINFO_PATH: &str = "/proc/self/mountinfo";
const PROC_PATH: &str = "/proc";

const ERR_FAILED_PARSE_MOUNTINFO: &str = "failed to parse mountinfo file";
const ERR_FAILED_PARSE_MOUNTINFO_FINAL_FIELDS: &str =
    "failed to parse final fields in mountinfo file";

// since libc didn't defined this const for musl, thus redefined it here.
#[cfg(all(target_os = "linux", target_env = "gnu", not(target_arch = "s390x")))]
const PROC_SUPER_MAGIC: libc::c_long = 0x00009fa0;
#[cfg(all(target_os = "linux", target_env = "musl"))]
const PROC_SUPER_MAGIC: libc::c_ulong = 0x00009fa0;
#[cfg(all(target_os = "linux", target_env = "gnu", target_arch = "s390x"))]
const PROC_SUPER_MAGIC: libc::c_uint = 0x00009fa0;

lazy_static! {
    static ref PROPAGATION: HashMap<&'static str, MsFlags> = {
        let mut m = HashMap::new();
        m.insert("private", MsFlags::MS_PRIVATE);
        m.insert("rprivate", MsFlags::MS_PRIVATE | MsFlags::MS_REC);
        m.insert("rshared", MsFlags::MS_SHARED | MsFlags::MS_REC);
        m.insert("rslave", MsFlags::MS_SLAVE | MsFlags::MS_REC);
        m.insert("runbindable", MsFlags::MS_UNBINDABLE | MsFlags::MS_REC);
        m.insert("shared", MsFlags::MS_SHARED);
        m.insert("slave", MsFlags::MS_SLAVE);
        m.insert("unbindable", MsFlags::MS_UNBINDABLE);
        m
    };
    static ref OPTIONS: HashMap<&'static str, (bool, MsFlags)> = {
        let mut m = HashMap::new();
        m.insert("acl", (false, MsFlags::MS_POSIXACL));
        m.insert("async", (true, MsFlags::MS_SYNCHRONOUS));
        m.insert("atime", (true, MsFlags::MS_NOATIME));
        m.insert("bind", (false, MsFlags::MS_BIND));
        m.insert("defaults", (false, MsFlags::empty()));
        m.insert("dev", (true, MsFlags::MS_NODEV));
        m.insert("diratime", (true, MsFlags::MS_NODIRATIME));
        m.insert("dirsync", (false, MsFlags::MS_DIRSYNC));
        m.insert("exec", (true, MsFlags::MS_NOEXEC));
        m.insert("iversion", (false, MsFlags::MS_I_VERSION));
        m.insert("lazytime", (false, MsFlags::MS_LAZYTIME));
        m.insert("loud", (true, MsFlags::MS_SILENT));
        m.insert("mand", (false, MsFlags::MS_MANDLOCK));
        m.insert("noacl", (true, MsFlags::MS_POSIXACL));
        m.insert("noatime", (false, MsFlags::MS_NOATIME));
        m.insert("nodev", (false, MsFlags::MS_NODEV));
        m.insert("nodiratime", (false, MsFlags::MS_NODIRATIME));
        m.insert("noexec", (false, MsFlags::MS_NOEXEC));
        m.insert("noiversion", (true, MsFlags::MS_I_VERSION));
        m.insert("nolazytime", (true, MsFlags::MS_LAZYTIME));
        m.insert("nomand", (true, MsFlags::MS_MANDLOCK));
        m.insert("norelatime", (true, MsFlags::MS_RELATIME));
        m.insert("nostrictatime", (true, MsFlags::MS_STRICTATIME));
        m.insert("nosuid", (false, MsFlags::MS_NOSUID));
        m.insert("rbind", (false, MsFlags::MS_BIND | MsFlags::MS_REC));
        m.insert("relatime", (false, MsFlags::MS_RELATIME));
        m.insert("remount", (false, MsFlags::MS_REMOUNT));
        m.insert("ro", (false, MsFlags::MS_RDONLY));
        m.insert("rw", (true, MsFlags::MS_RDONLY));
        m.insert("silent", (false, MsFlags::MS_SILENT));
        m.insert("strictatime", (false, MsFlags::MS_STRICTATIME));
        m.insert("suid", (true, MsFlags::MS_NOSUID));
        m.insert("sync", (false, MsFlags::MS_SYNCHRONOUS));
        m
    };
}

#[inline(always)]
#[cfg(not(test))]
pub fn mount<
    P1: ?Sized + NixPath,
    P2: ?Sized + NixPath,
    P3: ?Sized + NixPath,
    P4: ?Sized + NixPath,
>(
    source: Option<&P1>,
    target: &P2,
    fstype: Option<&P3>,
    flags: MsFlags,
    data: Option<&P4>,
) -> std::result::Result<(), nix::Error> {
    mount::mount(source, target, fstype, flags, data)
}

// The tests do not mount. This mount() records each call on its thread,
// so a test can check what the code under test would have mounted.
#[cfg(test)]
#[derive(Debug)]
struct MountCall {
    source: Option<String>,
    target: String,
    fstype: Option<String>,
    flags: MsFlags,
    data: Option<String>,
}

#[cfg(test)]
thread_local! {
    static MOUNT_CALLS: std::cell::RefCell<Vec<MountCall>> = const { std::cell::RefCell::new(Vec::new()) };
}

#[cfg(test)]
fn take_mount_calls() -> Vec<MountCall> {
    MOUNT_CALLS.with(|calls| calls.take())
}

#[cfg(test)]
fn nix_path_string<P: ?Sized + NixPath>(path: &P) -> String {
    path.with_nix_path(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default()
}

#[inline(always)]
#[cfg(test)]
pub fn mount<
    P1: ?Sized + NixPath,
    P2: ?Sized + NixPath,
    P3: ?Sized + NixPath,
    P4: ?Sized + NixPath,
>(
    source: Option<&P1>,
    target: &P2,
    fstype: Option<&P3>,
    flags: MsFlags,
    data: Option<&P4>,
) -> std::result::Result<(), nix::Error> {
    MOUNT_CALLS.with(|calls| {
        calls.borrow_mut().push(MountCall {
            source: source.map(nix_path_string),
            target: nix_path_string(target),
            fstype: fstype.map(nix_path_string),
            flags,
            data: data.map(nix_path_string),
        })
    });
    Ok(())
}

#[inline(always)]
#[cfg(not(test))]
pub fn umount2<P: ?Sized + NixPath>(
    target: &P,
    flags: MntFlags,
) -> std::result::Result<(), nix::Error> {
    mount::umount2(target, flags)
}

#[inline(always)]
#[cfg(test)]
pub fn umount2<P: ?Sized + NixPath>(
    _target: &P,
    _flags: MntFlags,
) -> std::result::Result<(), nix::Error> {
    Ok(())
}

// Recursive bind remounts do not update child mounts. Only add attributes,
// preserving existing readonly, nosuid and noexec restrictions.
fn apply_mount_tree_attributes(path: &Path, readonly: bool) -> Result<()> {
    let path = CString::new(path.as_os_str().as_encoded_bytes())?;
    let attrs = libc::mount_attr {
        attr_set: libc::MOUNT_ATTR_NODEV | if readonly { libc::MOUNT_ATTR_RDONLY } else { 0 },
        attr_clr: 0,
        propagation: 0,
        userns_fd: 0,
    };
    // SAFETY: path and attrs remain valid for the duration of the syscall.
    let result = unsafe {
        libc::syscall(
            libc::SYS_mount_setattr,
            libc::AT_FDCWD,
            path.as_ptr(),
            libc::AT_RECURSIVE,
            &attrs,
            std::mem::size_of::<libc::mount_attr>(),
        )
    };
    if result < 0 {
        return Err(std::io::Error::last_os_error())
            .with_context(|| format!("hardening mount tree {}", path.to_string_lossy()));
    }
    Ok(())
}

#[cfg(not(test))]
fn harden_mount_tree(path: &Path, readonly: bool) -> Result<()> {
    apply_mount_tree_attributes(path, readonly)?;
    harden_sysfs_descendants(path)
}

fn harden_sysfs_descendants(path: &Path) -> Result<()> {
    let path = fs::canonicalize(path)?;
    for info in parse_mount_table("/proc/thread-self/mountinfo")? {
        let mount_point = PathBuf::from(kata_sys_util::mount::unescape_mount_field(
            &info.mount_point,
        ));
        if info.fstype == "sysfs" && mount_point.starts_with(&path) {
            // Stacked mounts can hide an older sysfs entry at the same path.
            if statfs(&mount_point)?.filesystem_type() == SYSFS_MAGIC {
                apply_mount_tree_attributes(&mount_point, true)?;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
thread_local! {
    static HARDENED_MOUNTS: std::cell::RefCell<Vec<(PathBuf, bool)>> = const { std::cell::RefCell::new(Vec::new()) };
}

#[cfg(test)]
fn harden_mount_tree(path: &Path, readonly: bool) -> Result<()> {
    HARDENED_MOUNTS.with(|calls| calls.borrow_mut().push((path.to_path_buf(), readonly)));
    Ok(())
}

fn nvidia_character_major(major: i64, devices: &str) -> bool {
    let mut character_devices = false;
    for line in devices.lines() {
        match line.trim() {
            "Character devices:" => character_devices = true,
            "Block devices:" => character_devices = false,
            _ if character_devices => {
                let mut fields = line.split_whitespace();
                if fields.next().and_then(|value| value.parse::<i64>().ok()) == Some(major)
                    && matches!(
                        fields.next(),
                        Some(
                            "nvidia"
                                | "nvidiactl"
                                | "nvidia-frontend"
                                | "nvidia-uvm"
                                | "nvidia-caps"
                        )
                    )
                    && fields.next().is_none()
                {
                    return true;
                }
            }
            _ => {}
        }
    }
    false
}

fn validate_container_device(dev: &LinuxDevice, sysfs: &Path, proc_devices: &Path) -> Result<()> {
    if dev.typ() == oci::LinuxDeviceType::B {
        return Err(anyhow!(
            "raw block device {} is not permitted in hardened containers",
            dev.path().display()
        ));
    }
    if matches!(dev.typ(), oci::LinuxDeviceType::C | oci::LinuxDeviceType::U) {
        let subsystem = sysfs.join(format!(
            "dev/char/{}:{}/subsystem",
            dev.major(),
            dev.minor()
        ));
        let subsystem = match fs::canonicalize(&subsystem) {
            Ok(path) => path,
            Err(error) => {
                // NVIDIA registers some cdevs without creating sysfs device entries.
                // Trust only their kernel-assigned character majors, never OCI names.
                if error.kind() == ErrorKind::NotFound
                    && nvidia_character_major(
                        dev.major(),
                        &fs::read_to_string(proc_devices)
                            .context("read character device registrations")?,
                    )
                {
                    return Ok(());
                }
                return Err(error)
                    .with_context(|| format!("resolve device subsystem {}", subsystem.display()));
            }
        };
        if subsystem.file_name().is_some_and(|name| name == "dax") {
            return Err(anyhow!(
                "device-DAX device {} is not permitted in hardened containers",
                dev.path().display()
            ));
        }
    }
    Ok(())
}

fn validate_container_devices(
    devices: &[LinuxDevice],
    assigned_devices: &[LinuxDevice],
) -> Result<()> {
    for dev in devices {
        if dev.typ() != oci::LinuxDeviceType::B
            || !assigned_devices
                .iter()
                .any(|assigned| crate::guest_hardening::same_device(dev, assigned))
        {
            validate_container_device(dev, Path::new("/sys"), Path::new("/proc/devices"))?;
        }
    }
    Ok(())
}

pub fn init_rootfs(
    cfd_log: RawFd,
    spec: &Spec,
    cpath: &HashMap<String, String>,
    mounts: &HashMap<String, String>,
    bind_device: bool,
    guest_device_hardening: bool,
    assigned_devices: &[LinuxDevice],
) -> Result<()> {
    lazy_static::initialize(&OPTIONS);
    lazy_static::initialize(&PROPAGATION);
    lazy_static::initialize(&LINUXDEVICETYPE);

    let linux = &spec
        .linux()
        .as_ref()
        .ok_or_else(|| anyhow!("Could not get linux configuration from spec"))?;
    if guest_device_hardening {
        validate_container_devices(
            linux.devices().as_deref().unwrap_or_default(),
            assigned_devices,
        )?;
    }

    let mut flags = MsFlags::MS_REC;
    let default_propagation = String::new();
    match PROPAGATION.get(
        &linux
            .rootfs_propagation()
            .as_ref()
            .unwrap_or(&default_propagation)
            .as_str(),
    ) {
        Some(fl) => flags |= *fl,
        None => flags |= MsFlags::MS_SLAVE,
    }

    let default_mntlabel = String::new();
    let label = linux.mount_label().as_ref().unwrap_or(&default_mntlabel);

    let root = spec
        .root()
        .as_ref()
        .ok_or_else(|| anyhow!("Could not get rootfs path from spec"))
        .and_then(|r| {
            fs::canonicalize(r.path().display().to_string().as_str())
                .context("Could not canonicalize rootfs path")
        })?;

    let rootfs = (*root)
        .to_str()
        .ok_or_else(|| anyhow!("Could not convert rootfs path to string"))?;

    mount(None::<&str>, "/", None::<&str>, flags, None::<&str>)?;

    rootfs_parent_mount_private(rootfs)?;

    mount(
        Some(rootfs),
        rootfs,
        None::<&str>,
        MsFlags::MS_BIND | MsFlags::MS_REC,
        None::<&str>,
    )?;

    let mut bind_mount_dev = false;
    if guest_device_hardening {
        harden_mount_tree(Path::new(rootfs), false)?;
    }
    let default_mnts = vec![];
    for m in spec.mounts().as_ref().unwrap_or(&default_mnts) {
        let (mut flags, pgflags, data) = parse_mount(m);

        let mount_dest = &m.destination().display().to_string();
        if !mount_dest.starts_with('/') || mount_dest.contains("..") {
            return Err(anyhow!("the mount destination {} is invalid", mount_dest));
        }

        // From https://github.com/opencontainers/runtime-spec/blob/main/config.md#mounts
        // type (string, OPTIONAL) The type of the filesystem to be mounted.
        // bind may be only specified in the oci spec options -> flags update r#type
        let m = &{
            let mut mbind = m.clone();
            if is_none_mount_type(mbind.typ()) && flags & MsFlags::MS_BIND == MsFlags::MS_BIND {
                mbind.set_typ(Some("bind".to_string()));
            }
            mbind
        };

        let default_typ = String::new();
        let mount_typ = m.typ().as_ref().unwrap_or(&default_typ);
        if guest_device_hardening
            && Path::new(mount_dest) == Path::new("/dev")
            && (mount_typ != "tmpfs" || flags.contains(MsFlags::MS_BIND))
        {
            return Err(anyhow!("hardened container /dev must be a private tmpfs"));
        }
        if mount_typ == "cgroup" {
            mount_cgroups(cfd_log, m, rootfs, flags, &data, cpath, mounts)?;
        } else {
            if mount_dest.clone().as_str() == "/dev" {
                if mount_typ == "bind" {
                    bind_mount_dev = true;
                }
                flags &= !MsFlags::MS_RDONLY;
            }

            if mount_typ == "bind" {
                check_proc_mount(m)?;
            }

            // If the destination already exists and is not a directory, we bail
            // out This is to avoid mounting through a symlink or similar -- which
            // has been a "fun" attack scenario in the past.
            if mount_typ == "proc" || mount_typ == "sysfs" {
                if let Ok(meta) = fs::symlink_metadata(mount_dest) {
                    if !meta.is_dir() {
                        return Err(anyhow!(
                            "Mount point {} must be ordinary directory: got {:?}",
                            mount_dest,
                            meta.file_type()
                        ));
                    }
                }
            }

            mount_from(cfd_log, m, rootfs, flags, &data, label)?;
            // bind mount won't change mount options, we need remount to make mount options
            // effective.
            // first check that we have non-default options required before attempting a
            // remount
            if mount_typ == "bind" && !pgflags.is_empty() {
                let dest = scoped_join(rootfs, mount_dest)?
                    .to_str()
                    .ok_or_else(|| anyhow::anyhow!("Failed to convert path to string"))?
                    .to_string();
                mount(
                    None::<&str>,
                    dest.as_str(),
                    None::<&str>,
                    pgflags,
                    None::<&str>,
                )?;
            }
        }
        let private_devices = !flags.contains(MsFlags::MS_BIND)
            && ((Path::new(mount_dest) == Path::new("/dev") && mount_typ == "tmpfs")
                || (Path::new(mount_dest) == Path::new("/dev/pts") && mount_typ == "devpts"));
        if guest_device_hardening && !private_devices {
            let readonly = mount_typ == "sysfs"
                || (flags.contains(MsFlags::MS_BIND)
                    && statfs(
                        m.source()
                            .as_ref()
                            .ok_or_else(|| anyhow!("missing mount source"))?,
                    )?
                    .filesystem_type()
                        == SYSFS_MAGIC);
            harden_mount_tree(&scoped_join(rootfs, mount_dest)?, readonly)?;
        }
    }

    let olddir = scopeguard::guard(unistd::getcwd()?, |path| {
        if let Err(error) = unistd::chdir(&path) {
            log_child!(cfd_log, "restore working directory: {}", error);
        }
    });
    unistd::chdir(rootfs)?;

    // in case the /dev directory was binded mount from guest,
    // then there's no need to create devices nodes and symlinks
    // in /dev.
    let default_devs = Vec::new();
    let linux_devices = linux.devices().as_ref().unwrap_or(&default_devs);
    if !bind_mount_dev {
        default_symlinks()?;
        create_devices(linux_devices, bind_device, guest_device_hardening)?;
        ensure_ptmx()?;
    }

    unistd::chdir(&*olddir)?;
    scopeguard::ScopeGuard::into_inner(olddir);

    Ok(())
}

fn check_proc_mount(m: &Mount) -> Result<()> {
    // White list, it should be sub directories of invalid destinations
    // These entries can be bind mounted by files emulated by fuse,
    // so commands like top, free displays stats in container.
    let valid_destinations = [
        "/proc/cpuinfo",
        "/proc/diskstats",
        "/proc/meminfo",
        "/proc/stat",
        "/proc/swaps",
        "/proc/uptime",
        "/proc/loadavg",
        "/proc/net/dev",
    ];

    let mount_dest = m.destination().display().to_string();
    for i in valid_destinations.iter() {
        if mount_dest == *i {
            return Ok(());
        }
    }

    if mount_dest == PROC_PATH {
        // only allow a mount on-top of proc if it's source is "proc"
        let mount_source = m.source().as_ref().unwrap().display().to_string();

        let mut stats = MaybeUninit::<libc::statfs>::uninit();
        let statfs_ret = mount_source
            .with_nix_path(|path| unsafe { libc::statfs(path.as_ptr(), stats.as_mut_ptr()) })?;

        return match Errno::result(statfs_ret) {
            Ok(_) if unsafe { stats.assume_init().f_type } == PROC_SUPER_MAGIC => Ok(()),
            Ok(_) | Err(_) => Err(anyhow!(format!(
                "{} cannot be mounted to {} because it is not of type proc",
                mount_source, mount_dest
            ))),
        };
    }

    if mount_dest.starts_with(PROC_PATH) {
        return Err(anyhow!(format!(
            "{} cannot be mounted because it is inside /proc",
            mount_dest
        )));
    }

    Ok(())
}

fn mount_cgroups_v2(cfd_log: RawFd, m: &Mount, rootfs: &str, flags: MsFlags) -> Result<()> {
    let olddir = unistd::getcwd()?;
    unistd::chdir(rootfs)?;

    // https://github.com/opencontainers/runc/blob/09ddc63afdde16d5fb859a1d3ab010bd45f08497/libcontainer/rootfs_linux.go#L287

    let mut bm = oci::Mount::default();
    bm.set_source(Some(PathBuf::from("cgroup")));
    bm.set_typ(Some("cgroup2".to_string()));
    bm.set_destination(m.destination().clone());

    let mount_flags: MsFlags = flags;

    mount_from(cfd_log, &bm, rootfs, mount_flags, "", "")?;

    unistd::chdir(&olddir)?;

    if flags.contains(MsFlags::MS_RDONLY) {
        let dest = format!(
            "{}{}",
            rootfs,
            m.destination().display().to_string().as_str()
        );
        mount(
            Some(dest.as_str()),
            dest.as_str(),
            None::<&str>,
            flags | MsFlags::MS_BIND | MsFlags::MS_REMOUNT,
            None::<&str>,
        )?;
    }

    Ok(())
}

fn is_none_mount_type(typ: &Option<String>) -> bool {
    match typ {
        Some(t) => t == "none",
        None => true,
    }
}

fn mount_cgroups(
    cfd_log: RawFd,
    m: &Mount,
    rootfs: &str,
    flags: MsFlags,
    _data: &str,
    cpath: &HashMap<String, String>,
    mounts: &HashMap<String, String>,
) -> Result<()> {
    if cgroups::hierarchies::is_cgroup2_unified_mode() {
        return mount_cgroups_v2(cfd_log, m, rootfs, flags);
    }

    let mount_dest = m.destination().display().to_string();
    // mount tmpfs
    let mut ctm = oci::Mount::default();
    ctm.set_source(Some(PathBuf::from("tmpfs")));
    ctm.set_typ(Some("tmpfs".to_string()));
    ctm.set_destination(m.destination().clone());

    let cflags = MsFlags::MS_NOEXEC | MsFlags::MS_NOSUID | MsFlags::MS_NODEV;
    mount_from(cfd_log, &ctm, rootfs, cflags, "", "")?;
    let olddir = unistd::getcwd()?;

    unistd::chdir(rootfs)?;

    let mut srcs: HashSet<String> = HashSet::new();

    // bind mount cgroups
    for (key, mount) in mounts.iter() {
        log_child!(cfd_log, "mount cgroup subsystem {}", key);
        let source = if cpath.get(key).is_some() {
            cpath.get(key).unwrap()
        } else {
            continue;
        };

        let base = if let Some(o) = mount.rfind('/') {
            &mount[o + 1..]
        } else {
            &mount[..]
        };

        let destination = format!("{}/{}", mount_dest, base);

        if srcs.contains(source) {
            // already mounted, xxx,yyy style cgroup
            if key != base {
                let src = format!("{}/{}", mount_dest, key);
                unix::fs::symlink(destination.as_str(), &src[1..])?;
            }

            continue;
        }

        srcs.insert(source.to_string());

        log_child!(cfd_log, "mount destination: {}", destination.as_str());

        let mut bm = oci::Mount::default();
        bm.set_source(Some(PathBuf::from(source)));
        bm.set_typ(Some("bind".to_string()));
        bm.set_destination(PathBuf::from(destination.clone()));

        let mut mount_flags: MsFlags = flags | MsFlags::MS_REC | MsFlags::MS_BIND;
        if key.contains("systemd") {
            mount_flags &= !MsFlags::MS_RDONLY;
        }
        mount_from(cfd_log, &bm, rootfs, mount_flags, "", "")?;

        if key != base {
            let src = format!("{}/{}", mount_dest, key);
            unix::fs::symlink(destination.as_str(), &src[1..]).inspect_err(|e| {
                log_child!(
                    cfd_log,
                    "symlink: {} {} err: {}",
                    key,
                    destination.as_str(),
                    e.to_string()
                )
            })?;
        }
    }

    unistd::chdir(&olddir)?;

    if flags.contains(MsFlags::MS_RDONLY) {
        let dest = format!("{}{}", rootfs, mount_dest);
        mount(
            Some(dest.as_str()),
            dest.as_str(),
            None::<&str>,
            flags | MsFlags::MS_BIND | MsFlags::MS_REMOUNT,
            None::<&str>,
        )?;
    }

    Ok(())
}

#[cfg(not(test))]
fn pivot_root<P1: ?Sized + NixPath, P2: ?Sized + NixPath>(
    new_root: &P1,
    put_old: &P2,
) -> anyhow::Result<(), nix::Error> {
    unistd::pivot_root(new_root, put_old)
}

#[cfg(test)]
fn pivot_root<P1: ?Sized + NixPath, P2: ?Sized + NixPath>(
    _new_root: &P1,
    _put_old: &P2,
) -> anyhow::Result<(), nix::Error> {
    Ok(())
}

pub fn pivot_rootfs<P: ?Sized + NixPath + std::fmt::Debug>(path: &P) -> Result<()> {
    let oldroot = fcntl::open("/", OFlag::O_DIRECTORY | OFlag::O_RDONLY, Mode::empty())?;
    let newroot = fcntl::open(path, OFlag::O_DIRECTORY | OFlag::O_RDONLY, Mode::empty())?;
    // OwnedFd will close automatically when they go out of scope

    // Change to the new root so that the pivot_root actually acts on it.
    unistd::fchdir(&newroot)?;
    pivot_root(".", ".").context(format!("failed to pivot_root on {path:?}"))?;

    // Currently our "." is oldroot (according to the current kernel code).
    // However, purely for safety, we will fchdir(oldroot) since there isn't
    // really any guarantee from the kernel what /proc/self/cwd will be after a
    // pivot_root(2).
    unistd::fchdir(&oldroot)?;

    // Make oldroot rslave to make sure our unmounts don't propagate to the
    // host. We don't use rprivate because this is known to cause issues due
    // to races where we still have a reference to a mount while a process in
    // the host namespace are trying to operate on something they think has no
    // mounts (devicemapper in particular).
    mount(
        Some("none"),
        ".",
        Some(""),
        MsFlags::MS_SLAVE | MsFlags::MS_REC,
        Some(""),
    )?;

    // Preform the unmount. MNT_DETACH allows us to unmount /proc/self/cwd.
    umount2(".", MntFlags::MNT_DETACH).context("failed to do umount2")?;

    // Switch back to our shiny new root.
    unistd::chdir("/")?;
    stat::umask(Mode::from_bits_truncate(0o022));
    Ok(())
}

fn rootfs_parent_mount_private(path: &str) -> Result<()> {
    let mount_infos = parse_mount_table(MOUNTINFO_PATH)?;
    let mut max_len = 0;
    let mut mount_point = String::from("");
    let mut options = String::from("");
    for i in mount_infos {
        if path.starts_with(&i.mount_point) && i.mount_point.len() > max_len {
            max_len = i.mount_point.len();
            mount_point = i.mount_point;
            options = i.optional;
        }
    }

    if options.contains("shared:") {
        mount(
            None::<&str>,
            mount_point.as_str(),
            None::<&str>,
            MsFlags::MS_PRIVATE,
            None::<&str>,
        )?;
    }

    Ok(())
}

// Parse /proc/self/mountinfo because comparing Dev and ino does not work from
// bind mounts
pub fn parse_mount_table(mountinfo_path: &str) -> Result<Vec<Info>> {
    let file = File::open(mountinfo_path)?;
    let reader = BufReader::new(file);
    let mut infos = Vec::new();

    for line in reader.lines() {
        let line = line?;

        //Example mountinfo format:
        // id
        // |  / parent
        // |  |   / major:minor
        // |  |   |   / root
        // |  |   |   |  / mount_point
        // |  |   |   |  |        / opts
        // |  |   |   |  |        |                           / optional
        // |  |   |   |  |        |                           |          / fstype
        // |  |   |   |  |        |                           |          |     / source
        // |  |   |   |  |        |                           |          |     |      / vfs_opts
        // 22 96 0:21 / /sys rw,nosuid,nodev,noexec,relatime shared:2 - sysfs sysfs rw,seclabel

        let (_id, _parent, _major, _minor, _root, mount_point, _opts, optional) = scan_fmt!(
            &line,
            MOUNTINFO_FORMAT,
            i32,
            i32,
            i32,
            i32,
            String,
            String,
            String,
            String
        )
        .map_err(|_| anyhow!(ERR_FAILED_PARSE_MOUNTINFO))?;

        let fields: Vec<&str> = line.split(" - ").collect();
        if fields.len() == 2 {
            let final_fields: Vec<&str> = fields[1].split_whitespace().collect();

            if final_fields.len() != 3 {
                return Err(anyhow!(ERR_FAILED_PARSE_MOUNTINFO_FINAL_FIELDS));
            }
            let fstype = final_fields[0].to_string();

            let mut optional_new = String::new();
            if optional != "-" {
                optional_new = optional;
            }

            let info = Info {
                mount_point,
                optional: optional_new,
                fstype,
            };

            infos.push(info);
        } else {
            return Err(anyhow!(ERR_FAILED_PARSE_MOUNTINFO));
        }
    }

    Ok(infos)
}

#[inline(always)]
#[cfg(not(test))]
fn chroot<P: ?Sized + NixPath>(path: &P) -> Result<(), nix::Error> {
    unistd::chroot(path)
}

#[inline(always)]
#[cfg(test)]
fn chroot<P: ?Sized + NixPath>(_path: &P) -> Result<(), nix::Error> {
    Ok(())
}

pub fn ms_move_root(rootfs: &str) -> Result<bool> {
    unistd::chdir(rootfs)?;
    let mount_infos = parse_mount_table(MOUNTINFO_PATH)?;

    let root_path = Path::new(rootfs);
    let abs_root_buf = root_path.absolutize()?;
    let abs_root = abs_root_buf
        .to_str()
        .ok_or_else(|| anyhow!("failed to parse {} to absolute path", rootfs))?;

    for info in mount_infos.iter() {
        let mount_point = Path::new(&info.mount_point);
        let abs_mount_buf = mount_point.absolutize()?;
        let abs_mount_point = abs_mount_buf
            .to_str()
            .ok_or_else(|| anyhow!("failed to parse {} to absolute path", info.mount_point))?;
        let abs_mount_point_string = String::from(abs_mount_point);

        // Umount every syfs and proc file systems, except those under the container rootfs
        if (info.fstype != "proc" && info.fstype != "sysfs")
            || abs_mount_point_string.starts_with(abs_root)
        {
            continue;
        }

        // Be sure umount events are not propagated to the host.
        mount(
            None::<&str>,
            abs_mount_point,
            None::<&str>,
            MsFlags::MS_SLAVE | MsFlags::MS_REC,
            None::<&str>,
        )?;
        umount2(abs_mount_point, MntFlags::MNT_DETACH).or_else(|e| {
            if e.ne(&nix::Error::EINVAL) && e.ne(&nix::Error::EPERM) {
                return Err(anyhow!(e));
            }

            // If we have not privileges for umounting (e.g. rootless), then
            // cover the path.
            mount(
                Some("tmpfs"),
                abs_mount_point,
                Some("tmpfs"),
                MsFlags::empty(),
                None::<&str>,
            )?;

            Ok(())
        })?;
    }

    mount(
        Some(abs_root),
        "/",
        None::<&str>,
        MsFlags::MS_MOVE,
        None::<&str>,
    )?;
    chroot(".")?;
    unistd::chdir("/")?;

    Ok(true)
}

fn parse_mount(m: &Mount) -> (MsFlags, MsFlags, String) {
    let mut flags = MsFlags::empty();
    let mut pgflags = MsFlags::empty();
    let mut data = Vec::new();

    let default_options = Vec::new();
    let mount_options = m.options().as_ref().unwrap_or(&default_options);
    for o in mount_options {
        if let Some(v) = OPTIONS.get(o.as_str()) {
            let (clear, fl) = *v;
            if clear {
                flags &= !fl;
            } else {
                flags |= fl;
            }
        } else if let Some(fl) = PROPAGATION.get(o.as_str()) {
            pgflags |= *fl;
        } else {
            data.push(o.clone());
        }
    }

    (flags, pgflags, data.join(","))
}

fn mount_from(
    cfd_log: RawFd,
    m: &Mount,
    rootfs: &str,
    flags: MsFlags,
    data: &str,
    label: &str,
) -> Result<()> {
    let mut d = String::from(data);
    let mount_dest = m.destination().display().to_string();
    let mount_typ = m.typ().as_ref().unwrap();
    let dest = scoped_join(rootfs, mount_dest)?
        .to_str()
        .ok_or_else(|| anyhow::anyhow!("Failed to convert path to string"))?
        .to_string();

    let mount_source = m.source().as_ref().unwrap().display().to_string();
    let src = if mount_typ == "bind" {
        let src = fs::canonicalize(&mount_source)?;
        let dir = if src.is_dir() {
            Path::new(&dest)
        } else {
            Path::new(&dest).parent().unwrap()
        };

        fs::create_dir_all(dir).inspect_err(|e| {
            log_child!(
                cfd_log,
                "create dir {}: {}",
                dir.to_str().unwrap(),
                e.to_string()
            )
        })?;

        // make sure file exists so we can bind over it
        if !src.is_dir() {
            let _ = OpenOptions::new()
                .create(true)
                .truncate(true)
                .write(true)
                .open(&dest)
                .map_err(|e| {
                    log_child!(
                        cfd_log,
                        "open/create dest error. {}: {:?}",
                        dest.as_str(),
                        e
                    );
                    e
                })?;
        }
        src.to_str().unwrap().to_string()
    } else {
        let _ = fs::create_dir_all(&dest);
        if mount_typ == "cgroup2" {
            "cgroup2".to_string()
        } else {
            mount_source.to_string()
        }
    };

    let _ = stat::stat(dest.as_str())
        .inspect_err(|e| log_child!(cfd_log, "dest stat error. {}: {:?}", dest.as_str(), e))?;

    // Set the SELinux context for the mounts
    let mut use_xattr = false;
    if !label.is_empty() {
        if selinux::is_enabled()? {
            let device = m
                .source()
                .as_ref()
                .unwrap()
                .file_name()
                .ok_or_else(|| anyhow!("invalid device source path: {}", mount_source))?
                .to_str()
                .ok_or_else(|| anyhow!("failed to convert device source path: {}", mount_source))?;

            match device {
                // SELinux does not support labeling of /proc or /sys
                "proc" | "sysfs" => (),
                // SELinux does not support mount labeling against /dev/mqueue,
                // so we use setxattr instead
                "mqueue" => {
                    use_xattr = true;
                }
                _ => {
                    log_child!(cfd_log, "add SELinux mount label to {}", dest.as_str());
                    selinux::add_mount_label(&mut d, label);
                }
            }
        } else {
            log_child!(
                cfd_log,
                "SELinux label for the mount is provided but SELinux is not enabled on the running kernel"
            );
        }
    }

    mount(
        Some(src.as_str()),
        dest.as_str(),
        Some(mount_typ.as_str()),
        flags,
        Some(d.as_str()).filter(|s| !s.is_empty()),
    )
    .inspect_err(|e| log_child!(cfd_log, "mount error: {:?}", e))?;

    if !label.is_empty() && selinux::is_enabled()? && use_xattr {
        xattr::set(dest.as_str(), "security.selinux", label.as_bytes())?;
    }

    if flags.contains(MsFlags::MS_BIND)
        && flags.intersects(
            !(MsFlags::MS_REC
                | MsFlags::MS_REMOUNT
                | MsFlags::MS_BIND
                | MsFlags::MS_PRIVATE
                | MsFlags::MS_SHARED
                | MsFlags::MS_SLAVE),
        )
    {
        mount(
            Some(dest.as_str()),
            dest.as_str(),
            None::<&str>,
            flags | MsFlags::MS_REMOUNT,
            None::<&str>,
        )
        .inspect_err(|e| log_child!(cfd_log, "remout {}: {:?}", dest.as_str(), e))?;
    }
    Ok(())
}

static SYMLINKS: &[(&str, &str)] = &[
    ("/proc/self/fd", "dev/fd"),
    ("/proc/self/fd/0", "dev/stdin"),
    ("/proc/self/fd/1", "dev/stdout"),
    ("/proc/self/fd/2", "dev/stderr"),
];

fn default_symlinks() -> Result<()> {
    if Path::new("/proc/kcore").exists() {
        unix::fs::symlink("/proc/kcore", "dev/kcore")?;
    }
    for &(src, dst) in SYMLINKS {
        unix::fs::symlink(src, dst)?;
    }
    Ok(())
}

fn dev_rel_path(path: &PathBuf) -> Option<&Path> {
    if !path.starts_with("/dev")
        || path == Path::new("/dev")
        || path.components().any(|c| c == Component::ParentDir)
    {
        return None;
    }
    path.strip_prefix("/").ok()
}

fn create_devices(devices: &[LinuxDevice], bind: bool, hardened: bool) -> Result<()> {
    let op: fn(&LinuxDevice, &Path) -> Result<()> = match (bind, hardened) {
        (true, true) => bind_dev_hardened,
        (true, false) => bind_dev,
        (false, _) => mknod_dev,
    };
    let old = stat::umask(Mode::from_bits_truncate(0o000));
    defer! {
        stat::umask(old);
    }
    for dev in DEFAULT_DEVICES.iter() {
        let dev_path = dev.path().display().to_string();
        let path = Path::new(&dev_path[1..]);
        op(dev, path).context(format!("Creating container device {dev:?}"))?;
    }
    for dev in devices {
        let dev_path = &dev.path();
        let path = dev_rel_path(dev_path).ok_or_else(|| {
            let msg = format!(
                "{} is not a valid device path",
                dev.path().display().to_string().as_str()
            );
            anyhow!(msg)
        })?;
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir).context(format!("Creating container device {dev:?}"))?;
        }
        op(dev, path).context(format!("Creating container device {dev:?}"))?;
    }
    Ok(())
}

fn ensure_ptmx() -> Result<()> {
    let _ = fs::remove_file("dev/ptmx");
    unix::fs::symlink("pts/ptmx", "dev/ptmx")?;
    Ok(())
}

lazy_static! {
    static ref LINUXDEVICETYPE: HashMap<&'static str, SFlag> = {
        let mut m = HashMap::new();
        m.insert("c", SFlag::S_IFCHR);
        m.insert("b", SFlag::S_IFBLK);
        m.insert("p", SFlag::S_IFIFO);
        m
    };
}

fn permissions_from_path(path: &Path) -> Result<u32> {
    match fs::metadata(path) {
        Ok(metadata) => Ok(metadata.permissions().mode()),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(0),
        Err(e) => Err(e.into()),
    }
}

fn mknod_dev(dev: &LinuxDevice, relpath: &Path) -> Result<()> {
    let f = match LINUXDEVICETYPE.get(dev.typ().as_str()) {
        Some(v) => v,
        None => return Err(anyhow!("invalid spec".to_string())),
    };

    let file_mode = match dev.file_mode().unwrap_or(0) {
        0 => permissions_from_path(Path::new(dev.path()))?,
        x => x,
    };

    stat::mknod(
        relpath,
        *f,
        Mode::from_bits_truncate(file_mode),
        nix::sys::stat::makedev(dev.major() as u64, dev.minor() as u64),
    )?;

    unistd::chown(
        relpath,
        Some(Uid::from_raw(dev.uid().unwrap_or(0) as uid_t)),
        Some(Gid::from_raw(dev.gid().unwrap_or(0) as uid_t)),
    )?;

    Ok(())
}

fn bind_dev(dev: &LinuxDevice, relpath: &Path) -> Result<()> {
    let fd = fcntl::open(
        relpath,
        OFlag::O_RDWR | OFlag::O_CREAT,
        Mode::from_bits_truncate(0o644),
    )?;

    unistd::close(fd)?;

    mount(
        Some(dev.path()),
        relpath,
        None::<&str>,
        MsFlags::MS_BIND,
        None::<&str>,
    )?;
    Ok(())
}

fn bind_dev_hardened(dev: &LinuxDevice, relpath: &Path) -> Result<()> {
    // musl includes O_PATH in O_ACCMODE, which std OpenOptions masks out.
    let source = File::from(fcntl::open(
        dev.path(),
        OFlag::O_PATH | OFlag::O_CLOEXEC,
        Mode::empty(),
    )?);
    let metadata = source.metadata()?;
    let typ = metadata.file_type();
    let matches_type = match dev.typ() {
        oci::LinuxDeviceType::B => typ.is_block_device(),
        oci::LinuxDeviceType::C | oci::LinuxDeviceType::U => typ.is_char_device(),
        _ => false,
    };
    if !matches_type
        || stat::major(metadata.rdev()) != dev.major() as u64
        || stat::minor(metadata.rdev()) != dev.minor() as u64
    {
        return Err(anyhow!(
            "device bind source {} does not match its validated identity",
            dev.path().display()
        ));
    }
    File::create(relpath)?;
    mount(
        Some(format!("/proc/self/fd/{}", source.as_raw_fd()).as_str()),
        relpath,
        None::<&str>,
        MsFlags::MS_BIND,
        None::<&str>,
    )?;
    Ok(())
}

pub fn finish_rootfs(
    cfd_log: RawFd,
    spec: &Spec,
    process: &Process,
    selinux_enabled: bool,
    guest_device_hardening: bool,
) -> Result<()> {
    let olddir = unistd::getcwd()?;
    log_child!(cfd_log, "old cwd: {}", olddir.to_str().unwrap());
    unistd::chdir("/")?;

    let process_cwd = process.cwd().display().to_string();
    if !process_cwd.is_empty() {
        // Although the process.cwd string can be unclean/malicious (../../dev, etc),
        // we are running on our own mount namespace and we just chrooted into the
        // container's root. It's safe to create CWD from there.
        log_child!(cfd_log, "Creating CWD {}", process_cwd.as_str());
        // Unconditionally try to create CWD, create_dir_all will not fail if
        // it already exists.
        fs::create_dir_all(process_cwd.as_str())?;
    }

    if spec.linux().is_some() {
        let linux = spec.linux().as_ref().unwrap();
        let linux_masked_paths = linux.masked_paths().clone().unwrap_or_default();
        let mount_label = linux.mount_label().clone().unwrap_or_default();
        mask_paths(&linux_masked_paths, &mount_label, selinux_enabled)?;
        let ro_paths = vec![];
        let linux_readonly_paths = linux.readonly_paths().as_ref().unwrap_or(&ro_paths);
        for path in linux_readonly_paths.iter() {
            readonly_path(path, guest_device_hardening)?;
        }
    }
    let default_mnts = vec![];
    let spec_mounts = spec.mounts().as_ref().unwrap_or(&default_mnts);
    for m in spec_mounts.iter() {
        let mount_dest = m.destination().display().to_string();
        if &mount_dest == "/dev" {
            let (flags, _, _) = parse_mount(m);
            if flags.contains(MsFlags::MS_RDONLY) {
                mount(
                    Some("/dev"),
                    "/dev",
                    None::<&str>,
                    flags | MsFlags::MS_REMOUNT,
                    None::<&str>,
                )?;
            }
        }
    }

    if spec.root().as_ref().unwrap().readonly().unwrap_or_default() {
        let flags = MsFlags::MS_BIND | MsFlags::MS_RDONLY | MsFlags::MS_NODEV | MsFlags::MS_REMOUNT;

        mount(Some("/"), "/", None::<&str>, flags, None::<&str>)?;
    }
    stat::umask(Mode::from_bits_truncate(0o022));
    unistd::chdir(&olddir)?;

    Ok(())
}

// Masks each path in maskedPaths.
//
// A file is masked by a bind mount of /dev/null over it.
//
// A directory is masked by an empty read-only tmpfs over it. Only the
// first directory gets a new tmpfs. Every later directory is a bind mount
// of that first tmpfs. All of them share one superblock, so all are
// read-only and have the same SELinux label. runc and crun do the same.
fn mask_paths(paths: &[String], label: &str, selinux_enabled: bool) -> Result<()> {
    let mut tmpfs_data = String::from("nr_blocks=1,nr_inodes=1");
    if selinux_enabled && !label.is_empty() {
        selinux::add_mount_label(&mut tmpfs_data, label);
    }
    let mut shared_tmpfs = None;
    for path in paths {
        mask_path(path, &tmpfs_data, &mut shared_tmpfs)?;
    }
    Ok(())
}

fn mask_path(path: &str, tmpfs_data: &str, shared_tmpfs: &mut Option<OwnedFd>) -> Result<()> {
    check_paths(path)?;

    let is_dir = match fs::metadata(path) {
        Ok(meta) => meta.is_dir(),
        // Nothing to mask.
        Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {
            return Ok(())
        }
        Err(e) => return Err(e).context(format!("stat masked path {}", path)),
    };
    if !is_dir {
        return mount(
            Some("/dev/null"),
            path,
            None::<&str>,
            MsFlags::MS_BIND,
            None::<&str>,
        )
        .context(format!("mask {} with /dev/null", path));
    }
    match shared_tmpfs {
        Some(fd) => {
            // Bind from the descriptor, not from the path the tmpfs was
            // mounted on: a later entry in maskedPaths may have masked a
            // parent of that path.
            let src = format!("/proc/self/fd/{}", fd.as_raw_fd());
            mount(
                Some(src.as_str()),
                path,
                None::<&str>,
                MsFlags::MS_BIND,
                None::<&str>,
            )
            .context(format!("mask {} with the shared tmpfs", path))?;
        }
        None => {
            mount(
                Some("tmpfs"),
                path,
                Some("tmpfs"),
                MsFlags::MS_RDONLY,
                Some(tmpfs_data),
            )
            .context(format!("mask {} with a tmpfs", path))?;
            let fd = fcntl::open(
                path,
                OFlag::O_PATH | OFlag::O_DIRECTORY | OFlag::O_CLOEXEC,
                Mode::empty(),
            )
            .context(format!("open the tmpfs on {}", path))?;
            *shared_tmpfs = Some(fd);
        }
    }
    Ok(())
}

fn readonly_path(path: &str, guest_device_hardening: bool) -> Result<()> {
    check_paths(path)?;

    if let Err(e) = mount(
        Some(&path[1..]),
        path,
        None::<&str>,
        MsFlags::MS_BIND | MsFlags::MS_REC,
        None::<&str>,
    ) {
        match e {
            nix::Error::ENOENT => return Ok(()),
            _ => return Err(e.into()),
        };
    }

    if guest_device_hardening {
        return harden_mount_tree(Path::new(path), true);
    }

    mount(
        Some(&path[1..]),
        &path[1..],
        None::<&str>,
        MsFlags::MS_BIND | MsFlags::MS_REC | MsFlags::MS_RDONLY | MsFlags::MS_REMOUNT,
        None::<&str>,
    )?;

    Ok(())
}

fn check_paths(path: &str) -> Result<()> {
    if !path.starts_with('/') || path.contains("..") {
        return Err(anyhow!(
            "Cannot mount {} (path does not start with '/' or contains '..').",
            path
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn raw_block_requires_an_exact_resolved_assignment() {
        let mut dev = oci::LinuxDeviceBuilder::default()
            .path("/dev/workload")
            .typ(oci::LinuxDeviceType::B)
            .major(8i64)
            .minor(16i64)
            .build()
            .unwrap();
        let assigned = vec![dev.clone()];
        assert!(validate_container_devices(&[dev.clone()], &[]).is_err());
        validate_container_devices(&[dev.clone()], &assigned).unwrap();
        dev.set_path("/dev/alias".into());
        assert!(validate_container_devices(&[dev.clone()], &assigned).is_err());
        dev.set_path("/dev/workload".into());
        dev.set_minor(17);
        assert!(validate_container_devices(&[dev], &assigned).is_err());
    }

    #[test]
    fn hardened_device_bind_pins_and_checks_the_actual_source() {
        let root = tempfile::tempdir().unwrap();
        let target = root.path().join("target");
        let mut dev = oci::LinuxDeviceBuilder::default()
            .path("/dev/null")
            .typ(oci::LinuxDeviceType::C)
            .major(1i64)
            .minor(3i64)
            .build()
            .unwrap();
        bind_dev_hardened(&dev, &target).unwrap();
        let mut tty = dev.clone();
        tty.set_path("/dev/tty".into());
        tty.set_major(5);
        tty.set_minor(0);
        bind_dev_hardened(&tty, &target).unwrap();
        dev.set_typ(oci::LinuxDeviceType::B);
        assert!(bind_dev_hardened(&dev, &target)
            .unwrap_err()
            .to_string()
            .contains("validated identity"));
        dev.set_typ(oci::LinuxDeviceType::C);
        dev.set_minor(5);
        assert!(bind_dev_hardened(&dev, &target).is_err());
        dev.set_path(target.clone());
        assert!(bind_dev_hardened(&dev, &target).is_err());
    }
    use std::fs::create_dir;
    use std::fs::create_dir_all;
    use std::fs::remove_dir_all;
    use std::fs::remove_file;
    use std::io;
    use std::os::unix::io::AsRawFd;
    use tempfile::tempdir;
    use test_utils::assert_result;
    use test_utils::skip_if_not_root;

    fn isolate_mounts() {
        nix::sched::unshare(nix::sched::CloneFlags::CLONE_NEWNS).unwrap();
        nix::mount::mount(
            None::<&str>,
            "/",
            None::<&str>,
            MsFlags::MS_REC | MsFlags::MS_PRIVATE,
            None::<&str>,
        )
        .unwrap();
    }

    #[test]
    fn raw_device_restrictions_use_identity_not_name() {
        let sysfs = tempdir().unwrap();
        let proc_devices = sysfs.path().join("devices");
        fs::write(&proc_devices, "Character devices:\n").unwrap();
        let mut dev = oci::LinuxDeviceBuilder::default()
            .path("/dev/innocent")
            .typ(oci::LinuxDeviceType::B)
            .major(259)
            .minor(1)
            .build()
            .unwrap();
        assert!(validate_container_device(&dev, sysfs.path(), &proc_devices)
            .unwrap_err()
            .to_string()
            .contains("raw block"));
        let subsystem = sysfs.path().join("dev/char/259:1/subsystem");
        create_dir_all(subsystem.parent().unwrap()).unwrap();
        let dax = sysfs.path().join("class/dax");
        let drm = sysfs.path().join("class/drm");
        create_dir_all(&dax).unwrap();
        create_dir_all(&drm).unwrap();
        for typ in [oci::LinuxDeviceType::C, oci::LinuxDeviceType::U] {
            dev.set_typ(typ);
            assert!(validate_container_device(&dev, sysfs.path(), &proc_devices)
                .unwrap_err()
                .to_string()
                .contains("resolve device subsystem"));
            unix::fs::symlink(&dax, &subsystem).unwrap();
            assert!(validate_container_device(&dev, sysfs.path(), &proc_devices)
                .unwrap_err()
                .to_string()
                .contains("device-DAX"));
            remove_file(&subsystem).unwrap();
            unix::fs::symlink(&drm, &subsystem).unwrap();
            validate_container_device(&dev, sysfs.path(), &proc_devices).unwrap();
            remove_file(&subsystem).unwrap();
        }
        dev.set_typ(oci::LinuxDeviceType::P);
        validate_container_device(&dev, sysfs.path(), &proc_devices).unwrap();
    }

    #[test]
    fn nvidia_devices_without_sysfs_use_registered_character_identity() {
        let sysfs = tempdir().unwrap();
        let proc_devices = sysfs.path().join("devices");
        let mut dev = oci::LinuxDeviceBuilder::default()
            .path("/dev/not-a-trusted-name")
            .typ(oci::LinuxDeviceType::C)
            .major(239)
            .minor(0)
            .build()
            .unwrap();
        for driver in [
            "nvidia",
            "nvidiactl",
            "nvidia-frontend",
            "nvidia-uvm",
            "nvidia-caps",
        ] {
            fs::write(
                &proc_devices,
                format!("Character devices:\n239 {driver}\n\nBlock devices:\n"),
            )
            .unwrap();
            for minor in [0, 1, 255] {
                dev.set_minor(minor);
                validate_container_device(&dev, sysfs.path(), &proc_devices).unwrap();
            }
        }
        for registrations in [
            "Character devices:\n240 nvidia-uvm\n",
            "Character devices:\n239 dax\n",
            "Character devices:\n239 nvidia-uvm-other\n",
            "Character devices:\n\nBlock devices:\n239 nvidia-uvm\n",
        ] {
            fs::write(&proc_devices, registrations).unwrap();
            dev.set_path("/dev/nvidia-uvm".into());
            assert!(validate_container_device(&dev, sysfs.path(), &proc_devices).is_err());
        }
        fs::write(&proc_devices, "Character devices:\n239 nvidia-uvm\n").unwrap();
        let subsystem = sysfs.path().join("dev/char/239:255/subsystem");
        create_dir_all(&subsystem).unwrap();
        fs::remove_dir(&subsystem).unwrap();
        let dax = sysfs.path().join("dax");
        create_dir(&dax).unwrap();
        unix::fs::symlink(&dax, &subsystem).unwrap();
        assert!(validate_container_device(&dev, sysfs.path(), &proc_devices)
            .unwrap_err()
            .to_string()
            .contains("device-DAX"));
        fs::remove_file(&proc_devices).unwrap();
        remove_file(&subsystem).unwrap();
        assert!(validate_container_device(&dev, sysfs.path(), &proc_devices)
            .unwrap_err()
            .to_string()
            .contains("registrations"));
    }

    #[test]
    #[serial(chdir)]
    fn raw_devices_are_legacy_only() {
        let root = tempdir().unwrap();
        create_dir(root.path().join("dev")).unwrap();
        let mut spec = oci::Spec::default();
        spec.set_root(Some(
            oci::RootBuilder::default()
                .path(root.path())
                .build()
                .unwrap(),
        ));
        let mut linux = oci::Linux::default();
        linux.set_devices(Some(vec![
            oci::LinuxDeviceBuilder::default()
                .path("/dev/xda")
                .typ(oci::LinuxDeviceType::B)
                .major(259)
                .minor(1)
                .build()
                .unwrap(),
            oci::LinuxDeviceBuilder::default()
                .path("/dev/dax-alias")
                .typ(oci::LinuxDeviceType::C)
                .major(259)
                .minor(2)
                .build()
                .unwrap(),
        ]));
        spec.set_linux(Some(linux));
        let run = |enabled| {
            init_rootfs(
                std::io::stdout().as_raw_fd(),
                &spec,
                &HashMap::new(),
                &HashMap::new(),
                true,
                enabled,
                &[],
            )
        };
        assert!(run(true).unwrap_err().to_string().contains("raw block"));
        run(false).unwrap();
        assert!(root.path().join("dev/xda").exists());
        assert!(root.path().join("dev/dax-alias").exists());
    }

    #[test]
    fn kernel_enforces_recursive_nodev_without_clearing_flags() {
        skip_if_not_root!();
        if crate::run_in_fresh_process(
            "mount::tests::kernel_enforces_recursive_nodev_without_clearing_flags",
        ) {
            return;
        }
        isolate_mounts();
        let root = tempdir().unwrap();
        nix::mount::mount(
            Some("tmpfs"),
            root.path(),
            Some("tmpfs"),
            MsFlags::MS_NOSUID | MsFlags::MS_NOEXEC,
            None::<&str>,
        )
        .unwrap();
        let nested = root.path().join("nested");
        create_dir(&nested).unwrap();
        nix::mount::mount(
            Some("tmpfs"),
            &nested,
            Some("tmpfs"),
            MsFlags::empty(),
            None::<&str>,
        )
        .unwrap();
        for dir in [root.path(), nested.as_path()] {
            let node = dir.join("null-alias");
            stat::mknod(
                &node,
                SFlag::S_IFCHR,
                Mode::S_IRUSR | Mode::S_IWUSR,
                stat::makedev(1, 3),
            )
            .unwrap();
            OpenOptions::new().write(true).open(node).unwrap();
        }
        nix::mount::mount(
            None::<&str>,
            &nested,
            None::<&str>,
            MsFlags::MS_REMOUNT | MsFlags::MS_RDONLY,
            None::<&str>,
        )
        .unwrap();
        apply_mount_tree_attributes(root.path(), false).unwrap();
        use nix::sys::statvfs::{statvfs, FsFlags};
        for dir in [root.path(), nested.as_path()] {
            assert!(statvfs(dir).unwrap().flags().contains(FsFlags::ST_NODEV));
            let err = OpenOptions::new()
                .write(true)
                .open(dir.join("null-alias"))
                .unwrap_err();
            assert_eq!(err.raw_os_error(), Some(libc::EACCES));
        }
        assert!(statvfs(root.path())
            .unwrap()
            .flags()
            .contains(FsFlags::ST_NOSUID | FsFlags::ST_NOEXEC));
        assert!(statvfs(&nested)
            .unwrap()
            .flags()
            .contains(FsFlags::ST_RDONLY));
        nix::mount::umount2(&nested, MntFlags::MNT_DETACH).unwrap();
        nix::mount::umount2(root.path(), MntFlags::MNT_DETACH).unwrap();
        assert!(apply_mount_tree_attributes(&root.path().join("missing"), false).is_err());
    }

    #[test]
    fn kernel_keeps_sysfs_readonly_and_private_devices_usable() {
        skip_if_not_root!();
        if crate::run_in_fresh_process(
            "mount::tests::kernel_keeps_sysfs_readonly_and_private_devices_usable",
        ) {
            return;
        }
        isolate_mounts();
        let root = tempdir().unwrap();
        nix::mount::mount(
            Some("tmpfs"),
            root.path(),
            Some("tmpfs"),
            MsFlags::empty(),
            None::<&str>,
        )
        .unwrap();
        apply_mount_tree_attributes(root.path(), false).unwrap();
        let sys = root.path().join("sys");
        let dev = root.path().join("dev");
        create_dir(&sys).unwrap();
        create_dir(&dev).unwrap();
        nix::mount::mount(
            Some("/sys"),
            &sys,
            None::<&str>,
            MsFlags::MS_BIND | MsFlags::MS_REC,
            None::<&str>,
        )
        .unwrap();
        apply_mount_tree_attributes(&sys, true).unwrap();
        use nix::sys::statvfs::{statvfs, FsFlags};
        assert!(statvfs(&sys)
            .unwrap()
            .flags()
            .contains(FsFlags::ST_NODEV | FsFlags::ST_RDONLY));
        nix::mount::mount(
            Some("tmpfs"),
            &dev,
            Some("tmpfs"),
            MsFlags::MS_NOSUID,
            None::<&str>,
        )
        .unwrap();
        let node = dev.join("null");
        stat::mknod(
            &node,
            SFlag::S_IFCHR,
            Mode::S_IRUSR | Mode::S_IWUSR,
            stat::makedev(1, 3),
        )
        .unwrap();
        OpenOptions::new().write(true).open(node).unwrap();
        let pts = dev.join("pts");
        create_dir(&pts).unwrap();
        nix::mount::mount(
            Some("devpts"),
            &pts,
            Some("devpts"),
            MsFlags::MS_NOSUID,
            Some("newinstance"),
        )
        .unwrap();
        assert!(!statvfs(&pts).unwrap().flags().contains(FsFlags::ST_NODEV));
        nix::mount::umount2(&pts, MntFlags::MNT_DETACH).unwrap();
        nix::mount::umount2(&dev, MntFlags::MNT_DETACH).unwrap();
        nix::mount::umount2(&sys, MntFlags::MNT_DETACH).unwrap();
        nix::mount::umount2(root.path(), MntFlags::MNT_DETACH).unwrap();
    }

    #[test]
    fn kernel_hardens_nested_sysfs_in_recursive_bind() {
        skip_if_not_root!();
        if crate::run_in_fresh_process(
            "mount::tests::kernel_hardens_nested_sysfs_in_recursive_bind",
        ) {
            return;
        }
        isolate_mounts();
        let source = tempdir().unwrap();
        let target = tempdir().unwrap();
        nix::mount::mount(
            Some("tmpfs"),
            source.path(),
            Some("tmpfs"),
            MsFlags::empty(),
            None::<&str>,
        )
        .unwrap();
        let sys = source.path().join("nested sysfs");
        create_dir(&sys).unwrap();
        nix::mount::mount(
            Some("sysfs"),
            &sys,
            Some("sysfs"),
            MsFlags::empty(),
            None::<&str>,
        )
        .unwrap();
        nix::mount::mount(
            Some(source.path()),
            target.path(),
            None::<&str>,
            MsFlags::MS_BIND | MsFlags::MS_REC,
            None::<&str>,
        )
        .unwrap();
        apply_mount_tree_attributes(target.path(), false).unwrap();
        harden_sysfs_descendants(target.path()).unwrap();
        use nix::sys::statvfs::{statvfs, FsFlags};
        assert!(!statvfs(target.path())
            .unwrap()
            .flags()
            .contains(FsFlags::ST_RDONLY));
        assert!(statvfs(&target.path().join("nested sysfs"))
            .unwrap()
            .flags()
            .contains(FsFlags::ST_RDONLY | FsFlags::ST_NODEV));
        assert!(!statvfs(&sys).unwrap().flags().contains(FsFlags::ST_RDONLY));
        nix::mount::umount2(target.path(), MntFlags::MNT_DETACH).unwrap();
        nix::mount::umount2(&sys, MntFlags::MNT_DETACH).unwrap();
        nix::mount::umount2(source.path(), MntFlags::MNT_DETACH).unwrap();
    }

    #[test]
    fn kernel_readonly_attributes_preserve_device_restrictions() {
        skip_if_not_root!();
        if crate::run_in_fresh_process(
            "mount::tests::kernel_readonly_attributes_preserve_device_restrictions",
        ) {
            return;
        }
        isolate_mounts();
        let root = tempdir().unwrap();
        nix::mount::mount(
            Some("tmpfs"),
            root.path(),
            Some("tmpfs"),
            MsFlags::MS_NODEV | MsFlags::MS_NOSUID | MsFlags::MS_NOEXEC,
            None::<&str>,
        )
        .unwrap();
        let node = root.path().join("null");
        stat::mknod(
            &node,
            SFlag::S_IFCHR,
            Mode::S_IRUSR | Mode::S_IWUSR,
            stat::makedev(1, 3),
        )
        .unwrap();
        nix::mount::mount(
            Some(root.path()),
            root.path(),
            None::<&str>,
            MsFlags::MS_BIND | MsFlags::MS_REC,
            None::<&str>,
        )
        .unwrap();
        apply_mount_tree_attributes(root.path(), true).unwrap();
        use nix::sys::statvfs::{statvfs, FsFlags};
        assert!(statvfs(root.path()).unwrap().flags().contains(
            FsFlags::ST_RDONLY | FsFlags::ST_NODEV | FsFlags::ST_NOSUID | FsFlags::ST_NOEXEC
        ));
        assert_eq!(
            OpenOptions::new()
                .write(true)
                .open(node)
                .unwrap_err()
                .raw_os_error(),
            Some(libc::EACCES)
        );
        nix::mount::umount2(root.path(), MntFlags::MNT_DETACH).unwrap();
        nix::mount::umount2(root.path(), MntFlags::MNT_DETACH).unwrap();
    }

    #[test]
    fn readonly_paths_use_recursive_attributes_only_when_hardened() {
        for enabled in [false, true] {
            take_mount_calls();
            HARDENED_MOUNTS.with(|calls| calls.borrow_mut().clear());
            readonly_path("/tmp", enabled).unwrap();
            let calls = take_mount_calls();
            assert_eq!(calls.len(), if enabled { 1 } else { 2 });
            assert_eq!(
                HARDENED_MOUNTS.with(|calls| calls.take()),
                if enabled {
                    vec![(PathBuf::from("/tmp"), true)]
                } else {
                    vec![]
                }
            );
        }
    }

    #[test]
    #[serial(chdir)]
    fn failed_device_setup_restores_cwd_and_umask() {
        let root = tempdir().unwrap();
        create_dir(root.path().join("dev")).unwrap();
        let mut spec = oci::Spec::default();
        spec.set_root(Some(
            oci::RootBuilder::default()
                .path(root.path())
                .build()
                .unwrap(),
        ));
        spec.set_linux(Some(
            oci::LinuxBuilder::default()
                .devices(vec![oci::LinuxDeviceBuilder::default()
                    .path("/outside-dev")
                    .typ(oci::LinuxDeviceType::C)
                    .major(1i64)
                    .minor(3i64)
                    .build()
                    .unwrap()])
                .build()
                .unwrap(),
        ));
        let cwd = unistd::getcwd().unwrap();
        let mask = Mode::from_bits_truncate(0o077);
        let old_mask = stat::umask(mask);
        defer! {
            stat::umask(old_mask);
        }
        let error = init_rootfs(
            std::io::stdout().as_raw_fd(),
            &spec,
            &HashMap::new(),
            &HashMap::new(),
            true,
            false,
            &[],
        )
        .unwrap_err();
        assert!(error.to_string().contains("not a valid device path"));
        assert_eq!(unistd::getcwd().unwrap(), cwd);
        assert_eq!(stat::umask(mask), mask);
    }

    #[test]
    #[serial(chdir)]
    fn hardening_covers_mounts_except_private_devices() {
        let root = tempdir().unwrap();
        let volume = tempdir().unwrap();
        let mut spec = oci::Spec::default();
        spec.set_root(Some(
            oci::RootBuilder::default()
                .path(root.path())
                .build()
                .unwrap(),
        ));
        spec.set_linux(Some(oci::Linux::default()));
        spec.set_mounts(Some(
            [
                ("/dev", "tmpfs", "tmpfs"),
                ("/dev/pts", "devpts", "devpts"),
                ("/tmp", "tmpfs", "tmpfs"),
                ("/volume", "bind", volume.path().to_str().unwrap()),
                ("/sys", "sysfs", "sysfs"),
                ("/sys-alias", "bind", "/sys"),
            ]
            .iter()
            .copied()
            .map(|(dest, typ, source)| {
                oci::MountBuilder::default()
                    .destination(dest)
                    .typ(typ)
                    .source(source)
                    .options(if typ == "bind" {
                        vec!["rbind".into(), "rw".into(), "dev".into()]
                    } else {
                        vec!["rw".into(), "dev".into()]
                    })
                    .build()
                    .unwrap()
            })
            .collect(),
        ));
        let expected = vec![
            (root.path().to_path_buf(), false),
            (root.path().join("tmp"), false),
            (root.path().join("volume"), false),
            (root.path().join("sys"), true),
            (root.path().join("sys-alias"), true),
        ];
        for enabled in [false, true] {
            create_dir(root.path().join("dev")).unwrap();
            HARDENED_MOUNTS.with(|calls| calls.borrow_mut().clear());
            init_rootfs(
                std::io::stdout().as_raw_fd(),
                &spec,
                &HashMap::new(),
                &HashMap::new(),
                true,
                enabled,
                &[],
            )
            .unwrap();
            assert_eq!(
                HARDENED_MOUNTS.with(|calls| calls.take()),
                if enabled { expected.clone() } else { vec![] }
            );
            remove_dir_all(root.path().join("dev")).unwrap();
        }
        let dev = &mut spec.mounts_mut().as_mut().unwrap()[0];
        dev.set_options(Some(vec!["rbind".into()]));
        assert!(init_rootfs(
            std::io::stdout().as_raw_fd(),
            &spec,
            &HashMap::new(),
            &HashMap::new(),
            true,
            true,
            &[]
        )
        .unwrap_err()
        .to_string()
        .contains("private tmpfs"));
    }

    #[test]
    #[serial(chdir)]
    fn test_init_rootfs() {
        let stdout_fd = std::io::stdout().as_raw_fd();
        let mut spec = oci::Spec::default();
        let cpath = HashMap::new();
        let mounts = HashMap::new();

        // there is no spec.linux, should fail
        let ret = init_rootfs(stdout_fd, &spec, &cpath, &mounts, true, false, &[]);
        assert!(
            ret.is_err(),
            "Should fail: there is no spec.linux. Got: {:?}",
            ret
        );

        // there is no spec.Root, should fail
        spec.set_linux(Some(oci::Linux::default()));
        let ret = init_rootfs(stdout_fd, &spec, &cpath, &mounts, true, false, &[]);
        assert!(
            ret.is_err(),
            "should fail: there is no spec.Root. Got: {:?}",
            ret
        );

        let rootfs = tempdir().unwrap();
        let ret = create_dir(rootfs.path().join("dev"));
        assert!(ret.is_ok(), "Got: {:?}", ret);

        let mut oci_root = oci::Root::default();
        oci_root.set_path(rootfs.path().to_path_buf());
        oci_root.set_readonly(Some(false));
        spec.set_root(Some(oci_root));

        // there is no spec.mounts, but should pass
        let ret = init_rootfs(stdout_fd, &spec, &cpath, &mounts, true, false, &[]);
        assert!(ret.is_ok(), "Should pass. Got: {:?}", ret);
        let _ = remove_dir_all(rootfs.path().join("dev"));
        let _ = create_dir(rootfs.path().join("dev"));

        if spec.mounts().is_none() {
            spec.set_mounts(Some(Vec::new()));
        }
        // Adding bad mount point to spec.mounts
        let mut oci_mount = oci::Mount::default();
        oci_mount.set_destination("error".into());
        oci_mount.set_typ(Some("bind".to_string()));
        oci_mount.set_source(Some("error".into()));
        oci_mount.set_options(Some(vec!["shared".into(), "rw".into(), "dev".into()]));
        spec.mounts_mut().as_mut().unwrap().push(oci_mount);

        // destination doesn't start with /, should fail
        let ret = init_rootfs(stdout_fd, &spec, &cpath, &mounts, true, false, &[]);
        assert!(
            ret.is_err(),
            "Should fail: destination doesn't start with '/'. Got: {:?}",
            ret
        );
        spec.mounts_mut().as_mut().unwrap().pop();
        let _ = remove_dir_all(rootfs.path().join("dev"));
        let _ = create_dir(rootfs.path().join("dev"));

        // mounting a cgroup
        let mut oci_mount = oci::Mount::default();
        oci_mount.set_destination("/cgroup".into());
        oci_mount.set_typ(Some("cgroup".into()));
        oci_mount.set_source(Some("/cgroup".into()));
        oci_mount.set_options(Some(vec!["shared".into()]));
        spec.mounts_mut().as_mut().unwrap().push(oci_mount);

        let ret = init_rootfs(stdout_fd, &spec, &cpath, &mounts, true, false, &[]);
        assert!(ret.is_ok(), "Should pass. Got: {:?}", ret);
        spec.mounts_mut().as_mut().unwrap().pop();
        let _ = remove_dir_all(rootfs.path().join("dev"));
        let _ = create_dir(rootfs.path().join("dev"));

        // mounting /dev
        let mut oci_mount = oci::Mount::default();
        oci_mount.set_destination("/dev".into());
        oci_mount.set_typ(Some("bind".into()));
        oci_mount.set_source(Some("/dev".into()));
        oci_mount.set_options(Some(vec!["shared".into()]));
        spec.mounts_mut().as_mut().unwrap().push(oci_mount);

        let ret = init_rootfs(stdout_fd, &spec, &cpath, &mounts, true, true, &[]);
        assert!(ret.unwrap_err().to_string().contains("private tmpfs"));
        let ret = init_rootfs(stdout_fd, &spec, &cpath, &mounts, true, false, &[]);
        assert!(ret.is_ok(), "Should pass. Got: {:?}", ret);
        let dev_mount = spec.mounts_mut().as_mut().unwrap().last_mut().unwrap();
        dev_mount.set_typ(Some("tmpfs".into()));
        dev_mount.set_source(Some("tmpfs".into()));
        let ret = init_rootfs(stdout_fd, &spec, &cpath, &mounts, true, true, &[]);
        assert!(ret.is_ok(), "private tmpfs should pass: {:?}", ret);
    }

    #[test]
    #[serial(chdir)]
    fn test_mount_cgroups() {
        let stdout_fd = std::io::stdout().as_raw_fd();

        let mut mount = oci::Mount::default();
        mount.set_destination("/cgroup".into());
        mount.set_typ(Some("cgroup".into()));
        mount.set_source(Some("/cgroup".into()));
        mount.set_options(Some(vec!["shared".into()]));

        let tempdir = tempdir().unwrap();
        let rootfs = tempdir.path().to_str().unwrap().to_string();
        let flags = MsFlags::MS_RDONLY;
        let mut cpath = HashMap::new();
        let mut cgroup_mounts = HashMap::new();

        cpath.insert("cpu".to_string(), "cpu".to_string());
        cpath.insert("memory".to_string(), "memory".to_string());

        cgroup_mounts.insert("default".to_string(), "default".to_string());
        cgroup_mounts.insert("cpu".to_string(), "cpu".to_string());
        cgroup_mounts.insert("memory".to_string(), "memory".to_string());

        let ret = create_dir_all(tempdir.path().join("cgroups"));
        assert!(ret.is_ok(), "Should pass. Got {:?}", ret);
        let ret = create_dir_all(tempdir.path().join("cpu"));
        assert!(ret.is_ok(), "Should pass. Got {:?}", ret);
        let ret = create_dir_all(tempdir.path().join("memory"));
        assert!(ret.is_ok(), "Should pass. Got {:?}", ret);

        let ret = mount_cgroups(
            stdout_fd,
            &mount,
            &rootfs,
            flags,
            "",
            &cpath,
            &cgroup_mounts,
        );
        assert!(ret.is_ok(), "Should pass. Got: {:?}", ret);
    }

    #[test]
    #[serial(chdir)]
    fn test_pivot_root() {
        let ret = pivot_rootfs("/tmp");
        assert!(ret.is_ok(), "Should pass. Got: {:?}", ret);
    }

    #[test]
    #[serial(chdir)]
    fn test_ms_move_rootfs() {
        let ret = ms_move_root("/abc");
        assert!(
            ret.is_err(),
            "Should fail. path doesn't exist. Got: {:?}",
            ret
        );

        let ret = ms_move_root("/tmp");
        assert!(ret.is_ok(), "Should pass. Got: {:?}", ret);
    }

    #[test]
    fn test_mask_path() {
        const TMPFS_DATA: &str = "nr_blocks=1,nr_inodes=1";
        let mut shared_tmpfs = None;
        let ret = mask_path("abc", TMPFS_DATA, &mut shared_tmpfs);
        assert!(
            ret.is_err(),
            "Should fail: path doesn't start with '/'. Got: {:?}",
            ret
        );

        let ret = mask_path("abc/../", TMPFS_DATA, &mut shared_tmpfs);
        assert!(
            ret.is_err(),
            "Should fail: path contains '..'. Got: {:?}",
            ret
        );

        let tempdir = tempdir().unwrap();
        let root = tempdir.path().canonicalize().unwrap();
        create_dir_all(root.join("first")).unwrap();
        create_dir_all(root.join("second")).unwrap();
        fs::write(root.join("file"), b"").unwrap();
        let path = |name: &str| root.join(name).to_str().unwrap().to_string();

        take_mount_calls();
        let ret = mask_path(&path("missing"), TMPFS_DATA, &mut shared_tmpfs);
        assert!(ret.is_ok(), "Should pass: missing path. Got: {:?}", ret);

        let ret = mask_path(&path("file/x"), TMPFS_DATA, &mut shared_tmpfs);
        assert!(
            ret.is_ok(),
            "Should pass: ENOTDIR is skipped. Got: {:?}",
            ret
        );
        let calls = take_mount_calls();
        assert!(calls.is_empty(), "nothing to mount: {:?}", calls);
        assert!(shared_tmpfs.is_none());

        let ret = mask_path(&path("file"), TMPFS_DATA, &mut shared_tmpfs);
        assert!(ret.is_ok(), "Should pass: file. Got: {:?}", ret);
        let calls = take_mount_calls();
        assert_eq!(calls.len(), 1, "{:?}", calls);
        assert_eq!(calls[0].source.as_deref(), Some("/dev/null"));
        assert_eq!(calls[0].target, path("file"));
        assert!(calls[0].flags.contains(MsFlags::MS_BIND));
        assert!(
            shared_tmpfs.is_none(),
            "a file must not become the shared tmpfs"
        );

        let ret = mask_path(&path("first"), TMPFS_DATA, &mut shared_tmpfs);
        assert!(ret.is_ok(), "Should pass: first directory. Got: {:?}", ret);
        let calls = take_mount_calls();
        assert_eq!(calls.len(), 1, "{:?}", calls);
        assert_eq!(calls[0].fstype.as_deref(), Some("tmpfs"));
        assert_eq!(calls[0].target, path("first"));
        assert!(calls[0].flags.contains(MsFlags::MS_RDONLY));
        assert_eq!(calls[0].data.as_deref(), Some(TMPFS_DATA));
        let fd = shared_tmpfs
            .as_ref()
            .expect("the first directory opens the shared tmpfs")
            .as_raw_fd();
        let fd_path = format!("/proc/self/fd/{}", fd);
        assert_eq!(
            fs::read_link(&fd_path).unwrap(),
            root.join("first"),
            "the descriptor is the first directory"
        );

        let ret = mask_path(&path("second"), TMPFS_DATA, &mut shared_tmpfs);
        assert!(ret.is_ok(), "Should pass: second directory. Got: {:?}", ret);
        let calls = take_mount_calls();
        assert_eq!(calls.len(), 1, "{:?}", calls);
        assert_eq!(calls[0].source.as_deref(), Some(fd_path.as_str()));
        assert_eq!(calls[0].target, path("second"));
        assert!(calls[0].flags.contains(MsFlags::MS_BIND));
        assert_eq!(
            shared_tmpfs.as_ref().map(|f| f.as_raw_fd()),
            Some(fd),
            "later directories reuse the first tmpfs"
        );
    }

    // maskedPaths may list a directory after one of its children. The binds
    // onto the later entries must come from the descriptor of the shared
    // tmpfs: the path it was mounted on is gone once the parent is masked.
    #[test]
    fn test_mask_paths_child_before_parent() {
        let tempdir = tempdir().unwrap();
        let root = tempdir.path();
        create_dir_all(root.join("a/b")).unwrap();
        create_dir_all(root.join("c")).unwrap();
        let paths: Vec<String> = ["a/b", "a", "c"]
            .iter()
            .map(|name| root.join(name).to_str().unwrap().to_string())
            .collect();

        take_mount_calls();
        let ret = mask_paths(&paths, "", false);
        assert!(ret.is_ok(), "Should pass. Got: {:?}", ret);
        let calls = take_mount_calls();
        assert_eq!(calls.len(), 3, "{:?}", calls);
        assert_eq!(calls[0].fstype.as_deref(), Some("tmpfs"));
        assert_eq!(calls[0].target, paths[0]);
        assert_eq!(
            calls[1].source, calls[2].source,
            "both binds come from the one tmpfs"
        );
        for (call, path) in calls[1..].iter().zip(&paths[1..]) {
            assert_eq!(call.target, *path);
            assert!(call.flags.contains(MsFlags::MS_BIND));
            let source = call.source.as_deref().unwrap_or_default();
            assert!(
                source.starts_with("/proc/self/fd/"),
                "bind onto {} from {}, a path that masking {} hides",
                path,
                source,
                paths[1]
            );
        }
    }

    #[test]
    fn test_mask_paths_mount_label() {
        let tempdir = tempdir().unwrap();
        let paths = vec![tempdir.path().to_str().unwrap().to_string()];
        let label = "system_u:object_r:container_file_t:s0";

        take_mount_calls();
        mask_paths(&paths, label, true).unwrap();
        let calls = take_mount_calls();
        assert_eq!(calls.len(), 1, "{:?}", calls);
        assert_eq!(
            calls[0].data.as_deref(),
            Some(format!("nr_blocks=1,nr_inodes=1,context=\"{}\"", label).as_str())
        );

        mask_paths(&paths, label, false).unwrap();
        let calls = take_mount_calls();
        assert_eq!(calls.len(), 1, "{:?}", calls);
        assert_eq!(
            calls[0].data.as_deref(),
            Some("nr_blocks=1,nr_inodes=1"),
            "no SELinux, no context option"
        );
    }

    #[test]
    #[serial(chdir)]
    fn test_finish_rootfs() {
        let stdout_fd = std::io::stdout().as_raw_fd();
        let mut spec = oci::Spec::default();

        spec.set_linux(Some(oci::Linux::default()));
        spec.linux_mut()
            .as_mut()
            .unwrap()
            .set_masked_paths(Some(vec!["/tmp".to_string()]));
        spec.linux_mut()
            .as_mut()
            .unwrap()
            .set_readonly_paths(Some(vec!["/tmp".to_string()]));

        let mut oci_root = oci::Root::default();
        oci_root.set_path(PathBuf::from("/tmp"));
        oci_root.set_readonly(Some(true));
        spec.set_root(Some(oci_root));

        let mut oci_mount = oci::Mount::default();
        oci_mount.set_destination("/dev".into());
        oci_mount.set_typ(Some("bind".into()));
        oci_mount.set_source(Some("/dev".into()));
        oci_mount.set_options(Some(vec!["shared".into()]));
        spec.set_mounts(Some(vec![oci_mount]));

        let ret = finish_rootfs(stdout_fd, &spec, &oci::Process::default(), false, false);
        assert!(ret.is_ok(), "Should pass. Got: {:?}", ret);
    }

    // Regression test for the bug where the create_dir_all guard was inverted
    // and CWD was only created when process.cwd was empty (the opposite of
    // what we want).  See PR #2375 (original fix for #2374) and the regression
    // introduced by PR #9944 ("agent: Align agent OCI spec with oci-spec-rs").
    #[test]
    #[serial(chdir)]
    fn test_finish_rootfs_creates_missing_cwd() {
        let stdout_fd = std::io::stdout().as_raw_fd();

        // Pick a unique absolute path that does not yet exist on disk.  The
        // function chdirs to "/" before creating CWD, so the path is taken to
        // be relative to the (test process's) filesystem root.
        let unique = format!(
            "kata-rustjail-cwd-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos(),
        );
        let cwd_path = std::path::PathBuf::from("/tmp").join(&unique);
        assert!(
            !cwd_path.exists(),
            "test cwd path unexpectedly already exists: {:?}",
            cwd_path,
        );

        let mut spec = oci::Spec::default();
        spec.set_linux(Some(oci::Linux::default()));

        let mut process = oci::Process::default();
        process.set_cwd(cwd_path.clone());

        let ret = finish_rootfs(stdout_fd, &spec, &process, false, false);

        let created = cwd_path.exists();
        let _ = remove_dir_all(&cwd_path);

        assert!(ret.is_ok(), "finish_rootfs failed: {:?}", ret);
        assert!(
            created,
            "finish_rootfs did not create process.cwd: {:?}",
            cwd_path,
        );
    }

    #[test]
    fn test_readonly_path() {
        let ret = readonly_path("abc", false);
        assert!(ret.is_err(), "Should fail. Got: {:?}", ret);

        let ret = readonly_path("../../", false);
        assert!(ret.is_err(), "Should fail. Got: {:?}", ret);

        let ret = readonly_path("/tmp", false);
        assert!(ret.is_ok(), "Should pass. Got: {:?}", ret);
    }

    #[test]
    #[serial(chdir)]
    fn test_mknod_dev() {
        skip_if_not_root!();

        let path = "/dev/fifo-test";
        let dev = oci::LinuxDeviceBuilder::default()
            .path(PathBuf::from(path))
            .typ(oci::LinuxDeviceType::C)
            .major(0)
            .minor(0)
            .file_mode(0o660_u32)
            .uid(unistd::getuid().as_raw())
            .gid(unistd::getgid().as_raw())
            .build()
            .unwrap();

        let ret = mknod_dev(&dev, Path::new(path));
        assert!(ret.is_ok(), "Should pass. Got: {:?}", ret);

        let ret = stat::stat(path);
        assert!(ret.is_ok(), "Should pass. Got: {:?}", ret);

        // clear test device node
        let ret = remove_file(path);
        assert!(ret.is_ok(), "Should pass, Got: {:?}", ret);
    }

    #[test]
    fn test_mount_from() {
        #[derive(Debug)]
        #[allow(dead_code)]
        struct TestData<'a> {
            source: &'a str,
            destination: &'a str,
            r#type: &'a str,
            flags: MsFlags,
            error_contains: &'a str,

            // if true, a directory will be created at path in source
            make_source_directory: bool,
            // if true, a file will be created at path in source
            make_source_file: bool,
        }

        impl Default for TestData<'_> {
            fn default() -> Self {
                TestData {
                    source: "tmp",
                    destination: "dest",
                    r#type: "tmpfs",
                    flags: MsFlags::empty(),
                    error_contains: "",
                    make_source_directory: true,
                    make_source_file: false,
                }
            }
        }

        let tests = &[
            TestData {
                ..Default::default()
            },
            TestData {
                flags: MsFlags::MS_BIND,
                ..Default::default()
            },
            TestData {
                r#type: "bind",
                ..Default::default()
            },
            TestData {
                r#type: "cgroup2",
                ..Default::default()
            },
            TestData {
                r#type: "bind",
                make_source_directory: false,
                error_contains: &format!("{}", std::io::Error::from_raw_os_error(libc::ENOENT)),
                ..Default::default()
            },
            TestData {
                r#type: "bind",
                make_source_directory: false,
                make_source_file: true,
                ..Default::default()
            },
        ];

        for (i, d) in tests.iter().enumerate() {
            let msg = format!("test[{}]: {:?}", i, d);
            let tempdir = tempdir().unwrap();

            let (_rfd, wfd) = unistd::pipe2(OFlag::O_CLOEXEC).unwrap();

            let source_path = tempdir.path().join(d.source).to_str().unwrap().to_string();
            if d.make_source_directory {
                std::fs::create_dir_all(&source_path).unwrap();
            } else if d.make_source_file {
                std::fs::write(&source_path, []).unwrap();
            }

            let mut mount = oci::Mount::default();
            mount.set_destination(d.destination.into());
            mount.set_typ(Some("bind".into()));
            mount.set_source(Some(source_path.into()));
            mount.set_options(Some(vec![]));

            let result = mount_from(
                wfd.as_raw_fd(),
                &mount,
                tempdir.path().to_str().unwrap(),
                d.flags,
                "",
                "",
            );

            let msg = format!("{}: result: {:?}", msg, result);

            if d.error_contains.is_empty() {
                assert!(result.is_ok(), "{}", msg);
            } else {
                assert!(result.is_err(), "{}", msg);

                let error_msg = format!("{}", result.unwrap_err());
                assert!(error_msg.contains(d.error_contains), "{}", msg);
            }
        }
    }

    #[test]
    fn test_check_paths() {
        #[derive(Debug)]
        struct TestData<'a> {
            name: &'a str,
            path: &'a str,
            result: Result<()>,
        }

        let tests = &[
            TestData {
                name: "valid path",
                path: "/foo/bar",
                result: Ok(()),
            },
            TestData {
                name: "does not starts with /",
                path: "foo/bar",
                result: Err(anyhow!(
                    "Cannot mount foo/bar (path does not start with '/' or contains '..')."
                )),
            },
            TestData {
                name: "contains ..",
                path: "../foo/bar",
                result: Err(anyhow!(
                    "Cannot mount ../foo/bar (path does not start with '/' or contains '..')."
                )),
            },
        ];

        for (i, d) in tests.iter().enumerate() {
            let msg = format!("test[{}]: {:?}", i, d.name);

            let result = check_paths(d.path);

            let msg = format!("{}: result: {:?}", msg, result);

            if d.result.is_ok() {
                assert!(result.is_ok());
                continue;
            }

            let expected_error = format!("{}", d.result.as_ref().unwrap_err());
            let actual_error = format!("{}", result.unwrap_err());
            assert!(actual_error == expected_error, "{}", msg);
        }
    }

    #[test]
    fn test_check_proc_mount() {
        let mut mount = oci::Mount::default();
        mount.set_destination("/proc".into());
        mount.set_typ(Some("bind".into()));
        mount.set_source(Some("/test".into()));
        mount.set_options(Some(vec!["shared".to_string()]));

        assert!(check_proc_mount(&mount).is_err());

        let mut mount = oci::Mount::default();
        mount.set_destination("/proc/cpuinfo".into());
        mount.set_typ(Some("bind".into()));
        mount.set_source(Some("/test".into()));
        mount.set_options(Some(vec!["shared".to_string()]));

        assert!(check_proc_mount(&mount).is_ok());

        let mut mount = oci::Mount::default();
        mount.set_destination("/proc/test".into());
        mount.set_typ(Some("bind".into()));
        mount.set_source(Some("/test".into()));
        mount.set_options(Some(vec!["shared".to_string()]));

        assert!(check_proc_mount(&mount).is_err());
    }

    #[test]
    fn test_parse_mount_table() {
        #[derive(Debug)]
        struct TestData<'a> {
            mountinfo_data: Option<&'a str>,
            result: Result<Vec<Info>>,
        }

        let tests = &[
            TestData {
                mountinfo_data: Some(
                    "22 933 0:20 / /sys rw,nodev shared:2 - sysfs sysfs rw,noexec",
                ),
                result: Ok(vec![Info {
                    mount_point: "/sys".to_string(),
                    optional: "shared:2".to_string(),
                    fstype: "sysfs".to_string(),
                }]),
            },
            TestData {
                mountinfo_data: Some(
                    r#"22 933 0:20 / /sys rw,nodev - sysfs sysfs rw,noexec
                       81 13 1:2 / /tmp/dir rw shared:2 - tmpfs tmpfs rw"#,
                ),
                result: Ok(vec![
                    Info {
                        mount_point: "/sys".to_string(),
                        optional: "".to_string(),
                        fstype: "sysfs".to_string(),
                    },
                    Info {
                        mount_point: "/tmp/dir".to_string(),
                        optional: "shared:2".to_string(),
                        fstype: "tmpfs".to_string(),
                    },
                ]),
            },
            TestData {
                mountinfo_data: Some(
                    r"22 933 0:20 /foo\040-\040bar /sys rw,nodev shared:2 - sysfs sysfs rw,noexec",
                ),
                result: Ok(vec![Info {
                    mount_point: "/sys".to_string(),
                    optional: "shared:2".to_string(),
                    fstype: "sysfs".to_string(),
                }]),
            },
            TestData {
                mountinfo_data: Some(""),
                result: Ok(vec![]),
            },
            TestData {
                mountinfo_data: Some("invalid line data - sysfs sysfs rw"),
                result: Err(anyhow!(ERR_FAILED_PARSE_MOUNTINFO)),
            },
            TestData {
                mountinfo_data: Some("22 96 0:21 / /sys rw,noexec - sysfs"),
                result: Err(anyhow!(ERR_FAILED_PARSE_MOUNTINFO_FINAL_FIELDS)),
            },
            TestData {
                mountinfo_data: Some("22 96 0:21 / /sys rw,noexec - sysfs sysfs rw rw"),
                result: Err(anyhow!(ERR_FAILED_PARSE_MOUNTINFO_FINAL_FIELDS)),
            },
            TestData {
                mountinfo_data: Some("22 96 0:21 / /sys rw,noexec shared:2 - x - x"),
                result: Err(anyhow!(ERR_FAILED_PARSE_MOUNTINFO)),
            },
            TestData {
                mountinfo_data: Some("-"),
                result: Err(anyhow!(ERR_FAILED_PARSE_MOUNTINFO)),
            },
            TestData {
                mountinfo_data: Some("--"),
                result: Err(anyhow!(ERR_FAILED_PARSE_MOUNTINFO)),
            },
            TestData {
                mountinfo_data: Some("- -"),
                result: Err(anyhow!(ERR_FAILED_PARSE_MOUNTINFO)),
            },
            TestData {
                mountinfo_data: Some(" - "),
                result: Err(anyhow!(ERR_FAILED_PARSE_MOUNTINFO)),
            },
            TestData {
                mountinfo_data: Some(
                    r#"22 933 0:20 / /sys rw,nodev - sysfs sysfs rw,noexec
                       invalid line
                       81 13 1:2 / /tmp/dir rw shared:2 - tmpfs tmpfs rw"#,
                ),
                result: Err(anyhow!(ERR_FAILED_PARSE_MOUNTINFO)),
            },
            TestData {
                mountinfo_data: None,
                result: Err(anyhow!(io::Error::from_raw_os_error(libc::ENOENT))),
            },
        ];

        for (i, d) in tests.iter().enumerate() {
            let msg = format!("test[{}]: {:?}", i, d);

            let tempdir = tempdir().unwrap();
            let mountinfo_path = tempdir.path().join("mountinfo");

            if let Some(mountinfo_data) = d.mountinfo_data {
                std::fs::write(&mountinfo_path, mountinfo_data).unwrap();
            }

            let result = parse_mount_table(mountinfo_path.to_str().unwrap());

            let msg = format!("{}: result: {:?}", msg, result);

            assert_result!(d.result, result, msg);
        }
    }

    #[test]
    fn test_dev_rel_path() {
        // Valid device paths
        assert_eq!(
            dev_rel_path(&PathBuf::from("/dev/sda")).unwrap(),
            Path::new("dev/sda")
        );
        assert_eq!(
            dev_rel_path(&PathBuf::from("//dev/sda")).unwrap(),
            Path::new("dev/sda")
        );
        assert_eq!(
            dev_rel_path(&PathBuf::from("/dev/vfio/99")).unwrap(),
            Path::new("dev/vfio/99")
        );
        assert_eq!(
            dev_rel_path(&PathBuf::from("/dev/...")).unwrap(),
            Path::new("dev/...")
        );
        assert_eq!(
            dev_rel_path(&PathBuf::from("/dev/a..b")).unwrap(),
            Path::new("dev/a..b")
        );
        assert_eq!(
            dev_rel_path(&PathBuf::from("/dev//foo")).unwrap(),
            Path::new("dev/foo")
        );

        // Bad device paths
        assert!(dev_rel_path(&PathBuf::from("/devfoo")).is_none());
        assert!(dev_rel_path(&PathBuf::from("/etc/passwd")).is_none());
        assert!(dev_rel_path(&PathBuf::from("/dev/../etc/passwd")).is_none());
        assert!(dev_rel_path(&PathBuf::from("dev/foo")).is_none());
        assert!(dev_rel_path(&PathBuf::from("")).is_none());
        assert!(dev_rel_path(&PathBuf::from("/dev")).is_none());
    }
}
