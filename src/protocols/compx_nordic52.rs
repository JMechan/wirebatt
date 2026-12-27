//! Compx / Nordic 52 (ATK v1) 17-byte HID battery protocol.

use crate::core::model::DeviceError;
use crate::protocols::hid_vendor::{HidTransport, DEFAULT_HID_TIMEOUT_MS};

/// Fixed HID report length for ATK v1 / Compx 17-byte packets.
pub const REPORT_LEN: usize = 17;
/// HID Report ID used by ATK v1.
pub const REPORT_ID: u8 = 0x08;
/// Sub-command byte for online connection status query.
pub const CMD_ONLINE: u8 = 0x03;
/// Sub-command byte for battery status query.
pub const CMD_BATTERY: u8 = 0x04;
/// Vendor HID Usage Page for ATK v1 control collection.
pub const USAGE_PAGE: u16 = 0xFF02;
/// Vendor HID Usage ID for ATK v1 control collection.
pub const USAGE: u16 = 0x0002;

/// Parsed battery and power state from a Compx/ATK v1 17-byte response.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AtkBatteryReading {
    pub level_percent: u8,
    pub is_charging: bool,
    pub voltage_mv: Option<u16>,
    pub is_sleeping: bool,
    pub raw: [u8; REPORT_LEN],
}

/// Computes the 17th checksum byte (`0x55 - sum(prefix[0..16]) mod 256`).
pub fn compute_checksum(prefix: &[u8; 16]) -> u8 {
    let sum = prefix.iter().fold(0u8, |acc, &b| acc.wrapping_add(b));
    0x55u8.wrapping_sub(sum)
}

fn build_command(cmd: u8) -> [u8; REPORT_LEN] {
    let mut prefix = [0u8; 16];
    prefix[0] = REPORT_ID;
    prefix[1] = cmd;

    let mut packet = [0u8; REPORT_LEN];
    packet[..16].copy_from_slice(&prefix);
    packet[16] = compute_checksum(&prefix);
    packet
}

/// Builds the 17-byte Compx online-status query packet (`cmd = 0x03`).
pub fn build_online_query() -> [u8; REPORT_LEN] {
    build_command(CMD_ONLINE)
}

/// Builds the 17-byte ATK v1 battery query packet:
/// `08 04 00 00 00 00 00 00 00 00 00 00 00 00 00 00 49`.
pub fn build_battery_query() -> [u8; REPORT_LEN] {
    build_command(CMD_BATTERY)
}

fn normalize_response(raw: &[u8], expected_cmd: u8) -> Result<[u8; REPORT_LEN], DeviceError> {
    let normalized: [u8; REPORT_LEN] = if raw.len() >= REPORT_LEN {
        let mut buf = [0u8; REPORT_LEN];
        buf.copy_from_slice(&raw[..REPORT_LEN]);
        buf
    } else if raw.len() == REPORT_LEN - 1 && raw[0] == expected_cmd {
        let mut buf = [0u8; REPORT_LEN];
        buf[0] = REPORT_ID;
        buf[1..REPORT_LEN].copy_from_slice(raw);
        buf
    } else {
        return Err(DeviceError::InvalidResponse(format!(
            "expected at least 16/17 bytes, got {}",
            raw.len()
        )));
    };

    if normalized[0] != REPORT_ID || normalized[1] != expected_cmd {
        return Err(DeviceError::InvalidResponse(format!(
            "unexpected report header {:02X} {:02X}",
            normalized[0], normalized[1]
        )));
    }
    Ok(normalized)
}

/// Parses a 17-byte (or 16-byte report-ID-stripped) Compx online-status response.
pub fn parse_online_response(raw: &[u8]) -> Result<bool, DeviceError> {
    let normalized = normalize_response(raw, CMD_ONLINE)?;
    Ok(normalized[6] != 0)
}

/// Parses a 17-byte (or 16-byte report-ID-stripped) ATK v1 battery response.
pub fn parse_battery_response(raw: &[u8]) -> Result<AtkBatteryReading, DeviceError> {
    let normalized = normalize_response(raw, CMD_BATTERY)?;

    let level_percent = normalized[6];
    if level_percent > 100 {
        return Err(DeviceError::InvalidResponse(format!(
            "battery percent out of range: {level_percent}"
        )));
    }

    let is_charging = normalized[7] != 0;
    let raw_mv = u16::from_be_bytes([normalized[8], normalized[9]]);
    let voltage_mv = if raw_mv > 0 { Some(raw_mv) } else { None };
    let is_sleeping = level_percent == 0 && !is_charging && voltage_mv.is_none();

    Ok(AtkBatteryReading {
        level_percent,
        is_charging,
        voltage_mv,
        is_sleeping,
        raw: normalized,
    })
}

/// Executes a synchronous online-status query over a [`HidTransport`].
pub fn query_online<T: HidTransport + ?Sized>(transport: &mut T) -> Result<bool, DeviceError> {
    let request = build_online_query();
    let mut response = [0u8; REPORT_LEN];
    let len = transport.write_and_read(&request, &mut response, DEFAULT_HID_TIMEOUT_MS)?;
    parse_online_response(&response[..len])
}

/// Executes a synchronous battery query over a [`HidTransport`].
pub fn query_battery<T: HidTransport + ?Sized>(
    transport: &mut T,
) -> Result<AtkBatteryReading, DeviceError> {
    let request = build_battery_query();
    let mut response = [0u8; REPORT_LEN];
    let len = transport.write_and_read(&request, &mut response, DEFAULT_HID_TIMEOUT_MS)?;
    parse_battery_response(&response[..len])
}

#[cfg(test)]
mod tests {
    use super::*;

    struct MockTransport {
        expected_req: [u8; REPORT_LEN],
        response: Result<Vec<u8>, DeviceError>,
    }

    impl HidTransport for MockTransport {
        fn write_and_read(
            &mut self,
            request: &[u8],
            response: &mut [u8],
            _timeout_ms: i32,
        ) -> Result<usize, DeviceError> {
            assert_eq!(request, &self.expected_req);
            match &self.response {
                Ok(bytes) => {
                    let n = bytes.len().min(response.len());
                    response[..n].copy_from_slice(&bytes[..n]);
                    Ok(n)
                }
                Err(err) => Err(err.clone()),
            }
        }
    }

    #[test]
    fn builds_exact_17_byte_query_with_checksum_0x49() {
        let pkt = build_battery_query();
        assert_eq!(
            pkt,
            [
                0x08, 0x04, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
                0x00, 0x00, 0x49
            ]
        );
    }

    #[test]
    fn parses_discharging_charging_and_sleeping_responses() {
        // 86%, discharging, 4050 mV (0x0FD2)
        let discharging = [
            0x08, 0x04, 0x00, 0x00, 0x00, 0x00, 86, 0x00, 0x0F, 0xD2, 0, 0, 0, 0, 0, 0, 0,
        ];
        let r1 = parse_battery_response(&discharging).expect("valid discharging");
        assert_eq!(r1.level_percent, 86);
        assert!(!r1.is_charging);
        assert_eq!(r1.voltage_mv, Some(4050));
        assert!(!r1.is_sleeping);

        // 100%, charging, 4200 mV (0x1068)
        let charging = [
            0x08, 0x04, 0x00, 0x00, 0x00, 0x00, 100, 0x01, 0x10, 0x68, 0, 0, 0, 0, 0, 0, 0,
        ];
        let r2 = parse_battery_response(&charging).expect("valid charging");
        assert_eq!(r2.level_percent, 100);
        assert!(r2.is_charging);
        assert_eq!(r2.voltage_mv, Some(4200));
        assert!(!r2.is_sleeping);

        // 0%, not charging, no voltage -> sleeping
        let sleeping = [0x08, 0x04, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        let r3 = parse_battery_response(&sleeping).expect("valid sleeping");
        assert!(r3.is_sleeping);
        assert_eq!(r3.level_percent, 0);
    }

    #[test]
    fn parses_16_byte_report_id_stripped_and_rejects_invalid_packets() {
        let stripped = [0x04, 0, 0, 0, 0, 72, 0x01, 0x0F, 0xA0, 0, 0, 0, 0, 0, 0, 0];
        let ok = parse_battery_response(&stripped).expect("16-byte response");
        assert_eq!(ok.level_percent, 72);
        assert!(ok.is_charging);
        assert_eq!(ok.voltage_mv, Some(4000));

        assert!(parse_battery_response(&[0x08, 0x04]).is_err());
        let bad_hdr = [0x09, 0x04, 0, 0, 0, 0, 50, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        assert!(parse_battery_response(&bad_hdr).is_err());

        let bad_pct = [0x08, 0x04, 0, 0, 0, 0, 105, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        assert!(parse_battery_response(&bad_pct).is_err());
    }

    #[test]
    fn query_battery_communicates_via_transport() {
        let mut transport = MockTransport {
            expected_req: build_battery_query(),
            response: Ok(vec![
                0x08, 0x04, 0, 0, 0, 0, 64, 0, 0x0F, 0x3C, 0, 0, 0, 0, 0, 0, 0,
            ]),
        };
        let reading = query_battery(&mut transport).expect("query succeeds");
        assert_eq!(reading.level_percent, 64);
        assert_eq!(reading.voltage_mv, Some(3900));

        let mut timeout_transport = MockTransport {
            expected_req: build_battery_query(),
            response: Err(DeviceError::Timeout),
        };
        assert_eq!(
            query_battery(&mut timeout_transport),
            Err(DeviceError::Timeout)
        );
    }

    #[test]
    fn builds_and_parses_online_query_responses() {
        let req = build_online_query();
        assert_eq!(
            req,
            [
                0x08, 0x03, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
                0x00, 0x00, 0x4A
            ]
        );
        let online = [
            0x08, 0x03, 0, 0, 0, 0, 0x01, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x49,
        ];
        assert_eq!(parse_online_response(&online), Ok(true));
        let offline = [
            0x08, 0x03, 0, 0, 0, 0, 0x00, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x4A,
        ];
        assert_eq!(parse_online_response(&offline), Ok(false));
        let stripped = [0x03, 0, 0, 0, 0, 0x01, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        assert_eq!(parse_online_response(&stripped), Ok(true));

        let mut transport = MockTransport {
            expected_req: req,
            response: Ok(online.to_vec()),
        };
        assert_eq!(query_online(&mut transport), Ok(true));
    }
}
