// Copyright (c) 2023 Microsoft Corporation
// Copyright (c) 2024 Edgeless Systems GmbH
//
// SPDX-License-Identifier: Apache-2.0
//

//! Policy evaluation for the kata-agent.

use std::num::{NonZeroU32, NonZeroUsize};
use std::{ffi::OsStr, os::unix::ffi::OsStrExt as _};

use anyhow::{bail, Error, Result};
use protocols::agent::CopyFileRequest;
use regorus::PolicyLengthConfig;
use slog::{debug, error, info, warn};
use tokio::io::AsyncWriteExt;

// Regorus' built-in policy length limits (1024 cols / 1 MiB / 20 000 lines)
// reject realistic policies emitted by `genpolicy`. In particular, container
// `Env` values such as NVIDIA_REQUIRE_CUDA on the upstream NVIDIA CUDA images
// can exceed 1 KiB on a single line. These constants raise the per-engine
// limits to values that comfortably fit any policy we expect to evaluate
// while still rejecting pathological/minified input.
//
// See microsoft/regorus#624 for the upstream API.
const POLICY_MAX_COL: u32 = 64 * 1024; // 64 KiB per line
const POLICY_MAX_FILE_BYTES: usize = 16 * 1024 * 1024; // 16 MiB per file
const POLICY_MAX_LINES: usize = 200_000;

static POLICY_LOG_FILE: &str = "/tmp/policy.jsonl";
static POLICY_DEFAULT_FILE: &str = "/etc/kata-opa/default-policy.rego";

/// Convenience macro to obtain the scope logger
macro_rules! sl {
    () => {
        slog_scope::logger()
    };
}

/// Singleton policy object.
#[derive(Debug, Default)]
pub struct AgentPolicy {
    /// When true policy errors are ignored, for debug purposes.
    allow_failures: bool,

    /// "/tmp/policy.jsonl" log file for policy activity.
    log_file: Option<tokio::fs::File>,

    /// Regorus engine
    engine: regorus::Engine,
}

#[derive(serde::Deserialize, Debug)]
struct MetadataResponse {
    allowed: bool,
    ops: Option<json_patch::Patch>,
}

enum PolicyLogField {
    Request,
    Response,
}

impl PolicyLogField {
    fn as_str(&self) -> &'static str {
        match self {
            Self::Request => "request",
            Self::Response => "response",
        }
    }
}

/// Result of a policy evaluation whose state changes have not yet been applied.
pub struct PolicyDecision {
    allowed: bool,
    prints: String,
    state_patch: Option<json_patch::Patch>,
}

impl PolicyDecision {
    pub fn allowed(&self) -> bool {
        self.allowed
    }

    pub fn prints(&self) -> &str {
        &self.prints
    }

    pub async fn commit(self, policy: &mut AgentPolicy) -> Result<()> {
        if let Some(patch) = self.state_patch {
            if let Err(e) = policy.apply_patch_to_state(patch).await {
                error!(sl!(), "Failed to update agent policy state: {:?}", e);
                // Continuing execution with inconsistent policy state could be dangerous.
                // Give a brief moment for the logs to flush, then abort the process to stop the VM.
                tokio::time::sleep(tokio::time::Duration::from_secs(1)).await;
                std::process::abort();
            }
        }
        Ok(())
    }

    pub async fn ensure_no_state_patch(self, ep: &str) {
        if let Some(patch) = self.state_patch {
            error!(
                sl!(),
                "Policy state patch {:?} is not supported for {ep}", &patch
            );
            // Continuing execution with inconsistent policy state could be dangerous.
            // Give a brief moment for the logs to flush, then abort the process to stop the VM.
            tokio::time::sleep(tokio::time::Duration::from_secs(1)).await;
            std::process::abort();
        }
    }
}

impl AgentPolicy {
    /// Create AgentPolicy object.
    pub fn new() -> Self {
        Self {
            allow_failures: false,
            engine: Self::new_engine(),
            ..Default::default()
        }
    }

    fn new_engine() -> regorus::Engine {
        let mut engine = regorus::Engine::new();
        engine.set_strict_builtin_errors(false);
        engine.set_gather_prints(true);
        engine.set_policy_length_config(PolicyLengthConfig {
            max_col: NonZeroU32::new(POLICY_MAX_COL).unwrap(),
            max_file_bytes: NonZeroUsize::new(POLICY_MAX_FILE_BYTES).unwrap(),
            max_lines: NonZeroUsize::new(POLICY_MAX_LINES).unwrap(),
        });
        // assign a slice of the engine data "pstate" to be used as policy state
        engine
            .add_data(
                regorus::Value::from_json_str(
                    r#"{
                        "pstate": {}
                    }"#,
                )
                .unwrap(),
            )
            .unwrap();
        engine
    }

    /// Initialize regorus.
    pub async fn initialize(
        &mut self,
        log_level: usize,
        default_policy_file: String,
        log_file: Option<String>,
    ) -> Result<()> {
        // log file path
        let log_file_path = match log_file {
            Some(path) => path,
            None => POLICY_LOG_FILE.to_string(),
        };
        let log_file_path = log_file_path.as_str();

        if log_level >= slog::Level::Debug.as_usize() {
            self.log_file = Some(
                tokio::fs::OpenOptions::new()
                    .write(true)
                    .truncate(true)
                    .create(true)
                    .open(&log_file_path)
                    .await?,
            );
            debug!(sl!(), "policy: log file: {}", log_file_path);
        }

        // Check if policy file has been set via AgentConfig
        // If empty, use default file.
        let mut default_policy_file = default_policy_file;
        if default_policy_file.is_empty() {
            default_policy_file = POLICY_DEFAULT_FILE.to_string();
        }
        info!(sl!(), "default policy: {default_policy_file}");

        self.engine.add_policy_from_file(default_policy_file)?;
        self.update_allow_failures_flag().await?;
        Ok(())
    }

    async fn apply_patch_to_state(&mut self, patch: json_patch::Patch) -> Result<()> {
        // Convert the current engine data to a JSON value
        let mut state = serde_json::to_value(self.engine.get_data())?;

        // Apply the patch to the state
        json_patch::patch(&mut state, &patch)?;

        // Clear the existing data in the engine
        self.engine.clear_data();

        // Add the patched state back to the engine
        self.engine
            .add_data(regorus::Value::from_json_str(&state.to_string())?)?;

        Ok(())
    }

    /// Evaluate whether an API call should be allowed without applying its state changes.
    pub async fn evaluate_request(&mut self, ep: &str, ep_input: &str) -> Result<PolicyDecision> {
        debug!(sl!(), "policy check: {ep}");

        // Log policy evaluation input information into POLICY_LOG_FILE.
        self.log_eval_to_file(ep, PolicyLogField::Request, ep_input)
            .await;

        let query = format!("data.agent_policy.{ep}");
        self.engine.set_input_json(ep_input)?;

        let results = self.engine.eval_query(query, false)?;

        let prints = match self.engine.take_prints() {
            Ok(p) => p.join(" "),
            Err(e) => format!("Failed to get policy log: {e}"),
        };

        if results.result.len() != 1 {
            // Results are empty when AllowRequestsFailingPolicy is used to allow a Request that hasn't
            // been defined in the policy.
            if self.allow_failures {
                warn!(sl!(), "policy check: ignoring missing {ep}");
                return Ok(PolicyDecision {
                    allowed: true,
                    prints,
                    state_patch: None,
                });
            }
            bail!(
                "policy check: unexpected eval_query result len {:?}",
                results
            );
        }

        if results.result[0].expressions.len() != 1 {
            bail!(
                "policy check: unexpected eval_query result expressions {:?}",
                results
            );
        }

        let (mut allow, state_patch) = match &results.result[0].expressions[0].value {
            regorus::Value::Bool(b) => (*b, None),

            // Match against a specific variant that could be interpreted as MetadataResponse
            regorus::Value::Object(obj) => {
                let json_str = serde_json::to_string(obj)?;

                // Log policy evaluation output information into POLICY_LOG_FILE.
                self.log_eval_to_file(ep, PolicyLogField::Response, &json_str)
                    .await;

                let metadata_response: MetadataResponse = serde_json::from_str(&json_str)?;

                let state_patch = if metadata_response.allowed {
                    metadata_response.ops
                } else {
                    None
                };
                (metadata_response.allowed, state_patch)
            }

            _ => {
                error!(sl!(), "policy check: unexpected eval_query result type");
                bail!(
                    "policy check: unexpected eval_query result type {:?}",
                    results
                );
            }
        };

        if !allow {
            if self.allow_failures {
                warn!(sl!(), "policy check: ignoring error for {ep}");
                allow = true;
            } else {
                Self::log_blocked_endpoint(ep, &prints);
            }
        }

        Ok(PolicyDecision {
            allowed: allow,
            prints,
            state_patch,
        })
    }

    /// Ask regorus if an API call should be allowed and verify that the rego policy didn't
    /// request any policy state changes. is_allowed_stateful() must be used for requests
    /// that need to change the policy state.
    pub async fn allow_request(&mut self, ep: &str, ep_input: &str) -> Result<(bool, String)> {
        let decision = self.evaluate_request(ep, ep_input).await?;
        let allowed = decision.allowed();
        let prints = decision.prints().to_owned();
        decision.ensure_no_state_patch(ep).await;
        Ok((allowed, prints))
    }

    /// Replace the Policy in regorus.
    pub async fn set_policy(&mut self, policy: &str) -> Result<()> {
        self.engine = Self::new_engine();
        self.engine
            .add_policy("agent_policy".to_string(), policy.to_string())?;
        self.update_allow_failures_flag().await?;
        Ok(())
    }

    /// Skip logging into POLICY_LOG_FILE and/or slog, based on the endpoint name.
    fn skip_log(ep: &str) -> bool {
        match ep {
            "StatsContainerRequest" | "ReadStreamRequest" | "SetPolicyRequest" => {
                // - StatsContainerRequest and ReadStreamRequest are called relatively often, so we're
                //   not logging them, to avoid growing the log too much.
                // - Confidential Containers Policy documents are typically large, so we're not logging
                //   them here. The Policy text can be obtained directly from the pod YAML.
                true
            }
            _ => false,
        }
    }

    async fn log_eval_to_file(&mut self, ep: &str, field: PolicyLogField, eval_data: &str) {
        if let Some(log_file) = &mut self.log_file {
            if !Self::skip_log(ep) {
                let field = field.as_str();
                let log_entry = format!("{{\"kind\":\"{ep}\",\"{field}\":{eval_data}}}\n");

                if let Err(e) = log_file.write_all(log_entry.as_bytes()).await {
                    warn!(sl!(), "policy check: write_all failed: {}", e);
                } else if let Err(e) = log_file.flush().await {
                    warn!(sl!(), "policy check: flush failed: {}", e);
                }
            }
        }
    }

    /// Log using slog information about an endpoint being evaluated to false/blocked.
    fn log_blocked_endpoint(ep: &str, prints: &str) {
        if Self::skip_log(ep) {
            return;
        }

        match ep {
            // AllowRequestsFailingPolicy := false is the recommended value for a CoCo policy.
            // Confirm its correct value by using this slog entry.
            "AllowRequestsFailingPolicy" => {
                info!(sl!(), "policy check: {ep} is blocked, as recommended")
            }

            // The host invokes GetDiagnosticDataRequest to obtain the pod termination message, but
            // GetDiagnosticDataRequest is typically blocked by policy. Add a warning message to the log,
            // because users might wonder why their termination message was not available.
            "GetDiagnosticDataRequest" => warn!(sl!(), "policy check: {ep} is blocked: {prints}"),

            // The rego prints from a rejected CreateContainer are easily available from the output of
            // "kubectl describe pod". Avoid duplicating that long text in slog.
            "CreateContainerRequest" => error!(
                sl!(),
                "policy check: {ep} is blocked. For details, see the output of: kubectl describe pod"
            ),

            // For other endpoint types, log the rego prints too - useful for debugging the policy error.
            _ => error!(sl!(), "policy check: {ep} is blocked: {prints}"),
        }
    }

    async fn update_allow_failures_flag(&mut self) -> Result<()> {
        self.allow_failures = match self.allow_request("AllowRequestsFailingPolicy", "{}").await {
            Ok((allowed, _prints)) => {
                if allowed {
                    warn!(
                        sl!(),
                        "policy: AllowRequestsFailingPolicy is enabled - will ignore errors"
                    );
                }
                allowed
            }
            Err(_) => false,
        };
        Ok(())
    }
}

/// FileType represents the S_IFMT part of the POSIX file mode such that it's easier to check in
/// Rego.
#[derive(serde::Deserialize, serde::Serialize, Clone, Debug, Default, PartialEq)]
pub enum FileType {
    #[default]
    Unknown,
    Regular,
    Directory,
    Symlink,
}

impl From<u32> for FileType {
    // libc::S_IF* are mode_t, which is u16 on Darwin/BSD and u32 on Linux. The
    // `as u32` cast is required for Darwin but a no-op on Linux, which trips
    // clippy::unnecessary_cast. This is the documented libc-portability case
    // from https://github.com/rust-lang/rust-clippy/issues/6466.
    #[allow(clippy::unnecessary_cast)]
    fn from(raw_mode: u32) -> Self {
        const S_IFMT: u32 = libc::S_IFMT as u32;
        const S_IFREG: u32 = libc::S_IFREG as u32;
        const S_IFDIR: u32 = libc::S_IFDIR as u32;
        const S_IFLNK: u32 = libc::S_IFLNK as u32;
        match raw_mode & S_IFMT {
            S_IFREG => Self::Regular,
            S_IFDIR => Self::Directory,
            S_IFLNK => Self::Symlink,
            _ => Self::Unknown,
        }
    }
}

/// PolicyCopyFileRequest is a pre-processed variant of the CopyFileRequest that avoids byte
/// manipulation in Rego rules.
#[derive(serde::Deserialize, serde::Serialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
pub struct PolicyCopyFileRequest {
    pub path: String,
    pub file_type: FileType,
    pub symlink_target: Option<String>,

    // Below fields are copied from the original request. They are not used by the genpolicy rules,
    // but might be relevant for alternative rule sets. The data field is intentionally omitted to
    // reduce serde overhead and protect the rules engine.
    pub file_size: i64,
    pub file_mode: u32,
    pub dir_mode: u32,
    pub uid: i32,
    pub gid: i32,
    pub offset: i64,
}

impl std::convert::TryFrom<&CopyFileRequest> for PolicyCopyFileRequest {
    type Error = Error;

    fn try_from(req: &CopyFileRequest) -> Result<Self> {
        let file_type = req.file_mode.into();
        let symlink_target: Option<String> = match file_type {
            FileType::Symlink => {
                if let Some(s) = OsStr::from_bytes(&req.data).to_str() {
                    Some(s.to_owned())
                } else {
                    bail!("invalid symlink content")
                }
            }
            _ => None,
        };

        Ok(PolicyCopyFileRequest {
            path: req.path.clone(),
            file_type,
            symlink_target,
            file_size: req.file_size,
            file_mode: req.file_mode,
            dir_mode: req.dir_mode,
            uid: req.uid,
            gid: req.gid,
            offset: req.offset,
        })
    }
}

#[cfg(test)]
// libc::S_IF* constants are u16 on Darwin/BSD and u32 on Linux, and the test
// cases below cast them to u32 to match the file_mode field type. The cast is
// a no-op on Linux (see https://github.com/rust-lang/rust-clippy/issues/6466).
#[allow(clippy::unnecessary_cast)]
mod tests {
    use super::*;
    use std::convert::TryInto;

    use protocols::agent::CopyFileRequest;
    use tempfile::NamedTempFile;

    #[tokio::test]
    async fn test_permissive_policy_requests() {
        for (rego, allow_exec) in [
            (include_str!("../../../kata-opa/allow-all.rego"), true),
            (
                include_str!("../../../kata-opa/allow-all-except-exec-process.rego"),
                false,
            ),
        ] {
            let mut policy = AgentPolicy::new();
            policy.set_policy(rego).await.unwrap();
            for request in [
                "VolumeStatsRequest",
                "RebindSandboxRequest",
                "ListInterfacesRequest",
            ] {
                assert!(policy.allow_request(request, "{}").await.unwrap().0);
            }
            assert_eq!(
                policy
                    .allow_request("ExecProcessRequest", "{}")
                    .await
                    .unwrap()
                    .0,
                allow_exec
            );
        }
    }

    #[tokio::test]
    async fn test_policy_state_changes_can_be_deferred() {
        let mut policy = AgentPolicy::new();
        policy
            .set_policy(
                r#"
                package agent_policy

                AllowRequestsFailingPolicy := false
                StatefulRequest := {
                    "allowed": true,
                    "ops": [{"op": "add", "path": "/pstate/key", "value": "value"}],
                }
                ReadState := object.get(data.pstate, "key", "") == "value"
                "#,
            )
            .await
            .unwrap();

        let discarded_decision = policy
            .evaluate_request("StatefulRequest", "{}")
            .await
            .unwrap();
        assert!(discarded_decision.allowed());
        drop(discarded_decision);
        assert!(!policy.allow_request("ReadState", "{}").await.unwrap().0);

        let decision = policy
            .evaluate_request("StatefulRequest", "{}")
            .await
            .unwrap();
        decision.commit(&mut policy).await.unwrap();
        assert!(policy.allow_request("ReadState", "{}").await.unwrap().0);
    }

    struct TestCase {
        name: String,
        input: CopyFileRequest,
        output: Option<PolicyCopyFileRequest>,
    }

    #[tokio::test]
    async fn test_policy_log_request_and_response_schema() {
        let temp_file = NamedTempFile::new().unwrap();
        let file = tokio::fs::File::from_std(temp_file.reopen().unwrap());
        let mut policy = AgentPolicy {
            log_file: Some(file),
            ..Default::default()
        };

        policy
            .log_eval_to_file(
                "CreateContainerRequest",
                PolicyLogField::Request,
                r#"{"container_id":"123"}"#,
            )
            .await;
        policy
            .log_eval_to_file(
                "CreateContainerRequest",
                PolicyLogField::Response,
                r#"{"allowed":true}"#,
            )
            .await;
        drop(policy);

        let log = tokio::fs::read_to_string(temp_file.path()).await.unwrap();
        let entries: Vec<serde_json::Value> = log
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();

        assert_eq!(
            entries,
            vec![
                serde_json::json!({
                    "kind": "CreateContainerRequest",
                    "request": {"container_id": "123"},
                }),
                serde_json::json!({
                    "kind": "CreateContainerRequest",
                    "response": {"allowed": true},
                }),
            ]
        );
    }

    #[test]
    fn test_copyfile_translation() {
        let test_cases = [
            TestCase {
                name: "regular".to_owned(),
                input: CopyFileRequest {
                    file_mode: libc::S_IFREG as u32,
                    path: "/foo/bar".to_owned(),
                    ..Default::default()
                },
                output: Some(PolicyCopyFileRequest {
                    file_mode: libc::S_IFREG as u32,
                    file_type: FileType::Regular,
                    path: "/foo/bar".to_owned(),
                    ..Default::default()
                }),
            },
            TestCase {
                name: "directory".to_owned(),
                input: CopyFileRequest {
                    file_mode: libc::S_IFDIR as u32,
                    path: "/foo".to_owned(),
                    ..Default::default()
                },
                output: Some(PolicyCopyFileRequest {
                    file_mode: libc::S_IFDIR as u32,
                    file_type: FileType::Directory,
                    path: "/foo".to_owned(),
                    ..Default::default()
                }),
            },
            TestCase {
                name: "socket".to_owned(),
                input: CopyFileRequest {
                    file_mode: libc::S_IFSOCK as u32,
                    path: "/foo/sock".to_owned(),
                    ..Default::default()
                },
                output: Some(PolicyCopyFileRequest {
                    file_mode: libc::S_IFSOCK as u32,
                    file_type: FileType::Unknown,
                    path: "/foo/sock".to_owned(),
                    ..Default::default()
                }),
            },
            TestCase {
                name: "mixed".to_owned(),
                input: CopyFileRequest {
                    file_mode: libc::S_IFDIR as u32 | libc::S_IFREG as u32,
                    path: "/foo/dunno".to_owned(),
                    ..Default::default()
                },
                output: Some(PolicyCopyFileRequest {
                    file_mode: libc::S_IFDIR as u32 | libc::S_IFREG as u32,
                    file_type: FileType::Unknown,
                    path: "/foo/dunno".to_owned(),
                    ..Default::default()
                }),
            },
            TestCase {
                name: "all".to_owned(),
                input: CopyFileRequest {
                    file_mode: libc::S_IFMT as u32,
                    path: "/wat".to_owned(),
                    ..Default::default()
                },
                output: Some(PolicyCopyFileRequest {
                    file_mode: libc::S_IFMT as u32,
                    file_type: FileType::Unknown,
                    path: "/wat".to_owned(),
                    ..Default::default()
                }),
            },
            TestCase {
                name: "none".to_owned(),
                input: CopyFileRequest {
                    file_mode: 0,
                    path: "/0".to_owned(),
                    ..Default::default()
                },
                output: Some(PolicyCopyFileRequest {
                    file_mode: 0,
                    file_type: FileType::Unknown,
                    path: "/0".to_owned(),
                    ..Default::default()
                }),
            },
            TestCase {
                name: "link/valid".to_owned(),
                input: CopyFileRequest {
                    data: b"..data/foo".to_vec(),
                    file_mode: libc::S_IFLNK as u32,
                    path: "/foo/lnk".to_owned(),
                    ..Default::default()
                },
                output: Some(PolicyCopyFileRequest {
                    file_mode: libc::S_IFLNK as u32,
                    file_type: FileType::Symlink,
                    symlink_target: Some("..data/foo".to_owned()),
                    path: "/foo/lnk".to_owned(),
                    ..Default::default()
                }),
            },
            TestCase {
                name: "link/invalid".to_owned(),
                input: CopyFileRequest {
                    file_mode: libc::S_IFLNK as u32,
                    data: vec![0x00, 0xFF, 0xFF, 0x00],
                    ..Default::default()
                },
                output: None,
            },
        ];

        for test_case in test_cases {
            let output_res: Result<PolicyCopyFileRequest> = (&test_case.input).try_into();
            if let Some(ref expected) = test_case.output {
                let output = output_res.unwrap_or_else(|_| panic!("test case {}", test_case.name));
                assert_eq!(*expected, output, "test case {}", test_case.name)
            } else {
                assert!(
                    output_res.is_err(),
                    "test case {}\nunexpected success: {:?}",
                    test_case.name,
                    output_res
                )
            }
        }
    }
}
