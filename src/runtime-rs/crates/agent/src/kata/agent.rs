// Copyright (c) 2019-2022 Alibaba Cloud
// Copyright (c) 2019-2022 Ant Group
//
// SPDX-License-Identifier: Apache-2.0
//

use std::sync::atomic::Ordering;

use anyhow::{Context, Result};
use async_trait::async_trait;
use tracing::instrument;
use ttrpc::context as ttrpc_ctx;

use kata_types::config::Agent as AgentConfig;

use crate::{kata::KataAgent, Agent, AgentManager, HealthService};

/// millisecond to nanosecond
const MILLISECOND_TO_NANOSECOND: i64 = 1_000_000;

/// new ttrpc context with timeout
fn new_ttrpc_ctx(timeout: i64) -> ttrpc_ctx::Context {
    ttrpc_ctx::with_timeout(timeout)
}

#[async_trait]
impl AgentManager for KataAgent {
    #[instrument(name = "agent.start", skip_all)]
    async fn start(&self, address: &str) -> Result<()> {
        info!(sl!(), "begin to connect agent {:?}", address);
        let connected = self
            .connect_agent_server(address)
            .await
            .context("connect agent server")?;
        if connected {
            self.start_log_forwarder()
                .await
                .context("connect log forwarder")?;
        }
        Ok(())
    }

    async fn stop(&self) {
        self.stop_log_forwarder().await;
    }

    async fn agent_sock(&self) -> Result<String> {
        self.agent_sock().await
    }

    async fn agent_config(&self) -> AgentConfig {
        self.agent_config().await
    }

    async fn disconnect(&self) -> Result<()> {
        self.disconnect().await.context("disconnect agent")
    }
}

// implement for health service
macro_rules! impl_health_service {
    ($($name: tt | $req: ty | $resp: ty),*) => {
        #[async_trait]
        impl HealthService for KataAgent {
            $(async fn $name(&self, req: $req) -> Result<$resp> {
                let r = req.into();
                let (client, timeout, _) = self.get_health_client().await.context("get health client")?;
                let resp = client.$name(new_ttrpc_ctx(timeout * MILLISECOND_TO_NANOSECOND), &r).await?;
                Ok(resp.into())
            })*
        }
    };
}

impl_health_service!(
    check | crate::CheckRequest | crate::HealthCheckResponse,
    version | crate::CheckRequest | crate::VersionCheckResponse
);

macro_rules! impl_agent {
    (@trace $name:expr, $result:ident) => {{
        // Background callers such as shim-mgmt have no trace to join.
        if tracing::Span::current().is_none() {
            $result.await
        } else {
            tracing::Instrument::instrument($result, tracing::info_span!($name)).await
        }
    }};
    (@can_retry init_wait, $req:ident, $connection:ident) => {
        $req.exec_id.is_empty()
    };
    (@can_retry output_read, $req:ident, $connection:ident) => {
        $connection.2 && $req.read_session_id != 0
    };
    ($($name: tt | $req: ty | $resp: ty | $new_timeout: expr),*; $($retry:ident | $retry_req:ty | $retry_resp:ty | $kind:ident),*) => {
        #[async_trait]
        impl Agent for KataAgent {
            $(async fn $name(&self, req: $req) -> Result<$resp> {
                let result = async {
                    let r = req.into();
                    let (client, mut timeout, _) = self.get_agent_client().await.context("get client")?;

                    // update new timeout
                    if let Some(v) = $new_timeout {
                        timeout = v;
                    }

                    let resp = client.$name(new_ttrpc_ctx(timeout * MILLISECOND_TO_NANOSECOND), &r).await?;
                    Ok(resp.into())
                };
                impl_agent!(@trace concat!("agent.", stringify!($name)), result)
            })*

            async fn write_stdin(&self, req: crate::WriteStreamRequest) -> Result<crate::WriteStreamResponse> {
                let result = async {
                    // Wait for a planned reconnect before sending, never replay a write.
                    let _write = self.stdin_writes.read().await;
                    let client = self.reconnecting_client().await?.0;
                    let resp = client.write_stdin(new_ttrpc_ctx(0), &req.into()).await?;
                    Ok(resp.into())
                };
                impl_agent!(@trace "agent.write_stdin", result)
            }

            async fn get_guest_details(&self, req: crate::GetGuestDetailsRequest) -> Result<crate::GuestDetailsResponse> {
                let result = async {
                    let generation = self.reconnect_generation.load(Ordering::Acquire);
                    let (client, timeout, _) = self.get_agent_client().await.context("get client")?;
                    let request = req.into();
                    let resp = client.get_guest_details(new_ttrpc_ctx(timeout * MILLISECOND_TO_NANOSECOND), &request).await?;
                    let mut inner = self.inner.write().await;
                    if self.reconnect_generation.load(Ordering::Acquire) == generation {
                        inner.supports_output_replay = resp.agent_details.as_ref()
                            .is_some_and(|d| d.extra_features.iter().any(|f| f == "output-replay"));
                    }
                    Ok(resp.into())
                };
                impl_agent!(@trace "agent.get_guest_details", result)
            }

            $(async fn $retry(&self, req: $retry_req) -> Result<$retry_resp> {
                let result = async {
                    let req = req.into();
                    let mut connection = self.reconnecting_client().await?;
                    loop {
                        let (client, generation, _) = &connection;
                        let err = match client.$retry(new_ttrpc_ctx(0), &req).await {
                            Ok(resp) => return Ok(resp.into()),
                            Err(err) => err,
                        };
                        // Retry only across a planned reset, with replay support on both sides.
                        if !impl_agent!(@can_retry $kind, req, connection)
                            || self.reconnect_generation.load(Ordering::Acquire) == *generation
                        {
                            return Err(err.into());
                        }
                        connection = self.reconnecting_client().await?;
                        if !impl_agent!(@can_retry $kind, req, connection) {
                            return Err(err.into());
                        }
                    }
                };
                impl_agent!(@trace concat!("agent.", stringify!($retry)), result)
            })*
        }
    };
}

impl_agent!(
    create_container | crate::CreateContainerRequest | crate::Empty | None,
    start_container | crate::ContainerID | crate::Empty | None,
    remove_container | crate::RemoveContainerRequest | crate::Empty | None,
    exec_process | crate::ExecProcessRequest | crate::Empty | None,
    signal_process | crate::SignalProcessRequest | crate::Empty | None,
    update_container | crate::UpdateContainerRequest | crate::Empty | None,
    stats_container | crate::ContainerID | crate::StatsContainerResponse | None,
    pause_container | crate::ContainerID | crate::Empty | None,
    resume_container | crate::ContainerID | crate::Empty | None,
    close_stdin | crate::CloseStdinRequest | crate::Empty | None,
    tty_win_resize | crate::TtyWinResizeRequest | crate::Empty | None,
    update_interface | crate::UpdateInterfaceRequest | crate::Interface | None,
    update_routes | crate::UpdateRoutesRequest | crate::Routes | None,
    add_arp_neighbors | crate::AddArpNeighborRequest | crate::Empty | None,
    list_interfaces | crate::Empty | crate::Interfaces | None,
    list_routes | crate::Empty | crate::Routes | None,
    create_sandbox | crate::CreateSandboxRequest | crate::Empty | None,
    destroy_sandbox | crate::Empty | crate::Empty | None,
    reseed_random_dev | crate::ReseedRandomDevRequest | crate::Empty | None,
    set_guest_date_time | crate::SetGuestDateTimeRequest | crate::Empty | None,
    copy_file | crate::CopyFileRequest | crate::Empty | None,
    get_oom_event | crate::Empty | crate::OomEventResponse | Some(0),
    get_ip_tables | crate::GetIPTablesRequest | crate::GetIPTablesResponse | None,
    set_ip_tables | crate::SetIPTablesRequest | crate::SetIPTablesResponse | None,
    get_volume_stats | crate::VolumeStatsRequest | crate::VolumeStatsResponse | None,
    resize_volume | crate::ResizeVolumeRequest | crate::Empty | None,
    online_cpu_mem | crate::OnlineCPUMemRequest | crate::Empty | None,
    get_metrics | crate::Empty | crate::MetricsResponse | None,
    add_swap | crate::AddSwapRequest | crate::Empty | None,
    add_swap_path | crate::AddSwapPathRequest | crate::Empty | None,
    set_policy | crate::SetPolicyRequest | crate::Empty | None,
    get_diagnostic_data | crate::GetDiagnosticDataRequest | crate::GetDiagnosticDataResponse | None;
    // Exec IDs can be reused. Only the init exit status survives cleanup.
    wait_process | crate::WaitProcessRequest | crate::WaitProcessResponse | init_wait,
    read_stdout | crate::ReadStreamRequest | crate::ReadStreamResponse | output_read,
    read_stderr | crate::ReadStreamRequest | crate::ReadStreamResponse | output_read
);

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};
    use tracing::{span, Instrument, Subscriber};
    use tracing_subscriber::{
        layer::{Context, SubscriberExt},
        registry::LookupSpan,
        Layer, Registry,
    };

    // Name, number of fields and parent name of each new span.
    type SpanInfo = (&'static str, usize, Option<&'static str>);

    #[derive(Clone, Default)]
    struct NewSpans(Arc<Mutex<Vec<SpanInfo>>>);

    impl<S: Subscriber + for<'a> LookupSpan<'a>> Layer<S> for NewSpans {
        fn on_new_span(&self, attrs: &span::Attributes<'_>, id: &span::Id, ctx: Context<'_, S>) {
            let parent = ctx.span(id).unwrap().parent().map(|parent| parent.name());
            let meta = attrs.metadata();
            self.0
                .lock()
                .unwrap()
                .push((meta.name(), meta.fields().len(), parent));
        }
    }

    #[test]
    fn agent_calls_get_named_spans_only_inside_a_trace() {
        let spans = NewSpans::default();
        let dispatch = tracing::Dispatch::new(Registry::default().with(spans.clone()));
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        // Without a guest every call fails at once, after its span is made.
        let agent = KataAgent::new(AgentConfig::default());

        let process_rpcs = || async {
            let _ = agent.write_stdin(Default::default()).await;
            let _ = agent.wait_process(Default::default()).await;
            let _ = agent.read_stdout(Default::default()).await;
            let _ = agent.read_stderr(Default::default()).await;
        };

        tracing::dispatcher::with_default(&dispatch, || {
            runtime.block_on(async {
                let _ = agent.get_metrics(Default::default()).await;
                let _ = agent.get_guest_details(Default::default()).await;
                process_rpcs().await;
                assert!(spans.0.lock().unwrap().is_empty());

                async {
                    let _ = agent.start("").await;
                    let _ = agent.create_container(Default::default()).await;
                    let _ = agent.get_diagnostic_data(Default::default()).await;
                    let _ = agent.get_guest_details(Default::default()).await;
                    process_rpcs().await;
                }
                .instrument(tracing::info_span!("request"))
                .await;
            })
        });

        assert_eq!(
            *spans.0.lock().unwrap(),
            vec![
                ("request", 0, None),
                ("agent.start", 0, Some("request")),
                ("agent.create_container", 0, Some("request")),
                ("agent.get_diagnostic_data", 0, Some("request")),
                ("agent.get_guest_details", 0, Some("request")),
                ("agent.write_stdin", 0, Some("request")),
                ("agent.wait_process", 0, Some("request")),
                ("agent.read_stdout", 0, Some("request")),
                ("agent.read_stderr", 0, Some("request")),
            ]
        );
    }
}
