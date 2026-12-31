// Copyright (c) 2026 Microsoft Corporation
// Copyright (c) 2026 NVIDIA Corporation
//
// SPDX-License-Identifier: Apache-2.0
//

//! Read-only volumes that the host ships as EROFS images protected by
//! dm-verity, instead of copying their files into the guest.
//!
//! The host sends such a volume as a block storage without a mount point, and
//! uses the storage source - the device address - as the source of the
//! container mounts. The agent picks a random guest mount point, enforces how
//! the image gets mounted, and rejects images holding anything other than
//! directories and regular files.

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{anyhow, bail, Context, Result};
use kata_types::device::{
    DRIVER_BLK_CCW_TYPE, DRIVER_BLK_MMIO_TYPE, DRIVER_BLK_PCI_TYPE, DRIVER_SCSI_TYPE,
};
use oci_spec::runtime::Spec;
use protocols::agent::Storage;

use crate::guest_files::random_mount_source;
use crate::network::KATA_GUEST_SANDBOX_DIR;
use crate::storage::{multi_layer_erofs::is_dmverity_enabled, X_KATA_PREFIX};

const GUEST_VOLUMES_DIR: &str = "volumes";

const EROFS_FS_TYPE: &str = "erofs";

const BLOCK_DRIVERS: &[&str] = &[
    DRIVER_BLK_PCI_TYPE,
    DRIVER_BLK_CCW_TYPE,
    DRIVER_BLK_MMIO_TYPE,
    DRIVER_SCSI_TYPE,
];

/// Keep guest volumes read-only and non-executable: policy does not pin their contents.
const MOUNT_OPTIONS: &[&str] = &["ro", "nosuid", "nodev", "noexec"];

/// Container mount options that would undo MOUNT_OPTIONS.
const CONFLICTING_OPTIONS: &[&str] = &["rw", "suid", "dev", "exec"];

fn guest_volumes_dir() -> PathBuf {
    Path::new(KATA_GUEST_SANDBOX_DIR).join(GUEST_VOLUMES_DIR)
}

/// Whether the agent picked this storage mount point for a guest volume.
pub fn is_guest_volume(mount_point: &str) -> bool {
    Path::new(mount_point).starts_with(guest_volumes_dir())
}

/// Picks a guest mount point for each block storage that the host sent
/// without one, and points the container mounts that use the storage there.
pub fn setup_guest_volumes(storages: &mut [Storage], spec: &mut Spec) -> Result<()> {
    do_setup_guest_volumes(&guest_volumes_dir(), storages, spec)
}

fn do_setup_guest_volumes(
    volumes_dir: &Path,
    storages: &mut [Storage],
    spec: &mut Spec,
) -> Result<()> {
    for storage in storages {
        if !storage.mount_point.is_empty() {
            if Path::new(&storage.mount_point).starts_with(volumes_dir) {
                bail!(
                    "storage mount point {} is reserved for the guest",
                    storage.mount_point
                );
            }
            continue;
        }

        check_guest_volume_storage(storage)?;

        fs::create_dir_all(volumes_dir).with_context(|| format!("create {volumes_dir:?}"))?;
        let mount_point = random_mount_source(volumes_dir)?;
        let mut used = false;

        for m in spec.mounts_mut().iter_mut().flatten() {
            if m.typ().as_deref() == Some("bind")
                && m.source().as_deref() == Some(Path::new(&storage.source))
            {
                m.set_source(Some(mount_point.clone()));
                // The bind mount into the container does not inherit these
                // from the volume mount: remounting it read-only sets exactly
                // the flags its options list.
                m.set_options(Some(container_mount_options(m.options())));
                used = true;
            }
        }

        if !used {
            bail!("no container mount uses volume {}", storage.source);
        }

        storage.options = storage
            .options
            .iter()
            .filter(|o| o.starts_with(X_KATA_PREFIX))
            .cloned()
            .chain(MOUNT_OPTIONS.iter().map(|o| o.to_string()))
            .collect();

        storage.mount_point = mount_point
            .to_str()
            .ok_or_else(|| anyhow!("invalid mount point {mount_point:?}"))?
            .to_string();
    }

    Ok(())
}

fn container_mount_options(options: &Option<Vec<String>>) -> Vec<String> {
    options
        .iter()
        .flatten()
        .filter(|o| {
            !CONFLICTING_OPTIONS.contains(&o.as_str()) && !MOUNT_OPTIONS.contains(&o.as_str())
        })
        .cloned()
        .chain(MOUNT_OPTIONS.iter().map(|o| o.to_string()))
        .collect()
}

fn check_guest_volume_storage(storage: &Storage) -> Result<()> {
    if storage.source.is_empty() {
        bail!("volume without a mount point has no source");
    }

    if !BLOCK_DRIVERS.contains(&storage.driver.as_str()) {
        bail!(
            "volume {} without a mount point uses driver {:?}, rather than a block device",
            storage.source,
            storage.driver
        );
    }

    if storage.fstype != EROFS_FS_TYPE {
        bail!(
            "volume {} without a mount point has file system type {:?}, rather than {EROFS_FS_TYPE}",
            storage.source,
            storage.fstype
        );
    }

    if !is_dmverity_enabled(storage) {
        bail!(
            "volume {} without a mount point is not protected by dm-verity",
            storage.source
        );
    }

    Ok(())
}

/// Rejects a mounted volume that holds anything other than directories and
/// regular files. A symlink in the volume would resolve against the guest
/// file system.
// Only agents with devicemapper support can mount guest volumes.
#[cfg_attr(not(feature = "devicemapper"), allow(dead_code))]
pub fn check_guest_volume_tree(root: &Path) -> Result<()> {
    let mut directories = vec![root.to_path_buf()];

    while let Some(dir) = directories.pop() {
        for entry in fs::read_dir(&dir).with_context(|| format!("read {dir:?}"))? {
            let entry = entry?;
            let path = entry.path();
            let file_type = entry
                .file_type()
                .with_context(|| format!("get the type of {path:?}"))?;

            if file_type.is_dir() {
                directories.push(path);
            } else if !file_type.is_file() {
                bail!(
                    "volume entry {:?} is not a directory or regular file",
                    path.strip_prefix(root).unwrap_or(&path)
                );
            }
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use oci_spec::runtime::Mount;
    use std::os::unix::fs::symlink;
    use tempfile::tempdir;

    const DM_VERITY_ENABLED: &str = "X-kata.dmverity-enabled=true";

    fn storage(driver: &str, source: &str) -> Storage {
        Storage {
            driver: driver.to_string(),
            source: source.to_string(),
            fstype: EROFS_FS_TYPE.to_string(),
            options: vec![
                "ro".to_string(),
                "exec".to_string(),
                DM_VERITY_ENABLED.to_string(),
                "X-kata.dmverity.roothash=abcd".to_string(),
            ],
            ..Default::default()
        }
    }

    fn mount(destination: &str, source: &str) -> Mount {
        let mut m = Mount::default();
        m.set_destination(PathBuf::from(destination));
        m.set_typ(Some("bind".to_string()));
        m.set_source(Some(PathBuf::from(source)));
        m
    }

    fn spec_with(mounts: Vec<Mount>) -> Spec {
        let mut spec = Spec::default();
        spec.set_mounts(Some(mounts));
        spec
    }

    fn sources(spec: &Spec) -> Vec<PathBuf> {
        spec.mounts()
            .as_ref()
            .unwrap()
            .iter()
            .map(|m| m.source().clone().unwrap())
            .collect()
    }

    #[test]
    fn test_setup_guest_volumes() {
        let dir = tempdir().unwrap();
        let volumes_dir = dir.path().join("volumes");

        let shared = "/run/kata-containers/shared/containers/abc-data";
        let mut storages = vec![
            Storage {
                driver: DRIVER_BLK_PCI_TYPE.to_string(),
                source: "01/02".to_string(),
                mount_point: "/run/kata-containers/sandbox/storage/x".to_string(),
                ..Default::default()
            },
            storage(DRIVER_BLK_PCI_TYPE, "02/00"),
            storage(DRIVER_SCSI_TYPE, "0:0"),
        ];
        let with_options = |mut m: Mount, options: &[&str]| {
            m.set_options(Some(options.iter().map(|o| o.to_string()).collect()));
            m
        };
        let mut spec = spec_with(vec![
            with_options(mount("/data", shared), &["rbind", "rw", "exec"]),
            // Options that would undo the volume mount options get dropped.
            with_options(
                mount("/etc/config", "02/00"),
                &["rbind", "rprivate", "rw", "exec", "suid", "dev"],
            ),
            with_options(
                mount("/var/run/secrets/kubernetes.io/serviceaccount", "0:0"),
                &["rbind", "rprivate", "ro", "noexec"],
            ),
        ]);

        let mut retry_storages = storages.clone();
        let mut retry_spec = spec.clone();
        do_setup_guest_volumes(&volumes_dir, &mut storages, &mut spec).unwrap();
        do_setup_guest_volumes(&volumes_dir, &mut retry_storages, &mut retry_spec).unwrap();

        // Storages that come with a mount point are left alone.
        assert_eq!(
            storages[0].mount_point,
            "/run/kata-containers/sandbox/storage/x"
        );

        let mount_sources = sources(&spec);
        assert_eq!(mount_sources[0], Path::new(shared));
        assert_ne!(mount_sources[1], mount_sources[2]);
        for (storage, source) in storages[1..].iter().zip(&mount_sources[1..]) {
            assert_eq!(Path::new(&storage.mount_point), source);
            assert_eq!(source.parent(), Some(volumes_dir.as_path()));
            let name = source.file_name().unwrap().to_str().unwrap();
            assert_eq!(name.len(), 32);
            assert!(name.bytes().all(|byte| byte.is_ascii_hexdigit()));
            assert_eq!(
                storage.options,
                vec![
                    DM_VERITY_ENABLED,
                    "X-kata.dmverity.roothash=abcd",
                    "ro",
                    "nosuid",
                    "nodev",
                    "noexec"
                ]
            );
        }

        assert!(sources(&retry_spec)[1..]
            .iter()
            .all(|path| !mount_sources.contains(path)));

        let options: Vec<Vec<String>> = spec
            .mounts()
            .as_ref()
            .unwrap()
            .iter()
            .map(|m| m.options().clone().unwrap_or_default())
            .collect();
        // Mounts of other storages are left alone.
        assert_eq!(options[0], vec!["rbind", "rw", "exec"]);
        for options in &options[1..] {
            assert_eq!(
                options,
                &vec!["rbind", "rprivate", "ro", "nosuid", "nodev", "noexec"]
            );
        }
    }

    #[test]
    fn test_setup_guest_volumes_rejects_bad_storages() {
        let dir = tempdir().unwrap();
        let volumes_dir = dir.path().join("volumes");

        let mut ext4 = storage(DRIVER_BLK_PCI_TYPE, "02/00");
        ext4.fstype = "ext4".to_string();

        let mut unverified = storage(DRIVER_BLK_PCI_TYPE, "02/00");
        unverified.options.retain(|o| o != DM_VERITY_ENABLED);

        for bad in [
            storage("virtio-fs", "02/00"),
            storage(DRIVER_BLK_PCI_TYPE, ""),
            ext4,
            unverified,
        ] {
            let mut spec = spec_with(vec![mount("/etc/config", "02/00")]);
            assert!(
                do_setup_guest_volumes(&volumes_dir, &mut [bad.clone()], &mut spec).is_err(),
                "{:?}",
                bad
            );
        }

        // A mount point that only the guest can pick.
        let mut reserved = storage(DRIVER_BLK_PCI_TYPE, "02/00");
        reserved.mount_point = volumes_dir.join("cid-0").display().to_string();
        let mut spec = spec_with(vec![mount("/etc/config", "02/00")]);
        assert!(do_setup_guest_volumes(&volumes_dir, &mut [reserved], &mut spec).is_err());

        // A volume that no container mount uses.
        let mut spec = spec_with(vec![mount("/etc/config", "03/00")]);
        assert!(do_setup_guest_volumes(
            &volumes_dir,
            &mut [storage(DRIVER_BLK_PCI_TYPE, "02/00")],
            &mut spec
        )
        .is_err());
    }

    #[test]
    fn test_check_guest_volume_tree() {
        let dir = tempdir().unwrap();
        let root = dir.path().join("root");

        fs::create_dir_all(root.join("a/b")).unwrap();
        fs::write(root.join("file"), b"data").unwrap();
        fs::write(root.join("a/b/file"), b"data").unwrap();
        check_guest_volume_tree(&root).unwrap();

        symlink("/etc/shadow", root.join("a/b/link")).unwrap();
        assert!(check_guest_volume_tree(&root).is_err());
    }

    #[test]
    fn test_check_guest_volume_tree_rejects_special_files() {
        let dir = tempdir().unwrap();
        let root = dir.path().join("root");
        fs::create_dir_all(&root).unwrap();

        nix::unistd::mkfifo(&root.join("fifo"), nix::sys::stat::Mode::S_IRWXU).unwrap();
        assert!(check_guest_volume_tree(&root).is_err());
    }

    #[test]
    fn test_is_guest_volume() {
        let volume = guest_volumes_dir().join("cid-1");
        assert!(is_guest_volume(volume.to_str().unwrap()));
        assert!(!is_guest_volume("/run/kata-containers/sandbox/storage/x"));
        assert!(!is_guest_volume(""));
    }
}
