//! SteelSeries wireless headsets and mice driver (`VID 0x1038`).

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Instant;

use crate::config::AppConfig;
use crate::core::bus::{BusSnapshot, HidDeviceInfo};
use crate::core::model::{ConnectionType, DeviceError, DeviceSnapshot, DeviceType, PowerState};
use crate::core::provider::{DeviceHandle, DeviceProvider};
use crate::devices::atk::{real_hid_factory, TransportFactory};
use crate::protocols::hid_vendor::HidTransport;
use crate::protocols::steelseries_hid::{self, SteelSeriesProtocol, STEELSERIES_VID};

#[derive(Debug, Clone, Copy)]
enum CollectionFilter {
    PageUsage(u16, u16),
    Interface(i32),
}

impl CollectionFilter {
    fn matches(self, info: &HidDeviceInfo) -> bool {
        match self {
            Self::PageUsage(page, usage) => info.usage_page == page && info.usage == usage,
            Self::Interface(iface) => info.interface_number == iface,
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct SteelSeriesModel {
    pid: u16,
    canonical_pid: u16,
    name: &'static str,
    device_type: DeviceType,
    connection: ConnectionType,
    filter: CollectionFilter,
    protocol: SteelSeriesProtocol,
}

const KNOWN_MODELS: &[SteelSeriesModel] = &[
    // Headsets
    SteelSeriesModel {
        pid: 0x12B3,
        canonical_pid: 0x12B3,
        name: "SteelSeries Arctis 1 Wireless",
        device_type: DeviceType::Headset,
        connection: ConnectionType::Wireless24G,
        filter: CollectionFilter::PageUsage(0xFF43, 0x0202),
        protocol: SteelSeriesProtocol::Arctis1,
    },
    SteelSeriesModel {
        pid: 0x12B6,
        canonical_pid: 0x12B6,
        name: "SteelSeries Arctis 1 Wireless Xbox",
        device_type: DeviceType::Headset,
        connection: ConnectionType::Wireless24G,
        filter: CollectionFilter::PageUsage(0xFF43, 0x0202),
        protocol: SteelSeriesProtocol::Arctis1,
    },
    SteelSeriesModel {
        pid: 0x12D7,
        canonical_pid: 0x12D7,
        name: "SteelSeries Arctis 7X",
        device_type: DeviceType::Headset,
        connection: ConnectionType::Wireless24G,
        filter: CollectionFilter::PageUsage(0xFF43, 0x0202),
        protocol: SteelSeriesProtocol::Arctis1,
    },
    SteelSeriesModel {
        pid: 0x1260,
        canonical_pid: 0x1260,
        name: "SteelSeries Arctis 7",
        device_type: DeviceType::Headset,
        connection: ConnectionType::Wireless24G,
        filter: CollectionFilter::PageUsage(0xFF43, 0x0202),
        protocol: SteelSeriesProtocol::Arctis7,
    },
    SteelSeriesModel {
        pid: 0x12AD,
        canonical_pid: 0x12AD,
        name: "SteelSeries Arctis 7 (2019)",
        device_type: DeviceType::Headset,
        connection: ConnectionType::Wireless24G,
        filter: CollectionFilter::PageUsage(0xFF43, 0x0202),
        protocol: SteelSeriesProtocol::Arctis7,
    },
    SteelSeriesModel {
        pid: 0x1252,
        canonical_pid: 0x1252,
        name: "SteelSeries Arctis Pro",
        device_type: DeviceType::Headset,
        connection: ConnectionType::Wireless24G,
        filter: CollectionFilter::PageUsage(0xFF43, 0x0202),
        protocol: SteelSeriesProtocol::Arctis7,
    },
    SteelSeriesModel {
        pid: 0x12C2,
        canonical_pid: 0x12C2,
        name: "SteelSeries Arctis 9",
        device_type: DeviceType::Headset,
        connection: ConnectionType::Wireless24G,
        filter: CollectionFilter::Interface(0),
        protocol: SteelSeriesProtocol::Arctis9,
    },
    SteelSeriesModel {
        pid: 0x1290,
        canonical_pid: 0x1290,
        name: "SteelSeries Arctis Pro Wireless",
        device_type: DeviceType::Headset,
        connection: ConnectionType::Wireless24G,
        filter: CollectionFilter::Interface(0),
        protocol: SteelSeriesProtocol::ArctisProWireless,
    },
    SteelSeriesModel {
        pid: 0x12E0,
        canonical_pid: 0x12E0,
        name: "SteelSeries Arctis Nova Pro Wireless",
        device_type: DeviceType::Headset,
        connection: ConnectionType::Wireless24G,
        filter: CollectionFilter::Interface(4),
        protocol: SteelSeriesProtocol::NovaProWireless,
    },
    SteelSeriesModel {
        pid: 0x12E5,
        canonical_pid: 0x12E5,
        name: "SteelSeries Arctis Nova Pro Wireless",
        device_type: DeviceType::Headset,
        connection: ConnectionType::Wireless24G,
        filter: CollectionFilter::Interface(4),
        protocol: SteelSeriesProtocol::NovaProWireless,
    },
    SteelSeriesModel {
        pid: 0x225D,
        canonical_pid: 0x225D,
        name: "SteelSeries Arctis Nova Pro Wireless",
        device_type: DeviceType::Headset,
        connection: ConnectionType::Wireless24G,
        filter: CollectionFilter::Interface(4),
        protocol: SteelSeriesProtocol::NovaProWireless,
    },
    // Arctis 7+
    SteelSeriesModel {
        pid: 0x220E,
        canonical_pid: 0x220E,
        name: "SteelSeries Arctis 7+",
        device_type: DeviceType::Headset,
        connection: ConnectionType::Wireless24G,
        filter: CollectionFilter::PageUsage(0xFFC0, 0x0001),
        protocol: SteelSeriesProtocol::Arctis7Plus,
    },
    SteelSeriesModel {
        pid: 0x2212,
        canonical_pid: 0x2212,
        name: "SteelSeries Arctis 7+",
        device_type: DeviceType::Headset,
        connection: ConnectionType::Wireless24G,
        filter: CollectionFilter::PageUsage(0xFFC0, 0x0001),
        protocol: SteelSeriesProtocol::Arctis7Plus,
    },
    SteelSeriesModel {
        pid: 0x2216,
        canonical_pid: 0x2216,
        name: "SteelSeries Arctis 7+",
        device_type: DeviceType::Headset,
        connection: ConnectionType::Wireless24G,
        filter: CollectionFilter::PageUsage(0xFFC0, 0x0001),
        protocol: SteelSeriesProtocol::Arctis7Plus,
    },
    SteelSeriesModel {
        pid: 0x2236,
        canonical_pid: 0x2236,
        name: "SteelSeries Arctis 7+",
        device_type: DeviceType::Headset,
        connection: ConnectionType::Wireless24G,
        filter: CollectionFilter::PageUsage(0xFFC0, 0x0001),
        protocol: SteelSeriesProtocol::Arctis7Plus,
    },
    // Nova 5 / 5X / 3P
    SteelSeriesModel {
        pid: 0x2232,
        canonical_pid: 0x2232,
        name: "SteelSeries Arctis Nova 5",
        device_type: DeviceType::Headset,
        connection: ConnectionType::Wireless24G,
        filter: CollectionFilter::PageUsage(0xFFC0, 0x0001),
        protocol: SteelSeriesProtocol::Nova5,
    },
    SteelSeriesModel {
        pid: 0x2253,
        canonical_pid: 0x2253,
        name: "SteelSeries Arctis Nova 5X",
        device_type: DeviceType::Headset,
        connection: ConnectionType::Wireless24G,
        filter: CollectionFilter::PageUsage(0xFFC0, 0x0001),
        protocol: SteelSeriesProtocol::Nova5,
    },
    SteelSeriesModel {
        pid: 0x2255,
        canonical_pid: 0x2255,
        name: "SteelSeries Arctis Nova 5X",
        device_type: DeviceType::Headset,
        connection: ConnectionType::Wireless24G,
        filter: CollectionFilter::PageUsage(0xFFC0, 0x0001),
        protocol: SteelSeriesProtocol::Nova5,
    },
    SteelSeriesModel {
        pid: 0x2264,
        canonical_pid: 0x2264,
        name: "SteelSeries Arctis Nova 5X",
        device_type: DeviceType::Headset,
        connection: ConnectionType::Wireless24G,
        filter: CollectionFilter::PageUsage(0xFFC0, 0x0001),
        protocol: SteelSeriesProtocol::Nova5,
    },
    SteelSeriesModel {
        pid: 0x2269,
        canonical_pid: 0x2269,
        name: "SteelSeries Arctis Nova 3P Wireless",
        device_type: DeviceType::Headset,
        connection: ConnectionType::Wireless24G,
        filter: CollectionFilter::PageUsage(0xFFC0, 0x0001),
        protocol: SteelSeriesProtocol::Nova5,
    },
    SteelSeriesModel {
        pid: 0x226D,
        canonical_pid: 0x226D,
        name: "SteelSeries Arctis Nova 3P Wireless",
        device_type: DeviceType::Headset,
        connection: ConnectionType::Wireless24G,
        filter: CollectionFilter::PageUsage(0xFFC0, 0x0001),
        protocol: SteelSeriesProtocol::Nova5,
    },
    // GameBuds
    SteelSeriesModel {
        pid: 0x230A,
        canonical_pid: 0x230A,
        name: "SteelSeries Arctis GameBuds",
        device_type: DeviceType::Headset,
        connection: ConnectionType::Wireless24G,
        filter: CollectionFilter::PageUsage(0xFFC0, 0x0001),
        protocol: SteelSeriesProtocol::GameBuds,
    },
    SteelSeriesModel {
        pid: 0x2317,
        canonical_pid: 0x2317,
        name: "SteelSeries Arctis GameBuds X",
        device_type: DeviceType::Headset,
        connection: ConnectionType::Wireless24G,
        filter: CollectionFilter::PageUsage(0xFFC0, 0x0001),
        protocol: SteelSeriesProtocol::GameBuds,
    },
    // Nova 7 (discrete 0..4)
    SteelSeriesModel {
        pid: 0x2202,
        canonical_pid: 0x2202,
        name: "SteelSeries Arctis Nova 7",
        device_type: DeviceType::Headset,
        connection: ConnectionType::Wireless24G,
        filter: CollectionFilter::PageUsage(0xFFC0, 0x0001),
        protocol: SteelSeriesProtocol::Nova7 { discrete: true },
    },
    SteelSeriesModel {
        pid: 0x2206,
        canonical_pid: 0x2206,
        name: "SteelSeries Arctis Nova 7",
        device_type: DeviceType::Headset,
        connection: ConnectionType::Wireless24G,
        filter: CollectionFilter::PageUsage(0xFFC0, 0x0001),
        protocol: SteelSeriesProtocol::Nova7 { discrete: true },
    },
    SteelSeriesModel {
        pid: 0x220A,
        canonical_pid: 0x220A,
        name: "SteelSeries Arctis Nova 7",
        device_type: DeviceType::Headset,
        connection: ConnectionType::Wireless24G,
        filter: CollectionFilter::PageUsage(0xFFC0, 0x0001),
        protocol: SteelSeriesProtocol::Nova7 { discrete: true },
    },
    SteelSeriesModel {
        pid: 0x223A,
        canonical_pid: 0x223A,
        name: "SteelSeries Arctis Nova 7",
        device_type: DeviceType::Headset,
        connection: ConnectionType::Wireless24G,
        filter: CollectionFilter::PageUsage(0xFFC0, 0x0001),
        protocol: SteelSeriesProtocol::Nova7 { discrete: true },
    },
    SteelSeriesModel {
        pid: 0x227A,
        canonical_pid: 0x227A,
        name: "SteelSeries Arctis Nova 7",
        device_type: DeviceType::Headset,
        connection: ConnectionType::Wireless24G,
        filter: CollectionFilter::PageUsage(0xFFC0, 0x0001),
        protocol: SteelSeriesProtocol::Nova7 { discrete: true },
    },
    SteelSeriesModel {
        pid: 0x22A4,
        canonical_pid: 0x22A4,
        name: "SteelSeries Arctis Nova 7",
        device_type: DeviceType::Headset,
        connection: ConnectionType::Wireless24G,
        filter: CollectionFilter::PageUsage(0xFFC0, 0x0001),
        protocol: SteelSeriesProtocol::Nova7 { discrete: true },
    },
    // Nova 7 (percent)
    SteelSeriesModel {
        pid: 0x22A1,
        canonical_pid: 0x22A1,
        name: "SteelSeries Arctis Nova 7",
        device_type: DeviceType::Headset,
        connection: ConnectionType::Wireless24G,
        filter: CollectionFilter::PageUsage(0xFFC0, 0x0001),
        protocol: SteelSeriesProtocol::Nova7 { discrete: false },
    },
    SteelSeriesModel {
        pid: 0x227E,
        canonical_pid: 0x227E,
        name: "SteelSeries Arctis Nova 7",
        device_type: DeviceType::Headset,
        connection: ConnectionType::Wireless24G,
        filter: CollectionFilter::PageUsage(0xFFC0, 0x0001),
        protocol: SteelSeriesProtocol::Nova7 { discrete: false },
    },
    SteelSeriesModel {
        pid: 0x2258,
        canonical_pid: 0x2258,
        name: "SteelSeries Arctis Nova 7",
        device_type: DeviceType::Headset,
        connection: ConnectionType::Wireless24G,
        filter: CollectionFilter::PageUsage(0xFFC0, 0x0001),
        protocol: SteelSeriesProtocol::Nova7 { discrete: false },
    },
    SteelSeriesModel {
        pid: 0x229E,
        canonical_pid: 0x229E,
        name: "SteelSeries Arctis Nova 7",
        device_type: DeviceType::Headset,
        connection: ConnectionType::Wireless24G,
        filter: CollectionFilter::PageUsage(0xFFC0, 0x0001),
        protocol: SteelSeriesProtocol::Nova7 { discrete: false },
    },
    SteelSeriesModel {
        pid: 0x22AD,
        canonical_pid: 0x22AD,
        name: "SteelSeries Arctis Nova 7",
        device_type: DeviceType::Headset,
        connection: ConnectionType::Wireless24G,
        filter: CollectionFilter::PageUsage(0xFFC0, 0x0001),
        protocol: SteelSeriesProtocol::Nova7 { discrete: false },
    },
    SteelSeriesModel {
        pid: 0x22A9,
        canonical_pid: 0x22A9,
        name: "SteelSeries Arctis Nova 7",
        device_type: DeviceType::Headset,
        connection: ConnectionType::Wireless24G,
        filter: CollectionFilter::PageUsage(0xFFC0, 0x0001),
        protocol: SteelSeriesProtocol::Nova7 { discrete: false },
    },
    SteelSeriesModel {
        pid: 0x22A5,
        canonical_pid: 0x22A5,
        name: "SteelSeries Arctis Nova 7",
        device_type: DeviceType::Headset,
        connection: ConnectionType::Wireless24G,
        filter: CollectionFilter::PageUsage(0xFFC0, 0x0001),
        protocol: SteelSeriesProtocol::Nova7 { discrete: false },
    },
    SteelSeriesModel {
        pid: 0x22A7,
        canonical_pid: 0x22A7,
        name: "SteelSeries Arctis Nova 7",
        device_type: DeviceType::Headset,
        connection: ConnectionType::Wireless24G,
        filter: CollectionFilter::PageUsage(0xFFC0, 0x0001),
        protocol: SteelSeriesProtocol::Nova7 { discrete: false },
    },
    SteelSeriesModel {
        pid: 0x22AB,
        canonical_pid: 0x22AB,
        name: "SteelSeries Arctis Nova 7",
        device_type: DeviceType::Headset,
        connection: ConnectionType::Wireless24G,
        filter: CollectionFilter::PageUsage(0xFFC0, 0x0001),
        protocol: SteelSeriesProtocol::Nova7 { discrete: false },
    },
    // Mice — Aerox / Prime
    SteelSeriesModel {
        pid: 0x1838,
        canonical_pid: 0x1838,
        name: "SteelSeries Aerox 3 Wireless",
        device_type: DeviceType::Mouse,
        connection: ConnectionType::Wireless24G,
        filter: CollectionFilter::Interface(3),
        protocol: SteelSeriesProtocol::AeroxSteps { wired: false },
    },
    SteelSeriesModel {
        pid: 0x183A,
        canonical_pid: 0x1838,
        name: "SteelSeries Aerox 3 Wireless",
        device_type: DeviceType::Mouse,
        connection: ConnectionType::Wired,
        filter: CollectionFilter::Interface(3),
        protocol: SteelSeriesProtocol::AeroxSteps { wired: true },
    },
    SteelSeriesModel {
        pid: 0x1878,
        canonical_pid: 0x1878,
        name: "SteelSeries Aerox 3 Wireless CS2",
        device_type: DeviceType::Mouse,
        connection: ConnectionType::Wireless24G,
        filter: CollectionFilter::Interface(3),
        protocol: SteelSeriesProtocol::AeroxSteps { wired: false },
    },
    SteelSeriesModel {
        pid: 0x187A,
        canonical_pid: 0x1878,
        name: "SteelSeries Aerox 3 Wireless CS2",
        device_type: DeviceType::Mouse,
        connection: ConnectionType::Wired,
        filter: CollectionFilter::Interface(3),
        protocol: SteelSeriesProtocol::AeroxSteps { wired: true },
    },
    SteelSeriesModel {
        pid: 0x1890,
        canonical_pid: 0x1890,
        name: "SteelSeries Aerox 3 Wireless Gen 2",
        device_type: DeviceType::Mouse,
        connection: ConnectionType::Wireless24G,
        filter: CollectionFilter::Interface(3),
        protocol: SteelSeriesProtocol::AeroxPercent { wired: false },
    },
    SteelSeriesModel {
        pid: 0x1892,
        canonical_pid: 0x1890,
        name: "SteelSeries Aerox 3 Wireless Gen 2",
        device_type: DeviceType::Mouse,
        connection: ConnectionType::Wired,
        filter: CollectionFilter::Interface(3),
        protocol: SteelSeriesProtocol::AeroxPercent { wired: true },
    },
    SteelSeriesModel {
        pid: 0x1852,
        canonical_pid: 0x1852,
        name: "SteelSeries Aerox 5 Wireless",
        device_type: DeviceType::Mouse,
        connection: ConnectionType::Wireless24G,
        filter: CollectionFilter::Interface(3),
        protocol: SteelSeriesProtocol::AeroxSteps { wired: false },
    },
    SteelSeriesModel {
        pid: 0x1854,
        canonical_pid: 0x1852,
        name: "SteelSeries Aerox 5 Wireless",
        device_type: DeviceType::Mouse,
        connection: ConnectionType::Wired,
        filter: CollectionFilter::Interface(3),
        protocol: SteelSeriesProtocol::AeroxSteps { wired: true },
    },
    SteelSeriesModel {
        pid: 0x185C,
        canonical_pid: 0x185C,
        name: "SteelSeries Aerox 5 Wireless Destiny 2",
        device_type: DeviceType::Mouse,
        connection: ConnectionType::Wireless24G,
        filter: CollectionFilter::Interface(3),
        protocol: SteelSeriesProtocol::AeroxSteps { wired: false },
    },
    SteelSeriesModel {
        pid: 0x185E,
        canonical_pid: 0x185C,
        name: "SteelSeries Aerox 5 Wireless Destiny 2",
        device_type: DeviceType::Mouse,
        connection: ConnectionType::Wired,
        filter: CollectionFilter::Interface(3),
        protocol: SteelSeriesProtocol::AeroxSteps { wired: true },
    },
    SteelSeriesModel {
        pid: 0x1860,
        canonical_pid: 0x1860,
        name: "SteelSeries Aerox 5 Wireless Diablo IV",
        device_type: DeviceType::Mouse,
        connection: ConnectionType::Wireless24G,
        filter: CollectionFilter::Interface(3),
        protocol: SteelSeriesProtocol::AeroxSteps { wired: false },
    },
    SteelSeriesModel {
        pid: 0x1858,
        canonical_pid: 0x1858,
        name: "SteelSeries Aerox 9 Wireless",
        device_type: DeviceType::Mouse,
        connection: ConnectionType::Wireless24G,
        filter: CollectionFilter::Interface(3),
        protocol: SteelSeriesProtocol::AeroxSteps { wired: false },
    },
    SteelSeriesModel {
        pid: 0x185A,
        canonical_pid: 0x1858,
        name: "SteelSeries Aerox 9 Wireless",
        device_type: DeviceType::Mouse,
        connection: ConnectionType::Wired,
        filter: CollectionFilter::Interface(3),
        protocol: SteelSeriesProtocol::AeroxSteps { wired: true },
    },
    SteelSeriesModel {
        pid: 0x1874,
        canonical_pid: 0x1874,
        name: "SteelSeries Aerox 9 Wireless WOW",
        device_type: DeviceType::Mouse,
        connection: ConnectionType::Wireless24G,
        filter: CollectionFilter::Interface(3),
        protocol: SteelSeriesProtocol::AeroxSteps { wired: false },
    },
    SteelSeriesModel {
        pid: 0x1840,
        canonical_pid: 0x1840,
        name: "SteelSeries Prime Wireless",
        device_type: DeviceType::Mouse,
        connection: ConnectionType::Wireless24G,
        filter: CollectionFilter::Interface(3),
        protocol: SteelSeriesProtocol::AeroxSteps { wired: false },
    },
    SteelSeriesModel {
        pid: 0x1842,
        canonical_pid: 0x1840,
        name: "SteelSeries Prime Wireless",
        device_type: DeviceType::Mouse,
        connection: ConnectionType::Wired,
        filter: CollectionFilter::Interface(3),
        protocol: SteelSeriesProtocol::AeroxSteps { wired: true },
    },
    SteelSeriesModel {
        pid: 0x1848,
        canonical_pid: 0x1848,
        name: "SteelSeries Prime Mini Wireless",
        device_type: DeviceType::Mouse,
        connection: ConnectionType::Wireless24G,
        filter: CollectionFilter::Interface(3),
        protocol: SteelSeriesProtocol::AeroxSteps { wired: false },
    },
    SteelSeriesModel {
        pid: 0x184A,
        canonical_pid: 0x1848,
        name: "SteelSeries Prime Mini Wireless",
        device_type: DeviceType::Mouse,
        connection: ConnectionType::Wired,
        filter: CollectionFilter::Interface(3),
        protocol: SteelSeriesProtocol::AeroxSteps { wired: true },
    },
    // Rival
    SteelSeriesModel {
        pid: 0x1830,
        canonical_pid: 0x1830,
        name: "SteelSeries Rival 3 Wireless",
        device_type: DeviceType::Mouse,
        connection: ConnectionType::Wireless24G,
        filter: CollectionFilter::Interface(3),
        protocol: SteelSeriesProtocol::Rival,
    },
    SteelSeriesModel {
        pid: 0x1872,
        canonical_pid: 0x1872,
        name: "SteelSeries Rival 3 Wireless Gen 2",
        device_type: DeviceType::Mouse,
        connection: ConnectionType::Wireless24G,
        filter: CollectionFilter::Interface(3),
        protocol: SteelSeriesProtocol::Rival,
    },
    SteelSeriesModel {
        pid: 0x1726,
        canonical_pid: 0x172B,
        name: "SteelSeries Rival 650 Wireless",
        device_type: DeviceType::Mouse,
        connection: ConnectionType::Wireless24G,
        filter: CollectionFilter::Interface(0),
        protocol: SteelSeriesProtocol::Rival,
    },
    SteelSeriesModel {
        pid: 0x172B,
        canonical_pid: 0x172B,
        name: "SteelSeries Rival 650 Wireless",
        device_type: DeviceType::Mouse,
        connection: ConnectionType::Wired,
        filter: CollectionFilter::Interface(0),
        protocol: SteelSeriesProtocol::Rival,
    },
    SteelSeriesModel {
        pid: 0x1880,
        canonical_pid: 0x1880,
        name: "SteelSeries Rival Pro",
        device_type: DeviceType::Mouse,
        connection: ConnectionType::Wireless24G,
        filter: CollectionFilter::Interface(2),
        protocol: SteelSeriesProtocol::RivalPro,
    },
];

/// Device provider for SteelSeries wireless headsets and mice.
pub struct SteelSeriesProvider {
    custom_models: HashMap<(u16, u16), SteelSeriesModel>,
    aliases: HashMap<String, String>,
    transport_factory: TransportFactory,
}

impl SteelSeriesProvider {
    /// Creates a [`SteelSeriesProvider`] backed by the shared `hidapi` context.
    pub fn from_config(config: &AppConfig) -> Self {
        Self::with_factory(config, real_hid_factory())
    }

    /// Creates a [`SteelSeriesProvider`] with an injectable transport factory for tests.
    pub fn with_factory(config: &AppConfig, transport_factory: TransportFactory) -> Self {
        let mut custom_models = HashMap::new();
        for custom in &config.custom_devices {
            if custom
                .protocol
                .trim()
                .eq_ignore_ascii_case("steelseries_hid")
            {
                let filter = match (custom.usage_page, custom.usage) {
                    (Some(up), Some(u)) => CollectionFilter::PageUsage(up, u),
                    _ => CollectionFilter::Interface(3),
                };
                let protocol = match custom.parse_device_type() {
                    DeviceType::Headset => SteelSeriesProtocol::Nova7 { discrete: false },
                    _ => SteelSeriesProtocol::AeroxSteps { wired: false },
                };
                custom_models.insert(
                    (custom.vid, custom.pid),
                    SteelSeriesModel {
                        pid: custom.pid,
                        canonical_pid: custom.pid,
                        name: "SteelSeries Device",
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

    fn lookup_model(&self, info: &HidDeviceInfo) -> Option<SteelSeriesModel> {
        if let Some(model) = self.custom_models.get(&(info.vendor_id, info.product_id)) {
            return model.filter.matches(info).then_some(*model);
        }
        if info.vendor_id != STEELSERIES_VID {
            return None;
        }
        KNOWN_MODELS
            .iter()
            .copied()
            .find(|m| m.pid == info.product_id && m.filter.matches(info))
    }
}

impl DeviceProvider for SteelSeriesProvider {
    fn name(&self) -> &'static str {
        "steelseries_hid"
    }

    fn discover(&self, bus: &BusSnapshot) -> Vec<Box<dyn DeviceHandle>> {
        // Prefer wired entry when both cable and wireless receiver are attached for the same canonical PID.
        let mut matched: Vec<(&HidDeviceInfo, SteelSeriesModel)> = bus
            .hid_devices()
            .iter()
            .filter_map(|info| self.lookup_model(info).map(|m| (info, m)))
            .collect();
        matched.sort_by_key(|(_, m)| m.connection != ConnectionType::Wired);

        let mut seen = HashSet::new();
        let mut handles: Vec<Box<dyn DeviceHandle>> = Vec::new();
        for (info, model) in matched {
            let id = format!("steelseries:{:04x}", model.canonical_pid);
            if !seen.insert(id.clone()) {
                continue;
            }
            let name = self.resolve_name(&id, info.vendor_id, info.product_id, model.name);
            handles.push(Box::new(SteelSeriesHandle {
                id,
                name,
                path: info.path.clone(),
                model,
                transport_factory: Arc::clone(&self.transport_factory),
                transport: None,
            }));
        }
        handles
    }
}

struct SteelSeriesHandle {
    id: String,
    name: String,
    path: String,
    model: SteelSeriesModel,
    transport_factory: TransportFactory,
    transport: Option<Box<dyn HidTransport>>,
}

impl DeviceHandle for SteelSeriesHandle {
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
        let Some(transport) = self.transport.as_mut() else {
            return Err(DeviceError::Disconnected);
        };

        let reading = match steelseries_hid::query_battery(transport.as_mut(), self.model.protocol)
        {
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
            voltage_mv: None,
            last_updated: Instant::now(),
        })
    }
}

#[cfg(test)]
mod tests {
    use crate::core::model::BatteryLevel;

    use super::*;

    struct MockSteelTransport {
        reply: Vec<u8>,
    }

    impl HidTransport for MockSteelTransport {
        fn write_and_read(
            &mut self,
            _request: &[u8],
            response: &mut [u8],
            _timeout_ms: i32,
        ) -> Result<usize, DeviceError> {
            let n = self.reply.len().min(response.len());
            response[..n].copy_from_slice(&self.reply[..n]);
            Ok(n)
        }

        fn write_only(&mut self, _request: &[u8]) -> Result<(), DeviceError> {
            Ok(())
        }

        fn read_next(
            &mut self,
            response: &mut [u8],
            _timeout_ms: i32,
        ) -> Result<usize, DeviceError> {
            let n = self.reply.len().min(response.len());
            response[..n].copy_from_slice(&self.reply[..n]);
            Ok(n)
        }

        fn flush_input(&mut self) {}
    }

    #[test]
    fn discovers_nova7_headset_and_merges_aerox3_wired_over_wireless() {
        let factory: TransportFactory = Arc::new(|path| {
            let reply = if path.contains("nova7") {
                vec![0x00, 0x00, 3, 0x03] // discrete 3 -> 75% discharging
            } else {
                vec![0x92, 0x8F] // (15-1)*5 = 70% charging
            };
            Ok(Box::new(MockSteelTransport { reply }))
        });

        let provider = SteelSeriesProvider::with_factory(&AppConfig::default(), factory);
        let bus = BusSnapshot::from_hid_devices(vec![
            HidDeviceInfo {
                path: "mock://ss/nova7".to_owned(),
                vendor_id: STEELSERIES_VID,
                product_id: 0x2202,
                usage_page: 0xFFC0,
                usage: 0x0001,
                interface_number: 3,
                manufacturer: Some("SteelSeries".to_owned()),
                product: Some("Arctis Nova 7".to_owned()),
                serial_number: None,
            },
            HidDeviceInfo {
                path: "mock://ss/aerox3-rx".to_owned(),
                vendor_id: STEELSERIES_VID,
                product_id: 0x1838,
                usage_page: 0xFF00,
                usage: 0x0001,
                interface_number: 3,
                manufacturer: Some("SteelSeries".to_owned()),
                product: Some("Aerox 3 Wireless".to_owned()),
                serial_number: None,
            },
            HidDeviceInfo {
                path: "mock://ss/aerox3-usb".to_owned(),
                vendor_id: STEELSERIES_VID,
                product_id: 0x183A,
                usage_page: 0xFF00,
                usage: 0x0001,
                interface_number: 3,
                manufacturer: Some("SteelSeries".to_owned()),
                product: Some("Aerox 3 Wireless".to_owned()),
                serial_number: None,
            },
        ]);

        let mut handles = provider.discover(&bus);
        assert_eq!(handles.len(), 2);

        let aerox = handles
            .iter_mut()
            .find(|h| h.id() == "steelseries:1838")
            .expect("merged aerox")
            .poll()
            .expect("aerox poll");
        assert_eq!(aerox.connection, ConnectionType::Wired);
        assert_eq!(aerox.level, BatteryLevel::Percent(70));
        assert_eq!(aerox.state, PowerState::Charging);

        let nova7 = handles
            .iter_mut()
            .find(|h| h.id() == "steelseries:2202")
            .expect("nova7")
            .poll()
            .expect("nova7 poll");
        assert_eq!(nova7.device_type, DeviceType::Headset);
        assert_eq!(nova7.level, BatteryLevel::Percent(75));
        assert_eq!(nova7.state, PowerState::Discharging);
    }
}
