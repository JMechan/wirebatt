//! Windows platform integrations (console attach, USB/power/BT events, notifications, autostart).

pub mod autostart;
pub mod bluetooth_notify;
pub mod device_notify;
pub mod toast;

use windows::Win32::System::Console::{AttachConsole, ATTACH_PARENT_PROCESS};

/// Attaches stdout/stderr to the parent console when running a GUI-subsystem binary from CLI.
pub fn attach_parent_console() {
    // SAFETY: Standard Win32 call; failure simply means no parent console exists.
    let _ = unsafe { AttachConsole(ATTACH_PARENT_PROCESS) };
}
