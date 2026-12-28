// SPDX-License-Identifier: Apache-2.0

//! The Yakuza admission gate. A gated shim starts a sandbox only while the owner's statements on
//! the chains admit what it would run, runs in it only the images that admission names, and stops
//! it once the statements no longer admit it.
//!
//! What would run is named by a pod annotation, which [`yakuza_deploy`] reads. The rule is decided
//! by `admission_verify`, over files that a separate reader fetches from the chains. A file older
//! than [`MAX_AGE`] counts for nothing, so a reader that stops closes the gate. The files are
//! trusted as they are, so each of them, and every directory above it, has to be
//! one that only root or the shim's own user can write.

use std::{
    collections::{BTreeSet, HashMap},
    future::Future,
    io::ErrorKind,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    process::{Output, Stdio},
    sync::Arc,
    time::Duration,
};

use anyhow::{anyhow, ensure, Context, Result};
use nix::unistd::geteuid;
use tokio::{process::Command, time};
use yakuza_deploy::{is_id, Deploy};

/// How old a file of statements may be, from when its read began.
const MAX_AGE: Duration = Duration::from_secs(300);
/// How often a running sandbox is checked.
pub(crate) const CHECK_EVERY: Duration = Duration::from_secs(10);
/// How long the checker may take to answer.
const CHECK_TIMEOUT: Duration = Duration::from_secs(10);

/// Where the gate finds what it decides with. All of it belongs to the host's owner: it is fixed
/// when the shim is built, so nothing a pod or its runtime configuration says can change it.
pub(crate) struct Host {
    /// `admission_verify`.
    verifier: PathBuf,
    /// The authority whose statements count, as 64 hexadecimal digits.
    authority: PathBuf,
    /// The witnesses that have to answer, `expchain` or `bridge`, one to a line. It need not exist.
    witnesses: PathBuf,
    /// The directory of the files `solana`, `icp` and, if witnessed, `expchain` and `bridge`.
    statements: PathBuf,
}

impl Default for Host {
    fn default() -> Self {
        Host {
            verifier: "/usr/libexec/yakuza/admission_verify".into(),
            authority: "/etc/yakuza/admission/authority".into(),
            witnesses: "/etc/yakuza/admission/witnesses".into(),
            statements: "/var/lib/yakuza/admission".into(),
        }
    }
}

impl Host {
    /// Succeeds only if the checker says that fresh files admit the deploy.
    async fn admit(&self, deploy: &str) -> Result<()> {
        kept(&self.verifier).await?;
        kept(&self.authority).await?;
        let witnesses = self.named_witnesses().await?;
        let authority = tokio::fs::read_to_string(&self.authority)
            .await
            .with_context(|| format!("read {}", self.authority.display()))?;
        let authority = authority.strip_suffix('\n').unwrap_or(&authority);
        ensure!(
            is_id(authority),
            "{} does not hold 64 lowercase hexadecimal digits",
            self.authority.display()
        );

        let mut command = Command::new(&self.verifier);
        command.args(["check", authority, deploy]);
        for chain in ["solana", "icp", "expchain", "bridge"] {
            let file = self.statements.join(chain);
            // A witness is asked if the host names it or if it has a file. One that the host names
            // and that has no file refuses, so that removing the file does not remove the witness.
            let asked = matches!(chain, "solana" | "icp")
                || witnesses.contains(chain)
                || there(&file).await?;
            if asked {
                kept(&file).await?;
                command.arg(format!("--{chain}")).arg(file);
            }
        }
        command.args(["--max-age", &MAX_AGE.as_secs().to_string()]);
        command.env_clear().stdin(Stdio::null()).kill_on_drop(true);

        let output = time::timeout(CHECK_TIMEOUT, command.output())
            .await
            .map_err(|_| anyhow!("the admission check did not answer in {CHECK_TIMEOUT:?}"))?
            .with_context(|| format!("run {}", self.verifier.display()))?;
        ensure!(
            output.status.success(),
            "deploy {deploy} is not admitted: {}",
            said(&output)
        );
        Ok(())
    }

    async fn named_witnesses(&self) -> Result<BTreeSet<String>> {
        if !there(&self.witnesses).await? {
            return Ok(BTreeSet::new());
        }
        kept(&self.witnesses).await?;
        let text = tokio::fs::read_to_string(&self.witnesses)
            .await
            .with_context(|| format!("read {}", self.witnesses.display()))?;
        text.split('\n')
            .filter(|line| !line.is_empty())
            .map(|line| {
                ensure!(
                    matches!(line, "expchain" | "bridge"),
                    "{} names {line:?}, which is not expchain or bridge",
                    self.witnesses.display()
                );
                Ok(line.to_string())
            })
            .collect()
    }
}

/// Whether there is anything at a path, a link that leads nowhere included.
async fn there(path: &Path) -> Result<bool> {
    match tokio::fs::symlink_metadata(path).await {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e).with_context(|| format!("look for {}", path.display())),
    }
}

/// Refuses a path that anyone but root and the shim's own user could have written or could swap
/// for another: it, and every directory above it, has to belong to one of the two and be closed to
/// writes by its group and by others. A directory above it may be open if it is sticky, as `/tmp`
/// is, since only an entry's owner can replace it there. No part of the path may be a link. Nobody
/// else can then change what is read after it has been looked at.
async fn kept(path: &Path) -> Result<()> {
    let own = geteuid().as_raw();
    for (above, part) in path.ancestors().enumerate() {
        let metadata = tokio::fs::symlink_metadata(part)
            .await
            .with_context(|| format!("look at {}", part.display()))?;
        ensure!(
            !metadata.file_type().is_symlink(),
            "{} is a link",
            part.display()
        );
        ensure!(
            metadata.uid() == 0 || metadata.uid() == own,
            "{} belongs to another user",
            part.display()
        );
        let sticky = above > 0 && metadata.mode() & 0o1000 != 0;
        ensure!(
            metadata.mode() & 0o022 == 0 || sticky,
            "{} can be written by its group or by others: chmod go-w it",
            part.display()
        );
    }
    Ok(())
}

/// What the checker printed, on one line.
fn said(output: &Output) -> String {
    let text = [&output.stdout[..], &output.stderr[..]].concat();
    String::from_utf8_lossy(&text)
        .split('\n')
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join("; ")
}

/// The gate of one sandbox.
pub(crate) struct Gate {
    host: Host,
    deploy: Deploy,
}

impl Gate {
    /// Admits the sandbox of a pod with these annotations, or says why not.
    pub(crate) async fn open(host: Host, annotations: &HashMap<String, String>) -> Result<Gate> {
        let gate = Gate {
            host,
            deploy: Deploy::from_annotations(annotations)?,
        };
        gate.check().await?;
        Ok(gate)
    }

    /// Succeeds only while the deploy is still admitted.
    pub(crate) async fn check(&self) -> Result<()> {
        self.host.admit(self.deploy.id()).await
    }

    /// Admits one container of the sandbox: the deploy has to cover it and still be admitted.
    pub(crate) async fn admit_container(
        &self,
        sandbox_id: &str,
        container_id: &str,
        annotations: &HashMap<String, String>,
    ) -> Result<()> {
        self.deploy.covers(sandbox_id, container_id, annotations)?;
        self.check().await
    }
}

/// Calls `stop` each time the deploy is found not admitted, for as long as the shim runs. A
/// revocation is final, but a stop that did not take has to be tried again.
pub(crate) async fn watch<Stop, Stopped>(gate: Arc<Gate>, every: Duration, stop: Stop)
where
    Stop: Fn() -> Stopped,
    Stopped: Future<Output = Result<()>>,
{
    let mut told = false;
    loop {
        time::sleep(every).await;
        let Err(refusal) = gate.check().await else {
            continue;
        };
        if !told {
            error!(sl!(), "yakuza: stopping the sandbox: {:#}", refusal);
            told = true;
        }
        if let Err(e) = stop().await {
            error!(sl!(), "yakuza: could not stop the sandbox: {:#}", e);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{
        fs,
        os::unix::fs::{symlink, PermissionsExt},
        sync::atomic::{AtomicUsize, Ordering},
    };

    use kata_types::annotations::cri_containerd;
    use yakuza_deploy::{DEPLOY_ANNOTATION, IMAGE_ANNOTATION};

    use super::*;

    const OWNER: &str = "1111111111111111111111111111111111111111111111111111111111111111";
    const NGINX: &str = "docker.io/library/nginx@sha256:2222222222222222222222222222222222222222222222222222222222222222";
    const OTHER: &str = "docker.io/library/redis@sha256:3333333333333333333333333333333333333333333333333333333333333333";

    fn manifest() -> String {
        format!("yakuza-deploy-v1\n{NGINX}\n")
    }

    fn pod(manifest: &str) -> HashMap<String, String> {
        HashMap::from([(DEPLOY_ANNOTATION.to_string(), manifest.to_string())])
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

    /// Writes a file that only its owner can write, whatever the umask is.
    fn put(path: impl AsRef<Path>, contents: &str) {
        fs::write(&path, contents).unwrap();
        mode(path, 0o600);
    }

    fn mode(path: impl AsRef<Path>, mode: u32) {
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
    }

    /// A host whose checker is a script: it records its arguments in `asked` and exits with the
    /// status written in `status`.
    fn stand_in(directory: &Path) -> Host {
        let verifier = directory.join("verifier");
        put(
            &verifier,
            &format!(
                "#!/bin/sh\necho \"$*\" >'{0}/asked'\necho stand-in\nread -r status <'{0}/status'\nexit \"$status\"\n",
                directory.display()
            ),
        );
        mode(&verifier, 0o700);
        mode(directory, 0o700);
        put(directory.join("authority"), &format!("{OWNER}\n"));
        put(directory.join("solana"), "");
        put(directory.join("icp"), "");
        answer(directory, 0);
        Host {
            verifier,
            authority: directory.join("authority"),
            witnesses: directory.join("witnesses"),
            statements: directory.to_path_buf(),
        }
    }

    fn answer(directory: &Path, status: u8) {
        fs::write(directory.join("status"), format!("{status}\n")).unwrap();
    }

    fn asked(directory: &Path) -> String {
        fs::read_to_string(directory.join("asked")).unwrap()
    }

    #[tokio::test]
    async fn a_sandbox_opens_only_on_the_checkers_yes() {
        let scratch = tempfile::tempdir().unwrap();
        let directory = scratch.path();
        assert!(Gate::open(stand_in(directory), &HashMap::new())
            .await
            .is_err());
        for status in [1, 2] {
            let host = stand_in(directory);
            answer(directory, status);
            let refusal = Gate::open(host, &pod(&manifest())).await.err().unwrap();
            assert!(format!("{refusal:#}").contains("stand-in"));
        }
        let gate = Gate::open(stand_in(directory), &pod(&manifest()))
            .await
            .unwrap();
        let chains = format!("--solana {0}/solana --icp {0}/icp", directory.display());
        assert_eq!(
            asked(directory),
            format!(
                "check {OWNER} {} {chains} --max-age 300\n",
                gate.deploy.id()
            )
        );

        // A witness is asked once it has a file.
        put(directory.join("bridge"), "");
        gate.check().await.unwrap();
        assert!(asked(directory).contains(&format!("--bridge {}/bridge", directory.display())));
        assert!(!asked(directory).contains("--expchain"));
    }

    #[tokio::test]
    async fn without_an_authority_or_a_checker_nothing_opens() {
        let scratch = tempfile::tempdir().unwrap();
        let directory = scratch.path();
        for authority in [
            "",
            "11",
            &OWNER.replace('1', "g"),
            &format!("{OWNER} --help"),
        ] {
            let host = stand_in(directory);
            put(&host.authority, authority);
            assert!(Gate::open(host, &pod(&manifest())).await.is_err());
        }
        let mut host = stand_in(directory);
        host.verifier = directory.join("missing");
        assert!(Gate::open(host, &pod(&manifest())).await.is_err());
    }

    #[tokio::test]
    async fn a_witness_that_the_host_names_cannot_go_missing() {
        let scratch = tempfile::tempdir().unwrap();
        let directory = scratch.path();
        let host = stand_in(directory);
        put(directory.join("witnesses"), "expchain\n");
        assert!(Gate::open(host, &pod(&manifest())).await.is_err());
        put(directory.join("expchain"), "");
        let gate = Gate::open(stand_in(directory), &pod(&manifest()))
            .await
            .unwrap();
        assert!(asked(directory).contains("--expchain"));
        fs::remove_file(directory.join("expchain")).unwrap();
        assert!(gate.check().await.is_err());
        put(directory.join("expchain"), "");
        put(directory.join("witnesses"), "expchain\nmoon\n");
        assert!(gate.check().await.is_err());
    }

    #[tokio::test]
    async fn what_others_can_write_is_not_trusted() {
        let scratch = tempfile::tempdir().unwrap();
        let directory = scratch.path();
        let gate = Gate::open(stand_in(directory), &pod(&manifest()))
            .await
            .unwrap();
        put(directory.join("witnesses"), "bridge\n");
        put(directory.join("bridge"), "");
        for (name, safe) in [
            ("verifier", 0o700),
            ("authority", 0o600),
            ("witnesses", 0o600),
            ("solana", 0o600),
            ("icp", 0o600),
            ("bridge", 0o600),
            (".", 0o700),
        ] {
            let path = directory.join(name);
            gate.check().await.unwrap();
            for others in [0o020, 0o002] {
                mode(&path, safe | others);
                let refusal = gate.check().await.err().unwrap();
                assert!(
                    format!("{refusal:#}").contains("can be written"),
                    "{}",
                    name
                );
            }
            mode(&path, safe);
        }
    }

    #[tokio::test]
    async fn neither_a_link_nor_an_open_directory_above_is_trusted() {
        let scratch = tempfile::tempdir().unwrap();
        let directory = scratch.path();
        let statements = directory.join("statements");
        fs::create_dir(&statements).unwrap();
        mode(&statements, 0o700);
        put(statements.join("solana"), "");
        put(statements.join("icp"), "");
        let host = || Host {
            statements: statements.clone(),
            ..stand_in(directory)
        };
        let gate = Gate::open(host(), &pod(&manifest())).await.unwrap();

        mode(directory, 0o702);
        assert!(gate.check().await.is_err());
        mode(directory, 0o700);
        gate.check().await.unwrap();

        // A witness that is a link to nowhere is not taken for one that is not there.
        symlink(directory.join("nowhere"), statements.join("bridge")).unwrap();
        let refusal = gate.check().await.err().unwrap();
        assert!(format!("{refusal:#}").contains("is a link"));
        fs::remove_file(statements.join("bridge")).unwrap();

        fs::rename(statements.join("solana"), directory.join("elsewhere")).unwrap();
        symlink(directory.join("elsewhere"), statements.join("solana")).unwrap();
        let refusal = gate.check().await.err().unwrap();
        assert!(format!("{refusal:#}").contains("is a link"));
    }

    #[tokio::test]
    async fn a_container_runs_only_an_image_the_deploy_names() {
        let scratch = tempfile::tempdir().unwrap();
        let gate = Gate::open(stand_in(scratch.path()), &pod(&manifest()))
            .await
            .unwrap();
        let admit = |id, annotations| {
            let gate = &gate;
            async move { gate.admit_container("sandbox", id, &annotations).await }
        };
        assert!(admit("sandbox", container("sandbox", None)).await.is_ok());
        assert!(admit("one", container("container", Some(NGINX)))
            .await
            .is_ok());
        for refused in [
            ("one", container("container", Some(OTHER))),
            ("one", container("container", Some("nginx:latest"))),
            ("one", container("container", None)),
            // Only the sandbox's own container may go without one.
            ("one", container("sandbox", None)),
            ("sandbox", container("container", None)),
            ("sandbox", HashMap::new()),
        ] {
            assert!(admit(refused.0, refused.1).await.is_err());
        }
        answer(scratch.path(), 1);
        assert!(admit("one", container("container", Some(NGINX)))
            .await
            .is_err());
    }

    #[tokio::test]
    async fn a_sandbox_is_stopped_once_it_is_no_longer_admitted() {
        let scratch = tempfile::tempdir().unwrap();
        let directory = scratch.path();
        let gate = Arc::new(
            Gate::open(stand_in(directory), &pod(&manifest()))
                .await
                .unwrap(),
        );
        let stops = Arc::new(AtomicUsize::new(0));
        let counted = stops.clone();
        let watching = tokio::spawn(watch(gate, Duration::from_millis(5), move || {
            counted.fetch_add(1, Ordering::SeqCst);
            async { Ok(()) }
        }));
        time::sleep(Duration::from_millis(100)).await;
        assert_eq!(stops.load(Ordering::SeqCst), 0);
        answer(directory, 1);
        time::timeout(Duration::from_secs(10), async {
            while stops.load(Ordering::SeqCst) < 2 {
                time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the sandbox was not stopped");
        watching.abort();
    }

    /// The same gate against the real checker, so that what it asks is what the checker takes.
    #[tokio::test]
    #[ignore = "needs admission_verify: set YAKUZA_ADMISSION_VERIFY to its path"]
    async fn the_real_checker_admits_revokes_and_ages() {
        let scratch = tempfile::tempdir().unwrap();
        let directory = scratch.path();
        // A copy, so that it is kept as the gate asks wherever the build left it.
        let built = std::env::var_os("YAKUZA_ADMISSION_VERIFY")
            .expect("YAKUZA_ADMISSION_VERIFY is not set");
        fs::copy(built, directory.join("admission_verify")).unwrap();
        mode(directory.join("admission_verify"), 0o700);
        let host = || Host {
            verifier: directory.join("admission_verify"),
            authority: directory.join("authority"),
            witnesses: directory.join("witnesses"),
            statements: directory.to_path_buf(),
        };
        mode(directory, 0o700);
        let id = Deploy::from_manifest(&manifest()).unwrap().id().to_string();
        let grant = format!("yakuza-grant-v1 {OWNER} {id}\n");
        put(directory.join("authority"), OWNER);
        put(directory.join("solana"), &grant);
        put(directory.join("icp"), "");
        assert!(Gate::open(host(), &pod(&manifest())).await.is_err());
        put(directory.join("icp"), &grant);
        let gate = Gate::open(host(), &pod(&manifest())).await.unwrap();

        let old = std::time::SystemTime::now() - MAX_AGE - Duration::from_secs(1);
        let icp = fs::File::options()
            .write(true)
            .open(directory.join("icp"))
            .unwrap();
        icp.set_modified(old).unwrap();
        assert!(gate.check().await.is_err());
        put(directory.join("icp"), &grant);
        gate.check().await.unwrap();

        put(
            directory.join("expchain"),
            &format!("yakuza-revoke-v1 {OWNER} {id}\n"),
        );
        assert!(gate.check().await.is_err());
    }
}
