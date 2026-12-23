// Copyright (c) 2019-2022 Alibaba Cloud
// Copyright (c) 2019-2022 Ant Group
//
// SPDX-License-Identifier: Apache-2.0
//

mod agent;
mod trans;

use std::{
    os::fd::{AsRawFd, OwnedFd, RawFd},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
};

use anyhow::{Context, Result};
use kata_types::config::Agent as AgentConfig;
use nix::sys::socket::{shutdown, Shutdown};
use protocols::{
    agent::{Interfaces, ListInterfacesRequest},
    agent_ttrpc_async as agent_ttrpc, health_ttrpc_async as health_ttrpc,
};
use tokio::sync::{Notify, RwLock};
use ttrpc::asynchronous::Client;

use crate::{log_forwarder::LogForwarder, sock};

// https://github.com/firecracker-microvm/firecracker/blob/master/docs/vsock.md
#[derive(Debug, Default)]
pub struct Vsock {
    pub context_id: u64,
    pub port: u32,
}

pub(crate) struct KataAgentInner {
    /// TTRPC client
    pub client: Option<Client>,

    /// Keep a shutdown handle even if ttrpc closes its socket first.
    pub client_fd: Option<OwnedFd>,

    // A failed disconnect may leave both RPC and log forwarding live.
    disconnect_refused: bool,

    /// Unix domain socket address
    pub socket_address: String,
    supports_output_replay: bool,

    /// Agent config
    config: AgentConfig,

    /// Log forwarder
    log_forwarder: LogForwarder,
}

impl std::fmt::Debug for KataAgentInner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("KataAgentInner")
            .field("client_fd", &self.client_fd)
            .field("socket_address", &self.socket_address)
            .field("config", &self.config)
            .finish()
    }
}

unsafe impl Send for KataAgent {}
unsafe impl Sync for KataAgent {}

#[derive(Debug)]
pub struct KataAgent {
    pub(crate) inner: Arc<RwLock<KataAgentInner>>,
    stdin_writes: RwLock<()>,
    pending_reconnect: AtomicU64,
    reconnect_generation: AtomicU64,
    reconnected: Notify,
}

// Cancellation can happen while waiting for the lock or dialing the agent.
struct ReconnectGuard<'a> {
    agent: &'a KataAgent,
    generation: u64,
}

impl Drop for ReconnectGuard<'_> {
    fn drop(&mut self) {
        self.agent.finish_reconnect(self.generation);
    }
}

impl KataAgent {
    pub fn new(config: AgentConfig) -> Self {
        KataAgent {
            inner: Arc::new(RwLock::new(KataAgentInner {
                client: None,
                client_fd: None,
                disconnect_refused: false,
                socket_address: "".to_string(),
                supports_output_replay: false,
                config,
                log_forwarder: LogForwarder::new(),
            })),
            stdin_writes: RwLock::new(()),
            pending_reconnect: AtomicU64::new(0),
            reconnect_generation: AtomicU64::new(0),
            reconnected: Notify::new(),
        }
    }

    pub async fn get_health_client(&self) -> Option<(health_ttrpc::HealthClient, i64, RawFd)> {
        let inner = self.inner.read().await;
        inner.client.as_ref().map(|c| {
            (
                health_ttrpc::HealthClient::new(c.clone()),
                inner.config.health_check_request_timeout_ms as i64,
                inner.client_fd.as_ref().map_or(-1, AsRawFd::as_raw_fd),
            )
        })
    }

    pub async fn get_agent_client(&self) -> Option<(agent_ttrpc::AgentServiceClient, i64, RawFd)> {
        let inner = self.inner.read().await;
        inner.client.as_ref().map(|c| {
            (
                agent_ttrpc::AgentServiceClient::new(c.clone()),
                inner.config.request_timeout_ms as i64,
                inner.client_fd.as_ref().map_or(-1, AsRawFd::as_raw_fd),
            )
        })
    }

    fn finish_reconnect(&self, generation: u64) {
        // A cancelled attempt must not release a later disconnect's waiters.
        if generation != 0
            && self
                .pending_reconnect
                .compare_exchange(generation, 0, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
        {
            self.reconnected.notify_waiters();
        }
    }

    async fn reconnecting_client(&self) -> Result<(agent_ttrpc::AgentServiceClient, u64, bool)> {
        loop {
            let notified = self.reconnected.notified();
            let inner = self.inner.read().await;
            if self.pending_reconnect.load(Ordering::Acquire) == 0 {
                let client = inner.client.as_ref().context("get client")?;

                return Ok((
                    agent_ttrpc::AgentServiceClient::new(client.clone()),
                    self.reconnect_generation.load(Ordering::Acquire),
                    inner.supports_output_replay,
                ));
            }

            drop(inner);

            notified.await;
        }
    }

    async fn connect_agent_server(&self, address: &str) -> Result<bool> {
        let mut attempt = ReconnectGuard {
            agent: self,
            generation: self.pending_reconnect.load(Ordering::Acquire),
        };
        let mut inner = self.inner.write().await;
        if std::mem::take(&mut inner.disconnect_refused) && inner.socket_address == address {
            return Ok(false);
        }
        attempt.generation = self.pending_reconnect.load(Ordering::Acquire);
        // Only a planned reconnect to the same guest preserves its capabilities.
        if attempt.generation == 0 || inner.socket_address != address {
            inner.supports_output_replay = false;
        }
        inner.socket_address = address.to_string();

        let config = sock::ConnectConfig::new(
            inner.config.dial_timeout_ms as u64,
            inner.config.reconnect_timeout_ms as u64,
            sock::HandshakeReplayPolicy::PeerClosedBeforeResponse,
        );

        let sock = sock::new(address, inner.config.server_port).context("new sock")?;
        info!(sl!(), "try to connect agent server through {:?}", sock);
        let stream = sock.connect(&config).await.context("connect")?;
        let client_fd = stream.try_clone_fd().context("duplicate agent socket")?;
        info!(
            sl!(),
            "get stream raw fd {:?} with socket address: {:?} and server_port {:?}",
            client_fd.as_raw_fd(),
            &inner.socket_address,
            inner.config.server_port
        );
        let c = Client::new(stream.into_ttrpc_socket());
        inner.client = Some(c);
        inner.client_fd = Some(client_fd);

        Ok(true)
    }

    pub(crate) async fn start_log_forwarder(&self) -> Result<()> {
        let mut inner = self.inner.write().await;
        let config = sock::ConnectConfig::new(
            inner.config.dial_timeout_ms as u64,
            inner.config.reconnect_timeout_ms as u64,
            sock::HandshakeReplayPolicy::PeerClosedBeforeResponse,
        );
        let address = inner.socket_address.clone();
        let port = inner.config.log_port;
        inner
            .log_forwarder
            .start(&address, port, config)
            .await
            .context("start log forwarder")
            .context("connect log forwarder")?;

        Ok(())
    }

    pub(crate) async fn stop_log_forwarder(&self) {
        let mut inner = self.inner.write().await;
        inner.log_forwarder.stop();
    }

    pub(crate) async fn agent_sock(&self) -> Result<String> {
        let inner = self.inner.read().await;
        Ok(format!(
            "{}:{}",
            inner.socket_address.clone(),
            inner.config.server_port
        ))
    }

    pub(crate) async fn agent_config(&self) -> AgentConfig {
        let inner = self.inner.read().await;
        inner.config.clone()
    }

    /// Disconnect from the agent gRPC server and clean up related resources.
    pub(crate) async fn disconnect(&self) -> Result<()> {
        let mut inner = self.inner.write().await;
        // A frozen guest may never drain stdin. Refuse the disconnect rather
        // than interrupt a write whose consumed byte count is unknown.
        if self.stdin_writes.try_write().is_err() && inner.client.is_some() {
            inner.disconnect_refused = true;
            anyhow::bail!("cannot disconnect while stdin is being written");
        }
        inner.disconnect_refused = false;
        let generation = self
            .reconnect_generation
            .fetch_add(1, Ordering::AcqRel)
            .wrapping_add(1);
        self.pending_reconnect.store(generation, Ordering::Release);
        inner.log_forwarder.stop();

        let mut shutdown_error = None;

        // Long-running WaitProcess calls retain ttrpc client clones. Shut down the transport so the guest agent
        // returns to accept before a VM snapshot; WaitProcess retries after the planned reconnect.
        if let Some(fd) = inner.client_fd.take() {
            if let Err(err) = shutdown(fd.as_raw_fd(), Shutdown::Both) {
                if !matches!(err, nix::errno::Errno::ENOTCONN | nix::errno::Errno::EBADF) {
                    shutdown_error = Some(err);
                } else {
                    debug!(sl!(), "agent client socket is already closed: {err}");
                }
            }
        }

        // If there is a valid client, drop it (closes the connection).
        inner.client.take();

        if let Some(err) = shutdown_error {
            // The planned reconnect did not start. Wake RPCs so they fail on the missing client instead of
            // waiting forever for a reconnect notification that no caller is required to send.
            self.finish_reconnect(generation);

            return Err(err).context("shutdown agent client socket");
        }

        Ok(())
    }
}

/// Probe the guest sandbox lock and wait for the temporary hybrid-vsock connection to close before snapshot.
/// Keep the probe private so background requests remain blocked until reconnect.
/// The guest policy must allow ListInterfacesRequest for this barrier.
pub async fn wait_snapshot_ready(address: &str, config: &AgentConfig) -> Result<()> {
    let connect_config = sock::ConnectConfig::new(
        config.dial_timeout_ms as u64,
        config.reconnect_timeout_ms as u64,
        sock::HandshakeReplayPolicy::Never,
    );
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);

    loop {
        let result = tokio::time::timeout_at(deadline, async {
            let sock =
                sock::new(address, config.server_port).context("new snapshot readiness sock")?;
            let stream = sock
                .connect(&connect_config)
                .await
                .context("connect snapshot readiness client")?;

            let hvsock_local_port = stream.hvsock_local_port();
            let client_fd = stream
                .try_clone_fd()
                .context("duplicate snapshot readiness socket")?;
            let client = Client::new(stream.into_ttrpc_socket());
            let agent = agent_ttrpc::AgentServiceClient::new(client.clone());

            let timeout =
                ttrpc::context::with_timeout(config.request_timeout_ms as i64 * 1_000_000);
            let probe_result: Result<Interfaces> = agent
                .list_interfaces(timeout, &ListInterfacesRequest::new())
                .await
                .context("probe guest sandbox lock with ListInterfaces");

            if let Err(err) = shutdown(client_fd.as_raw_fd(), Shutdown::Both) {
                if !matches!(err, nix::errno::Errno::ENOTCONN | nix::errno::Errno::EBADF) {
                    return Err(err).context("shutdown snapshot readiness client socket");
                }
            }
            probe_result?;
            Ok::<_, anyhow::Error>((sock, hvsock_local_port))
        })
        .await
        .context("snapshot readiness deadline expired")?;

        match result {
            Ok((sock, hvsock_local_port)) => {
                if let Some(local_port) = hvsock_local_port {
                    sock.wait_guest_rst(local_port, config.server_port, deadline)
                        .await
                        .context("wait for snapshot readiness probe guest RST")?;
                }

                return Ok(());
            }
            // Reconnecting cannot change the guest policy.
            Err(err) if crate::has_rpc_code(&err, ttrpc::Code::PERMISSION_DENIED) => {
                return Err(err);
            }
            Err(err) if tokio::time::Instant::now() < deadline => {
                debug!(sl!(), "snapshot readiness probe not ready: {err:#}");
                tokio::time::sleep_until(std::cmp::min(
                    deadline,
                    tokio::time::Instant::now() + std::time::Duration::from_millis(25),
                ))
                .await;
            }
            Err(err) => return Err(err).context("snapshot readiness deadline expired"),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    #[tokio::test]
    async fn cancelled_reconnect_releases_pending_rpcs() {
        use std::future::Future;
        let agent = KataAgent::new(AgentConfig::default());
        agent.disconnect().await.unwrap();
        let mut waiter = Box::pin(agent.reconnecting_client());
        std::future::poll_fn(|cx| {
            assert!(waiter.as_mut().poll(cx).is_pending());
            std::task::Poll::Ready(())
        })
        .await;

        let lock = agent.inner.read().await;
        let mut connect = Box::pin(agent.connect_agent_server("invalid://agent"));
        std::future::poll_fn(|cx| {
            assert!(connect.as_mut().poll(cx).is_pending());
            std::task::Poll::Ready(())
        })
        .await;
        drop(connect);
        drop(lock);
        assert!(tokio::time::timeout(Duration::from_secs(1), waiter)
            .await
            .unwrap()
            .is_err());
    }

    #[tokio::test]
    async fn readiness_stops_on_policy_denial() {
        struct DenyProbe(AtomicU64);

        #[async_trait::async_trait]
        impl agent_ttrpc::AgentService for DenyProbe {
            async fn list_interfaces(
                &self,
                _: &ttrpc::asynchronous::TtrpcContext,
                _: ListInterfacesRequest,
            ) -> ttrpc::Result<Interfaces> {
                self.0.fetch_add(1, Ordering::Relaxed);
                Err(ttrpc::Error::RpcStatus(ttrpc::get_status(
                    ttrpc::Code::PERMISSION_DENIED,
                    "denied",
                )))
            }
        }

        let path = std::env::temp_dir().join(format!("kata-probe-{}.sock", std::process::id()));
        let probe = Arc::new(DenyProbe(AtomicU64::new(0)));
        let mut server = ttrpc::asynchronous::Server::new()
            .bind(&format!("unix://{}", path.display()))
            .unwrap()
            .register_service(agent_ttrpc::create_agent_service(probe.clone()));
        server.start().await.unwrap();
        let config = AgentConfig {
            dial_timeout_ms: 10,
            reconnect_timeout_ms: 1000,
            request_timeout_ms: 1000,
            ..Default::default()
        };
        let result = wait_snapshot_ready(&format!("remote://{}", path.display()), &config).await;
        server.shutdown().await.unwrap();
        let _ = std::fs::remove_file(path);
        assert!(crate::has_rpc_code(
            &result.unwrap_err(),
            ttrpc::Code::PERMISSION_DENIED
        ));
        assert_eq!(probe.0.load(Ordering::Relaxed), 1);
    }

    #[tokio::test]
    async fn failed_reconnect_releases_pending_rpcs() {
        use std::{future::Future, task::Poll};
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        use tokio::net::UnixListener;

        use crate::Agent;

        for invalid_address in [true, false] {
            let path = std::env::temp_dir().join(format!(
                "kata-reconnect-failure-{}-{invalid_address}.sock",
                std::process::id()
            ));
            let server = if invalid_address {
                None
            } else {
                let listener = UnixListener::bind(&path).unwrap();
                Some(tokio::spawn(async move {
                    let (mut stream, _) = listener.accept().await.unwrap();
                    let mut command = String::new();
                    BufReader::new(&mut stream)
                        .read_line(&mut command)
                        .await
                        .unwrap();
                    assert_eq!(command, "connect 1024\n");
                    stream.write_all(b"NO\n").await.unwrap();
                }))
            };
            let agent = KataAgent::new(AgentConfig {
                server_port: 1024,
                ..Default::default()
            });
            agent.disconnect().await.unwrap();
            let stdout = agent.read_stdout(crate::ReadStreamRequest::default());
            let stderr = agent.read_stderr(crate::ReadStreamRequest::default());
            let wait = agent.wait_process(crate::WaitProcessRequest::default());
            tokio::pin!(stdout, stderr, wait);
            // Register all waiters before completing the failed attempt.
            std::future::poll_fn(|cx| {
                assert!(stdout.as_mut().poll(cx).is_pending());
                assert!(stderr.as_mut().poll(cx).is_pending());
                assert!(wait.as_mut().poll(cx).is_pending());
                Poll::Ready(())
            })
            .await;

            let address = if invalid_address {
                "invalid://agent".to_string()
            } else {
                format!("hvsock://{}", path.display())
            };
            let result =
                tokio::time::timeout(Duration::from_secs(2), agent.connect_agent_server(&address))
                    .await
                    .expect("failed handshake must terminate");
            assert!(result.is_err());
            assert_eq!(agent.pending_reconnect.load(Ordering::Acquire), 0);
            let inner = agent.inner.read().await;
            assert!(inner.client.is_none());
            assert!(inner.client_fd.is_none());
            drop(inner);
            tokio::time::timeout(Duration::from_millis(100), async {
                assert!(stdout.await.is_err());
                assert!(stderr.await.is_err());
                assert!(wait.await.is_err());
            })
            .await
            .expect("pending RPCs must finish after reconnect failure");

            if let Some(server) = server {
                server.await.unwrap();
                std::fs::remove_file(path).unwrap();
            }
        }
    }

    #[tokio::test]
    async fn pending_stdout_read_requires_replay_support_and_a_session() {
        for (supported, session_id) in [(true, 17), (false, 17), (true, 0)] {
            check_stdout_reconnect(supported, session_id).await;
        }
    }

    async fn check_stdout_reconnect(supported: bool, session_id: u64) {
        use crate::Agent;
        use protocols::agent::{ReadStreamRequest, ReadStreamResponse};

        #[derive(Default)]
        struct Output {
            supported: bool,
            session_id: u64,
            calls: AtomicU64,
            started: Notify,
            disconnected: Notify,
        }

        #[async_trait::async_trait]
        impl agent_ttrpc::AgentService for Output {
            async fn get_guest_details(
                &self,
                _: &ttrpc::asynchronous::TtrpcContext,
                _: protocols::agent::GuestDetailsRequest,
            ) -> ttrpc::Result<protocols::agent::GuestDetailsResponse> {
                let mut details = protocols::agent::AgentDetails::default();
                if self.supported {
                    details.extra_features.push("output-replay".into());
                }
                Ok(protocols::agent::GuestDetailsResponse {
                    agent_details: Some(details).into(),
                    ..Default::default()
                })
            }

            async fn read_stdout(
                &self,
                _: &ttrpc::asynchronous::TtrpcContext,
                req: ReadStreamRequest,
            ) -> ttrpc::Result<ReadStreamResponse> {
                assert_eq!(req.len, 4);
                assert_eq!(
                    (req.read_session_id, req.read_request_id),
                    (self.session_id, 42)
                );
                if self.calls.fetch_add(1, Ordering::Relaxed) == 0 {
                    self.started.notify_one();
                    self.disconnected.notified().await;
                    return Ok(ReadStreamResponse::default());
                }
                let mut response = ReadStreamResponse::default();
                response.set_data(b"next".to_vec());
                Ok(response)
            }
        }

        let path = std::env::temp_dir().join(format!("kata-stdout-{}.sock", std::process::id()));
        let output = Arc::new(Output {
            supported,
            session_id,
            ..Default::default()
        });
        let mut server = ttrpc::asynchronous::Server::new()
            .bind(&format!("unix://{}", path.display()))
            .unwrap()
            .register_service(agent_ttrpc::create_agent_service(output.clone()));
        server.start().await.unwrap();
        let agent = KataAgent::new(AgentConfig {
            dial_timeout_ms: 10,
            reconnect_timeout_ms: 1000,
            ..Default::default()
        });
        let address = format!("remote://{}", path.display());
        agent.connect_agent_server(&address).await.unwrap();

        agent.get_guest_details(Default::default()).await.unwrap();
        let read = agent.read_stdout(crate::ReadStreamRequest {
            len: 4,
            read_session_id: session_id,
            read_request_id: 42,
            ..Default::default()
        });
        let reconnect = async {
            output.started.notified().await;
            agent.disconnect().await.unwrap();
            output.disconnected.notify_one();
            agent.connect_agent_server(&address).await.unwrap();
        };
        let result = tokio::time::timeout(Duration::from_secs(3), async {
            tokio::join!(read, reconnect).0
        })
        .await;
        server.shutdown().await.unwrap();
        let _ = std::fs::remove_file(path);
        if supported && session_id != 0 {
            assert_eq!(result.unwrap().unwrap().data, b"next");
            assert_eq!(output.calls.load(Ordering::Relaxed), 2);
        } else {
            assert!(result.unwrap().is_err());
            assert_eq!(output.calls.load(Ordering::Relaxed), 1);
        }
    }

    #[tokio::test]
    async fn disconnect_can_shutdown_after_transport_drop() {
        use tokio::io::AsyncReadExt;
        let (socket, mut peer) = tokio::net::UnixStream::pair().unwrap();
        let stream = sock::Stream::Vsock(socket);
        let agent = KataAgent::new(AgentConfig::default());
        agent.inner.write().await.client_fd = Some(stream.try_clone_fd().unwrap());
        drop(stream);
        assert_eq!(
            peer.try_read(&mut [0]).unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
        agent.disconnect().await.unwrap();
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(1), peer.read(&mut [0]))
                .await
                .unwrap()
                .unwrap(),
            0
        );
        assert!(agent.inner.read().await.client_fd.is_none());
    }

    #[tokio::test]
    async fn disconnect_shutdown_error_does_not_leave_reconnect_waiters_blocked() {
        let file = std::fs::File::open("/dev/null").expect("open /dev/null");
        let agent = KataAgent::new(AgentConfig::default());
        agent.inner.write().await.client_fd = Some(file.into());

        let err = agent.disconnect().await.expect_err("shutdown must fail");
        assert!(err.to_string().contains("shutdown agent client socket"));
        assert_eq!(agent.pending_reconnect.load(Ordering::Acquire), 0);
        assert!(agent.inner.read().await.client_fd.is_none());

        let client_result =
            tokio::time::timeout(Duration::from_millis(100), agent.reconnecting_client())
                .await
                .expect("client lookup must not wait for a reconnect notification");
        assert!(client_result.is_err());
    }
}
