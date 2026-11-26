// Copyright (c) 2019-2022 Alibaba Cloud
// Copyright (c) 2019-2022 Ant Group
//
// SPDX-License-Identifier: Apache-2.0
//

use std::collections::HashMap;
use std::time::Duration;
use std::{fs::File, os::unix::fs::OpenOptionsExt, sync::Arc};

use agent::Agent;
use anyhow::{Context, Result};
use awaitgroup::{WaitGroup, Worker as WaitGroupWorker};
use common::{
    error::{is_no_such_process_error, Error},
    types::{ContainerProcess, ProcessExitStatus, ProcessStateInfo, ProcessStatus, PID},
};
use nix::sys::signal::Signal;
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};
use tokio::sync::{watch, RwLock};
use tokio::task::JoinHandle;

use super::container::Container;
use super::io::{BinaryLogger, ContainerIo, PassfdIo, ShimIo};
use super::{convert_agent_error, logger_with_process};
use crate::UNKNOWN_EXIT_STATUS;

const FAILED_START_WAIT_RETRY_INTERVAL: Duration = Duration::from_secs(1);

pub type ProcessWatcher = (
    Option<watch::Receiver<bool>>,
    Arc<RwLock<ProcessExitStatus>>,
);

#[derive(Debug, PartialEq)]
enum StdIoType {
    Stdin,
    Stdout,
    Stderr,
}

#[derive(Debug)]
pub struct Process {
    pub process: ContainerProcess,
    pub pid: u32,
    logger: slog::Logger,
    pub bundle: String,

    pub stdin: Option<String>,
    pub stdout: Option<String>,
    pub stderr: Option<String>,

    // In linux, when a FIFO is opened and there are no writers, the reader
    // will continuously receive the HUP event. This can be problematic.
    // To avoid this problem, we open stdin in write mode and keep the stdin-writer
    pub stdin_w: Option<File>,
    // We need to open the stdout as the read mode and keep the open endpoint
    // until the process is delete. otherwise,
    // the process would exit before the containerd side open and read
    // the stdout fifo, thus Kata would write all of the stdout contents into
    // the stdout fifo and then closed the write endpoint. Then, containerd
    // open the stdout fifo and try to read, since the write side had closed,
    // thus containerd would block on the read forever.
    // Here we keep the stdout/stderr read endpoint File in the process struct,
    // which would be destroied when containerd send the delete rpc call,
    // at this time the containerd had waited the stdout read return, thus it
    // can make sure the contents in the stdout/stderr fifo wouldn't be lost.
    pub stdout_r: Option<File>,
    // The purpose is the same as stdout_r
    pub stderr_r: Option<File>,

    pub terminal: bool,

    pub height: u32,
    pub width: u32,
    pub status: Arc<RwLock<ProcessStatus>>,

    pub exit_status: Arc<RwLock<ProcessExitStatus>>,
    pub exit_watcher_rx: Option<watch::Receiver<bool>>,
    pub exit_watcher_tx: Option<watch::Sender<bool>>,

    // io streams using vsock fd passthrough feature
    pub passfd_io: Option<PassfdIo>,

    failed_start_wait: Option<ScopedTask>,
}

/// A task that is aborted when its owner drops it.
#[derive(Debug)]
pub(crate) struct ScopedTask(JoinHandle<()>);

impl ScopedTask {
    pub(crate) fn is_finished(&self) -> bool {
        self.0.is_finished()
    }
}

impl Drop for ScopedTask {
    fn drop(&mut self) {
        self.0.abort();
    }
}

fn open_fifo(path: &str, is_read: bool, is_write: bool) -> Result<File> {
    let file = std::fs::OpenOptions::new()
        .read(is_read)
        .write(is_write)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)?;

    Ok(file)
}

fn open_fifo_read(path: &str) -> Result<File> {
    open_fifo(path, true, false)
}

fn open_fifo_write(path: &str) -> Result<File> {
    open_fifo(path, false, true)
}

fn is_binary_stdio(value: &str) -> bool {
    url::Url::parse(value)
        .map(|uri| uri.scheme() == "binary")
        .unwrap_or(false)
}

impl Process {
    pub fn new(
        process: &ContainerProcess,
        pid: u32,
        bundle: &str,
        stdin: Option<String>,
        stdout: Option<String>,
        stderr: Option<String>,
        terminal: bool,
    ) -> Process {
        let (sender, receiver) = watch::channel(false);

        Process {
            process: process.clone(),
            pid,
            logger: logger_with_process(process),
            bundle: bundle.to_string(),
            stdin,
            stdout,
            stderr,
            stdin_w: None,
            stdout_r: None,
            stderr_r: None,
            terminal,
            height: 0,
            width: 0,
            status: Arc::new(RwLock::new(ProcessStatus::Created)),
            exit_status: Arc::new(RwLock::new(ProcessExitStatus::new())),
            exit_watcher_rx: Some(receiver),
            exit_watcher_tx: Some(sender),
            passfd_io: None,
            failed_start_wait: None,
        }
    }

    pub fn pre_fifos_open(&mut self) -> Result<()> {
        if let Some(ref stdout) = self.stdout {
            if !is_binary_stdio(stdout) {
                self.stdout_r = Some(open_fifo_read(stdout).context("open stdout")?);
            }
        }

        if !self.terminal {
            if let Some(ref stderr) = self.stderr {
                if !is_binary_stdio(stderr) {
                    self.stderr_r = Some(open_fifo_read(stderr).context("open stderr")?);
                }
            }
        }

        Ok(())
    }

    pub fn post_fifos_open(&mut self) -> Result<()> {
        if let Some(ref stdin) = self.stdin {
            self.stdin_w = Some(open_fifo_write(stdin)?);
        }
        Ok(())
    }

    /// Init the `passfd_io` struct and vsock connections for io to the agent.
    pub async fn passfd_io_init(&mut self, hvsock_uds_path: &str, passfd_port: u32) -> Result<()> {
        info!(self.logger, "passfd io init");

        // Binary loggers need the host shim to feed their pipes, so this
        // process uses the legacy agent streams instead of passfd.
        if self.stdout.as_deref().is_some_and(is_binary_stdio)
            || self.stderr.as_deref().is_some_and(is_binary_stdio)
        {
            info!(self.logger, "binary logger disables passfd io");
            return Ok(());
        }

        let mut passfd_io =
            PassfdIo::new(self.stdin.clone(), self.stdout.clone(), self.stderr.clone()).await;

        self.pre_fifos_open()?;
        passfd_io
            .open_and_passfd(hvsock_uds_path, passfd_port, self.terminal)
            .await
            .context("passfd connect")?;
        self.post_fifos_open()?;

        self.passfd_io = Some(passfd_io);

        Ok(())
    }

    /// (After process started) Send a WaitProcessRequest to agent in the
    /// seperate thread.
    /// This function is only used in passfd io mode.
    pub async fn passfd_io_wait(
        &mut self,
        containers: Arc<RwLock<HashMap<String, Container>>>,
        agent: Arc<dyn Agent>,
    ) -> Result<()> {
        let logger = self.logger.clone();
        info!(logger, "start passfd io wait");
        let process = self.process.clone();
        let exit_status = self.exit_status.clone();
        let exit_notifier = self.exit_watcher_tx.take();
        let status = self.status.clone();

        tokio::spawn(async move {
            let req = agent::WaitProcessRequest {
                process_id: process.clone().into(),
            };

            info!(logger, "begin passfd io wait process");
            // An unknown exit must still trigger cleanup without reporting success.
            let exit_code = match agent.wait_process(req).await {
                Ok(ret) => {
                    info!(
                        logger,
                        "end passfd io wait process exit code {}", ret.status
                    );
                    ret.status
                }
                Err(e) => {
                    error!(logger, "failed to passfd io wait process {:?}", e);
                    UNKNOWN_EXIT_STATUS
                }
            };

            let containers = containers.read().await;
            let container_id = &process.container_id.container_id;
            if let Some(c) = containers.get(container_id) {
                if let Err(err) = c.stop_process(&process).await {
                    error!(
                        logger,
                        "Failed to stop process, process = {:?}, err = {:?}", process, err
                    );
                }
            } else {
                error!(
                    logger,
                    "Failed to stop process, since container {} not found", container_id
                );
            }

            let mut exit_status = exit_status.write().await;
            exit_status.update_exit_code(exit_code);
            drop(exit_status);

            let mut status = status.write().await;
            *status = ProcessStatus::Stopped;
            drop(status);

            drop(exit_notifier);
            info!(logger, "end passfd io wait thread");
        });
        Ok(())
    }

    pub async fn start_io_and_wait(
        &mut self,
        containers: Arc<RwLock<HashMap<String, Container>>>,
        agent: Arc<dyn Agent>,
        container_io: ContainerIo,
    ) -> Result<()> {
        info!(self.logger, "start io and wait");

        self.pre_fifos_open()?;
        // new shim io
        let shim_io = ShimIo::new(
            &self.stdin,
            &self.stdout,
            &self.stderr,
            self.process.container_id(),
            &std::env::var("NAMESPACE").unwrap_or_default(),
        )
        .await
        .context("new shim io")?;
        self.post_fifos_open()?;

        // start io copy for stdin
        if let Some(stdin) = shim_io.stdin {
            self.run_io_copy(StdIoType::Stdin, None, stdin, container_io.stdin)
                .await?;
        }

        // prepare for wait group for stdout, stderr
        let wg = WaitGroup::new();
        let wgw = wg.worker();

        // start io copy for stdout
        if let Some(stdout) = shim_io.stdout {
            self.run_io_copy(
                StdIoType::Stdout,
                Some(wgw.clone()),
                container_io.stdout,
                stdout,
            )
            .await?;
        }

        // start io copy for stderr
        if !self.terminal {
            if let Some(stderr) = shim_io.stderr {
                self.run_io_copy(StdIoType::Stderr, Some(wgw), container_io.stderr, stderr)
                    .await?;
            }
        }

        self.run_io_wait(containers, agent, wg, shim_io.binary_logger)
            .await
            .context("run io thread")?;
        Ok(())
    }

    async fn run_io_copy(
        &self,
        io_type: StdIoType,
        wgw: Option<WaitGroupWorker>,
        mut reader: Box<dyn AsyncRead + Send + Unpin>,
        mut writer: Box<dyn AsyncWrite + Send + Unpin>,
    ) -> Result<()> {
        let io_name = format!("{io_type:?}");

        info!(self.logger, "run_io_copy[{}] starts", io_name);
        let logger = self.logger.new(o!("io_name" => io_name.clone()));

        tokio::spawn(async move {
            match tokio::io::copy(&mut reader, &mut writer).await {
                Err(e) => {
                    warn!(
                        logger,
                        "run_io_copy[{}]: failed to copy stream: {}", io_name, e
                    );
                }
                Ok(length) => {
                    info!(
                        logger,
                        "run_io_copy[{}]: stop to copy stream length {}", io_name, length
                    );
                    // Send EOF to agent by calling rpc write_stdin with 0 length data
                    if io_type == StdIoType::Stdin {
                        writer
                            .shutdown()
                            .await
                            .map_err(|e| {
                                error!(
                                    logger,
                                    "run_io_copy[{}]: failed to shutdown: {:?}", io_name, e
                                );
                                e
                            })
                            .ok();
                    }
                }
            };

            // Close the destination before notifying the waiter. Binary
            // loggers must see pipe EOF before their shutdown signal.
            drop(writer);
            if let Some(w) = wgw {
                w.done()
            }
        });

        Ok(())
    }

    /// A container is considered exited once its IO ended.
    /// This function waits for IO to end. And then, do some cleanup
    /// things.
    async fn run_io_wait(
        &mut self,
        containers: Arc<RwLock<HashMap<String, Container>>>,
        agent: Arc<dyn Agent>,
        mut wg: WaitGroup,
        binary_logger: Option<BinaryLogger>,
    ) -> Result<()> {
        let logger = self.logger.clone();
        info!(logger, "start run io wait");
        let process = self.process.clone();
        let exit_status = self.exit_status.clone();
        let exit_notifier = self.exit_watcher_tx.take();
        let status = self.status.clone();

        tokio::spawn(async move {
            // wait on all of the container's io stream terminated
            info!(logger, "begin wait group io");
            wg.wait().await;
            info!(logger, "end wait group for io");

            if let Some(binary_logger) = binary_logger {
                binary_logger.shutdown().await;
            }

            let req = agent::WaitProcessRequest {
                process_id: process.clone().into(),
            };

            info!(logger, "begin wait process");
            // If wait_process fails (e.g., VM died), we still set status to Stopped
            // This ensures that subsequent Kill() calls see the process as already stopped and return success.
            let exit_code = match agent.wait_process(req).await {
                Ok(ret) => {
                    info!(logger, "end wait process exit code {}", ret.status);
                    ret.status
                }
                Err(e) => {
                    // Don't return early - continue to set status to Stopped.
                    // Use UNKNOWN_EXIT_STATUS (255) to match containerd's convention.
                    error!(logger, "failed to wait process {:?}", e);
                    UNKNOWN_EXIT_STATUS
                }
            };

            let containers = containers.read().await;
            let container_id = &process.container_id.container_id;
            if let Some(c) = containers.get(container_id) {
                if let Err(err) = c.stop_process(&process).await {
                    error!(
                        logger,
                        "Failed to stop process, process = {:?}, err = {:?}", process, err
                    );
                }
            } else {
                error!(
                    logger,
                    "Failed to stop process, since container {} not found", container_id
                );
            }

            let mut exit_status = exit_status.write().await;
            exit_status.update_exit_code(exit_code);
            drop(exit_status);

            let mut status = status.write().await;
            *status = ProcessStatus::Stopped;
            drop(status);

            drop(exit_notifier);
            info!(logger, "end io wait thread");
        });
        Ok(())
    }

    pub fn fetch_exit_watcher(&self) -> Result<ProcessWatcher> {
        Ok((self.exit_watcher_rx.clone(), self.exit_status.clone()))
    }

    pub async fn state(&self) -> Result<ProcessStateInfo> {
        let exit_status = self.exit_status.read().await;
        Ok(ProcessStateInfo {
            container_id: self.process.container_id.container_id.clone(),
            exec_id: self.process.exec_id.clone(),
            pid: PID { pid: self.pid },
            bundle: self.bundle.clone(),
            stdin: self.stdin.clone(),
            stdout: self.stdout.clone(),
            stderr: self.stderr.clone(),
            terminal: self.terminal,
            status: self.get_status().await,
            exit_status: exit_status.exit_code,
            exited_at: exit_status.exit_time,
        })
    }

    pub async fn stop(&mut self) {
        let mut status = self.status.write().await;
        *status = ProcessStatus::Stopped;
    }

    pub async fn check_start(&self) -> Result<()> {
        let status = self.get_status().await;
        if status != ProcessStatus::Created {
            return Err(Error::FailedPrecondition(format!(
                "cannot start process in state {:?}",
                status
            ))
            .into());
        }
        // Kill can install a waiter while a container is still Created.
        if self.exit_watcher_tx.is_none() {
            return Err(Error::FailedPrecondition(
                "cannot start process after exit wait has begun".to_owned(),
            )
            .into());
        }
        Ok(())
    }

    // A failed start has no wait task to record an exit or notify Wait callers.
    // The caller determines guest state from the startup and cleanup outcomes.
    pub async fn fail_start(&mut self, guest_status: ProcessStatus) {
        self.exit_status
            .write()
            .await
            .update_exit_code(UNKNOWN_EXIT_STATUS);
        self.set_status(guest_status).await;
        self.passfd_io.take();
        self.exit_watcher_tx.take();
    }

    /// `kill_confirmed` tells whether the cleanup SIGKILL reached the guest.
    pub async fn fail_exec_start(&mut self, agent: Arc<dyn Agent>, kill_confirmed: bool) {
        let guest_started = self.get_status().await == ProcessStatus::Running;
        let status = if guest_started {
            ProcessStatus::Running
        } else {
            ProcessStatus::Stopped
        };
        self.fail_start(status).await;
        if !guest_started {
            return;
        }

        // Signaling is not proof of exit. Reap the guest even though Wait has
        // already received the failed-start result, without replacing that result.
        // Delete can remove this process once Wait returns, leaving Kill nothing
        // to address, so this task also retries the kill until it is confirmed.
        let process = self.process.clone();
        let status = self.status.clone();
        let logger = self.logger.clone();
        self.failed_start_wait = Some(ScopedTask(tokio::spawn(async move {
            let mut killed = kill_confirmed;
            loop {
                if !killed {
                    let request = agent::SignalProcessRequest {
                        process_id: process.clone().into(),
                        signal: Signal::SIGKILL as u32,
                    };
                    match agent
                        .signal_process(request)
                        .await
                        .map_err(convert_agent_error)
                    {
                        Ok(_) => killed = true,
                        Err(err) if is_no_such_process_error(&err) => break,
                        Err(err) => {
                            warn!(logger, "failed to stop exec after start failure: {:?}", err);
                            // Waiting would block on a live guest; retry the kill first.
                            tokio::time::sleep(FAILED_START_WAIT_RETRY_INTERVAL).await;
                            continue;
                        }
                    }
                }
                let request = agent::WaitProcessRequest {
                    process_id: process.clone().into(),
                };
                match agent
                    .wait_process(request)
                    .await
                    .map_err(convert_agent_error)
                {
                    Ok(_) => break,
                    Err(err) if is_no_such_process_error(&err) => break,
                    Err(err) => {
                        warn!(
                            logger,
                            "failed to wait for exec after start failure: {:?}", err
                        );
                        // A transport failure does not prove that the guest exited.
                        // Keep it killable and retry until exit can be confirmed.
                        tokio::time::sleep(FAILED_START_WAIT_RETRY_INTERVAL).await;
                    }
                }
            }
            *status.write().await = ProcessStatus::Stopped;
        })));
    }

    /// Hand over a failed start's reaper that has not finished yet, so that it
    /// can outlive this process entry.
    pub(crate) fn take_failed_start_wait(&mut self) -> Option<ScopedTask> {
        self.failed_start_wait
            .take()
            .filter(|task| !task.is_finished())
    }

    /// Close the stdin of the process in container.
    pub async fn close_io(&mut self, _agent: Arc<dyn Agent>) {
        // Close the stdin writer keeper so that
        // the end signal could be received in the read side
        self.stdin_w.take();

        // The stdin will be closed when EOF is got in rpc `read_stdout` of agent
        // so we will not call agent.close_stdin anymore.
    }

    pub async fn get_status(&self) -> ProcessStatus {
        let status = self.status.read().await;
        *status
    }

    pub async fn set_status(&self, new_status: ProcessStatus) {
        let mut status = self.status.write().await;
        *status = new_status;
    }
}

#[cfg(test)]
mod tests {
    use super::is_binary_stdio;
    use super::*;

    #[tokio::test]
    async fn failed_start_notifies_existing_and_future_waiters() {
        for exec_id in ["", "exec"] {
            let id = ContainerProcess::new("start-test", exec_id).unwrap();
            let mut process = Process::new(&id, 0, "", None, None, None, false);
            process.check_start().await.unwrap();
            let (watcher, exit_status) = process.fetch_exit_watcher().unwrap();
            let mut watcher = watcher.unwrap();

            process.fail_start(ProcessStatus::Stopped).await;
            tokio::time::timeout(std::time::Duration::from_secs(1), watcher.changed())
                .await
                .expect("existing Wait did not finish")
                .unwrap_err();
            assert_eq!(process.get_status().await, ProcessStatus::Stopped);
            assert!(process.check_start().await.is_err());
            let exit_status = exit_status.read().await;
            assert_eq!(exit_status.exit_code, UNKNOWN_EXIT_STATUS);
            assert!(exit_status.exit_time.is_some());
            let (watcher, _) = process.fetch_exit_watcher().unwrap();
            assert!(watcher.unwrap().has_changed().is_err());
        }
    }

    #[tokio::test]
    async fn start_requires_created_state() {
        for exec_id in ["", "exec"] {
            let id = ContainerProcess::new("start-test", exec_id).unwrap();
            let process = Process::new(&id, 0, "", None, None, None, false);
            process.check_start().await.unwrap();
            for status in [
                ProcessStatus::Unknown,
                ProcessStatus::Running,
                ProcessStatus::Stopped,
                ProcessStatus::Paused,
                ProcessStatus::Pausing,
            ] {
                process.set_status(status).await;
                let err = process.check_start().await.unwrap_err();
                assert!(matches!(
                    err.downcast_ref::<Error>(),
                    Some(Error::FailedPrecondition(_))
                ));
                assert_eq!(process.get_status().await, status);
                assert!(process.exit_status.read().await.exit_time.is_none());
            }
        }
    }

    #[tokio::test]
    async fn start_after_wait_begins_is_a_failed_precondition() {
        let id = ContainerProcess::new("start-test", "").unwrap();
        let mut process = Process::new(&id, 0, "", None, None, None, false);
        let _notifier = process.exit_watcher_tx.take();
        let err = process.check_start().await.unwrap_err();
        assert!(matches!(
            err.downcast_ref::<Error>(),
            Some(Error::FailedPrecondition(_))
        ));
        assert_eq!(process.get_status().await, ProcessStatus::Created);
        assert!(process.exit_status.read().await.exit_time.is_none());
    }

    #[test]
    fn identifies_binary_logger_uri() {
        assert!(is_binary_stdio(
            "binary:///usr/bin/logger?config=%2Frun%2Flog.json"
        ));
        assert!(!is_binary_stdio("/run/containerd/io/stdout"));
        assert!(!is_binary_stdio("file:///run/container.log"));
    }

    #[tokio::test]
    async fn test_passfd_io_wait_agent_error() {
        use super::*;
        use std::time::Duration;

        let container_process = ContainerProcess::new("container", "").unwrap();
        let mut process = Process::new(&container_process, 0, "", None, None, None, false);
        let (watcher, exit_status) = process.fetch_exit_watcher().unwrap();
        let agent: Arc<dyn Agent> = Arc::new(agent::kata::KataAgent::new(Default::default()));

        process
            .passfd_io_wait(Arc::new(RwLock::new(HashMap::new())), agent)
            .await
            .unwrap();
        let mut watcher = watcher.unwrap();
        tokio::time::timeout(Duration::from_secs(30), watcher.changed())
            .await
            .expect("the exit is reported")
            .unwrap_err();

        assert_eq!(exit_status.read().await.exit_code, UNKNOWN_EXIT_STATUS);
        assert_eq!(process.get_status().await, ProcessStatus::Stopped);
    }
}
