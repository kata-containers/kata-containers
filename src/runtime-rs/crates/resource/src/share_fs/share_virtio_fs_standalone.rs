// Copyright (c) 2019-2022 Alibaba Cloud
// Copyright (c) 2019-2022 Ant Group
//
// SPDX-License-Identifier: Apache-2.0
//

use std::time::Duration;
use std::{collections::HashMap, path::Path, process::Stdio, sync::Arc};
use std::fs::{self, File};
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::{fs::PermissionsExt, process::CommandExt};
use std::path::PathBuf;

use anyhow::{anyhow, Context, Result};
use async_trait::async_trait;
use tokio::{
    io::{AsyncBufReadExt, BufReader},
    process::{Child, Command},
    sync::{
        mpsc::{channel, Receiver, Sender},
        watch, Mutex, RwLock,
    },
    task::JoinHandle,
    time::timeout,
};
use nix::{
    sys::socket::{bind, listen, socket, AddressFamily, Backlog, SockFlag, SockType, UnixAddr},
    unistd::{chown, Gid, Group},
};

use agent::Storage;
use hypervisor::{
    device::device_manager::DeviceManager, selinux, utils::chown_to_parent, Hypervisor,
};
use kata_types::{config::hypervisor::SharedFsInfo, rootless::is_rootless};

use super::{
    share_virtio_fs::generate_sock_path, utils::ensure_dir_exist, utils::get_host_ro_shared_path,
    virtio_fs_share_mount::VirtiofsShareMount, MountedInfo, ShareFs, ShareFsMount,
};
use crate::share_fs::{
    kata_guest_share_dir,
    share_virtio_fs::{
        prepare_virtiofs, FS_TYPE_VIRTIO_FS, KATA_VIRTIO_FS_DEV_TYPE, MOUNT_GUEST_TAG,
    },
    VIRTIO_FS,
};

const VIRTIOFSD_STOP_TIMEOUT: Duration = Duration::from_secs(5);
const VIRTIOFSD_START_TIMEOUT: Duration = Duration::from_secs(10);
const VIRTIOFSD_READY_MESSAGE: &str = "Waiting for vhost-user socket connection";

struct VirtiofsSocket(PathBuf);

impl Drop for VirtiofsSocket {
    fn drop(&mut self) {
        if let Err(err) = fs::remove_file(&self.0) {
            if err.kind() != std::io::ErrorKind::NotFound {
                warn!(sl!(), "remove virtiofsd socket {:?}: {err}", self.0);
            }
        }
    }
}

fn bind_virtiofsd_socket(
    path: &Path,
    rootless: bool,
    socket_group: Option<Gid>,
) -> Result<(OwnedFd, VirtiofsSocket)> {
    let listener = socket(
        AddressFamily::Unix,
        SockType::Stream,
        SockFlag::SOCK_CLOEXEC,
        None,
    )
    .context("create virtiofsd socket")?;

    let bind_path = |path: &Path| -> Result<()> {
        let address = UnixAddr::new(path).context("create virtiofsd socket address")?;
        bind(listener.as_raw_fd(), &address).context("bind Unix socket")
    };

    if rootless {
        // Keep the real socket at the VMM's existing path, while fitting
        // the bind address in sun_path without changing the shim's cwd.
        let dir = File::open(path.parent().context("virtiofsd socket parent")?)
            .context("open virtiofsd socket directory")?;
        let short_path = Path::new("/proc/self/fd")
            .join(dir.as_raw_fd().to_string())
            .join(path.file_name().context("virtiofsd socket filename")?);
        bind_path(&short_path)
    } else {
        bind_path(path)
    }
    .with_context(|| format!("bind virtiofsd listener {path:?}"))?;

    let socket = VirtiofsSocket(path.to_path_buf());
    let mode = if let Some(group) = socket_group {
        chown(path, None, Some(group)).context("set virtiofsd socket group")?;
        0o770 // Allow access by the owner and owning group.
    } else {
        0o700 // Allow access by the owner only.
    };

    if rootless {
        chown_to_parent(path).context("chown virtiofsd socket")?;
    }

    fs::set_permissions(path, fs::Permissions::from_mode(mode))
        .context("set virtiofsd socket permissions")?;

    Ok((listener, socket))
}

fn take_socket_group(args: &mut Vec<String>) -> Result<Option<Gid>> {
    let mut matches = args
        .iter()
        .enumerate()
        .filter(|(_, arg)| arg.as_str() == "--socket-group" || arg.starts_with("--socket-group="));
    let Some((index, _)) = matches.next() else {
        return Ok(None);
    };

    if matches.next().is_some() {
        return Err(anyhow!("virtiofsd --socket-group specified more than once"));
    }

    let option = args.remove(index);
    let name = match option.strip_prefix("--socket-group=") {
        Some(name) => name.to_owned(),
        None if args.get(index).is_some_and(|arg| !arg.starts_with('-')) => args.remove(index),
        None => return Err(anyhow!("missing virtiofsd socket group name")),
    };

    let group = Group::from_name(&name)
        .context("resolve virtiofsd socket group")?
        .ok_or_else(|| anyhow!("unknown virtiofsd socket group {name:?}"))?;

    Ok(Some(group.gid))
}

#[derive(Debug, Clone)]
pub struct ShareVirtioFsStandaloneConfig {
    id: String,

    // virtio_fs_daemon is the virtio-fs vhost-user daemon path
    pub virtio_fs_daemon: String,
    // virtio_fs_use_listener_fd mode for fd listener
    virtio_fs_use_listener_fd: bool,
    // virtio_fs_cache cache mode for fs version cache
    pub virtio_fs_cache: String,
    // virtio_fs_extra_args passes options to virtiofsd daemon
    pub virtio_fs_extra_args: Vec<String>,
}

#[derive(Default, Debug)]
struct ShareVirtioFsStandaloneInner {
    stop_tx: Option<watch::Sender<bool>>,
    watcher: Option<JoinHandle<Result<()>>>,
}

impl ShareVirtioFsStandaloneInner {
    fn spawn_virtiofsd(
        &mut self,
        cmd: &mut Command,
        readiness: Option<Sender<Result<()>>>,
        socket: Option<VirtiofsSocket>,
    ) -> Result<()> {
        let child = cmd.spawn().context("spawn virtiofsd")?;

        let (stop_tx, stop_rx) = watch::channel(false);
        self.watcher = Some(tokio::spawn(run_virtiofsd(
            child, readiness, stop_rx, socket,
        )));
        self.stop_tx = Some(stop_tx);

        Ok(())
    }
}

pub(crate) struct ShareVirtioFsStandalone {
    inner: Arc<RwLock<ShareVirtioFsStandaloneInner>>,
    config: ShareVirtioFsStandaloneConfig,
    share_fs_mount: Arc<dyn ShareFsMount>,
    mounted_info_set: Arc<Mutex<HashMap<String, MountedInfo>>>,
}

impl ShareVirtioFsStandalone {
    pub(crate) fn new(id: &str, config: &SharedFsInfo) -> Result<Self> {
        Ok(Self {
            inner: Arc::new(RwLock::new(ShareVirtioFsStandaloneInner::default())),
            config: ShareVirtioFsStandaloneConfig {
                id: id.to_string(),
                virtio_fs_daemon: config.virtio_fs_daemon.clone(),
                virtio_fs_use_listener_fd: config.virtio_fs_use_listener_fd,
                virtio_fs_cache: config.virtio_fs_cache.clone(),
                virtio_fs_extra_args: config.virtio_fs_extra_args.clone(),
            },
            share_fs_mount: Arc::new(VirtiofsShareMount::new(id)),
            mounted_info_set: Arc::new(Mutex::new(HashMap::new())),
        })
    }

    fn virtiofsd_args(&self, disable_guest_selinux: bool) -> Result<Vec<String>> {
        let source_path = get_host_ro_shared_path(&self.config.id);
        ensure_dir_exist(&source_path)?;
        let shared_dir = source_path
            .to_str()
            .ok_or_else(|| anyhow!("convert source path {:?} to str failed", source_path))?;

        let mut args: Vec<String> = vec![
            String::from("--shared-dir"),
            String::from(shared_dir),
            String::from("--cache"),
            self.config.virtio_fs_cache.clone(),
        ];

        if !self.config.virtio_fs_extra_args.is_empty() {
            let mut extra_args: Vec<String> = self.config.virtio_fs_extra_args.clone();
            args.append(&mut extra_args);
        }

        if !disable_guest_selinux {
            args.push(String::from("--xattr"));
        }

        Ok(args)
    }

    async fn setup_virtiofsd(&self, h: &dyn Hypervisor) -> Result<()> {
        let sock_path = generate_sock_path(&h.get_jailer_root().await?);
        let hypervisor_config = h.hypervisor_config().await;
        let args = self
            .virtiofsd_args(hypervisor_config.disable_guest_selinux)
            .context("virtiofsd args")?;

        let mut cmd = Command::new(&self.config.virtio_fs_daemon);
        cmd.stderr(Stdio::piped());

        let mut inner = self.inner.write().await;
        if inner.watcher.is_some() {
            return Err(anyhow!("virtiofsd already initialized"));
        }

        let rootless = is_rootless();
        let label = hypervisor_config.effective_selinux_label();
        if self.config.virtio_fs_use_listener_fd {
            if label.is_none() && !selinux::is_selinux_enabled() {
                return Self::start_with_listener_fd(
                    &mut inner, &mut cmd, &sock_path, rootless, args,
                );
            }
            info!(
                sl!(),
                "using daemon-side virtiofsd socket creation for SELinux"
            );
        }

        let socket_path = if rootless {
            // In rootless mode, we use relative socket paths instead of absolute paths
            // because the absolute path with rootless prefix can exceed the unix socket path length limit (typically 108 bytes)
            // By using a relative path and changing the working directory, we can keep the socket path short
            let sock_file = Path::new(sock_path.as_str())
                .file_name()
                .ok_or_else(|| anyhow!("failed to get file name of {:?}", sock_path))?;

            cmd.current_dir(
                Path::new(&sock_path)
                    .parent()
                    .context("virtiofsd socket parent")?,
            );

            sock_file.to_string_lossy().to_string()
        } else {
            sock_path.clone()
        };

        cmd.args(["--socket-path", &socket_path]).args(args);
        selinux::apply_exec_label(&mut cmd, label, "virtiofsd")?;

        let (tx, mut rx): (Sender<Result<()>>, Receiver<Result<()>>) = channel(1);
        inner.spawn_virtiofsd(&mut cmd, Some(tx), None)?;
        drop(inner);

        if rootless {
            // wait for the socket to be created
            for _ in 0..10 {
                if Path::new(&sock_path).exists() {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            }
            if let Err(err) = chown_to_parent(&sock_path) {
                if let Err(stop_err) = self.shutdown_virtiofsd().await {
                    warn!(
                        sl!(),
                        "failed to stop virtiofsd after socket error: {stop_err:#}"
                    );
                }
                return Err(err).context("chown virtiofsd socket");
            }
        }

        let err = match timeout(VIRTIOFSD_START_TIMEOUT, rx.recv()).await {
            Ok(Some(Ok(()))) => return Ok(()),
            Ok(Some(Err(err))) => err,
            Ok(None) => anyhow!("virtiofsd exited before reporting readiness for {sock_path}"),
            Err(_) => anyhow!(
                "virtiofsd {} did not report {VIRTIOFSD_READY_MESSAGE:?} for {sock_path} within {:?}",
                self.config.virtio_fs_daemon,
                VIRTIOFSD_START_TIMEOUT,
            ),
        };

        if let Err(stop_err) = self.shutdown_virtiofsd().await {
            warn!(
                sl!(),
                "failed to stop virtiofsd after startup error: {stop_err:#}"
            );
        }
        Err(err)
    }

    // Like libvirt, the shim creates the listener and passes its FD to virtiofsd.
    // https://github.com/libvirt/libvirt/blob/29d1a2a5c379a1b122f0f293e43e6a61f302fe92/src/qemu/qemu_virtiofs.c#L68-L117
    fn start_with_listener_fd(
        inner: &mut ShareVirtioFsStandaloneInner,
        cmd: &mut Command,
        sock_path: &str,
        rootless: bool,
        mut args: Vec<String>,
    ) -> Result<()> {
        let path = Path::new(sock_path);
        if rootless {
            cmd.current_dir(path.parent().context("virtiofsd socket parent")?);
        }

        // In FD mode virtiofsd cannot apply --socket-group itself.
        let socket_group = take_socket_group(&mut args)?;
        let (listener, socket) = bind_virtiofsd_socket(path, rootless, socket_group)?;
        // UnixListener::bind also listens. Set pathname permissions
        // before the kernel can queue incoming connections.
        listen(&listener, Backlog::MAXALLOWABLE).context("listen on virtiofsd socket")?;

        let fd = listener.as_raw_fd();
        cmd.args(["--fd", &fd.to_string()]).args(args);
        // The listener stays open until spawn returns. Clear CLOEXEC in the
        // child only so concurrent spawns cannot inherit it.
        unsafe {
            cmd.as_std_mut().pre_exec(move || {
                if libc::fcntl(fd, libc::F_SETFD, 0) == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }

        inner.spawn_virtiofsd(cmd, None, Some(socket))
    }

    async fn shutdown_virtiofsd(&self) -> Result<()> {
        let mut inner = self.inner.write().await;

        if let Some(stop_tx) = inner.stop_tx.as_ref() {
            let _ = stop_tx.send(true);
        }
        if let Some(watcher) = inner.watcher.as_mut() {
            timeout(VIRTIOFSD_STOP_TIMEOUT, watcher)
                .await
                .context("timed out waiting for virtiofsd to exit")?
                .context("virtiofsd watcher failed")??;
        }
        inner.stop_tx = None;
        inner.watcher = None;

        Ok(())
    }
}

async fn run_virtiofsd(
    mut child: Child,
    tx: Option<Sender<Result<()>>>,
    mut stop_rx: watch::Receiver<bool>,
    // In FD mode, keep the shim-owned pathname guard alive until the watcher
    // exits. Dropping the guard removes the socket file.
    _socket: Option<VirtiofsSocket>,
) -> Result<()> {
    let stderr = child.stderr.take().context("capture virtiofsd stderr")?;
    let reader = tokio::spawn(async move {
        let mut lines = BufReader::new(stderr).lines();
        while let Some(buffer) = lines.next_line().await.context("read next line")? {
            let trim_buffer = buffer.trim_end();
            if !trim_buffer.is_empty() {
                info!(sl!(), "source: virtiofsd {}", trim_buffer);
            }
            if let Some(tx) = &tx {
                if buffer.contains(VIRTIOFSD_READY_MESSAGE) {
                    let _ = tx.try_send(Ok(()));
                }
            }
        }
        Ok::<(), anyhow::Error>(())
    });

    let status = tokio::select! {
        status = child.wait() => status.context("wait for virtiofsd").map(|_| ()),
        _ = async {
            while !*stop_rx.borrow_and_update() {
                if stop_rx.changed().await.is_err() {
                    break;
                }
            }
        } => child.kill().await.context("kill virtiofsd"),
    };
    reader.abort();
    status
}

#[async_trait]
impl ShareFs for ShareVirtioFsStandalone {
    fn get_share_fs_mount(&self) -> Arc<dyn ShareFsMount> {
        self.share_fs_mount.clone()
    }

    async fn setup_device_before_start_vm(
        &self,
        h: &dyn Hypervisor,
        d: &RwLock<DeviceManager>,
    ) -> Result<()> {
        prepare_virtiofs(d, VIRTIO_FS, &self.config.id, &h.get_jailer_root().await?)
            .await
            .context("prepare virtiofs")?;
        self.setup_virtiofsd(h).await.context("setup virtiofsd")?;

        Ok(())
    }

    async fn setup_device_after_start_vm(
        &self,
        _h: &dyn Hypervisor,
        _d: &RwLock<DeviceManager>,
    ) -> Result<()> {
        Ok(())
    }

    async fn get_storages(&self) -> Result<Vec<Storage>> {
        let mut storages: Vec<Storage> = Vec::new();

        let shared_volume: Storage = Storage {
            driver: String::from(KATA_VIRTIO_FS_DEV_TYPE),
            driver_options: Vec::new(),
            source: String::from(MOUNT_GUEST_TAG),
            fs_type: String::from(FS_TYPE_VIRTIO_FS),
            fs_group: None,
            options: vec![String::from("nodev")],
            mount_point: kata_guest_share_dir(),
            shared: false,
        };

        storages.push(shared_volume);
        Ok(storages)
    }

    fn mounted_info_set(&self) -> Arc<Mutex<HashMap<String, MountedInfo>>> {
        self.mounted_info_set.clone()
    }

    async fn stop(&self) -> Result<()> {
        self.shutdown_virtiofsd()
            .await
            .context("failed to stop virtiofsd daemon")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::sync::oneshot;

    #[test]
    fn binds_and_cleans_up_long_rootless_socket_path() {
        use nix::sys::socket::{getsockopt, sockopt::AcceptConn};
        use std::os::unix::fs::FileTypeExt;
        let dir = tempfile::tempdir().unwrap();
        let parent = dir.path().join("x".repeat(110));
        fs::create_dir(&parent).unwrap();
        let path = parent.join("virtiofsd.sock");
        let (listener, socket) = bind_virtiofsd_socket(&path, true, None).unwrap();
        let metadata = fs::metadata(&path).unwrap();
        assert!(metadata.file_type().is_socket());
        assert!(!getsockopt(&listener, AcceptConn).unwrap());
        assert_eq!(metadata.permissions().mode() & 0o777, 0o700);
        listen(&listener, Backlog::MAXALLOWABLE).unwrap();
        assert!(getsockopt(&listener, AcceptConn).unwrap());
        drop(listener);
        drop(socket);
        assert!(!path.exists());
    }

    #[tokio::test]
    async fn shutdown_waits_for_virtiofsd_and_can_repeat() {
        let share = ShareVirtioFsStandalone::new("test", &SharedFsInfo::default()).unwrap();
        let child = Command::new("sleep")
            .arg("30")
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let (stop_tx, stop_rx) = watch::channel(false);
        let watcher = tokio::spawn(run_virtiofsd(child, None, stop_rx, None));
        {
            let mut inner = share.inner.write().await;
            inner.stop_tx = Some(stop_tx);
            inner.watcher = Some(watcher);
        }

        share.shutdown_virtiofsd().await.unwrap();
        let inner = share.inner.read().await;
        assert!(inner.stop_tx.is_none());
        assert!(inner.watcher.is_none());
        drop(inner);
        share.shutdown_virtiofsd().await.unwrap();
    }

    #[tokio::test]
    async fn shutdown_keeps_watcher_after_cancellation() {
        let share = ShareVirtioFsStandalone::new("test", &SharedFsInfo::default()).unwrap();
        let (tx, rx) = oneshot::channel::<()>();
        share.inner.write().await.watcher = Some(tokio::spawn(async move {
            rx.await.context("wait for test release")?;
            Ok(())
        }));

        assert!(
            timeout(Duration::from_millis(10), share.shutdown_virtiofsd())
                .await
                .is_err()
        );
        assert!(share.inner.read().await.watcher.is_some());
        tx.send(()).unwrap();
        share.shutdown_virtiofsd().await.unwrap();
        assert!(share.inner.read().await.watcher.is_none());
    }
}
