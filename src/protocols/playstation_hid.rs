//! Sony PlayStation DualShock 4, DualSense, and DualSense Edge passive HID battery parser (`VID 0x054C`).

use crate::core::model::{BatteryLevel, PowerState};

/// Sony Interactive Entertainment USB Vendor ID.
pub const SONY_VID: u16 = 0x054C;
pub const PID_DS4_V1: u16 = 0x05C4;
pub const PID_DS4_V2: u16 = 0x09CC;
pub const PID_DS4_ADAPTER: u16 = 0x0BA0;
pub const PID_DUALSENSE: u16 = 0x0CE6;
pub const PID_DUALSENSE_EDGE: u16 = 0x0DF2;

/// Standard HID Gamepad collection.
pub const GAMEPAD_USAGE_PAGE: u16 = 0x0001;
pub const GAMEPAD_USAGE: u16 = 0x0005;

/// Supported Sony PlayStation controller families.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlayStationModel {
    DualShock4,
    DualSense,
    DualSenseEdge,
}

impl PlayStationModel {
    /// Classifies a Sony USB/Bluetooth PID into a [`PlayStationModel`].
    pub fn from_pid(pid: u16) -> Option<Self> {
        match pid {
            PID_DS4_V1 | PID_DS4_V2 | PID_DS4_ADAPTER => Some(Self::DualShock4),
            PID_DUALSENSE => Some(Self::DualSense),
            PID_DUALSENSE_EDGE => Some(Self::DualSenseEdge),
            _ => None,
        }
    }

    /// Returns the default friendly name for this controller family.
    pub fn default_name(self) -> &'static str {
        match self {
            Self::DualShock4 => "DualShock 4",
            Self::DualSense => "DualSense",
            Self::DualSenseEdge => "DualSense Edge",
        }
    }
}

/// Parsed battery level and power state from a PlayStation input report.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlayStationReading {
    pub level: BatteryLevel,
    pub state: PowerState,
}

/// Passively parses battery state from a DualShock 4 or DualSense HID input report.
///
/// Never sends calibration feature reports over Bluetooth, so reduced `0x01` BT reports return `None`.
pub fn parse_input_report(
    model: PlayStationModel,
    pid: u16,
    is_bluetooth: bool,
    report: &[u8],
) -> Option<PlayStationReading> {
    if report.is_empty() {
        return None;
    }

    match model {
        PlayStationModel::DualShock4 => {
            let offset = match report[0] {
                0x01 if !is_bluetooth && report.len() > 30 => 30,
                0x11 if report.len() > 32 => 32,
                _ => return None,
            };
            let byte = report[offset];
            if pid == PID_DS4_ADAPTER && byte == 0 {
                return None;
            }
            let raw_level = byte & 0x0F;
            let cable = (byte & 0x10) != 0;

            // Real DS4 on USB always has the cable bit set; dongles spoofing DS4 leave the byte at 0.
            if !is_bluetooth && pid != PID_DS4_ADAPTER && !cable {
                return Some(PlayStationReading {
                    level: BatteryLevel::Unknown,
                    state: PowerState::Discharging,
                });
            }

            if cable {
                if raw_level >= 11 {
                    Some(PlayStationReading {
                        level: BatteryLevel::Percent(100),
                        state: PowerState::Full,
                    })
                } else {
                    Some(PlayStationReading {
                        level: BatteryLevel::Percent((raw_level * 10).min(100)),
                        state: PowerState::Charging,
                    })
                }
            } else {
                Some(PlayStationReading {
                    level: BatteryLevel::Percent((raw_level * 10 + 5).min(100)),
                    state: PowerState::Discharging,
                })
            }
        }
        PlayStationModel::DualSense | PlayStationModel::DualSenseEdge => {
            let offset = match report[0] {
                0x01 if !is_bluetooth && report.len() > 53 => 53,
                0x31 if report.len() > 54 => 54,
                _ => return None,
            };
            let byte = report[offset];
            let raw_level = byte & 0x0F;
            let status = byte >> 4;
            match status {
                0x0 => Some(PlayStationReading {
                    level: BatteryLevel::Percent((raw_level * 10 + 5).min(100)),
                    state: PowerState::Discharging,
                }),
                0x1 => Some(PlayStationReading {
                    level: BatteryLevel::Percent((raw_level * 10 + 5).min(100)),
                    state: PowerState::Charging,
                }),
                0x2 => Some(PlayStationReading {
                    level: BatteryLevel::Percent(100),
                    state: PowerState::Full,
                }),
                _ => Some(PlayStationReading {
                    level: BatteryLevel::Unknown,
                    state: PowerState::Discharging,
                }),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_ds4_usb_bt_adapter_and_spoofed_dongle() {
        let mut usb = vec![0u8; 64];
        usb[0] = 0x01;
        usb[30] = 0x10 | 7; // cable + level 7 -> 70% charging
        assert_eq!(
            parse_input_report(PlayStationModel::DualShock4, PID_DS4_V2, false, &usb),
            Some(PlayStationReading {
                level: BatteryLevel::Percent(70),
                state: PowerState::Charging,
            })
        );

        let mut spoofed = vec![0u8; 64];
        spoofed[0] = 0x01;
        spoofed[30] = 0x00;
        assert_eq!(
            parse_input_report(PlayStationModel::DualShock4, PID_DS4_V2, false, &spoofed),
            Some(PlayStationReading {
                level: BatteryLevel::Unknown,
                state: PowerState::Discharging,
            })
        );

        let mut bt = vec![0u8; 78];
        bt[0] = 0x11;
        bt[32] = 6; // discharging -> 65%
        assert_eq!(
            parse_input_report(PlayStationModel::DualShock4, PID_DS4_V2, true, &bt),
            Some(PlayStationReading {
                level: BatteryLevel::Percent(65),
                state: PowerState::Discharging,
            })
        );

        let mut adapter_idle = vec![0u8; 64];
        adapter_idle[0] = 0x01;
        adapter_idle[30] = 0;
        assert_eq!(
            parse_input_report(
                PlayStationModel::DualShock4,
                PID_DS4_ADAPTER,
                false,
                &adapter_idle
            ),
            None
        );

        // BT reduced report 0x01 ignored
        let mut reduced = vec![0u8; 10];
        reduced[0] = 0x01;
        assert_eq!(
            parse_input_report(PlayStationModel::DualShock4, PID_DS4_V2, true, &reduced),
            None
        );
    }

    #[test]
    fn parses_dualsense_usb_and_bt_reports() {
        let mut usb = vec![0u8; 64];
        usb[0] = 0x01;
        usb[53] = (0x1 << 4) | 4; // charging 45%
        assert_eq!(
            parse_input_report(PlayStationModel::DualSense, PID_DUALSENSE, false, &usb),
            Some(PlayStationReading {
                level: BatteryLevel::Percent(45),
                state: PowerState::Charging,
            })
        );

        let mut bt_full = vec![0u8; 78];
        bt_full[0] = 0x31;
        bt_full[54] = (0x2 << 4) | 10; // full
        assert_eq!(
            parse_input_report(
                PlayStationModel::DualSenseEdge,
                PID_DUALSENSE_EDGE,
                true,
                &bt_full
            ),
            Some(PlayStationReading {
                level: BatteryLevel::Percent(100),
                state: PowerState::Full,
            })
        );

        let mut bt_reduced = vec![0u8; 64];
        bt_reduced[0] = 0x01;
        bt_reduced[53] = 0x05;
        assert_eq!(
            parse_input_report(
                PlayStationModel::DualSense,
                PID_DUALSENSE,
                true,
                &bt_reduced
            ),
            None
        );
    }
}
