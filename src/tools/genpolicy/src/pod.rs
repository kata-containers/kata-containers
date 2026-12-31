// Copyright (c) 2023 Microsoft Corporation
//
// SPDX-License-Identifier: Apache-2.0
//

// Allow K8s YAML field names.
#![allow(non_snake_case)]

use crate::config_map;
use crate::obj_meta;
use crate::policy;
use crate::registry;
use crate::secret;
use crate::settings;
use crate::utils::Config;
use crate::volume;
use crate::yaml;

use async_trait::async_trait;
use log::{debug, warn};
use protocols::agent;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

const UNRESOLVED_SOURCE_HINT: &str = "could not be resolved; check that it is passed \
with --config-file or as another document in the input YAML";

/// Returns the substitution placeholder for a value genpolicy cannot
/// resolve, refusing to generate a policy unless the user opted in.
fn unsafe_variable(
    allow_unsafe_variables: &BTreeMap<String, bool>,
    name: &str,
    used_by: &str,
) -> String {
    if allow_unsafe_variables.get(name) != Some(&true) {
        panic!(
            "genpolicy cannot determine the value of {used_by} ({name}), so the generated \
             policy would accept any value the host supplies for it. \
             See src/tools/genpolicy/drop-in-examples/README.md#unsafe-variables."
        );
    }

    format!("$({name})")
}

/// See Reference / Kubernetes API / Workload Resources / Pod.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Pod {
    apiVersion: String,
    kind: String,
    pub metadata: obj_meta::ObjectMeta,
    pub spec: PodSpec,

    #[serde(skip)]
    doc_mapping: serde_yaml::Value,
}

/// See Reference / Kubernetes API / Workload Resources / Pod.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PodSpec {
    pub containers: Vec<Container>,

    #[serde(skip_serializing_if = "Option::is_none")]
    nodeSelector: Option<BTreeMap<String, String>>,

    #[serde(skip_serializing_if = "Option::is_none")]
    restartPolicy: Option<String>,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub runtimeClassName: Option<String>,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub initContainers: Option<Vec<Container>>,

    #[serde(skip_serializing_if = "Option::is_none")]
    imagePullSecrets: Option<Vec<LocalObjectReference>>,

    #[serde(skip_serializing_if = "Option::is_none")]
    affinity: Option<Affinity>,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub volumes: Option<Vec<volume::Volume>>,

    #[serde(skip_serializing_if = "Option::is_none")]
    nodeName: Option<String>,

    #[serde(skip_serializing_if = "Option::is_none")]
    serviceAccountName: Option<String>,

    #[serde(skip_serializing_if = "Option::is_none")]
    serviceAccount: Option<String>,

    #[serde(skip_serializing_if = "Option::is_none")]
    terminationGracePeriodSeconds: Option<i64>,

    #[serde(skip_serializing_if = "Option::is_none")]
    tolerations: Option<Vec<Toleration>>,

    #[serde(skip_serializing_if = "Option::is_none")]
    hostname: Option<String>,

    #[serde(skip_serializing_if = "Option::is_none")]
    hostnameOverride: Option<String>,

    #[serde(skip_serializing_if = "Option::is_none")]
    subdomain: Option<String>,

    #[serde(skip_serializing_if = "Option::is_none")]
    setHostnameAsFQDN: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    hostAliases: Option<Vec<HostAlias>>,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub hostNetwork: Option<bool>,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub shareProcessNamespace: Option<bool>,

    #[serde(skip_serializing_if = "Option::is_none")]
    dnsConfig: Option<PodDNSConfig>,

    #[serde(skip_serializing_if = "Option::is_none")]
    dnsPolicy: Option<String>,

    #[serde(skip_serializing_if = "Option::is_none")]
    topologySpreadConstraints: Option<Vec<TopologySpreadConstraint>>,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub securityContext: Option<PodSecurityContext>,

    #[serde(skip_serializing_if = "Option::is_none")]
    priorityClassName: Option<String>,

    #[serde(skip_serializing_if = "Option::is_none")]
    preemptionPolicy: Option<String>,

    #[serde(skip_serializing_if = "Option::is_none")]
    priority: Option<i32>,

    #[serde(skip_serializing_if = "Option::is_none")]
    schedulerName: Option<String>,

    #[serde(skip_serializing_if = "Option::is_none")]
    resources: Option<ResourceRequirements>,
}

/// See Reference / Kubernetes API / Workload Resources / Pod.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Container {
    /// Container image registry information.
    #[serde(skip)]
    pub registry: registry::Container,

    pub name: String,
    pub image: String,

    #[serde(skip_serializing_if = "Option::is_none")]
    imagePullPolicy: Option<String>,

    #[serde(skip_serializing_if = "Option::is_none")]
    securityContext: Option<SecurityContext>,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub volumeMounts: Option<Vec<VolumeMount>>,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub volumeDevices: Option<Vec<VolumeDevice>>,

    #[serde(skip_serializing_if = "Option::is_none")]
    env: Option<Vec<EnvVar>>,

    #[serde(skip_serializing_if = "Option::is_none")]
    envFrom: Option<Vec<EnvFromSource>>,

    #[serde(skip_serializing_if = "Option::is_none")]
    resources: Option<ResourceRequirements>,

    #[serde(skip_serializing_if = "Option::is_none")]
    ports: Option<Vec<ContainerPort>>,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub command: Option<Vec<String>>,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub args: Option<Vec<String>>,

    #[serde(skip_serializing_if = "Option::is_none")]
    lifecycle: Option<Lifecycle>,

    #[serde(skip_serializing_if = "Option::is_none")]
    livenessProbe: Option<Probe>,

    #[serde(skip_serializing_if = "Option::is_none")]
    readinessProbe: Option<Probe>,

    #[serde(skip_serializing_if = "Option::is_none")]
    startupProbe: Option<Probe>,

    #[serde(skip_serializing_if = "Option::is_none")]
    restartPolicy: Option<String>,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub serviceAccountName: Option<String>,

    #[serde(skip_serializing_if = "Option::is_none")]
    stdin: Option<bool>,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub tty: Option<bool>,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub terminationMessagePath: Option<String>,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub terminationMessagePolicy: Option<String>,
}

/// See Reference / Kubernetes API / Workload Resources / Pod.
#[derive(Clone, Debug, Serialize, Deserialize)]
struct Affinity {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub nodeAffinity: Option<NodeAffinity>,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub podAntiAffinity: Option<PodAntiAffinity>,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub podAffinity: Option<PodAffinity>,
}

/// See Reference / Kubernetes API / Workload Resources / Pod.
#[derive(Clone, Debug, Serialize, Deserialize)]
struct NodeAffinity {
    #[serde(skip_serializing_if = "Option::is_none")]
    requiredDuringSchedulingIgnoredDuringExecution: Option<NodeSelector>,

    #[serde(skip_serializing_if = "Option::is_none")]
    preferredDuringSchedulingIgnoredDuringExecution: Option<Vec<PreferredSchedulingTerm>>,
}

/// See Reference / Kubernetes API / Workload Resources / Pod.
#[derive(Clone, Debug, Serialize, Deserialize)]
struct PreferredSchedulingTerm {
    weight: i32,
    preference: NodeSelectorTerm,
}

/// See Reference / Kubernetes API / Workload Resources / Pod.
#[derive(Clone, Debug, Serialize, Deserialize)]
struct NodeSelector {
    nodeSelectorTerms: Vec<NodeSelectorTerm>,
}

/// See Reference / Kubernetes API / Workload Resources / Pod.
#[derive(Clone, Debug, Serialize, Deserialize)]
struct NodeSelectorTerm {
    #[serde(skip_serializing_if = "Option::is_none")]
    matchExpressions: Option<Vec<NodeSelectorRequirement>>,

    #[serde(skip_serializing_if = "Option::is_none")]
    matchFields: Option<Vec<NodeSelectorRequirement>>,
}

/// See Reference / Kubernetes API / Workload Resources / Pod.
#[derive(Clone, Debug, Serialize, Deserialize)]
struct NodeSelectorRequirement {
    key: String,
    operator: String,

    #[serde(skip_serializing_if = "Option::is_none")]
    values: Option<Vec<String>>,
}

/// See Reference / Kubernetes API / Workload Resources / Pod.
#[derive(Clone, Debug, Serialize, Deserialize)]
struct PodAffinity {
    #[serde(skip_serializing_if = "Option::is_none")]
    preferredDuringSchedulingIgnoredDuringExecution: Option<Vec<WeightedPodAffinityTerm>>,

    #[serde(skip_serializing_if = "Option::is_none")]
    requiredDuringSchedulingIgnoredDuringExecution: Option<Vec<PodAffinityTerm>>,
}

/// See Reference / Kubernetes API / Workload Resources / Pod.
#[derive(Clone, Debug, Serialize, Deserialize)]
struct PodAntiAffinity {
    #[serde(skip_serializing_if = "Option::is_none")]
    preferredDuringSchedulingIgnoredDuringExecution: Option<Vec<WeightedPodAffinityTerm>>,

    #[serde(skip_serializing_if = "Option::is_none")]
    requiredDuringSchedulingIgnoredDuringExecution: Option<Vec<PodAffinityTerm>>,
}

/// See Reference / Kubernetes API / Workload Resources / Pod.
#[derive(Clone, Debug, Serialize, Deserialize)]
struct WeightedPodAffinityTerm {
    weight: i32,
    podAffinityTerm: PodAffinityTerm,
}

/// See Reference / Kubernetes API / Workload Resources / Pod.
#[derive(Clone, Debug, Serialize, Deserialize)]
struct PodAffinityTerm {
    topologyKey: String,

    #[serde(skip_serializing_if = "Option::is_none")]
    labelSelector: Option<yaml::LabelSelector>,

    #[serde(skip_serializing_if = "Option::is_none")]
    matchLabelKeys: Option<Vec<String>>,

    #[serde(skip_serializing_if = "Option::is_none")]
    mismatchLabelKeys: Option<Vec<String>>,

    #[serde(skip_serializing_if = "Option::is_none")]
    namespaceSelector: Option<yaml::LabelSelector>,

    #[serde(skip_serializing_if = "Option::is_none")]
    namespaces: Option<Vec<String>>,
}

/// See Reference / Kubernetes API / Workload Resources / Pod.
#[derive(Clone, Debug, Serialize, Deserialize)]
struct Probe {
    #[serde(skip_serializing_if = "Option::is_none")]
    exec: Option<ExecAction>,

    #[serde(skip_serializing_if = "Option::is_none")]
    initialDelaySeconds: Option<i32>,

    #[serde(skip_serializing_if = "Option::is_none")]
    timeoutSeconds: Option<i32>,

    #[serde(skip_serializing_if = "Option::is_none")]
    periodSeconds: Option<i32>,

    #[serde(skip_serializing_if = "Option::is_none")]
    terminationGracePeriodSeconds: Option<i32>,

    #[serde(skip_serializing_if = "Option::is_none")]
    failureThreshold: Option<i32>,

    #[serde(skip_serializing_if = "Option::is_none")]
    successThreshold: Option<i32>,

    #[serde(skip_serializing_if = "Option::is_none")]
    httpGet: Option<HTTPGetAction>,

    #[serde(skip_serializing_if = "Option::is_none")]
    tcpSocket: Option<TCPSocketAction>,

    #[serde(skip_serializing_if = "Option::is_none")]
    grpc: Option<GRPCAction>,
    // TODO: additional fields.
}

/// See Reference / Kubernetes API / Workload Resources / Pod.
#[derive(Clone, Debug, Serialize, Deserialize)]
struct TCPSocketAction {
    port: yaml::IntOrString,

    #[serde(skip_serializing_if = "Option::is_none")]
    host: Option<String>,
}

/// See Reference / Kubernetes API / Workload Resources / Pod.
#[derive(Clone, Debug, Serialize, Deserialize)]
struct GRPCAction {
    port: u16,

    #[serde(skip_serializing_if = "Option::is_none")]
    service: Option<String>,
}

/// See Reference / Kubernetes API / Workload Resources / Pod.
#[derive(Clone, Debug, Serialize, Deserialize)]
struct HTTPGetAction {
    port: yaml::IntOrString,

    #[serde(skip_serializing_if = "Option::is_none")]
    host: Option<String>,

    #[serde(skip_serializing_if = "Option::is_none")]
    path: Option<String>,

    #[serde(skip_serializing_if = "Option::is_none")]
    scheme: Option<String>,

    #[serde(skip_serializing_if = "Option::is_none")]
    httpHeaders: Option<Vec<HTTPHeader>>,
    // TODO: additional fields.
}

/// See Reference / Kubernetes API / Workload Resources / Pod.
#[derive(Clone, Debug, Serialize, Deserialize)]
struct HTTPHeader {
    name: String,
    value: String,
}

/// See Reference / Kubernetes API / Workload Resources / Pod.
#[derive(Clone, Debug, Serialize, Deserialize)]
struct SecurityContext {
    #[serde(skip_serializing_if = "Option::is_none")]
    readOnlyRootFilesystem: Option<bool>,

    #[serde(skip_serializing_if = "Option::is_none")]
    allowPrivilegeEscalation: Option<bool>,

    #[serde(skip_serializing_if = "Option::is_none")]
    privileged: Option<bool>,

    #[serde(skip_serializing_if = "Option::is_none")]
    capabilities: Option<Capabilities>,

    #[serde(skip_serializing_if = "Option::is_none")]
    runAsUser: Option<i64>,

    #[serde(skip_serializing_if = "Option::is_none")]
    runAsGroup: Option<i64>,

    #[serde(skip_serializing_if = "Option::is_none")]
    seccompProfile: Option<SeccompProfile>,
}

/// See Reference / Kubernetes API / Workload Resources / Pod.
#[derive(Clone, Debug, Serialize, Deserialize)]
struct SeccompProfile {
    #[serde(rename = "type")]
    profile_type: String,

    #[serde(skip_serializing_if = "Option::is_none")]
    localhostProfile: Option<String>,
}

/// See Reference / Kubernetes API / Workload Resources / Pod.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PodSecurityContext {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub runAsUser: Option<i64>,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub sysctls: Option<Vec<Sysctl>>,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub runAsGroup: Option<i64>,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub fsGroup: Option<i64>,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub supplementalGroups: Option<Vec<u32>>,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub allowPrivilegeEscalation: Option<bool>,
}

/// See Reference / Kubernetes API / Workload Resources / Pod.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Sysctl {
    pub name: String,
    pub value: String,
}

/// See Reference / Kubernetes API / Workload Resources / Pod.
#[derive(Clone, Debug, Serialize, Deserialize)]
struct Lifecycle {
    #[serde(skip_serializing_if = "Option::is_none")]
    postStart: Option<LifecycleHandler>,

    #[serde(skip_serializing_if = "Option::is_none")]
    preStop: Option<LifecycleHandler>,
}

/// See Reference / Kubernetes API / Workload Resources / Pod.
#[derive(Clone, Debug, Serialize, Deserialize)]
struct LifecycleHandler {
    #[serde(skip_serializing_if = "Option::is_none")]
    exec: Option<ExecAction>,
    // TODO: additional fields.
}

/// See Reference / Kubernetes API / Workload Resources / Pod.
#[derive(Clone, Debug, Serialize, Deserialize)]
struct ExecAction {
    command: Vec<String>,
}

/// See Reference / Kubernetes API / Workload Resources / Pod.
#[derive(Clone, Debug, Serialize, Deserialize)]
struct Capabilities {
    #[serde(skip_serializing_if = "Option::is_none")]
    add: Option<Vec<String>>,

    #[serde(skip_serializing_if = "Option::is_none")]
    drop: Option<Vec<String>>,
}

/// See Reference / Kubernetes API / Workload Resources / Pod.
#[derive(Clone, Debug, Serialize, Deserialize)]
struct ContainerPort {
    containerPort: i32,

    #[serde(skip_serializing_if = "Option::is_none")]
    hostIP: Option<String>,

    #[serde(skip_serializing_if = "Option::is_none")]
    hostPort: Option<i32>,

    #[serde(skip_serializing_if = "Option::is_none")]
    name: Option<String>,

    #[serde(skip_serializing_if = "Option::is_none")]
    protocol: Option<String>,
}

/// See Reference / Kubernetes API / Workload Resources / Pod.
#[derive(Clone, Debug, Serialize, Deserialize)]
struct EnvVar {
    name: String,

    #[serde(skip_serializing_if = "Option::is_none")]
    value: Option<String>,

    #[serde(skip_serializing_if = "Option::is_none")]
    valueFrom: Option<EnvVarSource>,
}

/// See Reference / Kubernetes API / Workload Resources / Pod.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct EnvVarSource {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub configMapKeyRef: Option<ConfigMapKeySelector>,

    #[serde(skip_serializing_if = "Option::is_none")]
    fieldRef: Option<ObjectFieldSelector>,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub secretKeyRef: Option<SecretKeySelector>,

    #[serde(skip_serializing_if = "Option::is_none")]
    resourceFieldRef: Option<ResourceFieldSelector>,
}

/// See Reference / Kubernetes API / Workload Resources / Pod.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SecretKeySelector {
    pub key: String,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,

    #[serde(skip_serializing_if = "Option::is_none")]
    optional: Option<bool>,
}

/// See Reference / Kubernetes API / Workload Resources / Pod.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ConfigMapKeySelector {
    pub key: String,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,

    #[serde(skip_serializing_if = "Option::is_none")]
    optional: Option<bool>,
}

/// See Reference / Kubernetes API / Workload Resources / Pod.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct EnvFromSource {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub configMapRef: Option<ConfigMapEnvSource>,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub secretRef: Option<SecretEnvSource>,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub prefix: Option<String>,
}

/// See Reference / Kubernetes API / Workload Resources / Pod.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SecretEnvSource {
    pub name: String,

    #[serde(skip_serializing_if = "Option::is_none")]
    optional: Option<bool>,
}

/// See Reference / Kubernetes API / Workload Resources / Pod.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ConfigMapEnvSource {
    pub name: String,

    #[serde(skip_serializing_if = "Option::is_none")]
    optional: Option<bool>,
}

/// See Reference / Kubernetes API / Common Definitions / ResourceFieldSelector.
#[derive(Clone, Debug, Serialize, Deserialize)]
struct ResourceFieldSelector {
    resource: String,
    // TODO: additional fields.
}

/// See Reference / Kubernetes API / Common Definitions / ObjectFieldSelector.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ObjectFieldSelector {
    fieldPath: String,

    #[serde(skip_serializing_if = "Option::is_none")]
    apiVersion: Option<String>,
}

/// See Reference / Kubernetes API / Workload Resources / Pod.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct VolumeMount {
    pub mountPath: String,
    pub name: String,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub mountPropagation: Option<String>,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub subPathExpr: Option<String>,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub readOnly: Option<bool>,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub subPath: Option<String>,
    // TODO: additional fields.
}

/// See Reference / Kubernetes API / Workload Resources / Pod.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct VolumeDevice {
    pub devicePath: String,
    pub name: String,
}

/// See Reference / Kubernetes API / Workload Resources / Pod.
#[derive(Clone, Debug, Serialize, Deserialize)]
struct ResourceRequirements {
    #[serde(skip_serializing_if = "Option::is_none")]
    requests: Option<BTreeMap<String, String>>,

    #[serde(skip_serializing_if = "Option::is_none")]
    limits: Option<BTreeMap<String, String>>,
    // TODO: claims field.
}

/// See Reference / Kubernetes API / Workload Resources / Pod.
#[derive(Clone, Debug, Serialize, Deserialize)]
struct Toleration {
    #[serde(skip_serializing_if = "Option::is_none")]
    key: Option<String>,

    #[serde(skip_serializing_if = "Option::is_none")]
    operator: Option<String>,

    #[serde(skip_serializing_if = "Option::is_none")]
    value: Option<String>,

    #[serde(skip_serializing_if = "Option::is_none")]
    effect: Option<String>,

    #[serde(skip_serializing_if = "Option::is_none")]
    tolerationSeconds: Option<i64>,
}

/// See Reference / Kubernetes API / Common Definitions / LocalObjectReference.
#[derive(Clone, Debug, Serialize, Deserialize)]
struct LocalObjectReference {
    name: String,
}

/// See Reference / Kubernetes API / Workload Resources / Pod.
#[derive(Clone, Debug, Serialize, Deserialize)]
struct PodDNSConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    nameservers: Option<Vec<String>>,

    #[serde(skip_serializing_if = "Option::is_none")]
    options: Option<Vec<PodDNSConfigOption>>,

    #[serde(skip_serializing_if = "Option::is_none")]
    searches: Option<Vec<String>>,
}

/// See Reference / Kubernetes API / Workload Resources / Pod.
#[derive(Clone, Debug, Serialize, Deserialize)]
struct PodDNSConfigOption {
    name: String,

    #[serde(skip_serializing_if = "Option::is_none")]
    value: Option<String>,
}

/// See Reference / Kubernetes API / Workload Resources / Pod.
#[derive(Clone, Debug, Serialize, Deserialize)]
struct TopologySpreadConstraint {
    maxSkew: i32,
    topologyKey: String,
    whenUnsatisfiable: String,

    #[serde(skip_serializing_if = "Option::is_none")]
    labelSelector: Option<yaml::LabelSelector>,

    #[serde(skip_serializing_if = "Option::is_none")]
    matchLabelKeys: Option<Vec<String>>,

    #[serde(skip_serializing_if = "Option::is_none")]
    minDomains: Option<i32>,

    #[serde(skip_serializing_if = "Option::is_none")]
    nodeAffinityPolicy: Option<String>,

    #[serde(skip_serializing_if = "Option::is_none")]
    nodeTaintsPolicy: Option<String>,
}

// Same truncation as kubelet's truncatePodHostnameIfNeeded().
fn truncate_pod_hostname(hostname: &str) -> &str {
    const HOSTNAME_MAX_LEN: usize = 63;
    match hostname.get(..HOSTNAME_MAX_LEN) {
        Some(truncated) if hostname.len() > HOSTNAME_MAX_LEN => {
            truncated.trim_end_matches(['-', '.'])
        }
        _ => hostname,
    }
}

const DNS_LABEL_REGEX: &str = "[a-z0-9](?:[a-z0-9-]*[a-z0-9])?";

/// The pod name as a regex, the way kubelet turns it into a host name.
pub fn pod_name_hostname(name: &str) -> String {
    regex::escape(truncate_pod_hostname(name))
}

impl PodSpec {
    /// Anchored regex of the host name kubelet sends for this pod in the CRI
    /// sandbox config, which the runtime forwards in CreateSandboxRequest.
    /// `pod_name` is an unanchored regex of the pod name, and `any_name` the
    /// syntax accepted for the parts a manifest does not tell.
    pub fn sandbox_hostname(
        &self,
        pod_name: Option<String>,
        namespace: Option<&str>,
        any_name: &str,
    ) -> String {
        // Either may have alternatives of its own, which must stay inside
        // the anchors added here.
        let any_name = format!("(?:{any_name})");

        // Kubelet sends no hostname for a host network pod, and the runtime
        // may send the one of the node. The rest of the policy is generated
        // for such pods, so this does not get in their way either.
        if self.hostNetwork == Some(true) {
            return format!("^{any_name}?$");
        }

        if let Some(hostname) = &self.hostnameOverride {
            return format!("^{}$", pod_name_hostname(hostname));
        }

        let hostname = self
            .hostname
            .as_deref()
            .filter(|h| !h.is_empty())
            .map(pod_name_hostname)
            .or(pod_name.map(|name| format!("(?:{name})")))
            .unwrap_or_else(|| any_name.clone());

        match self.subdomain.as_deref().filter(|s| !s.is_empty()) {
            Some(subdomain) if self.setHostnameAsFQDN == Some(true) => {
                // <hostname>.<subdomain>.<namespace>.svc.<cluster domain>,
                // where kubelet appends nothing when it has no cluster domain.
                let namespace = namespace
                    .filter(|n| !n.is_empty())
                    .map_or_else(|| DNS_LABEL_REGEX.to_string(), regex::escape);
                format!(
                    "^{hostname}\\.{}\\.{namespace}\\.svc\\.{any_name}?$",
                    regex::escape(subdomain)
                )
            }
            _ => format!("^{hostname}$"),
        }
    }

    /// The StatefulSet controller sets the hostname of its pods to their
    /// name and the subdomain to its service, whatever the template has.
    pub fn stateful_set_pod(&self, service_name: &str) -> PodSpec {
        let mut spec = self.clone();
        spec.hostname = None;
        spec.subdomain = Some(service_name.to_string());
        spec
    }

    /// The Job controller sets the hostname of the pods of an Indexed Job,
    /// whatever the template has.
    pub fn indexed_job_pod(&self) -> PodSpec {
        let mut spec = self.clone();
        spec.hostname = None;
        spec
    }
}

/// See Reference / Kubernetes API / Workload Resources / Pod.
#[derive(Clone, Debug, Serialize, Deserialize)]
struct HostAlias {
    ip: String,

    #[serde(skip_serializing_if = "Option::is_none")]
    hostnames: Option<Vec<String>>,
}

impl Container {
    pub async fn init(&mut self, config: &Config) {
        // Load container image properties from the registry.
        self.registry = registry::get_container(config, &self.image).await.unwrap();
    }

    #[allow(clippy::too_many_arguments)]
    pub fn get_env_variables(
        &self,
        dest_env: &mut Vec<String>,
        config_maps: &Vec<config_map::ConfigMap>,
        secrets: &Vec<secret::Secret>,
        namespace: &str,
        resource: &dyn yaml::K8sResource,
        service_account_name: &str,
        allow_unsafe_variables: &BTreeMap<String, bool>,
    ) {
        if let Some(source_env) = &self.env {
            for env_variable in source_env {
                let value = env_variable.get_value(
                    config_maps,
                    secrets,
                    namespace,
                    resource,
                    service_account_name,
                    allow_unsafe_variables,
                );
                let src_string = format!("{}={value}", env_variable.name);

                if !dest_env.contains(&src_string) {
                    dest_env.push(src_string.clone());
                }
            }
        }

        if let Some(env_from_sources) = &self.envFrom {
            for env_from_source in env_from_sources {
                let env_from_source_values = env_from_source.get_values(config_maps, secrets);

                for value in env_from_source_values {
                    if !dest_env.contains(&value) {
                        dest_env.push(value.clone());
                    }
                }
            }
        }
    }

    pub fn is_privileged(&self) -> bool {
        if let Some(context) = &self.securityContext {
            if let Some(privileged) = context.privileged {
                return privileged;
            }
        }
        false
    }

    pub fn read_only_root_filesystem(&self) -> bool {
        if let Some(context) = &self.securityContext {
            if let Some(read_only) = context.readOnlyRootFilesystem {
                return read_only;
            }
        }
        false
    }

    pub fn get_process_args(&self, policy_args: &mut Vec<String>) -> (bool, bool) {
        let mut yaml_has_command = true;
        let mut yaml_has_args = true;

        if let Some(commands) = &self.command {
            for command in commands {
                policy_args.push(command.clone());
            }
        } else {
            yaml_has_command = false;
        }

        if let Some(args) = &self.args {
            for arg in args {
                policy_args.push(arg.clone());
            }
        } else {
            yaml_has_args = false;
        }

        (yaml_has_command, yaml_has_args)
    }

    pub fn get_exec_commands(&self) -> Vec<Vec<String>> {
        let mut commands = Vec::new();

        if let Some(probe) = &self.livenessProbe {
            if let Some(exec) = &probe.exec {
                commands.push(exec.command.clone());
            }
        }

        if let Some(probe) = &self.readinessProbe {
            if let Some(exec) = &probe.exec {
                commands.push(exec.command.clone());
            }
        }

        if let Some(probe) = &self.startupProbe {
            if let Some(exec) = &probe.exec {
                commands.push(exec.command.clone());
            }
        }

        if let Some(lifecycle) = &self.lifecycle {
            if let Some(postStart) = &lifecycle.postStart {
                if let Some(exec) = &postStart.exec {
                    commands.push(exec.command.clone());
                }
            }
            if let Some(preStop) = &lifecycle.preStop {
                if let Some(exec) = &preStop.exec {
                    commands.push(exec.command.clone());
                }
            }
        }

        commands
    }
}

impl EnvFromSource {
    pub fn get_values(
        &self,
        config_maps: &Vec<config_map::ConfigMap>,
        secrets: &Vec<secret::Secret>,
    ) -> Vec<String> {
        if let Some(config_map_env_source) = &self.configMapRef {
            if let Some(value) = config_map::get_values(&config_map_env_source.name, config_maps) {
                return value.clone();
            } else {
                panic!(
                    "Couldn't get values from configmap ref: {}: the ConfigMap {}",
                    config_map_env_source.name, UNRESOLVED_SOURCE_HINT
                );
            }
        }

        if let Some(secret_env_source) = &self.secretRef {
            if let Some(value) = secret::get_values(&secret_env_source.name, secrets) {
                return value.clone();
            } else {
                panic!(
                    "Couldn't get values from secret ref: {}: the Secret {}",
                    secret_env_source.name, UNRESOLVED_SOURCE_HINT
                );
            }
        }
        panic!("envFrom: no configmap or secret source found!");
    }
}

impl EnvVar {
    #[allow(clippy::too_many_arguments)]
    pub fn get_value(
        &self,
        config_maps: &Vec<config_map::ConfigMap>,
        secrets: &Vec<secret::Secret>,
        namespace: &str,
        resource: &dyn yaml::K8sResource,
        service_account_name: &str,
        allow_unsafe_variables: &BTreeMap<String, bool>,
    ) -> String {
        // When neither `value` nor `valueFrom` were specified, the default value is an empty string:
        // https://kubernetes.io/docs/reference/kubernetes-api/workload-resources/pod-v1/#environment-variables
        if let Some(value) = &self.value {
            value.clone()
        } else {
            self.get_value_from(
                config_maps,
                secrets,
                namespace,
                resource,
                service_account_name,
                allow_unsafe_variables,
            )
            .unwrap_or_default()
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn get_value_from(
        &self,
        config_maps: &Vec<config_map::ConfigMap>,
        secrets: &Vec<secret::Secret>,
        namespace: &str,
        resource: &dyn yaml::K8sResource,
        service_account_name: &str,
        allow_unsafe_variables: &BTreeMap<String, bool>,
    ) -> Option<String> {
        if let Some(value_from) = &self.valueFrom {
            if let Some(key_ref) = &value_from.configMapKeyRef {
                return Some(
                    config_map::get_value(value_from, config_maps).unwrap_or_else(|| {
                        panic!(
                            "Couldn't get the value of env var: {}: ConfigMap {:?} key {:?} {}",
                            self.name,
                            key_ref.name.as_deref().unwrap_or_default(),
                            key_ref.key,
                            UNRESOLVED_SOURCE_HINT
                        )
                    }),
                );
            }

            if let Some(key_ref) = &value_from.secretKeyRef {
                return Some(secret::get_value(value_from, secrets).unwrap_or_else(|| {
                    panic!(
                        "Couldn't get the value of env var: {}: Secret {:?} key {:?} {}",
                        self.name,
                        key_ref.name.as_deref().unwrap_or_default(),
                        key_ref.key,
                        UNRESOLVED_SOURCE_HINT
                    )
                }));
            }

            if let Some(value) = self.get_value_from_field_ref(
                value_from,
                namespace,
                resource,
                service_account_name,
                allow_unsafe_variables,
            ) {
                return Some(value);
            }

            if value_from.resourceFieldRef.is_some() {
                return Some(unsafe_variable(
                    allow_unsafe_variables,
                    "resource-field",
                    &self.name,
                ));
            }

            panic!("Couldn't get the value of env var: {}", self.name);
        }

        None
    }

    fn get_value_from_field_ref(
        &self,
        value_from: &EnvVarSource,
        namespace: &str,
        resource: &dyn yaml::K8sResource,
        service_account_name: &str,
        allow_unsafe_variables: &BTreeMap<String, bool>,
    ) -> Option<String> {
        if let Some(field_ref) = &value_from.fieldRef {
            let path: &str = &field_ref.fieldPath;
            let unsafe_value;
            let v = match path {
                "metadata.name" => "$(sandbox-name)",
                "metadata.namespace" => {
                    if namespace.is_empty() {
                        "$(sandbox-namespace)"
                    } else {
                        namespace
                    }
                }
                "status.hostIP" => "$(host-ip)",
                "status.podIP" => "$(pod-ip)",
                "spec.serviceAccountName" => service_account_name,
                "metadata.uid" => {
                    unsafe_value = unsafe_variable(allow_unsafe_variables, "pod-uid", &self.name);
                    &unsafe_value
                }
                "spec.nodeName" => {
                    unsafe_value = unsafe_variable(allow_unsafe_variables, "node-name", &self.name);
                    &unsafe_value
                }
                _ => {
                    if let Some(value) =
                        self.get_annotation_value(path, resource, allow_unsafe_variables)
                    {
                        &value.to_string()
                    } else if let Some(value) = self.get_label_value(path, resource) {
                        &value.to_string()
                    } else {
                        panic!(
                            "Env var: unsupported field reference: {}",
                            field_ref.fieldPath
                        )
                    }
                }
            };
            Some(v.to_string())
        } else {
            None
        }
    }

    fn get_annotation_value(
        &self,
        reference: &str,
        resource: &dyn yaml::K8sResource,
        allow_unsafe_variables: &BTreeMap<String, bool>,
    ) -> Option<String> {
        let prefix = "metadata.annotations['";
        let suffix = "']";
        if reference.starts_with(prefix) && reference.ends_with(suffix) {
            if let Some(annotations) = resource.get_annotations() {
                let start = prefix.len();
                let end = reference.len() - 2;
                let annotation = reference[start..end].to_string();

                if let Some(value) = annotations.get(&annotation) {
                    return Some(value.clone());
                } else {
                    warn!("Can't find the value of annotation {}.", annotation);
                }
            }

            return Some(unsafe_variable(
                allow_unsafe_variables,
                "missing-annotation",
                &self.name,
            ));
        }
        None
    }

    fn get_label_value(&self, reference: &str, resource: &dyn yaml::K8sResource) -> Option<String> {
        let prefix = "metadata.labels['";
        let suffix = "']";
        if reference.starts_with(prefix) && reference.ends_with(suffix) {
            if let Some(labels) = resource.get_labels() {
                let start = prefix.len();
                let end = reference.len() - 2;
                let label = reference[start..end].to_string();

                if let Some(value) = labels.get(&label) {
                    return Some(value.clone());
                } else {
                    panic!("Can't find the value of label {}.", label);
                }
            }
        }
        None
    }
}

#[async_trait]
impl yaml::K8sResource for Pod {
    async fn init(&mut self, config: &Config, doc_mapping: &serde_yaml::Value, _silent: bool) {
        yaml::k8s_resource_init(&mut self.spec, config).await;
        self.doc_mapping = doc_mapping.clone();
    }

    fn get_sandbox_name(&self) -> Option<String> {
        yaml::name_regex_from_meta(&self.metadata)
    }

    fn get_namespace(&self) -> Option<String> {
        self.metadata.get_namespace()
    }

    fn get_container_mounts_and_storages(
        &self,
        policy_mounts: &mut Vec<policy::KataMount>,
        storages: &mut Vec<agent::Storage>,
        container: &Container,
        settings: &settings::Settings,
    ) {
        yaml::get_container_mounts_and_storages(
            policy_mounts,
            storages,
            container,
            settings,
            &self.spec,
        );
    }

    fn generate_initdata_anno(&self, agent_policy: &policy::AgentPolicy) -> String {
        agent_policy.generate_initdata_anno(self)
    }

    fn serialize(&mut self, policy: &str) -> String {
        yaml::add_policy_annotation(&mut self.doc_mapping, "", policy);
        serde_yaml::to_string(&self.doc_mapping).unwrap()
    }

    fn get_containers(&self) -> &Vec<Container> {
        &self.spec.containers
    }

    fn get_pod_spec(&self) -> &PodSpec {
        &self.spec
    }

    // The name of a Pod is known exactly, unlike the names a controller
    // generates, so it can be truncated the way kubelet does.
    fn get_sandbox_hostname(&self, any_name: &str) -> String {
        let pod_name = match &self.metadata.name {
            Some(name) => Some(pod_name_hostname(name)),
            None => yaml::name_regex_from_meta(&self.metadata),
        };
        self.spec
            .sandbox_hostname(pod_name, self.get_namespace().as_deref(), any_name)
    }

    fn get_annotations(&self) -> &Option<BTreeMap<String, String>> {
        &self.metadata.annotations
    }

    fn use_host_network(&self) -> bool {
        if let Some(host_network) = self.spec.hostNetwork {
            return host_network;
        }
        false
    }

    fn use_sandbox_pidns(&self) -> bool {
        if let Some(shared) = self.spec.shareProcessNamespace {
            return shared;
        }
        false
    }

    fn get_runtime_class_name(&self) -> Option<String> {
        self.spec
            .runtimeClassName
            .clone()
            .or_else(|| Some(String::new()))
    }

    fn get_process_fields(
        &self,
        process: &mut policy::KataProcess,
        must_check_passwd: &mut bool,
        is_pause_container: bool,
    ) {
        yaml::get_process_fields(
            process,
            must_check_passwd,
            is_pause_container,
            &self.spec.securityContext,
        );
    }

    fn get_sysctls(&self) -> Vec<Sysctl> {
        yaml::get_sysctls(&self.spec.securityContext)
    }

    fn get_pod_security_context(&self) -> Option<&PodSecurityContext> {
        self.spec.securityContext.as_ref()
    }

    fn get_labels(&self) -> &Option<BTreeMap<String, String>> {
        &self.metadata.labels
    }
}

impl Container {
    pub fn apply_capabilities(
        &self,
        capabilities: &mut policy::KataLinuxCapabilities,
        defaults: &policy::CommonData,
    ) {
        assert!(capabilities.Ambient.is_empty());
        assert!(capabilities.Inheritable.is_empty());

        if let Some(securityContext) = &self.securityContext {
            if let Some(yaml_capabilities) = &securityContext.capabilities {
                if let Some(drop) = &yaml_capabilities.drop {
                    for c in drop {
                        if c == "ALL" {
                            capabilities.Bounding.clear();
                            capabilities.Permitted.clear();
                            capabilities.Effective.clear();
                        } else {
                            let cap = "CAP_".to_string() + c;

                            capabilities.Bounding.retain(|x| !x.eq(&cap));
                            capabilities.Permitted.retain(|x| !x.eq(&cap));
                            capabilities.Effective.retain(|x| !x.eq(&cap));
                        }
                    }
                }
                if let Some(add) = &yaml_capabilities.add {
                    for c in add {
                        let cap = "CAP_".to_string() + c;

                        if !capabilities.Bounding.contains(&cap) {
                            capabilities.Bounding.push(cap.clone());
                        }
                        if !capabilities.Permitted.contains(&cap) {
                            capabilities.Permitted.push(cap.clone());
                        }
                        if !capabilities.Effective.contains(&cap) {
                            capabilities.Effective.push(cap.clone());
                        }
                    }
                }
            }
        }
        compress_default_capabilities(capabilities, defaults);
    }

    pub fn get_process_fields(
        &self,
        process: &mut policy::KataProcess,
        pod_run_as_group_is_set: bool,
    ) {
        debug!(
            "get_process_fields: container image = {:?}",
            self.registry.image
        );

        if let Some(context) = &self.securityContext {
            debug!("get_process_fields: securityContext = {:?}", context);

            if let Some(uid) = context.runAsUser {
                debug!("get_process_fields: runAsUser uid = {uid}");

                let new_uid = uid.try_into().unwrap();
                process.User.UID = new_uid;
                // The GID is determined, in order of preference:
                // 1. the container securityContext runAsGroup field, if set (applied below)
                // 2. the pod securityContext runAsGroup field, if set (already applied to process)
                // 3. if neither runAsGroup field is set, resolve the UID's primary GID
                //    from /etc/passwd (get_gid_from_passwd_uid)
                // 4. if that lookup fails, retain the existing image/default GID
                //
                // This logic aims to model the Kubernetes/containerd identity-resolution
                // path. Related containerd logic is in WithUser and WithUserID in
                // pkg/oci/spec_opts.go. Because genpolicy reconstructs the expected OCI
                // process independently, a mismatch can prevent policy generation or make
                // the generated policy reject a valid runtime request.
                // Comprehensive test coverage of pod-, container-, and image-derived
                // UID/GID combinations is therefore essential.
                if context.runAsGroup.is_none() && !pod_run_as_group_is_set {
                    let new_gid = match self.registry.get_gid_from_passwd_uid(new_uid) {
                        Ok(gid) => gid,
                        Err(e) => {
                            debug!(
                                "get_process_fields: no GID for UID = {new_uid} in container image, error {e}"
                            );
                            process.User.GID
                        }
                    };
                    process.User.GID = new_gid;
                    debug!(
                        "get_process_fields: set GID = {new_gid}, User = {:?}",
                        process.User
                    );
                }
            }

            if let Some(gid) = context.runAsGroup {
                debug!("get_process_fields: runAsGroup = {:?}", gid);

                let new_gid = gid.try_into().unwrap();
                process.User.GID = new_gid;
            }

            if context.runAsUser.is_some() || context.runAsGroup.is_some() {
                // Container-level runAsUser and runAsGroup override the corresponding UID/GID
                // values selected from image and pod settings. When either field is specified,
                // reset AdditionalGids to the effective primary GID. The /etc/group memberships
                // for the effective UID are added below; policy.rs applies pod fsGroup and
                // supplementalGroups afterward.
                process.User.AdditionalGids.clear();
                process.User.AdditionalGids.insert(process.User.GID);
                debug!(
                    "get_process_fields: reset AdditionalGids to the final primary GID, User = {:?}",
                    process.User
                );
            }

            if let Some(allow) = context.allowPrivilegeEscalation {
                process.NoNewPrivileges = !allow
            }
        }

        // Handle AdditionalGids here as this is the last time the UID can be updated.
        for gid in self
            .registry
            .get_additional_groups_from_uid(process.User.UID)
            .unwrap_or_default()
        {
            debug!(
                "get_process_fields: adding additional group = {gid} for UID = {}",
                process.User.UID
            );
            process.User.AdditionalGids.insert(gid);
        }
    }

    pub fn run_as_user(&self) -> Option<i64> {
        self.securityContext
            .as_ref()
            .and_then(|context| context.runAsUser)
    }

    pub fn run_as_group(&self) -> Option<i64> {
        self.securityContext
            .as_ref()
            .and_then(|context| context.runAsGroup)
    }

    pub fn get_nvidia_pgpu_count(
        &self,
        gpu_resource_counts: &BTreeMap<String, usize>,
    ) -> Option<usize> {
        let limits = self.resources.as_ref()?.limits.as_ref()?;
        sum_gpu_limits(limits, gpu_resource_counts)
    }
}

fn compress_default_capabilities(
    capabilities: &mut policy::KataLinuxCapabilities,
    defaults: &policy::CommonData,
) {
    assert!(capabilities.Ambient.is_empty());
    assert!(capabilities.Inheritable.is_empty());

    compress_capabilities(&mut capabilities.Bounding, defaults);
    compress_capabilities(&mut capabilities.Permitted, defaults);
    compress_capabilities(&mut capabilities.Effective, defaults);
}

fn compress_capabilities(capabilities: &mut Vec<String>, defaults: &policy::CommonData) {
    let default_caps = if capabilities == &defaults.default_caps {
        "$(default_caps)"
    } else if capabilities == &defaults.privileged_caps {
        "$(privileged_caps)"
    } else {
        ""
    };

    if !default_caps.is_empty() {
        capabilities.clear();
        capabilities.push(default_caps.to_string());
    }
}

pub async fn add_pause_container(containers: &mut Vec<Container>, config: &Config) {
    debug!("Adding pause container...");
    let mut pause_container = Container {
        image: config.settings.cluster_config.pause_container_image.clone(),
        name: String::new(),
        imagePullPolicy: None,
        securityContext: Some(SecurityContext {
            readOnlyRootFilesystem: Some(true),
            allowPrivilegeEscalation: Some(false),
            privileged: None,
            capabilities: None,
            runAsUser: None,
            runAsGroup: None,
            seccompProfile: None,
        }),
        ..Default::default()
    };
    pause_container.init(config).await;
    containers.insert(0, pause_container);
    debug!("pause container added.");
}

fn sum_gpu_limits(
    limits: &BTreeMap<String, String>,
    gpu_resource_counts: &BTreeMap<String, usize>,
) -> Option<usize> {
    let mut total: usize = 0;
    let mut matched_any = false;

    for (key, value) in limits {
        if let Some(&weight) = gpu_resource_counts.get(key) {
            matched_any = true;
            let count = value.parse::<usize>().ok()?.checked_mul(weight)?;
            total = total.checked_add(count)?;
        }
    }

    // Preserve historical semantics:
    // - if at least one key matched and all matched values parsed, return Some(total)
    // - if no key matched, return None
    matched_any.then_some(total)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn container_group_override_replaces_inherited_groups() {
        for (context, expected_uid, expected_gid, expected_groups) in [
            // Override UID and GID: discard inherited GID 0, use container GID 2000, and add
            // image group 123 for UID 65534.
            (
                "runAsUser: 65534\nrunAsGroup: 2000",
                65534,
                2000,
                vec![123, 2000],
            ),
            // Override GID: retain UID 0, discard inherited GID 0, and use container GID 2000.
            // UID 0 has no supplementary image memberships.
            ("runAsGroup: 2000", 0, 2000, vec![2000]),
            // Override UID and GID using a UID without a primary-GID mapping or supplementary
            // image memberships; explicit GID 2000 is the only resulting group.
            ("runAsUser: 9999\nrunAsGroup: 2000", 9999, 2000, vec![2000]),
        ] {
            let mut container = Container {
                securityContext: Some(serde_yaml::from_str(context).unwrap()),
                ..Default::default()
            };
            container.registry.passwd =
                "root:x:0:0::/:/bin/sh\nnobody:x:65534:1000::/:/bin/sh\n".into();
            container.registry.group = "shared:x:123:nobody\n".into();
            let mut process = policy::KataProcess::default();
            process.User.AdditionalGids.insert(0);

            container.get_process_fields(&mut process, false);

            assert_eq!(process.User.UID, expected_uid, "{context}");
            assert_eq!(process.User.GID, expected_gid, "{context}");
            assert_eq!(
                process
                    .User
                    .AdditionalGids
                    .iter()
                    .copied()
                    .collect::<Vec<_>>(),
                expected_groups,
                "{context}"
            );
        }
    }

    #[test]
    fn container_user_override_resolves_primary_and_additional_groups() {
        struct TestCase {
            name: &'static str,
            initial_gid: u32,
            pod_run_as_group_is_set: bool,
            passwd: &'static str,
            group: &'static str,
            expected_gid: u32,
            expected_groups: &'static [u32],
        }

        let cases = [
            // Override UID: /etc/passwd maps UID 65534 to primary GID 1000, and /etc/group adds
            // image group 123.
            TestCase {
                name: "image_primary_group_used_without_pod_group",
                initial_gid: 0,
                pod_run_as_group_is_set: false,
                passwd: "root:x:0:0::/:/bin/sh\nnobody:x:65534:1000::/:/bin/sh\n",
                group: "shared:x:123:nobody\n",
                expected_gid: 1000,
                expected_groups: &[123, 1000],
            },
            TestCase {
                name: "pod_primary_group_preserved",
                initial_gid: 1234,
                pod_run_as_group_is_set: true,
                passwd: "root:x:0:0::/:/bin/sh\ntestuser:x:65534:65534::/:/bin/sh\n",
                group: "testuser:x:65534:\nextra:x:50000:testuser\n",
                expected_gid: 1234,
                expected_groups: &[1234, 50000],
            },
        ];

        for case in cases {
            let mut container = Container {
                securityContext: Some(serde_yaml::from_str("runAsUser: 65534").unwrap()),
                ..Default::default()
            };
            container.registry.passwd = case.passwd.into();
            container.registry.group = case.group.into();

            let mut process = policy::KataProcess::default();
            process.User.GID = case.initial_gid;
            process.User.AdditionalGids.insert(case.initial_gid);

            container.get_process_fields(&mut process, case.pod_run_as_group_is_set);

            let actual = (
                process.User.UID,
                process.User.GID,
                process
                    .User
                    .AdditionalGids
                    .iter()
                    .copied()
                    .collect::<Vec<_>>(),
            );
            assert_eq!(
                actual,
                (65534, case.expected_gid, case.expected_groups.to_vec()),
                "{}: (UID, GID, AdditionalGids)",
                case.name
            );
        }
    }

    fn make_limits(entries: &[(&str, &str)]) -> BTreeMap<String, String> {
        entries
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect()
    }

    fn ones(keys: &[&str]) -> BTreeMap<String, usize> {
        keys.iter().map(|k| ((*k).to_owned(), 1)).collect()
    }

    #[test]
    #[should_panic(expected = "MY_VAR (node-name)")]
    fn unsafe_variable_refuses_when_disabled() {
        let allow = BTreeMap::from([("node-name".to_string(), false)]);
        unsafe_variable(&allow, "node-name", "MY_VAR");
    }

    #[test]
    #[should_panic(expected = "MY_VAR (node-name)")]
    fn unsafe_variable_refuses_when_missing() {
        unsafe_variable(&BTreeMap::new(), "node-name", "MY_VAR");
    }

    #[test]
    fn unsafe_variable_substitutes_when_enabled() {
        let allow = BTreeMap::from([("node-name".to_string(), true)]);
        assert_eq!(
            unsafe_variable(&allow, "node-name", "MY_VAR"),
            "$(node-name)"
        );
    }

    #[test]
    fn sum_limits_none_when_counts_empty() {
        let limits = make_limits(&[("nvidia.com/pgpu", "2")]);
        assert_eq!(sum_gpu_limits(&limits, &BTreeMap::new()), None);
    }

    #[test]
    fn sum_limits_none_when_no_match() {
        let limits = make_limits(&[("nvidia.com/pgpu", "2")]);
        assert_eq!(sum_gpu_limits(&limits, &ones(&["vendor.com/gpu"])), None);
    }

    #[test]
    fn sum_limits_sums_matching_keys() {
        let limits = make_limits(&[("nvidia.com/pgpu", "2"), ("nvidia.com/gpu_model", "1")]);
        let counts = ones(&["nvidia.com/pgpu", "nvidia.com/gpu_model"]);
        assert_eq!(sum_gpu_limits(&limits, &counts), Some(3));
    }

    #[test]
    fn sum_limits_none_on_parse_failure() {
        let limits = make_limits(&[("nvidia.com/pgpu", "two")]);
        assert_eq!(sum_gpu_limits(&limits, &ones(&["nvidia.com/pgpu"])), None);
    }

    #[test]
    fn get_nvidia_pgpu_count_uses_configured_keys() {
        let limits = make_limits(&[("nvidia.com/pgpu", "1"), ("nvidia.com/GH100", "2")]);
        let c = Container {
            resources: Some(ResourceRequirements {
                requests: None,
                limits: Some(limits),
            }),
            ..Default::default()
        };

        let counts = ones(&["nvidia.com/pgpu", "nvidia.com/GH100"]);
        assert_eq!(c.get_nvidia_pgpu_count(&counts), Some(3));
    }

    #[test]
    fn get_nvidia_pgpu_count_with_default_settings() {
        let settings: serde_json::Value =
            serde_json::from_str(include_str!("../genpolicy-settings.json")).unwrap();
        let nvidia: policy::VfioNvidiaDevices =
            serde_json::from_value(settings["devices"]["vfio"]["nvidia"].clone()).unwrap();

        for (entries, expected) in [
            (vec![("nvidia.com/gpu", "2")], Some(2)),
            (vec![("nvidia.com/pgpu", "1")], Some(1)),
            (
                vec![("nvidia.com/gpu", "1"), ("nvidia.com/pgpu", "2")],
                Some(3),
            ),
            (vec![("other.com/gpu", "1")], None),
            (vec![("nvidia.com/gpu", "invalid")], None),
            (vec![("nvidia.com/gpu", "-1")], None),
            (vec![("nvidia.com/gpu", "0")], Some(0)),
            (vec![("nvidia.com/nvlink-2gpu", "1")], Some(2)),
            (vec![("nvidia.com/nvlink-4gpu", "1")], Some(4)),
            (vec![("nvidia.com/nvlink-8gpu", "1")], Some(8)),
            (vec![("nvidia.com/nvlink-4gpu", "2")], Some(8)),
            (
                vec![("nvidia.com/gpu", "1"), ("nvidia.com/nvlink-2gpu", "2")],
                Some(5),
            ),
            (vec![("nvidia.com/nvlink-16gpu", "1")], None),
            (vec![("other.com/nvlink-8gpu", "1")], None),
        ] {
            let container = Container {
                resources: Some(ResourceRequirements {
                    requests: None,
                    limits: Some(make_limits(&entries)),
                }),
                ..Default::default()
            };
            assert_eq!(
                container.get_nvidia_pgpu_count(&nvidia.gpu_resource_counts),
                expected,
                "{entries:?}"
            );
        }
    }

    #[test]
    fn sum_limits_none_on_overflow() {
        let counts = BTreeMap::from([
            ("nvidia.com/gpu".to_string(), 1),
            ("vendor.com/gpu-octet".to_string(), 8),
        ]);
        let max = usize::MAX.to_string();

        let limits = make_limits(&[("vendor.com/gpu-octet", &max)]);
        assert_eq!(sum_gpu_limits(&limits, &counts), None);

        let limits = make_limits(&[("nvidia.com/gpu", &max), ("vendor.com/gpu-octet", "1")]);
        assert_eq!(sum_gpu_limits(&limits, &counts), None);
    }

    #[test]
    fn int_or_string_fields_accept_both_forms() {
        // Kubernetes types probe ports and rolling-update budgets as IntOrString,
        // so a manifest may carry either `8080` and `1` or `"http"` and `"25%"`.
        let probe: Probe = serde_yaml::from_str("tcpSocket:\n  port: 8080\n").unwrap();
        assert!(matches!(
            probe.tcpSocket.as_ref().unwrap().port,
            yaml::IntOrString::Int(8080)
        ));

        let probe: Probe = serde_yaml::from_str("httpGet:\n  port: http\n").unwrap();
        match &probe.httpGet.as_ref().unwrap().port {
            yaml::IntOrString::String(name) => assert_eq!(name, "http"),
            other => panic!("expected a named port, got {other:?}"),
        }
    }

    #[test]
    fn a_numeric_probe_port_is_not_emitted_as_a_string() {
        // Kubernetes reads a quoted port as a named port. genpolicy's output
        // comes from the untyped document, not these structs, so this keeps
        // the structs safe to serialize if that ever changes.
        let probe: Probe = serde_yaml::from_str("tcpSocket:\n  port: 8080\n").unwrap();
        let emitted = serde_yaml::to_string(&probe).unwrap();

        assert!(emitted.contains("port: 8080"), "{emitted}");
        assert!(!emitted.contains("\"8080\""), "{emitted}");
    }

    fn sandbox_hostname(spec: serde_json::Value, pod_name: Option<&str>) -> String {
        let mut spec = spec;
        spec["containers"] = serde_json::json!([]);
        serde_json::from_value::<PodSpec>(spec)
            .unwrap()
            .sandbox_hostname(pod_name.map(str::to_string), None, "[a-z]+")
    }

    #[test]
    fn sandbox_hostname_defaults_to_the_pod_name() {
        let hostname = sandbox_hostname(serde_json::json!({}), Some("web-[0-9]+"));
        assert_eq!(hostname, "^(?:web-[0-9]+)$");

        let hostname = sandbox_hostname(serde_json::json!({}), None);
        assert_eq!(hostname, "^(?:[a-z]+)$");
    }

    #[test]
    fn sandbox_hostname_uses_the_truncated_spec_hostname() {
        let hostname = sandbox_hostname(serde_json::json!({"hostname": "web.0"}), Some("pod"));
        assert_eq!(hostname, "^web\\.0$");

        let long = format!("{}-{}", "a".repeat(62), "b".repeat(10));
        let hostname = sandbox_hostname(serde_json::json!({ "hostname": long }), Some("pod"));
        assert_eq!(hostname, format!("^{}$", "a".repeat(62)));
    }

    #[test]
    fn sandbox_hostname_override_wins() {
        let hostname = sandbox_hostname(
            serde_json::json!({
                "hostname": "web",
                "hostnameOverride": "override",
                "subdomain": "svc",
                "setHostnameAsFQDN": true
            }),
            Some("pod"),
        );
        assert_eq!(hostname, "^override$");
    }

    #[test]
    fn sandbox_hostname_with_host_network_is_not_the_pod_name() {
        let hostname = sandbox_hostname(
            serde_json::json!({"hostNetwork": true, "hostname": "web"}),
            Some("pod"),
        );
        assert_eq!(hostname, "^(?:[a-z]+)?$");
    }

    #[test]
    fn sandbox_hostname_fqdn_needs_a_subdomain() {
        let hostname = sandbox_hostname(
            serde_json::json!({"subdomain": "svc", "setHostnameAsFQDN": true}),
            Some("pod"),
        );
        assert_eq!(
            hostname,
            "^(?:pod)\\.svc\\.[a-z0-9](?:[a-z0-9-]*[a-z0-9])?\\.svc\\.(?:[a-z]+)?$"
        );

        for spec in [
            serde_json::json!({ "setHostnameAsFQDN": true }),
            serde_json::json!({ "subdomain": "svc" }),
        ] {
            assert_eq!(sandbox_hostname(spec, Some("pod")), "^(?:pod)$");
        }
    }

    #[test]
    fn sandbox_hostname_fqdn_names_the_namespace() {
        let mut spec = serde_json::json!({
            "hostname": "web",
            "subdomain": "db",
            "setHostnameAsFQDN": true
        });
        spec["containers"] = serde_json::json!([]);
        let hostname = serde_json::from_value::<PodSpec>(spec)
            .unwrap()
            .sandbox_hostname(Some("pod".to_string()), Some("prod"), "[a-z]+");
        assert_eq!(hostname, "^web\\.db\\.prod\\.svc\\.(?:[a-z]+)?$");
    }

    #[test]
    fn sandbox_hostname_of_an_indexed_job_pod_ignores_the_template() {
        let mut spec = serde_json::json!({"hostname": "web"});
        spec["containers"] = serde_json::json!([]);
        let hostname = serde_json::from_value::<PodSpec>(spec)
            .unwrap()
            .indexed_job_pod()
            .sandbox_hostname(Some("worker-[0-9]+".to_string()), None, "[a-z]+");
        assert_eq!(hostname, "^(?:worker-[0-9]+)$");
    }

    #[test]
    fn sandbox_hostname_of_a_stateful_set_pod_ignores_the_template() {
        let mut spec = serde_json::json!({
            "hostname": "web",
            "subdomain": "ignored",
            "setHostnameAsFQDN": true
        });
        spec["containers"] = serde_json::json!([]);
        let hostname = serde_json::from_value::<PodSpec>(spec)
            .unwrap()
            .stateful_set_pod("svc")
            .sandbox_hostname(Some("db-[0-9]+".to_string()), Some("prod"), "[a-z]+");
        assert_eq!(hostname, "^(?:db-[0-9]+)\\.svc\\.prod\\.svc\\.(?:[a-z]+)?$");
    }
}
