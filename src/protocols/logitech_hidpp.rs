//! Logitech HID++ 2.0 & 1.0 battery and device-info protocol (`VID 0x046D`).

use std::time::{Duration, Instant};

use crate::core::model::{BatteryLevel, BatteryTier, DeviceError, DeviceType, PowerState};
use crate::protocols::hid_vendor::HidTransport;

/// Logitech USB Vendor ID.
pub const LOGITECH_VID: u16 = 0x046D;
/// Short HID++ report ID (`7` bytes total).
pub const REPORT_ID_SHORT: u8 = 0x10;
/// Short HID++ packet length in bytes.
pub const SHORT_LEN: usize = 7;
/// Long HID++ report ID (`20` bytes total).
pub const REPORT_ID_LONG: u8 = 0x11;
/// Long HID++ packet length in bytes.
pub const LONG_LEN: usize = 20;
/// Software ID tag placed in the low nibble of byte 3 so replies don't collide with G HUB / Options+.
pub const SW_ID: u8 = 0x0A;

/// HID++ 2.0 feature IDs.
pub const FEAT_ROOT: u16 = 0x0000;
pub const FEAT_DEVICE_INFO: u16 = 0x0003;
pub const FEAT_DEVICE_NAME: u16 = 0x0005;
pub const FEAT_BATTERY_STATUS: u16 = 0x1000;
pub const FEAT_BATTERY_VOLTAGE: u16 = 0x1001;
pub const FEAT_UNIFIED_BATTERY: u16 = 0x1004;
pub const FEAT_ADC_MEASUREMENT: u16 = 0x1F20;

/// HID++ 1.0 register read sub-ID and battery registers.
pub const HIDPP10_SUB_GET_REG: u8 = 0x81;
pub const HIDPP10_REG_BATTERY_STATUS: u8 = 0x07;
pub const HIDPP10_REG_BATTERY_MILEAGE: u8 = 0x0D;
/// Error code returned when a HID++ 1.0 device receives a HID++ 2.0 request.
pub const ERR_INVALID_SUB_ID: u8 = 0x01;

/// Parsed battery state from a Logitech HID++ 2.0 or 1.0 device.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HidppReading {
    pub level: BatteryLevel,
    pub state: PowerState,
    pub voltage_mv: Option<u16>,
}

/// Reply classification for a single HID++ request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HidppReply {
    Ok(Vec<u8>),
    ProtocolError(u8),
    Timeout,
}

/// Builds a 7-byte short HID++ request.
pub fn build_short_request(dev_idx: u8, b2: u8, b3: u8, params: &[u8]) -> [u8; SHORT_LEN] {
    let mut msg = [0u8; SHORT_LEN];
    msg[0] = REPORT_ID_SHORT;
    msg[1] = dev_idx;
    msg[2] = b2;
    msg[3] = b3;
    let copy_len = params.len().min(SHORT_LEN - 4);
    msg[4..4 + copy_len].copy_from_slice(&params[..copy_len]);
    msg
}

/// Builds a 20-byte long HID++ request.
pub fn build_long_request(dev_idx: u8, b2: u8, b3: u8, params: &[u8]) -> [u8; LONG_LEN] {
    let mut msg = [0u8; LONG_LEN];
    msg[0] = REPORT_ID_LONG;
    msg[1] = dev_idx;
    msg[2] = b2;
    msg[3] = b3;
    let copy_len = params.len().min(LONG_LEN - 4);
    msg[4..4 + copy_len].copy_from_slice(&params[..copy_len]);
    msg
}

/// Matches an incoming HID++ frame against the pending request `(dev_idx, b2, b3)`.
pub fn classify_reply(frame: &[u8], dev_idx: u8, b2: u8, b3: u8) -> Option<HidppReply> {
    if frame.len() < SHORT_LEN {
        return None;
    }
    if (frame[0] != REPORT_ID_SHORT && frame[0] != REPORT_ID_LONG) || frame[1] != dev_idx {
        return None;
    }
    if frame[2] == b2 && frame[3] == b3 {
        return Some(HidppReply::Ok(frame[4..].to_vec()));
    }
    if (frame[2] == 0xFF || frame[2] == 0x8F) && frame[3] == b2 && frame[4] == b3 {
        return Some(HidppReply::ProtocolError(frame[5]));
    }
    None
}

/// Piecewise-linear interpolation along descending `(voltage_mv, percent)` discharge curves.
pub fn interpolate_voltage_mv(mv: u16, voltages: &[u16], percents: &[u8]) -> u8 {
    let n = voltages.len().min(percents.len());
    if n == 0 {
        return 0;
    }
    if mv >= voltages[0] {
        return percents[0].min(100);
    }
    if mv <= voltages[n - 1] {
        return percents[n - 1].min(100);
    }
    for i in 0..(n - 1) {
        let v_hi = voltages[i];
        let v_lo = voltages[i + 1];
        if mv <= v_hi && mv >= v_lo && v_hi > v_lo {
            let p_hi = percents[i] as i32;
            let p_lo = percents[i + 1] as i32;
            let span = (v_hi - v_lo) as i32;
            let offset = (mv - v_lo) as i32;
            let pct = p_lo + (p_hi - p_lo) * offset / span;
            return pct.clamp(0, 100) as u8;
        }
    }
    percents[n - 1].min(100)
}

/// Generic 13-point Li-ion discharge curve for Logitech mice and keyboards.
pub fn li_ion_voltage_to_percent(mv: u16) -> u8 {
    const V: [u16; 13] = [
        4186, 4067, 3989, 3922, 3859, 3811, 3778, 3751, 3717, 3671, 3646, 3579, 3500,
    ];
    const P: [u8; 13] = [100, 90, 80, 70, 60, 50, 40, 30, 20, 10, 5, 2, 0];
    interpolate_voltage_mv(mv, &V, &P)
}

/// Discharge curves for Logitech G-series wireless headsets (from HeadsetControl / G HUB models).
pub fn headset_voltage_to_percent(pid: u16, mv: u16) -> u8 {
    const G533_V: [u16; 6] = [4200, 3850, 3790, 3750, 3680, 3330];
    const G533_P: [u8; 6] = [100, 50, 30, 20, 5, 0];
    const G535_V: [u16; 6] = [4175, 3817, 3766, 3730, 3664, 3310];
    const G535_P: [u8; 6] = [100, 50, 30, 20, 5, 0];
    const G633_V: [u16; 8] = [4100, 3950, 3850, 3750, 3650, 3500, 3300, 3150];
    const G633_P: [u8; 8] = [100, 80, 60, 40, 20, 10, 5, 0];
    const G733_V: [u16; 21] = [
        4175, 4127, 4086, 4054, 4001, 3968, 3944, 3914, 3875, 3840, 3818, 3800, 3783, 3771, 3759,
        3744, 3725, 3695, 3675, 3630, 3341,
    ];
    const G733_P: [u8; 21] = [
        100, 95, 90, 85, 80, 75, 70, 65, 60, 55, 50, 45, 40, 35, 30, 25, 20, 15, 10, 5, 0,
    ];
    const GPRO_V: [u16; 6] = [4150, 3830, 3780, 3740, 3670, 3320];
    const GPRO_P: [u8; 6] = [100, 50, 30, 20, 5, 0];
    const PROX_V: [u16; 21] = [
        4102, 4046, 3993, 3950, 3915, 3877, 3838, 3809, 3789, 3772, 3758, 3747, 3736, 3722, 3707,
        3687, 3661, 3644, 3548, 3426, 3293,
    ];
    const PROX_P: [u8; 21] = [
        100, 95, 90, 85, 80, 75, 70, 65, 60, 55, 50, 45, 40, 35, 30, 25, 20, 15, 10, 5, 0,
    ];
    const DEF_V: [u16; 6] = [4100, 3850, 3780, 3730, 3650, 3300];
    const DEF_P: [u8; 6] = [100, 50, 30, 20, 5, 0];

    match pid {
        0x0A66 => interpolate_voltage_mv(mv, &G533_V, &G533_P),
        0x0AC4 => interpolate_voltage_mv(mv, &G535_V, &G535_P),
        0x0A5C | 0x0A89 | 0x0A5B | 0x0A87 | 0x0AFE => interpolate_voltage_mv(mv, &G633_V, &G633_P),
        0x0AB5 => interpolate_voltage_mv(mv, &G733_V, &G733_P),
        0x0AAA | 0x0ABA => interpolate_voltage_mv(mv, &PROX_V, &PROX_P),
        0x0AA7 | 0x0AFB => interpolate_voltage_mv(mv, &GPRO_V, &GPRO_P),
        _ => interpolate_voltage_mv(mv, &DEF_V, &DEF_P),
    }
}

/// Maps HID++ 2.0 `DEVICE_NAME` (feature `0x0005` fn 2) type codes to [`DeviceType`].
pub fn device_type_from_hidpp(raw: u8) -> DeviceType {
    match raw {
        0x00 | 0x02 => DeviceType::Keyboard,
        0x03..=0x05 => DeviceType::Mouse,
        0x08 => DeviceType::Headset,
        0x0B | 0x0C => DeviceType::Gamepad,
        _ => DeviceType::Other,
    }
}

/// Parses feature `0x1004` (`UNIFIED_BATTERY`, fn 1 `get_status`) response params.
pub fn parse_unified_battery(params: &[u8]) -> Option<HidppReading> {
    if params.len() < 3 {
        return None;
    }
    let soc = params[0];
    let level_bits = params[1];
    let status = params[2];

    let level = if (1..=100).contains(&soc) {
        BatteryLevel::Percent(soc)
    } else if level_bits & 0x08 != 0 {
        BatteryLevel::Tier(BatteryTier::Full)
    } else if level_bits & 0x04 != 0 {
        BatteryLevel::Tier(BatteryTier::Medium)
    } else if level_bits & 0x02 != 0 {
        BatteryLevel::Tier(BatteryTier::Low)
    } else if level_bits & 0x01 != 0 {
        BatteryLevel::Tier(BatteryTier::Empty)
    } else if soc == 0 && status == 3 {
        BatteryLevel::Percent(100)
    } else {
        BatteryLevel::Unknown
    };

    let state = match status {
        3 => PowerState::Full,
        1 | 2 => PowerState::Charging,
        _ => PowerState::Discharging,
    };

    Some(HidppReading {
        level,
        state,
        voltage_mv: None,
    })
}

/// Parses feature `0x1000` (`BATTERY_STATUS`, fn 0 `GetBatteryLevelStatus`) response params.
pub fn parse_battery_status(params: &[u8]) -> Option<HidppReading> {
    if params.len() < 3 {
        return None;
    }
    let raw_pct = params[0];
    let status = params[2];
    let state = match status {
        3 => PowerState::Full,
        1 | 2 | 4 => PowerState::Charging,
        _ => PowerState::Discharging,
    };
    let level = if raw_pct == 0 && status == 3 {
        BatteryLevel::Percent(100)
    } else if raw_pct <= 100 {
        BatteryLevel::Percent(raw_pct)
    } else {
        BatteryLevel::Unknown
    };
    Some(HidppReading {
        level,
        state,
        voltage_mv: None,
    })
}

/// Parses feature `0x1001` (`BATTERY_VOLTAGE`, fn 0 `GetBatteryInfo`) response params.
pub fn parse_battery_voltage(params: &[u8]) -> Option<HidppReading> {
    if params.len() < 3 {
        return None;
    }
    let mv = u16::from_be_bytes([params[0], params[1]]);
    let charging = (params[2] & 0x80) != 0;
    let level = if mv > 0 {
        BatteryLevel::Percent(li_ion_voltage_to_percent(mv))
    } else {
        BatteryLevel::Unknown
    };
    Some(HidppReading {
        level,
        state: if charging {
            PowerState::Charging
        } else {
            PowerState::Discharging
        },
        voltage_mv: (mv > 0).then_some(mv),
    })
}

/// Parses feature `0x1F20` (`ADC_MEASUREMENT`, fn 0) response params used by Logitech G headsets.
pub fn parse_adc_measurement(pid: u16, params: &[u8]) -> Option<HidppReading> {
    if params.len() < 3 {
        return None;
    }
    let mv = u16::from_be_bytes([params[0], params[1]]);
    let charging = params[2] == 0x03;
    let level = if mv > 0 {
        BatteryLevel::Percent(headset_voltage_to_percent(pid, mv))
    } else {
        BatteryLevel::Unknown
    };
    Some(HidppReading {
        level,
        state: if charging {
            PowerState::Charging
        } else {
            PowerState::Discharging
        },
        voltage_mv: (mv > 0).then_some(mv),
    })
}

/// Parses HID++ 1.0 register `0x0D` (percentage mileage) response params.
pub fn parse_hidpp10_reg0d(params: &[u8]) -> Option<HidppReading> {
    if params.len() < 3 || params[0] == 0 || params[0] > 100 {
        return None;
    }
    let charging = (0x21..=0x26).contains(&params[2]);
    Some(HidppReading {
        level: BatteryLevel::Percent(params[0]),
        state: if charging {
            PowerState::Charging
        } else {
            PowerState::Discharging
        },
        voltage_mv: None,
    })
}

/// Parses HID++ 1.0 register `0x07` (coarse level `1..=7`) response params.
pub fn parse_hidpp10_reg07(params: &[u8]) -> Option<HidppReading> {
    const TABLE: [u8; 8] = [0, 5, 10, 20, 35, 50, 75, 100];
    if params.len() < 2 || params[0] == 0 {
        return None;
    }
    let idx = (params[0] as usize).min(TABLE.len() - 1);
    let charging = (0x21..=0x26).contains(&params[1]);
    Some(HidppReading {
        level: BatteryLevel::Percent(TABLE[idx]),
        state: if charging {
            PowerState::Charging
        } else {
            PowerState::Discharging
        },
        voltage_mv: None,
    })
}

/// Shared HID++ channel bundling optional short (7B) and long (20B) vendor collections.
pub struct HidppChannel {
    short: Option<Box<dyn HidTransport>>,
    long: Option<Box<dyn HidTransport>>,
}

impl HidppChannel {
    /// Creates a [`HidppChannel`] from optional short and long HID transports.
    pub fn new(short: Option<Box<dyn HidTransport>>, long: Option<Box<dyn HidTransport>>) -> Self {
        Self { short, long }
    }

    /// Sends a single HID++ request and waits up to `timeout_ms` for a matching reply.
    pub fn request(
        &mut self,
        dev_idx: u8,
        b2: u8,
        b3: u8,
        params: &[u8],
        force_short: bool,
        timeout_ms: u64,
    ) -> Result<HidppReply, DeviceError> {
        let use_long = self.long.is_some() && !force_short;
        if !use_long && self.short.is_none() {
            return Err(DeviceError::Unsupported(
                "no suitable HID++ transport".to_owned(),
            ));
        }

        if let Some(s) = self.short.as_mut() {
            s.flush_input();
        }
        if let Some(l) = self.long.as_mut() {
            l.flush_input();
        }

        if use_long {
            let msg = build_long_request(dev_idx, b2, b3, params);
            if let Some(l) = self.long.as_mut() {
                l.write_only(&msg)?;
            }
        } else {
            let msg = build_short_request(dev_idx, b2, b3, params);
            if let Some(s) = self.short.as_mut() {
                s.write_only(&msg)?;
            }
        }

        let deadline = Instant::now() + Duration::from_millis(timeout_ms);
        let mut buf = [0u8; 64];
        loop {
            let now = Instant::now();
            if now >= deadline {
                return Ok(HidppReply::Timeout);
            }
            let wait_ms = deadline.duration_since(now).as_millis().min(15) as i32;
            let mut got_any = false;

            for transport in [self.long.as_mut(), self.short.as_mut()]
                .into_iter()
                .flatten()
            {
                match transport.read_next(&mut buf, wait_ms) {
                    Ok(n) if n >= SHORT_LEN => {
                        got_any = true;
                        if let Some(reply) = classify_reply(&buf[..n], dev_idx, b2, b3) {
                            return Ok(reply);
                        }
                    }
                    Ok(_) | Err(DeviceError::Timeout) => {}
                    Err(err @ (DeviceError::Io(_) | DeviceError::Disconnected)) => {
                        return Err(err);
                    }
                    Err(_) => {}
                }
            }

            if !got_any && wait_ms == 0 {
                return Ok(HidppReply::Timeout);
            }
        }
    }

    /// Calls a HID++ 2.0 feature function using [`SW_ID`].
    pub fn call_feature(
        &mut self,
        dev_idx: u8,
        feature_idx: u8,
        func: u8,
        params: &[u8],
        timeout_ms: u64,
    ) -> Result<Option<Vec<u8>>, DeviceError> {
        let b3 = (func << 4) | SW_ID;
        match self.request(dev_idx, feature_idx, b3, params, false, timeout_ms)? {
            HidppReply::Ok(data) => Ok(Some(data)),
            HidppReply::ProtocolError(_) | HidppReply::Timeout => Ok(None),
        }
    }

    /// Sends a HID++ 2.0 ping (`root` feature, fn 1) and returns `Ok(Some(proto_major))` if HID++ 2.0+.
    pub fn ping(
        &mut self,
        dev_idx: u8,
        timeout_ms: u64,
    ) -> Result<Result<u8, HidppReply>, DeviceError> {
        let reply = self.request(
            dev_idx,
            0x00,
            0x10 | SW_ID,
            &[0x00, 0x00, 0x5A],
            false,
            timeout_ms,
        )?;
        match reply {
            HidppReply::Ok(data) if data.len() >= 3 => Ok(Ok(data[0])),
            other => Ok(Err(other)),
        }
    }

    /// Resolves the runtime index of a HID++ 2.0 feature ID via root feature `0x0000`.
    pub fn feature_index(&mut self, dev_idx: u8, feature_id: u16) -> Result<u8, DeviceError> {
        let [hi, lo] = feature_id.to_be_bytes();
        let data = self.call_feature(dev_idx, 0x00, 0, &[hi, lo], 400)?;
        Ok(data.and_then(|d| d.first().copied()).unwrap_or(0))
    }

    /// Reads the friendly device name and [`DeviceType`] from feature `0x0005` (`DEVICE_NAME`).
    pub fn read_name_and_type(
        &mut self,
        dev_idx: u8,
    ) -> Result<(Option<String>, Option<DeviceType>), DeviceError> {
        let f = self.feature_index(dev_idx, FEAT_DEVICE_NAME)?;
        if f == 0 {
            return Ok((None, None));
        }

        let name = if let Some(len_buf) = self.call_feature(dev_idx, f, 0, &[], 400)? {
            let target_len = len_buf.first().copied().unwrap_or(0) as usize;
            let mut bytes = Vec::with_capacity(target_len);
            while bytes.len() < target_len {
                let Some(chunk) = self.call_feature(dev_idx, f, 1, &[bytes.len() as u8], 400)?
                else {
                    break;
                };
                let before = bytes.len();
                for b in chunk {
                    if bytes.len() >= target_len || b == 0 {
                        break;
                    }
                    bytes.push(b);
                }
                if bytes.len() == before {
                    break;
                }
            }
            if bytes.is_empty() {
                None
            } else {
                let raw = String::from_utf8_lossy(&bytes).trim().to_owned();
                if raw.is_empty() {
                    None
                } else if raw.starts_with("Logitech")
                    || raw.starts_with("G ")
                    || raw.starts_with("MX")
                {
                    Some(raw)
                } else {
                    Some(format!("Logitech {raw}"))
                }
            }
        } else {
            None
        };

        let kind = self
            .call_feature(dev_idx, f, 2, &[], 400)?
            .and_then(|d| d.first().copied())
            .map(device_type_from_hidpp);

        Ok((name, kind))
    }

    /// Reads the 4-byte stable unit ID from feature `0x0003` (`DEVICE_INFORMATION`).
    pub fn read_unit_id(&mut self, dev_idx: u8) -> Result<Option<String>, DeviceError> {
        let f = self.feature_index(dev_idx, FEAT_DEVICE_INFO)?;
        if f == 0 {
            return Ok(None);
        }
        let Some(p) = self.call_feature(dev_idx, f, 0, &[], 400)? else {
            return Ok(None);
        };
        if p.len() < 5 || (p[1] == 0 && p[2] == 0 && p[3] == 0 && p[4] == 0) {
            return Ok(None);
        }
        Ok(Some(format!(
            "{:02x}{:02x}{:02x}{:02x}",
            p[1], p[2], p[3], p[4]
        )))
    }

    /// Queries battery via HID++ 2.0 using a cached `(feature_id, feature_index)` when available.
    pub fn read_battery_20(
        &mut self,
        dev_idx: u8,
        pid: u16,
        cached_feature: &mut Option<(u16, u8)>,
    ) -> Result<Option<HidppReading>, DeviceError> {
        if let Some((feat_id, feat_idx)) = *cached_feature {
            if let Some(reading) = self.read_battery_feature(dev_idx, pid, feat_id, feat_idx)? {
                return Ok(Some(reading));
            }
            *cached_feature = None;
        }

        for feat_id in [
            FEAT_UNIFIED_BATTERY,
            FEAT_BATTERY_STATUS,
            FEAT_BATTERY_VOLTAGE,
            FEAT_ADC_MEASUREMENT,
        ] {
            let feat_idx = self.feature_index(dev_idx, feat_id)?;
            if feat_idx == 0 {
                continue;
            }
            if let Some(reading) = self.read_battery_feature(dev_idx, pid, feat_id, feat_idx)? {
                *cached_feature = Some((feat_id, feat_idx));
                return Ok(Some(reading));
            }
        }
        Ok(None)
    }

    fn read_battery_feature(
        &mut self,
        dev_idx: u8,
        pid: u16,
        feat_id: u16,
        feat_idx: u8,
    ) -> Result<Option<HidppReading>, DeviceError> {
        let reading = match feat_id {
            FEAT_UNIFIED_BATTERY => self
                .call_feature(dev_idx, feat_idx, 1, &[], 500)?
                .and_then(|p| parse_unified_battery(&p)),
            FEAT_BATTERY_STATUS => self
                .call_feature(dev_idx, feat_idx, 0, &[], 500)?
                .and_then(|p| parse_battery_status(&p)),
            FEAT_BATTERY_VOLTAGE => self
                .call_feature(dev_idx, feat_idx, 0, &[], 500)?
                .and_then(|p| parse_battery_voltage(&p)),
            FEAT_ADC_MEASUREMENT => self
                .call_feature(dev_idx, feat_idx, 0, &[], 500)?
                .and_then(|p| parse_adc_measurement(pid, &p)),
            _ => None,
        };
        Ok(reading)
    }

    /// Queries battery via HID++ 1.0 registers (`0x0D` mileage, fallback `0x07` coarse status).
    pub fn read_battery_10(&mut self, dev_idx: u8) -> Result<Option<HidppReading>, DeviceError> {
        if let HidppReply::Ok(p) = self.request(
            dev_idx,
            HIDPP10_SUB_GET_REG,
            HIDPP10_REG_BATTERY_MILEAGE,
            &[],
            true,
            400,
        )? {
            if let Some(reading) = parse_hidpp10_reg0d(&p) {
                return Ok(Some(reading));
            }
        }

        if let HidppReply::Ok(p) = self.request(
            dev_idx,
            HIDPP10_SUB_GET_REG,
            HIDPP10_REG_BATTERY_STATUS,
            &[],
            true,
            400,
        )? {
            if let Some(reading) = parse_hidpp10_reg07(&p) {
                return Ok(Some(reading));
            }
        }

        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;

    use super::*;

    struct ScriptedHidppTransport {
        replies: VecDeque<Vec<u8>>,
        writes: Vec<Vec<u8>>,
    }

    impl HidTransport for ScriptedHidppTransport {
        fn write_and_read(
            &mut self,
            _request: &[u8],
            _response: &mut [u8],
            _timeout_ms: i32,
        ) -> Result<usize, DeviceError> {
            Err(DeviceError::Unsupported("use write_only".to_owned()))
        }

        fn write_only(&mut self, request: &[u8]) -> Result<(), DeviceError> {
            self.writes.push(request.to_vec());
            Ok(())
        }

        fn read_next(
            &mut self,
            response: &mut [u8],
            _timeout_ms: i32,
        ) -> Result<usize, DeviceError> {
            match self.replies.pop_front() {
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
    fn builds_requests_and_classifies_replies_and_errors() {
        let s = build_short_request(0x01, 0x00, 0x1A, &[0x00, 0x00, 0x5A]);
        assert_eq!(s, [0x10, 0x01, 0x00, 0x1A, 0x00, 0x00, 0x5A]);

        let l = build_long_request(0xFF, 0x05, 0x1A, &[0x10, 0x04]);
        assert_eq!(l.len(), LONG_LEN);
        assert_eq!(&l[..6], &[0x11, 0xFF, 0x05, 0x1A, 0x10, 0x04]);

        assert_eq!(
            classify_reply(&[0x11, 0x01, 0x05, 0x1A, 78, 0, 0], 0x01, 0x05, 0x1A),
            Some(HidppReply::Ok(vec![78, 0, 0]))
        );
        assert_eq!(
            classify_reply(&[0x10, 0x01, 0x8F, 0x00, 0x1A, 0x01, 0], 0x01, 0x00, 0x1A),
            Some(HidppReply::ProtocolError(0x01))
        );
        // Unrelated slot ignored
        assert_eq!(
            classify_reply(&[0x10, 0x02, 0x05, 0x1A, 50, 0, 0], 0x01, 0x05, 0x1A),
            None
        );
    }

    #[test]
    fn parses_all_hidpp20_and_hidpp10_battery_formats() {
        // 0x1004 UNIFIED_BATTERY: exact SoC + coarse fallback + full
        assert_eq!(
            parse_unified_battery(&[64, 0x04, 0]),
            Some(HidppReading {
                level: BatteryLevel::Percent(64),
                state: PowerState::Discharging,
                voltage_mv: None,
            })
        );
        assert_eq!(
            parse_unified_battery(&[0, 0x02, 1]),
            Some(HidppReading {
                level: BatteryLevel::Tier(BatteryTier::Low),
                state: PowerState::Charging,
                voltage_mv: None,
            })
        );
        assert_eq!(
            parse_unified_battery(&[100, 0x08, 3]),
            Some(HidppReading {
                level: BatteryLevel::Percent(100),
                state: PowerState::Full,
                voltage_mv: None,
            })
        );

        // 0x1000 BATTERY_STATUS
        assert_eq!(
            parse_battery_status(&[0, 0, 3]),
            Some(HidppReading {
                level: BatteryLevel::Percent(100),
                state: PowerState::Full,
                voltage_mv: None,
            })
        );
        assert_eq!(
            parse_battery_status(&[42, 0, 1]),
            Some(HidppReading {
                level: BatteryLevel::Percent(42),
                state: PowerState::Charging,
                voltage_mv: None,
            })
        );

        // 0x1001 BATTERY_VOLTAGE (3922 mV == 70%)
        assert_eq!(
            parse_battery_voltage(&[0x0F, 0x52, 0x80]),
            Some(HidppReading {
                level: BatteryLevel::Percent(70),
                state: PowerState::Charging,
                voltage_mv: Some(3922),
            })
        );

        // 0x1F20 ADC_MEASUREMENT (G733 0x0AB5 at 3800 mV == 45%)
        assert_eq!(
            parse_adc_measurement(0x0AB5, &[0x0E, 0xD8, 0x03]),
            Some(HidppReading {
                level: BatteryLevel::Percent(45),
                state: PowerState::Charging,
                voltage_mv: Some(3800),
            })
        );

        // HID++ 1.0 registers
        assert_eq!(
            parse_hidpp10_reg0d(&[55, 0, 0x22]),
            Some(HidppReading {
                level: BatteryLevel::Percent(55),
                state: PowerState::Charging,
                voltage_mv: None,
            })
        );
        assert_eq!(
            parse_hidpp10_reg07(&[5, 0x00]),
            Some(HidppReading {
                level: BatteryLevel::Percent(50),
                state: PowerState::Discharging,
                voltage_mv: None,
            })
        );
        assert_eq!(device_type_from_hidpp(0x03), DeviceType::Mouse);
        assert_eq!(device_type_from_hidpp(0x00), DeviceType::Keyboard);
        assert_eq!(device_type_from_hidpp(0x08), DeviceType::Headset);
        assert_eq!(device_type_from_hidpp(0x0B), DeviceType::Gamepad);
    }

    #[test]
    fn channel_executes_hidpp20_and_hidpp10_sequences() {
        let mut long_tx = ScriptedHidppTransport {
            replies: VecDeque::from(vec![
                // ping response (HID++ 4.2)
                vec![0x11, 0x01, 0x00, 0x1A, 4, 2, 0x5A],
                // feature_index(0x1004) -> 0x06
                vec![0x11, 0x01, 0x00, 0x0A, 0x06, 0, 0],
                // unified battery get_status -> 88%, discharging
                vec![0x11, 0x01, 0x06, 0x1A, 88, 0x04, 0],
                // cached second poll skips root lookup
                vec![0x11, 0x01, 0x06, 0x1A, 87, 0x04, 0],
            ]),
            writes: Vec::new(),
        };
        let short_tx = ScriptedHidppTransport {
            replies: VecDeque::from(vec![
                // HID++ 1.0 reg 0x0D unsupported
                vec![0x10, 0x01, 0x8F, 0x81, 0x0D, 0x02, 0],
                // HID++ 1.0 reg 0x07 -> level 6 (75%)
                vec![0x10, 0x01, 0x81, 0x07, 6, 0x00, 0],
            ]),
            writes: Vec::new(),
        };
        long_tx.writes.clear();
        let mut ch = HidppChannel::new(Some(Box::new(short_tx)), Some(Box::new(long_tx)));
        assert_eq!(ch.ping(0x01, 50).expect("ping"), Ok(4));
        let mut cached = None;
        let r1 = ch
            .read_battery_20(0x01, 0xC547, &mut cached)
            .expect("battery 1")
            .expect("present");
        assert_eq!(r1.level, BatteryLevel::Percent(88));
        assert_eq!(cached, Some((FEAT_UNIFIED_BATTERY, 0x06)));

        let r2 = ch
            .read_battery_20(0x01, 0xC547, &mut cached)
            .expect("battery 2")
            .expect("present");
        assert_eq!(r2.level, BatteryLevel::Percent(87));

        let r10 = ch
            .read_battery_10(0x01)
            .expect("hidpp 1.0")
            .expect("present");
        assert_eq!(r10.level, BatteryLevel::Percent(75));
    }
}
