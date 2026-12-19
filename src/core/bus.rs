//! Single-pass HID bus enumeration and short-lived snapshot caching.

use std::time::{Duration, Instant};

use crate::core::model::DeviceError;

/// Default cache lifetime for a single HID bus enumeration pass.
pub const DEFAULT_BUS_SNAPSHOT_TTL: Duration = Duration::from_millis(500);

/// Pure metadata describing an enumerated HID interface.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HidDeviceInfo {
    pub path: String,
    pub vendor_id: u16,
    pub product_id: u16,
    pub usage_page: u16,
    pub usage: u16,
    pub interface_number: i32,
    pub manufacturer: Option<String>,
    pub product: Option<String>,
    pub serial_number: Option<String>,
}

/// Immutable snapshot of all HID interfaces observed in one scan pass.
#[derive(Debug, Clone)]
pub struct BusSnapshot {
    hid_devices: Vec<HidDeviceInfo>,
    captured_at: Instant,
}

impl BusSnapshot {
    /// Creates a snapshot captured at `Instant::now()`.
    pub fn from_hid_devices(hid_devices: Vec<HidDeviceInfo>) -> Self {
        Self {
            hid_devices,
            captured_at: Instant::now(),
        }
    }

    /// Creates a snapshot with an explicit capture timestamp (useful in tests).
    pub fn with_timestamp(hid_devices: Vec<HidDeviceInfo>, captured_at: Instant) -> Self {
        Self {
            hid_devices,
            captured_at,
        }
    }

    /// Returns all enumerated HID interfaces in this snapshot.
    pub fn hid_devices(&self) -> &[HidDeviceInfo] {
        &self.hid_devices
    }

    /// Returns the timestamp when this snapshot was captured.
    pub fn captured_at(&self) -> Instant {
        self.captured_at
    }

    /// Returns whether the snapshot is still within `ttl` relative to `now`.
    pub fn is_fresh(&self, now: Instant, ttl: Duration) -> bool {
        now.saturating_duration_since(self.captured_at) <= ttl
    }

    /// Filters HID interfaces by VID, PID, and optional `usage_page` / `usage`.
    pub fn find_hid(
        &self,
        vid: u16,
        pid: u16,
        usage_page: Option<u16>,
        usage: Option<u16>,
    ) -> Vec<&HidDeviceInfo> {
        self.hid_devices
            .iter()
            .filter(|dev| {
                dev.vendor_id == vid
                    && dev.product_id == pid
                    && usage_page.is_none_or(|up| dev.usage_page == up)
                    && usage.is_none_or(|u| dev.usage == u)
            })
            .collect()
    }
}

/// Abstraction over physical or mock USB/HID bus enumeration.
pub trait BusScanner: Send {
    /// Scans the bus and returns all currently attached HID interfaces.
    fn scan(&self) -> Result<Vec<HidDeviceInfo>, DeviceError>;
}

/// Caches [`BusSnapshot`] instances for a short TTL to avoid duplicate scans.
pub struct CachedBusScanner<S: BusScanner> {
    scanner: S,
    ttl: Duration,
    cached: Option<BusSnapshot>,
}

impl<S: BusScanner> CachedBusScanner<S> {
    /// Wraps `scanner` with [`DEFAULT_BUS_SNAPSHOT_TTL`].
    pub fn new(scanner: S) -> Self {
        Self::with_ttl(scanner, DEFAULT_BUS_SNAPSHOT_TTL)
    }

    /// Wraps `scanner` with a custom cache TTL.
    pub fn with_ttl(scanner: S, ttl: Duration) -> Self {
        Self {
            scanner,
            ttl,
            cached: None,
        }
    }

    /// Returns a fresh snapshot, reusing the cached one if within TTL.
    pub fn snapshot(&mut self) -> Result<&BusSnapshot, DeviceError> {
        self.snapshot_at(Instant::now())
    }

    /// Returns a snapshot evaluated against an explicit timestamp `now`.
    pub fn snapshot_at(&mut self, now: Instant) -> Result<&BusSnapshot, DeviceError> {
        let reuse = self
            .cached
            .as_ref()
            .is_some_and(|snap| snap.is_fresh(now, self.ttl));
        if !reuse {
            let devices = self.scanner.scan()?;
            self.cached = Some(BusSnapshot::with_timestamp(devices, now));
        }
        self.cached
            .as_ref()
            .ok_or_else(|| DeviceError::Io("bus snapshot cache missing".to_owned()))
    }

    /// Invalidates any cached snapshot and performs a fresh bus scan.
    pub fn snapshot_force(&mut self) -> Result<&BusSnapshot, DeviceError> {
        self.cached = None;
        self.snapshot()
    }

    /// Drops any cached snapshot to release enumerated HID metadata memory immediately.
    pub fn clear(&mut self) {
        self.cached = None;
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    use super::*;

    fn sample_hid(vid: u16, pid: u16, usage_page: u16, usage: u16) -> HidDeviceInfo {
        HidDeviceInfo {
            path: format!("\\\\?\\hid#{vid:04x}&{pid:04x}#{usage_page:04x}"),
            vendor_id: vid,
            product_id: pid,
            usage_page,
            usage,
            interface_number: 2,
            manufacturer: Some("ATK".to_owned()),
            product: Some("ATK A9 Plus".to_owned()),
            serial_number: None,
        }
    }

    struct CountingScanner {
        calls: Arc<AtomicUsize>,
        items: Vec<HidDeviceInfo>,
    }

    impl BusScanner for CountingScanner {
        fn scan(&self) -> Result<Vec<HidDeviceInfo>, DeviceError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(self.items.clone())
        }
    }

    #[test]
    fn find_hid_matches_vid_pid_and_optional_usage() {
        let snapshot = BusSnapshot::from_hid_devices(vec![
            sample_hid(0x373B, 0x1216, 0x0001, 0x0002),
            sample_hid(0x373B, 0x1216, 0xFF02, 0x0002),
            sample_hid(0x3537, 0x1001, 0xFF00, 0x0001),
        ]);

        assert_eq!(snapshot.find_hid(0x373B, 0x1216, None, None).len(), 2);
        let vendor = snapshot.find_hid(0x373B, 0x1216, Some(0xFF02), Some(0x0002));
        assert_eq!(vendor.len(), 1);
        assert_eq!(vendor[0].usage_page, 0xFF02);
        assert!(snapshot
            .find_hid(0x373B, 0x1216, Some(0xFF02), Some(0x0009))
            .is_empty());
    }

    #[test]
    fn cached_scanner_reuses_within_ttl_and_rescans_after_expiry_or_force() {
        let calls = Arc::new(AtomicUsize::new(0));
        let scanner = CountingScanner {
            calls: Arc::clone(&calls),
            items: vec![sample_hid(0x373B, 0x1216, 0xFF02, 0x0002)],
        };
        let mut cached = CachedBusScanner::with_ttl(scanner, Duration::from_millis(500));

        let t0 = Instant::now();
        assert_eq!(cached.snapshot_at(t0).map(|s| s.hid_devices().len()), Ok(1));
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        // Within TTL -> cache hit
        let t1 = t0 + Duration::from_millis(400);
        assert_eq!(cached.snapshot_at(t1).map(|s| s.hid_devices().len()), Ok(1));
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        // Past TTL -> cache miss
        let t2 = t0 + Duration::from_millis(600);
        assert_eq!(cached.snapshot_at(t2).map(|s| s.hid_devices().len()), Ok(1));
        assert_eq!(calls.load(Ordering::SeqCst), 2);

        // Force rescan
        assert_eq!(
            cached.snapshot_force().map(|s| s.hid_devices().len()),
            Ok(1)
        );
        assert_eq!(calls.load(Ordering::SeqCst), 3);

        // Clear releases cache so next lookup rescans even within TTL
        cached.clear();
        assert_eq!(cached.snapshot_at(t2).map(|s| s.hid_devices().len()), Ok(1));
        assert_eq!(calls.load(Ordering::SeqCst), 4);
    }
}
