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
    build_toast_xml_with_launch(&msg.title, &msg.body, None)
}

/// Builds the WinRT Toast XML payload with an optional HTTPS protocol launch URL.
pub fn build_toast_xml_with_launch(title: &str, body: &str, launch_url: Option<&str>) -> String {
    let title = escape_xml(title);
    let body = escape_xml(body);
    let launch_attrs = match launch_url {
        Some(url) if url.starts_with("https://") => {
            format!(
                " activationType=\"protocol\" launch=\"{}\"",
                escape_xml(url)
            )
        }
        _ => String::new(),
    };
    format!(
        "<toast duration=\"short\"{launch_attrs}><visual><binding template=\"ToastGeneric\"><text>{title}</text><text>{body}</text></binding></visual><audio src=\"ms-winsoundevent:Notification.Default\"/></toast>"
    )
}

/// Builds the localized update-available notification payload.
pub fn build_update_available_toast(
    current_version: &str,
    latest_tag: &str,
) -> LowBatteryToastMessage {
    LowBatteryToastMessage {
        title: "WireBatt 发现新版本".to_owned(),
        body: format!("新版本 {latest_tag} 已发布（当前 v{current_version}），点击前往下载"),
    }
}

/// Builds the localized up-to-date notification payload.
pub fn build_update_up_to_date_toast(current_version: &str) -> LowBatteryToastMessage {
    LowBatteryToastMessage {
        title: "WireBatt 已是最新版本".to_owned(),
        body: format!("当前版本 v{current_version} 已是最新"),
    }
}

/// Builds the localized update-check failure notification payload.
pub fn build_update_error_toast() -> LowBatteryToastMessage {
    LowBatteryToastMessage {
        title: "WireBatt 检查更新失败".to_owned(),
        body: "无法连接到 GitHub，请稍后重试".to_owned(),
    }
}

fn send_toast_xml_winrt(xml: &str) -> windows::core::Result<()> {
    // SAFETY: Standard per-thread COM MTA initialization required before WinRT API calls.
    let hr = unsafe { CoInitializeEx(Some(ptr::null()), COINIT_MULTITHREADED) };
    if hr.is_err() && hr != RPC_E_CHANGED_MODE {
        crate::log_debug!("toast CoInitializeEx returned {hr:?}");
    }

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
    let xml = build_toast_xml(&msg);
    if let Err(err) = send_toast_xml_winrt(&xml) {
        crate::log_warn!("failed to display Windows Toast notification: {err}");
    }
}

/// Displays a native Windows Toast notification announcing a new release.
pub fn send_update_available_toast(current_version: &str, latest_tag: &str, release_url: &str) {
    let msg = build_update_available_toast(current_version, latest_tag);
    let xml = build_toast_xml_with_launch(&msg.title, &msg.body, Some(release_url));
    if let Err(err) = send_toast_xml_winrt(&xml) {
        crate::log_warn!("failed to display update-available Toast notification: {err}");
    }
}

/// Displays a native Windows Toast notification confirming the app is up to date.
pub fn send_update_up_to_date_toast(current_version: &str) {
    let msg = build_update_up_to_date_toast(current_version);
    let xml = build_toast_xml(&msg);
    if let Err(err) = send_toast_xml_winrt(&xml) {
        crate::log_warn!("failed to display up-to-date Toast notification: {err}");
    }
}

/// Displays a native Windows Toast notification reporting a manual update check failure.
pub fn send_update_error_toast() {
    let msg = build_update_error_toast();
    let xml = build_toast_xml(&msg);
    if let Err(err) = send_toast_xml_winrt(&xml) {
        crate::log_warn!("failed to display update-error Toast notification: {err}");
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

    #[test]
    fn builds_update_toasts_and_launch_attributes_safely() {
        let avail = build_update_available_toast("0.2.1", "v0.3.0");
        assert_eq!(avail.title, "WireBatt 发现新版本");
        assert_eq!(
            avail.body,
            "新版本 v0.3.0 已发布（当前 v0.2.1），点击前往下载"
        );

        let xml = build_toast_xml_with_launch(
            &avail.title,
            &avail.body,
            Some("https://github.com/JMechan/wirebatt/releases/tag/v0.3.0?a=1&b=2"),
        );
        assert!(xml.contains(
            "activationType=\"protocol\" launch=\"https://github.com/JMechan/wirebatt/releases/tag/v0.3.0?a=1&amp;b=2\""
        ));

        let insecure_xml =
            build_toast_xml_with_launch("T", "B", Some("http://github.com/JMechan/wirebatt"));
        assert!(insecure_xml.contains("<toast duration=\"short\">"));
        assert!(!insecure_xml.contains("launch="));

        let up_to_date = build_update_up_to_date_toast("0.2.1");
        assert_eq!(up_to_date.title, "WireBatt 已是最新版本");
        assert_eq!(up_to_date.body, "当前版本 v0.2.1 已是最新");

        let err = build_update_error_toast();
        assert_eq!(err.title, "WireBatt 检查更新失败");
        assert_eq!(err.body, "无法连接到 GitHub，请稍后重试");
    }
}
