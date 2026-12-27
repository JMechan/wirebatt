//! Razer wireless mice, keyboards, and HyperSpeed multi-device receivers (`VID 0x1532`).

use std::collections::{HashMap, HashSet};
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
use crate::protocols::razer_feature::{
    self, RazerCommand, RazerCommandOutcome, CMD_CLASS_MISC, CMD_CLASS_POWER, CMD_GET_BATTERY,
    CMD_GET_SLOTS, DEFAULT_RETRY_DELAY, RAZER_VID,
};

const KNOWN_KEYBOARD_PIDS: &[u16] = &[
    0x0258, 0x025A, 0x025C, 0x0271, 0x0290, 0x0292, 0x0296, 0x0298, 0x02B9, 0x02BA, 0x02C9, 0x02CD,
    0x02D2, 0x02D4, 0x02D5, 0x02D7, 0x02E0, 0x02E1, 0x02EA,
];

/// Returns the documented OpenRazer battery transaction ID for known keyboards, if fixed.
pub fn keyboard_battery_tid(pid: u16) -> Option<u8> {
    match pid {
        0x025C | 0x0271 | 0x0290 | 0x0296 | 0x02BA | 0x02C9 | 0x02D2 | 0x02D5 => Some(0x9F),
        0x0258 | 0x0292 | 0x0298 | 0x02B9 | 0x02CD | 0x02D4 | 0x02D7 => Some(0x1F),
        0x025A => Some(0x3F),
        _ => None,
    }
}

/// Strips redundant receiver/connection suffixes from Razer USB product strings.
pub fn clean_razer_name(raw: &str) -> String {
    let mut name = raw.trim().to_owned();
    for suffix in [
        " HyperSpeed Dongle",
        " Wireless Receiver",
        " Receiver",
        " Dongle",
        " (Wireless)",
        " (Wired)",
    ] {
        if let Some(stripped) = name.strip_suffix(suffix) {
            name = stripped.trim().to_owned();
        }
    }
    if name.is_empty() {
        "Razer Device".to_owned()
    } else {
        name
    }
}

fn known_slot_name(pid: u16, kind: DeviceType) -> String {
    match pid {
        0x00A8 => "Razer Naga V2 Pro".to_owned(),
        0x00DF => "Razer Viper V3 Pro SE".to_owned(),
        0x0296 => "Razer DeathStalker V2 Pro TKL".to_owned(),
        0x02D5 => "Razer BlackWidow V4 TKL HyperSpeed".to_owned(),
        _ if kind == DeviceType::Keyboard => format!("Razer Keyboard ({pid:04X})"),
        _ => format!("Razer Mouse ({pid:04X})"),
    }
}

fn infer_device_type(pid: u16, product: &str) -> DeviceType {
    if KNOWN_KEYBOARD_PIDS.contains(&pid) {
        return DeviceType::Keyboard;
    }
    let lower = product.to_ascii_lowercase();
    if lower.contains("keyboard")
        || lower.contains("blackwidow")
        || lower.contains("deathstalker")
        || lower.contains("huntsman")
        || lower.contains("ornata")
    {
        DeviceType::Keyboard
    } else if lower.contains("headset")
        || lower.contains("blackshark")
        || lower.contains("kraken")
        || lower.contains("barracuda")
    {
        DeviceType::Headset
    } else {
        DeviceType::Mouse
    }
}

fn canonical_razer_id(pid: u16) -> String {
    let key_pid = if pid == 0x00A5 { 0x00A6 } else { pid };
    format!("razer:{key_pid:04x}")
}

/// Device provider for Razer wireless peripherals speaking the 90-byte feature-report protocol.
pub struct RazerProvider {
    custom_names: HashMap<(u16, u16), String>,
    aliases: HashMap<String, String>,
    transport_factory: TransportFactory,
    retry_delay: Duration,
}

impl RazerProvider {
    /// Creates a [`RazerProvider`] backed by the shared `hidapi` context.
    pub fn from_config(config: &AppConfig) -> Self {
        Self::with_factory_and_delay(config, real_hid_factory(), DEFAULT_RETRY_DELAY)
    }

    /// Creates a [`RazerProvider`] with an injectable transport factory and zero retry delay for tests.
    pub fn with_factory(config: &AppConfig, transport_factory: TransportFactory) -> Self {
        Self::with_factory_and_delay(config, transport_factory, Duration::ZERO)
    }

    /// Creates a [`RazerProvider`] with explicit factory and feature-report polling delay.
    pub fn with_factory_and_delay(
        config: &AppConfig,
        transport_factory: TransportFactory,
        retry_delay: Duration,
    ) -> Self {
        let mut custom_names = HashMap::new();
        for custom in &config.custom_devices {
            if custom.protocol.trim().eq_ignore_ascii_case("razer_feature") {
                custom_names.insert((custom.vid, custom.pid), custom.name.clone());
            }
        }
        let aliases = config
            .aliases
            .iter()
            .map(|(k, v)| (k.to_ascii_lowercase(), v.clone()))
            .collect();
        Self {
            custom_names,
            aliases,
            transport_factory,
            retry_delay,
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
        if let Some(custom) = self.custom_names.get(&(vid, pid)) {
            return custom.clone();
        }
        fallback
    }
}

impl DeviceProvider for RazerProvider {
    fn name(&self) -> &'static str {
        "razer_feature"
    }

    fn discover(&self, bus: &BusSnapshot) -> Vec<Box<dyn DeviceHandle>> {
        let mut grouped: HashMap<(u16, u16), Vec<&HidDeviceInfo>> = HashMap::new();
        for info in bus.hid_devices() {
            let matched = info.vendor_id == RAZER_VID
                || self
                    .custom_names
                    .contains_key(&(info.vendor_id, info.product_id));
            if !matched {
                continue;
            }
            if info.usage_page >= 0xFF00 || info.interface_number == 0 {
                grouped
                    .entry((info.vendor_id, info.product_id))
                    .or_default()
                    .push(info);
            }
        }

        let mut handles: Vec<Box<dyn DeviceHandle>> = Vec::new();
        let mut seen_ids = HashSet::new();

        for ((vid, pid), mut candidates) in grouped {
            candidates.sort_by_key(|c| (c.usage_page < 0xFF00, c.interface_number != 0));
            for info in candidates {
                let Ok(mut transport) = (self.transport_factory)(&info.path) else {
                    continue;
                };

                // 1. Check HyperSpeed multi-device receiver slot list first.
                let slot_cmd = RazerCommand {
                    tid: 0x1F,
                    class: CMD_CLASS_MISC,
                    cmd_id: CMD_GET_SLOTS,
                    data_size: 0x31,
                    first_arg: 0x10,
                };
                if let RazerCommandOutcome::Ok(slot_args) =
                    razer_feature::exchange_command(transport.as_mut(), slot_cmd, self.retry_delay)
                {
                    if let Some(slots) = razer_feature::parse_hyperspeed_slots(&slot_args) {
                        for (slot_pid, slot_tid, active) in slots {
                            let id = canonical_razer_id(slot_pid);
                            if !seen_ids.insert(id.clone()) {
                                continue;
                            }
                            let device_type = if slot_tid == 0x9F {
                                DeviceType::Keyboard
                            } else {
                                DeviceType::Mouse
                            };
                            let name = self.resolve_name(
                                &id,
                                vid,
                                slot_pid,
                                known_slot_name(slot_pid, device_type),
                            );
                            let initial_reading = if active {
                                razer_feature::query_battery_with_tid(
                                    transport.as_mut(),
                                    slot_tid,
                                    self.retry_delay,
                                )
                                .ok()
                                .flatten()
                            } else {
                                None
                            };
                            handles.push(Box::new(RazerDeviceHandle {
                                id,
                                name,
                                device_type,
                                connection: ConnectionType::Wireless24G,
                                path: info.path.clone(),
                                tid: slot_tid,
                                retry_delay: self.retry_delay,
                                transport_factory: Arc::clone(&self.transport_factory),
                                transport: None,
                                initial_reading: Some(initial_reading),
                            }));
                        }
                        break;
                    }
                }

                // 2. Single-device probe using documented keyboard TID or standard candidate TIDs.
                let candidate_tids: &[u8] = match keyboard_battery_tid(pid) {
                    Some(0x9F) => &[0x9F],
                    Some(0x1F) => &[0x1F],
                    Some(0x3F) => &[0x3F],
                    _ => &[0x1F, 0x3F, 0xFF, 0x08, 0x9F],
                };
                let mut matched_tid = None;
                let mut matched_reading = None;
                let mut saw_offline = None;

                for &tid in candidate_tids {
                    match razer_feature::exchange_command(
                        transport.as_mut(),
                        RazerCommand {
                            tid,
                            class: CMD_CLASS_POWER,
                            cmd_id: CMD_GET_BATTERY,
                            data_size: 0x02,
                            first_arg: 0,
                        },
                        self.retry_delay,
                    ) {
                        RazerCommandOutcome::Ok(args) => {
                            let level_percent = razer_feature::scale_battery_raw(args[1]);
                            let is_charging = matches!(
                                razer_feature::exchange_command(
                                    transport.as_mut(),
                                    RazerCommand {
                                        tid,
                                        class: CMD_CLASS_POWER,
                                        cmd_id: razer_feature::CMD_GET_CHARGING,
                                        data_size: 0x02,
                                        first_arg: 0,
                                    },
                                    self.retry_delay,
                                ),
                                RazerCommandOutcome::Ok(chg) if chg[1] == 1
                            );
                            matched_tid = Some(tid);
                            matched_reading = Some(razer_feature::RazerBatteryReading {
                                level_percent,
                                is_charging,
                            });
                            break;
                        }
                        RazerCommandOutcome::Offline => {
                            saw_offline.get_or_insert(tid);
                        }
                        RazerCommandOutcome::Unsupported | RazerCommandOutcome::NoReply => {}
                    }
                }

                let final_tid = matched_tid.or(saw_offline);
                let Some(tid) = final_tid else {
                    continue;
                };
                let id = canonical_razer_id(pid);
                if !seen_ids.insert(id.clone()) {
                    break;
                }
                let raw_name = info
                    .product
                    .as_deref()
                    .map(clean_razer_name)
                    .unwrap_or_else(|| format!("Razer Device ({pid:04X})"));
                let name = self.resolve_name(&id, vid, pid, raw_name.clone());
                let device_type = infer_device_type(pid, &raw_name);
                let connection = if pid == 0x00A5 {
                    ConnectionType::Wired
                } else {
                    ConnectionType::Wireless24G
                };

                handles.push(Box::new(RazerDeviceHandle {
                    id,
                    name,
                    device_type,
                    connection,
                    path: info.path.clone(),
                    tid,
                    retry_delay: self.retry_delay,
                    transport_factory: Arc::clone(&self.transport_factory),
                    transport: Some(transport),
                    initial_reading: Some(matched_reading),
                }));
                break;
            }
        }

        handles
    }
}

struct RazerDeviceHandle {
    id: String,
    name: String,
    device_type: DeviceType,
    connection: ConnectionType,
    path: String,
    tid: u8,
    retry_delay: Duration,
    transport_factory: TransportFactory,
    transport: Option<Box<dyn HidTransport>>,
    initial_reading: Option<Option<razer_feature::RazerBatteryReading>>,
}

impl DeviceHandle for RazerDeviceHandle {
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
            cached
        } else {
            if self.transport.is_none() {
                self.transport = Some((self.transport_factory)(&self.path)?);
            }
            let Some(transport) = self.transport.as_mut() else {
                return Err(DeviceError::Disconnected);
            };
            match razer_feature::query_battery_with_tid(
                transport.as_mut(),
                self.tid,
                self.retry_delay,
            ) {
                Ok(reading) => reading,
                Err(err) => {
                    if matches!(err, DeviceError::Io(_) | DeviceError::Disconnected) {
                        self.transport = None;
                    }
                    return Err(err);
                }
            }
        };

        let (level, state) = match reading {
            Some(r) if r.is_charging && r.level_percent >= 100 => {
                (BatteryLevel::Percent(100), PowerState::Full)
            }
            Some(r) if r.is_charging => {
                (BatteryLevel::Percent(r.level_percent), PowerState::Charging)
            }
            Some(r) => (
                BatteryLevel::Percent(r.level_percent),
                PowerState::Discharging,
            ),
            None => (BatteryLevel::Percent(0), PowerState::Sleeping),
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

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use crate::protocols::razer_feature::{compute_crc, REPORT_LEN};

    use super::*;

    fn mk_reply(
        status: u8,
        tid: u8,
        class: u8,
        cmd_id: u8,
        data_size: u8,
        args: &[u8],
    ) -> [u8; REPORT_LEN] {
        let mut payload = [0u8; 90];
        payload[0] = status;
        payload[1] = tid;
        payload[5] = data_size;
        payload[6] = class;
        payload[7] = cmd_id;
        payload[8..8 + args.len()].copy_from_slice(args);
        payload[88] = compute_crc(&payload);
        let mut full = [0u8; REPORT_LEN];
        full[1..].copy_from_slice(&payload);
        full
    }

    type RazerHandlerFn = Arc<dyn Fn(&[u8]) -> Option<[u8; REPORT_LEN]> + Send + Sync>;

    struct DynamicRazerTransport {
        handler: RazerHandlerFn,
        last_reply: Option<[u8; REPORT_LEN]>,
    }

    impl HidTransport for DynamicRazerTransport {
        fn write_and_read(
            &mut self,
            _request: &[u8],
            _response: &mut [u8],
            _timeout_ms: i32,
        ) -> Result<usize, DeviceError> {
            Err(DeviceError::Unsupported("feature only".to_owned()))
        }

        fn send_feature_report(&mut self, data: &[u8]) -> Result<(), DeviceError> {
            self.last_reply = (self.handler)(data);
            Ok(())
        }

        fn get_feature_report(&mut self, buf: &mut [u8]) -> Result<usize, DeviceError> {
            let reply = self.last_reply.take().ok_or(DeviceError::Timeout)?;
            buf[..REPORT_LEN].copy_from_slice(&reply);
            Ok(REPORT_LEN)
        }
    }

    #[test]
    fn discovers_razer_mouse_and_cleans_receiver_name() {
        assert_eq!(
            clean_razer_name("Razer Viper V3 Pro HyperSpeed Dongle"),
            "Razer Viper V3 Pro"
        );
        let count = Arc::new(Mutex::new(0u32));
        let count_cb = Arc::clone(&count);
        let factory: TransportFactory = Arc::new(move |_| {
            let count_cb = Arc::clone(&count_cb);
            Ok(Box::new(DynamicRazerTransport {
                handler: Arc::new(move |req| {
                    let tid = req[2];
                    let class = req[7];
                    let cmd = req[8];
                    if class == 0x00 && cmd == 0xBF {
                        return Some(mk_reply(0x05, tid, class, cmd, 0x31, &[]));
                    }
                    if tid == 0x1F && class == 0x07 && cmd == 0x80 {
                        let mut c = count_cb.lock().expect("lock");
                        *c += 1;
                        if *c >= 2 {
                            return Some(mk_reply(0x04, tid, class, cmd, 0x02, &[]));
                        }
                        return Some(mk_reply(0x02, tid, class, cmd, 0x02, &[0, 204]));
                    }
                    if tid == 0x1F && class == 0x07 && cmd == 0x84 {
                        return Some(mk_reply(0x02, tid, class, cmd, 0x02, &[0, 0]));
                    }
                    Some(mk_reply(0x05, tid, class, cmd, req[6], &[]))
                }),
                last_reply: None,
            }))
        });

        let provider = RazerProvider::with_factory(&AppConfig::default(), factory);
        let bus = BusSnapshot::from_hid_devices(vec![HidDeviceInfo {
            path: "mock://razer/viper".to_owned(),
            vendor_id: RAZER_VID,
            product_id: 0x00A6,
            usage_page: 0xFF00,
            usage: 0x0001,
            interface_number: 0,
            manufacturer: Some("Razer".to_owned()),
            product: Some("Razer Viper V2 Pro Wireless Receiver".to_owned()),
            serial_number: None,
        }]);

        let mut handles = provider.discover(&bus);
        assert_eq!(handles.len(), 1);
        assert_eq!(handles[0].id(), "razer:00a6");
        assert_eq!(handles[0].display_name(), "Razer Viper V2 Pro");
        assert_eq!(handles[0].device_type(), DeviceType::Mouse);

        let s1 = handles[0].poll().expect("first poll");
        assert_eq!(s1.level, BatteryLevel::Percent(80));
        assert_eq!(s1.state, PowerState::Discharging);

        let s2 = handles[0].poll().expect("sleeping poll");
        assert_eq!(s2.state, PowerState::Sleeping);
    }

    #[test]
    fn discovers_hyperspeed_multi_device_receiver_slots() {
        let factory: TransportFactory = Arc::new(|_| {
            Ok(Box::new(DynamicRazerTransport {
                handler: Arc::new(|req| {
                    let tid = req[2];
                    let class = req[7];
                    let cmd = req[8];
                    if class == 0x00 && cmd == 0xBF {
                        return Some(mk_reply(
                            0x02,
                            tid,
                            class,
                            cmd,
                            0x31,
                            &[2, 1, 0x00, 0xDF, 1, 0x02, 0x96],
                        ));
                    }
                    if class == 0x07 && cmd == 0x80 && tid == 0x1F {
                        return Some(mk_reply(0x02, tid, class, cmd, 0x02, &[0, 128]));
                    }
                    if class == 0x07 && cmd == 0x80 && tid == 0x9F {
                        return Some(mk_reply(0x02, tid, class, cmd, 0x02, &[0, 255]));
                    }
                    if class == 0x07 && cmd == 0x84 {
                        return Some(mk_reply(
                            0x02,
                            tid,
                            class,
                            cmd,
                            0x02,
                            &[0, u8::from(tid == 0x9F)],
                        ));
                    }
                    None
                }),
                last_reply: None,
            }))
        });

        let provider = RazerProvider::with_factory(&AppConfig::default(), factory);
        let bus = BusSnapshot::from_hid_devices(vec![HidDeviceInfo {
            path: "mock://razer/hyperspeed".to_owned(),
            vendor_id: RAZER_VID,
            product_id: 0x00DF,
            usage_page: 0xFF00,
            usage: 0x0001,
            interface_number: 0,
            manufacturer: Some("Razer".to_owned()),
            product: Some("HyperSpeed Multi-Device Dongle".to_owned()),
            serial_number: None,
        }]);

        let mut handles = provider.discover(&bus);
        assert_eq!(handles.len(), 2);
        let mouse = handles[0].poll().expect("mouse slot");
        assert_eq!(mouse.id, "razer:00df");
        assert_eq!(mouse.level, BatteryLevel::Percent(50));
        assert_eq!(mouse.state, PowerState::Discharging);
        assert_eq!(mouse.device_type, DeviceType::Mouse);

        let kbd = handles[1].poll().expect("keyboard slot");
        assert_eq!(kbd.id, "razer:0296");
        assert_eq!(kbd.level, BatteryLevel::Percent(100));
        assert_eq!(kbd.state, PowerState::Full);
        assert_eq!(kbd.device_type, DeviceType::Keyboard);
    }
}
