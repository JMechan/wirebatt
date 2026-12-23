//! Windows platform integrations (console attach, ctrl-c handler, USB/power/BT events, notifications, autostart).

pub mod autostart;
pub mod bluetooth_notify;
pub mod device_notify;
pub mod toast;
pub mod update;

use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use windows::core::{BOOL, PCWSTR};
use windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_FAILED};
use windows::Win32::System::Console::{
    AttachConsole, SetConsoleCtrlHandler, ATTACH_PARENT_PROCESS, CTRL_BREAK_EVENT,
    CTRL_CLOSE_EVENT, CTRL_C_EVENT,
};
use windows::Win32::System::Memory::{
    SetProcessWorkingSetSizeEx, SETPROCESSWORKINGSETSIZEEX_FLAGS,
};
use windows::Win32::System::Threading::{CreateEventW, GetCurrentProcess, SetEvent, INFINITE};
use windows::Win32::UI::WindowsAndMessaging::{MsgWaitForMultipleObjects, QS_ALLINPUT};

type CtrlHandlerFn = Box<dyn Fn() + Send + Sync>;

static CTRL_HANDLER: OnceLock<Mutex<Option<CtrlHandlerFn>>> = OnceLock::new();
static CTRL_REGISTERED: AtomicBool = AtomicBool::new(false);

/// Attaches stdout/stderr to the parent console when running a GUI-subsystem binary from CLI.
pub fn attach_parent_console() {
    // SAFETY: Standard Win32 call; failure simply means no parent console exists.
    let _ = unsafe { AttachConsole(ATTACH_PARENT_PROCESS) };
}

/// Returns `true` if a Win32 console control event should trigger graceful shutdown.
pub fn is_ctrl_exit_event(ctrl_type: u32) -> bool {
    matches!(
        ctrl_type,
        CTRL_C_EVENT | CTRL_BREAK_EVENT | CTRL_CLOSE_EVENT
    )
}

unsafe extern "system" fn console_ctrl_handler(ctrl_type: u32) -> BOOL {
    if !is_ctrl_exit_event(ctrl_type) {
        return BOOL(0);
    }
    if let Some(lock) = CTRL_HANDLER.get() {
        if let Ok(guard) = lock.lock() {
            if let Some(cb) = guard.as_ref() {
                cb();
                return BOOL(1);
            }
        }
    }
    BOOL(0)
}

/// Installs a process-wide Win32 console Ctrl-C / Break / Close handler.
pub fn install_ctrlc_handler<F>(handler: F) -> Result<(), String>
where
    F: Fn() + Send + Sync + 'static,
{
    let slot = CTRL_HANDLER.get_or_init(|| Mutex::new(None));
    let mut guard = slot
        .lock()
        .map_err(|_| "console ctrl handler lock poisoned".to_owned())?;
    *guard = Some(Box::new(handler));
    drop(guard);

    if !CTRL_REGISTERED.swap(true, Ordering::SeqCst) {
        // SAFETY: `console_ctrl_handler` matches the Win32 `PHANDLER_ROUTINE` signature.
        if let Err(err) = unsafe { SetConsoleCtrlHandler(Some(console_ctrl_handler), true) } {
            CTRL_REGISTERED.store(false, Ordering::SeqCst);
            return Err(format!("SetConsoleCtrlHandler failed: {err}"));
        }
    }
    Ok(())
}

static LAST_TRIM_AT: OnceLock<Mutex<Option<Instant>>> = OnceLock::new();

/// Returns `true` when enough time has elapsed since `last_trim` to trim the working set again.
pub fn should_trim_working_set(
    last_trim: Option<Instant>,
    now: Instant,
    min_interval: Duration,
) -> bool {
    last_trim.is_none_or(|prev| now.saturating_duration_since(prev) >= min_interval)
}

/// Asks Windows to move cold pages from the process working set to the standby list.
///
/// Safe and non-destructive: pages are soft-faulted back from RAM if accessed again.
pub fn trim_working_set() {
    // SAFETY: Passing `usize::MAX` for both min and max instructs Windows to trim unused pages.
    unsafe {
        let _ = SetProcessWorkingSetSizeEx(
            GetCurrentProcess(),
            usize::MAX,
            usize::MAX,
            SETPROCESSWORKINGSETSIZEEX_FLAGS(0),
        );
    }
}

/// Trims the process working set if at least `min_interval` has passed since the last trim.
pub fn trim_working_set_throttled(min_interval: Duration) -> bool {
    let now = Instant::now();
    let slot = LAST_TRIM_AT.get_or_init(|| Mutex::new(None));
    let Ok(mut guard) = slot.lock() else {
        return false;
    };
    if !should_trim_working_set(*guard, now, min_interval) {
        return false;
    }
    *guard = Some(now);
    drop(guard);
    trim_working_set();
    true
}

/// Cross-thread Win32 auto-reset event used to wake a UI message loop with zero polling.
pub struct Win32WakeEvent {
    handle: isize,
}

impl Win32WakeEvent {
    /// Creates an initially unsignaled, auto-reset Win32 event object.
    pub fn new() -> Result<Self, String> {
        // SAFETY: Creates an unnamed auto-reset event owned by this RAII wrapper.
        let handle = unsafe { CreateEventW(None, false, false, PCWSTR::null()) }
            .map_err(|e| format!("CreateEventW failed: {e}"))?;
        Ok(Self {
            handle: handle.0 as isize,
        })
    }

    /// Signals the event, waking a thread blocked in [`Self::wait_for_message_or_signal`].
    pub fn signal(&self) {
        if self.handle != 0 {
            // SAFETY: `self.handle` remains valid until `Drop`.
            unsafe {
                let _ = SetEvent(HANDLE(self.handle as *mut c_void));
            }
        }
    }

    /// Blocks until either a Win32 message enters the thread queue or [`Self::signal`] is called.
    pub fn wait_for_message_or_signal(&self) -> Result<(), String> {
        let handles = [HANDLE(self.handle as *mut c_void)];
        // SAFETY: `handles` contains a single live event handle owned by `self`.
        let wait_res =
            unsafe { MsgWaitForMultipleObjects(Some(&handles), false, INFINITE, QS_ALLINPUT) };
        if wait_res == WAIT_FAILED {
            Err("MsgWaitForMultipleObjects failed".to_owned())
        } else {
            Ok(())
        }
    }
}

impl Drop for Win32WakeEvent {
    fn drop(&mut self) {
        if self.handle != 0 {
            // SAFETY: Closes the event handle created in `Win32WakeEvent::new`.
            unsafe {
                let _ = CloseHandle(HANDLE(self.handle as *mut c_void));
            }
            self.handle = 0;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognizes_console_exit_control_events() {
        assert!(is_ctrl_exit_event(CTRL_C_EVENT));
        assert!(is_ctrl_exit_event(CTRL_BREAK_EVENT));
        assert!(is_ctrl_exit_event(CTRL_CLOSE_EVENT));
        assert!(!is_ctrl_exit_event(999));
    }

    #[test]
    fn working_set_trim_throttle_respects_min_interval() {
        let t0 = Instant::now();
        let interval = Duration::from_secs(30);
        assert!(should_trim_working_set(None, t0, interval));
        assert!(!should_trim_working_set(
            Some(t0),
            t0 + Duration::from_secs(10),
            interval
        ));
        assert!(should_trim_working_set(
            Some(t0),
            t0 + Duration::from_secs(30),
            interval
        ));
    }

    #[test]
    fn win32_wake_event_wakes_cross_thread_waiter() {
        let ev = std::sync::Arc::new(Win32WakeEvent::new().expect("create wake event"));
        let ev_sig = std::sync::Arc::clone(&ev);
        let signaller = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(20));
            ev_sig.signal();
        });
        ev.wait_for_message_or_signal().expect("wait succeeds");
        signaller.join().expect("signaller joins");
    }
}
