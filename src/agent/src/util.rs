// Copyright (c) 2021 Intel Corporation
//
// SPDX-License-Identifier: Apache-2.0
//

use anyhow::anyhow;
use futures::StreamExt;
use std::io;
use std::io::ErrorKind;
use std::os::unix::io::{FromRawFd, RawFd};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::watch::Receiver;
use tokio_vsock::{Incoming, VsockListener};
use tracing::instrument;

// Size of I/O read buffer
const BUF_SIZE: usize = 8192;
const LOG_ACCEPT_RETRY_DELAY: tokio::time::Duration = tokio::time::Duration::from_millis(100);

// Interruptable I/O copy using readers and writers
// (an interruptable version of "io::copy()").
pub async fn interruptable_io_copier<R, W>(
    mut reader: R,
    mut writer: W,
    mut shutdown: Receiver<bool>,
) -> io::Result<u64>
where
    R: tokio::io::AsyncRead + Unpin + Sized,
    W: tokio::io::AsyncWrite + Unpin + Sized,
{
    let mut total_bytes: u64 = 0;

    let mut buf: [u8; BUF_SIZE] = [0; BUF_SIZE];

    loop {
        tokio::select! {
            _ = shutdown.changed() => {
                eprintln!("INFO: interruptable_io_copier: got shutdown request");
                break;
            },

            result = reader.read(&mut buf) => {
                let bytes = match result {
                    Ok(0) => return Ok(total_bytes),
                    Ok(len) => len,
                    Err(ref e) if e.kind() == ErrorKind::Interrupted => continue,
                    Err(e) => return Err(e),
                };

                total_bytes += bytes as u64;

                // Actually copy the data ;)
                writer.write_all(&buf[..bytes]).await?;
            },
        };
    }

    Ok(total_bytes)
}

#[instrument]
pub fn get_vsock_incoming(fd: RawFd) -> Incoming {
    unsafe { VsockListener::from_raw_fd(fd).incoming() }
}

pub fn merge<T>(v1: &mut Option<Vec<T>>, v2: &Option<Vec<T>>) -> Option<Vec<T>>
where
    T: Clone,
{
    let mut result = v1.clone().map(|mut vec| {
        if let Some(ref other) = v2 {
            vec.extend(other.iter().cloned());
        }
        vec
    });

    if result.is_none() {
        result.clone_from(v2);
    }

    result
}

pub(super) async fn forward_vsock_logs<R, I, W>(
    reader: &mut R,
    incoming: &mut I,
    mut shutdown: Receiver<bool>,
) -> anyhow::Result<()>
where
    R: AsyncBufRead + Unpin + ?Sized,
    I: futures::Stream<Item = io::Result<W>> + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut pending = Vec::new();
    // Back off only the listener. An active stream can still forward logs.
    let incoming = incoming
        .filter_map(|accepted| async move {
            match accepted {
                Ok(stream) => Some(stream),
                Err(err) => {
                    eprintln!("WARN: agent log vsock accept failed: {err}");
                    tokio::time::sleep(LOG_ACCEPT_RETRY_DELAY).await;
                    None
                }
            }
        })
        .fuse();
    tokio::pin!(incoming);

    loop {
        let accepted = tokio::select! {
            _ = shutdown.changed() => {
                drain_log_pipe(reader, &mut pending).await?;
                return Ok(());
            }
            accepted = incoming.next() => accepted,
        };

        let mut stream = accepted.ok_or_else(|| anyhow!("guest log vsock listener ended"))?;

        match forward_log_records(reader, &mut stream, &mut incoming, &mut shutdown, &mut pending).await {
            Ok(()) => return Ok(()),
            Err(err) => eprintln!(
                "WARN: agent log vsock connection ended with {} pending bytes, waiting for reconnect: {err}",
                pending.len()
            ),
        }
    }
}

/// Copy complete log records across reconnecting writers.
///
/// If a write fails after accepting a prefix, replay the entire
/// record on the next connection to preserve record boundaries.
async fn forward_log_records<R, W>(
    reader: &mut R,
    writer: &mut W,
    incoming: &mut (impl futures::Stream<Item = W> + Unpin),
    shutdown: &mut Receiver<bool>,
    pending: &mut Vec<u8>,
) -> io::Result<()>
where
    R: AsyncBufRead + Unpin + ?Sized,
    W: AsyncWrite + Unpin,
{
    loop {
        if pending.is_empty() {
            // Keep reading the same record across idle connection changes.
            loop {
                // Prefer queued log records and accept a replacement stream
                // while waiting for more log data.
                tokio::select! {
                    biased;
                    _ = shutdown.changed() => {
                        return drain_log_pipe(reader, pending).await;
                    }
                    result = reader.read_until(b'\n', pending) => match result {
                        Ok(0) if pending.is_empty() => return Ok(()),
                        Ok(_) => break,
                        Err(ref err) if err.kind() == ErrorKind::Interrupted => continue,
                        Err(err) => return Err(err),
                    },
                    Some(stream) = incoming.next() => *writer = stream,
                }
            }
        }

        tokio::select! {
            _ = shutdown.changed() => {
                return drain_log_pipe(reader, pending).await;
            }
            result = writer.write_all(pending.as_slice()) => match result {
                Ok(()) if pending.capacity() > BUF_SIZE => *pending = Vec::new(),
                Ok(()) => pending.clear(),
                Err(ref err) if err.kind() == ErrorKind::Interrupted => continue,
                Err(err) => return Err(err),
            }
        }
    }
}

/// Discard queued logs while allowing the logger pipe writer to close.
async fn drain_log_pipe<R>(reader: &mut R, pending: &mut Vec<u8>) -> io::Result<()>
where
    R: tokio::io::AsyncRead + Unpin + ?Sized,
{
    if !pending.is_empty() {
        eprintln!(
            "WARN: discarding {} pending guest log bytes during shutdown",
            pending.len()
        );
        pending.clear();
    }

    let mut sink = tokio::io::sink();
    loop {
        match tokio::io::copy(reader, &mut sink).await {
            Ok(_) => return Ok(()),
            Err(err) if err.kind() == ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rstest::rstest;
    use std::io;
    use std::io::Cursor;
    use std::io::Write;
    use std::pin::Pin;
    use std::sync::{Arc, Mutex};
    use std::task::{Context, Poll, Poll::Ready};
    use tokio::io::{duplex, BufReader};
    use tokio::pin;
    use tokio::select;
    use tokio::sync::watch::channel;
    use tokio::task::JoinError;
    use tokio::time::Duration;

    #[derive(Debug, Default, Clone)]
    struct BufWriter {
        data: Arc<Mutex<Vec<u8>>>,
        write_delay: Duration,
    }

    impl BufWriter {
        fn new() -> Self {
            BufWriter {
                data: Arc::new(Mutex::new(Vec::<u8>::new())),
                write_delay: Duration::new(0, 0),
            }
        }

        fn write_vec(&mut self, buf: &[u8]) -> io::Result<usize> {
            let vec_ref = self.data.clone();

            let mut vec_locked = vec_ref.lock();

            let mut v = vec_locked.as_deref_mut().unwrap();

            if self.write_delay.as_nanos() > 0 {
                std::thread::sleep(self.write_delay);
            }

            std::io::Write::write(&mut v, buf)
        }
    }

    impl Write for BufWriter {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.write_vec(buf)
        }

        fn flush(&mut self) -> io::Result<()> {
            let vec_ref = self.data.clone();

            let mut vec_locked = vec_ref.lock();

            let v = vec_locked
                .as_deref_mut()
                .map_err(|e| std::io::Error::other(e.to_string()))?;

            std::io::Write::flush(v)
        }
    }

    impl tokio::io::AsyncWrite for BufWriter {
        fn poll_write(
            mut self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<Result<usize, io::Error>> {
            let result = self.write_vec(buf);

            Ready(result)
        }

        fn poll_flush(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
        ) -> Poll<Result<(), std::io::Error>> {
            // NOP
            Ready(Ok(()))
        }

        fn poll_shutdown(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
        ) -> Poll<Result<(), std::io::Error>> {
            // NOP
            Ready(Ok(()))
        }
    }

    impl std::fmt::Display for BufWriter {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            let data_ref = self.data.clone();
            let output = data_ref.lock().unwrap();
            let s = (*output).clone();

            write!(f, "{}", String::from_utf8(s).unwrap())
        }
    }

    #[rstest]
    #[case("".into())]
    #[case("a".into())]
    #[case("foo".into())]
    #[case("b".repeat(BUF_SIZE - 1))]
    #[case("c".repeat(BUF_SIZE))]
    #[case("d".repeat(BUF_SIZE + 1))]
    #[case("e".repeat((2 * BUF_SIZE) - 1))]
    #[case("f".repeat(2 * BUF_SIZE))]
    #[case("g".repeat((2 * BUF_SIZE) + 1))]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_interruptable_io_copier_reader(#[case] reader_value: String) {
        let (tx, rx) = channel(true);
        let reader = Cursor::new(reader_value.clone());
        let writer = BufWriter::new();

        // XXX: Pass a copy of the writer to the copier to allow the
        // result of the write operation to be checked below.
        let handle = tokio::spawn(interruptable_io_copier(reader, writer.clone(), rx));

        // Allow time for the thread to be spawned.
        tokio::time::sleep(Duration::from_secs(1)).await;

        let timeout = tokio::time::sleep(Duration::from_secs(1));
        pin!(timeout);

        // Since the readers only specify a small number of bytes, the
        // copier will quickly read zero and kill the task, closing the
        // Receiver.
        assert!(tx.is_closed());

        let spawn_result: std::result::Result<std::result::Result<u64, std::io::Error>, JoinError>;

        select! {
            res = handle => spawn_result = res,
            _ = &mut timeout => panic!("timed out"),
        }

        assert!(spawn_result.is_ok());

        let result: std::result::Result<u64, std::io::Error> = spawn_result.unwrap();

        assert!(result.is_ok());

        let byte_count = result.unwrap() as usize;
        assert_eq!(byte_count, reader_value.len());

        let value = writer.to_string();
        assert_eq!(value, reader_value);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_interruptable_io_copier_eof() {
        // Create an async reader that always returns EOF
        let reader = tokio::io::empty();

        let (tx, rx) = channel(true);
        let writer = BufWriter::new();

        let handle = tokio::spawn(interruptable_io_copier(reader, writer.clone(), rx));

        // Allow time for the thread to be spawned.
        tokio::time::sleep(Duration::from_secs(1)).await;

        let timeout = tokio::time::sleep(Duration::from_secs(1));
        pin!(timeout);

        assert!(tx.is_closed());

        let spawn_result: std::result::Result<std::result::Result<u64, std::io::Error>, JoinError>;

        select! {
            res = handle => spawn_result = res,
            _ = &mut timeout => panic!("timed out"),
        }

        assert!(spawn_result.is_ok());

        let result: std::result::Result<u64, std::io::Error> = spawn_result.unwrap();

        assert!(result.is_ok());

        let byte_count = result.unwrap();
        assert_eq!(byte_count, 0);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_interruptable_io_copier_shutdown() {
        // Create an async reader that creates an infinite stream of bytes
        // (which allows us to interrupt it, since we know it is always busy ;)
        const REPEAT_CHAR: u8 = b'r';

        let reader = tokio::io::repeat(REPEAT_CHAR);

        let (tx, rx) = channel(true);
        let writer = BufWriter::new();

        let handle = tokio::spawn(interruptable_io_copier(reader, writer.clone(), rx));

        // Allow time for the thread to be spawned.
        tokio::time::sleep(Duration::from_secs(1)).await;

        let timeout = tokio::time::sleep(Duration::from_secs(1));
        pin!(timeout);

        assert!(!tx.is_closed());

        tx.send(true).expect("failed to request shutdown");

        let spawn_result: std::result::Result<std::result::Result<u64, std::io::Error>, JoinError>;

        select! {
            res = handle => spawn_result = res,
            _ = &mut timeout => panic!("timed out"),
        }

        assert!(spawn_result.is_ok());

        let result: std::result::Result<u64, std::io::Error> = spawn_result.unwrap();

        assert!(result.is_ok());

        let byte_count = result.unwrap();

        let value = writer.to_string();

        let writer_byte_count = value.len() as u64;

        assert_eq!(byte_count, writer_byte_count);

        // Remove the char used as a payload. If anything else remins,
        // something went wrong.
        let mut remainder = value;

        remainder.retain(|c| c != REPEAT_CHAR as char);

        assert_eq!(remainder.len(), 0);
    }

    // The one-byte pipe forces a partial write before the peer closes.
    async fn close_after_first_byte(mut peer: tokio::io::DuplexStream) {
        assert_eq!(peer.read_u8().await.unwrap(), "é".as_bytes()[0]);
    }

    #[tokio::test]
    async fn forward_log_records_releases_oversized_record() {
        let mut record = vec![b'x'; BUF_SIZE + 1];
        record.push(b'\n');
        let mut pending = Vec::new();
        let mut output = Vec::new();
        let (_shutdown, mut rx) = channel(false);
        forward_log_records(
            &mut record.as_slice(),
            &mut output,
            &mut futures::stream::pending(),
            &mut rx,
            &mut pending,
        )
        .await
        .unwrap();
        assert_eq!(output, record);
        assert!(pending.capacity() <= BUF_SIZE);
    }

    #[tokio::test]
    async fn forward_log_records_replays_full_record_after_partial_write() {
        let record = "é\n".as_bytes();
        let mut reader = record;
        let (mut first_writer, peer) = duplex(1);
        let (_shutdown, mut rx) = channel(false);
        let mut pending = Vec::new();
        let mut incoming = futures::stream::pending();
        let (result, ()) = tokio::join!(
            forward_log_records(
                &mut reader,
                &mut first_writer,
                &mut incoming,
                &mut rx,
                &mut pending
            ),
            close_after_first_byte(peer)
        );
        let error = result.unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::BrokenPipe);
        assert_eq!(pending, record);

        let mut second_writer = Vec::new();
        forward_log_records(
            &mut reader,
            &mut second_writer,
            &mut futures::stream::pending(),
            &mut rx,
            &mut pending,
        )
        .await
        .unwrap();

        assert!(pending.is_empty());
        assert_eq!(second_writer, record);
    }

    #[tokio::test]
    async fn forward_vsock_logs_replaces_idle_stream_and_keeps_partial_record() {
        let (mut pipe, reader) = duplex(64);
        let mut reader = BufReader::new(reader);
        let (tx, mut incoming) = futures::channel::mpsc::unbounded();
        let (_shutdown, shutdown_rx) = channel(false);
        let (first, mut old_peer) = duplex(64);
        tx.unbounded_send(Ok(first)).unwrap();
        let forward = forward_vsock_logs(&mut reader, &mut incoming, shutdown_rx);
        tokio::pin!(forward);
        assert!(futures::poll!(&mut forward).is_pending());

        // The old stream must be dropped before any log bytes arrive.
        let (second, mut peer) = duplex(64);
        tx.unbounded_send(Ok(second)).unwrap();
        assert!(futures::poll!(&mut forward).is_pending());
        let mut byte = [0];
        assert!(matches!(
            futures::poll!(Box::pin(old_peer.read(&mut byte))),
            Poll::Ready(Ok(0))
        ));

        pipe.write_all(b"part").await.unwrap();
        assert!(futures::poll!(&mut forward).is_pending());
        let (third, mut last_peer) = duplex(64);
        tx.unbounded_send(Ok(third)).unwrap();
        assert!(futures::poll!(&mut forward).is_pending());
        assert!(matches!(
            futures::poll!(Box::pin(peer.read(&mut byte))),
            Poll::Ready(Ok(0))
        ));
        assert!(futures::poll!(Box::pin(last_peer.read(&mut byte))).is_pending());

        pipe.write_all(b"ial\n").await.unwrap();
        drop(pipe);
        forward.await.unwrap();
        let mut received = Vec::new();
        last_peer.read_to_end(&mut received).await.unwrap();
        assert_eq!(received, b"partial\n");
    }

    #[tokio::test]
    async fn forward_vsock_logs_reconnects_after_write_failure() {
        let (first, peer) = duplex(1);
        let (second, mut receiver) = duplex(64);
        let mut incoming = futures::stream::iter([Ok(first), Ok(second)]);
        let mut reader = "é\nnext\n".as_bytes();
        let (_shutdown, rx) = channel(false);
        let (result, ()) = tokio::join!(
            forward_vsock_logs(&mut reader, &mut incoming, rx),
            close_after_first_byte(peer)
        );
        result.unwrap();
        let mut received = Vec::new();
        receiver.read_to_end(&mut received).await.unwrap();
        assert_eq!(received, "é\nnext\n".as_bytes());
    }

    #[tokio::test]
    async fn forward_vsock_logs_retries_after_accept_error() {
        let mut data = Vec::new();
        let err = io::Error::from_raw_os_error(libc::EMFILE);
        let mut reader = b"record\n".as_slice();
        let (_shutdown, rx) = channel(false);
        forward_vsock_logs(
            &mut reader,
            &mut futures::stream::iter([Err(err), Ok(&mut data)]),
            rx,
        )
        .await
        .unwrap();
        assert_eq!(data, b"record\n");
    }

    #[tokio::test]
    async fn drain_log_pipe_unblocks_a_full_writer() {
        let (mut reader, mut writer) = tokio::io::duplex(1);
        writer.write_all(b"x").await.unwrap();

        let drain = tokio::spawn(async move {
            let mut pending = b"pending".to_vec();
            drain_log_pipe(&mut reader, &mut pending).await.unwrap();
            pending
        });
        let write = tokio::spawn(async move {
            writer.write_all(b"tail").await.unwrap();
        });

        tokio::time::timeout(Duration::from_secs(1), write)
            .await
            .unwrap()
            .unwrap();
        let pending = tokio::time::timeout(Duration::from_secs(1), drain)
            .await
            .unwrap()
            .unwrap();

        assert!(pending.is_empty());
    }
}
