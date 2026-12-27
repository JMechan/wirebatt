//! Corsair Bragi / Slipstream and legacy Void wireless headset HID battery protocols (`VID 0x1B1C`).

use std::time::{Duration, Instant};

use crate::core::model::{BatteryLevel, DeviceError, PowerState};
use crate::protocols::hid_vendor::{HidTransport, DEFAULT_HID_TIMEOUT_MS};

/// Corsair USB Vendor ID.
pub const CORSAIR_VID: u16 = 0x1B1C;
/// Bragi vendor HID Usage Page.
pub const BRAGI_USAGE_PAGE: u16 = 0xFF42;
/// Bragi property IDs.
pub const PROP_BATTERY_LEVEL: u8 = 0x0F;
pub const PROP_CHARGE_STATUS: u8 = 0x10;
pub const PROP_PRODUCT_ID: u8 = 0x12;
pub const PROP_CHILDREN: u8 = 0x36;

/// Bragi wire framing variant auto-detected per device handle.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum BragiFraming {
    #[default]
    Unknown,
    Prefixed,
    Plain,
}

/// Builds a Bragi `GET` property request for either `plain` or `prefixed` framing.
pub fn build_bragi_get(plain: bool, target: u8, prop: u8, numbered_64: bool) -> Vec<u8> {
    if plain {
        vec![0x00, target, 0x02, prop]
    } else if numbered_64 {
        vec![0x02, target, 0x02, prop]
    } else {
        vec![0x00, 0x02, target, 0x02, prop]
    }
}

/// Parses a Bragi `GET` property reply frame, returning `Some(Ok(val))` on success
/// or `Some(Err(status))` on a protocol error for the matching `(target, source)`.
pub fn parse_bragi_reply(plain: bool, target: u8, frame: &[u8]) -> Option<Result<u32, u8>> {
    let source = target & 0x07;
    let offset = if plain { 0 } else { 1 };
    if frame.len() < offset + 7 {
        return None;
    }
    if frame[offset] != source || frame[offset + 1] != 0x02 {
        return None;
    }
    let status = frame[offset + 2];
    if status != 0x00 {
        return Some(Err(status));
    }
    let val = u32::from_le_bytes([
        frame[offset + 3],
        frame[offset + 4],
        frame[offset + 5],
        frame[offset + 6],
    ]);
    Some(Ok(val))
}

/// Converts Bragi permille level (`0..=1000`) and optional charge status into unified battery state.
pub fn parse_bragi_battery(
    level_permille: u32,
    charge_status: Option<u32>,
) -> (BatteryLevel, PowerState) {
    let pct = ((level_permille + 5) / 10).min(100) as u8;
    let state = match charge_status {
        Some(3) => PowerState::Full,
        Some(1) => PowerState::Charging,
        _ => PowerState::Discharging,
    };
    (BatteryLevel::Percent(pct), state)
}

/// Returns the list of Bragi target IDs to probe on a receiver (`0x09..=0x0F`) followed by `0x08` (self).
pub fn bragi_targets(children_mask: Option<u32>) -> Vec<u8> {
    let mut targets = Vec::new();
    match children_mask {
        Some(mask) if mask & 0xFE != 0 => {
            for i in 1..=7u8 {
                if (mask >> i) & 1 != 0 {
                    targets.push(0x08 | i);
                }
            }
        }
        _ => {
            targets.extend_from_slice(&[0x09, 0x0A, 0x0B]);
        }
    }
    targets.push(0x08);
    targets
}

/// Parses a legacy Corsair Void headset battery response (`C9 64`).
pub fn parse_void_response(frame: &[u8]) -> Result<(BatteryLevel, PowerState), DeviceError> {
    if frame.len() < 5 {
        return Err(DeviceError::InvalidResponse(
            "corsair void short frame".into(),
        ));
    }
    let status = frame[4];
    if status == 0 {
        return Ok((BatteryLevel::Percent(0), PowerState::Sleeping));
    }
    let charging = status == 4 || status == 5;
    let level = if status == 1 || status == 2 || charging {
        BatteryLevel::from_percent_clamped(frame[2] & 0x7F)
    } else {
        BatteryLevel::Unknown
    };
    Ok((
        level,
        if charging {
            PowerState::Charging
        } else {
            PowerState::Discharging
        },
    ))
}

/// Queries a legacy Corsair Void wireless headset.
pub fn query_void_battery<T: HidTransport + ?Sized>(
    transport: &mut T,
) -> Result<(BatteryLevel, PowerState), DeviceError> {
    transport.flush_input();
    let mut buf = [0u8; 64];
    let n = transport.write_and_read(&[0xC9, 0x64], &mut buf, DEFAULT_HID_TIMEOUT_MS)?;
    parse_void_response(&buf[..n])
}

/// Stateful Bragi client that caches the working wire framing per device handle.
#[derive(Debug, Default)]
pub struct BragiClient {
    framing: BragiFraming,
    numbered_64: bool,
}

impl BragiClient {
    /// Creates a new [`BragiClient`].
    pub fn new(numbered_64: bool) -> Self {
        Self {
            framing: BragiFraming::Unknown,
            numbered_64,
        }
    }

    /// Reads a single 32-bit Bragi property value, auto-negotiating Prefixed vs Plain framing.
    pub fn get_property<T: HidTransport + ?Sized>(
        &mut self,
        transport: &mut T,
        target: u8,
        prop: u8,
    ) -> Result<Option<u32>, DeviceError> {
        if self.framing != BragiFraming::Plain {
            if let Some(val) = self.get_framed(transport, false, target, prop)? {
                self.framing = BragiFraming::Prefixed;
                return Ok(Some(val));
            }
        }
        if self.framing == BragiFraming::Prefixed {
            return Ok(None);
        }
        if let Some(val) = self.get_framed(transport, true, target, prop)? {
            self.framing = BragiFraming::Plain;
            return Ok(Some(val));
        }
        Ok(None)
    }

    fn get_framed<T: HidTransport + ?Sized>(
        &self,
        transport: &mut T,
        plain: bool,
        target: u8,
        prop: u8,
    ) -> Result<Option<u32>, DeviceError> {
        let req = build_bragi_get(plain, target, prop, self.numbered_64);
        transport.flush_input();
        transport.write_only(&req)?;

        let deadline = Instant::now() + Duration::from_millis(300);
        let mut buf = [0u8; 65];
        loop {
            let now = Instant::now();
            if now >= deadline {
                return Ok(None);
            }
            let wait_ms = deadline.duration_since(now).as_millis().min(100) as i32;
            match transport.read_next(&mut buf, wait_ms) {
                Ok(n) => {
                    if let Some(parsed) = parse_bragi_reply(plain, target, &buf[..n]) {
                        return Ok(parsed.ok());
                    }
                }
                Err(DeviceError::Timeout) => return Ok(None),
                Err(err) => return Err(err),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct MockBragiTransport {
        pending_reply: Option<Vec<u8>>,
        plain_reply: Vec<u8>,
    }

    impl HidTransport for MockBragiTransport {
        fn write_and_read(
            &mut self,
            _request: &[u8],
            _response: &mut [u8],
            _timeout_ms: i32,
        ) -> Result<usize, DeviceError> {
            Err(DeviceError::Unsupported("use write_only".into()))
        }

        fn write_only(&mut self, request: &[u8]) -> Result<(), DeviceError> {
            // Plain GET starts with [0x00, target, 0x02, prop] (4 bytes); prefixed starts with [0x00, 0x02, ...].
            if request.len() == 4 && request[0] == 0x00 {
                self.pending_reply = Some(self.plain_reply.clone());
            } else {
                self.pending_reply = None;
            }
            Ok(())
        }

        fn read_next(
            &mut self,
            response: &mut [u8],
            _timeout_ms: i32,
        ) -> Result<usize, DeviceError> {
            match self.pending_reply.take() {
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

    #[test]
    fn builds_and_parses_prefixed_and_plain_bragi_frames() {
        assert_eq!(
            build_bragi_get(false, 0x09, 0x0F, true),
            vec![0x02, 0x09, 0x02, 0x0F]
        );
        assert_eq!(
            build_bragi_get(true, 0x09, 0x0F, false),
            vec![0x00, 0x09, 0x02, 0x0F]
        );

        // Prefixed reply: target 0x09 -> source 0x01, value 755 permille
        assert_eq!(
            parse_bragi_reply(
                false,
                0x09,
                &[0x02, 0x01, 0x02, 0x00, 0xF3, 0x02, 0x00, 0x00]
            ),
            Some(Ok(755))
        );
        // Plain reply: target 0x08 -> source 0x00, value 1000 permille
        assert_eq!(
            parse_bragi_reply(true, 0x08, &[0x00, 0x02, 0x00, 0xE8, 0x03, 0x00, 0x00]),
            Some(Ok(1000))
        );
        // Wrong source ignored
        assert_eq!(
            parse_bragi_reply(true, 0x09, &[0x00, 0x02, 0x00, 0x01, 0x00, 0x00, 0x00]),
            None
        );

        assert_eq!(
            parse_bragi_battery(755, Some(1)),
            (BatteryLevel::Percent(76), PowerState::Charging)
        );
        assert_eq!(
            parse_bragi_battery(1000, Some(3)),
            (BatteryLevel::Percent(100), PowerState::Full)
        );
        assert_eq!(bragi_targets(Some(0b0000_0110)), vec![0x09, 0x0A, 0x08]);
        assert_eq!(bragi_targets(None), vec![0x09, 0x0A, 0x0B, 0x08]);
    }

    #[test]
    fn parses_void_and_auto_negotiates_plain_bragi() {
        assert_eq!(
            parse_void_response(&[0xC9, 0, 82, 0, 1]).expect("void ok"),
            (BatteryLevel::Percent(82), PowerState::Discharging)
        );
        assert_eq!(
            parse_void_response(&[0xC9, 0, 0x80 | 60, 0, 4]).expect("void charging"),
            (BatteryLevel::Percent(60), PowerState::Charging)
        );
        assert_eq!(
            parse_void_response(&[0xC9, 0, 0, 0, 0])
                .expect("void off")
                .1,
            PowerState::Sleeping
        );

        let mut tx = MockBragiTransport {
            pending_reply: None,
            plain_reply: vec![0x00, 0x02, 0x00, 0x20, 0x03, 0x00, 0x00],
        };
        let mut client = BragiClient::new(false);
        assert_eq!(
            client
                .get_property(&mut tx, 0x08, PROP_BATTERY_LEVEL)
                .expect("ok"),
            Some(800)
        );
        assert_eq!(client.framing, BragiFraming::Plain);
    }
}
