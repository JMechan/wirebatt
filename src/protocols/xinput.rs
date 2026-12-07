//! Windows XInput battery query wrapper.

use windows::Win32::Foundation::ERROR_SUCCESS;
use windows::Win32::UI::Input::XboxController::{
    XInputGetBatteryInformation, BATTERY_DEVTYPE_GAMEPAD, BATTERY_LEVEL_EMPTY, BATTERY_LEVEL_FULL,
    BATTERY_LEVEL_LOW, BATTERY_LEVEL_MEDIUM, BATTERY_TYPE_ALKALINE, BATTERY_TYPE_DISCONNECTED,
    BATTERY_TYPE_NIMH, BATTERY_TYPE_WIRED, XINPUT_BATTERY_INFORMATION,
};

use crate::core::model::{BatteryLevel, BatteryTier};

/// Maximum number of XInput controller slots (0..4).
pub const XINPUT_MAX_SLOTS: u32 = 4;

/// Battery chemistry / connection type reported by XInput.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum XInputBatteryType {
    Disconnected,
    Wired,
    Alkaline,
    Nimh,
    Unknown(u8),
}

impl XInputBatteryType {
    /// Returns a human-readable label for diagnostic output.
    pub fn label(self) -> &'static str {
        match self {
            Self::Disconnected => "Disconnected",
            Self::Wired => "Wired",
            Self::Alkaline => "Alkaline",
            Self::Nimh => "NiMH",
            Self::Unknown(_) => "Unknown",
        }
    }
}

/// Battery status snapshot for a single XInput user slot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct XInputSlotInfo {
    pub user_index: u32,
    pub battery_type: XInputBatteryType,
    pub level: BatteryLevel,
}

/// Pure mapping from raw XInput `BatteryType` and `BatteryLevel` bytes to domain types.
///
/// `BATTERY_TYPE_WIRED` intentionally maps to `BatteryLevel::Unknown` to avoid
/// falsely reporting `100%` for 2.4G receivers that impersonate wired Xbox controllers.
pub fn map_xinput_battery(
    battery_type_raw: u8,
    battery_level_raw: u8,
) -> (XInputBatteryType, BatteryLevel) {
    let battery_type = match battery_type_raw {
        t if t == BATTERY_TYPE_DISCONNECTED.0 => XInputBatteryType::Disconnected,
        t if t == BATTERY_TYPE_WIRED.0 => XInputBatteryType::Wired,
        t if t == BATTERY_TYPE_ALKALINE.0 => XInputBatteryType::Alkaline,
        t if t == BATTERY_TYPE_NIMH.0 => XInputBatteryType::Nimh,
        other => XInputBatteryType::Unknown(other),
    };

    let level = match battery_type {
        XInputBatteryType::Alkaline | XInputBatteryType::Nimh => match battery_level_raw {
            l if l == BATTERY_LEVEL_EMPTY.0 => BatteryLevel::Tier(BatteryTier::Empty),
            l if l == BATTERY_LEVEL_LOW.0 => BatteryLevel::Tier(BatteryTier::Low),
            l if l == BATTERY_LEVEL_MEDIUM.0 => BatteryLevel::Tier(BatteryTier::Medium),
            l if l == BATTERY_LEVEL_FULL.0 => BatteryLevel::Tier(BatteryTier::Full),
            _ => BatteryLevel::Unknown,
        },
        XInputBatteryType::Disconnected
        | XInputBatteryType::Wired
        | XInputBatteryType::Unknown(_) => BatteryLevel::Unknown,
    };

    (battery_type, level)
}

/// Queries battery information for a single XInput slot (`0..4`).
pub fn query_xinput_slot(user_index: u32) -> Option<XInputSlotInfo> {
    if user_index >= XINPUT_MAX_SLOTS {
        return None;
    }

    let mut info = XINPUT_BATTERY_INFORMATION::default();
    // SAFETY: `info` is a valid mutable stack struct passed to the Win32 XInput API.
    let status =
        unsafe { XInputGetBatteryInformation(user_index, BATTERY_DEVTYPE_GAMEPAD, &mut info) };
    if status != ERROR_SUCCESS.0 {
        return None;
    }

    let (battery_type, level) = map_xinput_battery(info.BatteryType.0, info.BatteryLevel.0);
    Some(XInputSlotInfo {
        user_index,
        battery_type,
        level,
    })
}

/// Scans all 4 XInput controller slots (`0..4`) and returns available info.
pub fn scan_xinput_slots() -> Vec<XInputSlotInfo> {
    (0..XINPUT_MAX_SLOTS)
        .filter_map(query_xinput_slot)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_wireless_tiers_and_wired_unknown_accurately() {
        assert_eq!(
            map_xinput_battery(BATTERY_TYPE_DISCONNECTED.0, BATTERY_LEVEL_FULL.0),
            (XInputBatteryType::Disconnected, BatteryLevel::Unknown)
        );
        assert_eq!(
            map_xinput_battery(BATTERY_TYPE_WIRED.0, BATTERY_LEVEL_FULL.0),
            (XInputBatteryType::Wired, BatteryLevel::Unknown)
        );
        assert_eq!(
            map_xinput_battery(BATTERY_TYPE_ALKALINE.0, BATTERY_LEVEL_EMPTY.0),
            (
                XInputBatteryType::Alkaline,
                BatteryLevel::Tier(BatteryTier::Empty)
            )
        );
        assert_eq!(
            map_xinput_battery(BATTERY_TYPE_NIMH.0, BATTERY_LEVEL_LOW.0),
            (
                XInputBatteryType::Nimh,
                BatteryLevel::Tier(BatteryTier::Low)
            )
        );
        assert_eq!(
            map_xinput_battery(BATTERY_TYPE_NIMH.0, BATTERY_LEVEL_MEDIUM.0),
            (
                XInputBatteryType::Nimh,
                BatteryLevel::Tier(BatteryTier::Medium)
            )
        );
        assert_eq!(
            map_xinput_battery(BATTERY_TYPE_ALKALINE.0, BATTERY_LEVEL_FULL.0),
            (
                XInputBatteryType::Alkaline,
                BatteryLevel::Tier(BatteryTier::Full)
            )
        );
        assert_eq!(
            map_xinput_battery(0xFE, BATTERY_LEVEL_FULL.0),
            (XInputBatteryType::Unknown(0xFE), BatteryLevel::Unknown)
        );
    }

    #[test]
    fn scan_xinput_slots_does_not_panic_on_host() {
        let slots = scan_xinput_slots();
        assert!(slots.len() <= 4);
    }
}
