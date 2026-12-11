// Copyright (c) 2023 Microsoft Corporation
//
// SPDX-License-Identifier: Apache-2.0
//

// Allow K8s YAML field names.
#![allow(non_snake_case)]

use crate::config_map;
use crate::cronjob;
use crate::daemon_set;
use crate::deployment;
use crate::job;
use crate::list;
use crate::mount_and_storage;
use crate::no_policy;
use crate::obj_meta::ObjectMeta;
use crate::pod;
use crate::policy;
use crate::replica_set;
use crate::replication_controller;
use crate::secret;
use crate::settings;
use crate::stateful_set;
use crate::utils::Config;

use async_trait::async_trait;
use core::fmt::Debug;
use kata_types::annotations::KATA_ANNO_CFG_HYPERVISOR_INIT_DATA;
use log::debug;
use protocols::agent;
use serde::{Deserialize, Serialize};
use std::boxed;
use std::collections::BTreeMap;
use std::fs::read_to_string;

/// Kubernetes `IntOrString`: a field that accepts either an integer or a
/// string, such as a probe `port` (`8080` or `"http"`) or a rolling-update
/// `maxSurge` (`1` or `"25%"`).
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(untagged)]
pub enum IntOrString {
    Int(i32),
    String(String),
}

/// K8s API version and resource type.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct YamlHeader {
    pub apiVersion: String,
    pub kind: String,
}

/// Trait implemented by each supportes K8s resource type (e.g., Pod or Deployment).
#[async_trait]
pub trait K8sResource {
    async fn init(
        &mut self,
        config: &Config,
        doc_mapping: &serde_yaml::Value,
        silent_unsupported_fields: bool,
    );

    fn generate_initdata_anno(&self, _agent_policy: &policy::AgentPolicy) -> String {
        panic!("Unsupported");
    }

    fn serialize(&mut self, _policy: &str) -> String {
        panic!("Unsupported");
    }

    fn get_sandbox_name(&self) -> Option<String> {
        panic!("Unsupported");
    }

    fn get_namespace(&self) -> Option<String> {
        panic!("Unsupported");
    }

    fn get_container_mounts_and_storages(
        &self,
        _policy_mounts: &mut Vec<policy::KataMount>,
        _storages: &mut Vec<agent::Storage>,
        _container: &pod::Container,
        _settings: &settings::Settings,
    ) {
        panic!("Unsupported");
    }

    fn get_containers(&self) -> &Vec<pod::Container> {
        panic!("Unsupported");
    }

    fn get_pod_spec(&self) -> &pod::PodSpec {
        panic!("Unsupported");
    }

    /// Anchored regex of the CreateSandboxRequest hostname. A pod gets its
    /// name as hostname unless its spec, or its controller, says otherwise.
    fn get_sandbox_hostname(&self, any_name: &str) -> String {
        self.get_pod_spec().sandbox_hostname(
            self.get_sandbox_name(),
            self.get_namespace().as_deref(),
            any_name,
        )
    }

    fn get_annotations(&self) -> &Option<BTreeMap<String, String>> {
        panic!("Unsupported");
    }

    fn use_host_network(&self) -> bool {
        panic!("Unsupported");
    }

    fn use_sandbox_pidns(&self) -> bool {
        panic!("Unsupported");
    }

    fn get_runtime_class_name(&self) -> Option<String> {
        None
    }

    fn get_process_fields(
        &self,
        _process: &mut policy::KataProcess,
        _must_check_passwd: &mut bool,
        _is_pause_container: bool,
    ) {
        // No need to implement support for securityContext or similar fields
        // for some of the K8s resource types.
    }

    fn get_pod_security_context(&self) -> Option<&pod::PodSecurityContext> {
        None
    }

    fn get_sysctls(&self) -> Vec<pod::Sysctl> {
        vec![]
    }

    fn get_labels(&self) -> &Option<BTreeMap<String, String>> {
        panic!("Unsupported");
    }
}

/// See Reference / Kubernetes API / Common Definitions / LabelSelector.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct LabelSelector {
    #[serde(skip_serializing_if = "Option::is_none")]
    matchLabels: Option<BTreeMap<String, String>>,

    #[serde(skip_serializing_if = "Option::is_none")]
    matchExpressions: Option<Vec<LabelSelectorRequirement>>,
}

/// See Reference / Kubernetes API / Common Definitions / LabelSelector.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct LabelSelectorRequirement {
    key: String,
    operator: String,

    #[serde(skip_serializing_if = "Option::is_none")]
    values: Option<Vec<String>>,
}

/// Creates one of the supported K8s objects from a YAML string.
pub fn new_k8s_resource(
    yaml: &str,
    silent_unsupported_fields: bool,
) -> anyhow::Result<(boxed::Box<dyn K8sResource + Sync + Send>, String)> {
    let header = get_yaml_header(yaml)?;
    let kind: &str = &header.kind;
    let d = serde_yaml::Deserializer::from_str(yaml);

    match kind {
        "ConfigMap" => {
            let config_map: config_map::ConfigMap = serde_ignored::deserialize(d, |path| {
                handle_unused_field(&path.to_string(), silent_unsupported_fields);
            })
            .unwrap();
            debug!("{:#?}", config_map);
            Ok((boxed::Box::new(config_map), header.kind))
        }
        "DaemonSet" => {
            let daemon: daemon_set::DaemonSet = serde_ignored::deserialize(d, |path| {
                handle_unused_field(&path.to_string(), silent_unsupported_fields);
            })
            .unwrap();
            debug!("{:#?}", daemon);
            Ok((boxed::Box::new(daemon), header.kind))
        }
        "Deployment" => {
            let deployment: deployment::Deployment = serde_ignored::deserialize(d, |path| {
                handle_unused_field(&path.to_string(), silent_unsupported_fields);
            })
            .unwrap();
            debug!("{:#?}", deployment);
            Ok((boxed::Box::new(deployment), header.kind))
        }
        "Job" => {
            let job: job::Job = serde_ignored::deserialize(d, |path| {
                handle_unused_field(&path.to_string(), silent_unsupported_fields);
            })
            .unwrap();
            debug!("{:#?}", job);
            Ok((boxed::Box::new(job), header.kind))
        }
        "CronJob" => {
            let cronJob: cronjob::CronJob = serde_ignored::deserialize(d, |path| {
                handle_unused_field(&path.to_string(), silent_unsupported_fields);
            })
            .unwrap();
            debug!("{:#?}", cronJob);
            Ok((boxed::Box::new(cronJob), header.kind))
        }
        "List" => {
            let list: list::List = serde_ignored::deserialize(d, |path| {
                handle_unused_field(&path.to_string(), silent_unsupported_fields);
            })
            .unwrap();
            debug!("{:#?}", list);
            Ok((boxed::Box::new(list), header.kind))
        }
        "Pod" => {
            let pod: pod::Pod = serde_ignored::deserialize(d, |path| {
                handle_unused_field(&path.to_string(), silent_unsupported_fields);
            })
            .unwrap();
            debug!("{:#?}", pod);
            Ok((boxed::Box::new(pod), header.kind))
        }
        "ReplicaSet" => {
            let set: replica_set::ReplicaSet = serde_ignored::deserialize(d, |path| {
                handle_unused_field(&path.to_string(), silent_unsupported_fields);
            })
            .unwrap();
            debug!("{:#?}", set);
            Ok((boxed::Box::new(set), header.kind))
        }
        "ReplicationController" => {
            let controller: replication_controller::ReplicationController =
                serde_ignored::deserialize(d, |path| {
                    handle_unused_field(&path.to_string(), silent_unsupported_fields);
                })
                .unwrap();
            debug!("{:#?}", controller);
            Ok((boxed::Box::new(controller), header.kind))
        }
        "Secret" => {
            let secret: secret::Secret = serde_ignored::deserialize(d, |path| {
                handle_unused_field(&path.to_string(), silent_unsupported_fields);
            })
            .unwrap();
            debug!("{:#?}", secret);
            Ok((boxed::Box::new(secret), header.kind))
        }
        "StatefulSet" => {
            let set: stateful_set::StatefulSet = serde_ignored::deserialize(d, |path| {
                handle_unused_field(&path.to_string(), silent_unsupported_fields);
            })
            .unwrap();
            debug!("{:#?}", set);
            Ok((boxed::Box::new(set), header.kind))
        }
        "ClusterRole"
        | "ClusterRoleBinding"
        | "LimitRange"
        | "Namespace"
        | "PersistentVolume"
        | "PersistentVolumeClaim"
        | "PodDisruptionBudget"
        | "PriorityClass"
        | "ResourceQuota"
        | "Role"
        | "RoleBinding"
        | "Service"
        | "ServiceAccount" => {
            let no_policy = no_policy::NoPolicyResource {
                yaml: yaml.to_string(),
            };
            debug!("{:#?}", no_policy);
            Ok((boxed::Box::new(no_policy), header.kind))
        }
        _ => todo!("Unsupported YAML spec kind: {}", kind),
    }
}

pub fn get_input_yaml(yaml_file: &Option<String>) -> anyhow::Result<String> {
    let yaml_string = if let Some(yaml) = yaml_file {
        read_to_string(yaml)?
    } else {
        std::io::read_to_string(std::io::stdin())?
    };

    Ok(yaml_string)
}

pub fn get_yaml_header(yaml: &str) -> anyhow::Result<YamlHeader> {
    Ok(serde_yaml::from_str(yaml)?)
}

pub async fn k8s_resource_init(spec: &mut pod::PodSpec, config: &Config) {
    for container in &mut spec.containers {
        container.init(config).await;
    }

    // The Sandbox API has no pause container.
    let has_pause = config.settings.cluster_config.runtime_api == policy::RuntimeApi::Task;
    if has_pause {
        pod::add_pause_container(&mut spec.containers, config).await;
    }

    if let Some(init_containers) = &spec.initContainers {
        for container in init_containers {
            let mut new_container = container.clone();
            new_container.init(config).await;
            spec.containers
                .insert(usize::from(has_pause), new_container);
        }
    }
}

pub fn get_container_mounts_and_storages(
    policy_mounts: &mut Vec<policy::KataMount>,
    storages: &mut Vec<agent::Storage>,
    container: &pod::Container,
    settings: &settings::Settings,
    podSpec: &pod::PodSpec,
) {
    if let Some(volumes) = &podSpec.volumes {
        if let Some(volume_mounts) = &container.volumeMounts {
            for volume in volumes {
                for volume_mount in volume_mounts {
                    if volume_mount.name.eq(&volume.name) {
                        mount_and_storage::get_mount_and_storage(
                            settings,
                            policy_mounts,
                            storages,
                            volume,
                            volume_mount,
                            &podSpec.securityContext,
                        );
                    }
                }
            }
        }
    }

    // Add storage and mount for each volume defined in the docker container image
    // configuration layer.
    if let Some(volumes) = &container.registry.config_layer.config.Volumes {
        for volume in volumes {
            debug!("get_container_mounts_and_storages: {:?}", volume);

            mount_and_storage::get_image_mount_and_storage(settings, policy_mounts, volume.0);
        }
    }
}

/// Add the [`KATA_ANNO_CFG_HYPERVISOR_INIT_DATA`] into
/// a serde representation of a K8s resource YAML.
pub fn add_policy_annotation(
    mut ancestor: &mut serde_yaml::Value,
    metadata_path: &str,
    policy: &str,
) {
    let annotations_key = serde_yaml::Value::String("annotations".to_string());
    let policy_key = serde_yaml::Value::String(KATA_ANNO_CFG_HYPERVISOR_INIT_DATA.to_string());
    let policy_value = serde_yaml::Value::String(policy.to_string());

    if !metadata_path.is_empty() {
        let path_components = metadata_path.split('.');
        for name in path_components {
            ancestor = ancestor.get_mut(name).unwrap();
        }
    }

    // Add metadata to the output if the input YAML didn't include it.
    let metadata = "metadata";
    if ancestor.get(metadata).is_none() {
        let new_mapping = serde_yaml::Value::Mapping(serde_yaml::Mapping::new());
        ancestor
            .as_mapping_mut()
            .unwrap()
            .insert(serde_yaml::Value::String(metadata.to_string()), new_mapping);
    }
    ancestor = ancestor.get_mut(metadata).unwrap();

    if let Some(annotations) = ancestor.get_mut(&annotations_key) {
        if let Some(annotation) = annotations.get_mut(&policy_key) {
            *annotation = policy_value;
        } else if let Some(mapping_mut) = annotations.as_mapping_mut() {
            mapping_mut.insert(policy_key, policy_value);
        } else {
            let mut new_annotations = serde_yaml::Mapping::new();
            new_annotations.insert(policy_key, policy_value);
            *annotations = serde_yaml::Value::Mapping(new_annotations);
        }
    } else {
        let mut new_annotations = serde_yaml::Mapping::new();
        new_annotations.insert(policy_key, policy_value);
        ancestor
            .as_mapping_mut()
            .unwrap()
            .insert(annotations_key, serde_yaml::Value::Mapping(new_annotations));
    }
}

/// Remove [`KATA_ANNO_CFG_HYPERVISOR_INIT_DATA`] annotation
pub fn remove_policy_annotation(annotations: &mut BTreeMap<String, String>) {
    annotations.remove(KATA_ANNO_CFG_HYPERVISOR_INIT_DATA);
}

/// Report a fatal error if this app encounters an unsupported input YAML field,
/// unless the user requested this app to ignore unsupported input fields.
/// "Silent unsupported fields" is an expert level feature, because some of
/// the fields ignored silently might be relevant for the output policy,
/// with hard to predict outcomes.
fn handle_unused_field(path: &str, silent_unsupported_fields: bool) {
    if !silent_unsupported_fields {
        panic!("Unsupported field: {path}");
    }
}

/// Applies pod `fsGroup` and `supplementalGroups` to `AdditionalGids`.
pub fn apply_pod_fs_group_and_supplemental_groups(
    process: &mut policy::KataProcess,
    security_context: Option<&pod::PodSecurityContext>,
) {
    let Some(context) = security_context else {
        return;
    };

    if let Some(fs_group) = context.fsGroup {
        let gid: u32 = fs_group.try_into().unwrap();
        process.User.AdditionalGids.insert(gid);
        debug!(
            "apply_pod_fs_group_and_supplemental_groups: inserted fs_group = {gid} into AdditionalGids, User = {:?}",
            process.User
        );
    }

    if let Some(supplemental_groups) = &context.supplementalGroups {
        supplemental_groups.iter().for_each(|g| {
            process.User.AdditionalGids.insert(*g);
        });
        debug!(
            "apply_pod_fs_group_and_supplemental_groups: inserted supplementalGroups = {:?} into AdditionalGids, User = {:?}",
            supplemental_groups, process.User
        );
    }
}

pub fn get_process_fields(
    process: &mut policy::KataProcess,
    must_check_passwd: &mut bool,
    is_pause_container: bool,
    security_context: &Option<pod::PodSecurityContext>,
) {
    debug!(
        "get_process_fields: is_pause_container = {is_pause_container}, security_context = {:?}",
        security_context
    );

    if let Some(context) = security_context {
        if let Some(uid) = context.runAsUser {
            process.User.UID = uid.try_into().unwrap();
            debug!(
                "get_process_fields: set UID from runAsUser = {}, User = {:?}",
                process.User.UID, process.User
            );

            // A pod-level runAsUser override requires resolving a new primary GID
            // unless pod-level runAsGroup supplies one below. Since this resource-level
            // function cannot inspect the image's /etc/passwd, set must_check_passwd so
            // policy::get_container_process() performs the lookup later.
            // Note that policy::get_container_process() subsequently calls
            // pod::Container::get_process_fields() to apply container-level overrides,
            // matching Kubernetes' container-over-pod precedence. The container method
            // documents the complete GID resolution order and related runtime behavior.
            *must_check_passwd = true;
        }

        if let Some(gid) = context.runAsGroup {
            process.User.GID = gid.try_into().unwrap();
            debug!(
                "get_process_fields: set GID from runAsGroup = {}, User = {:?}",
                process.User.GID, process.User
            );

            process.User.AdditionalGids.clear();
            debug!(
                "get_process_fields: cleared AdditionalGids due to runAsGroup = {}, User = {:?}",
                process.User.GID, process.User
            );

            process.User.AdditionalGids.insert(process.User.GID);
            debug!(
                "get_process_fields: inserted GID = {} into AdditionalGids, User = {:?}",
                process.User.GID, process.User
            );

            *must_check_passwd = false;
        }

        if let Some(allow) = context.allowPrivilegeEscalation {
            process.NoNewPrivileges = !allow
        }

        debug!("get_process_fields: returning User = {:?}", process.User);
    }
}

pub fn get_sysctls(security_context: &Option<pod::PodSecurityContext>) -> Vec<pod::Sysctl> {
    if let Some(context) = security_context {
        if let Some(ref sysctls) = context.sysctls {
            return sysctls.clone();
        }
    }
    vec![]
}

/// Constructs a non-anchored regex for an object according to k8s naming conventions:
/// 1. If the name field is set, return that literally.
/// 2. If name is unset but generateName is set, return regex that matches generateName and a random suffix.
/// 3. Otherwise, return None. This object is not considered valid by the k8s API server!
pub fn name_regex_from_meta(meta: &ObjectMeta) -> Option<String> {
    meta.name.as_deref().map(regex::escape).or_else(|| {
        meta.generateName
            .as_deref()
            .map(|prefix| generated_name_regex(&[NamePart::Literal(prefix)]))
    })
}

// https://github.com/kubernetes/kubernetes/blob/b35c5c0a301d326fdfa353943fca077778544ac6/staging/src/k8s.io/apimachinery/pkg/util/rand/rand.go#L81-L83
pub const GENERATE_NAME_SUFFIX_CLASS: &str = "[bcdfghjklmnpqrstvwxz2456789]";
pub const GENERATE_NAME_SUFFIX_REGEX: &str = "[bcdfghjklmnpqrstvwxz2456789]+";

// https://github.com/kubernetes/kubernetes/blob/b35c5c0a301d326fdfa353943fca077778544ac6/staging/src/k8s.io/apiserver/pkg/storage/names/generate.go#L44-L53
const MAX_GENERATED_NAME_PREFIX_LEN: usize = 58;

/// A part of the prefix that a generated name starts with.
#[derive(Clone, Copy)]
pub enum NamePart<'a> {
    Literal(&'a str),
    /// One or more characters of `class`, at most `max_len` of them.
    Variable {
        class: &'a str,
        max_len: usize,
    },
}

/// The digits a controller puts in a name: a completion index, or the
/// scheduled time of a CronJob in minutes.
///
/// Both fit in ten digits: a completion index is below the int32 completion
/// count of its Job, and the minutes since the epoch stay below ten digits
/// for thousands of years. The bound must not be too low, as a longer number
/// would push what follows it past the cut while the regex still requires it.
pub const NAME_NUMBER: NamePart = NamePart::Variable {
    class: "[0-9]",
    max_len: 10,
};

fn untruncated_regex(parts: &[NamePart]) -> String {
    parts
        .iter()
        .map(|part| match part {
            NamePart::Literal(text) => regex::escape(text),
            NamePart::Variable { class, .. } => format!("{class}+"),
        })
        .collect()
}

/// Regex of what is left of `parts` once they are cut somewhere between
/// `keep_min` and `keep_max` characters.
fn kept_prefix_regex(parts: &[NamePart], keep_min: usize, keep_max: usize) -> String {
    // Where the next character can be, given the variable parts before it.
    // Neither that position nor the cut is a single point: the variable parts
    // stretch the former, and the caller may only know the latter as a range.
    // So a character is always kept when it is before the earliest cut
    // wherever it lands (`certain`), dropped when it is past the latest cut
    // wherever it lands, and otherwise may or may not be there (`uncertain`).
    let (mut earliest, mut latest) = (0, 0);
    let mut certain = String::new();
    // The cut is somewhere in these, so any leading part of them may be what
    // is left.
    let mut uncertain = Vec::new();

    for part in parts {
        match part {
            NamePart::Literal(text) => {
                for c in text.chars() {
                    let c = regex::escape(&c.to_string());
                    if latest < keep_min {
                        certain.push_str(&c);
                    } else if earliest < keep_max {
                        uncertain.push(c);
                    }
                    earliest += 1;
                    latest += 1;
                }
            }
            NamePart::Variable { class, max_len } => {
                if latest < keep_min {
                    certain.push_str(&format!("{class}+"));
                } else if earliest < keep_max {
                    uncertain.push(format!("{class}*"));
                }
                earliest += 1;
                latest += max_len;
            }
        }
    }

    let uncertain = uncertain
        .iter()
        .rev()
        .fold(String::new(), |rest, c| format!("(?:{c}{rest})?"));
    format!("{certain}{uncertain}")
}

/// Regex of the names the API server generates from a prefix. It keeps at
/// most 58 characters of the prefix before appending the random suffix, so
/// a long prefix does not survive whole in the names made from it.
pub fn generated_name_regex(prefix: &[NamePart]) -> String {
    let max = MAX_GENERATED_NAME_PREFIX_LEN;
    format!(
        "{}{GENERATE_NAME_SUFFIX_REGEX}",
        kept_prefix_regex(prefix, max, max)
    )
}

/// The parts of a name that starts with the name of its owner, `name`, and
/// goes on with `tail`.
fn owner_name_parts<'a>(name: &'a str, tail: &[NamePart<'a>]) -> Vec<NamePart<'a>> {
    let mut parts = vec![NamePart::Literal(name)];
    parts.extend(tail);
    parts
}

/// Regex of the names of the pods a controller creates for the resource in
/// `meta`, as generated from "<resource name>-" followed by `middle`.
pub fn owned_pod_name_regex(meta: &ObjectMeta, middle: &[NamePart]) -> Option<String> {
    let mut tail = vec![NamePart::Literal("-")];
    tail.extend(middle);
    match &meta.name {
        Some(name) => Some(generated_name_regex(&owner_name_parts(name, &tail))),
        // The length of a generated resource name is not known here.
        None => name_regex_from_meta(meta).map(|name| {
            format!(
                "{name}{}{GENERATE_NAME_SUFFIX_REGEX}",
                untruncated_regex(&tail)
            )
        }),
    }
}

/// Regex of the names of the pods of an Indexed Job, whose name is the
/// resource name in `meta` followed by `job_name_tail`. To keep the
/// completion index whole, the Job controller shortens the job name instead:
// https://github.com/kubernetes/kubernetes/blob/b35c5c0a301d326fdfa353943fca077778544ac6/pkg/controller/job/indexed_job_utils.go#L501-L508
pub fn indexed_job_pod_name_regex(meta: &ObjectMeta, job_name_tail: &[NamePart]) -> Option<String> {
    let NamePart::Variable { max_len, .. } = NAME_NUMBER else {
        unreachable!()
    };
    let index = format!("-{}-", untruncated_regex(&[NAME_NUMBER]));
    match &meta.name {
        Some(name) => {
            let max = MAX_GENERATED_NAME_PREFIX_LEN;
            // "-<index>-" takes from 3 characters up.
            let job_name = kept_prefix_regex(
                &owner_name_parts(name, job_name_tail),
                max - (max_len + 2),
                max - 3,
            );
            Some(format!("{job_name}{index}{GENERATE_NAME_SUFFIX_REGEX}"))
        }
        None => name_regex_from_meta(meta).map(|name| {
            format!(
                "{name}{}{index}{GENERATE_NAME_SUFFIX_REGEX}",
                untruncated_regex(job_name_tail)
            )
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const S: &str = GENERATE_NAME_SUFFIX_REGEX;

    fn meta(name: &str) -> ObjectMeta {
        ObjectMeta {
            name: Some(name.to_string()),
            ..Default::default()
        }
    }

    fn matches(regex: &str, name: &str) -> bool {
        regex::Regex::new(&format!("^{regex}$"))
            .unwrap()
            .is_match(name)
    }

    #[test]
    fn short_names_are_kept_whole() {
        assert_eq!(
            owned_pod_name_regex(&meta("web"), &[]).unwrap(),
            format!("web\\-{S}")
        );
        let hash = NamePart::Variable {
            class: GENERATE_NAME_SUFFIX_CLASS,
            max_len: 10,
        };
        assert_eq!(
            owned_pod_name_regex(&meta("web"), &[hash, NamePart::Literal("-")]).unwrap(),
            format!("web\\-{GENERATE_NAME_SUFFIX_CLASS}+\\-{S}")
        );
    }

    #[test]
    fn names_are_escaped() {
        let regex = owned_pod_name_regex(&meta("web.v1"), &[]).unwrap();
        assert!(matches(&regex, "web.v1-bcdfg"));
        assert!(!matches(&regex, "webxv1-bcdfg"));
    }

    #[test]
    fn long_prefix_is_cut_at_58_characters() {
        let name = "a".repeat(60);
        let regex = owned_pod_name_regex(&meta(&name), &[]).unwrap();
        assert!(matches(&regex, &format!("{}bcdfg", "a".repeat(58))));
        assert!(!matches(&regex, &format!("{name}-bcdfg")));

        let name = "a".repeat(57);
        let regex = owned_pod_name_regex(&meta(&name), &[]).unwrap();
        assert!(matches(&regex, &format!("{name}-bcdfg")));
    }

    #[test]
    fn cut_may_fall_inside_a_variable_part() {
        // "<deployment>-<pod template hash>-", with a 50 character name.
        let name = "a".repeat(50);
        let hash = NamePart::Variable {
            class: GENERATE_NAME_SUFFIX_CLASS,
            max_len: 10,
        };
        let regex = owned_pod_name_regex(&meta(&name), &[hash, NamePart::Literal("-")]).unwrap();
        // A 6 character hash fits, with its dash.
        assert!(matches(&regex, &format!("{name}-bcdfgh-jklmn")));
        // A 10 character hash is cut after 7, and loses the dash.
        assert!(matches(&regex, &format!("{name}-bcdfghjjklmn")));
        assert!(!matches(&regex, &format!("{name}bcdfg")));
        assert!(!matches(&regex, &format!("{name}-bcd.fg-jklmn")));
    }

    #[test]
    fn indexed_job_keeps_its_index() {
        let regex = indexed_job_pod_name_regex(&meta("worker"), &[]).unwrap();
        assert!(matches(&regex, "worker-0-bcdfg"));
        assert!(matches(&regex, "worker-12-bcdfg"));
        assert!(!matches(&regex, "worker-bcdfg"));

        // 58 - len("-12-") characters of the job name are left.
        let name = "a".repeat(60);
        let regex = indexed_job_pod_name_regex(&meta(&name), &[]).unwrap();
        assert!(matches(&regex, &format!("{}-12-bcdfg", "a".repeat(54))));
        assert!(!matches(&regex, &format!("{}-12-bcdfg", "a".repeat(57))));
        assert!(!matches(&regex, &format!("{}bcdfg", "a".repeat(58))));
    }
}
