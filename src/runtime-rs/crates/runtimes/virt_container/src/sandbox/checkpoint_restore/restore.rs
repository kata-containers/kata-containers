// Copyright (c) 2026 Ant Group
//
// SPDX-License-Identifier: Apache-2.0

use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    time::Instant,
};

use anyhow::{anyhow, Context, Result};
use common::{
    error::Error as CommonError,
    types::{
        PrepareRestoreOptions, RestoreSandboxInfo, RestoreSandboxRequest, RestoredSandboxTask,
    },
};

use crate::sandbox::VirtSandbox;

use super::{
    artifacts::{self, rootfs, vm},
    manifest::CheckpointManifest,
    PendingRestore, RestoreBoot,
};

const DEFAULT_RESTORE_ROOT: &str = "/var/lib/kata-containers/restore";

fn restore_root(checkpoint: &Path, configured: &str, rootless: bool) -> Result<PathBuf> {
    if !configured.is_empty() {
        return Ok(PathBuf::from(configured));
    }
    if rootless {
        let parent = checkpoint.parent().ok_or_else(|| {
            CommonError::InvalidSandboxOperation(
                "checkpoint path has no parent directory".to_string(),
            )
        })?;
        return Ok(parent.join(".kata-restore"));
    }
    Ok(PathBuf::from(DEFAULT_RESTORE_ROOT))
}

impl VirtSandbox {
    pub(super) async fn prepare_restore_request(
        &self,
        options: &PrepareRestoreOptions,
    ) -> Result<()> {
        if options.checkpoint_path.is_empty() {
            return Err(CommonError::InvalidSandboxOperation(
                "restore checkpoint path is empty".to_string(),
            )
            .into());
        }

        let mut state = self.restore_state.write().await;
        if state.is_restoring() {
            return Err(CommonError::InvalidSandboxOperation(
                "sandbox restore is already prepared".to_string(),
            )
            .into());
        }

        state.set_prepare(options.clone());

        Ok(())
    }

    pub(super) async fn restore_workload(
        &self,
        req: &RestoreSandboxRequest,
    ) -> Result<RestoreSandboxInfo> {
        let started = Instant::now();
        let info = self.rebind_restore(req).await?;
        info!(
            sl!(),
            "restore rebind completed";
            "elapsed_us" => started.elapsed().as_micros(),
        );

        Ok(info)
    }

    pub(in crate::sandbox) async fn prepare_restore_start(&self) -> Result<()> {
        let prepare = self
            .restore_state
            .write()
            .await
            .take_prepare()
            .ok_or_else(|| {
                CommonError::InvalidSandboxOperation(
                    "sandbox restore preparation is unavailable".to_string(),
                )
            })?;

        let manifest = self.load_restore_manifest(&prepare.checkpoint_path).await?;
        let sandbox_config = self
            .sandbox_config
            .as_ref()
            .ok_or_else(|| anyhow!("sandbox config is missing"))?;

        let checkpoint_root = Path::new(&prepare.checkpoint_path);

        debug!(sl!(), "create restore rootfs overlay");

        let config = self.resource_manager.config().await;
        let rootless = config
            .hypervisor
            .get(&config.runtime.hypervisor_name)
            .is_some_and(|hypervisor| hypervisor.security_info.rootless);
        let root = restore_root(checkpoint_root, &config.runtime.restore_root, rootless)?;
        let restore_dir = artifacts::restore_artifact_dir(&root, &sandbox_config.sandbox_id)?;
        let is_dragonball = manifest.hypervisor == hypervisor::HYPERVISOR_DRAGONBALL;

        self.create_private_restore_dir(&restore_dir, config.runtime.restore_root.is_empty())
            .await?;

        // Runtime compatibility and private artifact preparation are independent.
        // Wait for every blocking worker to settle before returning an error so
        // rollback cannot race an in-flight copy or verification.
        let artifacts = async {
            let (blocks, state_dir) = tokio::join!(
                rootfs::restore_rootfs_artifacts(
                    checkpoint_root,
                    &manifest.tasks,
                    &prepare.options,
                    &manifest.rootfs,
                    &restore_dir,
                    !is_dragonball
                ),
                vm::restore_vm_artifacts(
                    &manifest.hypervisor,
                    checkpoint_root,
                    &manifest.vm_state,
                    &restore_dir,
                    hypervisor::VmResourceTopology {
                        vcpus: manifest.vm_vcpus,
                        memory_mb: manifest.vm_memory_mb,
                    },
                ),
            );

            let blocks = blocks.context("restore managed rootfs artifacts")?;
            let state_dir = state_dir.context("restore VM state artifacts")?;

            Ok::<_, anyhow::Error>((blocks, state_dir))
        };

        let (runtime_check, artifacts) = tokio::join!(
            self.verify_runtime_fingerprint(&manifest, &prepare.options),
            artifacts,
        );

        runtime_check?;

        let (mut blocks, state_dir) = artifacts?;
        blocks.sort_by_key(|block| block.config.index);

        let options = hypervisor::VmRestoreOptions {
            state_path: state_dir,
            network_macs: manifest.network_macs.clone(),
            resource_topology: hypervisor::VmResourceTopology {
                vcpus: manifest.vm_vcpus,
                memory_mb: manifest.vm_memory_mb,
            },
        };

        {
            let mut state = self.restore_state.write().await;
            state.set_pending(PendingRestore {
                boot: Some(RestoreBoot { options, blocks }),
                checkpoint_path: prepare.checkpoint_path,
                options: prepare.options,
                manifest,
            });
        }

        Ok(())
    }

    async fn rebind_restore(&self, req: &RestoreSandboxRequest) -> Result<RestoreSandboxInfo> {
        let pending = self
            .restore_state
            .write()
            .await
            .take_pending()
            .ok_or_else(|| {
                CommonError::InvalidSandboxOperation(
                    "sandbox restore state is unavailable".to_string(),
                )
            })?;

        if pending.checkpoint_path != req.checkpoint_path || pending.options != req.options {
            return Err(CommonError::InvalidSandboxOperation(
                "restore request does not match prepared checkpoint".to_string(),
            )
            .into());
        }

        if pending.boot.is_some() {
            return Err(CommonError::SandboxOperationPrecondition(
                "restored VM has not consumed its prepared boot state".to_string(),
            )
            .into());
        }

        let (mappings, tasks) = map_restore_tasks(req, &pending.manifest)?;

        self.agent
            .rebind_sandbox(agent::RebindSandboxRequest {
                sandbox_id: self.sid.clone(),
                containers: mappings,
                hostname: req.sandbox_config.hostname.clone(),
                dns: req.sandbox_config.dns.clone(),
            })
            .await
            .map_err(|err| {
                if agent::is_failed_precondition(&err) {
                    CommonError::SandboxOperationPrecondition(format!(
                        "restored guest rejected sandbox/task rebinding: {err:#}"
                    ))
                    .into()
                } else {
                    err.context("rebind restored guest sandbox and task ids")
                }
            })?;

        self.start_restore_watchers().await;

        Ok(RestoreSandboxInfo { tasks })
    }
}

fn map_restore_tasks(
    req: &RestoreSandboxRequest,
    manifest: &CheckpointManifest,
) -> Result<(Vec<agent::ContainerIDMapping>, Vec<RestoredSandboxTask>)> {
    if manifest.tasks.len() != req.tasks.len() || req.tasks.is_empty() {
        return Err(CommonError::InvalidSandboxOperation(
            "restore task inventory does not match checkpoint".to_string(),
        )
        .into());
    }

    let source_tasks = manifest
        .tasks
        .iter()
        .map(|task| (task.checkpoint_key.as_str(), task.task_id.as_str()))
        .collect::<HashMap<_, _>>();

    if source_tasks.len() != manifest.tasks.len() {
        return Err(CommonError::InvalidSandboxOperation(
            "checkpoint contains duplicate task keys".to_string(),
        )
        .into());
    }

    let source_rootfs = manifest
        .rootfs
        .iter()
        .map(|rootfs| (rootfs.checkpoint_key.as_str(), rootfs))
        .collect::<HashMap<_, _>>();

    if source_rootfs.len() != manifest.rootfs.len()
        || source_rootfs.len() != source_tasks.len()
        || source_rootfs.values().any(|rootfs| {
            rootfs.device_id.is_empty()
                || rootfs
                    .immutable_lower
                    .as_ref()
                    .is_some_and(|lower| lower.device_id.is_empty())
        })
    {
        return Err(CommonError::InvalidSandboxOperation(
            "checkpoint contains invalid rootfs inventory".to_string(),
        )
        .into());
    }

    let task_count = req.tasks.len();
    let mut mappings = Vec::with_capacity(task_count);
    let mut tasks = Vec::with_capacity(task_count);
    let mut restore_keys = HashSet::with_capacity(task_count);
    let mut new_ids = HashSet::with_capacity(task_count);

    for task in &req.tasks {
        if task.checkpoint_key.is_empty() || !restore_keys.insert(task.checkpoint_key.as_str()) {
            return Err(CommonError::InvalidSandboxOperation(
                "invalid or duplicate restore checkpoint key".to_string(),
            )
            .into());
        }

        let old_id = source_tasks
            .get(task.checkpoint_key.as_str())
            .ok_or_else(|| {
                CommonError::InvalidSandboxOperation(format!(
                    "restore task key {} is absent",
                    task.checkpoint_key
                ))
            })?;

        let rootfs = source_rootfs
            .get(task.checkpoint_key.as_str())
            .ok_or_else(|| {
                CommonError::InvalidSandboxOperation(format!(
                    "restore task key {} has no rootfs",
                    task.checkpoint_key
                ))
            })?;

        if task.task_id.is_empty() || !new_ids.insert(task.task_id.as_str()) {
            return Err(CommonError::InvalidSandboxOperation(format!(
                "invalid or duplicate restored task id {}",
                task.task_id
            ))
            .into());
        }

        let mut rootfs_device_ids =
            Vec::with_capacity(1 + usize::from(rootfs.immutable_lower.is_some()));
        rootfs_device_ids.push(rootfs.device_id.clone());
        if let Some(lower) = &rootfs.immutable_lower {
            rootfs_device_ids.push(lower.device_id.clone());
        }

        // Process and resource config is already in the checkpointed guest.
        mappings.push(agent::ContainerIDMapping {
            old_id: (*old_id).to_string(),
            new_id: task.task_id.clone(),
        });

        tasks.push(RestoredSandboxTask {
            checkpoint_key: task.checkpoint_key.clone(),
            task_id: task.task_id.clone(),
            rootfs_device_ids,
        });
    }

    Ok((mappings, tasks))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn restore_inventory() -> (RestoreSandboxRequest, CheckpointManifest) {
        let rootfs = |key: &str| {
            serde_json::json!({
                "checkpoint_key": key, "file": format!("storage/{key}.sparse"),
                "format": "kata-sparse-raw-v1", "device_id": format!("dev-{key}"),
                "index": 1, "driver_option": "virtio-blk", "virt_path": "/dev/vdb",
                "is_direct": null, "discard_unmap": false, "aio": "threads",
                "queue_size": 128, "num_queues": 1, "logical_sector_size": 512,
                "physical_sector_size": 512, "serial_override": "",
                "logical_size": 4096, "encoded_size": 32, "sha256": "a".repeat(64)
            })
        };
        let mut a = rootfs("a");
        a["immutable_lower"] = serde_json::json!({
            "device_id": "lower-a", "index": 2, "driver_option": "virtio-blk",
            "virt_path": "/dev/vdc", "is_direct": null, "discard_unmap": false,
            "aio": "threads", "queue_size": 128, "num_queues": 1,
            "logical_sector_size": 512, "physical_sector_size": 512,
            "serial_override": "", "size": 4096, "sha256": "b".repeat(64)
        });
        let manifest = serde_json::from_value(serde_json::json!({
            "format_version": 16, "hypervisor": "qemu",
            "tasks": [
                {"checkpoint_key": "a", "task_id": "old-a"},
                {"checkpoint_key": "b", "task_id": "old-b"}
            ],
            "rootfs": [a, rootfs("b")], "network_macs": [],
            "vm_vcpus": 1, "vm_memory_mb": 128, "vm_state": [],
            "runtime_fingerprint": "test"
        }))
        .unwrap();
        let request = RestoreSandboxRequest {
            sandbox_config: common::types::SandboxConfig {
                sandbox_id: "inventory-test".into(),
                hostname: "inventory-test".into(),
                dns: Vec::new(),
                network_env: common::SandboxNetworkEnv::default(),
                annotations: HashMap::new(),
                hooks: None,
                state: runtime_spec::State {
                    version: Default::default(),
                    id: String::new(),
                    status: runtime_spec::ContainerState::Creating,
                    pid: 0,
                    bundle: String::new(),
                    annotations: Default::default(),
                },
                shm_size: 0,
                config_path: None,
            },
            checkpoint_path: "/unused-inventory-test".into(),
            options: HashMap::new(),
            tasks: ["b", "a"]
                .iter()
                .map(|&key| common::types::SandboxRestoreTask {
                    checkpoint_key: key.into(),
                    task_id: format!("new-{key}"),
                })
                .collect(),
            operation_timeout: None,
        };
        (request, manifest)
    }

    #[test]
    fn restore_mapping_preserves_task_order() {
        let (request, manifest) = restore_inventory();
        let (mappings, tasks) = map_restore_tasks(&request, &manifest).unwrap();
        assert_eq!(
            mappings
                .iter()
                .map(|mapping| (mapping.old_id.as_str(), mapping.new_id.as_str()))
                .collect::<Vec<_>>(),
            [("old-b", "new-b"), ("old-a", "new-a")]
        );
        assert_eq!(
            tasks
                .iter()
                .map(|task| (task.checkpoint_key.as_str(), task.task_id.as_str()))
                .collect::<Vec<_>>(),
            [("b", "new-b"), ("a", "new-a")]
        );
        assert_eq!(tasks[0].rootfs_device_ids, ["dev-b"]);
        assert_eq!(tasks[1].rootfs_device_ids, ["dev-a", "lower-a"]);
    }

    #[test]
    fn restore_mapping_preserves_error_order() {
        for case in 0..16 {
            let (mut request, mut manifest) = restore_inventory();
            let expected = match case {
                0 => {
                    request.tasks.pop();
                    "restore task inventory does not match checkpoint"
                }
                1 => {
                    request.tasks.clear();
                    manifest.tasks.clear();
                    manifest.rootfs.clear();
                    "restore task inventory does not match checkpoint"
                }
                2 => {
                    manifest.tasks[1].checkpoint_key = "a".into();
                    "checkpoint contains duplicate task keys"
                }
                3 => {
                    manifest.rootfs.pop();
                    "checkpoint contains invalid rootfs inventory"
                }
                4 => {
                    manifest.rootfs[1].checkpoint_key = "a".into();
                    "checkpoint contains invalid rootfs inventory"
                }
                5 => {
                    manifest.rootfs[0].device_id.clear();
                    "checkpoint contains invalid rootfs inventory"
                }
                6 => {
                    manifest.rootfs[0]
                        .immutable_lower
                        .as_mut()
                        .unwrap()
                        .device_id
                        .clear();
                    "checkpoint contains invalid rootfs inventory"
                }
                7 => {
                    request.tasks[0].checkpoint_key = "missing".into();
                    "restore task key missing is absent"
                }
                8 => {
                    manifest.rootfs[0].checkpoint_key = "missing".into();
                    "restore task key a has no rootfs"
                }
                9 => {
                    request.tasks[0].task_id.clear();
                    "invalid or duplicate restored task id"
                }
                10 => {
                    request.tasks[1].task_id = request.tasks[0].task_id.clone();
                    "invalid or duplicate restored task id"
                }
                11 => {
                    manifest.rootfs[0].device_id.clear();
                    request.tasks[0].checkpoint_key = "missing".into();
                    "checkpoint contains invalid rootfs inventory"
                }
                12 => {
                    request.tasks[0].checkpoint_key = "missing".into();
                    request.tasks[0].task_id.clear();
                    "restore task key missing is absent"
                }
                13 => {
                    manifest.rootfs[1].checkpoint_key = "a".into();
                    manifest.rootfs[0].device_id.clear();
                    "checkpoint contains invalid rootfs inventory"
                }
                14 => {
                    request.tasks.pop();
                    manifest.tasks[1].checkpoint_key = "a".into();
                    "restore task inventory does not match checkpoint"
                }
                15 => {
                    request.tasks[1].checkpoint_key = request.tasks[0].checkpoint_key.clone();
                    "invalid or duplicate restore checkpoint key"
                }
                _ => unreachable!(),
            };
            let error = map_restore_tasks(&request, &manifest)
                .err()
                .expect("invalid inventory must be rejected");
            assert!(matches!(
                error.downcast_ref::<CommonError>(),
                Some(CommonError::InvalidSandboxOperation(_))
            ));
            assert!(
                error.to_string().contains(expected),
                "case {}: {}",
                case,
                error
            );
        }
    }

    #[test]
    fn restore_dir_uses_configured_root() {
        let sandbox_id = "0123456789abcdef";
        let checkpoint = Path::new("/checkpoints/source");
        assert_eq!(
            restore_root(checkpoint, "", false).unwrap(),
            Path::new(DEFAULT_RESTORE_ROOT)
        );
        assert_eq!(
            restore_root(checkpoint, "", true).unwrap(),
            Path::new("/checkpoints/.kata-restore")
        );
        assert_eq!(
            restore_root(checkpoint, "/data/kata/restore", true).unwrap(),
            Path::new("/data/kata/restore")
        );
        assert_eq!(
            artifacts::restore_artifact_dir(Path::new(DEFAULT_RESTORE_ROOT), sandbox_id).unwrap(),
            Path::new(DEFAULT_RESTORE_ROOT).join(sandbox_id)
        );
        assert_eq!(
            artifacts::restore_artifact_dir(Path::new("/data/kata/restore"), sandbox_id).unwrap(),
            Path::new("/data/kata/restore").join(sandbox_id)
        );
        assert!(
            artifacts::restore_artifact_dir(Path::new("relative/restore"), sandbox_id).is_err()
        );
        assert!(
            artifacts::restore_artifact_dir(Path::new("/data/../restore"), sandbox_id).is_err()
        );
    }

    #[tokio::test]
    async fn recovered_sandbox_removes_saved_private_artifacts() {
        use crate::sandbox::SandboxRestoreArgs;
        use crate::sandbox_persist::SandboxState;
        use persist::sandbox_persist::Persist;
        use std::fs;

        let directory = tempfile::tempdir().unwrap();
        let checkpoint = directory.path().join("checkpoint");
        fs::create_dir(&checkpoint).unwrap();
        fs::write(checkpoint.join("manifest.json"), b"keep checkpoint").unwrap();
        let restore_root = directory.path().join(".kata-restore");
        let private = artifacts::restore_artifact_dir(&restore_root, "0123456789abcdef").unwrap();
        fs::create_dir_all(&private).unwrap();
        fs::write(private.join("rootfs.raw"), b"private rootfs").unwrap();

        let mut saved: SandboxState = serde_json::from_str(include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/testdata/legacy-state.json"
        )))
        .unwrap();
        saved.restore_artifact_dir = Some(private.clone());
        let bytes = serde_json::to_vec(&saved).unwrap();
        drop(saved);

        let recovered = VirtSandbox::restore(
            SandboxRestoreArgs {
                sid: "0123456789abcdef".into(),
                toml_config: kata_types::config::TomlConfig::default(),
                sender: tokio::sync::mpsc::channel(1).0,
            },
            serde_json::from_slice(&bytes).unwrap(),
        )
        .await
        .unwrap();
        let missing = directory.path().join("missing").join("0123456789abcdef");
        assert!(recovered
            .create_private_restore_dir(&missing, false)
            .await
            .is_err());
        assert!(!missing.exists());

        use std::os::unix::fs::PermissionsExt;
        let insecure = directory.path().join("insecure");
        fs::create_dir(&insecure).unwrap();
        fs::set_permissions(&insecure, fs::Permissions::from_mode(0o777)).unwrap();
        assert!(recovered
            .create_private_restore_dir(&insecure.join("0123456789abcdef"), false)
            .await
            .is_err());

        recovered.cleanup_restore_files().await.unwrap();

        assert!(!private.exists());
        assert!(restore_root.is_dir());
        assert!(checkpoint.join("manifest.json").is_file());
        assert!(recovered
            .restore_state
            .read()
            .await
            .artifact_dir()
            .is_none());
        recovered.cleanup_restore_files().await.unwrap();
    }
}
