// Copyright (c) 2026 Yakuza authors
//
// SPDX-License-Identifier: Apache-2.0

//! What a Yakuza deploy is. The host gate and the guest gate both decide by it, so it is written
//! once.
//!
//! What a pod would run is named by its annotation [`DEPLOY_ANNOTATION`]:
//!
//! ```text
//! yakuza-deploy-v1
//! docker.io/library/nginx@sha256:<64 hexadecimal digits>
//! ```
//!
//! The deploy that the owner grants or revokes is the SHA-256 of these lines, each ended by one
//! newline.

use std::collections::{BTreeSet, HashMap};

use anyhow::{ensure, Context, Result};
use kata_types::annotations::cri_containerd;
use sha2::{Digest, Sha256};

/// The pod annotation that holds a deploy's manifest. containerd hands it to the shim, and the
/// shim to the guest, where the runtime's `pod_annotations` include `io.katacontainers.*`.
pub const DEPLOY_ANNOTATION: &str = "io.katacontainers.yakuza.deploy";
/// The pod annotation that holds the owner's signature of [`guest_grant`], which a gated guest
/// asks for.
pub const GUEST_GRANT_ANNOTATION: &str = "io.katacontainers.yakuza.guest-grant";
/// Set by containerd's CRI plugin on each container, after the pod's own annotations.
pub const IMAGE_ANNOTATION: &str = "io.kubernetes.cri.image-name";

const HEADER: &str = "yakuza-deploy-v1";
const LONGEST_MANIFEST: usize = 16 * 1024;

/// The bytes that the owner signs so that a gated guest runs a deploy.
pub fn guest_grant(authority: &str, deploy: &str) -> String {
    format!("yakuza-guest-grant-v1 {authority} {deploy}\n")
}

/// Whether a text is 32 bytes as 64 lowercase hexadecimal digits.
pub fn is_id(text: &str) -> bool {
    text.len() == 64 && text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Whether a line is `<name>@sha256:<digest>`: an image that can be only one thing.
fn is_pinned(line: &str) -> bool {
    line.split_once("@sha256:").is_some_and(|(name, digest)| {
        !name.is_empty() && name.bytes().all(|b| b.is_ascii_graphic() && b != b'@') && is_id(digest)
    })
}

/// What a deploy's manifest names.
#[derive(Debug)]
pub struct Deploy {
    id: String,
    images: BTreeSet<String>,
}

impl Deploy {
    /// The deploy that a pod with these annotations would run.
    pub fn from_annotations(annotations: &HashMap<String, String>) -> Result<Deploy> {
        let manifest = annotations
            .get(DEPLOY_ANNOTATION)
            .with_context(|| format!("the pod has no {DEPLOY_ANNOTATION} annotation"))?;
        Deploy::from_manifest(manifest)
    }

    /// Reads a manifest, refusing one that could mean two things.
    pub fn from_manifest(manifest: &str) -> Result<Deploy> {
        ensure!(
            manifest.len() <= LONGEST_MANIFEST,
            "the deploy manifest is over {LONGEST_MANIFEST} bytes"
        );
        let body = manifest.strip_suffix('\n').unwrap_or(manifest);
        let mut lines = body.split('\n');
        ensure!(
            lines.next() == Some(HEADER),
            "the deploy manifest does not start with {HEADER}"
        );
        let mut images = BTreeSet::new();
        for line in lines {
            ensure!(
                is_pinned(line),
                "the deploy manifest has a line that is not an image pinned by its sha256 digest"
            );
            images.insert(line.to_string());
        }
        ensure!(!images.is_empty(), "the deploy manifest names no image");
        Ok(Deploy {
            id: hex::encode(Sha256::digest(format!("{body}\n"))),
            images,
        })
    }

    /// The digest that the owner grants and revokes, as 64 hexadecimal digits.
    pub fn id(&self) -> &str {
        &self.id
    }

    /// Succeeds if the deploy covers a container with these annotations. The sandbox's own
    /// container runs the image that containerd is configured with; every other one has to run an
    /// image the manifest names.
    pub fn covers(
        &self,
        sandbox_id: &str,
        container_id: &str,
        annotations: &HashMap<String, String>,
    ) -> Result<()> {
        let is_sandbox = container_id == sandbox_id
            && annotations
                .get(cri_containerd::CONTAINER_TYPE_LABEL_KEY)
                .is_some_and(|kind| kind == cri_containerd::SANDBOX);
        if !is_sandbox {
            let image = annotations.get(IMAGE_ANNOTATION).with_context(|| {
                format!("the container has no {IMAGE_ANNOTATION} annotation to say what it runs")
            })?;
            ensure!(
                self.images.contains(image),
                "image {image:?} is not in the deploy manifest"
            );
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NGINX: &str = "docker.io/library/nginx@sha256:2222222222222222222222222222222222222222222222222222222222222222";
    const OTHER: &str = "docker.io/library/redis@sha256:3333333333333333333333333333333333333333333333333333333333333333";

    fn manifest() -> String {
        format!("{HEADER}\n{NGINX}\n")
    }

    fn container(kind: &str, image: Option<&str>) -> HashMap<String, String> {
        let mut annotations = HashMap::from([(
            cri_containerd::CONTAINER_TYPE_LABEL_KEY.to_string(),
            kind.to_string(),
        )]);
        if let Some(image) = image {
            annotations.insert(IMAGE_ANNOTATION.to_string(), image.to_string());
        }
        annotations
    }

    #[test]
    fn a_manifest_names_one_deploy_however_its_end_is_written() {
        let deploy = Deploy::from_manifest(&manifest()).unwrap();
        // printf 'yakuza-deploy-v1\n<nginx>\n' | sha256sum
        assert_eq!(deploy.id(), hex::encode(Sha256::digest(manifest())));
        assert!(is_id(deploy.id()));
        let bare = Deploy::from_manifest(manifest().trim_end()).unwrap();
        assert_eq!(bare.id(), deploy.id());
        let more = Deploy::from_manifest(&format!("{HEADER}\n{NGINX}\n{OTHER}\n")).unwrap();
        assert_ne!(more.id(), deploy.id());
    }

    #[test]
    fn a_manifest_that_could_mean_two_things_is_refused() {
        let digest = "2".repeat(64);
        for bad in [
            String::new(),
            format!("{HEADER}\n"),
            format!("yakuza-deploy-v2\n{NGINX}\n"),
            format!("{HEADER}\nnginx:latest\n"),
            format!("{HEADER}\nnginx@sha256:{}\n", "2".repeat(63)),
            format!("{HEADER}\nnginx@sha256:{}\n", "A".repeat(64)),
            format!("{HEADER}\n@sha256:{digest}\n"),
            format!("{HEADER}\nnginx@latest@sha256:{digest}\n"),
            format!("{HEADER}\n {NGINX}\n"),
            format!("{HEADER}\n{NGINX}\r\n"),
            format!("{HEADER}\n\n{NGINX}\n"),
            format!("{HEADER}\n{NGINX}\n\n"),
            format!("{HEADER}\n{}\n", "x".repeat(LONGEST_MANIFEST)),
        ] {
            assert!(Deploy::from_manifest(&bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn a_pod_without_a_manifest_names_no_deploy() {
        assert!(Deploy::from_annotations(&HashMap::new()).is_err());
        let pod = HashMap::from([(DEPLOY_ANNOTATION.to_string(), manifest())]);
        assert!(Deploy::from_annotations(&pod).is_ok());
    }

    #[test]
    fn a_container_runs_only_an_image_the_deploy_names() {
        let deploy = Deploy::from_manifest(&manifest()).unwrap();
        let covers = |id, annotations| deploy.covers("sandbox", id, &annotations);
        assert!(covers("sandbox", container("sandbox", None)).is_ok());
        assert!(covers("one", container("container", Some(NGINX))).is_ok());
        for (id, annotations) in [
            ("one", container("container", Some(OTHER))),
            ("one", container("container", Some("nginx:latest"))),
            ("one", container("container", None)),
            // Only the sandbox's own container may go without one.
            ("one", container("sandbox", None)),
            ("sandbox", container("container", None)),
            ("sandbox", HashMap::new()),
        ] {
            assert!(covers(id, annotations).is_err());
        }
    }
}
