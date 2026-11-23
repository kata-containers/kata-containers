// Copyright (c) 2026 Ant Group
//
// SPDX-License-Identifier: Apache-2.0

use crate::sandbox::VirtSandbox;
use anyhow::{anyhow, Context, Result};
use common::error::Error as CommonError;
use hypervisor::VmSaveResult;
use persist::sandbox_persist::Persist;
use ring::digest::{Context as Sha256Context, SHA256};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashSet,
    ffi::OsStr,
    fs::{self, DirBuilder},
    io::{BufReader, Read},
    os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt},
    path::{Component, Path, PathBuf},
};
mod copy;
mod worker;

pub(super) use copy::{clone_verified_artifacts, RestoreArtifact};
pub(super) use worker::{
    run_artifact_worker, RESTORE_ARTIFACT_CONCURRENCY, RESTORE_ARTIFACT_SEMAPHORE,
};
pub(super) mod rootfs;

#[cfg(all(
    feature = "dragonball",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
pub(super) mod sparse_memory;
pub(super) mod vm;

pub(super) const IMMUTABLE_ROOTFS_OPTION: &str = "io.katacontainers.checkpoint.rootfs.immutable";
pub(super) const VM_ARTIFACT_RAW_FORMAT: &str = "raw";

pub(super) fn restore_artifact_dir(root: &Path, sandbox_id: &str) -> Result<PathBuf> {
    if !root.is_absolute()
        || root == Path::new("/")
        || root
            .components()
            .any(|part| !matches!(part, Component::RootDir | Component::Normal(_)))
    {
        return Err(CommonError::InvalidSandboxOperation(
            "restore root must be an absolute directory".to_string(),
        )
        .into());
    }

    let sandbox_path = Path::new(sandbox_id);
    let mut components = sandbox_path.components();
    if !matches!(
        components.next(),
        Some(std::path::Component::Normal(component))
            if component == OsStr::new(sandbox_id)
    ) || components.next().is_some()
    {
        return Err(CommonError::InvalidSandboxOperation(
            "sandbox id is not a safe restore path component".to_string(),
        )
        .into());
    }

    Ok(root.join(sandbox_path))
}

impl VirtSandbox {
    pub(super) async fn create_private_restore_dir(
        &self,
        path: &Path,
        create_root: bool,
    ) -> Result<()> {
        let root = path
            .parent()
            .ok_or_else(|| anyhow!("restore path has no parent directory"))?;

        match fs::symlink_metadata(root) {
            Ok(metadata) if !metadata.file_type().is_symlink() && metadata.is_dir() => {}
            Ok(_) => {
                return Err(CommonError::InvalidSandboxOperation(
                    "private restore root is not a non-symlink directory".to_string(),
                )
                .into())
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound && !create_root => {
                return Err(CommonError::InvalidSandboxOperation(format!(
                    "configured restore root {} does not exist",
                    root.display()
                ))
                .into())
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                match DirBuilder::new().recursive(true).mode(0o700).create(root) {
                    Ok(()) => {}
                    Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
                        let metadata = fs::symlink_metadata(root)
                            .context("inspect concurrently created private restore root")?;
                        if metadata.file_type().is_symlink() || !metadata.is_dir() {
                            return Err(CommonError::InvalidSandboxOperation(
                                "private restore root is not a non-symlink directory".to_string(),
                            )
                            .into());
                        }
                    }
                    Err(err) => return Err(err).context("create private restore root"),
                }
            }
            Err(err) => return Err(err).context("inspect private restore root"),
        }

        let metadata = fs::symlink_metadata(root)?;
        if metadata.uid() != nix::unistd::geteuid().as_raw()
            || metadata.permissions().mode() & 0o022 != 0
        {
            return Err(CommonError::InvalidSandboxOperation(
                "restore root must be owned by the shim and not writable by other users"
                    .to_string(),
            )
            .into());
        }

        match fs::symlink_metadata(path) {
            Ok(_) => return Err(anyhow!("private restore artifact directory already exists")),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => return Err(err).context("inspect private restore artifact directory"),
        }

        // Record cleanup intent before creating files so a dead shim leaves
        // enough state for the delete process to remove its private artifacts.
        self.restore_state
            .write()
            .await
            .set_artifact_dir(path.to_path_buf());
        self.save()
            .await
            .context("save private restore cleanup path")?;

        DirBuilder::new()
            .mode(0o700)
            .create(path)
            .context("create private restore artifact directory")
    }

    pub(super) fn remove_private_restore_dir(path: &Path) -> Result<()> {
        let metadata = match fs::symlink_metadata(path) {
            Ok(metadata) => metadata,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(err) => return Err(err).context("inspect private restore artifacts"),
        };

        if metadata.file_type().is_symlink() {
            fs::remove_file(path).context("remove private restore artifact symlink")
        } else if metadata.is_dir() {
            fs::remove_dir_all(path).context("remove private restore artifacts")
        } else {
            Err(CommonError::InvalidSandboxOperation(format!(
                "private restore artifact path {} is not a directory",
                path.display()
            ))
            .into())
        }
    }

    pub(in crate::sandbox) async fn cleanup_restore_files(&self) -> Result<()> {
        let path = self.restore_state.read().await.artifact_dir();
        let Some(path) = path else {
            return Ok(());
        };

        // A timed-out Restore drops its async future, but spawn_blocking workers
        // continue. Hold every permit while removing private artifacts so cleanup
        // cannot race a copy or verification worker.
        let _artifact_permits = RESTORE_ARTIFACT_SEMAPHORE
            .acquire_many(RESTORE_ARTIFACT_CONCURRENCY as u32)
            .await
            .context("wait for private restore artifact workers")?;

        Self::remove_private_restore_dir(&path)?;
        self.restore_state.write().await.reset();

        Ok(())
    }
}

pub(super) fn collect_vm_artifacts(
    state_dir: &Path,
    encoded: &std::collections::HashMap<PathBuf, EncodedArtifact>,
) -> Result<Vec<VmCheckpointArtifact>> {
    let mut entries = fs::read_dir(state_dir)?.collect::<std::io::Result<Vec<_>>>()?;
    entries.sort_by_key(|entry| entry.file_name());
    if entries.is_empty() {
        return Err(ArtifactError::Invalid(
            "hypervisor produced no VM checkpoint artifacts".into(),
        )
        .into());
    }

    let mut artifacts = Vec::with_capacity(entries.len());
    for entry in entries {
        let path = entry.path();
        let metadata = fs::symlink_metadata(&path)?;
        if metadata.file_type().is_symlink() || !metadata.is_file() {
            return Err(ArtifactError::Invalid(format!(
                "VM checkpoint artifact {} is not a regular file",
                path.display()
            ))
            .into());
        }

        fs::set_permissions(&path, fs::Permissions::from_mode(0o400))?;

        let file = entry.file_name().to_string_lossy().to_string();
        let artifact = if let Some(encoded) = encoded.get(&path) {
            VmCheckpointArtifact {
                file,
                format: encoded.format.clone(),
                logical_size: encoded.logical_size,
                encoded_size: encoded.encoded_size,
                sha256: encoded.sha256.clone(),
            }
        } else {
            let (size, sha256) = file_integrity(&path)?;
            VmCheckpointArtifact {
                file,
                format: VM_ARTIFACT_RAW_FORMAT.into(),
                logical_size: size,
                encoded_size: size,
                sha256,
            }
        };
        artifacts.push(artifact);
    }

    fs::File::open(state_dir)?.sync_all()?;

    Ok(artifacts)
}

/// A native VM artifact, with a single file name relative to the VM directory.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct VmCheckpointArtifact {
    pub file: String,
    pub format: String,
    pub logical_size: u64,
    pub encoded_size: u64,
    pub sha256: String,
}

/// Check generic native artifact metadata without interpreting backend formats.
pub(super) fn validate_artifacts(artifacts: &[VmCheckpointArtifact]) -> Result<()> {
    if artifacts.is_empty() {
        return Err(ArtifactError::Invalid("checkpoint has no VM state artifacts".into()).into());
    }
    let mut names = HashSet::new();
    for artifact in artifacts {
        let mut path = Path::new(&artifact.file).components();
        if !matches!(path.next(), Some(std::path::Component::Normal(_))) || path.next().is_some() {
            return Err(
                ArtifactError::Invalid("invalid VM checkpoint artifact path".into()).into(),
            );
        }

        if !names.insert(&artifact.file) {
            return Err(ArtifactError::Invalid("duplicate VM checkpoint artifact".into()).into());
        }

        if artifact.logical_size == 0
            || artifact.encoded_size == 0
            || artifact.sha256.len() != 64
            || !artifact.sha256.bytes().all(|byte| byte.is_ascii_hexdigit())
        {
            return Err(ArtifactError::Invalid(
                "checkpoint VM artifact has invalid size or SHA-256".into(),
            )
            .into());
        }
    }

    Ok(())
}

pub(super) fn inspect_source(
    source_dir: &Path,
    artifact: &VmCheckpointArtifact,
) -> Result<PathBuf> {
    let source = source_dir.join(&artifact.file);
    let metadata = fs::symlink_metadata(&source)?;
    if metadata.file_type().is_symlink()
        || !metadata.is_file()
        || metadata.permissions().mode() & 0o222 != 0
        || metadata.len() != artifact.encoded_size
    {
        return Err(ArtifactError::Invalid(format!(
            "VM checkpoint artifact {} is invalid",
            source.display()
        ))
        .into());
    }

    Ok(source)
}

/// Metadata already computed while a backend encoded a native artifact.
pub(super) struct EncodedArtifact {
    pub format: String,
    pub logical_size: u64,
    pub encoded_size: u64,
    pub sha256: String,
}

#[derive(Debug, thiserror::Error)]
pub(super) enum ArtifactError {
    #[error("{0}")]
    Invalid(String),
}

pub(super) fn file_integrity(path: &Path) -> Result<(u64, String)> {
    let file =
        fs::File::open(path).context(format!("open checkpoint artifact {}", path.display()))?;
    let size = file
        .metadata()
        .context(format!("inspect checkpoint artifact {}", path.display()))?
        .len();

    let mut reader = BufReader::new(file);
    let mut hasher = Sha256Context::new(&SHA256);

    // This helper runs from Tokio worker tasks whose stacks are small.
    // Keep the large I/O buffer on the heap to avoid aborting a deeply
    // nested Restore call with a worker-stack overflow.
    let mut buffer = vec![0_u8; 1024 * 1024];
    loop {
        let count = reader
            .read(&mut buffer)
            .context(format!("read checkpoint artifact {}", path.display()))?;
        if count == 0 {
            break;
        }

        hasher.update(&buffer[..count]);
    }

    let digest = hasher.finish();
    let sha256 = digest
        .as_ref()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();

    Ok((size, sha256))
}

pub(super) fn validate_raw_save(saved: &VmSaveResult) -> Result<()> {
    if saved.transient_memory.is_some()
        || saved.delta_ranges.is_some()
        || saved.memory_base.is_some()
    {
        return Err(anyhow!("raw VM save returned a native memory capture"));
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_inventory_rejects_paths_duplicates_and_unknown_fields() {
        let artifact = VmCheckpointArtifact {
            file: "memory".into(),
            format: VM_ARTIFACT_RAW_FORMAT.into(),
            logical_size: 128,
            encoded_size: 128,
            sha256: "a".repeat(64),
        };
        for file in ["../memory", "/memory", "vm/memory", ".", ""] {
            let mut invalid = artifact.clone();
            invalid.file = file.into();
            assert!(validate_artifacts(&[invalid]).is_err());
        }
        assert!(validate_artifacts(&[artifact.clone(), artifact.clone()]).is_err());
        let mut value = serde_json::to_value(&artifact).unwrap();
        value
            .as_object_mut()
            .unwrap()
            .insert("unknown".into(), serde_json::json!(true));
        assert!(serde_json::from_value::<VmCheckpointArtifact>(value).is_err());
    }

    #[test]
    fn template_save_rejects_transient_memory() {
        VmSaveResult::default().validate_template().unwrap();
        let saved = VmSaveResult {
            transient_memory: Some(tempfile::tempfile().unwrap()),
            ..Default::default()
        };
        assert!(saved.validate_template().is_err());
    }
}
