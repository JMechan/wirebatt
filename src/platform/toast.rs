//! Native Windows 10/11 Toast notifications for low-battery alerts.

use tauri_winrt_notification::{Duration, Sound, Toast};

use crate::core::model::BatteryLevel;

/// Formatted title and body for a low-battery Windows Toast notification.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LowBatteryToastMessage {
    pub title: String,
    pub body: String,
}

/// Builds the localized low-battery notification payload.
pub fn build_low_battery_toast(device_name: &str, level: BatteryLevel) -> LowBatteryToastMessage {
    LowBatteryToastMessage {
        title: "设备电量低".to_owned(),
        body: format!(
            "{device_name} 当前电量 {}，请及时充电",
            level.display_short()
        ),
    }
}

/// Displays a native Windows Toast notification; logs warnings without panicking on failure.
pub fn send_low_battery_toast(device_name: &str, level: BatteryLevel) {
    let msg = build_low_battery_toast(device_name, level);
    if let Err(err) = Toast::new(Toast::POWERSHELL_APP_ID)
        .title(&msg.title)
        .text1(&msg.body)
        .sound(Some(Sound::Default))
        .duration(Duration::Short)
        .show()
    {
        tracing::warn!("failed to display Windows Toast notification: {err}");
    }
}

#[cfg(test)]
mod tests {
    use crate::core::model::BatteryTier;

    use super::*;

    #[test]
    fn builds_expected_low_battery_toast_copy() {
        let msg = build_low_battery_toast("ATK 蜻蜓 A9 Plus", BatteryLevel::Percent(18));
        assert_eq!(msg.title, "设备电量低");
        assert_eq!(msg.body, "ATK 蜻蜓 A9 Plus 当前电量 18%，请及时充电");

        let tier_msg =
            build_low_battery_toast("LeadJoy Xeno Pro", BatteryLevel::Tier(BatteryTier::Low));
        assert_eq!(tier_msg.body, "LeadJoy Xeno Pro 当前电量 低，请及时充电");
    }
}
