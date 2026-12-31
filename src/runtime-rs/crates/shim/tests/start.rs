// Copyright (c) 2026 NVIDIA Corporation
// SPDX-License-Identifier: Apache-2.0

use std::process::Command;

#[test]
fn start_reports_failure_to_the_caller() {
    let bundle = tempfile::tempdir().unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_containerd-shim-kata-v2"))
        .arg("start")
        .current_dir(bundle.path())
        .output()
        .unwrap();

    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    assert!(String::from_utf8_lossy(&output.stderr).contains("shim start"));
}

#[test]
fn start_reports_task_v3_for_pod_container() {
    let bundle = tempfile::tempdir().unwrap();
    std::fs::write(
        bundle.path().join("config.json"),
        r#"{"ociVersion":"1.0.2","annotations":{
            "io.kubernetes.cri.container-type":"container",
            "io.kubernetes.cri.sandbox-id":"sandbox"
        }}"#,
    )
    .unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_containerd-shim-kata-v2"))
        .args(["-id", "task", "-namespace", "test", "-address", "test.sock"])
        .args(["-publish-binary", "containerd", "start"])
        .current_dir(bundle.path())
        .output()
        .unwrap();

    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let response: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let address = std::fs::read_to_string(bundle.path().join("address")).unwrap();
    assert_eq!(response["version"], 3);
    assert_eq!(response["protocol"], "ttrpc");
    assert_eq!(response["address"], address);
}
