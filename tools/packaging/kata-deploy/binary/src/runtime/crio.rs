// Copyright (c) 2019 Kata Containers community
// Copyright (c) 2025 NVIDIA Corporation
//
// SPDX-License-Identifier: Apache-2.0

use crate::config;
use crate::config::{Config, CustomRuntime};
use crate::utils;
use anyhow::Result;
use log::info;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

struct CrioRuntimeParams<'a> {
    /// Runtime name (e.g., "kata-qemu")
    runtime_name: &'a str,
    /// Path to the shim binary
    runtime_path: String,
    /// Path to the kata configuration file
    config_path: String,
    /// Whether to enable guest-pull (runtime_pull_image = true)
    guest_pull: bool,
}

fn write_crio_runtime_config(file: &mut fs::File, params: &CrioRuntimeParams) -> Result<()> {
    let kata_conf = format!("crio.runtime.runtimes.{}", params.runtime_name);

    writeln!(file)?;
    writeln!(file, "[{kata_conf}]")?;
    writeln!(
        file,
        r#"	runtime_path = "{}"
	runtime_type = "vm"
	runtime_root = "/run/vc"
	runtime_config_path = "{}"
	privileged_without_host_devices = true
	allowed_annotations = ["io.katacontainers.container.guest_device_hardening_exemptions"]"#,
        params.runtime_path, params.config_path
    )?;

    if params.guest_pull {
        writeln!(file, r#"	runtime_pull_image = true"#)?;
    }

    Ok(())
}

pub async fn configure_crio_runtime(config: &Config, shim: &str) -> Result<()> {
    let runtime_name = config::shim_handler(shim, config.multi_install_suffix.as_deref());
    let configuration = format!("configuration-{shim}");

    // Determine if guest-pull is configured for this shim
    let guest_pull = config
        .pull_type_mapping_for_arch
        .as_ref()
        .map(|mapping| {
            mapping.split(',').any(|m| {
                let parts: Vec<&str> = m.split(':').collect();
                parts.len() == 2 && parts[0] == shim && parts[1] == "guest-pull"
            })
        })
        .unwrap_or(false);

    let params = CrioRuntimeParams {
        runtime_name: &runtime_name,
        runtime_path: utils::get_kata_containers_runtime_path(shim, &config.dest_dir),
        config_path: format!(
            "{}/{}.toml",
            utils::get_kata_containers_config_path(shim, &config.dest_dir),
            configuration
        ),
        guest_pull,
    };

    let conf_file = Path::new(&config.crio_drop_in_conf_file);
    let mut file = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(conf_file)?;

    write_crio_runtime_config(&mut file, &params)
}

pub async fn configure_custom_crio_runtime(
    config: &Config,
    custom_runtime: &CustomRuntime,
) -> Result<()> {
    info!(
        "Configuring custom CRI-O runtime: {}",
        custom_runtime.handler
    );

    let guest_pull = custom_runtime
        .crio_pull_type
        .as_ref()
        .map(|p| p == "guest-pull")
        .unwrap_or(false);

    let params = CrioRuntimeParams {
        runtime_name: &custom_runtime.handler,
        runtime_path: utils::get_kata_containers_runtime_path(
            &custom_runtime.base_config,
            &config.dest_dir,
        ),
        config_path: format!(
            "{}/share/defaults/kata-containers/custom-runtimes/{}/configuration-{}.toml",
            config.dest_dir, custom_runtime.handler, custom_runtime.base_config
        ),
        guest_pull,
    };

    let mut file = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&config.crio_drop_in_conf_file)?;

    write_crio_runtime_config(&mut file, &params)
}

pub async fn configure_crio(config: &Config) -> Result<()> {
    info!("Add Kata Containers as a supported runtime for CRIO:");

    fs::create_dir_all(&config.crio_drop_in_conf_dir)?;

    if Path::new(&config.crio_drop_in_conf_file).exists() {
        fs::remove_file(&config.crio_drop_in_conf_file)?;
    }
    fs::File::create(&config.crio_drop_in_conf_file)?;

    if Path::new(&config.crio_drop_in_conf_file_debug).exists() {
        fs::remove_file(&config.crio_drop_in_conf_file_debug)?;
    }
    fs::File::create(&config.crio_drop_in_conf_file_debug)?;

    let mut file = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&config.crio_drop_in_conf_file)?;
    writeln!(
        file,
        r#"[crio]
  storage_option = [
	"overlay.skip_mount_home=true",
  ]"#
    )?;

    for shim in &config.shims_for_arch {
        configure_crio_runtime(config, shim).await?;
    }

    if config.custom_runtimes_enabled {
        if config.custom_runtimes.is_empty() {
            anyhow::bail!(
                "Custom runtimes enabled but no custom runtimes found in configuration. \
                 Check that custom-runtimes.list exists and is readable."
            );
        }
        info!(
            "Configuring {} custom runtime(s) for CRI-O",
            config.custom_runtimes.len()
        );
        for custom_runtime in &config.custom_runtimes {
            configure_custom_crio_runtime(config, custom_runtime).await?;
        }
    }

    if config.debug {
        let mut debug_file = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&config.crio_drop_in_conf_file_debug)?;
        writeln!(
            debug_file,
            r#"[crio.runtime]
log_level = "debug""#
        )?;
    }

    utils::debug_log_file_contents(
        "CRI-O kata-deploy runtime drop-in",
        Path::new(&config.crio_drop_in_conf_file),
    );
    utils::debug_log_file_contents(
        "CRI-O kata-deploy debug drop-in",
        Path::new(&config.crio_drop_in_conf_file_debug),
    );

    Ok(())
}

/// Every CRI-O configuration file [`configure_crio`] writes, the runtime drop-in
/// first. The debug one is in there so that toggling debug reads as a change.
pub(crate) fn kata_cri_config_files(config: &Config) -> Vec<PathBuf> {
    vec![
        PathBuf::from(&config.crio_drop_in_conf_file),
        PathBuf::from(&config.crio_drop_in_conf_file_debug),
    ]
}

pub async fn cleanup_crio(config: &Config) -> Result<()> {
    if Path::new(&config.crio_drop_in_conf_file).exists() {
        fs::remove_file(&config.crio_drop_in_conf_file)?;
    }

    if config.debug && Path::new(&config.crio_drop_in_conf_file_debug).exists() {
        fs::remove_file(&config.crio_drop_in_conf_file_debug)?;
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn forwards_only_the_exact_hardening_exemption_annotation() {
        let mut file = tempfile::tempfile().unwrap();
        write_crio_runtime_config(
            &mut file,
            &CrioRuntimeParams {
                runtime_name: "kata-custom-debug",
                runtime_path: "/opt/kata/bin/shim".into(),
                config_path: "/opt/kata/config.toml".into(),
                guest_pull: true,
            },
        )
        .unwrap();
        use std::io::{Read, Seek};
        file.rewind().unwrap();
        let mut contents = String::new();
        file.read_to_string(&mut contents).unwrap();
        let config: toml_edit::DocumentMut = contents.parse().unwrap();
        let runtime = &config["crio"]["runtime"]["runtimes"]["kata-custom-debug"];
        assert_eq!(
            runtime["allowed_annotations"]
                .as_array()
                .unwrap()
                .iter()
                .map(|value| value.as_str().unwrap())
                .collect::<Vec<_>>(),
            vec!["io.katacontainers.container.guest_device_hardening_exemptions"]
        );
        assert_eq!(runtime["runtime_pull_image"].as_bool(), Some(true));
    }
}
