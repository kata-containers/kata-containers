// Copyright (c) 2019-2022 Alibaba Cloud
// Copyright (c) 2019-2022 Ant Group
//
// SPDX-License-Identifier: Apache-2.0
//

use anyhow::Result;
use tokio::io::{AsyncBufReadExt, BufReader};

use crate::sock;

// https://github.com/slog-rs/slog/blob/master/src/lib.rs#L2082
const LOG_LEVEL_TRACE: &str = "TRCE";
const LOG_LEVEL_DEBUG: &str = "DEBG";
const LOG_LEVEL_INFO: &str = "INFO";
const LOG_LEVEL_WARNING: &str = "WARN";
const LOG_LEVEL_ERROR: &str = "ERRO";
const LOG_LEVEL_CRITICAL: &str = "CRIT";

pub(crate) struct LogForwarder {
    task_handler: Option<tokio::task::JoinHandle<()>>,
}

impl LogForwarder {
    pub(crate) fn new() -> Self {
        Self { task_handler: None }
    }

    pub(crate) fn stop(&mut self) {
        let task_handler = self.task_handler.take();
        if let Some(handler) = task_handler {
            handler.abort();
            info!(sl!(), "abort log forwarder thread");
        }
    }

    // start connect kata-agent log vsock and copy data to hypervisor's log stream
    pub(crate) async fn start(
        &mut self,
        address: &str,
        port: u32,
        config: sock::ConnectConfig,
    ) -> Result<()> {
        // Dropping a JoinHandle would leave the old task retrying.
        self.stop();
        let logger = sl!().clone();
        let address = address.to_string();
        let task_handler = tokio::spawn(async move {
            let sock = match sock::new(&address, port) {
                Ok(sock) => sock,
                Err(err) => {
                    error!(
                        sl!(),
                        "failed to new sock for address {:?} port {} error {:?}",
                        address,
                        port,
                        err
                    );
                    return;
                }
            };
            info!(logger, "try to connect to agent-log");

            // A late log listener may need more time, but it may also be disabled.
            let mut retries_left = 2;
            let stream = loop {
                match sock.connect(&config).await {
                    Ok(stream) => break stream,
                    Err(err) if retries_left > 0 && err.is::<sock::Retryable>() => {
                        retries_left -= 1;
                        warn!(
                            logger,
                            "agent-log connection timed out, retrying: {:#}", err
                        );
                    }
                    Err(err) => {
                        warn!(logger, "failed to connect agent-log, err: {:?}", err);
                        return;
                    }
                }
            };

            info!(logger, "connected to agent-log successfully");
            let stream = BufReader::new(stream);
            let mut lines = stream.lines();
            while let Ok(Some(l)) = lines.next_line().await {
                match parse_agent_log_level(&l) {
                    LOG_LEVEL_TRACE => trace!(sl!(), "{}", l),
                    LOG_LEVEL_DEBUG => debug!(sl!(), "{}", l),
                    LOG_LEVEL_WARNING => warn!(sl!(), "{}", l),
                    LOG_LEVEL_ERROR => error!(sl!(), "{}", l),
                    LOG_LEVEL_CRITICAL => crit!(sl!(), "{}", l),
                    _ => info!(sl!(), "{}", l),
                }
            }
        });
        self.task_handler = Some(task_handler);
        Ok(())
    }
}

impl Drop for LogForwarder {
    fn drop(&mut self) {
        self.stop();
    }
}

pub fn parse_agent_log_level(s: &str) -> &str {
    let v: serde_json::Result<serde_json::Value> = serde_json::from_str(s);
    match v {
        Err(_err) => LOG_LEVEL_INFO,
        Ok(val) => {
            match &val["level"] {
                serde_json::Value::String(s) => match s.as_str() {
                    LOG_LEVEL_TRACE => LOG_LEVEL_TRACE,
                    LOG_LEVEL_DEBUG => LOG_LEVEL_DEBUG,
                    LOG_LEVEL_WARNING => LOG_LEVEL_WARNING,
                    LOG_LEVEL_ERROR => LOG_LEVEL_ERROR,
                    LOG_LEVEL_CRITICAL => LOG_LEVEL_CRITICAL,
                    _ => LOG_LEVEL_INFO, // info or other values will return info,
                },
                _ => LOG_LEVEL_INFO, // info or other values will return info,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::parse_agent_log_level;

    #[tokio::test]
    async fn retries_timed_out_log_handshake() {
        check_timed_out_log_handshake(b"").await;
    }

    #[tokio::test]
    async fn retries_when_listener_misses_first_budget() {
        use std::time::Duration;
        use tokio::net::UnixListener;

        let path = std::env::temp_dir().join(format!("kata-late-log-{}.sock", std::process::id()));
        let mut forwarder = super::LogForwarder::new();
        let address = format!("hvsock://{}", path.display());
        let config = crate::sock::ConnectConfig::new(10, 10_000);
        forwarder.start(&address, 1025, config).await.unwrap();
        tokio::time::sleep(Duration::from_millis(10_500)).await;
        let listener = UnixListener::bind(&path).unwrap();
        tokio::time::timeout(Duration::from_secs(2), listener.accept())
            .await
            .unwrap()
            .unwrap();
        std::fs::remove_file(path).unwrap();
    }

    #[tokio::test]
    async fn partial_ack_timeout_is_not_replayed() {
        check_timed_out_log_handshake(b"OK 4").await;
    }

    async fn check_timed_out_log_handshake(prefix: &[u8]) {
        use std::time::Duration;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::UnixListener;
        use tokio::time::timeout;

        let path = std::env::temp_dir().join(format!(
            "kata-log-timeout-{}-{}.sock",
            std::process::id(),
            prefix.len()
        ));
        let listener = UnixListener::bind(&path).unwrap();
        let mut forwarder = super::LogForwarder::new();
        let address = format!("hvsock://{}", path.display());
        let config = crate::sock::ConnectConfig::new(10, 10_000);
        forwarder.start(&address, 1025, config).await.unwrap();

        timeout(Duration::from_secs(15), async {
            let mut command = [0; 13];
            let (mut first, _) = listener.accept().await.unwrap();
            first.read_exact(&mut command).await.unwrap();
            assert_eq!(&command, b"connect 1025\n");
            first.write_all(prefix).await.unwrap();
            assert_eq!(first.read(&mut command).await.unwrap(), 0);

            if !prefix.is_empty() {
                forwarder.task_handler.take().unwrap().await.unwrap();
                assert!(timeout(Duration::from_millis(100), listener.accept())
                    .await
                    .is_err());
                return;
            }

            let (mut second, _) = listener.accept().await.unwrap();
            second.read_exact(&mut command).await.unwrap();
            assert_eq!(&command, b"connect 1025\n");
            // Stopping during the next handshake must close the new socket.
            forwarder.stop();
            assert_eq!(second.read(&mut command).await.unwrap(), 0);
        })
        .await
        .unwrap();
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn test_parse_agent_log_level() {
        let cases = vec![
            // normal cases
            (
                r#"{"msg":"child exited unexpectedly","level":"TRCE"}"#,
                super::LOG_LEVEL_TRACE,
            ),
            (
                r#"{"msg":"child exited unexpectedly","level":"DEBG"}"#,
                super::LOG_LEVEL_DEBUG,
            ),
            (
                r#"{"msg":"child exited unexpectedly","level":"INFO"}"#,
                super::LOG_LEVEL_INFO,
            ),
            (
                r#"{"msg":"child exited unexpectedly","level":"WARN"}"#,
                super::LOG_LEVEL_WARNING,
            ),
            (
                r#"{"msg":"child exited unexpectedly","level":"ERRO"}"#,
                super::LOG_LEVEL_ERROR,
            ),
            (
                r#"{"msg":"child exited unexpectedly","level":"CRIT"}"#,
                super::LOG_LEVEL_CRITICAL,
            ),
            (
                r#"{"msg":"child exited unexpectedly","level":"abc"}"#,
                super::LOG_LEVEL_INFO,
            ),
            // exception cases
            (r#"{"not a valid json struct"}"#, super::LOG_LEVEL_INFO),
            ("not a valid json struct", super::LOG_LEVEL_INFO),
        ];

        for case in cases.iter() {
            let s = case.0;
            let result = parse_agent_log_level(s);
            let excepted = case.1;
            assert_eq!(result, excepted);
        }
    }
}
