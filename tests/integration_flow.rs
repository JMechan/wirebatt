//! End-to-end integration tests wiring config persistence, device drivers, and background manager.

use std::collections::VecDeque;
use std::fs;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use wirebatt::config::{load_strict, parse_toml_str, save_atomic};
use wirebatt::core::bus::{BusScanner, HidDeviceInfo};
use wirebatt::core::manager::{spawn_manager, DiagBackend, ManagerEvent, UiCommand};
use wirebatt::core::model::{BatteryLevel, DeviceError, PowerState};
use wirebatt::core::provider::ProviderRegistry;
use wirebatt::devices::atk::{AtkProvider, TransportFactory};
use wirebatt::devices::leadjoy::{LeadJoyXInputProvider, XInputScannerFn};
use wirebatt::protocols::hid_vendor::HidTransport;
use wirebatt::protocols::xinput::{XInputBatteryType, XInputSlotInfo};
use wirebatt::FileConfigBackend;

struct MockBus {
    devices: Vec<HidDeviceInfo>,
}

impl BusScanner for MockBus {
    fn scan(&self) -> Result<Vec<HidDeviceInfo>, DeviceError> {
        Ok(self.devices.clone())
    }
}

struct SequenceTransport {
    packets: Arc<Mutex<VecDeque<Vec<u8>>>>,
}

impl HidTransport for SequenceTransport {
    fn write_and_read(
        &mut self,
        _request: &[u8],
        response: &mut [u8],
        _timeout_ms: i32,
    ) -> Result<usize, DeviceError> {
        let mut guard = self.packets.lock().expect("lock packets");
        if let Some(pkt) = guard.pop_front() {
            let n = pkt.len().min(response.len());
            response[..n].copy_from_slice(&pkt[..n]);
            Ok(n)
        } else {
            Err(DeviceError::Timeout)
        }
    }
}

struct NoopDiag;
impl DiagBackend for NoopDiag {
    fn export(&mut self, _path: &Path) -> Result<(), String> {
        Ok(())
    }
}

#[test]
fn end_to_end_polling_sleep_debounce_low_battery_and_config_save() {
    let temp_dir = std::env::temp_dir().join(format!("wirebatt_e2e_{}", std::process::id()));
    let cfg_path = temp_dir.join("config.toml");

    let initial_toml = r#"
[general]
poll_interval_secs = 60
fast_poll_interval_secs = 5

[notification]
low_battery_enabled = true
low_battery_threshold = 20
hysteresis_percent = 5

[aliases]
"373b:1216" = "我的 ATK A9 Plus"
"xinput:slot:0" = "LeadJoy Xeno Pro"
"#;

    let config = parse_toml_str(initial_toml).expect("parse initial config");
    save_atomic(&cfg_path, &config).expect("save initial config");

    let packets = Arc::new(Mutex::new(VecDeque::from(vec![
        // 1. Initial poll: 82%
        vec![
            0x08, 0x04, 0, 0, 0, 0, 82, 0, 0x0F, 0xA0, 0, 0, 0, 0, 0, 0, 0,
        ],
        // 2. Sleep anomalous 0%: must preserve 82% & Sleeping, no alert
        vec![0x08, 0x04, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0],
        // 3. Wake & drop to 18%: triggers low battery alert once
        vec![
            0x08, 0x04, 0, 0, 0, 0, 18, 0, 0x0E, 0x74, 0, 0, 0, 0, 0, 0, 0,
        ],
        // 4. Slight oscillation to 19%: suppressed by hysteresis
        vec![
            0x08, 0x04, 0, 0, 0, 0, 19, 0, 0x0E, 0x7E, 0, 0, 0, 0, 0, 0, 0,
        ],
    ])));

    let packets_clone = Arc::clone(&packets);
    let factory: TransportFactory = Arc::new(move |_path| {
        Ok(Box::new(SequenceTransport {
            packets: Arc::clone(&packets_clone),
        }))
    });

    let xinput_scanner: XInputScannerFn = Arc::new(|| {
        vec![XInputSlotInfo {
            user_index: 0,
            battery_type: XInputBatteryType::Wired,
            level: BatteryLevel::Unknown,
        }]
    });

    let mut registry = ProviderRegistry::new();
    registry.register(Box::new(AtkProvider::with_factory(&config, factory)));
    registry.register(Box::new(LeadJoyXInputProvider::with_scanner(
        &config,
        xinput_scanner,
    )));

    let scanner = MockBus {
        devices: vec![HidDeviceInfo {
            path: "mock://atk/a9".to_owned(),
            vendor_id: 0x373B,
            product_id: 0x1216,
            usage_page: 0xFF02,
            usage: 0x0002,
            interface_number: 2,
            manufacturer: Some("ATK".to_owned()),
            product: Some("ATK A9 Plus".to_owned()),
            serial_number: None,
        }],
    };

    let handle = spawn_manager(
        scanner,
        registry,
        config,
        FileConfigBackend::new(cfg_path.clone()),
        NoopDiag,
    );

    // 1. Initial DevicesUpdated (ATK 82% + LeadJoy Unknown)
    let ev1 = handle
        .events()
        .recv_timeout(Duration::from_secs(2))
        .expect("initial update");
    match ev1 {
        ManagerEvent::DevicesUpdated(devs) => {
            assert_eq!(devs.len(), 2);
            let atk = devs
                .iter()
                .find(|d| d.id == "atk:373b:1216")
                .expect("atk device present");
            let lj = devs
                .iter()
                .find(|d| d.id == "xinput:slot:0")
                .expect("leadjoy device present");
            assert_eq!(atk.name, "我的 ATK A9 Plus");
            assert_eq!(atk.level, BatteryLevel::Percent(82));
            assert_eq!(lj.name, "LeadJoy Xeno Pro");
            assert_eq!(lj.level, BatteryLevel::Unknown);
        }
        other => panic!("expected DevicesUpdated, got {other:?}"),
    }

    // 2. Refresh -> sleeping 0% debounce keeps 82%
    handle.send(UiCommand::RefreshNow).expect("refresh 2");
    let ev2 = handle
        .events()
        .recv_timeout(Duration::from_secs(2))
        .expect("sleep update");
    match ev2 {
        ManagerEvent::DevicesUpdated(devs) => {
            let atk = devs
                .iter()
                .find(|d| d.id == "atk:373b:1216")
                .expect("atk device present");
            assert_eq!(atk.level, BatteryLevel::Percent(82));
            assert_eq!(atk.state, PowerState::Sleeping);
        }
        other => panic!("expected sleeping DevicesUpdated, got {other:?}"),
    }

    // 3. Refresh -> drops to 18%, emits DevicesUpdated + LowBatteryTriggered
    handle.send(UiCommand::RefreshNow).expect("refresh 3");
    let mut got_18 = false;
    let mut got_alert = false;
    for _ in 0..2 {
        let ev = handle
            .events()
            .recv_timeout(Duration::from_secs(2))
            .expect("drop 18 event");
        match ev {
            ManagerEvent::DevicesUpdated(devs)
                if devs
                    .iter()
                    .any(|d| d.id == "atk:373b:1216" && d.level == BatteryLevel::Percent(18)) =>
            {
                got_18 = true
            }
            ManagerEvent::LowBatteryTriggered {
                device_name,
                level: BatteryLevel::Percent(18),
                ..
            } if device_name == "我的 ATK A9 Plus" => got_alert = true,
            _ => {}
        }
    }
    assert!(got_18 && got_alert);

    // 4. Refresh -> 19% suppressed (only DevicesUpdated, no second alert)
    handle.send(UiCommand::RefreshNow).expect("refresh 4");
    let ev4 = handle
        .events()
        .recv_timeout(Duration::from_secs(2))
        .expect("oscillation 19");
    assert!(matches!(ev4, ManagerEvent::DevicesUpdated(_)));

    // 5. Update polling interval -> persists atomically to config.toml
    handle
        .send(UiCommand::SetPollInterval(30))
        .expect("set poll interval");
    let ev5 = handle
        .events()
        .recv_timeout(Duration::from_secs(2))
        .expect("config saved");
    assert!(matches!(
        ev5,
        ManagerEvent::ConfigSaved(c) if c.general.poll_interval_secs == 30
    ));

    let persisted = load_strict(&cfg_path).expect("reload saved config");
    assert_eq!(persisted.general.poll_interval_secs, 30);

    handle.shutdown();
    let _ = fs::remove_dir_all(&temp_dir);
}
