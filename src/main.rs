#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::process::ExitCode;
use std::sync::Arc;

use crossbeam_channel::{never, select, unbounded, Receiver, Sender};
use wirebatt::config::{load_from_path, resolve_config_path};
use wirebatt::core::manager::{spawn_manager, spawn_manager_with_wake, ManagerEvent, UiCommand};
use wirebatt::core::model::format_watch_line;
use wirebatt::devices::build_default_registry_with_bt_push;
use wirebatt::platform;
use wirebatt::platform::bluetooth_notify::{BluetoothEventMonitor, BluetoothPushRegistry};
use wirebatt::platform::device_notify::{DeviceNotifyEvent, DeviceNotifyListener};
use wirebatt::platform::update::{
    spawn_update_check, UpdateCheckEvent, UpdateCheckOutcome, UpdateCheckTrigger,
};
use wirebatt::protocols::hid_vendor::HidBusScanner;
use wirebatt::ui::tray::{run_tray, TrayCallbacks};
use wirebatt::{diag, parse_args, usage_text, CliMode, FileConfigBackend, LiveDiagBackend};

fn init_logging() {
    wirebatt::logging::init_from_env();
}

fn start_device_notify_listener(cmd_tx: Sender<UiCommand>) -> Option<DeviceNotifyListener> {
    match DeviceNotifyListener::start_events(move |ev| {
        let cmd = match ev {
            DeviceNotifyEvent::InterfaceChanged => UiCommand::HotplugDetected,
            DeviceNotifyEvent::SystemResume => UiCommand::SystemResumed,
        };
        let _ = cmd_tx.send(cmd);
    }) {
        Ok(listener) => Some(listener),
        Err(err) => {
            wirebatt::log_warn!("failed to start USB/power event listener: {err}");
            None
        }
    }
}

fn start_bluetooth_event_monitor(
    enabled: bool,
    bt_push: Arc<BluetoothPushRegistry>,
    cmd_tx: Sender<UiCommand>,
) -> Option<BluetoothEventMonitor> {
    match BluetoothEventMonitor::start(enabled, bt_push, cmd_tx) {
        Ok(monitor) => Some(monitor),
        Err(err) => {
            wirebatt::log_warn!("failed to start Bluetooth event monitor: {err}");
            None
        }
    }
}

fn run_watch() -> ExitCode {
    let config_path = resolve_config_path();
    let config = load_from_path(&config_path);
    let bt_enabled = config.bluetooth.enabled;
    let check_updates = config.update.check_on_startup;
    let bt_push = Arc::new(BluetoothPushRegistry::new());
    let registry = build_default_registry_with_bt_push(&config, Arc::clone(&bt_push));
    let handle = spawn_manager(
        HidBusScanner::new(),
        registry,
        config,
        FileConfigBackend::with_bt_push(config_path, Arc::clone(&bt_push)),
        LiveDiagBackend,
    );

    let mut update_rx: Receiver<UpdateCheckEvent> = if check_updates {
        let (tx, rx) = unbounded();
        spawn_update_check(UpdateCheckTrigger::Startup, tx, None);
        rx
    } else {
        never()
    };

    let hotplug_listener = start_device_notify_listener(handle.command_sender());
    let bt_monitor = start_bluetooth_event_monitor(bt_enabled, bt_push, handle.command_sender());

    let cmd_tx = handle.command_sender();
    if let Err(err) = platform::install_ctrlc_handler(move || {
        let _ = cmd_tx.send(UiCommand::Shutdown);
    }) {
        wirebatt::log_warn!("failed to install Ctrl-C handler: {err}");
    }

    println!("WireBatt --watch started. Press Ctrl+C to exit.");
    loop {
        select! {
            recv(handle.events()) -> msg => {
                let Ok(event) = msg else {
                    break;
                };
                match event {
                    ManagerEvent::DevicesUpdated(devices) => {
                        if devices.is_empty() {
                            println!("[watch] 未检测到已支持的无线设备");
                        } else {
                            for dev in &devices {
                                println!("[watch] {}", format_watch_line(dev));
                            }
                        }
                    }
                    ManagerEvent::LowBatteryTriggered {
                        device_id,
                        device_name,
                        level,
                    } => {
                        println!(
                            "[ALERT] 设备电量低: {device_name} ({device_id}) 当前电量 {}",
                            level.display_short()
                        );
                    }
                    ManagerEvent::ConfigSaved(cfg) => {
                        println!(
                            "[config] poll={}s alert={} ({}%) update={}",
                            cfg.general.poll_interval_secs,
                            cfg.notification.low_battery_enabled,
                            cfg.notification.low_battery_threshold,
                            cfg.update.check_on_startup
                        );
                    }
                    ManagerEvent::DiagExported(res) => {
                        println!("[diag] exported: {res:?}");
                    }
                }
            }
            recv(update_rx) -> msg => {
                if let Ok(update_ev) = msg {
                    match update_ev.result {
                        Ok(UpdateCheckOutcome::UpdateAvailable(info)) => {
                            println!(
                                "[update] 发现新版本: {} (当前 v{}) -> {}",
                                info.tag_name,
                                wirebatt::app_version(),
                                info.release_url
                            );
                        }
                        Ok(UpdateCheckOutcome::UpToDate { .. }) => {}
                        Err(err) => {
                            wirebatt::log_warn!("startup update check failed: {err}");
                        }
                    }
                }
                update_rx = never();
            }
        }
    }

    if let Some(monitor) = bt_monitor {
        monitor.stop();
    }
    if let Some(listener) = hotplug_listener {
        listener.stop();
    }
    handle.shutdown();
    println!("WireBatt --watch stopped.");
    ExitCode::SUCCESS
}

fn main() -> ExitCode {
    let raw_args: Vec<String> = std::env::args().skip(1).collect();
    if !raw_args.is_empty() {
        platform::attach_parent_console();
    }

    init_logging();

    let mode = match parse_args(raw_args) {
        Ok(mode) => mode,
        Err(err) => {
            eprintln!("error: {err}\n\n{}", usage_text());
            return ExitCode::from(2);
        }
    };

    match mode {
        CliMode::Help => {
            println!("{}", usage_text());
            ExitCode::SUCCESS
        }
        CliMode::Version => {
            println!("wirebatt {}", wirebatt::app_version());
            ExitCode::SUCCESS
        }
        CliMode::Diag { output } => {
            let report = diag::run_diagnostics();
            println!("{report}");
            if let Some(path) = output {
                if let Err(err) = diag::write_report(&path, &report) {
                    eprintln!(
                        "failed to write diagnostic report to {}: {err}",
                        path.display()
                    );
                    return ExitCode::from(1);
                }
                println!("Diagnostic report saved to {}", path.display());
            }
            ExitCode::SUCCESS
        }
        CliMode::Watch => run_watch(),
        CliMode::Tray => run_tray_mode(),
    }
}

fn run_tray_mode() -> ExitCode {
    let config_path = resolve_config_path();
    let config = load_from_path(&config_path);
    let bt_enabled = config.bluetooth.enabled;
    let bt_push = Arc::new(BluetoothPushRegistry::new());
    let registry = build_default_registry_with_bt_push(&config, Arc::clone(&bt_push));
    let wake_event = match platform::Win32WakeEvent::new() {
        Ok(ev) => Arc::new(ev),
        Err(err) => {
            wirebatt::log_error!("failed to create tray wake event: {err}");
            return ExitCode::from(1);
        }
    };
    let wake_cb_ev = Arc::clone(&wake_event);
    let handle = spawn_manager_with_wake(
        HidBusScanner::new(),
        registry,
        config.clone(),
        FileConfigBackend::with_bt_push(config_path.clone(), Arc::clone(&bt_push)),
        LiveDiagBackend,
        Some(Arc::new(move || wake_cb_ev.signal())),
    );

    let hotplug_listener = start_device_notify_listener(handle.command_sender());
    let bt_monitor = start_bluetooth_event_monitor(bt_enabled, bt_push, handle.command_sender());

    let (update_tx, update_rx) = unbounded();
    let wake_update_ev = Arc::clone(&wake_event);
    let callbacks = TrayCallbacks {
        on_low_battery: Box::new(|name, level| {
            platform::toast::send_low_battery_toast(name, level);
        }),
        is_autostart: Box::new(platform::autostart::is_autostart_enabled),
        on_toggle_autostart: Box::new(|enable| {
            platform::autostart::set_autostart_enabled(enable)?;
            Ok(platform::autostart::is_autostart_enabled())
        }),
        on_check_update: Box::new(move |trigger| {
            spawn_update_check(
                trigger,
                update_tx.clone(),
                Some(Arc::clone(&wake_update_ev)),
            );
        }),
        on_update_event: Box::new(|event| match &event.result {
            Ok(UpdateCheckOutcome::UpdateAvailable(info)) => {
                platform::toast::send_update_available_toast(
                    wirebatt::app_version(),
                    &info.tag_name,
                    &info.release_url,
                );
            }
            Ok(UpdateCheckOutcome::UpToDate { current_version })
                if event.trigger == UpdateCheckTrigger::Manual =>
            {
                platform::toast::send_update_up_to_date_toast(current_version);
            }
            Ok(UpdateCheckOutcome::UpToDate { .. }) => {}
            Err(err) => {
                wirebatt::log_warn!("update check failed: {err}");
                if event.trigger == UpdateCheckTrigger::Manual {
                    platform::toast::send_update_error_toast();
                }
            }
        }),
        on_open_url: Box::new(|url| {
            if let Err(err) = platform::update::open_release_url(url) {
                wirebatt::log_warn!("failed to open release URL {url}: {err}");
            }
        }),
    };

    let result = run_tray(
        &handle,
        config_path,
        config,
        callbacks,
        wake_event,
        update_rx,
    );
    if let Some(monitor) = bt_monitor {
        monitor.stop();
    }
    if let Some(listener) = hotplug_listener {
        listener.stop();
    }
    handle.shutdown();

    if let Err(err) = result {
        wirebatt::log_error!("tray loop exited with error: {err}");
        return ExitCode::from(1);
    }
    ExitCode::SUCCESS
}
