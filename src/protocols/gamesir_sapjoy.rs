//! GameSir SapJoy (`0x3537:0x103E`, UsagePage `0xFFA0`) 32B/64B HID battery protocol.
//!
//! Verified on live GameSir 初代九尾狐 (Tarantula Pro) 2.4G receiver (`3537:103E`):
//! - Output report: Report ID `0x07`, 32 bytes (`[0x07, 0x03, 0x0A, 0x01, 0x00, ...]`)
//! - Input report: Report ID `0x06`, 64 bytes
//!   - Idle/keepalive frames arrive as `06 00 00 00 ...` and must be skipped.
//!   - Device info response arrives as `06 0E 0A 01 <fw 3B> <mac 6B> <battery 1B> ...`
//!   - Battery byte at offset `13`: `1..=100` percentage, `0x00` sleeping/idle, `0xFF` charging.

use std::time::{Duration, Instant};

use crate::core::model::DeviceError;
use crate::protocols::hid_vendor::{HidTransport, DEFAULT_HID_TIMEOUT_MS};

/// Vendor HID Usage Page exposed by GameSir SapJoy receivers.
pub const USAGE_PAGE: u16 = 0xFFA0;
/// Vendor HID Usage ID exposed by GameSir SapJoy receivers.
pub const USAGE: u16 = 0x0001;
/// Output Report ID (`0x07`) for host-to-dongle SapJoy commands.
pub const OUTPUT_REPORT_ID: u8 = 0x07;
/// Input Report ID (`0x06`) for dongle-to-host SapJoy responses.
pub const INPUT_REPORT_ID: u8 = 0x06;
/// Output report length (1-byte Report ID `0x07` + 31-byte payload).
pub const OUTPUT_PACKET_LEN: usize = 32;
/// Input report length (1-byte Report ID `0x06` + 63-byte payload).
pub const INPUT_PACKET_LEN: usize = 64;
/// Payload length indicator for `GetDeviceInfo`.
pub const LEN_GET_DEVICE_INFO: u8 = 0x03;
/// Command ID for `GetDeviceInfo`.
pub const CMD_GET_DEVICE_INFO: u8 = 0x0A;
/// Sub-command ID for `GetDeviceInfo`.
pub const SUB_GET_DEVICE_INFO: u8 = 0x01;
/// Byte offset of the battery field in the 64-byte `0x06` input report.
pub const BATTERY_OFFSET: usize = 13;
/// Sentinel value (`0xFF` / 255) indicating the controller is currently charging.
pub const BATTERY_CHARGING_SENTINEL: u8 = 0xFF;

/// Maximum buffered stale frames to drain before issuing a query.
const MAX_DRAIN_FRAMES: usize = 16;
/// Maximum non-matching/idle frames to skip while waiting for `GetDeviceInfo` reply.
const MAX_SKIP_FRAMES: usize = 16;
/// Per-frame timeout (ms) while skipping idle frames after the initial write/read.
const FOLLOWUP_READ_TIMEOUT_MS: i32 = 120;
/// Overall time budget for receiving the `GetDeviceInfo` reply after writing.
const TOTAL_QUERY_DEADLINE: Duration = Duration::from_millis(650);

/// Parsed battery telemetry from a GameSir SapJoy `GetDeviceInfo` response.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GameSirBatteryReading {
    /// Raw battery byte from offset 13 (`0..=100`, or `0xFF` when charging).
    pub raw_battery: u8,
    /// Battery percentage (`Some(0..=100)`) when reported; `None` when charging sentinel `0xFF`.
    pub percentage: Option<u8>,
    /// True when the controller reports charging (`raw_battery == 0xFF`).
    pub is_charging: bool,
    /// True when the controller appears asleep/disconnected on the 2.4G dongle (`raw_battery == 0`).
    pub is_sleeping: bool,
    /// Raw response frame bytes for diagnostics.
    pub raw: Vec<u8>,
}

/// Builds the 32-byte `GetDeviceInfo` HID output report (`07 03 0A 01 00 ...`).
pub fn build_battery_query() -> [u8; OUTPUT_PACKET_LEN] {
    let mut packet = [0u8; OUTPUT_PACKET_LEN];
    packet[0] = OUTPUT_REPORT_ID;
    packet[1] = LEN_GET_DEVICE_INFO;
    packet[2] = CMD_GET_DEVICE_INFO;
    packet[3] = SUB_GET_DEVICE_INFO;
    packet
}

/// Returns whether `frame` has the `GetDeviceInfo` response header (`06 xx 0A 01 ...`).
pub fn is_device_info_frame(frame: &[u8]) -> bool {
    frame.len() > BATTERY_OFFSET
        && frame[0] == INPUT_REPORT_ID
        && frame[2] == CMD_GET_DEVICE_INFO
        && frame[3] == SUB_GET_DEVICE_INFO
}

/// Parses a 64-byte SapJoy `GetDeviceInfo` response frame.
pub fn parse_battery_response(response: &[u8]) -> Result<GameSirBatteryReading, DeviceError> {
    if response.len() <= BATTERY_OFFSET {
        return Err(DeviceError::InvalidResponse(format!(
            "GameSir SapJoy response too short: {} bytes (need > {})",
            response.len(),
            BATTERY_OFFSET
        )));
    }

    if response[0] != INPUT_REPORT_ID {
        return Err(DeviceError::InvalidResponse(format!(
            "unexpected GameSir SapJoy report ID: 0x{:02X} (expected 0x{:02X})",
            response[0], INPUT_REPORT_ID
        )));
    }

    if response[2] != CMD_GET_DEVICE_INFO || response[3] != SUB_GET_DEVICE_INFO {
        return Err(DeviceError::InvalidResponse(format!(
            "unexpected GameSir SapJoy command echo: cmd=0x{:02X} sub=0x{:02X}",
            response[2], response[3]
        )));
    }

    let raw_battery = response[BATTERY_OFFSET];
    let (percentage, is_charging, is_sleeping) = if raw_battery == BATTERY_CHARGING_SENTINEL {
        (None, true, false)
    } else if raw_battery == 0 {
        (Some(0), false, true)
    } else if raw_battery <= 100 {
        (Some(raw_battery), false, false)
    } else {
        return Err(DeviceError::InvalidResponse(format!(
            "out-of-range GameSir SapJoy battery byte: 0x{raw_battery:02X} ({raw_battery})"
        )));
    };

    Ok(GameSirBatteryReading {
        raw_battery,
        percentage,
        is_charging,
        is_sleeping,
        raw: response.to_vec(),
    })
}

/// Executes a synchronous SapJoy `GetDeviceInfo` battery query over `transport`.
///
/// Drains any buffered stale frames before writing and skips idle `06 00 00 ...`
/// keepalive frames until the matching `06 xx 0A 01` response arrives or times out.
pub fn query_battery(
    transport: &mut dyn HidTransport,
) -> Result<GameSirBatteryReading, DeviceError> {
    let mut buf = [0u8; INPUT_PACKET_LEN];
    for _ in 0..MAX_DRAIN_FRAMES {
        match transport.read_next(&mut buf, 5) {
            Ok(_) => continue,
            Err(DeviceError::Timeout) => break,
            Err(err) => return Err(err),
        }
    }

    let request = build_battery_query();
    let started = Instant::now();
    let len = transport.write_and_read(&request, &mut buf, DEFAULT_HID_TIMEOUT_MS)?;
    if is_device_info_frame(&buf[..len]) {
        return parse_battery_response(&buf[..len]);
    }

    for _ in 0..MAX_SKIP_FRAMES {
        if started.elapsed() >= TOTAL_QUERY_DEADLINE {
            break;
        }
        match transport.read_next(&mut buf, FOLLOWUP_READ_TIMEOUT_MS) {
            Ok(n) => {
                if is_device_info_frame(&buf[..n]) {
                    return parse_battery_response(&buf[..n]);
                }
            }
            Err(DeviceError::Timeout) => return Err(DeviceError::Timeout),
            Err(err) => return Err(err),
        }
    }

    Err(DeviceError::Timeout)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct SequencedTransport {
        drain_frames: Vec<Vec<u8>>,
        after_write: Vec<Result<Vec<u8>, DeviceError>>,
        wrote_query: bool,
    }

    impl HidTransport for SequencedTransport {
        fn write_and_read(
            &mut self,
            request: &[u8],
            response: &mut [u8],
            _timeout_ms: i32,
        ) -> Result<usize, DeviceError> {
            assert_eq!(request.len(), OUTPUT_PACKET_LEN);
            assert_eq!(&request[..4], &[0x07, 0x03, 0x0A, 0x01]);
            self.wrote_query = true;
            if self.after_write.is_empty() {
                return Err(DeviceError::Timeout);
            }
            match self.after_write.remove(0) {
                Ok(bytes) => {
                    response[..bytes.len()].copy_from_slice(&bytes);
                    Ok(bytes.len())
                }
                Err(err) => Err(err),
            }
        }

        fn read_next(
            &mut self,
            response: &mut [u8],
            _timeout_ms: i32,
        ) -> Result<usize, DeviceError> {
            if !self.wrote_query {
                if self.drain_frames.is_empty() {
                    return Err(DeviceError::Timeout);
                }
                let bytes = self.drain_frames.remove(0);
                response[..bytes.len()].copy_from_slice(&bytes);
                return Ok(bytes.len());
            }
            if self.after_write.is_empty() {
                return Err(DeviceError::Timeout);
            }
            match self.after_write.remove(0) {
                Ok(bytes) => {
                    response[..bytes.len()].copy_from_slice(&bytes);
                    Ok(bytes.len())
                }
                Err(err) => Err(err),
            }
        }
    }

    fn idle_frame() -> Vec<u8> {
        let mut frame = vec![0u8; INPUT_PACKET_LEN];
        frame[0] = INPUT_REPORT_ID;
        frame
    }

    fn sample_response(battery_byte: u8) -> Vec<u8> {
        let mut frame = vec![0u8; INPUT_PACKET_LEN];
        frame[0] = INPUT_REPORT_ID;
        frame[1] = 0x0E;
        frame[2] = CMD_GET_DEVICE_INFO;
        frame[3] = SUB_GET_DEVICE_INFO;
        frame[4] = 0x00;
        frame[5] = 0x02;
        frame[6] = 0x06;
        frame[BATTERY_OFFSET] = battery_byte;
        frame
    }

    #[test]
    fn builds_32_byte_get_device_info_query() {
        let packet = build_battery_query();
        assert_eq!(packet.len(), 32);
        assert_eq!(&packet[..4], &[0x07, 0x03, 0x0A, 0x01]);
        assert!(packet[4..].iter().all(|&b| b == 0));
    }

    #[test]
    fn parses_live_captured_tarantula_pro_frame() {
        // Real RX captured from GameSir 初代九尾狐 2.4G dongle (3537:103E): 0x5F = 95%
        let mut live = vec![0u8; INPUT_PACKET_LEN];
        live[..14].copy_from_slice(&[
            0x06, 0x0E, 0x0A, 0x01, 0x00, 0x02, 0x06, 0xC3, 0x19, 0x6F, 0x5E, 0x5A, 0xA0, 0x5F,
        ]);
        let reading = parse_battery_response(&live).expect("live Tarantula Pro frame");
        assert_eq!(reading.raw_battery, 0x5F);
        assert_eq!(reading.percentage, Some(95));
        assert!(!reading.is_charging);
        assert!(!reading.is_sleeping);
    }

    #[test]
    fn parses_discharging_charging_and_sleeping_responses() {
        let discharging = parse_battery_response(&sample_response(78)).expect("discharging");
        assert_eq!(discharging.percentage, Some(78));
        assert!(!discharging.is_charging);
        assert!(!discharging.is_sleeping);

        let charging =
            parse_battery_response(&sample_response(BATTERY_CHARGING_SENTINEL)).expect("charging");
        assert_eq!(charging.percentage, None);
        assert!(charging.is_charging);
        assert!(!charging.is_sleeping);

        let sleeping = parse_battery_response(&sample_response(0)).expect("sleeping");
        assert_eq!(sleeping.percentage, Some(0));
        assert!(!sleeping.is_charging);
        assert!(sleeping.is_sleeping);
    }

    #[test]
    fn rejects_short_wrong_report_or_invalid_battery_byte() {
        assert!(parse_battery_response(&[0x06, 0x0E, 0x0A, 0x01]).is_err());

        let mut bad_id = sample_response(50);
        bad_id[0] = 0x05;
        assert!(parse_battery_response(&bad_id).is_err());

        let mut bad_cmd = sample_response(50);
        bad_cmd[2] = 0x0B;
        assert!(parse_battery_response(&bad_cmd).is_err());

        let bad_pct = sample_response(150);
        assert!(parse_battery_response(&bad_pct).is_err());
    }

    #[test]
    fn query_battery_drains_stale_and_skips_idle_keepalive_frames() {
        let mut transport = SequencedTransport {
            drain_frames: vec![idle_frame(), idle_frame()],
            after_write: vec![
                Ok(idle_frame()),
                Ok(idle_frame()),
                Ok(idle_frame()),
                Ok(sample_response(95)),
            ],
            wrote_query: false,
        };
        let reading = query_battery(&mut transport).expect("query skips idle frames");
        assert_eq!(reading.percentage, Some(95));
        assert!(!reading.is_charging);
    }

    #[test]
    fn query_battery_times_out_when_only_idle_frames_arrive() {
        let mut transport = SequencedTransport {
            drain_frames: Vec::new(),
            after_write: vec![
                Ok(idle_frame()),
                Ok(idle_frame()),
                Err(DeviceError::Timeout),
            ],
            wrote_query: false,
        };
        assert!(matches!(
            query_battery(&mut transport),
            Err(DeviceError::Timeout)
        ));
    }
}
