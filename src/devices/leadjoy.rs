//! LeadJoy Xeno Pro dual-track driver (Path A: Vendor HID, Path B: XInput fallback).

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Instant;

use hidapi::HidApi;

use crate::config::AppConfig;
use crate::core::bus::{BusSnapshot, HidDeviceInfo};
use crate::core::model::{
    BatteryLevel, ConnectionType, DeviceError, DeviceSnapshot, DeviceType, PowerState,
};
use crate::core::provider::{DeviceHandle, DeviceProvider};
use crate::devices::atk::TransportFactory;
use crate::devices::gamesir::is_gamesir_vendor_hid;
use crate::protocols::gamesir_sapjoy;
use crate::protocols::hid_vendor::{open_hid_by_path, HidTransport, DEFAULT_HID_TIMEOUT_MS};
use crate::protocols::leadjoy_zhiwan;
use crate::protocols::xinput::{scan_xinput_slots, XInputBatteryType, XInputSlotInfo};

/// Known Vendor IDs for LeadJoy / LiteEMF receivers.
pub const LEADJOY_VIDS: [u16; 2] = [0x2DC8, 0x4131];

/// Optional packet decoder for LeadJoy Vendor HID battery frames.
pub type LeadJoyPacketDecoder =
    Arc<dyn Fn(&[u8]) -> Option<(BatteryLevel, PowerState)> + Send + Sync>;

/// Injectable XInput slot scanner callback for testing.
pub type XInputScannerFn = Arc<dyn Fn() -> Vec<XInputSlotInfo> + Send + Sync>;

#[derive(Debug, Clone)]
struct LeadJoyHidSpec {
    name: String,
    usage_page: Option<u16>,
    usage: Option<u16>,
}

/// Path A provider: discovers LeadJoy/Xeno Vendor HID interfaces (`usage_page >= 0xFF00`).
pub struct LeadJoyHidProvider {
    custom_specs: HashMap<(u16, u16), LeadJoyHidSpec>,
    aliases: HashMap<String, String>,
    transport_factory: TransportFactory,
    decoder: Option<LeadJoyPacketDecoder>,
}

impl LeadJoyHidProvider {
    /// Creates a [`LeadJoyHidProvider`] wired to real `hidapi`.
    pub fn from_config(config: &AppConfig) -> Self {
        let factory: TransportFactory = Arc::new(|path: &str| {
            let api = HidApi::new()
                .map_err(|e| DeviceError::Io(format!("failed to initialize HidApi: {e}")))?;
            let transport = open_hid_by_path(&api, path)?;
            Ok(Box::new(transport) as Box<dyn HidTransport>)
        });
        Self::with_factory(config, factory, None)
    }

    /// Creates a [`LeadJoyHidProvider`] with injectable transport factory and packet decoder.
    pub fn with_factory(
        config: &AppConfig,
        transport_factory: TransportFactory,
        decoder: Option<LeadJoyPacketDecoder>,
    ) -> Self {
        let mut custom_specs = HashMap::new();
        for custom in &config.custom_devices {
            if custom.protocol.trim().eq_ignore_ascii_case("leadjoy_hid") {
                custom_specs.insert(
                    (custom.vid, custom.pid),
                    LeadJoyHidSpec {
                        name: custom.name.clone(),
                        usage_page: custom.usage_page,
                        usage: custom.usage,
                    },
                );
            }
        }

        let aliases = config
            .aliases
            .iter()
            .map(|(k, v)| (k.to_ascii_lowercase(), v.clone()))
            .collect();

        Self {
            custom_specs,
            aliases,
            transport_factory,
            decoder,
        }
    }

    fn resolve_name(&self, id: &str, info: &HidDeviceInfo, custom_name: Option<&str>) -> String {
        let vid_pid = format!("{:04x}:{:04x}", info.vendor_id, info.product_id);
        if let Some(alias) = self
            .aliases
            .get(&id.to_ascii_lowercase())
            .or_else(|| self.aliases.get(&vid_pid))
        {
            return alias.clone();
        }
        if let Some(name) = custom_name {
            return name.to_owned();
        }
        if let Some(product) = info.product.as_deref().map(str::trim).filter(|s| {
            !s.is_empty()
                && !s.eq_ignore_ascii_case("Controller")
                && !s.eq_ignore_ascii_case("Hid Gamepade")
        }) {
            return product.to_owned();
        }
        "LeadJoy Xeno Pro".to_owned()
    }

    fn matches(&self, info: &HidDeviceInfo) -> Option<String> {
        if !is_leadjoy_vendor_hid(info)
            && !self
                .custom_specs
                .contains_key(&(info.vendor_id, info.product_id))
        {
            return None;
        }
        if info.usage_page < 0xFF00 {
            return None;
        }
        let id = format!("leadjoy:hid:{:04x}:{:04x}", info.vendor_id, info.product_id);

        if let Some(spec) = self.custom_specs.get(&(info.vendor_id, info.product_id)) {
            let up_ok = spec.usage_page.is_none_or(|up| info.usage_page == up);
            let u_ok = spec.usage.is_none_or(|u| info.usage == u);
            if up_ok && u_ok {
                return Some(self.resolve_name(&id, info, Some(&spec.name)));
            }
            return None;
        }

        if is_leadjoy_vendor_hid(info) {
            Some(self.resolve_name(&id, info, None))
        } else {
            None
        }
    }
}

/// Returns whether `info` is a known LeadJoy/LiteEMF vendor HID interface.
pub fn is_leadjoy_vendor_hid(info: &HidDeviceInfo) -> bool {
    if info.usage_page < 0xFF00 || info.usage_page == gamesir_sapjoy::USAGE_PAGE {
        return false;
    }
    let text = format!(
        "{} {}",
        info.manufacturer.as_deref().unwrap_or_default(),
        info.product.as_deref().unwrap_or_default()
    )
    .to_ascii_lowercase();

    LEADJOY_VIDS.contains(&info.vendor_id)
        || text.contains("leadjoy")
        || text.contains("xeno")
        || text.contains("liteemf")
}

impl DeviceProvider for LeadJoyHidProvider {
    fn name(&self) -> &'static str {
        "leadjoy_hid"
    }

    fn discover(&self, bus: &BusSnapshot) -> Vec<Box<dyn DeviceHandle>> {
        let mut handles: Vec<Box<dyn DeviceHandle>> = Vec::new();
        for info in bus.hid_devices() {
            if let Some(name) = self.matches(info) {
                let id = format!("leadjoy:hid:{:04x}:{:04x}", info.vendor_id, info.product_id);
                handles.push(Box::new(LeadJoyHidHandle {
                    id,
                    name,
                    path: info.path.clone(),
                    transport_factory: Arc::clone(&self.transport_factory),
                    transport: None,
                    decoder: self.decoder.clone(),
                }));
            }
        }
        handles
    }
}

struct LeadJoyHidHandle {
    id: String,
    name: String,
    path: String,
    transport_factory: TransportFactory,
    transport: Option<Box<dyn HidTransport>>,
    decoder: Option<LeadJoyPacketDecoder>,
}

impl DeviceHandle for LeadJoyHidHandle {
    fn id(&self) -> &str {
        &self.id
    }

    fn display_name(&self) -> &str {
        &self.name
    }

    fn device_type(&self) -> DeviceType {
        DeviceType::Gamepad
    }

    fn poll(&mut self) -> Result<DeviceSnapshot, DeviceError> {
        if self.transport.is_none() {
            self.transport = Some((self.transport_factory)(&self.path)?);
        }

        let mut level = BatteryLevel::Unknown;
        let mut state = PowerState::Discharging;

        if let Some(transport) = self.transport.as_mut() {
            if let Some(decoder) = &self.decoder {
                let mut req = [0u8; 64];
                req[0] = 0x00;
                let mut resp = [0u8; 64];
                match transport.write_and_read(&req, &mut resp, DEFAULT_HID_TIMEOUT_MS) {
                    Ok(len) => {
                        if let Some((decoded_level, decoded_state)) = decoder(&resp[..len]) {
                            level = decoded_level;
                            state = decoded_state;
                        }
                    }
                    Err(DeviceError::Io(_) | DeviceError::Disconnected) => {
                        self.transport = None;
                        return Err(DeviceError::Disconnected);
                    }
                    Err(DeviceError::Timeout) => {}
                    Err(err) => return Err(err),
                }
            } else {
                match leadjoy_zhiwan::query_battery(transport.as_mut()) {
                    Ok(reading) => {
                        if reading.is_sleeping {
                            level = BatteryLevel::Percent(0);
                            state = PowerState::Sleeping;
                        } else if reading.is_charging && reading.percentage >= 100 {
                            level = BatteryLevel::from_percent_clamped(reading.percentage);
                            state = PowerState::Full;
                        } else if reading.is_charging {
                            level = BatteryLevel::from_percent_clamped(reading.percentage);
                            state = PowerState::Charging;
                        } else {
                            level = BatteryLevel::from_percent_clamped(reading.percentage);
                            state = PowerState::Discharging;
                        }
                    }
                    Err(DeviceError::Io(_) | DeviceError::Disconnected) => {
                        self.transport = None;
                        return Err(DeviceError::Disconnected);
                    }
                    Err(DeviceError::Timeout) => {
                        return Err(DeviceError::Timeout);
                    }
                    Err(DeviceError::InvalidResponse(_)) => {}
                    Err(err) => return Err(err),
                }
            }
        }

        Ok(DeviceSnapshot {
            id: self.id.clone(),
            name: self.name.clone(),
            device_type: DeviceType::Gamepad,
            connection: ConnectionType::Wireless24G,
            level,
            state,
            voltage_mv: None,
            last_updated: Instant::now(),
        })
    }
}

/// Path B fallback provider: queries Win32 XInput slots `0..4`.
pub struct LeadJoyXInputProvider {
    aliases: HashMap<String, String>,
    scanner: XInputScannerFn,
}

impl LeadJoyXInputProvider {
    /// Creates a [`LeadJoyXInputProvider`] backed by live Win32 XInput APIs.
    pub fn from_config(config: &AppConfig) -> Self {
        Self::with_scanner(config, Arc::new(scan_xinput_slots))
    }

    /// Creates a [`LeadJoyXInputProvider`] with an injectable scanner for tests.
    pub fn with_scanner(config: &AppConfig, scanner: XInputScannerFn) -> Self {
        let aliases = config
            .aliases
            .iter()
            .map(|(k, v)| (k.to_ascii_lowercase(), v.clone()))
            .collect();
        Self { aliases, scanner }
    }
}

impl DeviceProvider for LeadJoyXInputProvider {
    fn name(&self) -> &'static str {
        "leadjoy_xinput"
    }

    fn discover(&self, bus: &BusSnapshot) -> Vec<Box<dyn DeviceHandle>> {
        let has_vendor_gamepad_hid = bus
            .hid_devices()
            .iter()
            .any(|dev| is_leadjoy_vendor_hid(dev) || is_gamesir_vendor_hid(dev));

        (self.scanner)()
            .into_iter()
            .filter(|slot| {
                if slot.battery_type == XInputBatteryType::Disconnected {
                    return false;
                }
                // Avoid duplicate gamepad entry when Vendor HID already claimed the wired-spoofing receiver.
                if has_vendor_gamepad_hid && slot.battery_type == XInputBatteryType::Wired {
                    return false;
                }
                true
            })
            .map(|slot| {
                let id = format!("xinput:slot:{}", slot.user_index);
                let name = self
                    .aliases
                    .get(&id)
                    .cloned()
                    .unwrap_or_else(|| format!("XInput 手柄 (槽位 {})", slot.user_index + 1));
                Box::new(XInputDeviceHandle {
                    id,
                    name,
                    user_index: slot.user_index,
                    scanner: Arc::clone(&self.scanner),
                }) as Box<dyn DeviceHandle>
            })
            .collect()
    }
}

struct XInputDeviceHandle {
    id: String,
    name: String,
    user_index: u32,
    scanner: XInputScannerFn,
}

impl DeviceHandle for XInputDeviceHandle {
    fn id(&self) -> &str {
        &self.id
    }

    fn display_name(&self) -> &str {
        &self.name
    }

    fn device_type(&self) -> DeviceType {
        DeviceType::Gamepad
    }

    fn poll(&mut self) -> Result<DeviceSnapshot, DeviceError> {
        let slot = (self.scanner)()
            .into_iter()
            .find(|s| s.user_index == self.user_index)
            .ok_or(DeviceError::Disconnected)?;

        if slot.battery_type == XInputBatteryType::Disconnected {
            return Err(DeviceError::Disconnected);
        }

        let (connection, level) = match slot.battery_type {
            XInputBatteryType::Alkaline | XInputBatteryType::Nimh => {
                (ConnectionType::Wireless24G, slot.level)
            }
            // Wired-spoofing 2.4G receivers must stay Unknown rather than falsely claiming 100%.
            XInputBatteryType::Wired | XInputBatteryType::Unknown(_) => {
                (ConnectionType::Unknown, BatteryLevel::Unknown)
            }
            XInputBatteryType::Disconnected => unreachable!(),
        };

        Ok(DeviceSnapshot {
            id: self.id.clone(),
            name: self.name.clone(),
            device_type: DeviceType::Gamepad,
            connection,
            level,
            state: PowerState::Discharging,
            voltage_mv: None,
            last_updated: Instant::now(),
        })
    }
}

#[cfg(test)]
mod tests {
    use crate::config::CustomDeviceConfig;
    use crate::core::model::BatteryTier;

    use super::*;

    struct NoopTransport;
    impl HidTransport for NoopTransport {
        fn write_and_read(
            &mut self,
            _request: &[u8],
            response: &mut [u8],
            _timeout_ms: i32,
        ) -> Result<usize, DeviceError> {
            response[0] = 0xAA;
            response[1] = 65;
            Ok(2)
        }
    }

    #[test]
    fn path_a_discovers_vendor_hid_and_decodes_or_falls_back_to_unknown() {
        let mut config = AppConfig::default();
        config.custom_devices.push(CustomDeviceConfig {
            name: "LeadJoy Xeno Pro".to_owned(),
            device_type: "gamepad".to_owned(),
            protocol: "leadjoy_hid".to_owned(),
            vid: 0x3537,
            pid: 0x1020,
            usage_page: Some(0xFF00),
            usage: Some(0x0001),
        });

        let factory: TransportFactory = Arc::new(|_| Ok(Box::new(NoopTransport)));
        let decoder: LeadJoyPacketDecoder = Arc::new(|bytes| {
            if bytes.len() >= 2 && bytes[0] == 0xAA {
                Some((BatteryLevel::Percent(bytes[1]), PowerState::Charging))
            } else {
                None
            }
        });

        let provider = LeadJoyHidProvider::with_factory(&config, factory.clone(), Some(decoder));
        let bus = BusSnapshot::from_hid_devices(vec![
            HidDeviceInfo {
                path: "mock://lj/hid".to_owned(),
                vendor_id: 0x3537,
                product_id: 0x1020,
                usage_page: 0xFF00,
                usage: 0x0001,
                interface_number: 1,
                manufacturer: Some("LeadJoy".to_owned()),
                product: Some("Xeno Pro".to_owned()),
                serial_number: None,
            },
            HidDeviceInfo {
                path: "mock://lj/std".to_owned(),
                vendor_id: 0x3537,
                product_id: 0x1020,
                usage_page: 0x0001,
                usage: 0x0005,
                interface_number: 0,
                manufacturer: None,
                product: None,
                serial_number: None,
            },
        ]);

        let mut handles = provider.discover(&bus);
        assert_eq!(handles.len(), 1);
        assert_eq!(handles[0].id(), "leadjoy:hid:3537:1020");
        assert_eq!(handles[0].display_name(), "LeadJoy Xeno Pro");

        let snap = handles[0].poll().expect("decoded poll");
        assert_eq!(snap.level, BatteryLevel::Percent(65));
        assert_eq!(snap.state, PowerState::Charging);

        // Without decoder -> online with BatteryLevel::Unknown (never 100%)
        let no_dec_provider = LeadJoyHidProvider::with_factory(&config, factory, None);
        let mut h2 = no_dec_provider.discover(&bus);
        let snap2 = h2[0].poll().expect("fallback unknown poll");
        assert_eq!(snap2.level, BatteryLevel::Unknown);
        assert_eq!(snap2.state, PowerState::Discharging);
    }

    #[test]
    fn path_b_xinput_handles_wireless_tiers_and_wired_spoofing() {
        let mut config = AppConfig::default();
        config
            .aliases
            .insert("xinput:slot:0".to_owned(), "LeadJoy Xeno Pro".to_owned());

        let scanner: XInputScannerFn = Arc::new(|| {
            vec![
                XInputSlotInfo {
                    user_index: 0,
                    battery_type: XInputBatteryType::Wired,
                    level: BatteryLevel::Unknown,
                },
                XInputSlotInfo {
                    user_index: 1,
                    battery_type: XInputBatteryType::Nimh,
                    level: BatteryLevel::Tier(BatteryTier::Low),
                },
                XInputSlotInfo {
                    user_index: 2,
                    battery_type: XInputBatteryType::Disconnected,
                    level: BatteryLevel::Unknown,
                },
            ]
        });

        let provider = LeadJoyXInputProvider::with_scanner(&config, scanner);
        let bus = BusSnapshot::from_hid_devices(Vec::new());
        let mut handles = provider.discover(&bus);
        assert_eq!(handles.len(), 2);

        let wired_snap = handles[0].poll().expect("wired spoofing slot");
        assert_eq!(wired_snap.name, "LeadJoy Xeno Pro");
        assert_eq!(wired_snap.level, BatteryLevel::Unknown);
        assert_eq!(wired_snap.state, PowerState::Discharging);

        let wireless_snap = handles[1].poll().expect("wireless slot");
        assert_eq!(wireless_snap.level, BatteryLevel::Tier(BatteryTier::Low));
        assert_eq!(wireless_snap.connection, ConnectionType::Wireless24G);
    }

    #[test]
    fn liteemf_vendor_hid_suppresses_duplicate_wired_xinput_slot() {
        let config = AppConfig::default();
        let bus = BusSnapshot::from_hid_devices(vec![HidDeviceInfo {
            path: "mock://liteemf/ff80".to_owned(),
            vendor_id: 0x4131,
            product_id: 0x3519,
            usage_page: 0xFF80,
            usage: 0x0001,
            interface_number: 4,
            manufacturer: Some("LiteEMF".to_owned()),
            product: Some("Controller".to_owned()),
            serial_number: None,
        }]);

        let factory: TransportFactory = Arc::new(|_| Ok(Box::new(NoopTransport)));
        let hid_provider = LeadJoyHidProvider::with_factory(&config, factory, None);
        let hid_handles = hid_provider.discover(&bus);
        assert_eq!(hid_handles.len(), 1);
        assert_eq!(hid_handles[0].id(), "leadjoy:hid:4131:3519");
        assert_eq!(hid_handles[0].display_name(), "LeadJoy Xeno Pro");

        let scanner: XInputScannerFn = Arc::new(|| {
            vec![
                XInputSlotInfo {
                    user_index: 0,
                    battery_type: XInputBatteryType::Wired,
                    level: BatteryLevel::Unknown,
                },
                XInputSlotInfo {
                    user_index: 1,
                    battery_type: XInputBatteryType::Alkaline,
                    level: BatteryLevel::Tier(BatteryTier::Medium),
                },
            ]
        });
        let xinput_provider = LeadJoyXInputProvider::with_scanner(&config, scanner);
        let xinput_handles = xinput_provider.discover(&bus);
        // Wired slot 0 suppressed; wireless slot 1 still kept
        assert_eq!(xinput_handles.len(), 1);
        assert_eq!(xinput_handles[0].id(), "xinput:slot:1");
    }

    struct SequenceTransport {
        responses: std::sync::Mutex<Vec<Result<Vec<u8>, DeviceError>>>,
    }

    impl HidTransport for SequenceTransport {
        fn write_and_read(
            &mut self,
            request: &[u8],
            response: &mut [u8],
            _timeout_ms: i32,
        ) -> Result<usize, DeviceError> {
            assert_eq!(
                &request[..9],
                &[0x00, 0xA5, 0x08, 0xCC, 0x81, 0xA1, 0x63, 0x0E, 0x0C]
            );
            let next = self.responses.lock().expect("lock").remove(0);
            match next {
                Ok(bytes) => {
                    response[..bytes.len()].copy_from_slice(&bytes);
                    Ok(bytes.len())
                }
                Err(err) => Err(err),
            }
        }
    }

    fn zhiwan_battery_frame(mb: u8, sb: u8, cs: u8) -> Vec<u8> {
        let inner = [
            0x83, 0xA1, b'c', 0x0E, 0xA1, b'e', 0x00, 0xA1, b'r', 0x83, 0xA2, b'm', b'b', mb, 0xA2,
            b's', b'b', sb, 0xA2, b'c', b's', cs,
        ];
        let mut frame = vec![0xA5, (inner.len() + 4) as u8, 0xCC];
        frame.extend_from_slice(&inner);
        frame.push(leadjoy_zhiwan::compute_checksum(&frame));
        frame
    }

    #[test]
    fn default_zhiwan_driver_polls_battery_states_and_normalizes_hid_name() {
        let config = AppConfig::default();
        let bus = BusSnapshot::from_hid_devices(vec![HidDeviceInfo {
            path: "mock://liteemf/830a".to_owned(),
            vendor_id: 0x4131,
            product_id: 0x830A,
            usage_page: 0xFF80,
            usage: 0x0001,
            interface_number: 3,
            manufacturer: Some("LiteEMF".to_owned()),
            product: Some("Hid Gamepade".to_owned()),
            serial_number: Some("ZW830A".to_owned()),
        }]);

        let factory: TransportFactory = Arc::new(|_| {
            Ok(Box::new(SequenceTransport {
                responses: std::sync::Mutex::new(vec![
                    Ok(vec![
                        0xA5, 0x1A, 0xCC, 0x83, 0xA1, 0x63, 0x0E, 0xA1, 0x65, 0x00, 0xA1, 0x72,
                        0x83, 0xA2, 0x6D, 0x62, 0x4A, 0xA2, 0x73, 0x62, 0x00, 0xA2, 0x63, 0x73,
                        0x00, 0x66,
                    ]),
                    Ok(zhiwan_battery_frame(0, 82, 1)),
                    Ok(zhiwan_battery_frame(100, 0, 1)),
                    Ok(zhiwan_battery_frame(0, 0, 0)),
                    Err(DeviceError::Timeout),
                    Err(DeviceError::Disconnected),
                ]),
            }))
        });

        let provider = LeadJoyHidProvider::with_factory(&config, factory, None);
        let mut handles = provider.discover(&bus);
        assert_eq!(handles.len(), 1);
        assert_eq!(handles[0].id(), "leadjoy:hid:4131:830a");
        assert_eq!(handles[0].display_name(), "LeadJoy Xeno Pro");

        let s1 = handles[0].poll().expect("live discharging poll");
        assert_eq!(s1.level, BatteryLevel::Percent(74));
        assert_eq!(s1.state, PowerState::Discharging);

        let s2 = handles[0].poll().expect("charging poll");
        assert_eq!(s2.level, BatteryLevel::Percent(82));
        assert_eq!(s2.state, PowerState::Charging);

        let s3 = handles[0].poll().expect("full poll");
        assert_eq!(s3.level, BatteryLevel::Percent(100));
        assert_eq!(s3.state, PowerState::Full);

        let s4 = handles[0].poll().expect("sleeping poll");
        assert_eq!(s4.level, BatteryLevel::Percent(0));
        assert_eq!(s4.state, PowerState::Sleeping);

        assert!(matches!(handles[0].poll(), Err(DeviceError::Timeout)));
        assert!(matches!(handles[0].poll(), Err(DeviceError::Disconnected)));
    }

    #[test]
    fn gamesir_ffa0_is_not_claimed_by_leadjoy_and_suppresses_wired_xinput() {
        let config = AppConfig::default();
        let bus = BusSnapshot::from_hid_devices(vec![HidDeviceInfo {
            path: "mock://gamesir/ffa0".to_owned(),
            vendor_id: 0x3537,
            product_id: 0x103E,
            usage_page: 0xFFA0,
            usage: 0x0001,
            interface_number: 1,
            manufacturer: Some(" ".to_owned()),
            product: Some("GameSir-Dongle".to_owned()),
            serial_number: Some("5E6FFE57".to_owned()),
        }]);

        let factory: TransportFactory = Arc::new(|_| Ok(Box::new(NoopTransport)));
        let lj_provider = LeadJoyHidProvider::with_factory(&config, factory, None);
        assert!(lj_provider.discover(&bus).is_empty());

        let scanner: XInputScannerFn = Arc::new(|| {
            vec![XInputSlotInfo {
                user_index: 0,
                battery_type: XInputBatteryType::Wired,
                level: BatteryLevel::Unknown,
            }]
        });
        let xinput_provider = LeadJoyXInputProvider::with_scanner(&config, scanner);
        assert!(xinput_provider.discover(&bus).is_empty());
    }
}
