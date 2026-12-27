//! Corsair wireless driver (Bragi / Slipstream receivers, Void headsets, Compx Sabre V2 Pro).

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use crate::config::AppConfig;
use crate::core::bus::BusSnapshot;
use crate::core::model::{
    BatteryLevel, ConnectionType, DeviceError, DeviceSnapshot, DeviceType, PowerState,
};
use crate::core::provider::{DeviceHandle, DeviceProvider};
use crate::devices::atk::{real_hid_factory, TransportFactory};
use crate::protocols::compx_nordic52;
use crate::protocols::corsair_bragi::{
    self, BragiClient, BRAGI_USAGE_PAGE, CORSAIR_VID, PROP_BATTERY_LEVEL, PROP_CHARGE_STATUS,
    PROP_CHILDREN, PROP_PRODUCT_ID,
};
use crate::protocols::hid_vendor::HidTransport;

const VOID_PIDS: &[u16] = &[
    0x1B1C, 0x1B27, 0x0A14, 0x0A16, 0x0A17, 0x0A1D, 0x0A1A, 0x1B2A, 0x1B23, 0x1B29, 0x0A55, 0x0A51,
    0x0A52, 0x0A38, 0x0A4F, 0x0A2B, 0x0A75, 0x0A56,
];

const BRAGI_PIDS: &[u16] = &[
    0x2A08, 0x2A02, 0x0A97, 0x0A64, 0x0A62, 0x0A3E, 0x0A3D, 0x2B00, 0x2B22, 0x1BDC, 0x1BA6,
];

fn compx_model_name(pid: u16) -> Option<&'static str> {
    match pid {
        0x2B2A | 0x2B28 => Some("Corsair Sabre V2 Pro Ultralight"),
        0x2B34 => Some("Corsair Sabre V2 Pro Wireless MG"),
        0x2B35 => Some("Corsair Sabre V2 Pro Wireless CF"),
        _ => None,
    }
}

fn paired_model(dev_pid: u32) -> Option<(&'static str, DeviceType)> {
    match dev_pid {
        0x1B7E => Some(("Corsair Dark Core RGB Pro SE", DeviceType::Mouse)),
        _ => None,
    }
}

fn is_headset_pid(pid: u32) -> bool {
    matches!(pid >> 8, 0x0A | 0x2A)
}

fn infer_type_from_name(name: &str) -> DeviceType {
    let lower = name.to_ascii_lowercase();
    if lower.contains("headset")
        || lower.contains("void")
        || lower.contains("hs80")
        || lower.contains("virtuoso")
    {
        DeviceType::Headset
    } else if lower.contains("keyboard") || lower.contains("k65") || lower.contains("k70") {
        DeviceType::Keyboard
    } else if lower.contains("mouse")
        || lower.contains("sabre")
        || lower.contains("scimitar")
        || lower.contains("dark core")
        || lower.contains("harpoon")
        || lower.contains("m75")
    {
        DeviceType::Mouse
    } else {
        DeviceType::Other
    }
}

/// Device provider for Corsair wireless peripherals.
pub struct CorsairProvider {
    custom_bragi: HashMap<(u16, u16), String>,
    aliases: HashMap<String, String>,
    transport_factory: TransportFactory,
}

impl CorsairProvider {
    /// Creates a [`CorsairProvider`] backed by the shared `hidapi` context.
    pub fn from_config(config: &AppConfig) -> Self {
        Self::with_factory(config, real_hid_factory())
    }

    /// Creates a [`CorsairProvider`] with an injectable transport factory for testing.
    pub fn with_factory(config: &AppConfig, transport_factory: TransportFactory) -> Self {
        let mut custom_bragi = HashMap::new();
        for custom in &config.custom_devices {
            if custom.protocol.trim().eq_ignore_ascii_case("corsair_bragi") {
                custom_bragi.insert((custom.vid, custom.pid), custom.name.clone());
            }
        }
        let aliases = config
            .aliases
            .iter()
            .map(|(k, v)| (k.to_ascii_lowercase(), v.clone()))
            .collect();
        Self {
            custom_bragi,
            aliases,
            transport_factory,
        }
    }

    fn resolve_name(&self, id: &str, vid: u16, pid: u16, fallback: String) -> String {
        let vid_pid = format!("{vid:04x}:{pid:04x}");
        if let Some(alias) = self
            .aliases
            .get(&id.to_ascii_lowercase())
            .or_else(|| self.aliases.get(&vid_pid))
        {
            return alias.clone();
        }
        if let Some(custom) = self.custom_bragi.get(&(vid, pid)) {
            return custom.clone();
        }
        fallback
    }
}

impl DeviceProvider for CorsairProvider {
    fn name(&self) -> &'static str {
        "corsair_bragi"
    }

    fn discover(&self, bus: &BusSnapshot) -> Vec<Box<dyn DeviceHandle>> {
        let mut handles: Vec<Box<dyn DeviceHandle>> = Vec::new();
        let mut claimed_products: HashSet<(u16, u16)> = HashSet::new();

        for info in bus.hid_devices() {
            let vid = info.vendor_id;
            let pid = info.product_id;
            let is_custom = self.custom_bragi.contains_key(&(vid, pid));
            if (vid != CORSAIR_VID && !is_custom) || claimed_products.contains(&(vid, pid)) {
                continue;
            }

            // 1. Legacy Void wireless headsets
            if vid == CORSAIR_VID
                && VOID_PIDS.contains(&pid)
                && matches!(info.usage_page, 0xFFC5 | 0xFF00)
            {
                let id = format!("corsair:{pid:04x}");
                let product = info
                    .product
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("Corsair Void Wireless");
                let name = self.resolve_name(&id, vid, pid, product.to_owned());
                claimed_products.insert((vid, pid));
                handles.push(Box::new(CorsairVoidHandle {
                    id,
                    name,
                    path: info.path.clone(),
                    transport_factory: Arc::clone(&self.transport_factory),
                    transport: None,
                }));
                continue;
            }

            // 2. Compx-based Corsair mice (Sabre V2 Pro series)
            if vid == CORSAIR_VID
                && info.usage_page == compx_nordic52::USAGE_PAGE
                && info.usage == compx_nordic52::USAGE
            {
                if let Some(model_name) = compx_model_name(pid) {
                    let id = format!("corsair:{pid:04x}");
                    let name = self.resolve_name(&id, vid, pid, model_name.to_owned());
                    claimed_products.insert((vid, pid));
                    handles.push(Box::new(CorsairCompxHandle {
                        id,
                        name,
                        path: info.path.clone(),
                        transport_factory: Arc::clone(&self.transport_factory),
                        transport: None,
                    }));
                    continue;
                }
            }

            // 3. Bragi / Slipstream receivers and direct devices
            let is_bragi_coll = info.usage_page == BRAGI_USAGE_PAGE
                || ((BRAGI_PIDS.contains(&pid) || is_custom)
                    && (info.usage_page >= 0xFF00 || info.interface_number == 4));
            if !is_bragi_coll {
                continue;
            }

            let Ok(mut transport) = (self.transport_factory)(&info.path) else {
                continue;
            };
            let mut client = BragiClient::new(false);
            let children_mask = client
                .get_property(transport.as_mut(), 0x08, PROP_CHILDREN)
                .ok()
                .flatten();
            let product = info
                .product
                .as_deref()
                .map(str::trim)
                .unwrap_or("Corsair Wireless Device");
            let is_receiver =
                product.is_empty() || product.to_ascii_lowercase().contains("receiver");

            let mut found_targets = Vec::new();
            for target in corsair_bragi::bragi_targets(children_mask) {
                if target == 0x08 && !found_targets.is_empty() {
                    break;
                }
                let Ok(Some(level_permille)) =
                    client.get_property(transport.as_mut(), target, PROP_BATTERY_LEVEL)
                else {
                    continue;
                };
                if level_permille > 1000 {
                    continue;
                }
                let charge_status = client
                    .get_property(transport.as_mut(), target, PROP_CHARGE_STATUS)
                    .ok()
                    .flatten();
                let (level, state) =
                    corsair_bragi::parse_bragi_battery(level_permille, charge_status);

                let mut dev_name = product.to_owned();
                let mut dev_type = infer_type_from_name(product);
                if target != 0x08 {
                    if let Ok(Some(child_pid)) =
                        client.get_property(transport.as_mut(), target, PROP_PRODUCT_ID)
                    {
                        if let Some((known_name, known_kind)) = paired_model(child_pid) {
                            dev_name = known_name.to_owned();
                            dev_type = known_kind;
                        } else if is_headset_pid(child_pid) {
                            dev_type = DeviceType::Headset;
                            if is_receiver {
                                dev_name = "Corsair Wireless Headset".to_owned();
                            }
                        } else if is_receiver {
                            dev_name = "Corsair Wireless Device".to_owned();
                        }
                    }
                }
                if dev_type == DeviceType::Other && is_headset_pid(pid as u32) {
                    dev_type = DeviceType::Headset;
                }

                let id = format!("corsair:{pid:04x}:{target}");
                let name = self.resolve_name(&id, vid, pid, dev_name);
                let connection = if target == 0x08 {
                    ConnectionType::Wired
                } else {
                    ConnectionType::Wireless24G
                };
                found_targets.push((id, name, dev_type, connection, target, level, state));
            }

            if !found_targets.is_empty() {
                claimed_products.insert((vid, pid));
                let shared_tx = Arc::new(Mutex::new(transport));
                let shared_client = Arc::new(Mutex::new(client));
                for (id, name, device_type, connection, target, level, state) in found_targets {
                    handles.push(Box::new(CorsairBragiHandle {
                        id,
                        name,
                        device_type,
                        connection,
                        target,
                        initial_reading: Some((level, state)),
                        transport: Arc::clone(&shared_tx),
                        client: Arc::clone(&shared_client),
                    }));
                }
            }
        }

        handles
    }
}

struct CorsairBragiHandle {
    id: String,
    name: String,
    device_type: DeviceType,
    connection: ConnectionType,
    target: u8,
    initial_reading: Option<(BatteryLevel, PowerState)>,
    transport: Arc<Mutex<Box<dyn HidTransport>>>,
    client: Arc<Mutex<BragiClient>>,
}

impl DeviceHandle for CorsairBragiHandle {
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
        let (level, state) = if let Some(cached) = self.initial_reading.take() {
            cached
        } else {
            let mut tx = self
                .transport
                .lock()
                .map_err(|_| DeviceError::Io("corsair transport lock poisoned".into()))?;
            let mut client = self
                .client
                .lock()
                .map_err(|_| DeviceError::Io("corsair client lock poisoned".into()))?;
            match client.get_property(tx.as_mut(), self.target, PROP_BATTERY_LEVEL)? {
                Some(permille) if permille <= 1000 => {
                    let charge = client
                        .get_property(tx.as_mut(), self.target, PROP_CHARGE_STATUS)
                        .ok()
                        .flatten();
                    corsair_bragi::parse_bragi_battery(permille, charge)
                }
                _ => (BatteryLevel::Percent(0), PowerState::Sleeping),
            }
        };

        Ok(DeviceSnapshot {
            id: self.id.clone(),
            name: self.name.clone(),
            device_type: self.device_type,
            connection: self.connection,
            level,
            state,
            voltage_mv: None,
            last_updated: Instant::now(),
        })
    }
}

struct CorsairVoidHandle {
    id: String,
    name: String,
    path: String,
    transport_factory: TransportFactory,
    transport: Option<Box<dyn HidTransport>>,
}

impl DeviceHandle for CorsairVoidHandle {
    fn id(&self) -> &str {
        &self.id
    }

    fn display_name(&self) -> &str {
        &self.name
    }

    fn device_type(&self) -> DeviceType {
        DeviceType::Headset
    }

    fn poll(&mut self) -> Result<DeviceSnapshot, DeviceError> {
        if self.transport.is_none() {
            self.transport = Some((self.transport_factory)(&self.path)?);
        }
        let Some(tx) = self.transport.as_mut() else {
            return Err(DeviceError::Disconnected);
        };
        let (level, state) = match corsair_bragi::query_void_battery(tx.as_mut()) {
            Ok(res) => res,
            Err(err) => {
                if matches!(err, DeviceError::Io(_) | DeviceError::Disconnected) {
                    self.transport = None;
                }
                return Err(err);
            }
        };
        Ok(DeviceSnapshot {
            id: self.id.clone(),
            name: self.name.clone(),
            device_type: DeviceType::Headset,
            connection: ConnectionType::Wireless24G,
            level,
            state,
            voltage_mv: None,
            last_updated: Instant::now(),
        })
    }
}

struct CorsairCompxHandle {
    id: String,
    name: String,
    path: String,
    transport_factory: TransportFactory,
    transport: Option<Box<dyn HidTransport>>,
}

impl DeviceHandle for CorsairCompxHandle {
    fn id(&self) -> &str {
        &self.id
    }

    fn display_name(&self) -> &str {
        &self.name
    }

    fn device_type(&self) -> DeviceType {
        DeviceType::Mouse
    }

    fn poll(&mut self) -> Result<DeviceSnapshot, DeviceError> {
        if self.transport.is_none() {
            self.transport = Some((self.transport_factory)(&self.path)?);
        }
        let Some(tx) = self.transport.as_mut() else {
            return Err(DeviceError::Disconnected);
        };
        let reading = match compx_nordic52::query_battery(tx.as_mut()) {
            Ok(r) => r,
            Err(err) => {
                if matches!(err, DeviceError::Io(_) | DeviceError::Disconnected) {
                    self.transport = None;
                }
                return Err(err);
            }
        };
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
            device_type: DeviceType::Mouse,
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
    use std::collections::VecDeque;

    use crate::core::bus::HidDeviceInfo;

    use super::*;

    struct ScriptedCorsair {
        replies: Mutex<VecDeque<Vec<u8>>>,
    }

    impl HidTransport for ScriptedCorsair {
        fn write_and_read(
            &mut self,
            _request: &[u8],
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
    fn discovers_slipstream_child_void_headset_and_compx_sabre() {
        let factory: TransportFactory = Arc::new(|path| {
            let replies = if path.contains("slipstream") {
                VecDeque::from(vec![
                    // PROP_CHILDREN (0x36) on target 0x08 -> bit 1 (slot 0x09) active
                    vec![0x02, 0x00, 0x02, 0x00, 0x02, 0x00, 0x00, 0x00],
                    // PROP_BATTERY_LEVEL (0x0F) on target 0x09 (source 0x01) -> 680 permille
                    vec![0x02, 0x01, 0x02, 0x00, 0xA8, 0x02, 0x00, 0x00],
                    // PROP_CHARGE_STATUS (0x10) on target 0x09 -> 1 (charging)
                    vec![0x02, 0x01, 0x02, 0x00, 0x01, 0x00, 0x00, 0x00],
                    // PROP_PRODUCT_ID (0x12) on target 0x09 -> 0x1B7E (Dark Core RGB Pro SE)
                    vec![0x02, 0x01, 0x02, 0x00, 0x7E, 0x1B, 0x00, 0x00],
                ])
            } else if path.contains("void") {
                VecDeque::from(vec![vec![0xC9, 0x64, 91, 0x00, 0x01]])
            } else {
                VecDeque::from(vec![vec![
                    0x08, 0x04, 0, 0, 0, 0, 77, 0, 0x0F, 0xA0, 0, 0, 0, 0, 0, 0, 0,
                ]])
            };
            Ok(Box::new(ScriptedCorsair {
                replies: Mutex::new(replies),
            }))
        });

        let provider = CorsairProvider::with_factory(&AppConfig::default(), factory);
        let bus = BusSnapshot::from_hid_devices(vec![
            HidDeviceInfo {
                path: "mock://corsair/slipstream".to_owned(),
                vendor_id: CORSAIR_VID,
                product_id: 0x1BDC,
                usage_page: BRAGI_USAGE_PAGE,
                usage: 0x0001,
                interface_number: 3,
                manufacturer: Some("Corsair".to_owned()),
                product: Some("SLIPSTREAM Receiver".to_owned()),
                serial_number: None,
            },
            HidDeviceInfo {
                path: "mock://corsair/void".to_owned(),
                vendor_id: CORSAIR_VID,
                product_id: 0x0A55,
                usage_page: 0xFFC5,
                usage: 0x0001,
                interface_number: 3,
                manufacturer: Some("Corsair".to_owned()),
                product: Some("CORSAIR VOID ELITE".to_owned()),
                serial_number: None,
            },
            HidDeviceInfo {
                path: "mock://corsair/sabre".to_owned(),
                vendor_id: CORSAIR_VID,
                product_id: 0x2B2A,
                usage_page: compx_nordic52::USAGE_PAGE,
                usage: compx_nordic52::USAGE,
                interface_number: 2,
                manufacturer: Some("Corsair".to_owned()),
                product: Some("Sabre V2 Pro".to_owned()),
                serial_number: None,
            },
        ]);

        let mut handles = provider.discover(&bus);
        assert_eq!(handles.len(), 3);

        let bragi = handles[0].poll().expect("bragi poll");
        assert_eq!(bragi.name, "Corsair Dark Core RGB Pro SE");
        assert_eq!(bragi.level, BatteryLevel::Percent(68));
        assert_eq!(bragi.state, PowerState::Charging);

        let void_hs = handles[1].poll().expect("void poll");
        assert_eq!(void_hs.level, BatteryLevel::Percent(91));
        assert_eq!(void_hs.device_type, DeviceType::Headset);

        let sabre = handles[2].poll().expect("sabre poll");
        assert_eq!(sabre.level, BatteryLevel::Percent(77));
        assert_eq!(sabre.voltage_mv, Some(4000));
    }
}
