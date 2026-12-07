//! Win32 `WM_DEVICECHANGE` USB hotplug listener with 800ms debounce.

use std::ffi::c_void;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use windows::core::PCWSTR;
use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW,
    GetWindowLongPtrW, KillTimer, PostMessageW, PostQuitMessage, RegisterClassW, SetTimer,
    SetWindowLongPtrW, TranslateMessage, UnregisterClassW, CREATESTRUCTW, GWLP_USERDATA, MSG,
    WINDOW_EX_STYLE, WM_CLOSE, WM_DESTROY, WM_DEVICECHANGE, WM_NCCREATE, WM_NCDESTROY, WM_TIMER,
    WNDCLASSW, WS_OVERLAPPEDWINDOW,
};

/// Default debounce window for rapid USB plug/unplug bursts.
pub const DEFAULT_HOTPLUG_DEBOUNCE: Duration = Duration::from_millis(800);

const DEBOUNCE_TIMER_ID: usize = 1;
const DBT_DEVICEARRIVAL: usize = 0x8000;
const DBT_DEVICEREMOVECOMPLETE: usize = 0x8004;
const DBT_DEVNODES_CHANGED: usize = 0x0007;

static CLASS_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Pure debounce state machine coalescing rapid device-change notifications.
#[derive(Debug, Clone)]
pub struct HotplugDebouncer {
    debounce: Duration,
    pending_deadline: Option<Instant>,
}

impl HotplugDebouncer {
    /// Creates a new debouncer with `debounce` duration.
    pub fn new(debounce: Duration) -> Self {
        Self {
            debounce,
            pending_deadline: None,
        }
    }

    /// Records a device-change event and pushes back the trigger deadline.
    pub fn record_event(&mut self, now: Instant) -> Instant {
        let deadline = now + self.debounce;
        self.pending_deadline = Some(deadline);
        deadline
    }

    /// Returns `true` once the deadline has elapsed, clearing the pending trigger.
    pub fn poll_ready(&mut self, now: Instant) -> bool {
        if let Some(deadline) = self.pending_deadline {
            if now >= deadline {
                self.pending_deadline = None;
                return true;
            }
        }
        false
    }

    /// Returns the currently scheduled deadline, if any.
    pub fn next_deadline(&self) -> Option<Instant> {
        self.pending_deadline
    }
}

struct ListenerState {
    debounce_ms: u32,
    on_hotplug: Box<dyn FnMut() + Send>,
}

/// Background hidden top-level Win32 window listening for `WM_DEVICECHANGE`.
pub struct DeviceNotifyListener {
    hwnd_raw: isize,
    join_handle: Option<JoinHandle<()>>,
}

impl DeviceNotifyListener {
    /// Starts the hidden Win32 listener thread and invokes `on_hotplug` after debouncing.
    pub fn start<F>(on_hotplug: F) -> Result<Self, String>
    where
        F: FnMut() + Send + 'static,
    {
        Self::start_with_debounce(DEFAULT_HOTPLUG_DEBOUNCE, on_hotplug)
    }

    /// Starts the listener with an explicit debounce interval.
    pub fn start_with_debounce<F>(debounce: Duration, on_hotplug: F) -> Result<Self, String>
    where
        F: FnMut() + Send + 'static,
    {
        let (ready_tx, ready_rx) = mpsc::sync_channel::<Result<isize, String>>(1);
        let debounce_ms = debounce.as_millis().clamp(50, 10_000) as u32;

        let join_handle = thread::spawn(move || {
            let seq = CLASS_COUNTER.fetch_add(1, Ordering::Relaxed);
            let class_name: Vec<u16> = format!("WireBattHotplug_{}_{}\0", std::process::id(), seq)
                .encode_utf16()
                .collect();
            let window_title: Vec<u16> = "WireBattHotplugWindow\0".encode_utf16().collect();

            // SAFETY: Standard Win32 module handle lookup for current process.
            let hmodule = match unsafe { GetModuleHandleW(None) } {
                Ok(h) => h,
                Err(e) => {
                    let _ = ready_tx.send(Err(format!("GetModuleHandleW failed: {e}")));
                    return;
                }
            };
            let hinstance = HINSTANCE(hmodule.0);

            let wc = WNDCLASSW {
                lpfnWndProc: Some(wnd_proc),
                hInstance: hinstance,
                lpszClassName: PCWSTR(class_name.as_ptr()),
                ..Default::default()
            };

            // SAFETY: `wc` points to valid nul-terminated class name for the registration call.
            let atom = unsafe { RegisterClassW(&wc) };
            if atom == 0 {
                let _ = ready_tx.send(Err("RegisterClassW failed".to_owned()));
                return;
            }

            let state = Box::new(ListenerState {
                debounce_ms,
                on_hotplug: Box::new(on_hotplug),
            });
            let state_ptr = Box::into_raw(state);

            // Top-level hidden window (not HWND_MESSAGE) is required to receive WM_DEVICECHANGE broadcasts.
            // SAFETY: Class was just registered; `state_ptr` ownership transfers to `WM_NCCREATE`/`WM_NCDESTROY`.
            let hwnd_res = unsafe {
                CreateWindowExW(
                    WINDOW_EX_STYLE::default(),
                    PCWSTR(class_name.as_ptr()),
                    PCWSTR(window_title.as_ptr()),
                    WS_OVERLAPPEDWINDOW,
                    0,
                    0,
                    0,
                    0,
                    None,
                    None,
                    Some(hinstance),
                    Some(state_ptr as *const c_void),
                )
            };

            let hwnd = match hwnd_res {
                Ok(h) => h,
                Err(e) => {
                    // SAFETY: `CreateWindowExW` failed so `WM_NCDESTROY` will not run.
                    unsafe {
                        drop(Box::from_raw(state_ptr));
                        let _ = UnregisterClassW(PCWSTR(class_name.as_ptr()), Some(hinstance));
                    }
                    let _ = ready_tx.send(Err(format!("CreateWindowExW failed: {e}")));
                    return;
                }
            };

            let _ = ready_tx.send(Ok(hwnd.0 as isize));

            let mut msg = MSG::default();
            // SAFETY: Standard Win32 message loop for the thread-local hidden window.
            while unsafe { GetMessageW(&mut msg, None, 0, 0) }.as_bool() {
                unsafe {
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
            }

            // SAFETY: Message loop exited after window destruction; unregister our unique class.
            unsafe {
                let _ = UnregisterClassW(PCWSTR(class_name.as_ptr()), Some(hinstance));
            }
        });

        let hwnd_raw = ready_rx
            .recv()
            .map_err(|e| format!("hotplug listener startup channel closed: {e}"))??;

        Ok(Self {
            hwnd_raw,
            join_handle: Some(join_handle),
        })
    }

    /// Posts `WM_CLOSE` to the hidden window and waits for the listener thread to exit.
    pub fn stop(mut self) {
        self.stop_inner();
    }

    fn stop_inner(&mut self) {
        if self.hwnd_raw != 0 {
            let hwnd = HWND(self.hwnd_raw as *mut c_void);
            // SAFETY: Posting `WM_CLOSE` across threads to a live window handle is safe.
            unsafe {
                let _ = PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
            }
            self.hwnd_raw = 0;
        }
        if let Some(handle) = self.join_handle.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for DeviceNotifyListener {
    fn drop(&mut self) {
        self.stop_inner();
    }
}

unsafe extern "system" fn wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_NCCREATE => {
            let cs = unsafe { &*(lparam.0 as *const CREATESTRUCTW) };
            unsafe {
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, cs.lpCreateParams as isize);
            }
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }
        WM_DEVICECHANGE => {
            let event = wparam.0;
            if matches!(
                event,
                DBT_DEVICEARRIVAL | DBT_DEVICEREMOVECOMPLETE | DBT_DEVNODES_CHANGED
            ) {
                let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *mut ListenerState;
                if !ptr.is_null() {
                    let state = unsafe { &*ptr };
                    unsafe {
                        SetTimer(Some(hwnd), DEBOUNCE_TIMER_ID, state.debounce_ms, None);
                    }
                }
            }
            LRESULT(1)
        }
        WM_TIMER => {
            if wparam.0 == DEBOUNCE_TIMER_ID {
                unsafe {
                    let _ = KillTimer(Some(hwnd), DEBOUNCE_TIMER_ID);
                }
                let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *mut ListenerState;
                if !ptr.is_null() {
                    let state = unsafe { &mut *ptr };
                    (state.on_hotplug)();
                }
                return LRESULT(0);
            }
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }
        WM_CLOSE => {
            unsafe {
                let _ = DestroyWindow(hwnd);
            }
            LRESULT(0)
        }
        WM_DESTROY => {
            unsafe { PostQuitMessage(0) };
            LRESULT(0)
        }
        WM_NCDESTROY => {
            let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *mut ListenerState;
            if !ptr.is_null() {
                unsafe {
                    SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
                    drop(Box::from_raw(ptr));
                }
            }
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debouncer_coalesces_bursts_into_single_trigger() {
        let mut debouncer = HotplugDebouncer::new(Duration::from_millis(800));
        let t0 = Instant::now();

        debouncer.record_event(t0);
        assert!(!debouncer.poll_ready(t0 + Duration::from_millis(400)));

        // Second event resets deadline to t0 + 400 + 800 = t0 + 1200ms
        debouncer.record_event(t0 + Duration::from_millis(400));
        assert!(!debouncer.poll_ready(t0 + Duration::from_millis(900)));
        assert!(debouncer.poll_ready(t0 + Duration::from_millis(1200)));
        assert!(!debouncer.poll_ready(t0 + Duration::from_millis(1300)));
    }

    #[test]
    fn device_notify_listener_starts_and_stops_cleanly() {
        let listener = DeviceNotifyListener::start(|| {}).expect("listener starts");
        listener.stop();
    }
}
