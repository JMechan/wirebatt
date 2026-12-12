//! GameSir SapJoy (`0xFFA0`) wireless gamepad driver (初代九尾狐 / Tarantula Pro 2.4G).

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
use crate::protocols::gamesir_sapjoy;
use crate::protocols::hid_vendor::{open_hid_by_path, HidTransport};

/// Known Vendor IDs for GameSir SapJoy receivers.
pub const GAMESIR_VIDS: [u16; 1] = [0x3537];

/// Known `(VID, PID)` -> friendly default name mappings for GameSir SapJoy devices.
const KNOWN_GAMESIR_DEVICES: &[(u16, u16, &str)] = &[
    (0x3537, 0x103E, "GameSir 九尾狐"),
    (0x3537, 0x1050, "GameSir 九尾狐"),
    (0x3537, 0x100E, "GameSir 九尾狐"),
];

#[derive(Debug, Clone)]
struct GameSirHidSpec {
    name: String,
    usage_page: Option<u16>,
    usage: Option<u16>,
}

/// Returns whether `info` is a GameSir SapJoy (`0xFFA0`) Vendor HID interface.
pub fn is_gamesir_vendor_hid(info: &HidDeviceInfo) -> bool {
    if info.usage_page != gamesir_sapjoy::USAGE_PAGE {
        return false;
    }
    let text = format!(
        "{} {}",
        info.manufacturer.as_deref().unwrap_or_default(),
        info.product.as_deref().unwrap_or_default()
    )
    .to_ascii_lowercase();

    GAMESIR_VIDS.contains(&info.vendor_id) || text.contains("gamesir") || text.contains("tarantula")
}

/// Provider for GameSir SapJoy (`0xFFA0`) wireless/wired gamepads.
pub struct GameSirHidProvider {
    custom_specs: HashMap<(u16, u16), GameSirHidSpec>,
    aliases: HashMap<String, String>,
    transport_factory: TransportFactory,
}

impl GameSirHidProvider {
    /// Creates a [`GameSirHidProvider`] wired to real `hidapi`.
    pub fn from_config(config: &AppConfig) -> Self {
        let factory: TransportFactory = Arc::new(|path: &str| {
            let api = HidApi::new()
                .map_err(|e| DeviceError::Io(format!("failed to initialize HidApi: {e}")))?;
            let transport = open_hid_by_path(&api, path)?;
            Ok(Box::new(transport) as Box<dyn HidTransport>)
        });
        Self::with_factory(config, factory)
    }

    /// Creates a [`GameSirHidProvider`] with an injectable transport factory for tests.
    pub fn with_factory(config: &AppConfig, transport_factory: TransportFactory) -> Self {
        let mut custom_specs = HashMap::new();
        for custom in &config.custom_devices {
            let proto = custom.protocol.trim();
            if proto.eq_ignore_ascii_case("gamesir_sapjoy")
                || proto.eq_ignore_ascii_case("gamesir_hid")
            {
                custom_specs.insert(
                    (custom.vid, custom.pid),
                    GameSirHidSpec {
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
        if let Some(&(_, _, known_name)) = KNOWN_GAMESIR_DEVICES
            .iter()
            .find(|&&(vid, pid, _)| vid == info.vendor_id && pid == info.product_id)
        {
            return known_name.to_owned();
        }
        if let Some(product) = info.product.as_deref().map(str::trim).filter(|s| {
            !s.is_empty()
                && !s.eq_ignore_ascii_case("GameSir-Dongle")
                && !s.eq_ignore_ascii_case("Controller")
        }) {
            return product.to_owned();
        }
        "GameSir 手柄".to_owned()
    }

    fn matches(&self, info: &HidDeviceInfo) -> Option<String> {
        let id = format!("gamesir:hid:{:04x}:{:04x}", info.vendor_id, info.product_id);

        if let Some(spec) = self.custom_specs.get(&(info.vendor_id, info.product_id)) {
            let up_ok = spec.usage_page.is_none_or(|up| info.usage_page == up);
            let u_ok = spec.usage.is_none_or(|u| info.usage == u);
            if info.usage_page >= 0xFF00 && up_ok && u_ok {
                return Some(self.resolve_name(&id, info, Some(&spec.name)));
            }
            return None;
        }

        if is_gamesir_vendor_hid(info) {
            Some(self.resolve_name(&id, info, None))
        } else {
            None
        }
    }
}

impl DeviceProvider for GameSirHidProvider {
    fn name(&self) -> &'static str {
        "gamesir_sapjoy"
    }

    fn discover(&self, bus: &BusSnapshot) -> Vec<Box<dyn DeviceHandle>> {
        let mut handles: Vec<Box<dyn DeviceHandle>> = Vec::new();
        for info in bus.hid_devices() {
            if let Some(name) = self.matches(info) {
                let id = format!("gamesir:hid:{:04x}:{:04x}", info.vendor_id, info.product_id);
                let connection = if info.product_id == 0x100E {
                    ConnectionType::Wired
                } else {
                    ConnectionType::Wireless24G
                };
                handles.push(Box::new(GameSirHidHandle {
                    id,
                    name,
                    path: info.path.clone(),
                    connection,
                    transport_factory: Arc::clone(&self.transport_factory),
                    transport: None,
                    last_known_percent: None,
                }));
            }
        }
        handles
    }
}

struct GameSirHidHandle {
    id: String,
    name: String,
    path: String,
    connection: ConnectionType,
    transport_factory: TransportFactory,
    transport: Option<Box<dyn HidTransport>>,
    last_known_percent: Option<u8>,
}

impl DeviceHandle for GameSirHidHandle {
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

        let Some(transport) = self.transport.as_mut() else {
            return Err(DeviceError::Disconnected);
        };

        let (level, state) = match gamesir_sapjoy::query_battery(transport.as_mut()) {
            Ok(reading) => {
                if reading.is_charging {
                    let level = self
                        .last_known_percent
                        .map_or(BatteryLevel::Unknown, BatteryLevel::from_percent_clamped);
                    (level, PowerState::Charging)
                } else if reading.is_sleeping {
                    (BatteryLevel::Percent(0), PowerState::Sleeping)
                } else if let Some(pct) = reading.percentage {
                    self.last_known_percent = Some(pct);
                    (
                        BatteryLevel::from_percent_clamped(pct),
                        PowerState::Discharging,
                    )
                } else {
                    (BatteryLevel::Unknown, PowerState::Discharging)
                }
            }
            Err(DeviceError::Io(_) | DeviceError::Disconnected) => {
                self.transport = None;
                return Err(DeviceError::Disconnected);
            }
            Err(DeviceError::Timeout) => {
                return Err(DeviceError::Timeout);
            }
            Err(DeviceError::InvalidResponse(_)) => {
                (BatteryLevel::Unknown, PowerState::Discharging)
            }
            Err(err) => return Err(err),
        };

        Ok(DeviceSnapshot {
            id: self.id.clone(),
            name: self.name.clone(),
            device_type: DeviceType::Gamepad,
            connection: self.connection,
            level,
            state,
            voltage_mv: None,
            last_updated: Instant::now(),
        })
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use crate::config::CustomDeviceConfig;

    use super::*;

    struct SequenceTransport {
        responses: Mutex<Vec<Result<Vec<u8>, DeviceError>>>,
    }

    impl HidTransport for SequenceTransport {
        fn write_and_read(
            &mut self,
            request: &[u8],
            response: &mut [u8],
            _timeout_ms: i32,
        ) -> Result<usize, DeviceError> {
            assert_eq!(request.len(), gamesir_sapjoy::OUTPUT_PACKET_LEN);
            assert_eq!(&request[..4], &[0x07, 0x03, 0x0A, 0x01]);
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

    fn sapjoy_frame(battery_byte: u8) -> Vec<u8> {
        let mut frame = vec![0u8; gamesir_sapjoy::INPUT_PACKET_LEN];
        frame[0] = gamesir_sapjoy::INPUT_REPORT_ID;
        frame[1] = 0x0E;
        frame[2] = gamesir_sapjoy::CMD_GET_DEVICE_INFO;
        frame[3] = gamesir_sapjoy::SUB_GET_DEVICE_INFO;
        frame[gamesir_sapjoy::BATTERY_OFFSET] = battery_byte;
        frame
    }

    #[test]
    fn discovers_tarantula_pro_24g_and_tracks_discharging_charging_and_sleeping() {
        let config = AppConfig::default();
        let bus = BusSnapshot::from_hid_devices(vec![
            HidDeviceInfo {
                path: "mock://gamesir/ffa0".to_owned(),
                vendor_id: 0x3537,
                product_id: 0x103E,
                usage_page: 0xFFA0,
                usage: 0x0001,
                interface_number: 1,
                manufacturer: Some(" ".to_owned()),
                product: Some("GameSir-Dongle".to_owned()),
                serial_number: Some("5E6FFE57".to_owned()),
            },
            HidDeviceInfo {
                path: "mock://gamesir/std".to_owned(),
                vendor_id: 0x3537,
                product_id: 0x103E,
                usage_page: 0x0001,
                usage: 0x0005,
                interface_number: 0,
                manufacturer: Some("Microsoft".to_owned()),
                product: Some("Controller (GameSir-Dongle)".to_owned()),
                serial_number: None,
            },
        ]);

        let factory: TransportFactory = Arc::new(|_| {
            Ok(Box::new(SequenceTransport {
                responses: Mutex::new(vec![
                    Ok(sapjoy_frame(95)),
                    Ok(sapjoy_frame(0xFF)),
                    Ok(sapjoy_frame(0)),
                    Err(DeviceError::Timeout),
                    Err(DeviceError::Disconnected),
                ]),
            }))
        });

        let provider = GameSirHidProvider::with_factory(&config, factory);
        let mut handles = provider.discover(&bus);
        assert_eq!(handles.len(), 1);
        assert_eq!(handles[0].id(), "gamesir:hid:3537:103e");
        assert_eq!(handles[0].display_name(), "GameSir 九尾狐");

        let s1 = handles[0].poll().expect("discharging");
        assert_eq!(s1.connection, ConnectionType::Wireless24G);
        assert_eq!(s1.level, BatteryLevel::Percent(95));
        assert_eq!(s1.state, PowerState::Discharging);

        // Charging (0xFF) retains last known percentage while marking Charging.
        let s2 = handles[0].poll().expect("charging");
        assert_eq!(s2.level, BatteryLevel::Percent(95));
        assert_eq!(s2.state, PowerState::Charging);

        let s3 = handles[0].poll().expect("sleeping");
        assert_eq!(s3.level, BatteryLevel::Percent(0));
        assert_eq!(s3.state, PowerState::Sleeping);

        assert!(matches!(handles[0].poll(), Err(DeviceError::Timeout)));
        assert!(matches!(handles[0].poll(), Err(DeviceError::Disconnected)));
    }

    #[test]
    fn supports_aliases_and_custom_device_entries() {
        let mut config = AppConfig::default();
        config
            .aliases
            .insert("3537:103e".to_owned(), "我的九尾狐".to_owned());
        config.custom_devices.push(CustomDeviceConfig {
            name: "GameSir Custom Pad".to_owned(),
            device_type: "gamepad".to_owned(),
            protocol: "gamesir_sapjoy".to_owned(),
            vid: 0x3537,
            pid: 0x1099,
            usage_page: Some(0xFFA0),
            usage: Some(0x0001),
        });

        let bus = BusSnapshot::from_hid_devices(vec![
            HidDeviceInfo {
                path: "mock://gamesir/103e".to_owned(),
                vendor_id: 0x3537,
                product_id: 0x103E,
                usage_page: 0xFFA0,
                usage: 0x0001,
                interface_number: 1,
                manufacturer: None,
                product: Some("GameSir-Dongle".to_owned()),
                serial_number: None,
            },
            HidDeviceInfo {
                path: "mock://gamesir/1099".to_owned(),
                vendor_id: 0x3537,
                product_id: 0x1099,
                usage_page: 0xFFA0,
                usage: 0x0001,
                interface_number: 1,
                manufacturer: None,
                product: None,
                serial_number: None,
            },
        ]);

        let factory: TransportFactory = Arc::new(|_| {
            Ok(Box::new(SequenceTransport {
                responses: Mutex::new(vec![Ok(sapjoy_frame(50))]),
            }))
        });
        let provider = GameSirHidProvider::with_factory(&config, factory);
        let handles = provider.discover(&bus);
        assert_eq!(handles.len(), 2);
        assert_eq!(handles[0].display_name(), "我的九尾狐");
        assert_eq!(handles[1].display_name(), "GameSir Custom Pad");
    }
}
