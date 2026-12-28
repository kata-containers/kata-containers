// Copyright (c) 2023 Microsoft Corporation
//
// SPDX-License-Identifier: Apache-2.0
//

// Allow OCI spec field names.
#![allow(non_snake_case)]

use crate::policy;

use json_patch::{patch, Patch};
use log::debug;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

/// Policy settings loaded from genpolicy-settings.json.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Settings {
    pub pause_container: policy::KataSpec,
    pub other_container: policy::KataSpec,
    pub volumes: Volumes,
    pub devices: policy::Devices,
    pub kata_config: KataConfig,
    pub cluster_config: policy::ClusterConfig,
    pub request_defaults: policy::RequestDefaults,
    pub common: policy::CommonData,
    pub mount_destinations: Vec<String>,
    pub sandbox: policy::SandboxData,

    /// Source regexes of the system file mounts that the runtime adds for
    /// workload containers in the Sandbox API, by mount destination. They
    /// replace the other_container sources when cluster_config.runtime_api
    /// is "sandbox".
    #[serde(default)]
    pub sandbox_api_mount_sources: BTreeMap<String, String>,

    /// Opt-in for values genpolicy cannot resolve at generation time. The
    /// policy accepts any value for them at runtime, so they are refused
    /// unless the user enables them here. Not part of the generated policy.
    #[serde(default)]
    pub allow_unsafe_variables: BTreeMap<String, bool>,
}

/// Volume settings loaded from genpolicy-settings.json.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Volumes {
    pub emptyDir: EmptyDirVolume,
    pub emptyDir_encrypted: EmptyDirVolume,
    pub emptyDir_plain: EmptyDirVolume,
    pub emptyDir_memory: EmptyDirVolume,
    pub configMap: ConfigMapVolume,
    pub image_volume: ImageVolume,
}

/// EmptyDir volume settings loaded from genpolicy-settings.json.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct EmptyDirVolume {
    pub mount_type: String,
    pub mount_source: String,
    pub mount_point: String,
    pub driver: String,
    pub driver_options: Vec<String>,
    pub fstype: String,
    pub options: Vec<String>,
    pub source: String,
    pub shared: bool,
}

/// ConfigMap volume settings loaded from genpolicy-settings.json.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ConfigMapVolume {
    pub mount_type: String,
    pub mount_source: String,
    pub mount_point: String,
    pub driver: String,
    pub fstype: String,
    pub options: Vec<String>,
}

/// Container image volume settings loaded from genpolicy-settings.json.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ImageVolume {
    pub mount_type: String,
    pub mount_source: String,
    pub driver: String,
    pub source: String,
    pub fstype: String,
    pub options: Vec<String>,
}

/// Data corresponding to the kata runtime config file data, loaded from
/// genpolicy-settings.json.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct KataConfig {
    pub oci_version: String,
    pub enable_configmap_secret_storages: bool,
}

/// Drop-ins in genpolicy-settings.d/ must be RFC 6902 JSON Patch documents (JSON array of
/// operations: add, remove, replace, move, copy, test). This allows precise control (e.g. array
/// indices) and optional `test` for assertions.
impl Settings {
    pub fn new(json_settings_path: &str) -> Self {
        debug!("Loading settings from: {}", json_settings_path);
        let path = Path::new(json_settings_path);
        let (base_path, drop_in_dir) = if path.is_dir() {
            (
                path.join("genpolicy-settings.json"),
                Some(path.join("genpolicy-settings.d")),
            )
        } else {
            (path.to_path_buf(), None)
        };

        let mut base: Value = {
            let contents = fs::read_to_string(&base_path).unwrap_or_else(|e| {
                panic!(
                    "Cannot read {}: {}. Specify the path using the -j parameter.",
                    base_path.display(),
                    e
                )
            });
            serde_json::from_str(&contents)
                .unwrap_or_else(|e| panic!("Invalid JSON in {}: {}", base_path.display(), e))
        };

        if let Some(ref drop_in_dir) = drop_in_dir {
            if drop_in_dir.is_dir() {
                let mut entries: Vec<_> = fs::read_dir(drop_in_dir)
                    .unwrap_or_else(|e| {
                        panic!("Cannot read drop-in dir {}: {}", drop_in_dir.display(), e)
                    })
                    .filter_map(|e| e.ok())
                    .filter(|e| e.path().extension().is_some_and(|ext| ext == "json"))
                    .collect();
                entries.sort_by_cached_key(|e| e.file_name());
                for entry in entries {
                    let p = entry.path();
                    debug!("Applying drop-in: {:?}", p);
                    let contents = fs::read_to_string(&p)
                        .unwrap_or_else(|e| panic!("Cannot read drop-in {}: {}", p.display(), e));
                    let patch_ops: Patch = serde_json::from_str(&contents).unwrap_or_else(|e| {
                        panic!("Invalid JSON Patch in drop-in {}: {}", p.display(), e)
                    });
                    patch(&mut base, &patch_ops).unwrap_or_else(|e| {
                        panic!("Failed to apply JSON Patch from {}: {}", p.display(), e)
                    });
                }
            }
        }

        let mut settings: Self = serde_json::from_value(base)
            .unwrap_or_else(|e| panic!("Merged settings are invalid: {}", e));
        settings
            .devices
            .vfio
            .nvidia
            .fold_legacy_pgpu_resource_keys();
        debug!("settings = {:?}", settings);
        Self::validate_settings(&settings);
        settings
    }

    pub fn get_container_settings(&self, is_pause_container: bool) -> &policy::KataSpec {
        if is_pause_container {
            &self.pause_container
        } else {
            &self.other_container
        }
    }

    fn validate_settings(settings: &Self) {
        if let Some(commands) = &settings.request_defaults.ExecProcessRequest.commands {
            if !commands.is_empty() {
                panic!("The settings field <request_defaults.ExecProcessRequest.commands> has been deprecated. \
                    Please use <request_defaults.ExecProcessRequest.allowed_commands> instead.");
            }
        }

        if settings.cluster_config.runtime_api == policy::RuntimeApi::Sandbox {
            // A mount without an entry would keep its Task API source.
            for destination in ["/etc/hostname", "/etc/resolv.conf"] {
                if !settings.sandbox_api_mount_sources.contains_key(destination) {
                    panic!("The settings field <sandbox_api_mount_sources> has no source for {destination}, \
                        which <cluster_config.runtime_api> \"sandbox\" needs.");
                }
            }
        }
        let common = &settings.common;
        if common.image_layer_verification == policy::ImageLayerVerification::HostErofsDmVerity {
            // Guest-pulled images have no host EROFS layers for the declared root hashes to match.
            if settings.cluster_config.guest_pull {
                panic!(
                    "The settings field <common.image_layer_verification> \"host-erofs-dm-verity\" \
                    requires <cluster_config.guest_pull> to be false."
                );
            }
            for (field, missing) in [
                ("erofs_utils_version", common.erofs_utils_version.is_empty()),
                (
                    "erofs_mkfs_fixed_options",
                    common.erofs_mkfs_fixed_options.is_empty(),
                ),
                ("erofs_mkfs_options", common.erofs_mkfs_options.is_empty()),
            ] {
                if missing {
                    panic!(
                        "The settings field <common.image_layer_verification> \"host-erofs-dm-verity\" \
                        requires <common.{field}> to be set."
                    );
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn load_patched(patch_ops: Value) -> Settings {
        let dir = tempfile::tempdir().unwrap();
        let mut value: Value =
            serde_json::from_str(include_str!("../genpolicy-settings.json")).unwrap();
        patch(
            &mut value,
            &serde_json::from_value::<Patch>(patch_ops).unwrap(),
        )
        .unwrap();
        let path = dir.path().join("genpolicy-settings.json");
        fs::write(&path, value.to_string()).unwrap();
        Settings::new(path.to_str().unwrap())
    }

    #[test]
    fn sandbox_api_settings_load() {
        let settings = load_patched(serde_json::json!([
            {"op": "replace", "path": "/cluster_config/runtime_api", "value": "sandbox"}
        ]));
        assert_eq!(
            settings.cluster_config.runtime_api,
            policy::RuntimeApi::Sandbox
        );
    }

    #[test]
    #[should_panic(expected = "requires <cluster_config.guest_pull> to be false")]
    fn host_erofs_dm_verity_rejects_guest_pull() {
        load_patched(serde_json::json!([
            {"op": "replace", "path": "/common/image_layer_verification", "value": "host-erofs-dm-verity"},
            {"op": "replace", "path": "/cluster_config/guest_pull", "value": true}
        ]));
    }

    #[test]
    fn settings_without_erofs_fields_keep_working() {
        let settings = load_patched(serde_json::json!([
            {"op": "remove", "path": "/common/image_layer_verification"},
            {"op": "remove", "path": "/common/erofs_utils_version"},
            {"op": "remove", "path": "/common/erofs_mkfs_fixed_options"},
            {"op": "remove", "path": "/common/erofs_mkfs_options"}
        ]));
        assert_eq!(
            settings.common.image_layer_verification,
            policy::ImageLayerVerification::None
        );
    }

    #[test]
    fn host_erofs_dm_verity_needs_each_erofs_field() {
        for field in [
            "erofs_utils_version",
            "erofs_mkfs_fixed_options",
            "erofs_mkfs_options",
        ] {
            let error = std::panic::catch_unwind(|| {
                load_patched(serde_json::json!([
                    {"op": "replace", "path": "/common/image_layer_verification", "value": "host-erofs-dm-verity"},
                    {"op": "replace", "path": "/cluster_config/guest_pull", "value": false},
                    {"op": "remove", "path": format!("/common/{field}")}
                ]))
            })
            .unwrap_err();
            let message = error.downcast_ref::<String>().unwrap();
            assert!(
                message.contains(&format!("requires <common.{field}> to be set")),
                "{message}"
            );
        }
    }

    #[test]
    #[should_panic(expected = "no source for /etc/resolv.conf")]
    fn sandbox_api_needs_a_source_for_each_system_file() {
        load_patched(serde_json::json!([
            {"op": "replace", "path": "/cluster_config/runtime_api", "value": "sandbox"},
            {"op": "remove", "path": "/sandbox_api_mount_sources/~1etc~1resolv.conf"}
        ]));
    }

    #[test]
    fn legacy_pgpu_resource_keys_count_as_one_gpu() {
        let settings = load_patched(serde_json::json!([
            {"op": "add", "path": "/devices/vfio/nvidia/gpu_resource_counts/vendor.com~1gpu-pair", "value": 2},
            {"op": "add", "path": "/devices/vfio/nvidia/pgpu_resource_keys/-", "value": "vendor.com/gpu"},
            {"op": "add", "path": "/devices/vfio/nvidia/pgpu_resource_keys/-", "value": "vendor.com/gpu"},
            {"op": "add", "path": "/devices/vfio/nvidia/pgpu_resource_keys/-", "value": "vendor.com/gpu-pair"}
        ]));
        let nvidia = &settings.devices.vfio.nvidia;
        assert!(nvidia.pgpu_resource_keys.is_empty());
        assert_eq!(nvidia.gpu_resource_counts.get("vendor.com/gpu"), Some(&1));
        assert_eq!(
            nvidia.gpu_resource_counts.get("vendor.com/gpu-pair"),
            Some(&2)
        );
    }

    #[test]
    fn drop_in_removes_a_gpu_resource() {
        let settings = load_patched(serde_json::json!([
            {"op": "remove", "path": "/devices/vfio/nvidia/gpu_resource_counts/nvidia.com~1pgpu"}
        ]));
        let counts = &settings.devices.vfio.nvidia.gpu_resource_counts;
        assert!(!counts.contains_key("nvidia.com/pgpu"));
        assert_eq!(counts.get("nvidia.com/gpu"), Some(&1));
    }

    #[test]
    fn settings_without_gpu_resource_counts_keep_working() {
        let settings = load_patched(serde_json::json!([
            {"op": "remove", "path": "/devices/vfio/nvidia/gpu_resource_counts"},
            {"op": "replace", "path": "/devices/vfio/nvidia/pgpu_resource_keys", "value": ["nvidia.com/gpu", "nvidia.com/pgpu"]}
        ]));
        assert_eq!(
            settings.devices.vfio.nvidia.gpu_resource_counts,
            BTreeMap::from([
                ("nvidia.com/gpu".to_string(), 1),
                ("nvidia.com/pgpu".to_string(), 1),
            ])
        );
    }

    #[test]
    fn task_api_does_not_need_sandbox_sources() {
        load_patched(serde_json::json!([
            {"op": "remove", "path": "/sandbox_api_mount_sources"}
        ]));
    }

    fn shipped_settings() -> Settings {
        Settings::new(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/genpolicy-settings.json"
        ))
    }

    #[test]
    fn unsafe_variables_are_disabled_by_default() {
        let settings = shipped_settings();
        for name in [
            "node-name",
            "pod-uid",
            "resource-field",
            "missing-annotation",
        ] {
            assert_eq!(
                settings.allow_unsafe_variables.get(name),
                Some(&false),
                "{name} must ship disabled"
            );
        }
    }
}
