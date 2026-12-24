// Copyright (c) 2026 Ant Group. All rights reserved.
//
// SPDX-License-Identifier: Apache-2.0

//! Shared log of guest-memory ranges written by backend DMA.
//!
//! Some virtio backends write guest RAM from kernel context, asynchronously to
//! every VMM thread: virtio-blk submits `io_uring`/AIO reads whose iovecs point
//! directly into the guest memory mapping, and the kernel copies file data into
//! those pages on an io-wq worker. Neither KVM dirty-log (which only sees vCPU
//! EPT writes) nor soft-dirty (whose visibility of kernel-context writes is not
//! guaranteed) reliably records these pages. A backend therefore records the
//! ranges it is about to write here, and the snapshot dirty tracker unions them
//! into its cumulative bitmap before harvest.
//!
//! The log exists independently of any tracker: devices are activated before
//! tracking is armed, so the log is created up front and enabled/disabled by the
//! VM as tracking is armed/disarmed. Marking is a no-op while disabled, so an
//! untracked VM pays only a single atomic load per async read.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

/// Upper bound on recorded ranges. A long interval between deltas (or a backend
/// left enabled without a tracker) must not grow memory without bound. On
/// overflow the flag is set and further ranges are dropped; harvest then marks
/// every tracked page dirty, which is correct (a full-RAM delta), just larger.
const MAX_RANGES: usize = 1 << 20;

/// A range of guest physical memory about to be written by backend DMA.
///
/// `guest_addr`/`len` are guest physical addresses (not host pointers): the
/// tracker maps them onto its per-region page bitmaps.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DirtyRange {
    /// Start guest physical address.
    pub guest_addr: u64,
    /// Length in bytes.
    pub len: u64,
}

/// Thread-safe log of backend-DMA dirty ranges, shared between backend I/O
/// threads (writers) and the snapshot dirty tracker (reader at harvest).
#[derive(Debug, Default)]
pub struct BackendDirtyLog {
    enabled: AtomicBool,
    overflow: AtomicBool,
    ranges: Mutex<Vec<DirtyRange>>,
}

impl BackendDirtyLog {
    /// Create an empty, disabled log.
    pub fn new() -> Self {
        Self::default()
    }

    /// Enable or disable marking. Flipped by the VM when dirty tracking is
    /// armed/disarmed.
    pub fn set_enabled(&self, enabled: bool) {
        self.enabled.store(enabled, Ordering::SeqCst);
    }

    /// Whether marking is enabled.
    pub fn is_enabled(&self) -> bool {
        self.enabled.load(Ordering::SeqCst)
    }

    /// Record a guest-memory range about to be written by async backend DMA.
    ///
    /// No-op when disabled. On capacity overflow the overflow flag is set and
    /// the range is dropped (harvest degrades to marking everything dirty).
    /// Called from backend I/O threads; batch all segments of one request under
    /// a single lock where possible.
    pub fn mark(&self, guest_addr: u64, len: u64) {
        if !self.enabled.load(Ordering::SeqCst) || len == 0 {
            return;
        }
        let mut ranges = self.ranges.lock().expect("poisoned backend dirty log");
        if ranges.len() >= MAX_RANGES {
            self.overflow.store(true, Ordering::SeqCst);
            return;
        }
        ranges.push(DirtyRange { guest_addr, len });
    }

    /// Take all recorded ranges and the overflow flag, resetting both.
    pub fn drain(&self) -> (Vec<DirtyRange>, bool) {
        let mut ranges = self.ranges.lock().expect("poisoned backend dirty log");
        let taken = std::mem::take(&mut *ranges);
        let overflowed = self.overflow.swap(false, Ordering::SeqCst);
        (taken, overflowed)
    }

    /// Drop all recorded ranges and clear the overflow flag.
    pub fn clear(&self) {
        self.ranges
            .lock()
            .expect("poisoned backend dirty log")
            .clear();
        self.overflow.store(false, Ordering::SeqCst);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_disabled_is_noop() {
        let log = BackendDirtyLog::new();
        log.mark(0x1000, 0x1000);
        let (ranges, overflow) = log.drain();
        assert!(ranges.is_empty());
        assert!(!overflow);
    }

    #[test]
    fn test_mark_drain_roundtrip() {
        let log = BackendDirtyLog::new();
        log.set_enabled(true);
        log.mark(0x1000, 0x2000);
        log.mark(0x8000, 0x1000);
        // Zero-length ranges are ignored.
        log.mark(0x9000, 0);
        let (ranges, overflow) = log.drain();
        assert!(!overflow);
        assert_eq!(
            ranges,
            vec![
                DirtyRange {
                    guest_addr: 0x1000,
                    len: 0x2000
                },
                DirtyRange {
                    guest_addr: 0x8000,
                    len: 0x1000
                },
            ]
        );
        // drain resets.
        let (ranges, overflow) = log.drain();
        assert!(ranges.is_empty());
        assert!(!overflow);
    }

    #[test]
    fn test_overflow() {
        let log = BackendDirtyLog::new();
        log.set_enabled(true);
        for i in 0..(MAX_RANGES as u64 + 10) {
            log.mark(i * 0x1000, 0x1000);
        }
        let (ranges, overflow) = log.drain();
        assert!(overflow);
        assert_eq!(ranges.len(), MAX_RANGES);
        // overflow flag resets after drain.
        let (_, overflow) = log.drain();
        assert!(!overflow);
    }

    #[test]
    fn test_clear() {
        let log = BackendDirtyLog::new();
        log.set_enabled(true);
        log.mark(0x1000, 0x1000);
        log.clear();
        let (ranges, overflow) = log.drain();
        assert!(ranges.is_empty());
        assert!(!overflow);
    }
}
