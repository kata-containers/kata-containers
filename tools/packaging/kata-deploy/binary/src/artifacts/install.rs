// Copyright (c) 2019 Kata Containers community
// Copyright (c) 2025 NVIDIA Corporation
//
// SPDX-License-Identifier: Apache-2.0

use crate::config::{variant_handler, Config, CustomRuntime, Variant, DEFAULT_KATA_INSTALL_DIR};
use crate::runtime;
use crate::utils;
use crate::utils::toml as toml_utils;
use anyhow::{Context, Result};
use log::{info, warn};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::Path;
use toml_edit::{value, Array, ArrayOfTables, DocumentMut, Item, Table, TableLike, Value};
#[cfg(test)]
use walkdir::WalkDir;

/// All valid shims
const ALL_SHIMS: &[&str] = &[
    // Non-QEMU shims
    "clh",
    "clh-azure",
    "clh-azure-runtime-rs",
    "clh-runtime-rs",
    "dragonball",
    "fc",
    "firecracker",
    "openvmm-azure-runtime-rs",
    "remote",
    // QEMU shims
    "qemu",
    "qemu-coco-dev",
    "qemu-coco-dev-runtime-rs",
    "qemu-nvidia-cpu",
    "qemu-nvidia-cpu-runtime-rs",
    "qemu-nvidia-gpu",
    "qemu-nvidia-gpu-runtime-rs",
    "qemu-nvidia-gpu-snp",
    "qemu-nvidia-gpu-snp-runtime-rs",
    "qemu-nvidia-gpu-tdx",
    "qemu-nvidia-gpu-tdx-runtime-rs",
    "qemu-runtime-rs",
    "qemu-se",
    "qemu-se-runtime-rs",
    "qemu-snp",
    "qemu-snp-runtime-rs",
    "qemu-tdx",
    "qemu-tdx-runtime-rs",
];

/// Kubelet root directories that are not the kubelet's own /var/lib/kubelet.
const DISTRIBUTION_KUBELET_ROOT_DIRS: &[(&str, &str)] = &[
    ("k0s", "/var/lib/k0s/kubelet"),
    ("microk8s", "/var/snap/microk8s/common/var/lib/kubelet"),
];

const DEFAULT_KUBELET_ROOT_DIR: &str = "/var/lib/kubelet";

const KUBELET_ROOT_DROP_IN: &str = "22-kubelet-root.toml";

/// The same drop-in up to Kata Containers 4.1, when k0s was the only flavour it
/// was written for. Left behind, it keeps pointing a node at /var/lib/k0s.
const LEGACY_K0S_KUBELET_ROOT_DROP_IN: &str = "22-k0s-kubelet-root.toml";

fn kubelet_root_dir_for(distribution: Option<&str>) -> Option<&'static str> {
    let distribution = distribution?;

    DISTRIBUTION_KUBELET_ROOT_DIRS
        .iter()
        .find(|(name, _)| *name == distribution)
        .map(|(_, root_dir)| *root_dir)
}

/// Check if a shim is a QEMU-based shim (all QEMU shims start with "qemu")
fn is_qemu_shim(shim: &str) -> bool {
    shim.starts_with("qemu")
}

/// Get all valid shim names as a comma-separated string for error messages
fn get_all_valid_shims() -> String {
    ALL_SHIMS.join(", ")
}

/// Get hypervisor name from shim name
fn get_hypervisor_name(shim: &str) -> Result<&str> {
    if is_qemu_shim(shim) {
        return Ok("qemu");
    }

    match shim {
        "clh" | "clh-azure" | "clh-runtime-rs" | "clh-azure-runtime-rs" => Ok("clh"),
        "dragonball" => Ok("dragonball"),
        "fc" | "firecracker" => Ok("firecracker"),
        "openvmm-azure-runtime-rs" => Ok("openvmm"),
        "remote" => Ok("remote"),
        _ => anyhow::bail!(
            "Unknown shim '{}'. Valid shims are: {}",
            shim,
            get_all_valid_shims()
        ),
    }
}

pub async fn install_artifacts(config: &Config, container_runtime: &str) -> Result<()> {
    info!("copying kata artifacts onto host");

    let distribution = runtime::resolve_distribution(config, container_runtime);

    // Create the installation directory if it doesn't exist
    // fs::create_dir_all handles existing directories gracefully (returns Ok if already exists)
    fs::create_dir_all(&config.host_install_dir).with_context(|| {
        format!(
            "Failed to create installation directory: {}",
            config.host_install_dir
        )
    })?;

    // Verify the path exists and is a directory (not a file)
    let install_path = Path::new(&config.host_install_dir);
    if !install_path.exists() {
        return Err(anyhow::anyhow!(
            "Installation directory does not exist after creation: {}",
            config.host_install_dir
        ));
    }
    if !install_path.is_dir() {
        return Err(anyhow::anyhow!(
            "Installation path exists but is not a directory: {}",
            config.host_install_dir
        ));
    }

    let mut extracted: HashSet<String> = HashSet::new();
    extract_component_tarballs(config, &mut extracted)?;
    // Not tied to any shim, so reconcile separately: turning debug off on a
    // redeploy must also remove it.
    reconcile_debug_tools(config, &mut extracted)?;
    install_version_metadata(config)?;

    set_executable_permissions(&config.host_install_dir)?;

    for shim in &config.shims_for_arch {
        configure_shim_config(config, shim, distribution).await?;
    }

    // Install custom runtime configuration files if enabled
    if config.custom_runtimes_enabled && !config.custom_runtimes.is_empty() {
        install_custom_runtime_configs(config, distribution)?;
    }

    // Drop stale kata-<shim>-debug handler dirs left by a previous deploy with
    // DEBUG=true when this one no longer wants them.
    reconcile_debug_variant_artifacts(config)?;

    // Same for devkit, which leaves an extension image behind on top of its
    // handler dirs (e.g. devkit toggled off, or a shim removed).
    reconcile_devkit_artifacts(config)?;

    Ok(())
}

pub async fn remove_artifacts(config: &Config) -> Result<()> {
    info!("deleting kata artifacts");

    // Remove runtime directories for each shim (drop-in configs, symlinks)
    for shim in &config.shims_for_arch {
        if let Err(e) = remove_runtime_directory(config, shim) {
            log::warn!("Failed to remove runtime directory for {}: {}", shim, e);
        }
    }

    // Remove custom runtime configs (before removing main install dir)
    if config.custom_runtimes_enabled && !config.custom_runtimes.is_empty() {
        remove_custom_runtime_configs(config)?;
    }

    let install_dir = Path::new(&config.host_install_dir);
    if install_dir.exists() {
        remove_tree_keeping_mount_points(install_dir)?;
    }

    Ok(())
}

/// Recursively delete `dir`, emptying but keeping any mount point in it.
///
/// The install directory is bind mounted into the pod from the host, so it
/// cannot be unlinked from inside the container: emptying it is all the
/// cleanup can do, and the kubelet recreates it on the next install anyway.
fn remove_tree_keeping_mount_points(dir: &Path) -> Result<()> {
    for entry in
        fs::read_dir(dir).with_context(|| format!("Failed to read directory: {}", dir.display()))?
    {
        let entry = entry
            .with_context(|| format!("Failed to read an entry of directory: {}", dir.display()))?;
        let path = entry.path();

        // read_dir's file type does not follow symlinks, so a symlink to a
        // directory is unlinked rather than descended into.
        if entry.file_type()?.is_dir() {
            remove_tree_keeping_mount_points(&path)?;
        } else {
            fs::remove_file(&path)
                .with_context(|| format!("Failed to remove file: {}", path.display()))?;
        }
    }

    if is_mount_point(dir) {
        info!(
            "{} is a mount point, keeping the (now empty) directory",
            dir.display()
        );
        return Ok(());
    }

    fs::remove_dir(dir).with_context(|| format!("Failed to remove directory: {}", dir.display()))
}

/// Whether `dir` is the root of a mount, i.e. it lives on a different device
/// than the directory it is linked into.
fn is_mount_point(dir: &Path) -> bool {
    let Some(parent) = dir.parent() else {
        return true;
    };

    match (fs::symlink_metadata(dir), fs::symlink_metadata(parent)) {
        (Ok(dir), Ok(parent)) => dir.dev() != parent.dev(),
        _ => false,
    }
}

/// Write the common drop-in configuration files for a shim.
/// This is shared between standard runtimes and custom runtimes.
/// Guest debug settings are applied only when `apply_guest_debug` is true
/// (debug variant custom runtimes); normal RuntimeClasses stay measurement-stable.
fn write_common_drop_ins(
    config: &Config,
    shim: &str,
    config_d_dir: &str,
    distribution: Option<&str>,
    apply_guest_debug: bool,
) -> Result<()> {
    info!("Generating drop-in configuration files for shim: {}", shim);

    // 1. Installation prefix adjustments (if not default)
    let prefix_content = if config.dest_dir != DEFAULT_KATA_INSTALL_DIR {
        info!("  - Installation prefix: {} (non-default)", config.dest_dir);
        generate_installation_prefix_drop_in(config, shim)?
    } else {
        String::new()
    };
    if prefix_content.is_empty() {
        reconcile_stale_drop_in(config_d_dir, "10-installation-prefix.toml")?;
    } else {
        write_drop_in_file(config_d_dir, "10-installation-prefix.toml", &prefix_content)?;
    }

    // 2. Guest debug configuration (boolean flags via drop-in)
    if apply_guest_debug {
        apply_guest_debug_drop_ins(shim, config_d_dir)?;
    } else {
        reconcile_stale_drop_in(config_d_dir, "20-debug.toml")?;
    }

    // Remove stale state when rootless is disabled again.
    if config.rootless_shims_for_arch.iter().any(|s| s == shim) {
        info!("  - Rootless VMM: enabled");
        let rootless_content = generate_rootless_drop_in(shim)?;
        write_drop_in_file(config_d_dir, "25-rootless.toml", &rootless_content)?;
    } else {
        reconcile_stale_drop_in(config_d_dir, "25-rootless.toml")?;
    }

    // 2b. Settings measured from the kubelet's root directory
    let kubelet_root_content = generate_kubelet_root_drop_in(config, shim, distribution)?;
    if kubelet_root_content.is_empty() {
        reconcile_stale_drop_in(config_d_dir, KUBELET_ROOT_DROP_IN)?;
    } else {
        write_drop_in_file(config_d_dir, KUBELET_ROOT_DROP_IN, &kubelet_root_content)?;
    }
    reconcile_stale_drop_in(config_d_dir, LEGACY_K0S_KUBELET_ROOT_DROP_IN)?;

    // 3. Combined kernel_params (proxy, and guest debug when requested)
    // Reads base kernel_params from original config and combines with new params
    let kernel_params_content = generate_kernel_params_drop_in(config, shim, apply_guest_debug)?;
    if !kernel_params_content.is_empty() {
        info!("  - Kernel parameters: configured");
        write_drop_in_file(
            config_d_dir,
            "30-kernel-params.toml",
            &kernel_params_content,
        )?;
    } else {
        reconcile_stale_drop_in(config_d_dir, "30-kernel-params.toml")?;
    }

    Ok(())
}

/// Apply the full guest debug drop-in set (enable_debug flags + debug kernel params).
fn apply_guest_debug_drop_ins(shim: &str, config_d_dir: &str) -> Result<()> {
    info!("  - Guest debug mode: enabled");
    let debug_content = generate_debug_drop_in(shim)?;
    write_drop_in_file(config_d_dir, "20-debug.toml", &debug_content)?;
    Ok(())
}

/// Remove a drop-in a previous deploy wrote that the current configuration no
/// longer generates.
///
/// Installs only ever add files to config.d, so a drop-in that is no longer
/// generated keeps applying forever. That matters most for the guest debug
/// settings: left behind, they keep the debug kernel cmdline (and the
/// measurements it changes) on a RuntimeClass that is meant to be production.
fn reconcile_stale_drop_in(config_d_dir: &str, filename: &str) -> Result<()> {
    let drop_in_path = format!("{config_d_dir}/{filename}");
    if Path::new(&drop_in_path).exists() {
        info!("  - Removing stale drop-in: {}", drop_in_path);
        fs::remove_file(&drop_in_path)
            .with_context(|| format!("Failed to remove stale drop-in: {drop_in_path}"))?;
    }
    Ok(())
}

/// The devkit drop-in sorts after the user drop-in (50-overrides.toml), so that
/// its guest_extension_images, which end with the devkit image, are the ones
/// that apply. It used to be 25-devkit.toml.
const DEVKIT_DROP_IN: &str = "60-devkit.toml";
const LEGACY_DEVKIT_DROP_IN: &str = "25-devkit.toml";

/// Where the chart mounts a shim's user drop-in (shims.<name>.dropIn).
fn shim_user_drop_in_source(shim: &str) -> String {
    format!("/custom-configs/dropin-{}.toml", shim)
}

/// Variants (debug, devkit) take their shim's user drop-in unless they have
/// their own, so that they run the same configuration as the shim they mirror.
fn custom_runtime_drop_in_source(runtime: &CustomRuntime) -> Option<String> {
    runtime.drop_in_file.clone().or_else(|| {
        runtime
            .debug_variant
            .then(|| shim_user_drop_in_source(&runtime.base_config))
    })
}

fn install_default_runtime_drop_in(shim: &str, config_d_dir: &str) -> Result<()> {
    let drop_in_source = shim_user_drop_in_source(shim);
    let drop_in_dest = format!("{}/50-user-overrides.toml", config_d_dir);
    reconcile_optional_drop_in(
        Some(&drop_in_source),
        &drop_in_dest,
        &format!("user drop-in for shim {shim}"),
    )
}

fn reconcile_optional_drop_in(
    source_file: Option<&str>,
    destination_file: &str,
    context: &str,
) -> Result<()> {
    let destination_path = Path::new(destination_file);

    if let Some(source_file) = source_file {
        let source_path = Path::new(source_file);
        if source_path.exists() {
            info!(
                "Copying {}: {} -> {}",
                context, source_file, destination_file
            );
            fs::copy(source_path, destination_path).with_context(|| {
                format!(
                    "Failed to copy {} from {} to {}",
                    context, source_file, destination_file
                )
            })?;
            return Ok(());
        }
    }

    // Reconcile upgrades/migrations: remove stale override from previous deployments.
    if destination_path.exists() {
        info!("Removing stale {}: {}", context, destination_file);
        fs::remove_file(destination_path)
            .with_context(|| format!("Failed to remove stale {}: {}", context, destination_file))?;
    }

    Ok(())
}

/// Each custom runtime gets an isolated directory under custom-runtimes/{handler}/
/// Custom runtimes inherit the same drop-in configurations as standard runtimes
/// (installation prefix, debug, kernel_params, kubelet root) plus any
/// user-provided overrides.
fn install_custom_runtime_configs(config: &Config, distribution: Option<&str>) -> Result<()> {
    info!("Installing custom runtime configuration files");

    for runtime in &config.custom_runtimes {
        // Create isolated directory for this handler
        let handler_dir = format!(
            "{}/share/defaults/kata-containers/custom-runtimes/{}",
            config.dest_dir, runtime.handler
        );
        let config_d_dir = format!("{}/config.d", handler_dir);

        fs::create_dir_all(&config_d_dir)
            .with_context(|| format!("Failed to create config.d directory: {}", config_d_dir))?;

        // Copy base config to the handler directory
        // Custom runtime drop-ins will overlay on top of this
        let base_config_filename = format!("configuration-{}.toml", runtime.base_config);
        let config_base =
            utils::get_kata_containers_original_config_path(&runtime.base_config, &config.dest_dir);
        let original_config = format!("{}/{}", config_base, base_config_filename);
        let dest_config = format!("{}/{}", handler_dir, base_config_filename);

        if Path::new(&original_config).exists() {
            // Remove existing destination (might be a symlink from older versions)
            let dest_path = Path::new(&dest_config);
            if dest_path.exists() || dest_path.is_symlink() {
                fs::remove_file(&dest_config).with_context(|| {
                    format!("Failed to remove existing config: {}", dest_config)
                })?;
            }

            fs::copy(&original_config, &dest_config).with_context(|| {
                format!(
                    "Failed to copy config: {} -> {}",
                    original_config, dest_config
                )
            })?;

            // Add warning comment to inform users about drop-in files
            add_kata_deploy_warning(Path::new(&dest_config))?;

            info!(
                "Copied config for custom runtime {}: {} -> {}",
                runtime.handler, original_config, dest_config
            );
        }

        // Generate the common drop-in files (shared with standard runtimes).
        // Debug variant handlers carry guest debug settings; other custom runtimes
        // inherit the same measurement-stable profile as the normal RuntimeClass.
        write_common_drop_ins(
            config,
            &runtime.base_config,
            &config_d_dir,
            distribution,
            runtime.debug_variant,
        )?;

        let drop_in_source = custom_runtime_drop_in_source(runtime);

        // Everything devkit needs (the extension image + the debug console shell)
        // goes into the devkit drop-in, leaving the copied base config untouched
        // for users to inspect.
        //
        // The drop-in merge REPLACES the guest_extension_images array rather than
        // appending, so it must re-emit the existing extensions in order and
        // append devkit last: this preserves them (stable device enumeration) and
        // makes devkit the last image attached, perturbing the guest we want to
        // debug as little as possible. The existing extensions are those of the
        // user drop-in when it sets them, since that drop-in replaces the base's.
        if runtime.devkit {
            let image_path = format!(
                "{}/share/kata-containers/kata-containers-devkit-extension.img",
                config.dest_dir
            );
            let verity_params = devkit_verity_params(&config.dest_dir);
            let hypervisor_name = get_hypervisor_name(&runtime.base_config)?;
            let user_extensions = match drop_in_source.as_deref().map(Path::new) {
                Some(drop_in) if drop_in.exists() => {
                    guest_extension_images_in(drop_in, hypervisor_name)?
                }
                _ => None,
            };
            let existing = if let Some(mut user_extensions) = user_extensions {
                for ext in &mut user_extensions {
                    ext.relocate = false;
                }
                user_extensions
            } else if Path::new(&dest_config).exists() {
                read_guest_extension_images(Path::new(&dest_config), hypervisor_name)?
            } else {
                warn!(
                    "devkit: base config {} is missing; the devkit drop-in will only \
                     carry the devkit extension image",
                    dest_config
                );
                Vec::new()
            };
            reconcile_stale_drop_in(&config_d_dir, LEGACY_DEVKIT_DROP_IN)?;
            write_drop_in_file(
                &config_d_dir,
                DEVKIT_DROP_IN,
                &generate_devkit_drop_in(
                    hypervisor_name,
                    &existing,
                    &image_path,
                    verity_params.as_deref(),
                    &config.dest_dir,
                ),
            )?;
        }

        // Copy user-provided drop-in file if provided (at 50-overrides.toml).
        // If it was removed from values in a later upgrade/migration, remove stale file.
        let drop_in_dest = format!("{}/50-overrides.toml", config_d_dir);
        reconcile_optional_drop_in(
            drop_in_source.as_deref(),
            &drop_in_dest,
            &format!("custom runtime drop-in for {}", runtime.handler),
        )?;

        let custom_config_file =
            Path::new(&handler_dir).join(format!("configuration-{}.toml", runtime.base_config));
        if custom_config_file.is_file() {
            validate_watchable_volume_tools(
                &runtime.base_config,
                &custom_config_file,
                Path::new(&config_d_dir),
            )?;
        }
        let custom_cfg_label = format!(
            "Kata custom runtime configuration (handler={}, base={})",
            runtime.handler, runtime.base_config
        );
        let custom_dropin_label = format!(
            "Kata custom runtime drop-in (handler={}, base={})",
            runtime.handler, runtime.base_config
        );
        utils::debug_log_file_contents(&custom_cfg_label, &custom_config_file);
        utils::debug_log_directory_file_contents(&custom_dropin_label, Path::new(&config_d_dir));
    }

    info!(
        "Successfully installed {} custom runtime config(s)",
        config.custom_runtimes.len()
    );
    Ok(())
}

fn remove_custom_runtime_configs(config: &Config) -> Result<()> {
    info!("Removing custom runtime configuration files");

    let custom_runtimes_dir = format!(
        "{}/share/defaults/kata-containers/custom-runtimes",
        config.dest_dir
    );

    for runtime in &config.custom_runtimes {
        // Remove the entire handler directory (includes config.d/)
        let handler_dir = format!("{}/{}", custom_runtimes_dir, runtime.handler);

        if Path::new(&handler_dir).exists() {
            info!("Removing custom runtime directory: {}", handler_dir);
            if let Err(e) = fs::remove_dir_all(&handler_dir) {
                log::warn!(
                    "Failed to remove custom runtime directory {}: {}",
                    handler_dir,
                    e
                );
            }
        }
    }

    // Remove the custom-runtimes directory if empty
    if Path::new(&custom_runtimes_dir).exists() {
        if let Ok(entries) = fs::read_dir(&custom_runtimes_dir) {
            if entries.count() == 0 {
                let _ = fs::remove_dir(&custom_runtimes_dir);
            }
        }
    }

    info!("Successfully removed custom runtime config files");
    Ok(())
}

/// Remove on-node debug variant artifacts the current configuration no longer wants.
///
/// Debug variants are materialized as kata-<shim>-debug custom runtimes only while
/// DEBUG=true. When a redeploy disables debug (or drops a shim) those runtimes vanish
/// from `config.custom_runtimes`, so the normal custom-runtime cleanup never touches
/// their leftovers. Installs only ever add files, so reconcile explicitly: drop stale
/// kata-<shim>-debug handler directories.
///
/// Removing every unknown kata-*-debug directory is safe under a multi-install
/// because the scan never leaves this installation: MULTI_INSTALL_SUFFIX is part
/// of `dest_dir`, so a concurrent kata-deploy keeps its own custom-runtimes
/// directory under a tree of its own and is never a candidate here.
fn reconcile_debug_variant_artifacts(config: &Config) -> Result<()> {
    let known: HashSet<&str> = config
        .custom_runtimes
        .iter()
        .map(|r| r.handler.as_str())
        .collect();

    let custom_runtimes_dir = format!(
        "{}/share/defaults/kata-containers/custom-runtimes",
        config.dest_dir
    );
    let custom_runtimes_path = Path::new(&custom_runtimes_dir);
    if !custom_runtimes_path.exists() {
        return Ok(());
    }

    for entry in fs::read_dir(custom_runtimes_path)? {
        let entry = entry?;
        let file_type = entry.file_type()?;
        if !file_type.is_dir() {
            continue;
        }

        let handler = entry.file_name();
        let handler_str = handler.to_string_lossy();
        if handler_str.starts_with("kata-")
            && handler_str.ends_with("-debug")
            && !known.contains(handler_str.as_ref())
        {
            let handler_dir = entry.path();
            info!(
                "Removing stale debug variant runtime directory: {}",
                handler_dir.display()
            );
            if let Err(e) = fs::remove_dir_all(&handler_dir) {
                warn!(
                    "Failed to remove stale debug variant directory {}: {}",
                    handler_dir.display(),
                    e
                );
            }
        }
    }

    if custom_runtimes_path.exists() {
        if let Ok(entries) = fs::read_dir(custom_runtimes_path) {
            if entries.count() == 0 {
                let _ = fs::remove_dir(custom_runtimes_path);
            }
        }
    }

    Ok(())
}

/// Remove on-node devkit artifacts the current configuration no longer wants.
///
/// Devkit is materialized as kata-<shim>-devkit custom runtimes only while
/// DEVKIT=true. When a redeploy disables devkit (or drops a shim) those runtimes
/// vanish from `config.custom_runtimes`, so the normal custom-runtime cleanup
/// never touches their leftovers. Installs only ever add files, so reconcile
/// explicitly: drop stale kata-<shim>-devkit handler directories and, once no
/// devkit runtime remains, the now-unreferenced extension image and root-hash.
///
/// The RuntimeClasses are Helm-managed and the containerd handlers regenerated
/// every install, so only these binary-installed files need reconciling here.
fn reconcile_devkit_artifacts(config: &Config) -> Result<()> {
    // Handlers the current config owns (devkit-synthesized or user-provided). Any
    // kata-<shim>-devkit directory not in this set is a stale devkit leftover; a
    // handler that happens to match a user's own custom runtime is protected.
    let known: HashSet<&str> = config
        .custom_runtimes
        .iter()
        .map(|r| r.handler.as_str())
        .collect();

    let custom_runtimes_dir = format!(
        "{}/share/defaults/kata-containers/custom-runtimes",
        config.dest_dir
    );
    let share_dir = format!("{}/share/kata-containers", config.host_install_dir);

    reconcile_devkit_artifacts_in(
        &known,
        config.multi_install_suffix.as_deref(),
        Path::new(&custom_runtimes_dir),
        Path::new(&share_dir),
        config.devkit_enabled,
    )
}

/// Pure core of [`reconcile_devkit_artifacts`], separated so it can be unit
/// tested against real directories without a full [`Config`].
///
/// `known_handlers` are preserved; every other devkit directory this install
/// could own under `custom_runtimes_dir` is removed -- named through the very
/// function that synthesized them, so a multi-install reconciles the suffixed
/// handlers it created rather than the plain names it never wrote. When
/// `devkit_enabled` is false the unreferenced extension image and root-hash
/// under `share_dir` are removed too.
fn reconcile_devkit_artifacts_in(
    known_handlers: &HashSet<&str>,
    multi_install_suffix: Option<&str>,
    custom_runtimes_dir: &Path,
    share_dir: &Path,
    devkit_enabled: bool,
) -> Result<()> {
    for shim in ALL_SHIMS {
        let handler = variant_handler(shim, multi_install_suffix, Variant::Devkit);
        if known_handlers.contains(handler.as_str()) {
            continue;
        }
        let handler_dir = custom_runtimes_dir.join(&handler);
        if handler_dir.exists() {
            info!(
                "devkit: removing stale runtime directory {}",
                handler_dir.display()
            );
            if let Err(e) = fs::remove_dir_all(&handler_dir) {
                warn!("devkit: failed to remove {}: {}", handler_dir.display(), e);
            }
        }
    }

    if custom_runtimes_dir.exists() {
        if let Ok(entries) = fs::read_dir(custom_runtimes_dir) {
            if entries.count() == 0 {
                let _ = fs::remove_dir(custom_runtimes_dir);
            }
        }
    }

    // With no devkit runtime left, the extracted extension image is unreferenced.
    if !devkit_enabled {
        for name in [
            "kata-containers-devkit-extension.img",
            "root_hash_devkit-extension.txt",
        ] {
            let path = share_dir.join(name);
            if path.exists() {
                info!("devkit: removing unreferenced {}", path.display());
                if let Err(e) = fs::remove_file(&path) {
                    warn!("devkit: failed to remove {}: {}", path.display(), e);
                }
            }
        }
    }

    Ok(())
}

/// Copy an extracted artifact tree from `src` into `dst`.
///
/// Used only by unit tests; production code now uses `extract_component_tarballs`.
/// Symlinks are preserved; absolute targets under the source root are rewritten to dst.
#[cfg(test)]
fn copy_artifacts(src: &str, dst: &str) -> Result<()> {
    let src_path = Path::new(src);
    for entry in WalkDir::new(src).follow_links(false) {
        let entry = entry?;
        let src_path_entry = entry.path();
        let relative_path = src_path_entry.strip_prefix(src)?;
        let dst_path = Path::new(dst).join(relative_path);

        if entry.file_type().is_dir() {
            fs::create_dir_all(&dst_path)?;
        } else if entry.file_type().is_symlink() {
            // Preserve symlinks: create a symlink at destination instead of copying the target
            let link_target = fs::read_link(src_path_entry)
                .with_context(|| format!("Failed to read symlink: {:?}", src_path_entry))?;
            let new_target: std::path::PathBuf = if link_target.is_absolute() {
                // Rewrite absolute targets that point inside the source tree
                if let Ok(rel) = link_target.strip_prefix(src_path) {
                    Path::new(dst).join(rel)
                } else {
                    link_target
                }
            } else {
                link_target
            };

            if let Some(parent) = dst_path.parent() {
                fs::create_dir_all(parent)?;
            }
            match fs::remove_file(&dst_path) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e.into()),
            }
            std::os::unix::fs::symlink(&new_target, &dst_path).with_context(|| {
                format!(
                    "Failed to create symlink {:?} -> {:?}",
                    dst_path, new_target
                )
            })?;
        } else {
            if let Some(parent) = dst_path.parent() {
                fs::create_dir_all(parent)?;
            }

            // Remove destination file first (ignore if it doesn't exist)
            // This is crucial for atomic updates:
            // - If the file is in use (e.g., a running binary), the old inode stays alive
            // - The new copy creates a new inode
            // - Running processes keep using the old inode until they exit
            // - New processes use the new file immediately
            match fs::remove_file(&dst_path) {
                Ok(()) => {}                                             // File removed successfully
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {} // File didn't exist, that's fine
                Err(e) => return Err(e.into()), // Other errors should be propagated
            }

            fs::copy(src_path_entry, &dst_path)?;
        }
    }
    Ok(())
}

/// Path to the shim-components.json manifest inside the kata-deploy container image.
const SHIM_COMPONENTS_PATH: &str = "/opt/kata-artifacts/shim-components.json";

/// Directory inside the container image where individual component tarballs are stored.
const TARBALLS_DIR: &str = "/opt/kata-artifacts/tarballs";

/// Common prefix stripped from tarball entries to get the install-relative path.
const TAR_PREFIX: &str = "opt/kata";

/// Absolute install path embedded in the tarballs (used to rewrite absolute symlink targets).
const TARBALL_ABS_PREFIX: &str = "/opt/kata";

/// Return the current architecture string as used in shim-components.json.
fn current_arch() -> &'static str {
    match std::env::consts::ARCH {
        "x86_64" => "x86_64",
        "aarch64" => "aarch64",
        "s390x" => "s390x",
        "powerpc64" => "ppc64le",
        other => other,
    }
}

/// Every base configuration whose component payload must be installed.
///
/// A custom runtime can use a base whose shim has no RuntimeClass of its own,
/// so its base belongs here even when it is absent from `shims_for_arch`.
fn component_base_configs(config: &Config) -> Vec<&str> {
    let mut bases: Vec<_> = config
        .shims_for_arch
        .iter()
        .map(String::as_str)
        .chain(
            config
                .custom_runtimes
                .iter()
                .map(|runtime| runtime.base_config.as_str()),
        )
        .collect();
    bases.sort_unstable();
    bases.dedup();
    bases
}

/// Parse shim-components.json and return the union of component tarball names
/// required by all enabled shims and custom-runtime bases for the current arch.
fn collect_required_tarballs(config: &Config) -> Result<HashSet<String>> {
    let arch = current_arch();
    let json_str = fs::read_to_string(SHIM_COMPONENTS_PATH)
        .with_context(|| format!("Failed to read {SHIM_COMPONENTS_PATH}"))?;
    let doc: serde_json::Value =
        serde_json::from_str(&json_str).context("Failed to parse shim-components.json")?;
    let shims_map = doc["shims"]
        .as_object()
        .ok_or_else(|| anyhow::anyhow!("shim-components.json is missing the 'shims' object"))?;

    let mut required: HashSet<String> = HashSet::new();
    for shim in component_base_configs(config) {
        match shims_map
            .get(shim)
            .and_then(|v| v.get(arch))
            .and_then(|v| v.as_array())
        {
            Some(tarballs) => {
                for t in tarballs {
                    if let Some(name) = t.as_str() {
                        required.insert(name.to_string());
                    }
                }
            }
            None => {
                log::warn!(
                    "Shim '{}' has no entry for architecture '{}' in shim-components.json; \
                     no tarballs will be extracted for it",
                    shim,
                    arch
                );
            }
        }
    }

    // Generic, not tied to any shim in shim-components.json, so it is pulled in
    // by the devkit flag rather than per-shim membership.
    if config.devkit_enabled {
        required.insert("rootfs-image-devkit-extension".to_string());
    }

    Ok(required)
}

/// Extract a `.tar.zst` tarball into `dest_dir`, stripping the leading `opt/kata/` prefix
/// from every entry so files land directly under `dest_dir`.
///
/// Absolute symlink targets that point into `/opt/kata` are rewritten to point into
/// `dest_dir` instead, keeping symlinks valid for non-default installation prefixes.
fn extract_tarball(tarball_path: &Path, dest_dir: &str) -> Result<()> {
    use std::path::Component;

    let file = fs::File::open(tarball_path)
        .with_context(|| format!("Failed to open tarball: {}", tarball_path.display()))?;
    let decoder = zstd::Decoder::new(file).with_context(|| {
        format!(
            "Failed to create zstd decoder for: {}",
            tarball_path.display()
        )
    })?;
    let mut archive = tar::Archive::new(decoder);
    let dest_path = Path::new(dest_dir);

    for entry_result in archive.entries()? {
        let mut entry = entry_result.context("Failed to read tar entry")?;
        let raw_path = entry
            .path()
            .context("Failed to get tar entry path")?
            .into_owned();

        // Strip the "opt/kata" or "./opt/kata" prefix; skip anything else.
        let dot_slash_prefix = Path::new("./opt/kata");
        let stripped = if let Ok(p) = raw_path.strip_prefix(TAR_PREFIX) {
            p.to_path_buf()
        } else if let Ok(p) = raw_path.strip_prefix(dot_slash_prefix) {
            p.to_path_buf()
        } else {
            log::debug!(
                "Skipping entry without expected prefix: {}",
                raw_path.display()
            );
            continue;
        };

        // The root "opt/kata/" directory itself → just ensure dest_dir exists.
        if stripped.as_os_str().is_empty() {
            fs::create_dir_all(dest_path)?;
            continue;
        }

        // Reject path traversal attempts.
        for component in stripped.components() {
            if component == Component::ParentDir {
                anyhow::bail!(
                    "Tarball {} contains path traversal in entry: {}",
                    tarball_path.display(),
                    raw_path.display()
                );
            }
        }

        let dest_entry = dest_path.join(&stripped);
        let entry_type = entry.header().entry_type();

        if entry_type.is_dir() {
            fs::create_dir_all(&dest_entry)
                .with_context(|| format!("Failed to create directory: {}", dest_entry.display()))?;
        } else if entry_type.is_symlink() {
            let link_target = entry
                .header()
                .link_name()?
                .ok_or_else(|| anyhow::anyhow!("Symlink has no link name: {}", raw_path.display()))?
                .into_owned();

            // Rewrite absolute symlinks that pointed into /opt/kata so they point into dest_dir.
            let final_target: std::path::PathBuf = if link_target.is_absolute() {
                if let Ok(rel) = link_target.strip_prefix(TARBALL_ABS_PREFIX) {
                    dest_path.join(rel)
                } else {
                    link_target
                }
            } else {
                link_target
            };

            if let Some(parent) = dest_entry.parent() {
                fs::create_dir_all(parent)?;
            }
            match fs::remove_file(&dest_entry) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e.into()),
            }
            std::os::unix::fs::symlink(&final_target, &dest_entry).with_context(|| {
                format!(
                    "Failed to create symlink {} -> {}",
                    dest_entry.display(),
                    final_target.display()
                )
            })?;
        } else if entry_type.is_hard_link() {
            let link_target = entry
                .header()
                .link_name()?
                .ok_or_else(|| {
                    anyhow::anyhow!("Hard link has no link name: {}", raw_path.display())
                })?
                .into_owned();

            // Strip the prefix from the hard link target as well.
            let link_stripped = if let Ok(p) = link_target.strip_prefix(TAR_PREFIX) {
                dest_path.join(p)
            } else if let Ok(p) = link_target.strip_prefix(dot_slash_prefix) {
                dest_path.join(p)
            } else {
                dest_path.join(&link_target)
            };

            if let Some(parent) = dest_entry.parent() {
                fs::create_dir_all(parent)?;
            }
            match fs::remove_file(&dest_entry) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e.into()),
            }
            fs::hard_link(&link_stripped, &dest_entry).with_context(|| {
                format!(
                    "Failed to create hard link {} -> {}",
                    dest_entry.display(),
                    link_stripped.display()
                )
            })?;
        } else {
            // Regular file
            if let Some(parent) = dest_entry.parent() {
                fs::create_dir_all(parent)?;
            }
            match fs::remove_file(&dest_entry) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e.into()),
            }
            entry
                .unpack(&dest_entry)
                .with_context(|| format!("Failed to unpack entry to: {}", dest_entry.display()))?;
        }
    }

    Ok(())
}

/// Copy version metadata from the kata-deploy image into the host installation directory.
fn install_version_metadata(config: &Config) -> Result<()> {
    for name in ["VERSION", "versions.yaml"] {
        let src = Path::new("/opt/kata-artifacts").join(name);
        if !src.exists() {
            log::warn!(
                "{} not found at {}; skipping installation",
                name,
                src.display()
            );
            continue;
        }

        let dest = Path::new(&config.host_install_dir).join(name);
        fs::copy(&src, &dest).with_context(|| {
            format!(
                "Failed to copy {} from {} to {}",
                name,
                src.display(),
                dest.display()
            )
        })?;
        info!("Installed {} to {}", name, dest.display());
    }
    Ok(())
}

/// Select and extract the component tarballs required for the configured shims.
///
/// Shared components (e.g. kernel, shim-v2-go) are listed by multiple shims.
/// The `extracted` set tracks which components have already been unpacked in
/// this install run so that shared components are only extracted once.
/// Using an in-memory set (rather than on-disk markers) avoids any risk of
/// stale state surviving across pod restarts.
fn extract_component_tarballs(config: &Config, extracted: &mut HashSet<String>) -> Result<()> {
    let required = collect_required_tarballs(config)?;

    if required.is_empty() {
        log::warn!(
            "No component tarballs required for the configured shims on '{}'; \
             check shim-components.json",
            current_arch()
        );
        return Ok(());
    }

    info!(
        "Component tarballs required for runtime bases [{}]: {:?}",
        component_base_configs(config).join(", "),
        {
            let mut sorted: Vec<_> = required.iter().collect();
            sorted.sort();
            sorted
        }
    );

    let mut sorted_components: Vec<_> = required.iter().collect();
    sorted_components.sort();

    for component in sorted_components {
        if extracted.contains(component.as_str()) {
            info!("Component '{}' already extracted, skipping", component);
            continue;
        }

        let tarball_name = format!("kata-static-{}.tar.zst", component);
        let tarball_path = Path::new(TARBALLS_DIR).join(&tarball_name);

        if !tarball_path.exists() {
            anyhow::bail!(
                "Required component tarball not found: {}. \
                 Ensure the kata-deploy image was built with the '{}' component.",
                tarball_path.display(),
                component
            );
        }

        info!("Extracting component '{}'", component);
        extract_tarball(&tarball_path, &config.host_install_dir).with_context(|| {
            format!(
                "Failed to extract component '{}' from {}",
                component,
                tarball_path.display()
            )
        })?;

        extracted.insert(component.clone());
    }

    Ok(())
}

/// Debug-only tools pulled in by the debug flag rather than per-shim membership:
/// kata-ctl ships in the kata-tools bundle, not with the shims.
const DEBUG_TOOL_COMPONENTS: &[&str] = &["kata-ctl"];

/// Static list of a tool's installed files, needed to remove it when debug is
/// off: nothing is extracted then, so paths can't be discovered dynamically.
fn debug_tool_paths(component: &str) -> &'static [&'static str] {
    match component {
        "kata-ctl" => &["bin/kata-ctl"],
        _ => &[],
    }
}

/// Extract debug tooling when debug is on, remove it when off so a redeploy
/// never leaves it behind. Debug-only installs may omit the tools, but devkit
/// requires its host console client and must not silently succeed without it.
fn reconcile_debug_tools(config: &Config, extracted: &mut HashSet<String>) -> Result<()> {
    if config.debug || config.devkit_enabled {
        extract_debug_tools_in(
            DEBUG_TOOL_COMPONENTS,
            Path::new(TARBALLS_DIR),
            &config.host_install_dir,
            true,
            config.devkit_enabled,
            extracted,
        )
    } else {
        remove_debug_tools_in(DEBUG_TOOL_COMPONENTS, Path::new(&config.host_install_dir));
        Ok(())
    }
}

/// Remove the given debug tools' files. Best-effort and idempotent: only
/// existing files are touched and a failed removal warns instead of aborting.
fn remove_debug_tools_in(components: &[&str], install_dir: &Path) {
    for component in components {
        for rel in debug_tool_paths(component) {
            let path = install_dir.join(rel);
            if path.exists() {
                info!(
                    "debug disabled: removing debug tool '{}' ({})",
                    component,
                    path.display()
                );
                if let Err(e) = fs::remove_file(&path) {
                    warn!("debug: failed to remove {}: {}", path.display(), e);
                }
            }
        }
    }
}

/// Testable core of the debug-tool extraction: takes explicit paths so it can
/// be unit tested without the container image layout.
fn extract_debug_tools_in(
    components: &[&str],
    tarballs_dir: &Path,
    host_install_dir: &str,
    debug: bool,
    required: bool,
    extracted: &mut HashSet<String>,
) -> Result<()> {
    if !debug {
        return Ok(());
    }

    for component in components {
        if extracted.contains(*component) {
            continue;
        }

        let tarball_name = format!("kata-static-{}.tar.zst", component);
        let tarball_path = tarballs_dir.join(&tarball_name);

        if !tarball_path.exists() {
            anyhow::ensure!(
                !required,
                "devkit requires host tool '{}', but its archive is missing: {}",
                component,
                tarball_path.display()
            );
            warn!(
                "debug: optional tool '{}' not found at {}; skipping. Rebuild the \
                 kata-deploy image with the '{}' component to enable it.",
                component,
                tarball_path.display(),
                component
            );
            continue;
        }

        info!("debug: extracting tool '{}'", component);
        if let Err(e) = extract_tarball(&tarball_path, host_install_dir) {
            if required {
                return Err(e).with_context(|| {
                    format!(
                        "devkit requires host tool '{}': failed to extract {}",
                        component,
                        tarball_path.display()
                    )
                });
            }
            warn!(
                "debug: failed to extract optional tool '{}' from {}: {:#}; skipping",
                component,
                tarball_path.display(),
                e
            );
            continue;
        }

        extracted.insert((*component).to_string());
    }

    if required {
        for component in components {
            for rel in debug_tool_paths(component) {
                let path = Path::new(host_install_dir).join(rel);
                anyhow::ensure!(
                    path.is_file(),
                    "devkit requires host tool '{}' at {}, but it was not installed",
                    component,
                    path.display()
                );
            }
        }
    }

    Ok(())
}

fn set_executable_permissions(dir: &str) -> Result<()> {
    let bin_paths = ["bin", "runtime-rs/bin"];

    for bin_path in bin_paths.iter() {
        let bin_dir = Path::new(dir).join(bin_path);
        if bin_dir.exists() {
            for entry in fs::read_dir(&bin_dir)? {
                let entry = entry?;
                let path = entry.path();
                if path.is_file() {
                    let mut perms = fs::metadata(&path)?.permissions();
                    perms.set_mode(0o755);
                    fs::set_permissions(&path, perms)?;
                }
            }
        }
    }

    Ok(())
}

/// Warning comment to prepend to configuration files installed by kata-deploy.
/// This informs users to use drop-in files instead of modifying the base config directly.
const KATA_DEPLOY_CONFIG_WARNING: &str = r#"# =============================================================================
# IMPORTANT: This file is managed by kata-deploy. Do not modify it directly!
#
# To customize settings, create drop-in configuration files in the config.d/
# directory alongside this file. Drop-in files are processed in alphabetical
# order, with later files overriding earlier settings.
#
# Example: config.d/50-custom.toml
#
# See the kata-deploy documentation for more details:
#   https://github.com/kata-containers/kata-containers/tree/main/tools/packaging/kata-deploy
# =============================================================================

"#;

/// Prepends the kata-deploy warning comment to a configuration file.
/// This informs users to use drop-in files instead of modifying the base config.
fn add_kata_deploy_warning(config_file: &Path) -> Result<()> {
    let content = fs::read_to_string(config_file)
        .with_context(|| format!("Failed to read config file: {:?}", config_file))?;

    // Check if the warning is already present (idempotency)
    if content.contains("IMPORTANT: This file is managed by kata-deploy") {
        return Ok(());
    }

    let new_content = format!("{}{}", KATA_DEPLOY_CONFIG_WARNING, content);
    fs::write(config_file, new_content)
        .with_context(|| format!("Failed to write config file: {:?}", config_file))?;

    Ok(())
}

/// Atomically replace a file with a symlink.
///
/// Creates the symlink at a temporary path first, then renames it over the
/// original so the original is preserved if symlink creation fails.
fn atomic_symlink_replace(file_path: &str, symlink_target: &str) -> Result<()> {
    let temp_symlink = format!("{}.tmp-link", file_path);

    // Clean up any stale temp symlink from a previous interrupted run
    if Path::new(&temp_symlink).exists() || Path::new(&temp_symlink).is_symlink() {
        let _ = fs::remove_file(&temp_symlink);
    }

    std::os::unix::fs::symlink(symlink_target, &temp_symlink).with_context(|| {
        format!(
            "Failed to create temporary symlink {} -> {}",
            temp_symlink, symlink_target
        )
    })?;

    fs::rename(&temp_symlink, file_path).map_err(|err| {
        let _ = fs::remove_file(&temp_symlink);
        anyhow::anyhow!(
            "Failed to atomically replace {} with symlink to {}: {}",
            file_path,
            symlink_target,
            err
        )
    })?;

    Ok(())
}

/// Set up the runtime directory structure for a shim.
/// Creates: {config_path}/runtimes/{shim}/
///          {config_path}/runtimes/{shim}/config.d/
///          {config_path}/runtimes/{shim}/configuration-{shim}.toml (copy of original)
///
/// After copying, the original config file is replaced with a symlink pointing
/// to the runtime copy. This way the runtime's ResolvePath / EvalSymlinks resolves
/// the symlink and finds config.d next to the real file in the per-shim directory.
fn setup_runtime_directory(config: &Config, shim: &str) -> Result<()> {
    let original_config_dir =
        utils::get_kata_containers_original_config_path(shim, &config.dest_dir);
    let runtime_config_dir = utils::get_kata_containers_config_path(shim, &config.dest_dir);
    let config_d_dir = format!("{}/config.d", runtime_config_dir);

    info!("Setting up runtime directory for shim: {}", shim);
    log::debug!("  Runtime config directory: {}", runtime_config_dir);

    // Create the runtime directory and config.d subdirectory
    fs::create_dir_all(&config_d_dir)
        .with_context(|| format!("Failed to create config.d directory: {}", config_d_dir))?;

    let config_filename = format!("configuration-{}.toml", shim);
    let original_config_file = format!("{}/{}", original_config_dir, config_filename);
    let dest_config_file = format!("{}/{}", runtime_config_dir, config_filename);

    // Only copy if original exists
    if Path::new(&original_config_file).exists() {
        // Remove existing destination (might be a symlink from older versions)
        // fs::copy follows symlinks and would write to the wrong location
        let dest_path = Path::new(&dest_config_file);
        if dest_path.exists() || dest_path.is_symlink() {
            fs::remove_file(&dest_config_file).with_context(|| {
                format!("Failed to remove existing config: {}", dest_config_file)
            })?;
        }

        // Copy the base config file to the runtime directory
        fs::copy(&original_config_file, &dest_config_file).with_context(|| {
            format!(
                "Failed to copy config: {} -> {}",
                original_config_file, dest_config_file
            )
        })?;

        // Add warning comment to inform users about drop-in files
        add_kata_deploy_warning(Path::new(&dest_config_file))?;

        info!("  Copied base config: {}", dest_config_file);

        let symlink_target = format!("runtimes/{}/{}", shim, config_filename);
        atomic_symlink_replace(&original_config_file, &symlink_target)?;

        info!(
            "  Symlinked original config: {} -> {}",
            original_config_file, symlink_target
        );
    }

    Ok(())
}

/// Remove the runtime directory for a shim during cleanup.
/// Also removes the symlink at the original config location that was created
/// by setup_runtime_directory.
fn remove_runtime_directory(config: &Config, shim: &str) -> Result<()> {
    // Remove the symlink at the original config location (if present)
    let original_config_dir =
        utils::get_kata_containers_original_config_path(shim, &config.dest_dir);
    let original_config_file = format!("{}/configuration-{}.toml", original_config_dir, shim);
    let original_path = Path::new(&original_config_file);
    if original_path.is_symlink() {
        fs::remove_file(&original_config_file).with_context(|| {
            format!("Failed to remove config symlink: {}", original_config_file)
        })?;
        log::debug!("Removed config symlink: {}", original_config_file);
    }

    let runtime_config_dir = utils::get_kata_containers_config_path(shim, &config.dest_dir);

    if Path::new(&runtime_config_dir).exists() {
        fs::remove_dir_all(&runtime_config_dir).with_context(|| {
            format!("Failed to remove runtime directory: {}", runtime_config_dir)
        })?;
        log::debug!("Removed runtime directory: {}", runtime_config_dir);
    }

    // Try to clean up parent 'runtimes' directory if empty
    let runtimes_dir = Path::new(&runtime_config_dir).parent();
    if let Some(runtimes_path) = runtimes_dir {
        if runtimes_path.exists() {
            if let Ok(entries) = fs::read_dir(runtimes_path) {
                if entries.count() == 0 {
                    let _ = fs::remove_dir(runtimes_path);
                }
            }
        }
    }

    Ok(())
}

async fn configure_shim_config(
    config: &Config,
    shim: &str,
    distribution: Option<&str>,
) -> Result<()> {
    // Set up the runtime directory: copy config to per-shim dir and replace original with symlink
    setup_runtime_directory(config, shim)?;

    let runtime_config_dir = utils::get_kata_containers_config_path(shim, &config.dest_dir);
    let config_d_dir = format!("{}/config.d", runtime_config_dir);

    let kata_config_file =
        Path::new(&runtime_config_dir).join(format!("configuration-{shim}.toml"));

    // The configuration file should exist after setup_runtime_directory()
    if !kata_config_file.exists() {
        return Err(anyhow::anyhow!(
            "Configuration file not found: {kata_config_file:?}. This file should have been \
             copied from the original config. Check that the shim '{}' has a valid configuration \
             file in the artifacts.",
            shim
        ));
    }

    // Generate common drop-in files (shared with custom runtimes).
    // Normal RuntimeClasses never carry guest debug settings.
    write_common_drop_ins(config, shim, &config_d_dir, distribution, false)?;

    // Apply user-provided drop-in for default runtimes, if present.
    install_default_runtime_drop_in(shim, &config_d_dir)?;

    configure_hypervisor_annotations(config, shim, &kata_config_file).await?;

    if config
        .experimental_force_guest_pull_for_arch
        .contains(&shim.to_string())
    {
        configure_experimental_force_guest_pull(&kata_config_file).await?;
    }

    validate_watchable_volume_tools(shim, &kata_config_file, Path::new(&config_d_dir))?;

    let cfg_label = format!("Kata runtime configuration (shim={})", shim);
    let dropin_label = format!("Kata runtime drop-in (shim={})", shim);
    utils::debug_log_file_contents(&cfg_label, &kata_config_file);
    utils::debug_log_directory_file_contents(&dropin_label, Path::new(&config_d_dir));

    Ok(())
}

fn validate_watchable_volume_tools(shim: &str, config: &Path, drop_in_dir: &Path) -> Result<()> {
    if !utils::is_rust_shim(shim) {
        return Ok(());
    }
    if !uses_watchable_volume_images(config, drop_in_dir)? {
        return Ok(());
    }

    for (program, package) in [
        ("mkfs.erofs", "erofs-utils"),
        ("veritysetup", "cryptsetup-bin"),
    ] {
        anyhow::ensure!(
            utils::find_host_program(program).is_some(),
            "Kata runtime {shim} requires host command `{program}` for verified watchable volumes \
             without a shared filesystem. Install {package} (or its distribution equivalent) on the node."
        );
    }
    Ok(())
}

fn uses_watchable_volume_images(config: &Path, drop_in_dir: &Path) -> Result<bool> {
    let mut drop_ins = fs::read_dir(drop_in_dir)?.collect::<std::io::Result<Vec<_>>>()?;
    drop_ins.sort_by_key(|entry| entry.file_name());
    let mut shared_fs = HashMap::new();
    let mut enabled = None;
    let mut hypervisor = None;
    for path in std::iter::once(config.to_path_buf()).chain(drop_ins.into_iter().map(|e| e.path()))
    {
        let document = fs::read_to_string(&path)
            .with_context(|| format!("read {path:?}"))?
            .parse::<DocumentMut>()
            .with_context(|| format!("parse {path:?}"))?;
        if let Some(runtime) = document.get("runtime") {
            if let Some(value) = runtime.get("enable_watchable_volume_images") {
                enabled = Some((value.clone(), path.clone()));
            }
            if let Some(value) = runtime.get("hypervisor_name") {
                hypervisor = Some((value.clone(), path.clone()));
            }
        }
        if let Some(backends) = document
            .get("hypervisor")
            .and_then(|item| item.as_table_like())
        {
            for (name, backend) in backends.iter() {
                if let Some(value) = backend.get("shared_fs") {
                    shared_fs.insert(name.to_owned(), (value.clone(), path.clone()));
                }
            }
        }
    }
    let Some((enabled, path)) = enabled else {
        return Ok(false);
    };
    if !enabled.as_bool().with_context(|| {
        format!("runtime.enable_watchable_volume_images in {path:?} must be a boolean")
    })? {
        return Ok(false);
    }
    let (hypervisor, path) = hypervisor.with_context(|| {
        format!("runtime.hypervisor_name is required in {config:?} or its drop-ins")
    })?;
    let hypervisor = hypervisor
        .as_str()
        .filter(|name| !name.is_empty())
        .with_context(|| {
            format!("runtime.hypervisor_name in {path:?} must be a nonempty string")
        })?;
    let Some((value, path)) = shared_fs.get(hypervisor) else {
        return Ok(true);
    };
    let value = value.as_str().with_context(|| {
        format!("hypervisor.{hypervisor}.shared_fs in {path:?} must be a string")
    })?;
    Ok(value == "none")
}

#[cfg(test)]
#[test]
fn watchable_volume_prerequisites_follow_config_overrides() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("configuration.toml");
    let drop_ins = dir.path().join("config.d");
    fs::create_dir(&drop_ins).unwrap();
    fs::write(&config, "[hypervisor.qemu]\n").unwrap();
    assert!(!uses_watchable_volume_images(&config, &drop_ins).unwrap());
    fs::write(
        drop_ins.join("50-watchable.toml"),
        "[runtime]\nenable_watchable_volume_images = true\n",
    )
    .unwrap();
    let err = uses_watchable_volume_images(&config, &drop_ins).unwrap_err();
    assert!(err.to_string().contains("runtime.hypervisor_name"));
    fs::write(&config, "[runtime]\nhypervisor_name = \"qemu\"\n").unwrap();
    assert!(uses_watchable_volume_images(&config, &drop_ins).unwrap());
    fs::write(
        &config,
        "[runtime]\nhypervisor_name = \"qemu\"\n[hypervisor.qemu]\nshared_fs = \"none\"\n[hypervisor.clh]\nshared_fs = \"virtio-fs\"\n",
    )
    .unwrap();
    assert!(uses_watchable_volume_images(&config, &drop_ins).unwrap());

    let backend_override = drop_ins.join("60-backend.toml");
    fs::write(&backend_override, "[runtime]\nhypervisor_name = \"clh\"\n").unwrap();
    assert!(!uses_watchable_volume_images(&config, &drop_ins).unwrap());
    fs::write(
        drop_ins.join("70-backend.toml"),
        "[runtime]\nhypervisor_name = \"qemu\"\n",
    )
    .unwrap();
    assert!(uses_watchable_volume_images(&config, &drop_ins).unwrap());

    fs::write(
        drop_ins.join("90-sharing.toml"),
        "[hypervisor.qemu]\nshared_fs = \"virtio-fs\"\n",
    )
    .unwrap();
    fs::write(
        drop_ins.join("20-shared-fs.toml"),
        "[hypervisor.qemu]\nshared_fs = false\n",
    )
    .unwrap();
    assert!(!uses_watchable_volume_images(&config, &drop_ins).unwrap());
    fs::remove_file(drop_ins.join("90-sharing.toml")).unwrap();
    let err = uses_watchable_volume_images(&config, &drop_ins).unwrap_err();
    assert!(err.to_string().contains("20-shared-fs.toml"));
    fs::remove_file(drop_ins.join("20-shared-fs.toml")).unwrap();
    fs::write(
        drop_ins.join("90-disabled.toml"),
        "[runtime]\nenable_watchable_volume_images = false\n",
    )
    .unwrap();
    assert!(!uses_watchable_volume_images(&config, &drop_ins).unwrap());
}

/// Set a TOML boolean value to "true" if it's not already "true"
/// Reads the current value (defaulting to "false" if not found), and if it's not "true",
/// logs the update and sets it to "true".
fn set_toml_bool_to_true(config_file: &Path, path: &str) -> Result<()> {
    let current_value =
        toml_utils::get_toml_value(config_file, path).unwrap_or_else(|_| "false".to_string());
    if current_value != "true" {
        log::debug!(
            "Updating {} in {}: old=\"{}\" new=\"true\"",
            path,
            config_file.display(),
            current_value
        );
        toml_utils::set_toml_value(config_file, path, "true")?;
    }
    Ok(())
}

/// Write a drop-in configuration file to the config.d directory.
/// If content is empty, the file is not created.
fn write_drop_in_file(config_d_dir: &str, filename: &str, content: &str) -> Result<()> {
    if content.is_empty() {
        return Ok(());
    }

    let drop_in_path = format!("{}/{}", config_d_dir, filename);
    fs::write(&drop_in_path, content)
        .with_context(|| format!("Failed to write drop-in file: {}", drop_in_path))?;

    info!("Created drop-in file: {}", drop_in_path);
    log::debug!("Drop-in file content:\n{}", content);
    Ok(())
}

/// Name of the QEMU system emulator for a given architecture.  QEMU calls its
/// ppc64le target "ppc64"; every other one matches the architecture.
fn qemu_system_binary_for(arch: &str) -> String {
    let target = match arch {
        "ppc64le" => "ppc64",
        other => other,
    };

    format!("qemu-system-{target}")
}

/// Each QEMU flavour is built with its own `--datadir`, named after its binary.
fn qemu_data_dir(qemu_binary: &str, dest_dir: &str) -> Option<String> {
    let system_binary = qemu_system_binary_for(current_arch());
    let flavour_suffix = Path::new(qemu_binary)
        .file_name()?
        .to_str()?
        .strip_prefix(system_binary.as_str())?;

    Some(format!("{dest_dir}/share/kata-qemu{flavour_suffix}/qemu/"))
}

/// QEMU has its data directory compiled in, so a relocated one needs `-L`.
fn create_qemu_wrapper_script(qemu_binary: &str, qemu_data_dir: &str) -> Result<String> {
    let wrapper_script_path = format!("{}-installation-prefix", qemu_binary);

    if let Some(parent) = Path::new(&wrapper_script_path).parent() {
        fs::create_dir_all(parent)?;
    }

    // Unconditionally, or an upgrade keeps the -L an older kata-deploy guessed.
    let script_content = format!(
        r#"#!/usr/bin/env bash

exec {} "$@" -L {}
"#,
        qemu_binary, qemu_data_dir
    );

    fs::write(&wrapper_script_path, &script_content)?;
    let mut perms = fs::metadata(&wrapper_script_path)?.permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&wrapper_script_path, perms)?;

    log::debug!("Wrote QEMU wrapper script: {}", wrapper_script_path);

    Ok(wrapper_script_path)
}

/// `None` outside the prefix: not ours, so it does not move.
fn reprefix_installed_path(path: &str, dest_dir: &str) -> Option<String> {
    let relative = path.strip_prefix(DEFAULT_KATA_INSTALL_DIR)?;
    if !relative.is_empty() && !relative.starts_with('/') {
        return None;
    }

    Some(format!("{dest_dir}{relative}"))
}

/// Arrays are re-emitted whole, since the drop-in merge replaces them.
fn reprefixed_value(value: &Value, dest_dir: &str) -> Option<Value> {
    match value {
        Value::String(path) => reprefix_installed_path(path.value(), dest_dir).map(Value::from),
        Value::Array(paths) => {
            let mut reprefixed = Array::new();
            let mut relocated = false;
            for path in paths.iter() {
                let path = path.as_str()?;
                match reprefix_installed_path(path, dest_dir) {
                    Some(path) => {
                        reprefixed.push(path);
                        relocated = true;
                    }
                    None => reprefixed.push(path),
                }
            }
            relocated.then_some(Value::Array(reprefixed))
        }
        _ => None,
    }
}

fn reprefixed_table(table: &Table, dest_dir: &str) -> Table {
    let mut reprefixed = Table::new();
    // Implicit: no header for a table left with only sub-tables.
    reprefixed.set_implicit(true);

    for (key, item) in table.iter() {
        if let Some(item) = reprefixed_item(item, dest_dir) {
            reprefixed.insert(key, item);
        }
    }

    reprefixed
}

/// Mutated in place: a key left out would be lost in the merge.
fn reprefix_table_in_place(table: &mut Table, dest_dir: &str) -> bool {
    let mut relocated = false;

    for (_, item) in table.iter_mut() {
        match item {
            Item::Value(item_value) => {
                if let Some(reprefixed) = reprefixed_value(item_value, dest_dir) {
                    *item_value = reprefixed;
                    relocated = true;
                }
            }
            Item::Table(sub_table) => {
                relocated |= reprefix_table_in_place(sub_table, dest_dir);
            }
            Item::ArrayOfTables(sub_tables) => {
                for sub_table in sub_tables.iter_mut() {
                    relocated |= reprefix_table_in_place(sub_table, dest_dir);
                }
            }
            _ => {}
        }
    }

    relocated
}

fn reprefixed_item(item: &Item, dest_dir: &str) -> Option<Item> {
    match item {
        Item::Value(value) => reprefixed_value(value, dest_dir).map(Item::Value),
        Item::Table(table) => {
            let reprefixed = reprefixed_table(table, dest_dir);
            (!reprefixed.is_empty()).then_some(Item::Table(reprefixed))
        }
        Item::ArrayOfTables(tables) => {
            let mut reprefixed = tables.clone();
            let relocated = reprefixed.iter_mut().fold(false, |moved, table| {
                moved | reprefix_table_in_place(table, dest_dir)
            });

            relocated.then_some(Item::ArrayOfTables(reprefixed))
        }
        _ => None,
    }
}

/// `None` for a QEMU from outside the installation: it finds its own data dir.
fn relocated_qemu_binary(
    drop_in: &DocumentMut,
    shim: &str,
    hypervisor_name: &str,
) -> Option<String> {
    if !is_qemu_shim(shim) {
        return None;
    }

    drop_in
        .get("hypervisor")?
        .get(hypervisor_name)?
        .get("path")?
        .as_str()
        .map(str::to_string)
}

/// Re-prefixes what the base config sets, rather than guessing paths.
fn generate_installation_prefix_drop_in(config: &Config, shim: &str) -> Result<String> {
    let hypervisor_name = get_hypervisor_name(shim)?;
    let base_config = base_config_file(config, shim);
    let base_config_path = Path::new(&base_config);

    if !base_config_path.exists() {
        warn!(
            "{}: base config {} is missing; no installation prefix drop-in will be generated",
            shim, base_config
        );
        return Ok(String::new());
    }

    let base = fs::read_to_string(base_config_path)
        .with_context(|| format!("Failed to read base config: {base_config}"))?
        .parse::<DocumentMut>()
        .with_context(|| format!("Failed to parse base config as TOML: {base_config}"))?;

    let mut drop_in = DocumentMut::new();
    *drop_in.as_table_mut() = reprefixed_table(base.as_table(), &config.dest_dir);

    if let Some(qemu_binary) = relocated_qemu_binary(&drop_in, shim, hypervisor_name) {
        match qemu_data_dir(&qemu_binary, &config.dest_dir) {
            Some(data_dir) => {
                let wrapper = create_qemu_wrapper_script(&qemu_binary, &data_dir)?;
                drop_in["hypervisor"][hypervisor_name]["path"] = value(wrapper);
            }
            None => warn!(
                "{}: cannot tell which data directory {} belongs to, so it is run unwrapped \
                 and may fail to find its firmware",
                shim, qemu_binary
            ),
        }
    }

    if drop_in.as_table().is_empty() {
        return Ok(String::new());
    }

    let mut content = String::new();
    content.push_str("# Installation prefix adjustments\n");
    content.push_str("# Generated by kata-deploy\n");
    content.push_str("#\n");
    content.push_str(&format!(
        "# The paths the base configuration sets under {}, moved to {}.\n\n",
        DEFAULT_KATA_INSTALL_DIR, config.dest_dir
    ));
    content.push_str(&drop_in.to_string());

    Ok(content)
}

fn generate_kubelet_root_drop_in(
    config: &Config,
    shim: &str,
    distribution: Option<&str>,
) -> Result<String> {
    let Some(kubelet_root_dir) = kubelet_root_dir_for(distribution) else {
        return Ok(String::new());
    };

    let mut settings = Vec::new();

    // runtime-rs matches those volumes by path shape
    // (kata_types::k8s::is_special_dir) rather than against the kubelet root, so
    // it has no such setting. It does read the socket below.
    if !utils::is_rust_shim(shim) {
        settings.push(format!(r#"kubelet_root_dir = "{kubelet_root_dir}""#));
    }

    let base_sock = read_base_pod_resource_api_sock(config, shim)?;
    if let Some(sock) = relocate_under_kubelet_root(&base_sock, kubelet_root_dir) {
        settings.push(format!(r#"pod_resource_api_sock = "{sock}""#));
    }

    if settings.is_empty() {
        return Ok(String::new());
    }

    Ok(format!(
        "# Kubelet root directory\n# Generated by kata-deploy\n\n[runtime]\n{}\n",
        settings.join("\n")
    ))
}

/// Only paths the build measured from the default root move: empty is how a
/// feature is left switched off, and any other prefix is somebody's own choice.
fn relocate_under_kubelet_root(path: &str, kubelet_root_dir: &str) -> Option<String> {
    let relative = path.strip_prefix(&format!("{DEFAULT_KUBELET_ROOT_DIR}/"))?;

    Some(format!("{kubelet_root_dir}/{relative}"))
}

fn read_base_pod_resource_api_sock(config: &Config, shim: &str) -> Result<String> {
    let original_config_dir =
        utils::get_kata_containers_original_config_path(shim, &config.dest_dir);
    let original_config_file = format!("{original_config_dir}/configuration-{shim}.toml");
    let config_path = Path::new(&original_config_file);

    if !config_path.exists() {
        return Ok(String::new());
    }

    let sock = toml_utils::get_toml_value(config_path, "runtime.pod_resource_api_sock")
        .unwrap_or_default();

    Ok(sock.trim_matches('"').to_string())
}

/// Generate drop-in content for debug configuration.
/// Enables debug settings for the hypervisor, runtime, and agent.
/// Note: kernel_params for debug are handled separately in generate_kernel_params_drop_in
fn generate_debug_drop_in(shim: &str) -> Result<String> {
    let hypervisor_name = get_hypervisor_name(shim)?;

    let content = format!(
        r#"# Debug configuration
# Generated by kata-deploy

[hypervisor.{}]
enable_debug = true

[runtime]
enable_debug = true

[agent.kata]
debug_console_enabled = true
enable_debug = true
"#,
        hypervisor_name
    );

    Ok(content)
}

fn generate_rootless_drop_in(shim: &str) -> Result<String> {
    let hypervisor_name = get_hypervisor_name(shim)?;

    Ok(format!(
        r#"# Rootless VMM configuration
# Generated by kata-deploy

[hypervisor.{hypervisor_name}]
rootless = true
"#
    ))
}

/// Read the devkit extension's dm-verity params from its root-hash file. Absent
/// (e.g. s390x, built without a measured rootfs) means `None` and the image is
/// mounted unverified.
fn devkit_verity_params(dest_dir: &str) -> Option<String> {
    let root_hash_file = format!(
        "{}/share/kata-containers/root_hash_devkit-extension.txt",
        dest_dir
    );
    match fs::read_to_string(&root_hash_file) {
        Ok(content) => content
            .lines()
            .map(str::trim)
            .find(|l| !l.is_empty())
            .map(|l| l.to_string()),
        Err(_) => {
            warn!(
                "devkit: {} not found; mounting the devkit extension without dm-verity",
                root_hash_file
            );
            None
        }
    }
}

/// A `guest_extension_images` entry read from a runtime's base config or
/// drop-in.
struct GuestExtension {
    name: String,
    path: String,
    verity_params: Option<String>,
    /// Whether the path comes from the shipped base config, and so follows
    /// the installation prefix. Paths a user drop-in sets are kept as is.
    relocate: bool,
}

/// Read the base config's existing `guest_extension_images`, in order, so the
/// drop-in can re-emit them ahead of devkit (the merge replaces the array, so
/// anything omitted is lost). Any pre-existing `devkit` entry is skipped, since
/// the drop-in always appends its own.
fn read_guest_extension_images(
    config_file: &Path,
    hypervisor_name: &str,
) -> Result<Vec<GuestExtension>> {
    Ok(guest_extension_images_in(config_file, hypervisor_name)?.unwrap_or_default())
}

/// Like [`read_guest_extension_images`], but `None` when the file does not set
/// `guest_extension_images` at all, as opposed to setting it to an empty array.
fn guest_extension_images_in(
    config_file: &Path,
    hypervisor_name: &str,
) -> Result<Option<Vec<GuestExtension>>> {
    let content = fs::read_to_string(config_file)
        .with_context(|| format!("Failed to read config for devkit extension: {config_file:?}"))?;
    let doc = content
        .parse::<DocumentMut>()
        .with_context(|| format!("Failed to parse config as TOML: {config_file:?}"))?;

    let Some(images) = doc
        .get("hypervisor")
        .and_then(|h| h.get(hypervisor_name))
        .and_then(|hv| hv.get("guest_extension_images"))
    else {
        return Ok(None);
    };

    // Either [[...]] tables or an inline array of tables.
    let entries: Vec<&dyn TableLike> = if let Some(tables) = images.as_array_of_tables() {
        tables.iter().map(|t| t as &dyn TableLike).collect()
    } else if let Some(array) = images.as_array() {
        array
            .iter()
            .filter_map(|v| v.as_inline_table())
            .map(|t| t as &dyn TableLike)
            .collect()
    } else {
        Vec::new()
    };

    let mut out = Vec::new();
    for t in entries {
        let Some(name) = t.get("name").and_then(|i| i.as_str()) else {
            continue;
        };
        // The runtimes take a missing path as empty: the extension is still
        // named on the kernel command line, just with no disk attached.
        let path = match t.get("path") {
            None => "",
            Some(path) => match path.as_str() {
                Some(path) => path,
                None => continue,
            },
        };
        if name == "devkit" {
            continue;
        }
        out.push(GuestExtension {
            name: name.to_string(),
            path: path.to_string(),
            verity_params: t
                .get("verity_params")
                .and_then(|i| i.as_str())
                .map(str::to_string),
            relocate: true,
        });
    }
    Ok(Some(out))
}

fn push_guest_extension(
    images: &mut ArrayOfTables,
    name: &str,
    path: &str,
    verity_params: Option<&str>,
) {
    let mut entry = Table::new();
    entry["name"] = value(name);
    if !path.is_empty() {
        entry["path"] = value(path);
    }
    if let Some(vp) = verity_params {
        entry["verity_params"] = value(vp);
    }
    images.push(entry);
}

/// Generate the devkit drop-in (60-devkit.toml): enable the agent debug console
/// plus the full guest_extension_images array (base extensions in order, devkit
/// last). The agent picks the devkit shell up on its own once the extension is
/// mounted. The base config is left untouched so the shipped configuration.toml
/// stays clean for users.
fn generate_devkit_drop_in(
    hypervisor_name: &str,
    existing: &[GuestExtension],
    image_path: &str,
    verity_params: Option<&str>,
    dest_dir: &str,
) -> String {
    let mut doc = DocumentMut::new();

    // [agent.kata] scalars. The intermediate `agent` table is implicit so only
    // the `[agent.kata]` header is emitted, not an empty `[agent]`.
    let mut agent_kata = Table::new();
    agent_kata["debug_console_enabled"] = value(true);
    let mut agent = Table::new();
    agent.set_implicit(true);
    agent.insert("kata", Item::Table(agent_kata));
    doc.insert("agent", Item::Table(agent));

    // [[hypervisor.<hv>.guest_extension_images]]: base extensions first, devkit
    // last. Built as explicit (non-inline) tables so the array of tables renders
    // as headers; the intermediate `hypervisor` table is implicit.
    let mut images = ArrayOfTables::new();
    for ext in existing {
        // This drop-in sorts last, so a path left at /opt/kata wins.
        let path = ext
            .relocate
            .then(|| reprefix_installed_path(&ext.path, dest_dir))
            .flatten()
            .unwrap_or_else(|| ext.path.clone());
        push_guest_extension(&mut images, &ext.name, &path, ext.verity_params.as_deref());
    }
    push_guest_extension(&mut images, "devkit", image_path, verity_params);
    let mut hv = Table::new();
    hv.insert("guest_extension_images", Item::ArrayOfTables(images));
    let mut hypervisor = Table::new();
    hypervisor.set_implicit(true);
    hypervisor.insert(hypervisor_name, Item::Table(hv));
    doc.insert("hypervisor", Item::Table(hypervisor));

    let mut content = String::new();
    content.push_str("# Devkit debug extension\n");
    content.push_str("# Generated by kata-deploy\n");
    content.push_str("#\n");
    content.push_str("# Points the agent debug console at the shell shipped by the devkit\n");
    content.push_str("# extension, and cold-plugs the extension image as the last\n");
    content.push_str("# guest_extension_images entry (any extensions the base config already\n");
    content
        .push_str("# ships are re-listed here first, since drop-in merging replaces arrays).\n\n");
    content.push_str(&doc.to_string());
    content
}

/// Get proxy value for a specific shim from config.
/// Handles both per-shim format ("qemu-tdx=http://proxy:8080;qemu-snp=http://proxy2:8080")
/// and global format ("http://proxy:8080").
fn get_proxy_value_for_shim(proxy_var: &Option<String>, shim: &str) -> Option<String> {
    match proxy_var {
        Some(proxy) if !proxy.is_empty() && proxy.contains('=') => {
            // Per-shim format: "qemu-tdx=http://proxy:8080;qemu-snp=http://proxy2:8080"
            proxy.split(';').find_map(|m| {
                let parts: Vec<&str> = m.splitn(2, '=').collect();
                if parts.len() == 2 && parts[0] == shim {
                    Some(parts[1].to_string())
                } else {
                    None
                }
            })
        }
        Some(proxy) if !proxy.is_empty() => Some(proxy.clone()),
        _ => None,
    }
}

/// The shim's installed configuration, the one config.d is layered on top of.
fn base_config_file(config: &Config, shim: &str) -> String {
    let original_config_dir =
        utils::get_kata_containers_original_config_path(shim, &config.dest_dir);

    format!("{}/configuration-{}.toml", original_config_dir, shim)
}

/// Read base kernel_params from the original configuration file.
fn read_base_kernel_params(config: &Config, shim: &str) -> Result<String> {
    let hypervisor_name = get_hypervisor_name(shim)?;
    let original_config_file = base_config_file(config, shim);
    let config_path = Path::new(&original_config_file);

    if !config_path.exists() {
        // If original config doesn't exist, return empty - this might happen in tests
        return Ok(String::new());
    }

    let kernel_params_path = format!("hypervisor.{}.kernel_params", hypervisor_name);
    let base_params =
        toml_utils::get_toml_value(config_path, &kernel_params_path).unwrap_or_default();

    // Remove surrounding quotes if present
    Ok(base_params.trim_matches('"').to_string())
}

/// Generate drop-in content for all kernel_params modifications.
/// This reads the base kernel_params from the original config and combines
/// with proxy settings, debug settings, and any other kernel_params.
/// Using a single drop-in file avoids the TOML merge replacing behavior.
fn generate_kernel_params_drop_in(
    config: &Config,
    shim: &str,
    include_debug_params: bool,
) -> Result<String> {
    let mut additional_params = Vec::new();

    // Add proxy settings
    if let Some(proxy) = get_proxy_value_for_shim(&config.agent_https_proxy, shim) {
        additional_params.push(format!("agent.https_proxy={}", proxy));
    }
    if let Some(no_proxy) = get_proxy_value_for_shim(&config.agent_no_proxy, shim) {
        additional_params.push(format!("agent.no_proxy={}", no_proxy));
    }

    // NVRC keeps nv-hostengine and dcgm-exporter switched off until the guest is
    // asked for them, and the request travels on the kernel command line.
    if config.nvrc_enable_dcgm.iter().any(|s| s == shim) {
        additional_params.push("nvrc.dcgm=on".to_string());
    }

    // Guest debug kernel cmdline params (debug variant runtimes only)
    if include_debug_params {
        additional_params.push("agent.log=debug".to_string());
        additional_params.push("initcall_debug".to_string());
    }

    // If no additional params to set, return empty (base params are in original config)
    if additional_params.is_empty() {
        return Ok(String::new());
    }

    // Read base kernel_params from original config
    let base_params = read_base_kernel_params(config, shim)?;

    // Combine base params with additional params
    let combined_params = if base_params.is_empty() {
        additional_params.join(" ")
    } else {
        format!("{} {}", base_params, additional_params.join(" "))
    };

    let hypervisor_name = get_hypervisor_name(shim)?;

    let content = format!(
        r#"# Kernel parameters
# Generated by kata-deploy
# This file combines base kernel_params with additional settings

[hypervisor.{}]
kernel_params = "{}"
"#,
        hypervisor_name, combined_params
    );

    Ok(content)
}

async fn configure_hypervisor_annotations(
    config: &Config,
    shim: &str,
    config_file: &Path,
) -> Result<()> {
    if config.allowed_hypervisor_annotations_for_arch.is_empty() {
        return Ok(());
    }

    let mut shim_specific_annotations = Vec::new();
    let mut global_annotations = Vec::new();

    for m in &config.allowed_hypervisor_annotations_for_arch {
        if m.contains(':') {
            // Shim-specific: "qemu:foo,bar"
            let parts: Vec<&str> = m.splitn(2, ':').collect();
            if parts.len() == 2 && parts[0] == shim {
                shim_specific_annotations.extend(parts[1].split(','));
            }
        } else {
            // Global: "foo bar"
            global_annotations.extend(m.split_whitespace());
        }
    }

    let mut all_annotations = global_annotations;
    all_annotations.extend(shim_specific_annotations);

    if all_annotations.is_empty() {
        return Ok(());
    }

    let hypervisor_name = get_hypervisor_name(shim)?;
    let enable_annotations_path = format!("hypervisor.{hypervisor_name}.enable_annotations");

    let existing = toml_utils::get_toml_array(config_file, &enable_annotations_path)
        .unwrap_or_else(|_| Vec::new());

    let mut combined: Vec<String> = existing.clone();

    combined.extend(all_annotations.iter().map(|s| s.trim().to_string()));

    combined.sort();
    combined.dedup();

    log::debug!(
        "Updating {} in {}: old={:?} new={:?}",
        enable_annotations_path,
        config_file.display(),
        existing,
        combined
    );

    toml_utils::set_toml_array(config_file, &enable_annotations_path, &combined)?;

    Ok(())
}

async fn configure_experimental_force_guest_pull(config_file: &Path) -> Result<()> {
    set_toml_bool_to_true(config_file, "runtime.experimental_force_guest_pull")
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use rstest::rstest;

    #[rstest]
    #[case("qemu", "qemu")]
    #[case("qemu-tdx", "qemu")]
    #[case("qemu-snp", "qemu")]
    #[case("qemu-se", "qemu")]
    #[case("qemu-coco-dev", "qemu")]
    #[case("qemu-nvidia-cpu", "qemu")]
    #[case("qemu-nvidia-cpu-runtime-rs", "qemu")]
    #[case("qemu-nvidia-gpu", "qemu")]
    #[case("qemu-nvidia-gpu-runtime-rs", "qemu")]
    #[case("qemu-nvidia-gpu-snp", "qemu")]
    #[case("qemu-nvidia-gpu-snp-runtime-rs", "qemu")]
    #[case("qemu-nvidia-gpu-tdx", "qemu")]
    #[case("qemu-nvidia-gpu-tdx-runtime-rs", "qemu")]
    #[case("qemu-runtime-rs", "qemu")]
    #[case("qemu-coco-dev-runtime-rs", "qemu")]
    #[case("qemu-se-runtime-rs", "qemu")]
    #[case("qemu-snp-runtime-rs", "qemu")]
    #[case("qemu-tdx-runtime-rs", "qemu")]
    fn test_get_hypervisor_name_qemu_variants(#[case] shim: &str, #[case] expected: &str) {
        assert_eq!(get_hypervisor_name(shim).unwrap(), expected);
    }

    #[rstest]
    #[case("clh", "clh")]
    #[case("clh-runtime-rs", "clh")]
    #[case("dragonball", "dragonball")]
    #[case("fc", "firecracker")]
    #[case("firecracker", "firecracker")]
    #[case("openvmm-azure-runtime-rs", "openvmm")]
    #[case("remote", "remote")]
    fn test_get_hypervisor_name_other_hypervisors(#[case] shim: &str, #[case] expected: &str) {
        assert_eq!(get_hypervisor_name(shim).unwrap(), expected);
    }

    #[rstest]
    #[case("", "kata-qemu")]
    #[case("-no-shared-fs", "kata-qemu-no-shared-fs")]
    #[case("-snp-experimental", "kata-qemu-snp-experimental")]
    #[case("-tdx-experimental", "kata-qemu-tdx-experimental")]
    fn test_qemu_data_dir_follows_the_flavour(
        #[case] flavour_suffix: &str,
        #[case] expected_share_dir: &str,
    ) {
        let qemu_binary = format!(
            "/opt/kata-coco/bin/{}{}",
            qemu_system_binary_for(current_arch()),
            flavour_suffix
        );

        assert_eq!(
            qemu_data_dir(&qemu_binary, "/opt/kata-coco").unwrap(),
            format!("/opt/kata-coco/share/{}/qemu/", expected_share_dir)
        );
    }

    #[test]
    fn test_qemu_data_dir_unknown_binary() {
        assert!(qemu_data_dir("/usr/bin/some-other-vmm", "/opt/kata-coco").is_none());
    }

    #[rstest]
    #[case(
        "/opt/kata/share/kata-containers/vmlinuz.container",
        Some("/prefix/opt/kata/share/kata-containers/vmlinuz.container")
    )]
    #[case("/opt/kata", Some("/prefix/opt/kata"))]
    // Host-provided artifact.
    #[case("/usr/share/cloud-hypervisor/vmlinux.bin", None)]
    // Another multi-install, not ours.
    #[case("/opt/kata-other/bin/qemu-system-x86_64", None)]
    #[case("", None)]
    fn test_reprefix_installed_path(#[case] path: &str, #[case] expected: Option<&str>) {
        assert_eq!(
            reprefix_installed_path(path, "/prefix/opt/kata").as_deref(),
            expected
        );
    }

    #[rstest]
    #[case("x86_64", "qemu-system-x86_64")]
    #[case("aarch64", "qemu-system-aarch64")]
    #[case("s390x", "qemu-system-s390x")]
    #[case("ppc64le", "qemu-system-ppc64")]
    fn test_qemu_system_binary_for(#[case] arch: &str, #[case] expected: &str) {
        assert_eq!(qemu_system_binary_for(arch), expected);
    }

    #[rstest]
    #[case("")]
    #[case("unknown-shim")]
    #[case("custom")]
    fn test_get_hypervisor_name_unknown(#[case] shim: &str) {
        let result = get_hypervisor_name(shim);
        assert!(result.is_err(), "Unknown shim should return an error");
        let err_msg = result.unwrap_err().to_string();
        assert!(
            err_msg.contains(&format!("Unknown shim '{}'", shim)),
            "Error message should mention the unknown shim"
        );
        assert!(
            err_msg.contains("Valid shims are:"),
            "Error message should list valid shims"
        );
    }

    const DEVKIT_IMG: &str = "/opt/kata/share/kata-containers/kata-containers-devkit-extension.img";

    /// Parse a generated drop-in and return the ordered `name` values of its
    /// guest_extension_images array under the given hypervisor.
    fn drop_in_extension_names(content: &str, hypervisor_name: &str) -> Vec<String> {
        let doc = content.parse::<DocumentMut>().unwrap();
        doc["hypervisor"][hypervisor_name]["guest_extension_images"]
            .as_array_of_tables()
            .unwrap()
            .iter()
            .map(|t| t["name"].as_str().unwrap().to_string())
            .collect()
    }

    #[test]
    fn test_generate_devkit_drop_in_scalars() {
        // The drop-in enables the agent debug console; which shell it execs is
        // the agent's own decision once the extension is mounted.
        let content =
            generate_devkit_drop_in("qemu", &[], DEVKIT_IMG, None, DEFAULT_KATA_INSTALL_DIR);

        assert!(content.contains("[agent.kata]"));
        assert!(content.contains("debug_console_enabled = true"));
        assert!(!content.contains("debug_console_shell"));
    }

    #[test]
    fn test_generate_devkit_drop_in_only_devkit_when_base_empty() {
        // A base config with no extensions yields an array with devkit only.
        let content =
            generate_devkit_drop_in("qemu", &[], DEVKIT_IMG, None, DEFAULT_KATA_INSTALL_DIR);

        assert_eq!(drop_in_extension_names(&content, "qemu"), vec!["devkit"]);
        assert!(content.contains(&format!("path = \"{DEVKIT_IMG}\"")));
        // No root hash provided -> no verity params emitted (raw mount).
        assert!(!content.contains("verity_params"));
    }

    #[test]
    fn test_generate_devkit_drop_in_reemits_existing_then_devkit() {
        // A base config that already ships an extension (e.g. coco) must have it
        // re-listed first, with devkit strictly after it, so the array-replacing
        // drop-in merge does not drop it.
        let existing = vec![GuestExtension {
            name: "coco".to_string(),
            path: "/opt/kata/share/kata-containers/coco.img".to_string(),
            verity_params: Some("root_hash=abc".to_string()),
            relocate: true,
        }];
        let content = generate_devkit_drop_in(
            "qemu",
            &existing,
            DEVKIT_IMG,
            Some("root_hash=def"),
            DEFAULT_KATA_INSTALL_DIR,
        );

        assert_eq!(
            drop_in_extension_names(&content, "qemu"),
            vec!["coco", "devkit"]
        );
        // The pre-existing coco entry (path + verity) is re-emitted verbatim.
        assert!(content.contains("name = \"coco\""));
        assert!(content.contains("path = \"/opt/kata/share/kata-containers/coco.img\""));
        assert!(content.contains("root_hash=abc"));
        // devkit is present with its own image path and verity params.
        assert!(content.contains(&format!("path = \"{DEVKIT_IMG}\"")));
        assert!(content.contains("root_hash=def"));
    }

    #[test]
    fn test_read_guest_extension_images_skips_devkit_and_keeps_order() {
        // Base config carries two extensions plus a stray devkit; the reader keeps
        // the real ones in order and drops any pre-existing devkit entry.
        let tmp = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(
            tmp.path(),
            "[hypervisor.qemu]\npath = \"/usr/bin/qemu\"\n\n\
             [[hypervisor.qemu.guest_extension_images]]\n\
             name = \"coco\"\npath = \"/opt/kata/share/kata-containers/coco.img\"\n\
             verity_params = \"root_hash=abc\"\n\n\
             [[hypervisor.qemu.guest_extension_images]]\n\
             name = \"gpu\"\npath = \"/opt/kata/share/kata-containers/gpu.img\"\n\n\
             [[hypervisor.qemu.guest_extension_images]]\n\
             name = \"devkit\"\npath = \"/stale/devkit.img\"\n",
        )
        .unwrap();

        let existing = read_guest_extension_images(tmp.path(), "qemu").unwrap();
        let names: Vec<_> = existing.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, vec!["coco", "gpu"]);
        assert_eq!(existing[0].verity_params.as_deref(), Some("root_hash=abc"));
        assert_eq!(existing[1].verity_params, None);
    }

    #[test]
    fn test_devkit_extensions_follow_a_user_drop_in_that_sets_them() {
        let dir = tempfile::tempdir().unwrap();
        let drop_in = dir.path().join("dropin.toml");
        fs::write(
            &drop_in,
            "[[hypervisor.qemu.guest_extension_images]]\n\
             name = \"mine\"\npath = \"/opt/kata/share/kata-containers/mine.img\"\n",
        )
        .unwrap();
        let existing = guest_extension_images_in(&drop_in, "qemu")
            .unwrap()
            .unwrap();
        // The devkit drop-in loads after the user drop-in, and keeps the user's
        // extensions ahead of devkit.
        assert!(DEVKIT_DROP_IN > "50-overrides.toml");
        let content = generate_devkit_drop_in(
            "qemu",
            &existing,
            DEVKIT_IMG,
            None,
            DEFAULT_KATA_INSTALL_DIR,
        );
        assert_eq!(
            drop_in_extension_names(&content, "qemu"),
            vec!["mine", "devkit"]
        );

        // The inline form is read too, and user paths are kept even under an
        // installation prefix.
        fs::write(
            &drop_in,
            "[hypervisor.qemu]\nguest_extension_images = \
             [{ name = \"mine\", path = \"/opt/kata/share/kata-containers/mine.img\" }]\n",
        )
        .unwrap();
        let mut existing = guest_extension_images_in(&drop_in, "qemu")
            .unwrap()
            .unwrap();
        assert_eq!(existing.len(), 1);
        existing[0].relocate = false;
        let content = generate_devkit_drop_in("qemu", &existing, DEVKIT_IMG, None, "/opt/kata-dev");
        assert!(content.contains("path = \"/opt/kata/share/kata-containers/mine.img\""));

        // An entry may omit its path, and keeps omitting it.
        fs::write(
            &drop_in,
            "[hypervisor.qemu]\nguest_extension_images = [{ name = \"mine\" }]\n",
        )
        .unwrap();
        let existing = guest_extension_images_in(&drop_in, "qemu")
            .unwrap()
            .unwrap();
        let content = generate_devkit_drop_in("qemu", &existing, DEVKIT_IMG, None, "/opt/kata-dev");
        assert_eq!(
            drop_in_extension_names(&content, "qemu"),
            vec!["mine", "devkit"]
        );
        assert_eq!(content.matches("path = ").count(), 1);

        // A drop-in that leaves the array alone defers to the base config, and one
        // that empties it is honored.
        fs::write(&drop_in, "[hypervisor.qemu]\ndefault_memory = 4096\n").unwrap();
        assert!(guest_extension_images_in(&drop_in, "qemu")
            .unwrap()
            .is_none());
        fs::write(&drop_in, "[hypervisor.qemu]\nguest_extension_images = []\n").unwrap();
        assert!(guest_extension_images_in(&drop_in, "qemu")
            .unwrap()
            .is_some_and(|images| images.is_empty()));
    }

    #[test]
    fn test_read_guest_extension_images_none_when_absent() {
        // A base config with no extension array yields an empty list.
        let tmp = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(tmp.path(), "[hypervisor.qemu]\npath = \"/usr/bin/qemu\"\n").unwrap();

        assert!(read_guest_extension_images(tmp.path(), "qemu")
            .unwrap()
            .is_empty());
    }

    /// Lay down a fake devkit handler directory and the extension image + root
    /// hash, mimicking what a devkit-enabled install leaves on the node.
    fn seed_devkit_layout(custom_runtimes_dir: &Path, share_dir: &Path, handlers: &[&str]) {
        for handler in handlers {
            let d = custom_runtimes_dir.join(handler).join("config.d");
            fs::create_dir_all(&d).unwrap();
            fs::write(d.join(DEVKIT_DROP_IN), "[agent.kata]\n").unwrap();
        }
        fs::create_dir_all(share_dir).unwrap();
        fs::write(
            share_dir.join("kata-containers-devkit-extension.img"),
            "img",
        )
        .unwrap();
        fs::write(
            share_dir.join("root_hash_devkit-extension.txt"),
            "root_hash=x",
        )
        .unwrap();
    }

    #[test]
    fn test_reconcile_devkit_disabled_removes_everything() {
        let tmp = tempfile::tempdir().unwrap();
        let custom = tmp.path().join("custom-runtimes");
        let share = tmp.path().join("share/kata-containers");
        seed_devkit_layout(&custom, &share, &["kata-qemu-devkit", "kata-fc-devkit"]);

        // devkit disabled -> no known devkit handlers, image should go too.
        reconcile_devkit_artifacts_in(&HashSet::new(), None, &custom, &share, false).unwrap();

        assert!(!custom.join("kata-qemu-devkit").exists());
        assert!(!custom.join("kata-fc-devkit").exists());
        // Emptied custom-runtimes dir is dropped.
        assert!(!custom.exists());
        assert!(!share.join("kata-containers-devkit-extension.img").exists());
        assert!(!share.join("root_hash_devkit-extension.txt").exists());
    }

    #[test]
    fn test_reconcile_devkit_keeps_active_and_protects_user_runtimes() {
        let tmp = tempfile::tempdir().unwrap();
        let custom = tmp.path().join("custom-runtimes");
        let share = tmp.path().join("share/kata-containers");
        // kata-qemu-devkit is still active; kata-fc-devkit is stale.
        seed_devkit_layout(&custom, &share, &["kata-qemu-devkit", "kata-fc-devkit"]);
        // A user custom runtime that must never be touched.
        let user = custom.join("kata-mine");
        fs::create_dir_all(&user).unwrap();
        fs::write(user.join("marker"), "keep").unwrap();

        let known: HashSet<&str> = ["kata-qemu-devkit", "kata-mine"].into_iter().collect();
        // devkit still enabled -> image is preserved.
        reconcile_devkit_artifacts_in(&known, None, &custom, &share, true).unwrap();

        assert!(custom.join("kata-qemu-devkit").exists(), "active kept");
        assert!(!custom.join("kata-fc-devkit").exists(), "stale removed");
        assert!(user.join("marker").exists(), "user runtime untouched");
        assert!(
            share.join("kata-containers-devkit-extension.img").exists(),
            "image kept while devkit enabled"
        );
    }

    #[test]
    fn test_reconcile_devkit_cleans_the_handlers_a_multi_install_created() {
        let tmp = tempfile::tempdir().unwrap();
        let custom = tmp.path().join("custom-runtimes");
        let share = tmp.path().join("share/kata-containers");
        // What an install with MULTI_INSTALL_SUFFIX=dev left behind.
        seed_devkit_layout(&custom, &share, &["kata-qemu-dev-devkit"]);

        reconcile_devkit_artifacts_in(&HashSet::new(), Some("dev"), &custom, &share, false)
            .unwrap();

        assert!(
            !custom.join("kata-qemu-dev-devkit").exists(),
            "the suffixed handler is the one this install owns"
        );
    }

    #[test]
    fn test_reconcile_devkit_is_noop_without_leftovers() {
        let tmp = tempfile::tempdir().unwrap();
        let custom = tmp.path().join("custom-runtimes");
        let share = tmp.path().join("share/kata-containers");
        // Nothing seeded: reconcile must succeed and create nothing.
        reconcile_devkit_artifacts_in(&HashSet::new(), None, &custom, &share, false).unwrap();
        assert!(!custom.exists());
        assert!(!share.exists());
    }

    #[test]
    fn test_copy_artifacts_overwrites_existing_files() {
        use std::fs;
        use tempfile::TempDir;

        // Create source directory with a file
        let src_dir = TempDir::new().unwrap();
        let src_file = src_dir.path().join("test.txt");
        fs::write(&src_file, "new content").unwrap();

        // Create destination directory with an existing file
        let dst_dir = TempDir::new().unwrap();
        let dst_file = dst_dir.path().join("test.txt");
        fs::write(&dst_file, "old content").unwrap();

        // Verify old content before copy
        let old_content = fs::read_to_string(&dst_file).unwrap();
        assert_eq!(old_content, "old content");

        // Copy (should remove old file first, then copy new one)
        copy_artifacts(
            src_dir.path().to_str().unwrap(),
            dst_dir.path().to_str().unwrap(),
        )
        .unwrap();

        // Verify new content after copy
        let new_content = fs::read_to_string(&dst_file).unwrap();
        assert_eq!(new_content, "new content");

        // File should exist
        assert!(dst_file.exists());
    }

    #[test]
    fn test_copy_artifacts_preserves_structure() {
        use std::fs;
        use tempfile::TempDir;

        // Create source directory with nested structure
        let src_dir = TempDir::new().unwrap();
        let nested = src_dir.path().join("subdir");
        fs::create_dir(&nested).unwrap();
        fs::write(src_dir.path().join("file1.txt"), "content1").unwrap();
        fs::write(nested.join("file2.txt"), "content2").unwrap();

        // Copy to destination
        let dst_dir = TempDir::new().unwrap();
        copy_artifacts(
            src_dir.path().to_str().unwrap(),
            dst_dir.path().to_str().unwrap(),
        )
        .unwrap();

        // Verify structure
        assert!(dst_dir.path().join("file1.txt").exists());
        assert!(dst_dir.path().join("subdir").exists());
        assert!(dst_dir.path().join("subdir/file2.txt").exists());

        // Verify content
        let content1 = fs::read_to_string(dst_dir.path().join("file1.txt")).unwrap();
        let content2 = fs::read_to_string(dst_dir.path().join("subdir/file2.txt")).unwrap();
        assert_eq!(content1, "content1");
        assert_eq!(content2, "content2");
    }

    #[test]
    fn test_copy_artifacts_nonexistent_source() {
        let temp_dest = tempfile::tempdir().unwrap();
        let result = copy_artifacts("/nonexistent/source", temp_dest.path().to_str().unwrap());
        assert!(result.is_err());
    }

    #[test]
    fn test_copy_artifacts_preserves_symlinks() {
        let src_dir = tempfile::tempdir().unwrap();
        let dst_dir = tempfile::tempdir().unwrap();

        // Create a real file and a symlink pointing to it
        let real_file = src_dir.path().join("real-file.txt");
        fs::write(&real_file, "actual content").unwrap();
        let link_path = src_dir.path().join("link-to-real");
        std::os::unix::fs::symlink(&real_file, &link_path).unwrap();

        copy_artifacts(
            src_dir.path().to_str().unwrap(),
            dst_dir.path().to_str().unwrap(),
        )
        .unwrap();

        let dst_link = dst_dir.path().join("link-to-real");
        let dst_real = dst_dir.path().join("real-file.txt");
        assert!(dst_real.exists(), "real file should be copied");
        assert!(dst_link.is_symlink(), "destination should be a symlink");
        assert_eq!(
            fs::read_link(&dst_link).unwrap(),
            dst_real,
            "symlink should point to the real file in the same tree"
        );
        assert_eq!(
            fs::read_to_string(&dst_link).unwrap(),
            "actual content",
            "following the symlink should yield the real content"
        );
    }

    #[test]
    fn test_atomic_symlink_replace_creates_symlink() {
        let tmpdir = tempfile::tempdir().unwrap();

        // Create the original file and the target it will point to
        let target_dir = tmpdir.path().join("runtimes/qemu");
        fs::create_dir_all(&target_dir).unwrap();
        let target_file = target_dir.join("configuration-qemu.toml");
        fs::write(&target_file, "real config content").unwrap();

        let original = tmpdir.path().join("configuration-qemu.toml");
        fs::write(&original, "original content").unwrap();

        let symlink_target = "runtimes/qemu/configuration-qemu.toml";
        atomic_symlink_replace(original.to_str().unwrap(), symlink_target).unwrap();

        assert!(original.is_symlink(), "original should now be a symlink");
        assert_eq!(
            fs::read_link(&original).unwrap().to_str().unwrap(),
            symlink_target
        );
        assert_eq!(
            fs::read_to_string(&original).unwrap(),
            "real config content",
            "reading through the symlink should yield the target's content"
        );
    }

    #[test]
    fn test_atomic_symlink_replace_is_idempotent() {
        let tmpdir = tempfile::tempdir().unwrap();

        let target_dir = tmpdir.path().join("runtimes/qemu");
        fs::create_dir_all(&target_dir).unwrap();
        let target_file = target_dir.join("configuration-qemu.toml");
        fs::write(&target_file, "config content").unwrap();

        let original = tmpdir.path().join("configuration-qemu.toml");
        fs::write(&original, "original").unwrap();

        let symlink_target = "runtimes/qemu/configuration-qemu.toml";

        // First call
        atomic_symlink_replace(original.to_str().unwrap(), symlink_target).unwrap();
        assert!(original.is_symlink());

        // Second call (e.g. re-install) should succeed and still be a valid symlink
        atomic_symlink_replace(original.to_str().unwrap(), symlink_target).unwrap();
        assert!(original.is_symlink());
        assert_eq!(
            fs::read_link(&original).unwrap().to_str().unwrap(),
            symlink_target
        );
    }

    #[test]
    fn test_atomic_symlink_replace_cleans_stale_temp() {
        let tmpdir = tempfile::tempdir().unwrap();

        let original = tmpdir.path().join("configuration-qemu.toml");
        fs::write(&original, "original").unwrap();

        // Simulate a stale temp symlink from an interrupted previous run
        let stale_temp = tmpdir.path().join("configuration-qemu.toml.tmp-link");
        std::os::unix::fs::symlink("stale-target", &stale_temp).unwrap();
        assert!(stale_temp.is_symlink());

        let target_dir = tmpdir.path().join("runtimes/qemu");
        fs::create_dir_all(&target_dir).unwrap();
        fs::write(target_dir.join("configuration-qemu.toml"), "content").unwrap();

        let symlink_target = "runtimes/qemu/configuration-qemu.toml";
        atomic_symlink_replace(original.to_str().unwrap(), symlink_target).unwrap();

        assert!(original.is_symlink());
        assert_eq!(
            fs::read_link(&original).unwrap().to_str().unwrap(),
            symlink_target
        );
        // Temp file should not linger
        assert!(!stale_temp.exists() && !stale_temp.is_symlink());
    }

    #[test]
    fn test_setup_and_remove_runtime_directory_symlink() {
        let tmpdir = tempfile::tempdir().unwrap();

        // Simulate the directory layout that setup_runtime_directory expects
        // (after copy_artifacts has run), using a Go shim as example.
        let defaults_dir = tmpdir.path().join("share/defaults/kata-containers");
        fs::create_dir_all(&defaults_dir).unwrap();

        let config_filename = "configuration-qemu.toml";
        let original_config = defaults_dir.join(config_filename);
        fs::write(
            &original_config,
            "[hypervisor.qemu]\npath = \"/usr/bin/qemu\"",
        )
        .unwrap();

        // Create the runtime directory and copy the config (mimics setup_runtime_directory)
        let runtime_dir = defaults_dir.join("runtimes/qemu");
        let config_d_dir = runtime_dir.join("config.d");
        fs::create_dir_all(&config_d_dir).unwrap();

        let dest_config = runtime_dir.join(config_filename);
        fs::copy(&original_config, &dest_config).unwrap();

        // Atomically replace the original with a symlink
        let symlink_target = format!("runtimes/qemu/{}", config_filename);
        atomic_symlink_replace(original_config.to_str().unwrap(), &symlink_target).unwrap();

        // Verify: original is now a symlink
        assert!(original_config.is_symlink());
        assert_eq!(
            fs::read_link(&original_config).unwrap().to_str().unwrap(),
            symlink_target
        );

        // Verify: reading through the symlink yields the real file content
        assert_eq!(
            fs::read_to_string(&original_config).unwrap(),
            fs::read_to_string(&dest_config).unwrap()
        );

        // Verify: config.d is next to the real file (the resolved path)
        assert!(dest_config.parent().unwrap().join("config.d").is_dir());

        // Simulate remove_runtime_directory: remove symlink then runtime dir
        assert!(original_config.is_symlink());
        fs::remove_file(&original_config).unwrap();
        assert!(!original_config.exists() && !original_config.is_symlink());

        fs::remove_dir_all(&runtime_dir).unwrap();
        assert!(!runtime_dir.exists());
    }

    #[test]
    fn test_generate_debug_drop_in_contains_full_guest_debug_set() {
        let content = generate_debug_drop_in("qemu").unwrap();
        assert!(content.contains("[hypervisor.qemu]"));
        assert!(content.contains("enable_debug = true"));
        assert!(content.contains("[runtime]"));
        assert!(content.contains("[agent.kata]"));
        assert!(content.contains("debug_console_enabled = true"));
    }

    #[test]
    fn test_component_base_configs_include_custom_runtime_bases() {
        let mut config = test_config("qemu", "/tmp");
        config.custom_runtimes = vec![
            crate::config::CustomRuntime {
                handler: "kata-confidential".to_string(),
                base_config: "qemu-coco-dev".to_string(),
                drop_in_file: None,
                containerd_snapshotter: None,
                crio_pull_type: None,
                debug_variant: false,
                devkit: false,
            },
            crate::config::CustomRuntime {
                handler: "kata-qemu-debug".to_string(),
                base_config: "qemu".to_string(),
                drop_in_file: None,
                containerd_snapshotter: None,
                crio_pull_type: None,
                debug_variant: true,
                devkit: false,
            },
        ];

        assert_eq!(
            component_base_configs(&config),
            vec!["qemu", "qemu-coco-dev"]
        );
    }

    /// Shared with other modules' tests: Config has no Default, and one
    /// hand-built literal is enough to keep in step with its fields.
    pub(crate) fn test_config(shim: &str, dest_dir: &str) -> crate::config::Config {
        crate::config::Config {
            node_name: "test".to_string(),
            debug: true,
            shims_for_arch: vec![shim.to_string()],
            default_shim_for_arch: shim.to_string(),
            allowed_hypervisor_annotations_for_arch: vec![],
            snapshotter_handler_mapping_for_arch: None,
            agent_https_proxy: None,
            agent_no_proxy: None,
            nvrc_enable_dcgm: vec![],
            pull_type_mapping_for_arch: None,
            installation_prefix: None,
            multi_install_suffix: None,
            devkit_enabled: false,
            helm_post_delete_hook: false,
            experimental_setup_snapshotter: None,
            erofs_merge_mode: None,
            experimental_force_guest_pull_for_arch: vec![],
            dest_dir: dest_dir.to_string(),
            host_install_dir: dest_dir.to_string(),
            crio_drop_in_conf_dir: String::new(),
            crio_drop_in_conf_file: String::new(),
            crio_drop_in_conf_file_debug: String::new(),
            containerd_conf_file: String::new(),
            containerd_conf_file_backup: String::new(),
            containerd_drop_in_conf_file: String::new(),
            containerd_user_drop_in_source_file: None,
            daemonset_name: "kata-deploy".to_string(),
            custom_runtimes_enabled: false,
            custom_runtimes: vec![],
            erofs_snapshotter_mode: None,
            erofs_dmverity: false,
            rootless_shims_for_arch: Vec::new(),
            startup_taints: vec![],
            container_runtime_version: None,
            k8s_distribution: None,
            containerd_config_dir: None,
            containerd_extra_pod_annotations: vec![],
            containerd_shim_extra_pod_annotations_for_arch: vec![],
        }
    }

    /// No kernel params, so each test adds just the one it is about.
    fn kernel_params_config() -> crate::config::Config {
        test_config("qemu", DEFAULT_KATA_INSTALL_DIR)
    }

    #[test]
    fn test_generate_kernel_params_drop_in_guest_debug_only_when_requested() {
        let config = kernel_params_config();

        let without_debug = generate_kernel_params_drop_in(&config, "qemu", false).unwrap();
        assert!(without_debug.is_empty());

        let with_debug = generate_kernel_params_drop_in(&config, "qemu", true).unwrap();
        assert!(with_debug.contains("agent.log=debug"));
        assert!(with_debug.contains("initcall_debug"));
    }

    #[test]
    fn test_generate_kernel_params_drop_in_dcgm_only_for_listed_shims() {
        let mut config = kernel_params_config();
        config.shims_for_arch = vec![
            "qemu-nvidia-gpu".to_string(),
            "qemu-nvidia-gpu-tdx".to_string(),
        ];
        config.nvrc_enable_dcgm = vec!["qemu-nvidia-gpu".to_string()];

        let enabled = generate_kernel_params_drop_in(&config, "qemu-nvidia-gpu", false).unwrap();
        assert!(enabled.contains("nvrc.dcgm=on"));

        // A GPU shim left out of the set is a GPU shim without DCGM, and with
        // nothing else to say it writes no drop-in at all.
        let other = generate_kernel_params_drop_in(&config, "qemu-nvidia-gpu-tdx", false).unwrap();
        assert!(other.is_empty());
    }

    fn install_base_config(config: &crate::config::Config, shim: &str, content: &str) -> String {
        let base_config = base_config_file(config, shim);
        fs::create_dir_all(Path::new(&base_config).parent().unwrap()).unwrap();
        fs::write(&base_config, content).unwrap();
        base_config
    }

    /// The qemu-snp base config, trimmed to the paths that matter.
    fn confidential_base_config() -> String {
        format!(
            r#"[hypervisor.qemu]
path = "/opt/kata/bin/{qemu}-snp-experimental"
valid_hypervisor_paths = ["/opt/kata/bin/{qemu}-snp-experimental"]
kernel = "/opt/kata/share/kata-containers/vmlinuz.container"
image = "/opt/kata/share/kata-containers/kata-containers-confidential.img"
firmware = "/opt/kata/share/ovmf/AMDSEV.fd"
firmware_volume = ""
virtio_fs_daemon = "/opt/kata/libexec/virtiofsd"
shared_fs = "virtio-fs"
kernel_params = ""

[[hypervisor.qemu.guest_extension_images]]
name = "coco"
path = "/opt/kata/share/kata-containers/kata-containers-coco-extension.img"
verity_params = "roothash=abc"

[runtime]
enable_debug = false
"#,
            qemu = qemu_system_binary_for(current_arch())
        )
    }

    #[test]
    fn test_installation_prefix_drop_in_keeps_confidential_artifacts() {
        let tmpdir = tempfile::tempdir().unwrap();
        let dest_dir = tmpdir.path().to_str().unwrap();
        let config = test_config("qemu-snp", dest_dir);
        install_base_config(&config, "qemu-snp", &confidential_base_config());

        let content = generate_installation_prefix_drop_in(&config, "qemu-snp").unwrap();
        let drop_in = content.parse::<DocumentMut>().unwrap();
        let hypervisor = &drop_in["hypervisor"]["qemu"];

        assert_eq!(
            hypervisor["kernel"].as_str().unwrap(),
            format!("{dest_dir}/share/kata-containers/vmlinuz.container")
        );
        assert_eq!(
            hypervisor["image"].as_str().unwrap(),
            format!("{dest_dir}/share/kata-containers/kata-containers-confidential.img")
        );
        assert_eq!(
            hypervisor["firmware"].as_str().unwrap(),
            format!("{dest_dir}/share/ovmf/AMDSEV.fd")
        );

        // An image-only guest must not be given an initrd.
        assert!(hypervisor.get("initrd").is_none());
        assert!(hypervisor.get("firmware_volume").is_none());
    }

    #[test]
    fn test_installation_prefix_drop_in_wraps_the_qemu_flavour_the_shim_runs() {
        let tmpdir = tempfile::tempdir().unwrap();
        let dest_dir = tmpdir.path().to_str().unwrap();
        let config = test_config("qemu-snp", dest_dir);
        install_base_config(&config, "qemu-snp", &confidential_base_config());

        let content = generate_installation_prefix_drop_in(&config, "qemu-snp").unwrap();
        let drop_in = content.parse::<DocumentMut>().unwrap();

        let qemu_binary = format!(
            "{dest_dir}/bin/{}-snp-experimental",
            qemu_system_binary_for(current_arch())
        );
        let wrapper = format!("{qemu_binary}-installation-prefix");
        assert_eq!(
            drop_in["hypervisor"]["qemu"]["path"].as_str().unwrap(),
            wrapper
        );

        // Its own flavour's firmware, not the plain build's.
        let script = fs::read_to_string(&wrapper).unwrap();
        assert!(
            script.contains(&format!(
                "exec {qemu_binary} \"$@\" -L {dest_dir}/share/kata-qemu-snp-experimental/qemu/"
            )),
            "unexpected wrapper script: {script}"
        );
    }

    #[test]
    fn test_installation_prefix_drop_in_only_carries_installed_paths() {
        let tmpdir = tempfile::tempdir().unwrap();
        let dest_dir = tmpdir.path().to_str().unwrap();
        let config = test_config("qemu-snp", dest_dir);
        install_base_config(&config, "qemu-snp", &confidential_base_config());

        let content = generate_installation_prefix_drop_in(&config, "qemu-snp").unwrap();
        let drop_in = content.parse::<DocumentMut>().unwrap();
        let hypervisor = &drop_in["hypervisor"]["qemu"];

        assert_eq!(
            hypervisor["valid_hypervisor_paths"]
                .as_array()
                .unwrap()
                .iter()
                .map(|path| path.as_str().unwrap())
                .collect::<Vec<_>>(),
            vec![format!(
                "{dest_dir}/bin/{}-snp-experimental",
                qemu_system_binary_for(current_arch())
            )]
        );
        assert_eq!(
            hypervisor["virtio_fs_daemon"].as_str().unwrap(),
            format!("{dest_dir}/libexec/virtiofsd")
        );

        // The merge replaces the array, so neighbouring keys come along.
        let extensions = hypervisor["guest_extension_images"]
            .as_array_of_tables()
            .unwrap();
        assert_eq!(extensions.len(), 1);
        let extension = extensions.get(0).unwrap();
        assert_eq!(
            extension["path"].as_str().unwrap(),
            format!("{dest_dir}/share/kata-containers/kata-containers-coco-extension.img")
        );
        assert_eq!(extension["name"].as_str().unwrap(), "coco");
        assert_eq!(extension["verity_params"].as_str().unwrap(), "roothash=abc");

        // Anything that is not a path stays with the base config.
        assert!(hypervisor.get("shared_fs").is_none());
        assert!(hypervisor.get("kernel_params").is_none());
        assert!(
            !content.contains("[runtime]"),
            "a section with nothing to relocate should not be emitted: {content}"
        );
    }

    #[test]
    fn test_devkit_drop_in_relocates_the_extensions_it_relists() {
        let tmpdir = tempfile::tempdir().unwrap();
        let dest_dir = tmpdir.path().to_str().unwrap();
        let config = test_config("qemu-snp", dest_dir);
        let base_config = install_base_config(&config, "qemu-snp", &confidential_base_config());

        let existing = read_guest_extension_images(Path::new(&base_config), "qemu").unwrap();
        let image_path =
            format!("{dest_dir}/share/kata-containers/kata-containers-devkit-extension.img");
        let content = generate_devkit_drop_in("qemu", &existing, &image_path, None, dest_dir);

        let drop_in = content.parse::<DocumentMut>().unwrap();
        let extensions = drop_in["hypervisor"]["qemu"]["guest_extension_images"]
            .as_array_of_tables()
            .unwrap();
        assert_eq!(extensions.len(), 2);

        assert_eq!(
            extensions.get(0).unwrap()["path"].as_str().unwrap(),
            format!("{dest_dir}/share/kata-containers/kata-containers-coco-extension.img")
        );
        assert_eq!(
            extensions.get(1).unwrap()["path"].as_str().unwrap(),
            image_path
        );
    }

    #[test]
    fn test_installation_prefix_drop_in_rewrites_a_stale_qemu_wrapper() {
        let tmpdir = tempfile::tempdir().unwrap();
        let dest_dir = tmpdir.path().to_str().unwrap();
        let config = test_config("qemu-snp", dest_dir);
        install_base_config(&config, "qemu-snp", &confidential_base_config());

        // What an older kata-deploy left behind: the plain build's data dir.
        let qemu_binary = format!(
            "{dest_dir}/bin/{}-snp-experimental",
            qemu_system_binary_for(current_arch())
        );
        let wrapper = format!("{qemu_binary}-installation-prefix");
        fs::create_dir_all(Path::new(&wrapper).parent().unwrap()).unwrap();
        fs::write(
            &wrapper,
            "#!/usr/bin/env bash\nexec qemu -L /opt/kata/share/kata-qemu/qemu/\n",
        )
        .unwrap();

        generate_installation_prefix_drop_in(&config, "qemu-snp").unwrap();

        let script = fs::read_to_string(&wrapper).unwrap();
        assert!(
            script.contains(&format!(
                "exec {qemu_binary} \"$@\" -L {dest_dir}/share/kata-qemu-snp-experimental/qemu/"
            )),
            "the stale wrapper survived the upgrade: {script}"
        );
    }

    #[test]
    fn test_installation_prefix_drop_in_skips_host_provided_extension_images() {
        let tmpdir = tempfile::tempdir().unwrap();
        let dest_dir = tmpdir.path().to_str().unwrap();
        let config = test_config("qemu-snp", dest_dir);
        install_base_config(
            &config,
            "qemu-snp",
            r#"[hypervisor.qemu]
path = "/opt/kata/bin/qemu-system-x86_64"

[[hypervisor.qemu.guest_extension_images]]
name = "vendor"
path = "/usr/share/vendor/extension.img"
"#,
        );

        let content = generate_installation_prefix_drop_in(&config, "qemu-snp").unwrap();
        let drop_in = content.parse::<DocumentMut>().unwrap();

        assert!(drop_in["hypervisor"]["qemu"]
            .get("guest_extension_images")
            .is_none());
    }

    #[test]
    fn test_installation_prefix_drop_in_keeps_host_provided_artifacts() {
        let tmpdir = tempfile::tempdir().unwrap();
        let dest_dir = tmpdir.path().to_str().unwrap();
        let config = test_config("clh-azure", dest_dir);
        install_base_config(
            &config,
            "clh-azure",
            r#"[hypervisor.clh]
path = "/opt/kata/bin/cloud-hypervisor"
kernel = "/usr/share/cloud-hypervisor/vmlinux.bin"
image = "/opt/kata/share/kata-containers/kata-containers-mariner.img"
"#,
        );

        let content = generate_installation_prefix_drop_in(&config, "clh-azure").unwrap();
        let drop_in = content.parse::<DocumentMut>().unwrap();
        let hypervisor = &drop_in["hypervisor"]["clh"];

        assert_eq!(
            hypervisor["path"].as_str().unwrap(),
            format!("{dest_dir}/bin/cloud-hypervisor")
        );
        assert!(hypervisor.get("kernel").is_none());
    }

    #[test]
    fn test_installation_prefix_drop_in_is_empty_without_a_base_config() {
        let tmpdir = tempfile::tempdir().unwrap();
        let config = test_config("qemu", tmpdir.path().to_str().unwrap());

        assert!(generate_installation_prefix_drop_in(&config, "qemu")
            .unwrap()
            .is_empty());
    }

    #[rstest]
    #[case("10-installation-prefix.toml")]
    #[case("20-debug.toml")]
    #[case("30-kernel-params.toml")]
    fn test_reconcile_stale_drop_in_removes_file(#[case] filename: &str) {
        let tmpdir = tempfile::tempdir().unwrap();
        let config_d_dir = tmpdir.path().join("config.d");
        fs::create_dir_all(&config_d_dir).unwrap();
        let drop_in = config_d_dir.join(filename);
        fs::write(&drop_in, "stale").unwrap();

        reconcile_stale_drop_in(config_d_dir.to_str().unwrap(), filename).unwrap();

        assert!(!drop_in.exists());
    }

    #[rstest]
    #[case::user_runtime(false, None, None)]
    #[case::user_runtime_with_drop_in(
        false,
        Some("/custom-configs/dropin-kata-mine.toml"),
        Some("/custom-configs/dropin-kata-mine.toml")
    )]
    #[case::variant_takes_shim_drop_in(
        true,
        None,
        Some("/custom-configs/dropin-qemu-nvidia-gpu.toml")
    )]
    fn test_custom_runtime_drop_in_source(
        #[case] debug_variant: bool,
        #[case] drop_in_file: Option<&str>,
        #[case] expected: Option<&str>,
    ) {
        let runtime = CustomRuntime {
            handler: "kata-qemu-nvidia-gpu-debug".to_string(),
            base_config: "qemu-nvidia-gpu".to_string(),
            drop_in_file: drop_in_file.map(str::to_string),
            containerd_snapshotter: None,
            crio_pull_type: None,
            debug_variant,
            devkit: false,
        };

        assert_eq!(custom_runtime_drop_in_source(&runtime).as_deref(), expected);
    }

    #[test]
    fn test_reconcile_stale_drop_in_is_noop_when_absent() {
        let tmpdir = tempfile::tempdir().unwrap();
        let config_d_dir = tmpdir.path().join("config.d");
        fs::create_dir_all(&config_d_dir).unwrap();

        reconcile_stale_drop_in(config_d_dir.to_str().unwrap(), "20-debug.toml").unwrap();
    }

    // --- kubelet root directory ---

    #[rstest]
    #[case::k0s(Some("k0s"), Some("/var/lib/k0s/kubelet"))]
    #[case::microk8s(Some("microk8s"), Some("/var/snap/microk8s/common/var/lib/kubelet"))]
    // K3s and RKE2 move containerd's configuration but not the kubelet's root.
    #[case::k3s(Some("k3s"), None)]
    #[case::rke2(Some("rke2"), None)]
    #[case::vanilla(None, None)]
    fn test_kubelet_root_dir_for(
        #[case] distribution: Option<&str>,
        #[case] expected: Option<&str>,
    ) {
        assert_eq!(
            kubelet_root_dir_for(distribution),
            expected,
            "distribution: {distribution:?}"
        );
    }

    #[rstest]
    #[case::k0s(Some("k0s"), "qemu", Some("/var/lib/k0s/kubelet"))]
    #[case::microk8s(
        Some("microk8s"),
        "qemu",
        Some("/var/snap/microk8s/common/var/lib/kubelet")
    )]
    #[case::vanilla(Some("k8s"), "qemu", None)]
    #[case::runtime_rs_does_not_read_it(Some("k0s"), "qemu-runtime-rs", None)]
    fn the_kubelet_root_drop_in_follows_the_flavour(
        #[case] distribution: Option<&str>,
        #[case] shim: &str,
        #[case] expected: Option<&str>,
    ) {
        let tmpdir = tempfile::tempdir().unwrap();
        let config_d_dir = tmpdir.path().join("config.d");
        fs::create_dir_all(&config_d_dir).unwrap();

        write_common_drop_ins(
            &kernel_params_config(),
            shim,
            config_d_dir.to_str().unwrap(),
            distribution,
            false,
        )
        .unwrap();

        let drop_in = config_d_dir.join(KUBELET_ROOT_DROP_IN);
        match expected {
            Some(root_dir) => assert!(
                fs::read_to_string(&drop_in)
                    .unwrap()
                    .contains(&format!(r#"kubelet_root_dir = "{root_dir}""#)),
                "expected {root_dir} in {}",
                drop_in.display()
            ),
            None => assert!(!drop_in.exists(), "{} was written", drop_in.display()),
        }
    }

    #[rstest]
    #[case::under_the_default(
        "/var/lib/kubelet/pod-resources/kubelet.sock",
        Some("/var/lib/k0s/kubelet/pod-resources/kubelet.sock")
    )]
    #[case::switched_off("", None)]
    #[case::chosen_elsewhere("/run/kubelet/pod-resources/kubelet.sock", None)]
    #[case::a_longer_name("/var/lib/kubelet-standby/pod-resources/kubelet.sock", None)]
    fn only_paths_measured_from_the_default_kubelet_root_move(
        #[case] base_path: &str,
        #[case] expected: Option<&str>,
    ) {
        assert_eq!(
            relocate_under_kubelet_root(base_path, "/var/lib/k0s/kubelet").as_deref(),
            expected,
            "base path: {base_path:?}"
        );
    }

    #[rstest]
    #[case::go("qemu-nvidia-gpu", true)]
    #[case::runtime_rs("qemu-nvidia-gpu-runtime-rs", false)]
    fn the_pod_resources_socket_follows_the_kubelet_root(
        #[case] shim: &str,
        #[case] also_names_the_root_dir: bool,
    ) {
        let tmpdir = tempfile::tempdir().unwrap();
        let mut config = kernel_params_config();
        config.dest_dir = tmpdir.path().to_str().unwrap().to_string();

        let shipped_dir = utils::get_kata_containers_original_config_path(shim, &config.dest_dir);
        fs::create_dir_all(&shipped_dir).unwrap();
        fs::write(
            format!("{shipped_dir}/configuration-{shim}.toml"),
            "[runtime]\npod_resource_api_sock = \"/var/lib/kubelet/pod-resources/kubelet.sock\"\n",
        )
        .unwrap();

        let config_d_dir = tmpdir.path().join("config.d");
        fs::create_dir_all(&config_d_dir).unwrap();

        write_common_drop_ins(
            &config,
            shim,
            config_d_dir.to_str().unwrap(),
            Some("k0s"),
            false,
        )
        .unwrap();

        let drop_in = fs::read_to_string(config_d_dir.join(KUBELET_ROOT_DROP_IN)).unwrap();
        assert!(
            drop_in.contains(
                r#"pod_resource_api_sock = "/var/lib/k0s/kubelet/pod-resources/kubelet.sock""#
            ),
            "{drop_in}"
        );
        assert_eq!(
            drop_in.contains("kubelet_root_dir"),
            also_names_the_root_dir
        );
    }

    /// Left behind, the 4.1 file would keep pointing a microk8s or vanilla node
    /// at /var/lib/k0s/kubelet.
    #[test]
    fn the_k0s_specific_kubelet_root_drop_in_is_taken_out_again() {
        let tmpdir = tempfile::tempdir().unwrap();
        let config_d_dir = tmpdir.path().join("config.d");
        fs::create_dir_all(&config_d_dir).unwrap();
        let legacy = config_d_dir.join(LEGACY_K0S_KUBELET_ROOT_DROP_IN);
        fs::write(
            &legacy,
            "[runtime]\nkubelet_root_dir = \"/var/lib/k0s/kubelet\"\n",
        )
        .unwrap();

        write_common_drop_ins(
            &kernel_params_config(),
            "qemu",
            config_d_dir.to_str().unwrap(),
            Some("k0s"),
            false,
        )
        .unwrap();

        assert!(!legacy.exists());
        assert!(config_d_dir.join(KUBELET_ROOT_DROP_IN).exists());
    }

    #[test]
    fn test_extract_debug_tools_disabled_is_noop() {
        let tmp = tempfile::tempdir().unwrap();
        let dest = tmp.path().to_str().unwrap();
        let mut extracted: HashSet<String> = HashSet::new();

        extract_debug_tools_in(
            &["kata-ctl"],
            tmp.path(),
            dest,
            false,
            false,
            &mut extracted,
        )
        .unwrap();

        assert!(extracted.is_empty());
    }

    #[test]
    fn test_extract_debug_tools_missing_tarball_is_best_effort() {
        let tarballs = tempfile::tempdir().unwrap();
        let dest = tempfile::tempdir().unwrap();
        let mut extracted: HashSet<String> = HashSet::new();

        extract_debug_tools_in(
            &["kata-ctl"],
            tarballs.path(),
            dest.path().to_str().unwrap(),
            true,
            false,
            &mut extracted,
        )
        .unwrap();

        assert!(extracted.is_empty());
    }

    #[test]
    fn test_extract_debug_tools_skips_already_extracted() {
        let tarballs = tempfile::tempdir().unwrap();
        let dest = tempfile::tempdir().unwrap();
        let mut extracted: HashSet<String> = ["kata-ctl".to_string()].into_iter().collect();

        extract_debug_tools_in(
            &["kata-ctl"],
            tarballs.path(),
            dest.path().to_str().unwrap(),
            true,
            false,
            &mut extracted,
        )
        .unwrap();

        assert_eq!(extracted.len(), 1);
        assert!(extracted.contains("kata-ctl"));
    }

    fn write_debug_tool_tarball(tarballs: &Path, entry: &str) {
        let file = fs::File::create(tarballs.join("kata-static-kata-ctl.tar.zst")).unwrap();
        let encoder = zstd::Encoder::new(file, 0).unwrap();
        let mut archive = tar::Builder::new(encoder);
        let contents = b"kata-ctl test binary";
        let mut header = tar::Header::new_gnu();
        header.set_size(contents.len() as u64);
        header.set_mode(0o755);
        header.set_cksum();
        archive
            .append_data(&mut header, entry, &contents[..])
            .unwrap();
        archive.into_inner().unwrap().finish().unwrap();
    }

    #[test]
    fn test_devkit_installs_kata_ctl() {
        let tarballs = tempfile::tempdir().unwrap();
        let dest = tempfile::tempdir().unwrap();
        write_debug_tool_tarball(tarballs.path(), "./opt/kata/bin/kata-ctl");
        let mut extracted = HashSet::new();

        extract_debug_tools_in(
            DEBUG_TOOL_COMPONENTS,
            tarballs.path(),
            dest.path().to_str().unwrap(),
            true,
            true,
            &mut extracted,
        )
        .unwrap();

        assert_eq!(
            fs::read(dest.path().join("bin/kata-ctl")).unwrap(),
            b"kata-ctl test binary"
        );
        assert!(extracted.contains("kata-ctl"));
    }

    #[test]
    fn test_devkit_requires_kata_ctl_tarball() {
        let tarballs = tempfile::tempdir().unwrap();
        let dest = tempfile::tempdir().unwrap();
        let mut extracted = HashSet::new();

        let err = extract_debug_tools_in(
            DEBUG_TOOL_COMPONENTS,
            tarballs.path(),
            dest.path().to_str().unwrap(),
            true,
            true,
            &mut extracted,
        )
        .unwrap_err();

        assert!(err
            .to_string()
            .contains("devkit requires host tool 'kata-ctl'"));
        assert!(err.to_string().contains("archive is missing"));
    }

    #[rstest::rstest]
    #[case(false)]
    #[case(true)]
    fn test_debug_tool_extraction_failure_is_fatal_only_for_devkit(#[case] required: bool) {
        let tarballs = tempfile::tempdir().unwrap();
        let dest = tempfile::tempdir().unwrap();
        fs::write(
            tarballs.path().join("kata-static-kata-ctl.tar.zst"),
            "invalid archive",
        )
        .unwrap();
        let mut extracted = HashSet::new();

        let result = extract_debug_tools_in(
            DEBUG_TOOL_COMPONENTS,
            tarballs.path(),
            dest.path().to_str().unwrap(),
            true,
            required,
            &mut extracted,
        );

        assert_eq!(result.is_err(), required);
        assert!(extracted.is_empty());
    }

    #[test]
    fn test_devkit_rejects_tarball_without_kata_ctl() {
        let tarballs = tempfile::tempdir().unwrap();
        let dest = tempfile::tempdir().unwrap();
        write_debug_tool_tarball(tarballs.path(), "./usr/bin/kata-ctl");
        let mut extracted = HashSet::new();

        let err = extract_debug_tools_in(
            DEBUG_TOOL_COMPONENTS,
            tarballs.path(),
            dest.path().to_str().unwrap(),
            true,
            true,
            &mut extracted,
        )
        .unwrap_err();

        assert!(err.to_string().contains("but it was not installed"));
        assert!(!dest.path().join("bin/kata-ctl").exists());
    }

    #[test]
    fn test_remove_debug_tools_removes_installed_files() {
        let install = tempfile::tempdir().unwrap();
        let bin = install.path().join("bin");
        fs::create_dir_all(&bin).unwrap();
        let kata_ctl = bin.join("kata-ctl");
        fs::write(&kata_ctl, "binary").unwrap();
        // A sibling that must be left untouched.
        let shim = bin.join("containerd-shim-kata-v2");
        fs::write(&shim, "shim").unwrap();

        remove_debug_tools_in(&["kata-ctl"], install.path());

        assert!(!kata_ctl.exists(), "kata-ctl removed when debug is off");
        assert!(shim.exists(), "unrelated binaries untouched");
    }

    #[test]
    fn test_remove_debug_tools_is_noop_when_absent() {
        let install = tempfile::tempdir().unwrap();
        remove_debug_tools_in(&["kata-ctl"], install.path());
        assert!(!install.path().join("bin/kata-ctl").exists());
    }
}
