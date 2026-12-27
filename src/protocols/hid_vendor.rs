//! Generic Vendor HID transport, bus scanning, and byte formatting helpers.

use std::ffi::CString;
use std::sync::Mutex;

use hidapi::{HidApi, HidDevice};

use crate::core::bus::{BusScanner, HidDeviceInfo};
use crate::core::model::DeviceError;

static SHARED_HID_API: Mutex<Option<HidApi>> = Mutex::new(None);

fn with_shared_hid_api<R>(
    f: impl FnOnce(&mut HidApi) -> Result<R, DeviceError>,
) -> Result<R, DeviceError> {
    let mut guard = SHARED_HID_API
        .lock()
        .map_err(|_| DeviceError::Io("shared HidApi lock poisoned".to_owned()))?;
    if guard.is_none() {
        let mut api = HidApi::new()
            .map_err(|e| DeviceError::Io(format!("failed to initialize HidApi: {e}")))?;
        let _ = api.reset_devices();
        *guard = Some(api);
    }
    let Some(api) = guard.as_mut() else {
        return Err(DeviceError::Io("shared HidApi missing".to_owned()));
    };
    f(api)
}

/// Runs `f` with a shared, lazily-initialized [`HidApi`] context without retaining device lists.
pub fn with_hid_api<R>(
    f: impl FnOnce(&HidApi) -> Result<R, DeviceError>,
) -> Result<R, DeviceError> {
    with_shared_hid_api(|api| f(api))
}

/// Opens a HID interface directly by its OS device path using the shared [`HidApi`] context.
pub fn open_hid_transport_by_path(path: &str) -> Result<HidApiTransport, DeviceError> {
    with_shared_hid_api(|api| open_hid_by_path(api, path))
}

/// Default read timeout for HID queries in milliseconds (200-500ms recommended).
pub const DEFAULT_HID_TIMEOUT_MS: i32 = 300;

/// Formats a byte slice as space-separated uppercase hexadecimal bytes.
pub fn format_hex(bytes: &[u8]) -> String {
    bytes
        .iter()
        .map(|b| format!("{b:02X}"))
        .collect::<Vec<_>>()
        .join(" ")
}

/// Synchronous request/response transport over a single HID interface.
pub trait HidTransport: Send {
    /// Writes `request` and reads response bytes into `response` within `timeout_ms`.
    fn write_and_read(
        &mut self,
        request: &[u8],
        response: &mut [u8],
        timeout_ms: i32,
    ) -> Result<usize, DeviceError>;

    /// Reads an additional input report without writing a new request.
    ///
    /// Useful for devices that stream idle/keepalive frames before the actual command reply.
    fn read_next(&mut self, _response: &mut [u8], _timeout_ms: i32) -> Result<usize, DeviceError> {
        Err(DeviceError::Timeout)
    }

    /// Writes `request` without waiting for a response report.
    fn write_only(&mut self, _request: &[u8]) -> Result<(), DeviceError> {
        Err(DeviceError::Unsupported(
            "write_only not implemented".to_owned(),
        ))
    }

    /// Sends a HID Feature report over the control endpoint.
    fn send_feature_report(&mut self, _data: &[u8]) -> Result<(), DeviceError> {
        Err(DeviceError::Unsupported(
            "send_feature_report not implemented".to_owned(),
        ))
    }

    /// Reads a HID Feature report over the control endpoint (`buf[0]` holds the Report ID).
    fn get_feature_report(&mut self, _buf: &mut [u8]) -> Result<usize, DeviceError> {
        Err(DeviceError::Unsupported(
            "get_feature_report not implemented".to_owned(),
        ))
    }

    /// Drains any stale queued input reports using non-blocking reads.
    fn flush_input(&mut self) {
        let mut drain = [0u8; 64];
        for _ in 0..16 {
            if self.read_next(&mut drain, 0).is_err() {
                break;
            }
        }
    }
}

/// Real `hidapi` implementation of [`HidTransport`].
pub struct HidApiTransport {
    device: HidDevice,
}

impl HidApiTransport {
    /// Wraps an already opened [`HidDevice`].
    pub fn new(device: HidDevice) -> Self {
        Self { device }
    }

    /// Reads the HID Report Descriptor bytes for diagnostic inspection.
    pub fn report_descriptor(&self) -> Result<Vec<u8>, DeviceError> {
        let mut buf = [0u8; 4096];
        let len = self
            .device
            .get_report_descriptor(&mut buf)
            .map_err(|e| DeviceError::Io(format!("get_report_descriptor failed: {e}")))?;
        Ok(buf[..len].to_vec())
    }

    /// Performs a passive read without writing a request (useful for diagnostics).
    pub fn read_passive(
        &mut self,
        response: &mut [u8],
        timeout_ms: i32,
    ) -> Result<usize, DeviceError> {
        let read_len = self
            .device
            .read_timeout(response, timeout_ms)
            .map_err(|e| DeviceError::Io(format!("hid passive read failed: {e}")))?;
        if read_len == 0 {
            return Err(DeviceError::Timeout);
        }
        Ok(read_len)
    }
}

impl HidTransport for HidApiTransport {
    fn write_and_read(
        &mut self,
        request: &[u8],
        response: &mut [u8],
        timeout_ms: i32,
    ) -> Result<usize, DeviceError> {
        self.device
            .write(request)
            .map_err(|e| DeviceError::Io(format!("hid write failed: {e}")))?;

        let read_len = self
            .device
            .read_timeout(response, timeout_ms)
            .map_err(|e| DeviceError::Io(format!("hid read failed: {e}")))?;

        if read_len == 0 {
            return Err(DeviceError::Timeout);
        }

        Ok(read_len)
    }

    fn read_next(&mut self, response: &mut [u8], timeout_ms: i32) -> Result<usize, DeviceError> {
        self.read_passive(response, timeout_ms)
    }

    fn write_only(&mut self, request: &[u8]) -> Result<(), DeviceError> {
        self.device
            .write(request)
            .map(|_| ())
            .map_err(|e| DeviceError::Io(format!("hid write failed: {e}")))
    }

    fn send_feature_report(&mut self, data: &[u8]) -> Result<(), DeviceError> {
        self.device
            .send_feature_report(data)
            .map_err(|e| DeviceError::Io(format!("hid send_feature_report failed: {e}")))
    }

    fn get_feature_report(&mut self, buf: &mut [u8]) -> Result<usize, DeviceError> {
        self.device
            .get_feature_report(buf)
            .map_err(|e| DeviceError::Io(format!("hid get_feature_report failed: {e}")))
    }
}

/// Opens a HID interface by its OS device path.
pub fn open_hid_by_path(api: &HidApi, path: &str) -> Result<HidApiTransport, DeviceError> {
    let c_path = CString::new(path)
        .map_err(|_| DeviceError::Io("HID device path contains interior NUL byte".to_owned()))?;
    let device = api
        .open_path(&c_path)
        .map_err(|e| DeviceError::Io(format!("failed to open HID path '{path}': {e}")))?;
    Ok(HidApiTransport::new(device))
}

/// Real USB/HID bus scanner backed by `hidapi`.
#[derive(Debug, Default, Clone, Copy)]
pub struct HidBusScanner;

impl HidBusScanner {
    /// Creates a new [`HidBusScanner`].
    pub fn new() -> Self {
        Self
    }
}

impl BusScanner for HidBusScanner {
    fn scan(&self) -> Result<Vec<HidDeviceInfo>, DeviceError> {
        with_shared_hid_api(|api| {
            api.refresh_devices()
                .map_err(|e| DeviceError::Io(format!("failed to refresh HID device list: {e}")))?;

            let mut list = Vec::new();
            for info in api.device_list() {
                list.push(HidDeviceInfo {
                    path: info.path().to_string_lossy().into_owned(),
                    vendor_id: info.vendor_id(),
                    product_id: info.product_id(),
                    usage_page: info.usage_page(),
                    usage: info.usage(),
                    interface_number: info.interface_number(),
                    manufacturer: info.manufacturer_string().map(str::to_owned),
                    product: info.product_string().map(str::to_owned),
                    serial_number: info.serial_number().map(str::to_owned),
                });
            }
            let _ = api.reset_devices();
            Ok(list)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_hex_produces_uppercase_space_separated_bytes() {
        assert_eq!(format_hex(&[0x08, 0x04, 0x00, 0x49]), "08 04 00 49");
        assert_eq!(format_hex(&[]), "");
    }
}
