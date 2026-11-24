// Copyright (c) 2026 Ant Group
//
// SPDX-License-Identifier: Apache-2.0

use std::io::{Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::{fs, path::Path};

use anyhow::Result;
use common::error::Error as CommonError;
use resource::rootfs::writable_snapshot::{EXTERNAL_BLOCK_FORMAT, HOST_OVERLAY_FORMAT};
use serde::{Deserialize, Serialize};

use resource::cpu_mem::ResourceBaselines;

use crate::sandbox::checkpoint_restore::artifacts::vm::VmCheckpointArtifact;
use crate::sandbox::checkpoint_restore::artifacts::{publish_noreplace, remove_owned_file};

use super::checkpoint_files;

pub(super) const WORKLOAD_CHECKPOINT_FORMAT_VERSION: u32 = 10;
pub(super) const WRITABLE_ROOTFS_CHECKPOINT_FORMAT_VERSION: u32 = 11;
pub(super) const WORKLOAD_CHECKPOINT_MANIFEST: &str = "manifest.json";
pub(super) const WORKLOAD_CHECKPOINT_STATE: &str = "vm";
pub(super) const WORKLOAD_CHECKPOINT_STORAGE: &str = "storage";

#[derive(Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub(super) struct CheckpointTask {
    pub(super) checkpoint_key: String,
    pub(super) task_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) base_image_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(super) reconnect_only_host_directories: Vec<CheckpointReconnectOnlyHostDirectory>,
}

#[derive(PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct CheckpointReconnectOnlyHostDirectory {
    pub(super) destination: String,
    pub(super) readonly: bool,
    pub(super) propagation: i32,
    pub(super) selinux_relabel: bool,
    pub(super) recursive_read_only: bool,
    pub(super) mount_options: Vec<String>,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub(super) enum CheckpointMode {
    #[default]
    FullState,
    ColdRootfs,
}

impl CheckpointMode {
    fn is_full_state(&self) -> bool {
        *self == Self::FullState
    }
}

#[derive(Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub(super) struct CheckpointRootfs {
    pub(super) checkpoint_key: String,
    pub(super) file: String,
    pub(super) format: String,
    pub(super) device_id: String,
    pub(super) index: u64,
    pub(super) driver_option: String,
    pub(super) virt_path: String,
    pub(super) is_direct: Option<bool>,
    pub(super) discard_unmap: bool,
    pub(super) aio: String,
    pub(super) queue_size: u32,
    pub(super) num_queues: usize,
    pub(super) logical_sector_size: u32,
    pub(super) physical_sector_size: u32,
    pub(super) serial_override: String,
    pub(super) logical_size: u64,
    pub(super) encoded_size: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) immutable_lower: Option<ImmutableRootfs>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ImmutableRootfs {
    pub(super) device_id: String,
    pub(super) index: u64,
    pub(super) driver_option: String,
    pub(super) virt_path: String,
    pub(super) is_direct: Option<bool>,
    pub(super) discard_unmap: bool,
    pub(super) aio: String,
    pub(super) queue_size: u32,
    pub(super) num_queues: usize,
    pub(super) logical_sector_size: u32,
    pub(super) physical_sector_size: u32,
    pub(super) serial_override: String,
    pub(super) source: ImmutableRootfsSource,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "lowercase", deny_unknown_fields)]
pub(super) enum ImmutableRootfsSource {
    Reference {
        size: u64,
    },
    Bundled {
        file: String,
        format: String,
        size: u64,
    },
}

#[derive(Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub(super) struct CheckpointOverlayUpper {
    pub(super) checkpoint_key: String,
    pub(super) file: String,
    pub(super) format: String,
    pub(super) size: u64,
}

#[derive(Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub(super) struct CheckpointManifest {
    pub(super) format_version: u32,
    #[serde(default, skip_serializing_if = "CheckpointMode::is_full_state")]
    pub(super) mode: CheckpointMode,
    pub(super) hypervisor: String,
    pub(super) tasks: Vec<CheckpointTask>,
    pub(super) rootfs: Vec<CheckpointRootfs>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(super) overlay_rootfs: Vec<CheckpointOverlayUpper>,
    pub(super) network_macs: Vec<[u8; 6]>,
    pub(super) vm_vcpus: u32,
    pub(super) vm_memory_mb: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) resource_baselines: Option<ResourceBaselines>,
    pub(super) vm_state: Vec<VmCheckpointArtifact>,
    pub(super) runtime_fingerprint: String,
}

pub(super) enum WritableLayerArtifactRef<'a> {
    ExternalBlock(&'a CheckpointRootfs),
    HostOverlay(&'a CheckpointOverlayUpper),
}

impl CheckpointManifest {
    pub(super) fn writable_artifact(
        &self,
        checkpoint_key: &str,
    ) -> Result<WritableLayerArtifactRef<'_>> {
        let position = self
            .tasks
            .iter()
            .position(|task| task.checkpoint_key == checkpoint_key)
            .ok_or_else(|| {
                CommonError::InvalidSandboxOperation(format!(
                    "checkpoint task {checkpoint_key} is absent from the manifest"
                ))
            })?;
        let expected = |single: &str, multi: &str| {
            if self.tasks.len() == 1 {
                format!("{WORKLOAD_CHECKPOINT_STORAGE}/{single}")
            } else {
                format!("{WORKLOAD_CHECKPOINT_STORAGE}/rootfs-{position}-{multi}")
            }
        };
        let blocks = self
            .rootfs
            .iter()
            .filter(|a| a.checkpoint_key == checkpoint_key)
            .collect::<Vec<_>>();
        let overlays = self
            .overlay_rootfs
            .iter()
            .filter(|a| a.checkpoint_key == checkpoint_key)
            .collect::<Vec<_>>();
        match (blocks.as_slice(), overlays.as_slice()) {
            ([artifact], []) if artifact.format == EXTERNAL_BLOCK_FORMAT
                && artifact.file == expected("rootfs-base.raw", "base.raw")
                => Ok(WritableLayerArtifactRef::ExternalBlock(artifact)),
            ([], [artifact]) if matches!(artifact.format.as_str(), HOST_OVERLAY_FORMAT | "pax-tar-with-overlay-xattrs-v1")
                && artifact.file == expected("rootfs-upper.tar", "upper.tar")
                => Ok(WritableLayerArtifactRef::HostOverlay(artifact)),
            _ => Err(CommonError::InvalidSandboxOperation(format!(
                "checkpoint task {checkpoint_key} must have exactly one valid writable rootfs artifact"
            )).into()),
        }
    }

    pub(super) fn load(checkpoint_path: &str) -> Result<Self> {
        let (state_path, manifest_path) = checkpoint_files(checkpoint_path)?;

        let manifest_metadata = fs::symlink_metadata(&manifest_path)?;
        if manifest_metadata.file_type().is_symlink() || !manifest_metadata.is_file() {
            return Err(CommonError::InvalidSandboxOperation(
                "checkpoint manifest is not a regular file".to_string(),
            )
            .into());
        }

        let mut manifest_file = fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&manifest_path)
            .map_err(|err| {
                CommonError::InvalidSandboxOperation(format!("open checkpoint manifest: {err}"))
            })?;

        let mut manifest_bytes = Vec::new();
        manifest_file
            .read_to_end(&mut manifest_bytes)
            .map_err(|err| {
                CommonError::InvalidSandboxOperation(format!("read checkpoint manifest: {err}"))
            })?;
        let manifest: Self = serde_json::from_slice(&manifest_bytes).map_err(|err| {
            #[derive(Deserialize)]
            struct Version {
                format_version: u32,
            }
            // Prefer a version error for manifests whose schema differs as well.
            if let Ok(version) = serde_json::from_slice::<Version>(&manifest_bytes) {
                if !matches!(
                    version.format_version,
                    WORKLOAD_CHECKPOINT_FORMAT_VERSION | WRITABLE_ROOTFS_CHECKPOINT_FORMAT_VERSION
                ) {
                    return Self::unsupported_versions(version.format_version);
                }
            }
            CommonError::InvalidSandboxOperation(format!("decode checkpoint manifest: {err}"))
        })?;

        let expected_version = match manifest.mode {
            CheckpointMode::FullState => WORKLOAD_CHECKPOINT_FORMAT_VERSION,
            CheckpointMode::ColdRootfs => WRITABLE_ROOTFS_CHECKPOINT_FORMAT_VERSION,
        };
        if manifest.format_version != expected_version {
            return Err(
                Self::unsupported_version(manifest.format_version, expected_version).into(),
            );
        }
        if manifest.mode == CheckpointMode::FullState {
            let state_metadata = fs::symlink_metadata(&state_path)?;
            if state_metadata.file_type().is_symlink() || !state_metadata.is_dir() {
                return Err(CommonError::InvalidSandboxOperation(
                    "VM checkpoint artifact path is not a directory".to_string(),
                )
                .into());
            }
            if !manifest.overlay_rootfs.is_empty() {
                return Err(CommonError::InvalidSandboxOperation(
                    "full-VM checkpoint contains OverlayFS upper artifacts".into(),
                )
                .into());
            }
        } else if !manifest.vm_state.is_empty()
            || !manifest.network_macs.is_empty()
            || manifest.vm_vcpus != 0
            || manifest.vm_memory_mb != 0
        {
            return Err(CommonError::InvalidSandboxOperation(
                "cold rootfs checkpoint contains VM runtime state".into(),
            )
            .into());
        }
        if manifest.mode == CheckpointMode::ColdRootfs {
            if manifest.tasks.is_empty()
                || manifest
                    .tasks
                    .iter()
                    .any(|task| task.base_image_sha256.is_none())
                || manifest.rootfs.len() + manifest.overlay_rootfs.len() != manifest.tasks.len()
            {
                return Err(CommonError::InvalidSandboxOperation(
                    "cold rootfs checkpoint has an invalid task or artifact inventory".into(),
                )
                .into());
            }
            for task in &manifest.tasks {
                manifest.writable_artifact(&task.checkpoint_key)?;
            }
        }

        Ok(manifest)
    }

    fn unsupported_version(version: u32, expected: u32) -> CommonError {
        CommonError::InvalidSandboxOperation(format!(
            "unsupported Kata checkpoint format {version}, expected {expected}"
        ))
    }

    fn unsupported_versions(version: u32) -> CommonError {
        CommonError::InvalidSandboxOperation(format!(
            "unsupported Kata checkpoint format {version}, expected {WORKLOAD_CHECKPOINT_FORMAT_VERSION} or {WRITABLE_ROOTFS_CHECKPOINT_FORMAT_VERSION}"
        ))
    }

    pub(super) fn publish(&self, path: &Path) -> Result<()> {
        let partial = path.with_extension("json.partial");
        let mut owned_identity = None;
        let result = (|| -> Result<()> {
            let mut file = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&partial)?;
            let metadata = file.metadata()?;
            let identity = (metadata.dev(), metadata.ino());
            owned_identity = Some(identity);
            file.write_all(&serde_json::to_vec_pretty(self)?)?;
            file.sync_all()?;
            // Close the partial before unlinking its name during publication.
            // Otherwise NFS may retain the open dentry as a temporary .nfs file.
            drop(file);
            publish_noreplace(&partial, path)?;
            fs::File::open(path.parent().unwrap())?.sync_all()?;

            Ok(())
        })();

        if result.is_err() {
            if let Some(identity) = owned_identity {
                remove_owned_file(&partial, identity);
                remove_owned_file(path, identity);
            }
        }

        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn manifest(vm_vcpus: u32, vm_memory_mb: u32) -> CheckpointManifest {
        CheckpointManifest {
            format_version: WORKLOAD_CHECKPOINT_FORMAT_VERSION,
            mode: CheckpointMode::FullState,
            hypervisor: hypervisor::HYPERVISOR_QEMU.to_string(),
            tasks: Vec::new(),
            rootfs: Vec::new(),
            overlay_rootfs: Vec::new(),
            network_macs: Vec::new(),
            vm_vcpus,
            vm_memory_mb,
            resource_baselines: None,
            vm_state: Vec::new(),
            runtime_fingerprint: "test".to_string(),
        }
    }

    #[test]
    fn published_manifest_preserves_instance_data() {
        let directory = tempfile::tempdir().unwrap();
        fs::create_dir(directory.path().join(WORKLOAD_CHECKPOINT_STATE)).unwrap();
        let path = directory.path().join(WORKLOAD_CHECKPOINT_MANIFEST);
        let mut original = manifest(2, 256);
        original.tasks.push(CheckpointTask {
            checkpoint_key: "checkpoint-task".into(),
            task_id: "source-task".into(),
            ..Default::default()
        });

        original.publish(&path).unwrap();
        let loaded = CheckpointManifest::load(directory.path().to_str().unwrap()).unwrap();

        assert_eq!(
            serde_json::to_value(&loaded).unwrap(),
            serde_json::to_value(&original).unwrap()
        );
        assert!(serde_json::to_value(&loaded)
            .unwrap()
            .get("template")
            .is_none());
        assert!(!path.with_extension("json.partial").exists());
    }

    #[test]
    fn load_rejects_other_manifest_versions() {
        let directory = tempfile::tempdir().unwrap();
        fs::create_dir(directory.path().join(WORKLOAD_CHECKPOINT_STATE)).unwrap();
        let path = directory.path().join(WORKLOAD_CHECKPOINT_MANIFEST);
        for version in [3, 4, 5, 6, 7, 8, 9] {
            let mut manifest = serde_json::to_value(manifest(1, 128)).unwrap();
            manifest["format_version"] = version.into();
            if version == 4 {
                manifest["dragonball_layout"] = serde_json::json!({"max_vcpus": 1});
            }
            if version == 9 {
                manifest["template"] = serde_json::Value::Null;
            }
            fs::write(&path, serde_json::to_vec(&manifest).unwrap()).unwrap();
            let error = CheckpointManifest::load(directory.path().to_str().unwrap())
                .err()
                .unwrap();
            assert!(error.to_string().contains(&format!(
                "unsupported Kata checkpoint format {version}, expected {WORKLOAD_CHECKPOINT_FORMAT_VERSION}"
            )));
        }
    }

    #[test]
    fn publish_never_replaces_manifest_or_partial() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join(WORKLOAD_CHECKPOINT_MANIFEST);
        fs::write(&path, b"existing manifest").unwrap();
        assert!(manifest(1, 128).publish(&path).is_err());
        assert_eq!(fs::read(&path).unwrap(), b"existing manifest");

        fs::remove_file(&path).unwrap();
        let partial = path.with_extension("json.partial");
        fs::write(&partial, b"existing partial").unwrap();
        assert!(manifest(1, 128).publish(&path).is_err());
        assert_eq!(fs::read(&partial).unwrap(), b"existing partial");
        assert!(!path.exists());
    }

    #[test]
    fn manifest_requires_vm_resource_topology_fields() {
        for field in ["vm_vcpus", "vm_memory_mb"] {
            let mut value = serde_json::to_value(manifest(1, 128)).unwrap();
            value.as_object_mut().unwrap().remove(field);
            let error = serde_json::from_value::<CheckpointManifest>(value)
                .err()
                .expect("missing VM topology field must be rejected");
            assert!(error
                .to_string()
                .contains(&format!("missing field `{field}`")));
        }
    }

    #[test]
    fn full_vm_v3_keeps_its_existing_wire_shape() {
        let value = serde_json::to_value(manifest(1, 128)).unwrap();
        assert_eq!(value["format_version"], 3);
        assert!(value.get("mode").is_none());
        assert!(value.get("overlay_rootfs").is_none());
    }

    #[test]
    fn cold_v4_loads_without_vm_state_directory() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join(WORKLOAD_CHECKPOINT_MANIFEST);
        let mut cold = manifest(0, 0);
        cold.format_version = WRITABLE_ROOTFS_CHECKPOINT_FORMAT_VERSION;
        cold.mode = CheckpointMode::ColdRootfs;
        cold.tasks.push(CheckpointTask {
            checkpoint_key: "app".into(),
            task_id: "source-app".into(),
            base_image_sha256: Some("a".repeat(64)),
            ..Default::default()
        });
        cold.overlay_rootfs.push(CheckpointOverlayUpper {
            checkpoint_key: "app".into(),
            file: "storage/rootfs-upper.tar".into(),
            format: HOST_OVERLAY_FORMAT.into(),
            size: 1,
        });
        cold.publish(&path).unwrap();
        let persisted: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert!(persisted["overlay_rootfs"][0].get("sha256").is_none());

        let loaded = CheckpointManifest::load(directory.path().to_str().unwrap()).unwrap();
        assert_eq!(loaded.mode, CheckpointMode::ColdRootfs);
        assert!(!directory.path().join(WORKLOAD_CHECKPOINT_STATE).exists());
    }
}
