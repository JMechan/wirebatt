//! Compx / Nordic 54L15 (and 0xFF05 64-byte) HID battery protocol.

use crate::core::model::DeviceError;
use crate::protocols::compx_nordic52::AtkBatteryReading;
use crate::protocols::hid_vendor::{HidTransport, DEFAULT_HID_TIMEOUT_MS};

/// Vendor HID Usage Page for newer 64-byte ATK / VXE / MADLIONS receivers.
pub const USAGE_PAGE: u16 = 0xFF05;
/// Vendor HID Usage ID for newer 64-byte ATK / VXE / MADLIONS receivers.
pub const USAGE: u16 = 0x0001;
/// Fixed report length for 64-byte Nordic 54L15 / 0xFF05 HID packets.
pub const REPORT_LEN: usize = 64;
/// Report ID used by 64-byte packets.
pub const REPORT_ID: u8 = 0x08;
/// Response command byte.
pub const RSP_CMD: u8 = 0x72;
/// Sub-command byte for battery telemetry.
pub const SUBCMD_BATTERY: u8 = 0x07;

/// Builds the 64-byte battery query packet (`08 7D 72 02 00 01 07 01 00 ... 00`).
pub fn build_battery_query() -> [u8; REPORT_LEN] {
    let mut packet = [0u8; REPORT_LEN];
    packet[0] = REPORT_ID;
    packet[1] = 0x7D;
    packet[2] = RSP_CMD;
    packet[3] = 0x02;
    packet[4] = 0x00;
    packet[5] = 0x01;
    packet[6] = SUBCMD_BATTERY;
    packet[7] = 0x01;
    packet
}

/// Parses a 64-byte `0xFF05` battery response (`08 72 00 05 00 07 <status> <pct> <mv_lo> <mv_hi> ...`).
pub fn parse_battery_response(raw: &[u8]) -> Result<AtkBatteryReading, DeviceError> {
    if raw.len() < 10 {
        return Err(DeviceError::InvalidResponse(format!(
            "expected at least 10 bytes for 0xFF05 response, got {}",
            raw.len()
        )));
    }

    if raw[0] != REPORT_ID || raw[1] != RSP_CMD || raw[5] != SUBCMD_BATTERY {
        return Err(DeviceError::InvalidResponse(format!(
            "unexpected 0xFF05 header {:02X} {:02X} subcmd {:02X}",
            raw[0], raw[1], raw[5]
        )));
    }

    let status_flag = raw[6];
    let level_percent = raw[7];
    if level_percent > 100 {
        return Err(DeviceError::InvalidResponse(format!(
            "battery percent out of range: {level_percent}"
        )));
    }

    let raw_mv = u16::from_le_bytes([raw[8], raw[9]]);
    let voltage_mv = if (2000..=5000).contains(&raw_mv) {
        Some(raw_mv)
    } else {
        None
    };

    // status_flag: 0x00 = offline/sleeping, 0x01 = wireless discharging, 0x02 = charging
    let is_charging = status_flag == 0x02;
    let is_sleeping =
        status_flag == 0x00 || (level_percent == 0 && !is_charging && voltage_mv.is_none());

    let mut normalized = [0u8; compx_nordic52_len()];
    let copy_len = raw.len().min(normalized.len());
    normalized[..copy_len].copy_from_slice(&raw[..copy_len]);

    Ok(AtkBatteryReading {
        level_percent,
        is_charging,
        voltage_mv,
        is_sleeping,
        raw: normalized,
    })
}

const fn compx_nordic52_len() -> usize {
    crate::protocols::compx_nordic52::REPORT_LEN
}

/// Executes a synchronous 64-byte battery query over a [`HidTransport`].
pub fn query_battery<T: HidTransport>(transport: &mut T) -> Result<AtkBatteryReading, DeviceError> {
    let request = build_battery_query();
    let mut response = [0u8; REPORT_LEN];
    let len = transport.write_and_read(&request, &mut response, DEFAULT_HID_TIMEOUT_MS)?;
    parse_battery_response(&response[..len])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_64_byte_query_with_expected_header() {
        let pkt = build_battery_query();
        assert_eq!(pkt.len(), 64);
        assert_eq!(&pkt[..8], &[0x08, 0x7D, 0x72, 0x02, 0x00, 0x01, 0x07, 0x01]);
        assert!(pkt[8..].iter().all(|&b| b == 0));
    }

    #[test]
    fn parses_live_captured_a9_plus_response_and_states() {
        // Real hardware capture from ATK A9 Plus (373B:1216, FF05:0001):
        // 08 72 00 05 00 07 01 42 CF 0F ... -> 66% (0x42), discharging, 4047 mV (0x0FCF)
        let mut live = [0u8; REPORT_LEN];
        live[..10].copy_from_slice(&[0x08, 0x72, 0x00, 0x05, 0x00, 0x07, 0x01, 0x42, 0xCF, 0x0F]);
        let parsed = parse_battery_response(&live).expect("live capture should parse");
        assert_eq!(parsed.level_percent, 66);
        assert!(!parsed.is_charging);
        assert!(!parsed.is_sleeping);
        assert_eq!(parsed.voltage_mv, Some(4047));

        // Charging state (status_flag == 0x02)
        let mut charging = live;
        charging[6] = 0x02;
        charging[7] = 88;
        let p_chg = parse_battery_response(&charging).expect("charging should parse");
        assert!(p_chg.is_charging);
        assert_eq!(p_chg.level_percent, 88);

        // Sleeping state (status_flag == 0x00)
        let mut sleeping = [0u8; REPORT_LEN];
        sleeping[..10]
            .copy_from_slice(&[0x08, 0x72, 0x00, 0x05, 0x00, 0x07, 0x00, 0x00, 0x00, 0x00]);
        let p_slp = parse_battery_response(&sleeping).expect("sleeping should parse");
        assert!(p_slp.is_sleeping);
        assert_eq!(p_slp.voltage_mv, None);
    }

    #[test]
    fn rejects_short_or_malformed_64_byte_packets() {
        assert!(parse_battery_response(&[0x08, 0x72, 0x00]).is_err());

        let mut bad_pct = [0u8; REPORT_LEN];
        bad_pct[..10].copy_from_slice(&[0x08, 0x72, 0x00, 0x05, 0x00, 0x07, 0x01, 150, 0x00, 0x00]);
        assert!(parse_battery_response(&bad_pct).is_err());
    }
}
