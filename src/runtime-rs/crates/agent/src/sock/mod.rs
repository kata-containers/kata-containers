// Copyright (c) 2019-2022 Alibaba Cloud
// Copyright (c) 2019-2022 Ant Group
//
// SPDX-License-Identifier: Apache-2.0
//

mod hybrid_vsock;
pub use hybrid_vsock::HybridVsock;
mod vsock;
pub use vsock::Vsock;
mod remote;
pub use remote::Remote;

use std::{
    pin::Pin,
    task::{Context as TaskContext, Poll},
    {
        os::fd::{AsFd, OwnedFd},
        sync::Arc,
    },
};

use anyhow::{anyhow, Context, Result};
use async_trait::async_trait;
use tokio::{
    io::{AsyncRead, ReadBuf},
    net::UnixStream,
};
use ttrpc::asynchronous::transport::Socket as TtrpcSocket;
use url::Url;

const VSOCK_SCHEME: &str = "vsock";
const HYBRID_VSOCK_SCHEME: &str = "hvsock";
const REMOTE_SCHEME: &str = "remote";

/// Socket stream
pub enum Stream {
    // hvsock://<path>:<port>. Firecracker/Dragonball implements the virtio-vsock device
    // model, and mediates communication between AF_UNIX sockets (on the host end)
    // and AF_VSOCK sockets (on the guest end).
    Unix {
        stream: UnixStream,
        hvsock_local_port: Option<u32>,
    },
    // vsock://<cid>:<port>
    Vsock(UnixStream),
}

impl Stream {
    fn poll_read_priv(
        &mut self,
        cx: &mut TaskContext<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        // Safety: `UnixStream::read` correctly handles reads into uninitialized memory
        match self {
            Stream::Unix { stream, .. } | Stream::Vsock(stream) => {
                Pin::new(stream).poll_read(cx, buf)
            }
        }
    }
    pub(crate) fn try_clone_fd(&self) -> std::io::Result<OwnedFd> {
        match self {
            Stream::Unix { stream, .. } | Stream::Vsock(stream) => {
                stream.as_fd().try_clone_to_owned()
            }
        }
    }

    pub(crate) fn hvsock_local_port(&self) -> Option<u32> {
        match self {
            Stream::Unix {
                hvsock_local_port, ..
            } => *hvsock_local_port,
            Stream::Vsock(_) => None,
        }
    }

    pub(crate) fn into_ttrpc_socket(self) -> TtrpcSocket {
        match self {
            Stream::Unix { stream, .. } | Stream::Vsock(stream) => TtrpcSocket::from(stream),
        }
    }
}

impl AsyncRead for Stream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        // we know this is safe because doesn't moved
        let me = unsafe { self.get_unchecked_mut() };
        me.poll_read_priv(cx, buf)
    }
}

/// Connect config
#[derive(Debug)]
pub struct ConnectConfig {
    dial_timeout_ms: u64,
    reconnect_timeout_ms: u64,
    handshake_replay: HandshakeReplayPolicy,
}

impl ConnectConfig {
    pub(crate) fn new(
        dial_timeout_ms: u64,
        reconnect_timeout_ms: u64,
        handshake_replay: HandshakeReplayPolicy,
    ) -> Self {
        // With static sandbox resource sizing enabled by default, tiny CPU
        // allocations can make early guest boot/agent startup exceed 3s on
        // loaded nodes. Keep a reasonable lower bound to avoid premature
        // sandbox teardown during agent bring-up.
        const MIN_RECONNECT_TIMEOUT_MS: u64 = 10_000;
        Self {
            dial_timeout_ms,
            reconnect_timeout_ms: reconnect_timeout_ms.max(MIN_RECONNECT_TIMEOUT_MS),
            handshake_replay,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum HandshakeReplayPolicy {
    PeerClosedBeforeResponse,
    Never,
}

#[derive(Debug, PartialEq)]
enum SockType {
    Vsock(Vsock),
    HybridVsock(HybridVsock),
    Remote(Remote),
}

#[async_trait]
pub trait Sock: Send + Sync + std::fmt::Debug {
    async fn connect(&self, config: &ConnectConfig) -> Result<Stream>;

    async fn wait_guest_rst(
        &self,
        _local_port: u32,
        _peer_port: u32,
        _deadline: tokio::time::Instant,
    ) -> Result<()> {
        Err(anyhow!("guest RST acknowledgement is unsupported"))
    }
}

// Supported sock address formats are:
//   - vsock://<cid>:<port>
//   - hvsock://<path>:<port>. Firecracker implements the virtio-vsock device
//     model, and mediates communication between AF_UNIX sockets (on the host end)
//     and AF_VSOCK sockets (on the guest end).
pub fn new(address: &str, port: u32) -> Result<Arc<dyn Sock>> {
    match parse(address, port).context("parse url")? {
        SockType::Vsock(sock) => Ok(Arc::new(sock)),
        SockType::HybridVsock(sock) => Ok(Arc::new(sock)),
        SockType::Remote(sock) => Ok(Arc::new(sock)),
    }
}

fn parse(address: &str, port: u32) -> Result<SockType> {
    let url = Url::parse(address).context("parse url")?;
    match url.scheme() {
        VSOCK_SCHEME => {
            let vsock_cid = url
                .host_str()
                .unwrap_or_default()
                .parse::<u32>()
                .context("parse vsock cid")?;
            Ok(SockType::Vsock(Vsock::new(vsock_cid, port)))
        }
        HYBRID_VSOCK_SCHEME => {
            let path: Vec<&str> = url.path().split(':').collect();
            if path.len() != 1 {
                return Err(anyhow!("invalid path {:?}", path));
            }
            let uds = path[0];
            Ok(SockType::HybridVsock(HybridVsock::new(uds, port)))
        }
        REMOTE_SCHEME => {
            let path: Vec<&str> = url.path().split(':').collect();
            if path.len() != 1 {
                return Err(anyhow!("invalid path {:?}", path));
            }
            Ok(SockType::Remote(Remote::new(path[0].to_string())))
        }
        _ => Err(anyhow!("Unsupported scheme")),
    }
}

#[cfg(test)]
mod test {
    use super::{hybrid_vsock::HybridVsock, parse, vsock::Vsock, SockType};

    #[test]
    fn test_parse_url() {
        // check vsock
        let vsock = parse("vsock://123", 456).unwrap();
        assert_eq!(vsock, SockType::Vsock(Vsock::new(123, 456)));

        // check hybrid vsock
        let hvsock = parse("hvsock:///tmp/test.hvsock", 456).unwrap();
        assert_eq!(
            hvsock,
            SockType::HybridVsock(HybridVsock::new("/tmp/test.hvsock", 456))
        );
    }
}
