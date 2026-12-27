//! ATK mouse family driver (including ATK 蜻蜓 A9 Plus and custom Nordic52 devices).

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Instant;

use crate::config::{AppConfig, CustomDeviceConfig};
use crate::core::bus::{BusSnapshot, HidDeviceInfo};
use crate::core::model::{
    BatteryLevel, ConnectionType, DeviceError, DeviceSnapshot, DeviceType, PowerState,
};
use crate::core::provider::{DeviceHandle, DeviceProvider};
use crate::protocols::compx_nordic52::{self, AtkBatteryReading};
use crate::protocols::compx_nordic54;
use crate::protocols::hid_vendor::{
    open_hid_transport_by_path, HidTransport, DEFAULT_HID_TIMEOUT_MS,
};

/// Known Vendor IDs for ATK / VGN 2.4G receivers.
pub const ATK_VIDS: [u16; 2] = [0x373B, 0x3554];
/// Additional Vendor IDs speaking the 17-byte Compx mouse protocol (Pulsar, Kysona, HECATE, HATOR).
pub const COMPX_EXTRA_VIDS: [u16; 4] = [0x3710, 0x3770, 0x35BB, 0x379A];

/// Returns `true` when `(vid, pid)` belongs to a non-Compx device sharing one of the scanned VIDs
/// (such as BY keyboards, ATK serial headsets, Pulsar keyboards, or non-mouse HECATE/HATOR products).
pub fn is_excluded_non_compx(vid: u16, pid: u16) -> bool {
    match vid {
        0x3554 => matches!(pid, 0xFA09 | 0xFB40),
        0x373B => matches!(
            pid,
            0x1028 | 0x1029 | 0x11CA | 0x11CB | 0x1203 | 0x1204 | 0x120C | 0x1261
        ),
        0x3710 => matches!(pid, 0x2402..=0x2408 | 0x2502..=0x2507 | 0x8601 | 0xF003),
        0x35BB => !matches!(pid, 0xD3FA..=0xD3FD),
        0x379A => !matches!(pid, 0x3328 | 0x0CEC | 0x3319),
        _ => false,
    }
}

/// Factory callback that opens a [`HidTransport`] for a given OS device path.
pub type TransportFactory =
    Arc<dyn Fn(&str) -> Result<Box<dyn HidTransport>, DeviceError> + Send + Sync>;

/// Supported underlying protocols for ATK-compatible devices.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AtkProtocol {
    CompxNordic52,
    CompxNordic54,
}

#[derive(Debug, Clone)]
struct AtkDeviceSpec {
    name: String,
    device_type: DeviceType,
    protocol: AtkProtocol,
    usage_page: u16,
    usage: u16,
}

/// Creates the production [`TransportFactory`] backed by the shared `hidapi` context.
pub fn real_hid_factory() -> TransportFactory {
    Arc::new(|path: &str| {
        let transport = open_hid_transport_by_path(path)?;
        Ok(Box::new(transport) as Box<dyn HidTransport>)
    })
}

/// Device provider for ATK mice and custom `compx_nordic52` / `compx_nordic54` devices.
pub struct AtkProvider {
    known_models: HashMap<(u16, u16), AtkDeviceSpec>,
    aliases: HashMap<String, String>,
    transport_factory: TransportFactory,
}

impl AtkProvider {
    /// Builds an [`AtkProvider`] using `config` and the real `hidapi` transport factory.
    pub fn from_config(config: &AppConfig) -> Self {
        Self::with_factory(config, real_hid_factory())
    }

    /// Builds an [`AtkProvider`] with an injectable [`TransportFactory`] for testing.
    pub fn with_factory(config: &AppConfig, transport_factory: TransportFactory) -> Self {
        let mut known_models = HashMap::new();
        known_models.insert(
            (0x373B, 0x1216),
            AtkDeviceSpec {
                name: "ATK 蜻蜓 A9 Plus".to_owned(),
                device_type: DeviceType::Mouse,
                protocol: AtkProtocol::CompxNordic54,
                usage_page: compx_nordic54::USAGE_PAGE,
                usage: compx_nordic54::USAGE,
            },
        );

        for custom in &config.custom_devices {
            if let Some(spec) = spec_from_custom(custom) {
                known_models.insert((custom.vid, custom.pid), spec);
            }
        }

        let aliases = config
            .aliases
            .iter()
            .map(|(k, v)| (k.to_ascii_lowercase(), v.clone()))
            .collect();

        Self {
            known_models,
            aliases,
            transport_factory,
        }
    }

    fn resolve_display_name(
        &self,
        id: &str,
        info: &HidDeviceInfo,
        spec_name: Option<&str>,
    ) -> String {
        let vid_pid = format!("{:04x}:{:04x}", info.vendor_id, info.product_id);
        if let Some(alias) = self
            .aliases
            .get(&id.to_ascii_lowercase())
            .or_else(|| self.aliases.get(&vid_pid))
        {
            return alias.clone();
        }
        if let Some(name) = spec_name {
            return name.to_owned();
        }
        if let Some(product) = info
            .product
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return product.to_owned();
        }
        format!(
            "ATK Device ({:04X}:{:04X})",
            info.vendor_id, info.product_id
        )
    }

    fn match_interface(&self, info: &HidDeviceInfo) -> Option<(String, DeviceType, AtkProtocol)> {
        let id = format!("atk:{:04x}:{:04x}", info.vendor_id, info.product_id);

        if let Some(spec) = self.known_models.get(&(info.vendor_id, info.product_id)) {
            if info.usage_page == spec.usage_page && info.usage == spec.usage {
                let name = self.resolve_display_name(&id, info, Some(&spec.name));
                return Some((name, spec.device_type, spec.protocol));
            }
            if info.usage_page == compx_nordic52::USAGE_PAGE && info.usage == compx_nordic52::USAGE
            {
                let name = self.resolve_display_name(&id, info, Some(&spec.name));
                return Some((name, spec.device_type, AtkProtocol::CompxNordic52));
            }
            return None;
        }

        if ATK_VIDS.contains(&info.vendor_id)
            && !is_excluded_non_compx(info.vendor_id, info.product_id)
        {
            if info.usage_page == compx_nordic54::USAGE_PAGE && info.usage == compx_nordic54::USAGE
            {
                let name = self.resolve_display_name(&id, info, None);
                return Some((name, DeviceType::Mouse, AtkProtocol::CompxNordic54));
            }
            if info.usage_page == compx_nordic52::USAGE_PAGE && info.usage == compx_nordic52::USAGE
            {
                let name = self.resolve_display_name(&id, info, None);
                return Some((name, DeviceType::Mouse, AtkProtocol::CompxNordic52));
            }
        }

        if COMPX_EXTRA_VIDS.contains(&info.vendor_id)
            && !is_excluded_non_compx(info.vendor_id, info.product_id)
            && info.usage_page == compx_nordic52::USAGE_PAGE
            && info.usage == compx_nordic52::USAGE
        {
            let name = self.resolve_display_name(&id, info, None);
            return Some((name, DeviceType::Mouse, AtkProtocol::CompxNordic52));
        }

        None
    }
}

fn spec_from_custom(custom: &CustomDeviceConfig) -> Option<AtkDeviceSpec> {
    let protocol = match custom.protocol.trim().to_ascii_lowercase().as_str() {
        "compx_nordic52" | "atk_v1" => AtkProtocol::CompxNordic52,
        "compx_nordic54" | "atk_v2" => AtkProtocol::CompxNordic54,
        _ => return None,
    };

    Some(AtkDeviceSpec {
        name: custom.name.clone(),
        device_type: custom.parse_device_type(),
        protocol,
        usage_page: custom.usage_page.unwrap_or(compx_nordic52::USAGE_PAGE),
        usage: custom.usage.unwrap_or(compx_nordic52::USAGE),
    })
}

impl DeviceProvider for AtkProvider {
    fn name(&self) -> &'static str {
        "atk"
    }

    fn discover(&self, bus: &BusSnapshot) -> Vec<Box<dyn DeviceHandle>> {
        let mut handles: Vec<Box<dyn DeviceHandle>> = Vec::new();
        for info in bus.hid_devices() {
            if let Some((name, device_type, protocol)) = self.match_interface(info) {
                let id = format!("atk:{:04x}:{:04x}", info.vendor_id, info.product_id);
                handles.push(Box::new(AtkDeviceHandle {
                    id,
                    name,
                    device_type,
                    path: info.path.clone(),
                    protocol,
                    transport_factory: Arc::clone(&self.transport_factory),
                    transport: None,
                }));
            }
        }
        handles
    }
}

struct AtkDeviceHandle {
    id: String,
    name: String,
    device_type: DeviceType,
    path: String,
    protocol: AtkProtocol,
    transport_factory: TransportFactory,
    transport: Option<Box<dyn HidTransport>>,
}

impl AtkDeviceHandle {
    fn poll_reading(&mut self) -> Result<AtkBatteryReading, DeviceError> {
        if self.transport.is_none() {
            self.transport = Some((self.transport_factory)(&self.path)?);
        }

        let transport = self
            .transport
            .as_mut()
            .ok_or_else(|| DeviceError::Io("missing HID transport".to_owned()))?;

        let result = match self.protocol {
            AtkProtocol::CompxNordic52 => {
                let req = compx_nordic52::build_battery_query();
                let mut resp = [0u8; compx_nordic52::REPORT_LEN];
                let len = transport.write_and_read(&req, &mut resp, DEFAULT_HID_TIMEOUT_MS)?;
                compx_nordic52::parse_battery_response(&resp[..len])
            }
            AtkProtocol::CompxNordic54 => {
                let req = compx_nordic54::build_battery_query();
                let mut resp = [0u8; compx_nordic54::REPORT_LEN];
                let len = transport.write_and_read(&req, &mut resp, DEFAULT_HID_TIMEOUT_MS)?;
                compx_nordic54::parse_battery_response(&resp[..len])
            }
        };

        if let Err(DeviceError::Io(_) | DeviceError::Disconnected) = &result {
            self.transport = None;
        }
        result
    }
}

impl DeviceHandle for AtkDeviceHandle {
    fn id(&self) -> &str {
        &self.id
    }

    fn display_name(&self) -> &str {
        &self.name
    }

    fn device_type(&self) -> DeviceType {
        self.device_type
    }

    fn poll(&mut self) -> Result<DeviceSnapshot, DeviceError> {
        let reading = self.poll_reading()?;
        let state = if reading.is_sleeping {
            PowerState::Sleeping
        } else if reading.is_charging && reading.level_percent >= 100 {
            PowerState::Full
        } else if reading.is_charging {
            PowerState::Charging
        } else {
            PowerState::Discharging
        };

        Ok(DeviceSnapshot {
            id: self.id.clone(),
            name: self.name.clone(),
            device_type: self.device_type,
            connection: ConnectionType::Wireless24G,
            level: BatteryLevel::from_percent_clamped(reading.level_percent),
            state,
            voltage_mv: reading.voltage_mv,
            last_updated: Instant::now(),
        })
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;

    struct StubTransport {
        responses: Mutex<Vec<Result<Vec<u8>, DeviceError>>>,
    }

    impl HidTransport for StubTransport {
        fn write_and_read(
            &mut self,
            _request: &[u8],
            response: &mut [u8],
            _timeout_ms: i32,
        ) -> Result<usize, DeviceError> {
            let mut guard = self.responses.lock().expect("lock responses");
            let next = if guard.is_empty() {
                Err(DeviceError::Timeout)
            } else {
                guard.remove(0)
            };
            match next {
                Ok(bytes) => {
                    let n = bytes.len().min(response.len());
                    response[..n].copy_from_slice(&bytes[..n]);
                    Ok(n)
                }
                Err(err) => Err(err),
            }
        }
    }

    fn atk_hid(vid: u16, pid: u16, usage_page: u16, usage: u16) -> HidDeviceInfo {
        HidDeviceInfo {
            path: format!("mock://atk/{vid:04x}/{pid:04x}/{usage_page:04x}"),
            vendor_id: vid,
            product_id: pid,
            usage_page,
            usage,
            interface_number: 2,
            manufacturer: Some("ATK".to_owned()),
            product: Some("Generic ATK".to_owned()),
            serial_number: None,
        }
    }

    #[test]
    fn discovers_builtin_custom_and_aliased_atk_devices_and_polls_states() {
        let mut config = AppConfig::default();
        config
            .aliases
            .insert("373b:101a".to_owned(), "自定义别名 X1".to_owned());
        config.custom_devices.push(CustomDeviceConfig {
            name: "ATK X1 Pro".to_owned(),
            device_type: "mouse".to_owned(),
            protocol: "compx_nordic52".to_owned(),
            vid: 0x373B,
            pid: 0x101A,
            usage_page: None,
            usage: None,
        });

        let factory: TransportFactory = Arc::new(|path| {
            if path.contains("1216") {
                let mut p1 = vec![0u8; compx_nordic54::REPORT_LEN];
                p1[..10]
                    .copy_from_slice(&[0x08, 0x72, 0x00, 0x05, 0x00, 0x07, 0x01, 66, 0xCF, 0x0F]);
                let mut p2 = vec![0u8; compx_nordic54::REPORT_LEN];
                p2[..10]
                    .copy_from_slice(&[0x08, 0x72, 0x00, 0x05, 0x00, 0x07, 0x02, 100, 0x68, 0x10]);
                let mut p3 = vec![0u8; compx_nordic54::REPORT_LEN];
                p3[..10].copy_from_slice(&[0x08, 0x72, 0x00, 0x05, 0x00, 0x07, 0x00, 0, 0, 0]);
                Ok(Box::new(StubTransport {
                    responses: Mutex::new(vec![Ok(p1), Ok(p2), Ok(p3)]),
                }))
            } else {
                Ok(Box::new(StubTransport {
                    responses: Mutex::new(vec![Ok(vec![
                        0x08, 0x04, 0, 0, 0, 0, 86, 0, 0x0F, 0xD2, 0, 0, 0, 0, 0, 0, 0,
                    ])]),
                }))
            }
        });

        let provider = AtkProvider::with_factory(&config, factory);
        let bus = BusSnapshot::from_hid_devices(vec![
            atk_hid(0x373B, 0x1216, 0x0001, 0x0002), // standard mouse collection, ignored
            atk_hid(0x373B, 0x1216, 0xFF05, 0x0001), // A9 Plus 64B vendor collection
            atk_hid(0x373B, 0x101A, 0xFF02, 0x0002), // custom X1 Pro with alias
        ]);

        let mut handles = provider.discover(&bus);
        assert_eq!(handles.len(), 2);
        assert_eq!(handles[0].id(), "atk:373b:1216");
        assert_eq!(handles[0].display_name(), "ATK 蜻蜓 A9 Plus");
        assert_eq!(handles[1].id(), "atk:373b:101a");
        assert_eq!(handles[1].display_name(), "自定义别名 X1");

        let s1 = handles[0].poll().expect("discharging poll");
        assert_eq!(s1.level, BatteryLevel::Percent(66));
        assert_eq!(s1.state, PowerState::Discharging);
        assert_eq!(s1.voltage_mv, Some(4047));

        let s2 = handles[0].poll().expect("full charging poll");
        assert_eq!(s2.level, BatteryLevel::Percent(100));
        assert_eq!(s2.state, PowerState::Full);

        let s3 = handles[0].poll().expect("sleeping poll");
        assert_eq!(s3.state, PowerState::Sleeping);

        let s_custom = handles[1].poll().expect("custom 17B poll");
        assert_eq!(s_custom.level, BatteryLevel::Percent(86));
    }

    #[test]
    fn extra_compx_vids_match_mice_and_exclude_keyboards_and_headsets() {
        let config = AppConfig::default();
        let factory: TransportFactory = Arc::new(|_| {
            Ok(Box::new(StubTransport {
                responses: Mutex::new(Vec::new()),
            }))
        });
        let provider = AtkProvider::with_factory(&config, factory);

        let bus = BusSnapshot::from_hid_devices(vec![
            atk_hid(0x3710, 0x5406, 0xFF02, 0x0002), // Pulsar mouse dongle -> matched
            atk_hid(0x3710, 0x2402, 0xFF02, 0x0002), // Pulsar keyboard -> excluded
            atk_hid(0x3770, 0x1001, 0xFF02, 0x0002), // Kysona mouse -> matched
            atk_hid(0x35BB, 0xD3FB, 0xFF02, 0x0002), // HECATE mouse dongle -> matched
            atk_hid(0x35BB, 0xA009, 0xFF02, 0x0002), // HECATE headset -> excluded
            atk_hid(0x379A, 0x3328, 0xFF02, 0x0002), // HATOR Quasar 3 -> matched
            atk_hid(0x379A, 0x9999, 0xFF02, 0x0002), // HATOR non-mouse -> excluded
            atk_hid(0x3554, 0xFA09, 0xFF02, 0x0002), // BY keyboard receiver -> excluded
        ]);

        let handles = provider.discover(&bus);
        let ids: Vec<&str> = handles.iter().map(|h| h.id()).collect();
        assert_eq!(
            ids,
            vec![
                "atk:3710:5406",
                "atk:3770:1001",
                "atk:35bb:d3fb",
                "atk:379a:3328",
            ]
        );
    }
}
