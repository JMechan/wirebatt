//! Hardware diagnostics tool (`wirebatt --diag`) for HID topology, ATK/GameSir/LeadJoy probes, Bluetooth, and XInput.

use std::fmt::Write as _;
use std::fs;
use std::path::Path;

use hidapi::HidApi;

use crate::core::bus::{BusScanner, HidDeviceInfo};
use crate::protocols::bluetooth::{
    format_mac_colon, infer_device_type, scan_bluetooth_devices, BluetoothDeviceInfo,
};
use crate::protocols::hid_vendor::{
    format_hex, open_hid_by_path, with_hid_api, HidBusScanner, HidTransport, DEFAULT_HID_TIMEOUT_MS,
};
use crate::protocols::xinput::{scan_xinput_slots, XInputSlotInfo};
use crate::protocols::{compx_nordic52, compx_nordic54, gamesir_sapjoy, leadjoy_zhiwan};

/// Known vendor IDs for ATK / VGN / MADLIONS receivers.
const ATK_VIDS: [u16; 2] = [0x373B, 0x3554];
/// Known vendor IDs for GameSir SapJoy receivers.
const GAMESIR_VIDS: [u16; 1] = [0x3537];
/// Known vendor IDs for LeadJoy / LiteEMF receivers.
const LEADJOY_VIDS: [u16; 2] = [0x2DC8, 0x4131];

/// Result of probing a candidate vendor HID collection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AtkProbeOutcome {
    pub protocol_label: String,
    pub vid: u16,
    pub pid: u16,
    pub usage_page: u16,
    pub usage: u16,
    pub path: String,
    pub report_descriptor_hex: Option<String>,
    pub request_hex: String,
    pub raw_response_hex: Option<String>,
    pub parsed_summary: Option<String>,
    pub error: Option<String>,
}

/// Classifies a HID interface for diagnostic highlighting.
pub fn classify_suspect(info: &HidDeviceInfo) -> Option<&'static str> {
    let name_lower = format!(
        "{} {}",
        info.manufacturer.as_deref().unwrap_or_default(),
        info.product.as_deref().unwrap_or_default()
    )
    .to_ascii_lowercase();

    let is_atk = ATK_VIDS.contains(&info.vendor_id)
        || name_lower.contains("atk")
        || name_lower.contains("vgn")
        || name_lower.contains("madlions");
    let is_gamesir = GAMESIR_VIDS.contains(&info.vendor_id)
        || name_lower.contains("gamesir")
        || name_lower.contains("tarantula");
    let is_leadjoy = LEADJOY_VIDS.contains(&info.vendor_id)
        || name_lower.contains("leadjoy")
        || name_lower.contains("xeno")
        || name_lower.contains("liteemf");
    let is_vendor = info.usage_page >= 0xFF00;

    if is_vendor {
        match info.vendor_id {
            0x046D => return Some("SUSPECT: Logitech HID++"),
            0x1532 => return Some("SUSPECT: Razer Vendor HID"),
            0x1038 => return Some("SUSPECT: SteelSeries Vendor HID"),
            0x1B1C => return Some("SUSPECT: Corsair Vendor HID"),
            0x03F0 | 0x0951 => return Some("SUSPECT: HyperX Vendor HID"),
            0x3710 => return Some("SUSPECT: Pulsar (Compx) Vendor HID"),
            0x3770 => return Some("SUSPECT: Kysona (Compx) Vendor HID"),
            _ => {}
        }
    }

    if crate::devices::playstation::is_playstation_gamepad_hid(info) {
        return Some("SUSPECT: PlayStation Controller");
    }

    match (is_atk, is_gamesir, is_leadjoy, is_vendor) {
        (true, _, _, true) => Some("SUSPECT: ATK + Vendor HID"),
        (true, _, _, false) => Some("SUSPECT: ATK"),
        (_, true, _, true) => Some("SUSPECT: GameSir + Vendor HID"),
        (_, true, _, false) => Some("SUSPECT: GameSir"),
        (_, _, true, true) => Some("SUSPECT: LeadJoy/LiteEMF + Vendor HID"),
        (_, _, true, false) => Some("SUSPECT: LeadJoy/LiteEMF"),
        (false, false, false, true) => Some("VENDOR HID (usage_page >= 0xFF00)"),
        (false, false, false, false) => None,
    }
}

/// Returns whether a HID interface should be probed as an ATK candidate.
pub fn is_atk_probe_candidate(info: &HidDeviceInfo) -> bool {
    let is_atk_collection = (info.usage_page == compx_nordic52::USAGE_PAGE
        && info.usage == compx_nordic52::USAGE)
        || (info.usage_page == compx_nordic54::USAGE_PAGE && info.usage == compx_nordic54::USAGE);
    let is_atk_vid_vendor = ATK_VIDS.contains(&info.vendor_id) && info.usage_page >= 0xFF00;
    is_atk_collection || is_atk_vid_vendor
}

/// Returns whether a HID interface should be inspected as a GameSir SapJoy (`0xFFA0`) interface.
pub fn is_gamesir_probe_candidate(info: &HidDeviceInfo) -> bool {
    let name_lower = format!(
        "{} {}",
        info.manufacturer.as_deref().unwrap_or_default(),
        info.product.as_deref().unwrap_or_default()
    )
    .to_ascii_lowercase();
    info.usage_page == gamesir_sapjoy::USAGE_PAGE
        && (GAMESIR_VIDS.contains(&info.vendor_id)
            || name_lower.contains("gamesir")
            || name_lower.contains("tarantula"))
}

/// Returns whether a HID interface should be inspected as a LeadJoy/LiteEMF vendor interface.
pub fn is_leadjoy_probe_candidate(info: &HidDeviceInfo) -> bool {
    let name_lower = format!(
        "{} {}",
        info.manufacturer.as_deref().unwrap_or_default(),
        info.product.as_deref().unwrap_or_default()
    )
    .to_ascii_lowercase();
    info.usage_page >= 0xFF00
        && info.usage_page != gamesir_sapjoy::USAGE_PAGE
        && (LEADJOY_VIDS.contains(&info.vendor_id)
            || name_lower.contains("leadjoy")
            || name_lower.contains("xeno")
            || name_lower.contains("liteemf"))
}

/// Formats a complete human-readable hardware diagnostic report.
pub fn format_report(
    hid_devices: &[HidDeviceInfo],
    probes: &[AtkProbeOutcome],
    xinput_slots: &[XInputSlotInfo],
    bluetooth_devices: &[BluetoothDeviceInfo],
) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "=== WireBatt Hardware Diagnostic Report ===");
    let _ = writeln!(out, "HID Interfaces Found: {}\n", hid_devices.len());

    for (idx, dev) in hid_devices.iter().enumerate() {
        let tag = classify_suspect(dev)
            .map(|t| format!("  [{t}]"))
            .unwrap_or_default();
        let _ = writeln!(
            out,
            "[{idx:02}] VID=0x{:04X} PID=0x{:04X} UsagePage=0x{:04X} Usage=0x{:04X} IF={}{}",
            dev.vendor_id, dev.product_id, dev.usage_page, dev.usage, dev.interface_number, tag
        );
        let _ = writeln!(
            out,
            "     Manufacturer: {} | Product: {} | Serial: {}",
            dev.manufacturer.as_deref().unwrap_or("-"),
            dev.product.as_deref().unwrap_or("-"),
            dev.serial_number.as_deref().unwrap_or("-")
        );
        let _ = writeln!(out, "     Path: {}", dev.path);
    }

    let _ = writeln!(out, "\n=== Vendor HID Probe Results ===");
    if probes.is_empty() {
        let _ = writeln!(
            out,
            "(No candidate ATK or LeadJoy vendor interfaces detected)"
        );
    } else {
        for probe in probes {
            let _ = writeln!(
                out,
                "[{}] VID=0x{:04X} PID=0x{:04X} UsagePage=0x{:04X} Usage=0x{:04X}",
                probe.protocol_label, probe.vid, probe.pid, probe.usage_page, probe.usage
            );
            let _ = writeln!(out, "  Path: {}", probe.path);
            if let Some(desc) = &probe.report_descriptor_hex {
                let _ = writeln!(out, "  Desc: {desc}");
            }
            if !probe.request_hex.is_empty() {
                let _ = writeln!(out, "  TX:   {}", probe.request_hex);
            }
            if let Some(rx) = &probe.raw_response_hex {
                let _ = writeln!(out, "  RX:   {rx}");
            }
            if let Some(summary) = &probe.parsed_summary {
                let _ = writeln!(out, "  Parsed: {summary}");
            }
            if let Some(err) = &probe.error {
                let _ = writeln!(out, "  Error: {err}");
            }
        }
    }

    let _ = writeln!(out, "\n=== XInput Slots (0..4) ===");
    if xinput_slots.is_empty() {
        let _ = writeln!(out, "(No XInput battery info returned)");
    } else {
        for slot in xinput_slots {
            let _ = writeln!(
                out,
                "Slot {}: Type={} | Level={}",
                slot.user_index,
                slot.battery_type.label(),
                slot.level.display_short()
            );
        }
    }

    let _ = writeln!(out, "\n=== Bluetooth Devices (PnP + BLE GATT) ===");
    if bluetooth_devices.is_empty() {
        let _ = writeln!(out, "(No Bluetooth peripherals found)");
    } else {
        for dev in bluetooth_devices {
            let batt = match (dev.battery_percent, dev.battery_source) {
                (Some(pct), Some(src)) => format!("{pct}% [{}]", src.label()),
                (Some(pct), None) => format!("{pct}%"),
                (None, _) => "-".to_owned(),
            };
            let cod = dev
                .class_of_device
                .map_or_else(|| "-".to_owned(), |c| format!("0x{c:06X}"));
            let app = dev
                .ble_appearance
                .map_or_else(|| "-".to_owned(), |a| format!("0x{a:04X}"));
            let inferred = infer_device_type(dev.class_of_device, dev.ble_appearance, &dev.name);
            let _ = writeln!(
                out,
                "[{}] {} | Transport={} | Connected={} | Battery={} | Type={} | CoD={} | Appearance={}",
                format_mac_colon(&dev.mac),
                dev.name,
                dev.transport.label(),
                dev.connected,
                batt,
                inferred.label(),
                cod,
                app
            );
        }
    }

    out
}

fn probe_atk_interface(api: &HidApi, dev: &HidDeviceInfo, probes: &mut Vec<AtkProbeOutcome>) {
    let desc_hex = open_hid_by_path(api, &dev.path)
        .ok()
        .and_then(|t| t.report_descriptor().ok())
        .map(|bytes| format_hex(&bytes));

    // Probe 1: 17-byte ATK v1
    let req17 = compx_nordic52::build_battery_query();
    let mut o17 = AtkProbeOutcome {
        protocol_label: "ATK-17B".to_owned(),
        vid: dev.vendor_id,
        pid: dev.product_id,
        usage_page: dev.usage_page,
        usage: dev.usage,
        path: dev.path.clone(),
        report_descriptor_hex: desc_hex.clone(),
        request_hex: format_hex(&req17),
        raw_response_hex: None,
        parsed_summary: None,
        error: None,
    };
    match open_hid_by_path(api, &dev.path) {
        Ok(mut transport) => {
            let mut buf = [0u8; 64];
            match transport.write_and_read(&req17, &mut buf, DEFAULT_HID_TIMEOUT_MS) {
                Ok(len) => {
                    let slice = &buf[..len];
                    o17.raw_response_hex = Some(format_hex(slice));
                    match compx_nordic52::parse_battery_response(slice) {
                        Ok(parsed) => {
                            o17.parsed_summary = Some(format!(
                                "{}% | charging={} | sleeping={} | voltage_mv={:?}",
                                parsed.level_percent,
                                parsed.is_charging,
                                parsed.is_sleeping,
                                parsed.voltage_mv
                            ));
                        }
                        Err(err) => o17.error = Some(format!("parse error: {err}")),
                    }
                }
                Err(err) => o17.error = Some(err.to_string()),
            }
        }
        Err(err) => o17.error = Some(err.to_string()),
    }
    probes.push(o17);

    // Probe 2: 64-byte 0xFF05 / Nordic54
    let req64 = compx_nordic54::build_battery_query();
    let mut o64 = AtkProbeOutcome {
        protocol_label: "ATK-64B".to_owned(),
        vid: dev.vendor_id,
        pid: dev.product_id,
        usage_page: dev.usage_page,
        usage: dev.usage,
        path: dev.path.clone(),
        report_descriptor_hex: None,
        request_hex: format_hex(&req64[..16]),
        raw_response_hex: None,
        parsed_summary: None,
        error: None,
    };
    match open_hid_by_path(api, &dev.path) {
        Ok(mut transport) => {
            let mut buf = [0u8; 64];
            match transport.write_and_read(&req64, &mut buf, DEFAULT_HID_TIMEOUT_MS) {
                Ok(len) => {
                    let slice = &buf[..len];
                    o64.raw_response_hex = Some(format_hex(slice));
                    match compx_nordic54::parse_battery_response(slice) {
                        Ok(parsed) => {
                            o64.parsed_summary = Some(format!(
                                "{}% | charging={} | sleeping={} | voltage_mv={:?}",
                                parsed.level_percent,
                                parsed.is_charging,
                                parsed.is_sleeping,
                                parsed.voltage_mv
                            ));
                        }
                        Err(err) => o64.error = Some(format!("parse note: {err}")),
                    }
                }
                Err(err) => o64.error = Some(err.to_string()),
            }
        }
        Err(err) => o64.error = Some(err.to_string()),
    }
    probes.push(o64);
}

fn probe_gamesir_interface(api: &HidApi, dev: &HidDeviceInfo, probes: &mut Vec<AtkProbeOutcome>) {
    let request = gamesir_sapjoy::build_battery_query();
    let mut outcome = AtkProbeOutcome {
        protocol_label: "GameSir-SapJoy".to_owned(),
        vid: dev.vendor_id,
        pid: dev.product_id,
        usage_page: dev.usage_page,
        usage: dev.usage,
        path: dev.path.clone(),
        report_descriptor_hex: None,
        request_hex: format_hex(&request[..8]),
        raw_response_hex: None,
        parsed_summary: None,
        error: None,
    };

    match open_hid_by_path(api, &dev.path) {
        Ok(mut transport) => {
            if let Ok(desc) = transport.report_descriptor() {
                outcome.report_descriptor_hex = Some(format_hex(&desc));
            }
            // Drain any stale queued reports before issuing the query.
            let mut drain_buf = [0u8; gamesir_sapjoy::INPUT_PACKET_LEN];
            for _ in 0..16 {
                if transport.read_passive(&mut drain_buf, 5).is_err() {
                    break;
                }
            }

            let mut buf = [0u8; gamesir_sapjoy::INPUT_PACKET_LEN];
            match transport.write_and_read(&request, &mut buf, DEFAULT_HID_TIMEOUT_MS) {
                Ok(mut len) => {
                    let mut frames = vec![format_hex(&buf[..len])];
                    let mut parsed_result = gamesir_sapjoy::parse_battery_response(&buf[..len]);
                    if parsed_result.is_err() {
                        for _ in 0..6 {
                            match transport.read_passive(&mut buf, 120) {
                                Ok(n) => {
                                    len = n;
                                    frames.push(format_hex(&buf[..len]));
                                    parsed_result =
                                        gamesir_sapjoy::parse_battery_response(&buf[..len]);
                                    if parsed_result.is_ok() {
                                        break;
                                    }
                                }
                                Err(_) => break,
                            }
                        }
                    }
                    outcome.raw_response_hex = Some(frames.join("\n        "));
                    match parsed_result {
                        Ok(parsed) => {
                            outcome.parsed_summary = Some(format!(
                                "pct={:?} | raw=0x{:02X} | charging={} | sleeping={}",
                                parsed.percentage,
                                parsed.raw_battery,
                                parsed.is_charging,
                                parsed.is_sleeping
                            ));
                        }
                        Err(err) => outcome.error = Some(format!("parse error: {err}")),
                    }
                }
                Err(err) => outcome.error = Some(err.to_string()),
            }
        }
        Err(err) => outcome.error = Some(err.to_string()),
    }
    probes.push(outcome);
}

fn probe_leadjoy_interface(api: &HidApi, dev: &HidDeviceInfo, probes: &mut Vec<AtkProbeOutcome>) {
    let request = leadjoy_zhiwan::build_battery_query();
    let mut outcome = AtkProbeOutcome {
        protocol_label: "LeadJoy-Zhiwan".to_owned(),
        vid: dev.vendor_id,
        pid: dev.product_id,
        usage_page: dev.usage_page,
        usage: dev.usage,
        path: dev.path.clone(),
        report_descriptor_hex: None,
        request_hex: format_hex(&request[..10]),
        raw_response_hex: None,
        parsed_summary: None,
        error: None,
    };

    match open_hid_by_path(api, &dev.path) {
        Ok(mut transport) => {
            if let Ok(desc) = transport.report_descriptor() {
                outcome.report_descriptor_hex = Some(format_hex(&desc));
            }
            let mut buf = [0u8; 64];
            match transport.write_and_read(&request, &mut buf, DEFAULT_HID_TIMEOUT_MS) {
                Ok(len) => {
                    let slice = &buf[..len];
                    outcome.raw_response_hex = Some(format_hex(slice));
                    match leadjoy_zhiwan::parse_battery_response(slice) {
                        Ok(parsed) => {
                            outcome.parsed_summary = Some(format!(
                                "{}% | master={} | slave={} | charging={} | sleeping={}",
                                parsed.percentage,
                                parsed.master_battery,
                                parsed.slave_battery,
                                parsed.is_charging,
                                parsed.is_sleeping
                            ));
                        }
                        Err(err) => outcome.error = Some(format!("parse error: {err}")),
                    }
                }
                Err(err) => outcome.error = Some(err.to_string()),
            }
        }
        Err(err) => outcome.error = Some(err.to_string()),
    }
    probes.push(outcome);
}

/// Executes a live HID + ATK/LeadJoy probe + XInput scan and returns the formatted report.
pub fn run_diagnostics() -> String {
    let hid_devices = match HidBusScanner::new().scan() {
        Ok(list) => list,
        Err(err) => {
            crate::log_warn!("HID bus scan failed during diagnostics: {err}");
            Vec::new()
        }
    };

    let mut probes = Vec::new();
    let atk_candidates: Vec<&HidDeviceInfo> = hid_devices
        .iter()
        .filter(|d| is_atk_probe_candidate(d))
        .collect();
    let gs_candidates: Vec<&HidDeviceInfo> = hid_devices
        .iter()
        .filter(|d| is_gamesir_probe_candidate(d))
        .collect();
    let lj_candidates: Vec<&HidDeviceInfo> = hid_devices
        .iter()
        .filter(|d| is_leadjoy_probe_candidate(d))
        .collect();

    if !atk_candidates.is_empty() || !gs_candidates.is_empty() || !lj_candidates.is_empty() {
        if let Err(err) = with_hid_api(|api| {
            for dev in atk_candidates {
                probe_atk_interface(api, dev, &mut probes);
            }
            for dev in gs_candidates {
                probe_gamesir_interface(api, dev, &mut probes);
            }
            for dev in lj_candidates {
                probe_leadjoy_interface(api, dev, &mut probes);
            }
            Ok(())
        }) {
            crate::log_warn!("failed to open HidApi for diagnostics: {err}");
        }
    }

    let xinput_slots = scan_xinput_slots();
    let bluetooth_devices = scan_bluetooth_devices();
    format_report(&hid_devices, &probes, &xinput_slots, &bluetooth_devices)
}

/// Writes the diagnostic report to `path`, creating parent directories if needed.
pub fn write_report(path: &Path, report: &str) -> std::io::Result<()> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent)?;
    }
    fs::write(path, report)
}

#[cfg(test)]
mod tests {
    use crate::core::model::{BatteryLevel, BatteryTier};
    use crate::protocols::bluetooth::{BluetoothBatterySource, BluetoothTransportKind};
    use crate::protocols::xinput::XInputBatteryType;

    use super::*;

    fn mk_hid(
        vid: u16,
        pid: u16,
        usage_page: u16,
        usage: u16,
        product: Option<&str>,
    ) -> HidDeviceInfo {
        HidDeviceInfo {
            path: format!("\\\\?\\hid#{vid:04x}&{pid:04x}"),
            vendor_id: vid,
            product_id: pid,
            usage_page,
            usage,
            interface_number: 1,
            manufacturer: None,
            product: product.map(str::to_owned),
            serial_number: None,
        }
    }

    #[test]
    fn classifies_atk_leadjoy_and_vendor_interfaces() {
        let atk = mk_hid(0x373B, 0x1216, 0xFF05, 0x0001, Some("NK mouse NANO dongle"));
        assert_eq!(classify_suspect(&atk), Some("SUSPECT: ATK + Vendor HID"));
        assert!(is_atk_probe_candidate(&atk));

        let gs = mk_hid(0x3537, 0x103E, 0xFFA0, 0x0001, Some("GameSir-Dongle"));
        assert_eq!(classify_suspect(&gs), Some("SUSPECT: GameSir + Vendor HID"));
        assert!(is_gamesir_probe_candidate(&gs));
        assert!(!is_leadjoy_probe_candidate(&gs));
        assert!(!is_atk_probe_candidate(&gs));

        let lj = mk_hid(0x4131, 0x3519, 0xFF80, 0x0001, Some("Controller"));
        assert_eq!(
            classify_suspect(&lj),
            Some("SUSPECT: LeadJoy/LiteEMF + Vendor HID")
        );
        assert!(is_leadjoy_probe_candidate(&lj));
        assert!(!is_gamesir_probe_candidate(&lj));
        assert!(!is_atk_probe_candidate(&lj));

        let std_kb = mk_hid(0x046D, 0xC52B, 0x0001, 0x0006, Some("Keyboard"));
        assert_eq!(classify_suspect(&std_kb), None);
    }

    #[test]
    fn classifies_new_vendor_hid_protocols_and_playstation_controllers() {
        assert_eq!(
            classify_suspect(&mk_hid(0x046D, 0xC547, 0xFF00, 0x0002, Some("Receiver"))),
            Some("SUSPECT: Logitech HID++")
        );
        assert_eq!(
            classify_suspect(&mk_hid(0x1532, 0x00A6, 0xFF00, 0x0001, Some("Razer"))),
            Some("SUSPECT: Razer Vendor HID")
        );
        assert_eq!(
            classify_suspect(&mk_hid(0x1038, 0x2202, 0xFFC0, 0x0001, Some("Nova 7"))),
            Some("SUSPECT: SteelSeries Vendor HID")
        );
        assert_eq!(
            classify_suspect(&mk_hid(0x1B1C, 0x1BDC, 0xFF42, 0x0001, Some("Slipstream"))),
            Some("SUSPECT: Corsair Vendor HID")
        );
        assert_eq!(
            classify_suspect(&mk_hid(0x03F0, 0x0FCC, 0xFF13, 0x0001, Some("Cloud III"))),
            Some("SUSPECT: HyperX Vendor HID")
        );
        assert_eq!(
            classify_suspect(&mk_hid(0x054C, 0x0CE6, 0x0001, 0x0005, Some("DualSense"))),
            Some("SUSPECT: PlayStation Controller")
        );
        assert_eq!(
            classify_suspect(&mk_hid(0x3710, 0x5406, 0xFF02, 0x0002, Some("Pulsar"))),
            Some("SUSPECT: Pulsar (Compx) Vendor HID")
        );
        assert_eq!(
            classify_suspect(&mk_hid(0x3770, 0x1001, 0xFF02, 0x0002, Some("Kysona"))),
            Some("SUSPECT: Kysona (Compx) Vendor HID")
        );
    }

    #[test]
    fn formats_and_writes_diagnostic_report() {
        let devices = vec![mk_hid(0x373B, 0x1216, 0xFF05, 0x0001, Some("ATK A9 Plus"))];
        let probes = vec![AtkProbeOutcome {
            protocol_label: "ATK-64B".to_owned(),
            vid: 0x373B,
            pid: 0x1216,
            usage_page: 0xFF05,
            usage: 0x0001,
            path: devices[0].path.clone(),
            report_descriptor_hex: Some("06 05 FF".to_owned()),
            request_hex: "08 7D 72 02 00 01 07 01".to_owned(),
            raw_response_hex: Some("08 72 02 00 01 07 01 56".to_owned()),
            parsed_summary: Some("86% | charging=false | sleeping=false".to_owned()),
            error: None,
        }];
        let slots = vec![XInputSlotInfo {
            user_index: 0,
            battery_type: XInputBatteryType::Nimh,
            level: BatteryLevel::Tier(BatteryTier::Medium),
        }];
        let bluetooth_devices = vec![BluetoothDeviceInfo {
            mac: "aabbccddeeff".to_owned(),
            name: "Sony WH-1000XM5".to_owned(),
            transport: BluetoothTransportKind::Classic,
            connected: true,
            battery_percent: Some(85),
            battery_source: Some(BluetoothBatterySource::Pnp),
            class_of_device: Some(0x240404),
            ble_appearance: None,
            ble_device_id: None,
        }];

        let report = format_report(&devices, &probes, &slots, &bluetooth_devices);
        assert!(report.contains("VID=0x373B PID=0x1216"));
        assert!(report.contains("SUSPECT: ATK + Vendor HID"));
        assert!(report.contains("86% | charging=false"));
        assert!(report.contains("Slot 0: Type=NiMH | Level=中"));
        assert!(report.contains("[AA:BB:CC:DD:EE:FF] Sony WH-1000XM5"));
        assert!(report.contains("Battery=85% [PnP]"));

        let out_path =
            std::env::temp_dir().join(format!("wirebatt_diag_test_{}.txt", std::process::id()));
        write_report(&out_path, &report).expect("write report");
        let read_back = fs::read_to_string(&out_path).expect("read report");
        assert_eq!(read_back, report);
        let _ = fs::remove_file(&out_path);
    }
}
