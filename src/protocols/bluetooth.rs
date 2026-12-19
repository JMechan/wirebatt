//! Dual-channel standard Bluetooth battery discovery (Windows PnP + WinRT BLE GATT).

use std::collections::HashMap;
use std::ptr;
use std::sync::OnceLock;

use windows::core::{GUID, HSTRING, PCWSTR};
use windows::Devices::Bluetooth::GenericAttributeProfile::{
    GattCharacteristicUuids, GattCommunicationStatus, GattServiceUuids,
};
use windows::Devices::Bluetooth::{
    BluetoothCacheMode, BluetoothConnectionStatus, BluetoothLEDevice,
};
use windows::Devices::Enumeration::DeviceInformation;
use windows::Storage::Streams::DataReader;
use windows::Win32::Devices::DeviceAndDriverInstallation::{
    SetupDiDestroyDeviceInfoList, SetupDiEnumDeviceInfo, SetupDiGetClassDevsW,
    SetupDiGetDeviceInstanceIdW, SetupDiGetDevicePropertyW, DIGCF_ALLCLASSES, DIGCF_PRESENT,
    HDEVINFO, SP_DEVINFO_DATA,
};
use windows::Win32::Devices::Properties::{
    DEVPKEY_Device_ContainerId, DEVPKEY_Device_DeviceDesc, DEVPKEY_Device_FriendlyName,
    DEVPROPTYPE, DEVPROP_TYPE_BOOLEAN, DEVPROP_TYPE_BYTE, DEVPROP_TYPE_GUID, DEVPROP_TYPE_STRING,
    DEVPROP_TYPE_UINT32,
};
use windows::Win32::Foundation::{DEVPROPKEY, RPC_E_CHANGED_MODE};
use windows::Win32::System::Com::{CoInitializeEx, COINIT_MULTITHREADED};

use crate::core::model::{DeviceError, DeviceType};

/// `{104EA319-6EE2-4701-BD47-8DDBF425BBE5}` PID 2 — Windows Bluetooth battery percentage (`BYTE`).
const DEVPKEY_BLUETOOTH_BATTERY: DEVPROPKEY = DEVPROPKEY {
    fmtid: GUID::from_u128(0x104EA319_6EE2_4701_BD47_8DDBF425BBE5),
    pid: 2,
};

/// `{2BD67D8B-8BEB-48D5-87E0-6CDA3428040A}` PID 1 — Bluetooth device address (`STRING`).
const DEVPKEY_BLUETOOTH_DEVICE_ADDRESS: DEVPROPKEY = DEVPROPKEY {
    fmtid: GUID::from_u128(0x2BD67D8B_8BEB_48D5_87E0_6CDA3428040A),
    pid: 1,
};

/// `{2BD67D8B-8BEB-48D5-87E0-6CDA3428040A}` PID 10 — Bluetooth Class of Device (`UINT32`).
const DEVPKEY_BLUETOOTH_CLASS_OF_DEVICE: DEVPROPKEY = DEVPROPKEY {
    fmtid: GUID::from_u128(0x2BD67D8B_8BEB_48D5_87E0_6CDA3428040A),
    pid: 10,
};

/// `{83DA6326-97A6-4088-9453-A1923F573B29}` PID 15 — Device connection state (`DEVPROP_BOOLEAN`).
const DEVPKEY_DEVICE_IS_CONNECTED: DEVPROPKEY = DEVPROPKEY {
    fmtid: GUID::from_u128(0x83DA6326_97A6_4088_9453_A1923F573B29),
    pid: 15,
};

/// Underlying Bluetooth transport type.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BluetoothTransportKind {
    Classic,
    Ble,
}

impl BluetoothTransportKind {
    /// Returns the short diagnostic/UI label (`"BT"` or `"BLE"`).
    pub fn label(self) -> &'static str {
        match self {
            Self::Classic => "BT",
            Self::Ble => "BLE",
        }
    }
}

/// Source channel that supplied the battery reading.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BluetoothBatterySource {
    Pnp,
    BleGatt,
    PnpAndGatt,
}

impl BluetoothBatterySource {
    /// Returns a human-readable source tag for diagnostics.
    pub fn label(self) -> &'static str {
        match self {
            Self::Pnp => "PnP",
            Self::BleGatt => "BLE GATT",
            Self::PnpAndGatt => "PnP+GATT",
        }
    }
}

/// Normalized metadata and battery snapshot for a discovered Bluetooth peripheral.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BluetoothDeviceInfo {
    pub mac: String,
    pub name: String,
    pub transport: BluetoothTransportKind,
    pub connected: bool,
    pub battery_percent: Option<u8>,
    pub battery_source: Option<BluetoothBatterySource>,
    pub class_of_device: Option<u32>,
    pub ble_appearance: Option<u16>,
    pub ble_device_id: Option<String>,
}

/// Normalizes a MAC address string (with or without `:`/`-`) into 12 lowercase hex chars.
pub fn normalize_mac(raw: &str) -> Option<String> {
    let hex: String = raw
        .chars()
        .filter(|c| c.is_ascii_hexdigit())
        .map(|c| c.to_ascii_lowercase())
        .collect();
    if hex.len() == 12 {
        Some(hex)
    } else {
        None
    }
}

/// Formats a 12-char normalized MAC as `AA:BB:CC:DD:EE:FF` for diagnostics.
pub fn format_mac_colon(mac: &str) -> String {
    if mac.len() != 12 {
        return mac.to_owned();
    }
    let upper = mac.to_ascii_uppercase();
    (0..6)
        .map(|i| &upper[i * 2..i * 2 + 2])
        .collect::<Vec<_>>()
        .join(":")
}

/// Extracts a 12-char lowercase hex Bluetooth MAC from a Windows PnP instance ID.
///
/// Supports patterns such as:
/// - `BTHENUM\DEV_AABBCCDDEEFF\...`
/// - `BTHLE\DEV_AABBCCDDEEFF\...`
/// - `BTHENUM\{0000111E-...}_VID&..._AABBCCDDEEFF\...`
/// - `BTHLEDEVICE\{00001812-...}_DEV_VID&..._AABBCCDDEEFF\...`
pub fn extract_mac_from_instance_id(instance_id: &str) -> Option<String> {
    let upper = instance_id.to_ascii_uppercase();
    if let Some(idx) = upper.find("DEV_") {
        let candidate: String = upper[idx + 4..]
            .chars()
            .take(12)
            .filter(|c| c.is_ascii_hexdigit())
            .collect();
        if candidate.len() == 12 {
            return Some(candidate.to_ascii_lowercase());
        }
    }

    for segment in upper.split(['\\', '_', '&', '#']) {
        if segment.len() == 12 && segment.chars().all(|c| c.is_ascii_hexdigit()) {
            return Some(segment.to_ascii_lowercase());
        }
    }
    None
}

/// Removes trailing Windows Bluetooth profile suffixes from a device display name.
pub fn clean_bluetooth_name(raw: &str) -> String {
    const SUFFIXES: [&str; 6] = [
        " Hands-Free AG Audio",
        " Hands-Free AG",
        " Hands-Free",
        " Avrcp Transport",
        " Stereo",
        " LE",
    ];
    let mut current = raw.trim().to_owned();
    loop {
        let mut changed = false;
        for suffix in SUFFIXES {
            if current.len() > suffix.len()
                && current[current.len() - suffix.len()..].eq_ignore_ascii_case(suffix)
            {
                current.truncate(current.len() - suffix.len());
                current = current.trim().to_owned();
                changed = true;
                break;
            }
        }
        if !changed {
            break;
        }
    }
    current
}

/// Infers [`DeviceType`] from BLE Appearance (`0x2A01`), Bluetooth CoD, and device name keywords.
pub fn infer_device_type(cod: Option<u32>, appearance: Option<u16>, name: &str) -> DeviceType {
    if let Some(app) = appearance {
        match app {
            0x03C1 => return DeviceType::Keyboard,
            0x03C2 => return DeviceType::Mouse,
            0x03C3 | 0x03C4 => return DeviceType::Gamepad,
            0x0400..=0x043F | 0x0840..=0x087F => return DeviceType::Headset,
            _ => {}
        }
    }

    if let Some(cod_val) = cod {
        let major = (cod_val >> 8) & 0x1F;
        match major {
            // Audio/Video
            0x04 => return DeviceType::Headset,
            // Peripheral
            0x05 => {
                let minor_hi = (cod_val >> 6) & 0x03;
                let minor_lo = (cod_val >> 2) & 0x0F;
                if minor_hi == 0x02 {
                    return DeviceType::Mouse;
                }
                if minor_hi == 0x01 || minor_hi == 0x03 {
                    return DeviceType::Keyboard;
                }
                if minor_lo == 0x01 || minor_lo == 0x02 {
                    return DeviceType::Gamepad;
                }
            }
            _ => {}
        }
    }

    let lower = name.to_ascii_lowercase();
    if lower.contains("mouse") || name.contains("鼠标") {
        return DeviceType::Mouse;
    }
    if lower.contains("keyboard")
        || lower.contains("keychron")
        || lower.contains("nuphy")
        || lower.contains("hhkb")
        || name.contains("键盘")
    {
        return DeviceType::Keyboard;
    }
    if lower.contains("gamepad")
        || lower.contains("controller")
        || lower.contains("xbox")
        || lower.contains("dualsense")
        || lower.contains("dualshock")
        || lower.contains("joy-con")
        || lower.contains("8bitdo")
        || lower.contains("gamesir")
        || lower.contains("leadjoy")
        || name.contains("手柄")
    {
        return DeviceType::Gamepad;
    }
    if lower.contains("headset")
        || lower.contains("headphone")
        || lower.contains("earbud")
        || lower.contains("airpods")
        || lower.contains("buds")
        || lower.contains("pods")
        || lower.contains("speaker")
        || lower.contains("audio")
        || lower.contains("sound")
        || lower.contains("wh-")
        || lower.contains("wf-")
        || lower.contains("bose")
        || lower.contains("sennheiser")
        || lower.contains("jbl")
        || name.contains("耳机")
        || name.contains("音箱")
    {
        return DeviceType::Headset;
    }

    DeviceType::Other
}

/// Merges PnP and BLE GATT scan outputs by normalized MAC address.
pub fn merge_bluetooth_scans(
    pnp: Vec<BluetoothDeviceInfo>,
    gatt: Vec<BluetoothDeviceInfo>,
) -> Vec<BluetoothDeviceInfo> {
    let mut by_mac: HashMap<String, BluetoothDeviceInfo> = HashMap::new();
    let mut order: Vec<String> = Vec::new();

    for mut item in pnp {
        let Some(mac) = normalize_mac(&item.mac) else {
            continue;
        };
        item.mac = mac.clone();
        if !by_mac.contains_key(&mac) {
            order.push(mac.clone());
        }
        by_mac.insert(mac, item);
    }

    for mut item in gatt {
        let Some(mac) = normalize_mac(&item.mac) else {
            continue;
        };
        item.mac = mac.clone();

        if let Some(existing) = by_mac.get_mut(&mac) {
            existing.transport = BluetoothTransportKind::Ble;
            existing.connected = existing.connected || item.connected;
            if existing.ble_appearance.is_none() {
                existing.ble_appearance = item.ble_appearance;
            }
            if existing.ble_device_id.is_none() {
                existing.ble_device_id = item.ble_device_id;
            }
            if is_generic_name(&existing.name, &mac) && !is_generic_name(&item.name, &mac) {
                existing.name = item.name;
            }

            match (existing.battery_percent, item.battery_percent) {
                (Some(_), Some(gatt_pct)) => {
                    // Prefer fresh BLE GATT battery reading while retaining PnP source flag.
                    existing.battery_percent = Some(gatt_pct.min(100));
                    existing.battery_source = Some(BluetoothBatterySource::PnpAndGatt);
                }
                (None, Some(gatt_pct)) => {
                    existing.battery_percent = Some(gatt_pct.min(100));
                    existing.battery_source = Some(BluetoothBatterySource::BleGatt);
                }
                (Some(_), None) | (None, None) => {}
            }
        } else {
            order.push(mac.clone());
            by_mac.insert(mac, item);
        }
    }

    order
        .into_iter()
        .filter_map(|mac| by_mac.remove(&mac))
        .collect()
}

fn is_generic_name(name: &str, mac: &str) -> bool {
    let trimmed = name.trim();
    trimmed.is_empty()
        || trimmed.eq_ignore_ascii_case("Bluetooth Device")
        || normalize_mac(trimmed).is_some_and(|m| m == mac)
}

struct DevInfoSetGuard(HDEVINFO);

impl Drop for DevInfoSetGuard {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            // SAFETY: `self.0` was returned by `SetupDiGetClassDevsW` and has not been destroyed.
            let _ = unsafe { SetupDiDestroyDeviceInfoList(self.0) };
        }
    }
}

fn starts_with_ignore_ascii_case(s: &str, prefix: &str) -> bool {
    s.len() >= prefix.len() && s.as_bytes()[..prefix.len()].eq_ignore_ascii_case(prefix.as_bytes())
}

fn is_remote_bluetooth_instance(instance_id: &str) -> bool {
    starts_with_ignore_ascii_case(instance_id, "BTHENUM\\")
        || starts_with_ignore_ascii_case(instance_id, "BTHLE\\")
        || starts_with_ignore_ascii_case(instance_id, "BTHLEDEVICE\\")
}

fn is_root_bluetooth_devnode(instance_id: &str) -> bool {
    starts_with_ignore_ascii_case(instance_id, "BTHENUM\\DEV_")
        || starts_with_ignore_ascii_case(instance_id, "BTHLE\\DEV_")
}

fn is_ble_instance(instance_id: &str) -> bool {
    starts_with_ignore_ascii_case(instance_id, "BTHLE\\")
        || starts_with_ignore_ascii_case(instance_id, "BTHLEDEVICE\\")
}

fn decode_utf16_nul_bytes(buf: &[u8]) -> Option<String> {
    if buf.len() < 2 {
        return None;
    }
    let (chunks, _) = buf.as_chunks::<2>();
    let mut stack = [0u16; 128];
    let mut len = 0usize;
    let mut overflow: Option<Vec<u16>> = None;

    for c in chunks {
        let w = u16::from_le_bytes(*c);
        if w == 0 {
            break;
        }
        if let Some(ref mut vec) = overflow {
            vec.push(w);
        } else if len < stack.len() {
            stack[len] = w;
            len += 1;
        } else {
            let mut vec = Vec::with_capacity(chunks.len());
            vec.extend_from_slice(&stack);
            vec.push(w);
            overflow = Some(vec);
        }
    }

    if let Some(vec) = overflow {
        Some(String::from_utf16_lossy(&vec))
    } else if len == 0 {
        None
    } else {
        Some(String::from_utf16_lossy(&stack[..len]))
    }
}

fn with_dev_property_raw<R>(
    dev_info: HDEVINFO,
    dev_data: &SP_DEVINFO_DATA,
    key: &DEVPROPKEY,
    f: impl FnOnce(DEVPROPTYPE, &[u8]) -> Option<R>,
) -> Option<R> {
    let mut prop_type = DEVPROPTYPE::default();
    let mut required_size: u32 = 0;
    let mut stack_buf = [0u8; 256];

    // SAFETY: `stack_buf` is a valid 256-byte buffer; SetupAPI writes at most `stack_buf.len()` bytes
    // and reports the required size in `required_size` when insufficient.
    let res = unsafe {
        SetupDiGetDevicePropertyW(
            dev_info,
            dev_data,
            key,
            &mut prop_type,
            Some(&mut stack_buf),
            Some(&mut required_size),
            0,
        )
    };
    if res.is_ok() {
        let len = (required_size as usize).min(stack_buf.len());
        return f(prop_type, &stack_buf[..len]);
    }

    if required_size <= stack_buf.len() as u32 || required_size > 4096 {
        return None;
    }

    let mut buf = vec![0u8; required_size as usize];
    // SAFETY: `buf` is allocated to `required_size` bytes returned by SetupAPI.
    let res = unsafe {
        SetupDiGetDevicePropertyW(
            dev_info,
            dev_data,
            key,
            &mut prop_type,
            Some(buf.as_mut_slice()),
            Some(&mut required_size),
            0,
        )
    };
    if res.is_ok() {
        let len = (required_size as usize).min(buf.len());
        f(prop_type, &buf[..len])
    } else {
        None
    }
}

fn get_dev_prop_string(
    dev_info: HDEVINFO,
    dev_data: &SP_DEVINFO_DATA,
    key: &DEVPROPKEY,
) -> Option<String> {
    with_dev_property_raw(dev_info, dev_data, key, |ty, buf| {
        if ty == DEVPROP_TYPE_STRING {
            decode_utf16_nul_bytes(buf)
        } else {
            None
        }
    })
}

fn get_dev_prop_u8(dev_info: HDEVINFO, dev_data: &SP_DEVINFO_DATA, key: &DEVPROPKEY) -> Option<u8> {
    with_dev_property_raw(dev_info, dev_data, key, |ty, buf| {
        if ty == DEVPROP_TYPE_BYTE && !buf.is_empty() {
            Some(buf[0])
        } else {
            None
        }
    })
}

fn get_dev_prop_u32(
    dev_info: HDEVINFO,
    dev_data: &SP_DEVINFO_DATA,
    key: &DEVPROPKEY,
) -> Option<u32> {
    with_dev_property_raw(dev_info, dev_data, key, |ty, buf| {
        if ty == DEVPROP_TYPE_UINT32 && buf.len() >= 4 {
            Some(u32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]))
        } else {
            None
        }
    })
}

fn get_dev_prop_bool(
    dev_info: HDEVINFO,
    dev_data: &SP_DEVINFO_DATA,
    key: &DEVPROPKEY,
) -> Option<bool> {
    with_dev_property_raw(dev_info, dev_data, key, |ty, buf| {
        // DEVPROP_BOOLEAN is 1 byte (`0xFF` / `-1` = true, `0x00` = false).
        if ty == DEVPROP_TYPE_BOOLEAN && !buf.is_empty() {
            Some(buf[0] != 0)
        } else {
            None
        }
    })
}

fn get_dev_prop_guid(
    dev_info: HDEVINFO,
    dev_data: &SP_DEVINFO_DATA,
    key: &DEVPROPKEY,
) -> Option<GUID> {
    with_dev_property_raw(dev_info, dev_data, key, |ty, buf| {
        if ty == DEVPROP_TYPE_GUID && buf.len() >= 16 {
            let d1 = u32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]);
            let d2 = u16::from_le_bytes([buf[4], buf[5]]);
            let d3 = u16::from_le_bytes([buf[6], buf[7]]);
            let mut d4 = [0u8; 8];
            d4.copy_from_slice(&buf[8..16]);
            let guid = GUID::from_values(d1, d2, d3, d4);
            if guid != GUID::zeroed() {
                return Some(guid);
            }
        }
        None
    })
}

fn get_device_instance_id(dev_info: HDEVINFO, dev_data: &SP_DEVINFO_DATA) -> Option<String> {
    let mut required_chars: u32 = 0;
    let mut stack_wide = [0u16; 256];
    // SAFETY: `stack_wide` holds 256 UTF-16 code units; SetupAPI reports required length if larger.
    let res = unsafe {
        SetupDiGetDeviceInstanceIdW(
            dev_info,
            dev_data,
            Some(&mut stack_wide),
            Some(&mut required_chars),
        )
    };
    if res.is_ok() {
        let len = stack_wide
            .iter()
            .position(|&c| c == 0)
            .unwrap_or((required_chars as usize).min(stack_wide.len()));
        return Some(String::from_utf16_lossy(&stack_wide[..len]));
    }
    if required_chars <= stack_wide.len() as u32 || required_chars > 2048 {
        return None;
    }

    let mut wide = vec![0u16; required_chars as usize];
    // SAFETY: `wide` is allocated to `required_chars` UTF-16 code units.
    let res = unsafe {
        SetupDiGetDeviceInstanceIdW(
            dev_info,
            dev_data,
            Some(wide.as_mut_slice()),
            Some(&mut required_chars),
        )
    };
    if res.is_err() {
        return None;
    }
    let len = wide.iter().position(|&c| c == 0).unwrap_or(wide.len());
    Some(String::from_utf16_lossy(&wide[..len]))
}

#[derive(Default)]
struct PnpGroupAccumulator {
    mac: Option<String>,
    root_name: Option<String>,
    fallback_name: Option<String>,
    root_connected: Option<bool>,
    any_connected: bool,
    battery_percent: Option<u8>,
    class_of_device: Option<u32>,
    is_ble: bool,
}

const BT_PNP_ENUMERATORS: [&[u16]; 3] = [
    &[
        b'B' as u16,
        b'T' as u16,
        b'H' as u16,
        b'E' as u16,
        b'N' as u16,
        b'U' as u16,
        b'M' as u16,
        0,
    ],
    &[
        b'B' as u16,
        b'T' as u16,
        b'H' as u16,
        b'L' as u16,
        b'E' as u16,
        0,
    ],
    &[
        b'B' as u16,
        b'T' as u16,
        b'H' as u16,
        b'L' as u16,
        b'E' as u16,
        b'D' as u16,
        b'E' as u16,
        b'V' as u16,
        b'I' as u16,
        b'C' as u16,
        b'E' as u16,
        0,
    ],
];

/// Scans connected/present Windows Bluetooth PnP devnodes for battery and device metadata.
pub fn scan_pnp_bluetooth_devices() -> Vec<BluetoothDeviceInfo> {
    let mut groups: HashMap<String, PnpGroupAccumulator> = HashMap::new();
    let mut group_order: Vec<String> = Vec::new();

    for enumerator in BT_PNP_ENUMERATORS {
        // SAFETY: `enumerator` is a static NUL-terminated UTF-16 string; enumerates only Bluetooth devnodes.
        let raw_set = match unsafe {
            SetupDiGetClassDevsW(
                None,
                PCWSTR(enumerator.as_ptr()),
                None,
                DIGCF_ALLCLASSES | DIGCF_PRESENT,
            )
        } {
            Ok(set) => set,
            Err(err) => {
                crate::log_debug!("SetupDiGetClassDevsW failed for Bluetooth PnP scan: {err}");
                continue;
            }
        };
        let _guard = DevInfoSetGuard(raw_set);

        let mut index: u32 = 0;
        loop {
            let mut dev_data = SP_DEVINFO_DATA {
                cbSize: std::mem::size_of::<SP_DEVINFO_DATA>() as u32,
                ..Default::default()
            };
            // SAFETY: `dev_data.cbSize` is initialized and `raw_set` is valid.
            if unsafe { SetupDiEnumDeviceInfo(raw_set, index, &mut dev_data) }.is_err() {
                break;
            }
            index += 1;

            let Some(instance_id) = get_device_instance_id(raw_set, &dev_data) else {
                continue;
            };
            if !is_remote_bluetooth_instance(&instance_id) {
                continue;
            }

            let prop_mac =
                get_dev_prop_string(raw_set, &dev_data, &DEVPKEY_BLUETOOTH_DEVICE_ADDRESS)
                    .and_then(|s| normalize_mac(&s));
            let inst_mac = extract_mac_from_instance_id(&instance_id);
            let mac = prop_mac.or(inst_mac);

            let container_guid = get_dev_prop_guid(raw_set, &dev_data, &DEVPKEY_Device_ContainerId);
            let group_key = if let Some(guid) = container_guid {
                format!("cid:{guid:?}")
            } else if let Some(ref m) = mac {
                format!("mac:{m}")
            } else {
                continue;
            };

            if !groups.contains_key(&group_key) {
                group_order.push(group_key.clone());
            }
            let acc = groups.entry(group_key).or_default();

            if acc.mac.is_none() {
                acc.mac = mac;
            }
            if is_ble_instance(&instance_id) {
                acc.is_ble = true;
            }

            let is_root = is_root_bluetooth_devnode(&instance_id);
            let friendly = get_dev_prop_string(raw_set, &dev_data, &DEVPKEY_Device_FriendlyName)
                .or_else(|| get_dev_prop_string(raw_set, &dev_data, &DEVPKEY_Device_DeviceDesc))
                .map(|s| clean_bluetooth_name(&s))
                .filter(|s| !s.is_empty());

            if let Some(name) = friendly {
                if is_root {
                    acc.root_name = Some(name);
                } else if acc.fallback_name.is_none() {
                    acc.fallback_name = Some(name);
                }
            }

            if let Some(conn) = get_dev_prop_bool(raw_set, &dev_data, &DEVPKEY_DEVICE_IS_CONNECTED)
            {
                if is_root {
                    acc.root_connected = Some(conn);
                }
                if conn {
                    acc.any_connected = true;
                }
            }

            if acc.battery_percent.is_none() {
                if let Some(pct) = get_dev_prop_u8(raw_set, &dev_data, &DEVPKEY_BLUETOOTH_BATTERY) {
                    acc.battery_percent = Some(pct.min(100));
                }
            }

            if acc.class_of_device.is_none() {
                acc.class_of_device =
                    get_dev_prop_u32(raw_set, &dev_data, &DEVPKEY_BLUETOOTH_CLASS_OF_DEVICE);
            }
        }
    }

    let mut out = Vec::new();
    for key in group_order {
        let Some(acc) = groups.remove(&key) else {
            continue;
        };
        let Some(mac) = acc.mac else {
            continue;
        };
        let connected = acc.root_connected.unwrap_or(acc.any_connected);
        let name = acc
            .root_name
            .or(acc.fallback_name)
            .unwrap_or_else(|| format!("Bluetooth {}", format_mac_colon(&mac)));

        out.push(BluetoothDeviceInfo {
            mac,
            name,
            transport: if acc.is_ble {
                BluetoothTransportKind::Ble
            } else {
                BluetoothTransportKind::Classic
            },
            connected,
            battery_percent: acc.battery_percent,
            battery_source: acc.battery_percent.map(|_| BluetoothBatterySource::Pnp),
            class_of_device: acc.class_of_device,
            ble_appearance: None,
            ble_device_id: None,
        });
    }

    out
}

/// Ensures COM/WinRT MTA initialization on the current thread (idempotent per process/thread).
fn ensure_com_initialized() {
    static INIT_LOGGED: OnceLock<()> = OnceLock::new();
    // SAFETY: Standard per-thread COM MTA initialization required before WinRT API calls.
    let hr = unsafe { CoInitializeEx(Some(ptr::null()), COINIT_MULTITHREADED) };
    if hr.is_err() && hr != RPC_E_CHANGED_MODE {
        INIT_LOGGED.get_or_init(|| {
            crate::log_debug!("CoInitializeEx(COINIT_MULTITHREADED) returned {hr:?}");
        });
    }
}

fn read_ble_gatt_battery_from_device(
    device: &BluetoothLEDevice,
) -> Result<Option<u8>, DeviceError> {
    let battery_uuid = GattServiceUuids::Battery()
        .map_err(|e| DeviceError::Io(format!("GattServiceUuids::Battery failed: {e}")))?;

    let services_res = device
        .GetGattServicesForUuidWithCacheModeAsync(battery_uuid, BluetoothCacheMode::Uncached)
        .and_then(|op| op.get())
        .or_else(|_| {
            device
                .GetGattServicesForUuidWithCacheModeAsync(battery_uuid, BluetoothCacheMode::Cached)
                .and_then(|op| op.get())
        })
        .map_err(|e| DeviceError::Io(format!("GetGattServicesForUuid failed: {e}")))?;

    let status = services_res
        .Status()
        .map_err(|e| DeviceError::Io(format!("GattServicesResult::Status failed: {e}")))?;
    if status != GattCommunicationStatus::Success {
        return Ok(None);
    }

    let services = services_res
        .Services()
        .map_err(|e| DeviceError::Io(format!("GattServicesResult::Services failed: {e}")))?;
    let char_uuid = GattCharacteristicUuids::BatteryLevel().map_err(|e| {
        DeviceError::Io(format!("GattCharacteristicUuids::BatteryLevel failed: {e}"))
    })?;

    let mut reading: Option<u8> = None;
    let service_count = services.Size().unwrap_or(0);
    for s_idx in 0..service_count {
        let Ok(service) = services.GetAt(s_idx) else {
            continue;
        };

        if reading.is_none() {
            let chars_res = service
                .GetCharacteristicsForUuidWithCacheModeAsync(
                    char_uuid,
                    BluetoothCacheMode::Uncached,
                )
                .and_then(|op| op.get())
                .or_else(|_| {
                    service
                        .GetCharacteristicsForUuidWithCacheModeAsync(
                            char_uuid,
                            BluetoothCacheMode::Cached,
                        )
                        .and_then(|op| op.get())
                });

            if let Ok(chars) = chars_res {
                if chars.Status().ok() == Some(GattCommunicationStatus::Success) {
                    if let Ok(list) = chars.Characteristics() {
                        let c_count = list.Size().unwrap_or(0);
                        for c_idx in 0..c_count {
                            let Ok(ch) = list.GetAt(c_idx) else {
                                continue;
                            };
                            let val_res = ch
                                .ReadValueWithCacheModeAsync(BluetoothCacheMode::Uncached)
                                .and_then(|op| op.get())
                                .or_else(|_| {
                                    ch.ReadValueWithCacheModeAsync(BluetoothCacheMode::Cached)
                                        .and_then(|op| op.get())
                                });
                            if let Ok(val) = val_res {
                                if val.Status().ok() == Some(GattCommunicationStatus::Success) {
                                    if let Ok(buf) = val.Value() {
                                        if buf.Length().unwrap_or(0) >= 1 {
                                            if let Ok(reader) = DataReader::FromBuffer(&buf) {
                                                if let Ok(byte) = reader.ReadByte() {
                                                    reading = Some(byte.min(100));
                                                    break;
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }

        let _ = service.Close();
    }

    Ok(reading)
}

/// Reads the live BLE GATT Battery Level (`0x180F`/`0x2A19`) for a specific WinRT device ID.
pub fn read_ble_gatt_battery(ble_device_id: &str) -> Result<Option<u8>, DeviceError> {
    ensure_com_initialized();
    let h_id = HSTRING::from(ble_device_id);
    let device = BluetoothLEDevice::FromIdAsync(&h_id)
        .and_then(|op| op.get())
        .map_err(|e| DeviceError::Io(format!("BluetoothLEDevice::FromIdAsync failed: {e}")))?;

    let connected = device
        .ConnectionStatus()
        .is_ok_and(|s| s == BluetoothConnectionStatus::Connected);
    if !connected {
        let _ = device.Close();
        return Err(DeviceError::Disconnected);
    }

    let result = read_ble_gatt_battery_from_device(&device);
    let _ = device.Close();
    result
}

/// Scans connected BLE devices via WinRT and queries standard GATT Battery Service (`0x180F`).
pub fn scan_ble_gatt_devices() -> Vec<BluetoothDeviceInfo> {
    ensure_com_initialized();

    let selector = match BluetoothLEDevice::GetDeviceSelectorFromConnectionStatus(
        BluetoothConnectionStatus::Connected,
    ) {
        Ok(sel) => sel,
        Err(err) => {
            crate::log_debug!("GetDeviceSelectorFromConnectionStatus failed: {err}");
            return Vec::new();
        }
    };

    let collection =
        match DeviceInformation::FindAllAsyncAqsFilter(&selector).and_then(|op| op.get()) {
            Ok(c) => c,
            Err(err) => {
                crate::log_debug!("DeviceInformation::FindAllAsyncAqsFilter failed: {err}");
                return Vec::new();
            }
        };

    let count = collection.Size().unwrap_or(0);
    let mut devices = Vec::new();
    for i in 0..count {
        let Ok(info) = collection.GetAt(i) else {
            continue;
        };
        let Ok(id_hstr) = info.Id() else {
            continue;
        };
        let Ok(device) = BluetoothLEDevice::FromIdAsync(&id_hstr).and_then(|op| op.get()) else {
            continue;
        };

        let connected = device
            .ConnectionStatus()
            .is_ok_and(|s| s == BluetoothConnectionStatus::Connected);
        if !connected {
            let _ = device.Close();
            continue;
        }

        let mac = match device.BluetoothAddress() {
            Ok(addr) => format!("{:012x}", addr & 0xFFFF_FFFF_FFFF),
            Err(_) => {
                let _ = device.Close();
                continue;
            }
        };

        let raw_name = device
            .Name()
            .ok()
            .map(|n| n.to_string_lossy())
            .filter(|s| !s.trim().is_empty())
            .or_else(|| info.Name().ok().map(|n| n.to_string_lossy()))
            .unwrap_or_else(|| format!("BLE {}", format_mac_colon(&mac)));
        let name = clean_bluetooth_name(&raw_name);
        let appearance = device.Appearance().ok().and_then(|a| a.RawValue().ok());

        let battery_percent = read_ble_gatt_battery_from_device(&device).ok().flatten();
        let _ = device.Close();

        devices.push(BluetoothDeviceInfo {
            mac,
            name,
            transport: BluetoothTransportKind::Ble,
            connected: true,
            battery_percent,
            battery_source: battery_percent.map(|_| BluetoothBatterySource::BleGatt),
            class_of_device: None,
            ble_appearance: appearance,
            ble_device_id: Some(id_hstr.to_string_lossy()),
        });
    }

    devices
}

/// Lists currently connected BLE devices as `normalized_mac -> WinRT device ID` without GATT reads.
pub fn list_connected_ble_device_ids() -> HashMap<String, String> {
    ensure_com_initialized();

    let selector = match BluetoothLEDevice::GetDeviceSelectorFromConnectionStatus(
        BluetoothConnectionStatus::Connected,
    ) {
        Ok(sel) => sel,
        Err(_) => return HashMap::new(),
    };

    let Ok(collection) =
        DeviceInformation::FindAllAsyncAqsFilter(&selector).and_then(|op| op.get())
    else {
        return HashMap::new();
    };

    let count = collection.Size().unwrap_or(0);
    let mut out = HashMap::new();
    for i in 0..count {
        let Ok(info) = collection.GetAt(i) else {
            continue;
        };
        let Ok(id_hstr) = info.Id() else {
            continue;
        };
        let Ok(device) = BluetoothLEDevice::FromIdAsync(&id_hstr).and_then(|op| op.get()) else {
            continue;
        };
        let connected = device
            .ConnectionStatus()
            .is_ok_and(|s| s == BluetoothConnectionStatus::Connected);
        if connected {
            if let Ok(addr) = device.BluetoothAddress() {
                let mac = format!("{:012x}", addr & 0xFFFF_FFFF_FFFF);
                out.insert(mac, id_hstr.to_string_lossy());
            }
        }
        let _ = device.Close();
    }
    out
}

/// Runs dual-channel Bluetooth discovery (PnP + BLE GATT) and merges results by MAC address.
pub fn scan_bluetooth_devices() -> Vec<BluetoothDeviceInfo> {
    let pnp = scan_pnp_bluetooth_devices();
    let gatt = scan_ble_gatt_devices();
    merge_bluetooth_scans(pnp, gatt)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_and_extracts_mac_from_instance_ids() {
        assert_eq!(
            normalize_mac("AA:BB:CC:DD:EE:FF"),
            Some("aabbccddeeff".to_owned())
        );
        assert_eq!(
            normalize_mac("aa-bb-cc-dd-ee-ff"),
            Some("aabbccddeeff".to_owned())
        );
        assert_eq!(normalize_mac("invalid"), None);
        assert_eq!(format_mac_colon("aabbccddeeff"), "AA:BB:CC:DD:EE:FF");

        assert_eq!(
            extract_mac_from_instance_id(r"BTHENUM\DEV_112233445566\7&1234&0&BLUETOOTHDEVICE"),
            Some("112233445566".to_owned())
        );
        assert_eq!(
            extract_mac_from_instance_id(r"BTHLE\DEV_AABBCCDDEEFF\8&102A&0&0000"),
            Some("aabbccddeeff".to_owned())
        );
        assert_eq!(
            extract_mac_from_instance_id(
                r"BTHENUM\{0000111E-0000-1000-8000-00805F9B34FB}_VID&0001004C_PID&2014\7&1234&0&AABBCCDDEEFF_C00000000"
            ),
            Some("aabbccddeeff".to_owned())
        );
    }

    #[test]
    fn cleans_windows_bluetooth_profile_suffixes() {
        assert_eq!(
            clean_bluetooth_name("WH-1000XM5 Hands-Free AG Audio"),
            "WH-1000XM5"
        );
        assert_eq!(clean_bluetooth_name("AirPods Pro Stereo"), "AirPods Pro");
        assert_eq!(
            clean_bluetooth_name("Xbox Wireless Controller"),
            "Xbox Wireless Controller"
        );
    }

    #[test]
    fn infers_device_type_from_appearance_cod_and_keywords() {
        // BLE Appearance takes top precedence
        assert_eq!(
            infer_device_type(None, Some(0x03C2), "Generic Peripheral"),
            DeviceType::Mouse
        );
        assert_eq!(
            infer_device_type(None, Some(0x03C1), "Generic Peripheral"),
            DeviceType::Keyboard
        );
        assert_eq!(
            infer_device_type(None, Some(0x03C4), "Generic Peripheral"),
            DeviceType::Gamepad
        );
        assert_eq!(
            infer_device_type(None, Some(0x0402), "Generic Audio"),
            DeviceType::Headset
        );

        // CoD Major Audio (0x04) -> Headset
        assert_eq!(
            infer_device_type(Some(0x240404), None, "My Device"),
            DeviceType::Headset
        );
        // CoD Major Peripheral (0x05) + Pointing (bits 7..6 = 0b10 -> 0x80) -> Mouse
        assert_eq!(
            infer_device_type(Some(0x000580), None, "My Device"),
            DeviceType::Mouse
        );
        // CoD Major Peripheral (0x05) + Keyboard (bits 7..6 = 0b01 -> 0x40) -> Keyboard
        assert_eq!(
            infer_device_type(Some(0x000540), None, "My Device"),
            DeviceType::Keyboard
        );
        // CoD Major Peripheral (0x05) + Gamepad (bits 5..2 = 0x02 -> 0x08) -> Gamepad
        assert_eq!(
            infer_device_type(Some(0x000508), None, "My Device"),
            DeviceType::Gamepad
        );

        // Keyword fallback
        assert_eq!(
            infer_device_type(None, None, "Keychron K3 Pro"),
            DeviceType::Keyboard
        );
        assert_eq!(
            infer_device_type(None, None, "Sony WH-1000XM5"),
            DeviceType::Headset
        );
        assert_eq!(
            infer_device_type(None, None, "Unknown Gizmo"),
            DeviceType::Other
        );
    }

    #[test]
    fn merges_pnp_and_gatt_scans_by_mac() {
        let pnp = vec![
            BluetoothDeviceInfo {
                mac: "AA:BB:CC:DD:EE:FF".to_owned(),
                name: "MX Master 3S".to_owned(),
                transport: BluetoothTransportKind::Ble,
                connected: true,
                battery_percent: Some(72),
                battery_source: Some(BluetoothBatterySource::Pnp),
                class_of_device: Some(0x000580),
                ble_appearance: None,
                ble_device_id: None,
            },
            BluetoothDeviceInfo {
                mac: "11:22:33:44:55:66".to_owned(),
                name: "Sony WH-1000XM5".to_owned(),
                transport: BluetoothTransportKind::Classic,
                connected: true,
                battery_percent: Some(90),
                battery_source: Some(BluetoothBatterySource::Pnp),
                class_of_device: Some(0x240404),
                ble_appearance: None,
                ble_device_id: None,
            },
        ];

        let gatt = vec![
            BluetoothDeviceInfo {
                mac: "aabbccddeeff".to_owned(),
                name: "MX Master 3S".to_owned(),
                transport: BluetoothTransportKind::Ble,
                connected: true,
                battery_percent: Some(74),
                battery_source: Some(BluetoothBatterySource::BleGatt),
                class_of_device: None,
                ble_appearance: Some(0x03C2),
                ble_device_id: Some("BluetoothLE#dev1".to_owned()),
            },
            BluetoothDeviceInfo {
                mac: "998877665544".to_owned(),
                name: "Keychron K3".to_owned(),
                transport: BluetoothTransportKind::Ble,
                connected: true,
                battery_percent: Some(55),
                battery_source: Some(BluetoothBatterySource::BleGatt),
                class_of_device: None,
                ble_appearance: Some(0x03C1),
                ble_device_id: Some("BluetoothLE#dev2".to_owned()),
            },
        ];

        let merged = merge_bluetooth_scans(pnp, gatt);
        assert_eq!(merged.len(), 3);

        let mouse = &merged[0];
        assert_eq!(mouse.mac, "aabbccddeeff");
        assert_eq!(mouse.battery_percent, Some(74));
        assert_eq!(
            mouse.battery_source,
            Some(BluetoothBatterySource::PnpAndGatt)
        );
        assert_eq!(mouse.class_of_device, Some(0x000580));
        assert_eq!(mouse.ble_appearance, Some(0x03C2));
        assert_eq!(mouse.ble_device_id.as_deref(), Some("BluetoothLE#dev1"));

        let headset = &merged[1];
        assert_eq!(headset.transport, BluetoothTransportKind::Classic);
        assert_eq!(headset.battery_source, Some(BluetoothBatterySource::Pnp));

        let kb = &merged[2];
        assert_eq!(kb.mac, "998877665544");
        assert_eq!(kb.battery_source, Some(BluetoothBatterySource::BleGatt));
    }

    #[test]
    fn live_bluetooth_scans_do_not_panic_on_host() {
        let pnp = scan_pnp_bluetooth_devices();
        let gatt = scan_ble_gatt_devices();
        let merged = merge_bluetooth_scans(pnp, gatt);
        assert!(merged.iter().all(|d| d.mac.len() == 12));
    }
}
