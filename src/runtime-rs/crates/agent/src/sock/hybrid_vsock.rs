// Copyright (c) 2019-2022 Alibaba Cloud
// Copyright (c) 2019-2022 Ant Group
//
// SPDX-License-Identifier: Apache-2.0
//

use std::fmt;
use std::time::{Duration, Instant};

use anyhow::{anyhow, Result};
use async_trait::async_trait;
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::UnixStream,
};

use super::{ConnectConfig, Sock, Stream};

/// Bounds for the exponential backoff between two connection attempts.
///
/// The lower bound keeps the first attempts responsive. The upper bound limits
/// how late a guest agent that just became ready is noticed, and therefore how
/// much extra latency the backoff can add to sandbox creation.
const MIN_BACKOFF: Duration = Duration::from_millis(10);
const MAX_BACKOFF: Duration = Duration::from_millis(100);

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

/// Failure of a single connection attempt.
///
/// This deliberately avoids `anyhow::Error`: while the guest agent is still
/// booting, `Sock::connect` can fail many times, and building an
/// `anyhow::Error` captures a backtrace on every attempt whenever backtraces
/// are enabled. For this statically linked binary a single capture costs
/// milliseconds of CPU, which used to dominate the shim's CPU usage while a
/// sandbox was being created.
#[derive(Debug)]
enum ConnectError {
    Io(std::io::Error),
    Handshake(String),
}

impl fmt::Display for ConnectError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ConnectError::Io(err) => write!(f, "{err}"),
            ConnectError::Handshake(response) => {
                write!(f, "handshake error: malformed response code: {response:?}")
            }
        }
    }
}

impl From<std::io::Error> for ConnectError {
    fn from(err: std::io::Error) -> Self {
        ConnectError::Io(err)
    }
}

#[async_trait]
impl Sock for HybridVsock {
    async fn connect(&self, config: &ConnectConfig) -> Result<Stream> {
        let deadline = Instant::now() + Duration::from_millis(config.reconnect_timeout_ms);
        let mut backoff =
            Duration::from_millis(config.dial_timeout_ms).clamp(MIN_BACKOFF, MAX_BACKOFF);
        let mut last_err = None;
        let mut attempts: u64 = 0;

        while Instant::now() < deadline {
            attempts += 1;

            match connect_helper(&self.uds, self.port).await {
                Ok(stream) => {
                    info!(
                        sl!(),
                        "hybrid vsock: connected to {:?} after {} attempts", self, attempts
                    );
                    return Ok(Stream::Unix(stream));
                }
                Err(err) => {
                    let now = Instant::now();
                    if now >= deadline {
                        last_err = Some(err);
                        break;
                    }

                    let sleep_dur = std::cmp::min(backoff, deadline.saturating_duration_since(now));

                    trace!(
                        sl!(),
                        "hybrid vsock: failed to connect to {:?}, err {}, attempts {}, retry after {:?}",
                        self,
                        err,
                        attempts,
                        sleep_dur,
                    );

                    last_err = Some(err);
                    tokio::time::sleep(sleep_dur).await;

                    backoff = next_backoff(backoff);
                }
            }
        }

        Err(anyhow!(
            "hybrid vsock: failed to connect to {:?} within {:?} (attempts={}), last_err={}",
            self,
            Duration::from_millis(config.reconnect_timeout_ms),
            attempts,
            last_err.map(|err| err.to_string()).unwrap_or_default(),
        ))
    }
}

/// Doubles the retry interval, capped at [`MAX_BACKOFF`].
fn next_backoff(current: Duration) -> Duration {
    std::cmp::min(current.saturating_mul(2), MAX_BACKOFF)
}

async fn connect_helper(uds: &str, port: u32) -> std::result::Result<UnixStream, ConnectError> {
    let mut stream = UnixStream::connect(uds).await?;
    stream
        .write_all(format!("connect {port}\n").as_bytes())
        .await?;
    let mut reads = BufReader::new(&mut stream);
    let mut response = String::new();
    reads.read_line(&mut response).await?;
    //info!(sl!(), "get socket resp: {}", response);
    if !response.contains("OK") {
        return Err(ConnectError::Handshake(response));
    }
    Ok(stream)
}
