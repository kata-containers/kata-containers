// Copyright (c) 2026 NVIDIA Corporation
// SPDX-License-Identifier: Apache-2.0

fn main() {
    cfg_aliases::cfg_aliases! {
        backend_arch: { any(target_arch = "x86_64", target_arch = "aarch64") },
        has_cloud_hypervisor: { all(feature = "cloud-hypervisor", backend_arch) },
        has_dragonball: { all(feature = "dragonball", backend_arch) },
        has_firecracker: { all(feature = "firecracker", backend_arch) },
        has_openvmm: { all(feature = "openvmm", backend_arch) },
    }
    println!("cargo:rerun-if-changed=build.rs");
}
