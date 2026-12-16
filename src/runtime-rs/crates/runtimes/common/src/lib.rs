// Copyright (c) 2019-2022 Alibaba Cloud
// Copyright (c) 2019-2022 Ant Group
//
// SPDX-License-Identifier: Apache-2.0
//

mod container_manager;
pub use container_manager::ContainerManager;
mod checkpoint_restore;
pub mod config;
pub use checkpoint_restore::{
    CheckpointRestoreRuntime, ContainerCheckpointRestore, SandboxCheckpointRestore,
};
pub mod error;
pub mod message;
mod runtime_handler;
pub use runtime_handler::{RuntimeHandler, RuntimeInstance};
mod sandbox;
pub use sandbox::{Sandbox, SandboxNetworkEnv};
pub mod types;

/// Makes the span for a task that waits for a process to exit. The wait
/// outlives the request that spawns it, so it follows from `cause` rather than
/// keeping it open as a parent. Without a `cause` there is no trace to join.
#[macro_export]
macro_rules! detached_wait_span {
    ($name:literal, $cause:expr, $process:expr) => {{
        let cause: &::tracing::Span = $cause;
        let process: &$crate::types::ContainerProcess = $process;
        if cause.is_none() {
            ::tracing::Span::none()
        } else {
            let span = ::tracing::info_span!(
                parent: None,
                $name,
                container_id = %process.container_id(),
                exec_id = %process.exec_id(),
            );
            span.follows_from(cause);
            span
        }
    }};
}
