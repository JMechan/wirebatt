//! HyperX wireless headsets (Cloud series) and mice (Pulsefire Haste/Dart) HID battery protocols.

use std::thread;
use std::time::{Duration, Instant};

use crate::core::model::{BatteryLevel, DeviceError, PowerState};
use crate::protocols::hid_vendor::HidTransport;
use crate::protocols::logitech_hidpp::interpolate_voltage_mv;

/// HyperX HP USB Vendor ID.
pub const HYPERX_HP_VID: u16 = 0x03F0;
/// HyperX Kingston (legacy) USB Vendor ID.
pub const HYPERX_KINGSTON_VID: u16 = 0x0951;
/// Default feature-report polling delay for Cloud Stinger Core headsets.
pub const DEFAULT_STINGER_DELAY: Duration = Duration::from_millis(20);

/// Sub-protocol variants across HyperX wireless headsets and mice.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HyperXProtocol {
    Cloud3,
    Cloud3S,
    Cloud2Hp,
    CloudAlpha,
    CloudAlpha2OrHaste2,
    PulsefireHaste,
    PulsefireDart,
    CloudFlight,
    StingerCore,
}

/// Parsed battery level, power state, and optional voltage from a HyperX device.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HyperXReading {
    pub level: BatteryLevel,
    pub state: PowerState,
    pub voltage_mv: Option<u16>,
}

fn query_match<T: HidTransport + ?Sized>(
    transport: &mut T,
    req: &[u8],
    timeout_ms: u64,
    matches: impl Fn(&[u8]) -> bool,
) -> Result<Option<Vec<u8>>, DeviceError> {
    transport.flush_input();
    transport.write_only(req)?;
    let deadline = Instant::now() + Duration::from_millis(timeout_ms);
    let mut buf = [0u8; 65];
    loop {
        let now = Instant::now();
        if now >= deadline {
            return Ok(None);
        }
        let wait_ms = deadline.duration_since(now).as_millis().min(100) as i32;
        match transport.read_next(&mut buf, wait_ms) {
            Ok(n) if matches(&buf[..n]) => return Ok(Some(buf[..n].to_vec())),
            Ok(_) => {}
            Err(DeviceError::Timeout) => return Ok(None),
            Err(err) => return Err(err),
        }
    }
}

/// Converts a Cloud Flight battery voltage (mV) to charging flag or percentage.
pub fn parse_cloud_flight_voltage(mv: u16) -> HyperXReading {
    if mv > 0x100B {
        return HyperXReading {
            level: BatteryLevel::Unknown,
            state: PowerState::Charging,
            voltage_mv: Some(mv),
        };
    }
    let pct = if mv <= 3648 {
        (0.00125 * mv as f64).clamp(0.0, 100.0) as u8
    } else if mv > 3975 {
        100
    } else {
        let v = mv as f64;
        let calc = 0.000_000_025_475_05 * v.powi(4) - 0.000_390_029_9 * v.powi(3)
            + 2.238_321 * v * v
            - 5_706.256 * v
            + 5_452_299.0;
        calc.round().clamp(0.0, 100.0) as u8
    };
    HyperXReading {
        level: BatteryLevel::Percent(pct),
        state: PowerState::Discharging,
        voltage_mv: Some(mv),
    }
}

/// Parses a Cloud Stinger Core feature-report battery frame (`FF 12 05 ...`).
pub fn parse_stinger_core_battery(r: &[u8]) -> Option<HyperXReading> {
    const PCT: [u8; 11] = [100, 90, 80, 70, 60, 50, 40, 30, 20, 10, 0];
    const CHG_MV: [u16; 11] = [
        4130, 4090, 4050, 4000, 3967, 3946, 3930, 3916, 3871, 3831, 3400,
    ];
    const DIS_MV: [u16; 11] = [
        4121, 4042, 3954, 3905, 3838, 3785, 3763, 3738, 3700, 3651, 3517,
    ];

    if r.len() < 13 || r[0] != 0xFF || r[1] != 0x12 || r[2] != 0x05 {
        return None;
    }
    let code = r[9];
    if !matches!(code, 0x03 | 0x05 | 0x06) {
        return None;
    }
    let mv = u16::from_le_bytes([r[11], r[12]]);
    let (pct, state) = match code {
        0x06 => (100, PowerState::Full),
        0x05 => (
            interpolate_voltage_mv(mv, &CHG_MV, &PCT),
            PowerState::Charging,
        ),
        _ => (
            interpolate_voltage_mv(mv, &DIS_MV, &PCT),
            PowerState::Discharging,
        ),
    };
    Some(HyperXReading {
        level: BatteryLevel::Percent(pct),
        state,
        voltage_mv: (mv > 0).then_some(mv),
    })
}

/// Parses a Pulsefire Haste original (`0x51`) reply.
pub fn parse_pulsefire_haste(r: &[u8]) -> Option<HyperXReading> {
    if r.len() < 6 || r[0] != 0x51 {
        return None;
    }
    let level = if (1..=100).contains(&r[4]) {
        BatteryLevel::Percent(r[4])
    } else {
        BatteryLevel::Unknown
    };
    let state = match r[5] {
        0x02 => PowerState::Full,
        0x01 => PowerState::Charging,
        _ => PowerState::Discharging,
    };
    Some(HyperXReading {
        level,
        state,
        voltage_mv: None,
    })
}

/// Parses a Pulsefire Dart (`0x51`) heartbeat reply, returning `Sleeping` on non-level keepalives.
pub fn parse_pulsefire_dart(r: &[u8]) -> Option<HyperXReading> {
    if r.len() < 6 || r[0] != 0x51 {
        return None;
    }
    if r[1] != 0x00 || r[2] != 0x00 || r[3] != 0x03 || r[4] > 100 {
        return Some(HyperXReading {
            level: BatteryLevel::Percent(0),
            state: PowerState::Sleeping,
            voltage_mv: None,
        });
    }
    Some(HyperXReading {
        level: BatteryLevel::Percent(r[4]),
        state: if r[5] == 0x01 {
            PowerState::Charging
        } else {
            PowerState::Discharging
        },
        voltage_mv: None,
    })
}

/// Queries battery level and power state according to `protocol`.
pub fn query_battery<T: HidTransport + ?Sized>(
    transport: &mut T,
    protocol: HyperXProtocol,
    stinger_delay: Duration,
) -> Result<HyperXReading, DeviceError> {
    match protocol {
        HyperXProtocol::Cloud3 => {
            let Some(conn) = query_match(transport, &[0x66, 0x82], 800, |r| {
                r.len() >= 5 && r[0] == 0x66 && r[1] == 0x82
            })?
            else {
                return Err(DeviceError::Timeout);
            };
            if conn[2] == 0 {
                return Ok(HyperXReading {
                    level: BatteryLevel::Percent(0),
                    state: PowerState::Sleeping,
                    voltage_mv: None,
                });
            }
            let charging = query_match(transport, &[0x66, 0x8A], 800, |r| {
                r.len() >= 5 && r[0] == 0x66 && r[1] == 0x8A
            })?
            .is_some_and(|r| r[2] == 1);
            let Some(batt) = query_match(transport, &[0x66, 0x89], 800, |r| {
                r.len() >= 5 && r[0] == 0x66 && r[1] == 0x89
            })?
            else {
                return Err(DeviceError::Timeout);
            };
            let mv = u16::from_be_bytes([batt[2], batt[3]]);
            let level = if batt[4] <= 100 {
                BatteryLevel::Percent(batt[4])
            } else {
                BatteryLevel::Unknown
            };
            Ok(HyperXReading {
                level,
                state: if charging {
                    PowerState::Charging
                } else {
                    PowerState::Discharging
                },
                voltage_mv: (mv > 0).then_some(mv),
            })
        }
        HyperXProtocol::Cloud3S => {
            let q = |tx: &mut T, cmd: u8| {
                query_match(tx, &[0x0C, 0x02, 0x03, 0x01, 0x00, cmd], 800, |r| {
                    r.len() >= 7 && r[0] == 0x0C && r[5] == cmd && r[6] != 0xFF
                })
            };
            let Some(conn) = q(transport, 0x02)? else {
                return Err(DeviceError::Timeout);
            };
            if conn[6] != 2 {
                return Ok(HyperXReading {
                    level: BatteryLevel::Percent(0),
                    state: PowerState::Sleeping,
                    voltage_mv: None,
                });
            }
            let level = q(transport, 0x06)?
                .filter(|r| r[6] <= 100)
                .map_or(BatteryLevel::Unknown, |r| BatteryLevel::Percent(r[6]));
            let state = match q(transport, 0x48)?.map(|r| r[6]) {
                Some(2) => PowerState::Full,
                Some(1) => PowerState::Charging,
                _ => PowerState::Discharging,
            };
            Ok(HyperXReading {
                level,
                state,
                voltage_mv: None,
            })
        }
        HyperXProtocol::Cloud2Hp => {
            let q = |tx: &mut T, cmd: u8| {
                query_match(tx, &[0x06, 0xFF, 0xBB, cmd], 800, |r| {
                    r.len() >= 8 && r[0] == 0x06 && r[1] == 0xFF && r[2] == 0xBB && r[3] == cmd
                })
            };
            let Some(batt) = q(transport, 0x02)? else {
                return Err(DeviceError::Timeout);
            };
            if batt[7] > 100 {
                return Err(DeviceError::InvalidResponse("cloud2 invalid pct".into()));
            }
            let mv = u16::from_be_bytes([batt[5], batt[6]]);
            let charging = q(transport, 0x03)?.is_some_and(|r| r[4] == 1);
            Ok(HyperXReading {
                level: BatteryLevel::Percent(batt[7]),
                state: if charging {
                    PowerState::Charging
                } else {
                    PowerState::Discharging
                },
                voltage_mv: (mv > 0).then_some(mv),
            })
        }
        HyperXProtocol::CloudAlpha => {
            let q = |tx: &mut T, cmd: u8| {
                query_match(tx, &[0x21, 0xBB, cmd], 800, |r| {
                    r.len() >= 4 && r[0] == 0x21 && r[2] == cmd
                })
            };
            let Some(conn) = q(transport, 0x03)? else {
                return Err(DeviceError::Timeout);
            };
            if conn[3] == 0x01 {
                return Ok(HyperXReading {
                    level: BatteryLevel::Percent(0),
                    state: PowerState::Sleeping,
                    voltage_mv: None,
                });
            }
            let charging = q(transport, 0x0C)?.is_some_and(|r| r[3] == 0x01);
            let level = q(transport, 0x0B)?
                .filter(|r| r[3] <= 100)
                .map_or(BatteryLevel::Unknown, |r| BatteryLevel::Percent(r[3]));
            Ok(HyperXReading {
                level,
                state: if charging {
                    PowerState::Charging
                } else {
                    PowerState::Discharging
                },
                voltage_mv: None,
            })
        }
        HyperXProtocol::CloudAlpha2OrHaste2 => {
            let q = |tx: &mut T, cmd: u8, sub: u8| {
                query_match(tx, &[cmd, sub], 800, |r| {
                    r.len() >= 8 && r[0] == cmd.wrapping_add(1) && r[1] == sub
                })
            };
            let Some(conn) = q(transport, 0x52, 0x01)? else {
                return Err(DeviceError::Timeout);
            };
            if conn[2] == 0 {
                return Ok(HyperXReading {
                    level: BatteryLevel::Percent(0),
                    state: PowerState::Sleeping,
                    voltage_mv: None,
                });
            }
            let Some(batt) = q(transport, 0x50, 0x02)? else {
                return Err(DeviceError::Timeout);
            };
            let level = if batt[2] <= 100 {
                BatteryLevel::Percent(batt[2])
            } else {
                BatteryLevel::Unknown
            };
            let state = match batt[3] {
                0x02 => PowerState::Full,
                0x01 => PowerState::Charging,
                _ => PowerState::Discharging,
            };
            let mv = u16::from_le_bytes([batt[6], batt[7]]);
            Ok(HyperXReading {
                level,
                state,
                voltage_mv: (mv > 0).then_some(mv),
            })
        }
        HyperXProtocol::PulsefireHaste => {
            let Some(r) = query_match(transport, &[0x00, 0x51], 800, |r| {
                r.len() >= 6 && r[0] == 0x51
            })?
            else {
                return Err(DeviceError::Timeout);
            };
            parse_pulsefire_haste(&r).ok_or_else(|| DeviceError::InvalidResponse("haste".into()))
        }
        HyperXProtocol::PulsefireDart => {
            let Some(r) = query_match(transport, &[0x00, 0x51], 800, |r| {
                r.len() >= 6 && r[0] == 0x51
            })?
            else {
                return Err(DeviceError::Timeout);
            };
            parse_pulsefire_dart(&r).ok_or_else(|| DeviceError::InvalidResponse("dart".into()))
        }
        HyperXProtocol::CloudFlight => {
            let Some(r) = query_match(transport, &[0x21, 0xFF, 0x05], 800, |r| r.len() >= 5)?
            else {
                return Err(DeviceError::Timeout);
            };
            Ok(parse_cloud_flight_voltage(u16::from_be_bytes([r[3], r[4]])))
        }
        HyperXProtocol::StingerCore => {
            const CMD_CONN: [u8; 20] = [
                0xFF, 0x07, 0x00, 0xFD, 0x04, 0x00, 0x00, 0x02, 0x82, 0x03, 0x05, 0x29, 0x0F, 0x00,
                0x00, 0x03, 0x68, 0x10, 0x00, 0x00,
            ];
            const CMD_BATT: [u8; 12] = [
                0xFF, 0x07, 0x00, 0xFD, 0x04, 0x0C, 0xF1, 0x02, 0x01, 0x04, 0xF0, 0x0C,
            ];
            let mut buf = [0u8; 64];
            let conn = stinger_exchange(transport, &CMD_CONN, &mut buf, stinger_delay, |r| {
                !(r[1] == 0x01 && r[2] == 0x00) && !(r[1] == 0x12 && r[2] == 0x05)
            })?;
            if conn.len() < 13 || conn[11] != 0x01 {
                return Ok(HyperXReading {
                    level: BatteryLevel::Percent(0),
                    state: PowerState::Sleeping,
                    voltage_mv: None,
                });
            }
            let batt = stinger_exchange(transport, &CMD_BATT, &mut buf, stinger_delay, |r| {
                r[0] == 0xFF && r[1] == 0x12 && r[2] == 0x05
            })?;
            parse_stinger_core_battery(&batt)
                .ok_or_else(|| DeviceError::InvalidResponse("stinger core battery".into()))
        }
    }
}

fn stinger_exchange<T: HidTransport + ?Sized>(
    transport: &mut T,
    cmd: &[u8],
    buf: &mut [u8],
    delay: Duration,
    accept: impl Fn(&[u8]) -> bool,
) -> Result<Vec<u8>, DeviceError> {
    transport.send_feature_report(cmd)?;
    let mut last = Vec::new();
    for _ in 0..10 {
        if !delay.is_zero() {
            thread::sleep(delay);
        }
        buf[0] = 0xFF;
        let n = transport.get_feature_report(buf)?;
        if n >= 13 {
            last = buf[..n].to_vec();
            if accept(&last) {
                return Ok(last);
            }
        }
    }
    if last.len() >= 13 {
        Ok(last)
    } else {
        Err(DeviceError::Timeout)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;

    use super::*;

    struct ScriptedHyperX {
        replies: VecDeque<Vec<u8>>,
    }

    impl HidTransport for ScriptedHyperX {
        fn write_and_read(
            &mut self,
            _request: &[u8],
            _response: &mut [u8],
            _timeout_ms: i32,
        ) -> Result<usize, DeviceError> {
            Err(DeviceError::Unsupported("use write_only".into()))
        }

        fn write_only(&mut self, _request: &[u8]) -> Result<(), DeviceError> {
            Ok(())
        }

        fn read_next(
            &mut self,
            response: &mut [u8],
            _timeout_ms: i32,
        ) -> Result<usize, DeviceError> {
            let pkt = self.replies.pop_front().ok_or(DeviceError::Timeout)?;
            let n = pkt.len().min(response.len());
            response[..n].copy_from_slice(&pkt[..n]);
            Ok(n)
        }

        fn send_feature_report(&mut self, _data: &[u8]) -> Result<(), DeviceError> {
            Ok(())
        }

        fn get_feature_report(&mut self, buf: &mut [u8]) -> Result<usize, DeviceError> {
            let pkt = self.replies.pop_front().ok_or(DeviceError::Timeout)?;
            let n = pkt.len().min(buf.len());
            buf[..n].copy_from_slice(&pkt[..n]);
            Ok(n)
        }

        fn flush_input(&mut self) {}
    }

    #[test]
    fn parses_cloud_and_pulsefire_protocols() {
        let mut tx = ScriptedHyperX {
            replies: VecDeque::from(vec![
                vec![0x66, 0x82, 0x01, 0, 0],                 // connected
                vec![0x66, 0x8A, 0x01, 0, 0],                 // charging
                vec![0x66, 0x89, 0x0F, 0xA0, 74],             // 4000 mV, 74%
                vec![0x53, 0x01, 0x01, 0, 0, 0, 0, 0],        // haste2 online
                vec![0x51, 0x02, 61, 0x00, 0, 0, 0x3C, 0x0F], // 61%, 3900 mV
            ]),
        };
        let c3 = query_battery(&mut tx, HyperXProtocol::Cloud3, Duration::ZERO).expect("cloud3");
        assert_eq!(c3.level, BatteryLevel::Percent(74));
        assert_eq!(c3.state, PowerState::Charging);
        assert_eq!(c3.voltage_mv, Some(4000));

        let h2 = query_battery(&mut tx, HyperXProtocol::CloudAlpha2OrHaste2, Duration::ZERO)
            .expect("haste2");
        assert_eq!(h2.level, BatteryLevel::Percent(61));
        assert_eq!(h2.voltage_mv, Some(3900));

        assert_eq!(
            parse_pulsefire_dart(&[0x51, 0x00, 0x02, 0xEC, 0x05, 0x00])
                .expect("dart keepalive")
                .state,
            PowerState::Sleeping
        );
        assert_eq!(
            parse_pulsefire_dart(&[0x51, 0x00, 0x00, 0x03, 69, 0x00])
                .expect("dart ok")
                .level,
            BatteryLevel::Percent(69)
        );
        assert_eq!(
            parse_pulsefire_haste(&[0x51, 0, 0, 0, 88, 0x02])
                .expect("haste")
                .state,
            PowerState::Full
        );
        assert_eq!(
            parse_cloud_flight_voltage(0x1020).state,
            PowerState::Charging
        );
        assert_eq!(
            parse_stinger_core_battery(&[0xFF, 0x12, 0x05, 0, 0, 0, 0, 0, 0, 0x06, 0, 0x20, 0x10])
                .expect("stinger full")
                .state,
            PowerState::Full
        );
    }
}
