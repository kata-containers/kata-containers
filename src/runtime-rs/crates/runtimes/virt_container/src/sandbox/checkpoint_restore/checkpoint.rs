// Copyright (c) 2026 Ant Group
//
// SPDX-License-Identifier: Apache-2.0

use std::{fs, path::Path, time::Instant};

use anyhow::{anyhow, Context, Result};
use common::{
    error::Error as CommonError,
    types::{CheckpointSandboxRequest, SandboxCheckpointTask},
};
use hypervisor::{VmCheckpointTimeout, VmSaveOptions, VmSaveResult};

use crate::sandbox::VirtSandbox;

use super::{
    artifacts::{rootfs, vm},
    checkpoint_files,
    identity::uses_source_layout,
    manifest::{
        CheckpointManifest, CheckpointTask, WORKLOAD_CHECKPOINT_FORMAT_VERSION,
        WORKLOAD_CHECKPOINT_STATE, WORKLOAD_CHECKPOINT_STORAGE,
    },
    validation::CheckpointInventoryValidation,
};

// Keep the saved memory handles alive until VM recovery has been attempted,
// even when capturing the rootfs fails.
pub(super) struct PausedVmSave<T = VmSaveResult> {
    vm: T,
    rootfs: Result<rootfs::SavedRootfs>,
}

impl<T> PausedVmSave<T> {
    pub(super) fn into_result(self) -> Result<(rootfs::SavedRootfs, T)> {
        let Self { vm, rootfs } = self;
        rootfs.map(|rootfs| (rootfs, vm))
    }
}

impl VirtSandbox {
    pub(super) async fn checkpoint_workload(
        &self,
        req: &CheckpointSandboxRequest,
        owns_output: &mut bool,
    ) -> Result<()> {
        let started = Instant::now();

        // Re-read the resource inventory after tasks are frozen. Static request
        // validation was already completed before the transaction paused them.
        let network_macs = CheckpointInventoryValidation {
            request: req,
            resources: self.resource_manager.as_ref(),
        }
        .validate()
        .await?;

        let (state_path, manifest_path) = checkpoint_files(&req.output_path)?;
        fs::create_dir(&state_path).context("create VM checkpoint directory")?;
        *owns_output = true;

        let hypervisor_name = self
            .resource_manager
            .config()
            .await
            .runtime
            .hypervisor_name
            .clone();

        // Pin immutable lowers before pausing the VM. Their potentially large
        // copies are deferred until the VM and Agent have recovered.
        let rootfs = self
            .prepare_checkpoint_rootfs(Path::new(&req.output_path), &req.tasks)
            .await?;

        let agent_address = self
            .hypervisor
            .get_agent_socket()
            .await
            .context("get agent socket before checkpoint")?;

        let probe_suppression = self.monitor.suppress_for_disconnect();
        if let Err(disconnect_err) = self.agent.disconnect().await {
            // Disconnect can clear the RPC client before returning an error.
            // Restore the connection before the caller resumes the source tasks.
            let reconnect = self.agent.start(&agent_address).await;
            return complete_checkpoint(
                Err(disconnect_err).context("disconnect agent before checkpoint"),
                reconnect.context("restart Agent RPC and log forwarding after failed disconnect"),
            );
        }

        let prepare_result = async {
            if hypervisor_name == hypervisor::HYPERVISOR_DRAGONBALL {
                let agent_config = self.agent.agent_config().await;
                agent::kata::wait_snapshot_ready(&agent_address, &agent_config)
                    .await
                    .context("wait for Dragonball agent before checkpoint")?;
            }

            Ok(())
        }
        .await;

        if let Err(prepare_err) = prepare_result {
            return match self
                .agent
                .start(&agent_address)
                .await
            {
                Ok(()) => Err(prepare_err),
                Err(reconnect_err) => Err(prepare_err).context(format!(
                    "reconnect agent after checkpoint preparation failure also failed: {reconnect_err:#}"
                )),
            };
        }

        if let Err(pause_err) = self.hypervisor.pause_vm().await {
            return match self.agent.start(&agent_address).await {
                Ok(()) => Err(pause_err).context("pause VM"),
                Err(reconnect_err) => Err(pause_err).context(format!(
                    "pause VM; reconnect agent after pause failure also failed: {reconnect_err:#}"
                )),
            };
        }

        let checkpoint_result = self.save_paused_vm(req, &state_path, rootfs).await;
        // Always attempt recovery, including when saving the VM or rootfs failed.
        let recovery_result = self.resume_checkpoint_vm(&agent_address).await;

        drop(probe_suppression);

        let checkpoint_result = checkpoint_result.and_then(PausedVmSave::into_result);
        let (rootfs, vm_save_result) = complete_checkpoint(checkpoint_result, recovery_result)?;
        let rootfs = tokio::task::spawn_blocking(move || rootfs.finalize())
            .await
            .context("finalize checkpoint rootfs artifact worker failed")?
            .context("publish checkpoint immutable rootfs")?;

        let resource_topology = vm_save_result
            .resource_topology
            .ok_or_else(|| anyhow!("workload save returned no VM resource topology"))?;

        if resource_topology.vcpus == 0 || resource_topology.memory_mb == 0 {
            return Err(anyhow!(
                "workload save returned invalid VM resource topology: {:?}",
                resource_topology
            ));
        }

        let mut vm_state =
            vm::finalize_checkpoint_artifacts(&hypervisor_name, vm_save_result, state_path.clone())
                .await?;

        let source_layout = uses_source_layout(&hypervisor_name);
        vm::VmArtifacts::validate_source_layout(&hypervisor_name, &vm_state, source_layout)?;
        for artifact in &mut vm_state {
            artifact.file = format!("{WORKLOAD_CHECKPOINT_STATE}/{}", artifact.file);
        }

        let resource_baselines = if source_layout
            && !self
                .resource_manager
                .config()
                .await
                .runtime
                .static_sandbox_resource_mgmt
        {
            Some(self.resource_manager.resource_baselines().await)
        } else {
            None
        };
        let runtime_fingerprint = self
            .runtime_fingerprint(source_layout, &req.options)
            .await?;

        let manifest = CheckpointManifest {
            format_version: WORKLOAD_CHECKPOINT_FORMAT_VERSION,
            mode: super::manifest::CheckpointMode::FullState,
            hypervisor: hypervisor_name,
            tasks: req
                .tasks
                .iter()
                .map(|task| CheckpointTask {
                    checkpoint_key: task.checkpoint_key.clone(),
                    task_id: task.task_id.clone(),
                    base_image_sha256: None,
                    reconnect_only_host_directories: Vec::new(),
                })
                .collect(),
            rootfs,
            overlay_rootfs: Vec::new(),
            network_macs,
            vm_vcpus: resource_topology.vcpus,
            vm_memory_mb: resource_topology.memory_mb,
            resource_baselines,
            vm_state,
            runtime_fingerprint,
        };

        manifest.publish(&manifest_path)?;
        info!(
            sl!(),
            "checkpoint completed";
            "elapsed_us" => started.elapsed().as_micros(),
        );

        Ok(())
    }

    pub(super) async fn cleanup_checkpoint(&self, req: &CheckpointSandboxRequest) -> Result<()> {
        let (state_path, manifest_path) = checkpoint_files(&req.output_path)?;

        let paths = [
            manifest_path.clone(),
            manifest_path.with_extension("json.partial"),
        ];

        let mut failures = Vec::new();
        for path in paths {
            if let Err(err) = fs::remove_file(&path) {
                if err.kind() != std::io::ErrorKind::NotFound {
                    failures.push(format!("{}: {err}", path.display()));
                }
            }
        }

        let storage_dir = Path::new(&req.output_path).join(WORKLOAD_CHECKPOINT_STORAGE);
        if let Err(err) = fs::remove_dir_all(&storage_dir) {
            if err.kind() != std::io::ErrorKind::NotFound {
                failures.push(format!("{}: {err}", storage_dir.display()));
            }
        }

        // Keep the output reserved until cleanup has finished touching its siblings.
        if let Err(err) = fs::remove_dir_all(&state_path) {
            if err.kind() != std::io::ErrorKind::NotFound {
                failures.push(format!("{}: {err}", state_path.display()));
            }
        }

        if failures.is_empty() {
            Ok(())
        } else {
            Err(anyhow!(
                "remove incomplete checkpoint files: {}",
                failures.join(", ")
            ))
        }
    }

    pub(in crate::sandbox::checkpoint_restore) async fn prepare_checkpoint_rootfs(
        &self,
        checkpoint_root: &Path,
        tasks: &[SandboxCheckpointTask],
    ) -> Result<rootfs::RootfsCheckpoint> {
        let device_manager = self.resource_manager.get_device_manager().await;
        let blocks = device_manager.read().await.checkpoint_block_devices().await;
        let mode = self
            .resource_manager
            .config()
            .await
            .runtime
            .checkpoint_immutable_rootfs;

        let checkpoint_root = checkpoint_root.to_path_buf();
        let tasks = tasks.to_vec();
        tokio::task::spawn_blocking(move || {
            rootfs::RootfsCheckpoint::prepare(checkpoint_root, tasks, blocks, mode)
        })
        .await
        .context("prepare checkpoint rootfs artifact worker failed")?
    }

    pub(super) async fn save_paused_vm(
        &self,
        req: &CheckpointSandboxRequest,
        state_path: &Path,
        rootfs: rootfs::RootfsCheckpoint,
    ) -> Result<PausedVmSave> {
        let saved = self
            .hypervisor
            .save_vm(VmSaveOptions::Workload {
                state_path: state_path.to_path_buf(),
                timeout: req.operation_timeout,
            })
            .await
            .map_err(|err| -> anyhow::Error {
                if let Some(timeout) = err.downcast_ref::<VmCheckpointTimeout>() {
                    CommonError::SandboxOperationDeadline(timeout.to_string()).into()
                } else {
                    err.context("save workload checkpoint")
                }
            })?;

        let rootfs = tokio::task::spawn_blocking(move || rootfs.write())
            .await
            .context("checkpoint rootfs artifact worker failed")?
            .context("save workload checkpoint rootfs");

        Ok(PausedVmSave { rootfs, vm: saved })
    }

    pub(super) async fn resume_checkpoint_vm(&self, address: &str) -> Result<()> {
        self.hypervisor
            .resume_vm()
            .await
            .context("resume VM after checkpoint")?;

        self.agent
            .start(address)
            .await
            .context("reconnect agent after checkpoint")
    }
}

// Keep the original save error when recovery also fails.
pub(super) fn complete_checkpoint<T>(saved: Result<T>, recovered: Result<()>) -> Result<T> {
    match (saved, recovered) {
        (Ok(value), Ok(())) => Ok(value),
        (Err(err), Ok(())) => Err(err),
        (Ok(_), Err(err)) => Err(err),
        (Err(err), Err(recovery_err)) => {
            Err(err).context(format!("checkpoint recovery also failed: {recovery_err:#}"))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::anyhow;
    use std::sync::Arc;

    #[test]
    fn rootfs_failure_keeps_saved_resources_until_result_is_consumed() {
        let saved_resource = Arc::new(());
        let retained = Arc::downgrade(&saved_resource);
        let saved = PausedVmSave {
            vm: saved_resource,
            rootfs: Err(anyhow!("rootfs capture failed")),
        };

        // Recovery is attempted while PausedVmSave still owns the saved resources.
        assert!(retained.upgrade().is_some());
        let err = saved.into_result().err().expect("rootfs capture must fail");
        assert_eq!(err.to_string(), "rootfs capture failed");
        assert!(retained.upgrade().is_none());
    }

    #[test]
    fn recovery_error_preserves_the_original_checkpoint_error() {
        let err =
            complete_checkpoint::<()>(Err(anyhow!("save failed")), Err(anyhow!("resume failed")))
                .unwrap_err();
        assert_eq!(err.root_cause().to_string(), "save failed");
        assert!(format!("{err:#}").contains("resume failed"));
        assert!(complete_checkpoint(Ok(()), Err(anyhow!("reconnect failed"))).is_err());
        assert!(complete_checkpoint::<()>(Err(anyhow!("save failed")), Ok(())).is_err());
        assert_eq!(complete_checkpoint(Ok(42), Ok(())).unwrap(), 42);
    }
}
