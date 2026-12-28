// Copyright (c) 2023 Microsoft Corporation
//
// SPDX-License-Identifier: Apache-2.0
//

// Allow OCI spec field names.
#![allow(non_snake_case)]

use crate::config_map;
use crate::containerd;
use crate::mount_and_storage;
use crate::no_policy;
use crate::pod;
use crate::policy;
use crate::registry;
use crate::secret;
use crate::utils;
use crate::yaml;

use anyhow::Result;
use log::debug;
use oci_spec::runtime as oci;
use protocols::agent;
use serde::{Deserialize, Serialize};
use serde_yaml::Value;
use std::boxed;
use std::collections::{BTreeMap, BTreeSet};
use std::fs::read_to_string;
use std::io::Write;
use std::process::exit;

/// Intermediary format of policy data.
pub struct AgentPolicy {
    /// K8s resources described by the input YAML file.
    pub resources: Vec<boxed::Box<dyn yaml::K8sResource + Send + Sync>>,

    /// K8s ConfigMap resources described by an additional input YAML file
    /// or by the "main" input YAML file, containing additional pod settings.
    config_maps: Vec<config_map::ConfigMap>,

    /// K8s Secret resources, containing additional pod settings.
    secrets: Vec<secret::Secret>,

    /// Rego rules read from a file (rules.rego).
    pub rules: String,

    /// Policy settings.
    pub config: utils::Config,
}

/// Representation of the policy_data field from the output policy text.
#[derive(Debug, Serialize)]
pub struct PolicyData {
    /// Policy properties for each container allowed to be executed in a pod.
    pub containers: Vec<ContainerPolicy>,

    /// Settings read from genpolicy-settings.json.
    pub common: CommonData,

    /// Sandbox settings read from genpolicy-settings.json.
    pub sandbox: SandboxData,

    /// Settings read from genpolicy-settings.json, related directly to each
    /// kata agent endpoint, that get added to the output policy.
    pub request_defaults: RequestDefaults,

    /// Device settings read from genpolicy-settings.json.
    pub devices: Devices,

    /// Cluster-level settings read from genpolicy-settings.json.
    pub cluster_config: ClusterConfig,
}

/// OCI Container spec. This struct is very similar to the Spec struct from
/// Kata Containers. The main difference is that the Annotations field below
/// is ordered, thus resulting in the same output policy contents every time
/// when this apps runs with the same inputs. Also, it preserves the upper
/// case field names, for consistency with the structs used by agent's rpc.rs.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct KataSpec {
    /// Version of the Open Container Initiative Runtime Specification with which the bundle complies.
    #[serde(default)]
    pub Version: String,

    /// Process configures the container process.
    #[serde(default)]
    pub Process: KataProcess,

    /// Root configures the container's root filesystem.
    pub Root: KataRoot,

    /// Mounts configures additional mounts (on top of Root).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub Mounts: Vec<KataMount>,

    /// Hooks configures callbacks for container lifecycle events.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub Hooks: Option<oci::Hooks>,

    /// Annotations contains arbitrary metadata for the container.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub Annotations: BTreeMap<String, String>,

    /// Linux is platform-specific configuration for Linux based containers.
    #[serde(default)]
    pub Linux: KataLinux,
}

/// OCI container Process struct. This struct is very similar to the Process
/// struct generated from oci.proto. The main difference is that it preserves
/// the upper case field names from oci.proto, for consistency with the structs
/// used by agent's rpc.rs.
#[derive(Serialize, Deserialize, Debug, Default, Clone, PartialEq)]
pub struct KataProcess {
    /// Terminal creates an interactive terminal for the container.
    #[serde(default)]
    pub Terminal: bool,

    /// User specifies user information for the process.
    #[serde(default)]
    pub User: KataUser,

    /// Args specifies the binary and arguments for the application to execute.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub Args: Vec<String>,

    /// Env populates the process environment for the process.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub Env: Vec<String>,

    /// Cwd is the current working directory for the process and must be
    /// relative to the container's root.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub Cwd: String,

    /// Capabilities are Linux capabilities that are kept for the process.
    #[serde(default)]
    pub Capabilities: KataLinuxCapabilities,

    /// NoNewPrivileges controls whether additional privileges could be gained by processes in the container.
    #[serde(default)]
    pub NoNewPrivileges: bool,
}

/// OCI container User struct. This struct is very similar to the User
/// struct generated from oci.proto. The main difference is that it preserves
/// the upper case field names from oci.proto, for consistency with the structs
/// used by agent's rpc.rs.
#[derive(Serialize, Deserialize, Debug, Default, Clone, PartialEq)]
pub struct KataUser {
    /// UID is the user id.
    pub UID: u32,

    /// GID is the group id.
    pub GID: u32,

    /// AdditionalGids are additional group ids set for the container's process.
    pub AdditionalGids: BTreeSet<u32>,

    /// Username is the user name.
    pub Username: String,
}

/// OCI container Root struct. This struct is very similar to the Root
/// struct generated from oci.proto. The main difference is that it preserves the
/// upper case field names from oci.proto, for consistency with the structs used
/// by agent's rpc.rs.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct KataRoot {
    /// Path is the absolute path to the container's root filesystem.
    pub Path: String,

    /// Readonly makes the root filesystem for the container readonly before the process is executed.
    #[serde(default)]
    pub Readonly: bool,
}

/// OCI container Linux struct. This struct is similar to the Linux struct
/// generated from oci.proto, but includes just the fields that are currently
/// relevant for automatic generation of policy.
#[derive(Serialize, Deserialize, Debug, Default, Clone, PartialEq)]
pub struct KataLinux {
    /// Namespaces contains the namespaces that are created and/or joined by the container
    #[serde(default)]
    pub Namespaces: Vec<KataLinuxNamespace>,

    /// MaskedPaths masks over the provided paths inside the container.
    #[serde(default)]
    pub MaskedPaths: Vec<String>,

    /// ReadonlyPaths sets the provided paths as RO inside the container.
    #[serde(default)]
    pub ReadonlyPaths: Vec<String>,

    /// Devices contains devices to be created inside the container.
    #[serde(default)]
    pub Devices: Vec<KataLinuxDevice>,

    /// Sysctls contains sysctls to be applied inside the container.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub Sysctl: BTreeMap<String, String>,
}

/// OCI container LinuxNamespace struct. This struct is similar to the LinuxNamespace
/// struct generated from oci.proto, but includes just the fields that are currently
/// relevant for automatic generation of policy.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct KataLinuxNamespace {
    /// Type is the type of namespace
    pub Type: String,

    /// Path is a path to an existing namespace persisted on disk that can be joined
    /// and is of the same type
    pub Path: String,
}

/// OCI container LinuxDevice struct. This struct is similar to the LinuxDevice
/// struct generated from oci.proto, but includes just the fields that are currently
/// relevant for automatic generation of policy.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct KataLinuxDevice {
    /// Type is the type of device.
    pub Type: String,

    /// Path is the path where the device should be created.
    pub Path: String,
}

/// OCI container LinuxCapabilities struct. This struct is very similar to the
/// LinuxCapabilities struct generated from oci.proto. The main difference is
/// that it preserves the upper case field names from oci.proto, for consistency
/// with the structs used by agent's rpc.rs.
#[derive(Serialize, Deserialize, Debug, Default, Clone, PartialEq)]
pub struct KataLinuxCapabilities {
    // Ambient is the ambient set of capabilities that are kept.
    pub Ambient: Vec<String>,

    /// Bounding is the set of capabilities checked by the kernel.
    pub Bounding: Vec<String>,

    /// Effective is the set of capabilities checked by the kernel.
    pub Effective: Vec<String>,

    /// Inheritable is the capabilities preserved across execve.
    pub Inheritable: Vec<String>,

    /// Permitted is the limiting superset for effective capabilities.
    pub Permitted: Vec<String>,
}

/// OCI container Mount struct. This struct is very similar to the Mount
/// struct generated from oci.proto. The main difference is that it preserves
/// the field names from oci.proto, for consistency with the structs used by
/// agent's rpc.rs.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct KataMount {
    /// destination is the path inside the container expect when it starts with "tmp:/"
    pub destination: String,

    /// source is the path inside the container expect when it starts with "vm:/dev/" or "tmp:/"
    /// the path which starts with "vm:/dev/" refers the guest vm's "/dev",
    /// especially, "vm:/dev/hostfs/" refers to the shared filesystem.
    /// "tmp:/" is a temporary directory which is used for temporary mounts.
    #[serde(default)]
    pub source: String,

    pub type_: String,
    pub options: Vec<String>,
}

/// Policy data for a container, included in the output of this app.
#[derive(Debug, Serialize)]
pub struct ContainerPolicy {
    /// Image reference declared for this container in the input workload.
    image: String,

    /// Data compared with req.OCI for CreateContainerRequest calls.
    pub OCI: KataSpec,

    /// Data compared with req.storages for CreateContainerRequest calls.
    storages: Vec<agent::Storage>,

    /// Data compared with req.devices for CreateContainerRequest calls.
    devices: Vec<agent::Device>,

    /// Data compared with req.sandbox_pidns for CreateContainerRequest calls.
    sandbox_pidns: bool,

    /// Allow list of command lines that are allowed to be executed using
    /// ExecProcessRequest. By default, all ExecProcessRequest calls are blocked
    /// by the policy.
    exec_commands: Vec<Vec<String>>,

    /// Runtime-assigned annotation key-value pairs for validation of input annotations.
    runtime_anno_patterns: BTreeMap<String, String>,
}

/// See Reference / Kubernetes API / Config and Storage Resources / Volume.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[allow(dead_code)]
pub struct Volumes {
    /// K8s EmptyDir Volume.
    pub emptyDir: Option<EmptyDirVolume>,

    /// K8s PersistentVolumeClaim Volume.
    pub persistentVolumeClaim: Option<PersistentVolumeClaimVolume>,
}

/// See Reference / Kubernetes API / Config and Storage Resources / Volume.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[allow(dead_code)]
pub struct EmptyDirVolume {
    pub mount_type: String,
    pub mount_point: String,
    pub mount_source: String,
    pub driver: String,
    pub source: String,
    pub fstype: String,
    pub options: Vec<String>,
}

/// See Reference / Kubernetes API / Config and Storage Resources / Volume.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[allow(dead_code)]
pub struct PersistentVolumeClaimVolume {
    pub mount_type: String,
    pub mount_source: String,
}

/// CreateContainerRequest settings from genpolicy-settings.json.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CreateContainerRequestDefaults {
    /// Allow env variables that match any of these regexes.
    allow_env_regex: Vec<String>,
}

/// ExecProcessRequest settings from genpolicy-settings.json.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ExecProcessRequestDefaults {
    /// Allow these commands to be executed. This field has been deprecated - use allowed_commands instead.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub commands: Option<Vec<String>>,

    /// Allow these commands to be executed.
    pub allowed_commands: Vec<Vec<String>>,

    /// Allow commands matching these regexes to be executed.
    regex: Vec<String>,
}

/// UpdateRoutesRequest settings from genpolicy-settings.json.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct UpdateRoutesRequestDefaults {
    /// Forbid adding routes to devices of these names.
    forbidden_device_names: Vec<String>,

    /// Forbid adding routes originating from these addresses.
    forbidden_source_regex: Vec<String>,
}

/// UpdateInterfaceRequest settings from genpolicy-settings.json.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct UpdateInterfaceRequestDefaults {
    /// Raw flag bitmask explicitly allowed to configure
    allow_raw_flags: u32,

    /// Explicitly blocked interface names. Intent is to block changes to loopback interface.
    forbidden_names: Vec<String>,

    /// Explicitly blocked mac addresses. Intent is to block changes to loopback interface.
    forbidden_hw_addrs: Vec<String>,
}

/// UpdateInterfaceRequest settings from genpolicy-settings.json.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AddARPNeighborsRequestDefaults {
    /// Explicitly blocked interface names. Intent is to block changes to loopback interface.
    forbidden_device_names: Vec<String>,
    /// Explicitly blocked IP address ranges.
    /// Should include loopback addresses and other CIDRs that should not be routed outside the VM.
    forbidden_cidrs_regex: Vec<String>,

    /// Allowed neighbor states. See https://www.man7.org/linux/man-pages/man8/ip-neighbour.8.html
    allowed_states: Vec<u32>,
}

/// Settings specific to each kata agent endpoint, loaded from
/// genpolicy-settings.json.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RequestDefaults {
    /// Settings for CreateContainerRequest.
    pub CreateContainerRequest: CreateContainerRequestDefaults,

    /// Guest file paths matching these regular expressions can be copied by the Host.
    pub CopyFileRequest: Vec<String>,

    /// Commands allowed to be executed by the Host in all Guest containers.
    pub ExecProcessRequest: ExecProcessRequestDefaults,

    /// Allow the host to update routes for devices other than the loopback.
    pub UpdateRoutesRequest: UpdateRoutesRequestDefaults,

    /// Allow the host to configure only used raw_flags and reject names/mac addresses of the loopback.
    pub UpdateInterfaceRequest: UpdateInterfaceRequestDefaults,

    /// Allow the host to configure only used raw_flags and reject names/mac addresses of the loopback.
    pub AddARPNeighborsRequest: AddARPNeighborsRequestDefaults,

    /// Allow the Host to close stdin for a container. Typically used with WriteStreamRequest.
    pub CloseStdinRequest: bool,

    /// Allow Host reading from Guest containers stdout and stderr.
    pub ReadStreamRequest: bool,

    /// Allow Host to update Guest mounts.
    pub UpdateEphemeralMountsRequest: bool,

    /// Allow Host writing to Guest containers stdin.
    pub WriteStreamRequest: bool,

    /// Allow Host to retrieve diagnostic data from the Guest.
    pub GetDiagnosticDataRequest: bool,
}

/// Struct used to read data from the settings file and copy that data into the policy.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CommonData {
    /// Path to the shared container files - e.g., "/run/kata-containers/shared/containers".
    pub cpath: String,

    /// Path to the container root - e.g., "/run/kata-containers/$(bundle-id)/rootfs".
    pub root_path: String,

    /// Regex prefix for shared file paths - e.g., "^$(cpath)/$(bundle-id)-[a-z0-9]{16}-".
    pub sfprefix: String,

    /// Path to the shared sandbox storage - e.g., "/run/kata-containers/sandbox/storage".
    pub spath: String,

    /// Regex for an IPv4 address.
    pub ipv4_a: String,

    /// Regex for an IP port number.
    pub ip_p: String,

    /// Regex for a K8s service name (RFC 1035), after downward API transformation.
    pub svc_name_downward_env: String,

    // Regex for a DNS label (e.g., host name).
    pub dns_label: String,

    /// Default capabilities for a non-privileged container.
    pub default_caps: Vec<String>,

    /// Default capabilities for a privileged container.
    pub privileged_caps: Vec<String>,

    #[serde(default)]
    pub image_layer_verification: ImageLayerVerification,

    /// The erofs-utils version of the nodes' `mkfs.erofs`.
    #[serde(default, skip_serializing)]
    pub erofs_utils_version: String,

    /// The options containerd's EROFS differ always passes to `mkfs.erofs`.
    #[serde(default, skip_serializing)]
    pub erofs_mkfs_fixed_options: Vec<String>,

    /// The `mkfs_options` configured for the nodes' containerd EROFS differ.
    #[serde(default, skip_serializing)]
    pub erofs_mkfs_options: Vec<String>,
}

/// How the policy binds container image layers. Unknown values are rejected when the settings are parsed.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ImageLayerVerification {
    /// Image layers are not bound by the policy.
    #[default]
    None,
    /// Each image layer is bound to its dm-verity root hash.
    HostErofsDmVerity,
}

/// Marker driver for a declared EROFS lower layer.
///
/// The presented storage carries the real block driver ("blk" for virtio-blk-pci or "scsi"
/// for virtio-scsi), which the declaration does not name. This marker instead tells
/// rules.rego which matching rule applies, and keeps the generic rule, which requires equal
/// drivers, from ever matching a declared layer.
pub const EROFS_VERITY_LAYER_DRIVER: &str = "erofs-verity-layer";

/// Configuration from "kubectl config".
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ClusterConfig {
    /// Pause container image used by the target cluster.
    ///
    /// Policy may be generated on a system whose local runtime uses a different
    /// pause image. This setting identifies the cluster's image so that
    /// genpolicy can inspect its configuration and layers and derive the OCI
    /// fields needed to generate the `CreateContainerRequest` policy.
    pub pause_container_image: String,

    /// Whether or not the cluster uses the guest pull mechanism.
    pub guest_pull: bool,

    /// How emptyDirs are represented in the policy.
    /// Supported values are "shared-fs", "block-encrypted", and "block-plain".
    pub emptydir_type: String,

    /// Cgroup v2 mount options that may appear beyond what genpolicy embeds
    /// (e.g. "nsdelegate", "memory_recursiveprot" on newer kernels).
    #[serde(default)]
    pub cgroup_mount_extras_allowed: Vec<String>,

    /// Runtime API used to create the pod sandbox. The generated policy only
    /// allows the requests and mount sources of that API. There is no default,
    /// and no value allowing both: a policy states which API its pods use.
    #[serde(skip_serializing)]
    pub runtime_api: RuntimeApi,
}

/// How the runtime creates the pod sandbox.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RuntimeApi {
    /// Task API (containerd podsandbox, CRI-O): a pause container is
    /// created and system files are shared from the host.
    Task,
    /// Sandbox API (containerd shim sandboxer): no pause container, and
    /// system files are written by the agent in the guest.
    Sandbox,
}

/// Describes patterns for supported VFIO devices.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct VfioDevices {
    /// Device path prefix for VFIO devices (without device number suffix).
    pub device_path: String,

    /// Regex pattern for VFIO CDI annotation keys.
    #[serde(skip_serializing)]
    pub anno_key_regex: String,

    /// NVIDIA-specific VFIO settings.
    pub nvidia: VfioNvidiaDevices,
}

/// Device-related settings for policy generation.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Devices {
    pub vfio: VfioDevices,
}

/// Struct used to read data from the settings file and copy that data into the policy.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SandboxData {
    /// Expected value of the CreateSandboxRequest storages field.
    pub storages: Vec<agent::Storage>,

    /// Anchored regex of the CreateSandboxRequest hostname field, derived
    /// from each pod spec.
    #[serde(default)]
    pub hostname: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct VfioNvidiaDevices {
    /// Regex pattern for NVIDIA GPU CDI annotation values.
    #[serde(skip_serializing)]
    pub gpu_anno_value_regex: String,

    /// Device type for NVIDIA GPU VFIO devices (gk variant).
    #[serde(skip_serializing)]
    pub gpu_gk_device_type: String,

    /// Deprecated: K8s extended resource names that each count as one NVIDIA
    /// passthrough GPU. Settings::new folds them into `gpu_resource_counts`
    /// with a weight of 1 and leaves this empty.
    #[serde(default, skip_serializing)]
    pub pgpu_resource_keys: Vec<String>,

    /// K8s extended resource names treated as NVIDIA passthrough GPU requests,
    /// mapped to the number of physical GPUs one unit of the resource stands
    /// for (e.g. 8 for a resource that allocates eight GPUs at once).
    ///
    /// This is generation-time configuration; policy enforcement does not need it.
    /// We therefore skip serializing it into `policy_data`.
    #[serde(default, skip_serializing)]
    pub gpu_resource_counts: BTreeMap<String, usize>,
}

impl VfioNvidiaDevices {
    pub fn fold_legacy_pgpu_resource_keys(&mut self) {
        for key in std::mem::take(&mut self.pgpu_resource_keys) {
            self.gpu_resource_counts.entry(key).or_insert(1);
        }
    }
}

enum K8sEnvFromSource {
    ConfigMap(config_map::ConfigMap),
    Secret(secret::Secret),
}

impl AgentPolicy {
    pub(crate) fn exit_if_invalid_pod_security_context(resource: &dyn yaml::K8sResource) {
        // Kubernetes passes Pod-level UID and GID directly to the sandbox. CRI requires a sandbox
        // UID when a GID is set, so the runtime must reject this before consulting the pause image.
        if resource
            .get_pod_security_context()
            .is_some_and(|context| context.runAsGroup.is_some() && context.runAsUser.is_none())
        {
            eprintln!("ERROR: pod securityContext.runAsGroup requires securityContext.runAsUser.");
            exit(1);
        }
    }

    pub async fn from_files(config: &utils::Config) -> Result<AgentPolicy> {
        let mut config_maps = Vec::new();
        let mut secrets = Vec::new();
        let mut resources = Vec::new();
        let yaml_contents = yaml::get_input_yaml(&config.yaml_file)?;

        for document in serde_yaml::Deserializer::from_str(&yaml_contents) {
            let doc_mapping = Value::deserialize(document)?;
            if doc_mapping != Value::Null {
                let yaml_string = serde_yaml::to_string(&doc_mapping)?;
                let silent = config.silent_unsupported_fields;
                let (mut resource, kind) = yaml::new_k8s_resource(&yaml_string, silent)?;

                // Filter out resources that don't match the runtime class name.
                if let Some(resource_runtime_name) = resource.get_runtime_class_name() {
                    if !config.runtime_class_names.is_empty()
                        && !config
                            .runtime_class_names
                            .iter()
                            .any(|prefix| resource_runtime_name.starts_with(prefix))
                    {
                        resource =
                            boxed::Box::new(no_policy::NoPolicyResource { yaml: yaml_string });
                        resources.push(resource);
                        continue;
                    }
                }

                Self::exit_if_invalid_pod_security_context(&*resource);
                resource.init(config, &doc_mapping, silent).await;

                // ConfigMap and Secret documents contain additional input for policy generation.
                if kind.eq("ConfigMap") {
                    let config_map: config_map::ConfigMap = serde_yaml::from_str(&yaml_string)?;
                    debug!("{:#?}", config_map);
                    config_maps.push(config_map);
                } else if kind.eq("Secret") {
                    let secret: secret::Secret = serde_yaml::from_str(&yaml_string)?;
                    debug!("{:#?}", secret);
                    secrets.push(secret);
                }

                // Although copies of ConfigMap and Secret resources get created above,
                // those resources still have to be present in the resources vector, because
                // the elements of this vector will eventually be used to create the output
                // YAML file.
                resources.push(resource);
            }
        }

        if let Some(config_files) = &config.config_files {
            for resource_file in config_files {
                for config_resource in parse_config_file(resource_file.to_string(), config).await? {
                    match config_resource {
                        K8sEnvFromSource::ConfigMap(config_map) => {
                            config_maps.push(config_map);
                        }
                        K8sEnvFromSource::Secret(secret) => {
                            secrets.push(secret);
                        }
                    }
                }
            }
        }

        if let Ok(rules) = read_to_string(&config.rego_rules_path) {
            Ok(AgentPolicy {
                resources,
                rules,
                config_maps,
                secrets,
                config: config.clone(),
            })
        } else {
            panic!("Cannot open file {}. Please copy it to the current directory or specify the path to it using the -p parameter.",
                config.rego_rules_path);
        }
    }

    pub fn export_policy(&mut self) {
        let mut yaml_string = String::new();
        for i in 0..self.resources.len() {
            let annotation = self.resources[i].generate_initdata_anno(self);
            yaml_string += &self.resources[i].serialize(&annotation);
        }

        if let Some(yaml_file) = &self.config.yaml_file {
            std::fs::OpenOptions::new()
                .write(true)
                .truncate(true)
                .create(true)
                .open(yaml_file)
                .unwrap()
                .write_all(yaml_string.as_bytes())
                .unwrap();
        } else if !self.config.base64_out && !self.config.raw_out {
            std::io::stdout().write_all(yaml_string.as_bytes()).unwrap();
        }
    }

    pub fn generate_initdata_anno(&self, resource: &dyn yaml::K8sResource) -> String {
        let yaml_containers = resource.get_containers();
        let mut policy_containers = Vec::new();
        let settings = &self.config.settings;
        // k8s_resource_init() only adds a pause container for the Task API.
        let has_pause = settings.cluster_config.runtime_api == RuntimeApi::Task;

        for (i, yaml_container) in yaml_containers.iter().enumerate() {
            debug!("generate_initdata_anno: ========================= Container {i}");
            policy_containers.push(self.get_container_policy(
                resource,
                yaml_container,
                has_pause && i == 0,
            ));
        }

        let mut sandbox = settings.sandbox.clone();
        sandbox.hostname = resource.get_sandbox_hostname(&settings.common.dns_label);

        let policy_data = policy::PolicyData {
            containers: policy_containers,
            request_defaults: settings.request_defaults.clone(),
            common: settings.common.clone(),
            sandbox,
            devices: self.config.settings.devices.clone(),
            cluster_config: self.config.settings.cluster_config.clone(),
        };

        let json_data = serde_json::to_string_pretty(&policy_data).unwrap();
        let policy = format!("{}\npolicy_data := {json_data}", self.rules);
        let mut initdata = self.config.initdata.clone();
        initdata.insert_data("policy.rego", policy.clone());
        let encoded = kata_types::initdata::encode_initdata(&initdata);

        if self.config.raw_out {
            std::io::stdout().write_all(policy.as_bytes()).unwrap();
        }
        if self.config.base64_out {
            std::io::stdout().write_all(encoded.as_bytes()).unwrap();
        }

        encoded
    }

    pub fn get_container_policy(
        &self,
        resource: &dyn yaml::K8sResource,
        yaml_container: &pod::Container,
        is_pause_container: bool,
    ) -> ContainerPolicy {
        let c_settings = self
            .config
            .settings
            .get_container_settings(is_pause_container);
        let mut root = c_settings.Root.clone();
        root.Readonly = yaml_container.read_only_root_filesystem();

        let namespace = resource.get_namespace().unwrap_or_default();

        let use_host_network = resource.use_host_network();
        let annotations = get_container_annotations(
            resource,
            yaml_container,
            is_pause_container,
            &namespace,
            c_settings,
            use_host_network,
        );

        let is_privileged = yaml_container.is_privileged();
        let needs_privileged_mounts = is_privileged
            || (is_pause_container && resource.get_containers().iter().any(|c| c.is_privileged()));

        let process = self.get_container_process(
            resource,
            yaml_container,
            is_pause_container,
            &namespace,
            c_settings,
            is_privileged,
        );

        let mut mounts = containerd::get_mounts(is_pause_container, needs_privileged_mounts);
        mount_and_storage::get_policy_mounts(
            &self.config.settings,
            &mut mounts,
            yaml_container,
            is_pause_container,
        );

        let mut storages = Default::default();
        resource.get_container_mounts_and_storages(
            &mut mounts,
            &mut storages,
            yaml_container,
            &self.config.settings,
        );
        get_erofs_layer_storages(
            &mut storages,
            self.config.settings.common.image_layer_verification,
            yaml_container.registry.get_image_layers(),
        );

        let mut linux = containerd::get_linux(is_privileged);
        linux.Namespaces = get_kata_namespaces(is_pause_container, use_host_network);

        if !c_settings.Linux.MaskedPaths.is_empty() {
            linux.MaskedPaths.clone_from(&c_settings.Linux.MaskedPaths);
        }
        if !c_settings.Linux.ReadonlyPaths.is_empty() {
            linux
                .ReadonlyPaths
                .clone_from(&c_settings.Linux.ReadonlyPaths);
        }

        let sandbox_pidns = if is_pause_container {
            false
        } else {
            resource.use_sandbox_pidns()
        };
        let exec_commands = yaml_container.get_exec_commands();

        let mut devices: Vec<agent::Device> = vec![];
        if let Some(volumeDevices) = &yaml_container.volumeDevices {
            for volumeDevice in volumeDevices {
                if volumeDevice
                    .devicePath
                    .starts_with(&self.config.settings.devices.vfio.device_path)
                {
                    panic!(
                        "Requested volume device file path '{}' conflicts with the file path reserved for VFIO device passthrough '{}'. \
                         Note: for VFIO device passthrough, use resource limits (e.g., nvidia.com/gpu).",
                        volumeDevice.devicePath,
                        self.config.settings.devices.vfio.device_path
                    );
                }

                let mut device = agent::Device::new();
                device.set_container_path(volumeDevice.devicePath.clone());
                devices.push(device);

                linux.Devices.push(KataLinuxDevice {
                    Type: "".to_string(),
                    Path: volumeDevice.devicePath.clone(),
                })
            }
        }

        // Generate expected device entries and annotation key-value pairs for VFIO devices
        let mut runtime_anno_patterns = BTreeMap::new();
        if let Some(nvidia_pgpu_count) = yaml_container
            .get_nvidia_pgpu_count(&self.config.settings.devices.vfio.nvidia.gpu_resource_counts)
        {
            if nvidia_pgpu_count > 0 {
                for _ in 0..nvidia_pgpu_count {
                    let mut device = agent::Device::new();
                    // The actual device number <device_path><device_number> is assigned at
                    // runtime by the device plugin. Here at policy generation time, we set
                    // the device path prefix <device_path>. When enforcing the policy, we
                    // we validate against this prefix and compare the observed device
                    // number with the number from the provided CDI annotations.
                    device
                        .set_container_path(self.config.settings.devices.vfio.device_path.clone());
                    device.set_type(
                        self.config
                            .settings
                            .devices
                            .vfio
                            .nvidia
                            .gpu_gk_device_type
                            .clone(),
                    );
                    device.set_vm_path("".to_string());
                    devices.push(device);
                }

                runtime_anno_patterns.insert(
                    self.config.settings.devices.vfio.anno_key_regex.clone(),
                    self.config
                        .settings
                        .devices
                        .vfio
                        .nvidia
                        .gpu_anno_value_regex
                        .clone(),
                );
            }
        }

        // Whether these appear on the OCI spec depends on the container runtime configuration
        // (e.g. containerd `container_annotations` allowlisting `io.kubernetes.container.*`).
        // When allowed, the kubelet passes path/policy (defaults: /dev/termination-log, File).
        // Do not put them in OCI.Annotations — that would require every CreateContainer input to
        // carry the same keys. Optional keys are allowed via runtime_anno_patterns instead.
        if !is_pause_container {
            runtime_anno_patterns.insert(
                "^io\\.kubernetes\\.container\\.terminationMessagePath$".to_string(),
                "^/.*$".to_string(),
            );
            runtime_anno_patterns.insert(
                "^io\\.kubernetes\\.container\\.terminationMessagePolicy$".to_string(),
                "^(File|FallbackToLogsOnError)$".to_string(),
            );
        }

        for default_device in &c_settings.Linux.Devices {
            linux.Devices.push(default_device.clone())
        }

        linux.Sysctl.extend(c_settings.Linux.Sysctl.clone());
        for sysctl in resource.get_sysctls() {
            linux.Sysctl.insert(sysctl.name, sysctl.value);
        }

        ContainerPolicy {
            image: yaml_container.image.clone(),
            OCI: KataSpec {
                Version: self.config.settings.kata_config.oci_version.clone(),
                Process: process,
                Root: root,
                Mounts: mounts,
                Hooks: None,
                Annotations: annotations,
                Linux: linux,
            },
            storages,
            devices,
            sandbox_pidns,
            exec_commands,
            runtime_anno_patterns,
        }
    }

    fn exit_if_guest_pull_needs_security_context(
        &self,
        resource: &dyn yaml::K8sResource,
        yaml_container: &pod::Container,
        is_pause_container: bool,
        process: &KataProcess,
    ) {
        if is_pause_container || !self.config.settings.cluster_config.guest_pull {
            return;
        }

        let pod_security_context = resource.get_pod_security_context();
        let uid = i64::from(process.User.UID);
        let gid = i64::from(process.User.GID);

        let effective_run_as_user = yaml_container
            .run_as_user()
            .or_else(|| pod_security_context.and_then(|context| context.runAsUser));
        let explicit_uid = effective_run_as_user == Some(uid);

        let effective_run_as_group = yaml_container
            .run_as_group()
            .or_else(|| pod_security_context.and_then(|context| context.runAsGroup));
        let explicit_gid = effective_run_as_group == Some(gid);

        let mut explicitly_added_gids = BTreeSet::new();
        if let Some(context) = pod_security_context {
            if let Some(fs_group) = context.fsGroup {
                explicitly_added_gids.insert(u32::try_from(fs_group).unwrap());
            }
            if let Some(supplemental_groups) = &context.supplementalGroups {
                explicitly_added_gids.extend(supplemental_groups.iter().copied());
            }
        }

        let missing_uid = process.User.UID != 0 && !explicit_uid;
        let missing_gid = process.User.GID != 0 && !explicit_gid;

        let missing_supplemental_groups: Vec<u32> = process
            .User
            .AdditionalGids
            .iter()
            .copied()
            .filter(|additional_gid| {
                *additional_gid != process.User.GID
                    && !explicitly_added_gids.contains(additional_gid)
            })
            .collect();

        if !missing_uid && !missing_gid && missing_supplemental_groups.is_empty() {
            return;
        }

        let mut recommendations = Vec::new();
        if missing_uid || missing_gid {
            let mut container_recommendation = format!(
                "containers:\n  - name: {}\n    securityContext:",
                yaml_container.name
            );
            if process.User.UID != 0 {
                container_recommendation
                    .push_str(&format!("\n      runAsUser: {}", process.User.UID));
            }
            if process.User.GID != 0 {
                container_recommendation
                    .push_str(&format!("\n      runAsGroup: {}", process.User.GID));
            }
            recommendations.push(container_recommendation);
        }
        if !missing_supplemental_groups.is_empty() {
            let supplemental_groups = missing_supplemental_groups
                .iter()
                .map(|gid| gid.to_string())
                .collect::<Vec<_>>()
                .join(", ");
            recommendations.push(format!(
                "securityContext:\n  supplementalGroups: [{supplemental_groups}]"
            ));
        }
        let recommendation = recommendations.join("\n");

        eprintln!(
            "ERROR: guest_pull is enabled for container '{}' using image '{}'. \
             The generated policy expects UID={}, GID={}, AdditionalGids={:?}; \
             containerd may not reproduce image-derived user/group values when image layers are pulled in the guest. \
             Set explicit Kubernetes securityContext values, for example:\n{}\n\
             See docs/Limitations.md#guest-pulled-container-images.",
            yaml_container.name,
            yaml_container.image,
            process.User.UID,
            process.User.GID,
            process.User.AdditionalGids,
            recommendation
        );
        exit(1);
    }

    fn get_container_process(
        &self,
        resource: &dyn yaml::K8sResource,
        yaml_container: &pod::Container,
        is_pause_container: bool,
        namespace: &str,
        c_settings: &KataSpec,
        is_privileged: bool,
    ) -> KataProcess {
        ///////////////////////////////////////////////////////////////////////////////////////
        // Start with the Default Unix Spec from
        // https://github.com/containerd/containerd/blob/release/1.6/oci/spec.go#L132
        let mut process = containerd::get_process(is_privileged, &self.config.settings.common);
        debug!(
            "get_container_process: after containerd::get_process: process = {:?}",
            process
        );

        ///////////////////////////////////////////////////////////////////////////////////////
        // Container-level settings from user's YAML.
        yaml_container.apply_capabilities(&mut process.Capabilities, &self.config.settings.common);
        debug!(
            "get_container_process: after apply_capabilities: process = {:?}",
            process
        );

        let (yaml_has_command, yaml_has_args) = yaml_container.get_process_args(&mut process.Args);

        ///////////////////////////////////////////////////////////////////////////////////////
        // Container image settings.
        yaml_container.registry.get_process(
            &mut process,
            yaml_has_command,
            yaml_has_args,
            is_pause_container,
        );
        debug!(
            "get_container_process: after registry.get_processs: process = {:?}",
            process
        );

        // containerd applies WithAdditionalGIDs to workload containers even
        // when no user is configured. That always includes the process's
        // primary GID, including GID 0 for the default root user.
        if !is_pause_container {
            process.User.AdditionalGids.insert(process.User.GID);
        }

        if let Some(tty) = yaml_container.tty {
            process.Terminal = tty;
            if tty && !is_pause_container {
                process.Env.push("TERM=xterm".to_string());
            }
        }

        let service_account_name = if let Some(s) = &yaml_container.serviceAccountName {
            s
        } else {
            "default"
        };

        yaml_container.get_env_variables(
            &mut process.Env,
            &self.config_maps,
            &self.secrets,
            namespace,
            resource,
            service_account_name,
            &self.config.settings.allow_unsafe_variables,
        );
        debug!(
            "get_container_process: after get_env_variables: User = {:?}",
            process.User
        );

        substitute_env_variables(&mut process.Env);
        debug!(
            "get_container_process: after substitute_env_variables: User = {:?}",
            process.User
        );

        substitute_args_env_variables(&mut process.Args, &process.Env);
        debug!(
            "get_container_process: after substitute_args_env_variables: User = {:?}",
            process.User
        );

        ///////////////////////////////////////////////////////////////////////////////////////
        // genpolicy-settings.json information.
        c_settings.apply_process_defaults(&mut process);
        debug!(
            "get_container_process: after c_settings.apply_process_defaults: Args = {:?}, Env = {:?}",
            process.Args, process.Env
        );

        ///////////////////////////////////////////////////////////////////////////////////////
        // First, apply pod-level UID and GID values.
        let mut must_check_passwd = false;
        resource.get_process_fields(&mut process, &mut must_check_passwd, is_pause_container);
        debug!(
            "get_container_process: after resource.get_process_fields: must_check_passwd = {must_check_passwd}, User = {:?}",
            process.User
        );

        if must_check_passwd {
            ///////////////////////////////////////////////////////////////////////////////////
            // Settings based on container image.
            let uid = process.User.UID;
            let gid = match yaml_container.registry.get_gid_from_passwd_uid(uid) {
                Ok(g) => g,
                Err(e) => {
                    debug!("get_container_process: no GID for UID = {uid} in container image, error {e}");
                    0
                }
            };
            process.User.GID = gid;
            debug!(
                "get_container_process: after registry.get_gid_from_passwd_uid: User = {:?}",
                process.User
            );

            process.User.AdditionalGids.clear();
            debug!(
                "get_container_process: cleared AdditionalGids due to runAsUser = {}, User = {:?}",
                process.User.UID, process.User
            );

            process.User.AdditionalGids.insert(gid);
            debug!(
                "get_container_process: inserted GID = {gid} into AdditionalGids: User = {:?}",
                process.User
            );
        }

        ///////////////////////////////////////////////////////////////////////////////////////
        // Next, apply container-level UID and GID overrides.
        let pod_run_as_group_is_set = resource
            .get_pod_security_context()
            .is_some_and(|context| context.runAsGroup.is_some());
        yaml_container.get_process_fields(&mut process, pod_run_as_group_is_set);
        debug!(
            "get_container_process: after yaml_container.get_process_fields: User = {:?}",
            process.User
        );

        // Finally, apply pod-level fsGroup and supplementalGroups after container-level ID
        // overrides.
        apply_pod_groups_to_process(
            &mut process,
            resource.get_pod_security_context(),
            is_pause_container,
            yaml_container.registry.has_configured_user(),
        );
        debug!(
            "get_container_process: after apply_pod_fs_group_and_supplemental_groups: User = {:?}",
            process.User
        );

        debug!(
            "get_container_process: returning: User = {:?}",
            process.User
        );
        self.exit_if_guest_pull_needs_security_context(
            resource,
            yaml_container,
            is_pause_container,
            &process,
        );
        process
    }
}

fn apply_pod_groups_to_process(
    process: &mut KataProcess,
    security_context: Option<&pod::PodSecurityContext>,
    is_pause_container: bool,
    image_has_configured_user: bool,
) {
    let pause_user_is_overridden = is_pause_container
        && security_context
            .is_some_and(|context| context.runAsUser.is_some() || context.runAsGroup.is_some());

    // Resolving either the pause image user or an explicit sandbox user
    // replaces AdditionalGids with that user's primary GID. If neither
    // supplies a user, the pod's fsGroup and supplementalGroups remain.
    if !is_pause_container || (!image_has_configured_user && !pause_user_is_overridden) {
        yaml::apply_pod_fs_group_and_supplemental_groups(process, security_context);
    }
}

impl KataSpec {
    fn add_annotations(&self, annotations: &mut BTreeMap<String, String>) {
        for a in &self.Annotations {
            annotations.entry(a.0.clone()).or_insert(a.1.clone());
        }
    }

    fn apply_process_defaults(&self, process: &mut KataProcess) {
        add_missing_strings(&self.Process.Args, &mut process.Args);

        add_missing_strings(&self.Process.Env, &mut process.Env);
    }
}

async fn parse_config_file(
    yaml_file: String,
    config: &utils::Config,
) -> Result<Vec<K8sEnvFromSource>> {
    let mut k8sRes = Vec::new();
    let yaml_contents = yaml::get_input_yaml(&Some(yaml_file))?;
    for document in serde_yaml::Deserializer::from_str(&yaml_contents) {
        let doc_mapping = Value::deserialize(document)?;
        if doc_mapping != Value::Null {
            let yaml_string = serde_yaml::to_string(&doc_mapping)?;
            let silent = config.silent_unsupported_fields;
            let (mut resource, kind) = yaml::new_k8s_resource(&yaml_string, silent)?;

            resource.init(config, &doc_mapping, silent).await;

            // ConfigMap and Secret documents contain additional input for policy generation.
            if kind.eq("ConfigMap") {
                let config_map: config_map::ConfigMap = serde_yaml::from_str(&yaml_string)?;
                debug!("{:#?}", config_map);
                k8sRes.push(K8sEnvFromSource::ConfigMap(config_map));
            } else if kind.eq("Secret") {
                let secret: secret::Secret = serde_yaml::from_str(&yaml_string)?;
                debug!("{:#?}", secret);
                k8sRes.push(K8sEnvFromSource::Secret(secret));
            }
        }
    }

    Ok(k8sRes)
}

fn substitute_env_variables(env: &mut Vec<String>) {
    loop {
        let mut substituted = false;

        for i in 0..env.len() {
            let components: Vec<&str> = env[i].split('=').collect();
            if components.len() == 2 {
                if let Some((start, end)) = find_subst_target(components[1]) {
                    if let Some(new_value) = substitute_variable(components[1], start, end, env) {
                        let new_var = format!("{}={new_value}", components[0]);
                        debug!("Replacing env variable <{}> with <{new_var}>", env[i]);
                        env[i] = new_var;
                        substituted = true;
                    }
                }
            }
        }

        if !substituted {
            break;
        }
    }
}

fn find_subst_target(env_value: &str) -> Option<(usize, usize)> {
    if let Some(mut start) = env_value.find("$(") {
        start += 2;
        if env_value.len() > start {
            if let Some(end) = env_value[start..].find(')') {
                return Some((start, start + end));
            }
        }
    }

    None
}

fn substitute_variable(
    env_var: &str,
    name_start: usize,
    name_end: usize,
    env: &Vec<String>,
) -> Option<String> {
    // Variables generated by this application.
    let internal_vars = [
        "bundle-id",
        "host-ip",
        "node-name",
        "pod-ip",
        "pod-uid",
        "sandbox-id",
        "sandbox-name",
        "sandbox-namespace",
    ];

    assert!(name_start < name_end);
    assert!(name_end < env_var.len());
    let name = env_var[name_start..name_end].to_string();
    debug!("Searching for the value of <{}>", name);

    for other_var in env {
        let components: Vec<&str> = other_var.split('=').collect();
        if components[0].eq(&name) {
            debug!("Found {} in <{}>", name, other_var);
            if components.len() == 2 {
                let mut replace = true;
                let value = &components[1];

                if let Some((start, end)) = find_subst_target(value) {
                    if internal_vars.contains(&&value[start..end]) {
                        // Variables used internally for Policy don't get expanded
                        // in the current design, so it's OK to use them as replacement
                        // in other env variables or command arguments.
                    } else {
                        // Don't substitute if the value includes variables to be
                        // substituted, to avoid circular substitutions.
                        replace = false;
                    }
                }

                if replace {
                    let from = format!("$({name})");
                    return Some(env_var.replace(&from, value));
                }
            }
        }
    }

    None
}

fn substitute_args_env_variables(args: &mut Vec<String>, env: &Vec<String>) {
    for arg in args {
        substitute_arg_env_variables(arg, env);
    }
}

fn substitute_arg_env_variables(arg: &mut String, env: &Vec<String>) {
    loop {
        let mut substituted = false;

        if let Some((start, end)) = find_subst_target(arg) {
            if let Some(new_value) = substitute_variable(arg, start, end, env) {
                debug!(
                    "substitute_arg_env_variables: replacing {} with {}",
                    &arg[start..end],
                    new_value
                );
                *arg = new_value;
                substituted = true;
            }
        }

        if !substituted {
            break;
        }
    }
}

fn get_container_annotations(
    resource: &dyn yaml::K8sResource,
    yaml_container: &pod::Container,
    is_pause_container: bool,
    namespace: &str,
    c_settings: &KataSpec,
    use_host_network: bool,
) -> BTreeMap<String, String> {
    let mut annotations = if let Some(a) = resource.get_annotations() {
        let mut a_cloned = a.clone();
        yaml::remove_policy_annotation(&mut a_cloned);
        a_cloned
    } else {
        BTreeMap::new()
    };

    c_settings.add_annotations(&mut annotations);

    if let Some(name) = resource.get_sandbox_name() {
        annotations
            .entry("io.kubernetes.cri.sandbox-name".to_string())
            .or_insert(format!("^{name}$"));
    }

    if !is_pause_container {
        let mut image_name = yaml_container.image.clone();
        if image_name.find(':').is_none() {
            image_name += ":latest";
        }
        annotations
            .entry("io.kubernetes.cri.image-name".to_string())
            .or_insert(image_name);
    }

    annotations.insert(
        "io.kubernetes.cri.sandbox-namespace".to_string(),
        namespace.to_string(),
    );

    if !yaml_container.name.is_empty() {
        annotations
            .entry("io.kubernetes.cri.container-name".to_string())
            .or_insert(yaml_container.name.clone());
    }

    if is_pause_container {
        let mut network_namespace = "^/var/run/netns/cni".to_string();
        if use_host_network {
            network_namespace += "test";
        }
        network_namespace += "-[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$";
        annotations
            .entry("nerdctl/network-namespace".to_string())
            .or_insert(network_namespace);
    }

    annotations
}

fn add_missing_strings(src: &Vec<String>, dest: &mut Vec<String>) {
    for src_string in src {
        if !dest.contains(src_string) {
            dest.push(src_string.clone());
        }
    }
    debug!("src = {:?}, dest = {:?}", src, dest)
}

/// Declare one dm-verity backed EROFS lower layer per image layer.
///
/// containerd gives each image layer its own `layer.erofs`, and runtime-rs presents each
/// as a GPT partition of a single block device, carrying the layer's dm-verity
/// parameters in `X-kata.dmverity.*` storage options.
///
/// Two things are declared. The *shape*: how many lower layers there are, that each is
/// EROFS, that each must be dm-verity backed, and where they mount. The layer count
/// comes from the image manifest, so a host cannot add an extra lower layer to a
/// container's stack, nor drop one, without the count disagreeing. And the *content*:
/// the exact dm-verity table each layer must present, whose root hash binds the mounted
/// bytes to the image the policy was generated for rather than merely requiring that
/// some verity device be present.
///
/// The root hash is derived by rebuilding the layer's EROFS image locally with
/// containerd's own `mkfs.erofs` invocation (see `crate::erofs`), which is reproducible
/// for a fixed erofs-utils version.
fn get_erofs_layer_storages(
    storages: &mut Vec<agent::Storage>,
    image_layer_verification: ImageLayerVerification,
    image_layers: &[registry::ImageLayer],
) {
    if image_layer_verification != ImageLayerVerification::HostErofsDmVerity {
        return;
    }

    // Number the partitions topmost layer first. `image_layers` is in OCI manifest order
    // (base first), but the runtime assigns GPT partitions in the order containerd's
    // snapshotter lists the erofs mounts, which is overlayfs lowerdir order -- topmost
    // first.
    for (index, layer) in image_layers.iter().rev().enumerate() {
        // Both registry paths fail when the dm-verity data can't be derived, so a missing
        // value here is a bug; fail loudly instead of declaring a layer nothing can match.
        assert!(
            !layer.verity_hash.is_empty() && layer.verity_hash_offset != 0,
            "layer {} of the image has no derived dm-verity root hash or hash offset, but \
             image_layer_verification is host-erofs-dm-verity",
            layer.diff_id,
        );

        storages.push(agent::Storage {
            driver: EROFS_VERITY_LAYER_DRIVER.to_string(),
            fstype: "erofs".to_string(),
            options: vec![
                "X-kata.overlay-lower".to_string(),
                "X-kata.multi-layer=true".to_string(),
                "X-kata.gpt-partitioned=true".to_string(),
                format!("X-kata.partition-number={}", index + 1),
                "X-kata.dmverity-enabled=true".to_string(),
                format!("X-kata.dmverity.roothash={}", layer.verity_hash),
                format!("X-kata.dmverity.hashoffset={}", layer.verity_hash_offset),
                format!(
                    "X-kata.dmverity.salt={}",
                    crate::verity::containerd_default_salt_hex()
                ),
                format!(
                    "X-kata.dmverity.no-superblock={}",
                    crate::verity::CONTAINERD_NO_SUPERBLOCK
                ),
            ],
            mount_point: "$(root_path)".to_string(),
            ..Default::default()
        });
    }
}

pub fn get_kata_namespaces(
    is_pause_container: bool,
    use_host_network: bool,
) -> Vec<KataLinuxNamespace> {
    let mut namespaces: Vec<KataLinuxNamespace> = vec![KataLinuxNamespace {
        Type: "ipc".to_string(),
        Path: "".to_string(),
    }];

    if !is_pause_container || !use_host_network {
        namespaces.push(KataLinuxNamespace {
            Type: "uts".to_string(),
            Path: "".to_string(),
        });
    }

    namespaces.push(KataLinuxNamespace {
        Type: "mount".to_string(),
        Path: "".to_string(),
    });

    namespaces
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pod_security_context(yaml: &str) -> pod::PodSecurityContext {
        serde_yaml::from_str(yaml).unwrap()
    }

    fn additional_gids(process: &KataProcess) -> Vec<u32> {
        process.User.AdditionalGids.iter().copied().collect()
    }

    #[test]
    fn pause_without_image_or_pod_user_keeps_pod_groups() {
        let context = pod_security_context(
            "fsGroup: 997\n\
             supplementalGroups: [998, 999]\n",
        );
        let mut process = KataProcess::default();

        apply_pod_groups_to_process(&mut process, Some(&context), true, false);

        assert_eq!(additional_gids(&process), vec![997, 998, 999]);
    }

    #[test]
    fn pause_with_pod_user_keeps_only_resolved_primary_gid() {
        for user_override in ["runAsUser: 2000", "runAsGroup: 2000"] {
            let context = pod_security_context(&format!(
                "{user_override}\n\
                 fsGroup: 997\n\
                 supplementalGroups: [998, 999]\n"
            ));
            let mut process = KataProcess::default();
            process.User.AdditionalGids.insert(2000);

            apply_pod_groups_to_process(&mut process, Some(&context), true, false);

            assert_eq!(
                additional_gids(&process),
                vec![2000],
                "override: {user_override}"
            );
        }
    }

    #[test]
    fn pause_with_image_user_keeps_only_image_primary_gid() {
        let context = pod_security_context(
            "fsGroup: 997\n\
             supplementalGroups: [998, 999]\n",
        );
        let mut process = KataProcess::default();
        process.User.AdditionalGids.insert(65535);

        apply_pod_groups_to_process(&mut process, Some(&context), true, true);

        assert_eq!(additional_gids(&process), vec![65535]);
    }

    #[test]
    fn workload_process_still_receives_pod_groups() {
        let context = pod_security_context(
            "runAsUser: 2000\n\
             runAsGroup: 2000\n\
             fsGroup: 997\n\
             supplementalGroups: [998, 999]\n",
        );
        let mut process = KataProcess::default();
        process.User.AdditionalGids.insert(2000);

        apply_pod_groups_to_process(&mut process, Some(&context), false, true);

        assert_eq!(additional_gids(&process), vec![997, 998, 999, 2000]);
    }

    #[test]
    fn image_layer_verification_accepts_known_values() {
        for (value, expected) in [
            ("none", ImageLayerVerification::None),
            (
                "host-erofs-dm-verity",
                ImageLayerVerification::HostErofsDmVerity,
            ),
        ] {
            let parsed: ImageLayerVerification =
                serde_json::from_value(serde_json::json!(value)).unwrap();
            assert_eq!(parsed, expected, "value: {value}");
        }
    }

    #[test]
    fn image_layer_verification_rejects_unknown_values() {
        for value in ["host-erofs-dmverity", "Host-EROFS-DM-Verity", ""] {
            assert!(
                serde_json::from_value::<ImageLayerVerification>(serde_json::json!(value)).is_err(),
                "value: {value}"
            );
        }
    }
}
