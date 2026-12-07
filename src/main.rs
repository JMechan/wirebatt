#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::process::ExitCode;

use tracing_subscriber::EnvFilter;
use wirebatt::config::{load_from_path, resolve_config_path};
use wirebatt::core::manager::{spawn_manager, ManagerEvent, UiCommand};
use wirebatt::core::model::format_watch_line;
use wirebatt::devices::build_default_registry;
use wirebatt::platform;
use wirebatt::platform::device_notify::DeviceNotifyListener;
use wirebatt::protocols::hid_vendor::HidBusScanner;
use wirebatt::ui::tray::{run_tray, TrayCallbacks};
use wirebatt::{diag, parse_args, usage_text, CliMode, FileConfigBackend, LiveDiagBackend};

fn init_tracing() {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("warn"));
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .try_init();
}

fn run_watch() -> ExitCode {
    let config_path = resolve_config_path();
    let config = load_from_path(&config_path);
    let registry = build_default_registry(&config);
    let handle = spawn_manager(
        HidBusScanner::new(),
        registry,
        config,
        FileConfigBackend::new(config_path),
        LiveDiagBackend,
    );

    let cmd_tx = handle.command_sender();
    if let Err(err) = ctrlc::set_handler(move || {
        let _ = cmd_tx.send(UiCommand::Shutdown);
    }) {
        tracing::warn!("failed to install Ctrl-C handler: {err}");
    }

    println!("WireBatt --watch started. Press Ctrl+C to exit.");
    while let Ok(event) = handle.events().recv() {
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
                    "[config] poll={}s alert={} ({}%)",
                    cfg.general.poll_interval_secs,
                    cfg.notification.low_battery_enabled,
                    cfg.notification.low_battery_threshold
                );
            }
            ManagerEvent::DiagExported(res) => {
                println!("[diag] exported: {res:?}");
            }
        }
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

    init_tracing();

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
            println!("wirebatt {}", env!("CARGO_PKG_VERSION"));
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
    let registry = build_default_registry(&config);
    let handle = spawn_manager(
        HidBusScanner::new(),
        registry,
        config.clone(),
        FileConfigBackend::new(config_path.clone()),
        LiveDiagBackend,
    );

    let hotplug_tx = handle.command_sender();
    let hotplug_listener = match DeviceNotifyListener::start(move || {
        let _ = hotplug_tx.send(UiCommand::HotplugDetected);
    }) {
        Ok(listener) => Some(listener),
        Err(err) => {
            tracing::warn!("failed to start USB hotplug listener: {err}");
            None
        }
    };

    let callbacks = TrayCallbacks {
        on_low_battery: Box::new(|name, level| {
            platform::toast::send_low_battery_toast(name, level);
        }),
        is_autostart: Box::new(platform::autostart::is_autostart_enabled),
        on_toggle_autostart: Box::new(|enable| {
            platform::autostart::set_autostart_enabled(enable)?;
            Ok(platform::autostart::is_autostart_enabled())
        }),
    };

    let result = run_tray(&handle, config_path, config, callbacks);
    if let Some(listener) = hotplug_listener {
        listener.stop();
    }
    handle.shutdown();

    if let Err(err) = result {
        tracing::error!("tray loop exited with error: {err}");
        return ExitCode::from(1);
    }
    ExitCode::SUCCESS
}
