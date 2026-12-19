//! Win32 `WM_DEVICECHANGE` (interface-filtered) and `WM_POWERBROADCAST` listener with 800ms debounce.

use std::ffi::c_void;
use std::mem::size_of;
use std::ptr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use windows::core::{GUID, PCWSTR};
use windows::Win32::Foundation::{HANDLE, HINSTANCE, HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW,
    GetWindowLongPtrW, KillTimer, PostMessageW, PostQuitMessage, RegisterClassW,
    RegisterDeviceNotificationW, SetTimer, SetWindowLongPtrW, TranslateMessage, UnregisterClassW,
    UnregisterDeviceNotification, CREATESTRUCTW, DEVICE_NOTIFY_WINDOW_HANDLE,
    DEV_BROADCAST_DEVICEINTERFACE_W, DEV_BROADCAST_HDR, GWLP_USERDATA, HDEVNOTIFY, MSG,
    WINDOW_EX_STYLE, WM_CLOSE, WM_CREATE, WM_DESTROY, WM_DEVICECHANGE, WM_NCCREATE, WM_NCDESTROY,
    WM_POWERBROADCAST, WM_TIMER, WNDCLASSW, WS_OVERLAPPEDWINDOW,
};

/// Default debounce window for rapid USB plug/unplug bursts.
pub const DEFAULT_HOTPLUG_DEBOUNCE: Duration = Duration::from_millis(800);

const DEBOUNCE_TIMER_ID: usize = 1;
const DBT_DEVICEARRIVAL: usize = 0x8000;
const DBT_DEVICEREMOVECOMPLETE: usize = 0x8004;
const DBT_DEVNODES_CHANGED: usize = 0x0007;
const DBT_DEVTYP_DEVICEINTERFACE: u32 = 0x0000_0005;
const PBT_APMRESUMESUSPEND: usize = 0x0007;
const PBT_APMRESUMEAUTOMATIC: usize = 0x0012;

/// HID device interface class GUID (`GUID_DEVINTERFACE_HID`).
pub const GUID_DEVINTERFACE_HID: GUID = GUID::from_u128(0x4D1E55B2_F16F_11CF_88CB_001111000030);
/// Bluetooth radio interface GUID (`GUID_BTHPORT_DEVICE_INTERFACE`).
pub const GUID_BTHPORT_DEVICE_INTERFACE: GUID =
    GUID::from_u128(0x0850302A_B344_4FDA_9BE9_90576B8D46F0);
/// Bluetooth LE GATT service interface GUID (`GUID_BLUETOOTH_GATT_SERVICE_DEVICE_INTERFACE`).
pub const GUID_BLUETOOTH_GATT_SERVICE_DEVICE_INTERFACE: GUID =
    GUID::from_u128(0x6E3BB679_4372_40C8_9EAA_4509DF260CD8);
/// Xbox USB / Wireless Adapter interface GUID (`XUSB`).
pub const GUID_DEVINTERFACE_XUSB: GUID = GUID::from_u128(0xEC87F1E3_C13B_4100_B5F7_8B84D54260CB);

const PERIPHERAL_INTERFACE_GUIDS: [GUID; 4] = [
    GUID_DEVINTERFACE_HID,
    GUID_BTHPORT_DEVICE_INTERFACE,
    GUID_BLUETOOTH_GATT_SERVICE_DEVICE_INTERFACE,
    GUID_DEVINTERFACE_XUSB,
];

static CLASS_COUNTER: AtomicU64 = AtomicU64::new(0);

/// High-level platform event emitted by [`DeviceNotifyListener`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeviceNotifyEvent {
    InterfaceChanged,
    SystemResume,
}

/// Returns `true` if `guid` matches one of WireBatt's monitored peripheral interface classes.
pub fn is_relevant_interface_guid(guid: GUID) -> bool {
    PERIPHERAL_INTERFACE_GUIDS.contains(&guid)
}

/// Returns `true` if a `WM_POWERBROADCAST` `wParam` represents system wake/resume.
pub fn is_wake_power_event(wparam: usize) -> bool {
    matches!(wparam, PBT_APMRESUMEAUTOMATIC | PBT_APMRESUMESUSPEND)
}

/// Determines whether a `WM_DEVICECHANGE` message should trigger a debounced device refresh.
///
/// When `interface_filter_active` is `true`, only arrival/removal events carrying one of the
/// subscribed peripheral interface GUIDs are accepted, filtering out unrelated hardware noise.
pub fn should_trigger_device_change(
    wparam: usize,
    device_type: Option<u32>,
    interface_guid: Option<GUID>,
    interface_filter_active: bool,
) -> bool {
    if interface_filter_active {
        matches!(wparam, DBT_DEVICEARRIVAL | DBT_DEVICEREMOVECOMPLETE)
            && device_type == Some(DBT_DEVTYP_DEVICEINTERFACE)
            && interface_guid.is_some_and(is_relevant_interface_guid)
    } else {
        matches!(
            wparam,
            DBT_DEVICEARRIVAL | DBT_DEVICEREMOVECOMPLETE | DBT_DEVNODES_CHANGED
        )
    }
}

/// Coalesces events arriving inside the same debounce window, giving [`DeviceNotifyEvent::SystemResume`] precedence.
pub fn merge_pending_event(
    existing: Option<DeviceNotifyEvent>,
    incoming: DeviceNotifyEvent,
) -> DeviceNotifyEvent {
    match (existing, incoming) {
        (Some(DeviceNotifyEvent::SystemResume), _) | (_, DeviceNotifyEvent::SystemResume) => {
            DeviceNotifyEvent::SystemResume
        }
        _ => DeviceNotifyEvent::InterfaceChanged,
    }
}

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
    interface_filter_active: bool,
    notify_handles: Vec<HDEVNOTIFY>,
    pending_event: Option<DeviceNotifyEvent>,
    on_event: Box<dyn FnMut(DeviceNotifyEvent) + Send>,
}

/// Background hidden top-level Win32 window listening for filtered `WM_DEVICECHANGE` and `WM_POWERBROADCAST`.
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

    /// Starts the listener with an explicit debounce interval, invoking `on_hotplug` on any event.
    pub fn start_with_debounce<F>(debounce: Duration, mut on_hotplug: F) -> Result<Self, String>
    where
        F: FnMut() + Send + 'static,
    {
        Self::start_with_events(debounce, move |_ev| on_hotplug())
    }

    /// Starts the listener with default debounce and typed [`DeviceNotifyEvent`] callbacks.
    pub fn start_events<F>(on_event: F) -> Result<Self, String>
    where
        F: FnMut(DeviceNotifyEvent) + Send + 'static,
    {
        Self::start_with_events(DEFAULT_HOTPLUG_DEBOUNCE, on_event)
    }

    /// Starts the listener with explicit debounce interval and typed [`DeviceNotifyEvent`] callbacks.
    pub fn start_with_events<F>(debounce: Duration, on_event: F) -> Result<Self, String>
    where
        F: FnMut(DeviceNotifyEvent) + Send + 'static,
    {
        let (ready_tx, ready_rx) = mpsc::sync_channel::<Result<isize, String>>(1);
        let debounce_ms = debounce.as_millis().clamp(50, 10_000) as u32;

        let join_handle = thread::Builder::new()
            .name("wirebatt-hotplug".to_owned())
            .stack_size(256 * 1024)
            .spawn(move || {
                let seq = CLASS_COUNTER.fetch_add(1, Ordering::Relaxed);
                let class_name: Vec<u16> =
                    format!("WireBattHotplug_{}_{}\0", std::process::id(), seq)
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
                    interface_filter_active: false,
                    notify_handles: Vec::new(),
                    pending_event: None,
                    on_event: Box::new(on_event),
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
            })
            .map_err(|e| format!("failed to spawn hotplug listener thread: {e}"))?;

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

unsafe fn register_peripheral_interfaces(hwnd: HWND) -> Vec<HDEVNOTIFY> {
    let mut handles = Vec::with_capacity(PERIPHERAL_INTERFACE_GUIDS.len());
    for guid in PERIPHERAL_INTERFACE_GUIDS {
        let filter = DEV_BROADCAST_DEVICEINTERFACE_W {
            dbcc_size: size_of::<DEV_BROADCAST_DEVICEINTERFACE_W>() as u32,
            dbcc_devicetype: DBT_DEVTYP_DEVICEINTERFACE,
            dbcc_reserved: 0,
            dbcc_classguid: guid,
            dbcc_name: [0],
        };
        // SAFETY: `hwnd` is a live window handle and `filter` is initialized per Win32 spec.
        match unsafe {
            RegisterDeviceNotificationW(
                HANDLE(hwnd.0),
                ptr::from_ref(&filter).cast(),
                DEVICE_NOTIFY_WINDOW_HANDLE,
            )
        } {
            Ok(handle) => handles.push(handle),
            Err(err) => {
                crate::log_debug!("RegisterDeviceNotificationW({guid:?}) failed: {err}");
            }
        }
    }
    handles
}

unsafe fn extract_device_change_info(
    wparam: WPARAM,
    lparam: LPARAM,
) -> (Option<u32>, Option<GUID>) {
    if !matches!(wparam.0, DBT_DEVICEARRIVAL | DBT_DEVICEREMOVECOMPLETE) || lparam.0 == 0 {
        return (None, None);
    }
    // SAFETY: Caller verified non-null `lparam` for arrival/removal `WM_DEVICECHANGE`.
    let hdr = unsafe { &*(lparam.0 as *const DEV_BROADCAST_HDR) };
    if (hdr.dbch_size as usize) < size_of::<DEV_BROADCAST_HDR>() {
        return (None, None);
    }
    if hdr.dbch_devicetype.0 == DBT_DEVTYP_DEVICEINTERFACE
        && (hdr.dbch_size as usize) >= size_of::<DEV_BROADCAST_DEVICEINTERFACE_W>()
    {
        // SAFETY: `dbch_size` guarantees `DEV_BROADCAST_DEVICEINTERFACE_W` header + GUID are valid.
        let iface = unsafe { &*(lparam.0 as *const DEV_BROADCAST_DEVICEINTERFACE_W) };
        (Some(hdr.dbch_devicetype.0), Some(iface.dbcc_classguid))
    } else {
        (Some(hdr.dbch_devicetype.0), None)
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
        WM_CREATE => {
            let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *mut ListenerState;
            if !ptr.is_null() {
                let state = unsafe { &mut *ptr };
                let handles = unsafe { register_peripheral_interfaces(hwnd) };
                state.interface_filter_active = !handles.is_empty();
                state.notify_handles = handles;
            }
            LRESULT(0)
        }
        WM_DEVICECHANGE => {
            let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *mut ListenerState;
            if !ptr.is_null() {
                let state = unsafe { &mut *ptr };
                let (device_type, iface_guid) =
                    unsafe { extract_device_change_info(wparam, lparam) };
                if should_trigger_device_change(
                    wparam.0,
                    device_type,
                    iface_guid,
                    state.interface_filter_active,
                ) {
                    state.pending_event = Some(merge_pending_event(
                        state.pending_event,
                        DeviceNotifyEvent::InterfaceChanged,
                    ));
                    unsafe {
                        SetTimer(Some(hwnd), DEBOUNCE_TIMER_ID, state.debounce_ms, None);
                    }
                }
            }
            LRESULT(1)
        }
        WM_POWERBROADCAST => {
            if is_wake_power_event(wparam.0) {
                let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *mut ListenerState;
                if !ptr.is_null() {
                    let state = unsafe { &mut *ptr };
                    state.pending_event = Some(merge_pending_event(
                        state.pending_event,
                        DeviceNotifyEvent::SystemResume,
                    ));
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
                    let ev = state
                        .pending_event
                        .take()
                        .unwrap_or(DeviceNotifyEvent::InterfaceChanged);
                    (state.on_event)(ev);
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
            let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *mut ListenerState;
            if !ptr.is_null() {
                let state = unsafe { &mut *ptr };
                for handle in state.notify_handles.drain(..) {
                    // SAFETY: Handle was returned by `RegisterDeviceNotificationW` on this window.
                    unsafe {
                        let _ = UnregisterDeviceNotification(handle);
                    }
                }
            }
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
    fn filters_peripheral_interface_guids_and_ignores_unrelated_devices() {
        assert!(is_relevant_interface_guid(GUID_DEVINTERFACE_HID));
        assert!(is_relevant_interface_guid(GUID_BTHPORT_DEVICE_INTERFACE));
        assert!(is_relevant_interface_guid(
            GUID_BLUETOOTH_GATT_SERVICE_DEVICE_INTERFACE
        ));
        assert!(is_relevant_interface_guid(GUID_DEVINTERFACE_XUSB));

        let storage_volume_guid = GUID::from_u128(0x53F5630D_B6BF_11D0_94F2_00A0C91EFB8B);
        assert!(!is_relevant_interface_guid(storage_volume_guid));

        assert!(should_trigger_device_change(
            DBT_DEVICEARRIVAL,
            Some(DBT_DEVTYP_DEVICEINTERFACE),
            Some(GUID_DEVINTERFACE_HID),
            true
        ));
        assert!(should_trigger_device_change(
            DBT_DEVICEREMOVECOMPLETE,
            Some(DBT_DEVTYP_DEVICEINTERFACE),
            Some(GUID_BTHPORT_DEVICE_INTERFACE),
            true
        ));
        // Unrelated storage volume interface and generic DBT_DEVNODES_CHANGED are suppressed
        assert!(!should_trigger_device_change(
            DBT_DEVICEARRIVAL,
            Some(DBT_DEVTYP_DEVICEINTERFACE),
            Some(storage_volume_guid),
            true
        ));
        assert!(!should_trigger_device_change(
            DBT_DEVNODES_CHANGED,
            None,
            None,
            true
        ));
        // Unfiltered fallback still handles DBT_DEVNODES_CHANGED
        assert!(should_trigger_device_change(
            DBT_DEVNODES_CHANGED,
            None,
            None,
            false
        ));
    }

    #[test]
    fn classifies_wake_events_and_coalesces_with_resume_priority() {
        assert!(is_wake_power_event(PBT_APMRESUMEAUTOMATIC));
        assert!(is_wake_power_event(PBT_APMRESUMESUSPEND));
        assert!(!is_wake_power_event(0x0004)); // PBT_APMSUSPEND

        assert_eq!(
            merge_pending_event(None, DeviceNotifyEvent::InterfaceChanged),
            DeviceNotifyEvent::InterfaceChanged
        );
        assert_eq!(
            merge_pending_event(
                Some(DeviceNotifyEvent::InterfaceChanged),
                DeviceNotifyEvent::SystemResume
            ),
            DeviceNotifyEvent::SystemResume
        );
        assert_eq!(
            merge_pending_event(
                Some(DeviceNotifyEvent::SystemResume),
                DeviceNotifyEvent::InterfaceChanged
            ),
            DeviceNotifyEvent::SystemResume
        );
    }

    #[test]
    fn device_notify_listener_starts_and_stops_cleanly() {
        let listener = DeviceNotifyListener::start_events(|_| {}).expect("listener starts");
        listener.stop();
    }
}
