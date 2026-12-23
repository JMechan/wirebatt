//! Native Windows system tray icon, multi-level configuration menu, and Win32 message loop.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

use crossbeam_channel::Receiver;
use tray_icon::menu::{
    CheckMenuItem, Menu, MenuEvent, MenuId, MenuItem, PredefinedMenuItem, Submenu,
};
use tray_icon::{Icon, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use windows::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, PeekMessageW, PostQuitMessage, TranslateMessage, MSG, PM_REMOVE, WM_QUIT,
    WM_SETTINGCHANGE,
};

use crate::config::{save_atomic, AppConfig};
use crate::core::manager::{snapshots_display_equal, ManagerEvent, ManagerHandle, UiCommand};
use crate::core::model::{BatteryLevel, DeviceSnapshot, PowerState};
use crate::platform::update::{
    ReleaseInfo, UpdateCheckEvent, UpdateCheckOutcome, UpdateCheckTrigger,
};
use crate::platform::Win32WakeEvent;
use crate::ui::icon::{
    detect_taskbar_theme, render_tray_icon_rgba, select_icon_state, TaskbarTheme, TrayIconState,
};

/// Preset polling intervals exposed in the tray submenu (seconds).
pub const POLL_PRESETS: [u64; 5] = [15, 30, 60, 120, 300];
/// Preset low-battery notification thresholds exposed in the tray submenu (%).
pub const THRESHOLD_PRESETS: [u8; 5] = [10, 15, 20, 25, 30];

/// Callback invoked when a device triggers a low-battery notification.
pub type LowBatteryCallback = Box<dyn FnMut(&str, BatteryLevel)>;
/// Callback returning whether auto-start at Windows login is currently enabled.
pub type IsAutostartCallback = Box<dyn FnMut() -> bool>;
/// Callback toggling auto-start at Windows login and returning the resulting state.
pub type ToggleAutostartCallback = Box<dyn FnMut(bool) -> Result<bool, String>>;
/// Callback starting an asynchronous update check.
pub type CheckUpdateCallback = Box<dyn FnMut(UpdateCheckTrigger)>;
/// Callback invoked when a background update check completes.
pub type UpdateEventCallback = Box<dyn FnMut(&UpdateCheckEvent)>;
/// Callback opening an external release URL in the browser.
pub type OpenUrlCallback = Box<dyn FnMut(&str)>;

/// Latest known update-check status rendered inside the tray submenu.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum UpdateStatus {
    #[default]
    Idle,
    UpToDate,
    UpdateAvailable(ReleaseInfo),
    Failed,
}

/// UI state backing the tray's update-check submenu.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct UpdateUiState {
    pub checking: bool,
    pub status: UpdateStatus,
}

/// Callbacks injected into the tray loop for platform notifications, autostart, and updates.
pub struct TrayCallbacks {
    pub on_low_battery: LowBatteryCallback,
    pub is_autostart: IsAutostartCallback,
    pub on_toggle_autostart: ToggleAutostartCallback,
    pub on_check_update: CheckUpdateCallback,
    pub on_update_event: UpdateEventCallback,
    pub on_open_url: OpenUrlCallback,
}

impl Default for TrayCallbacks {
    fn default() -> Self {
        Self {
            on_low_battery: Box::new(|name, level| {
                crate::log_info!("low battery: {name} -> {}", level.display_short());
            }),
            is_autostart: Box::new(|| false),
            on_toggle_autostart: Box::new(Ok),
            on_check_update: Box::new(|_| {}),
            on_update_event: Box::new(|_| {}),
            on_open_url: Box::new(|_| {}),
        }
    }
}

/// Formats a single device line for the tray menu.
pub fn format_device_menu_label(dev: &DeviceSnapshot) -> String {
    let suffix = match dev.state {
        PowerState::Charging | PowerState::Full => " ⚡",
        PowerState::Sleeping => " 💤",
        PowerState::Discharging | PowerState::Offline => "",
    };
    format!(
        "{} {} [{}]    {}{}",
        dev.device_type.icon_prefix(),
        dev.name,
        dev.connection.label(),
        dev.level.display_short(),
        suffix
    )
}

/// Formats the multi-line hover tooltip for the tray icon.
pub fn format_tooltip(devices: &[DeviceSnapshot]) -> String {
    if devices.is_empty() {
        return "WireBatt: 未检测到已支持的无线设备".to_owned();
    }
    devices
        .iter()
        .map(|dev| {
            let suffix = match dev.state {
                PowerState::Charging | PowerState::Full => " ⚡",
                PowerState::Sleeping => " 💤",
                PowerState::Discharging | PowerState::Offline => "",
            };
            format!("{}: {}{}", dev.name, dev.level.display_short(), suffix)
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Formats the polling-interval submenu title, preserving arbitrary custom values.
pub fn format_poll_submenu_title(poll_secs: u64) -> String {
    format!("⏱️ 轮询间隔 ({poll_secs}秒)")
}

/// Formats the low-battery notification submenu title, preserving custom thresholds.
pub fn format_alert_submenu_title(enabled: bool, threshold: u8) -> String {
    if enabled {
        format!("🔔 低电通知 ({threshold}%)")
    } else {
        "🔔 低电通知 (已关闭)".to_owned()
    }
}

/// Formats the update-check submenu title.
pub fn format_update_submenu_title(state: &UpdateUiState) -> String {
    if let UpdateStatus::UpdateAvailable(info) = &state.status {
        format!("🆕 发现新版本 ({})", info.tag_name)
    } else if state.checking {
        "⏳ 检查更新 (检查中...)".to_owned()
    } else {
        "⬆️ 检查更新".to_owned()
    }
}

/// Formats the disabled status line inside the update-check submenu.
pub fn format_update_status_label(state: &UpdateUiState, current_version: &str) -> String {
    match &state.status {
        UpdateStatus::UpdateAvailable(info) => {
            format!("当前版本: v{current_version} → {}", info.tag_name)
        }
        UpdateStatus::UpToDate => format!("已是最新版本 (v{current_version})"),
        UpdateStatus::Failed => format!("上次检查失败 (当前 v{current_version})"),
        UpdateStatus::Idle => format!("当前版本: v{current_version}"),
    }
}

struct MenuIds {
    refresh: MenuId,
    poll_items: Vec<(u64, MenuId)>,
    alert_toggle: MenuId,
    threshold_items: Vec<(u8, MenuId)>,
    open_config: MenuId,
    export_diag: MenuId,
    autostart: MenuId,
    update_download: Option<MenuId>,
    update_check_now: Option<MenuId>,
    update_auto_toggle: MenuId,
    quit: MenuId,
}

fn build_tray_menu(
    devices: &[DeviceSnapshot],
    config: &AppConfig,
    autostart_enabled: bool,
    update_state: &UpdateUiState,
) -> Result<(Menu, MenuIds), String> {
    let menu = Menu::new();

    if devices.is_empty() {
        let placeholder = MenuItem::new("未检测到已支持的无线设备", false, None);
        menu.append(&placeholder).map_err(|e| e.to_string())?;
    } else {
        for dev in devices {
            let item = MenuItem::new(format_device_menu_label(dev), true, None);
            menu.append(&item).map_err(|e| e.to_string())?;
        }
    }

    menu.append(&PredefinedMenuItem::separator())
        .map_err(|e| e.to_string())?;

    let refresh_item = MenuItem::new("🔄 立即刷新", true, None);
    let refresh_id = refresh_item.id().clone();
    menu.append(&refresh_item).map_err(|e| e.to_string())?;

    let poll_submenu = Submenu::new(
        format_poll_submenu_title(config.general.poll_interval_secs),
        true,
    );
    let mut poll_items = Vec::with_capacity(POLL_PRESETS.len());
    for secs in POLL_PRESETS {
        let label = if secs == 60 {
            "60 秒 (默认)".to_owned()
        } else {
            format!("{secs} 秒")
        };
        let checked = config.general.poll_interval_secs == secs;
        let item = CheckMenuItem::new(label, true, checked, None);
        poll_items.push((secs, item.id().clone()));
        poll_submenu.append(&item).map_err(|e| e.to_string())?;
    }
    menu.append(&poll_submenu).map_err(|e| e.to_string())?;

    let alert_submenu = Submenu::new(
        format_alert_submenu_title(
            config.notification.low_battery_enabled,
            config.notification.low_battery_threshold,
        ),
        true,
    );
    let alert_toggle_item = CheckMenuItem::new(
        "启用低电通知",
        true,
        config.notification.low_battery_enabled,
        None,
    );
    let alert_toggle_id = alert_toggle_item.id().clone();
    alert_submenu
        .append(&alert_toggle_item)
        .map_err(|e| e.to_string())?;
    alert_submenu
        .append(&PredefinedMenuItem::separator())
        .map_err(|e| e.to_string())?;

    let mut threshold_items = Vec::with_capacity(THRESHOLD_PRESETS.len());
    for pct in THRESHOLD_PRESETS {
        let label = if pct == 20 {
            "20% (默认)".to_owned()
        } else {
            format!("{pct}%")
        };
        let checked = config.notification.low_battery_enabled
            && config.notification.low_battery_threshold == pct;
        let item = CheckMenuItem::new(label, true, checked, None);
        threshold_items.push((pct, item.id().clone()));
        alert_submenu.append(&item).map_err(|e| e.to_string())?;
    }
    menu.append(&alert_submenu).map_err(|e| e.to_string())?;

    menu.append(&PredefinedMenuItem::separator())
        .map_err(|e| e.to_string())?;

    let open_config_item = MenuItem::new("📝 打开配置文件", true, None);
    let open_config_id = open_config_item.id().clone();
    menu.append(&open_config_item).map_err(|e| e.to_string())?;

    let export_diag_item = MenuItem::new("📋 导出设备诊断报告", true, None);
    let export_diag_id = export_diag_item.id().clone();
    menu.append(&export_diag_item).map_err(|e| e.to_string())?;

    let autostart_item = CheckMenuItem::new("⚙️ 开机自启", true, autostart_enabled, None);
    let autostart_id = autostart_item.id().clone();
    menu.append(&autostart_item).map_err(|e| e.to_string())?;

    let update_submenu = Submenu::new(format_update_submenu_title(update_state), true);
    let update_download = if let UpdateStatus::UpdateAvailable(info) = &update_state.status {
        let download_item = MenuItem::new(format!("✨ 前往下载 {}", info.tag_name), true, None);
        let id = download_item.id().clone();
        update_submenu
            .append(&download_item)
            .map_err(|e| e.to_string())?;
        update_submenu
            .append(&PredefinedMenuItem::separator())
            .map_err(|e| e.to_string())?;
        Some(id)
    } else {
        None
    };

    let update_check_now = if update_state.checking {
        let checking_item = MenuItem::new("⏳ 正在检查更新...", false, None);
        update_submenu
            .append(&checking_item)
            .map_err(|e| e.to_string())?;
        None
    } else {
        let check_item = MenuItem::new("🔍 立即检查更新", true, None);
        let id = check_item.id().clone();
        update_submenu
            .append(&check_item)
            .map_err(|e| e.to_string())?;
        Some(id)
    };

    let update_auto_item =
        CheckMenuItem::new("启动时检查更新", true, config.update.check_on_startup, None);
    let update_auto_toggle = update_auto_item.id().clone();
    update_submenu
        .append(&update_auto_item)
        .map_err(|e| e.to_string())?;
    update_submenu
        .append(&PredefinedMenuItem::separator())
        .map_err(|e| e.to_string())?;

    let status_item = MenuItem::new(
        format_update_status_label(update_state, crate::app_version()),
        false,
        None,
    );
    update_submenu
        .append(&status_item)
        .map_err(|e| e.to_string())?;
    menu.append(&update_submenu).map_err(|e| e.to_string())?;

    let quit_item = MenuItem::new("❌ 退出", true, None);
    let quit_id = quit_item.id().clone();
    menu.append(&quit_item).map_err(|e| e.to_string())?;

    Ok((
        menu,
        MenuIds {
            refresh: refresh_id,
            poll_items,
            alert_toggle: alert_toggle_id,
            threshold_items,
            open_config: open_config_id,
            export_diag: export_diag_id,
            autostart: autostart_id,
            update_download,
            update_check_now,
            update_auto_toggle,
            quit: quit_id,
        },
    ))
}

fn build_tray_icon(state: TrayIconState, theme: TaskbarTheme) -> Result<Icon, String> {
    let (rgba, w, h) = render_tray_icon_rgba(state, theme);
    Icon::from_rgba(rgba, w, h).map_err(|e| format!("failed to build tray RGBA icon: {e}"))
}

fn open_config_in_editor(config_path: &Path, config: &AppConfig) {
    if !config_path.exists() {
        if let Err(err) = save_atomic(config_path, config) {
            crate::log_warn!("failed to initialize config file before opening: {err}");
            return;
        }
    }
    if let Err(err) = Command::new("notepad.exe").arg(config_path).spawn() {
        crate::log_warn!(
            "failed to launch notepad for {}: {err}",
            config_path.display()
        );
    }
}

/// Runs the native Windows tray icon and event-driven message loop until the user quits.
pub fn run_tray(
    handle: &ManagerHandle,
    config_path: PathBuf,
    initial_config: AppConfig,
    mut callbacks: TrayCallbacks,
    wake_event: Arc<Win32WakeEvent>,
    update_rx: Receiver<UpdateCheckEvent>,
) -> Result<(), String> {
    let mut devices: Vec<DeviceSnapshot> = Vec::new();
    let mut config = initial_config;
    let mut autostart_enabled = (callbacks.is_autostart)();
    let mut update_state = UpdateUiState::default();

    if config.update.check_on_startup {
        update_state.checking = true;
        (callbacks.on_check_update)(UpdateCheckTrigger::Startup);
    }

    let (initial_menu, mut menu_ids) =
        build_tray_menu(&devices, &config, autostart_enabled, &update_state)?;
    let initial_icon_state = select_icon_state(&devices, config.notification.low_battery_threshold);
    let initial_theme = detect_taskbar_theme();
    let initial_icon = build_tray_icon(initial_icon_state, initial_theme)?;
    let initial_tooltip = format_tooltip(&devices);

    let tray_icon = TrayIconBuilder::new()
        .with_icon(initial_icon)
        .with_tooltip(&initial_tooltip)
        .with_menu(Box::new(initial_menu))
        .with_menu_on_left_click(true)
        .build()
        .map_err(|e| format!("failed to create tray icon: {e}"))?;

    let mut last_icon_key: Option<(TrayIconState, TaskbarTheme)> =
        Some((initial_icon_state, initial_theme));
    let mut last_tooltip = initial_tooltip;
    let mut initial_update_seen = false;

    let menu_rx = MenuEvent::receiver();
    let tray_rx = TrayIconEvent::receiver();

    let mut msg = MSG::default();
    loop {
        let mut got_quit = false;
        let mut is_setting_change = false;
        // SAFETY: Standard Win32 message draining on the tray UI thread.
        while unsafe { PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE) }.as_bool() {
            if msg.message == WM_QUIT {
                got_quit = true;
                break;
            }
            if msg.message == WM_SETTINGCHANGE {
                is_setting_change = true;
            }
            unsafe {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
        if got_quit {
            break;
        }

        let mut needs_menu_refresh = false;
        let mut needs_icon_refresh = is_setting_change;
        let mut should_trim = false;

        while let Ok(event) = handle.events().try_recv() {
            match event {
                ManagerEvent::DevicesUpdated(updated) => {
                    if !initial_update_seen {
                        initial_update_seen = true;
                        should_trim = true;
                    }
                    if !snapshots_display_equal(&devices, &updated) {
                        devices = updated;
                        needs_menu_refresh = true;
                        needs_icon_refresh = true;
                    }
                }
                ManagerEvent::ConfigSaved(saved) => {
                    config = saved;
                    needs_menu_refresh = true;
                    needs_icon_refresh = true;
                }
                ManagerEvent::LowBatteryTriggered {
                    device_name, level, ..
                } => {
                    (callbacks.on_low_battery)(&device_name, level);
                }
                ManagerEvent::DiagExported(res) => match res {
                    Ok(path) => {
                        crate::log_info!("diagnostic report exported to {}", path.display())
                    }
                    Err(err) => crate::log_warn!("diagnostic export failed: {err}"),
                },
            }
        }

        while let Ok(update_event) = update_rx.try_recv() {
            update_state.checking = false;
            match &update_event.result {
                Ok(UpdateCheckOutcome::UpdateAvailable(info)) => {
                    update_state.status = UpdateStatus::UpdateAvailable(info.clone());
                }
                Ok(UpdateCheckOutcome::UpToDate { .. }) => {
                    update_state.status = UpdateStatus::UpToDate;
                }
                Err(_) => {
                    if !matches!(update_state.status, UpdateStatus::UpdateAvailable(_)) {
                        update_state.status = UpdateStatus::Failed;
                    }
                }
            }
            (callbacks.on_update_event)(&update_event);
            needs_menu_refresh = true;
        }

        let mut should_quit = false;
        while let Ok(event) = menu_rx.try_recv() {
            let id = event.id;
            if id == menu_ids.quit {
                should_quit = true;
                break;
            } else if id == menu_ids.refresh {
                let _ = handle.send(UiCommand::RefreshNow);
            } else if id == menu_ids.alert_toggle {
                let _ = handle.send(UiCommand::SetLowBatteryAlert {
                    enabled: !config.notification.low_battery_enabled,
                    threshold: config.notification.low_battery_threshold,
                });
            } else if id == menu_ids.open_config {
                open_config_in_editor(&config_path, &config);
            } else if id == menu_ids.export_diag {
                let diag_path = config_path
                    .parent()
                    .filter(|p| !p.as_os_str().is_empty())
                    .unwrap_or_else(|| Path::new("."))
                    .join("wirebatt-diag.txt");
                let _ = handle.send(UiCommand::ExportDiag(diag_path));
            } else if id == menu_ids.autostart {
                match (callbacks.on_toggle_autostart)(!autostart_enabled) {
                    Ok(next_state) => {
                        autostart_enabled = next_state;
                        needs_menu_refresh = true;
                    }
                    Err(err) => crate::log_warn!("failed to toggle autostart: {err}"),
                }
            } else if menu_ids.update_download.as_ref() == Some(&id) {
                if let UpdateStatus::UpdateAvailable(info) = &update_state.status {
                    (callbacks.on_open_url)(&info.release_url);
                }
            } else if menu_ids.update_check_now.as_ref() == Some(&id) {
                if !update_state.checking {
                    update_state.checking = true;
                    needs_menu_refresh = true;
                    (callbacks.on_check_update)(UpdateCheckTrigger::Manual);
                }
            } else if id == menu_ids.update_auto_toggle {
                let _ = handle.send(UiCommand::SetUpdateCheckEnabled(
                    !config.update.check_on_startup,
                ));
            } else if let Some((secs, _)) = menu_ids.poll_items.iter().find(|(_, pid)| *pid == id) {
                let _ = handle.send(UiCommand::SetPollInterval(*secs));
            } else if let Some((pct, _)) =
                menu_ids.threshold_items.iter().find(|(_, tid)| *tid == id)
            {
                let _ = handle.send(UiCommand::SetLowBatteryAlert {
                    enabled: true,
                    threshold: *pct,
                });
            }
        }

        while let Ok(tray_event) = tray_rx.try_recv() {
            if let TrayIconEvent::Click {
                button_state: MouseButtonState::Up,
                ..
            } = tray_event
            {
                let _ = handle.send(UiCommand::RefreshNow);
            }
        }

        if should_quit {
            unsafe { PostQuitMessage(0) };
            break;
        }

        if needs_menu_refresh {
            match build_tray_menu(&devices, &config, autostart_enabled, &update_state) {
                Ok((new_menu, new_ids)) => {
                    tray_icon.set_menu(Some(Box::new(new_menu)));
                    menu_ids = new_ids;
                }
                Err(err) => crate::log_warn!("failed to rebuild tray menu: {err}"),
            }
        }

        if needs_icon_refresh {
            let next_state = select_icon_state(&devices, config.notification.low_battery_threshold);
            let next_theme = detect_taskbar_theme();
            let next_key = (next_state, next_theme);
            if last_icon_key != Some(next_key) {
                if let Ok(icon) = build_tray_icon(next_state, next_theme) {
                    if let Err(err) = tray_icon.set_icon(Some(icon)) {
                        crate::log_warn!("failed to update tray icon: {err}");
                    } else {
                        last_icon_key = Some(next_key);
                    }
                }
            }
            let next_tooltip = format_tooltip(&devices);
            if next_tooltip != last_tooltip {
                if let Err(err) = tray_icon.set_tooltip(Some(&next_tooltip)) {
                    crate::log_warn!("failed to update tray tooltip: {err}");
                } else {
                    last_tooltip = next_tooltip;
                }
            }
        }

        if should_trim || needs_menu_refresh || needs_icon_refresh {
            crate::platform::trim_working_set_throttled(Duration::from_secs(30));
        }

        if handle.events().is_empty()
            && update_rx.is_empty()
            && menu_rx.is_empty()
            && tray_rx.is_empty()
        {
            wake_event.wait_for_message_or_signal()?;
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use crate::core::model::{ConnectionType, DeviceType};

    use super::*;

    #[test]
    fn formats_device_labels_tooltips_and_custom_submenu_titles() {
        let now = Instant::now();
        let mouse = DeviceSnapshot {
            id: "atk:373b:1216".to_owned(),
            name: "ATK 蜻蜓 A9 Plus".to_owned(),
            device_type: DeviceType::Mouse,
            connection: ConnectionType::Wireless24G,
            level: BatteryLevel::Percent(86),
            state: PowerState::Sleeping,
            voltage_mv: Some(4050),
            last_updated: now,
        };
        let gamepad = DeviceSnapshot {
            id: "leadjoy:hid:3537:1020".to_owned(),
            name: "LeadJoy Xeno Pro".to_owned(),
            device_type: DeviceType::Gamepad,
            connection: ConnectionType::Wireless24G,
            level: BatteryLevel::Percent(65),
            state: PowerState::Charging,
            voltage_mv: None,
            last_updated: now,
        };

        assert_eq!(
            format_device_menu_label(&mouse),
            "🖱️ ATK 蜻蜓 A9 Plus [2.4G]    86% 💤"
        );
        assert_eq!(
            format_device_menu_label(&gamepad),
            "🎮 LeadJoy Xeno Pro [2.4G]    65% ⚡"
        );
        assert_eq!(format_tooltip(&[]), "WireBatt: 未检测到已支持的无线设备");
        assert_eq!(
            format_tooltip(&[mouse, gamepad]),
            "ATK 蜻蜓 A9 Plus: 86% 💤\nLeadJoy Xeno Pro: 65% ⚡"
        );
        assert_eq!(format_poll_submenu_title(45), "⏱️ 轮询间隔 (45秒)");
        assert_eq!(format_alert_submenu_title(true, 18), "🔔 低电通知 (18%)");
        assert_eq!(
            format_alert_submenu_title(false, 20),
            "🔔 低电通知 (已关闭)"
        );
    }

    #[test]
    fn formats_update_submenu_titles_and_status_labels() {
        let idle = UpdateUiState::default();
        assert_eq!(format_update_submenu_title(&idle), "⬆️ 检查更新");
        assert_eq!(
            format_update_status_label(&idle, "0.2.1"),
            "当前版本: v0.2.1"
        );

        let checking = UpdateUiState {
            checking: true,
            status: UpdateStatus::Idle,
        };
        assert_eq!(
            format_update_submenu_title(&checking),
            "⏳ 检查更新 (检查中...)"
        );

        let up_to_date = UpdateUiState {
            checking: false,
            status: UpdateStatus::UpToDate,
        };
        assert_eq!(format_update_submenu_title(&up_to_date), "⬆️ 检查更新");
        assert_eq!(
            format_update_status_label(&up_to_date, "0.2.1"),
            "已是最新版本 (v0.2.1)"
        );

        let failed = UpdateUiState {
            checking: false,
            status: UpdateStatus::Failed,
        };
        assert_eq!(
            format_update_status_label(&failed, "0.2.1"),
            "上次检查失败 (当前 v0.2.1)"
        );

        let available = UpdateUiState {
            checking: false,
            status: UpdateStatus::UpdateAvailable(ReleaseInfo {
                version: "0.3.0".to_owned(),
                tag_name: "v0.3.0".to_owned(),
                release_url: "https://github.com/JMechan/wirebatt/releases/tag/v0.3.0".to_owned(),
            }),
        };
        assert_eq!(
            format_update_submenu_title(&available),
            "🆕 发现新版本 (v0.3.0)"
        );
        assert_eq!(
            format_update_status_label(&available, "0.2.1"),
            "当前版本: v0.2.1 → v0.3.0"
        );
    }
}
