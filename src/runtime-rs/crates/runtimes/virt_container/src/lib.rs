// Copyright (c) 2019-2022 Alibaba Cloud
// Copyright (c) 2019-2022 Ant Group
//
// SPDX-License-Identifier: Apache-2.0
//

#[macro_use]
extern crate slog;

logging::logger_with_subsystem!(sl, "virt-container");

/// Exit status returned when containerd/shim is unable to determine
/// the actual exit status of a process. This matches containerd's
/// UnknownExitStatus constant.
pub(crate) const UNKNOWN_EXIT_STATUS: i32 = 255;

mod container_manager;
mod envd;
pub mod factory;
pub mod health_check;
pub mod oom;
pub mod sandbox;
pub mod sandbox_persist;
pub mod vmm_process;

use std::path::Path;
use std::sync::Arc;

use agent::{kata::KataAgent, Agent, AGENT_KATA};
use anyhow::{anyhow, Context, Result};
use async_trait::async_trait;
use common::{message::Message, types::SandboxConfig, RuntimeHandler, RuntimeInstance};
use hypervisor::Hypervisor;
#[cfg(all(
    feature = "dragonball",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
use hypervisor::{dragonball::Dragonball, HYPERVISOR_DRAGONBALL};
#[cfg(all(
    feature = "firecracker",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
use hypervisor::{firecracker::Firecracker, HYPERVISOR_FIRECRACKER};
#[cfg(feature = "qemu")]
use hypervisor::{qemu::Qemu, HYPERVISOR_QEMU};
#[cfg(feature = "remote")]
use hypervisor::{remote::Remote, HYPERVISOR_REMOTE};
#[cfg(all(
    feature = "dragonball",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
use kata_types::config::DragonballConfig;
#[cfg(all(
    feature = "firecracker",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
use kata_types::config::FirecrackerConfig;
#[cfg(feature = "qemu")]
use kata_types::config::QemuConfig;
#[cfg(feature = "remote")]
use kata_types::config::RemoteConfig;
use kata_types::config::{hypervisor::register_hypervisor_plugin, TomlConfig};

#[cfg(all(
    feature = "cloud-hypervisor",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
use hypervisor::ch::CloudHypervisor;
#[cfg(all(
    feature = "cloud-hypervisor",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
use kata_types::config::{hypervisor::HYPERVISOR_NAME_CH, CloudHypervisorConfig};

#[cfg(all(
    feature = "openvmm",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
use hypervisor::{openvmm::OpenVmm, HYPERVISOR_NAME_OPENVMM};
#[cfg(all(
    feature = "openvmm",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
use kata_types::config::OpenVmmConfig;

use crate::factory::{matching_template_path, template_device_state_path};
use persist::sandbox_persist::Persist;
use resource::cpu_mem::initial_size::InitialSizeManager;
use resource::ResourceManager;
use sandbox::VIRTCONTAINER;
use tokio::sync::mpsc::Sender;
use tracing::instrument;

unsafe impl Send for VirtContainer {}
unsafe impl Sync for VirtContainer {}
#[derive(Debug)]
pub struct VirtContainer {}

#[async_trait]
impl RuntimeHandler for VirtContainer {
    fn init() -> Result<()> {
        // Before start logging with virt-container, regist it
        logging::register_subsystem_logger("runtimes", "virt-container");

        // register
        #[cfg(all(
            feature = "dragonball",
            any(target_arch = "x86_64", target_arch = "aarch64")
        ))]
        {
            let dragonball_config = Arc::new(DragonballConfig::new());
            register_hypervisor_plugin("dragonball", dragonball_config);
        }

        #[cfg(all(
            feature = "firecracker",
            any(target_arch = "x86_64", target_arch = "aarch64")
        ))]
        {
            let firecracker_config = Arc::new(FirecrackerConfig::new());
            register_hypervisor_plugin("firecracker", firecracker_config);
        }

        #[cfg(feature = "qemu")]
        {
            let qemu_config = Arc::new(QemuConfig::new());
            register_hypervisor_plugin("qemu", qemu_config);
        }

        #[cfg(all(
            feature = "cloud-hypervisor",
            any(target_arch = "x86_64", target_arch = "aarch64")
        ))]
        {
            let ch_config = Arc::new(CloudHypervisorConfig::new());
            register_hypervisor_plugin(HYPERVISOR_NAME_CH, ch_config);
        }

        #[cfg(feature = "remote")]
        {
            let remote_config = Arc::new(RemoteConfig::new());
            register_hypervisor_plugin("remote", remote_config);
        }

        #[cfg(all(
            feature = "openvmm",
            any(target_arch = "x86_64", target_arch = "aarch64")
        ))]
        {
            let openvmm_config = Arc::new(OpenVmmConfig::new());
            register_hypervisor_plugin(HYPERVISOR_NAME_OPENVMM, openvmm_config);
        }

        Ok(())
    }

    fn name() -> String {
        VIRTCONTAINER.to_string()
    }

    fn new_handler() -> Arc<dyn RuntimeHandler> {
        Arc::new(VirtContainer {})
    }

    #[instrument(skip_all)]
    async fn new_instance(
        &self,
        sid: &str,
        msg_sender: Sender<Message>,
        config: Arc<TomlConfig>,
        init_size_manager: InitialSizeManager,
        sandbox_config: SandboxConfig,
    ) -> Result<RuntimeInstance> {
        let mut factory = config.get_factory();
        let template_path = if factory.enable_template {
            match matching_template_path(&config) {
                Ok(path) => Some(path),
                Err(e) => {
                    info!(sl!(), "cannot use VM template, booting normally: {:#}", e);
                    factory.enable_template = false;
                    None
                }
            }
        } else {
            None
        };

        let (hypervisor, agent) = if let Some(path) = template_path {
            build_vm_from_template(&config, &path)
                .await
                .context("build vm from template")?
        } else {
            (
                new_hypervisor(&config).await.context("new hypervisor")?,
                new_agent(&config).context("new agent")? as Arc<dyn agent::Agent>,
            )
        };

        let resource_manager = Arc::new(
            ResourceManager::new(
                sid,
                agent.clone(),
                hypervisor.clone(),
                config,
                init_size_manager,
                true,
                sandbox_config.cgroup_parent.as_deref(),
            )
            .await?,
        );
        let pid = std::process::id();

        let sandbox_annotations = sandbox_config.annotations.clone();
        let sandbox = sandbox::VirtSandbox::new(
            sid,
            msg_sender,
            agent.clone(),
            hypervisor.clone(),
            resource_manager.clone(),
            sandbox_config,
            factory,
        )
        .await
        .context("new virt sandbox")?;
        // The rootless VMM user, the created netns and the cgroups exist from
        // here on, and only the state tells recovery about them.
        sandbox
            .save()
            .await
            .context("save the initial sandbox state")?;
        let container_manager = container_manager::VirtContainerManager::new(
            sid,
            pid,
            agent,
            hypervisor,
            resource_manager,
            sandbox.oom_notifier(),
            sandbox_annotations,
        );
        Ok(RuntimeInstance {
            sandbox: Arc::new(sandbox),
            container_manager: Arc::new(container_manager),
        })
    }

    fn cleanup(&self, _id: &str) -> Result<()> {
        // TODO
        Ok(())
    }
}

async fn build_vm_from_template(
    config: &TomlConfig,
    path: &Path,
) -> Result<(Arc<dyn Hypervisor>, Arc<dyn Agent>)> {
    let mut toml_config = config.clone();
    let hypervisor_name = toml_config.runtime.hypervisor_name.clone();
    if let Some(h) = toml_config.hypervisor.get_mut(&hypervisor_name) {
        h.vm_template.boot_to_be_template = false;
        h.vm_template.boot_from_template = true;
        h.vm_template.memory_path = path.join("memory").to_string_lossy().to_string();
        h.vm_template.device_state_path = template_device_state_path(&hypervisor_name, path)
            .to_string_lossy()
            .to_string();
    } else {
        return Err(anyhow!("hypervisor '{}' not found", hypervisor_name));
    }
    let hypervisor = new_hypervisor(&toml_config)
        .await
        .context("new hypervisor")?;
    let agent = new_agent(&toml_config).context("new agent")? as Arc<dyn agent::Agent>;

    Ok((hypervisor, agent))
}

async fn new_hypervisor(toml_config: &TomlConfig) -> Result<Arc<dyn Hypervisor>> {
    let hypervisor_name = &toml_config.runtime.hypervisor_name;
    let hypervisor_config = toml_config
        .hypervisor
        .get(hypervisor_name)
        .ok_or_else(|| anyhow!("failed to get hypervisor for {}", hypervisor_name))
        .context("get hypervisor")?;

    // TODO: support other hypervisor
    // issue: https://github.com/kata-containers/kata-containers/issues/4634
    match hypervisor_name.as_str() {
        #[cfg(all(
            feature = "dragonball",
            any(target_arch = "x86_64", target_arch = "aarch64")
        ))]
        HYPERVISOR_DRAGONBALL => {
            let hypervisor = Dragonball::new();
            hypervisor
                .set_hypervisor_config(hypervisor_config.clone())
                .await;
            if toml_config.runtime.use_passfd_io {
                hypervisor
                    .set_passfd_listener_port(toml_config.runtime.passfd_listener_port)
                    .await;
            }
            Ok(Arc::new(hypervisor))
        }
        #[cfg(feature = "qemu")]
        HYPERVISOR_QEMU => {
            let hypervisor = Qemu::new();
            hypervisor
                .set_hypervisor_config(hypervisor_config.clone())
                .await;
            Ok(Arc::new(hypervisor))
        }
        #[cfg(all(
            feature = "firecracker",
            any(target_arch = "x86_64", target_arch = "aarch64")
        ))]
        HYPERVISOR_FIRECRACKER => {
            let hypervisor = Firecracker::new();
            hypervisor
                .set_hypervisor_config(hypervisor_config.clone())
                .await;
            Ok(Arc::new(hypervisor))
        }
        #[cfg(all(
            feature = "cloud-hypervisor",
            any(target_arch = "x86_64", target_arch = "aarch64")
        ))]
        HYPERVISOR_NAME_CH => {
            let hypervisor = CloudHypervisor::new();
            hypervisor
                .set_hypervisor_config(hypervisor_config.clone())
                .await;
            Ok(Arc::new(hypervisor))
        }
        #[cfg(feature = "remote")]
        HYPERVISOR_REMOTE => {
            let hypervisor = Remote::new();
            hypervisor
                .set_hypervisor_config(hypervisor_config.clone())
                .await;
            Ok(Arc::new(hypervisor))
        }
        #[cfg(all(
            feature = "openvmm",
            any(target_arch = "x86_64", target_arch = "aarch64")
        ))]
        HYPERVISOR_NAME_OPENVMM => {
            let hypervisor = OpenVmm::new();
            hypervisor
                .set_hypervisor_config(hypervisor_config.clone())
                .await;
            Ok(Arc::new(hypervisor))
        }
        _ => Err(anyhow!("Unsupported hypervisor {}", hypervisor_name)),
    }
}

fn new_agent(toml_config: &TomlConfig) -> Result<Arc<KataAgent>> {
    let agent_name = &toml_config.runtime.agent_name;
    let agent_config = toml_config
        .agent
        .get(agent_name)
        .ok_or_else(|| anyhow!("failed to get agent for {}", agent_name))
        .context("get agent")?;
    match agent_name.as_str() {
        AGENT_KATA => {
            let agent = KataAgent::new(agent_config.clone());
            Ok(Arc::new(agent))
        }
        _ => Err(anyhow!("Unsupported agent {}", agent_name)),
    }
}

#[cfg(test)]
mod test {

    use super::*;

    fn default_toml_config_agent() -> Result<TomlConfig> {
        let config_content = r#"
[agent.kata]
container_pipe_size=1

[runtime]
agent_name="kata"
        "#;
        TomlConfig::load(config_content).map_err(|e| anyhow!("can not load config toml: {}", e))
    }

    #[test]
    fn test_new_agent() {
        let toml_config = default_toml_config_agent().unwrap();

        let res = new_agent(&toml_config);
        assert!(res.is_ok());
    }

    #[tokio::test]
    async fn disabled_hypervisors_are_rejected() {
        let supported_arch = cfg!(any(target_arch = "x86_64", target_arch = "aarch64"));
        let backends = [
            ("qemu", cfg!(feature = "qemu")),
            ("remote", cfg!(feature = "remote")),
            (
                "firecracker",
                supported_arch && cfg!(feature = "firecracker"),
            ),
            ("clh", supported_arch && cfg!(feature = "cloud-hypervisor")),
            ("openvmm", supported_arch && cfg!(feature = "openvmm")),
            ("dragonball", supported_arch && cfg!(feature = "dragonball")),
        ];

        for (name, enabled) in backends {
            if enabled {
                continue;
            }
            let mut config = TomlConfig::default();
            config.runtime.hypervisor_name = name.into();
            config.hypervisor.insert(name.into(), Default::default());

            let error = new_hypervisor(&config).await.unwrap_err();
            assert_eq!(error.to_string(), format!("Unsupported hypervisor {name}"));
        }
    }

    #[cfg(feature = "qemu")]
    #[tokio::test]
    async fn test_new_hypervisor() {
        VirtContainer::init().unwrap();

        let toml_config = {
            let config_content = r#"
[hypervisor.qemu]
path = "/bin/echo"
kernel = "/bin/echo"
image = "/bin/echo"
firmware = ""

[runtime]
hypervisor_name="qemu"
"#;
            TomlConfig::load(config_content).map_err(|e| anyhow!("can not load config toml: {}", e))
        }
        .unwrap();

        let res = new_hypervisor(&toml_config).await;
        assert!(res.is_ok());
    }
}
