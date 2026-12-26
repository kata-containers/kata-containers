// Copyright (c) 2019-2022 Alibaba Cloud
// Copyright (c) 2019-2022 Ant Group
//
// SPDX-License-Identifier: Apache-2.0
//

use anyhow::{anyhow, Context, Result};
use async_trait::async_trait;
use std::io::ErrorKind;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::UnixStream,
};

use super::{ConnectConfig, Sock, Stream};

#[derive(Debug, PartialEq)]
pub struct HybridVsock {
    uds: String,
    port: u32,
}

impl HybridVsock {
    pub fn new(uds: &str, port: u32) -> Self {
        Self {
            uds: uds.to_string(),
            port,
        }
    }
}

#[derive(Debug)]
struct Retryable;

impl std::fmt::Display for Retryable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("hybrid-vsock peer unavailable")
    }
}

#[async_trait]
impl Sock for HybridVsock {
    async fn connect(&self, config: &ConnectConfig) -> Result<Stream> {
        let mut last_err = None;
        let retry_times = 1 + (config.reconnect_timeout_ms / config.dial_timeout_ms);

        for i in 0..retry_times {
            match connect_helper(&self.uds, self.port).await {
                Ok(stream) => {
                    info!(sl!(), "hybrid vsock: connected to {:?}", self);
                    return Ok(Stream::Unix(stream));
                }
                Err(err) if !err.is::<Retryable>() => return Err(err),
                Err(err) => {
                    trace!(
                        sl!(),
                        "hybrid vsock: failed to connect to {:?}, err {:?}, attempts {}, will retry after {} ms",
                        self,
                        err,
                        i,
                        config.dial_timeout_ms,
                    );
                    last_err = Some(err);
                    tokio::time::sleep(std::time::Duration::from_millis(config.dial_timeout_ms))
                        .await;
                    continue;
                }
            }
        }

        // Safe to unwrap the last_err, as this line will be unreachable if
        // no errors occurred.
        Err(anyhow!(
            "hybrid vsock: failed to connect to {:?}, err {:?}",
            self,
            last_err.unwrap()
        ))
    }
}

async fn connect_helper(uds: &str, port: u32) -> Result<UnixStream> {
    let mut stream = UnixStream::connect(uds).await.context(Retryable)?;
    let command = format!("connect {port}\n");
    let command = command.as_bytes();
    // After a partial write, the command must not be replayed.
    let written = match stream.write(command).await {
        Ok(0) => return Err(anyhow!("peer closed before connect").context(Retryable)),
        Ok(n) => n,
        Err(e) if matches!(e.kind(), ErrorKind::BrokenPipe | ErrorKind::ConnectionReset) => {
            return Err(anyhow!(e).context(Retryable));
        }
        Err(e) => return Err(e.into()),
    };
    stream
        .write_all(&command[written..])
        .await
        .context("finish connect")?;

    // Do not buffer guest data following the ACK on the same stream.
    let mut response = [0; 32];
    for i in 0..response.len() {
        response[i] = match stream.read_u8().await {
            Err(e)
                if i == 0
                    && matches!(
                        e.kind(),
                        ErrorKind::UnexpectedEof | ErrorKind::ConnectionReset
                    ) =>
            {
                return Err(anyhow!(e).context(Retryable));
            }
            result => result.context("read ACK")?,
        };
        if response[i] == b'\n' {
            let mut fields = std::str::from_utf8(&response[..i])?.split_whitespace();
            if fields.next() == Some("OK")
                && fields
                    .next()
                    .is_some_and(|port| port.parse::<u32>().is_ok())
                && fields.next().is_none()
            {
                return Ok(stream);
            }
            return Err(anyhow!("malformed hybrid-vsock ACK"));
        }
    }
    Err(anyhow!("hybrid-vsock ACK too long"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::UnixListener;
    use tokio::time::{timeout, Duration};

    async fn accept(listener: &UnixListener) -> UnixStream {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut command = [0; 13];
        stream.read_exact(&mut command).await.unwrap();
        assert_eq!(&command, b"connect 1024\n");
        stream
    }

    #[tokio::test]
    async fn fragmented_ack_preserves_guest_data() {
        let path = std::env::temp_dir().join(format!("kata-ack-{}.sock", std::process::id()));
        let listener = UnixListener::bind(&path).unwrap();
        let server = async {
            let mut peer = accept(&listener).await;
            peer.write_all(b"OK 1").await.unwrap();
            tokio::task::yield_now().await;
            peer.write_all(b"23\nfirst log\n").await.unwrap();
        };
        let (result, ()) = tokio::join!(connect_helper(path.to_str().unwrap(), 1024), server);
        std::fs::remove_file(path).unwrap();
        let mut log = [0; 10];
        result.unwrap().read_exact(&mut log).await.unwrap();
        assert_eq!(&log, b"first log\n");
    }

    #[tokio::test]
    async fn rejects_invalid_ack() {
        let path = std::env::temp_dir().join(format!("kata-bad-ack-{}.sock", std::process::id()));
        let listener = UnixListener::bind(&path).unwrap();
        for reply in [
            "OK\n",
            "OK nope\n",
            "OK 42 extra\n",
            "BROKEN 42\n",
            "NO 42\n",
            "OK 12",
            "OK 4294967296\n",
            "xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx",
        ] {
            let server = async {
                let mut peer = accept(&listener).await;
                peer.write_all(reply.as_bytes()).await.unwrap();
                if reply.len() == 32 {
                    let mut buf = [0];
                    assert_eq!(peer.read(&mut buf).await.unwrap(), 0);
                }
            };
            let sock = HybridVsock::new(path.to_str().unwrap(), 1024);
            let config = ConnectConfig::new(10, 10000);
            let client = sock.connect(&config);
            let (result, ()) = timeout(Duration::from_secs(2), async {
                tokio::join!(client, server)
            })
            .await
            .unwrap();
            assert!(result.is_err(), "{:?}", reply);
        }
        std::fs::remove_file(path).unwrap();
    }

    #[tokio::test]
    async fn retries_early_close_but_not_partial_reply() {
        let path = std::env::temp_dir().join(format!("kata-retry-{}.sock", std::process::id()));
        let listener = UnixListener::bind(&path).unwrap();
        let server = async {
            // Closing with the command unread resets the socket on Linux.
            let (peer, _) = listener.accept().await.unwrap();
            peer.readable().await.unwrap();
            drop(peer);
            drop(accept(&listener).await);
            let mut peer = accept(&listener).await;
            peer.write_all(b"OK 1").await.unwrap();
        };
        let sock = HybridVsock::new(path.to_str().unwrap(), 1024);
        let config = ConnectConfig::new(10, 10000);
        timeout(Duration::from_secs(2), async {
            let (result, ()) = tokio::join!(sock.connect(&config), server);
            assert!(result.is_err());
        })
        .await
        .unwrap();
        std::fs::remove_file(path).unwrap();
    }
}
