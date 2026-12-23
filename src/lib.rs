//! WireBatt library entry point and CLI argument parsing.

pub mod config;
pub mod core;
pub mod devices;
pub mod diag;
pub mod logging;
pub mod platform;
pub mod protocols;
pub mod ui;

use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::config::{load_from_path, save_atomic, AppConfig};
use crate::core::manager::{ConfigBackend, DiagBackend};
use crate::core::provider::ProviderRegistry;
use crate::devices::{build_default_registry, build_default_registry_with_bt_push};
use crate::platform::bluetooth_notify::BluetoothPushRegistry;

/// File-backed [`ConfigBackend`] using atomic TOML persistence.
pub struct FileConfigBackend {
    path: PathBuf,
    bt_push: Option<Arc<BluetoothPushRegistry>>,
}

impl FileConfigBackend {
    /// Creates a [`FileConfigBackend`] bound to `path`.
    pub fn new(path: PathBuf) -> Self {
        Self {
            path,
            bt_push: None,
        }
    }

    /// Creates a [`FileConfigBackend`] that preserves a shared [`BluetoothPushRegistry`] across reloads.
    pub fn with_bt_push(path: PathBuf, bt_push: Arc<BluetoothPushRegistry>) -> Self {
        Self {
            path,
            bt_push: Some(bt_push),
        }
    }
}

impl ConfigBackend for FileConfigBackend {
    fn load(&mut self) -> AppConfig {
        load_from_path(&self.path)
    }

    fn save(&mut self, config: &AppConfig) -> Result<(), String> {
        save_atomic(&self.path, config).map_err(|e| e.to_string())
    }

    fn rebuild_registry(&mut self, config: &AppConfig) -> Option<ProviderRegistry> {
        Some(match &self.bt_push {
            Some(push) => build_default_registry_with_bt_push(config, Arc::clone(push)),
            None => build_default_registry(config),
        })
    }
}

/// Live hardware [`DiagBackend`] exporting diagnostic reports to disk.
pub struct LiveDiagBackend;

impl DiagBackend for LiveDiagBackend {
    fn export(&mut self, path: &Path) -> Result<(), String> {
        let report = diag::run_diagnostics();
        diag::write_report(path, &report).map_err(|e| e.to_string())
    }
}

/// Execution mode selected via command-line arguments.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CliMode {
    /// Run in system tray background mode (default when no arguments are given).
    Tray,
    /// Run hardware diagnostic scan and optionally write the report to a file.
    Diag { output: Option<PathBuf> },
    /// Run continuous console monitoring mode.
    Watch,
    /// Print command-line usage information.
    Help,
    /// Print application version information.
    Version,
}

/// Returns the formatted CLI help text.
pub fn usage_text() -> &'static str {
    "\
WireBatt — Lightweight wireless peripheral battery monitor

USAGE:
    wirebatt [OPTIONS]

OPTIONS:
    (none)               Start in Windows system tray mode
    --diag               Run HID, Bluetooth, and XInput hardware diagnostics
    -o, --out <PATH>     Write diagnostic report to <PATH> (requires --diag)
    --watch              Monitor connected devices continuously in the console
    -h, --help           Print help information
    -V, --version        Print version information"
}

/// Parses command-line arguments (excluding `argv[0]`) into a [`CliMode`].
pub fn parse_args<I, S>(args: I) -> Result<CliMode, String>
where
    I: IntoIterator<Item = S>,
    S: Into<String>,
{
    let mut iter = args.into_iter().map(Into::into);
    let mut diag = false;
    let mut watch = false;
    let mut output: Option<PathBuf> = None;

    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "-h" | "--help" => return Ok(CliMode::Help),
            "-V" | "--version" => return Ok(CliMode::Version),
            "--diag" => diag = true,
            "--watch" => watch = true,
            "-o" | "--out" => {
                let path = iter
                    .next()
                    .ok_or_else(|| format!("option '{arg}' requires a file path"))?;
                if path.trim().is_empty() {
                    return Err(format!("option '{arg}' requires a non-empty file path"));
                }
                output = Some(PathBuf::from(path));
            }
            other => {
                if let Some(value) = other.strip_prefix("--out=") {
                    if value.trim().is_empty() {
                        return Err("option '--out=' requires a non-empty file path".to_owned());
                    }
                    output = Some(PathBuf::from(value));
                } else {
                    return Err(format!("unknown argument: '{other}'"));
                }
            }
        }
    }

    if diag && watch {
        return Err("'--diag' and '--watch' cannot be used together".to_owned());
    }

    if output.is_some() && !diag {
        return Err("'--out' can only be used together with '--diag'".to_owned());
    }

    if diag {
        Ok(CliMode::Diag { output })
    } else if watch {
        Ok(CliMode::Watch)
    } else {
        Ok(CliMode::Tray)
    }
}

/// Normalizes a version string by trimming whitespace and stripping an optional leading `v`/`V`.
pub fn normalize_version_str(raw: &str) -> &str {
    let trimmed = raw.trim();
    trimmed
        .strip_prefix('v')
        .or_else(|| trimmed.strip_prefix('V'))
        .unwrap_or(trimmed)
}

/// Returns the active application version string, preferring `WIREBATT_VERSION` when non-empty.
pub fn app_version() -> &'static str {
    let raw = match option_env!("WIREBATT_VERSION") {
        Some(ver) if !normalize_version_str(ver).is_empty() => ver,
        _ => env!("CARGO_PKG_VERSION"),
    };
    normalize_version_str(raw)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_version_strings_and_exposes_app_version() {
        assert_eq!(normalize_version_str("v0.2.1"), "0.2.1");
        assert_eq!(normalize_version_str("V1.0.0-beta.1"), "1.0.0-beta.1");
        assert_eq!(normalize_version_str("  0.2.1  "), "0.2.1");
        assert_eq!(normalize_version_str("v"), "");
        assert_eq!(normalize_version_str(""), "");
        assert!(!app_version().is_empty());
        assert!(!app_version().starts_with('v'));
        assert!(!app_version().starts_with('V'));
    }

    #[test]
    fn parses_default_tray_mode() {
        let mode = parse_args(Vec::<String>::new());
        assert_eq!(mode, Ok(CliMode::Tray));
    }

    #[test]
    fn parses_diag_with_and_without_output() {
        assert_eq!(parse_args(["--diag"]), Ok(CliMode::Diag { output: None }));
        assert_eq!(
            parse_args(["--diag", "--out", "report.txt"]),
            Ok(CliMode::Diag {
                output: Some(PathBuf::from("report.txt"))
            })
        );
        assert_eq!(
            parse_args(["--diag", "-o", "diag.log"]),
            Ok(CliMode::Diag {
                output: Some(PathBuf::from("diag.log"))
            })
        );
        assert_eq!(
            parse_args(["--diag", "--out=out.txt"]),
            Ok(CliMode::Diag {
                output: Some(PathBuf::from("out.txt"))
            })
        );
    }

    #[test]
    fn parses_watch_help_and_version() {
        assert_eq!(parse_args(["--watch"]), Ok(CliMode::Watch));
        assert_eq!(parse_args(["-h"]), Ok(CliMode::Help));
        assert_eq!(parse_args(["--help"]), Ok(CliMode::Help));
        assert_eq!(parse_args(["-V"]), Ok(CliMode::Version));
        assert_eq!(parse_args(["--version"]), Ok(CliMode::Version));
    }

    #[test]
    fn rejects_invalid_or_conflicting_arguments() {
        assert!(parse_args(["--unknown"]).is_err());
        assert!(parse_args(["--diag", "--out"]).is_err());
        assert!(parse_args(["--diag", "--out="]).is_err());
        assert!(parse_args(["--out", "report.txt"]).is_err());
        assert!(parse_args(["--diag", "--watch"]).is_err());
    }
}
