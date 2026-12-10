// Copyright (c) 2026 Ant Group
//
// SPDX-License-Identifier: Apache-2.0

use std::sync::Arc;

use async_trait::async_trait;
use common::error::map_runtime_error;
use containerd_shim_protos::{sandbox_api, sandbox_async};
use runtimes::RuntimeHandlerManager;
use ttrpc::{self, r#async::TtrpcContext};

pub(crate) struct CheckpointService {
    handler: Arc<RuntimeHandlerManager>,
}

impl CheckpointService {
    pub(crate) fn new(handler: Arc<RuntimeHandlerManager>) -> Self {
        Self { handler }
    }

    async fn finish(
        &self,
        req: sandbox_api::CancelOperationRequest,
        cancel_restore: bool,
    ) -> ttrpc::Result<sandbox_api::CancelOperationResponse> {
        self.handler
            .finish_pod_operation(&req.sandbox_id, &req.operation_id, cancel_restore)
            .await
            .map_err(map_runtime_error)?;
        Ok(sandbox_api::CancelOperationResponse::new())
    }
}

#[async_trait]
impl sandbox_async::Checkpoint for CheckpointService {
    async fn quiesce_checkpoint(
        &self,
        _ctx: &TtrpcContext,
        req: sandbox_api::CancelOperationRequest,
    ) -> ttrpc::Result<sandbox_api::CancelOperationResponse> {
        self.finish(req, false).await
    }

    async fn quiesce_restore(
        &self,
        _ctx: &TtrpcContext,
        req: sandbox_api::CancelOperationRequest,
    ) -> ttrpc::Result<sandbox_api::CancelOperationResponse> {
        self.finish(req, false).await
    }

    async fn cancel_checkpoint(
        &self,
        _ctx: &TtrpcContext,
        req: sandbox_api::CancelOperationRequest,
    ) -> ttrpc::Result<sandbox_api::CancelOperationResponse> {
        self.finish(req, false).await
    }

    async fn cancel_restore(
        &self,
        _ctx: &TtrpcContext,
        req: sandbox_api::CancelOperationRequest,
    ) -> ttrpc::Result<sandbox_api::CancelOperationResponse> {
        self.finish(req, true).await
    }
    async fn capabilities(
        &self,
        _ctx: &TtrpcContext,
        req: sandbox_api::CheckpointCapabilitiesRequest,
    ) -> ttrpc::Result<sandbox_api::CheckpointCapabilitiesResponse> {
        let supported = match self.handler.pod_checkpoint_supported().await {
            Some(supported) => supported,
            None => {
                runtimes::virt_container::register_hypervisor_plugins();
                common::config::pod_checkpoint_profile_supported(
                    req.runtime_options
                        .as_ref()
                        .map(|options| options.value.as_slice()),
                )
            }
        };
        Ok(sandbox_api::CheckpointCapabilitiesResponse {
            capabilities: Some(sandbox_api::SandboxCheckpointCapabilities {
                checkpoint: supported,
                restore: supported,
                prepare_restore: supported,
                deferred_start: supported,
                operation_cancellation: supported,
                checkpoint_storage_isolation: supported,
                ..Default::default()
            })
            .into(),
            ..Default::default()
        })
    }
}
