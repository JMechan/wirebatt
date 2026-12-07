//! LeadJoy Xeno Pro (`0x4131:0x3519` / `0x4131:0x830A`, UsagePage `0xFF80`)
//! `zhiwan_usb` short-frame + MessagePack battery query protocol.

use crate::core::model::DeviceError;
use crate::protocols::hid_vendor::{HidTransport, DEFAULT_HID_TIMEOUT_MS};

/// Vendor HID Usage Page exposed by the LeadJoy / LiteEMF control interface.
pub const USAGE_PAGE: u16 = 0xFF80;
/// Vendor HID Usage ID exposed by the LeadJoy / LiteEMF control interface.
pub const USAGE: u16 = 0x0001;
/// Short packet frame header byte.
pub const HEADER_SHORT: u8 = 0xA5;
/// Magic framing byte at index 2 of `zhiwan_usb` short frames.
pub const MAGIC_CC: u8 = 0xCC;
/// Command ID for `GetBatteryLevel` (`14`).
pub const CMD_GET_BATTERY: u8 = 0x0E;
/// Windows HID write buffer size (1-byte Report ID `0x00` + 64-byte Output report).
pub const HID_WRITE_LEN: usize = 65;

/// Parsed battery telemetry from a LeadJoy `GetBatteryLevelResp` (`0x0E`) frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LeadJoyBatteryReading {
    pub master_battery: u8,
    pub slave_battery: u8,
    pub is_charging: bool,
    pub percentage: u8,
    pub is_sleeping: bool,
    pub raw: Vec<u8>,
}

/// Computes the 8-bit wrapping sum checksum over `bytes`.
pub fn compute_checksum(bytes: &[u8]) -> u8 {
    bytes.iter().fold(0u8, |acc, &b| acc.wrapping_add(b))
}

/// Encodes a short `zhiwan_usb` packet into a 65-byte Windows HID write buffer (Report ID `0x00`).
///
/// Outer frame: `[0x00, 0xA5, frame_len, 0xCC, inner_payload..., checksum]`
/// where `frame_len = inner_payload.len() + 4` (header + len + 0xCC + checksum).
pub fn build_short_packet(inner_payload: &[u8]) -> [u8; HID_WRITE_LEN] {
    let mut packet = [0u8; HID_WRITE_LEN];
    let frame_len = (inner_payload.len() + 4).min(64);
    let inner_len = frame_len.saturating_sub(4);

    packet[0] = 0x00; // Report ID 0 for reportless 64-byte HID collection
    packet[1] = HEADER_SHORT;
    packet[2] = frame_len as u8;
    packet[3] = MAGIC_CC;
    packet[4..4 + inner_len].copy_from_slice(&inner_payload[..inner_len]);
    let chk_end = 4 + inner_len;
    packet[chk_end] = compute_checksum(&packet[1..chk_end]);
    packet
}

/// Builds the `GetBatteryLevel` (`ZhiwanRequestGet { c: 0x0E }`) 65-byte HID query packet:
/// Inner MessagePack `{ "c": 14 }` = `[0x81, 0xA1, 0x63, 0x0E]`,
/// Full HID write buffer: `00 A5 08 CC 81 A1 63 0E 0C 00 ... 00`.
pub fn build_battery_query() -> [u8; HID_WRITE_LEN] {
    build_short_packet(&[0x81, 0xA1, b'c', CMD_GET_BATTERY])
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum MsgPackValue {
    Nil,
    Bool(bool),
    UInt(u64),
    Int(i64),
    Str(String),
    Bin(Vec<u8>),
    Array(Vec<MsgPackValue>),
    Map(Vec<(MsgPackValue, MsgPackValue)>),
}

impl MsgPackValue {
    fn as_u64(&self) -> Option<u64> {
        match *self {
            MsgPackValue::UInt(v) => Some(v),
            MsgPackValue::Int(v) if v >= 0 => Some(v as u64),
            MsgPackValue::Bool(v) => Some(u64::from(v)),
            _ => None,
        }
    }

    fn as_bool(&self) -> Option<bool> {
        match *self {
            MsgPackValue::Bool(v) => Some(v),
            MsgPackValue::UInt(v) => Some(v != 0),
            MsgPackValue::Int(v) => Some(v != 0),
            _ => None,
        }
    }

    fn as_str(&self) -> Option<&str> {
        match self {
            MsgPackValue::Str(s) => Some(s.as_str()),
            _ => None,
        }
    }

    fn as_map(&self) -> Option<&[(MsgPackValue, MsgPackValue)]> {
        match self {
            MsgPackValue::Map(entries) => Some(entries.as_slice()),
            _ => None,
        }
    }
}

fn read_bytes<'a>(data: &'a [u8], pos: &mut usize, n: usize) -> Result<&'a [u8], DeviceError> {
    let end = pos
        .checked_add(n)
        .filter(|&e| e <= data.len())
        .ok_or_else(|| DeviceError::InvalidResponse("truncated MessagePack value".to_owned()))?;
    let slice = &data[*pos..end];
    *pos = end;
    Ok(slice)
}

fn read_u8(data: &[u8], pos: &mut usize) -> Result<u8, DeviceError> {
    Ok(read_bytes(data, pos, 1)?[0])
}

fn read_u16_be(data: &[u8], pos: &mut usize) -> Result<u16, DeviceError> {
    let b = read_bytes(data, pos, 2)?;
    Ok(u16::from_be_bytes([b[0], b[1]]))
}

fn read_u32_be(data: &[u8], pos: &mut usize) -> Result<u32, DeviceError> {
    let b = read_bytes(data, pos, 4)?;
    Ok(u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
}

fn decode_msgpack_value(data: &[u8], pos: &mut usize) -> Result<MsgPackValue, DeviceError> {
    let marker = read_u8(data, pos)?;
    match marker {
        0x00..=0x7F => Ok(MsgPackValue::UInt(u64::from(marker))),
        0x80..=0x8F => decode_msgpack_map(data, pos, usize::from(marker & 0x0F)),
        0x90..=0x9F => decode_msgpack_array(data, pos, usize::from(marker & 0x0F)),
        0xA0..=0xBF => decode_msgpack_str(data, pos, usize::from(marker & 0x1F)),
        0xC0 => Ok(MsgPackValue::Nil),
        0xC2 => Ok(MsgPackValue::Bool(false)),
        0xC3 => Ok(MsgPackValue::Bool(true)),
        0xC4 => {
            let len = usize::from(read_u8(data, pos)?);
            Ok(MsgPackValue::Bin(read_bytes(data, pos, len)?.to_vec()))
        }
        0xC5 => {
            let len = usize::from(read_u16_be(data, pos)?);
            Ok(MsgPackValue::Bin(read_bytes(data, pos, len)?.to_vec()))
        }
        0xCC => Ok(MsgPackValue::UInt(u64::from(read_u8(data, pos)?))),
        0xCD => Ok(MsgPackValue::UInt(u64::from(read_u16_be(data, pos)?))),
        0xCE => Ok(MsgPackValue::UInt(u64::from(read_u32_be(data, pos)?))),
        0xD0 => Ok(MsgPackValue::Int(i64::from(read_u8(data, pos)? as i8))),
        0xD1 => Ok(MsgPackValue::Int(i64::from(read_u16_be(data, pos)? as i16))),
        0xD2 => Ok(MsgPackValue::Int(i64::from(read_u32_be(data, pos)? as i32))),
        0xD9 => {
            let len = usize::from(read_u8(data, pos)?);
            decode_msgpack_str(data, pos, len)
        }
        0xDA => {
            let len = usize::from(read_u16_be(data, pos)?);
            decode_msgpack_str(data, pos, len)
        }
        0xDC => {
            let len = usize::from(read_u16_be(data, pos)?);
            decode_msgpack_array(data, pos, len)
        }
        0xDE => {
            let len = usize::from(read_u16_be(data, pos)?);
            decode_msgpack_map(data, pos, len)
        }
        0xE0..=0xFF => Ok(MsgPackValue::Int(i64::from(marker as i8))),
        other => Err(DeviceError::InvalidResponse(format!(
            "unsupported MessagePack marker 0x{other:02X}"
        ))),
    }
}

fn decode_msgpack_str(
    data: &[u8],
    pos: &mut usize,
    len: usize,
) -> Result<MsgPackValue, DeviceError> {
    let bytes = read_bytes(data, pos, len)?;
    Ok(MsgPackValue::Str(
        String::from_utf8_lossy(bytes).into_owned(),
    ))
}

fn decode_msgpack_array(
    data: &[u8],
    pos: &mut usize,
    len: usize,
) -> Result<MsgPackValue, DeviceError> {
    let mut items = Vec::with_capacity(len.min(64));
    for _ in 0..len {
        items.push(decode_msgpack_value(data, pos)?);
    }
    Ok(MsgPackValue::Array(items))
}

fn decode_msgpack_map(
    data: &[u8],
    pos: &mut usize,
    len: usize,
) -> Result<MsgPackValue, DeviceError> {
    let mut entries = Vec::with_capacity(len.min(64));
    for _ in 0..len {
        let key = decode_msgpack_value(data, pos)?;
        let val = decode_msgpack_value(data, pos)?;
        entries.push((key, val));
    }
    Ok(MsgPackValue::Map(entries))
}

fn find_field<'a>(map: &'a [(MsgPackValue, MsgPackValue)], key: &str) -> Option<&'a MsgPackValue> {
    map.iter()
        .find(|(k, _)| k.as_str() == Some(key))
        .map(|(_, v)| v)
}

/// Parses a `GetBatteryLevelResp` (`0xA5 <len> 0xCC <msgpack...> <chk>`) response frame.
pub fn parse_battery_response(raw: &[u8]) -> Result<LeadJoyBatteryReading, DeviceError> {
    let slice = if raw.first() == Some(&0x00) && raw.get(1) == Some(&HEADER_SHORT) {
        &raw[1..]
    } else {
        raw
    };

    if slice.len() < 5 {
        return Err(DeviceError::InvalidResponse(format!(
            "leadjoy response too short: {} bytes",
            slice.len()
        )));
    }

    if slice[0] != HEADER_SHORT {
        return Err(DeviceError::InvalidResponse(format!(
            "invalid leadjoy header: 0x{:02X}",
            slice[0]
        )));
    }

    let frame_len = slice[1] as usize;
    if frame_len < 5 || frame_len > slice.len() {
        return Err(DeviceError::InvalidResponse(format!(
            "invalid leadjoy frame length {frame_len} (buffer len {})",
            slice.len()
        )));
    }

    if slice[2] != MAGIC_CC {
        return Err(DeviceError::InvalidResponse(format!(
            "invalid leadjoy magic byte: expected 0x{MAGIC_CC:02X}, got 0x{:02X}",
            slice[2]
        )));
    }

    let expected_chk = compute_checksum(&slice[..frame_len - 1]);
    let actual_chk = slice[frame_len - 1];
    if expected_chk != actual_chk {
        return Err(DeviceError::InvalidResponse(format!(
            "leadjoy checksum mismatch: expected 0x{expected_chk:02X}, got 0x{actual_chk:02X}"
        )));
    }

    let inner = &slice[3..frame_len - 1];
    let mut pos = 0;
    let root = decode_msgpack_value(inner, &mut pos)?;
    let root_map = root.as_map().ok_or_else(|| {
        DeviceError::InvalidResponse("leadjoy MessagePack root is not a map".to_owned())
    })?;

    if let Some(cmd) = find_field(root_map, "c").and_then(MsgPackValue::as_u64) {
        if cmd != u64::from(CMD_GET_BATTERY) {
            return Err(DeviceError::InvalidResponse(format!(
                "unexpected leadjoy command 0x{cmd:02X}"
            )));
        }
    }

    if let Some(err) = find_field(root_map, "e").and_then(MsgPackValue::as_u64) {
        if err != 0 {
            return Err(DeviceError::InvalidResponse(format!(
                "leadjoy protocol returned error code {err}"
            )));
        }
    }

    let body_map = find_field(root_map, "r")
        .and_then(MsgPackValue::as_map)
        .or_else(|| find_field(root_map, "d").and_then(MsgPackValue::as_map))
        .unwrap_or(root_map);

    let master_battery = find_field(body_map, "mb")
        .or_else(|| find_field(body_map, "master_battery"))
        .and_then(MsgPackValue::as_u64)
        .map(|v| v.min(255) as u8)
        .unwrap_or(0);

    let slave_battery = find_field(body_map, "sb")
        .or_else(|| find_field(body_map, "slave_battery"))
        .and_then(MsgPackValue::as_u64)
        .map(|v| v.min(255) as u8)
        .unwrap_or(0);

    let is_charging = find_field(body_map, "cs")
        .or_else(|| find_field(body_map, "is_charging"))
        .and_then(MsgPackValue::as_bool)
        .unwrap_or(false);

    let has_battery_field = find_field(body_map, "mb").is_some()
        || find_field(body_map, "sb").is_some()
        || find_field(body_map, "master_battery").is_some()
        || find_field(body_map, "slave_battery").is_some();

    if !has_battery_field {
        return Err(DeviceError::InvalidResponse(
            "leadjoy response missing battery fields (mb/sb)".to_owned(),
        ));
    }

    // In 2.4G dongle mode, slave_battery reports the gamepad battery; wired mode uses master_battery.
    let percentage = if (1..=100).contains(&slave_battery) {
        slave_battery
    } else if (1..=100).contains(&master_battery) {
        master_battery
    } else {
        0
    };

    let is_sleeping = percentage == 0 && !is_charging;

    Ok(LeadJoyBatteryReading {
        master_battery,
        slave_battery,
        is_charging,
        percentage,
        is_sleeping,
        raw: slice[..frame_len].to_vec(),
    })
}

/// Queries battery telemetry over a [`HidTransport`].
pub fn query_battery<T: HidTransport + ?Sized>(
    transport: &mut T,
) -> Result<LeadJoyBatteryReading, DeviceError> {
    let request = build_battery_query();
    let mut response = [0u8; 64];
    let len = transport.write_and_read(&request, &mut response, DEFAULT_HID_TIMEOUT_MS)?;
    parse_battery_response(&response[..len])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame_with_inner(inner: &[u8]) -> Vec<u8> {
        let mut frame = vec![HEADER_SHORT, (inner.len() + 4) as u8, MAGIC_CC];
        frame.extend_from_slice(inner);
        frame.push(compute_checksum(&frame));
        frame
    }

    #[test]
    fn builds_exact_battery_query_packet() {
        let pkt = build_battery_query();
        assert_eq!(pkt.len(), 65);
        assert_eq!(
            &pkt[..9],
            &[0x00, 0xA5, 0x08, 0xCC, 0x81, 0xA1, 0x63, 0x0E, 0x0C]
        );
        assert!(pkt[9..].iter().all(|&b| b == 0));
    }

    #[test]
    fn parses_live_captured_xeno_pro_response() {
        // Live capture from VID=0x4131 PID=0x830A UsagePage=0xFF80:
        // {"c": 14, "e": 0, "r": {"mb": 74, "sb": 0, "cs": 0}}
        let live_rx = [
            0xA5, 0x1A, 0xCC, 0x83, 0xA1, 0x63, 0x0E, 0xA1, 0x65, 0x00, 0xA1, 0x72, 0x83, 0xA2,
            0x6D, 0x62, 0x4A, 0xA2, 0x73, 0x62, 0x00, 0xA2, 0x63, 0x73, 0x00, 0x66,
        ];
        let parsed = parse_battery_response(&live_rx).expect("live RX should parse");
        assert_eq!(parsed.master_battery, 74);
        assert_eq!(parsed.slave_battery, 0);
        assert!(!parsed.is_charging);
        assert_eq!(parsed.percentage, 74);
        assert!(!parsed.is_sleeping);

        // Also tolerate optional leading Report ID 0x00
        let mut with_report_id = vec![0x00];
        with_report_id.extend_from_slice(&live_rx);
        let parsed_prefixed = parse_battery_response(&with_report_id).expect("prefixed RX");
        assert_eq!(parsed_prefixed.percentage, 74);
    }

    #[test]
    fn parses_charging_full_sleeping_and_slave_battery_variants() {
        // Slave battery with boolean cs = true
        let slave_charging = frame_with_inner(&[
            0x83, 0xA1, b'c', 0x0E, 0xA1, b'e', 0x00, 0xA1, b'r', 0x83, 0xA2, b'm', b'b', 0x00,
            0xA2, b's', b'b', 0x50, 0xA2, b'c', b's', 0xC3,
        ]);
        let parsed = parse_battery_response(&slave_charging).expect("valid charging response");
        assert_eq!(parsed.master_battery, 0);
        assert_eq!(parsed.slave_battery, 80);
        assert!(parsed.is_charging);
        assert_eq!(parsed.percentage, 80);
        assert!(!parsed.is_sleeping);

        // Full (100% + integer cs = 1)
        let full = frame_with_inner(&[
            0x83, 0xA1, b'c', 0x0E, 0xA1, b'e', 0x00, 0xA1, b'r', 0x83, 0xA2, b'm', b'b', 100,
            0xA2, b's', b'b', 0x00, 0xA2, b'c', b's', 0x01,
        ]);
        let parsed_full = parse_battery_response(&full).expect("valid full response");
        assert_eq!(parsed_full.percentage, 100);
        assert!(parsed_full.is_charging);
        assert!(!parsed_full.is_sleeping);

        // Sleeping (mb = 0, sb = 0, cs = 0)
        let sleeping = frame_with_inner(&[
            0x83, 0xA1, b'c', 0x0E, 0xA1, b'e', 0x00, 0xA1, b'r', 0x83, 0xA2, b'm', b'b', 0x00,
            0xA2, b's', b'b', 0x00, 0xA2, b'c', b's', 0x00,
        ]);
        let parsed_sleep = parse_battery_response(&sleeping).expect("valid sleep response");
        assert_eq!(parsed_sleep.percentage, 0);
        assert!(!parsed_sleep.is_charging);
        assert!(parsed_sleep.is_sleeping);
    }

    #[test]
    fn rejects_invalid_checksum_magic_command_and_protocol_error() {
        let valid = frame_with_inner(&[
            0x83, 0xA1, b'c', 0x0E, 0xA1, b'e', 0x00, 0xA1, b'r', 0x83, 0xA2, b'm', b'b', 74, 0xA2,
            b's', b'b', 0x00, 0xA2, b'c', b's', 0x00,
        ]);

        let mut bad_chk = valid.clone();
        *bad_chk.last_mut().expect("last") ^= 0xFF;
        assert!(parse_battery_response(&bad_chk).is_err());

        let mut bad_magic = valid;
        bad_magic[2] = 0xAA;
        *bad_magic.last_mut().expect("last") = compute_checksum(&bad_magic[..bad_magic.len() - 1]);
        assert!(parse_battery_response(&bad_magic).is_err());

        let wrong_cmd = frame_with_inner(&[
            0x83, 0xA1, b'c', 0x0D, 0xA1, b'e', 0x00, 0xA1, b'r', 0x83, 0xA2, b'm', b'b', 74, 0xA2,
            b's', b'b', 0x00, 0xA2, b'c', b's', 0x00,
        ]);
        assert!(parse_battery_response(&wrong_cmd).is_err());

        let proto_err =
            frame_with_inner(&[0x83, 0xA1, b'c', 0x0E, 0xA1, b'e', 0x01, 0xA1, b'r', 0x80]);
        assert!(parse_battery_response(&proto_err).is_err());
    }
}
