//! Configuration loading, validation, fallback defaults, and atomic persistence.

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use directories::BaseDirs;
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::core::model::DeviceType;

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Default regular polling interval in seconds.
pub const DEFAULT_POLL_INTERVAL_SECS: u64 = 60;
/// Default fast polling interval in seconds (charging / wake / hotplug).
pub const DEFAULT_FAST_POLL_INTERVAL_SECS: u64 = 5;
/// Default low-battery alert enablement.
pub const DEFAULT_LOW_BATTERY_ENABLED: bool = true;
/// Default low-battery percentage threshold.
pub const DEFAULT_LOW_BATTERY_THRESHOLD: u8 = 20;
/// Default hysteresis percentage to avoid repeated alerts.
pub const DEFAULT_HYSTERESIS_PERCENT: u8 = 5;
/// Default startup update-check enablement.
pub const DEFAULT_CHECK_UPDATES_ON_STARTUP: bool = true;

/// Errors occurring during strict config loading or atomic persistence.
#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("failed to read or write config file: {0}")]
    Io(#[from] std::io::Error),
    #[error("failed to parse TOML config: {0}")]
    Parse(#[from] toml::de::Error),
    #[error("failed to serialize TOML config: {0}")]
    Serialize(#[from] toml::ser::Error),
}

/// Top-level WireBatt configuration (`config.toml`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct AppConfig {
    pub general: GeneralConfig,
    pub notification: NotificationConfig,
    pub bluetooth: BluetoothConfig,
    pub update: UpdateConfig,
    pub aliases: BTreeMap<String, String>,
    pub custom_devices: Vec<CustomDeviceConfig>,
}

/// Startup update-check settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct UpdateConfig {
    pub check_on_startup: bool,
}

impl Default for UpdateConfig {
    fn default() -> Self {
        Self {
            check_on_startup: DEFAULT_CHECK_UPDATES_ON_STARTUP,
        }
    }
}

/// Standard Bluetooth (Classic PnP + BLE GATT) monitoring settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct BluetoothConfig {
    pub enabled: bool,
    pub ignored_devices: Vec<String>,
    pub device_types: BTreeMap<String, String>,
}

impl Default for BluetoothConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            ignored_devices: Vec::new(),
            device_types: BTreeMap::new(),
        }
    }
}

impl BluetoothConfig {
    /// Returns whether a Bluetooth device should be excluded based on `ignored_devices`.
    ///
    /// Matches case-insensitively against exact `device_id`, normalized 12-hex MAC
    /// (ignoring `:` / `-`), or substring match against `name`.
    pub fn is_ignored(&self, device_id: &str, mac: &str, name: &str) -> bool {
        let mac_norm = normalize_mac_key(mac);
        let name_lower = name.trim().to_ascii_lowercase();
        self.ignored_devices.iter().any(|entry| {
            let raw = entry.trim();
            if raw.is_empty() {
                return false;
            }
            if raw.eq_ignore_ascii_case(device_id) {
                return true;
            }
            let entry_mac = normalize_mac_key(raw);
            if entry_mac.len() == 12 && entry_mac == mac_norm {
                return true;
            }
            let entry_lower = raw.to_ascii_lowercase();
            !name_lower.is_empty() && name_lower.contains(&entry_lower)
        })
    }

    /// Resolves an optional user-configured [`DeviceType`] override for a Bluetooth device.
    ///
    /// Checks `device_id`, normalized MAC (with or without separators), then case-insensitive name.
    pub fn resolve_device_type(
        &self,
        device_id: &str,
        mac: &str,
        name: &str,
    ) -> Option<DeviceType> {
        let mac_norm = normalize_mac_key(mac);
        let name_trimmed = name.trim();

        for (key, value) in &self.device_types {
            let k = key.trim();
            if k.eq_ignore_ascii_case(device_id) {
                return Some(parse_device_type_str(value));
            }
            let key_mac = normalize_mac_key(k);
            if key_mac.len() == 12 && key_mac == mac_norm {
                return Some(parse_device_type_str(value));
            }
            if !name_trimmed.is_empty() && k.eq_ignore_ascii_case(name_trimmed) {
                return Some(parse_device_type_str(value));
            }
        }
        None
    }
}

fn normalize_mac_key(raw: &str) -> String {
    raw.chars()
        .filter(|c| c.is_ascii_hexdigit())
        .map(|c| c.to_ascii_lowercase())
        .collect()
}

/// Parses a human-readable device type string into [`DeviceType`].
pub fn parse_device_type_str(raw: &str) -> DeviceType {
    match raw.trim().to_ascii_lowercase().as_str() {
        "mouse" => DeviceType::Mouse,
        "gamepad" | "controller" => DeviceType::Gamepad,
        "keyboard" => DeviceType::Keyboard,
        "headset" | "headphones" | "earbuds" | "speaker" => DeviceType::Headset,
        _ => DeviceType::Other,
    }
}

/// Polling cadence settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct GeneralConfig {
    pub poll_interval_secs: u64,
    pub fast_poll_interval_secs: u64,
}

impl Default for GeneralConfig {
    fn default() -> Self {
        Self {
            poll_interval_secs: DEFAULT_POLL_INTERVAL_SECS,
            fast_poll_interval_secs: DEFAULT_FAST_POLL_INTERVAL_SECS,
        }
    }
}

/// Low-battery notification settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct NotificationConfig {
    pub low_battery_enabled: bool,
    pub low_battery_threshold: u8,
    pub hysteresis_percent: u8,
}

impl Default for NotificationConfig {
    fn default() -> Self {
        Self {
            low_battery_enabled: DEFAULT_LOW_BATTERY_ENABLED,
            low_battery_threshold: DEFAULT_LOW_BATTERY_THRESHOLD,
            hysteresis_percent: DEFAULT_HYSTERESIS_PERCENT,
        }
    }
}

/// External device entry mapped to an existing protocol in `config.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CustomDeviceConfig {
    pub name: String,
    pub device_type: String,
    pub protocol: String,
    pub vid: u16,
    pub pid: u16,
    #[serde(default)]
    pub usage_page: Option<u16>,
    #[serde(default)]
    pub usage: Option<u16>,
}

impl CustomDeviceConfig {
    /// Parses `device_type` string into [`DeviceType`].
    pub fn parse_device_type(&self) -> DeviceType {
        parse_device_type_str(&self.device_type)
    }
}

impl AppConfig {
    /// Clamps numeric fields to safe operating ranges.
    pub fn sanitized(mut self) -> Self {
        self.general.poll_interval_secs = self.general.poll_interval_secs.clamp(5, 3600);
        self.general.fast_poll_interval_secs = self
            .general
            .fast_poll_interval_secs
            .clamp(1, self.general.poll_interval_secs);
        self.notification.low_battery_threshold =
            self.notification.low_battery_threshold.clamp(1, 99);
        self.notification.hysteresis_percent = self.notification.hysteresis_percent.clamp(0, 50);
        self
    }

    /// Resolves an optional user-configured alias for a device.
    ///
    /// Checks exact `device_id` first, then lowercase `"vvvv:pppp"` if VID and PID are known.
    pub fn resolve_alias(
        &self,
        device_id: &str,
        vid: Option<u16>,
        pid: Option<u16>,
    ) -> Option<&str> {
        if let Some(alias) = self.aliases.get(device_id) {
            return Some(alias.as_str());
        }
        if let (Some(v), Some(p)) = (vid, pid) {
            let vid_pid_lower = format!("{v:04x}:{p:04x}");
            if let Some(alias) = self.aliases.get(&vid_pid_lower) {
                return Some(alias.as_str());
            }
            for (key, value) in &self.aliases {
                if key.eq_ignore_ascii_case(&vid_pid_lower) {
                    return Some(value.as_str());
                }
            }
        }
        None
    }
}

/// Resolves the active `config.toml` path.
///
/// Prefers portable mode (`config.toml` next to the executable if it already exists),
/// otherwise uses `%APPDATA%\WireBatt\config.toml`.
pub fn resolve_config_path() -> PathBuf {
    if let Ok(exe_path) = std::env::current_exe() {
        if let Some(dir) = exe_path.parent() {
            let portable = dir.join("config.toml");
            if portable.exists() {
                return portable;
            }
        }
    }

    if let Some(base_dirs) = BaseDirs::new() {
        return base_dirs.config_dir().join("WireBatt").join("config.toml");
    }

    PathBuf::from("config.toml")
}

/// Parses and sanitizes a TOML string into [`AppConfig`].
pub fn parse_toml_str(content: &str) -> Result<AppConfig, ConfigError> {
    let parsed: AppConfig = toml::from_str(content)?;
    Ok(parsed.sanitized())
}

/// Strictly loads and parses a configuration file from `path`.
pub fn load_strict(path: &Path) -> Result<AppConfig, ConfigError> {
    let content = fs::read_to_string(path)?;
    parse_toml_str(&content)
}

/// Loads configuration from `path`, falling back to [`AppConfig::default()`] if missing or invalid.
pub fn load_from_path(path: &Path) -> AppConfig {
    load_strict(path).unwrap_or_default()
}

/// Atomically writes `config` to `path` via a same-directory temp file and rename.
pub fn save_atomic(path: &Path, config: &AppConfig) -> Result<(), ConfigError> {
    let sanitized = config.clone().sanitized();
    let toml_text = toml::to_string_pretty(&sanitized)?;

    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;

    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("config.toml");
    let seq = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let tmp_path = parent.join(format!("{file_name}.tmp.{}.{seq}", std::process::id()));

    let write_res = (|| -> std::io::Result<()> {
        let mut file = File::create(&tmp_path)?;
        file.write_all(toml_text.as_bytes())?;
        file.sync_all()?;
        Ok(())
    })();

    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(ConfigError::Io(err));
    }

    if let Err(err) = fs::rename(&tmp_path, path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(ConfigError::Io(err));
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unique_temp_dir(name: &str) -> PathBuf {
        let seq = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir().join(format!(
            "wirebatt_cfg_test_{name}_{}_{seq}",
            std::process::id()
        ))
    }

    #[test]
    fn parses_example_config_completely() {
        let example = include_str!("../config.example.toml");
        let cfg = parse_toml_str(example).expect("example config should parse");
        assert_eq!(cfg.general.poll_interval_secs, 60);
        assert_eq!(cfg.general.fast_poll_interval_secs, 5);
        assert!(cfg.notification.low_battery_enabled);
        assert_eq!(cfg.notification.low_battery_threshold, 20);
        assert_eq!(cfg.notification.hysteresis_percent, 5);
        assert_eq!(
            cfg.aliases.get("373b:1216").map(String::as_str),
            Some("ATK 蜻蜓 A9 Plus")
        );
        assert_eq!(cfg.custom_devices.len(), 1);
        assert_eq!(cfg.custom_devices[0].name, "ATK X1 Pro");
        assert_eq!(cfg.custom_devices[0].vid, 0x373B);
        assert_eq!(cfg.custom_devices[0].pid, 0x101A);
        assert_eq!(cfg.custom_devices[0].parse_device_type(), DeviceType::Mouse);
        assert!(cfg.bluetooth.enabled);
        assert!(cfg.update.check_on_startup);
        assert_eq!(
            cfg.bluetooth.ignored_devices,
            vec!["00:11:22:33:44:55".to_owned()]
        );
        assert_eq!(
            cfg.bluetooth
                .device_types
                .get("aa:bb:cc:dd:ee:ff")
                .map(String::as_str),
            Some("headset")
        );
    }

    #[test]
    fn missing_and_corrupt_files_fall_back_to_defaults() {
        let dir = unique_temp_dir("fallback");
        fs::create_dir_all(&dir).expect("create temp dir");

        let missing = dir.join("missing.toml");
        assert_eq!(load_from_path(&missing), AppConfig::default());

        let corrupt = dir.join("corrupt.toml");
        fs::write(&corrupt, "this is = [not valid toml").expect("write corrupt");
        assert_eq!(load_from_path(&corrupt), AppConfig::default());

        let partial = dir.join("partial.toml");
        fs::write(&partial, "[general]\npoll_interval_secs = 45\n").expect("write partial");
        let loaded = load_from_path(&partial);
        assert_eq!(loaded.general.poll_interval_secs, 45);
        assert_eq!(loaded.general.fast_poll_interval_secs, 5);
        assert!(loaded.notification.low_battery_enabled);
        assert_eq!(loaded.notification.low_battery_threshold, 20);
        assert!(loaded.update.check_on_startup);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn update_config_defaults_parses_and_round_trips() {
        let default_cfg = parse_toml_str("").expect("empty config parses");
        assert!(default_cfg.update.check_on_startup);

        let disabled_cfg =
            parse_toml_str("[update]\ncheck_on_startup = false\n").expect("parse disabled update");
        assert!(!disabled_cfg.update.check_on_startup);

        let dir = unique_temp_dir("update_roundtrip");
        let cfg_path = dir.join("config.toml");
        save_atomic(&cfg_path, &disabled_cfg).expect("save disabled update config");
        let reloaded = load_strict(&cfg_path).expect("reload disabled update config");
        assert!(!reloaded.update.check_on_startup);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn sanitizer_clamps_out_of_range_values() {
        let cfg = AppConfig {
            general: GeneralConfig {
                poll_interval_secs: 1,
                fast_poll_interval_secs: 99,
            },
            notification: NotificationConfig {
                low_battery_enabled: false,
                low_battery_threshold: 120,
                hysteresis_percent: 80,
            },
            bluetooth: BluetoothConfig::default(),
            update: UpdateConfig::default(),
            aliases: BTreeMap::new(),
            custom_devices: Vec::new(),
        }
        .sanitized();

        assert_eq!(cfg.general.poll_interval_secs, 5);
        assert_eq!(cfg.general.fast_poll_interval_secs, 5);
        assert_eq!(cfg.notification.low_battery_threshold, 99);
        assert_eq!(cfg.notification.hysteresis_percent, 50);
    }

    #[test]
    fn atomic_save_creates_and_overwrites_cleanly() {
        let dir = unique_temp_dir("atomic");
        let cfg_path = dir.join("nested").join("config.toml");

        let mut cfg = AppConfig::default();
        cfg.general.poll_interval_secs = 30;
        cfg.notification.low_battery_threshold = 15;
        cfg.aliases
            .insert("atk:373b:1216".to_owned(), "My ATK Mouse".to_owned());

        save_atomic(&cfg_path, &cfg).expect("first save");
        let first_read = load_strict(&cfg_path).expect("first read");
        assert_eq!(first_read, cfg);

        cfg.general.poll_interval_secs = 120;
        cfg.notification.low_battery_enabled = false;
        save_atomic(&cfg_path, &cfg).expect("overwrite save");
        let second_read = load_strict(&cfg_path).expect("second read");
        assert_eq!(second_read, cfg);

        // No leftover .tmp files
        let entries: Vec<_> = fs::read_dir(cfg_path.parent().expect("parent"))
            .expect("read_dir")
            .filter_map(Result::ok)
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(entries, vec!["config.toml".to_owned()]);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn alias_resolution_prefers_exact_id_then_vid_pid() {
        let mut cfg = AppConfig::default();
        cfg.aliases
            .insert("373b:1216".to_owned(), "By VIDPID".to_owned());
        cfg.aliases
            .insert("atk:373b:1216".to_owned(), "By Exact ID".to_owned());

        assert_eq!(
            cfg.resolve_alias("atk:373b:1216", Some(0x373B), Some(0x1216)),
            Some("By Exact ID")
        );
        assert_eq!(
            cfg.resolve_alias("other:373b:1216", Some(0x373B), Some(0x1216)),
            Some("By VIDPID")
        );
        assert_eq!(
            cfg.resolve_alias("unknown", Some(0x1111), Some(0x2222)),
            None
        );
    }

    #[test]
    fn bluetooth_config_ignores_and_overrides_device_types() {
        let toml_str = r#"
[bluetooth]
enabled = false
ignored_devices = ["AA:BB:CC:DD:EE:FF", "bt:112233445566", "My Speaker"]

[bluetooth.device_types]
"99:88:77:66:55:44" = "headset"
"bt:1234567890ab" = "keyboard"
"WH-1000XM5" = "headphones"
"#;
        let cfg = parse_toml_str(toml_str).expect("parse bluetooth config");
        assert!(!cfg.bluetooth.enabled);
        assert!(cfg
            .bluetooth
            .is_ignored("bt:aabbccddeeff", "aabbccddeeff", "Other"));
        assert!(cfg
            .bluetooth
            .is_ignored("bt:112233445566", "112233445566", "Mouse"));
        assert!(cfg
            .bluetooth
            .is_ignored("bt:000000000001", "000000000001", "My Speaker Mini"));
        assert!(!cfg
            .bluetooth
            .is_ignored("bt:000000000002", "000000000002", "Keychron K3"));

        assert_eq!(
            cfg.bluetooth
                .resolve_device_type("bt:998877665544", "998877665544", "Buds"),
            Some(DeviceType::Headset)
        );
        assert_eq!(
            cfg.bluetooth
                .resolve_device_type("bt:1234567890ab", "1234567890ab", "Board"),
            Some(DeviceType::Keyboard)
        );
        assert_eq!(
            cfg.bluetooth
                .resolve_device_type("bt:abcdefabcdef", "abcdefabcdef", "WH-1000XM5"),
            Some(DeviceType::Headset)
        );
        assert_eq!(
            cfg.bluetooth
                .resolve_device_type("bt:ffffffffffff", "ffffffffffff", "Unknown"),
            None
        );
    }
}
