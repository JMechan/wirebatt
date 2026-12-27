//! HyperX wireless headsets and Pulsefire mice driver (`VID 0x03F0` / `0x0951`).

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::config::AppConfig;
use crate::core::bus::{BusSnapshot, HidDeviceInfo};
use crate::core::model::{ConnectionType, DeviceError, DeviceSnapshot, DeviceType, PowerState};
use crate::core::provider::{DeviceHandle, DeviceProvider};
use crate::devices::atk::{real_hid_factory, TransportFactory};
use crate::protocols::hid_vendor::HidTransport;
use crate::protocols::hyperx_hid::{
    self, HyperXProtocol, DEFAULT_STINGER_DELAY, HYPERX_HP_VID, HYPERX_KINGSTON_VID,
};

#[derive(Debug, Clone, Copy)]
enum HxFilter {
    VendorPage,
    PageUsage(u16, u16),
    Interface(i32),
    Any,
}

impl HxFilter {
    fn matches(self, info: &HidDeviceInfo) -> bool {
        match self {
            Self::VendorPage => info.usage_page >= 0xFF00,
            Self::PageUsage(page, usage) => info.usage_page == page && info.usage == usage,
            Self::Interface(iface) => info.interface_number == iface,
            Self::Any => true,
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct HyperXModel {
    vid: u16,
    pid: u16,
    canonical_pid: u16,
    name: &'static str,
    device_type: DeviceType,
    connection: ConnectionType,
    filter: HxFilter,
    protocol: HyperXProtocol,
}

const KNOWN_MODELS: &[HyperXModel] = &[
    // Cloud III / II Core / Flight 2
    HyperXModel {
        vid: HYPERX_HP_VID,
        pid: 0x0FCC,
        canonical_pid: 0x0FCC,
        name: "HyperX Cloud III Wireless",
        device_type: DeviceType::Headset,
        connection: ConnectionType::Wireless24G,
        filter: HxFilter::PageUsage(0xFF13, 0x0001),
        protocol: HyperXProtocol::Cloud3,
    },
    HyperXModel {
        vid: HYPERX_HP_VID,
        pid: 0x05B7,
        canonical_pid: 0x05B7,
        name: "HyperX Cloud III Wireless",
        device_type: DeviceType::Headset,
        connection: ConnectionType::Wireless24G,
        filter: HxFilter::PageUsage(0xFF13, 0x0001),
        protocol: HyperXProtocol::Cloud3,
    },
    HyperXModel {
        vid: HYPERX_HP_VID,
        pid: 0x0C9D,
        canonical_pid: 0x0C9D,
        name: "HyperX Cloud III Wireless",
        device_type: DeviceType::Headset,
        connection: ConnectionType::Wireless24G,
        filter: HxFilter::PageUsage(0xFF13, 0x0001),
        protocol: HyperXProtocol::Cloud3,
    },
    HyperXModel {
        vid: HYPERX_HP_VID,
        pid: 0x0AC1,
        canonical_pid: 0x0AC1,
        name: "HyperX Cloud Flight 2 Wireless",
        device_type: DeviceType::Headset,
        connection: ConnectionType::Wireless24G,
        filter: HxFilter::PageUsage(0xFF13, 0x0001),
        protocol: HyperXProtocol::Cloud3,
    },
    HyperXModel {
        vid: HYPERX_HP_VID,
        pid: 0x069F,
        canonical_pid: 0x069F,
        name: "HyperX Cloud II Core Wireless",
        device_type: DeviceType::Headset,
        connection: ConnectionType::Wireless24G,
        filter: HxFilter::VendorPage,
        protocol: HyperXProtocol::Cloud3,
    },
    HyperXModel {
        vid: HYPERX_HP_VID,
        pid: 0x0995,
        canonical_pid: 0x0995,
        name: "HyperX Cloud II Core Wireless",
        device_type: DeviceType::Headset,
        connection: ConnectionType::Wireless24G,
        filter: HxFilter::VendorPage,
        protocol: HyperXProtocol::Cloud3,
    },
    HyperXModel {
        vid: HYPERX_HP_VID,
        pid: 0x0795,
        canonical_pid: 0x0995,
        name: "HyperX Cloud II Core Wireless",
        device_type: DeviceType::Headset,
        connection: ConnectionType::Wireless24G,
        filter: HxFilter::VendorPage,
        protocol: HyperXProtocol::Cloud3,
    },
    // Cloud III S / Stinger 3
    HyperXModel {
        vid: HYPERX_HP_VID,
        pid: 0x06BE,
        canonical_pid: 0x06BE,
        name: "HyperX Cloud III S Wireless",
        device_type: DeviceType::Headset,
        connection: ConnectionType::Wireless24G,
        filter: HxFilter::Any,
        protocol: HyperXProtocol::Cloud3S,
    },
    HyperXModel {
        vid: HYPERX_HP_VID,
        pid: 0x02CC,
        canonical_pid: 0x02CC,
        name: "HyperX Cloud III S Wireless",
        device_type: DeviceType::Headset,
        connection: ConnectionType::Wireless24G,
        filter: HxFilter::Any,
        protocol: HyperXProtocol::Cloud3S,
    },
    HyperXModel {
        vid: HYPERX_HP_VID,
        pid: 0x03C6,
        canonical_pid: 0x03C6,
        name: "HyperX Cloud Stinger 3 Wireless",
        device_type: DeviceType::Headset,
        connection: ConnectionType::Wireless24G,
        filter: HxFilter::Any,
        protocol: HyperXProtocol::Cloud3S,
    },
    // Cloud II Wireless (HP)
    HyperXModel {
        vid: HYPERX_HP_VID,
        pid: 0x0696,
        canonical_pid: 0x0696,
        name: "HyperX Cloud II Wireless",
        device_type: DeviceType::Headset,
        connection: ConnectionType::Wireless24G,
        filter: HxFilter::PageUsage(0xFF90, 0x0303),
        protocol: HyperXProtocol::Cloud2Hp,
    },
    HyperXModel {
        vid: HYPERX_HP_VID,
        pid: 0x018B,
        canonical_pid: 0x018B,
        name: "HyperX Cloud II Wireless",
        device_type: DeviceType::Headset,
        connection: ConnectionType::Wireless24G,
        filter: HxFilter::PageUsage(0xFF90, 0x0303),
        protocol: HyperXProtocol::Cloud2Hp,
    },
    HyperXModel {
        vid: HYPERX_HP_VID,
        pid: 0x0C8C,
        canonical_pid: 0x0C8C,
        name: "HyperX Cloud Flight",
        device_type: DeviceType::Headset,
        connection: ConnectionType::Wireless24G,
        filter: HxFilter::PageUsage(0xFF90, 0x0303),
        protocol: HyperXProtocol::Cloud2Hp,
    },
    // Cloud Alpha Wireless
    HyperXModel {
        vid: HYPERX_HP_VID,
        pid: 0x098D,
        canonical_pid: 0x098D,
        name: "HyperX Cloud Alpha Wireless",
        device_type: DeviceType::Headset,
        connection: ConnectionType::Wireless24G,
        filter: HxFilter::VendorPage,
        protocol: HyperXProtocol::CloudAlpha,
    },
    HyperXModel {
        vid: HYPERX_KINGSTON_VID,
        pid: 0x1743,
        canonical_pid: 0x1743,
        name: "HyperX Cloud Alpha Wireless",
        device_type: DeviceType::Headset,
        connection: ConnectionType::Wireless24G,
        filter: HxFilter::VendorPage,
        protocol: HyperXProtocol::CloudAlpha,
    },
    // Cloud Flight (Kingston)
    HyperXModel {
        vid: HYPERX_KINGSTON_VID,
        pid: 0x16C4,
        canonical_pid: 0x16C4,
        name: "HyperX Cloud Flight",
        device_type: DeviceType::Headset,
        connection: ConnectionType::Wireless24G,
        filter: HxFilter::VendorPage,
        protocol: HyperXProtocol::CloudFlight,
    },
    // Cloud Stinger Core Wireless
    HyperXModel {
        vid: HYPERX_HP_VID,
        pid: 0x0A93,
        canonical_pid: 0x0A93,
        name: "HyperX Cloud Stinger Core Wireless",
        device_type: DeviceType::Headset,
        connection: ConnectionType::Wireless24G,
        filter: HxFilter::PageUsage(0xFF00, 0x0001),
        protocol: HyperXProtocol::StingerCore,
    },
    HyperXModel {
        vid: HYPERX_HP_VID,
        pid: 0x0A8E,
        canonical_pid: 0x0A8E,
        name: "HyperX Cloud Stinger Core Wireless DTS",
        device_type: DeviceType::Headset,
        connection: ConnectionType::Wireless24G,
        filter: HxFilter::PageUsage(0xFF00, 0x0001),
        protocol: HyperXProtocol::StingerCore,
    },
    HyperXModel {
        vid: HYPERX_KINGSTON_VID,
        pid: 0x170B,
        canonical_pid: 0x170B,
        name: "HyperX Cloud Stinger Core Wireless",
        device_type: DeviceType::Headset,
        connection: ConnectionType::Wireless24G,
        filter: HxFilter::PageUsage(0xFF00, 0x0001),
        protocol: HyperXProtocol::StingerCore,
    },
    HyperXModel {
        vid: HYPERX_KINGSTON_VID,
        pid: 0x1713,
        canonical_pid: 0x1713,
        name: "HyperX Cloud Stinger Core Wireless",
        device_type: DeviceType::Headset,
        connection: ConnectionType::Wireless24G,
        filter: HxFilter::PageUsage(0xFF00, 0x0001),
        protocol: HyperXProtocol::StingerCore,
    },
    HyperXModel {
        vid: HYPERX_KINGSTON_VID,
        pid: 0x173F,
        canonical_pid: 0x173F,
        name: "HyperX Cloud Core Wireless",
        device_type: DeviceType::Headset,
        connection: ConnectionType::Wireless24G,
        filter: HxFilter::PageUsage(0xFF00, 0x0001),
        protocol: HyperXProtocol::StingerCore,
    },
    // Pulsefire Haste Wireless (original)
    HyperXModel {
        vid: HYPERX_HP_VID,
        pid: 0x028E,
        canonical_pid: 0x028E,
        name: "HyperX Pulsefire Haste Wireless",
        device_type: DeviceType::Mouse,
        connection: ConnectionType::Wireless24G,
        filter: HxFilter::VendorPage,
        protocol: HyperXProtocol::PulsefireHaste,
    },
    HyperXModel {
        vid: HYPERX_HP_VID,
        pid: 0x048E,
        canonical_pid: 0x028E,
        name: "HyperX Pulsefire Haste Wireless",
        device_type: DeviceType::Mouse,
        connection: ConnectionType::Wired,
        filter: HxFilter::VendorPage,
        protocol: HyperXProtocol::PulsefireHaste,
    },
    // Pulsefire Haste 2 / Core / Mini / Pro / Saga Pro
    HyperXModel {
        vid: HYPERX_HP_VID,
        pid: 0x0F98,
        canonical_pid: 0x0F98,
        name: "HyperX Pulsefire Haste 2 Wireless",
        device_type: DeviceType::Mouse,
        connection: ConnectionType::Wireless24G,
        filter: HxFilter::Interface(2),
        protocol: HyperXProtocol::CloudAlpha2OrHaste2,
    },
    HyperXModel {
        vid: HYPERX_HP_VID,
        pid: 0x0D97,
        canonical_pid: 0x0F98,
        name: "HyperX Pulsefire Haste 2 Wireless",
        device_type: DeviceType::Mouse,
        connection: ConnectionType::Wired,
        filter: HxFilter::Interface(2),
        protocol: HyperXProtocol::CloudAlpha2OrHaste2,
    },
    HyperXModel {
        vid: HYPERX_HP_VID,
        pid: 0x0AB5,
        canonical_pid: 0x0AB5,
        name: "HyperX Pulsefire Haste 2 Core Wireless",
        device_type: DeviceType::Mouse,
        connection: ConnectionType::Wireless24G,
        filter: HxFilter::Interface(2),
        protocol: HyperXProtocol::CloudAlpha2OrHaste2,
    },
    HyperXModel {
        vid: HYPERX_HP_VID,
        pid: 0x0DA0,
        canonical_pid: 0x0DA0,
        name: "HyperX Pulsefire Haste 2 Mini",
        device_type: DeviceType::Mouse,
        connection: ConnectionType::Wireless24G,
        filter: HxFilter::Interface(2),
        protocol: HyperXProtocol::CloudAlpha2OrHaste2,
    },
    HyperXModel {
        vid: HYPERX_HP_VID,
        pid: 0x06BF,
        canonical_pid: 0x06BF,
        name: "HyperX Pulsefire Saga Pro",
        device_type: DeviceType::Mouse,
        connection: ConnectionType::Wireless24G,
        filter: HxFilter::Interface(2),
        protocol: HyperXProtocol::CloudAlpha2OrHaste2,
    },
    HyperXModel {
        vid: HYPERX_HP_VID,
        pid: 0x0CBD,
        canonical_pid: 0x0CBD,
        name: "HyperX Pulsefire Haste 2 Pro",
        device_type: DeviceType::Mouse,
        connection: ConnectionType::Wireless24G,
        filter: HxFilter::Interface(2),
        protocol: HyperXProtocol::CloudAlpha2OrHaste2,
    },
    // Pulsefire Dart
    HyperXModel {
        vid: HYPERX_KINGSTON_VID,
        pid: 0x16E1,
        canonical_pid: 0x16E1,
        name: "HyperX Pulsefire Dart",
        device_type: DeviceType::Mouse,
        connection: ConnectionType::Wireless24G,
        filter: HxFilter::PageUsage(0xFF00, 0x0001),
        protocol: HyperXProtocol::PulsefireDart,
    },
];

/// Device provider for HyperX wireless headsets and Pulsefire mice.
pub struct HyperXProvider {
    custom_models: HashMap<(u16, u16), HyperXModel>,
    aliases: HashMap<String, String>,
    transport_factory: TransportFactory,
    stinger_delay: Duration,
}

impl HyperXProvider {
    /// Creates a [`HyperXProvider`] backed by the shared `hidapi` context.
    pub fn from_config(config: &AppConfig) -> Self {
        Self::with_factory_and_delay(config, real_hid_factory(), DEFAULT_STINGER_DELAY)
    }

    /// Creates a [`HyperXProvider`] with an injectable transport factory and zero delay for tests.
    pub fn with_factory(config: &AppConfig, transport_factory: TransportFactory) -> Self {
        Self::with_factory_and_delay(config, transport_factory, Duration::ZERO)
    }

    /// Creates a [`HyperXProvider`] with explicit factory and feature-report delay.
    pub fn with_factory_and_delay(
        config: &AppConfig,
        transport_factory: TransportFactory,
        stinger_delay: Duration,
    ) -> Self {
        let mut custom_models = HashMap::new();
        for custom in &config.custom_devices {
            if custom.protocol.trim().eq_ignore_ascii_case("hyperx_hid") {
                let filter = match (custom.usage_page, custom.usage) {
                    (Some(up), Some(u)) => HxFilter::PageUsage(up, u),
                    _ => HxFilter::VendorPage,
                };
                let protocol = match custom.parse_device_type() {
                    DeviceType::Mouse => HyperXProtocol::CloudAlpha2OrHaste2,
                    _ => HyperXProtocol::Cloud3,
                };
                custom_models.insert(
                    (custom.vid, custom.pid),
                    HyperXModel {
                        vid: custom.vid,
                        pid: custom.pid,
                        canonical_pid: custom.pid,
                        name: "HyperX Device",
                        device_type: custom.parse_device_type(),
                        connection: ConnectionType::Wireless24G,
                        filter,
                        protocol,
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
            custom_models,
            aliases,
            transport_factory,
            stinger_delay,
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
        default_name.to_owned()
    }

    fn lookup_model(&self, info: &HidDeviceInfo) -> Option<HyperXModel> {
        if let Some(model) = self.custom_models.get(&(info.vendor_id, info.product_id)) {
            return model.filter.matches(info).then_some(*model);
        }
        if !matches!(info.vendor_id, HYPERX_HP_VID | HYPERX_KINGSTON_VID) {
            return None;
        }
        KNOWN_MODELS
            .iter()
            .copied()
            .find(|m| m.vid == info.vendor_id && m.pid == info.product_id && m.filter.matches(info))
    }
}

impl DeviceProvider for HyperXProvider {
    fn name(&self) -> &'static str {
        "hyperx_hid"
    }

    fn discover(&self, bus: &BusSnapshot) -> Vec<Box<dyn DeviceHandle>> {
        let mut matched: Vec<(&HidDeviceInfo, HyperXModel)> = bus
            .hid_devices()
            .iter()
            .filter_map(|info| self.lookup_model(info).map(|m| (info, m)))
            .collect();
        matched.sort_by_key(|(_, m)| m.connection != ConnectionType::Wired);

        let mut seen = HashSet::new();
        let mut handles: Vec<Box<dyn DeviceHandle>> = Vec::new();
        for (info, model) in matched {
            let id = format!("hyperx:{:04x}", model.canonical_pid);
            if !seen.insert(id.clone()) {
                continue;
            }
            let name = self.resolve_name(&id, info.vendor_id, info.product_id, model.name);
            handles.push(Box::new(HyperXHandle {
                id,
                name,
                path: info.path.clone(),
                model,
                stinger_delay: self.stinger_delay,
                transport_factory: Arc::clone(&self.transport_factory),
                transport: None,
            }));
        }
        handles
    }
}

struct HyperXHandle {
    id: String,
    name: String,
    path: String,
    model: HyperXModel,
    stinger_delay: Duration,
    transport_factory: TransportFactory,
    transport: Option<Box<dyn HidTransport>>,
}

impl DeviceHandle for HyperXHandle {
    fn id(&self) -> &str {
        &self.id
    }

    fn display_name(&self) -> &str {
        &self.name
    }

    fn device_type(&self) -> DeviceType {
        self.model.device_type
    }

    fn poll(&mut self) -> Result<DeviceSnapshot, DeviceError> {
        if self.transport.is_none() {
            self.transport = Some((self.transport_factory)(&self.path)?);
        }
        let Some(tx) = self.transport.as_mut() else {
            return Err(DeviceError::Disconnected);
        };
        let reading =
            match hyperx_hid::query_battery(tx.as_mut(), self.model.protocol, self.stinger_delay) {
                Ok(r) => r,
                Err(err) => {
                    if matches!(err, DeviceError::Io(_) | DeviceError::Disconnected) {
                        self.transport = None;
                    }
                    return Err(err);
                }
            };
        let state = if reading.state == PowerState::Offline {
            PowerState::Sleeping
        } else {
            reading.state
        };

        Ok(DeviceSnapshot {
            id: self.id.clone(),
            name: self.name.clone(),
            device_type: self.model.device_type,
            connection: self.model.connection,
            level: reading.level,
            state,
            voltage_mv: reading.voltage_mv,
            last_updated: Instant::now(),
        })
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::sync::Mutex;

    use crate::core::model::BatteryLevel;

    use super::*;

    struct MockHyperX {
        replies: Mutex<VecDeque<Vec<u8>>>,
    }

    impl HidTransport for MockHyperX {
        fn write_and_read(
            &mut self,
            _request: &[u8],
            _response: &mut [u8],
            _timeout_ms: i32,
        ) -> Result<usize, DeviceError> {
            Err(DeviceError::Unsupported("use write_only".into()))
        }

        fn write_only(&mut self, _request: &[u8]) -> Result<(), DeviceError> {
            Ok(())
        }

        fn read_next(
            &mut self,
            response: &mut [u8],
            _timeout_ms: i32,
        ) -> Result<usize, DeviceError> {
            let pkt = self
                .replies
                .lock()
                .expect("lock")
                .pop_front()
                .ok_or(DeviceError::Timeout)?;
            let n = pkt.len().min(response.len());
            response[..n].copy_from_slice(&pkt[..n]);
            Ok(n)
        }

        fn flush_input(&mut self) {}
    }

    #[test]
    fn discovers_cloud3_and_merges_haste2_cable_over_dongle() {
        let factory: TransportFactory = Arc::new(|path| {
            let replies = if path.contains("cloud3") {
                VecDeque::from(vec![
                    vec![0x66, 0x82, 0x01, 0, 0],
                    vec![0x66, 0x8A, 0x00, 0, 0],
                    vec![0x66, 0x89, 0x0F, 0x3C, 53],
                ])
            } else {
                VecDeque::from(vec![
                    vec![0x53, 0x01, 0x01, 0, 0, 0, 0, 0],
                    vec![0x51, 0x02, 82, 0x01, 0, 0, 0x00, 0x10],
                ])
            };
            Ok(Box::new(MockHyperX {
                replies: Mutex::new(replies),
            }))
        });

        let provider = HyperXProvider::with_factory(&AppConfig::default(), factory);
        let bus = BusSnapshot::from_hid_devices(vec![
            HidDeviceInfo {
                path: "mock://hx/cloud3".to_owned(),
                vendor_id: HYPERX_HP_VID,
                product_id: 0x0FCC,
                usage_page: 0xFF13,
                usage: 0x0001,
                interface_number: 3,
                manufacturer: Some("HP".to_owned()),
                product: Some("HyperX Cloud III Wireless".to_owned()),
                serial_number: None,
            },
            HidDeviceInfo {
                path: "mock://hx/haste2-rx".to_owned(),
                vendor_id: HYPERX_HP_VID,
                product_id: 0x0F98,
                usage_page: 0xFF00,
                usage: 0x0001,
                interface_number: 2,
                manufacturer: Some("HP".to_owned()),
                product: Some("Haste 2 Wireless".to_owned()),
                serial_number: None,
            },
            HidDeviceInfo {
                path: "mock://hx/haste2-usb".to_owned(),
                vendor_id: HYPERX_HP_VID,
                product_id: 0x0D97,
                usage_page: 0xFF00,
                usage: 0x0001,
                interface_number: 2,
                manufacturer: Some("HP".to_owned()),
                product: Some("Haste 2 Wireless".to_owned()),
                serial_number: None,
            },
        ]);

        let mut handles = provider.discover(&bus);
        assert_eq!(handles.len(), 2);

        let h2 = handles
            .iter_mut()
            .find(|h| h.id() == "hyperx:0f98")
            .expect("merged haste2")
            .poll()
            .expect("haste2 poll");
        assert_eq!(h2.connection, ConnectionType::Wired);
        assert_eq!(h2.level, BatteryLevel::Percent(82));
        assert_eq!(h2.state, PowerState::Charging);

        let c3 = handles
            .iter_mut()
            .find(|h| h.id() == "hyperx:0fcc")
            .expect("cloud3")
            .poll()
            .expect("cloud3 poll");
        assert_eq!(c3.device_type, DeviceType::Headset);
        assert_eq!(c3.level, BatteryLevel::Percent(53));
        assert_eq!(c3.voltage_mv, Some(3900));
    }
}
