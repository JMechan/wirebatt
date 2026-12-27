//! Razer 90-byte HID Feature Report battery protocol (`VID 0x1532`).

use std::thread;
use std::time::Duration;

use crate::core::model::DeviceError;
use crate::protocols::hid_vendor::HidTransport;

/// Razer USB Vendor ID.
pub const RAZER_VID: u16 = 0x1532;
/// Feature report buffer size (`[0x00 report_id]` + 90-byte Razer payload).
pub const REPORT_LEN: usize = 91;
/// Command class for power/battery queries.
pub const CMD_CLASS_POWER: u8 = 0x07;
/// Command ID for reading battery level (`0..=255`).
pub const CMD_GET_BATTERY: u8 = 0x80;
/// Command ID for reading charging state (`1` = charging).
pub const CMD_GET_CHARGING: u8 = 0x84;
/// Command class for receiver metadata queries.
pub const CMD_CLASS_MISC: u8 = 0x00;
/// Command ID for HyperSpeed multi-device receiver slot list.
pub const CMD_GET_SLOTS: u8 = 0xBF;
/// Default delay between SetFeature and GetFeature calls on real hardware.
pub const DEFAULT_RETRY_DELAY: Duration = Duration::from_millis(15);

const MAX_COMMAND_ATTEMPTS: usize = 6;

/// Parsed battery level and charging status from a Razer wireless device.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RazerBatteryReading {
    pub level_percent: u8,
    pub is_charging: bool,
}

/// Low-level parsed status from a single 91-byte Razer feature report reply.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RazerReplyStatus {
    Ok([u8; 80]),
    Busy,
    Offline,
    Unsupported,
    Mismatch,
}

/// Aggregated outcome of a retried Razer feature-report command exchange.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RazerCommandOutcome {
    Ok([u8; 80]),
    Offline,
    Unsupported,
    NoReply,
}

/// Computes the Razer checksum (XOR of payload bytes `2..88`).
pub fn compute_crc(payload_90: &[u8; 90]) -> u8 {
    payload_90[2..88].iter().fold(0u8, |acc, &b| acc ^ b)
}

/// Builds a 91-byte feature report (`[0x00]` report ID + 90-byte Razer command payload).
pub fn build_feature_report(
    tid: u8,
    class: u8,
    cmd_id: u8,
    data_size: u8,
    first_arg: u8,
) -> [u8; REPORT_LEN] {
    let mut payload = [0u8; 90];
    payload[1] = tid;
    payload[5] = data_size;
    payload[6] = class;
    payload[7] = cmd_id;
    payload[8] = first_arg;
    payload[88] = compute_crc(&payload);

    let mut report = [0u8; REPORT_LEN];
    report[0] = 0x00;
    report[1..REPORT_LEN].copy_from_slice(&payload);
    report
}

/// Validates and parses a 91-byte Razer feature report response against the sent command.
pub fn parse_feature_reply(
    buf: &[u8],
    tid: u8,
    class: u8,
    cmd_id: u8,
    data_size: u8,
) -> RazerReplyStatus {
    if buf.len() < REPORT_LEN {
        return RazerReplyStatus::Mismatch;
    }
    let Ok(payload): Result<&[u8; 90], _> = buf[1..REPORT_LEN].try_into() else {
        return RazerReplyStatus::Mismatch;
    };

    if payload[88] != compute_crc(payload) {
        return RazerReplyStatus::Mismatch;
    }
    if payload[1] != tid
        || payload[2] != 0
        || payload[3] != 0
        || payload[4] != 0
        || payload[5] != data_size
        || payload[6] != class
        || payload[7] != cmd_id
    {
        return RazerReplyStatus::Mismatch;
    }

    match payload[0] {
        0x01 => RazerReplyStatus::Busy,
        0x02 => {
            let mut args = [0u8; 80];
            args.copy_from_slice(&payload[8..88]);
            RazerReplyStatus::Ok(args)
        }
        0x04 => RazerReplyStatus::Offline,
        0x03 | 0x05 => RazerReplyStatus::Unsupported,
        _ => RazerReplyStatus::Mismatch,
    }
}

/// Scales Razer's raw `0..=255` battery byte to `0..=100%`.
pub fn scale_battery_raw(raw: u8) -> u8 {
    (((raw as u16) * 100 + 127) / 255).min(100) as u8
}

/// Parses the HyperSpeed Multi-Device slot list response (`class = 0x00, cmd = 0xBF, arg = 0x10`).
///
/// Returns `[mouse_slot, keyboard_slot]` as `(pid, transaction_id, active)`.
pub fn parse_hyperspeed_slots(args: &[u8; 80]) -> Option<[(u16, u8, bool); 2]> {
    if args[0] != 2 || args[1] > 1 || args[4] > 1 {
        return None;
    }
    let mouse_pid = u16::from_be_bytes([args[2], args[3]]);
    let kbd_pid = u16::from_be_bytes([args[5], args[6]]);
    if matches!(mouse_pid, 0 | 0xFFFF) || matches!(kbd_pid, 0 | 0xFFFF) || mouse_pid == kbd_pid {
        return None;
    }
    Some([
        (mouse_pid, 0x1F, args[1] == 1),
        (kbd_pid, 0x9F, args[4] == 1),
    ])
}

/// Parameters for a single Razer feature-report command.
#[derive(Debug, Clone, Copy)]
pub struct RazerCommand {
    pub tid: u8,
    pub class: u8,
    pub cmd_id: u8,
    pub data_size: u8,
    pub first_arg: u8,
}

/// Executes a Razer SetFeature / GetFeature command exchange with busy-wait retries.
pub fn exchange_command<T: HidTransport + ?Sized>(
    transport: &mut T,
    cmd: RazerCommand,
    retry_delay: Duration,
) -> RazerCommandOutcome {
    let report = build_feature_report(cmd.tid, cmd.class, cmd.cmd_id, cmd.data_size, cmd.first_arg);
    let mut reply_buf = [0u8; REPORT_LEN];
    let mut should_send = true;
    let mut outcome = RazerCommandOutcome::NoReply;

    for _ in 0..MAX_COMMAND_ATTEMPTS {
        if should_send && transport.send_feature_report(&report).is_err() {
            return RazerCommandOutcome::NoReply;
        }
        if !retry_delay.is_zero() {
            thread::sleep(retry_delay);
        }
        should_send = true;
        reply_buf[0] = 0x00;
        let Ok(len) = transport.get_feature_report(&mut reply_buf) else {
            outcome = RazerCommandOutcome::NoReply;
            continue;
        };
        match parse_feature_reply(
            &reply_buf[..len],
            cmd.tid,
            cmd.class,
            cmd.cmd_id,
            cmd.data_size,
        ) {
            RazerReplyStatus::Ok(args) => return RazerCommandOutcome::Ok(args),
            RazerReplyStatus::Busy => {
                should_send = false;
            }
            RazerReplyStatus::Offline => {
                outcome = RazerCommandOutcome::Offline;
            }
            RazerReplyStatus::Unsupported => return RazerCommandOutcome::Unsupported,
            RazerReplyStatus::Mismatch => {
                outcome = RazerCommandOutcome::NoReply;
            }
        }
    }

    outcome
}

/// Queries battery level and charging status using a known transaction ID.
///
/// Returns `Ok(None)` when the receiver reports timeout/offline (sleeping or powered off).
pub fn query_battery_with_tid<T: HidTransport + ?Sized>(
    transport: &mut T,
    tid: u8,
    retry_delay: Duration,
) -> Result<Option<RazerBatteryReading>, DeviceError> {
    let batt_cmd = RazerCommand {
        tid,
        class: CMD_CLASS_POWER,
        cmd_id: CMD_GET_BATTERY,
        data_size: 0x02,
        first_arg: 0,
    };
    let args = match exchange_command(transport, batt_cmd, retry_delay) {
        RazerCommandOutcome::Ok(args) => args,
        RazerCommandOutcome::Offline => return Ok(None),
        RazerCommandOutcome::Unsupported => {
            return Err(DeviceError::Unsupported(format!(
                "Razer battery query unsupported on tid 0x{tid:02X}"
            )));
        }
        RazerCommandOutcome::NoReply => return Err(DeviceError::Timeout),
    };

    let level_percent = scale_battery_raw(args[1]);
    let chg_cmd = RazerCommand {
        tid,
        class: CMD_CLASS_POWER,
        cmd_id: CMD_GET_CHARGING,
        data_size: 0x02,
        first_arg: 0,
    };
    let is_charging = match exchange_command(transport, chg_cmd, retry_delay) {
        RazerCommandOutcome::Ok(chg_args) => chg_args[1] == 1,
        _ => false,
    };

    Ok(Some(RazerBatteryReading {
        level_percent,
        is_charging,
    }))
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;

    use super::*;

    fn make_reply(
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

    struct MockFeatureTransport {
        sent: usize,
        replies: VecDeque<[u8; REPORT_LEN]>,
    }

    impl HidTransport for MockFeatureTransport {
        fn write_and_read(
            &mut self,
            _request: &[u8],
            _response: &mut [u8],
            _timeout_ms: i32,
        ) -> Result<usize, DeviceError> {
            Err(DeviceError::Unsupported("feature only".to_owned()))
        }

        fn send_feature_report(&mut self, data: &[u8]) -> Result<(), DeviceError> {
            assert_eq!(data.len(), REPORT_LEN);
            self.sent += 1;
            Ok(())
        }

        fn get_feature_report(&mut self, buf: &mut [u8]) -> Result<usize, DeviceError> {
            let reply = self.replies.pop_front().ok_or(DeviceError::Timeout)?;
            buf[..REPORT_LEN].copy_from_slice(&reply);
            Ok(REPORT_LEN)
        }
    }

    #[test]
    fn builds_valid_crc_report_and_scales_battery() {
        let report = build_feature_report(0x1F, CMD_CLASS_POWER, CMD_GET_BATTERY, 0x02, 0);
        assert_eq!(report[0], 0x00);
        assert_eq!(report[2], 0x1F);
        assert_eq!(report[6], 0x02);
        assert_eq!(report[7], 0x07);
        assert_eq!(report[8], 0x80);
        assert_eq!(report[89], 0x02 ^ 0x07 ^ 0x80);
        assert_eq!(scale_battery_raw(0), 0);
        assert_eq!(scale_battery_raw(128), 50);
        assert_eq!(scale_battery_raw(255), 100);
    }

    #[test]
    fn rejects_mismatched_synapse_reply_and_bad_crc() {
        let wrong_cmd = make_reply(0x02, 0x1F, 0x03, 0x00, 0x02, &[0, 200]);
        assert_eq!(
            parse_feature_reply(&wrong_cmd, 0x1F, 0x07, 0x80, 0x02),
            RazerReplyStatus::Mismatch
        );

        let mut bad_crc = make_reply(0x02, 0x1F, 0x07, 0x80, 0x02, &[0, 200]);
        bad_crc[89] ^= 0xFF;
        assert_eq!(
            parse_feature_reply(&bad_crc, 0x1F, 0x07, 0x80, 0x02),
            RazerReplyStatus::Mismatch
        );
    }

    #[test]
    fn handles_busy_retry_without_resend_and_reads_charging_state() {
        let mut tx = MockFeatureTransport {
            sent: 0,
            replies: VecDeque::from(vec![
                make_reply(0x01, 0x1F, 0x07, 0x80, 0x02, &[]), // Busy
                make_reply(0x02, 0x1F, 0x07, 0x80, 0x02, &[0x00, 191]), // ~75%
                make_reply(0x02, 0x1F, 0x07, 0x84, 0x02, &[0x00, 0x01]), // Charging
            ]),
        };

        let reading = query_battery_with_tid(&mut tx, 0x1F, Duration::ZERO)
            .expect("query succeeds")
            .expect("online");
        assert_eq!(reading.level_percent, 75);
        assert!(reading.is_charging);
        assert_eq!(tx.sent, 2);
    }

    #[test]
    fn parses_hyperspeed_slots_and_offline_status() {
        let mut args = [0u8; 80];
        args[..7].copy_from_slice(&[2, 1, 0x00, 0xDF, 0, 0x02, 0x96]);
        assert_eq!(
            parse_hyperspeed_slots(&args),
            Some([(0x00DF, 0x1F, true), (0x0296, 0x9F, false)])
        );

        let mut tx = MockFeatureTransport {
            sent: 0,
            replies: VecDeque::from(vec![
                make_reply(0x04, 0x1F, 0x07, 0x80, 0x02, &[]),
                make_reply(0x04, 0x1F, 0x07, 0x80, 0x02, &[]),
                make_reply(0x04, 0x1F, 0x07, 0x80, 0x02, &[]),
                make_reply(0x04, 0x1F, 0x07, 0x80, 0x02, &[]),
                make_reply(0x04, 0x1F, 0x07, 0x80, 0x02, &[]),
                make_reply(0x04, 0x1F, 0x07, 0x80, 0x02, &[]),
            ]),
        };
        assert_eq!(
            query_battery_with_tid(&mut tx, 0x1F, Duration::ZERO).expect("offline is Ok(None)"),
            None
        );
    }
}
