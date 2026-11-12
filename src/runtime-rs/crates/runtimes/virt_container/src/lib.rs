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
use common::{
    message::Message, types::SandboxConfig, CheckpointRestoreRuntime, RuntimeHandler,
    RuntimeInstance,
};
use hypervisor::Hypervisor;
#[cfg(has_dragonball)]
use hypervisor::{dragonball::Dragonball, HYPERVISOR_DRAGONBALL};
#[cfg(has_firecracker)]
use hypervisor::{firecracker::Firecracker, HYPERVISOR_FIRECRACKER};
#[cfg(feature = "qemu")]
use hypervisor::{qemu::Qemu, HYPERVISOR_QEMU};
#[cfg(feature = "remote")]
use hypervisor::{remote::Remote, HYPERVISOR_REMOTE};
#[cfg(has_dragonball)]
use kata_types::config::DragonballConfig;
#[cfg(has_firecracker)]
use kata_types::config::FirecrackerConfig;
#[cfg(feature = "qemu")]
use kata_types::config::QemuConfig;
#[cfg(feature = "remote")]
use kata_types::config::RemoteConfig;
use kata_types::config::{hypervisor::register_hypervisor_plugin, TomlConfig};

#[cfg(has_cloud_hypervisor)]
use hypervisor::ch::CloudHypervisor;
#[cfg(has_cloud_hypervisor)]
use kata_types::config::{hypervisor::HYPERVISOR_NAME_CH, CloudHypervisorConfig};

#[cfg(has_openvmm)]
use hypervisor::{openvmm::OpenVmm, HYPERVISOR_NAME_OPENVMM};
#[cfg(has_openvmm)]
use kata_types::config::OpenVmmConfig;

use crate::factory::{
    matching_template_path,
    template::{Template, TemplateIdentity},
    template_device_state_path,
    vm::VmConfig,
};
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

/// Registers the hypervisor configuration plugins compiled into this runtime.
pub fn register_hypervisor_plugins() {
    #[cfg(has_dragonball)]
    {
        let dragonball_config = Arc::new(DragonballConfig::new());
        register_hypervisor_plugin("dragonball", dragonball_config);
    }

    #[cfg(has_firecracker)]
    {
        let firecracker_config = Arc::new(FirecrackerConfig::new());
        register_hypervisor_plugin("firecracker", firecracker_config);
    }

    #[cfg(feature = "qemu")]
    {
        let qemu_config = Arc::new(QemuConfig::new());
        register_hypervisor_plugin("qemu", qemu_config);
    }

    #[cfg(has_cloud_hypervisor)]
    {
        let ch_config = Arc::new(CloudHypervisorConfig::new());
        register_hypervisor_plugin(HYPERVISOR_NAME_CH, ch_config);
    }

    #[cfg(feature = "remote")]
    {
        let remote_config = Arc::new(RemoteConfig::new());
        register_hypervisor_plugin("remote", remote_config);
    }

    #[cfg(has_openvmm)]
    {
        let openvmm_config = Arc::new(OpenVmmConfig::new());
        register_hypervisor_plugin(HYPERVISOR_NAME_OPENVMM, openvmm_config);
    }
}

#[async_trait]
impl RuntimeHandler for VirtContainer {
    fn init() -> Result<()> {
        logging::register_subsystem_logger("runtimes", "virt-container");

        register_hypervisor_plugins();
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

        let (hypervisor, agent, template_identity) = if let Some(path) = template_path {
            build_vm_from_template(&config, &path)
                .await
                .context("build vm from template")?
        } else {
            (
                new_hypervisor(&config).await.context("new hypervisor")?,
                new_agent(&config).context("new agent")? as Arc<dyn agent::Agent>,
                None,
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
        let mut sandbox_files = Vec::new();
        if !sandbox_config.dns.is_empty() {
            sandbox_files.push("resolv.conf");
        }
        if !sandbox_config.hostname.is_empty() {
            sandbox_files.push("hostname");
        }
        let sandbox = sandbox::VirtSandbox::new(
            sid,
            msg_sender,
            agent.clone(),
            hypervisor.clone(),
            resource_manager.clone(),
            sandbox_config,
            factory,
            template_identity,
        )
        .await
        .context("new virt sandbox")?;
        // The rootless VMM user, the created netns and the cgroups exist from
        // here on, and only the state tells recovery about them.
        sandbox
            .save()
            .await
            .context("save the initial sandbox state")?;
        let sandbox = Arc::new(sandbox);
        let container_manager = Arc::new(
            container_manager::VirtContainerManager::new(
                sid,
                pid,
                agent,
                hypervisor,
                resource_manager,
                sandbox.oom_notifier(),
                sandbox_annotations,
            )
            .with_sandbox_files(sandbox_files),
        );
        Ok(RuntimeInstance {
            sandbox: sandbox.clone(),
            container_manager: container_manager.clone(),
            checkpoint_restore: Some(CheckpointRestoreRuntime {
                sandbox,
                container_manager,
            }),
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
) -> Result<(
    Arc<dyn Hypervisor>,
    Arc<dyn Agent>,
    Option<TemplateIdentity>,
)> {
    let template = Template::fetch(VmConfig::new(config), path.to_path_buf())
        .context("validate VM template metadata")?;
    let template_identity = template.identity()?.clone();
    let toml_config = config_for_template(config, path)?;
    let hypervisor = new_hypervisor(&toml_config)
        .await
        .context("new hypervisor")?;
    let agent = new_agent(&toml_config).context("new agent")? as Arc<dyn agent::Agent>;

    Ok((hypervisor, agent, Some(template_identity)))
}

fn config_for_template(config: &TomlConfig, path: &Path) -> Result<TomlConfig> {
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

    Ok(toml_config)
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
        #[cfg(has_dragonball)]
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
        #[cfg(has_firecracker)]
        HYPERVISOR_FIRECRACKER => {
            let hypervisor = Firecracker::new();
            hypervisor
                .set_hypervisor_config(hypervisor_config.clone())
                .await;
            Ok(Arc::new(hypervisor))
        }
        #[cfg(has_cloud_hypervisor)]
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
        #[cfg(has_openvmm)]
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

    #[test]
    fn test_config_for_template_uses_supplied_config() {
        let mut config = TomlConfig::default();
        config.runtime.hypervisor_name = HYPERVISOR_QEMU.to_string();

        let mut hypervisor = kata_types::config::Hypervisor::default();
        hypervisor.factory.template_path = "/tmp/canonical-template".to_string();
        hypervisor.device_info.default_bridges = 7;
        hypervisor.vm_template.boot_to_be_template = true;
        config
            .hypervisor
            .insert(HYPERVISOR_QEMU.to_string(), hypervisor);

        let template_config =
            config_for_template(&config, Path::new("/tmp/canonical-template")).unwrap();
        let original = &config.hypervisor[HYPERVISOR_QEMU];
        let derived = &template_config.hypervisor[HYPERVISOR_QEMU];

        assert!(original.vm_template.boot_to_be_template);
        assert!(!original.vm_template.boot_from_template);
        assert!(derived.vm_template.boot_from_template);
        assert!(!derived.vm_template.boot_to_be_template);
        assert_eq!(derived.device_info.default_bridges, 7);
        assert_eq!(
            derived.vm_template.memory_path,
            "/tmp/canonical-template/memory"
        );
        assert_eq!(
            derived.vm_template.device_state_path,
            "/tmp/canonical-template/state"
        );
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
