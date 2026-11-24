// Copyright (c) 2026 Ant Group
//
// SPDX-License-Identifier: Apache-2.0

mod copy;
pub(super) mod rootfs;
#[cfg(all(
    feature = "dragonball",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
pub(super) mod sparse_memory;
pub(super) mod vm;
mod worker;

use std::{fs, os::unix::fs::MetadataExt, path::Path};

use anyhow::Result;

pub(super) use copy::{restore_private_artifacts, RestoreArtifact};
pub(super) use worker::{
    run_artifact_worker, RESTORE_ARTIFACT_CONCURRENCY, RESTORE_ARTIFACT_SEMAPHORE,
};

pub(super) fn publish_noreplace(partial: &Path, destination: &Path) -> Result<()> {
    let metadata = fs::symlink_metadata(partial)?;
    let identity = (metadata.dev(), metadata.ino());
    let result = (|| -> Result<()> {
        fs::hard_link(partial, destination)?;
        fs::remove_file(partial)?;
        Ok(())
    })();
    if result.is_err() {
        remove_owned_file(partial, identity);
        remove_owned_file(destination, identity);
    }
    result
}

pub(super) fn remove_owned_file(path: &Path, identity: (u64, u64)) {
    if fs::symlink_metadata(path).is_ok_and(|metadata| (metadata.dev(), metadata.ino()) == identity)
    {
        let _ = fs::remove_file(path);
    }
}

#[derive(Debug, thiserror::Error)]
pub(super) enum ArtifactError {
    #[error("{0}")]
    Invalid(String),
}
