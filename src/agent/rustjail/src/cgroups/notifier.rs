// Copyright (c) 2020 Ant Group
//
// SPDX-License-Identifier: Apache-2.0
//

use std::fs::{self, File};
use std::os::unix::io::{AsFd, AsRawFd, FromRawFd};
use std::path::Path;

use anyhow::{anyhow, Context, Result};
use futures::StreamExt as _;
use inotify::{Inotify, WatchMask};
use nix::sys::eventfd::{EfdFlags, EventFd};
use tokio::io::AsyncReadExt;
use tokio::sync::mpsc::{channel, Receiver};

use crate::cgroups_rs as cgroups;
use crate::pipestream::PipeStream;

// Convenience function to obtain the scope logger.
fn sl() -> slog::Logger {
    slog_scope::logger().new(o!("subsystem" => "cgroups_notifier"))
}

pub async fn notify_oom(cid: &str, cg_dir: String) -> Result<Receiver<String>> {
    if cgroups::hierarchies::is_cgroup2_unified_mode() {
        return notify_on_oom_v2(cid, cg_dir).await;
    }
    notify_on_oom(cid, cg_dir).await
}

// get_value_from_cgroup parse cgroup file with `Flat keyed`
// and get the value of `key`.
// Flat keyed file format:
//   KEY0 VAL0\n
//   KEY1 VAL1\n
fn get_value_from_cgroup(path: &Path, key: &str) -> Result<i64> {
    let content = fs::read_to_string(path)?;
    info!(
        sl(),
        "get_value_from_cgroup file: {:?}, content: {}", &path, &content
    );

    for line in content.lines() {
        let arr: Vec<&str> = line.split(' ').collect();
        if arr.len() == 2 && arr[0] == key {
            let r = arr[1].parse::<i64>()?;
            return Ok(r);
        }
    }
    Ok(0)
}

// notify_on_oom returns channel on which you can expect event about OOM,
// if process died without OOM this channel will be closed.
pub async fn notify_on_oom_v2(containere_id: &str, cg_dir: String) -> Result<Receiver<String>> {
    register_memory_event_v2(containere_id, cg_dir, "memory.events", "cgroup.events").await
}

async fn register_memory_event_v2(
    containere_id: &str,
    cg_dir: String,
    memory_event_name: &str,
    cgroup_event_name: &str,
) -> Result<Receiver<String>> {
    let event_control_path = Path::new(&cg_dir).join(memory_event_name);
    let cgroup_event_control_path = Path::new(&cg_dir).join(cgroup_event_name);
    info!(
        sl(),
        "register_memory_event_v2 event_control_path: {:?}", &event_control_path
    );
    info!(
        sl(),
        "register_memory_event_v2 cgroup_event_control_path: {:?}", &cgroup_event_control_path
    );

    let mut inotify = Inotify::init().context("Failed to initialize inotify")?;

    // watching oom kill
    let ev_wd = inotify
        .add_watch(&event_control_path, WatchMask::MODIFY)
        .context(format!("failed to add watch for {:?}", event_control_path))?;

    // Because no `unix.IN_DELETE|unix.IN_DELETE_SELF` event for cgroup file system, so watching all process exited
    let cg_wd = inotify
        .add_watch(&cgroup_event_control_path, WatchMask::MODIFY)
        .context(format!(
            "failed to add watch for {:?}",
            cgroup_event_control_path
        ))?;

    info!(sl(), "ev_wd: {:?}", ev_wd);
    info!(sl(), "cg_wd: {:?}", cg_wd);

    let (sender, receiver) = channel(100);
    let containere_id = containere_id.to_string();

    tokio::spawn(async move {
        let mut buffer = [0; 32];
        let mut stream = inotify
            .event_stream(&mut buffer)
            .expect("create inotify event stream failed");

        while let Some(event_or_error) = stream.next().await {
            let event = event_or_error.unwrap();
            info!(
                sl(),
                "container[{}] get event for container: {:?}", &containere_id, &event
            );
            // info!("is1: {}", event.wd == wd1);
            info!(sl(), "event.wd: {:?}", event.wd);

            let exited = event.wd == cg_wd
                && get_value_from_cgroup(&cgroup_event_control_path, "populated").unwrap_or(-1)
                    == 0;

            // The kernel rate limits the notifications of each cgroup file, so
            // the notification for an OOM kill can still be pending when
            // cgroup.events reports that the last process has exited. Read the
            // counter one last time before giving up on the cgroup.
            if event.wd == ev_wd || exited {
                let oom = get_value_from_cgroup(&event_control_path, "oom_kill");
                if oom.unwrap_or(0) > 0 {
                    let _ = sender.send(containere_id.clone()).await.map_err(|e| {
                        error!(sl(), "send containere_id failed, error: {:?}", e);
                    });
                    return;
                }
            }

            if exited {
                return;
            }

            // When a cgroup is destroyed, an event is sent to eventfd.
            // So if the control path is gone, return instead of notifying.
            if !Path::new(&event_control_path).exists() {
                return;
            }
        }
    });

    Ok(receiver)
}

// notify_on_oom returns channel on which you can expect event about OOM,
// if process died without OOM this channel will be closed.
async fn notify_on_oom(cid: &str, dir: String) -> Result<Receiver<String>> {
    if dir.is_empty() {
        return Err(anyhow!("memory controller missing"));
    }

    register_memory_event(cid, dir, "memory.oom_control", "").await
}

async fn register_memory_event(
    cid: &str,
    cg_dir: String,
    event_name: &str,
    arg: &str,
) -> Result<Receiver<String>> {
    let path = Path::new(&cg_dir).join(event_name);
    let event_file = File::open(path.clone())?;

    let eventfd = EventFd::from_value_and_flags(0, EfdFlags::EFD_CLOEXEC)?;

    let event_control_path = Path::new(&cg_dir).join("cgroup.event_control");

    // Get raw fd and prevent eventfd from closing it when it drops
    let eventfd_raw = eventfd.as_fd().as_raw_fd();
    let data = if arg.is_empty() {
        format!("{} {}", eventfd_raw, event_file.as_raw_fd())
    } else {
        format!("{} {} {}", eventfd_raw, event_file.as_raw_fd(), arg)
    };

    fs::write(&event_control_path, data)?;

    // Transfer ownership to PipeStream and prevent eventfd from closing the fd
    let mut eventfd_stream = unsafe { PipeStream::from_raw_fd(eventfd_raw) };
    std::mem::forget(eventfd);

    let (sender, receiver) = tokio::sync::mpsc::channel(100);
    let containere_id = cid.to_string();

    tokio::spawn(async move {
        loop {
            let mut buf = [0u8; 8];
            match eventfd_stream.read(&mut buf).await {
                Err(err) => {
                    warn!(sl(), "failed to read from eventfd: {:?}", err);
                    return;
                }
                Ok(_) => {
                    if let Ok(times) = get_value_from_cgroup(&path, "oom_kill") {
                        if times < 1 {
                            // Do not send an OOM event in the case where no OOM has occurred
                            continue;
                        }
                    }
                    // Send an OOM event in two cases:
                    // 1. The value is not empty && times > 0: OOM kill has occurred.
                    // 2. The value is empty: Do what previous implemention did.
                }
            }

            // When a cgroup is destroyed, an event is sent to eventfd.
            // So if the control path is gone, return instead of notifying.
            if !Path::new(&event_control_path).exists() {
                return;
            }

            let _ = sender.send(containere_id.clone()).await.map_err(|e| {
                error!(sl(), "send containere_id failed, error: {:?}", e);
            });
        }
    });

    Ok(receiver)
}

#[cfg(test)]
mod tests {
    use std::fs::OpenOptions;
    use std::io::Write;
    use std::os::unix::fs::symlink;
    use std::time::Duration;

    use tempfile::tempdir;
    use tokio::time::timeout;

    use super::*;

    const MEMORY_EVENTS: &str = "memory.events";
    const CGROUP_EVENTS: &str = "cgroup.events";

    // Overwrites the file in place, so that a watcher of the file gets a
    // single modify event and never reads a truncated file.
    fn write_notified(path: &Path, content: &str) {
        let mut file = OpenOptions::new().write(true).open(path).unwrap();
        file.write_all(content.as_bytes()).unwrap();
    }

    // Points the symbolic link at a new file. The content read through the
    // link changes, but the file that was watched through it is untouched, so
    // its watcher gets no event. This is what a notification that the kernel
    // has not sent yet looks like.
    fn write_unnotified(link: &Path, content: &str) {
        let target = link.with_extension("unnotified");
        fs::write(&target, content).unwrap();

        let new_link = link.with_extension("link");
        symlink(&target, &new_link).unwrap();
        fs::rename(&new_link, link).unwrap();
    }

    #[tokio::test]
    async fn test_register_memory_event_v2() {
        #[derive(Debug)]
        struct TestData<'a> {
            // Content written to memory.events, if any.
            memory_events: Option<&'a str>,
            // Whether the watcher is notified of that write.
            memory_events_notified: bool,
            // Content written to cgroup.events afterwards, if any.
            cgroup_events: Option<&'a str>,
            expect_oom: bool,
        }

        let tests = &[
            // An OOM kill, notified while the cgroup still has processes.
            TestData {
                memory_events: Some("oom 1\noom_kill 1\n"),
                memory_events_notified: true,
                cgroup_events: None,
                expect_oom: true,
            },
            // More than one OOM kill.
            TestData {
                memory_events: Some("oom 1\noom_kill 3\n"),
                memory_events_notified: true,
                cgroup_events: None,
                expect_oom: true,
            },
            // The last process exits without any OOM kill.
            TestData {
                memory_events: None,
                memory_events_notified: false,
                cgroup_events: Some("populated 0\nfrozen 0\n"),
                expect_oom: false,
            },
            // The memory limit is hit without an OOM kill, then the last
            // process exits.
            TestData {
                memory_events: Some("oom 1\noom_kill 0\n"),
                memory_events_notified: true,
                cgroup_events: Some("populated 0\nfrozen 0\n"),
                expect_oom: false,
            },
            // The last process is OOM killed, and the cgroup is reported
            // empty before the OOM kill is.
            TestData {
                memory_events: Some("oom 1\noom_kill 1\n"),
                memory_events_notified: false,
                cgroup_events: Some("populated 0\nfrozen 0\n"),
                expect_oom: true,
            },
        ];

        for (i, d) in tests.iter().enumerate() {
            let msg = format!("test[{i}]: {d:?}");

            let dir = tempdir().unwrap();
            let cgroup_events = dir.path().join(CGROUP_EVENTS);
            fs::write(&cgroup_events, "populated 1\nfrozen 0\n").unwrap();

            // memory.events is a symbolic link, see write_unnotified().
            let memory_events = dir.path().join(MEMORY_EVENTS);
            let watched = memory_events.with_extension("watched");
            fs::write(&watched, "oom 0\noom_kill 0\n").unwrap();
            symlink(&watched, &memory_events).unwrap();

            let cid = format!("container-{i}");
            let mut receiver = register_memory_event_v2(
                &cid,
                dir.path().display().to_string(),
                MEMORY_EVENTS,
                CGROUP_EVENTS,
            )
            .await
            .unwrap();

            if let Some(content) = d.memory_events {
                if d.memory_events_notified {
                    write_notified(&memory_events, content);
                } else {
                    write_unnotified(&memory_events, content);
                }
            }
            if let Some(content) = d.cgroup_events {
                write_notified(&cgroup_events, content);
            }

            // The watcher either sends the container id or drops the sender.
            let result = timeout(Duration::from_secs(10), receiver.recv())
                .await
                .unwrap_or_else(|_| panic!("{}: watcher neither reported nor stopped", msg));

            if d.expect_oom {
                assert_eq!(result, Some(cid), "{msg}");
            } else {
                assert_eq!(result, None, "{msg}");
            }
        }
    }
}
