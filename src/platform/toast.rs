//! Native Windows 10/11 Toast notifications for low-battery alerts via WinRT (`windows` 0.61).

use std::ptr;

use windows::core::HSTRING;
use windows::Data::Xml::Dom::XmlDocument;
use windows::Win32::Foundation::RPC_E_CHANGED_MODE;
use windows::Win32::System::Com::{CoInitializeEx, COINIT_MULTITHREADED};
use windows::UI::Notifications::{ToastNotification, ToastNotificationManager};

use crate::core::model::BatteryLevel;

/// Well-known AppUserModelID for unpackaged desktop Toast notifications.
pub const POWERSHELL_APP_ID: &str =
    "{1AC14E77-02E7-4E5D-B744-2EB1AE5198B7}\\WindowsPowerShell\\v1.0\\powershell.exe";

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

/// Escapes special XML characters for safe insertion into a Toast template.
pub fn escape_xml(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            _ => out.push(ch),
        }
    }
    out
}

/// Builds the WinRT Toast XML payload for a low-battery alert.
pub fn build_toast_xml(msg: &LowBatteryToastMessage) -> String {
    let title = escape_xml(&msg.title);
    let body = escape_xml(&msg.body);
    format!(
        "<toast duration=\"short\"><visual><binding template=\"ToastGeneric\"><text>{title}</text><text>{body}</text></binding></visual><audio src=\"ms-winsoundevent:Notification.Default\"/></toast>"
    )
}

fn send_toast_winrt(msg: &LowBatteryToastMessage) -> windows::core::Result<()> {
    // SAFETY: Standard per-thread COM MTA initialization required before WinRT API calls.
    let hr = unsafe { CoInitializeEx(Some(ptr::null()), COINIT_MULTITHREADED) };
    if hr.is_err() && hr != RPC_E_CHANGED_MODE {
        crate::log_debug!("toast CoInitializeEx returned {hr:?}");
    }

    let xml = build_toast_xml(msg);
    let doc = XmlDocument::new()?;
    doc.LoadXml(&HSTRING::from(xml))?;
    let toast = ToastNotification::CreateToastNotification(&doc)?;
    let notifier =
        ToastNotificationManager::CreateToastNotifierWithId(&HSTRING::from(POWERSHELL_APP_ID))?;
    notifier.Show(&toast)
}

/// Displays a native Windows Toast notification; logs warnings without panicking on failure.
pub fn send_low_battery_toast(device_name: &str, level: BatteryLevel) {
    let msg = build_low_battery_toast(device_name, level);
    if let Err(err) = send_toast_winrt(&msg) {
        crate::log_warn!("failed to display Windows Toast notification: {err}");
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

    #[test]
    fn escapes_xml_and_builds_valid_toast_payload() {
        assert_eq!(
            escape_xml("A & <B> \"C\" 'D'"),
            "A &amp; &lt;B&gt; &quot;C&quot; &apos;D&apos;"
        );
        let msg = build_low_battery_toast("Mouse <Pro> & Co", BatteryLevel::Percent(15));
        let xml = build_toast_xml(&msg);
        assert!(xml.contains("<toast duration=\"short\">"));
        assert!(xml.contains("<text>设备电量低</text>"));
        assert!(xml.contains("<text>Mouse &lt;Pro&gt; &amp; Co 当前电量 15%，请及时充电</text>"));
        assert!(xml.contains("ms-winsoundevent:Notification.Default"));
    }
}
