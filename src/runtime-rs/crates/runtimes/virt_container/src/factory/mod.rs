// Copyright 2025 Kata Contributors
//
// SPDX-License-Identifier: Apache-2.0
//

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{anyhow, Context, Result};
use hypervisor::HYPERVISOR_NAME_CH;
use kata_sys_util::mount::umount_all;
use kata_types::config::TomlConfig;
use resource::cpu_mem::initial_size::InitialSizeManager;
use serde::{Deserialize, Serialize};
use slog::{error, info, warn};

use crate::factory::{template::Template, vm::VmConfig};

pub mod template;
pub mod vm;

/// Returns the path to the hypervisor's device-state artifact in the template directory.
pub(crate) fn template_device_state_path(hypervisor_name: &str, template_path: &Path) -> PathBuf {
    let state_file = match hypervisor_name {
        HYPERVISOR_NAME_CH => "state.json",
        _ => "state",
    };

    template_path.join(state_file)
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct FactoryConfig {
    /// Path to the directory where VM templates are stored.
    #[serde(default)]
    pub template_path: PathBuf,

    /// Full configuration of the virtual machine to be used.
    #[serde(default)]
    pub vm_config: VmConfig,

    /// Whether VM template feature is enabled.
    #[serde(default)]
    pub template: bool,
}

impl FactoryConfig {
    fn new(toml_config: &TomlConfig) -> Result<Self> {
        let vm_config = VmConfig::new(toml_config);
        let template = vm_config.hypervisor_config.factory.enable_template;
        Ok(Self {
            template,
            template_path: template_path(&vm_config)?,
            vm_config,
        })
    }

    fn matching_template(self) -> Result<Box<Template>> {
        let expected = vm_config_value(&self.vm_config)?;
        let template = Template::fetch(self.vm_config, self.template_path)?;
        if Template::load_vm_config(&template.state_path)? != expected {
            return Err(anyhow!("sandbox VM config does not match the template"));
        }
        Ok(template)
    }
}

fn template_path(config: &VmConfig) -> Result<PathBuf> {
    let factory = &config.hypervisor_config.factory;
    let Some(pool) = &factory.template_pool else {
        return Ok(PathBuf::from(&factory.template_path));
    };
    let pool = Path::new(pool);
    if !pool.is_absolute() {
        return Err(anyhow!("template_pool must be an absolute directory"));
    }

    let mut config = vm_config_value(config)?;
    config.sort_all_objects();
    // This value only separates template-pool entries. It is not an asset
    // integrity check, so use a small stable identifier instead of SHA-256.
    let config_id = serde_json::to_vec(&config)?
        .into_iter()
        .fold(0xcbf29ce484222325_u64, |value, byte| {
            (value ^ u64::from(byte)).wrapping_mul(0x100000001b3)
        });
    Ok(pool.join(format!("vm-{config_id:016x}")))
}

/// Load a template only when its snapshot files and saved configuration match.
pub(crate) fn matching_template(config: &TomlConfig) -> Result<Box<Template>> {
    FactoryConfig::new(config)?.matching_template()
}

#[cfg(test)]
fn matching_template_path(config: &TomlConfig) -> Result<PathBuf> {
    Ok(matching_template(config)?.state_path)
}

/// The config used to match templates, ignoring the template paths and flags.
pub(crate) fn vm_config_value(config: &VmConfig) -> Result<serde_json::Value> {
    let mut config = config.clone();
    config.hypervisor_config.vm_template = Default::default();
    if config.hypervisor_config.factory.template_pool.is_some() {
        // Match boot resources after sizing, regardless of how much came from overhead.
        let cpu = &mut config.hypervisor_config.cpu_info;
        cpu.default_vcpus = cpu.default_vcpus.ceil();
        cpu.overhead_vcpus = 0.0;
        config.hypervisor_config.memory_info.overhead_memory = 0;
        // Where snapshots are stored does not affect the guest configuration.
        config.hypervisor_config.factory = Default::default();
    }

    Ok(normalize_vm_config(serde_json::to_value(config)?))
}

fn normalize_vm_config(mut value: serde_json::Value) -> serde_json::Value {
    if let Some(hypervisor) = value
        .get_mut("hypervisor_config")
        .and_then(serde_json::Value::as_object_mut)
    {
        for field in [
            "valid_hypervisor_paths",
            "valid_ctlpaths",
            "valid_jailer_paths",
        ] {
            hypervisor.remove(field);
        }
    }
    value
}

fn validate_factory_config(mut toml_config: TomlConfig) -> Result<(TomlConfig, FactoryConfig)> {
    // Give the template the CPU and memory of a sandbox without resource limits.
    InitialSizeManager::new_from(&HashMap::new())?
        .setup_config(&mut toml_config)
        .context("setup template vm size")?;

    let factory_config = FactoryConfig::new(&toml_config)?;

    if !factory_config.template {
        return Err(anyhow!("vm factory is not enabled"));
    }

    Ok((toml_config, factory_config))
}

pub async fn init_factory_command(toml_config: TomlConfig) -> Result<()> {
    let (toml_config, mut factory_config) = validate_factory_config(toml_config)?;

    new_factory(&mut factory_config, toml_config, false)
        .await
        .context("new factory")?;

    info!(sl!(), "create vm factory successfully"; "template_path" => ?factory_config.template_path);

    Ok(())
}

pub async fn destroy_factory_command(toml_config: TomlConfig) -> Result<()> {
    let (toml_config, mut factory_config) = validate_factory_config(toml_config)?;

    new_factory(&mut factory_config, toml_config, true)
        .await
        .context("new factory")?;

    close_factory(&mut factory_config).context(" close VM factory")?;

    info!(sl!(), "vm factory destroyed");
    Ok(())
}

pub async fn status_factory_command(toml_config: TomlConfig) -> Result<()> {
    let (_, factory_config) = validate_factory_config(toml_config)?;
    match factory_config.matching_template() {
        Ok(template) => {
            info!(sl!(), "vm factory is on"; "template_path" => ?template.state_path)
        }
        Err(err) => info!(sl!(), "vm factory is off"; "reason" => %err),
    }

    Ok(())
}

pub async fn new_factory(
    config: &mut FactoryConfig,
    toml_config: TomlConfig,
    fetch_only: bool,
) -> Result<()> {
    if !config.template {
        anyhow::bail!("template must be enabled");
    } else {
        let path = config.template_path.clone();
        if fetch_only {
            Template::fetch(config.vm_config.clone(), path).context("fetch VM template")?;
        } else {
            Template::create(config.vm_config.clone(), toml_config, path)
                .await
                .context("initialize VM template factory")?;
        }
    }

    Ok(())
}

pub fn close_factory(config: &mut FactoryConfig) -> Result<()> {
    let state_path = &config.template_path;

    // Check if the path exists
    if !state_path.exists() {
        warn!(
            sl!(),
            "Template path {:?} does not exist, skipping unmount", state_path
        );
        return Ok(());
    }

    // Use umount_all to unmount all filesystems at the mountpoint
    // First try normal umount (lazy_umount = false)
    if let Err(e) = umount_all(state_path, false) {
        error!(sl!(), "Normal umount failed for {:?}: {}", state_path, e);

        // If normal umount fails, try lazy umount (with MNT_DETACH flag)
        umount_all(state_path, true)
            .with_context(|| format!("Failed to lazy unmount {}", state_path.display()))?;

        info!(sl!(), "Lazy umount succeeded for {:?}", state_path);
    } else {
        info!(sl!(), "Normal umount succeeded for {:?}", state_path);
    }

    // Remove the directory after successful unmount
    fs::remove_dir_all(state_path)
        .with_context(|| format!("failed to remove {}", state_path.display()))?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use kata_types::annotations::cri_containerd::{
        SANDBOX_CPU_PERIOD_KEY, SANDBOX_CPU_QUOTA_KEY, SANDBOX_MEM_KEY,
    };

    fn qemu_static_config(template_path: &Path) -> TomlConfig {
        // These fixtures exercise configuration matching, not the QEMU driver.
        kata_types::config::QemuConfig::new().register();
        TomlConfig::load(&format!(
            r#"
[hypervisor.qemu]
path = "/bin/echo"
kernel = "/bin/echo"
image = "/bin/echo"
firmware = ""

[hypervisor.qemu.factory]
enable_template = true
template_path = "{}"

[runtime]
hypervisor_name = "qemu"
static_sandbox_resource_mgmt = true
"#,
            template_path.display()
        ))
        .unwrap()
    }

    fn sandbox_config(config: &TomlConfig, annotations: HashMap<String, String>) -> TomlConfig {
        let mut config = config.clone();
        InitialSizeManager::new_from(&annotations)
            .unwrap()
            .setup_config(&mut config)
            .unwrap();
        config
    }

    fn save_fixture(config: &FactoryConfig) {
        fs::create_dir_all(&config.template_path).unwrap();
        fs::write(config.template_path.join("memory"), b"memory").unwrap();
        fs::write(config.template_path.join("state"), b"state").unwrap();
        let template = Template::new(config.vm_config.clone(), config.template_path.clone());
        template.save_vm_config().unwrap();
        template.publish_test_identity().unwrap();
    }

    #[test]
    fn template_is_used_only_when_its_saved_vm_config_matches() {
        let dir = tempfile::tempdir().unwrap();
        let config = qemu_static_config(dir.path());
        let (_, factory_config) = validate_factory_config(config.clone()).unwrap();
        let unlimited = sandbox_config(&config, HashMap::new());
        assert!(matching_template_path(&unlimited).is_err());

        save_fixture(&factory_config);
        assert_eq!(matching_template_path(&unlimited).unwrap(), dir.path());

        let limits = HashMap::from([(SANDBOX_MEM_KEY.to_string(), (512u64 << 20).to_string())]);
        let limited = sandbox_config(&config, limits);
        assert!(matching_template_path(&limited).is_err());

        fs::remove_file(dir.path().join("vm_config.json")).unwrap();
        assert!(factory_config.matching_template().is_err());
    }

    #[test]
    fn template_pool_matches_boot_vcpus() {
        for (overhead, effective_vcpus) in [(0.18, 1.18), (0.121, 1.121)] {
            let dir = tempfile::tempdir().unwrap();
            let mut profile = qemu_static_config(dir.path());
            let hv = profile.hypervisor.get_mut("qemu").unwrap();
            hv.factory.template_pool = Some(dir.path().display().to_string());
            hv.cpu_info.default_vcpus = effective_vcpus;
            hv.cpu_info.overhead_vcpus = overhead;
            hv.memory_info.default_memory = 768;
            hv.memory_info.overhead_memory = 0;
            let mut sandbox = sandbox_config(
                &profile,
                HashMap::from([
                    (SANDBOX_CPU_PERIOD_KEY.into(), "100000".into()),
                    (SANDBOX_CPU_QUOTA_KEY.into(), "100000".into()),
                    (SANDBOX_MEM_KEY.into(), (768_u64 << 20).to_string()),
                ]),
            );
            let (_, template) = validate_factory_config(profile).unwrap();
            save_fixture(&template);
            assert_eq!(
                matching_template_path(&sandbox).unwrap(),
                template.template_path
            );

            let cpu = &mut sandbox.hypervisor.get_mut("qemu").unwrap().cpu_info;
            cpu.default_vcpus = 1.0;
            assert!(matching_template_path(&sandbox).is_err());
            let cpu = &mut sandbox.hypervisor.get_mut("qemu").unwrap().cpu_info;
            cpu.default_vcpus = effective_vcpus;
            cpu.default_maxvcpus = 4;
            assert!(matching_template_path(&sandbox).is_err());
        }
    }

    #[test]
    fn template_pool_selects_the_effective_sandbox_size() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = qemu_static_config(&dir.path().join("legacy"));
        let hypervisor = config.hypervisor.get_mut("qemu").unwrap();
        hypervisor.factory.template_pool = Some(dir.path().join("pool").display().to_string());
        hypervisor.cpu_info.default_vcpus = 1.0;
        hypervisor.memory_info.default_memory = 768;
        hypervisor.memory_info.default_maxmemory = 768;
        hypervisor.memory_info.overhead_memory = 32;
        let (_, default) = validate_factory_config(config.clone()).unwrap();
        save_fixture(&default);

        let sandbox = |cpus: u32, mib: u64| {
            sandbox_config(
                &config,
                HashMap::from([
                    (SANDBOX_MEM_KEY.to_string(), (mib << 20).to_string()),
                    (SANDBOX_CPU_PERIOD_KEY.to_string(), "100000".to_string()),
                    (
                        SANDBOX_CPU_QUOTA_KEY.to_string(),
                        (cpus * 100000).to_string(),
                    ),
                ]),
            )
        };
        let large = sandbox(1, 512);
        let more_cpus = sandbox(2, 512);
        let unavailable = sandbox(1, 1024);
        assert!(matching_template_path(&large).is_err());

        // Factory init for the larger spec uses effective defaults rather than
        // the annotations that a real sandbox receives from the caller.
        let mut profile = large.clone();
        let hv = profile.hypervisor.get_mut("qemu").unwrap();
        assert_eq!(hv.memory_info.default_memory, 544);
        hv.memory_info.overhead_memory = 0;
        hv.factory.template_path = "/unused".into();
        let (_, large_template) = validate_factory_config(profile).unwrap();
        save_fixture(&large_template);
        assert!(matching_template_path(&more_cpus).is_err());
        let (_, cpu_template) = validate_factory_config(more_cpus.clone()).unwrap();
        save_fixture(&cpu_template);
        assert_ne!(cpu_template.template_path, large_template.template_path);
        assert_eq!(
            matching_template_path(&more_cpus).unwrap(),
            cpu_template.template_path
        );

        let default_vm = sandbox_config(&config, HashMap::new());
        assert_ne!(default.template_path, large_template.template_path);
        assert_eq!(
            matching_template_path(&default_vm).unwrap(),
            default.template_path
        );
        assert_eq!(
            matching_template_path(&sandbox(1, 768 - 32)).unwrap(),
            default.template_path
        );
        assert_eq!(
            matching_template_path(&large).unwrap(),
            large_template.template_path
        );
        assert!(matching_template_path(&unavailable).is_err());

        fs::remove_file(large_template.template_path.join("state")).unwrap();
        assert!(matching_template_path(&large).is_err());
        assert!(matching_template_path(&default_vm).is_ok());
    }

    #[test]
    fn template_matching_ignores_host_path_policy() {
        let dir = tempfile::tempdir().unwrap();
        let config = qemu_static_config(dir.path());
        let (mut config, factory) = validate_factory_config(config).unwrap();
        save_fixture(&factory);
        let hypervisor = config.hypervisor.get_mut("qemu").unwrap();
        hypervisor.valid_hypervisor_paths = vec!["/new/host/*".into()];
        hypervisor.valid_ctlpaths = vec!["/new/control/*".into()];
        hypervisor.valid_jailer_paths = vec!["/new/jailer/*".into()];
        matching_template_path(&config).unwrap();
        config
            .hypervisor
            .get_mut("qemu")
            .unwrap()
            .cpu_info
            .default_maxvcpus += 1;
        assert!(matching_template_path(&config).is_err());
    }
}
