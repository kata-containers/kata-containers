// Copyright (c) 2026 Ant Group. All rights reserved.
//
// SPDX-License-Identifier: Apache-2.0

//! Snapshot state for virtio-PCI transports.
//!
//! These are plain-old-data mirrors of the runtime structures, serializable
//! with serde. Compatibility policy (same as `dbs_virtio_devices::persist`):
//! only append new fields (with `#[serde(default)]`); never remove or
//! repurpose existing ones.
//!
//! The device-class config and the guest-negotiated `VirtioDeviceInfoState`
//! are transport-independent and live in `dbs_virtio_devices::persist`; only
//! the transport state here is PCI-specific. The per-queue state
//! (`VirtioQueueConfigState`) is reused verbatim: a PCI device's `queue_enable`
//! register maps to the same `ready` bit the MMIO transport serializes.

use dbs_virtio_devices::persist::VirtioQueueConfigState;
use serde::{Deserialize, Serialize};

use crate::configuration::PciBarRegionType;
use crate::msix::MsixTableEntry;
use crate::pci_common_config::VirtioPciCommonConfigState;

/// Serializable mirror of one `PciBarState` (the runtime struct is private to
/// `configuration.rs`).
///
/// `size`/`type_` are static (re-created by `alloc_bars`) but persisted so
/// restore can refuse a mismatched device layout. `addr`/`allocated` carry the
/// guest-programmed BAR address.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
pub struct PciBarSnapshot {
    /// Guest-programmed BAR base address (low 32 bits for a 64-bit BAR).
    pub addr: u32,
    /// BAR window size in bytes.
    pub size: u32,
    /// BAR region type, or `None` for an unused BAR slot.
    pub type_: Option<PciBarRegionType>,
    /// Whether the BAR has been allocated on the bus.
    pub allocated: bool,
}

/// Serializable guest-programmed PCI configuration-space state.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
pub struct PciConfigurationState {
    /// Full register file, `NUM_CONFIGURATION_REGISTERS` (64) entries. Stored
    /// as a `Vec` rather than `[u32; 64]` because serde only supports arrays
    /// up to 32 elements. Capabilities live outside this register file and are
    /// restored separately (MSI-X via the transport state).
    pub registers: Vec<u32>,
    /// `NUM_BAR_REGS + 1` (7) entries: BAR0..BAR5 then the ROM BAR. Includes
    /// the upper half of 64-bit BARs.
    pub bars: Vec<PciBarSnapshot>,
}

/// Serializable state of a `VirtioPciDevice` transport.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
pub struct VirtioPciTransportState {
    /// Feature selects, queue select, driver status, config generation and the
    /// MSI-X vector assignments (`msix_config`/`msix_queues`).
    pub common_config: VirtioPciCommonConfigState,
    /// Per-queue state in index order; the control queue (if any) is LAST,
    /// exactly as `create_queues` builds it.
    pub queues: Vec<VirtioQueueConfigState>,
    /// MSI-X table entries in vector order (address lo/hi, data, vector_ctl).
    pub msix_table: Vec<MsixTableEntry>,
    /// MSI-X message-control enable bit (guest-visible capability state).
    pub msix_enabled: bool,
    /// MSI-X message-control function-mask bit.
    pub msix_masked: bool,
    /// Guest-programmed configuration space and BAR addresses.
    pub config_space: PciConfigurationState,
    /// Whether the guest had activated the device.
    pub device_activated: bool,
    /// Pending ISR bits. Only bit 0 is architecturally defined; stored as u32
    /// to mirror the MMIO transport even though the runtime field is wider.
    pub interrupt_status: u32,
    /// Per-vector MSI-X pending bits, in vector order. A completion that fires
    /// while a vector is masked sets a pending bit in the interrupt group's
    /// irqfd, which is not represented by the table entries or the enable/mask
    /// flags. Capture it so a restored device does not lose an already-completed
    /// interrupt when the guest unmasks the vector. Empty (all clear) for
    /// snapshots predating this field.
    #[serde(default)]
    pub msix_pending: Vec<bool>,
    /// PCI slot (device number) the transport occupied on its bus. A restored
    /// guest still addresses the device at this slot, so restore refuses a
    /// device recreated at a different one rather than letting configuration
    /// accesses land on the wrong device. `None` for snapshots predating this
    /// field.
    #[serde(default)]
    pub dev_id: Option<u8>,
}

#[cfg(test)]
mod tests {
    use dbs_virtio_devices::persist::VirtioQueueState;

    use super::*;

    #[test]
    fn test_virtio_pci_transport_state_roundtrip() {
        let state = VirtioPciTransportState {
            common_config: VirtioPciCommonConfigState {
                driver_status: 0x0f,
                config_generation: 1,
                device_feature_select: 1,
                driver_feature_select: 1,
                queue_select: 2,
                msix_config: 0,
                msix_queues: vec![1, 2, 3],
            },
            queues: vec![VirtioQueueConfigState {
                index: 0,
                queue: VirtioQueueState {
                    max_size: 256,
                    next_avail: 4,
                    next_used: 4,
                    event_idx_enabled: true,
                    size: 256,
                    ready: true,
                    desc_table: 0x1_0000_1000,
                    avail_ring: 0x2000,
                    used_ring: 0x3000,
                },
            }],
            msix_table: vec![MsixTableEntry {
                msg_addr_lo: 0xfee0_0000,
                msg_addr_hi: 0,
                msg_data: 0x41,
                vector_ctl: 0,
            }],
            msix_enabled: true,
            msix_masked: false,
            config_space: PciConfigurationState {
                registers: vec![0x1234_5678; 64],
                bars: vec![
                    PciBarSnapshot {
                        addr: 0xd000_0000,
                        size: 0x80000,
                        type_: Some(PciBarRegionType::Memory64BitRegion),
                        allocated: true,
                    },
                    PciBarSnapshot {
                        addr: 0,
                        size: 0,
                        type_: Some(PciBarRegionType::Memory64BitRegionUpper),
                        allocated: true,
                    },
                    PciBarSnapshot::default(),
                    PciBarSnapshot::default(),
                    PciBarSnapshot::default(),
                    PciBarSnapshot::default(),
                    PciBarSnapshot::default(),
                ],
            },
            device_activated: true,
            interrupt_status: 0,
            msix_pending: vec![true],
            dev_id: Some(3),
        };

        let json = serde_json::to_string(&state).unwrap();
        let restored: VirtioPciTransportState = serde_json::from_str(&json).unwrap();
        assert_eq!(restored, state);
    }

    #[test]
    fn test_virtio_pci_transport_state_accepts_older_snapshots() {
        let state = VirtioPciTransportState {
            device_activated: true,
            ..Default::default()
        };
        let mut json: serde_json::Value = serde_json::to_value(&state).unwrap();
        // Fields appended after the first release are absent in older files.
        let obj = json.as_object_mut().unwrap();
        obj.remove("msix_pending");
        obj.remove("dev_id");

        let restored: VirtioPciTransportState = serde_json::from_value(json).unwrap();
        assert!(restored.device_activated);
        assert!(restored.msix_pending.is_empty());
        assert_eq!(restored.dev_id, None);
    }
}
