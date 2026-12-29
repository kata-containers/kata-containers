// Copyright (c) 2026 Microsoft Corporation
// Copyright (c) 2026 NVIDIA Corporation
//
// SPDX-License-Identifier: Apache-2.0
//

use std::path::{Component, Path};
use std::sync::Arc;
use std::{ffi::OsStr, os::unix::fs::PermissionsExt};

use agent::{Agent, SetSandboxHostsRequest};
use anyhow::{Context, Result};
use async_trait::async_trait;
use hypervisor::device::device_manager::DeviceManager;
use kata_sys_util::mount::{get_mount_path, get_mount_root, get_mount_type};
use kata_types::annotations::cri_containerd::{
    CONTAINER_NAME_LABEL_KEY, SANDBOX_NAMESPACE_LABEL_KEY, SANDBOX_NAME_LABEL_KEY,
};
use oci_spec::runtime as oci;
use slog::warn;
use tokio::sync::RwLock;

use super::Volume;

const ETC_HOSTS: &str = "/etc/hosts";
const GUEST_DIRECTORY_OPTION: &str = "X-kata.guest-directory";

const SANDBOX_UID_ANNOTATION: &str = "io.kubernetes.cri.sandbox-uid";
const TERMINATION_PATH_ANNOTATION: &str = "io.kubernetes.container.terminationMessagePath";

/// A bind mount whose source gets created by the agent, instead of being
/// copied from the host when there is no shared filesystem.
///
/// The mount reaches the agent without a source, so that the agent picks a
/// guest file or directory for it. The host does not send any file contents, except for
/// the lines of the pod's hosts file.
pub(crate) struct GuestFileVolume {
    mount: oci::Mount,
}

impl GuestFileVolume {
    pub(crate) async fn new(
        m: &oci::Mount,
        spec: &oci::Spec,
        agent: Arc<dyn Agent>,
        directory: bool,
    ) -> Result<Self> {
        if !directory && m.destination() == Path::new(ETC_HOSTS) {
            let source = get_mount_path(m.source());
            let content = tokio::fs::read_to_string(&source)
                .await
                .with_context(|| format!("read hosts file {source}"))?;

            let annotation = |key| {
                spec.annotations()
                    .as_ref()
                    .and_then(|annotations| annotations.get(key))
                    .cloned()
                    .unwrap_or_default()
            };
            agent
                .set_sandbox_hosts(SetSandboxHostsRequest {
                    hosts: hosts_lines(&content),
                    sandbox_name: annotation(SANDBOX_NAME_LABEL_KEY),
                    sandbox_namespace: annotation(SANDBOX_NAMESPACE_LABEL_KEY),
                })
                .await
                .context("set sandbox hosts")?;
        }

        let mut mount = m.clone();
        mount.set_typ(Some("bind".to_string()));
        mount.set_source(None);
        if directory {
            let mut options = mount.options().clone().unwrap_or_default();
            options.push(GUEST_DIRECTORY_OPTION.to_string());
            mount.set_options(Some(options));
        }

        Ok(Self { mount })
    }
}

pub(crate) fn is_guest_directory(
    m: &oci::Mount,
    spec: &oci::Spec,
    cid: &str,
    block_emptydir: bool,
) -> bool {
    let Some(source) = m.source().as_deref() else {
        return false;
    };
    if get_mount_type(m) != "bind"
        || !source.is_absolute()
        || source.components().any(|c| c == Component::ParentDir)
    {
        return false;
    }

    let image_volume = source.parent().is_some_and(|parent| {
        parent.ends_with(
            Path::new("io.containerd.grpc.v1.cri/containers")
                .join(cid)
                .join("volumes"),
        )
    });
    let kubelet_subpath = || {
        let Some(annotations) = spec.annotations().as_ref() else {
            return false;
        };
        let Some(uid) = annotations.get(SANDBOX_UID_ANNOTATION) else {
            return false;
        };
        let Some(container) = annotations.get(CONTAINER_NAME_LABEL_KEY) else {
            return false;
        };
        if [uid, container]
            .iter()
            .any(|value| Path::new(value).file_name() != Some(OsStr::new(value.as_str())))
        {
            return false;
        }
        let Some(volume) = kubelet_subpath_volume(source, uid, container) else {
            return false;
        };
        match get_mount_root(source) {
            Ok(Some(root)) => is_emptydir_mount_root(&root, uid, volume),
            Ok(None) => false,
            Err(err) => {
                warn!(sl!(), "Could not identify kubelet bind mount"; "source" => ?source, "error" => %err);
                false
            }
        }
    };

    (image_volume || (block_emptydir && kubelet_subpath()))
        && source
            .symlink_metadata()
            .is_ok_and(|metadata| metadata.is_dir())
        && std::fs::read_dir(source).is_ok_and(|mut entries| entries.next().is_none())
}

fn kubelet_subpath_volume<'a>(source: &'a Path, uid: &str, container: &str) -> Option<&'a OsStr> {
    let mut components = source.components();
    if !matches!(components.next_back(), Some(Component::Normal(index))
        if index.as_encoded_bytes().iter().all(u8::is_ascii_digit))
        || components.next_back() != Some(Component::Normal(OsStr::new(container)))
    {
        return None;
    }
    let Some(Component::Normal(volume)) = components.next_back() else {
        return None;
    };
    components
        .as_path()
        .ends_with(Path::new("pods").join(uid).join("volume-subpaths"))
        .then_some(volume)
}

fn is_emptydir_mount_root(root: &Path, uid: &str, volume: &OsStr) -> bool {
    let emptydir = Path::new("pods")
        .join(uid)
        .join("volumes/kubernetes.io~empty-dir")
        .join(volume);
    root.ancestors().any(|dir| dir.ends_with(&emptydir))
}

#[async_trait]
impl Volume for GuestFileVolume {
    fn get_volume_mount(&self) -> Result<Vec<oci::Mount>> {
        Ok(vec![self.mount.clone()])
    }

    fn get_storage(&self) -> Result<Vec<agent::Storage>> {
        Ok(vec![])
    }

    fn get_device_id(&self) -> Result<Option<String>> {
        Ok(None)
    }

    async fn cleanup(&self, _device_manager: &RwLock<DeviceManager>) -> Result<()> {
        // The agent removes the guest files; there are no host resources.
        Ok(())
    }
}

/// Convert only recognized kubelet/CRI mounts, not arbitrary binds at the
/// same destinations or arbitrary empty files.
pub(crate) fn is_guest_file_volume(
    m: &oci::Mount,
    spec: &oci::Spec,
    sid: &str,
    sandbox_files: &[&str],
) -> bool {
    if get_mount_type(m) != "bind" {
        return false;
    }

    let Some(source) = m.source().as_deref() else {
        return false;
    };
    if !source.is_absolute() || source.components().any(|c| c == Component::ParentDir) {
        return false;
    }

    let annotation = |key| {
        spec.annotations()
            .as_ref()
            .and_then(|annotations| annotations.get(key))
            .map(String::as_str)
            .filter(|value| !value.is_empty())
    };
    let path_component = |key| {
        annotation(key).filter(|value| Path::new(value).file_name() == Some(OsStr::new(value)))
    };
    let pod_uid = path_component(SANDBOX_UID_ANNOTATION);

    match m.destination().to_str() {
        Some(ETC_HOSTS) => pod_uid
            .is_some_and(|uid| source.ends_with(Path::new("pods").join(uid).join("etc-hosts"))),
        Some(destination @ ("/etc/hostname" | "/etc/resolv.conf")) => {
            let filename = &destination["/etc/".len()..];
            sandbox_files.contains(&filename)
                && source.ends_with(
                    Path::new("io.containerd.grpc.v1.cri/sandboxes")
                        .join(sid)
                        .join(filename),
                )
        }
        Some(destination)
            if destination
                == annotation(TERMINATION_PATH_ANNOTATION).unwrap_or("/dev/termination-log") =>
        {
            let (Some(uid), Some(name)) = (pod_uid, path_component(CONTAINER_NAME_LABEL_KEY))
            else {
                return false;
            };
            source.parent().is_some_and(|parent| {
                parent.ends_with(Path::new("pods").join(uid).join("containers").join(name))
            }) && source
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| {
                    name.len() == 8
                        && name
                            .bytes()
                            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
                })
                && source.symlink_metadata().is_ok_and(|metadata| {
                    metadata.is_file()
                        && metadata.len() == 0
                        && metadata.permissions().mode() & 0o7777 == 0o666
                })
        }
        _ => false,
    }
}

fn hosts_lines(content: &str) -> Vec<String> {
    content.lines().map(String::from).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn mount(destination: &str, typ: &str, source: &Path) -> oci::Mount {
        let mut m = oci::Mount::default();
        m.set_destination(PathBuf::from(destination));
        m.set_typ(Some(typ.to_string()));
        m.set_source(Some(source.to_path_buf()));
        m
    }

    #[test]
    fn test_termination_file_selection() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("pods/pod-uid/containers/app/abcdef12");
        std::fs::create_dir_all(log.parent().unwrap()).unwrap();
        std::fs::write(&log, "").unwrap();
        std::fs::set_permissions(&log, std::fs::Permissions::from_mode(0o666)).unwrap();

        let mut spec = oci::Spec::default();
        spec.set_annotations(Some(
            [
                (SANDBOX_UID_ANNOTATION.into(), "pod-uid".into()),
                (CONTAINER_NAME_LABEL_KEY.into(), "app".into()),
                (TERMINATION_PATH_ANNOTATION.into(), "/custom-log".into()),
            ]
            .into(),
        ));
        let selected = |destination: &str, source: &Path| {
            is_guest_file_volume(&mount(destination, "bind", source), &spec, "sid", &[])
        };
        assert!(selected("/custom-log", &log));
        assert!(!selected("/dev/termination-log", &log));
        let private = dir.path().join("private");
        std::fs::write(&private, "").unwrap();
        std::fs::set_permissions(&private, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert!(!selected("/data", &private));
        assert!(!selected("/custom-log", &private));
        std::fs::set_permissions(&log, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert!(!selected("/custom-log", &log));
        std::fs::set_permissions(&log, std::fs::Permissions::from_mode(0o666)).unwrap();
        std::fs::write(&log, "not empty").unwrap();
        assert!(!selected("/custom-log", &log));
    }

    #[test]
    fn test_network_file_selection() {
        let mut spec = oci::Spec::default();
        spec.set_annotations(Some(
            [(SANDBOX_UID_ANNOTATION.into(), "pod-uid".into())].into(),
        ));
        let selected = |destination: &str, source: &str, sandbox_files: &[&str]| {
            is_guest_file_volume(
                &mount(destination, "bind", Path::new(source)),
                &spec,
                "sid",
                sandbox_files,
            )
        };
        assert!(selected(
            "/etc/hosts",
            "/kubelet/pods/pod-uid/etc-hosts",
            &[]
        ));
        assert!(!selected("/etc/hosts", "/override/etc-hosts", &[]));
        assert!(!selected(
            "/etc/hosts",
            "/kubelet/pods/other-pod/etc-hosts",
            &[]
        ));
        for filename in ["hostname", "resolv.conf"] {
            let destination = format!("/etc/{filename}");
            let source = format!("/containerd/io.containerd.grpc.v1.cri/sandboxes/sid/{filename}");
            assert!(selected(&destination, &source, &[filename]));
            assert!(!selected(&destination, &source, &[]));
            assert!(!selected(
                &destination,
                &format!("/override/{filename}"),
                &[filename]
            ));
        }
    }

    #[tokio::test]
    async fn test_guest_file_volume_normalizes_bind_type() {
        let spec = oci::Spec::default();
        let agent = Arc::new(agent::kata::KataAgent::new(Default::default()));
        for typ in [None, Some("none".to_string())] {
            let mut mount = mount(
                "/etc/hostname",
                "bind",
                Path::new("/containerd/io.containerd.grpc.v1.cri/sandboxes/sid/hostname"),
            );
            mount.set_typ(typ);
            mount.set_options(Some(vec!["rbind".to_string()]));
            assert!(is_guest_file_volume(&mount, &spec, "sid", &["hostname"]));
            let volume = GuestFileVolume::new(&mount, &spec, agent.clone(), false)
                .await
                .unwrap();
            assert_eq!(volume.mount.typ().as_deref(), Some("bind"));
            assert_eq!(volume.mount.source(), &None);
            assert_eq!(volume.mount.options(), mount.options());
        }
    }

    #[test]
    fn test_hosts_lines() {
        let content = "# Kubernetes-managed hosts file.\n\
                       127.0.0.1\tlocalhost\n\
                       10.244.0.5\tpod1\n\
                       \n\
                       # Entries added by HostAliases.\n\
                       1.2.3.4\tfoo\tbar\n";

        assert_eq!(
            hosts_lines(content),
            vec![
                "# Kubernetes-managed hosts file.",
                "127.0.0.1\tlocalhost",
                "10.244.0.5\tpod1",
                "",
                "# Entries added by HostAliases.",
                "1.2.3.4\tfoo\tbar",
            ]
        );
    }

    #[tokio::test]
    async fn test_guest_directory_selection_and_mount() {
        let root = tempfile::tempdir().unwrap();
        let image_volume = root
            .path()
            .join("io.containerd.grpc.v1.cri/containers/cid/volumes/volume-id");
        let subpath = root.path().join("pods/pod-uid/volume-subpaths/cache/app/0");
        let arbitrary = root.path().join("arbitrary");
        for path in [&image_volume, &subpath, &arbitrary] {
            std::fs::create_dir_all(path).unwrap();
        }
        let mut spec = oci::Spec::default();
        spec.set_annotations(Some(
            [
                (SANDBOX_UID_ANNOTATION.into(), "pod-uid".into()),
                (CONTAINER_NAME_LABEL_KEY.into(), "app".into()),
            ]
            .into(),
        ));
        let image_mount = mount("/data", "bind", &image_volume);
        assert!(is_guest_directory(&image_mount, &spec, "cid", false));
        assert!(!is_guest_directory(&image_mount, &spec, "other-cid", false));
        assert!(!is_guest_directory(
            &mount("/cache", "bind", &subpath),
            &spec,
            "cid",
            true,
        ));
        assert!(!is_guest_directory(
            &mount("/data", "bind", &arbitrary),
            &spec,
            "cid",
            true,
        ));

        let agent = Arc::new(agent::kata::KataAgent::new(Default::default()));
        let volume = GuestFileVolume::new(&image_mount, &spec, agent, true)
            .await
            .unwrap();
        assert_eq!(volume.mount.source(), &None);
        assert_eq!(
            volume.mount.options().as_deref(),
            Some([GUEST_DIRECTORY_OPTION.to_string()].as_slice())
        );
        std::fs::write(image_volume.join("data"), "keep me").unwrap();
        assert!(!is_guest_directory(&image_mount, &spec, "cid", false));
    }

    #[test]
    fn test_kubelet_subpath_requires_emptydir_origin() {
        let source = Path::new("/var/lib/kubelet/pods/pod-uid/volume-subpaths/cache/app/0");
        let volume = kubelet_subpath_volume(source, "pod-uid", "app").unwrap();
        assert!(kubelet_subpath_volume(source, "other-uid", "app").is_none());
        assert!(is_emptydir_mount_root(
            Path::new(
                "/var/lib/kubelet/pods/pod-uid/volumes/kubernetes.io~empty-dir/cache/one/two"
            ),
            "pod-uid",
            volume,
        ));
        for root in [
            "/var/lib/kubelet/pods/pod-uid/volumes/kubernetes.io~configmap/cache/one",
            "/var/lib/kubelet/pods/pod-uid/volumes/kubernetes.io~empty-dir/other/one",
            "/var/lib/kubelet/pods/other-uid/volumes/kubernetes.io~empty-dir/cache/one",
        ] {
            assert!(!is_emptydir_mount_root(Path::new(root), "pod-uid", volume));
        }
    }
}
