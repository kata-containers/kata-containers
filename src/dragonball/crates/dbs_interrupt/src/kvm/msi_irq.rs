// Copyright (C) 2019 Alibaba Cloud. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Manage virtual device's PCI MSI/PCI MSIx interrupts based on Linux KVM framework.
//!
//! To optimize for performance by avoiding unnecessary locking and state checking, we assume that
//! the caller will take the responsibility to maintain the interrupt states and only issue valid
//! requests to this driver. If the caller doesn't obey the contract, only the current virtual
//! machine will be affected, it shouldn't break the host or other virtual machines.

use super::msi_generic::{create_msi_routing_entries, new_msi_routing_entry, MsiConfig};
use super::*;

pub(super) struct MsiIrq {
    base: InterruptIndex,
    count: InterruptIndex,
    vmfd: Arc<VmFd>,
    irq_routing: Arc<KvmIrqRouting>,
    msi_configs: Vec<MsiConfig>,
    /// Vector indices whose irqfd unregister failed during teardown. Retried
    /// before the next enable: KVM rejects re-registering an eventfd that is
    /// still registered with EBUSY, which would otherwise leave the device
    /// permanently unactivatable.
    pending_unregister: Mutex<Vec<InterruptIndex>>,
}

/// Whether an unregister failure just means the entry is already gone.
///
/// KVM reports EINVAL when no matching irqfd is registered, so such a failure
/// is a completed cleanup rather than something to retry. Treating it as
/// pending would make a repeated teardown block the next enable forever.
fn unregister_already_absent(e: &std::io::Error) -> bool {
    matches!(e.raw_os_error(), Some(libc::EINVAL) | Some(libc::ENOENT))
}

impl MsiIrq {
    pub(super) fn new(
        base: InterruptIndex,
        count: InterruptIndex,
        max_msi_irqs: InterruptIndex,
        vmfd: Arc<VmFd>,
        irq_routing: Arc<KvmIrqRouting>,
    ) -> Result<Self> {
        if count > max_msi_irqs || base >= MAX_IRQS || base + count > MAX_IRQS {
            return Err(std::io::Error::from_raw_os_error(libc::EINVAL));
        }

        let mut msi_configs = Vec::with_capacity(count as usize);
        for _ in 0..count {
            msi_configs.push(MsiConfig::new());
        }

        Ok(MsiIrq {
            base,
            count,
            vmfd,
            irq_routing,
            msi_configs,
            pending_unregister: Mutex::new(Vec::new()),
        })
    }

    /// Retry unregisters a previous teardown could not complete.
    ///
    /// Ones that still fail are kept for a later attempt, and the first failure
    /// is reported so the caller does not enable a group whose registrations
    /// are still partially live.
    fn retry_pending_unregister(&self) -> Result<()> {
        // Safe to unwrap because there's no legal way to break the mutex.
        let mut pending = self.pending_unregister.lock().unwrap();
        if pending.is_empty() {
            return Ok(());
        }
        let mut still_pending = Vec::new();
        let mut first_err = None;
        for i in pending.iter().copied() {
            let irqfd = &self.msi_configs[i as usize].irqfd;
            if let Err(e) = self
                .vmfd
                .unregister_irqfd(irqfd, self.base + i)
                .map_err(from_sys_util_errno)
            {
                if !unregister_already_absent(&e) {
                    still_pending.push(i);
                    if first_err.is_none() {
                        first_err = Some(e);
                    }
                }
            }
        }
        *pending = still_pending;
        match first_err {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }
}

impl InterruptSourceGroup for MsiIrq {
    fn interrupt_type(&self) -> InterruptSourceType {
        InterruptSourceType::MsiIrq
    }

    fn len(&self) -> u32 {
        self.count
    }

    fn base(&self) -> u32 {
        self.base
    }

    fn enable(&self, configs: &[InterruptSourceConfig]) -> Result<()> {
        if configs.len() != self.count as usize {
            return Err(std::io::Error::from_raw_os_error(libc::EINVAL));
        }

        // A previous teardown may have left registrations behind; clear them
        // first, otherwise the register loop below fails with EBUSY.
        self.retry_pending_unregister()?;

        // First add IRQ routings for all the MSI interrupts.
        let entries = create_msi_routing_entries(self.base, configs)?;

        let mut routes_added = true;
        self.irq_routing
            .add(&entries)
            .or_else(|err| match err.kind() {
                // The irq_routing was already restored when the snapshot was restored, so the AlreadyExists error is ignored here.
                std::io::ErrorKind::AlreadyExists => {
                    routes_added = false;
                    Ok(())
                }
                _ => Err(err),
            })?;

        // Then register irqfds to the KVM module. The attempt is transactional:
        // a failure part-way through must not leave the earlier irqfds (or the
        // routes just added) installed, because the manager only marks itself
        // activated after enable() succeeds, so reset() would skip teardown and
        // the leak would survive into every retry.
        for i in 0..self.count {
            let irqfd = &self.msi_configs[i as usize].irqfd;
            if let Err(e) = self
                .vmfd
                .register_irqfd(irqfd, self.base + i)
                .map_err(from_sys_util_errno)
            {
                // Safe to unwrap because there's no legal way to break the mutex.
                let mut pending = self.pending_unregister.lock().unwrap();
                for j in 0..i {
                    let fd = &self.msi_configs[j as usize].irqfd;
                    if let Err(e) = self
                        .vmfd
                        .unregister_irqfd(fd, self.base + j)
                        .map_err(from_sys_util_errno)
                    {
                        // Remember it so the next enable retries the cleanup.
                        if !unregister_already_absent(&e) {
                            pending.push(j);
                        }
                    }
                }
                drop(pending);
                if routes_added {
                    // Best-effort: the vectors are already unregistered, so a
                    // stale route cannot deliver an interrupt.
                    let _ = self.irq_routing.remove(&entries);
                }
                return Err(e);
            }
        }

        Ok(())
    }

    fn disable(&self) -> Result<()> {
        // First unregister all irqfds, so it won't trigger anymore. Attempt
        // every vector even if one fails: bailing out early would leave the
        // remaining vectors registered, and the manager has already cleared
        // `activated`, so nothing would ever retry them and the next enable
        // would fail with EBUSY. Failures are remembered for that retry.
        let mut first_err = None;
        {
            // Safe to unwrap because there's no legal way to break the mutex.
            let mut pending = self.pending_unregister.lock().unwrap();
            pending.clear();
            for i in 0..self.count {
                let irqfd = &self.msi_configs[i as usize].irqfd;
                if let Err(e) = self
                    .vmfd
                    .unregister_irqfd(irqfd, self.base + i)
                    .map_err(from_sys_util_errno)
                {
                    if !unregister_already_absent(&e) {
                        pending.push(i);
                        if first_err.is_none() {
                            first_err = Some(e);
                        }
                    }
                }
            }
        }

        // Then tear down the IRQ routings for all the MSI interrupts. Done even
        // when an unregister failed, so the teardown makes as much progress as
        // it can.
        let mut entries = Vec::with_capacity(self.count as usize);
        for i in 0..self.count {
            // Safe to unwrap because there's no legal way to break the mutex.
            let msicfg = self.msi_configs[i as usize].config.lock().unwrap();
            let entry = new_msi_routing_entry(self.base + i, &msicfg);
            entries.push(entry);
        }
        let route_result = self.irq_routing.remove(&entries);

        match (first_err, route_result) {
            (Some(e), _) => Err(e),
            (None, Err(e)) => Err(e),
            (None, Ok(())) => Ok(()),
        }
    }

    #[allow(irrefutable_let_patterns)]
    fn update(&self, index: InterruptIndex, config: &InterruptSourceConfig) -> Result<()> {
        if index >= self.count {
            return Err(std::io::Error::from_raw_os_error(libc::EINVAL));
        }

        if let InterruptSourceConfig::MsiIrq(ref cfg) = config {
            // Safe to unwrap because there's no legal way to break the mutex.
            let entry = {
                let mut msicfg = self.msi_configs[index as usize].config.lock().unwrap();
                msicfg.high_addr = cfg.high_addr;
                msicfg.low_addr = cfg.low_addr;
                msicfg.data = cfg.data;
                msicfg.device_id = cfg.device_id;
                new_msi_routing_entry(self.base + index, &msicfg)
            };
            self.irq_routing.modify(&entry)
        } else {
            Err(std::io::Error::from_raw_os_error(libc::EINVAL))
        }
    }

    fn notifier(&self, index: InterruptIndex) -> Option<&EventFd> {
        if index >= self.count {
            None
        } else {
            let msi_config = &self.msi_configs[index as usize];
            Some(&msi_config.irqfd)
        }
    }

    fn trigger(&self, index: InterruptIndex) -> Result<()> {
        // Assume that the caller will maintain the interrupt states and only call this function
        // when suitable.
        if index >= self.count {
            return Err(std::io::Error::from_raw_os_error(libc::EINVAL));
        }
        let msi_config = &self.msi_configs[index as usize];
        msi_config.irqfd.write(1)
    }

    fn mask(&self, index: InterruptIndex) -> Result<()> {
        if index >= self.count {
            return Err(std::io::Error::from_raw_os_error(libc::EINVAL));
        }

        let irqfd = &self.msi_configs[index as usize].irqfd;
        self.vmfd
            .unregister_irqfd(irqfd, self.base + index)
            .map_err(from_sys_util_errno)?;

        Ok(())
    }

    fn unmask(&self, index: InterruptIndex) -> Result<()> {
        if index >= self.count {
            return Err(std::io::Error::from_raw_os_error(libc::EINVAL));
        }

        let irqfd = &self.msi_configs[index as usize].irqfd;
        self.vmfd
            .register_irqfd(irqfd, self.base + index)
            .map_err(from_sys_util_errno)?;

        Ok(())
    }

    fn get_pending_state(&self, index: InterruptIndex) -> bool {
        if index >= self.count {
            return false;
        }

        // Peak the EventFd.count by reading and writing back.
        // The irqfd must be in NON-BLOCKING mode.
        let irqfd = &self.msi_configs[index as usize].irqfd;
        match irqfd.read() {
            Err(_) => false,
            Ok(count) => {
                if count != 0 && irqfd.write(count).is_err() {
                    // Hope the caller will handle the pending state corrrectly,
                    // then no interrupt will be lost.
                    // Really no way to recover here!
                }
                count != 0
            }
        }
    }
}

#[cfg(target_arch = "x86_64")]
#[cfg(test)]
mod test {
    use super::*;
    use crate::manager::tests::create_vm_fd;
    use test_utils::skip_if_kvm_unaccessable;

    #[test]
    #[allow(unreachable_patterns)]
    fn test_msi_interrupt_group() {
        skip_if_kvm_unaccessable!();
        let vmfd = Arc::new(create_vm_fd());
        vmfd.create_irq_chip().unwrap();

        let rounting = Arc::new(KvmIrqRouting::new(vmfd.clone()));
        rounting.initialize(false).unwrap();

        let base = 168;
        let count = 32;
        let group = MsiIrq::new(
            base,
            count,
            DEFAULT_MAX_MSI_IRQS_PER_DEVICE,
            vmfd.clone(),
            rounting.clone(),
        )
        .unwrap();
        let mut msi_fds = Vec::with_capacity(count as usize);

        match group.interrupt_type() {
            InterruptSourceType::MsiIrq => {}
            _ => {
                panic!();
            }
        }

        for _ in 0..count {
            let msi_source_config = MsiIrqSourceConfig {
                high_addr: 0x1234,
                low_addr: 0x5678,
                data: 0x9876,
                msg_ctl: 0x6789,
                device_id: None,
            };
            msi_fds.push(InterruptSourceConfig::MsiIrq(msi_source_config));
        }

        group.enable(&msi_fds).unwrap();
        assert_eq!(group.len(), count);
        assert_eq!(group.base(), base);

        for i in 0..count {
            let msi_source_config = MsiIrqSourceConfig {
                high_addr: i + 0x1234,
                low_addr: i + 0x5678,
                data: i + 0x9876,
                msg_ctl: i + 0x6789,
                device_id: None,
            };
            group.notifier(i).unwrap().write(1).unwrap();
            group.trigger(i).unwrap();
            group
                .update(0, &InterruptSourceConfig::MsiIrq(msi_source_config))
                .unwrap();
        }
        assert!(group.trigger(33).is_err());
        group.disable().unwrap();

        assert!(MsiIrq::new(
            base,
            DEFAULT_MAX_MSI_IRQS_PER_DEVICE + 1,
            DEFAULT_MAX_MSI_IRQS_PER_DEVICE,
            vmfd.clone(),
            rounting.clone()
        )
        .is_err());
        assert!(MsiIrq::new(1100, 1, DEFAULT_MAX_MSI_IRQS_PER_DEVICE, vmfd, rounting).is_err());
    }

    fn msi_configs(count: u32) -> Vec<InterruptSourceConfig> {
        (0..count)
            .map(|i| {
                InterruptSourceConfig::MsiIrq(MsiIrqSourceConfig {
                    high_addr: 0,
                    low_addr: 0xfee0_0000 | (i << 12),
                    data: 0x40 + i,
                    msg_ctl: 0,
                    device_id: None,
                })
            })
            .collect()
    }

    #[test]
    fn test_msi_group_enable_disable_enable() {
        skip_if_kvm_unaccessable!();
        let vmfd = Arc::new(create_vm_fd());
        vmfd.create_irq_chip().unwrap();
        let routing = Arc::new(KvmIrqRouting::new(vmfd.clone()));
        routing.initialize(false).unwrap();

        let base = 200;
        let count = 4;
        let group =
            MsiIrq::new(base, count, DEFAULT_MAX_MSI_IRQS_PER_DEVICE, vmfd, routing).unwrap();
        let configs = msi_configs(count);

        // A teardown/enable cycle must be repeatable: the second enable would
        // fail with EBUSY if disable left any irqfd registered.
        for _ in 0..3 {
            group.enable(&configs).unwrap();
            assert!(group.pending_unregister.lock().unwrap().is_empty());
            group.disable().unwrap();
            assert!(group.pending_unregister.lock().unwrap().is_empty());
        }
    }

    #[test]
    fn test_msi_group_repeated_disable_stays_enableable() {
        skip_if_kvm_unaccessable!();
        let vmfd = Arc::new(create_vm_fd());
        vmfd.create_irq_chip().unwrap();
        let routing = Arc::new(KvmIrqRouting::new(vmfd.clone()));
        routing.initialize(false).unwrap();

        let base = 240;
        let count = 4;
        let group =
            MsiIrq::new(base, count, DEFAULT_MAX_MSI_IRQS_PER_DEVICE, vmfd, routing).unwrap();
        let configs = msi_configs(count);

        // Tearing down a group that was never enabled, and repeating the
        // teardown, unregisters entries that are already gone. KVM reports
        // EINVAL for those; recording them as pending cleanup would make
        // every later enable fail on a retry that can never succeed.
        group.disable().unwrap();
        assert!(group.pending_unregister.lock().unwrap().is_empty());

        group.enable(&configs).unwrap();
        group.disable().unwrap();
        group.disable().unwrap();
        assert!(group.pending_unregister.lock().unwrap().is_empty());
        group.enable(&configs).unwrap();
        group.disable().unwrap();
    }

    #[test]
    fn test_msi_group_enable_rejects_wrong_config_count() {
        skip_if_kvm_unaccessable!();
        let vmfd = Arc::new(create_vm_fd());
        vmfd.create_irq_chip().unwrap();
        let routing = Arc::new(KvmIrqRouting::new(vmfd.clone()));
        routing.initialize(false).unwrap();

        let group = MsiIrq::new(280, 4, DEFAULT_MAX_MSI_IRQS_PER_DEVICE, vmfd, routing).unwrap();
        assert!(group.enable(&msi_configs(3)).is_err());
        // Nothing was installed, so the group is still usable.
        group.enable(&msi_configs(4)).unwrap();
        group.disable().unwrap();
    }
}
