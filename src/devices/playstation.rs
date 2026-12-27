//! Sony PlayStation DualShock 4 / DualSense / DualSense Edge driver (`VID 0x054C`).

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::config::AppConfig;
use crate::core::bus::{BusSnapshot, HidDeviceInfo};
use crate::core::model::{
    BatteryLevel, ConnectionType, DeviceError, DeviceSnapshot, DeviceType, PowerState,
};
use crate::core::provider::{DeviceHandle, DeviceProvider};
use crate::devices::atk::{real_hid_factory, TransportFactory};
use crate::protocols::hid_vendor::HidTransport;
use crate::protocols::playstation_hid::{
    self, PlayStationModel, GAMEPAD_USAGE, GAMEPAD_USAGE_PAGE, PID_DS4_ADAPTER, SONY_VID,
};

fn is_bluetooth_path(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    lower.contains("{00001124-") || lower.contains("{00001812-") || lower.contains("bth")
}

/// Passive HID provider for DualShock 4, DualSense, and DualSense Edge controllers.
pub struct PlayStationProvider {
    custom_models: HashMap<(u16, u16), (PlayStationModel, String)>,
    aliases: HashMap<String, String>,
    transport_factory: TransportFactory,
}

impl PlayStationProvider {
    /// Creates a [`PlayStationProvider`] backed by the shared `hidapi` context.
    pub fn from_config(config: &AppConfig) -> Self {
        Self::with_factory(config, real_hid_factory())
    }

    /// Creates a [`PlayStationProvider`] with an injectable transport factory for testing.
    pub fn with_factory(config: &AppConfig, transport_factory: TransportFactory) -> Self {
        let mut custom_models = HashMap::new();
        for custom in &config.custom_devices {
            if custom
                .protocol
                .trim()
                .eq_ignore_ascii_case("playstation_hid")
            {
                let model = if custom.name.to_ascii_lowercase().contains("edge") {
                    PlayStationModel::DualSenseEdge
                } else if custom.name.to_ascii_lowercase().contains("4")
                    || custom.name.to_ascii_lowercase().contains("ds4")
                {
                    PlayStationModel::DualShock4
                } else {
                    PlayStationModel::DualSense
                };
                custom_models.insert((custom.vid, custom.pid), (model, custom.name.clone()));
            }
        }
        let aliases = config
            .aliases
            .iter()
            .map(|(k, v)| (k.to_ascii_lowercase(), v.clone()))
            .collect();
        Self {
            custom_models,
            aliases,
            transport_factory,
        }
    }

    fn resolve_name(&self, id: &str, vid: u16, pid: u16, default_name: &str) -> String {
        let vid_pid = format!("{vid:04x}:{pid:04x}");
        if let Some(alias) = self
            .aliases
            .get(&id.to_ascii_lowercase())
            .or_else(|| self.aliases.get(&vid_pid))
        {
            return alias.clone();
        }
        if let Some((_, custom_name)) = self.custom_models.get(&(vid, pid)) {
            return custom_name.clone();
        }
        default_name.to_owned()
    }
}

impl DeviceProvider for PlayStationProvider {
    fn name(&self) -> &'static str {
        "playstation_hid"
    }

    fn discover(&self, bus: &BusSnapshot) -> Vec<Box<dyn DeviceHandle>> {
        let mut handles: Vec<Box<dyn DeviceHandle>> = Vec::new();
        for info in bus.hid_devices() {
            if info.usage_page != GAMEPAD_USAGE_PAGE || info.usage != GAMEPAD_USAGE {
                continue;
            }
            let model = if info.vendor_id == SONY_VID {
                PlayStationModel::from_pid(info.product_id)
            } else {
                None
            }
            .or_else(|| {
                self.custom_models
                    .get(&(info.vendor_id, info.product_id))
                    .map(|(m, _)| *m)
            });

            let Some(model) = model else {
                continue;
            };
            let is_bt = is_bluetooth_path(&info.path);
            let mode_tag = if is_bt {
                "bt"
            } else if info.product_id == PID_DS4_ADAPTER {
                "24g"
            } else {
                "usb"
            };
            let id = format!("ps:{:04x}:{mode_tag}", info.product_id);
            let name =
                self.resolve_name(&id, info.vendor_id, info.product_id, model.default_name());
            let connection = if is_bt {
                ConnectionType::BluetoothClassic
            } else if info.product_id == PID_DS4_ADAPTER {
                ConnectionType::Wireless24G
            } else {
                ConnectionType::Wired
            };

            handles.push(Box::new(PlayStationHandle {
                id,
                name,
                path: info.path.clone(),
                model,
                pid: info.product_id,
                is_bluetooth: is_bt,
                connection,
                transport_factory: Arc::clone(&self.transport_factory),
                transport: None,
            }));
        }
        handles
    }
}

struct PlayStationHandle {
    id: String,
    name: String,
    path: String,
    model: PlayStationModel,
    pid: u16,
    is_bluetooth: bool,
    connection: ConnectionType,
    transport_factory: TransportFactory,
    transport: Option<Box<dyn HidTransport>>,
}

impl DeviceHandle for PlayStationHandle {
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

        let deadline = Instant::now() + Duration::from_millis(250);
        let mut buf = [0u8; 80];
        let mut parsed = None;

        for _ in 0..4 {
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            let wait_ms = deadline.duration_since(now).as_millis().min(100) as i32;
            match transport.read_next(&mut buf, wait_ms) {
                Ok(n) => {
                    if let Some(reading) = playstation_hid::parse_input_report(
                        self.model,
                        self.pid,
                        self.is_bluetooth,
                        &buf[..n],
                    ) {
                        parsed = Some(reading);
                        break;
                    }
                }
                Err(DeviceError::Timeout) => break,
                Err(err @ (DeviceError::Io(_) | DeviceError::Disconnected)) => {
                    self.transport = None;
                    return Err(err);
                }
                Err(_) => break,
            }
        }

        let (level, state) = match parsed {
            Some(r) => (r.level, r.state),
            None => (BatteryLevel::Unknown, PowerState::Discharging),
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

/// Checks whether a [`HidDeviceInfo`] matches a supported Sony PlayStation controller collection.
pub fn is_playstation_gamepad_hid(info: &HidDeviceInfo) -> bool {
    info.vendor_id == SONY_VID
        && info.usage_page == GAMEPAD_USAGE_PAGE
        && info.usage == GAMEPAD_USAGE
        && PlayStationModel::from_pid(info.product_id).is_some()
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use crate::protocols::playstation_hid::{PID_DS4_V2, PID_DUALSENSE};

    use super::*;

    struct PassiveMock {
        frame: Mutex<Vec<u8>>,
    }

    impl HidTransport for PassiveMock {
        fn write_and_read(
            &mut self,
            _request: &[u8],
            _response: &mut [u8],
            _timeout_ms: i32,
        ) -> Result<usize, DeviceError> {
            Err(DeviceError::Unsupported("passive only".to_owned()))
        }

        fn read_next(
            &mut self,
            response: &mut [u8],
            _timeout_ms: i32,
        ) -> Result<usize, DeviceError> {
            let guard = self.frame.lock().expect("lock");
            let n = guard.len().min(response.len());
            response[..n].copy_from_slice(&guard[..n]);
            Ok(n)
        }
    }

    #[test]
    fn discovers_usb_dualsense_and_bt_ds4_with_alias() {
        let mut config = AppConfig::default();
        config
            .aliases
            .insert("ps:09cc:bt".to_owned(), "客厅 DS4".to_owned());

        let factory: TransportFactory = Arc::new(|path| {
            let frame = if path.contains("0ce6") {
                let mut f = vec![0u8; 64];
                f[0] = 0x01;
                f[53] = (0x1 << 4) | 8; // 85% charging
                f
            } else {
                let mut f = vec![0u8; 78];
                f[0] = 0x11;
                f[32] = 5; // 55% discharging
                f
            };
            Ok(Box::new(PassiveMock {
                frame: Mutex::new(frame),
            }))
        });

        let provider = PlayStationProvider::with_factory(&config, factory);
        let bus = BusSnapshot::from_hid_devices(vec![
            HidDeviceInfo {
                path: r"\\?\hid#vid_054c&pid_0ce6#usb".to_owned(),
                vendor_id: SONY_VID,
                product_id: PID_DUALSENSE,
                usage_page: GAMEPAD_USAGE_PAGE,
                usage: GAMEPAD_USAGE,
                interface_number: 3,
                manufacturer: Some("Sony".to_owned()),
                product: Some("DualSense Wireless Controller".to_owned()),
                serial_number: None,
            },
            HidDeviceInfo {
                path: r"\\?\hid#{00001124-0000-1000-8000-00805f9b34fb}_vid_054c&pid_09cc"
                    .to_owned(),
                vendor_id: SONY_VID,
                product_id: PID_DS4_V2,
                usage_page: GAMEPAD_USAGE_PAGE,
                usage: GAMEPAD_USAGE,
                interface_number: -1,
                manufacturer: Some("Sony".to_owned()),
                product: Some("Wireless Controller".to_owned()),
                serial_number: None,
            },
        ]);

        let mut handles = provider.discover(&bus);
        assert_eq!(handles.len(), 2);

        let ds = handles[0].poll().expect("dualsense poll");
        assert_eq!(ds.id, "ps:0ce6:usb");
        assert_eq!(ds.level, BatteryLevel::Percent(85));
        assert_eq!(ds.state, PowerState::Charging);
        assert_eq!(ds.connection, ConnectionType::Wired);

        let ds4 = handles[1].poll().expect("ds4 bt poll");
        assert_eq!(ds4.id, "ps:09cc:bt");
        assert_eq!(ds4.name, "客厅 DS4");
        assert_eq!(ds4.level, BatteryLevel::Percent(55));
        assert_eq!(ds4.state, PowerState::Discharging);
        assert_eq!(ds4.connection, ConnectionType::BluetoothClassic);
    }
}
