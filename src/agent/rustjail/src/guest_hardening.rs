// Copyright (c) 2026 Microsoft Corporation
//
// SPDX-License-Identifier: Apache-2.0
//

use anyhow::{bail, Context, Result};
use kata_types::annotations::KATA_ANNO_CONTAINER_GUEST_DEVICE_HARDENING_EXEMPTIONS as EXEMPTIONS;
use kata_types::k8s;
use oci_spec::runtime::Spec;

/// Resolve the mode before container setup; malformed exemptions are never ignored.
pub fn enabled(spec: &Spec, configured: bool) -> Result<bool> {
    Ok(!is_exempt(spec)? && configured)
}

fn is_exempt(spec: &Spec) -> Result<bool> {
    let Some(value) = spec
        .annotations()
        .as_ref()
        .and_then(|annotations| annotations.get(EXEMPTIONS))
    else {
        return Ok(false);
    };

    let names: Vec<String> = serde_json::from_str(value)
        .with_context(|| format!("{EXEMPTIONS} must be a JSON array of container names"))?;
    for name in &names {
        if !(1..=63).contains(&name.len())
            || name.starts_with('-')
            || name.ends_with('-')
            || !name
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        {
            bail!("{EXEMPTIONS} contains invalid container name {name:?}");
        }
    }

    if k8s::container_type(spec).is_pod_sandbox() {
        return Ok(false);
    }
    Ok(names.contains(&k8s::container_name(spec)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use kata_types::annotations::{cri_containerd, crio};
    use std::collections::HashMap;

    #[test]
    fn exemptions_select_only_named_containers() {
        assert!(!is_exempt(&Spec::default()).unwrap());
        for name_key in [
            cri_containerd::CONTAINER_NAME_LABEL_KEY,
            crio::CONTAINER_NAME_LABEL_KEY,
            crio::KUBERNETES_CONTAINER_NAME_LABEL_KEY,
        ] {
            for (value, name, exempt) in [
                ("[]", "my-container", false),
                (r#"["my-container"]"#, "my-container", true),
                (r#"["other","my-container"]"#, "my-container", true),
                (r#"["my-container"]"#, "other", false),
                (r#"["my-container"]"#, "my-container-sidecar", false),
                (r#"["my-container"]"#, "", false),
            ] {
                let mut spec = Spec::default();
                spec.set_annotations(Some(HashMap::from([
                    (EXEMPTIONS.into(), value.into()),
                    (name_key.into(), name.into()),
                ])));
                assert_eq!(is_exempt(&spec).unwrap(), exempt, "{value}: {name}");
                for configured in [false, true] {
                    assert_eq!(enabled(&spec, configured).unwrap(), configured && !exempt);
                }
            }
        }
    }

    #[test]
    fn malformed_exemptions_are_rejected_even_for_unlisted_containers() {
        for value in [
            "",
            "true",
            "null",
            "{}",
            r#""my-container""#,
            r#"["my-container",1]"#,
            r#"[""]"#,
            r#"["*"]"#,
            r#"["my-*"]"#,
            r#"[" my-container"]"#,
            r#"["My-Container"]"#,
            r#"["-my-container"]"#,
        ] {
            let mut spec = Spec::default();
            spec.set_annotations(Some(HashMap::from([(EXEMPTIONS.into(), value.into())])));
            assert!(is_exempt(&spec).is_err(), "{}", value);
            assert!(enabled(&spec, false).is_err(), "{}", value);
        }
    }

    #[test]
    fn pod_sandbox_is_not_exempt() {
        let mut spec = Spec::default();
        spec.set_annotations(Some(HashMap::from([
            (EXEMPTIONS.into(), r#"["my-container"]"#.into()),
            (
                cri_containerd::CONTAINER_NAME_LABEL_KEY.into(),
                "my-container".into(),
            ),
            (
                cri_containerd::CONTAINER_TYPE_LABEL_KEY.into(),
                cri_containerd::SANDBOX.into(),
            ),
        ])));
        assert!(!is_exempt(&spec).unwrap());
    }
}
