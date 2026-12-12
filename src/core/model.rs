//! Core data models for WireBatt devices, battery state, and errors.

use std::time::Instant;

use thiserror::Error;

/// Hardware category of a monitored peripheral.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DeviceType {
    Mouse,
    Gamepad,
    Keyboard,
    Headset,
    Other,
}

impl DeviceType {
    /// Returns the UI emoji prefix for this device type.
    pub fn icon_prefix(self) -> &'static str {
        match self {
            Self::Mouse => "🖱️",
            Self::Gamepad => "🎮",
            Self::Keyboard => "⌨️",
            Self::Headset => "🎧",
            Self::Other => "🔋",
        }
    }

    /// Returns a concise human-readable category label.
    pub fn label(self) -> &'static str {
        match self {
            Self::Mouse => "Mouse",
            Self::Gamepad => "Gamepad",
            Self::Keyboard => "Keyboard",
            Self::Headset => "Headset",
            Self::Other => "Other",
        }
    }
}

/// Physical or wireless transport used by a device.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ConnectionType {
    Wireless24G,
    BluetoothClassic,
    Bluetooth,
    Wired,
    Unknown,
}

impl ConnectionType {
    /// Returns the compact UI label for this connection type.
    pub fn label(self) -> &'static str {
        match self {
            Self::Wireless24G => "2.4G",
            Self::BluetoothClassic => "BT",
            Self::Bluetooth => "BLE",
            Self::Wired => "有线",
            Self::Unknown => "未知",
        }
    }
}

/// Coarse battery level tiers reported by APIs such as XInput.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum BatteryTier {
    Empty,
    Low,
    Medium,
    Full,
}

impl BatteryTier {
    /// Returns an approximate percentage for sorting and icon filling.
    pub fn estimated_percent(self) -> u8 {
        match self {
            Self::Empty => 5,
            Self::Low => 20,
            Self::Medium => 60,
            Self::Full => 100,
        }
    }

    /// Returns the localized tier label.
    pub fn label(self) -> &'static str {
        match self {
            Self::Empty => "极低",
            Self::Low => "低",
            Self::Medium => "中",
            Self::Full => "满",
        }
    }
}

/// Battery reading, supporting either exact percentage or coarse tier.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BatteryLevel {
    Percent(u8),
    Tier(BatteryTier),
    Unknown,
}

impl BatteryLevel {
    /// Creates an exact percentage level clamped to `0..=100`.
    pub fn from_percent_clamped(percent: u8) -> Self {
        Self::Percent(percent.min(100))
    }

    /// Formats a short display string suitable for tray menus and tooltips.
    pub fn display_short(self) -> String {
        match self {
            Self::Percent(pct) => format!("{}%", pct.min(100)),
            Self::Tier(tier) => tier.label().to_owned(),
            Self::Unknown => "--%".to_owned(),
        }
    }

    /// Returns the effective percentage (exact or estimated from tier) if known.
    pub fn effective_percent(self) -> Option<u8> {
        match self {
            Self::Percent(pct) => Some(pct.min(100)),
            Self::Tier(tier) => Some(tier.estimated_percent()),
            Self::Unknown => None,
        }
    }
}

/// Current power or sleep status of a peripheral.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PowerState {
    Discharging,
    Charging,
    Full,
    Sleeping,
    Offline,
}

/// Latest unified status snapshot for a single discovered device.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceSnapshot {
    pub id: String,
    pub name: String,
    pub device_type: DeviceType,
    pub connection: ConnectionType,
    pub level: BatteryLevel,
    pub state: PowerState,
    pub voltage_mv: Option<u16>,
    pub last_updated: Instant,
}

/// Errors returned during bus enumeration or device polling.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum DeviceError {
    #[error("device I/O error: {0}")]
    Io(String),
    #[error("device read timed out")]
    Timeout,
    #[error("device disconnected")]
    Disconnected,
    #[error("device is sleeping")]
    Sleeping,
    #[error("invalid device response: {0}")]
    InvalidResponse(String),
    #[error("unsupported device or protocol: {0}")]
    Unsupported(String),
}

/// Formats a single [`DeviceSnapshot`] line for CLI `--watch` output.
pub fn format_watch_line(snap: &DeviceSnapshot) -> String {
    let state_label = match snap.state {
        PowerState::Discharging => "Discharging",
        PowerState::Charging => "Charging ⚡",
        PowerState::Full => "Full ⚡",
        PowerState::Sleeping => "Sleeping 💤",
        PowerState::Offline => "Offline",
    };
    let voltage = snap
        .voltage_mv
        .map(|mv| format!(" ({mv} mV)"))
        .unwrap_or_default();
    format!(
        "{} {} [{}] | {} | {}{}",
        snap.device_type.icon_prefix(),
        snap.name,
        snap.connection.label(),
        snap.level.display_short(),
        state_label,
        voltage
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn device_and_connection_labels_match_spec() {
        assert_eq!(DeviceType::Mouse.icon_prefix(), "🖱️");
        assert_eq!(DeviceType::Gamepad.icon_prefix(), "🎮");
        assert_eq!(DeviceType::Keyboard.icon_prefix(), "⌨️");
        assert_eq!(DeviceType::Headset.icon_prefix(), "🎧");
        assert_eq!(DeviceType::Other.icon_prefix(), "🔋");

        assert_eq!(ConnectionType::Wireless24G.label(), "2.4G");
        assert_eq!(ConnectionType::BluetoothClassic.label(), "BT");
        assert_eq!(ConnectionType::Bluetooth.label(), "BLE");
        assert_eq!(ConnectionType::Wired.label(), "有线");
        assert_eq!(ConnectionType::Unknown.label(), "未知");
    }

    #[test]
    fn battery_level_clamps_and_formats() {
        assert_eq!(
            BatteryLevel::from_percent_clamped(142),
            BatteryLevel::Percent(100)
        );
        assert_eq!(BatteryLevel::Percent(86).display_short(), "86%");
        assert_eq!(BatteryLevel::Tier(BatteryTier::Low).display_short(), "低");
        assert_eq!(BatteryLevel::Unknown.display_short(), "--%");

        assert_eq!(BatteryLevel::Percent(86).effective_percent(), Some(86));
        assert_eq!(
            BatteryLevel::Tier(BatteryTier::Empty).effective_percent(),
            Some(5)
        );
        assert_eq!(
            BatteryLevel::Tier(BatteryTier::Medium).effective_percent(),
            Some(60)
        );
        assert_eq!(BatteryLevel::Unknown.effective_percent(), None);
        assert!(BatteryTier::Empty < BatteryTier::Low);
        assert!(BatteryTier::Medium < BatteryTier::Full);
    }

    #[test]
    fn formats_watch_lines_for_all_power_states() {
        let now = Instant::now();
        let charging = DeviceSnapshot {
            id: "atk:373b:1216".to_owned(),
            name: "ATK 蜻蜓 A9 Plus".to_owned(),
            device_type: DeviceType::Mouse,
            connection: ConnectionType::Wireless24G,
            level: BatteryLevel::Percent(86),
            state: PowerState::Charging,
            voltage_mv: Some(4120),
            last_updated: now,
        };
        assert_eq!(
            format_watch_line(&charging),
            "🖱️ ATK 蜻蜓 A9 Plus [2.4G] | 86% | Charging ⚡ (4120 mV)"
        );

        let sleeping = DeviceSnapshot {
            id: "xinput:slot:0".to_owned(),
            name: "LeadJoy Xeno Pro".to_owned(),
            device_type: DeviceType::Gamepad,
            connection: ConnectionType::Unknown,
            level: BatteryLevel::Unknown,
            state: PowerState::Sleeping,
            voltage_mv: None,
            last_updated: now,
        };
        assert_eq!(
            format_watch_line(&sleeping),
            "🎮 LeadJoy Xeno Pro [未知] | --% | Sleeping 💤"
        );
    }
}
