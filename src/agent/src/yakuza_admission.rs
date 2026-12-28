// Copyright (c) 2026 Yakuza authors
//
// SPDX-License-Identifier: Apache-2.0

//! Deploy admission, checked inside the guest.
//!
//! The host's gate already refuses a deploy that the owner did not grant. A changed runtime can
//! skip that gate, so the guest asks for itself: it creates a container only when the pod carries
//! the owner's ed25519 signature of its deploy ([`yakuza_deploy::guest_grant`]). The guest cannot
//! reach a chain, so the signature is all it checks. It does not learn of a revocation, which
//! stays with the host's gate.
//!
//! The owner is named by [`OWNER_FILE`], which is part of the measured guest image:
//!
//! ```text
//! <authority, 64 hexadecimal digits> <public key, 64 hexadecimal digits>
//! ```
//!
//! The file is read once, before the agent answers anything. Without a good one, the guest
//! creates no container.

use std::{
    collections::HashMap,
    path::Path,
    sync::{LazyLock, OnceLock},
};

use anyhow::{anyhow, ensure, Context, Result};
use ed25519_dalek::{Signature, VerifyingKey};
use slog::Logger;
use yakuza_deploy::{guest_grant, is_id, Deploy, GUEST_GRANT_ANNOTATION};

const OWNER_FILE: &str = "/etc/yakuza/admission/owner";

static GATE: LazyLock<Result<Gate, String>> =
    LazyLock::new(|| Gate::read(Path::new(OWNER_FILE)).map_err(|why| format!("{why:#}")));

/// Reads the owner file, and says so if the guest is going to refuse every container.
pub(crate) fn load(logger: &Logger) {
    if let Err(why) = &*GATE {
        error!(logger, "every container will be refused: {}", why);
    }
}

/// Succeeds if the owner signed the deploy that this container is part of.
pub(crate) fn admit(
    sandbox_id: &str,
    container_id: &str,
    annotations: &HashMap<String, String>,
) -> Result<()> {
    GATE.as_ref()
        .map_err(|why| anyhow!("deploy admission has no owner: {why}"))?
        .admit(sandbox_id, container_id, annotations)
}

/// The gate of the guest's one sandbox.
struct Gate {
    authority: String,
    key: VerifyingKey,
    /// The deploy of the first container admitted. Every later one has to belong to it too.
    deploy: OnceLock<String>,
}

impl Gate {
    fn read(owner: &Path) -> Result<Gate> {
        let text = std::fs::read_to_string(owner)
            .with_context(|| format!("could not read {}", owner.display()))?;
        Gate::parse(&text).with_context(|| format!("{} is not an owner", owner.display()))
    }

    fn parse(text: &str) -> Result<Gate> {
        let line = text.strip_suffix('\n').unwrap_or(text);
        let (authority, key) = line
            .split_once(' ')
            .context("it is not an authority and a public key on one line")?;
        ensure!(
            is_id(authority) && is_id(key),
            "it is not two values of 64 lowercase hexadecimal digits"
        );
        let mut bytes = [0; 32];
        hex::decode_to_slice(key, &mut bytes)?;
        let key = VerifyingKey::from_bytes(&bytes).context("the public key is not one")?;
        ensure!(!key.is_weak(), "the public key is weak");
        Ok(Gate {
            authority: authority.to_string(),
            key,
            deploy: OnceLock::new(),
        })
    }

    fn admit(
        &self,
        sandbox_id: &str,
        container_id: &str,
        annotations: &HashMap<String, String>,
    ) -> Result<()> {
        let deploy = Deploy::from_annotations(annotations)?;
        let grant = annotations
            .get(GUEST_GRANT_ANNOTATION)
            .with_context(|| format!("the pod has no {GUEST_GRANT_ANNOTATION} annotation"))?;
        let mut signature = [0; 64];
        hex::decode_to_slice(grant, &mut signature)
            .with_context(|| format!("{GUEST_GRANT_ANNOTATION} is not a signature"))?;
        self.key
            .verify_strict(
                guest_grant(&self.authority, deploy.id()).as_bytes(),
                &Signature::from_bytes(&signature),
            )
            .map_err(|_| anyhow!("the owner did not sign deploy {}", deploy.id()))?;
        deploy.covers(sandbox_id, container_id, annotations)?;
        ensure!(
            self.deploy.get_or_init(|| deploy.id().to_string()) == deploy.id(),
            "this sandbox runs another deploy than {}",
            deploy.id()
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use ed25519_dalek::{Signer, SigningKey};
    use kata_types::annotations::cri_containerd;
    use yakuza_deploy::{DEPLOY_ANNOTATION, IMAGE_ANNOTATION};

    use super::*;

    const NGINX: &str = "docker.io/library/nginx@sha256:2222222222222222222222222222222222222222222222222222222222222222";
    const REDIS: &str = "docker.io/library/redis@sha256:3333333333333333333333333333333333333333333333333333333333333333";

    fn owner() -> SigningKey {
        SigningKey::from_bytes(&[1; 32])
    }

    fn authority() -> String {
        "a".repeat(64)
    }

    fn gate() -> Gate {
        let key = hex::encode(owner().verifying_key().as_bytes());
        Gate::parse(&format!("{} {key}\n", authority())).unwrap()
    }

    fn manifest(image: &str) -> String {
        format!("yakuza-deploy-v1\n{image}\n")
    }

    fn sign(key: &SigningKey, authority: &str, image: &str) -> String {
        let deploy = Deploy::from_manifest(&manifest(image)).unwrap();
        let message = guest_grant(authority, deploy.id());
        hex::encode(key.sign(message.as_bytes()).to_bytes())
    }

    fn container(kind: &str, image: &str, grant: &str) -> HashMap<String, String> {
        HashMap::from(
            [
                (cri_containerd::CONTAINER_TYPE_LABEL_KEY, kind.to_string()),
                (IMAGE_ANNOTATION, image.to_string()),
                (DEPLOY_ANNOTATION, manifest(image)),
                (GUEST_GRANT_ANNOTATION, grant.to_string()),
            ]
            .map(|(name, value)| (name.to_string(), value)),
        )
    }

    fn signed(kind: &str, image: &str) -> HashMap<String, String> {
        container(kind, image, &sign(&owner(), &authority(), image))
    }

    #[test]
    fn a_signed_deploy_runs() {
        let gate = gate();
        gate.admit("sandbox", "sandbox", &signed("sandbox", NGINX))
            .unwrap();
        gate.admit("sandbox", "one", &signed("container", NGINX))
            .unwrap();
    }

    #[test]
    fn only_the_owners_signature_of_this_deploy_admits_it() {
        let other = SigningKey::from_bytes(&[2; 32]);
        for grant in [
            String::new(),
            "0".repeat(128),
            "not a signature".to_string(),
            sign(&other, &authority(), NGINX),
            sign(&owner(), &"b".repeat(64), NGINX),
            sign(&owner(), &authority(), REDIS),
        ] {
            let pod = container("sandbox", NGINX, &grant);
            assert!(
                gate().admit("sandbox", "sandbox", &pod).is_err(),
                "{}",
                grant
            );
        }
    }

    #[test]
    fn a_pod_without_a_grant_or_a_manifest_is_refused() {
        for gone in [GUEST_GRANT_ANNOTATION, DEPLOY_ANNOTATION] {
            let mut pod = signed("sandbox", NGINX);
            pod.remove(gone);
            assert!(
                gate().admit("sandbox", "sandbox", &pod).is_err(),
                "{}",
                gone
            );
        }
    }

    #[test]
    fn a_signed_deploy_covers_only_its_own_images() {
        let mut pod = signed("container", NGINX);
        pod.insert(IMAGE_ANNOTATION.to_string(), REDIS.to_string());
        assert!(gate().admit("sandbox", "one", &pod).is_err());
    }

    #[test]
    fn one_sandbox_runs_one_deploy() {
        let gate = gate();
        gate.admit("sandbox", "sandbox", &signed("sandbox", NGINX))
            .unwrap();
        assert!(gate
            .admit("sandbox", "one", &signed("container", REDIS))
            .is_err());
    }

    #[test]
    fn a_refused_container_does_not_choose_the_deploy() {
        let gate = gate();
        let mut pod = signed("container", REDIS);
        pod.insert(IMAGE_ANNOTATION.to_string(), NGINX.to_string());
        assert!(gate.admit("sandbox", "one", &pod).is_err());
        gate.admit("sandbox", "sandbox", &signed("sandbox", NGINX))
            .unwrap();
    }

    #[test]
    fn an_owner_file_that_could_mean_two_things_is_refused() {
        let key = hex::encode(owner().verifying_key().as_bytes());
        for bad in [
            String::new(),
            authority(),
            format!("{} {key} {key}\n", authority()),
            format!("{}  {key}\n", authority()),
            format!("{} {key}\n{} {key}\n", authority(), authority()),
            format!("{} {key}\n\n", authority()),
            format!("{} {}\n", authority(), key.to_uppercase()),
            format!("{} {}\n", "a".repeat(63), key),
            // The identity point, which any signature could be made to fit.
            format!("{} 01{}\n", authority(), "0".repeat(62)),
        ] {
            assert!(Gate::parse(&bad).is_err(), "{:?}", bad);
        }
        assert!(Gate::read(Path::new("/nonexistent/owner")).is_err());
    }

    // What `guest-grant.sh` writes, with openssl, is what the guest accepts.
    #[test]
    fn a_grant_signed_with_openssl_is_accepted() {
        let pod = container("sandbox", NGINX, OPENSSL_GRANT);
        Gate::parse(&format!("{} {OPENSSL_KEY}\n", authority()))
            .unwrap()
            .admit("sandbox", "sandbox", &pod)
            .unwrap();
    }

    const OPENSSL_KEY: &str = "8a88e3dd7409f195fd52db2d3cba5d72ca6709bf1d94121bf3748801b40f6f5c";
    const OPENSSL_GRANT: &str = "95a07b07cb42354f56515fbd0b6de4df346cde79064287197bdfd2fa9ba20b34674b8e4274c7a93407685a29e85a28941d0b5604efc9c443fdbf060a1f681d08";
}
