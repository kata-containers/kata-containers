// Copyright 2025 Kata Contributors
//
// SPDX-License-Identifier: Apache-2.0
//

use std::collections::HashMap;

use anyhow::{ensure, Context, Result};
use common::{
    config::{load_config, load_config_from},
    RuntimeHandler,
};
use kata_types::config::{hypervisor::host_memory_mib, TomlConfig};
use tokio::runtime::Runtime;
use virt_container::{factory, VirtContainer};

use crate::args::{FactoryArgs, FactorySubCommand};

pub fn handle_factory(factory_args: FactoryArgs) -> Result<()> {
    VirtContainer::init().context("failed to initialize virt container")?;
    let annotations = HashMap::new();
    let mut toml_config = match factory_args.config.as_ref() {
        Some(path) => load_config_from(&annotations, path).map(|(config, _)| config),
        None => load_config(&annotations, &None),
    }
    .context("failed to load runtime configuration")?;
    factory_args.apply_size(&mut toml_config)?;

    let rt = Runtime::new().context("failed to create Tokio runtime")?;
    rt.block_on(async {
        match &factory_args.command {
            FactorySubCommand::Init => {
                factory::init_factory_command(toml_config)
                    .await
                    .context("failed to initialize factory")?;
            }
            FactorySubCommand::Destroy => {
                factory::destroy_factory_command(toml_config)
                    .await
                    .context("failed to destroy factory")?;
            }
            FactorySubCommand::Status => {
                factory::status_factory_command(toml_config)
                    .await
                    .context("failed to query factory status")?;
            }
        }
        Ok(())
    })
}

impl FactoryArgs {
    fn apply_size(&self, config: &mut TomlConfig) -> Result<()> {
        let hv = config
            .hypervisor
            .get_mut(&config.runtime.hypervisor_name)
            .context("missing hypervisor configuration")?;

        if hv.factory.template_pool.is_none() {
            ensure!(
                self.cpus_override.is_none() && self.memory_override_mib.is_none(),
                "--cpus and --memory-mib require template_pool"
            );
            return Ok(());
        }

        let static_sizing = config.runtime.static_sandbox_resource_mgmt;

        if let Some(cpus) = self.cpus_override {
            ensure!(
                cpus.is_finite() && cpus > 0.0,
                "--cpus must be finite and positive"
            );
            hv.cpu_info.default_vcpus = cpus;
            if static_sizing {
                hv.cpu_info.default_maxvcpus = cpus.ceil() as u32;
            }
        }

        let memory = &mut hv.memory_info;
        if let Some(memory_mib) = self.memory_override_mib {
            if memory_mib > memory.default_maxmemory {
                ensure!(
                    static_sizing,
                    "--memory-mib exceeds default_maxmemory ({})",
                    memory.default_maxmemory
                );
                let host_mib = host_memory_mib()?;
                ensure!(
                    u64::from(memory_mib) <= host_mib,
                    "template memory exceeds host memory ({host_mib} MiB)"
                );
                memory.default_maxmemory = memory_mib;
            }
            memory.default_memory = memory_mib;
        }

        if static_sizing {
            ensure!(
                memory.default_memory <= memory.default_maxmemory,
                "default_memory ({} MiB) exceeds default_maxmemory ({} MiB); set default_maxmemory to at least {} MiB",
                memory.default_memory, memory.default_maxmemory, memory.default_memory
            );
        }

        config.validate().context("invalid template size")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;
    use std::convert::TryFrom;

    fn pool_config() -> TomlConfig {
        VirtContainer::init().unwrap();
        TomlConfig::load(
            r#"
            [runtime]
            hypervisor_name = "qemu"
            [hypervisor.qemu]
            path = "/bin/echo"
            kernel = "/bin/echo"
            image = "/bin/echo"
            default_vcpus = 1
            default_maxvcpus = 2
            default_memory = 512
            [hypervisor.qemu.factory]
            template_pool = "/pool"
        "#,
        )
        .unwrap()
    }

    #[test]
    fn factory_size_overrides() {
        let mut base = pool_config();
        let base_memory = base.hypervisor["qemu"].memory_info.default_memory;
        for (command, cpus, memory) in [
            ("factory init --cpus 0.5", 0.5, base_memory),
            ("factory status --memory-mib 768", 1.0, 768),
            ("factory destroy --cpus 0.5 --memory-mib 768", 0.5, 768),
        ] {
            let args = FactoryArgs::try_parse_from(command.split_whitespace()).unwrap();
            let mut config = base.clone();
            args.apply_size(&mut config).unwrap();
            let hv = &config.hypervisor["qemu"];
            assert_eq!(hv.cpu_info.default_vcpus, cpus);
            assert_eq!(hv.memory_info.default_memory, memory);
        }

        let factory = &mut base.hypervisor.get_mut("qemu").unwrap().factory;
        factory.template_pool = None;
        let destroy = FactoryArgs::try_parse_from(["factory", "destroy"]).unwrap();
        destroy.apply_size(&mut base).unwrap();
        let destroy = FactoryArgs::try_parse_from(["factory", "destroy", "--cpus", "1"]).unwrap();
        assert!(destroy
            .apply_size(&mut base)
            .unwrap_err()
            .to_string()
            .contains("template_pool"));
    }

    #[test]
    fn static_pool_rejects_configured_memory_above_maximum() {
        let mut config = pool_config();
        config.runtime.static_sandbox_resource_mgmt = true;
        let memory = &mut config.hypervisor.get_mut("qemu").unwrap().memory_info;
        memory.default_memory = 768;
        memory.default_maxmemory = 512;

        let args = FactoryArgs::try_parse_from(["factory", "init"]).unwrap();
        let err = args.apply_size(&mut config).unwrap_err();
        assert!(err
            .to_string()
            .contains("set default_maxmemory to at least 768 MiB"));
    }

    #[test]
    fn static_template_memory_cannot_exceed_host_memory() {
        let mut config = pool_config();
        config.runtime.static_sandbox_resource_mgmt = true;
        let Ok(too_large) = u32::try_from(host_memory_mib().unwrap() + 1) else {
            return; // Every representable CLI value fits on this host.
        };
        let args = FactoryArgs::try_parse_from([
            "factory",
            "init",
            "--memory-mib",
            &too_large.to_string(),
        ])
        .unwrap();
        assert!(args
            .apply_size(&mut config)
            .unwrap_err()
            .to_string()
            .contains("exceeds host memory"));
    }

    #[test]
    fn static_template_size_can_exceed_configured_maximums() {
        let mut base = pool_config();
        let hv = base.hypervisor.get_mut("qemu").unwrap();
        hv.cpu_info.default_maxvcpus = 1;
        hv.memory_info.default_maxmemory = 512;

        for (flag, value) in [("--cpus", "1.2"), ("--memory-mib", "768")] {
            let args = FactoryArgs::try_parse_from(["factory", "init", flag, value]).unwrap();
            assert!(args.apply_size(&mut base.clone()).is_err());
        }

        base.runtime.static_sandbox_resource_mgmt = true;
        let args = FactoryArgs::try_parse_from([
            "factory",
            "init",
            "--cpus",
            "1.2",
            "--memory-mib",
            "768",
        ])
        .unwrap();
        args.apply_size(&mut base).unwrap();
        let hv = &base.hypervisor["qemu"];
        assert_eq!(hv.cpu_info.default_vcpus, 1.2);
        assert_eq!(hv.cpu_info.default_maxvcpus, 2);
        assert_eq!(hv.memory_info.default_memory, 768);
        assert_eq!(hv.memory_info.default_maxmemory, 768);
    }
}
