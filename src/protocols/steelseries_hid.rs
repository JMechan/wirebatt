//! SteelSeries wireless headsets (Arctis/Nova/GameBuds) and mice (Aerox/Prime/Rival) HID protocol.

use std::time::{Duration, Instant};

use crate::core::model::{BatteryLevel, DeviceError, PowerState};
use crate::protocols::hid_vendor::{HidTransport, DEFAULT_HID_TIMEOUT_MS};

/// SteelSeries USB Vendor ID.
pub const STEELSERIES_VID: u16 = 0x1038;

/// Sub-protocol variants across SteelSeries wireless headsets and mice.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SteelSeriesProtocol {
    Arctis1,
    Arctis7,
    Arctis9,
    ArctisProWireless,
    NovaProWireless,
    Arctis7Plus,
    Nova5,
    Nova7 { discrete: bool },
    GameBuds,
    AeroxSteps { wired: bool },
    AeroxPercent { wired: bool },
    Rival,
    RivalPro,
}

/// Parsed battery level and power state from a SteelSeries device.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SteelSeriesReading {
    pub level: BatteryLevel,
    pub state: PowerState,
}

fn map_to_percent(raw: u8, min: u8, max: u8) -> u8 {
    if max <= min || raw <= min {
        return 0;
    }
    if raw >= max {
        return 100;
    }
    (((raw - min) as u16 * 100 + ((max - min) as u16 / 2)) / (max - min) as u16).min(100) as u8
}

/// Parses an Arctis 1 / 1 Xbox / 7X reply (`06 12`).
pub fn parse_arctis1(r: &[u8]) -> Result<SteelSeriesReading, DeviceError> {
    if r.len() < 4 {
        return Err(DeviceError::InvalidResponse("arctis1 short frame".into()));
    }
    if r[2] == 0x01 {
        return Ok(SteelSeriesReading {
            level: BatteryLevel::Percent(0),
            state: PowerState::Sleeping,
        });
    }
    Ok(SteelSeriesReading {
        level: BatteryLevel::from_percent_clamped(r[3]),
        state: PowerState::Discharging,
    })
}

/// Parses an Arctis 7 / Pro 2019 reply (`06 18`).
pub fn parse_arctis7(r: &[u8]) -> Result<SteelSeriesReading, DeviceError> {
    if r.len() < 3 {
        return Err(DeviceError::InvalidResponse("arctis7 short frame".into()));
    }
    if r[2] == 0 {
        return Ok(SteelSeriesReading {
            level: BatteryLevel::Percent(0),
            state: PowerState::Sleeping,
        });
    }
    Ok(SteelSeriesReading {
        level: BatteryLevel::from_percent_clamped(r[2]),
        state: PowerState::Discharging,
    })
}

/// Parses an Arctis 9 reply (`00 20`).
pub fn parse_arctis9(r: &[u8]) -> Result<SteelSeriesReading, DeviceError> {
    if r.len() < 5 {
        return Err(DeviceError::InvalidResponse("arctis9 short frame".into()));
    }
    Ok(SteelSeriesReading {
        level: BatteryLevel::Percent(map_to_percent(r[3], 0x64, 0x9A)),
        state: if r[4] == 0x01 {
            PowerState::Charging
        } else {
            PowerState::Discharging
        },
    })
}

/// Parses an Arctis Nova Pro Wireless reply (`06 B0`).
pub fn parse_nova_pro_wireless(r: &[u8]) -> Result<SteelSeriesReading, DeviceError> {
    if r.len() < 16 {
        return Err(DeviceError::InvalidResponse("nova pro short frame".into()));
    }
    if r[15] == 0x01 {
        return Ok(SteelSeriesReading {
            level: BatteryLevel::Percent(0),
            state: PowerState::Sleeping,
        });
    }
    Ok(SteelSeriesReading {
        level: BatteryLevel::Percent(map_to_percent(r[6], 0, 8)),
        state: if r[15] == 0x02 {
            PowerState::Charging
        } else {
            PowerState::Discharging
        },
    })
}

/// Parses an Arctis 7+ reply (`00 B0`).
pub fn parse_arctis7_plus(r: &[u8]) -> Result<SteelSeriesReading, DeviceError> {
    if r.len() < 4 {
        return Err(DeviceError::InvalidResponse("arctis7+ short frame".into()));
    }
    if r[1] == 0x01 {
        return Ok(SteelSeriesReading {
            level: BatteryLevel::Percent(0),
            state: PowerState::Sleeping,
        });
    }
    Ok(SteelSeriesReading {
        level: BatteryLevel::Percent(map_to_percent(r[2], 0, 4)),
        state: if r[3] == 0x01 {
            PowerState::Charging
        } else {
            PowerState::Discharging
        },
    })
}

/// Parses an Arctis Nova 5 / 5X / 3P reply (`00 B0`).
pub fn parse_nova5(r: &[u8]) -> Result<SteelSeriesReading, DeviceError> {
    if r.len() < 5 {
        return Err(DeviceError::InvalidResponse("nova5 short frame".into()));
    }
    if r[1] == 0x02 {
        return Ok(SteelSeriesReading {
            level: BatteryLevel::Percent(0),
            state: PowerState::Sleeping,
        });
    }
    Ok(SteelSeriesReading {
        level: BatteryLevel::from_percent_clamped(r[3]),
        state: if r[4] == 0x01 {
            PowerState::Charging
        } else {
            PowerState::Discharging
        },
    })
}

/// Parses an Arctis Nova 7 / 7X / 7P reply (`00 B0`).
pub fn parse_nova7(r: &[u8], discrete: bool) -> Result<SteelSeriesReading, DeviceError> {
    if r.len() < 4 {
        return Err(DeviceError::InvalidResponse("nova7 short frame".into()));
    }
    if r[3] == 0x00 {
        return Ok(SteelSeriesReading {
            level: BatteryLevel::Percent(0),
            state: PowerState::Sleeping,
        });
    }
    let pct = if discrete {
        map_to_percent(r[2], 0, 4)
    } else {
        r[2].min(100)
    };
    let state = if r[3] == 0x01 || r[3] == 0x02 {
        PowerState::Charging
    } else {
        PowerState::Discharging
    };
    Ok(SteelSeriesReading {
        level: BatteryLevel::Percent(pct),
        state,
    })
}

/// Parses Arctis GameBuds / GameBuds X (`00 B0`): reports the lowest active bud outside the case.
pub fn parse_gamebuds(r: &[u8]) -> Result<SteelSeriesReading, DeviceError> {
    if r.len() < 7 {
        return Err(DeviceError::InvalidResponse("gamebuds short frame".into()));
    }
    let left = (r[3] == 0x03).then_some(r[5].min(100));
    let right = (r[4] == 0x03).then_some(r[6].min(100));
    let level = match (left, right) {
        (Some(l), Some(rt)) => l.min(rt),
        (Some(l), None) => l,
        (None, Some(rt)) => rt,
        (None, None) => {
            return Ok(SteelSeriesReading {
                level: BatteryLevel::Percent(0),
                state: PowerState::Sleeping,
            });
        }
    };
    Ok(SteelSeriesReading {
        level: BatteryLevel::Percent(level),
        state: PowerState::Discharging,
    })
}

/// Parses Aerox / Prime step-encoded reply (`[1] = (level/5 + 1) | charging<<7`).
pub fn parse_aerox_steps(r: &[u8]) -> Result<SteelSeriesReading, DeviceError> {
    if r.len() < 2 {
        return Err(DeviceError::InvalidResponse("aerox short frame".into()));
    }
    let raw = r[1] & 0x7F;
    if raw == 0 {
        return Ok(SteelSeriesReading {
            level: BatteryLevel::Percent(0),
            state: PowerState::Sleeping,
        });
    }
    if raw > 21 {
        return Err(DeviceError::InvalidResponse(format!(
            "aerox step out of range: {raw}"
        )));
    }
    let pct = (raw - 1) * 5;
    let charging = (r[1] & 0x80) != 0;
    Ok(SteelSeriesReading {
        level: BatteryLevel::Percent(pct),
        state: if charging && pct >= 100 {
            PowerState::Full
        } else if charging {
            PowerState::Charging
        } else {
            PowerState::Discharging
        },
    })
}

/// Parses Aerox 3 Gen 2 percent-encoded reply (`[1]` status `0/1/2`, `[2]` percent or `0xFF`).
pub fn parse_aerox_percent(r: &[u8], wired: bool) -> Result<SteelSeriesReading, DeviceError> {
    if r.len() < 3 || r[1] > 0x02 {
        return Err(DeviceError::InvalidResponse(
            "aerox gen2 invalid frame".into(),
        ));
    }
    if !wired && r[1] == 0x00 && r[2] == 0x00 {
        return Ok(SteelSeriesReading {
            level: BatteryLevel::Percent(0),
            state: PowerState::Sleeping,
        });
    }
    let level = if r[2] <= 100 {
        BatteryLevel::Percent(r[2])
    } else {
        BatteryLevel::Unknown
    };
    let state = match r[1] {
        0x02 => PowerState::Full,
        0x01 => PowerState::Charging,
        _ => PowerState::Discharging,
    };
    Ok(SteelSeriesReading { level, state })
}

/// Parses Rival 3 / Rival 650 reply (`00 AA 01`).
pub fn parse_rival(r: &[u8]) -> Result<SteelSeriesReading, DeviceError> {
    if r.len() < 3 {
        return Err(DeviceError::InvalidResponse("rival short frame".into()));
    }
    let pct = r[0].min(100);
    let charging = r[2] != 0;
    Ok(SteelSeriesReading {
        level: BatteryLevel::Percent(pct),
        state: if charging && pct >= 100 {
            PowerState::Full
        } else if charging {
            PowerState::Charging
        } else {
            PowerState::Discharging
        },
    })
}

/// Parses Rival Pro UWB reply (`92 00 <pct> ...`).
pub fn parse_rival_pro(r: &[u8]) -> Result<SteelSeriesReading, DeviceError> {
    if r.len() < 3 || r[0] != 0x92 || r[1] != 0x00 || r[2] > 100 {
        return Err(DeviceError::InvalidResponse(
            "rival pro invalid frame".into(),
        ));
    }
    Ok(SteelSeriesReading {
        level: BatteryLevel::Percent(r[2]),
        state: PowerState::Discharging,
    })
}

fn write_read<T: HidTransport + ?Sized>(
    transport: &mut T,
    req: &[u8],
    buf: &mut [u8],
    timeout_ms: i32,
) -> Result<usize, DeviceError> {
    transport.flush_input();
    transport.write_and_read(req, buf, timeout_ms)
}

fn query_echo<T: HidTransport + ?Sized>(
    transport: &mut T,
    cmd: u8,
    min_len: usize,
    buf: &mut [u8],
) -> Result<Option<usize>, DeviceError> {
    transport.flush_input();
    transport.write_only(&[0x00, cmd])?;
    let deadline = Instant::now() + Duration::from_millis(500);
    loop {
        let now = Instant::now();
        if now >= deadline {
            return Err(DeviceError::Timeout);
        }
        let wait_ms = deadline.duration_since(now).as_millis().min(100) as i32;
        match transport.read_next(buf, wait_ms) {
            Ok(n) if n >= 2 && buf[0] == 0x40 && buf[1] == 0xFF => return Ok(None),
            Ok(n) if n >= min_len && buf[0] == cmd => return Ok(Some(n)),
            Ok(_) => {}
            Err(DeviceError::Timeout) => return Err(DeviceError::Timeout),
            Err(err) => return Err(err),
        }
    }
}

/// Queries battery level and power state according to `protocol`.
pub fn query_battery<T: HidTransport + ?Sized>(
    transport: &mut T,
    protocol: SteelSeriesProtocol,
) -> Result<SteelSeriesReading, DeviceError> {
    let mut buf = [0u8; 64];
    match protocol {
        SteelSeriesProtocol::Arctis1 => {
            let n = write_read(transport, &[0x06, 0x12], &mut buf, DEFAULT_HID_TIMEOUT_MS)?;
            parse_arctis1(&buf[..n])
        }
        SteelSeriesProtocol::Arctis7 => {
            let n = write_read(transport, &[0x06, 0x18], &mut buf, DEFAULT_HID_TIMEOUT_MS)?;
            parse_arctis7(&buf[..n])
        }
        SteelSeriesProtocol::Arctis9 => {
            let n = write_read(transport, &[0x00, 0x20], &mut buf, DEFAULT_HID_TIMEOUT_MS)?;
            parse_arctis9(&buf[..n])
        }
        SteelSeriesProtocol::ArctisProWireless => {
            let n = write_read(
                transport,
                &[0x00, 0x41, 0xAA],
                &mut buf,
                DEFAULT_HID_TIMEOUT_MS,
            )?;
            if n == 0 {
                return Err(DeviceError::InvalidResponse("arctis pro empty".into()));
            }
            if buf[0] == 0x02 {
                return Ok(SteelSeriesReading {
                    level: BatteryLevel::Percent(0),
                    state: PowerState::Sleeping,
                });
            }
            let n2 = write_read(
                transport,
                &[0x00, 0x40, 0xAA],
                &mut buf,
                DEFAULT_HID_TIMEOUT_MS,
            )?;
            if n2 == 0 || buf[0] > 4 {
                return Err(DeviceError::InvalidResponse("arctis pro level".into()));
            }
            Ok(SteelSeriesReading {
                level: BatteryLevel::Percent(map_to_percent(buf[0], 0, 4)),
                state: PowerState::Discharging,
            })
        }
        SteelSeriesProtocol::NovaProWireless => {
            let n = write_read(transport, &[0x06, 0xB0], &mut buf, DEFAULT_HID_TIMEOUT_MS)?;
            parse_nova_pro_wireless(&buf[..n])
        }
        SteelSeriesProtocol::Arctis7Plus => {
            let n = write_read(transport, &[0x00, 0xB0], &mut buf, DEFAULT_HID_TIMEOUT_MS)?;
            parse_arctis7_plus(&buf[..n])
        }
        SteelSeriesProtocol::Nova5 => {
            let n = write_read(transport, &[0x00, 0xB0], &mut buf, DEFAULT_HID_TIMEOUT_MS)?;
            parse_nova5(&buf[..n])
        }
        SteelSeriesProtocol::Nova7 { discrete } => {
            let n = write_read(transport, &[0x00, 0xB0], &mut buf, DEFAULT_HID_TIMEOUT_MS)?;
            parse_nova7(&buf[..n], discrete)
        }
        SteelSeriesProtocol::GameBuds => {
            let n = write_read(transport, &[0x00, 0xB0], &mut buf, DEFAULT_HID_TIMEOUT_MS)?;
            parse_gamebuds(&buf[..n])
        }
        SteelSeriesProtocol::AeroxSteps { wired } => {
            let cmd = if wired { 0x92 } else { 0xD2 };
            match query_echo(transport, cmd, 2, &mut buf)? {
                Some(n) => parse_aerox_steps(&buf[..n]),
                None => Ok(SteelSeriesReading {
                    level: BatteryLevel::Percent(0),
                    state: PowerState::Sleeping,
                }),
            }
        }
        SteelSeriesProtocol::AeroxPercent { wired } => {
            let cmd = if wired { 0x92 } else { 0xD2 };
            match query_echo(transport, cmd, 3, &mut buf)? {
                Some(n) => parse_aerox_percent(&buf[..n], wired),
                None => Ok(SteelSeriesReading {
                    level: BatteryLevel::Percent(0),
                    state: PowerState::Sleeping,
                }),
            }
        }
        SteelSeriesProtocol::Rival => {
            let n = write_read(
                transport,
                &[0x00, 0xAA, 0x01],
                &mut buf,
                DEFAULT_HID_TIMEOUT_MS,
            )?;
            parse_rival(&buf[..n])
        }
        SteelSeriesProtocol::RivalPro => {
            transport.flush_input();
            transport.write_only(&[0x00, 0x92])?;
            let n = transport.read_next(&mut buf, DEFAULT_HID_TIMEOUT_MS)?;
            parse_rival_pro(&buf[..n])
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_headset_battery_protocols() {
        assert_eq!(
            parse_arctis1(&[0x06, 0x12, 0x03, 72]).expect("arctis1"),
            SteelSeriesReading {
                level: BatteryLevel::Percent(72),
                state: PowerState::Discharging,
            }
        );
        assert_eq!(
            parse_arctis1(&[0x06, 0x12, 0x01, 0])
                .expect("arctis1 off")
                .state,
            PowerState::Sleeping
        );
        assert_eq!(
            parse_arctis7(&[0x06, 0x18, 65]).expect("arctis7").level,
            BatteryLevel::Percent(65)
        );
        assert_eq!(
            parse_arctis9(&[0, 0, 0, 0x7F, 0x01]).expect("arctis9"),
            SteelSeriesReading {
                level: BatteryLevel::Percent(50),
                state: PowerState::Charging,
            }
        );
        let mut nova_pro = [0u8; 16];
        nova_pro[6] = 6;
        nova_pro[15] = 0x02;
        assert_eq!(
            parse_nova_pro_wireless(&nova_pro).expect("nova pro"),
            SteelSeriesReading {
                level: BatteryLevel::Percent(75),
                state: PowerState::Charging,
            }
        );
        assert_eq!(
            parse_arctis7_plus(&[0, 0x03, 3, 0x01]).expect("7+"),
            SteelSeriesReading {
                level: BatteryLevel::Percent(75),
                state: PowerState::Charging,
            }
        );
        assert_eq!(
            parse_nova5(&[0, 0x03, 0, 88, 0x00]).expect("nova5").level,
            BatteryLevel::Percent(88)
        );
        assert_eq!(
            parse_nova7(&[0, 0, 3, 0x01], true).expect("nova7 discrete"),
            SteelSeriesReading {
                level: BatteryLevel::Percent(75),
                state: PowerState::Charging,
            }
        );
        assert_eq!(
            parse_gamebuds(&[0, 0, 0, 0x03, 0x03, 80, 62])
                .expect("gamebuds")
                .level,
            BatteryLevel::Percent(62)
        );
    }

    #[test]
    fn parses_mouse_battery_protocols() {
        assert_eq!(
            parse_aerox_steps(&[0xD2, 0x0A]).expect("aerox 45%"),
            SteelSeriesReading {
                level: BatteryLevel::Percent(45),
                state: PowerState::Discharging,
            }
        );
        assert_eq!(
            parse_aerox_steps(&[0x92, 0x8B]).expect("aerox charging 50%"),
            SteelSeriesReading {
                level: BatteryLevel::Percent(50),
                state: PowerState::Charging,
            }
        );
        assert_eq!(
            parse_aerox_steps(&[0xD2, 0x00])
                .expect("aerox sleeping")
                .state,
            PowerState::Sleeping
        );
        assert_eq!(
            parse_aerox_percent(&[0xD2, 0x01, 77], false).expect("aerox gen2"),
            SteelSeriesReading {
                level: BatteryLevel::Percent(77),
                state: PowerState::Charging,
            }
        );
        assert_eq!(
            parse_aerox_percent(&[0xD2, 0x00, 0x00], false)
                .expect("aerox gen2 off")
                .state,
            PowerState::Sleeping
        );
        assert_eq!(
            parse_rival(&[90, 0, 1]).expect("rival"),
            SteelSeriesReading {
                level: BatteryLevel::Percent(90),
                state: PowerState::Charging,
            }
        );
        assert_eq!(
            parse_rival_pro(&[0x92, 0x00, 84]).expect("rival pro").level,
            BatteryLevel::Percent(84)
        );
    }
}
