// Copyright (C) 2026 Ant Group. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Checkpoint/restore (snapshot) support for Dragonball.
//!
//! This module provides the top-level [`MicrovmState`] aggregating the
//! states of all components and helpers to save/load it as a JSON state
//! file.
//!
//! The snapshot consists of two files:
//! - a *state file* (JSON, produced from [`MicrovmState`]) holding vCPU,
//!   device and VM metadata state, and
//! - a *memory file* holding the guest RAM contents (managed by the address
//!   space manager, not this module).
//!
//! # Compatibility policy
//!
//! State structs are serialized with `serde_json`. Snapshots are expected to
//! be produced and consumed by the same Dragonball version (regenerate the
//! template whenever Dragonball is updated). Newly-added fields must use
//! `#[serde(default)]`; fields must never be removed or repurposed
//! (deprecate-don't-delete). [`FORMAT_EPOCH`] is bumped only on a genuinely
//! incompatible change, causing old snapshots to be refused loudly instead of
//! being misinterpreted.

use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::Path;

use serde_derive::{Deserialize, Serialize};

use crate::address_space_manager::GuestMemoryState;
#[cfg(feature = "virtio-blk")]
use crate::device_manager::blk_dev_mgr::BlockDeviceMgrState;
#[cfg(any(feature = "virtio-fs", feature = "vhost-user-fs"))]
use crate::device_manager::fs_dev_mgr::FsDeviceMgrState;
#[cfg(feature = "virtio-net")]
use crate::device_manager::net_dev_mgr::NetworkDeviceMgrState;
#[cfg(feature = "virtio-vsock")]
use crate::device_manager::vsock_dev_mgr::VsockDeviceMgrState;
use crate::vcpu::VcpuState;

pub use dbs_snapshot::{check_epoch, PersistError};

/// Aggregated snapshot state of the device manager.
///
/// Device classes are added progressively; a class whose snapshot support is
/// not implemented yet is simply absent (`None`).
#[derive(Default, Deserialize, Serialize)]
pub struct DeviceManagerState {
    /// State of the block device manager.
    #[cfg(feature = "virtio-blk")]
    #[serde(default)]
    pub block: Option<BlockDeviceMgrState>,
    /// State of the virtio-net device manager.
    #[cfg(feature = "virtio-net")]
    #[serde(default)]
    pub virtio_net: Option<NetworkDeviceMgrState>,
    /// State of the vsock device manager.
    #[cfg(feature = "virtio-vsock")]
    #[serde(default)]
    pub vsock: Option<VsockDeviceMgrState>,
    /// State of the virtio-fs device manager.
    #[cfg(any(feature = "virtio-fs", feature = "vhost-user-fs"))]
    #[serde(default)]
    pub fs: Option<FsDeviceMgrState>,
    /// x86 PCI CONFIG_ADDRESS latch (port 0xcf8) of the root device. Carries a
    /// configuration transaction the guest had in flight when it was paused.
    #[cfg(all(target_arch = "x86_64", feature = "host-device"))]
    #[serde(default)]
    pub pci_config_address: Option<u32>,
    // TODO: balloon, virtio-mem, vhost-net and vhost-user-net are not yet
    // snapshotted. kata-dragonball does not instantiate them, so template
    // save/restore currently covers block, virtio-net, vsock and virtio-fs
    // only; add the remaining device classes here as they are needed.
}

/// Current snapshot format epoch.
///
/// Bump this only for a deliberately incompatible change to the persisted
/// state format that append-only evolution cannot absorb. On restore, an
/// epoch mismatch causes the snapshot to be refused with a clear error.
pub const FORMAT_EPOCH: u16 = 1;

/// Errors from the top-level microVM save/restore orchestration.
#[derive(Debug, thiserror::Error)]
pub enum SnapshotError {
    /// Snapshot operations require a running or paused VM.
    #[error("invalid VM state for snapshot: {0}")]
    InvalidState(String),

    /// Snapshot contents are incomplete or inconsistent with the target VM.
    #[error("invalid VM snapshot: {0}")]
    InvalidSnapshot(String),

    /// Off-event-loop device backends could not be quiesced before the save, so
    /// guest memory could not be made static. The save is refused; the VM keeps
    /// running (backends and vCPUs are resumed).
    #[error("failed to quiesce device backends: {0}")]
    BackendQuiesce(String),

    /// vCPU manager failure while saving/restoring vCPU state.
    #[error("vcpu manager error: {0}")]
    Vcpu(#[from] crate::vcpu::VcpuManagerError),

    /// Address space manager failure while saving/restoring guest memory.
    #[error("guest memory error: {0}")]
    Memory(#[from] crate::address_space_manager::AddressManagerError),

    /// Block device manager failure while saving/restoring device state.
    #[cfg(feature = "virtio-blk")]
    #[error("block device error: {0}")]
    Block(#[from] crate::device_manager::blk_dev_mgr::BlockDeviceError),

    /// Network device manager failure while saving/restoring device state.
    #[cfg(any(
        feature = "virtio-net",
        feature = "vhost-net",
        feature = "vhost-user-net"
    ))]
    #[error("network device error: {0}")]
    Network(#[from] crate::device_manager::net_dev_mgr::NetworkDeviceError),

    /// Vsock device manager failure while saving/restoring device state.
    #[cfg(feature = "virtio-vsock")]
    #[error("vsock device error: {0}")]
    Vsock(#[from] crate::device_manager::vsock_dev_mgr::VsockDeviceError),

    /// virtio-fs device manager failure while saving/restoring device state.
    #[cfg(any(feature = "virtio-fs", feature = "vhost-user-fs"))]
    #[error("virtio-fs device error: {0}")]
    Fs(#[from] crate::device_manager::fs_dev_mgr::FsDeviceError),

    /// Balloon device manager failure while saving/restoring device state.
    #[cfg(feature = "virtio-balloon")]
    #[error("virtio-balloon device error: {0}")]
    Balloon(#[from] crate::device_manager::balloon_dev_mgr::BalloonDeviceError),

    /// virtio-mem device manager failure while saving/restoring device state.
    #[cfg(feature = "virtio-mem")]
    #[error("virtio-mem device error: {0}")]
    Mem(#[from] crate::device_manager::mem_dev_mgr::MemDeviceError),

    /// State file (de)serialization failure.
    #[error(transparent)]
    Persist(#[from] PersistError),

    /// Snapshot file I/O failure.
    #[error("snapshot I/O error: {0}")]
    Io(#[from] std::io::Error),

    /// KVM ioctl failure.
    #[error("KVM error: {0}")]
    Kvm(#[source] kvm_ioctls::Error),
}

/// Header identifying a snapshot state file.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct SnapshotHeader {
    /// Snapshot format epoch, checked against [`FORMAT_EPOCH`] on load.
    pub format_epoch: u16,
    /// Version of the Dragonball crate that produced the snapshot.
    /// Diagnostics only; not used for compatibility decisions.
    #[serde(default)]
    pub producer_version: String,
}

impl Default for SnapshotHeader {
    fn default() -> Self {
        SnapshotHeader {
            format_epoch: FORMAT_EPOCH,
            producer_version: env!("CARGO_PKG_VERSION").to_string(),
        }
    }
}

/// VM-scoped KVM state (x86_64): PIT, kvmclock, the PIC pair and the IOAPIC.
///
/// Without restoring these, a restored guest never receives legacy IRQs (the
/// fresh KVM IOAPIC/PIC come up with all lines masked, discarding the
/// redirection tables the guest programmed at boot) and the guest clock is
/// wrong.
#[cfg(target_arch = "x86_64")]
#[derive(Deserialize, Serialize)]
pub struct VmKvmState {
    /// PIT state.
    pub pit: kvm_bindings::kvm_pit_state2,
    /// kvmclock state.
    pub clock: kvm_bindings::kvm_clock_data,
    /// PIC master state.
    pub pic_master: kvm_bindings::kvm_irqchip,
    /// PIC slave state.
    pub pic_slave: kvm_bindings::kvm_irqchip,
    /// IOAPIC state.
    pub ioapic: kvm_bindings::kvm_irqchip,
}

/// Aggregated state of a microVM.
///
/// Core VM, vCPU and guest-memory state is required for restore. Device
/// components are added progressively: a device class whose `Persist` support
/// is not implemented yet keeps its `Default` value and is ignored on restore.
#[derive(Default, Deserialize, Serialize)]
pub struct MicrovmState {
    /// Snapshot header.
    #[serde(default)]
    pub header: SnapshotHeader,
    /// VM-scoped KVM state.
    #[cfg(target_arch = "x86_64")]
    #[serde(default)]
    pub vm_kvm_state: Option<VmKvmState>,
    /// Per-vCPU state, ordered by vCPU id.
    #[serde(default)]
    pub vcpu_states: Vec<VcpuState>,
    /// Guest RAM contents state, present once memory has been saved.
    #[serde(default)]
    pub memory_state: Option<GuestMemoryState>,
    /// Device manager state.
    #[serde(default)]
    pub device_states: DeviceManagerState,
}

impl MicrovmState {
    /// Serialize the state to a JSON file at `path`.
    pub fn save_to_file(&self, path: &Path) -> std::result::Result<(), PersistError> {
        let file = File::create(path)?;
        let mut writer = BufWriter::new(file);
        serde_json::to_writer(&mut writer, self)?;
        // Flush explicitly: BufWriter's drop swallows I/O errors (e.g.
        // ENOSPC), which would report a truncated state file as success.
        writer.flush()?;
        Ok(())
    }

    /// Load a state previously written by [`MicrovmState::save_to_file`].
    ///
    /// The format epoch is validated *before* deserializing the full state so
    /// that an incompatible snapshot fails with [`PersistError::EpochMismatch`]
    /// instead of an obscure deserialization error.
    pub fn load_from_file(path: &Path) -> std::result::Result<Self, PersistError> {
        // Skip the large vCPU and device states during the epoch check.
        #[derive(Deserialize)]
        struct HeaderOnly {
            #[serde(default)]
            header: serde_json::Value,
        }

        let data = std::fs::read(path)?;
        let HeaderOnly { header } = serde_json::from_slice(&data)?;
        let found = header
            .get("format_epoch")
            .and_then(|e| e.as_u64())
            .unwrap_or(0);
        check_epoch(found, FORMAT_EPOCH)?;

        Ok(serde_json::from_slice(&data)?)
    }

    /// Validate the state that must be present before a restored VM can run.
    #[cfg(target_arch = "x86_64")]
    pub fn validate_for_restore(
        &self,
        expected_vcpu_count: u8,
    ) -> std::result::Result<(), SnapshotError> {
        if self.vm_kvm_state.is_none() {
            return Err(SnapshotError::InvalidSnapshot(
                "missing VM-scoped KVM state".to_string(),
            ));
        }

        let memory_state = self.memory_state.as_ref().ok_or_else(|| {
            SnapshotError::InvalidSnapshot("missing guest-memory state".to_string())
        })?;
        if memory_state.regions.is_empty() {
            return Err(SnapshotError::InvalidSnapshot(
                "guest-memory state has no regions".to_string(),
            ));
        }

        let expected = usize::from(expected_vcpu_count);
        if self.vcpu_states.len() != expected {
            return Err(SnapshotError::InvalidSnapshot(format!(
                "expected {expected} vCPU states, found {}",
                self.vcpu_states.len()
            )));
        }

        let mut seen = vec![false; expected];
        for state in &self.vcpu_states {
            let id = usize::from(state.id);
            if id >= expected {
                return Err(SnapshotError::InvalidSnapshot(format!(
                    "vCPU state id {id} is outside configured count {expected}"
                )));
            }
            if std::mem::replace(&mut seen[id], true) {
                return Err(SnapshotError::InvalidSnapshot(format!(
                    "duplicate vCPU state id {id}"
                )));
            }
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use vmm_sys_util::tempfile::TempFile;

    use super::*;

    #[test]
    fn test_microvm_state_json_roundtrip() {
        let state = MicrovmState::default();
        let file = TempFile::new().unwrap();
        state.save_to_file(file.as_path()).unwrap();

        let loaded = MicrovmState::load_from_file(file.as_path()).unwrap();
        assert_eq!(loaded.header.format_epoch, FORMAT_EPOCH);
        assert_eq!(loaded.header.producer_version, env!("CARGO_PKG_VERSION"));
        assert!(loaded.vcpu_states.is_empty());
    }

    #[cfg(target_arch = "x86_64")]
    #[test]
    fn test_default_microvm_state_is_not_restorable() {
        assert!(matches!(
            MicrovmState::default().validate_for_restore(1),
            Err(SnapshotError::InvalidSnapshot(message))
                if message == "missing VM-scoped KVM state"
        ));
    }

    #[test]
    fn test_microvm_state_epoch_mismatch() {
        let file = TempFile::new().unwrap();
        let json = serde_json::json!({
            "header": { "format_epoch": FORMAT_EPOCH + 1 },
            // The epoch mismatch must take precedence over an incompatible layout.
            "vcpu_states": "unknown layout",
        });
        serde_json::to_writer(File::create(file.as_path()).unwrap(), &json).unwrap();

        match MicrovmState::load_from_file(file.as_path()) {
            Err(PersistError::EpochMismatch { found, supported }) => {
                assert_eq!(found, u64::from(FORMAT_EPOCH + 1));
                assert_eq!(supported, FORMAT_EPOCH);
            }
            other => panic!("expected EpochMismatch, got {:?}", other.map(|_| ())),
        }
    }

    #[test]
    fn test_microvm_state_epoch_not_truncated() {
        // An epoch congruent to FORMAT_EPOCH mod 2^16 must still be refused.
        let file = TempFile::new().unwrap();
        let epoch = u64::from(FORMAT_EPOCH) + (1 << 16);
        let json = serde_json::json!({
            "header": { "format_epoch": epoch },
            "vcpu_states": [],
        });
        serde_json::to_writer(File::create(file.as_path()).unwrap(), &json).unwrap();

        assert!(matches!(
            MicrovmState::load_from_file(file.as_path()),
            Err(PersistError::EpochMismatch { found, .. }) if found == epoch
        ));
    }

    #[test]
    fn test_microvm_state_missing_header_refused() {
        // A state file without a header (e.g. produced by a pre-epoch build)
        // must be refused, not silently defaulted.
        let file = TempFile::new().unwrap();
        serde_json::to_writer(
            File::create(file.as_path()).unwrap(),
            &serde_json::json!({ "vcpu_states": [] }),
        )
        .unwrap();

        assert!(matches!(
            MicrovmState::load_from_file(file.as_path()),
            Err(PersistError::EpochMismatch { found: 0, .. })
        ));
    }
}
