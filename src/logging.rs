//! Zero-dependency lightweight stderr logger with `RUST_LOG` level filtering.

use std::fmt;
use std::io::Write;
use std::sync::atomic::{AtomicU8, Ordering};

/// Log severity levels ordered from most restrictive to most verbose.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
#[repr(u8)]
pub enum LogLevel {
    Off = 0,
    Error = 1,
    Warn = 2,
    Info = 3,
    Debug = 4,
}

impl LogLevel {
    fn tag(self) -> &'static str {
        match self {
            Self::Off => "OFF",
            Self::Error => "ERROR",
            Self::Warn => "WARN",
            Self::Info => "INFO",
            Self::Debug => "DEBUG",
        }
    }
}

static MAX_LEVEL: AtomicU8 = AtomicU8::new(LogLevel::Warn as u8);

fn parse_single_level(raw: &str) -> Option<LogLevel> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "off" | "none" => Some(LogLevel::Off),
        "error" => Some(LogLevel::Error),
        "warn" | "warning" => Some(LogLevel::Warn),
        "info" => Some(LogLevel::Info),
        "debug" | "trace" => Some(LogLevel::Debug),
        _ => None,
    }
}

/// Parses a `RUST_LOG` directive string into a global [`LogLevel`].
///
/// Supports plain levels (`"debug"`, `"off"`) as well as comma-separated target
/// directives (`"warn,wirebatt=info"`). Prefers `wirebatt=...` over global fallback,
/// and falls back to [`LogLevel::Warn`] when empty or unrecognized.
pub fn parse_log_level(raw: &str) -> LogLevel {
    let mut global_level: Option<LogLevel> = None;
    let mut crate_level: Option<LogLevel> = None;

    for part in raw.split(',') {
        let entry = part.trim();
        if entry.is_empty() {
            continue;
        }
        if let Some((target, lvl_str)) = entry.split_once('=') {
            let target = target.trim();
            if target.eq_ignore_ascii_case("wirebatt")
                || target.to_ascii_lowercase().starts_with("wirebatt::")
            {
                if let Some(lvl) = parse_single_level(lvl_str) {
                    crate_level = Some(crate_level.map_or(lvl, |prev| prev.max(lvl)));
                }
            }
        } else if let Some(lvl) = parse_single_level(entry) {
            global_level = Some(lvl);
        }
    }

    crate_level.or(global_level).unwrap_or(LogLevel::Warn)
}

/// Reads `RUST_LOG` from the environment and updates the active max log level.
pub fn init_from_env() {
    let level = std::env::var("RUST_LOG")
        .ok()
        .map_or(LogLevel::Warn, |v| parse_log_level(&v));
    MAX_LEVEL.store(level as u8, Ordering::Relaxed);
}

/// Returns `true` when messages at `level` should be emitted.
#[inline]
pub fn is_enabled(level: LogLevel) -> bool {
    level != LogLevel::Off && (level as u8) <= MAX_LEVEL.load(Ordering::Relaxed)
}

/// Writes a formatted log line to `stderr`.
pub fn emit(level: LogLevel, args: fmt::Arguments<'_>) {
    let mut stderr = std::io::stderr().lock();
    let _ = writeln!(stderr, "[{}] {args}", level.tag());
}

#[macro_export]
macro_rules! log_error {
    ($($arg:tt)*) => {
        if $crate::logging::is_enabled($crate::logging::LogLevel::Error) {
            $crate::logging::emit($crate::logging::LogLevel::Error, format_args!($($arg)*));
        }
    };
}

#[macro_export]
macro_rules! log_warn {
    ($($arg:tt)*) => {
        if $crate::logging::is_enabled($crate::logging::LogLevel::Warn) {
            $crate::logging::emit($crate::logging::LogLevel::Warn, format_args!($($arg)*));
        }
    };
}

#[macro_export]
macro_rules! log_info {
    ($($arg:tt)*) => {
        if $crate::logging::is_enabled($crate::logging::LogLevel::Info) {
            $crate::logging::emit($crate::logging::LogLevel::Info, format_args!($($arg)*));
        }
    };
}

#[macro_export]
macro_rules! log_debug {
    ($($arg:tt)*) => {
        if $crate::logging::is_enabled($crate::logging::LogLevel::Debug) {
            $crate::logging::emit($crate::logging::LogLevel::Debug, format_args!($($arg)*));
        }
    };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_plain_and_targeted_rust_log_values() {
        assert_eq!(parse_log_level(""), LogLevel::Warn);
        assert_eq!(parse_log_level("invalid"), LogLevel::Warn);
        assert_eq!(parse_log_level("off"), LogLevel::Off);
        assert_eq!(parse_log_level("none"), LogLevel::Off);
        assert_eq!(parse_log_level("error"), LogLevel::Error);
        assert_eq!(parse_log_level("WARN"), LogLevel::Warn);
        assert_eq!(parse_log_level("info"), LogLevel::Info);
        assert_eq!(parse_log_level("debug"), LogLevel::Debug);
        assert_eq!(parse_log_level("trace"), LogLevel::Debug);
        assert_eq!(parse_log_level("wirebatt=debug"), LogLevel::Debug);
        assert_eq!(parse_log_level("warn,wirebatt=info"), LogLevel::Info);
        assert_eq!(
            parse_log_level("error,wirebatt::core=debug,other=info"),
            LogLevel::Debug
        );
        assert_eq!(parse_log_level("other=debug,warn"), LogLevel::Warn);
    }
}
