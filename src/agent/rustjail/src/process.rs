// Copyright (c) 2019 Ant Financial
//
// SPDX-License-Identifier: Apache-2.0
//

use libc::pid_t;
use std::fs::File;
use std::os::unix::io::{IntoRawFd, RawFd};
use tokio::sync::mpsc::Sender;
use tokio_vsock::VsockStream;

use nix::errno::Errno;
use nix::fcntl::{fcntl, FcntlArg, OFlag};
use nix::sys::wait::{self, WaitStatus};
use nix::unistd::{self, Pid};
use nix::Result;

use oci::Process as OCIProcess;
use oci_spec::runtime as oci;
use slog::Logger;

use crate::pipestream::PipeStream;
use awaitgroup::WaitGroup;
use std::collections::HashMap;
use std::sync::Arc;
use tokio::io::{split, AsyncReadExt, ReadHalf, WriteHalf};
use tokio::sync::Mutex;
use tokio::sync::Notify;

macro_rules! close_process_stream {
    ($self: ident, $stream:ident, $stream_type: ident) => {
        if $self.$stream.is_some() {
            $self.close_stream(StreamType::$stream_type);
            $self.$stream = None;
        }
    };
}

#[derive(Debug, PartialEq, Eq, Hash, Clone)]
pub enum StreamType {
    Stdin,
    Stdout,
    Stderr,
    TermMaster,
    ParentStdin,
    ParentStdout,
    ParentStderr,
}

// Runtime issues one read at a time per stream. A new request supersedes
// the previous reply, so a retry only needs the last completed read.
#[derive(Default)]
struct OutputReplay {
    session_id: u64,
    request_id: u64,
    data: Vec<u8>,
}

pub struct ProcessOutputReader {
    reader: ReadHalf<PipeStream>,
    replay: OutputReplay,
}

// Keep cached process output out of debug logs.
impl std::fmt::Debug for ProcessOutputReader {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.reader.fmt(f)
    }
}

impl ProcessOutputReader {
    fn new(reader: ReadHalf<PipeStream>) -> Self {
        Self {
            reader,
            replay: OutputReplay::default(),
        }
    }

    pub fn record_output(&mut self, session_id: u64, request_id: u64, data: &[u8]) {
        self.replay.session_id = session_id;
        self.replay.request_id = request_id;
        self.replay.data.clear();
        if session_id != 0 {
            self.replay.data.extend_from_slice(data);
        }
    }

    pub async fn read_replayable(
        &mut self,
        len: usize,
        session_id: u64,
        request_id: u64,
    ) -> std::io::Result<Vec<u8>> {
        let last = &self.replay;
        if session_id != 0 && last.session_id == session_id {
            let distance = request_id.wrapping_sub(last.request_id);
            if distance == 0 {
                if last.data.len() > len {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        "retry buffer too small",
                    ));
                }
                return Ok(last.data.clone());
            }
            // The shim advances one request at a time, including across wrap.
            // A delayed request must not consume bytes after a newer read.
            if distance > u64::MAX / 2 {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "stale output read request",
                ));
            }
        }

        let mut data = vec![0; len];
        let count = self.reader.read(&mut data).await?;
        data.truncate(count);

        // Record the consumed bytes before yielding or returning the reply.
        self.record_output(session_id, request_id, &data);

        Ok(data)
    }
}

type Reader = Arc<Mutex<ProcessOutputReader>>;
type Writer = Arc<Mutex<WriteHalf<PipeStream>>>;

#[derive(Debug)]
pub struct ProcessIo {
    pub stdin: Option<VsockStream>,
    pub stdout: Option<VsockStream>,
    pub stderr: Option<VsockStream>,
    // used to wait for all process outputs to be copied to the vsock streams
    // only used when tty is used.
    pub wg_output: WaitGroup,
}

impl ProcessIo {
    pub fn new(
        stdin: Option<VsockStream>,
        stdout: Option<VsockStream>,
        stderr: Option<VsockStream>,
    ) -> Self {
        ProcessIo {
            stdin,
            stdout,
            stderr,
            wg_output: WaitGroup::new(),
        }
    }
}

#[derive(Debug)]
pub struct Process {
    pub exec_id: String,
    pub stdin: Option<RawFd>,
    pub stdout: Option<RawFd>,
    pub stderr: Option<RawFd>,
    pub exit_tx: Option<tokio::sync::watch::Sender<bool>>,
    pub exit_rx: Option<tokio::sync::watch::Receiver<bool>>,
    pub extra_files: Vec<File>,
    pub term_master: Option<RawFd>,
    pub tty: bool,
    pub parent_stdin: Option<RawFd>,
    pub parent_stdout: Option<RawFd>,
    pub parent_stderr: Option<RawFd>,
    pub init: bool,
    // pid of the init/exec process. since we have no command
    // struct to store pid, we must store pid here.
    pub pid: pid_t,

    pub exit_code: i32,
    pub exit_watchers: Vec<Sender<i32>>,
    pub oci: OCIProcess,
    pub logger: Logger,
    pub term_exit_notifier: Arc<Notify>,

    readers: HashMap<StreamType, Reader>,
    writers: HashMap<StreamType, Writer>,

    pub proc_io: Option<ProcessIo>,
}

pub trait ProcessOperations {
    fn pid(&self) -> Pid;
    fn wait(&self) -> Result<WaitStatus>;
    fn signal(&self, sig: libc::c_int) -> Result<()>;
}

impl ProcessOperations for Process {
    fn pid(&self) -> Pid {
        Pid::from_raw(self.pid)
    }

    fn wait(&self) -> Result<WaitStatus> {
        wait::waitpid(Some(self.pid()), None)
    }

    fn signal(&self, sig: libc::c_int) -> Result<()> {
        let res = unsafe { libc::kill(self.pid().into(), sig) };

        Errno::result(res).map(drop)
    }
}

impl Process {
    pub fn add_exit_watcher(&mut self, watcher: Sender<i32>) {
        self.exit_watchers.retain(|watcher| !watcher.is_closed());
        self.exit_watchers.push(watcher);
    }

    pub fn new(
        logger: &Logger,
        ocip: &OCIProcess,
        id: &str,
        init: bool,
        pipe_size: i32,
        proc_io: Option<ProcessIo>,
    ) -> Result<Self> {
        let logger = logger.new(o!("subsystem" => "process"));
        let (exit_tx, exit_rx) = tokio::sync::watch::channel(false);

        let mut p = Process {
            exec_id: String::from(id),
            stdin: None,
            stdout: None,
            stderr: None,
            exit_tx: Some(exit_tx),
            exit_rx: Some(exit_rx),
            extra_files: Vec::new(),
            tty: ocip.terminal().unwrap_or_default(),
            term_master: None,
            parent_stdin: None,
            parent_stdout: None,
            parent_stderr: None,
            init,
            pid: -1,
            exit_code: 0,
            exit_watchers: Vec::new(),
            oci: ocip.clone(),
            logger: logger.clone(),
            term_exit_notifier: Arc::new(Notify::new()),
            readers: HashMap::new(),
            writers: HashMap::new(),
            proc_io,
        };

        info!(logger, "before create console socket!");

        if !p.tty {
            info!(logger, "created console socket!");

            let (stdin, pstdin) = unistd::pipe2(OFlag::O_CLOEXEC)?;
            p.parent_stdin = Some(pstdin.into_raw_fd());
            p.stdin = Some(stdin.into_raw_fd());

            // Make sure the parent stdin writer be inserted into
            // p.writes hashmap, thus the cleanup_process_stream can
            // cleanup and close the parent stdin fd.
            let _ = p.get_writer(StreamType::ParentStdin);

            // These pipes are necessary as the stdout/stderr of the child process
            // cannot be a socket. Otherwise, some images relying on the /dev/stdout(stderr)
            // and /proc/self/fd/1(2) will fail to boot as opening an existing socket
            // is forbidden by the Linux kernel.
            let (pstdout, stdout) = create_extended_pipe(OFlag::O_CLOEXEC, pipe_size)?;
            p.parent_stdout = Some(pstdout);
            p.stdout = Some(stdout);

            let (pstderr, stderr) = create_extended_pipe(OFlag::O_CLOEXEC, pipe_size)?;
            p.parent_stderr = Some(pstderr);
            p.stderr = Some(stderr);
        }
        Ok(p)
    }

    pub fn notify_term_close(&mut self) {
        let notify = self.term_exit_notifier.clone();
        notify.notify_waiters();
    }

    pub async fn close_stdin(&mut self) {
        close_process_stream!(self, term_master, TermMaster);
        close_process_stream!(self, parent_stdin, ParentStdin);
    }

    pub fn cleanup_process_stream(&mut self) {
        if let Some(proc_io) = self.proc_io.take() {
            drop(proc_io);

            return;
        }

        // legacy io mode
        close_process_stream!(self, parent_stdin, ParentStdin);
        close_process_stream!(self, parent_stdout, ParentStdout);
        close_process_stream!(self, parent_stderr, ParentStderr);
        close_process_stream!(self, term_master, TermMaster);

        self.notify_term_close();
    }

    fn get_fd(&self, stream_type: &StreamType) -> Option<RawFd> {
        match stream_type {
            StreamType::Stdin => self.stdin,
            StreamType::Stdout => self.stdout,
            StreamType::Stderr => self.stderr,
            StreamType::TermMaster => self.term_master,
            StreamType::ParentStdin => self.parent_stdin,
            StreamType::ParentStdout => self.parent_stdout,
            StreamType::ParentStderr => self.parent_stderr,
        }
    }

    fn get_stream_and_store(&mut self, stream_type: StreamType) -> Option<(Reader, Writer)> {
        let fd = self.get_fd(&stream_type)?;
        let stream = PipeStream::from_fd(fd);

        let (reader, writer) = split(stream);
        let reader = Arc::new(Mutex::new(ProcessOutputReader::new(reader)));
        let writer = Arc::new(Mutex::new(writer));

        self.readers.insert(stream_type.clone(), reader.clone());
        self.writers.insert(stream_type, writer.clone());

        Some((reader, writer))
    }

    pub fn get_reader(&mut self, stream_type: StreamType) -> Option<Reader> {
        if let Some(reader) = self.readers.get(&stream_type) {
            return Some(reader.clone());
        }

        let (reader, _) = self.get_stream_and_store(stream_type)?;
        Some(reader)
    }

    pub fn get_writer(&mut self, stream_type: StreamType) -> Option<Writer> {
        if let Some(writer) = self.writers.get(&stream_type) {
            return Some(writer.clone());
        }

        let (_, writer) = self.get_stream_and_store(stream_type)?;
        Some(writer)
    }

    fn close_stream(&mut self, stream_type: StreamType) {
        let _ = self.readers.remove(&stream_type);
        let _ = self.writers.remove(&stream_type);
    }
}

fn create_extended_pipe(flags: OFlag, pipe_size: i32) -> Result<(RawFd, RawFd)> {
    let (r, w) = unistd::pipe2(flags)?;
    if pipe_size > 0 {
        fcntl(&w, FcntlArg::F_SETPIPE_SZ(pipe_size))?;
    }
    Ok((r.into_raw_fd(), w.into_raw_fd()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn get_pipe_max_size() -> i32 {
        fs::read_to_string("/proc/sys/fs/pipe-max-size")
            .unwrap()
            .trim()
            .parse::<i32>()
            .unwrap()
    }

    fn get_pipe_size(fd: RawFd) -> i32 {
        // Adapt the raw fd returned by production code without taking ownership in this test.
        let fd = unsafe { std::os::fd::BorrowedFd::borrow_raw(fd) };
        fcntl(fd, FcntlArg::F_GETPIPE_SZ).unwrap()
    }

    #[test]
    fn test_create_extended_pipe() {
        // Test the default
        let (_r, _w) = create_extended_pipe(OFlag::O_CLOEXEC, 0).unwrap();

        // Test setting to the max size
        let max_size = get_pipe_max_size();
        let (_, w) = create_extended_pipe(OFlag::O_CLOEXEC, max_size).unwrap();
        let actual_size = get_pipe_size(w);
        assert_eq!(max_size, actual_size);
    }

    #[tokio::test]
    async fn replayed_output_does_not_consume_the_next_pipe_chunk() {
        use tokio::io::AsyncWriteExt;

        let logger = Logger::root(slog::Discard, o!());
        let mut process =
            Process::new(&logger, &OCIProcess::default(), "test", true, 4096, None).unwrap();
        let writer = process.get_writer(StreamType::Stdout).unwrap();
        let reader = process.get_reader(StreamType::ParentStdout).unwrap();

        writer
            .lock()
            .await
            .write_all(b"AAAABBBBCCCCDDDDEEEEFFFFGGGG")
            .await
            .unwrap();
        let mut reader = reader.lock().await;
        assert_eq!(reader.read_replayable(4, 1, 1).await.unwrap(), b"AAAA");
        // Repeat a request whose reply was lost.
        assert_eq!(reader.read_replayable(4, 1, 1).await.unwrap(), b"AAAA");
        assert_eq!(reader.read_replayable(4, 1, 2).await.unwrap(), b"BBBB");
        let stale = reader.read_replayable(4, 1, 1).await;
        assert!(stale.is_err(), "stale read returned {:?}", stale);
        assert_eq!(reader.read_replayable(4, 1, 3).await.unwrap(), b"CCCC");
        // A different session does not inherit the previous reply.
        assert_eq!(reader.read_replayable(4, 2, 3).await.unwrap(), b"DDDD");
        // The shim's request counter wraps from u64::MAX to zero.
        assert_eq!(
            reader.read_replayable(4, 3, u64::MAX).await.unwrap(),
            b"EEEE"
        );
        assert_eq!(reader.read_replayable(4, 3, 0).await.unwrap(), b"FFFF");
        assert!(reader.read_replayable(4, 3, u64::MAX).await.is_err());
        assert_eq!(reader.read_replayable(4, 3, 1).await.unwrap(), b"GGGG");
    }

    #[tokio::test]
    async fn registering_exit_watchers_prunes_cancelled_waits() {
        let logger = Logger::root(slog::Discard, o!());
        let mut process =
            Process::new(&logger, &OCIProcess::default(), "test", true, 4096, None).unwrap();
        let (live, mut receiver) = tokio::sync::mpsc::channel(1);
        process.add_exit_watcher(live);
        for _ in 0..3 {
            let (watcher, cancelled) = tokio::sync::mpsc::channel(1);
            process.add_exit_watcher(watcher);
            drop(cancelled);
            assert_eq!(process.exit_watchers.len(), 2);
        }

        process.exit_watchers[0].send(17).await.unwrap();
        assert_eq!(receiver.recv().await, Some(17));
    }

    #[tokio::test]
    async fn test_process() {
        let id = "abc123rgb";
        let init = true;
        let process = Process::new(
            &Logger::root(slog::Discard, o!("source" => "unit-test")),
            &OCIProcess::default(),
            id,
            init,
            32,
            None,
        );

        let mut process = process.unwrap();
        assert_eq!(process.exec_id, id);
        assert_eq!(process.init, init);

        // -1 by default
        assert_eq!(process.pid, -1);
        // signal to every process in the process
        // group of the calling process.
        process.pid = 0;
        assert!(process.signal(libc::SIGCONT).is_ok());
    }
}
