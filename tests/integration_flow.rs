//! End-to-end integration tests wiring config persistence, device drivers, and background manager.

use std::collections::VecDeque;
use std::fs;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use wirebatt::config::{load_strict, parse_toml_str, save_atomic};
use wirebatt::core::bus::{BusScanner, HidDeviceInfo};
use wirebatt::core::manager::{spawn_manager, DiagBackend, ManagerEvent, UiCommand};
use wirebatt::core::model::{BatteryLevel, ConnectionType, DeviceError, DeviceType, PowerState};
use wirebatt::core::provider::ProviderRegistry;
use wirebatt::devices::atk::{AtkProvider, TransportFactory};
use wirebatt::devices::bluetooth::{BleBatteryReaderFn, BluetoothProvider, BluetoothScannerFn};
use wirebatt::devices::leadjoy::{LeadJoyXInputProvider, XInputScannerFn};
use wirebatt::platform::bluetooth_notify::BluetoothPushRegistry;
use wirebatt::protocols::bluetooth::{
    BluetoothBatterySource, BluetoothDeviceInfo, BluetoothTransportKind,
};
use wirebatt::protocols::hid_vendor::HidTransport;
use wirebatt::protocols::xinput::{XInputBatteryType, XInputSlotInfo};
use wirebatt::ui::icon::{render_tray_icon_rgba, select_icon_state, IconTone, TaskbarTheme};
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

    // 6. Disable startup update check -> persists atomically to config.toml
    handle
        .send(UiCommand::SetUpdateCheckEnabled(false))
        .expect("disable update check");
    let ev6 = handle
        .events()
        .recv_timeout(Duration::from_secs(2))
        .expect("update config saved");
    assert!(matches!(
        ev6,
        ManagerEvent::ConfigSaved(c) if !c.update.check_on_startup
    ));

    let persisted = load_strict(&cfg_path).expect("reload saved update config");
    assert!(!persisted.update.check_on_startup);

    handle.shutdown();
    let _ = fs::remove_dir_all(&temp_dir);
}

#[test]
fn bluetooth_provider_manager_and_lowest_battery_ring_icon_flow() {
    let temp_dir = std::env::temp_dir().join(format!("wirebatt_bt_e2e_{}", std::process::id()));
    let cfg_path = temp_dir.join("config.toml");

    let config = parse_toml_str(
        r#"
[notification]
low_battery_enabled = true
low_battery_threshold = 20
hysteresis_percent = 5

[bluetooth]
enabled = true
"#,
    )
    .expect("parse bt config");
    save_atomic(&cfg_path, &config).expect("save bt config");

    let packets = Arc::new(Mutex::new(VecDeque::from(vec![
        vec![
            0x08, 0x04, 0, 0, 0, 0, 70, 0, 0x0F, 0xA0, 0, 0, 0, 0, 0, 0, 0,
        ],
        vec![
            0x08, 0x04, 0, 0, 0, 0, 70, 0, 0x0F, 0xA0, 0, 0, 0, 0, 0, 0, 0,
        ],
        vec![
            0x08, 0x04, 0, 0, 0, 0, 70, 0, 0x0F, 0xA0, 0, 0, 0, 0, 0, 0, 0,
        ],
    ])));
    let packets_clone = Arc::clone(&packets);
    let factory: TransportFactory = Arc::new(move |_| {
        Ok(Box::new(SequenceTransport {
            packets: Arc::clone(&packets_clone),
        }))
    });

    let bt_cycles = Arc::new(Mutex::new(VecDeque::from(vec![
        // 1. Connected headset at 35%
        vec![BluetoothDeviceInfo {
            mac: "aabbccddeeff".to_owned(),
            name: "Sony WH-1000XM5".to_owned(),
            transport: BluetoothTransportKind::Classic,
            connected: true,
            battery_percent: Some(35),
            battery_source: Some(BluetoothBatterySource::Pnp),
            class_of_device: Some(0x240404),
            ble_appearance: None,
            ble_device_id: None,
        }],
        // 2. Drops to 18% -> triggers low battery alert
        vec![BluetoothDeviceInfo {
            mac: "aabbccddeeff".to_owned(),
            name: "Sony WH-1000XM5".to_owned(),
            transport: BluetoothTransportKind::Classic,
            connected: true,
            battery_percent: Some(18),
            battery_source: Some(BluetoothBatterySource::Pnp),
            class_of_device: Some(0x240404),
            ble_appearance: None,
            ble_device_id: None,
        }],
        // 3. Disconnected -> pruned automatically
        Vec::new(),
    ])));
    let bt_cycles_clone = Arc::clone(&bt_cycles);
    let bt_scanner: BluetoothScannerFn = Arc::new(move || {
        bt_cycles_clone
            .lock()
            .expect("lock bt cycles")
            .pop_front()
            .unwrap_or_default()
    });
    let ble_reader: BleBatteryReaderFn = Arc::new(|_| Ok(None));

    let mut registry = ProviderRegistry::new();
    registry.register(Box::new(AtkProvider::with_factory(&config, factory)));
    registry.register(Box::new(BluetoothProvider::with_scanners(
        &config, bt_scanner, ble_reader,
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
        config.clone(),
        FileConfigBackend::new(cfg_path),
        NoopDiag,
    );

    // 1. Initial poll: ATK 70% + BT Headset 35% -> lowest icon is Headset 35% Normal
    let ev1 = handle
        .events()
        .recv_timeout(Duration::from_secs(2))
        .expect("initial bt update");
    let devs1 = match ev1 {
        ManagerEvent::DevicesUpdated(devs) => devs,
        other => panic!("expected DevicesUpdated, got {other:?}"),
    };
    assert_eq!(devs1.len(), 2);
    let bt_dev = devs1
        .iter()
        .find(|d| d.id == "bt:aabbccddeeff")
        .expect("bt device present");
    assert_eq!(bt_dev.connection, ConnectionType::BluetoothClassic);
    assert_eq!(bt_dev.device_type, DeviceType::Headset);

    let icon1 = select_icon_state(&devs1, config.notification.low_battery_threshold);
    assert_eq!(icon1.device_type, DeviceType::Headset);
    assert_eq!(icon1.fill_percent, 35);
    assert_eq!(icon1.tone, IconTone::Normal);
    let (rgba1, w1, h1) = render_tray_icon_rgba(icon1, TaskbarTheme::Dark);
    assert_eq!((w1, h1, rgba1.len()), (64, 64, 64 * 64 * 4));

    // 2. Refresh -> BT Headset drops to 18% -> LowBatteryTriggered + IconTone::Low
    handle.send(UiCommand::RefreshNow).expect("refresh bt 18");
    let mut devs2_opt = None;
    let mut got_bt_alert = false;
    for _ in 0..2 {
        match handle
            .events()
            .recv_timeout(Duration::from_secs(2))
            .expect("bt drop event")
        {
            ManagerEvent::DevicesUpdated(devs) => devs2_opt = Some(devs),
            ManagerEvent::LowBatteryTriggered {
                device_id,
                level: BatteryLevel::Percent(18),
                ..
            } if device_id == "bt:aabbccddeeff" => got_bt_alert = true,
            _ => {}
        }
    }
    assert!(got_bt_alert);
    let devs2 = devs2_opt.expect("devs2 present");
    let icon2 = select_icon_state(&devs2, config.notification.low_battery_threshold);
    assert_eq!(icon2.device_type, DeviceType::Headset);
    assert_eq!(icon2.fill_percent, 18);
    assert_eq!(icon2.tone, IconTone::Low);

    // 3. Refresh -> BT Headset disconnects -> pruned, icon falls back to ATK Mouse 70%
    handle
        .send(UiCommand::RefreshNow)
        .expect("refresh bt disconnect");
    let ev3 = handle
        .events()
        .recv_timeout(Duration::from_secs(2))
        .expect("bt disconnect update");
    let devs3 = match ev3 {
        ManagerEvent::DevicesUpdated(devs) => devs,
        other => panic!("expected DevicesUpdated, got {other:?}"),
    };
    assert_eq!(devs3.len(), 1);
    let icon3 = select_icon_state(&devs3, config.notification.low_battery_threshold);
    assert_eq!(icon3.device_type, DeviceType::Mouse);
    assert_eq!(icon3.fill_percent, 70);
    assert_eq!(icon3.tone, IconTone::Normal);

    handle.shutdown();
    let _ = fs::remove_dir_all(&temp_dir);
}

#[test]
fn hybrid_push_bluetooth_and_polled_atk_flow_updates_alert_and_ring_icon() {
    let temp_dir = std::env::temp_dir().join(format!("wirebatt_hybrid_e2e_{}", std::process::id()));
    let cfg_path = temp_dir.join("config.toml");

    let config = parse_toml_str(
        r#"
[notification]
low_battery_enabled = true
low_battery_threshold = 20
hysteresis_percent = 5

[bluetooth]
enabled = true
"#,
    )
    .expect("parse hybrid config");
    save_atomic(&cfg_path, &config).expect("save hybrid config");

    let packets = Arc::new(Mutex::new(VecDeque::from(vec![vec![
        0x08, 0x04, 0, 0, 0, 0, 75, 0, 0x0F, 0xA0, 0, 0, 0, 0, 0, 0, 0,
    ]])));
    let packets_clone = Arc::clone(&packets);
    let factory: TransportFactory = Arc::new(move |_| {
        Ok(Box::new(SequenceTransport {
            packets: Arc::clone(&packets_clone),
        }))
    });

    let bt_push = Arc::new(BluetoothPushRegistry::new());
    bt_push.set_pnp_watcher_active(true);
    bt_push.set_ble_notify_active("112233445566", true);

    let bt_scanner: BluetoothScannerFn = Arc::new(|| {
        vec![BluetoothDeviceInfo {
            mac: "112233445566".to_owned(),
            name: "BLE Push Mouse".to_owned(),
            transport: BluetoothTransportKind::Ble,
            connected: true,
            battery_percent: Some(65),
            battery_source: Some(BluetoothBatterySource::BleGatt),
            class_of_device: None,
            ble_appearance: Some(0x03C2),
            ble_device_id: Some("ble#112233445566".to_owned()),
        }]
    });
    let ble_reader: BleBatteryReaderFn = Arc::new(|_| Ok(Some(65)));

    let mut registry = ProviderRegistry::new();
    registry.register(Box::new(AtkProvider::with_factory(&config, factory)));
    registry.register(Box::new(BluetoothProvider::with_scanners_and_push(
        &config,
        bt_scanner,
        ble_reader,
        Arc::clone(&bt_push),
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
        config.clone(),
        FileConfigBackend::with_bt_push(cfg_path, bt_push),
        NoopDiag,
    );

    // 1. Initial discovery: ATK 75% (PollRequired) + BLE Push Mouse 65% (PushCapable)
    let ev1 = handle
        .events()
        .recv_timeout(Duration::from_secs(2))
        .expect("initial hybrid update");
    let devs1 = match ev1 {
        ManagerEvent::DevicesUpdated(devs) => devs,
        other => panic!("expected DevicesUpdated, got {other:?}"),
    };
    assert_eq!(devs1.len(), 2);
    let icon1 = select_icon_state(&devs1, config.notification.low_battery_threshold);
    assert_eq!(icon1.fill_percent, 65);
    assert_eq!(icon1.tone, IconTone::Normal);

    // 2. Push event drops BLE mouse to 14% -> immediate update + alert + Low ring icon
    handle
        .send(UiCommand::BatteryPushUpdate {
            device_id: "bt:112233445566".to_owned(),
            level: BatteryLevel::Percent(14),
        })
        .expect("push low battery");

    let mut devs2_opt = None;
    let mut got_alert = false;
    for _ in 0..2 {
        match handle
            .events()
            .recv_timeout(Duration::from_secs(2))
            .expect("push drop event")
        {
            ManagerEvent::DevicesUpdated(devs) => devs2_opt = Some(devs),
            ManagerEvent::LowBatteryTriggered {
                device_id,
                level: BatteryLevel::Percent(14),
                ..
            } if device_id == "bt:112233445566" => got_alert = true,
            _ => {}
        }
    }
    assert!(got_alert);
    let devs2 = devs2_opt.expect("devs2 present");
    let icon2 = select_icon_state(&devs2, config.notification.low_battery_threshold);
    assert_eq!(icon2.device_type, DeviceType::Mouse);
    assert_eq!(icon2.fill_percent, 14);
    assert_eq!(icon2.tone, IconTone::Low);

    handle.shutdown();
    let _ = fs::remove_dir_all(&temp_dir);
}

#[test]
fn multi_vendor_hid_protocols_flow() {
    use wirebatt::devices::corsair::CorsairProvider;
    use wirebatt::devices::hyperx::HyperXProvider;
    use wirebatt::devices::logitech::LogitechProvider;
    use wirebatt::devices::playstation::PlayStationProvider;
    use wirebatt::devices::razer::RazerProvider;
    use wirebatt::devices::steelseries::SteelSeriesProvider;
    use wirebatt::protocols::razer_feature::{compute_crc, REPORT_LEN as RAZER_REPORT_LEN};

    struct MultiVendorMock {
        path: String,
        replies: Mutex<VecDeque<Vec<u8>>>,
        razer_last: Option<[u8; RAZER_REPORT_LEN]>,
    }

    fn razer_reply(
        status: u8,
        tid: u8,
        class: u8,
        cmd_id: u8,
        data_size: u8,
        args: &[u8],
    ) -> [u8; RAZER_REPORT_LEN] {
        let mut payload = [0u8; 90];
        payload[0] = status;
        payload[1] = tid;
        payload[5] = data_size;
        payload[6] = class;
        payload[7] = cmd_id;
        payload[8..8 + args.len()].copy_from_slice(args);
        payload[88] = compute_crc(&payload);
        let mut full = [0u8; RAZER_REPORT_LEN];
        full[1..].copy_from_slice(&payload);
        full
    }

    impl HidTransport for MultiVendorMock {
        fn write_and_read(
            &mut self,
            _request: &[u8],
            response: &mut [u8],
            _timeout_ms: i32,
        ) -> Result<usize, DeviceError> {
            let pkt = self
                .replies
                .lock()
                .expect("lock")
                .pop_front()
                .ok_or(DeviceError::Timeout)?;
            let n = pkt.len().min(response.len());
            response[..n].copy_from_slice(&pkt[..n]);
            Ok(n)
        }

        fn write_only(&mut self, _request: &[u8]) -> Result<(), DeviceError> {
            Ok(())
        }

        fn read_next(
            &mut self,
            response: &mut [u8],
            _timeout_ms: i32,
        ) -> Result<usize, DeviceError> {
            if self.path.contains("dualsense") {
                let mut f = vec![0u8; 64];
                f[0] = 0x01;
                f[53] = 0x01; // 15% discharging (status=0, level=1) -> triggers low battery alert
                response[..f.len()].copy_from_slice(&f);
                return Ok(f.len());
            }
            let pkt = self
                .replies
                .lock()
                .expect("lock")
                .pop_front()
                .ok_or(DeviceError::Timeout)?;
            let n = pkt.len().min(response.len());
            response[..n].copy_from_slice(&pkt[..n]);
            Ok(n)
        }

        fn send_feature_report(&mut self, data: &[u8]) -> Result<(), DeviceError> {
            let tid = data[2];
            let class = data[7];
            let cmd = data[8];
            self.razer_last = if class == 0x00 && cmd == 0xBF {
                Some(razer_reply(0x05, tid, class, cmd, 0x31, &[]))
            } else if tid == 0x1F && class == 0x07 && cmd == 0x80 {
                Some(razer_reply(0x02, tid, class, cmd, 0x02, &[0, 204])) // 80%
            } else if tid == 0x1F && class == 0x07 && cmd == 0x84 {
                Some(razer_reply(0x02, tid, class, cmd, 0x02, &[0, 1])) // charging
            } else {
                Some(razer_reply(0x05, tid, class, cmd, data[6], &[]))
            };
            Ok(())
        }

        fn get_feature_report(&mut self, buf: &mut [u8]) -> Result<usize, DeviceError> {
            let reply = self.razer_last.take().ok_or(DeviceError::Timeout)?;
            buf[..RAZER_REPORT_LEN].copy_from_slice(&reply);
            Ok(RAZER_REPORT_LEN)
        }

        fn flush_input(&mut self) {}
    }

    let factory: TransportFactory = Arc::new(|path| {
        let replies = if path.contains("logitech") {
            let mut q = VecDeque::new();
            q.push_back(vec![0x11, 0x01, 0x00, 0x1A, 4, 2, 0x5A]); // slot 1 ping
            q.push_back(vec![0x11, 0x01, 0x00, 0x0A, 0x03, 0, 0]); // DEVICE_NAME idx
            q.push_back(vec![0x11, 0x01, 0x03, 0x0A, 5, 0, 0]); // name len 5
            q.push_back(vec![
                0x11, 0x01, 0x03, 0x1A, b'G', b'P', b'X', b' ', b'2', 0,
            ]);
            q.push_back(vec![0x11, 0x01, 0x03, 0x2A, 0x03, 0, 0]); // Mouse
            q.push_back(vec![0x11, 0x01, 0x00, 0x0A, 0x00, 0, 0]); // no DEVICE_INFO
            q.push_back(vec![0x11, 0x01, 0x00, 0x0A, 0x06, 0, 0]); // UNIFIED_BATTERY idx
            q.push_back(vec![0x11, 0x01, 0x06, 0x1A, 90, 0x04, 0]); // 90% discharging
            for slot in 2..=6u8 {
                q.push_back(vec![0x10, slot, 0x8F, 0x00, 0x1A, 0x09, 0]);
            }
            q
        } else if path.contains("steelseries") {
            VecDeque::from(vec![vec![0x00, 0x00, 3, 0x03]]) // Nova 7 discrete 3 -> 75%
        } else if path.contains("corsair") {
            VecDeque::from(vec![vec![0xC9, 0x64, 60, 0x00, 0x01]]) // Void 60%
        } else if path.contains("hyperx") {
            VecDeque::from(vec![
                vec![0x66, 0x82, 0x01, 0, 0],
                vec![0x66, 0x8A, 0x00, 0, 0],
                vec![0x66, 0x89, 0x0F, 0xA0, 48],
            ])
        } else {
            VecDeque::new()
        };
        Ok(Box::new(MultiVendorMock {
            path: path.to_owned(),
            replies: Mutex::new(replies),
            razer_last: None,
        }))
    });

    let config = parse_toml_str(
        r#"
[notification]
low_battery_enabled = true
low_battery_threshold = 20
hysteresis_percent = 5
"#,
    )
    .expect("config");

    let mut registry = ProviderRegistry::new();
    registry.register(Box::new(LogitechProvider::with_factory(
        &config,
        Arc::clone(&factory),
    )));
    registry.register(Box::new(RazerProvider::with_factory(
        &config,
        Arc::clone(&factory),
    )));
    registry.register(Box::new(PlayStationProvider::with_factory(
        &config,
        Arc::clone(&factory),
    )));
    registry.register(Box::new(SteelSeriesProvider::with_factory(
        &config,
        Arc::clone(&factory),
    )));
    registry.register(Box::new(CorsairProvider::with_factory(
        &config,
        Arc::clone(&factory),
    )));
    registry.register(Box::new(HyperXProvider::with_factory(&config, factory)));

    let scanner = MockBus {
        devices: vec![
            HidDeviceInfo {
                path: r"mock://logitech/hid#vid_046d&pid_c547&mi_02&col02#8&1&0&0001#{guid}"
                    .to_owned(),
                vendor_id: 0x046D,
                product_id: 0xC547,
                usage_page: 0xFF00,
                usage: 0x0002,
                interface_number: 2,
                manufacturer: Some("Logitech".to_owned()),
                product: Some("USB Receiver".to_owned()),
                serial_number: None,
            },
            HidDeviceInfo {
                path: "mock://razer/viper".to_owned(),
                vendor_id: 0x1532,
                product_id: 0x00A6,
                usage_page: 0xFF00,
                usage: 0x0001,
                interface_number: 0,
                manufacturer: Some("Razer".to_owned()),
                product: Some("Razer Viper V2 Pro Wireless Receiver".to_owned()),
                serial_number: None,
            },
            HidDeviceInfo {
                path: "mock://dualsense/usb".to_owned(),
                vendor_id: 0x054C,
                product_id: 0x0CE6,
                usage_page: 0x0001,
                usage: 0x0005,
                interface_number: 3,
                manufacturer: Some("Sony".to_owned()),
                product: Some("DualSense".to_owned()),
                serial_number: None,
            },
            HidDeviceInfo {
                path: "mock://steelseries/nova7".to_owned(),
                vendor_id: 0x1038,
                product_id: 0x2202,
                usage_page: 0xFFC0,
                usage: 0x0001,
                interface_number: 3,
                manufacturer: Some("SteelSeries".to_owned()),
                product: Some("Arctis Nova 7".to_owned()),
                serial_number: None,
            },
            HidDeviceInfo {
                path: "mock://corsair/void".to_owned(),
                vendor_id: 0x1B1C,
                product_id: 0x0A55,
                usage_page: 0xFFC5,
                usage: 0x0001,
                interface_number: 3,
                manufacturer: Some("Corsair".to_owned()),
                product: Some("CORSAIR VOID ELITE".to_owned()),
                serial_number: None,
            },
            HidDeviceInfo {
                path: "mock://hyperx/cloud3".to_owned(),
                vendor_id: 0x03F0,
                product_id: 0x0FCC,
                usage_page: 0xFF13,
                usage: 0x0001,
                interface_number: 3,
                manufacturer: Some("HP".to_owned()),
                product: Some("HyperX Cloud III Wireless".to_owned()),
                serial_number: None,
            },
        ],
    };

    let temp_dir = std::env::temp_dir().join(format!("wirebatt_multi_e2e_{}", std::process::id()));
    let cfg_path = temp_dir.join("config.toml");
    save_atomic(&cfg_path, &config).expect("save config");

    let handle = spawn_manager(
        scanner,
        registry,
        config,
        FileConfigBackend::new(cfg_path),
        NoopDiag,
    );

    let mut devs_opt = None;
    let mut got_ps_low_alert = false;
    for _ in 0..2 {
        match handle
            .events()
            .recv_timeout(Duration::from_secs(3))
            .expect("event")
        {
            ManagerEvent::DevicesUpdated(devs) => devs_opt = Some(devs),
            ManagerEvent::LowBatteryTriggered {
                device_id,
                level: BatteryLevel::Percent(15),
                ..
            } if device_id == "ps:0ce6:usb" => got_ps_low_alert = true,
            _ => {}
        }
    }

    let devs = devs_opt.expect("devices updated");
    assert_eq!(devs.len(), 6);
    assert!(devs
        .iter()
        .any(|d| d.id == "logi:c547:1" && d.level == BatteryLevel::Percent(90)));
    assert!(devs.iter().any(|d| d.id == "razer:00a6"
        && d.level == BatteryLevel::Percent(80)
        && d.state == PowerState::Charging));
    assert!(devs
        .iter()
        .any(|d| d.id == "ps:0ce6:usb" && d.level == BatteryLevel::Percent(15)));
    assert!(devs
        .iter()
        .any(|d| d.id == "steelseries:2202" && d.level == BatteryLevel::Percent(75)));
    assert!(devs
        .iter()
        .any(|d| d.id == "corsair:0a55" && d.level == BatteryLevel::Percent(60)));
    assert!(devs
        .iter()
        .any(|d| d.id == "hyperx:0fcc" && d.level == BatteryLevel::Percent(48)));
    assert!(got_ps_low_alert);

    handle.shutdown();
    let _ = fs::remove_dir_all(&temp_dir);
}
