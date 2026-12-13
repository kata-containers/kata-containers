// Copyright (c) 2026 Microsoft Corporation
//
// SPDX-License-Identifier: Apache-2.0
//

use anyhow::{bail, Context, Result};
use kata_sys_util::device::{block_device_dependencies, is_pmem_device};
use kata_types::annotations::KATA_ANNO_CONTAINER_GUEST_DEVICE_HARDENING_EXEMPTIONS as EXEMPTIONS;
use kata_types::k8s;
use oci_spec::runtime::Spec;
use oci_spec::runtime::{LinuxDevice, LinuxDeviceType};
use std::collections::HashSet;
use std::fs;
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::path::Path;

pub fn same_device(left: &LinuxDevice, right: &LinuxDevice) -> bool {
    left.path() == right.path()
        && left.typ() == right.typ()
        && left.major() == right.major()
        && left.minor() == right.minor()
}

pub fn validate_assigned_block_devices(devices: &[LinuxDevice]) -> Result<()> {
    if !devices
        .iter()
        .any(|device| device.typ() == LinuxDeviceType::B)
    {
        return Ok(());
    }
    let sysfs = Path::new("/sys");
    let mut protected = HashSet::new();
    for line in fs::read_to_string("/proc/self/mountinfo")?.lines() {
        let number = line
            .split_whitespace()
            .nth(2)
            .context("missing device identity in guest mountinfo")?;
        protected.extend(
            block_device_dependencies(number, sysfs)
                .with_context(|| format!("resolve mounted guest device {number}"))?,
        );
    }
    for line in fs::read_to_string("/proc/swaps")?.lines().skip(1) {
        let path = line
            .split_whitespace()
            .next()
            .context("missing swap path")?;
        let path = kata_sys_util::mount::unescape_mount_field(path);
        let metadata = fs::metadata(&path).with_context(|| format!("inspect guest swap {path}"))?;
        let dev = if metadata.file_type().is_block_device() {
            metadata.rdev()
        } else {
            metadata.dev()
        };
        protected.extend(block_device_dependencies(
            &format!(
                "{}:{}",
                nix::sys::stat::major(dev),
                nix::sys::stat::minor(dev)
            ),
            sysfs,
        )?);
    }
    for device in devices
        .iter()
        .filter(|device| device.typ() == LinuxDeviceType::B)
    {
        validate_block_device_assignment(device, sysfs, &protected)?;
    }
    Ok(())
}

fn validate_block_device_assignment(
    device: &LinuxDevice,
    sysfs: &Path,
    protected: &HashSet<std::path::PathBuf>,
) -> Result<()> {
    let number = format!("{}:{}", device.major(), device.minor());
    let dependencies = block_device_dependencies(&number, sysfs)
        .with_context(|| format!("resolve assigned block device {}", device.path().display()))?;
    if dependencies.is_empty()
        || is_pmem_device(&number, sysfs)?
        || !dependencies.is_disjoint(protected)
    {
        bail!(
            "assigned block device {} overlaps guest-system storage",
            device.path().display()
        );
    }
    Ok(())
}

/// Resolve the mode before container setup; malformed exemptions are never ignored.
pub fn enabled(spec: &Spec, configured: bool) -> Result<bool> {
    Ok(!is_exempt(spec)? && configured)
}

fn is_exempt(spec: &Spec) -> Result<bool> {
    let Some(value) = spec
        .annotations()
        .as_ref()
        .and_then(|annotations| annotations.get(EXEMPTIONS))
    else {
        return Ok(false);
    };

    let names: Vec<String> = serde_json::from_str(value)
        .with_context(|| format!("{EXEMPTIONS} must be a JSON array of container names"))?;
    for name in &names {
        if !(1..=63).contains(&name.len())
            || name.starts_with('-')
            || name.ends_with('-')
            || !name
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        {
            bail!("{EXEMPTIONS} contains invalid container name {name:?}");
        }
    }

    if k8s::container_type(spec).is_pod_sandbox() {
        return Ok(false);
    }
    Ok(names.contains(&k8s::container_name(spec)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use kata_types::annotations::{cri_containerd, crio};
    use std::collections::HashMap;

    #[test]
    fn assigned_blocks_cannot_alias_guest_mounts_or_pmem() {
        let root = tempfile::tempdir().unwrap();
        let sysfs = root.path().canonicalize().unwrap();
        let guest = sysfs.join("devices/guest");
        let volume = sysfs.join("devices/volume");
        let partition = guest.join("partition1");
        let mapper = sysfs.join("devices/mapper");
        let pmem = sysfs.join("devices/pmem");
        for path in [
            &partition,
            &volume,
            &mapper.join("slaves"),
            &pmem,
            &sysfs.join("bus/nd"),
            &sysfs.join("dev/block"),
        ] {
            fs::create_dir_all(path).unwrap();
        }
        fs::write(partition.join("partition"), "1").unwrap();
        fs::write(partition.join("dev"), "8:1").unwrap();
        for (number, path) in [
            ("8:0", &guest),
            ("8:1", &partition),
            ("8:16", &volume),
            ("253:0", &mapper),
            ("259:0", &pmem),
        ] {
            std::os::unix::fs::symlink(path, sysfs.join("dev/block").join(number)).unwrap();
        }
        std::os::unix::fs::symlink(&partition, mapper.join("slaves/backing")).unwrap();
        std::os::unix::fs::symlink(sysfs.join("bus/nd"), pmem.join("subsystem")).unwrap();
        let protected = block_device_dependencies("8:1", &sysfs).unwrap();
        for (major, minor, permitted) in [
            (8i64, 0i64, false),
            (8, 1, false),
            (8, 16, true),
            (253, 0, false),
            (259, 0, false),
            (8, 99, false),
        ] {
            let dev = oci_spec::runtime::LinuxDeviceBuilder::default()
                .path("/dev/renamed")
                .typ(LinuxDeviceType::B)
                .major(major)
                .minor(minor)
                .build()
                .unwrap();
            assert_eq!(
                validate_block_device_assignment(&dev, &sysfs, &protected).is_ok(),
                permitted
            );
        }
    }

    #[test]
    fn exemptions_select_only_named_containers() {
        assert!(!is_exempt(&Spec::default()).unwrap());
        for name_key in [
            cri_containerd::CONTAINER_NAME_LABEL_KEY,
            crio::CONTAINER_NAME_LABEL_KEY,
            crio::KUBERNETES_CONTAINER_NAME_LABEL_KEY,
        ] {
            for (value, name, exempt) in [
                ("[]", "my-container", false),
                (r#"["my-container"]"#, "my-container", true),
                (r#"["other","my-container"]"#, "my-container", true),
                (r#"["my-container"]"#, "other", false),
                (r#"["my-container"]"#, "my-container-sidecar", false),
                (r#"["my-container"]"#, "", false),
            ] {
                let mut spec = Spec::default();
                spec.set_annotations(Some(HashMap::from([
                    (EXEMPTIONS.into(), value.into()),
                    (name_key.into(), name.into()),
                ])));
                assert_eq!(is_exempt(&spec).unwrap(), exempt, "{value}: {name}");
                for configured in [false, true] {
                    assert_eq!(enabled(&spec, configured).unwrap(), configured && !exempt);
                }
            }
        }
    }

    #[test]
    fn malformed_exemptions_are_rejected_even_for_unlisted_containers() {
        for value in [
            "",
            "true",
            "null",
            "{}",
            r#""my-container""#,
            r#"["my-container",1]"#,
            r#"[""]"#,
            r#"["*"]"#,
            r#"["my-*"]"#,
            r#"[" my-container"]"#,
            r#"["My-Container"]"#,
            r#"["-my-container"]"#,
        ] {
            let mut spec = Spec::default();
            spec.set_annotations(Some(HashMap::from([(EXEMPTIONS.into(), value.into())])));
            assert!(is_exempt(&spec).is_err(), "{}", value);
            assert!(enabled(&spec, false).is_err(), "{}", value);
        }
    }

    #[test]
    fn pod_sandbox_is_not_exempt() {
        let mut spec = Spec::default();
        spec.set_annotations(Some(HashMap::from([
            (EXEMPTIONS.into(), r#"["my-container"]"#.into()),
            (
                cri_containerd::CONTAINER_NAME_LABEL_KEY.into(),
                "my-container".into(),
            ),
            (
                cri_containerd::CONTAINER_TYPE_LABEL_KEY.into(),
                cri_containerd::SANDBOX.into(),
            ),
        ])));
        assert!(!is_exempt(&spec).unwrap());
    }
}
