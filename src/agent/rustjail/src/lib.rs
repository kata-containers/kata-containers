// Copyright (c) 2019 Ant Financial
//
// SPDX-License-Identifier: Apache-2.0
//

#![allow(non_upper_case_globals)]
#[macro_use]
#[cfg(test)]
extern crate serial_test;
extern crate caps;
extern crate protocols;
extern crate serde;
extern crate serde_json;
#[macro_use]
extern crate scopeguard;
extern crate capctl;
#[macro_use]
extern crate lazy_static;
extern crate libc;
extern crate protobuf;
#[macro_use]
extern crate slog;
#[macro_use]
extern crate scan_fmt;
extern crate path_absolutize;
extern crate regex;

pub mod capabilities;
pub mod cgroups;
pub mod cgroups_rs;
pub mod container;
mod envd;
pub mod guest_hardening;
pub mod mount;
pub mod pipestream;
pub mod process;
#[cfg(feature = "seccomp")]
pub mod seccomp;
pub mod selinux;
pub mod specconv;
pub mod sync;
pub mod sync_with_async;
pub mod validator;

#[cfg(test)]
pub(crate) fn run_in_fresh_process(test_name: &str) -> bool {
    if std::env::var("KATA_RUSTJAIL_TEST_PROCESS").as_deref() == Ok(test_name) {
        return false;
    }
    let status = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", test_name, "--nocapture"])
        .env("KATA_RUSTJAIL_TEST_PROCESS", test_name)
        .status()
        .unwrap();
    assert!(status.success(), "isolated test failed: {}", test_name);
    true
}
