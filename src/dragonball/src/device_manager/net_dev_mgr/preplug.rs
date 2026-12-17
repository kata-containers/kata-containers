// Copyright 2026 Kata Contributors
// SPDX-License-Identifier: Apache-2.0

//! Bind a preplugged virtio-net interface to the sandbox TAP and MAC.
//! Ordinary checkpoints keep their saved MAC and may use an unnamed TAP.

use dbs_utils::net::{self, MacAddr};

use super::NetworkDeviceError::SnapshotMismatch;
use super::{
    Backend, NetworkDeviceError, NetworkDeviceMgr, NetworkDeviceMgrState, NetworkInterfaceConfig,
    VirtioConfig,
};
use crate::config_manager::ConfigItem;

impl VirtioConfig {
    fn preplugged_tap_index(&self, is_hotplug: bool) -> Result<Option<u32>, NetworkDeviceError> {
        if !self.preplugged || is_hotplug {
            return Ok(None);
        }

        let name = self.host_dev_name.as_str();
        nix::net::if_::if_nametoindex(name)
            .map(Some)
            .map_err(|err| SnapshotMismatch(format!("TAP {name:?}: {err}")))
    }

    pub(super) fn open_tap(&self, is_hotplug: bool) -> Result<net::Tap, NetworkDeviceError> {
        let name = self.host_dev_name.as_str();
        // TUNSETIFF can create a replacement if the sandbox TAP disappears.
        let expected = self.preplugged_tap_index(is_hotplug)?;
        let tap = net::Tap::open_single_queue(name)
            .map_err(|err| NetworkDeviceError::OpenTap(name.to_owned(), err))?;
        if self.preplugged_tap_index(is_hotplug)? != expected {
            return Err(SnapshotMismatch(format!(
                "TAP {name:?} changed during restore"
            )));
        }
        Ok(tap)
    }
}

impl NetworkDeviceMgr {
    pub(super) fn check_interface_count(
        &self,
        state: &NetworkDeviceMgrState,
    ) -> Result<(), NetworkDeviceError> {
        let (expected, actual) = (state.devices.len(), self.info_list.len());
        if expected != actual {
            return Err(SnapshotMismatch(format!(
                "expected {expected} interfaces, got {actual}"
            )));
        }
        Ok(())
    }
}

impl NetworkInterfaceConfig {
    /// Check the queue size and select a replacement MAC only for a template NIC.
    pub(super) fn restore_mac(&self, saved: &Self) -> Result<Option<&MacAddr>, NetworkDeviceError> {
        let id = self.id();
        let (expected, actual) = (saved.queue_size(), self.queue_size());
        if expected != actual {
            return Err(SnapshotMismatch(format!(
                "{id} queue size: expected {expected}, got {actual}"
            )));
        }
        if !matches!(&self.backend, Backend::Virtio(net) if net.preplugged) {
            return Ok(None);
        }
        let mac = self
            .guest_mac()
            .ok_or_else(|| SnapshotMismatch(format!("{id} requires a guest MAC")))?;
        Ok(Some(mac))
    }
}

#[cfg(test)]
mod tests {
    use super::super::DEFAULT_QUEUE_SIZE;
    use super::*;

    #[test]
    fn test_template_network_restore() {
        let saved = NetworkInterfaceConfig::default();
        let mut sandbox = NetworkInterfaceConfig {
            backend: Backend::Virtio(VirtioConfig {
                iface_id: "eth0".into(),
                host_dev_name: "tap0".into(),
                preplugged: true,
                ..Default::default()
            }),
            guest_mac: Some(MacAddr::from_bytes(&[2, 0, 0, 0, 0, 2]).unwrap()),
            queue_size: Some(128),
            ..Default::default()
        };
        assert!(sandbox.restore_mac(&saved).is_err());
        sandbox.queue_size = Some(DEFAULT_QUEUE_SIZE);
        assert_eq!(sandbox.restore_mac(&saved).unwrap(), sandbox.guest_mac());
        sandbox.guest_mac = None;
        assert!(sandbox.restore_mac(&saved).is_err());
    }

    #[test]
    fn test_unnamed_tap_restore() {
        let mut net = VirtioConfig::default();
        let checkpoint = NetworkInterfaceConfig {
            backend: Backend::Virtio(net.clone()),
            ..Default::default()
        };
        assert_eq!(checkpoint.restore_mac(&checkpoint).unwrap(), None);
        assert_eq!(net.preplugged_tap_index(false).unwrap(), None);

        net.preplugged = true;
        assert_eq!(net.preplugged_tap_index(true).unwrap(), None);
        assert!(matches!(net.open_tap(false), Err(SnapshotMismatch(_))));
        net.host_dev_name = format!("tap-{}", std::process::id());
        assert!(matches!(net.open_tap(false), Err(SnapshotMismatch(_))));
    }
}
