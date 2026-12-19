//! Event-driven Bluetooth monitoring via WinRT `DeviceWatcher` and BLE GATT `ValueChanged`.

use std::collections::{HashMap, HashSet};
use std::ptr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crossbeam_channel::{select, unbounded, Receiver, Sender};
use windows::core::{IInspectable, Interface, HSTRING};
use windows::Devices::Bluetooth::GenericAttributeProfile::{
    GattCharacteristic, GattCharacteristicProperties, GattCharacteristicUuids,
    GattClientCharacteristicConfigurationDescriptorValue, GattCommunicationStatus,
    GattDeviceService, GattServiceUuids, GattValueChangedEventArgs,
};
use windows::Devices::Bluetooth::{
    BluetoothCacheMode, BluetoothConnectionStatus, BluetoothLEDevice,
};
use windows::Devices::Enumeration::{
    DeviceInformation, DeviceInformationKind, DeviceInformationUpdate, DeviceWatcher,
};
use windows::Foundation::{IPropertyValue, TypedEventHandler};
use windows::Storage::Streams::DataReader;
use windows::Win32::Foundation::RPC_E_CHANGED_MODE;
use windows::Win32::System::Com::{CoInitializeEx, COINIT_MULTITHREADED};
use windows_collections::{IIterable, IMapView};

use crate::core::manager::UiCommand;
use crate::core::model::BatteryLevel;
use crate::protocols::bluetooth::{
    extract_mac_from_instance_id, list_connected_ble_device_ids, normalize_mac,
    BluetoothBatterySource,
};

const PROP_AEP_IS_CONNECTED: &str = "System.Devices.Aep.IsConnected";
const PROP_AEP_DEVICE_ADDRESS: &str = "System.Devices.Aep.DeviceAddress";
const PROP_PNP_BT_BATTERY: &str = "{104EA319-6EE2-4701-BD47-8DDBF425BBE5} 2";
const PROP_DEVICE_INSTANCE_ID: &str = "System.Devices.DeviceInstanceId";

const AEP_BLUETOOTH_SELECTOR: &str =
    "(System.Devices.Aep.ProtocolId:=\"{e0cbf06c-cd8b-4647-bb8a-263b43f0f974}\" OR System.Devices.Aep.ProtocolId:=\"{bb7bb05e-5972-42b5-94fc-76eaa7084d49}\")";
const PNP_BLUETOOTH_SELECTOR: &str =
    "(System.Devices.EnumeratorName:=\"BTHENUM\" OR System.Devices.EnumeratorName:=\"BTHLE\" OR System.Devices.EnumeratorName:=\"BTHLEDEVICE\")";

const TOPOLOGY_DEBOUNCE: Duration = Duration::from_millis(600);

#[derive(Debug, Default)]
struct PushStateInner {
    aep_watcher_active: bool,
    pnp_watcher_active: bool,
    ble_notify_macs: HashSet<String>,
    pushed_levels: HashMap<String, u8>,
}

/// Thread-safe registry tracking active Bluetooth push watchers, BLE Notify subscriptions,
/// and latest pushed battery levels.
#[derive(Debug, Default)]
pub struct BluetoothPushRegistry {
    inner: Mutex<PushStateInner>,
}

impl BluetoothPushRegistry {
    /// Creates an empty [`BluetoothPushRegistry`].
    pub fn new() -> Self {
        Self::default()
    }

    /// Records whether the WinRT AEP Bluetooth connection watcher is running.
    pub fn set_aep_watcher_active(&self, active: bool) {
        if let Ok(mut guard) = self.inner.lock() {
            guard.aep_watcher_active = active;
        }
    }

    /// Records whether the WinRT PnP `DEVPKEY_Bluetooth_Battery` watcher is running.
    pub fn set_pnp_watcher_active(&self, active: bool) {
        if let Ok(mut guard) = self.inner.lock() {
            guard.pnp_watcher_active = active;
        }
    }

    /// Returns `true` when at least one Bluetooth event watcher is active.
    pub fn is_watcher_active(&self) -> bool {
        self.inner
            .lock()
            .is_ok_and(|g| g.aep_watcher_active || g.pnp_watcher_active)
    }

    /// Returns `true` when the PnP battery property watcher is active.
    pub fn is_pnp_watcher_active(&self) -> bool {
        self.inner.lock().is_ok_and(|g| g.pnp_watcher_active)
    }

    /// Marks whether a BLE device (`mac`) currently has an active GATT `ValueChanged` Notify stream.
    pub fn set_ble_notify_active(&self, mac: &str, active: bool) {
        let key = normalize_mac(mac).unwrap_or_else(|| mac.to_ascii_lowercase());
        if let Ok(mut guard) = self.inner.lock() {
            if active {
                guard.ble_notify_macs.insert(key);
            } else {
                guard.ble_notify_macs.remove(&key);
            }
        }
    }

    /// Returns `true` if `mac` has an active BLE GATT Notify subscription.
    pub fn is_ble_notify_active(&self, mac: &str) -> bool {
        let key = normalize_mac(mac).unwrap_or_else(|| mac.to_ascii_lowercase());
        self.inner
            .lock()
            .is_ok_and(|g| g.ble_notify_macs.contains(&key))
    }

    /// Returns `true` if `mac` receives live push updates (via BLE GATT Notify or PnP battery watcher).
    ///
    /// Read-only BLE GATT devices without Notify support return `false` so polling stays active.
    pub fn is_push_capable(&self, mac: &str, source: Option<BluetoothBatterySource>) -> bool {
        let key = normalize_mac(mac).unwrap_or_else(|| mac.to_ascii_lowercase());
        let Ok(guard) = self.inner.lock() else {
            return false;
        };
        if guard.ble_notify_macs.contains(&key) {
            return true;
        }
        guard.pnp_watcher_active
            && matches!(
                source,
                Some(BluetoothBatterySource::Pnp | BluetoothBatterySource::PnpAndGatt)
            )
    }

    /// Stores a pushed battery reading (`0..=100`), returning `true` if new or changed.
    pub fn record_battery_push(&self, mac: &str, percent: u8) -> bool {
        let key = normalize_mac(mac).unwrap_or_else(|| mac.to_ascii_lowercase());
        let clamped = percent.min(100);
        let Ok(mut guard) = self.inner.lock() else {
            return false;
        };
        let changed = guard.pushed_levels.get(&key).copied() != Some(clamped);
        guard.pushed_levels.insert(key, clamped);
        changed
    }

    /// Returns the latest pushed battery percentage for `mac`, if available.
    pub fn latest_pushed_battery(&self, mac: &str) -> Option<u8> {
        let key = normalize_mac(mac).unwrap_or_else(|| mac.to_ascii_lowercase());
        self.inner
            .lock()
            .ok()
            .and_then(|g| g.pushed_levels.get(&key).copied())
    }

    /// Clears Notify and cached push state for `mac` on disconnect.
    pub fn clear_mac(&self, mac: &str) {
        let key = normalize_mac(mac).unwrap_or_else(|| mac.to_ascii_lowercase());
        if let Ok(mut guard) = self.inner.lock() {
            guard.ble_notify_macs.remove(&key);
            guard.pushed_levels.remove(&key);
        }
    }
}

/// Normalized Bluetooth event forwarded from WinRT watchers / GATT notifications.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BluetoothWatchEvent {
    ConnectionChanged {
        mac: Option<String>,
        connected: Option<bool>,
    },
    BatteryChanged {
        mac: String,
        percent: u8,
        source: BluetoothBatterySource,
    },
}

/// Returns `true` only when BLE characteristic supports `Notify` AND CCCD write succeeds.
pub fn should_enable_ble_notify(supports_notify: bool, cccd_write_ok: bool) -> bool {
    supports_notify && cccd_write_ok
}

/// Computes `(to_subscribe, to_unsubscribe)` for reconciling BLE GATT Notify subscriptions.
pub fn plan_ble_subscription_reconcile(
    connected_ble: &HashMap<String, String>,
    active_macs: &HashSet<String>,
) -> (Vec<(String, String)>, Vec<String>) {
    let mut to_subscribe: Vec<(String, String)> = connected_ble
        .iter()
        .filter(|(mac, _)| !active_macs.contains(*mac))
        .map(|(mac, id)| (mac.clone(), id.clone()))
        .collect();
    to_subscribe.sort_by(|a, b| a.0.cmp(&b.0));

    let mut to_unsubscribe: Vec<String> = active_macs
        .iter()
        .filter(|mac| !connected_ble.contains_key(*mac))
        .cloned()
        .collect();
    to_unsubscribe.sort();

    (to_subscribe, to_unsubscribe)
}

/// Dispatches a [`BluetoothWatchEvent`] into `registry` and `cmd_tx`.
///
/// Returns `true` when the caller should schedule a debounced topology refresh.
pub fn dispatch_bluetooth_watch_event(
    event: BluetoothWatchEvent,
    registry: &BluetoothPushRegistry,
    cmd_tx: &Sender<UiCommand>,
) -> bool {
    match event {
        BluetoothWatchEvent::BatteryChanged { mac, percent, .. } => {
            if let Some(norm) = normalize_mac(&mac) {
                let clamped = percent.min(100);
                if registry.record_battery_push(&norm, clamped) {
                    let _ = cmd_tx.send(UiCommand::BatteryPushUpdate {
                        device_id: format!("bt:{norm}"),
                        level: BatteryLevel::from_percent_clamped(clamped),
                    });
                }
            }
            false
        }
        BluetoothWatchEvent::ConnectionChanged { mac, connected } => {
            if connected == Some(false) {
                if let Some(m) = mac {
                    registry.clear_mac(&m);
                }
            }
            true
        }
    }
}

/// Extracts a normalized 12-char MAC from a WinRT Association Endpoint device ID.
pub fn extract_mac_from_aep_id(aep_id: &str) -> Option<String> {
    if let Some((_, tail)) = aep_id.rsplit_once('-') {
        if let Some(mac) = normalize_mac(tail) {
            return Some(mac);
        }
    }
    extract_mac_from_instance_id(aep_id)
}

enum WorkerSignal {
    Watch(BluetoothWatchEvent),
    Shutdown,
}

/// Background WinRT monitor running AEP connection watcher, PnP battery watcher,
/// and BLE GATT `ValueChanged` Notify subscriptions.
pub struct BluetoothEventMonitor {
    signal_tx: Option<Sender<WorkerSignal>>,
    join_handle: Option<JoinHandle<()>>,
}

impl BluetoothEventMonitor {
    /// Starts the Bluetooth event monitor when `enabled` is `true`, otherwise returns an inert handle.
    pub fn start(
        enabled: bool,
        push_registry: Arc<BluetoothPushRegistry>,
        cmd_tx: Sender<UiCommand>,
    ) -> Result<Self, String> {
        if !enabled {
            return Ok(Self {
                signal_tx: None,
                join_handle: None,
            });
        }

        let (signal_tx, signal_rx) = unbounded::<WorkerSignal>();
        let worker_tx = signal_tx.clone();
        let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel::<Result<(), String>>(1);

        let join_handle = thread::Builder::new()
            .name("wirebatt-bt-events".to_owned())
            .stack_size(256 * 1024)
            .spawn(move || {
                ensure_com_mta();
                run_monitor_worker(worker_tx, signal_rx, push_registry, cmd_tx, ready_tx);
            })
            .map_err(|e| format!("failed to spawn bluetooth event thread: {e}"))?;

        match ready_rx.recv() {
            Ok(Ok(())) => Ok(Self {
                signal_tx: Some(signal_tx),
                join_handle: Some(join_handle),
            }),
            Ok(Err(err)) => {
                let _ = join_handle.join();
                Err(err)
            }
            Err(err) => {
                let _ = join_handle.join();
                Err(format!("bluetooth event startup channel closed: {err}"))
            }
        }
    }

    /// Stops all active watchers and GATT Notify subscriptions and joins the background thread.
    pub fn stop(mut self) {
        self.stop_inner();
    }

    fn stop_inner(&mut self) {
        if let Some(tx) = self.signal_tx.take() {
            let _ = tx.send(WorkerSignal::Shutdown);
        }
        if let Some(handle) = self.join_handle.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for BluetoothEventMonitor {
    fn drop(&mut self) {
        self.stop_inner();
    }
}

fn ensure_com_mta() {
    // SAFETY: Standard per-thread COM MTA initialization for WinRT watchers.
    let hr = unsafe { CoInitializeEx(Some(ptr::null()), COINIT_MULTITHREADED) };
    if hr.is_err() && hr != RPC_E_CHANGED_MODE {
        crate::log_debug!("bluetooth monitor CoInitializeEx returned {hr:?}");
    }
}

struct AepWatcherGuard {
    watcher: DeviceWatcher,
    added_tok: i64,
    updated_tok: i64,
    removed_tok: i64,
    enum_tok: i64,
}

impl Drop for AepWatcherGuard {
    fn drop(&mut self) {
        let _ = self.watcher.RemoveAdded(self.added_tok);
        let _ = self.watcher.RemoveUpdated(self.updated_tok);
        let _ = self.watcher.RemoveRemoved(self.removed_tok);
        let _ = self.watcher.RemoveEnumerationCompleted(self.enum_tok);
        let _ = self.watcher.Stop();
    }
}

struct PnpWatcherGuard {
    watcher: DeviceWatcher,
    added_tok: i64,
    updated_tok: i64,
    removed_tok: i64,
    enum_tok: i64,
}

impl Drop for PnpWatcherGuard {
    fn drop(&mut self) {
        let _ = self.watcher.RemoveAdded(self.added_tok);
        let _ = self.watcher.RemoveUpdated(self.updated_tok);
        let _ = self.watcher.RemoveRemoved(self.removed_tok);
        let _ = self.watcher.RemoveEnumerationCompleted(self.enum_tok);
        let _ = self.watcher.Stop();
    }
}

struct BleNotifySubscription {
    mac: String,
    device: BluetoothLEDevice,
    service: GattDeviceService,
    characteristic: GattCharacteristic,
    token: i64,
}

impl Drop for BleNotifySubscription {
    fn drop(&mut self) {
        // Avoid blocking async CCCD writes on shutdown/disconnect; detach handler and close WinRT handles.
        let _ = self.characteristic.RemoveValueChanged(self.token);
        let _ = self.service.Close();
        let _ = self.device.Close();
    }
}

fn prop_string(map: &IMapView<HSTRING, IInspectable>, key: &str) -> Option<String> {
    let val = map.Lookup(&HSTRING::from(key)).ok()?;
    let pv: IPropertyValue = val.cast().ok()?;
    pv.GetString().ok().map(|s| s.to_string_lossy())
}

fn prop_bool(map: &IMapView<HSTRING, IInspectable>, key: &str) -> Option<bool> {
    let val = map.Lookup(&HSTRING::from(key)).ok()?;
    let pv: IPropertyValue = val.cast().ok()?;
    pv.GetBoolean().ok()
}

fn prop_u8(map: &IMapView<HSTRING, IInspectable>, key: &str) -> Option<u8> {
    let val = map.Lookup(&HSTRING::from(key)).ok()?;
    let pv: IPropertyValue = val.cast().ok()?;
    if let Ok(b) = pv.GetUInt8() {
        return Some(b.min(100));
    }
    if let Ok(u) = pv.GetUInt32() {
        return u8::try_from(u).ok().map(|v| v.min(100));
    }
    None
}

fn start_aep_watcher(tx: Sender<WorkerSignal>) -> windows::core::Result<AepWatcherGuard> {
    let props: IIterable<HSTRING> = vec![
        HSTRING::from(PROP_AEP_IS_CONNECTED),
        HSTRING::from(PROP_AEP_DEVICE_ADDRESS),
    ]
    .into();
    let watcher = DeviceInformation::CreateWatcherWithKindAqsFilterAndAdditionalProperties(
        &HSTRING::from(AEP_BLUETOOTH_SELECTOR),
        &props,
        DeviceInformationKind::AssociationEndpoint,
    )?;

    let enumerated = Arc::new(AtomicBool::new(false));
    let id_to_mac: Arc<Mutex<HashMap<String, String>>> = Arc::new(Mutex::new(HashMap::new()));

    let added_tx = tx.clone();
    let added_enum = Arc::clone(&enumerated);
    let added_map = Arc::clone(&id_to_mac);
    let added_tok = watcher.Added(&TypedEventHandler::<DeviceWatcher, DeviceInformation>::new(
        move |_, info| {
            let Some(info) = info.as_ref() else {
                return Ok(());
            };
            let id_str = info.Id().map(|s| s.to_string_lossy()).unwrap_or_default();
            let props = info.Properties().ok();
            let mac = props
                .as_ref()
                .and_then(|p| prop_string(p, PROP_AEP_DEVICE_ADDRESS))
                .and_then(|s| normalize_mac(&s))
                .or_else(|| extract_mac_from_aep_id(&id_str));
            let connected = props
                .as_ref()
                .and_then(|p| prop_bool(p, PROP_AEP_IS_CONNECTED));
            if let Some(ref m) = mac {
                if let Ok(mut g) = added_map.lock() {
                    g.insert(id_str, m.clone());
                }
            }
            if added_enum.load(Ordering::Acquire) {
                let _ = added_tx.send(WorkerSignal::Watch(
                    BluetoothWatchEvent::ConnectionChanged { mac, connected },
                ));
            }
            Ok(())
        },
    ))?;

    let upd_tx = tx.clone();
    let upd_enum = Arc::clone(&enumerated);
    let upd_map = Arc::clone(&id_to_mac);
    let updated_tok = watcher.Updated(&TypedEventHandler::<
        DeviceWatcher,
        DeviceInformationUpdate,
    >::new(move |_, upd| {
        let Some(upd) = upd.as_ref() else {
            return Ok(());
        };
        let id_str = upd.Id().map(|s| s.to_string_lossy()).unwrap_or_default();
        let props = upd.Properties().ok();
        let connected = props
            .as_ref()
            .and_then(|p| prop_bool(p, PROP_AEP_IS_CONNECTED));
        if connected.is_none() {
            return Ok(());
        }
        let mac = props
            .as_ref()
            .and_then(|p| prop_string(p, PROP_AEP_DEVICE_ADDRESS))
            .and_then(|s| normalize_mac(&s))
            .or_else(|| upd_map.lock().ok().and_then(|g| g.get(&id_str).cloned()))
            .or_else(|| extract_mac_from_aep_id(&id_str));
        if let Some(ref m) = mac {
            if let Ok(mut g) = upd_map.lock() {
                g.insert(id_str, m.clone());
            }
        }
        if upd_enum.load(Ordering::Acquire) {
            let _ = upd_tx.send(WorkerSignal::Watch(
                BluetoothWatchEvent::ConnectionChanged { mac, connected },
            ));
        }
        Ok(())
    }))?;

    let rem_tx = tx;
    let rem_enum = Arc::clone(&enumerated);
    let rem_map = Arc::clone(&id_to_mac);
    let removed_tok = watcher.Removed(&TypedEventHandler::<
        DeviceWatcher,
        DeviceInformationUpdate,
    >::new(move |_, upd| {
        let Some(upd) = upd.as_ref() else {
            return Ok(());
        };
        let id_str = upd.Id().map(|s| s.to_string_lossy()).unwrap_or_default();
        let mac = rem_map
            .lock()
            .ok()
            .and_then(|mut g| g.remove(&id_str))
            .or_else(|| extract_mac_from_aep_id(&id_str));
        if rem_enum.load(Ordering::Acquire) {
            let _ = rem_tx.send(WorkerSignal::Watch(
                BluetoothWatchEvent::ConnectionChanged {
                    mac,
                    connected: Some(false),
                },
            ));
        }
        Ok(())
    }))?;

    let enum_flag = Arc::clone(&enumerated);
    let enum_tok = watcher.EnumerationCompleted(
        &TypedEventHandler::<DeviceWatcher, IInspectable>::new(move |_, _| {
            enum_flag.store(true, Ordering::Release);
            Ok(())
        }),
    )?;

    watcher.Start()?;
    Ok(AepWatcherGuard {
        watcher,
        added_tok,
        updated_tok,
        removed_tok,
        enum_tok,
    })
}

fn start_pnp_watcher(tx: Sender<WorkerSignal>) -> windows::core::Result<PnpWatcherGuard> {
    let props: IIterable<HSTRING> = vec![
        HSTRING::from(PROP_PNP_BT_BATTERY),
        HSTRING::from(PROP_DEVICE_INSTANCE_ID),
    ]
    .into();
    let watcher = DeviceInformation::CreateWatcherWithKindAqsFilterAndAdditionalProperties(
        &HSTRING::from(PNP_BLUETOOTH_SELECTOR),
        &props,
        DeviceInformationKind::Device,
    )?;

    let enumerated = Arc::new(AtomicBool::new(false));
    let id_to_mac: Arc<Mutex<HashMap<String, String>>> = Arc::new(Mutex::new(HashMap::new()));

    let added_tx = tx.clone();
    let added_enum = Arc::clone(&enumerated);
    let added_map = Arc::clone(&id_to_mac);
    let added_tok = watcher.Added(&TypedEventHandler::<DeviceWatcher, DeviceInformation>::new(
        move |_, info| {
            let Some(info) = info.as_ref() else {
                return Ok(());
            };
            let id_str = info.Id().map(|s| s.to_string_lossy()).unwrap_or_default();
            let props = info.Properties().ok();
            let mac = props
                .as_ref()
                .and_then(|p| prop_string(p, PROP_DEVICE_INSTANCE_ID))
                .and_then(|inst| extract_mac_from_instance_id(&inst))
                .or_else(|| extract_mac_from_instance_id(&id_str));
            if let Some(ref m) = mac {
                if let Ok(mut g) = added_map.lock() {
                    g.insert(id_str, m.clone());
                }
            }
            if added_enum.load(Ordering::Acquire) {
                if let (Some(m), Some(pct)) = (
                    mac,
                    props.as_ref().and_then(|p| prop_u8(p, PROP_PNP_BT_BATTERY)),
                ) {
                    let _ =
                        added_tx.send(WorkerSignal::Watch(BluetoothWatchEvent::BatteryChanged {
                            mac: m,
                            percent: pct,
                            source: BluetoothBatterySource::Pnp,
                        }));
                }
            }
            Ok(())
        },
    ))?;

    let upd_tx = tx;
    let upd_enum = Arc::clone(&enumerated);
    let upd_map = Arc::clone(&id_to_mac);
    let updated_tok = watcher.Updated(&TypedEventHandler::<
        DeviceWatcher,
        DeviceInformationUpdate,
    >::new(move |_, upd| {
        let Some(upd) = upd.as_ref() else {
            return Ok(());
        };
        let id_str = upd.Id().map(|s| s.to_string_lossy()).unwrap_or_default();
        let props = upd.Properties().ok();
        let pct = props.as_ref().and_then(|p| prop_u8(p, PROP_PNP_BT_BATTERY));
        let mac = props
            .as_ref()
            .and_then(|p| prop_string(p, PROP_DEVICE_INSTANCE_ID))
            .and_then(|inst| extract_mac_from_instance_id(&inst))
            .or_else(|| upd_map.lock().ok().and_then(|g| g.get(&id_str).cloned()))
            .or_else(|| extract_mac_from_instance_id(&id_str));
        if let Some(ref m) = mac {
            if let Ok(mut g) = upd_map.lock() {
                g.insert(id_str, m.clone());
            }
        }
        if upd_enum.load(Ordering::Acquire) {
            if let (Some(m), Some(percent)) = (mac, pct) {
                let _ = upd_tx.send(WorkerSignal::Watch(BluetoothWatchEvent::BatteryChanged {
                    mac: m,
                    percent,
                    source: BluetoothBatterySource::Pnp,
                }));
            }
        }
        Ok(())
    }))?;

    let rem_map = Arc::clone(&id_to_mac);
    let removed_tok = watcher.Removed(&TypedEventHandler::<
        DeviceWatcher,
        DeviceInformationUpdate,
    >::new(move |_, upd| {
        if let Some(upd) = upd.as_ref() {
            if let Ok(id_h) = upd.Id() {
                let id_str = id_h.to_string_lossy();
                if let Ok(mut g) = rem_map.lock() {
                    g.remove(&id_str);
                }
            }
        }
        Ok(())
    }))?;

    let enum_flag = Arc::clone(&enumerated);
    let enum_tok = watcher.EnumerationCompleted(
        &TypedEventHandler::<DeviceWatcher, IInspectable>::new(move |_, _| {
            enum_flag.store(true, Ordering::Release);
            Ok(())
        }),
    )?;

    watcher.Start()?;
    Ok(PnpWatcherGuard {
        watcher,
        added_tok,
        updated_tok,
        removed_tok,
        enum_tok,
    })
}

fn try_subscribe_ble_battery(
    mac: &str,
    ble_device_id: &str,
    tx: &Sender<WorkerSignal>,
) -> Option<BleNotifySubscription> {
    let device = BluetoothLEDevice::FromIdAsync(&HSTRING::from(ble_device_id))
        .and_then(|op| op.get())
        .ok()?;
    let connected = device
        .ConnectionStatus()
        .is_ok_and(|s| s == BluetoothConnectionStatus::Connected);
    if !connected {
        let _ = device.Close();
        return None;
    }

    let battery_uuid = GattServiceUuids::Battery().ok()?;
    let char_uuid = GattCharacteristicUuids::BatteryLevel().ok()?;

    let services_res = device
        .GetGattServicesForUuidWithCacheModeAsync(battery_uuid, BluetoothCacheMode::Cached)
        .and_then(|op| op.get())
        .ok()?;
    if services_res.Status().ok() != Some(GattCommunicationStatus::Success) {
        let _ = device.Close();
        return None;
    }
    let services = services_res.Services().ok()?;
    let svc_count = services.Size().unwrap_or(0);

    for s_idx in 0..svc_count {
        let Ok(service) = services.GetAt(s_idx) else {
            continue;
        };
        let chars_res = service
            .GetCharacteristicsForUuidWithCacheModeAsync(char_uuid, BluetoothCacheMode::Cached)
            .and_then(|op| op.get());
        if let Ok(chars) = chars_res {
            if chars.Status().ok() == Some(GattCommunicationStatus::Success) {
                if let Ok(list) = chars.Characteristics() {
                    let c_count = list.Size().unwrap_or(0);
                    for c_idx in 0..c_count {
                        let Ok(ch) = list.GetAt(c_idx) else {
                            continue;
                        };
                        let props = ch
                            .CharacteristicProperties()
                            .unwrap_or(GattCharacteristicProperties::None);
                        let supports_notify = (props.0 & GattCharacteristicProperties::Notify.0)
                            != 0
                            || (props.0 & GattCharacteristicProperties::Indicate.0) != 0;
                        if !supports_notify {
                            continue;
                        }

                        let mac_owned = mac.to_owned();
                        let val_tx = tx.clone();
                        let Ok(token) =
                            ch.ValueChanged(&TypedEventHandler::<
                                GattCharacteristic,
                                GattValueChangedEventArgs,
                            >::new(move |_, args| {
                                let Some(args) = args.as_ref() else {
                                    return Ok(());
                                };
                                let Ok(buf) = args.CharacteristicValue() else {
                                    return Ok(());
                                };
                                if buf.Length().unwrap_or(0) >= 1 {
                                    if let Ok(reader) = DataReader::FromBuffer(&buf) {
                                        if let Ok(pct) = reader.ReadByte() {
                                            let _ = val_tx.send(WorkerSignal::Watch(
                                                BluetoothWatchEvent::BatteryChanged {
                                                    mac: mac_owned.clone(),
                                                    percent: pct.min(100),
                                                    source: BluetoothBatterySource::BleGatt,
                                                },
                                            ));
                                        }
                                    }
                                }
                                Ok(())
                            }))
                        else {
                            continue;
                        };

                        let cccd_val = if (props.0 & GattCharacteristicProperties::Notify.0) != 0 {
                            GattClientCharacteristicConfigurationDescriptorValue::Notify
                        } else {
                            GattClientCharacteristicConfigurationDescriptorValue::Indicate
                        };
                        let cccd_ok = ch
                            .WriteClientCharacteristicConfigurationDescriptorAsync(cccd_val)
                            .and_then(|op| op.get())
                            .is_ok_and(|st| st == GattCommunicationStatus::Success);

                        if should_enable_ble_notify(supports_notify, cccd_ok) {
                            return Some(BleNotifySubscription {
                                mac: mac.to_owned(),
                                device,
                                service,
                                characteristic: ch,
                                token,
                            });
                        }
                        let _ = ch.RemoveValueChanged(token);
                    }
                }
            }
        }
        let _ = service.Close();
    }

    let _ = device.Close();
    None
}

fn reconcile_ble_subscriptions(
    subscriptions: &mut HashMap<String, BleNotifySubscription>,
    push_registry: &BluetoothPushRegistry,
    tx: &Sender<WorkerSignal>,
) {
    let connected_ble = list_connected_ble_device_ids();
    let active_macs: HashSet<String> = subscriptions.keys().cloned().collect();
    let (to_subscribe, to_unsubscribe) =
        plan_ble_subscription_reconcile(&connected_ble, &active_macs);

    for mac in to_unsubscribe {
        subscriptions.remove(&mac);
        push_registry.set_ble_notify_active(&mac, false);
    }

    for (mac, ble_id) in to_subscribe {
        if let Some(sub) = try_subscribe_ble_battery(&mac, &ble_id, tx) {
            push_registry.set_ble_notify_active(&sub.mac, true);
            subscriptions.insert(mac, sub);
        } else {
            push_registry.set_ble_notify_active(&mac, false);
        }
    }
}

fn run_monitor_worker(
    worker_tx: Sender<WorkerSignal>,
    signal_rx: Receiver<WorkerSignal>,
    push_registry: Arc<BluetoothPushRegistry>,
    cmd_tx: Sender<UiCommand>,
    ready_tx: std::sync::mpsc::SyncSender<Result<(), String>>,
) {
    let aep_guard = match start_aep_watcher(worker_tx.clone()) {
        Ok(g) => {
            push_registry.set_aep_watcher_active(true);
            Some(g)
        }
        Err(err) => {
            crate::log_debug!("WinRT AEP Bluetooth watcher unavailable: {err}");
            None
        }
    };

    let pnp_guard = match start_pnp_watcher(worker_tx.clone()) {
        Ok(g) => {
            push_registry.set_pnp_watcher_active(true);
            Some(g)
        }
        Err(err) => {
            crate::log_debug!("WinRT PnP Bluetooth battery watcher unavailable: {err}");
            None
        }
    };

    let mut subscriptions: HashMap<String, BleNotifySubscription> = HashMap::new();
    reconcile_ble_subscriptions(&mut subscriptions, &push_registry, &worker_tx);

    let _ = ready_tx.send(Ok(()));

    let mut topology_deadline: Option<Instant> = None;

    loop {
        if let Some(deadline) = topology_deadline {
            let remaining = deadline.saturating_duration_since(Instant::now());
            select! {
                recv(signal_rx) -> msg => {
                    match msg {
                        Ok(WorkerSignal::Watch(ev)) => {
                            if dispatch_bluetooth_watch_event(ev, &push_registry, &cmd_tx) {
                                topology_deadline = Some(Instant::now() + TOPOLOGY_DEBOUNCE);
                            }
                        }
                        Ok(WorkerSignal::Shutdown) | Err(_) => break,
                    }
                }
                recv(crossbeam_channel::after(remaining)) -> _ => {
                    topology_deadline = None;
                    reconcile_ble_subscriptions(&mut subscriptions, &push_registry, &worker_tx);
                    let _ = cmd_tx.send(UiCommand::BluetoothTopologyChanged);
                }
            }
        } else {
            match signal_rx.recv() {
                Ok(WorkerSignal::Watch(ev)) => {
                    if dispatch_bluetooth_watch_event(ev, &push_registry, &cmd_tx) {
                        topology_deadline = Some(Instant::now() + TOPOLOGY_DEBOUNCE);
                    }
                }
                Ok(WorkerSignal::Shutdown) | Err(_) => break,
            }
        }
    }

    for mac in subscriptions.keys().cloned().collect::<Vec<_>>() {
        push_registry.set_ble_notify_active(&mac, false);
    }
    subscriptions.clear();
    drop(pnp_guard);
    drop(aep_guard);
    push_registry.set_pnp_watcher_active(false);
    push_registry.set_aep_watcher_active(false);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn push_registry_tracks_pnp_ble_notify_and_readonly_fallback() {
        let reg = BluetoothPushRegistry::new();
        assert!(!reg.is_watcher_active());
        assert!(!reg.is_push_capable("aabbccddeeff", Some(BluetoothBatterySource::Pnp)));

        // Active PnP watcher makes Classic/PnP devices push-capable, but NOT read-only BLE GATT
        reg.set_pnp_watcher_active(true);
        assert!(reg.is_watcher_active());
        assert!(reg.is_push_capable("aabbccddeeff", Some(BluetoothBatterySource::Pnp)));
        assert!(reg.is_push_capable("aabbccddeeff", Some(BluetoothBatterySource::PnpAndGatt)));
        assert!(!reg.is_push_capable("112233445566", Some(BluetoothBatterySource::BleGatt)));

        // Enabling BLE GATT Notify makes that MAC push-capable
        reg.set_ble_notify_active("11:22:33:44:55:66", true);
        assert!(reg.is_ble_notify_active("112233445566"));
        assert!(reg.is_push_capable("112233445566", Some(BluetoothBatterySource::BleGatt)));

        assert!(reg.record_battery_push("11:22:33:44:55:66", 77));
        assert!(!reg.record_battery_push("112233445566", 77)); // duplicate skipped
        assert_eq!(reg.latest_pushed_battery("112233445566"), Some(77));

        reg.clear_mac("112233445566");
        assert!(!reg.is_ble_notify_active("112233445566"));
        assert_eq!(reg.latest_pushed_battery("112233445566"), None);
    }

    #[test]
    fn notify_fallback_and_subscription_reconcile_plan_work_deterministically() {
        assert!(should_enable_ble_notify(true, true));
        assert!(!should_enable_ble_notify(false, true));
        assert!(!should_enable_ble_notify(true, false));

        let mut connected = HashMap::new();
        connected.insert("112233445566".to_owned(), "ble#1".to_owned());
        connected.insert("aabbccddeeff".to_owned(), "ble#2".to_owned());

        let mut active = HashSet::new();
        active.insert("112233445566".to_owned());
        active.insert("998877665544".to_owned());

        let (to_sub, to_unsub) = plan_ble_subscription_reconcile(&connected, &active);
        assert_eq!(
            to_sub,
            vec![("aabbccddeeff".to_owned(), "ble#2".to_owned())]
        );
        assert_eq!(to_unsub, vec!["998877665544".to_owned()]);
    }

    #[test]
    fn dispatch_forwards_battery_push_and_clears_mac_on_disconnect() {
        let reg = BluetoothPushRegistry::new();
        let (tx, rx) = unbounded();

        reg.set_ble_notify_active("aabbccddeeff", true);
        let need_topo = dispatch_bluetooth_watch_event(
            BluetoothWatchEvent::BatteryChanged {
                mac: "AA:BB:CC:DD:EE:FF".to_owned(),
                percent: 68,
                source: BluetoothBatterySource::BleGatt,
            },
            &reg,
            &tx,
        );
        assert!(!need_topo);
        assert_eq!(
            rx.try_recv().expect("push cmd"),
            UiCommand::BatteryPushUpdate {
                device_id: "bt:aabbccddeeff".to_owned(),
                level: BatteryLevel::Percent(68),
            }
        );

        // Duplicate level is suppressed
        dispatch_bluetooth_watch_event(
            BluetoothWatchEvent::BatteryChanged {
                mac: "aabbccddeeff".to_owned(),
                percent: 68,
                source: BluetoothBatterySource::BleGatt,
            },
            &reg,
            &tx,
        );
        assert!(rx.try_recv().is_err());

        // Disconnect triggers topology refresh and clears cached MAC state
        let need_topo_disc = dispatch_bluetooth_watch_event(
            BluetoothWatchEvent::ConnectionChanged {
                mac: Some("aabbccddeeff".to_owned()),
                connected: Some(false),
            },
            &reg,
            &tx,
        );
        assert!(need_topo_disc);
        assert!(!reg.is_ble_notify_active("aabbccddeeff"));
        assert_eq!(reg.latest_pushed_battery("aabbccddeeff"), None);
    }

    #[test]
    fn extracts_mac_from_aep_identifiers() {
        assert_eq!(
            extract_mac_from_aep_id("Bluetooth#Bluetooth11:22:33:44:55:66-aa:bb:cc:dd:ee:ff"),
            Some("aabbccddeeff".to_owned())
        );
        assert_eq!(
            extract_mac_from_aep_id("BluetoothLE#BluetoothLE00:11:22:33:44:55-66:77:88:99:aa:bb"),
            Some("66778899aabb".to_owned())
        );
    }

    #[test]
    fn live_bluetooth_event_monitor_starts_and_stops_cleanly() {
        let reg = Arc::new(BluetoothPushRegistry::new());
        let (tx, _rx) = unbounded();
        let monitor =
            BluetoothEventMonitor::start(true, Arc::clone(&reg), tx).expect("monitor starts");
        monitor.stop();
        assert!(!reg.is_watcher_active());
    }
}
