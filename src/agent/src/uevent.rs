// Copyright (c) 2019 Ant Financial
//
// SPDX-License-Identifier: Apache-2.0
//

use crate::device::online_device;
use crate::linux_abi::*;
use crate::sandbox::Sandbox;
use crate::AGENT_CONFIG;
use slog::Logger;

use anyhow::{anyhow, Result};
use netlink_sys::{protocols, AsyncSocket, AsyncSocketExt, Socket, SocketAddr, TokioSocket};
use std::fmt::Debug;
use std::io;
use std::os::unix::io::FromRawFd;
use std::path::Path;
use std::sync::Arc;
use tokio::select;
use tokio::sync::watch::Receiver;
use tokio::sync::{mpsc, oneshot, Mutex};
use tracing::instrument;

// Convenience function to obtain the scope logger.
fn sl() -> slog::Logger {
    slog_scope::logger().new(o!("subsystem" => "uevent"))
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Uevent {
    pub action: String,
    pub devpath: String,
    pub devname: String,
    pub subsystem: String,
    seqnum: String,
    pub interface: String,
}

pub trait UeventMatcher: Sync + Send + Debug + 'static {
    fn is_match(&self, uev: &Uevent) -> bool;
}

impl Uevent {
    fn new(message: &str) -> Self {
        let mut msg_iter = message.split('\0');
        let mut event = Uevent::default();

        msg_iter.next(); // skip the first value
        for arg in msg_iter {
            let key_val: Vec<&str> = arg.splitn(2, '=').collect();
            if key_val.len() == 2 {
                match key_val[0] {
                    U_EVENT_ACTION => event.action = String::from(key_val[1]),
                    U_EVENT_DEV_NAME => event.devname = String::from(key_val[1]),
                    U_EVENT_SUB_SYSTEM => event.subsystem = String::from(key_val[1]),
                    U_EVENT_DEV_PATH => event.devpath = String::from(key_val[1]),
                    U_EVENT_SEQ_NUM => event.seqnum = String::from(key_val[1]),
                    U_EVENT_INTERFACE => event.interface = String::from(key_val[1]),
                    _ => (),
                }
            }
        }

        event
    }

    #[instrument]
    async fn process_add(&self, logger: &Logger, sandbox: &Arc<Mutex<Sandbox>>) {
        // Special case for memory hot-adds first
        let online_path = format!("{}/{}/online", SYSFS_DIR, self.devpath);
        if online_path.starts_with(SYSFS_MEMORY_ONLINE_PATH) {
            let _ = online_device(online_path.as_ref()).map_err(|e| {
                error!(
                    *logger,
                    "failed to online device";
                    "device" => &self.devpath,
                    "error" => format!("{}", e),
                )
            });
            return;
        }

        let mut sb = sandbox.lock().await;

        // Record the event by sysfs path
        sb.uevent_map.insert(self.devpath.clone(), self.clone());

        // Notify watchers that are interested in the udev event.
        sb.uevent_watchers.iter_mut().for_each(move |watch| {
            if let Some((matcher, _)) = watch {
                if matcher.is_match(self) {
                    let (_, sender) = watch.take().unwrap();
                    let _ = sender.send(self.clone());
                }
            }
        })
    }

    #[instrument]
    async fn process_remove(&self, logger: &Logger, sandbox: &Arc<Mutex<Sandbox>>) {
        let mut sb = sandbox.lock().await;
        sb.uevent_map.remove(&self.devpath);
    }

    #[instrument]
    async fn process(&self, logger: &Logger, sandbox: &Arc<Mutex<Sandbox>>) {
        if self.action == U_EVENT_ACTION_ADD {
            return self.process_add(logger, sandbox).await;
        } else if self.action == U_EVENT_ACTION_REMOVE {
            return self.process_remove(logger, sandbox).await;
        }
        debug!(*logger, "ignoring event"; "uevent" => format!("{:?}", self));
    }
}

#[instrument]
pub async fn wait_for_uevent(
    sandbox: &Arc<Mutex<Sandbox>>,
    matcher: impl UeventMatcher,
) -> Result<Uevent> {
    let logprefix = format!("Waiting for {:?}", matcher);

    info!(sl(), "{}", logprefix);

    // hotplug_timeout covers the whole lookup, the catching up included.
    let hotplug_timeout = AGENT_CONFIG.hotplug_timeout;
    let deadline = tokio::time::Instant::now() + hotplug_timeout;

    // uevent_map is only as current as the listener task. Let the listener
    // catch up first, so that a device which is already gone cannot match.
    sync_uevents(sandbox, deadline).await?;

    let mut sb = sandbox.lock().await;
    for uev in sb.uevent_map.values() {
        if matcher.is_match(uev) {
            info!(sl(), "{}: found {:?} in uevent map", logprefix, &uev);
            return Ok(uev.clone());
        }
    }

    // If device is not found in the device map, hotplug event has not
    // been received yet, create and add channel to the watchers map.
    // The key of the watchers map is the device we are interested in.
    // Note this is done inside the lock, not to miss any events from the
    // global udev listener.
    let (tx, mut rx) = tokio::sync::oneshot::channel::<Uevent>();
    let idx = sb.uevent_watchers.len();
    sb.uevent_watchers.push(Some((Box::new(matcher), tx)));
    // Request deadlines can drop this future while it is waiting for the device.
    let _watcher_guard = scopeguard::guard((sandbox.clone(), idx), |(sandbox, idx)| {
        tokio::spawn(async move {
            let mut sb = sandbox.lock().await;
            if let Some(watcher) = sb.uevent_watchers.get_mut(idx) {
                watcher.take();
            }
        });
    });
    drop(sb); // unlock

    info!(sl(), "{}: waiting on channel", logprefix);

    let uev = match tokio::time::timeout_at(deadline, &mut rx).await {
        Ok(v) => v?,
        Err(_) => {
            let mut sb = sandbox.lock().await;
            if let Some((matcher, _)) = sb.uevent_watchers[idx].take() {
                return Err(anyhow!(
                    "Timeout after {:?} waiting for uevent {:?}",
                    hotplug_timeout,
                    matcher
                ));
            }
            drop(sb);

            // Delivery won the sandbox lock while timeout cleanup was waiting.
            rx.await?
        }
    };

    info!(sl(), "{}: found {:?} on channel", logprefix, &uev);
    Ok(uev)
}

#[instrument]
pub async fn watch_uevents(
    sandbox: Arc<Mutex<Sandbox>>,
    mut shutdown: Receiver<bool>,
) -> Result<()> {
    let sref = sandbox.clone();
    let s = sref.lock().await;
    let logger = s.logger.new(o!("subsystem" => "uevent"));

    // Unlock the sandbox to allow a successful shutdown
    drop(s);

    info!(logger, "starting uevents handler");

    let mut socket;

    unsafe {
        let fd = libc::socket(
            libc::AF_NETLINK,
            libc::SOCK_DGRAM | libc::SOCK_CLOEXEC,
            protocols::NETLINK_KOBJECT_UEVENT as libc::c_int,
        );
        socket = TokioSocket::from_raw_fd(fd);
    }

    socket.socket_mut().bind(&SocketAddr::new(0, 1))?;

    let (sync_tx, mut sync_rx) = mpsc::unbounded_channel();
    sandbox.lock().await.uevent_sync_tx = Some(sync_tx);

    loop {
        select! {
            _ = shutdown.changed() => {
                info!(logger, "got shutdown request");
                break;
            }
            Some(done) = sync_rx.recv() => {
                // Dropping `done` instead tells the waiter that the map is not current.
                if drain_uevents(&logger, &sandbox, socket.socket_ref(), &shutdown, false).await {
                    let _ = done.send(());
                }
            }
            result = socket.recv_from_full() => {
                match result {
                    Err(e) => {
                        error!(logger, "failed to receive uevent"; "error" => format!("{}", e));
                        if is_overflow(&e) {
                            drain_uevents(&logger, &sandbox, socket.socket_ref(), &shutdown, true).await;
                        }
                    }
                    Ok((buf, addr)) => handle_message(&logger, &sandbox, buf, addr).await,
                }
            }
        }
    }

    Ok(())
}

async fn handle_message(
    logger: &Logger,
    sandbox: &Arc<Mutex<Sandbox>>,
    buf: Vec<u8>,
    addr: SocketAddr,
) {
    if addr.port_number() != 0 {
        // not our netlink message
        let err_msg = format!("{:?}", nix::Error::EBADMSG);
        error!(logger, "receive uevent message failed"; "error" => err_msg);
        return;
    }

    match String::from_utf8(buf) {
        Err(e) => {
            error!(logger, "failed to convert bytes to text"; "error" => format!("{}", e))
        }
        Ok(text) => {
            let event = Uevent::new(&text);
            info!(logger, "got uevent message"; "event" => format!("{:?}", event));
            event.process(logger, sandbox).await;
        }
    }
}

/// The kernel reports ENOBUFS once after it had to drop uevents because the
/// socket buffer was full.
fn is_overflow(e: &io::Error) -> bool {
    e.raw_os_error() == Some(libc::ENOBUFS)
}

/// Applies the uevents that are already queued on the socket, without waiting
/// for the listener task to be woken up for them. Returns whether the socket
/// was read until it was empty.
///
/// After an overflow a "remove" may be missing, and its entry would never
/// leave uevent_map. The uevents queued before the overflow are still read
/// after the error, so the stale entries are only removed once the socket is
/// empty.
async fn drain_uevents(
    logger: &Logger,
    sandbox: &Arc<Mutex<Sandbox>>,
    socket: &Socket,
    shutdown: &Receiver<bool>,
    mut overflowed: bool,
) -> bool {
    let drained = loop {
        if shutdown.has_changed().unwrap_or(true) {
            break false;
        }

        match socket.recv_from_full() {
            Ok((buf, addr)) => handle_message(logger, sandbox, buf, addr).await,
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => break true,
            Err(e) => {
                error!(logger, "failed to receive uevent"; "error" => format!("{}", e));
                if !is_overflow(&e) {
                    break false;
                }
                overflowed = true;
            }
        }
    };

    if overflowed {
        prune_uevent_map(logger, sandbox).await;
    }
    drained
}

/// Asks the uevent listener to apply every uevent the kernel has already sent,
/// and waits until it has done so.
async fn sync_uevents(sandbox: &Arc<Mutex<Sandbox>>, deadline: tokio::time::Instant) -> Result<()> {
    // Nothing fills uevent_map before the listener has started.
    let listener = sandbox.lock().await.uevent_sync_tx.clone();
    let Some(listener) = listener else {
        return Ok(());
    };

    let (done_tx, done_rx) = oneshot::channel();
    listener
        .send(done_tx)
        .map_err(|_| anyhow!("uevent listener has stopped"))?;

    tokio::time::timeout_at(deadline, done_rx)
        .await
        .map_err(|_| {
            anyhow!(
                "Timeout after {:?} waiting for the uevent listener",
                AGENT_CONFIG.hotplug_timeout
            )
        })?
        .map_err(|_| anyhow!("uevent listener did not apply the pending uevents"))
}

/// Removes the uevents of devices that are no longer present in sysfs.
async fn prune_uevent_map(logger: &Logger, sandbox: &Arc<Mutex<Sandbox>>) {
    let mut sb = sandbox.lock().await;
    let before = sb.uevent_map.len();
    sb.uevent_map
        .retain(|devpath, _| Path::new(&format!("{}{}", SYSFS_DIR, devpath)).exists());
    warn!(logger, "uevents were lost"; "stale-uevents-removed" => before - sb.uevent_map.len());
}

// Used in the device module unit tests
#[cfg(test)]
pub(crate) fn spawn_test_watcher(sandbox: Arc<Mutex<Sandbox>>, uev: Uevent) {
    tokio::spawn(async move {
        loop {
            let mut sb = sandbox.lock().await;
            let uev = uev.clone();
            sb.uevent_watchers.iter_mut().for_each(move |watch| {
                if let Some((matcher, _)) = watch {
                    if matcher.is_match(&uev) {
                        let (_, sender) = watch.take().unwrap();
                        let _ = sender.send(uev.clone());
                    }
                }
            });

            drop(sb); // unlock
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug, Clone, Copy)]
    struct AlwaysMatch();

    impl UeventMatcher for AlwaysMatch {
        fn is_match(&self, _: &Uevent) -> bool {
            true
        }
    }

    #[tokio::test]
    async fn test_timeout_cleanup_after_event_delivery() {
        let logger = slog::Logger::root(slog::Discard, o!());
        let sandbox = Arc::new(Mutex::new(Sandbox::new(&logger).unwrap()));
        let waiting_sandbox = Arc::clone(&sandbox);
        let waiter =
            tokio::spawn(async move { wait_for_uevent(&waiting_sandbox, AlwaysMatch()).await });

        let mut sb = tokio::time::timeout(std::time::Duration::from_secs(1), async {
            loop {
                let sb = sandbox.lock().await;
                if !sb.uevent_watchers.is_empty() {
                    break sb;
                }
                drop(sb);
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("waiter did not register");

        // Keep timeout cleanup waiting for the lock, then simulate process_add's delivery.
        tokio::time::sleep(AGENT_CONFIG.hotplug_timeout + std::time::Duration::from_millis(50))
            .await;
        let event = Uevent {
            action: U_EVENT_ACTION_ADD.to_string(),
            devpath: "/test/timeout-race".to_string(),
            ..Default::default()
        };
        let (_, sender) = sb.uevent_watchers[0].take().unwrap();
        let _ = sender.send(event.clone());
        drop(sb);

        let received = tokio::time::timeout(std::time::Duration::from_secs(1), waiter)
            .await
            .expect("waiter did not finish")
            .expect("waiter panicked")
            .expect("delivered event was lost");
        assert_eq!(received, event);
        assert!(sandbox.lock().await.uevent_watchers[0].is_none());
    }

    #[tokio::test]
    async fn test_timeout_cleans_watcher_and_allows_retry() {
        let logger = slog::Logger::root(slog::Discard, o!());
        let sandbox = Arc::new(Mutex::new(Sandbox::new(&logger).unwrap()));

        let err = wait_for_uevent(&sandbox, AlwaysMatch()).await.unwrap_err();
        assert!(err.to_string().contains("waiting for uevent AlwaysMatch"));
        assert!(err.to_string().starts_with("Timeout after "));
        {
            let sb = sandbox.lock().await;
            assert!(sb.uevent_watchers[0].is_none());
        }

        let event = Uevent {
            action: U_EVENT_ACTION_ADD.to_string(),
            devpath: "/test/late-add".to_string(),
            ..Default::default()
        };
        event.process_add(&logger, &sandbox).await;
        assert_eq!(
            wait_for_uevent(&sandbox, AlwaysMatch()).await.unwrap(),
            event
        );
        assert_eq!(sandbox.lock().await.uevent_watchers.len(), 1);
    }

    #[tokio::test]
    async fn test_cancelled_waiter_cleanup_after_event_delivery() {
        let logger = slog::Logger::root(slog::Discard, o!());
        let sandbox = Arc::new(Mutex::new(Sandbox::new(&logger).unwrap()));
        let mut wait = Box::pin(wait_for_uevent(&sandbox, AlwaysMatch()));
        assert!(futures::poll!(wait.as_mut()).is_pending());

        let event = Uevent {
            action: U_EVENT_ACTION_ADD.to_string(),
            devpath: "/test/late-add".to_string(),
            ..Default::default()
        };
        // Hold the lock so delivery consumes the watcher before cancellation cleanup.
        let mut sb = sandbox.lock().await;
        drop(wait);
        let (_, sender) = sb.uevent_watchers[0].take().unwrap();
        assert_eq!(sender.send(event.clone()).unwrap_err(), event);
        drop(sb);

        tokio::time::timeout(std::time::Duration::from_secs(1), async {
            loop {
                if Arc::strong_count(&sandbox) == 1 {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("cancellation cleanup did not finish");
        assert!(sandbox.lock().await.uevent_watchers[0].is_none());

        event.process_add(&logger, &sandbox).await;
        assert_eq!(
            wait_for_uevent(&sandbox, AlwaysMatch()).await.unwrap(),
            event
        );
        assert_eq!(sandbox.lock().await.uevent_watchers.len(), 1);
    }

    #[tokio::test]
    async fn test_wait_for_uevent() {
        let uev = Uevent {
            action: crate::linux_abi::U_EVENT_ACTION_ADD.to_string(),
            subsystem: "test".to_string(),
            devpath: "/test/sysfs/path".to_string(),
            devname: "testdevname".to_string(),
            ..Default::default()
        };

        let matcher = AlwaysMatch();

        let logger = slog::Logger::root(slog::Discard, o!());
        let sandbox = Arc::new(Mutex::new(Sandbox::new(&logger).unwrap()));

        let mut sb = sandbox.lock().await;
        sb.uevent_map.insert(uev.devpath.clone(), uev.clone());
        drop(sb); // unlock

        let uev2 = wait_for_uevent(&sandbox, matcher).await;
        assert!(uev2.is_ok());
        assert_eq!(uev2.unwrap(), uev);

        let mut sb = sandbox.lock().await;
        sb.uevent_map.remove(&uev.devpath).unwrap();
        drop(sb); // unlock

        spawn_test_watcher(sandbox.clone(), uev.clone());

        let uev2 = wait_for_uevent(&sandbox, matcher).await;
        assert!(uev2.is_ok());
        assert_eq!(uev2.unwrap(), uev);
    }

    #[tokio::test]
    async fn test_wait_for_uevent_cancelled() {
        let logger = slog::Logger::root(slog::Discard, o!());
        let sandbox = Arc::new(Mutex::new(Sandbox::new(&logger).unwrap()));

        assert!(tokio::time::timeout(
            std::time::Duration::from_millis(10),
            wait_for_uevent(&sandbox, AlwaysMatch())
        )
        .await
        .is_err());
        tokio::time::timeout(std::time::Duration::from_secs(1), async {
            loop {
                if sandbox.lock().await.uevent_watchers[0].is_none() {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();

        let uev = Uevent {
            action: U_EVENT_ACTION_ADD.to_string(),
            devpath: "/test/cancelled".to_string(),
            ..Default::default()
        };
        uev.process(&logger, &sandbox).await;
        assert!(sandbox.lock().await.uevent_watchers[0].is_none());
        assert_eq!(wait_for_uevent(&sandbox, AlwaysMatch()).await.unwrap(), uev);
    }

    #[tokio::test]
    async fn test_wait_for_uevent_channel_closed() {
        let logger = slog::Logger::root(slog::Discard, o!());
        let sandbox = Arc::new(Mutex::new(Sandbox::new(&logger).unwrap()));
        let mut wait = Box::pin(wait_for_uevent(&sandbox, AlwaysMatch()));
        assert!(futures::poll!(wait.as_mut()).is_pending());

        sandbox.lock().await.uevent_watchers.clear();
        assert!(wait.await.is_err());
    }

    fn add_uevent(devpath: &str) -> Uevent {
        Uevent {
            action: U_EVENT_ACTION_ADD.to_string(),
            devpath: devpath.to_string(),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn test_wait_for_uevent_skips_removed_device() {
        let logger = slog::Logger::root(slog::Discard, o!());
        let sandbox = Arc::new(Mutex::new(Sandbox::new(&logger).unwrap()));

        let old = add_uevent("/test/0:0:0:1/block/sda");
        old.process(&logger, &sandbox).await;

        // Stand in for the listener: the kernel has sent the removal of the
        // old device, but the listener has not applied it yet.
        let (sync_tx, mut sync_rx) = mpsc::unbounded_channel::<oneshot::Sender<()>>();
        sandbox.lock().await.uevent_sync_tx = Some(sync_tx);
        let removal = Uevent {
            action: U_EVENT_ACTION_REMOVE.to_string(),
            ..old.clone()
        };
        let (listener_logger, listener_sandbox) = (logger.clone(), sandbox.clone());
        tokio::spawn(async move {
            let done = sync_rx.recv().await.unwrap();
            removal.process(&listener_logger, &listener_sandbox).await;
            let _ = done.send(());
        });

        let mut wait = Box::pin(wait_for_uevent(&sandbox, AlwaysMatch()));
        while sandbox.lock().await.uevent_watchers.is_empty() {
            assert!(futures::poll!(wait.as_mut()).is_pending());
            tokio::task::yield_now().await;
        }

        let new = add_uevent("/test/0:0:0:1/block/sdb");
        new.process(&logger, &sandbox).await;
        assert_eq!(wait.await.unwrap(), new);
    }

    #[tokio::test]
    async fn test_wait_for_uevent_listener_stopped() {
        let logger = slog::Logger::root(slog::Discard, o!());
        let sandbox = Arc::new(Mutex::new(Sandbox::new(&logger).unwrap()));

        let (sync_tx, sync_rx) = mpsc::unbounded_channel();
        drop(sync_rx);
        sandbox.lock().await.uevent_sync_tx = Some(sync_tx);

        // The map can no longer be brought up to date, so it must not be used.
        add_uevent("/test/listener-stopped")
            .process(&logger, &sandbox)
            .await;
        assert!(wait_for_uevent(&sandbox, AlwaysMatch()).await.is_err());
    }

    #[tokio::test]
    async fn test_wait_for_uevent_sync_not_acknowledged() {
        let logger = slog::Logger::root(slog::Discard, o!());
        let sandbox = Arc::new(Mutex::new(Sandbox::new(&logger).unwrap()));

        let (sync_tx, mut sync_rx) = mpsc::unbounded_channel::<oneshot::Sender<()>>();
        sandbox.lock().await.uevent_sync_tx = Some(sync_tx);
        tokio::spawn(async move { drop(sync_rx.recv().await) });

        add_uevent("/test/not-acknowledged")
            .process(&logger, &sandbox)
            .await;
        assert!(wait_for_uevent(&sandbox, AlwaysMatch()).await.is_err());
    }

    #[tokio::test]
    async fn test_wait_for_uevent_one_timeout() {
        let logger = slog::Logger::root(slog::Discard, o!());
        let sandbox = Arc::new(Mutex::new(Sandbox::new(&logger).unwrap()));
        let hotplug_timeout = AGENT_CONFIG.hotplug_timeout;

        // The listener needs half of the timeout to catch up, and the device
        // never appears.
        let (sync_tx, mut sync_rx) = mpsc::unbounded_channel::<oneshot::Sender<()>>();
        sandbox.lock().await.uevent_sync_tx = Some(sync_tx);
        tokio::spawn(async move {
            if let Some(done) = sync_rx.recv().await {
                tokio::time::sleep(hotplug_timeout / 2).await;
                let _ = done.send(());
            }
        });

        let start = tokio::time::Instant::now();
        assert!(wait_for_uevent(&sandbox, AlwaysMatch()).await.is_err());
        assert!(start.elapsed() < hotplug_timeout * 5 / 4);
    }

    #[tokio::test]
    async fn test_handle_message() {
        let logger = slog::Logger::root(slog::Discard, o!());
        let sandbox = Arc::new(Mutex::new(Sandbox::new(&logger).unwrap()));
        let message =
            |devpath: &str| format!("add@{devpath}\0ACTION=add\0DEVPATH={devpath}\0").into_bytes();

        // Only the kernel sends from port 0.
        let forged = message("/test/forged");
        handle_message(&logger, &sandbox, forged, SocketAddr::new(1, 0)).await;
        assert!(sandbox.lock().await.uevent_map.is_empty());

        let genuine = message("/test/genuine");
        handle_message(&logger, &sandbox, genuine, SocketAddr::new(0, 1)).await;
        let sb = sandbox.lock().await;
        assert_eq!(sb.uevent_map.keys().collect::<Vec<_>>(), ["/test/genuine"]);
    }

    fn queued_socket() -> Socket {
        let mut receiver = Socket::new(protocols::NETLINK_USERSOCK).unwrap();
        let addr = receiver.bind_auto().unwrap();
        receiver.set_non_blocking(true).unwrap();
        let sender = Socket::new(protocols::NETLINK_USERSOCK).unwrap();
        for _ in 0..3 {
            sender.send_to(b"add@/test/queued", &addr, 0).unwrap();
        }
        receiver
    }

    #[tokio::test]
    async fn test_drain_uevents_empties_socket() {
        let logger = slog::Logger::root(slog::Discard, o!());
        let sandbox = Arc::new(Mutex::new(Sandbox::new(&logger).unwrap()));
        let (_shutdown_tx, shutdown) = tokio::sync::watch::channel(false);
        let socket = queued_socket();

        assert!(drain_uevents(&logger, &sandbox, &socket, &shutdown, false).await);
        let err = socket.recv_from_full().unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::WouldBlock);
    }

    #[tokio::test]
    async fn test_drain_uevents_stops_on_shutdown() {
        let logger = slog::Logger::root(slog::Discard, o!());
        let sandbox = Arc::new(Mutex::new(Sandbox::new(&logger).unwrap()));
        let (shutdown_tx, shutdown) = tokio::sync::watch::channel(false);
        let socket = queued_socket();

        shutdown_tx.send(true).unwrap();
        assert!(!drain_uevents(&logger, &sandbox, &socket, &shutdown, false).await);
        assert!(socket.recv_from_full().is_ok());
    }

    #[tokio::test]
    async fn test_drain_uevents_prunes_after_overflow() {
        let logger = slog::Logger::root(slog::Discard, o!());
        let sandbox = Arc::new(Mutex::new(Sandbox::new(&logger).unwrap()));
        let (_shutdown_tx, shutdown) = tokio::sync::watch::channel(false);
        let socket = queued_socket();

        add_uevent("/devices/test-device-that-is-gone")
            .process(&logger, &sandbox)
            .await;
        assert!(drain_uevents(&logger, &sandbox, &socket, &shutdown, true).await);
        assert!(sandbox.lock().await.uevent_map.is_empty());
    }

    #[tokio::test]
    async fn test_prune_uevent_map() {
        let logger = slog::Logger::root(slog::Discard, o!());
        let sandbox = Arc::new(Mutex::new(Sandbox::new(&logger).unwrap()));

        add_uevent("/devices").process(&logger, &sandbox).await;
        add_uevent("/devices/test-device-that-is-gone")
            .process(&logger, &sandbox)
            .await;

        prune_uevent_map(&logger, &sandbox).await;
        let sb = sandbox.lock().await;
        assert_eq!(sb.uevent_map.keys().collect::<Vec<_>>(), ["/devices"]);
    }
}
