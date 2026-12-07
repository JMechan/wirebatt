//! Dynamic 32x32 RGBA battery tray icon generator.

use crate::core::model::{DeviceSnapshot, PowerState};

/// Tray icon color tone synchronized with current battery health and alert threshold.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IconTone {
    Normal,
    Low,
    Critical,
    NoDevice,
}

impl IconTone {
    /// Returns the RGBA fill color for this tone.
    pub fn fill_rgba(self) -> [u8; 4] {
        match self {
            Self::Normal => [46, 204, 113, 255],
            Self::Low => [243, 156, 18, 255],
            Self::Critical => [231, 76, 60, 255],
            Self::NoDevice => [149, 165, 166, 255],
        }
    }
}

/// Selects the tray icon tone and fill percentage from all active device snapshots.
pub fn select_icon_tone(devices: &[DeviceSnapshot], low_threshold: u8) -> (IconTone, u8) {
    let online: Vec<&DeviceSnapshot> = devices
        .iter()
        .filter(|d| d.state != PowerState::Offline)
        .collect();

    if online.is_empty() {
        return (IconTone::NoDevice, 0);
    }

    let min_pct = online
        .iter()
        .filter_map(|d| d.level.effective_percent())
        .min();

    let Some(pct) = min_pct else {
        return (IconTone::Normal, 50);
    };

    let tone = if pct <= 10 {
        IconTone::Critical
    } else if pct <= low_threshold {
        IconTone::Low
    } else {
        IconTone::Normal
    };

    (tone, pct.min(100))
}

/// Renders a crisp 32x32 RGBA vertical battery icon for the Windows notification area.
pub fn render_battery_icon_rgba(tone: IconTone, fill_percent: u8) -> (Vec<u8>, u32, u32) {
    const SIZE: usize = 32;
    let mut pixels = vec![0u8; SIZE * SIZE * 4];

    let set_px = |buf: &mut [u8], x: usize, y: usize, rgba: [u8; 4]| {
        if x < SIZE && y < SIZE {
            let idx = (y * SIZE + x) * 4;
            buf[idx..idx + 4].copy_from_slice(&rgba);
        }
    };

    let outline = [24, 28, 34, 235];
    let frame = [240, 244, 248, 255];
    let track = [44, 50, 58, 220];
    let fill = tone.fill_rgba();

    // Terminal cap at top: x in 12..20, y in 2..5
    for y in 2..5 {
        for x in 12..20 {
            let is_edge = y == 2 || x == 12 || x == 19;
            set_px(&mut pixels, x, y, if is_edge { outline } else { frame });
        }
    }

    // Outer body: x in 7..25, y in 5..30
    for y in 5..30 {
        for x in 7..25 {
            let is_outer = y == 5 || y == 29 || x == 7 || x == 24;
            let is_frame = !is_outer && (y == 6 || y == 28 || x == 8 || x == 23);
            if is_outer {
                set_px(&mut pixels, x, y, outline);
            } else if is_frame {
                set_px(&mut pixels, x, y, frame);
            } else {
                set_px(&mut pixels, x, y, track);
            }
        }
    }

    // Inner fill area: x in 10..22, y in 8..27 (19 rows tall)
    let inner_top = 8usize;
    let inner_bottom = 27usize;
    let total_rows = inner_bottom - inner_top;
    let filled_rows = ((u32::from(fill_percent.min(100)) * total_rows as u32) + 50) / 100;
    let filled_rows = (filled_rows as usize).min(total_rows);
    let fill_start_y = inner_bottom - filled_rows;

    for y in fill_start_y..inner_bottom {
        for x in 10..22 {
            set_px(&mut pixels, x, y, fill);
        }
    }

    (pixels, SIZE as u32, SIZE as u32)
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use crate::core::model::{BatteryLevel, ConnectionType, DeviceType};

    use super::*;

    fn snap(pct: Option<u8>, state: PowerState) -> DeviceSnapshot {
        DeviceSnapshot {
            id: "dev".to_owned(),
            name: "Dev".to_owned(),
            device_type: DeviceType::Mouse,
            connection: ConnectionType::Wireless24G,
            level: pct.map_or(BatteryLevel::Unknown, BatteryLevel::Percent),
            state,
            voltage_mv: None,
            last_updated: Instant::now(),
        }
    }

    #[test]
    fn selects_icon_tone_from_lowest_connected_battery_and_threshold() {
        assert_eq!(select_icon_tone(&[], 20), (IconTone::NoDevice, 0));
        assert_eq!(
            select_icon_tone(&[snap(Some(80), PowerState::Offline)], 20),
            (IconTone::NoDevice, 0)
        );
        assert_eq!(
            select_icon_tone(&[snap(None, PowerState::Discharging)], 20),
            (IconTone::Normal, 50)
        );
        assert_eq!(
            select_icon_tone(
                &[
                    snap(Some(85), PowerState::Discharging),
                    snap(Some(25), PowerState::Discharging)
                ],
                20
            ),
            (IconTone::Normal, 25)
        );
        assert_eq!(
            select_icon_tone(
                &[
                    snap(Some(85), PowerState::Discharging),
                    snap(Some(25), PowerState::Discharging)
                ],
                30
            ),
            (IconTone::Low, 25)
        );
        assert_eq!(
            select_icon_tone(&[snap(Some(9), PowerState::Discharging)], 20),
            (IconTone::Critical, 9)
        );
    }

    #[test]
    fn renders_valid_32x32_rgba_buffer() {
        let (buf, w, h) = render_battery_icon_rgba(IconTone::Low, 20);
        assert_eq!(w, 32);
        assert_eq!(h, 32);
        assert_eq!(buf.len(), 32 * 32 * 4);
    }
}
