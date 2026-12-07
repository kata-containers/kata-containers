// Copyright (c) Microsoft Corporation
//
// SPDX-License-Identifier: Apache-2.0
//

//! Build script for the runtime-rs hypervisor crate.
//!
//! When the `openvmm` feature is enabled, this generates the OpenVMM TTRPC
//! `vmservice` bindings from the vendored `src/openvmm/protos/vmservice.proto` using
//! `ttrpc-codegen` (the same pure-Rust toolchain as `src/libs/protocols`).
//! The generated `vmservice.rs`/`vmservice_ttrpc.rs` are gitignored and
//! regenerated on every `openvmm`-feature build, matching the `protocols`
//! crate. The vendored proto is fetched on demand by the crate `Makefile`
//! (`make update-proto`) and pinned via `versions.yaml`; this script only
//! compiles the committed proto, so builds remain hermetic and offline-capable.

#[cfg(feature = "openvmm")]
use std::fs::{File, OpenOptions};
#[cfg(feature = "openvmm")]
use std::io::{Error, ErrorKind, Read, Write};

/// Replace every occurrence of `from` with `to` in the file at `path`.
///
/// Returns an error if `from` does not appear in the file, so a patch that has
/// silently become a no-op (e.g. the generated output changed shape) fails the
/// build instead of passing unnoticed.
#[cfg(feature = "openvmm")]
fn replace_in_file(path: &str, from: &str, to: &str) -> std::io::Result<()> {
    let mut contents = String::new();
    File::open(path)?.read_to_string(&mut contents)?;

    let replaced = contents.replace(from, to);
    if replaced == contents {
        return Err(Error::new(
            ErrorKind::InvalidData,
            format!("expected to find {from:?} in {path}, but it was not present"),
        ));
    }

    OpenOptions::new()
        .write(true)
        .truncate(true)
        .open(path)?
        .write_all(replaced.as_bytes())?;

    Ok(())
}

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    cfg_aliases::cfg_aliases! {
        backend_arch: { any(target_arch = "x86_64", target_arch = "aarch64") },
        has_cloud_hypervisor: { all(feature = "cloud-hypervisor", backend_arch) },
        has_dragonball: { all(feature = "dragonball", backend_arch) },
        has_firecracker: { all(feature = "firecracker", backend_arch) },
        has_openvmm: { all(feature = "openvmm", backend_arch) },
        has_image_rootfs_kernel_params: { any(feature = "qemu", has_dragonball, has_cloud_hypervisor) },
        has_kernel_params: { any(has_image_rootfs_kernel_params, has_firecracker, has_openvmm) },
    }

    #[cfg(feature = "openvmm")]
    generate_openvmm_bindings();
}

#[cfg(feature = "openvmm")]
fn generate_openvmm_bindings() {
    use ttrpc_codegen::{Codegen, Customize, ProtobufCustomize};

    let protos = ["src/openvmm/protos/vmservice.proto"];
    let proto_dependencies = [
        "src/openvmm/protos/google/protobuf/empty.proto",
        "src/openvmm/protos/google/protobuf/struct.proto",
    ];

    // Also regenerate when a vendored proto input changes.
    for proto in protos.iter().chain(&proto_dependencies) {
        println!("cargo:rerun-if-changed={proto}");
    }

    Codegen::new()
        .out_dir("src/openvmm")
        .inputs(protos)
        .include("src/openvmm/protos")
        .customize(Customize {
            async_all: true,
            ..Default::default()
        })
        .rust_protobuf()
        .rust_protobuf_customize(
            ProtobufCustomize::default()
                .gen_mod_rs(false)
                .generate_getter(true)
                .generate_accessors(true),
        )
        .run()
        .expect("failed to generate OpenVMM vmservice ttrpc bindings");

    // ttrpc-codegen lowercases the proto service name `VM` to `Vm` when
    // emitting the ttrpc service path, yielding "vmservice.Vm".
    // OpenVMM's `mesh_rpc` server registers the service as "vmservice.VM"
    // (proto `package` "." service name), and ttrpc matches the service path
    // verbatim, so without this fix every call is rejected as an unknown
    // service. Patch the generated client/server to use the on-wire name.
    replace_in_file(
        "src/openvmm/vmservice_ttrpc.rs",
        "\"vmservice.Vm\"",
        "\"vmservice.VM\"",
    )
    .expect("failed to patch generated vmservice ttrpc service name");
}
