// Copyright 2026 Ant Group. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Shared snapshot state and helpers for virtio devices (see
//! `crate::snapshot`).

use std::sync::Arc;
use std::time::Duration;

use dbs_device::DeviceIo;
use dbs_virtio_devices::persist::{MmioV2TransportState, VirtioDeviceInfoState};
use dbs_virtio_devices::Error as VirtioError;
use serde_derive::{Deserialize, Serialize};

use super::DbsMmioV2Device;
#[cfg(feature = "host-device")]
use super::DbsVirtioPciDevice;
use dbs_virtio_devices::persist::VirtioDevicePersist;

/// Transport-specific snapshot state of a virtio device.
///
/// The device-class config and the guest-negotiated
/// [`VirtioDeviceInfoState`] are transport-independent; only this part
/// differs between MMIO- and PCI-attached devices.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub enum VirtioTransportState {
    /// virtio-mmio (MMIO v2) transport state.
    Mmio(MmioV2TransportState),
    /// virtio-pci transport state.
    #[cfg(feature = "host-device")]
    Pci(dbs_pci::persist::VirtioPciTransportState),
}

/// Common snapshot state for a virtio device, independent of class and
/// transport: static configuration `C`, the guest-negotiated device
/// state, and the transport state.
///
/// Compatibility policy (see `crate::snapshot`): only append new fields,
/// with `#[serde(default)]`; never remove or repurpose existing ones.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct VirtioDevState<C, S = VirtioDeviceInfoState> {
    /// Static configuration of the device.
    pub config: C,
    /// Device state, as captured by the device's own [`VirtioDevicePersist`]
    /// impl. Defaults to [`VirtioDeviceInfoState`], which is all the device
    /// classes snapshotted today need; a device with durable state of its own
    /// (a balloon's size, virtio-mem's region map) names its own type here.
    pub device_info: S,
    /// Transport state.
    pub transport: VirtioTransportState,
}

/// Capture the device and transport state of a virtio device of concrete
/// type `D`, whichever transport it is attached to.
///
/// Dispatches on the transport: MMIO and (with `host-device`) PCI are
/// supported; a device on neither is refused (see [`VirtioTransportState`]).
pub(crate) fn save_device_state<'a, D>(
    device: &Arc<dyn DeviceIo>,
    args: D::SaveArgs,
) -> std::result::Result<(D::State, VirtioTransportState), VirtioError>
where
    D: VirtioDevicePersist<'a, Error = VirtioError> + 'static,
{
    // Transport dispatch. A device that is neither MMIO- nor PCI-attached is
    // refused rather than silently skipped.
    if let Some(mmio_dev) = device.as_any().downcast_ref::<DbsMmioV2Device>() {
        let device_state = {
            let mut guard = mmio_dev.state();
            let inner = guard
                .get_inner_device_mut()
                .as_any_mut()
                .downcast_mut::<D>()
                .ok_or(VirtioError::InvalidInput)?;
            inner.save_state(args)?
        };
        // A device may update its queues while preparing the snapshot (vsock
        // publishes TRANSPORT_RESET). Capture transport state afterwards.
        let transport = mmio_dev.save_state();
        return Ok((device_state, VirtioTransportState::Mmio(transport)));
    }

    #[cfg(feature = "host-device")]
    if let Some(pci_dev) = device.as_any().downcast_ref::<DbsVirtioPciDevice>() {
        let device_state = {
            let mut guard = pci_dev.device();
            let inner = guard
                .as_any_mut()
                .downcast_mut::<D>()
                .ok_or(VirtioError::InvalidInput)?;
            inner.save_state(args)?
        };
        // Capture transport state after the device save, like MMIO (vsock
        // publishes TRANSPORT_RESET during save). The device guard is dropped
        // before save_state so the transport locks cannot deadlock with it.
        let transport = pci_dev.save_state();
        return Ok((device_state, VirtioTransportState::Pci(transport)));
    }

    Err(VirtioError::InvalidInput)
}

/// Restore the device and transport state of a freshly re-created virtio
/// device of concrete type `D`, replaying device activation if the guest
/// had activated it. Must be called before the vCPUs resume.
///
/// Dispatches on the transport, like [`save_device_state`].
pub(crate) fn restore_device_state<'a, D>(
    device: &Arc<dyn DeviceIo>,
    device_info: &D::State,
    transport: &VirtioTransportState,
    args: D::RestoreArgs,
) -> std::result::Result<(), VirtioError>
where
    D: VirtioDevicePersist<'a, Error = VirtioError> + 'static,
{
    // Transport dispatch, mirroring `save_device_state`.
    match transport {
        VirtioTransportState::Mmio(transport) => {
            let mmio_dev = device
                .as_any()
                .downcast_ref::<DbsMmioV2Device>()
                .ok_or(VirtioError::InvalidInput)?;
            {
                let mut guard = mmio_dev.state();
                let inner = guard
                    .get_inner_device_mut()
                    .as_any_mut()
                    .downcast_mut::<D>()
                    .ok_or(VirtioError::InvalidInput)?;
                // Restore the guest-negotiated device state before the
                // transport state: activation replay reads it.
                inner.restore_state(device_info, args)?;
            }
            mmio_dev.restore_state(transport)
        }
        #[cfg(feature = "host-device")]
        VirtioTransportState::Pci(transport) => {
            let pci_dev = device
                .as_any()
                .downcast_ref::<DbsVirtioPciDevice>()
                .ok_or(VirtioError::InvalidInput)?;
            {
                let mut guard = pci_dev.device();
                let inner = guard
                    .as_any_mut()
                    .downcast_mut::<D>()
                    .ok_or(VirtioError::InvalidInput)?;
                // Restore the guest-negotiated device state first: activation
                // replay reads it. The device guard is dropped before the
                // transport restore, which locks the device again in activate().
                inner.restore_state(device_info, args)?;
            }
            pci_dev.restore_state(transport).map_err(VirtioError::from)
        }
    }
}

/// Quiesce the backend I/O of a virtio device, whichever transport it is on.
///
/// Dispatches on the transport like [`save_device_state`], but calls the
/// transport-independent [`dbs_virtio_devices::VirtioDevice::quiesce_io`] trait
/// method, so PCI and MMIO are covered uniformly. Backends on the shared event
/// loop use the default no-op; virtio-blk drains its dedicated I/O threads.
pub(crate) fn quiesce_device_io(
    device: &Arc<dyn DeviceIo>,
    timeout: Duration,
) -> std::result::Result<(), VirtioError> {
    if let Some(mmio_dev) = device.as_any().downcast_ref::<DbsMmioV2Device>() {
        return mmio_dev.state().get_inner_device().quiesce_io(timeout);
    }
    #[cfg(feature = "host-device")]
    if let Some(pci_dev) = device.as_any().downcast_ref::<DbsVirtioPciDevice>() {
        return pci_dev.device().quiesce_io(timeout);
    }
    Err(VirtioError::InvalidInput)
}

/// Re-enable backend I/O after [`quiesce_device_io`], whichever transport.
/// Best-effort and idempotent.
pub(crate) fn resume_device_io(device: &Arc<dyn DeviceIo>) {
    if let Some(mmio_dev) = device.as_any().downcast_ref::<DbsMmioV2Device>() {
        mmio_dev.state().get_inner_device().resume_io();
        return;
    }
    #[cfg(feature = "host-device")]
    if let Some(pci_dev) = device.as_any().downcast_ref::<DbsVirtioPciDevice>() {
        pci_dev.device().resume_io();
    }
}
