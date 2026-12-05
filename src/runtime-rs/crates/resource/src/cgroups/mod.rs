// Copyright (c) 2019-2022 Alibaba Cloud
// Copyright (c) 2019-2022 Ant Group
//
// SPDX-License-Identifier: Apache-2.0
//

pub mod cgroup_persist;
mod resource;
pub use resource::CgroupsResource;
mod resource_inner;
mod utils;

use anyhow::{anyhow, Context, Result};
use cgroups::manager::is_systemd_cgroup;
use hypervisor::HYPERVISOR_DRAGONBALL;
use kata_sys_util::spec::load_oci_spec;
use kata_types::config::TomlConfig;
use persist::sandbox_persist::Persist;

use crate::cgroups::cgroup_persist::CgroupState;

/// The state CgroupsResource::new() will save, computed before the cgroups
/// exist, so a caller can record them ahead of creating them.
pub fn preview_cgroup_state(
    sid: &str,
    toml_config: &TomlConfig,
    cgroup_parent: Option<&str>,
) -> Result<CgroupState> {
    let config = CgroupConfig::new(sid, toml_config, cgroup_parent)?;
    Ok(CgroupState {
        path: Some(config.path),
        overhead_path: Some(config.overhead_path),
        sandbox_cgroup_only: config.sandbox_cgroup_only,
    })
}

/// Remove the cgroups a state recorded, for a sandbox that died before it
/// had a resource manager to do it.
pub async fn delete_cgroups_from_state(
    sid: &str,
    toml_config: TomlConfig,
    state: CgroupState,
) -> Result<()> {
    let resource = CgroupsResource::restore(
        CgroupArgs {
            sid: sid.to_string(),
            config: toml_config,
        },
        state,
    )
    .await
    .context("restore the cgroups resource")?;
    resource.delete().await.context("delete the cgroups")
}

const SANDBOXED_CGROUP_PATH: &str = "kata_sandboxed_pod";

// The parent is the pod's cgroup, which belongs to kubelet and may get
// controllers enabled for its children, so the sandbox needs a cgroup of its
// own below it. Use the layout containerd's CRI plugin gives a sandbox under
// the Task API: slice:prefix:name with the systemd driver, a subdirectory
// otherwise.
fn sandbox_cgroup_path(parent: &str, sid: &str) -> String {
    let base = parent.rsplit('/').next().unwrap_or(parent);
    if base.ends_with(".slice") {
        return format!("{base}:cri-containerd:{sid}");
    }
    // The cgroup manager expects a path relative to the cgroup mount.
    match parent.trim_matches('/') {
        "" => sid.to_string(),
        parent => format!("{parent}/{sid}"),
    }
}

pub struct CgroupArgs {
    pub sid: String,
    pub config: TomlConfig,
}

pub struct CgroupConfig {
    pub path: String,
    pub overhead_path: String,
    pub sandbox_cgroup_only: bool,
    pub enable_vcpus_pinning: bool,
}

impl CgroupConfig {
    fn new(sid: &str, toml_config: &TomlConfig, cgroup_parent: Option<&str>) -> Result<Self> {
        let path = if let Some(parent) = cgroup_parent {
            sandbox_cgroup_path(parent, sid)
        } else if let Ok(spec) = load_oci_spec() {
            spec.linux()
                .clone()
                .and_then(|linux| linux.cgroups_path().clone())
                .map(|path| {
                    // The trim of '/' is important, because cgroup_path is a relative path.
                    path.display()
                        .to_string()
                        .trim_start_matches('/')
                        .to_string()
                })
                .unwrap_or_default()
        } else {
            format!("{SANDBOXED_CGROUP_PATH}/{sid}")
        };

        let overhead_path = utils::gen_overhead_path(is_systemd_cgroup(&path), sid);

        // Dragonball and runtime are the same process, so that the
        // sandbox_cgroup_only is overwritten to true.
        let sandbox_cgroup_only = if toml_config.runtime.hypervisor_name == HYPERVISOR_DRAGONBALL {
            true
        } else {
            toml_config.runtime.sandbox_cgroup_only
        };

        let enable_vcpus_pinning = toml_config.runtime.enable_vcpus_pinning;

        Ok(Self {
            path,
            overhead_path,
            sandbox_cgroup_only,
            enable_vcpus_pinning,
        })
    }

    fn restore(state: &CgroupState) -> Result<Self> {
        let path = state
            .path
            .as_ref()
            .ok_or_else(|| anyhow!("cgroup path is missing in state"))?;
        let overhead_path = state
            .overhead_path
            .as_ref()
            .ok_or_else(|| anyhow!("overhead path is missing in state"))?;

        Ok(Self {
            path: path.clone(),
            overhead_path: overhead_path.clone(),
            sandbox_cgroup_only: state.sandbox_cgroup_only,
            // Only a live sandbox pins vCPUs; a restored one just deletes.
            enable_vcpus_pinning: false,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_cgroup_config_puts_the_sandbox_below_the_parent() {
        for (parent, path) in [
            ("/kubepods/pod-id", "kubepods/pod-id/sandbox-id"),
            ("kubepods/pod-id/", "kubepods/pod-id/sandbox-id"),
            ("/", "sandbox-id"),
            (
                "/kubepods.slice/kubepods-burstable.slice/kubepods-burstable-pod1.slice",
                "kubepods-burstable-pod1.slice:cri-containerd:sandbox-id",
            ),
        ] {
            let config =
                CgroupConfig::new("sandbox-id", &TomlConfig::default(), Some(parent)).unwrap();
            assert_eq!(config.path, path);
            let preview =
                preview_cgroup_state("sandbox-id", &TomlConfig::default(), Some(parent)).unwrap();
            assert_eq!(preview.path.as_deref(), Some(path));
            assert_eq!(
                preview.overhead_path.as_deref(),
                Some(config.overhead_path.as_str())
            );
        }
    }
}
