//! Dynamic 64x64 RGBA anti-aliased circular battery tray icon generator.

use std::f32::consts::TAU;

use windows::core::PCWSTR;
use windows::Win32::Foundation::ERROR_SUCCESS;
use windows::Win32::System::Registry::{
    RegCloseKey, RegOpenKeyExW, RegQueryValueExW, HKEY, HKEY_CURRENT_USER, KEY_READ, REG_DWORD,
    REG_VALUE_TYPE,
};

use crate::core::model::{DeviceSnapshot, DeviceType, PowerState};

const ICON_SIZE: usize = 64;
const CENTER: f32 = 32.0;
const RING_OUTER_R: f32 = 29.5;
const RING_INNER_R: f32 = 21.5;
const RING_MID_R: f32 = (RING_OUTER_R + RING_INNER_R) * 0.5;
const RING_HALF_W: f32 = (RING_OUTER_R - RING_INNER_R) * 0.5;

const PERSONALIZE_SUBKEY: &str =
    "Software\\Microsoft\\Windows\\CurrentVersion\\Themes\\Personalize";
const THEME_VALUE_NAME: &str = "SystemUsesLightTheme";

/// Windows taskbar color theme detected from user personalization settings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskbarTheme {
    Dark,
    Light,
}

/// Detects whether the Windows taskbar is currently using Light or Dark theme.
///
/// Reads `HKCU\Software\Microsoft\Windows\CurrentVersion\Themes\Personalize\SystemUsesLightTheme`.
/// Returns [`TaskbarTheme::Light`] when `1`, otherwise defaults to [`TaskbarTheme::Dark`].
pub fn detect_taskbar_theme() -> TaskbarTheme {
    let subkey: Vec<u16> = PERSONALIZE_SUBKEY
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let value_name: Vec<u16> = THEME_VALUE_NAME
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();

    let mut hkey = HKEY::default();
    // SAFETY: Standard Win32 registry open for read-only query of user theme preference.
    let open_err = unsafe {
        RegOpenKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(subkey.as_ptr()),
            Some(0),
            KEY_READ,
            &mut hkey,
        )
    };
    if open_err != ERROR_SUCCESS {
        return TaskbarTheme::Dark;
    }

    let mut data: u32 = 0;
    let mut data_size: u32 = std::mem::size_of::<u32>() as u32;
    let mut reg_type = REG_VALUE_TYPE::default();
    // SAFETY: `hkey` is open and `data` holds 4 bytes matching `data_size`.
    let query_err = unsafe {
        RegQueryValueExW(
            hkey,
            PCWSTR(value_name.as_ptr()),
            None,
            Some(&mut reg_type),
            Some(&mut data as *mut u32 as *mut u8),
            Some(&mut data_size),
        )
    };
    // SAFETY: Closes opened key handle.
    unsafe {
        let _ = RegCloseKey(hkey);
    }

    if query_err == ERROR_SUCCESS && reg_type == REG_DWORD && data == 1 {
        TaskbarTheme::Light
    } else {
        TaskbarTheme::Dark
    }
}

/// Tray icon color tone synchronized with battery health, charging state, and alert threshold.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IconTone {
    Normal,
    Low,
    Critical,
    Charging,
    Unknown,
    NoDevice,
}

impl IconTone {
    /// Returns the straight-alpha RGBA color for the active progress arc in `theme`.
    pub fn ring_rgba(self, theme: TaskbarTheme) -> [u8; 4] {
        match (self, theme) {
            (Self::Normal, TaskbarTheme::Dark) => [46, 204, 113, 255],
            (Self::Normal, TaskbarTheme::Light) => [22, 163, 74, 255],
            (Self::Low, TaskbarTheme::Dark) => [245, 158, 11, 255],
            (Self::Low, TaskbarTheme::Light) => [217, 119, 6, 255],
            (Self::Critical, TaskbarTheme::Dark) => [239, 68, 68, 255],
            (Self::Critical, TaskbarTheme::Light) => [220, 38, 38, 255],
            (Self::Charging, TaskbarTheme::Dark) => [56, 189, 248, 255],
            (Self::Charging, TaskbarTheme::Light) => [2, 132, 199, 255],
            (Self::Unknown, TaskbarTheme::Dark) => [148, 163, 184, 200],
            (Self::Unknown, TaskbarTheme::Light) => [100, 116, 139, 200],
            (Self::NoDevice, TaskbarTheme::Dark) => [148, 163, 184, 160],
            (Self::NoDevice, TaskbarTheme::Light) => [100, 116, 139, 150],
        }
    }
}

/// Visual state selected for the tray icon from all monitored devices.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TrayIconState {
    pub tone: IconTone,
    pub fill_percent: u8,
    pub device_type: DeviceType,
}

/// Selects the tray icon tone, ring percentage, and center device glyph from all devices.
///
/// Selection priority:
/// 1. Online devices (`state != Offline`) that are not charging/full and report a known percentage
///    (lowest percentage wins; first seen wins ties).
/// 2. If all known-battery online devices are `Charging`/`Full`, lowest percentage among them.
/// 3. If online devices exist but all report `BatteryLevel::Unknown`, pick the first online device.
/// 4. If no online devices exist, returns `NoDevice` with `DeviceType::Other`.
pub fn select_icon_state(devices: &[DeviceSnapshot], low_threshold: u8) -> TrayIconState {
    let online: Vec<&DeviceSnapshot> = devices
        .iter()
        .filter(|d| d.state != PowerState::Offline)
        .collect();

    if online.is_empty() {
        return TrayIconState {
            tone: IconTone::NoDevice,
            fill_percent: 0,
            device_type: DeviceType::Other,
        };
    }

    let mut lowest_non_charging: Option<(&DeviceSnapshot, u8)> = None;
    let mut lowest_charging: Option<(&DeviceSnapshot, u8)> = None;

    for dev in &online {
        let Some(pct) = dev.level.effective_percent().map(|p| p.min(100)) else {
            continue;
        };
        let is_charging = matches!(dev.state, PowerState::Charging | PowerState::Full);
        let slot = if is_charging {
            &mut lowest_charging
        } else {
            &mut lowest_non_charging
        };
        if slot.is_none_or(|(_, best)| pct < best) {
            *slot = Some((dev, pct));
        }
    }

    if let Some((dev, pct)) = lowest_non_charging {
        let tone = if pct <= 10 {
            IconTone::Critical
        } else if pct <= low_threshold {
            IconTone::Low
        } else {
            IconTone::Normal
        };
        return TrayIconState {
            tone,
            fill_percent: pct,
            device_type: dev.device_type,
        };
    }

    if let Some((dev, pct)) = lowest_charging {
        return TrayIconState {
            tone: IconTone::Charging,
            fill_percent: pct,
            device_type: dev.device_type,
        };
    }

    let fallback = online[0];
    let tone = if matches!(fallback.state, PowerState::Charging | PowerState::Full) {
        IconTone::Charging
    } else {
        IconTone::Unknown
    };
    TrayIconState {
        tone,
        fill_percent: 0,
        device_type: fallback.device_type,
    }
}

/// Renders a crisp, anti-aliased 64x64 RGBA circular battery icon for the Windows tray.
pub fn render_tray_icon_rgba(state: TrayIconState, theme: TaskbarTheme) -> (Vec<u8>, u32, u32) {
    let mut pixels = vec![0u8; ICON_SIZE * ICON_SIZE * 4];

    let (track_rgba, glyph_rgba) = match theme {
        TaskbarTheme::Dark => ([68, 76, 88, 175], [245, 247, 250, 255]),
        TaskbarTheme::Light => ([156, 163, 175, 140], [30, 35, 42, 255]),
    };
    let ring_rgba = state.tone.ring_rgba(theme);

    for y in 0..ICON_SIZE {
        for x in 0..ICON_SIZE {
            let px = x as f32 + 0.5;
            let py = y as f32 + 0.5;
            let dx = px - CENTER;
            let dy = py - CENTER;
            let r = dx.hypot(dy);

            let idx = (y * ICON_SIZE + x) * 4;

            // 1. Background circular track ring
            let track_sdf = (r - RING_MID_R).abs() - RING_HALF_W;
            let track_cov = sdf_coverage(track_sdf);
            if track_cov > 0.0 {
                blend_px(&mut pixels[idx..idx + 4], track_rgba, track_cov);
            }

            // 2. Clockwise progress arc starting at 12 o'clock
            let arc_sdf = progress_arc_sdf(dx, dy, r, state.tone, state.fill_percent);
            if let Some(sdf) = arc_sdf {
                let arc_cov = sdf_coverage(sdf);
                if arc_cov > 0.0 {
                    blend_px(&mut pixels[idx..idx + 4], ring_rgba, arc_cov);
                }
            }

            // 3. Centered device silhouette glyph
            let glyph_sdf = device_glyph_sdf(state.device_type, dx, dy);
            let glyph_cov = sdf_coverage(glyph_sdf);
            if glyph_cov > 0.0 {
                let mut glyph_color = glyph_rgba;
                if matches!(state.tone, IconTone::NoDevice) {
                    glyph_color[3] = 170;
                }
                blend_px(&mut pixels[idx..idx + 4], glyph_color, glyph_cov);
            }
        }
    }

    (pixels, ICON_SIZE as u32, ICON_SIZE as u32)
}

#[inline]
fn sdf_coverage(sdf: f32) -> f32 {
    (0.5 - sdf).clamp(0.0, 1.0)
}

/// Straight-alpha source-over blending (avoids dark halos on light Windows taskbars).
#[inline]
fn blend_px(dst: &mut [u8], src: [u8; 4], coverage: f32) {
    let sa = (src[3] as f32 / 255.0) * coverage;
    if sa <= 0.0 {
        return;
    }
    let da = dst[3] as f32 / 255.0;
    let out_a = sa + da * (1.0 - sa);
    if out_a <= 0.0 {
        dst.copy_from_slice(&[0, 0, 0, 0]);
        return;
    }

    for c in 0..3 {
        let sc = src[c] as f32;
        let dc = dst[c] as f32;
        let out_c = (sc * sa + dc * da * (1.0 - sa)) / out_a;
        dst[c] = out_c.round().clamp(0.0, 255.0) as u8;
    }
    dst[3] = (out_a * 255.0).round().clamp(0.0, 255.0) as u8;
}

fn progress_arc_sdf(dx: f32, dy: f32, r: f32, tone: IconTone, fill_percent: u8) -> Option<f32> {
    if matches!(tone, IconTone::NoDevice | IconTone::Unknown) {
        return None;
    }
    let pct = fill_percent.min(100);
    if pct == 0 {
        // Show a critical dot at 12 o'clock when an active device drops to 0%.
        return Some(dx.hypot(dy + RING_MID_R) - RING_HALF_W);
    }
    if pct == 100 {
        return Some((r - RING_MID_R).abs() - RING_HALF_W);
    }

    let sweep = (pct as f32 / 100.0) * TAU;
    let theta = dx.atan2(-dy).rem_euclid(TAU);
    let d_centerline = if theta <= sweep {
        (r - RING_MID_R).abs()
    } else {
        let d_start = dx.hypot(dy + RING_MID_R);
        let end_x = RING_MID_R * sweep.sin();
        let end_y = -RING_MID_R * sweep.cos();
        let d_end = (dx - end_x).hypot(dy - end_y);
        d_start.min(d_end)
    };
    Some(d_centerline - RING_HALF_W)
}

#[inline]
fn sd_rounded_box(px: f32, py: f32, hw: f32, hh: f32, r: f32) -> f32 {
    let qx = px.abs() - (hw - r);
    let qy = py.abs() - (hh - r);
    qx.max(0.0).hypot(qy.max(0.0)) + qx.max(qy).min(0.0) - r
}

#[inline]
fn sd_circle(px: f32, py: f32, cx: f32, cy: f32, r: f32) -> f32 {
    (px - cx).hypot(py - cy) - r
}

#[inline]
fn sd_capsule(px: f32, py: f32, ax: f32, ay: f32, bx: f32, by: f32, r: f32) -> f32 {
    let pax = px - ax;
    let pay = py - ay;
    let bax = bx - ax;
    let bay = by - ay;
    let denom = bax * bax + bay * bay;
    let h = if denom > 0.0 {
        ((pax * bax + pay * bay) / denom).clamp(0.0, 1.0)
    } else {
        0.0
    };
    (pax - bax * h).hypot(pay - bay * h) - r
}

fn device_glyph_sdf(device_type: DeviceType, dx: f32, dy: f32) -> f32 {
    match device_type {
        DeviceType::Mouse => {
            let body = sd_rounded_box(dx, dy, 7.5, 11.5, 6.8);
            let wheel = sd_capsule(dx, dy, 0.0, -7.2, 0.0, -3.0, 1.45);
            let seam = sd_capsule(dx, dy, 0.0, -11.5, 0.0, -8.5, 0.65);
            body.max(-wheel).max(-seam)
        }
        DeviceType::Gamepad => {
            let bridge = sd_rounded_box(dx, dy + 1.2, 10.2, 5.2, 4.4);
            let left_grip = sd_capsule(dx, dy, -7.4, -0.4, -9.8, 6.8, 3.6);
            let right_grip = sd_capsule(dx, dy, 7.4, -0.4, 9.8, 6.8, 3.6);
            let body = bridge.min(left_grip).min(right_grip);

            let dpad_h = sd_capsule(dx, dy, -8.6, -1.2, -4.6, -1.2, 1.0);
            let dpad_v = sd_capsule(dx, dy, -6.6, -3.2, -6.6, 0.8, 1.0);
            let btn_a = sd_circle(dx, dy, 5.4, -2.5, 1.25);
            let btn_b = sd_circle(dx, dy, 8.1, -0.1, 1.25);
            body.max(-dpad_h).max(-dpad_v).max(-btn_a).max(-btn_b)
        }
        DeviceType::Keyboard => {
            let frame = sd_rounded_box(dx, dy, 13.0, 8.2, 2.5);
            let mut keys = f32::INFINITY;
            for kx in [-7.8_f32, -2.6, 2.6, 7.8] {
                keys = keys
                    .min(sd_rounded_box(dx - kx, dy + 3.7, 1.5, 1.15, 0.4))
                    .min(sd_rounded_box(dx - kx, dy, 1.5, 1.15, 0.4));
            }
            let space = sd_rounded_box(dx, dy - 3.7, 6.2, 1.15, 0.4);
            frame.max(-keys.min(space))
        }
        DeviceType::Headset => {
            let cy = dy - 0.5;
            let theta = dx.abs().atan2(-cy);
            let max_half_angle = 1.8326_f32; // ~105 deg from top
            let band_r = 10.2;
            let band_half_w = 1.85;
            let headband = if theta <= max_half_angle {
                (dx.hypot(cy) - band_r).abs() - band_half_w
            } else {
                let end_x = band_r * max_half_angle.sin();
                let end_y = 0.5 - band_r * max_half_angle.cos();
                (dx.abs() - end_x).hypot(dy - end_y) - band_half_w
            };
            let left_cup = sd_rounded_box(dx + 9.6, dy - 4.2, 3.2, 5.4, 2.4);
            let right_cup = sd_rounded_box(dx - 9.6, dy - 4.2, 3.2, 5.4, 2.4);
            headband.min(left_cup).min(right_cup)
        }
        DeviceType::Other => {
            let cap = sd_rounded_box(dx, dy + 9.8, 3.2, 1.6, 0.8);
            let body = sd_rounded_box(dx, dy - 1.2, 6.8, 9.6, 2.2);
            let hollow = sd_rounded_box(dx, dy - 1.2, 4.1, 6.9, 1.0);
            let core = sd_rounded_box(dx, dy - 2.6, 2.4, 3.8, 0.6);
            cap.min(body.max(-hollow)).min(core)
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use crate::core::model::{BatteryLevel, ConnectionType};

    use super::*;

    fn snap(
        id: &str,
        device_type: DeviceType,
        pct: Option<u8>,
        state: PowerState,
    ) -> DeviceSnapshot {
        DeviceSnapshot {
            id: id.to_owned(),
            name: id.to_owned(),
            device_type,
            connection: ConnectionType::Wireless24G,
            level: pct.map_or(BatteryLevel::Unknown, BatteryLevel::Percent),
            state,
            voltage_mv: None,
            last_updated: Instant::now(),
        }
    }

    #[test]
    fn select_icon_state_prioritizes_lowest_non_charging_online_device() {
        assert_eq!(
            select_icon_state(&[], 20),
            TrayIconState {
                tone: IconTone::NoDevice,
                fill_percent: 0,
                device_type: DeviceType::Other,
            }
        );

        assert_eq!(
            select_icon_state(
                &[snap(
                    "off",
                    DeviceType::Mouse,
                    Some(80),
                    PowerState::Offline
                )],
                20
            ),
            TrayIconState {
                tone: IconTone::NoDevice,
                fill_percent: 0,
                device_type: DeviceType::Other,
            }
        );

        // Discharging/sleeping takes priority over lower charging device.
        let mixed = [
            snap("pad", DeviceType::Gamepad, Some(15), PowerState::Charging),
            snap(
                "mouse",
                DeviceType::Mouse,
                Some(35),
                PowerState::Discharging,
            ),
            snap(
                "headset",
                DeviceType::Headset,
                Some(25),
                PowerState::Sleeping,
            ),
        ];
        assert_eq!(
            select_icon_state(&mixed, 20),
            TrayIconState {
                tone: IconTone::Normal,
                fill_percent: 25,
                device_type: DeviceType::Headset,
            }
        );
        assert_eq!(
            select_icon_state(&mixed, 30),
            TrayIconState {
                tone: IconTone::Low,
                fill_percent: 25,
                device_type: DeviceType::Headset,
            }
        );

        // Critical threshold <= 10%.
        assert_eq!(
            select_icon_state(
                &[snap(
                    "kb",
                    DeviceType::Keyboard,
                    Some(9),
                    PowerState::Discharging
                )],
                20
            ),
            TrayIconState {
                tone: IconTone::Critical,
                fill_percent: 9,
                device_type: DeviceType::Keyboard,
            }
        );

        // All known-battery online devices charging -> lowest charging wins.
        let all_charging = [
            snap("mouse", DeviceType::Mouse, Some(90), PowerState::Charging),
            snap("pad", DeviceType::Gamepad, Some(42), PowerState::Charging),
            snap("kb", DeviceType::Keyboard, Some(100), PowerState::Full),
        ];
        assert_eq!(
            select_icon_state(&all_charging, 20),
            TrayIconState {
                tone: IconTone::Charging,
                fill_percent: 42,
                device_type: DeviceType::Gamepad,
            }
        );

        // Online device with Unknown level.
        assert_eq!(
            select_icon_state(
                &[snap(
                    "pad",
                    DeviceType::Gamepad,
                    None,
                    PowerState::Discharging
                )],
                20
            ),
            TrayIconState {
                tone: IconTone::Unknown,
                fill_percent: 0,
                device_type: DeviceType::Gamepad,
            }
        );
    }

    #[test]
    fn renders_distinct_64x64_rgba_icons_for_all_devices_and_themes() {
        let types = [
            DeviceType::Mouse,
            DeviceType::Gamepad,
            DeviceType::Keyboard,
            DeviceType::Headset,
            DeviceType::Other,
        ];
        let themes = [TaskbarTheme::Dark, TaskbarTheme::Light];
        let mut dark_renders: Vec<Vec<u8>> = Vec::new();

        for theme in themes {
            for dt in types {
                for (tone, pct) in [
                    (IconTone::Normal, 75),
                    (IconTone::Low, 18),
                    (IconTone::Critical, 0),
                    (IconTone::Charging, 55),
                    (IconTone::NoDevice, 0),
                ] {
                    let (buf, w, h) = render_tray_icon_rgba(
                        TrayIconState {
                            tone,
                            fill_percent: pct,
                            device_type: dt,
                        },
                        theme,
                    );
                    assert_eq!(w, 64);
                    assert_eq!(h, 64);
                    assert_eq!(buf.len(), 64 * 64 * 4);
                    assert!(buf.as_chunks::<4>().0.iter().any(|px| px[3] > 0));
                }
                if theme == TaskbarTheme::Dark {
                    let (buf, _, _) = render_tray_icon_rgba(
                        TrayIconState {
                            tone: IconTone::Normal,
                            fill_percent: 60,
                            device_type: dt,
                        },
                        theme,
                    );
                    dark_renders.push(buf);
                }
            }
        }

        // Every DeviceType produces a visually distinct silhouette buffer.
        for i in 0..dark_renders.len() {
            for j in (i + 1)..dark_renders.len() {
                assert_ne!(dark_renders[i], dark_renders[j]);
            }
        }
    }

    #[test]
    fn detect_taskbar_theme_does_not_panic() {
        let theme = detect_taskbar_theme();
        assert!(matches!(theme, TaskbarTheme::Dark | TaskbarTheme::Light));
    }
}
