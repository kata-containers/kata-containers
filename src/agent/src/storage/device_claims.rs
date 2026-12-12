// Copyright (c) 2026 Microsoft Corporation
//
// SPDX-License-Identifier: Apache-2.0
//

use anyhow::{anyhow, bail, Result};
use kata_sys_util::device::block_device_dependencies;
use kata_types::mount::StorageDevice;
use oci_spec::runtime::{LinuxDevice, LinuxDeviceType};
use slog::Logger;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

#[derive(Debug, Default, Clone)]
pub(crate) struct BlockDeviceClaims(Arc<Mutex<Claims>>);

#[derive(Debug, Default)]
struct Claims {
    next_id: u64,
    entries: HashMap<u64, (bool, HashSet<PathBuf>)>,
}

#[derive(Debug)]
pub(crate) struct BlockDeviceClaim {
    claims: BlockDeviceClaims,
    id: u64,
    logger: Logger,
}

impl BlockDeviceClaims {
    pub fn raw(
        &self,
        devices: &[LinuxDevice],
        sysfs: &Path,
        logger: &Logger,
    ) -> Result<Option<BlockDeviceClaim>> {
        let mut dependencies = HashSet::new();
        for device in devices.iter().filter(|dev| dev.typ() == LinuxDeviceType::B) {
            dependencies.extend(block_device_dependencies(
                &format!("{}:{}", device.major(), device.minor()),
                sysfs,
            )?);
        }
        if dependencies.is_empty() {
            return Ok(None);
        }
        self.reserve(dependencies, true, logger).map(Some)
    }

    pub fn storage(&self, number: &str, sysfs: &Path, logger: &Logger) -> Result<BlockDeviceClaim> {
        let dependencies = block_device_dependencies(number, sysfs)?;
        if dependencies.is_empty() {
            bail!("cannot resolve block storage identity {number}");
        }
        self.reserve(dependencies, false, logger)
    }

    fn reserve(
        &self,
        dependencies: HashSet<PathBuf>,
        raw: bool,
        logger: &Logger,
    ) -> Result<BlockDeviceClaim> {
        let mut claims = self
            .0
            .lock()
            .map_err(|error| anyhow!("block claim registry: {error}"))?;
        if claims
            .entries
            .values()
            .any(|(other_raw, other)| *other_raw != raw && !dependencies.is_disjoint(other))
        {
            bail!("block device is reserved for incompatible raw or filesystem access");
        }
        let id = claims.next_id;
        claims.next_id = id
            .checked_add(1)
            .ok_or_else(|| anyhow!("block claim IDs exhausted"))?;
        claims.entries.insert(id, (raw, dependencies));
        Ok(BlockDeviceClaim {
            claims: self.clone(),
            id,
            logger: logger.clone(),
        })
    }
}

impl Drop for BlockDeviceClaim {
    fn drop(&mut self) {
        match self.claims.0.lock() {
            Ok(mut claims) => {
                claims.entries.remove(&self.id);
            }
            Err(error) => error!(self.logger, "failed to release block claim"; "error" => ?error),
        }
    }
}

struct ClaimedStorage {
    device: Arc<dyn StorageDevice>,
    claim: Mutex<Option<BlockDeviceClaim>>,
}

impl StorageDevice for ClaimedStorage {
    fn path(&self) -> Option<&str> {
        self.device.path()
    }

    fn cleanup(&self) -> Result<()> {
        self.device.cleanup()?;
        self.claim
            .lock()
            .map_err(|error| anyhow!("block claim cleanup: {error}"))?
            .take();
        Ok(())
    }
}

pub(super) fn protect(
    device: Arc<dyn StorageDevice>,
    claim: Option<BlockDeviceClaim>,
) -> Arc<dyn StorageDevice> {
    match claim {
        None => device,
        Some(claim) => Arc::new(ClaimedStorage {
            device,
            claim: Mutex::new(Some(claim)),
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn concurrent_raw_and_filesystem_acquisitions_cannot_both_succeed() {
        let claims = BlockDeviceClaims::default();
        let barrier = std::sync::Barrier::new(2);
        let logger = Logger::root(slog::Discard, o!());
        std::thread::scope(|scope| {
            let handles: Vec<_> = [false, true]
                .iter()
                .copied()
                .map(|raw| {
                    let claims = &claims;
                    let barrier = &barrier;
                    let logger = &logger;
                    scope.spawn(move || {
                        let result =
                            claims.reserve(HashSet::from([PathBuf::from("/disk")]), raw, logger);
                        barrier.wait();
                        result.is_ok()
                    })
                })
                .collect();
            assert_eq!(
                handles
                    .into_iter()
                    .map(|handle| handle.join().unwrap())
                    .filter(|success| *success)
                    .count(),
                1
            );
        });
    }

    #[test]
    fn filesystem_claim_survives_failed_cleanup_but_not_successful_cleanup() {
        use std::sync::atomic::{AtomicBool, Ordering};
        struct Device(Arc<AtomicBool>);
        impl StorageDevice for Device {
            fn path(&self) -> Option<&str> {
                None
            }
            fn cleanup(&self) -> Result<()> {
                if self.0.load(Ordering::SeqCst) {
                    bail!("injected cleanup failure");
                }
                Ok(())
            }
        }
        let claims = BlockDeviceClaims::default();
        let logger = Logger::root(slog::Discard, o!());
        let dependencies = HashSet::from([PathBuf::from("/disk")]);
        let claim = claims
            .reserve(dependencies.clone(), false, &logger)
            .unwrap();
        let fail = Arc::new(AtomicBool::new(true));
        let device = protect(Arc::new(Device(fail.clone())), Some(claim));
        assert!(device.cleanup().is_err());
        assert!(claims.reserve(dependencies.clone(), true, &logger).is_err());
        fail.store(false, Ordering::SeqCst);
        device.cleanup().unwrap();
        claims.reserve(dependencies, true, &logger).unwrap();
    }

    #[test]
    fn pending_and_live_claims_exclude_related_devices_but_not_unrelated_raw_volumes() {
        let root = tempfile::tempdir().unwrap();
        let sysfs = root.path().canonicalize().unwrap();
        let disk = sysfs.join("devices/disk");
        let partition = disk.join("partition");
        let spare = sysfs.join("devices/spare");
        std::fs::create_dir_all(&partition).unwrap();
        std::fs::create_dir_all(&spare).unwrap();
        std::fs::create_dir_all(sysfs.join("dev/block")).unwrap();
        std::fs::write(partition.join("partition"), "1").unwrap();
        for (number, target) in [("8:0", &disk), ("8:1", &partition), ("8:16", &spare)] {
            std::os::unix::fs::symlink(target, sysfs.join("dev/block").join(number)).unwrap();
        }
        let device = |minor| {
            oci_spec::runtime::LinuxDeviceBuilder::default()
                .path("/dev/workload")
                .typ(LinuxDeviceType::B)
                .major(8i64)
                .minor(minor)
                .build()
                .unwrap()
        };
        let claims = BlockDeviceClaims::default();
        let logger = Logger::root(slog::Discard, o!());
        let pending = claims.storage("8:1", &sysfs, &logger).unwrap();
        assert!(claims.raw(&[device(0)], &sysfs, &logger).is_err());
        let unrelated = claims.raw(&[device(16)], &sysfs, &logger).unwrap();
        drop(pending);
        let raw = claims.raw(&[device(0)], &sysfs, &logger).unwrap();
        assert!(claims.storage("8:1", &sysfs, &logger).is_err());
        drop(raw);
        claims.storage("8:1", &sysfs, &logger).unwrap();
        drop(unrelated);
    }
}
