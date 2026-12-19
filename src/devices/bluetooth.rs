//! Standard Bluetooth (Classic PnP + BLE GATT) device provider.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use crate::config::{AppConfig, BluetoothConfig};
use crate::core::bus::BusSnapshot;
use crate::core::model::{
    BatteryLevel, ConnectionType, DeviceError, DeviceSnapshot, DeviceType, PowerState,
};
use crate::core::provider::{DeviceHandle, DeviceProvider, UpdateCapability};
use crate::platform::bluetooth_notify::BluetoothPushRegistry;
use crate::protocols::bluetooth::{
    format_mac_colon, infer_device_type, normalize_mac, read_ble_gatt_battery,
    scan_bluetooth_devices, BluetoothBatterySource, BluetoothDeviceInfo, BluetoothTransportKind,
};

/// Injectable Bluetooth dual-channel scanner callback (for tests).
pub type BluetoothScannerFn = Arc<dyn Fn() -> Vec<BluetoothDeviceInfo> + Send + Sync>;

/// Injectable BLE GATT battery reader callback taking `ble_device_id` (for tests).
pub type BleBatteryReaderFn = Arc<dyn Fn(&str) -> Result<Option<u8>, DeviceError> + Send + Sync>;

#[derive(Debug, Default)]
struct SharedScanState {
    seq: u64,
    devices: HashMap<String, BluetoothDeviceInfo>,
}

/// Discovers connected standard Bluetooth peripherals (Classic BT PnP + BLE GATT).
pub struct BluetoothProvider {
    config: BluetoothConfig,
    aliases: HashMap<String, String>,
    scanner: BluetoothScannerFn,
    ble_reader: BleBatteryReaderFn,
    push_registry: Arc<BluetoothPushRegistry>,
    scan_state: Arc<Mutex<SharedScanState>>,
}

impl BluetoothProvider {
    /// Creates a [`BluetoothProvider`] wired to live Windows PnP + WinRT BLE GATT APIs.
    pub fn from_config(config: &AppConfig) -> Self {
        Self::from_config_with_push(config, Arc::new(BluetoothPushRegistry::new()))
    }

    /// Creates a [`BluetoothProvider`] sharing a [`BluetoothPushRegistry`] with background watchers.
    pub fn from_config_with_push(
        config: &AppConfig,
        push_registry: Arc<BluetoothPushRegistry>,
    ) -> Self {
        Self::with_scanners_and_push(
            config,
            Arc::new(scan_bluetooth_devices),
            Arc::new(read_ble_gatt_battery),
            push_registry,
        )
    }

    /// Creates a [`BluetoothProvider`] with injectable scanner and BLE GATT reader for tests.
    pub fn with_scanners(
        config: &AppConfig,
        scanner: BluetoothScannerFn,
        ble_reader: BleBatteryReaderFn,
    ) -> Self {
        Self::with_scanners_and_push(
            config,
            scanner,
            ble_reader,
            Arc::new(BluetoothPushRegistry::new()),
        )
    }

    /// Creates a [`BluetoothProvider`] with injectable scanners and a shared push registry.
    pub fn with_scanners_and_push(
        config: &AppConfig,
        scanner: BluetoothScannerFn,
        ble_reader: BleBatteryReaderFn,
        push_registry: Arc<BluetoothPushRegistry>,
    ) -> Self {
        let aliases = config
            .aliases
            .iter()
            .map(|(k, v)| {
                let normalized_key =
                    normalize_mac(k).unwrap_or_else(|| k.trim().to_ascii_lowercase());
                (normalized_key, v.clone())
            })
            .collect();

        Self {
            config: config.bluetooth.clone(),
            aliases,
            scanner,
            ble_reader,
            push_registry,
            scan_state: Arc::new(Mutex::new(SharedScanState::default())),
        }
    }

    fn resolve_name(&self, id: &str, mac: &str, raw_name: &str) -> String {
        let colon_mac = format_mac_colon(mac).to_ascii_lowercase();
        let name_lower = raw_name.trim().to_ascii_lowercase();
        if let Some(alias) = self
            .aliases
            .get(&id.to_ascii_lowercase())
            .or_else(|| self.aliases.get(mac))
            .or_else(|| self.aliases.get(&colon_mac))
            .or_else(|| self.aliases.get(&name_lower))
        {
            return alias.clone();
        }
        raw_name.to_owned()
    }
}

impl DeviceProvider for BluetoothProvider {
    fn name(&self) -> &'static str {
        "bluetooth"
    }

    fn uses_event_driven_discovery(&self) -> bool {
        self.push_registry.is_watcher_active()
    }

    fn discover(&self, _bus: &BusSnapshot) -> Vec<Box<dyn DeviceHandle>> {
        if !self.config.enabled {
            return Vec::new();
        }

        let scanned = (self.scanner)();
        let mut by_mac = HashMap::new();
        let mut handles: Vec<Box<dyn DeviceHandle>> = Vec::new();

        for dev in scanned {
            if !dev.connected || dev.battery_percent.is_none() {
                continue;
            }
            let id = format!("bt:{}", dev.mac);
            if self.config.is_ignored(&id, &dev.mac, &dev.name) {
                continue;
            }
            by_mac.insert(dev.mac.clone(), dev.clone());

            let name = self.resolve_name(&id, &dev.mac, &dev.name);
            let device_type = self
                .config
                .resolve_device_type(&id, &dev.mac, &dev.name)
                .unwrap_or_else(|| {
                    infer_device_type(dev.class_of_device, dev.ble_appearance, &dev.name)
                });
            let connection = match dev.transport {
                BluetoothTransportKind::Classic => ConnectionType::BluetoothClassic,
                BluetoothTransportKind::Ble => ConnectionType::Bluetooth,
            };

            handles.push(Box::new(BluetoothDeviceHandle {
                id,
                mac: dev.mac,
                name,
                device_type,
                connection,
                battery_source: dev.battery_source,
                scanner: Arc::clone(&self.scanner),
                ble_reader: Arc::clone(&self.ble_reader),
                push_registry: Arc::clone(&self.push_registry),
                scan_state: Arc::clone(&self.scan_state),
                last_seen_seq: 0,
            }));
        }

        if let Ok(mut guard) = self.scan_state.lock() {
            guard.seq = guard.seq.wrapping_add(1);
            guard.devices = by_mac;
        }

        handles
    }
}

struct BluetoothDeviceHandle {
    id: String,
    mac: String,
    name: String,
    device_type: DeviceType,
    connection: ConnectionType,
    battery_source: Option<BluetoothBatterySource>,
    scanner: BluetoothScannerFn,
    ble_reader: BleBatteryReaderFn,
    push_registry: Arc<BluetoothPushRegistry>,
    scan_state: Arc<Mutex<SharedScanState>>,
    last_seen_seq: u64,
}

impl DeviceHandle for BluetoothDeviceHandle {
    fn id(&self) -> &str {
        &self.id
    }

    fn display_name(&self) -> &str {
        &self.name
    }

    fn device_type(&self) -> DeviceType {
        self.device_type
    }

    fn update_capability(&self) -> UpdateCapability {
        if self
            .push_registry
            .is_push_capable(&self.mac, self.battery_source)
        {
            UpdateCapability::PushCapable
        } else {
            UpdateCapability::PollRequired
        }
    }

    fn poll(&mut self) -> Result<DeviceSnapshot, DeviceError> {
        // Consume the snapshot captured during the current poll cycle's `discover()` if fresh;
        // otherwise perform a direct scan (e.g. when `poll()` is invoked standalone in tests).
        let cached_info = {
            let guard = self
                .scan_state
                .lock()
                .map_err(|_| DeviceError::Io("bluetooth scan state poisoned".to_owned()))?;
            if guard.seq != self.last_seen_seq {
                self.last_seen_seq = guard.seq;
                Some(guard.devices.get(&self.mac).cloned())
            } else {
                None
            }
        };

        let info = match cached_info {
            Some(maybe_dev) => maybe_dev.ok_or(DeviceError::Disconnected)?,
            None => {
                if self
                    .push_registry
                    .is_push_capable(&self.mac, self.battery_source)
                {
                    if let Some(pushed_pct) = self.push_registry.latest_pushed_battery(&self.mac) {
                        return Ok(DeviceSnapshot {
                            id: self.id.clone(),
                            name: self.name.clone(),
                            device_type: self.device_type,
                            connection: self.connection,
                            level: BatteryLevel::from_percent_clamped(pushed_pct),
                            state: PowerState::Discharging,
                            voltage_mv: None,
                            last_updated: Instant::now(),
                        });
                    }
                }
                let scanned = (self.scanner)();
                let mut found: Option<BluetoothDeviceInfo> = None;
                let mut map = HashMap::new();
                for dev in scanned {
                    if dev.mac == self.mac {
                        found = Some(dev.clone());
                    }
                    if dev.connected && dev.battery_percent.is_some() {
                        map.insert(dev.mac.clone(), dev);
                    }
                }
                if let Ok(mut guard) = self.scan_state.lock() {
                    guard.seq = guard.seq.wrapping_add(1);
                    self.last_seen_seq = guard.seq;
                    guard.devices = map;
                }
                let mut dev = found.ok_or(DeviceError::Disconnected)?;
                if dev.connected {
                    if let Some(ref ble_id) = dev.ble_device_id {
                        match (self.ble_reader)(ble_id) {
                            Ok(Some(pct)) => dev.battery_percent = Some(pct.min(100)),
                            Ok(None) => {}
                            Err(DeviceError::Disconnected) => {
                                return Err(DeviceError::Disconnected)
                            }
                            Err(_) => {}
                        }
                    }
                }
                dev
            }
        };

        if !info.connected {
            return Err(DeviceError::Disconnected);
        }

        let level = info
            .battery_percent
            .map_or(BatteryLevel::Unknown, BatteryLevel::from_percent_clamped);

        Ok(DeviceSnapshot {
            id: self.id.clone(),
            name: self.name.clone(),
            device_type: self.device_type,
            connection: self.connection,
            level,
            state: PowerState::Discharging,
            voltage_mv: None,
            last_updated: Instant::now(),
        })
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use crate::protocols::bluetooth::BluetoothBatterySource;

    use super::*;

    fn mk_bt(
        mac: &str,
        name: &str,
        transport: BluetoothTransportKind,
        connected: bool,
        battery: Option<u8>,
        cod: Option<u32>,
        appearance: Option<u16>,
    ) -> BluetoothDeviceInfo {
        BluetoothDeviceInfo {
            mac: mac.to_owned(),
            name: name.to_owned(),
            transport,
            connected,
            battery_percent: battery,
            battery_source: battery.map(|_| BluetoothBatterySource::Pnp),
            class_of_device: cod,
            ble_appearance: appearance,
            ble_device_id: if transport == BluetoothTransportKind::Ble {
                Some(format!("ble#{mac}"))
            } else {
                None
            },
        }
    }

    #[test]
    fn discovers_connected_battery_devices_and_filters_disconnected_or_empty() {
        let config = AppConfig::default();
        let scanner: BluetoothScannerFn = Arc::new(|| {
            vec![
                mk_bt(
                    "aabbccddeeff",
                    "Sony WH-1000XM5",
                    BluetoothTransportKind::Classic,
                    true,
                    Some(85),
                    Some(0x240404),
                    None,
                ),
                mk_bt(
                    "112233445566",
                    "MX Master 3S",
                    BluetoothTransportKind::Ble,
                    true,
                    Some(42),
                    None,
                    Some(0x03C2),
                ),
                mk_bt(
                    "778899001122",
                    "Disconnected Buds",
                    BluetoothTransportKind::Classic,
                    false,
                    Some(60),
                    Some(0x240404),
                    None,
                ),
                mk_bt(
                    "334455667788",
                    "No Battery Speaker",
                    BluetoothTransportKind::Classic,
                    true,
                    None,
                    Some(0x240414),
                    None,
                ),
            ]
        });
        let ble_reader: BleBatteryReaderFn = Arc::new(|_| Ok(None));

        let provider = BluetoothProvider::with_scanners(&config, scanner, ble_reader);
        let bus = BusSnapshot::from_hid_devices(Vec::new());
        let mut handles = provider.discover(&bus);

        assert_eq!(handles.len(), 2);

        let s0 = handles[0].poll().expect("classic headset poll");
        assert_eq!(s0.id, "bt:aabbccddeeff");
        assert_eq!(s0.device_type, DeviceType::Headset);
        assert_eq!(s0.connection, ConnectionType::BluetoothClassic);
        assert_eq!(s0.level, BatteryLevel::Percent(85));

        let s1 = handles[1].poll().expect("ble mouse poll");
        assert_eq!(s1.id, "bt:112233445566");
        assert_eq!(s1.device_type, DeviceType::Mouse);
        assert_eq!(s1.connection, ConnectionType::Bluetooth);
        assert_eq!(s1.level, BatteryLevel::Percent(42));
    }

    #[test]
    fn respects_enabled_ignored_aliases_and_device_type_overrides() {
        let mut config = AppConfig::default();
        config
            .bluetooth
            .ignored_devices
            .push("AA:BB:CC:DD:EE:FF".to_owned());
        config
            .bluetooth
            .device_types
            .insert("11:22:33:44:55:66".to_owned(), "keyboard".to_owned());
        config
            .aliases
            .insert("11:22:33:44:55:66".to_owned(), "工作键盘".to_owned());

        let scanner: BluetoothScannerFn = Arc::new(|| {
            vec![
                mk_bt(
                    "aabbccddeeff",
                    "Ignored Mouse",
                    BluetoothTransportKind::Ble,
                    true,
                    Some(50),
                    None,
                    Some(0x03C2),
                ),
                mk_bt(
                    "112233445566",
                    "Generic HID",
                    BluetoothTransportKind::Ble,
                    true,
                    Some(77),
                    None,
                    None,
                ),
            ]
        });
        let ble_reader: BleBatteryReaderFn = Arc::new(|_| Ok(None));

        let provider =
            BluetoothProvider::with_scanners(&config, scanner.clone(), ble_reader.clone());
        let bus = BusSnapshot::from_hid_devices(Vec::new());
        let mut handles = provider.discover(&bus);
        assert_eq!(handles.len(), 1);
        let snap = handles[0].poll().expect("poll overridden keyboard");
        assert_eq!(snap.name, "工作键盘");
        assert_eq!(snap.device_type, DeviceType::Keyboard);
        assert_eq!(snap.level, BatteryLevel::Percent(77));

        config.bluetooth.enabled = false;
        let disabled = BluetoothProvider::with_scanners(&config, scanner, ble_reader);
        assert!(disabled.discover(&bus).is_empty());
    }

    #[test]
    fn avoids_double_scan_within_cycle_and_reports_disconnect_on_subsequent_poll() {
        let scan_count = Arc::new(AtomicUsize::new(0));
        let scan_count_cl = Arc::clone(&scan_count);
        let scanner: BluetoothScannerFn = Arc::new(move || {
            let call = scan_count_cl.fetch_add(1, Ordering::SeqCst);
            if call == 0 {
                vec![mk_bt(
                    "112233445566",
                    "BLE Mouse",
                    BluetoothTransportKind::Ble,
                    true,
                    Some(64),
                    None,
                    Some(0x03C2),
                )]
            } else {
                // Disconnected on subsequent scan
                Vec::new()
            }
        });
        let ble_reader: BleBatteryReaderFn = Arc::new(|_| Ok(Some(63)));

        let provider = BluetoothProvider::with_scanners(&AppConfig::default(), scanner, ble_reader);
        let bus = BusSnapshot::from_hid_devices(Vec::new());
        let mut handles = provider.discover(&bus);
        assert_eq!(scan_count.load(Ordering::SeqCst), 1);

        // First poll reuses discover() scan -> still 1 scan total
        let snap = handles[0].poll().expect("first poll");
        assert_eq!(snap.level, BatteryLevel::Percent(64));
        assert_eq!(scan_count.load(Ordering::SeqCst), 1);

        // Second direct poll triggers fresh scan -> sees disconnect
        assert!(matches!(handles[0].poll(), Err(DeviceError::Disconnected)));
        assert_eq!(scan_count.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn poll_uses_pushed_battery_when_push_capable_and_falls_back_when_read_only() {
        let scan_count = Arc::new(AtomicUsize::new(0));
        let scan_count_cl = Arc::clone(&scan_count);
        let scanner: BluetoothScannerFn = Arc::new(move || {
            scan_count_cl.fetch_add(1, Ordering::SeqCst);
            vec![
                mk_bt(
                    "112233445566",
                    "Notify BLE Mouse",
                    BluetoothTransportKind::Ble,
                    true,
                    Some(80),
                    None,
                    Some(0x03C2),
                ),
                BluetoothDeviceInfo {
                    battery_source: Some(BluetoothBatterySource::BleGatt),
                    ..mk_bt(
                        "aabbccddeeff",
                        "ReadOnly BLE Keyboard",
                        BluetoothTransportKind::Ble,
                        true,
                        Some(70),
                        None,
                        Some(0x03C1),
                    )
                },
            ]
        });
        let reader_calls = Arc::new(AtomicUsize::new(0));
        let reader_calls_cl = Arc::clone(&reader_calls);
        let ble_reader: BleBatteryReaderFn = Arc::new(move |_| {
            reader_calls_cl.fetch_add(1, Ordering::SeqCst);
            Ok(Some(69))
        });

        let push_reg = Arc::new(BluetoothPushRegistry::new());
        push_reg.set_pnp_watcher_active(true);
        push_reg.set_ble_notify_active("112233445566", true);

        let provider = BluetoothProvider::with_scanners_and_push(
            &AppConfig::default(),
            scanner,
            ble_reader,
            Arc::clone(&push_reg),
        );
        let mut handles = provider.discover(&BusSnapshot::from_hid_devices(Vec::new()));
        assert_eq!(handles.len(), 2);
        assert_eq!(scan_count.load(Ordering::SeqCst), 1);

        // Initial cycle polls consume discover() cache
        assert_eq!(handles[0].poll().unwrap().level, BatteryLevel::Percent(80));
        assert_eq!(handles[1].poll().unwrap().level, BatteryLevel::Percent(70));
        assert_eq!(scan_count.load(Ordering::SeqCst), 1);

        // Push a fresh reading for the Notify-capable mouse -> direct poll avoids scanner/ble_reader!
        push_reg.record_battery_push("112233445566", 74);
        let pushed_snap = handles[0].poll().unwrap();
        assert_eq!(pushed_snap.level, BatteryLevel::Percent(74));
        assert_eq!(scan_count.load(Ordering::SeqCst), 1);
        assert_eq!(reader_calls.load(Ordering::SeqCst), 0);

        // Read-only BLE keyboard falls back to scanner + ble_reader on direct poll
        let fallback_snap = handles[1].poll().unwrap();
        assert_eq!(fallback_snap.level, BatteryLevel::Percent(69));
        assert_eq!(scan_count.load(Ordering::SeqCst), 2);
        assert_eq!(reader_calls.load(Ordering::SeqCst), 1);
    }
}
