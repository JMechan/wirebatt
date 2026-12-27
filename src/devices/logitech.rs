//! Logitech HID++ 2.0 & 1.0 device driver (`VID 0x046D`, receivers, USB cable, and BT HID).

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use crate::config::AppConfig;
use crate::core::bus::{BusSnapshot, HidDeviceInfo};
use crate::core::model::{
    BatteryLevel, ConnectionType, DeviceError, DeviceSnapshot, DeviceType, PowerState,
};
use crate::core::provider::{DeviceHandle, DeviceProvider};
use crate::devices::atk::{real_hid_factory, TransportFactory};
use crate::protocols::logitech_hidpp::{
    HidppChannel, HidppReading, HidppReply, ERR_INVALID_SUB_ID, LOGITECH_VID,
};

#[derive(Debug, Clone)]
struct LogitechGroup {
    key: String,
    vid: u16,
    pid: u16,
    short: Option<HidDeviceInfo>,
    long: Option<HidDeviceInfo>,
}

/// Normalizes a Windows HID collection path so short & long collections of one physical interface share a key.
pub fn normalize_physical_path(info: &HidDeviceInfo) -> String {
    let lower = info.path.to_ascii_lowercase();
    if let (Some(a), Some(rest)) = (lower.find('#'), lower.find('#').map(|i| &lower[i + 1..])) {
        if let Some(b_rel) = rest.find('#') {
            let mut hw = rest[..b_rel].to_owned();
            let after_b = &rest[b_rel + 1..];
            if let Some(e_rel) = after_b.find('#') {
                let mut inst = after_b[..e_rel].to_owned();
                if let Some(col_idx) = hw.find("&col") {
                    let remove_len = (hw.len() - col_idx).min(6);
                    hw.replace_range(col_idx..col_idx + remove_len, "");
                }
                if let Some(amp_idx) = inst.rfind('&') {
                    inst.truncate(amp_idx);
                }
                let _ = a;
                return format!("{hw}#{inst}");
            }
        }
    }
    format!("{:04x}:{:04x}", info.vendor_id, info.product_id)
}

fn is_short_hidpp(info: &HidDeviceInfo) -> bool {
    (info.usage_page == 0xFF00 && info.usage == 0x0001)
        || (info.usage_page == 0xFF43 && info.usage == 0x0301)
}

fn is_long_hidpp(info: &HidDeviceInfo) -> bool {
    (info.usage_page == 0xFF00 && info.usage == 0x0002)
        || (info.usage_page == 0xFF43 && matches!(info.usage, 0x0202 | 0x0302))
}

fn is_bluetooth_hid_path(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    lower.contains("{00001812-") || lower.contains("{00001124-")
}

/// Device provider for Logitech wireless receivers (LIGHTSPEED / Unifying / Bolt) and direct HID++ links.
pub struct LogitechProvider {
    custom_ids: HashSet<(u16, u16)>,
    custom_names: HashMap<(u16, u16), String>,
    aliases: HashMap<String, String>,
    transport_factory: TransportFactory,
}

impl LogitechProvider {
    /// Creates a [`LogitechProvider`] backed by the shared `hidapi` context.
    pub fn from_config(config: &AppConfig) -> Self {
        Self::with_factory(config, real_hid_factory())
    }

    /// Creates a [`LogitechProvider`] with an injectable transport factory for unit testing.
    pub fn with_factory(config: &AppConfig, transport_factory: TransportFactory) -> Self {
        let mut custom_ids = HashSet::new();
        let mut custom_names = HashMap::new();
        for custom in &config.custom_devices {
            if custom
                .protocol
                .trim()
                .eq_ignore_ascii_case("logitech_hidpp")
            {
                custom_ids.insert((custom.vid, custom.pid));
                custom_names.insert((custom.vid, custom.pid), custom.name.clone());
            }
        }
        let aliases = config
            .aliases
            .iter()
            .map(|(k, v)| (k.to_ascii_lowercase(), v.clone()))
            .collect();
        Self {
            custom_ids,
            custom_names,
            aliases,
            transport_factory,
        }
    }

    fn resolve_name(&self, id: &str, vid: u16, pid: u16, detected: Option<String>) -> String {
        let vid_pid = format!("{vid:04x}:{pid:04x}");
        if let Some(alias) = self
            .aliases
            .get(&id.to_ascii_lowercase())
            .or_else(|| self.aliases.get(&vid_pid))
        {
            return alias.clone();
        }
        if let Some(name) = detected.filter(|s| !s.trim().is_empty()) {
            return name;
        }
        if let Some(custom) = self.custom_names.get(&(vid, pid)) {
            return custom.clone();
        }
        format!("Logitech ({vid:04X}:{pid:04X})")
    }

    fn collect_groups(&self, bus: &BusSnapshot) -> Vec<LogitechGroup> {
        let mut groups: Vec<LogitechGroup> = Vec::new();
        let mut index_by_key: HashMap<String, usize> = HashMap::new();

        for info in bus.hid_devices() {
            let vid_match = info.vendor_id == LOGITECH_VID
                || self.custom_ids.contains(&(info.vendor_id, info.product_id));
            if !vid_match {
                continue;
            }
            let short_match = is_short_hidpp(info);
            let long_match = is_long_hidpp(info);
            if !short_match && !long_match {
                continue;
            }

            let key = normalize_physical_path(info);
            let group_idx = match index_by_key.get(&key).copied() {
                Some(idx) => idx,
                None => {
                    let idx = groups.len();
                    index_by_key.insert(key.clone(), idx);
                    groups.push(LogitechGroup {
                        key,
                        vid: info.vendor_id,
                        pid: info.product_id,
                        short: None,
                        long: None,
                    });
                    idx
                }
            };
            if short_match && groups[group_idx].short.is_none() {
                groups[group_idx].short = Some(info.clone());
            }
            if long_match && groups[group_idx].long.is_none() {
                groups[group_idx].long = Some(info.clone());
            }
        }

        groups
    }
}

impl DeviceProvider for LogitechProvider {
    fn name(&self) -> &'static str {
        "logitech_hidpp"
    }

    fn discover(&self, bus: &BusSnapshot) -> Vec<Box<dyn DeviceHandle>> {
        let mut handles: Vec<Box<dyn DeviceHandle>> = Vec::new();
        let mut seen_group_suffix: HashMap<u16, usize> = HashMap::new();

        for group in self.collect_groups(bus) {
            let primary = group.long.as_ref().or(group.short.as_ref());
            let Some(primary_info) = primary else {
                continue;
            };

            let short_tx = group
                .short
                .as_ref()
                .and_then(|info| (self.transport_factory)(&info.path).ok());
            let long_tx = group
                .long
                .as_ref()
                .and_then(|info| (self.transport_factory)(&info.path).ok());
            if short_tx.is_none() && long_tx.is_none() {
                continue;
            }

            let channel = Arc::new(Mutex::new(HidppChannel::new(short_tx, long_tx)));
            let product = primary_info
                .product
                .as_deref()
                .map(str::trim)
                .unwrap_or_default();
            let is_bt = is_bluetooth_hid_path(&primary_info.path);
            let is_receiver = product.to_ascii_lowercase().contains("receiver");
            let slot_count = seen_group_suffix.entry(group.pid).or_insert(0);
            *slot_count += 1;
            let suffix = if *slot_count > 1 {
                format!("#{slot_count}")
            } else {
                String::new()
            };

            let indices: Vec<u8> = if is_bt {
                vec![0xFF]
            } else if is_receiver {
                (1..=6).collect()
            } else {
                let direct_ok = channel
                    .lock()
                    .ok()
                    .and_then(|mut ch| ch.ping(0xFF, 250).ok())
                    .is_some_and(|r| matches!(r, Ok(v) if v >= 2));
                if direct_ok {
                    vec![0xFF]
                } else {
                    (1..=6).collect()
                }
            };

            for dev_idx in indices {
                let Ok(mut ch) = channel.lock() else {
                    break;
                };
                let ping_timeout = if dev_idx == 0xFF { 300 } else { 250 };
                let ping = match ch.ping(dev_idx, ping_timeout) {
                    Ok(p) => p,
                    Err(_) => break,
                };

                let (is_v1, detected_name, detected_type, unit_id, cached_feature, initial_reading) =
                    match ping {
                        Ok(major) if major >= 2 => {
                            let (name, kind) =
                                ch.read_name_and_type(dev_idx).unwrap_or((None, None));
                            let unit_id = ch.read_unit_id(dev_idx).unwrap_or(None);
                            let mut cached_feat = None;
                            let reading = ch
                                .read_battery_20(dev_idx, group.pid, &mut cached_feat)
                                .unwrap_or(None);
                            if reading.is_none() {
                                continue;
                            }
                            (false, name, kind, unit_id, cached_feat, reading)
                        }
                        Err(HidppReply::ProtocolError(ERR_INVALID_SUB_ID)) => {
                            let reading = ch.read_battery_10(dev_idx).unwrap_or(None);
                            if reading.is_none() {
                                continue;
                            }
                            let fallback_name =
                                (!product.is_empty() && !is_receiver).then(|| product.to_owned());
                            (true, fallback_name, None, None, None, reading)
                        }
                        _ => continue,
                    };

                let id = match unit_id {
                    Some(unit) => format!("logi:unit:{unit}"),
                    None => format!("logi:{:04x}{suffix}:{dev_idx}", group.pid),
                };
                let name = self.resolve_name(&id, group.vid, group.pid, detected_name);
                let device_type = detected_type.unwrap_or_else(|| infer_kind(&name, primary_info));
                let connection = if is_bt {
                    ConnectionType::Bluetooth
                } else if dev_idx == 0xFF {
                    ConnectionType::Wired
                } else {
                    ConnectionType::Wireless24G
                };

                handles.push(Box::new(LogitechDeviceHandle {
                    id,
                    name,
                    device_type,
                    connection,
                    pid: group.pid,
                    dev_idx,
                    is_v1,
                    cached_feature,
                    initial_reading,
                    channel: Arc::clone(&channel),
                    _group_key: group.key.clone(),
                }));
            }
        }

        handles
    }
}

fn infer_kind(name: &str, info: &HidDeviceInfo) -> DeviceType {
    let lower = name.to_ascii_lowercase();
    if lower.contains("headset")
        || lower.contains("g733")
        || lower.contains("g535")
        || info.usage_page == 0xFF43
    {
        DeviceType::Headset
    } else if lower.contains("keyboard") || lower.contains("mx keys") || lower.contains("g915") {
        DeviceType::Keyboard
    } else if lower.contains("mouse") || lower.contains("superlight") || lower.contains("mx master")
    {
        DeviceType::Mouse
    } else {
        DeviceType::Other
    }
}

struct LogitechDeviceHandle {
    id: String,
    name: String,
    device_type: DeviceType,
    connection: ConnectionType,
    pid: u16,
    dev_idx: u8,
    is_v1: bool,
    cached_feature: Option<(u16, u8)>,
    initial_reading: Option<HidppReading>,
    channel: Arc<Mutex<HidppChannel>>,
    _group_key: String,
}

impl DeviceHandle for LogitechDeviceHandle {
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
        let reading = if let Some(cached) = self.initial_reading.take() {
            Some(cached)
        } else {
            let mut ch = self
                .channel
                .lock()
                .map_err(|_| DeviceError::Io("logitech channel lock poisoned".to_owned()))?;
            if self.is_v1 {
                ch.read_battery_10(self.dev_idx)?
            } else {
                ch.read_battery_20(self.dev_idx, self.pid, &mut self.cached_feature)?
            }
        };

        let (level, state, voltage_mv) = match reading {
            Some(r) => (r.level, r.state, r.voltage_mv),
            None => (BatteryLevel::Percent(0), PowerState::Sleeping, None),
        };

        Ok(DeviceSnapshot {
            id: self.id.clone(),
            name: self.name.clone(),
            device_type: self.device_type,
            connection: self.connection,
            level,
            state,
            voltage_mv,
            last_updated: Instant::now(),
        })
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;

    use crate::protocols::hid_vendor::HidTransport;

    use super::*;

    struct MockHidppTransport {
        replies: Mutex<VecDeque<Vec<u8>>>,
    }

    impl HidTransport for MockHidppTransport {
        fn write_and_read(
            &mut self,
            _request: &[u8],
            _response: &mut [u8],
            _timeout_ms: i32,
        ) -> Result<usize, DeviceError> {
            Err(DeviceError::Unsupported("use write_only".to_owned()))
        }

        fn write_only(&mut self, _request: &[u8]) -> Result<(), DeviceError> {
            Ok(())
        }

        fn read_next(
            &mut self,
            response: &mut [u8],
            _timeout_ms: i32,
        ) -> Result<usize, DeviceError> {
            match self.replies.lock().expect("lock").pop_front() {
                Some(pkt) => {
                    let n = pkt.len().min(response.len());
                    response[..n].copy_from_slice(&pkt[..n]);
                    Ok(n)
                }
                None => Err(DeviceError::Timeout),
            }
        }

        fn flush_input(&mut self) {}
    }

    fn logi_hid(pid: u16, usage_page: u16, usage: u16, product: &str, path: &str) -> HidDeviceInfo {
        HidDeviceInfo {
            path: path.to_owned(),
            vendor_id: LOGITECH_VID,
            product_id: pid,
            usage_page,
            usage,
            interface_number: 2,
            manufacturer: Some("Logitech".to_owned()),
            product: Some(product.to_owned()),
            serial_number: None,
        }
    }

    #[test]
    fn normalizes_windows_collection_paths_to_one_group() {
        let a = logi_hid(
            0xC547,
            0xFF00,
            0x0001,
            "USB Receiver",
            r"\\?\hid#vid_046d&pid_c547&mi_02&col01#8&2a2b3c4d&0&0000#{4d1e55b2}",
        );
        let b = logi_hid(
            0xC547,
            0xFF00,
            0x0002,
            "USB Receiver",
            r"\\?\hid#vid_046d&pid_c547&mi_02&col02#8&2a2b3c4d&0&0001#{4d1e55b2}",
        );
        assert_eq!(normalize_physical_path(&a), normalize_physical_path(&b));
    }

    #[test]
    fn discovers_receiver_hidpp20_device_and_handles_sleeping_poll() {
        let mut replies = VecDeque::new();
        // Slot 1: ping -> HID++ 4.2
        replies.push_back(vec![0x11, 0x01, 0x00, 0x1A, 4, 2, 0x5A]);
        // DEVICE_NAME idx -> 0x03, len=5, "GPX 2", type=0x03 (Mouse)
        replies.push_back(vec![0x11, 0x01, 0x00, 0x0A, 0x03, 0, 0]);
        replies.push_back(vec![0x11, 0x01, 0x03, 0x0A, 5, 0, 0]);
        replies.push_back(vec![
            0x11, 0x01, 0x03, 0x1A, b'G', b'P', b'X', b' ', b'2', 0,
        ]);
        replies.push_back(vec![0x11, 0x01, 0x03, 0x2A, 0x03, 0, 0]);
        // DEVICE_INFO idx -> 0 (none)
        replies.push_back(vec![0x11, 0x01, 0x00, 0x0A, 0x00, 0, 0]);
        // UNIFIED_BATTERY idx -> 0x06, status 81% discharging
        replies.push_back(vec![0x11, 0x01, 0x00, 0x0A, 0x06, 0, 0]);
        replies.push_back(vec![0x11, 0x01, 0x06, 0x1A, 81, 0x04, 0]);
        // Slots 2..=6 empty (error 0x09)
        for slot in 2..=6u8 {
            replies.push_back(vec![0x10, slot, 0x8F, 0x00, 0x1A, 0x09, 0]);
        }

        let shared = Arc::new(Mutex::new(replies));
        let factory: TransportFactory = Arc::new(move |_| {
            let drained = shared.lock().expect("lock").clone();
            shared.lock().expect("lock").clear();
            Ok(Box::new(MockHidppTransport {
                replies: Mutex::new(drained),
            }))
        });

        let provider = LogitechProvider::with_factory(&AppConfig::default(), factory);
        let bus = BusSnapshot::from_hid_devices(vec![logi_hid(
            0xC547,
            0xFF00,
            0x0002,
            "USB Receiver",
            r"\\?\hid#vid_046d&pid_c547&mi_02&col02#8&1&0&0001#{guid}",
        )]);

        let mut handles = provider.discover(&bus);
        assert_eq!(handles.len(), 1);
        assert_eq!(handles[0].id(), "logi:c547:1");
        assert_eq!(handles[0].display_name(), "Logitech GPX 2");
        assert_eq!(handles[0].device_type(), DeviceType::Mouse);

        let snap = handles[0].poll().expect("initial poll");
        assert_eq!(snap.level, BatteryLevel::Percent(81));
        assert_eq!(snap.connection, ConnectionType::Wireless24G);
        assert_eq!(snap.state, PowerState::Discharging);

        // Next poll times out -> Sleeping (preserves last valid level in manager)
        let sleep = handles[0].poll().expect("sleeping poll");
        assert_eq!(sleep.state, PowerState::Sleeping);
    }

    #[test]
    fn discovers_hidpp10_legacy_receiver_slot() {
        let mut replies = VecDeque::new();
        // Slot 1 returns INVALID_SUB_ID (0x01) -> HID++ 1.0
        replies.push_back(vec![0x10, 0x01, 0x8F, 0x00, 0x1A, ERR_INVALID_SUB_ID, 0]);
        // reg 0x0D unsupported, reg 0x07 returns level 6 (75%)
        replies.push_back(vec![0x10, 0x01, 0x8F, 0x81, 0x0D, 0x02, 0]);
        replies.push_back(vec![0x10, 0x01, 0x81, 0x07, 6, 0x22, 0]);
        for slot in 2..=6u8 {
            replies.push_back(vec![0x10, slot, 0x8F, 0x00, 0x1A, 0x09, 0]);
        }

        let shared = Arc::new(Mutex::new(replies));
        let factory: TransportFactory = Arc::new(move |_| {
            let drained = shared.lock().expect("lock").clone();
            shared.lock().expect("lock").clear();
            Ok(Box::new(MockHidppTransport {
                replies: Mutex::new(drained),
            }))
        });

        let provider = LogitechProvider::with_factory(&AppConfig::default(), factory);
        let bus = BusSnapshot::from_hid_devices(vec![logi_hid(
            0xC52B,
            0xFF00,
            0x0001,
            "Unifying Receiver",
            r"\\?\hid#vid_046d&pid_c52b&mi_02&col01#8&2&0&0000#{guid}",
        )]);

        let mut handles = provider.discover(&bus);
        assert_eq!(handles.len(), 1);
        let snap = handles[0].poll().expect("hidpp 1.0 poll");
        assert_eq!(snap.level, BatteryLevel::Percent(75));
        assert_eq!(snap.state, PowerState::Charging);
    }
}
