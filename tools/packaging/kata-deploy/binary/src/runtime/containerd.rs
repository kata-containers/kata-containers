// Copyright (c) 2019 Kata Containers community
// Copyright (c) 2025 NVIDIA Corporation
//
// SPDX-License-Identifier: Apache-2.0

use crate::config;
use crate::config::{Config, ContainerdPaths, CustomRuntime, NYDUS_FOR_KATA_TEE};
use crate::utils;
use crate::utils::toml as toml_utils;
use anyhow::{Context, Result};
use log::info;
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

struct ContainerdRuntimeParams {
    /// Runtime name (e.g., "kata-qemu")
    runtime_name: String,
    /// Path to the shim binary
    runtime_path: String,
    /// Path to the kata configuration file
    config_path: String,
    /// Pod annotations to allow
    pod_annotations: String,
    /// Container annotations to allow
    container_annotations: String,
    /// Optional snapshotter to configure
    snapshotter: Option<String>,
    /// SandboxAPI selection for this handler, confirmed with the daemon.
    sandbox_api: SandboxApiConfig,
}

#[derive(Default)]
struct SandboxApiConfig {
    enabled: bool,
    disable_pause_image_pull: bool,
}

fn containerd_supports_disable_pause_image_pull(version: &str) -> bool {
    let Some(version) = version.strip_prefix("containerd://") else {
        return false;
    };
    let mut components = version.split('.');
    let major = components.next().and_then(|v| v.parse::<u32>().ok());
    let minor = components.next().and_then(|v| v.parse::<u32>().ok());
    matches!((major, minor), (Some(major), Some(minor)) if (major, minor) >= (2, 4))
}

const DEFAULT_CONTAINER_ANNOTATIONS: &str = "[\"io.kubernetes.container.terminationMessage*\"]";

/// Whether the handler uses the shim sandboxer. Asking for it where it cannot
/// work is an error: a handler quietly left on podsandbox would run its pods
/// through an API the agent policy was not generated for.
async fn sandbox_api_requested(config: &Config, base: &str, custom: Option<&str>) -> Result<bool> {
    if config.containerd_sandboxer_for(base, custom)? != "shim" {
        return Ok(false);
    }
    if !utils::is_rust_shim(base) {
        anyhow::bail!(
            "The shim sandboxer was requested for {base}, but the Go runtime does not implement Sandbox API"
        );
    }
    let version = config.resolve_container_runtime_version().await?;
    if !super::manager::containerd_version_is_2_or_newer(&version) {
        anyhow::bail!(
            "The shim sandboxer was requested for {base}, but it needs containerd 2 or newer and this node runs {version}"
        );
    }
    Ok(true)
}

pub async fn containerd_sandboxer_check(config: &Config) -> Result<()> {
    for shim in &config.shims_for_arch {
        sandbox_api_requested(config, shim, None).await?;
    }
    if config.custom_runtimes_enabled {
        for runtime in &config.custom_runtimes {
            sandbox_api_requested(
                config,
                &runtime.base_config,
                runtime.containerd_sandboxer.as_deref(),
            )
            .await?;
        }
    }
    Ok(())
}

fn sandboxer_socket_path(value: &str) -> Option<PathBuf> {
    let path = Path::new(value.strip_prefix("unix://").unwrap_or(value));
    path.is_absolute().then(|| path.to_path_buf())
}

async fn effective_sandbox_api(
    config: &Config,
    base: &str,
    custom: Option<&str>,
) -> Result<SandboxApiConfig> {
    if !sandbox_api_requested(config, base, custom).await? {
        return Ok(SandboxApiConfig::default());
    }
    // The version does not tell whether the running daemon has a usable shim
    // sandbox controller: the plugin can be disabled or fail to initialize.
    let socket = std::env::var("CONTAINERD_SANDBOXER_SOCKET")
        .ok()
        .and_then(|value| sandboxer_socket_path(&value))
        .with_context(|| {
            format!(
                "The shim sandboxer was requested for {base}, but there is no local containerd socket to check it with"
            )
        })?;
    let available = utils::containerd::sandbox_api_available(&socket)
        .await
        .with_context(|| {
            format!(
                "The shim sandboxer was requested for {base}, but containerd could not be asked for its sandbox controllers"
            )
        })?;
    if !available {
        anyhow::bail!(
            "The shim sandboxer was requested for {base}, but containerd's shim sandbox controller is missing, disabled, or failed to initialize"
        );
    }
    let version = config.resolve_container_runtime_version().await?;
    Ok(SandboxApiConfig {
        enabled: true,
        disable_pause_image_pull: containerd_supports_disable_pause_image_pull(&version),
    })
}

fn format_toml_string_array(values: &[String]) -> String {
    let quoted: Vec<String> = values.iter().map(|v| format!("\"{v}\"")).collect();
    format!("[{}]", quoted.join(", "))
}

fn hypervisor_annotation_pattern(name: &str) -> String {
    let name = name.trim();
    if name.starts_with("io.katacontainers.") {
        name.to_string()
    } else {
        format!("io.katacontainers.config.hypervisor.{name}")
    }
}

/// Read in the order Kata itself merges them: a drop-in setting the key
/// replaces that hypervisor's list rather than adding to it.
fn effective_enable_annotations(kata_config_file: &Path) -> Result<Vec<String>> {
    let mut by_hypervisor = toml_utils::get_hypervisor_enable_annotations(kata_config_file)?;

    if let Some(drop_in_dir) = kata_config_file.parent().map(|p| p.join("config.d")) {
        if drop_in_dir.is_dir() {
            let mut files: Vec<PathBuf> = fs::read_dir(&drop_in_dir)
                .with_context(|| format!("Failed to read drop-in directory {drop_in_dir:?}"))?
                .filter_map(|entry| entry.ok())
                .map(|entry| entry.path())
                .filter(|path| path.extension().is_some_and(|ext| ext == "toml"))
                .collect();
            files.sort();
            for file in files {
                for (hypervisor, annotations) in
                    toml_utils::get_hypervisor_enable_annotations(&file)?
                {
                    by_hypervisor.insert(hypervisor, annotations);
                }
            }
        }
    }

    let mut annotations: Vec<String> = by_hypervisor.into_values().flatten().collect();
    annotations.sort();
    annotations.dedup();
    Ok(annotations)
}

fn pod_annotations_for_kata_config(kata_config_file: &Path, extra: &[String]) -> Result<String> {
    if !kata_config_file.exists() {
        anyhow::bail!(
            "Kata configuration {} not found; cannot derive containerd pod_annotations",
            kata_config_file.display()
        );
    }

    let mut annotations = Vec::new();

    for name in effective_enable_annotations(kata_config_file)? {
        if name.trim().is_empty() {
            continue;
        }
        annotations.push(hypervisor_annotation_pattern(&name));
    }

    annotations.extend(
        extra
            .iter()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty()),
    );
    annotations.sort();
    annotations.dedup();
    Ok(format_toml_string_array(&annotations))
}

/// Plugin ID for CRI runtime in containerd config v3 (version = 3).
const CONTAINERD_V3_RUNTIME_PLUGIN_ID: &str = "\"io.containerd.cri.v1.runtime\"";
/// Plugin ID for CRI in containerd config v2 (version = 2).
const CONTAINERD_V2_CRI_PLUGIN_ID: &str = "\"io.containerd.grpc.v1.cri\"";
/// Legacy plugin key when config has no version (pre-v2).
const CONTAINERD_LEGACY_CRI_PLUGIN_ID: &str = "cri";
/// Plugin ID for CRI images in containerd config v3 (version = 3).
const CONTAINERD_CRI_IMAGES_PLUGIN_ID: &str = "\"io.containerd.cri.v1.images\"";
/// Plugin table for CRI containerd in v2 (disable_snapshot_annotations lives here).
const CONTAINERD_CRI_CONTAINERD_TABLE_V2: &str = "\"io.containerd.grpc.v1.cri\".containerd";

fn is_k3s_or_rke2(runtime: &str) -> bool {
    matches!(runtime, "k3s" | "k3s-agent" | "rke2-agent" | "rke2-server")
}

fn schema_version_from_k3s_rke2_rendered_config() -> Option<u32> {
    fs::read_to_string(crate::config::k3s_rke2_rendered_config_path())
        .ok()
        .and_then(|c| utils::major_version_from_config_toml(&c))
}

/// If `primary_schema` is unset, try the rendered K3s/RKE2 `config.toml`.
/// In strict `get_containerd_pluginid` parsing, this only applies when the primary config is
/// readable but has no root `version`; missing-file fallback only happens in lenient readers.
fn schema_version_with_k3s_rke2_fallback(
    primary_schema: Option<u32>,
    runtime: &str,
) -> Option<u32> {
    primary_schema.or_else(|| {
        if is_k3s_or_rke2(runtime) {
            schema_version_from_k3s_rke2_rendered_config()
        } else {
            None
        }
    })
}

/// Root config schema `version = N` using lenient reads.
///
/// Reads `primary` via `fs::read_to_string`; on failure (missing path, permissions, etc.)
/// the parsed schema is treated as unset. If that result has no root `version`, or the read
/// failed, falls back to the rendered K3s/RKE2 `/etc/containerd/config.toml` when `runtime`
/// is k3s/rke2 (covers templates without `version`, transient mounts, and similar).
fn schema_version_relaxed(primary: &str, runtime: &str) -> Option<u32> {
    let primary_v = fs::read_to_string(primary)
        .ok()
        .and_then(|c| utils::major_version_from_config_toml(&c));
    schema_version_with_k3s_rke2_fallback(primary_v, runtime)
}

fn containerd_config_schema_version(paths: &ContainerdPaths, runtime: &str) -> Option<u32> {
    schema_version_relaxed(&paths.config_file, runtime)
}

/// TOML path for containerd log level when DEBUG=true.
/// All released containerd config schema versions (including v4) use the
/// top-level `[debug]` table with `level`, `format`, and `log_trace_id` keys.
fn containerd_debug_level_toml_path(_config_schema_version: Option<u32>) -> &'static str {
    ".debug.level"
}

/// Installs only add keys, so debug going off has to remove the level. Only
/// ours: another value belongs to whoever set it.
fn write_containerd_debug_level(
    configuration_file: &Path,
    debug_path: &str,
    debug: bool,
) -> Result<()> {
    if debug {
        return toml_utils::set_toml_value(configuration_file, debug_path, "\"debug\"");
    }

    if toml_utils::get_toml_value(configuration_file, debug_path)
        .is_ok_and(|level| level == "debug")
    {
        toml_utils::delete_toml_value(configuration_file, debug_path)?;
    }

    Ok(())
}

/// Reads config and returns the CRI plugin ID used for *runtime* config (runtimes, snapshotter-per-runtime).
/// `runtime` selects K3s/RKE2 fallbacks when `config_file` is a template without `version`.
pub(crate) fn get_containerd_pluginid(config_file: &str, runtime: &str) -> Result<&'static str> {
    let content = fs::read_to_string(config_file)
        .with_context(|| format!("Failed to read containerd config file: {}", config_file))?;

    let v = schema_version_with_k3s_rke2_fallback(
        utils::major_version_from_config_toml(&content),
        runtime,
    );

    match v {
        Some(ver) if ver >= 3 => Ok(CONTAINERD_V3_RUNTIME_PLUGIN_ID),
        Some(2) => Ok(CONTAINERD_V2_CRI_PLUGIN_ID),
        _ => Ok(CONTAINERD_LEGACY_CRI_PLUGIN_ID),
    }
}

/// True when the containerd config uses split CRI plugins (`io.containerd.cri.v1.*`),
/// i.e. config schema version >= 3 (including containerd's newer defaults such as version 4).
fn is_containerd_v3_config(pluginid: &str) -> bool {
    pluginid == CONTAINERD_V3_RUNTIME_PLUGIN_ID
}

/// Maps the runtime plugin ID (from `get_containerd_pluginid` / K3s `paths.plugin_id`) to the table where
/// disable_snapshot_annotations lives. In v3 that's the *images* plugin; in v2 the CRI .containerd subtable.
pub(crate) fn pluginid_for_snapshotter_annotations(
    runtime_plugin_id: &str,
    config_file: &str,
) -> Result<&'static str> {
    if runtime_plugin_id == CONTAINERD_V3_RUNTIME_PLUGIN_ID {
        Ok(CONTAINERD_CRI_IMAGES_PLUGIN_ID)
    } else if runtime_plugin_id == CONTAINERD_V2_CRI_PLUGIN_ID {
        Ok(CONTAINERD_CRI_CONTAINERD_TABLE_V2)
    } else {
        anyhow::bail!(
            "Containerd config {} has no supported config schema (need version = 2 or version >= 3); cannot determine CRI plugin for snapshotter config",
            config_file
        )
    }
}

fn get_containerd_output_path(paths: &ContainerdPaths) -> PathBuf {
    if paths.use_drop_in {
        Path::new(&paths.drop_in_file).to_path_buf()
    } else {
        Path::new(&paths.config_file).to_path_buf()
    }
}

/// Every containerd configuration file [`configure_containerd`] can write, the
/// effective kata output file first.
///
/// All of them, because an unchanged kata drop-in says nothing about the user
/// drop-in next to it, or about the `imports` entry in the main config that
/// makes containerd read either of them in the first place.
pub(crate) async fn kata_cri_config_files(config: &Config, runtime: &str) -> Option<Vec<PathBuf>> {
    let paths = config.get_containerd_paths(runtime).await.ok()?;

    let mut files = vec![get_containerd_output_path(&paths)];
    if let Ok((user_drop_in, _)) =
        get_user_containerd_drop_in_output_path(&paths, config.multi_install_suffix.as_deref())
    {
        files.push(user_drop_in);
    }
    if let Some(imports_file) = &paths.imports_file {
        files.push(PathBuf::from(imports_file));
    }

    // Without drop-in support the output file is the main config, which is also
    // where imports would go.
    files.dedup();

    Some(files)
}

/// Suffixed, so two installations no longer share one file. `zz-` sorts it
/// after the kata drop-in, which makes it an override.
fn get_user_containerd_drop_in_output_path(
    paths: &ContainerdPaths,
    multi_install_suffix: Option<&str>,
) -> Result<(PathBuf, String)> {
    if !paths.use_drop_in {
        anyhow::bail!(
            "Containerd user drop-in requires drop-in support, but runtime config is in non-drop-in mode"
        );
    }

    let user_file_name = match multi_install_suffix {
        Some(suffix) if !suffix.is_empty() => format!("zz-kata-deploy-user-{suffix}.toml"),
        _ => "zz-kata-deploy-user.toml".to_string(),
    };

    let base_drop_in = Path::new(&paths.drop_in_file);
    let parent = base_drop_in.parent().ok_or_else(|| {
        anyhow::anyhow!("Failed to resolve parent directory for {base_drop_in:?}")
    })?;
    let host_path = parent.join(&user_file_name);
    let import_path = host_path.to_string_lossy().to_string();

    Ok((host_path, import_path))
}

fn configure_user_containerd_drop_in(config: &Config, paths: &ContainerdPaths) -> Result<()> {
    let Some(source_file) = config.containerd_user_drop_in_source_file.as_ref() else {
        return Ok(());
    };

    let source_path = Path::new(source_file);
    if !source_path.exists() {
        anyhow::bail!(
            "Configured CONTAINERD_USER_DROP_IN_SOURCE_FILE does not exist: {}",
            source_file
        );
    }

    let (user_drop_in_path, user_drop_in_import_path) =
        get_user_containerd_drop_in_output_path(paths, config.multi_install_suffix.as_deref())?;
    if let Some(parent) = user_drop_in_path.parent() {
        fs::create_dir_all(parent).with_context(|| {
            format!("Failed to create user containerd drop-in directory: {parent:?}")
        })?;
    }

    let source_content = fs::read(source_path)
        .with_context(|| format!("Failed to read user containerd drop-in: {source_path:?}"))?;
    if fs::read(&user_drop_in_path).is_ok_and(|current| current == source_content) {
        // Keep fs::copy's permission behavior without bumping the mtime used
        // to determine whether the running CRI has loaded this configuration.
        fs::set_permissions(&user_drop_in_path, fs::metadata(source_path)?.permissions())?;
    } else {
        fs::copy(source_path, &user_drop_in_path).with_context(|| {
            format!(
                "Failed to copy user containerd drop-in from {:?} to {:?}",
                source_path, user_drop_in_path
            )
        })?;
    }

    if let Some(imports_file) = &paths.imports_file {
        toml_utils::append_to_toml_array(
            Path::new(imports_file),
            ".imports",
            &format!("\"{}\"", user_drop_in_import_path),
        )?;
    }

    utils::debug_log_file_contents("Containerd user drop-in", &user_drop_in_path);

    Ok(())
}

fn containerd_runtimes_table(pluginid: &str) -> String {
    format!(".plugins.{pluginid}.containerd.runtimes")
}

fn containerd_runtime_platforms_table(handler: &str) -> String {
    format!(
        ".plugins.{}.runtime_platforms.\"{}\"",
        CONTAINERD_CRI_IMAGES_PLUGIN_ID, handler
    )
}

fn write_containerd_runtime_config(
    config_file: &Path,
    pluginid: &str,
    params: &ContainerdRuntimeParams,
) -> Result<()> {
    let runtime_table = format!(
        "{}.{}",
        containerd_runtimes_table(pluginid),
        params.runtime_name
    );
    let runtime_options_table = format!("{runtime_table}.options");
    log::info!(
        "Configuring containerd handler {} with sandboxer={}",
        params.runtime_name,
        if params.sandbox_api.enabled {
            "shim"
        } else {
            "podsandbox"
        }
    );
    // SandboxAPI resolves the shim from Runtime.Name (runtime_type), not the
    // CRI-only runtime_path override. Absolute runtime names are supported by
    // containerd and avoid handler-specific shim aliases on containerd's PATH.
    let runtime_type = if params.sandbox_api.enabled {
        params.runtime_path.clone()
    } else {
        format!("\"io.containerd.{}.v2\"", params.runtime_name)
    };

    toml_utils::set_toml_value(
        config_file,
        &format!("{runtime_table}.runtime_type"),
        &runtime_type,
    )?;
    toml_utils::set_toml_value(
        config_file,
        &format!("{runtime_table}.runtime_path"),
        &params.runtime_path,
    )?;
    toml_utils::set_toml_value(
        config_file,
        &format!("{runtime_table}.sandboxer"),
        if params.sandbox_api.enabled {
            "\"shim\""
        } else {
            "\"podsandbox\""
        },
    )?;
    let pause_image_pull_key = format!("{runtime_table}.disable_pause_image_pull");
    if params.sandbox_api.enabled && params.sandbox_api.disable_pause_image_pull {
        toml_utils::set_toml_value(config_file, &pause_image_pull_key, "true")?;
    } else {
        // A downgrade, or a handler moved back to podsandbox, must not keep a
        // key the older daemon does not know, or skip the image podsandbox needs.
        toml_utils::delete_toml_value(config_file, &pause_image_pull_key)?;
    }
    toml_utils::set_toml_value(
        config_file,
        &format!("{runtime_table}.privileged_without_host_devices"),
        "true",
    )?;
    toml_utils::set_toml_value(
        config_file,
        &format!("{runtime_table}.pod_annotations"),
        &params.pod_annotations,
    )?;
    toml_utils::set_toml_value(
        config_file,
        &format!("{runtime_table}.container_annotations"),
        &params.container_annotations,
    )?;
    toml_utils::set_toml_value(
        config_file,
        &format!("{runtime_options_table}.ConfigPath"),
        &params.config_path,
    )?;

    if let Some(ref snapshotter) = params.snapshotter {
        toml_utils::set_toml_value(
            config_file,
            &format!("{runtime_table}.snapshotter"),
            snapshotter,
        )?;
        // In containerd config v3 the CRI plugin is split into runtime and images,
        // and setting the snapshotter only on the runtime plugin is not enough for image
        // pull/prepare.
        //
        // The images plugin must have runtime_platforms.<runtime>.snapshotter so it
        // uses the correct snapshotter per runtime (e.g. nydus, erofs).
        //
        // A PR on the containerd side is open so we can rely on the runtime plugin
        // snapshotter alone: https://github.com/containerd/containerd/pull/12836
        if is_containerd_v3_config(pluginid) {
            toml_utils::set_toml_value(
                config_file,
                &format!(
                    "{}.snapshotter",
                    containerd_runtime_platforms_table(&params.runtime_name)
                ),
                snapshotter,
            )?;
        }
    }

    Ok(())
}

pub async fn configure_containerd_runtime(
    config: &Config,
    runtime: &str,
    shim: &str,
) -> Result<()> {
    log::info!("configure_containerd_runtime: Starting for shim={}", shim);

    let runtime_name = config::shim_handler(shim, config.multi_install_suffix.as_deref());
    let configuration = format!("configuration-{shim}");

    let paths = config.get_containerd_paths(runtime).await?;
    let sandbox_api = effective_sandbox_api(config, shim, None).await?;
    let configuration_file = get_containerd_output_path(&paths);
    let pluginid = match paths.plugin_id.as_deref() {
        Some(plugin_id) => plugin_id,
        None => get_containerd_pluginid(&paths.config_file, runtime)?,
    };

    log::info!(
        "configure_containerd_runtime: Writing to {:?}, pluginid={}",
        configuration_file,
        pluginid
    );

    let kata_config_path = format!(
        "{}/{}.toml",
        utils::get_kata_containers_config_path(shim, &config.dest_dir),
        configuration
    );
    let pod_annotations = pod_annotations_for_kata_config(
        Path::new(&kata_config_path),
        &config.extra_pod_annotations_for(shim),
    )?;
    let container_annotations = DEFAULT_CONTAINER_ANNOTATIONS.to_string();

    // Determine snapshotter if configured
    let snapshotter = config
        .snapshotter_handler_mapping_for_arch
        .as_ref()
        .and_then(|mapping| {
            mapping.split(',').find_map(|m| {
                let parts: Vec<&str> = m.split(':').collect();
                if parts.len() == 2 && parts[0] == shim {
                    let value = parts[1];
                    let snapshotter_value = if value == "nydus" {
                        match config.multi_install_suffix.as_ref() {
                            Some(suffix) if !suffix.is_empty() => {
                                format!("\"{NYDUS_FOR_KATA_TEE}-{suffix}\"")
                            }
                            _ => format!("\"{NYDUS_FOR_KATA_TEE}\""),
                        }
                    } else {
                        format!("\"{value}\"")
                    };
                    Some(snapshotter_value)
                } else {
                    None
                }
            })
        });

    let params = ContainerdRuntimeParams {
        runtime_name,
        runtime_path: format!(
            "\"{}\"",
            utils::get_kata_containers_runtime_path(shim, &config.dest_dir)
        ),
        config_path: format!("\"{kata_config_path}\""),
        pod_annotations,
        container_annotations,
        snapshotter,
        sandbox_api,
    };

    write_containerd_runtime_config(&configuration_file, pluginid, &params)?;

    let schema = containerd_config_schema_version(&paths, runtime);
    write_containerd_debug_level(
        &configuration_file,
        containerd_debug_level_toml_path(schema),
        config.debug,
    )?;

    Ok(())
}

/// Custom runtimes use an isolated config directory under custom-runtimes/{handler}/
pub async fn configure_custom_containerd_runtime(
    config: &Config,
    runtime: &str,
    custom_runtime: &CustomRuntime,
) -> Result<()> {
    log::info!(
        "configure_custom_containerd_runtime: Starting for handler={}",
        custom_runtime.handler
    );

    let base = &custom_runtime.base_config;
    let paths = config.get_containerd_paths(runtime).await?;
    let sandbox_api =
        effective_sandbox_api(config, base, custom_runtime.containerd_sandboxer.as_deref()).await?;
    let configuration_file = get_containerd_output_path(&paths);
    let pluginid = match paths.plugin_id.as_deref() {
        Some(plugin_id) => plugin_id,
        None => get_containerd_pluginid(&paths.config_file, runtime)?,
    };

    log::info!(
        "configure_custom_containerd_runtime: Writing to {:?}, pluginid={}",
        configuration_file,
        pluginid
    );

    let kata_config_path = format!(
        "{}/share/defaults/kata-containers/custom-runtimes/{}/configuration-{}.toml",
        config.dest_dir, custom_runtime.handler, custom_runtime.base_config
    );
    let mut extras = config.extra_pod_annotations_for(&custom_runtime.handler);
    // Variants are this install's own copy of a shim, so they inherit what the
    // chart asked for that shim. A user's custom runtime only shares its base
    // configuration, and gets what it was configured with.
    if custom_runtime.debug_variant {
        extras.extend(config.extra_pod_annotations_for(&custom_runtime.base_config));
    }
    extras.sort();
    extras.dedup();
    let pod_annotations = pod_annotations_for_kata_config(Path::new(&kata_config_path), &extras)?;
    let container_annotations = DEFAULT_CONTAINER_ANNOTATIONS.to_string();

    // Determine snapshotter if specified
    let snapshotter = custom_runtime.containerd_snapshotter.as_ref().map(|s| {
        if s == "nydus" {
            match config.multi_install_suffix.as_ref() {
                Some(suffix) if !suffix.is_empty() => format!("\"{NYDUS_FOR_KATA_TEE}-{suffix}\""),
                _ => format!("\"{NYDUS_FOR_KATA_TEE}\""),
            }
        } else {
            format!("\"{s}\"")
        }
    });

    let params = ContainerdRuntimeParams {
        runtime_name: custom_runtime.handler.clone(),
        runtime_path: format!(
            "\"{}\"",
            utils::get_kata_containers_runtime_path(&custom_runtime.base_config, &config.dest_dir)
        ),
        config_path: format!("\"{kata_config_path}\""),
        pod_annotations,
        container_annotations,
        snapshotter,
        sandbox_api,
    };

    write_containerd_runtime_config(&configuration_file, pluginid, &params)?;

    let schema = containerd_config_schema_version(&paths, runtime);
    write_containerd_debug_level(
        &configuration_file,
        containerd_debug_level_toml_path(schema),
        config.debug,
    )?;

    Ok(())
}

fn configured_containerd_handlers(config: &Config) -> HashSet<String> {
    let mut handlers: HashSet<String> = config.shim_handlers().into_iter().collect();
    if config.custom_runtimes_enabled {
        handlers.extend(config.custom_runtimes.iter().map(|r| r.handler.clone()));
    }
    handlers
}

/// Not always ours alone: without drop-in support this is the node's own
/// config, where handlers of the host's or another application's also live.
fn containerd_handler_is_owned_by_installation(
    config_file: &Path,
    pluginid: &str,
    handler: &str,
    dest_dir: &str,
) -> bool {
    let runtime_table = format!("{}.\"{}\"", containerd_runtimes_table(pluginid), handler);
    // Trailing separator, or /opt/kata claims the handlers of /opt/kata-dev.
    let owned_prefix = format!("{}/", dest_dir.trim_end_matches('/'));

    [
        format!("{runtime_table}.runtime_path"),
        format!("{runtime_table}.options.ConfigPath"),
    ]
    .iter()
    .any(|path| {
        toml_utils::get_toml_value(config_file, path)
            .is_ok_and(|value| value.starts_with(&owned_prefix))
    })
}

/// Installs only add, so a dropped handler stays advertised, config gone.
fn reconcile_containerd_runtimes(
    config_file: &Path,
    pluginid: &str,
    dest_dir: &str,
    configured: &HashSet<String>,
) -> Result<()> {
    let runtimes_table = containerd_runtimes_table(pluginid);

    for handler in toml_utils::get_toml_table_keys(config_file, &runtimes_table)? {
        if configured.contains(&handler)
            || !containerd_handler_is_owned_by_installation(
                config_file,
                pluginid,
                &handler,
                dest_dir,
            )
        {
            continue;
        }

        info!(
            "Removing stale containerd runtime handler '{}' from {}",
            handler,
            config_file.display()
        );
        toml_utils::delete_toml_value(config_file, &format!("{runtimes_table}.\"{handler}\""))?;

        // The images plugin registers it again, for the snapshotter.
        if is_containerd_v3_config(pluginid) {
            toml_utils::delete_toml_value(
                config_file,
                &containerd_runtime_platforms_table(&handler),
            )?;
        }
    }

    Ok(())
}

pub async fn configure_containerd(config: &Config, runtime: &str) -> Result<()> {
    info!("Add Kata Containers as a supported runtime for containerd");

    fs::create_dir_all("/etc/containerd/")?;

    // Get all paths and drop-in capability in one call
    let paths = config.get_containerd_paths(runtime).await?;

    if !paths.use_drop_in {
        // For non-drop-in, backup the correct config file for each runtime
        if Path::new(&paths.config_file).exists() {
            // Only what was found here before kata-deploy is worth preserving. A
            // configuration an earlier run of this install created is not, and
            // backing it up would make uninstall restore Kata's own handlers.
            if matches!(
                whole_file_disposition(&paths.config_file, &paths.backup_file),
                WholeFileConfig::Keep
            ) {
                fs::copy(&paths.config_file, &paths.backup_file)?;
            }
        } else {
            // Nothing to back up, so uninstall has no way to tell this file apart
            // from one an administrator wrote unless we say we made it.
            fs::write(created_marker_file(&paths.config_file), "")?;
        }
    } else {
        // Create the drop-in file directory and file
        let drop_in_file = paths.drop_in_file.clone();
        log::info!("Creating drop-in file at: {}", drop_in_file);

        if let Some(parent) = Path::new(&drop_in_file).parent() {
            log::info!("Creating parent directory: {:?}", parent);
            fs::create_dir_all(parent)
                .with_context(|| format!("Failed to create directory: {parent:?}"))?;
            log::info!("Successfully created parent directory");
        }

        // Create the file if it doesn't exist (with empty content)
        if !Path::new(&drop_in_file).exists() {
            log::info!("Drop-in file doesn't exist, creating it");
            fs::write(&drop_in_file, "")
                .with_context(|| format!("Failed to create drop-in file: {drop_in_file}"))?;
            log::info!("Successfully created drop-in file");
        } else {
            log::info!("Drop-in file already exists");
        }

        // Add the drop-in file to the imports array in the main config
        if let Some(imports_file) = &paths.imports_file {
            log::info!("Adding drop-in to imports in: {}", imports_file);
            let imports_path = ".imports";
            let drop_in_path = format!("\"{}\"", paths.drop_in_file);

            toml_utils::append_to_toml_array(Path::new(imports_file), imports_path, &drop_in_path)?;
            log::info!("Successfully added drop-in to imports array");
        } else {
            log::info!("Runtime auto-loads drop-in files, skipping imports");
            // Migrating to conf.d: drop any stale import a pre-conf.d
            // kata-deploy left in the main config so it can't dangle later.
            remove_legacy_drop_in_import(config)?;
        }
    }

    log::info!("Configuring {} shim(s)", config.shims_for_arch.len());
    for shim in &config.shims_for_arch {
        log::info!("Configuring runtime for shim: {}", shim);
        configure_containerd_runtime(config, runtime, shim).await?;
        log::info!("Successfully configured runtime for shim: {}", shim);
    }

    if config.custom_runtimes_enabled {
        if config.custom_runtimes.is_empty() {
            anyhow::bail!(
                "Custom runtimes enabled but no custom runtimes found in configuration. \
                 Check that custom-runtimes.list exists and is readable."
            );
        }
        log::info!(
            "Configuring {} custom runtime(s)",
            config.custom_runtimes.len()
        );
        for custom_runtime in &config.custom_runtimes {
            log::info!("Configuring custom runtime: {}", custom_runtime.handler);
            configure_custom_containerd_runtime(config, runtime, custom_runtime).await?;
            log::info!(
                "Successfully configured custom runtime: {}",
                custom_runtime.handler
            );
        }
    }

    let configuration_file = get_containerd_output_path(&paths);
    let pluginid = match paths.plugin_id.as_deref() {
        Some(plugin_id) => plugin_id,
        None => get_containerd_pluginid(&paths.config_file, runtime)?,
    };
    reconcile_containerd_runtimes(
        &configuration_file,
        pluginid,
        &config.dest_dir,
        &configured_containerd_handlers(config),
    )?;

    configure_user_containerd_drop_in(config, &paths)?;

    utils::debug_log_file_contents(
        "Containerd main config/template",
        Path::new(&paths.config_file),
    );
    if is_k3s_or_rke2(runtime) {
        utils::debug_log_file_contents(
            "Containerd rendered config",
            Path::new(crate::config::k3s_rke2_rendered_config_path()),
        );
    }
    if paths.use_drop_in {
        let drop_in_file = get_containerd_output_path(&paths);
        utils::debug_log_file_contents("Containerd kata-deploy drop-in", &drop_in_file);
    }

    log::info!("Successfully configured all containerd runtimes");
    Ok(())
}

/// Defensively remove a legacy kata-deploy entry from the main containerd
/// config's `imports` array.
///
/// kata-deploy versions predating the conf.d migration registered their drop-in
/// by appending `{dest_dir}/containerd/config.d/kata-deploy.toml` to the
/// `imports` array of the main containerd config. Since the conf.d migration
/// (containerd >= 2.2.0) we write to the auto-imported `/etc/containerd/conf.d/`
/// directory instead and no longer touch the `imports` array. When a node is
/// upgraded from a pre-conf.d kata-deploy to a conf.d-aware one, that stale
/// import survives: the new code never adds it (so never removes it either).
///
/// On uninstall we delete the artifacts directory (`dest_dir`) — including the
/// file the stale import still points at — and then restart containerd. The
/// restart fails because containerd imports a path that no longer exists,
/// wedging the node (pods stuck Terminating, new pods unable to start).
///
/// Scrubbing the stale import keeps the main config self-consistent across the
/// version boundary. It is a no-op on fresh conf.d installs (nothing to remove)
/// and on runtimes that still manage `imports` themselves (handled separately).
fn remove_legacy_drop_in_import(config: &Config) -> Result<()> {
    remove_legacy_drop_in_import_from(
        Path::new(&config.containerd_conf_file),
        &config.containerd_drop_in_conf_file,
    )
}

/// Pure core of [`remove_legacy_drop_in_import`], separated out so it can be
/// unit tested without constructing a full [`Config`].
fn remove_legacy_drop_in_import_from(main_config: &Path, legacy_import: &str) -> Result<()> {
    if !main_config.exists() {
        return Ok(());
    }

    // get_toml_array returns an empty Vec when the file has no `imports` array,
    // so this never errors (or accidentally removes anything) on a config we
    // never touched.
    let imports = toml_utils::get_toml_array(main_config, ".imports").unwrap_or_default();
    if !imports.iter().any(|entry| entry == legacy_import) {
        return Ok(());
    }

    log::info!(
        "Removing stale legacy kata-deploy import '{}' from {}",
        legacy_import,
        main_config.display()
    );
    toml_utils::remove_from_toml_array(main_config, ".imports", &format!("\"{legacy_import}\""))?;

    Ok(())
}

pub async fn cleanup_containerd(config: &Config, runtime: &str) -> Result<()> {
    // Get all paths and drop-in capability in one call
    let paths = config.get_containerd_paths(runtime).await?;

    if paths.use_drop_in {
        if config.containerd_user_drop_in_source_file.is_some() {
            let (user_drop_in_path, user_drop_in_import_path) =
                get_user_containerd_drop_in_output_path(
                    &paths,
                    config.multi_install_suffix.as_deref(),
                )?;
            if let Some(imports_file) = &paths.imports_file {
                toml_utils::remove_from_toml_array(
                    Path::new(imports_file),
                    ".imports",
                    &format!("\"{}\"", user_drop_in_import_path),
                )?;
            }
            if user_drop_in_path.exists() {
                fs::remove_file(&user_drop_in_path)?;
            }
        }

        // Remove drop-in from imports array (if we added it; K3s/RKE2 have imports_file = None)
        if let Some(imports_file) = &paths.imports_file {
            toml_utils::remove_from_toml_array(
                Path::new(imports_file),
                ".imports",
                &format!("\"{}\"", paths.drop_in_file),
            )?;
        }
        // Remove the drop-in file
        let drop_in_path = Path::new(&paths.drop_in_file).to_path_buf();
        if drop_in_path.exists() {
            fs::remove_file(&drop_in_path)?;
        }

        // When `imports_file` is None (e.g. conf.d auto-import on containerd
        // >= 2.2.0) we don't manage the imports array, so a stale entry left by
        // a pre-conf.d kata-deploy would otherwise dangle once the artifacts
        // are removed and containerd is restarted. Scrub it defensively.
        if paths.imports_file.is_none() {
            remove_legacy_drop_in_import(config)?;
        }

        return Ok(());
    }

    match whole_file_disposition(&paths.config_file, &paths.backup_file) {
        WholeFileConfig::Restore => {
            fs::remove_file(&paths.config_file)?;
            fs::rename(&paths.backup_file, &paths.config_file)?;
        }
        WholeFileConfig::Delete => {
            fs::remove_file(&paths.config_file).ok();
            fs::remove_file(created_marker_file(&paths.config_file)).ok();
        }
        WholeFileConfig::Keep => log::warn!(
            "Leaving {} in place: it has no kata-deploy backup and no record of having been \
             created by kata-deploy, so its contents are not ours to remove",
            paths.config_file
        ),
    }

    Ok(())
}

/// What uninstall is entitled to do with a whole-file containerd configuration.
pub enum WholeFileConfig {
    /// An install replaced a configuration that was already there.
    Restore,
    /// An install created the configuration, so removing it restores the host.
    Delete,
    /// No evidence that any install wrote this file: leave it to its owner.
    Keep,
}

/// A missing backup only means "we created this" if creating it was recorded. On
/// anything weaker - a path this install also uses appearing in the file, say -
/// deleting takes an administrator's whole containerd configuration with it.
pub fn whole_file_disposition(config_file: &str, backup_file: &str) -> WholeFileConfig {
    if Path::new(backup_file).exists() {
        WholeFileConfig::Restore
    } else if Path::new(&created_marker_file(config_file)).exists() {
        WholeFileConfig::Delete
    } else {
        WholeFileConfig::Keep
    }
}

/// Path of the record that an install created `config_file` from nothing, kept
/// next to the configuration so it outlives the pod that wrote it.
fn created_marker_file(config_file: &str) -> String {
    format!("{config_file}.kata-deploy-created")
}

/// Setup containerd config files based on runtime type.
/// For K3s/RKE2, we only run when the rendered config already has the drop-in import
/// (get_containerd_paths bails otherwise). We create the drop-in dir and empty file.
pub async fn setup_containerd_config_files(runtime: &str, config: &Config) -> Result<()> {
    match runtime {
        "k3s" | "k3s-agent" | "rke2-agent" | "rke2-server" => {
            // K3s/RKE2: rendered config must already import the drop-in dir (checked in get_containerd_paths).
            // Create the drop-in dir and empty file only.
            let paths = config.get_containerd_paths(runtime).await?;
            let drop_in_path = Path::new(&paths.drop_in_file).to_path_buf();
            if let Some(parent) = drop_in_path.parent() {
                fs::create_dir_all(parent).with_context(|| {
                    format!("Failed to create K3s/RKE2 drop-in dir: {parent:?}")
                })?;
            }
            if !drop_in_path.exists() {
                fs::write(&drop_in_path, "").with_context(|| {
                    format!("Failed to create K3s/RKE2 drop-in file: {drop_in_path:?}")
                })?;
            }
        }
        "k0s-worker" | "k0s-controller" => {
            // k0s auto-loads /etc/containerd/containerd.d/, so the file only has
            // to be there; which file it is depends on the install suffix.
            let paths = config.get_containerd_paths(runtime).await?;
            let drop_in_path = Path::new(&paths.drop_in_file).to_path_buf();
            if let Some(parent) = drop_in_path.parent() {
                fs::create_dir_all(parent)?;
            }
            if !drop_in_path.exists() {
                fs::File::create(&drop_in_path)?;
            }
        }
        "containerd" if !Path::new(&config.containerd_conf_file).exists() => {
            if let Some(parent) = Path::new(&config.containerd_conf_file).parent() {
                if parent.exists() {
                    let runtime_version = config.resolve_container_runtime_version().await?;
                    let schema = schema_version_for_containerd_release(&runtime_version)?;
                    fs::write(
                        &config.containerd_conf_file,
                        format!("version = {schema}\n"),
                    )?;
                }
            }
        }
        _ => {}
    }

    Ok(())
}

/// The configuration schema a containerd release reads: 3 since containerd 2.0,
/// 2 before it.
///
/// A node can run containerd without a configuration file at all, but
/// kata-deploy needs one to hang its runtime handlers and imports off. It
/// writes just the schema version, which leaves containerd on its own built-in
/// defaults rather than freezing the defaults of whichever containerd happens
/// to be installed the day kata is deployed.
fn schema_version_for_containerd_release(container_runtime_version: &str) -> Result<u32> {
    let version = container_runtime_version
        .strip_prefix("containerd://")
        .unwrap_or(container_runtime_version);

    let major: u32 = version
        .split('.')
        .next()
        .unwrap_or_default()
        .parse()
        .with_context(|| {
            format!("Failed to parse containerd version: {container_runtime_version}")
        })?;

    Ok(if major >= 2 { 3 } else { 2 })
}

/// Check if containerd version supports snapshotter configuration
/// Returns Ok(()) if version is supported, Err if version is too old
fn check_containerd_snapshotter_version_support(
    container_runtime_version: &str,
    has_snapshotter_mapping: bool,
) -> Result<()> {
    let containerd_prefix = "containerd://";
    let containerd_version_to_avoid = "1.6";
    let containerd_version = container_runtime_version
        .strip_prefix(containerd_prefix)
        .unwrap_or(container_runtime_version);

    if containerd_version.starts_with(containerd_version_to_avoid) && has_snapshotter_mapping {
        return Err(anyhow::anyhow!(
            "kata-deploy only supports snapshotter configuration with containerd 1.7 or newer"
        ));
    }

    Ok(())
}

pub async fn containerd_snapshotter_version_check(config: &Config) -> Result<()> {
    let container_runtime_version = config.resolve_container_runtime_version().await?;

    let has_snapshotter_mapping = config
        .snapshotter_handler_mapping_for_arch
        .as_ref()
        .map(|s| !s.is_empty())
        .unwrap_or(false);

    check_containerd_snapshotter_version_support(
        &container_runtime_version,
        has_snapshotter_mapping,
    )
}

fn check_containerd_erofs_version_support(container_runtime_version: &str) -> Result<()> {
    let containerd_prefix = "containerd://";
    let containerd_version = container_runtime_version
        .strip_prefix(containerd_prefix)
        .unwrap_or(container_runtime_version);

    let min_version_major = 2;
    let min_version_minor = 2;

    let parts: Vec<&str> = containerd_version.split('.').collect();
    if parts.len() < 2 {
        return Err(anyhow::anyhow!("Invalid containerd version format"));
    }

    let major: u32 = parts[0].parse().context("Failed to parse major version")?;
    let minor_str: String = parts[1]
        .chars()
        .take_while(|c| c.is_ascii_digit())
        .collect();
    let minor: u32 = minor_str.parse().context("Failed to parse minor version")?;

    if min_version_major > major || (min_version_major == major && min_version_minor > minor) {
        return Err(anyhow::anyhow!(
            "In order to use erofs-snapshotter containerd must be 2.2.0 or newer"
        ));
    }

    Ok(())
}

pub async fn containerd_erofs_snapshotter_version_check(config: &Config) -> Result<()> {
    let container_runtime_version = config.resolve_container_runtime_version().await?;

    check_containerd_erofs_version_support(&container_runtime_version)
}

pub fn snapshotter_handler_mapping_validation_check(config: &Config) -> Result<()> {
    info!(
        "Validating the snapshotter-handler mapping: \"{:?}\"",
        config.snapshotter_handler_mapping_for_arch
    );

    let mapping = match config.snapshotter_handler_mapping_for_arch.as_ref() {
        Some(m) => m,
        None => {
            info!("No snapshotter has been requested, using the default value from containerd");
            return Ok(());
        }
    };

    let snapshotters: Vec<&str> = mapping.split(',').collect();
    for m in &snapshotters {
        let parts: Vec<&str> = m.split(':').collect();
        if parts.len() != 2 {
            return Err(anyhow::anyhow!(
                "The snapshotter must follow the \"shim:snapshotter,shim:snapshotter,...\" format"
            ));
        }

        let shim = parts[0];
        let snapshotter = parts[1];

        if shim.is_empty() {
            return Err(anyhow::anyhow!(
                "The snapshotter must follow the \"shim:snapshotter,shim:snapshotter,...\" format, but at least one shim is empty"
            ));
        }

        if snapshotter.is_empty() {
            return Err(anyhow::anyhow!(
                "The snapshotter must follow the \"shim:snapshotter,shim:snapshotter,...\" format, but at least one snapshotter is empty"
            ));
        }

        if !config.shims_for_arch.contains(&shim.to_string()) {
            return Err(anyhow::anyhow!(
                "\"{}\" is not part of \"{}\"",
                shim,
                config.shims_for_arch.join(" ")
            ));
        }

        let matches: Vec<&&str> = snapshotters
            .iter()
            .filter(|s| s.starts_with(&format!("{shim}:")))
            .collect();
        if matches.len() != 1 {
            return Err(anyhow::anyhow!(
                "One, and only one, entry per shim is required"
            ));
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[rstest::rstest]
    #[case("containerd://1.7.30", false)]
    #[case("containerd://2.0.0", false)]
    #[case("containerd://2.3.3", false)]
    #[case("containerd://2.4.0", true)]
    #[case("containerd://2.4.2-k3s1", true)]
    #[case("containerd://2.5.0", true)]
    #[case("containerd://3.0.0", true)]
    #[case("unknown", false)]
    #[case("", false)]
    #[case("containerd://two.4.0", false)]
    #[case("containerd://2.invalid.0", false)]
    fn pause_image_pull_requires_containerd_2_4(#[case] version: &str, #[case] supported: bool) {
        assert_eq!(
            containerd_supports_disable_pause_image_pull(version),
            supported
        );
    }

    #[test]
    fn pause_image_pull_setting_tracks_sandboxer_and_version() {
        for plugin in [CONTAINERD_V2_CRI_PLUGIN_ID, CONTAINERD_V3_RUNTIME_PLUGIN_ID] {
            for handler in [
                "kata-qemu-runtime-rs",
                "kata-custom",
                "kata-qemu-runtime-rs-debug",
            ] {
                let dir = tempfile::tempdir().unwrap();
                let file = dir.path().join("containerd.toml");
                fs::write(&file, "").unwrap();
                let mut params = make_params(handler, None);
                params.sandbox_api.enabled = true;
                let key = format!(
                    "{}.{}.disable_pause_image_pull",
                    containerd_runtimes_table(plugin),
                    handler
                );
                // Exercise upgrades and downgrades on an existing handler.
                for (version, expected) in [
                    ("containerd://2.4.0", true),
                    ("containerd://2.3.3", false),
                    ("unknown", false),
                    ("containerd://2.4.2-k3s1", true),
                ] {
                    params.sandbox_api.disable_pause_image_pull =
                        containerd_supports_disable_pause_image_pull(version);
                    write_containerd_runtime_config(&file, plugin, &params).unwrap();
                    let value = toml_utils::get_toml_value(&file, &key);
                    if expected {
                        assert_eq!(value.unwrap(), "true");
                    } else {
                        assert!(value.is_err(), "unsupported key retained for {version}");
                    }
                }
                params.sandbox_api.enabled = false;
                write_containerd_runtime_config(&file, plugin, &params).unwrap();
                assert!(toml_utils::get_toml_value(&file, &key).is_err());
            }
        }
    }

    #[tokio::test]
    async fn sandbox_api_request_is_honoured_or_refused() {
        let base = "qemu-runtime-rs";
        let mut config = test_config(base, "/opt/kata");
        config.sandboxer_handler_mapping_for_arch = Some(format!("{base}:shim"));
        config.container_runtime_version = Some("containerd://2.3.3".into());
        assert!(sandbox_api_requested(&config, base, None).await.unwrap());
        assert!(!sandbox_api_requested(&config, base, Some("podsandbox"))
            .await
            .unwrap());
        containerd_sandboxer_check(&config).await.unwrap();

        for version in ["unknown", "containerd://1.7.30"] {
            config.container_runtime_version = Some(version.into());
            let error = sandbox_api_requested(&config, base, None)
                .await
                .unwrap_err();
            assert!(error.to_string().contains("containerd 2 or newer"));
            assert!(containerd_sandboxer_check(&config).await.is_err());
            // Nothing to refuse when the shim sandboxer was not asked for.
            assert!(!sandbox_api_requested(&config, base, Some("podsandbox"))
                .await
                .unwrap());
        }

        config.container_runtime_version = Some("containerd://2.3.3".into());
        let error = sandbox_api_requested(&config, "qemu", Some("shim"))
            .await
            .unwrap_err();
        assert!(error.to_string().contains("Go runtime"));
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn sandbox_api_request_fails_without_a_usable_controller() {
        let base = "qemu-runtime-rs";
        let mut config = test_config(base, "/opt/kata");
        config.sandboxer_handler_mapping_for_arch = Some(format!("{base}:shim"));
        config.container_runtime_version = Some("containerd://2.4.0".into());
        let original_socket = std::env::var_os("CONTAINERD_SANDBOXER_SOCKET");

        std::env::remove_var("CONTAINERD_SANDBOXER_SOCKET");
        let error = effective_sandbox_api(&config, base, None)
            .await
            .err()
            .unwrap();
        assert!(error.to_string().contains("no local containerd socket"));

        let dir = tempfile::tempdir().unwrap();
        std::env::set_var(
            "CONTAINERD_SANDBOXER_SOCKET",
            dir.path().join("missing.sock"),
        );
        let error = effective_sandbox_api(&config, base, None)
            .await
            .err()
            .unwrap();
        assert!(error.to_string().contains("could not be asked"));
        // The daemon is only asked on behalf of a shim request.
        assert!(
            !effective_sandbox_api(&config, base, Some("podsandbox"))
                .await
                .unwrap()
                .enabled
        );

        if let Some(original) = original_socket {
            std::env::set_var("CONTAINERD_SANDBOXER_SOCKET", original);
        } else {
            std::env::remove_var("CONTAINERD_SANDBOXER_SOCKET");
        }
    }

    #[test]
    fn sandboxer_socket_accepts_only_absolute_local_paths() {
        assert_eq!(
            sandboxer_socket_path("unix:///custom/run/runtime.sock"),
            Some(PathBuf::from("/custom/run/runtime.sock"))
        );
        assert_eq!(
            sandboxer_socket_path("/run/containerd/containerd.sock"),
            Some(PathBuf::from("/run/containerd/containerd.sock"))
        );
        assert!(sandboxer_socket_path("tcp://localhost:1234").is_none());
        assert!(sandboxer_socket_path("").is_none());
    }

    #[tokio::test]
    async fn sandboxer_check_covers_custom_runtimes() {
        let mut config = test_config("qemu", "/opt/kata");
        config.container_runtime_version = Some("containerd://2.3.3".into());
        config.custom_runtimes_enabled = true;
        config.custom_runtimes = vec![CustomRuntime {
            handler: "kata-custom".to_string(),
            base_config: "qemu".to_string(),
            drop_in_file: None,
            containerd_snapshotter: None,
            containerd_sandboxer: Some("shim".to_string()),
            crio_pull_type: None,
            debug_variant: false,
            devkit: false,
        }];
        assert!(containerd_sandboxer_check(&config).await.is_err());
        config.custom_runtimes_enabled = false;
        containerd_sandboxer_check(&config).await.unwrap();
    }

    #[test]
    fn sandbox_api_handlers_use_absolute_shim_path_for_all_schemas_and_aliases() {
        // Config schema 2 can be used by containerd 2; schema alone is not a
        // SandboxAPI capability check. Custom/debug names inherit their base.
        for plugin in [CONTAINERD_V2_CRI_PLUGIN_ID, CONTAINERD_V3_RUNTIME_PLUGIN_ID] {
            for handler in [
                "kata-qemu-nvidia-cpu-runtime-rs",
                "kata-custom",
                "kata-nvidia-debug-beta",
            ] {
                let dir = tempfile::tempdir().unwrap();
                let file = dir.path().join("containerd.toml");
                fs::write(&file, "").unwrap();
                let mut params = make_params(handler, None);
                params.runtime_path =
                    "\"/opt/kata-beta/runtime-rs/bin/containerd-shim-kata-v2\"".into();
                params.config_path = format!("\"/opt/kata-beta/share/defaults/kata-containers/custom-runtimes/{handler}/configuration-qemu-nvidia-cpu-runtime-rs.toml\"");
                params.sandbox_api.enabled = true;
                write_containerd_runtime_config(&file, plugin, &params).unwrap();
                let table = format!("{}.{}", containerd_runtimes_table(plugin), handler);
                assert_eq!(
                    toml_utils::get_toml_value(&file, &format!("{table}.sandboxer")).unwrap(),
                    "shim"
                );
                assert_eq!(
                    toml_utils::get_toml_value(&file, &format!("{table}.runtime_type")).unwrap(),
                    "/opt/kata-beta/runtime-rs/bin/containerd-shim-kata-v2"
                );
                assert_eq!(
                    toml_utils::get_toml_value(&file, &format!("{table}.options.ConfigPath"))
                        .unwrap(),
                    params.config_path.trim_matches('"')
                );
                params.sandbox_api.enabled = false;
                write_containerd_runtime_config(&file, plugin, &params).unwrap();
                assert_eq!(
                    toml_utils::get_toml_value(&file, &format!("{table}.sandboxer")).unwrap(),
                    "podsandbox"
                );
                assert_eq!(
                    toml_utils::get_toml_value(&file, &format!("{table}.runtime_type")).unwrap(),
                    format!("io.containerd.{handler}.v2")
                );
            }
        }
    }
    use crate::artifacts::install::tests::test_config;
    use crate::config::CustomRuntime;
    use crate::utils::toml as toml_utils;
    use rstest::rstest;
    use std::path::Path;
    use tempfile::NamedTempFile;

    /// The handler set every reconcile is measured against, so a shim or a
    /// custom runtime missing here is one the next redeploy withdraws.
    #[test]
    fn configured_handlers_cover_shims_and_custom_runtimes() {
        let mut config = test_config("qemu", "/opt/kata");
        config.shims_for_arch = vec!["qemu".to_string(), "clh".to_string()];
        config.custom_runtimes_enabled = true;
        config.custom_runtimes = vec![CustomRuntime {
            handler: "kata-my-custom".to_string(),
            base_config: "qemu".to_string(),
            drop_in_file: None,
            containerd_snapshotter: None,
            containerd_sandboxer: None,
            crio_pull_type: None,
            debug_variant: false,
            devkit: false,
        }];

        assert_eq!(
            configured_containerd_handlers(&config),
            HashSet::from([
                "kata-qemu".to_string(),
                "kata-clh".to_string(),
                "kata-my-custom".to_string(),
            ])
        );

        // Disabled, so its handler is one to withdraw rather than keep.
        config.custom_runtimes_enabled = false;

        assert_eq!(
            configured_containerd_handlers(&config),
            HashSet::from(["kata-qemu".to_string(), "kata-clh".to_string()])
        );
    }

    /// A suffixed installation answers for its own handler names only.
    #[test]
    fn configured_handlers_carry_the_install_suffix() {
        let mut config = test_config("qemu", "/opt/kata-beta");
        config.multi_install_suffix = Some("beta".to_string());

        assert_eq!(
            configured_containerd_handlers(&config),
            HashSet::from(["kata-qemu-beta".to_string()])
        );
    }

    fn make_params(runtime_name: &str, snapshotter: Option<&str>) -> ContainerdRuntimeParams {
        ContainerdRuntimeParams {
            runtime_name: runtime_name.to_string(),
            runtime_path: "\"/opt/kata/bin/kata-runtime\"".to_string(),
            config_path: "\"/opt/kata/share/defaults/kata-containers/configuration-qemu.toml\""
                .to_string(),
            pod_annotations: "[\"io.katacontainers.config.agent.*\"]".to_string(),
            container_annotations: "[\"io.kubernetes.container.terminationMessage*\"]".to_string(),
            snapshotter: snapshotter.map(|s| s.to_string()),
            sandbox_api: SandboxApiConfig::default(),
        }
    }

    fn make_drop_in_paths(drop_in_file: &str, use_drop_in: bool) -> ContainerdPaths {
        ContainerdPaths {
            config_file: "/etc/containerd/config.toml".to_string(),
            backup_file: "/etc/containerd/config.toml.bak".to_string(),
            imports_file: None,
            drop_in_file: drop_in_file.to_string(),
            use_drop_in,
            plugin_id: None,
        }
    }

    #[test]
    fn a_suffixed_installation_gets_its_own_user_drop_in() {
        let paths = make_drop_in_paths("/etc/containerd/conf.d/kata-deploy-beta.toml", true);

        let (host_path, import_path) =
            get_user_containerd_drop_in_output_path(&paths, Some("beta")).unwrap();

        assert_eq!(
            host_path,
            Path::new("/etc/containerd/conf.d/zz-kata-deploy-user-beta.toml")
        );
        assert_eq!(
            import_path,
            "/etc/containerd/conf.d/zz-kata-deploy-user-beta.toml"
        );
    }

    /// The name it has always written, so an upgrade still finds its file.
    #[rstest]
    #[case(None)]
    #[case(Some(""))]
    fn an_unsuffixed_installation_keeps_the_name_it_had(#[case] suffix: Option<&str>) {
        let paths = make_drop_in_paths("/etc/containerd/conf.d/kata-deploy.toml", true);

        let (host_path, _) = get_user_containerd_drop_in_output_path(&paths, suffix).unwrap();

        assert_eq!(
            host_path,
            Path::new("/etc/containerd/conf.d/zz-kata-deploy-user.toml")
        );
    }

    #[test]
    fn the_user_drop_in_still_sorts_after_the_kata_one() {
        for suffix in [None, Some("beta")] {
            let kata = match suffix {
                Some(s) => format!("/etc/containerd/conf.d/kata-deploy-{s}.toml"),
                None => "/etc/containerd/conf.d/kata-deploy.toml".to_string(),
            };
            let (user, _) =
                get_user_containerd_drop_in_output_path(&make_drop_in_paths(&kata, true), suffix)
                    .unwrap();

            let kata_name = Path::new(&kata).file_name().unwrap();
            assert!(
                user.file_name().unwrap() > kata_name,
                "{:?} must sort after {kata_name:?}",
                user.file_name().unwrap()
            );
        }
    }

    #[test]
    fn a_user_drop_in_needs_drop_in_support() {
        let paths = make_drop_in_paths("/etc/containerd/conf.d/kata-deploy-beta.toml", false);

        assert!(get_user_containerd_drop_in_output_path(&paths, Some("beta")).is_err());
    }

    #[test]
    fn pod_annotations_come_from_the_runtimes_enable_annotations() {
        let dir = tempfile::tempdir().unwrap();
        let config_file = dir.path().join("configuration-qemu.toml");
        std::fs::write(
            &config_file,
            "[hypervisor.qemu]\nenable_annotations = [\"default_vcpus\", \"cc_init_data\"]\n",
        )
        .unwrap();

        let rendered = pod_annotations_for_kata_config(&config_file, &[]).unwrap();
        assert!(rendered.contains("io.katacontainers.config.hypervisor.default_vcpus"));
        assert!(rendered.contains("io.katacontainers.config.hypervisor.cc_init_data"));
        assert!(!rendered.contains("io.katacontainers.config.agent."));
        assert!(!rendered.contains("io.katacontainers.config.runtime."));
        assert!(!rendered.contains("io.katacontainers.container.resource."));
        assert!(
            !rendered.contains("io.katacontainers.*\""),
            "must not forward the unrestricted wildcard: {rendered}"
        );
    }

    #[rstest]
    #[case(CONTAINERD_V3_RUNTIME_PLUGIN_ID)]
    #[case(CONTAINERD_V2_CRI_PLUGIN_ID)]
    #[case(CONTAINERD_LEGACY_CRI_PLUGIN_ID)]
    fn empty_derived_annotations_remain_empty_in_containerd(#[case] pluginid: &str) {
        let dir = tempfile::tempdir().unwrap();
        let config_file = dir.path().join("configuration-qemu.toml");
        std::fs::write(
            &config_file,
            "[hypervisor.qemu]\nenable_annotations = [\"default_vcpus\"]\n",
        )
        .unwrap();
        let drop_in_dir = dir.path().join("config.d");
        std::fs::create_dir(&drop_in_dir).unwrap();
        std::fs::write(
            drop_in_dir.join("50-user.toml"),
            "[hypervisor.qemu]\nenable_annotations = []\n",
        )
        .unwrap();
        let containerd_file = dir.path().join("containerd.toml");
        std::fs::write(&containerd_file, "").unwrap();
        let params = ContainerdRuntimeParams {
            runtime_name: "kata-qemu".to_string(),
            runtime_path: "/opt/kata/bin/containerd-shim-kata-v2".to_string(),
            config_path: config_file.to_str().unwrap().to_string(),
            pod_annotations: pod_annotations_for_kata_config(&config_file, &[]).unwrap(),
            container_annotations: DEFAULT_CONTAINER_ANNOTATIONS.to_string(),
            snapshotter: None,
            sandbox_api: SandboxApiConfig::default(),
        };

        write_containerd_runtime_config(&containerd_file, pluginid, &params).unwrap();

        let doc = std::fs::read_to_string(&containerd_file)
            .unwrap()
            .parse::<toml_edit::DocumentMut>()
            .unwrap();
        let annotations = doc["plugins"][pluginid.trim_matches('"')]["containerd"]["runtimes"]
            ["kata-qemu"]["pod_annotations"]
            .as_array()
            .unwrap();
        assert!(
            annotations.is_empty(),
            "unexpected entries: {annotations:?}"
        );
    }

    #[test]
    fn a_runtime_enabling_no_annotation_still_gets_the_extras() {
        let dir = tempfile::tempdir().unwrap();
        let config_file = dir.path().join("configuration-qemu.toml");
        std::fs::write(&config_file, "[hypervisor.qemu]\nenable_annotations = []\n").unwrap();

        let rendered = pod_annotations_for_kata_config(
            &config_file,
            &[
                "sgx.intel.com/epc".to_string(),
                "io.katacontainers.*".to_string(),
            ],
        )
        .unwrap();
        assert!(rendered.contains("sgx.intel.com/epc"));
        assert!(rendered.contains("io.katacontainers.*"));
        assert!(!rendered.contains("io.katacontainers.config.agent."));
        assert!(!rendered.contains("io.katacontainers.config.hypervisor."));
    }

    #[test]
    fn a_drop_in_replaces_the_list_it_sets() {
        let dir = tempfile::tempdir().unwrap();
        let config_file = dir.path().join("configuration-qemu.toml");
        std::fs::write(
            &config_file,
            "[hypervisor.qemu]\nenable_annotations = [\"default_vcpus\"]\n",
        )
        .unwrap();
        let drop_in_dir = dir.path().join("config.d");
        std::fs::create_dir_all(&drop_in_dir).unwrap();
        std::fs::write(
            drop_in_dir.join("50-user.toml"),
            "[hypervisor.qemu]\nenable_annotations = [\"cc_init_data\"]\n",
        )
        .unwrap();

        let rendered = pod_annotations_for_kata_config(&config_file, &[]).unwrap();
        assert!(rendered.contains("io.katacontainers.config.hypervisor.cc_init_data"));
        assert!(!rendered.contains("io.katacontainers.config.hypervisor.default_vcpus"));
    }

    #[test]
    fn a_drop_in_overriding_one_hypervisor_leaves_the_other_intact() {
        let dir = tempfile::tempdir().unwrap();
        let config_file = dir.path().join("configuration-qemu.toml");
        std::fs::write(
            &config_file,
            "[hypervisor.qemu]\nenable_annotations = [\"default_vcpus\"]\n\
             [hypervisor.clh]\nenable_annotations = [\"default_memory\"]\n",
        )
        .unwrap();
        let drop_in_dir = dir.path().join("config.d");
        std::fs::create_dir_all(&drop_in_dir).unwrap();
        std::fs::write(
            drop_in_dir.join("50-user.toml"),
            "[hypervisor.qemu]\nenable_annotations = [\"cc_init_data\"]\n",
        )
        .unwrap();

        let rendered = pod_annotations_for_kata_config(&config_file, &[]).unwrap();
        assert!(
            rendered.contains("io.katacontainers.config.hypervisor.cc_init_data"),
            "drop-in qemu annotation must be present: {rendered}"
        );
        assert!(
            !rendered.contains("io.katacontainers.config.hypervisor.default_vcpus"),
            "overridden qemu annotation must be gone: {rendered}"
        );
        assert!(
            rendered.contains("io.katacontainers.config.hypervisor.default_memory"),
            "untouched clh annotation must survive: {rendered}"
        );
    }

    #[test]
    fn a_drop_in_adding_a_new_hypervisor_contributes_its_annotations() {
        let dir = tempfile::tempdir().unwrap();
        let config_file = dir.path().join("configuration-qemu.toml");
        std::fs::write(
            &config_file,
            "[hypervisor.qemu]\nenable_annotations = [\"default_vcpus\"]\n",
        )
        .unwrap();
        let drop_in_dir = dir.path().join("config.d");
        std::fs::create_dir_all(&drop_in_dir).unwrap();
        std::fs::write(
            drop_in_dir.join("50-user.toml"),
            "[hypervisor.clh]\nenable_annotations = [\"default_memory\"]\n",
        )
        .unwrap();

        let rendered = pod_annotations_for_kata_config(&config_file, &[]).unwrap();
        assert!(
            rendered.contains("io.katacontainers.config.hypervisor.default_vcpus"),
            "base qemu annotation must be present: {rendered}"
        );
        assert!(
            rendered.contains("io.katacontainers.config.hypervisor.default_memory"),
            "drop-in clh annotation must be present: {rendered}"
        );
    }

    /// Uninstall may only delete a whole-file configuration it can prove an install
    /// wrote. A file with neither a backup nor a creation record belongs to whoever
    /// put it there.
    #[test]
    fn whole_file_configuration_is_only_removed_on_evidence() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("containerd.toml");
        let backup = dir.path().join("containerd.toml.bak");
        let config_path = config.to_str().unwrap();
        let backup_path = backup.to_str().unwrap();
        std::fs::write(&config, "version = 2\n").unwrap();

        assert!(matches!(
            whole_file_disposition(config_path, backup_path),
            WholeFileConfig::Keep
        ));

        std::fs::write(created_marker_file(config_path), "").unwrap();
        assert!(matches!(
            whole_file_disposition(config_path, backup_path),
            WholeFileConfig::Delete
        ));

        std::fs::write(&backup, "version = 2\n").unwrap();
        assert!(matches!(
            whole_file_disposition(config_path, backup_path),
            WholeFileConfig::Restore
        ));
    }

    #[test]
    fn test_containerd_debug_level_toml_path_by_schema_version() {
        assert_eq!(containerd_debug_level_toml_path(Some(4)), ".debug.level");
        assert_eq!(containerd_debug_level_toml_path(Some(3)), ".debug.level");
        assert_eq!(containerd_debug_level_toml_path(None), ".debug.level");
    }

    #[test]
    fn the_debug_level_goes_away_with_debug() {
        let f = NamedTempFile::new().unwrap();
        std::fs::write(f.path(), "version = 3\n").unwrap();
        let debug_path = containerd_debug_level_toml_path(Some(3));

        write_containerd_debug_level(f.path(), debug_path, true).unwrap();
        assert_eq!(
            toml_utils::get_toml_value(f.path(), debug_path).unwrap(),
            "debug"
        );

        write_containerd_debug_level(f.path(), debug_path, false).unwrap();
        assert!(toml_utils::get_toml_value(f.path(), debug_path).is_err());
    }

    #[test]
    fn a_level_we_did_not_write_survives_debug_going_off() {
        let f = NamedTempFile::new().unwrap();
        std::fs::write(f.path(), "version = 3\n\n[debug]\nlevel = \"trace\"\n").unwrap();
        let debug_path = containerd_debug_level_toml_path(Some(3));

        write_containerd_debug_level(f.path(), debug_path, false).unwrap();
        assert_eq!(
            toml_utils::get_toml_value(f.path(), debug_path).unwrap(),
            "trace"
        );
    }

    #[test]
    fn debug_off_leaves_a_file_without_the_key_alone() {
        let f = NamedTempFile::new().unwrap();
        std::fs::write(f.path(), "version = 3\n").unwrap();

        write_containerd_debug_level(f.path(), containerd_debug_level_toml_path(Some(3)), false)
            .unwrap();
        assert_eq!(std::fs::read_to_string(f.path()).unwrap(), "version = 3\n");
    }

    #[test]
    fn test_get_containerd_pluginid_version_4_uses_split_cri() {
        let f = NamedTempFile::new().unwrap();
        std::fs::write(f.path(), "version = 4\n").unwrap();
        assert_eq!(
            get_containerd_pluginid(f.path().to_str().unwrap(), "containerd").unwrap(),
            CONTAINERD_V3_RUNTIME_PLUGIN_ID
        );
    }

    #[rstest]
    #[case("containerd://2.2.0", 3)]
    #[case("containerd://2.0.0-rc.1", 3)]
    #[case("containerd://1.7.29", 2)]
    #[case("1.6.28", 2)]
    fn test_schema_version_for_containerd_release(#[case] version: &str, #[case] expected: u32) {
        assert_eq!(
            schema_version_for_containerd_release(version).unwrap(),
            expected
        );
    }

    #[test]
    fn test_schema_version_for_containerd_release_rejects_garbage() {
        assert!(schema_version_for_containerd_release("containerd://unknown").is_err());
    }

    #[test]
    fn test_get_containerd_pluginid_version_2() {
        let f = NamedTempFile::new().unwrap();
        std::fs::write(f.path(), "version = 2\n").unwrap();
        assert_eq!(
            get_containerd_pluginid(f.path().to_str().unwrap(), "containerd").unwrap(),
            CONTAINERD_V2_CRI_PLUGIN_ID
        );
    }

    /// CRI images runtime_platforms snapshotter is set only for v3 config when a snapshotter is configured.
    #[rstest]
    #[case(CONTAINERD_V3_RUNTIME_PLUGIN_ID, Some("\"nydus\""), "kata-qemu", true)]
    #[case(CONTAINERD_V2_CRI_PLUGIN_ID, Some("\"nydus\""), "kata-qemu", false)]
    #[case(CONTAINERD_V3_RUNTIME_PLUGIN_ID, None, "kata-qemu", false)]
    #[case(CONTAINERD_V3_RUNTIME_PLUGIN_ID, Some("\"erofs\""), "kata-clh", true)]
    fn test_write_containerd_runtime_config_cri_images_runtime_platforms_snapshotter(
        #[case] pluginid: &str,
        #[case] snapshotter: Option<&str>,
        #[case] runtime_name: &str,
        #[case] expect_runtime_platforms_set: bool,
    ) {
        let file = NamedTempFile::new().unwrap();
        let path = file.path();
        std::fs::write(path, "").unwrap();

        let params = make_params(runtime_name, snapshotter);
        write_containerd_runtime_config(path, pluginid, &params).unwrap();

        let images_snapshotter_path = format!(
            ".plugins.\"io.containerd.cri.v1.images\".runtime_platforms.\"{}\".snapshotter",
            runtime_name
        );
        let result = toml_utils::get_toml_value(Path::new(path), &images_snapshotter_path);

        if expect_runtime_platforms_set {
            let value = result.unwrap_or_else(|e| {
                panic!(
                    "expected CRI images runtime_platforms.{} snapshotter to be set: {}",
                    runtime_name, e
                )
            });
            assert_eq!(
                value,
                snapshotter.unwrap().trim_matches('"'),
                "runtime_platforms snapshotter value"
            );
        } else {
            assert!(
                result.is_err(),
                "expected CRI images runtime_platforms.{} snapshotter not to be set for pluginid={:?} snapshotter={:?}",
                runtime_name,
                pluginid,
                snapshotter
            );
        }
    }

    /// pluginid_for_snapshotter_annotations maps runtime plugin id to the table where disable_snapshot_annotations lives.
    #[rstest]
    #[case(
        CONTAINERD_V3_RUNTIME_PLUGIN_ID,
        CONTAINERD_CRI_IMAGES_PLUGIN_ID,
        false
    )]
    #[case(CONTAINERD_V2_CRI_PLUGIN_ID, CONTAINERD_CRI_CONTAINERD_TABLE_V2, false)]
    #[case(CONTAINERD_LEGACY_CRI_PLUGIN_ID, "", true)]
    fn test_pluginid_for_snapshotter_annotations(
        #[case] runtime_plugin_id: &str,
        #[case] expected_plugin_id: &str,
        #[case] expect_err: bool,
    ) {
        let config_file = "/etc/containerd/config.toml";
        let result = pluginid_for_snapshotter_annotations(runtime_plugin_id, config_file);
        if expect_err {
            let err = result.unwrap_err();
            assert!(
                err.to_string().contains(config_file),
                "error should mention config file: {}",
                err
            );
            assert!(
                err.to_string().contains("version = 2") || err.to_string().contains("version >= 3"),
                "error should mention version: {}",
                err
            );
        } else {
            assert_eq!(
                result.unwrap(),
                expected_plugin_id,
                "runtime_plugin_id={}",
                runtime_plugin_id
            );
        }
    }

    /// Written containerd config (e.g. drop-in) must not start with blank lines when written to an initially empty file.
    #[rstest]
    #[case(CONTAINERD_V3_RUNTIME_PLUGIN_ID)]
    #[case(CONTAINERD_V2_CRI_PLUGIN_ID)]
    fn test_write_containerd_runtime_config_empty_file_no_leading_newlines(#[case] pluginid: &str) {
        let file = NamedTempFile::new().unwrap();
        let path = file.path();
        std::fs::write(path, "").unwrap();

        let params = make_params("kata-qemu", Some("\"nydus\""));
        write_containerd_runtime_config(path, pluginid, &params).unwrap();

        let content = std::fs::read_to_string(path).unwrap();
        assert!(
            !content.starts_with('\n'),
            "containerd config must not start with newline(s), got {} leading newlines (pluginid={})",
            content.chars().take_while(|&c| c == '\n').count(),
            pluginid
        );
        assert!(
            content.trim_start().starts_with('['),
            "config should start with a TOML table"
        );
    }

    #[rstest]
    #[case(
        "containerd://1.6.28",
        true,
        false,
        Some("kata-deploy only supports snapshotter configuration with containerd 1.7 or newer")
    )]
    #[case("containerd://1.6.28", false, true, None)]
    #[case("containerd://1.6.0", true, false, None)]
    #[case("containerd://1.6.999", true, false, None)]
    #[case("containerd://1.7.0", true, true, None)]
    #[case("containerd://1.7.15", true, true, None)]
    #[case("containerd://1.8.0", true, true, None)]
    #[case("containerd://2.0.0", true, true, None)]
    #[case("1.6.28", true, false, None)]
    fn test_check_containerd_snapshotter_version_support(
        #[case] version: &str,
        #[case] has_mapping: bool,
        #[case] expect_ok: bool,
        #[case] expected_error_substring: Option<&str>,
    ) {
        let result = check_containerd_snapshotter_version_support(version, has_mapping);
        if expect_ok {
            assert!(
                result.is_ok(),
                "expected ok for version={} has_mapping={}",
                version,
                has_mapping
            );
        } else {
            assert!(
                result.is_err(),
                "expected err for version={} has_mapping={}",
                version,
                has_mapping
            );
            if let Some(sub) = expected_error_substring {
                assert!(
                    result.unwrap_err().to_string().contains(sub),
                    "error should contain {:?}",
                    sub
                );
            }
        }
    }

    #[rstest]
    #[case("containerd://2.2.0")]
    #[case("containerd://2.2.0-rc.1")]
    #[case("containerd://2.2.1")]
    #[case("containerd://2.3.0")]
    #[case("containerd://3.0.0")]
    #[case("containerd://2.3.0-beta.0")]
    #[case("2.2.0")]
    fn test_check_containerd_erofs_version_support_passing(#[case] version: &str) {
        assert!(
            check_containerd_erofs_version_support(version).is_ok(),
            "Expected {} to pass",
            version
        );
    }

    #[rstest]
    #[case("containerd://2.1.0", "containerd must be 2.2.0 or newer")]
    #[case("containerd://2.1.5-rc.1", "containerd must be 2.2.0 or newer")]
    #[case("containerd://2.0.0", "containerd must be 2.2.0 or newer")]
    #[case("containerd://1.7.0", "containerd must be 2.2.0 or newer")]
    #[case("containerd://1.6.28", "containerd must be 2.2.0 or newer")]
    #[case("2.1.0", "containerd must be 2.2.0 or newer")]
    #[case("invalid", "Invalid containerd version format")]
    #[case("containerd://abc.2.0", "Failed to parse major version")]
    fn test_check_containerd_erofs_version_support_failing(
        #[case] version: &str,
        #[case] expected_error: &str,
    ) {
        let result = check_containerd_erofs_version_support(version);
        assert!(result.is_err(), "Expected {} to fail", version);
        assert!(
            result.unwrap_err().to_string().contains(expected_error),
            "Expected error for {} to contain '{}'",
            version,
            expected_error
        );
    }

    #[rstest]
    #[case(None)]
    #[case(Some("beta"))]
    fn identical_user_drop_in_preserves_mtime(#[case] suffix: Option<&str>) {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("source.toml");
        fs::write(&source, "[debug]\nformat = \"text\"\n").unwrap();
        let mut config = test_config("qemu", "/opt/kata");
        config.multi_install_suffix = suffix.map(str::to_string);
        config.containerd_user_drop_in_source_file = Some(source.to_str().unwrap().to_string());
        let paths = ContainerdPaths {
            config_file: dir.path().join("config.toml").to_str().unwrap().to_string(),
            backup_file: dir.path().join("config.bak").to_str().unwrap().to_string(),
            drop_in_file: dir.path().join("kata.toml").to_str().unwrap().to_string(),
            use_drop_in: true,
            imports_file: None,
            plugin_id: None,
        };
        configure_user_containerd_drop_in(&config, &paths).unwrap();
        let (output, _) = get_user_containerd_drop_in_output_path(&paths, suffix).unwrap();
        let old = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000_000);
        fs::File::open(&output).unwrap().set_modified(old).unwrap();

        for _ in 0..3 {
            configure_user_containerd_drop_in(&config, &paths).unwrap();
            assert_eq!(fs::read(&output).unwrap(), fs::read(&source).unwrap());
            assert_eq!(fs::metadata(&output).unwrap().modified().unwrap(), old);
        }

        fs::set_permissions(&source, fs::Permissions::from_mode(0o640)).unwrap();
        configure_user_containerd_drop_in(&config, &paths).unwrap();
        assert_eq!(
            fs::metadata(&output).unwrap().permissions().mode() & 0o777,
            0o640
        );
        assert_eq!(fs::metadata(&output).unwrap().modified().unwrap(), old);

        fs::write(&source, "[debug]\nformat = \"json\"\n").unwrap();
        configure_user_containerd_drop_in(&config, &paths).unwrap();
        assert_eq!(fs::read(&output).unwrap(), fs::read(&source).unwrap());
        assert!(fs::metadata(&output).unwrap().modified().unwrap() > old);
    }

    const DEST_DIR: &str = "/opt/kata";

    #[rstest]
    #[case(CONTAINERD_V3_RUNTIME_PLUGIN_ID)]
    #[case(CONTAINERD_V2_CRI_PLUGIN_ID)]
    #[case(CONTAINERD_LEGACY_CRI_PLUGIN_ID)]
    fn identical_runtime_config_preserves_mtime(#[case] pluginid: &str) {
        let file = NamedTempFile::new().unwrap();
        write_handler(file.path(), pluginid, "kata-qemu", DEST_DIR);
        let before = fs::read(file.path()).unwrap();
        let old = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000_000);
        file.as_file().set_modified(old).unwrap();

        for _ in 0..3 {
            write_handler(file.path(), pluginid, "kata-qemu", DEST_DIR);
            assert_eq!(fs::read(file.path()).unwrap(), before);
            assert_eq!(file.as_file().metadata().unwrap().modified().unwrap(), old);
        }
    }

    fn write_handler(path: &Path, pluginid: &str, handler: &str, dest_dir: &str) {
        let mut params = make_params(handler, Some("\"nydus\""));
        params.runtime_path = format!("\"{dest_dir}/bin/containerd-shim-kata-v2\"");
        params.config_path = format!(
            "\"{dest_dir}/share/defaults/kata-containers/custom-runtimes/{handler}/configuration-qemu.toml\""
        );
        write_containerd_runtime_config(path, pluginid, &params).unwrap();
    }

    fn handler_exists(path: &Path, pluginid: &str, handler: &str) -> bool {
        toml_utils::get_toml_value(
            path,
            &format!(
                "{}.\"{}\".runtime_type",
                containerd_runtimes_table(pluginid),
                handler
            ),
        )
        .is_ok()
    }

    #[rstest]
    #[case(CONTAINERD_V3_RUNTIME_PLUGIN_ID)]
    #[case(CONTAINERD_V2_CRI_PLUGIN_ID)]
    fn stale_kata_handlers_are_removed(#[case] pluginid: &str) {
        let file = NamedTempFile::new().unwrap();
        let path = file.path();
        std::fs::write(path, "").unwrap();

        write_handler(path, pluginid, "kata-qemu", DEST_DIR);
        write_handler(path, pluginid, "kata-qemu-debug", DEST_DIR);
        write_handler(path, pluginid, "kata-qemu-devkit", DEST_DIR);

        let configured = HashSet::from(["kata-qemu".to_string()]);
        reconcile_containerd_runtimes(path, pluginid, DEST_DIR, &configured).unwrap();

        assert!(handler_exists(path, pluginid, "kata-qemu"));
        assert!(!handler_exists(path, pluginid, "kata-qemu-debug"));
        assert!(!handler_exists(path, pluginid, "kata-qemu-devkit"));

        if !is_containerd_v3_config(pluginid) {
            return;
        }

        let snapshotter_of = |handler: &str| {
            toml_utils::get_toml_value(
                path,
                &format!(
                    "{}.snapshotter",
                    containerd_runtime_platforms_table(handler)
                ),
            )
        };
        assert_eq!(snapshotter_of("kata-qemu").unwrap(), "nydus");
        assert!(snapshotter_of("kata-qemu-debug").is_err());
        assert!(snapshotter_of("kata-qemu-devkit").is_err());
    }

    #[test]
    fn handlers_of_others_are_left_alone() {
        let pluginid = CONTAINERD_V3_RUNTIME_PLUGIN_ID;
        let file = NamedTempFile::new().unwrap();
        let path = file.path();
        std::fs::write(path, "").unwrap();

        write_handler(path, pluginid, "kata-qemu-debug", "/opt/kata-dev");
        let mut runc = make_params("runc", None);
        runc.runtime_path = "\"/usr/bin/runc\"".to_string();
        runc.config_path = "\"/etc/runc/config.toml\"".to_string();
        write_containerd_runtime_config(path, pluginid, &runc).unwrap();

        reconcile_containerd_runtimes(path, pluginid, DEST_DIR, &HashSet::new()).unwrap();

        assert!(handler_exists(path, pluginid, "kata-qemu-debug"));
        assert!(handler_exists(path, pluginid, "runc"));
    }

    #[test]
    fn reconcile_containerd_runtimes_without_handlers_is_noop() {
        let file = NamedTempFile::new().unwrap();
        let path = file.path();
        std::fs::write(path, "version = 3\n").unwrap();

        reconcile_containerd_runtimes(
            path,
            CONTAINERD_V3_RUNTIME_PLUGIN_ID,
            DEST_DIR,
            &HashSet::new(),
        )
        .unwrap();

        assert_eq!(std::fs::read_to_string(path).unwrap(), "version = 3\n");
    }

    const LEGACY_IMPORT: &str = "/opt/kata/containerd/config.d/kata-deploy.toml";

    #[rstest]
    // Node upgraded from a pre-conf.d kata-deploy: the stale legacy import is
    // scrubbed while unrelated imports are preserved.
    #[case(
        Some(concat!(
            "version = 2\n\nimports = [\"/etc/containerd/conf.d/*.toml\", ",
            "\"/opt/kata/containerd/config.d/kata-deploy.toml\"]\n"
        )),
        vec!["/etc/containerd/conf.d/*.toml"]
    )]
    // Config we never touched (no imports array): no-op, must not error.
    #[case(Some("version = 2\n\n[plugins]\n"), vec![])]
    // imports present but without our legacy entry: left untouched.
    #[case(
        Some("imports = [\"/etc/containerd/conf.d/*.toml\"]\n"),
        vec!["/etc/containerd/conf.d/*.toml"]
    )]
    // No main config on disk (e.g. crio-only nodes): no-op, must not be created.
    #[case(None, vec![])]
    fn test_remove_legacy_drop_in_import(
        #[case] initial_content: Option<&str>,
        #[case] expected_imports: Vec<&str>,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        if let Some(content) = initial_content {
            std::fs::write(&path, content).unwrap();
        }

        remove_legacy_drop_in_import_from(&path, LEGACY_IMPORT).unwrap();

        match initial_content {
            Some(_) => {
                let imports = toml_utils::get_toml_array(&path, ".imports").unwrap();
                let expected: Vec<String> =
                    expected_imports.iter().map(|s| s.to_string()).collect();
                assert_eq!(imports, expected);
            }
            None => assert!(!path.exists(), "missing config must not be created"),
        }
    }
}
