// Copyright (c) 2026 Ant Group
// SPDX-License-Identifier: Apache-2.0

//! Launch a guest-provided envd in the workload's context.

use std::{
    convert::Infallible,
    ffi::CString,
    fs::File,
    io::Write,
    os::{
        fd::{FromRawFd, OwnedFd},
        unix::ffi::OsStringExt,
    },
    path::Path,
};

use anyhow::{ensure, Context, Result};
use kata_types::annotations::KATA_ANNO_CFG_RUNTIME_ENVD;
use nix::{
    errno::Errno,
    fcntl::{fcntl, open, AtFlags, FcntlArg, OFlag},
    sys::{
        stat::{fstat, Mode, SFlag},
        wait::waitpid,
    },
    unistd::{dup2_stderr, dup2_stdin, dup2_stdout, execveat, fork, ForkResult},
};

use serde::Deserialize;

const ENVD_EXTENSION_PATH: &str = "/run/kata-extensions/kata-envd/bin/kata-envd";
const ENVD_GUEST_PATH: &str = "/usr/libexec/kata-containers/kata-envd";

/// Configuration for a sandbox's envd process.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EnvdAnnotation {
    /// Arguments passed to envd, excluding the executable name.
    args: Vec<String>,
}

impl EnvdAnnotation {
    /// Parse and validate an envd sandbox annotation.
    fn parse(raw: &str) -> Result<Self> {
        ensure!(
            raw.trim_start().starts_with('{'),
            "envd annotation must be a JSON object"
        );
        let config: Self = serde_json::from_str(raw).context("invalid envd annotation")?;
        ensure!(
            config.args.iter().all(|arg| !arg.contains('\0')),
            "envd args must not contain NUL"
        );
        Ok(config)
    }
}

pub(crate) struct Envd {
    binary_fd: OwnedFd,
    args: Vec<String>,
}

impl Envd {
    /// Open and validate the executable before switching to the container root.
    pub(crate) fn prepare_if_requested(spec: &oci_spec::runtime::Spec) -> Result<Option<Self>> {
        let Some(raw) = spec
            .annotations()
            .as_ref()
            .and_then(|annotations| annotations.get(KATA_ANNO_CFG_RUNTIME_ENVD))
        else {
            return Ok(None);
        };
        let config = EnvdAnnotation::parse(raw)?;
        let binary_fd =
            Self::open_binary(Path::new(ENVD_EXTENSION_PATH), Path::new(ENVD_GUEST_PATH))?;
        Ok(Some(Self {
            binary_fd,
            args: config.args,
        }))
    }

    fn open_binary(extension_path: &Path, image_path: &Path) -> Result<OwnedFd> {
        let flags = OFlag::O_PATH | OFlag::O_CLOEXEC;
        let (path, open_result) = match open(extension_path, flags, Mode::empty()) {
            Err(Errno::ENOENT) => (image_path, open(image_path, flags, Mode::empty())),
            result => (extension_path, result),
        };
        let binary_fd = open_result
            .with_context(|| format!("open envd guest executable {}", path.display()))?;
        let metadata = fstat(&binary_fd)
            .with_context(|| format!("inspect envd guest executable {}", path.display()))?;
        ensure!(
            SFlag::from_bits_truncate(metadata.st_mode) == SFlag::S_IFREG
                && metadata.st_mode & 0o111 != 0,
            "envd guest source must be a regular executable file: {}",
            path.display()
        );
        Ok(binary_fd)
    }

    /// Fork from the single-threaded init helper after container setup.
    pub(crate) fn start(self) {
        match unsafe { fork() } {
            Ok(ForkResult::Parent { .. }) => (),
            Err(err) => eprintln!("envd fork failed: {}", err),
            Ok(ForkResult::Child) => {
                // Keep exec failures visible while closing workload streams on exec.
                let error_output = fcntl(std::io::stderr(), FcntlArg::F_DUPFD_CLOEXEC(3))
                    .ok()
                    .map(|fd| unsafe { File::from_raw_fd(fd) });
                self.run_with_subreaper(error_output)
            }
        }
    }

    /// Run envd under a child subreaper that reaps its orphaned descendants.
    ///
    /// envd waits only for the processes it starts itself. In a VM their
    /// orphans are reaped by systemd as PID 1, but in a container PID 1 is the
    /// image entrypoint, which usually never waits, so every orphan would stay
    /// a zombie until the container is destroyed. This supervisor adopts them
    /// instead. It keeps neither the workload's standard streams nor the
    /// descriptors saved for envd, and it never returns.
    fn run_with_subreaper(self, mut error_output: Option<File>) -> ! {
        if let Err(err) = capctl::prctl::set_subreaper(true) {
            // A seccomp policy that rejects prctl must not keep envd from
            // starting, so fall back to the direct exec path. Its orphans then
            // stay unreaped, as they did before the subreaper existed.
            report_error(
                &mut error_output,
                format_args!("envd subreaper unavailable ({err}); starting envd directly"),
            );
            self.exec_or_exit(error_output)
        }

        // The supervisor must not keep the workload's output open.
        if let Err(err) = redirect_stdio_to_null() {
            report_error(
                &mut error_output,
                format_args!("envd start failed: redirect stdio: {err:#}"),
            );
            unsafe { libc::_exit(127) }
        }

        match unsafe { fork() } {
            Err(err) => {
                report_error(
                    &mut error_output,
                    format_args!("envd start failed: fork envd: {err}"),
                );
                unsafe { libc::_exit(127) }
            }
            // The signal mask and the SIGCHLD disposition are untouched, so
            // envd inherits the workload's signal state unchanged.
            Ok(ForkResult::Child) => self.exec_or_exit(error_output),
            Ok(ForkResult::Parent { .. }) => {
                drop(error_output);
                drop(self);
                close_extra_fds();

                loop {
                    match waitpid(None, None) {
                        Ok(_) | Err(Errno::EINTR) => {}
                        // The kernel reparents a dying process's children to the
                        // nearest subreaper before that process becomes waitable,
                        // so ECHILD means the whole envd tree is gone and reaped.
                        // Park instead of exiting, so the supervisor itself does
                        // not become a zombie of the workload.
                        Err(Errno::ECHILD) => loop {
                            std::thread::park();
                        },
                        Err(_) => unsafe { libc::_exit(127) },
                    }
                }
            }
        }
    }

    fn exec_or_exit(self, mut error_output: Option<File>) -> ! {
        let err = self.exec().unwrap_err();
        report_error(
            &mut error_output,
            format_args!("envd start failed: {err:#}"),
        );
        unsafe { libc::_exit(127) }
    }

    fn exec(&self) -> Result<Infallible> {
        let mut argv = Vec::with_capacity(self.args.len() + 1);
        argv.push(CString::new("kata-envd")?);
        for arg in &self.args {
            argv.push(CString::new(arg.as_str())?);
        }
        let env: Vec<CString> = std::env::vars_os()
            .map(|(mut key, value)| {
                key.push("=");
                key.push(value);
                CString::new(key.into_vec())
            })
            .collect::<Result<_, _>>()?;

        redirect_stdio_to_null()?;

        execveat(
            &self.binary_fd,
            CString::default().as_c_str(),
            &argv,
            &env,
            AtFlags::AT_EMPTY_PATH,
        )
        .context("execute envd by fd")
    }
}

fn report_error(error_output: &mut Option<File>, message: std::fmt::Arguments<'_>) {
    if let Some(out) = error_output {
        let _ = writeln!(out, "{message}");
    }
}

fn redirect_stdio_to_null() -> Result<()> {
    let null = File::options().read(true).write(true).open("/dev/null")?;
    dup2_stdin(&null)?;
    dup2_stdout(&null)?;
    dup2_stderr(&null)?;
    Ok(())
}

/// Close every inherited descriptor above the standard streams.
///
/// The supervisor never execs, so it would hold every descriptor it inherited
/// until the container is destroyed and keep the read end of a passfd pipe or
/// socket from ever reaching EOF. Closing them restores the `O_CLOEXEC`
/// contract the direct exec path relied on. Scanning `/proc/self/fd` needs
/// only `openat`, `newfstatat`, `getdents64` and `close`, unlike `close_range`,
/// which a strict seccomp policy may reject.
fn close_extra_fds() {
    let fds: Vec<i32> = match std::fs::read_dir("/proc/self/fd") {
        Ok(entries) => entries
            .filter_map(|entry| entry.ok()?.file_name().to_str()?.parse::<i32>().ok())
            .filter(|&fd| fd >= 3)
            .collect(),
        Err(_) => return,
    };
    // The directory handle is dropped with the iterator, so closing its own
    // descriptor again only fails with EBADF.
    for fd in fds {
        unsafe { libc::close(fd) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs,
        os::unix::fs::{MetadataExt, PermissionsExt},
    };

    fn test_envd(path: &Path, args: Vec<String>) -> Envd {
        Envd {
            binary_fd: open(path, OFlag::O_PATH | OFlag::O_CLOEXEC, Mode::empty()).unwrap(),
            args,
        }
    }

    #[test]
    fn rejects_malformed_or_incomplete_requests() {
        for raw in [
            "",
            "null",
            "[]",
            "{",
            "{}",
            r#"{"port":49983,"args":[]}"#,
            r#"{"args":null}"#,
            r#"{"args":"serve"}"#,
            r#"{"args":[null]}"#,
            r#"{"args":["\u0000"]}"#,
            r#"{"args":[],"guest_path":"/opt/custom/envd"}"#,
        ] {
            assert!(EnvdAnnotation::parse(raw).is_err(), "{}", raw);
        }
    }

    #[test]
    fn falls_back_to_guest_image_only_if_extension_executable_is_missing() {
        let dir = tempfile::tempdir().unwrap();
        let extension = dir.path().join("extension-envd");
        let image = dir.path().join("image-envd");
        fs::write(&image, "image").unwrap();
        fs::set_permissions(&image, fs::Permissions::from_mode(0o755)).unwrap();

        let binary_fd = Envd::open_binary(&extension, &image).unwrap();
        assert_eq!(
            fstat(&binary_fd).unwrap().st_ino,
            fs::metadata(&image).unwrap().ino()
        );

        fs::write(&extension, "extension").unwrap();
        fs::set_permissions(&extension, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(Envd::open_binary(&extension, &image).is_err());

        fs::set_permissions(&extension, fs::Permissions::from_mode(0o755)).unwrap();
        let binary_fd = Envd::open_binary(&extension, &image).unwrap();
        assert_eq!(
            fstat(&binary_fd).unwrap().st_ino,
            fs::metadata(&extension).unwrap().ino()
        );
    }

    #[test]
    fn guest_source_must_be_a_regular_executable() {
        use std::os::unix::{fs::symlink, net::UnixListener};

        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("non-executable");
        fs::write(&file, "data").unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o644)).unwrap();
        let link = dir.path().join("directory-link");
        symlink(dir.path(), &link).unwrap();
        let socket = dir.path().join("socket");
        let _listener = UnixListener::bind(&socket).unwrap();
        let missing = dir.path().join("missing");

        for path in [
            dir.path(),
            &link,
            &file,
            &socket,
            Path::new("/dev/null"),
            &missing,
        ] {
            assert!(Envd::open_binary(path, &missing).is_err(), "{:?}", path);
        }
    }

    #[test]
    fn skips_when_annotation_is_missing() {
        assert!(
            Envd::prepare_if_requested(&oci_spec::runtime::Spec::default())
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn executes_the_original_file_after_its_path_is_replaced() {
        use nix::sys::wait::{waitpid, WaitStatus};
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("envd");
        symlink("/bin/true", &source).unwrap();
        let envd = test_envd(&source, vec![]);
        fs::remove_file(&source).unwrap();
        symlink("/bin/false", &source).unwrap();

        match unsafe { fork() }.unwrap() {
            ForkResult::Child => {
                let _ = envd.exec();
                unsafe { libc::_exit(127) }
            }
            ForkResult::Parent { child } => {
                assert_eq!(waitpid(child, None).unwrap(), WaitStatus::Exited(child, 0));
            }
        }
    }

    /// Run `check` in a forked process, so it can start envd without affecting
    /// the caller's children or standard streams.
    fn in_isolated_process(check: impl FnOnce() -> Result<(), String>) {
        use nix::sys::wait::{waitpid, WaitStatus};

        match unsafe { fork() }.unwrap() {
            ForkResult::Child => {
                let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(check));
                let code = match outcome {
                    Ok(Ok(())) => 0,
                    Ok(Err(reason)) => {
                        eprintln!("envd test failed: {reason}");
                        1
                    }
                    Err(_) => 1,
                };
                stop_children();
                unsafe { libc::_exit(code) }
            }
            ForkResult::Parent { child } => {
                assert_eq!(waitpid(child, None).unwrap(), WaitStatus::Exited(child, 0));
            }
        }
    }

    /// Stop the processes this process started. The subreaper parks until the
    /// container is destroyed, so it never exits on its own.
    fn stop_children() {
        use nix::{
            sys::{
                signal::{kill, Signal},
                wait::waitpid,
            },
            unistd::Pid,
        };

        let Ok(children) = fs::read_to_string("/proc/thread-self/children") else {
            return;
        };
        for pid in children.split_whitespace() {
            let Ok(pid) = pid.parse::<i32>() else {
                continue;
            };
            let pid = Pid::from_raw(pid);
            let _ = kill(pid, Signal::SIGKILL);
            let _ = waitpid(pid, None);
        }
    }

    #[test]
    #[serial_test::serial]
    fn exec_failure_is_reported_while_the_subreaper_stays_alive() {
        use nix::{
            sys::wait::{waitpid, WaitPidFlag, WaitStatus},
            unistd::{dup2_stderr, pipe2, Pid},
        };
        use std::{
            io::Read,
            time::{Duration, Instant},
        };

        in_isolated_process(|| {
            let dir = tempfile::tempdir().unwrap();
            let file = dir.path().join("invalid-elf");
            fs::write(&file, "invalid executable").unwrap();
            fs::set_permissions(&file, fs::Permissions::from_mode(0o755)).unwrap();

            let (error_read, error_write) = pipe2(OFlag::O_CLOEXEC | OFlag::O_NONBLOCK).unwrap();
            let saved_stderr = fcntl(std::io::stderr(), FcntlArg::F_DUPFD_CLOEXEC(3)).unwrap();
            dup2_stderr(&error_write).unwrap();
            drop(error_write);

            test_envd(&file, vec![]).start();

            // Release the pipe's write end, so reading it ends at EOF once
            // envd has reported the failure and the subreaper has dropped it.
            unsafe {
                libc::dup2(saved_stderr, libc::STDERR_FILENO);
                libc::close(saved_stderr);
            }

            let mut error = String::new();
            let mut reader = File::from(error_read);
            let deadline = Instant::now() + Duration::from_secs(10);
            let mut chunk = [0u8; 256];
            loop {
                match reader.read(&mut chunk) {
                    Ok(0) => break,
                    Ok(count) => error.push_str(&String::from_utf8_lossy(&chunk[..count])),
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        if Instant::now() >= deadline {
                            return Err(format!("no envd exec failure reported: {error}"));
                        }
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    Err(err) => return Err(format!("read envd error output: {err}")),
                }
            }
            if !error.contains("envd start failed") {
                return Err(format!("unexpected envd output: {error}"));
            }

            // The subreaper parks after reaping envd instead of exiting, so it
            // does not become a zombie of the workload.
            let children = fs::read_to_string("/proc/thread-self/children")
                .map_err(|err| format!("read children: {err}"))?;
            let children: Vec<&str> = children.split_whitespace().collect();
            if children.len() != 1 {
                return Err(format!("expected one subreaper, got {children:?}"));
            }
            let subreaper = Pid::from_raw(children[0].parse().unwrap());
            if !matches!(
                waitpid(subreaper, Some(WaitPidFlag::WNOHANG)),
                Ok(WaitStatus::StillAlive)
            ) {
                return Err("the subreaper exited instead of parking".to_string());
            }
            Ok(())
        });
    }

    #[test]
    #[serial_test::serial]
    fn orphaned_descendants_are_reaped_after_envd_exits() {
        use nix::{
            sys::signal::{kill, Signal},
            unistd::Pid,
        };
        use std::time::{Duration, Instant};

        // The parent of `pid`, from the field after the process name, which may
        // itself contain spaces and parentheses.
        fn parent_of(pid: Pid) -> std::io::Result<i32> {
            let stat = fs::read_to_string(format!("/proc/{pid}/stat"))?;
            stat.rsplit_once(')')
                .and_then(|(_, fields)| fields.split_whitespace().nth(1))
                .and_then(|ppid| ppid.parse().ok())
                .ok_or_else(|| std::io::Error::other(format!("no parent in {stat}")))
        }

        in_isolated_process(|| {
            let dir = tempfile::tempdir().unwrap();
            let pidfile = dir.path().join("orphan");
            // The stand-in envd exits at once and leaves a descendant behind,
            // the way an envd command's orphan outlives its parent. The
            // descendant stays alive until it is killed below, so its adoption
            // can be observed.
            let args = vec![
                "-c".to_string(),
                format!(
                    "sh -c 'echo $$ > \"{path}\"; exec sleep 30' & exit 0",
                    path = pidfile.display()
                ),
            ];
            test_envd(Path::new("/bin/sh"), args).start();

            let deadline = Instant::now() + Duration::from_secs(10);
            let orphan = loop {
                let recorded = fs::read_to_string(&pidfile).unwrap_or_default();
                if let Ok(pid) = recorded.trim().parse::<i32>() {
                    break Pid::from_raw(pid);
                }
                if Instant::now() >= deadline {
                    return Err("the descendant never started".to_string());
                }
                std::thread::sleep(Duration::from_millis(10));
            };

            // The subreaper itself has to adopt the orphan. Waiting for the
            // orphan to leave /proc alone would also pass on a host whose PID 1
            // reaps, which hides a missing subreaper.
            let children = fs::read_to_string("/proc/thread-self/children")
                .map_err(|err| format!("read children: {err}"))?;
            let supervisor = children
                .split_whitespace()
                .next()
                .ok_or_else(|| "no subreaper was started".to_string())?
                .parse::<i32>()
                .map_err(|err| format!("parse subreaper pid: {err}"))?;
            loop {
                match parent_of(orphan) {
                    Ok(parent) if parent == supervisor => break,
                    Ok(parent) => {
                        if Instant::now() >= deadline {
                            let _ = kill(orphan, Signal::SIGKILL);
                            return Err(format!(
                                "orphan {orphan} was adopted by {parent}, not the subreaper {supervisor}"
                            ));
                        }
                    }
                    Err(err) => {
                        if Instant::now() >= deadline {
                            let _ = kill(orphan, Signal::SIGKILL);
                            return Err(format!("read orphan parent: {err}"));
                        }
                    }
                }
                std::thread::sleep(Duration::from_millis(10));
            }

            let _ = kill(orphan, Signal::SIGKILL);

            // A zombie keeps its /proc entry, a reaped process does not.
            loop {
                match fs::read_to_string(format!("/proc/{orphan}/stat")) {
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => break,
                    Ok(stat) => {
                        if Instant::now() >= deadline {
                            return Err(format!("orphan {orphan} was not reaped: {stat}"));
                        }
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    Err(err) => return Err(format!("read orphan status: {err}")),
                }
            }
            Ok(())
        });
    }

    #[test]
    #[serial_test::serial]
    fn supervisor_releases_inherited_descriptors() {
        use nix::unistd::pipe2;
        use std::{
            io::Read,
            time::{Duration, Instant},
        };

        in_isolated_process(|| {
            // Not O_CLOEXEC: the supervisor never execs, so it has to close
            // the inherited write end itself or this reader never sees EOF.
            let (read_end, write_end) = pipe2(OFlag::O_NONBLOCK).unwrap();
            test_envd(
                Path::new("/bin/sh"),
                vec!["-c".to_string(), "exit 0".to_string()],
            )
            .start();
            drop(write_end);

            let mut reader = File::from(read_end);
            let deadline = Instant::now() + Duration::from_secs(10);
            let mut byte = [0u8; 1];
            loop {
                match reader.read(&mut byte) {
                    Ok(0) => break,
                    Ok(count) => return Err(format!("unexpected envd output: {count} bytes")),
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        if Instant::now() >= deadline {
                            return Err(
                                "the supervisor still holds an inherited descriptor".to_string()
                            );
                        }
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    Err(err) => return Err(format!("read inherited pipe: {err}")),
                }
            }
            Ok(())
        });
    }

    #[test]
    fn fd_exec_preserves_context_and_argument_boundaries() {
        use nix::sys::wait::{waitpid, WaitStatus};
        use std::os::fd::AsRawFd;

        let dir = tempfile::tempdir().unwrap();
        let output = dir.path().join("result");
        let mut envd = test_envd(Path::new("/bin/sh"), vec![]);
        let control_fd = fcntl(&envd.binary_fd, FcntlArg::F_DUPFD_CLOEXEC(200)).unwrap();
        envd.binary_fd = unsafe { OwnedFd::from_raw_fd(control_fd) };
        envd.args = vec![
            "-eu".to_string(),
            "-c".to_string(),
            format!(
                "test ! -e /proc/$$/fd/{fd}\n\
                 for stream in 0 1 2; do\n\
                     test \"$(readlink /proc/$$/fd/$stream)\" = /dev/null\n\
                 done\n\
                 out=$1; shift\n\
                 printf '<%s>\\n' \"$@\" > \"$out\"\n\
                 printf '%s\\n' \"$(id -u)\" \"$(pwd)\" \"$HOME\" >> \"$out\"\n\
                 cat /proc/self/cgroup >> \"$out\"\n",
                fd = envd.binary_fd.as_raw_fd()
            ),
            "test-envd".to_string(),
            output.to_str().unwrap().to_string(),
            "serve".to_string(),
            "two words".to_string(),
            "$(literal)".to_string(),
            "".to_string(),
        ];

        match unsafe { fork() }.unwrap() {
            ForkResult::Child => {
                // Other tests change the parent's cwd.
                if std::env::set_current_dir(dir.path()).is_err() {
                    unsafe { libc::_exit(126) }
                }
                let _ = envd.exec();
                unsafe { libc::_exit(127) }
            }
            ForkResult::Parent { child } => {
                assert_eq!(waitpid(child, None).unwrap(), WaitStatus::Exited(child, 0));
                let expected = format!(
                    "<serve>\n<two words>\n<$(literal)>\n<>\n{}\n{}\n{}\n{}",
                    unsafe { libc::getuid() },
                    dir.path().display(),
                    std::env::var("HOME").unwrap(),
                    fs::read_to_string("/proc/self/cgroup").unwrap(),
                );
                assert_eq!(fs::read_to_string(output).unwrap(), expected);
            }
        }
    }

    #[test]
    fn workload_output_closes_while_envd_and_its_child_are_alive() {
        use nix::{
            fcntl::OFlag,
            sys::{signal::kill, wait::waitpid},
            unistd::{dup2_stderr, dup2_stdout, pipe2, Pid},
        };
        use std::{
            io::{BufRead, BufReader, Read},
            net::Shutdown,
            os::unix::{io::IntoRawFd, net::UnixStream},
            time::Duration,
        };

        let (stdout, stdout_writer) = pipe2(OFlag::O_CLOEXEC | OFlag::O_NONBLOCK).unwrap();
        let (stderr, stderr_writer) = pipe2(OFlag::O_CLOEXEC | OFlag::O_NONBLOCK).unwrap();
        let (control, child_control) = UnixStream::pair().unwrap();
        control
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();

        match unsafe { fork() }.unwrap() {
            ForkResult::Child => {
                drop(control);
                drop(stdout);
                drop(stderr);
                if dup2_stdout(&stdout_writer).is_err() || dup2_stderr(&stderr_writer).is_err() {
                    unsafe { libc::_exit(126) }
                }
                drop(stdout_writer);
                drop(stderr_writer);

                // A separate control socket keeps the fake daemon and its child
                // alive after all workload output writers have been dropped.
                let control_fd = child_control.into_raw_fd();
                if unsafe { libc::dup2(control_fd, 9) } < 0
                    || unsafe { libc::fcntl(9, libc::F_SETFD, 0) } < 0
                {
                    unsafe { libc::_exit(126) }
                }
                if control_fd != 9 {
                    unsafe { libc::close(control_fd) };
                }
                let args = vec![
                    "-c".to_string(),
                    "/bin/cat <&9 & child=$!; printf '%s\\n' \"$child\" >&9; wait \"$child\""
                        .to_string(),
                ];
                let _ = test_envd(Path::new("/bin/sh"), args).exec();
                unsafe { libc::_exit(127) }
            }
            ForkResult::Parent { child } => {
                drop(child_control);
                drop(stdout_writer);
                drop(stderr_writer);
                defer! {
                    // EOF on the control socket lets cat exit; the shell reaps
                    // it before exiting, including if an assertion below fails.
                    let _ = control.shutdown(Shutdown::Write);
                    let _ = waitpid(child, None);
                }

                let mut descendant = String::new();
                BufReader::new(&control).read_line(&mut descendant).unwrap();
                let descendant = Pid::from_raw(descendant.trim().parse().unwrap());
                kill(child, None).unwrap();
                kill(descendant, None).unwrap();

                // Even with both processes still running, the workload's
                // output readers must observe EOF rather than WouldBlock.
                let mut byte = [0];
                assert_eq!(File::from(stdout).read(&mut byte).unwrap(), 0);
                assert_eq!(File::from(stderr).read(&mut byte).unwrap(), 0);
            }
        }
    }
}
