//! Background polling engine, dynamic tiered cadence, sleep debounce, and low-battery alerts.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crossbeam_channel::{after, select, unbounded, Receiver, Sender};

use crate::config::{AppConfig, GeneralConfig, NotificationConfig};
use crate::core::bus::{BusScanner, CachedBusScanner};
use crate::core::model::{BatteryLevel, BatteryTier, DeviceError, DeviceSnapshot, PowerState};
use crate::core::provider::{DeviceHandle, ProviderRegistry, UpdateCapability};

/// Duration of elevated 5-second polling after wake-up or USB hotplug.
pub const FAST_POLL_WINDOW: Duration = Duration::from_secs(30);
/// Multiplier applied to `poll_interval_secs` when idle (no online devices) or all online devices support push.
pub const ADAPTIVE_FALLBACK_MULTIPLIER: u64 = 5;
/// Maximum stretched fallback polling interval (seconds).
pub const MAX_ADAPTIVE_FALLBACK_SECS: u64 = 600;

/// Commands sent from the UI/CLI thread to the background manager thread.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UiCommand {
    RefreshNow,
    HotplugDetected,
    SystemResumed,
    BluetoothTopologyChanged,
    BatteryPushUpdate {
        device_id: String,
        level: BatteryLevel,
    },
    SetPollInterval(u64),
    SetLowBatteryAlert {
        enabled: bool,
        threshold: u8,
    },
    SetUpdateCheckEnabled(bool),
    ReloadConfig,
    ExportDiag(PathBuf),
    Shutdown,
}

/// Events emitted from the background manager thread to the UI/CLI thread.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ManagerEvent {
    DevicesUpdated(Vec<DeviceSnapshot>),
    LowBatteryTriggered {
        device_id: String,
        device_name: String,
        level: BatteryLevel,
    },
    ConfigSaved(AppConfig),
    DiagExported(Result<PathBuf, String>),
}

/// Decoupled persistence backend for reloading and saving [`AppConfig`].
pub trait ConfigBackend: Send {
    /// Loads the latest configuration.
    fn load(&mut self) -> AppConfig;
    /// Atomically persists the updated configuration.
    fn save(&mut self, config: &AppConfig) -> Result<(), String>;
    /// Optionally rebuilds the provider registry after a config reload.
    fn rebuild_registry(&mut self, _config: &AppConfig) -> Option<ProviderRegistry> {
        None
    }
}

/// Decoupled backend for exporting hardware diagnostic reports.
pub trait DiagBackend: Send {
    /// Generates and writes a diagnostic report to `path`.
    fn export(&mut self, path: &Path) -> Result<(), String>;
}

/// Per-device cached state used for sleep debounce and alert hysteresis.
#[derive(Debug, Clone)]
pub struct CachedDeviceState {
    pub snapshot: DeviceSnapshot,
    pub low_battery_notified: bool,
    pub capability: UpdateCapability,
}

/// Alert descriptor produced by [`BatteryStateTracker`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LowBatteryAlert {
    pub device_id: String,
    pub device_name: String,
    pub level: BatteryLevel,
}

/// Pure deterministic state tracker for sleep debounce, hysteresis alerts, and polling cadence.
#[derive(Debug, Default)]
pub struct BatteryStateTracker {
    devices: HashMap<String, CachedDeviceState>,
    order: Vec<String>,
    fast_poll_until: Option<Instant>,
}

impl BatteryStateTracker {
    /// Creates an empty state tracker.
    pub fn new() -> Self {
        Self::default()
    }

    /// Extends the temporary fast-polling window (e.g. after hotplug).
    pub fn trigger_fast_poll_window(&mut self, now: Instant) {
        let target = now + FAST_POLL_WINDOW;
        self.fast_poll_until = Some(
            self.fast_poll_until
                .map_or(target, |existing| existing.max(target)),
        );
    }

    /// Removes devices that are no longer present in the latest bus discovery.
    pub fn prune_missing(&mut self, active_ids: &HashSet<String>) {
        self.devices.retain(|id, _| active_ids.contains(id));
        self.order.retain(|id| active_ids.contains(id));
    }

    /// Applies a successful poll snapshot with sleep debounce and low-battery hysteresis.
    pub fn apply_poll_success(
        &mut self,
        mut incoming: DeviceSnapshot,
        now: Instant,
        notif: &NotificationConfig,
    ) -> Option<LowBatteryAlert> {
        let id = incoming.id.clone();
        if !self.devices.contains_key(&id) {
            self.order.push(id.clone());
        }

        let prior = self.devices.get(&id).cloned();

        let anomalous_zero = incoming.level == BatteryLevel::Percent(0)
            && prior
                .as_ref()
                .and_then(|c| c.snapshot.level.effective_percent())
                .is_some_and(|pct| pct > 5);

        if incoming.state == PowerState::Sleeping || anomalous_zero {
            if let Some(prev) = prior {
                // Keep last valid level/voltage while marking device as sleeping.
                incoming.level = prev.snapshot.level;
                if incoming.voltage_mv.is_none() {
                    incoming.voltage_mv = prev.snapshot.voltage_mv;
                }
                incoming.state = PowerState::Sleeping;
                incoming.last_updated = now;
                self.devices.insert(
                    id,
                    CachedDeviceState {
                        snapshot: incoming,
                        low_battery_notified: prev.low_battery_notified,
                        capability: prev.capability,
                    },
                );
            } else {
                incoming.state = PowerState::Sleeping;
                incoming.last_updated = now;
                self.devices.insert(
                    id,
                    CachedDeviceState {
                        snapshot: incoming,
                        low_battery_notified: false,
                        capability: UpdateCapability::PollRequired,
                    },
                );
            }
            return None;
        }

        if let Some(prev) = &prior {
            if prev.snapshot.state == PowerState::Sleeping {
                self.trigger_fast_poll_window(now);
            }
        }

        incoming.last_updated = now;
        let mut entry = CachedDeviceState {
            snapshot: incoming,
            low_battery_notified: prior.as_ref().is_some_and(|p| p.low_battery_notified),
            capability: prior.map_or(UpdateCapability::PollRequired, |p| p.capability),
        };
        let alert = evaluate_low_battery(&mut entry, notif);
        self.devices.insert(id, entry);
        alert
    }

    /// Applies an event-driven push battery update for an already-discovered device.
    ///
    /// Returns `(updated, alert)` where `updated == false` means the device is unknown yet
    /// and the caller should trigger a discovery scan.
    pub fn apply_push_battery_update(
        &mut self,
        id: &str,
        level: BatteryLevel,
        now: Instant,
        notif: &NotificationConfig,
    ) -> (bool, Option<LowBatteryAlert>) {
        let Some(entry) = self.devices.get_mut(id) else {
            return (false, None);
        };
        entry.snapshot.level = level;
        if !matches!(
            entry.snapshot.state,
            PowerState::Charging | PowerState::Full
        ) {
            entry.snapshot.state = PowerState::Discharging;
        }
        entry.snapshot.last_updated = now;
        let alert = evaluate_low_battery(entry, notif);
        (true, alert)
    }

    /// Handles a failed poll (timeout/sleep keeps previous reading and marks `Sleeping`).
    pub fn apply_poll_error(&mut self, id: &str, err: &DeviceError, now: Instant) {
        let Some(entry) = self.devices.get_mut(id) else {
            return;
        };

        match err {
            DeviceError::Timeout | DeviceError::Sleeping => {
                entry.snapshot.state = PowerState::Sleeping;
                entry.snapshot.last_updated = now;
            }
            DeviceError::Disconnected | DeviceError::Io(_) => {
                entry.snapshot.state = PowerState::Offline;
                entry.snapshot.last_updated = now;
            }
            DeviceError::InvalidResponse(_) | DeviceError::Unsupported(_) => {}
        }
    }

    /// Re-evaluates all cached discharging devices when alert settings change.
    pub fn on_notification_config_changed(
        &mut self,
        old_threshold: u8,
        notif: &NotificationConfig,
    ) -> Vec<LowBatteryAlert> {
        let threshold_raised = notif.low_battery_threshold > old_threshold;
        let mut alerts = Vec::new();
        for id in &self.order {
            if let Some(entry) = self.devices.get_mut(id) {
                if threshold_raised
                    && entry.snapshot.state == PowerState::Discharging
                    && is_level_below_threshold(entry.snapshot.level, notif.low_battery_threshold)
                {
                    entry.low_battery_notified = false;
                }
                if let Some(alert) = evaluate_low_battery(entry, notif) {
                    alerts.push(alert);
                }
            }
        }
        alerts
    }

    /// Updates whether `id` supports live event push or requires periodic polling.
    pub fn set_device_capability(&mut self, id: &str, capability: UpdateCapability) {
        if let Some(entry) = self.devices.get_mut(id) {
            entry.capability = capability;
        }
    }

    /// Returns `true` if `id` already has a non-offline cached snapshot.
    pub fn has_online_snapshot(&self, id: &str) -> bool {
        self.devices
            .get(id)
            .is_some_and(|c| c.snapshot.state != PowerState::Offline)
    }

    /// Computes the stretched fallback interval used when idle or when all online devices support push.
    pub fn adaptive_fallback_interval(general: &GeneralConfig) -> Duration {
        let base = general.poll_interval_secs.max(1);
        let fallback = base
            .saturating_mul(ADAPTIVE_FALLBACK_MULTIPLIER)
            .min(MAX_ADAPTIVE_FALLBACK_SECS)
            .max(base);
        Duration::from_secs(fallback)
    }

    /// Computes the active polling interval based on charging, wake/hotplug, and push capabilities.
    pub fn current_poll_interval(&self, general: &GeneralConfig, now: Instant) -> Duration {
        let base = general.poll_interval_secs.max(1);
        let any_charging = self
            .devices
            .values()
            .any(|c| c.snapshot.state == PowerState::Charging);
        let in_fast_window = self.fast_poll_until.is_some_and(|until| now < until);

        if any_charging || in_fast_window {
            let fast = general.fast_poll_interval_secs.min(base).max(1);
            return Duration::from_secs(fast);
        }

        let any_poll_required_online = self.devices.values().any(|c| {
            c.snapshot.state != PowerState::Offline
                && c.capability == UpdateCapability::PollRequired
        });
        if any_poll_required_online {
            Duration::from_secs(base)
        } else {
            Self::adaptive_fallback_interval(general)
        }
    }

    /// Returns ordered device snapshots for UI rendering.
    pub fn snapshots(&self) -> Vec<DeviceSnapshot> {
        self.order
            .iter()
            .filter_map(|id| self.devices.get(id).map(|c| c.snapshot.clone()))
            .collect()
    }
}

fn is_level_below_threshold(level: BatteryLevel, threshold: u8) -> bool {
    match level {
        BatteryLevel::Percent(pct) => pct <= threshold,
        BatteryLevel::Tier(BatteryTier::Empty) => true,
        BatteryLevel::Tier(BatteryTier::Low) => threshold >= 15,
        BatteryLevel::Tier(BatteryTier::Medium | BatteryTier::Full) | BatteryLevel::Unknown => {
            false
        }
    }
}

fn should_reset_notified(snapshot: &DeviceSnapshot, notif: &NotificationConfig) -> bool {
    if matches!(snapshot.state, PowerState::Charging | PowerState::Full) {
        return true;
    }
    if snapshot.state != PowerState::Discharging {
        return false;
    }

    let recover_at = notif
        .low_battery_threshold
        .saturating_add(notif.hysteresis_percent);
    match snapshot.level {
        BatteryLevel::Percent(pct) => pct >= recover_at,
        BatteryLevel::Tier(BatteryTier::Medium | BatteryTier::Full) => true,
        BatteryLevel::Tier(BatteryTier::Empty | BatteryTier::Low) | BatteryLevel::Unknown => false,
    }
}

fn evaluate_low_battery(
    entry: &mut CachedDeviceState,
    notif: &NotificationConfig,
) -> Option<LowBatteryAlert> {
    if should_reset_notified(&entry.snapshot, notif) {
        entry.low_battery_notified = false;
        return None;
    }

    if !notif.low_battery_enabled || entry.snapshot.state != PowerState::Discharging {
        return None;
    }

    if is_level_below_threshold(entry.snapshot.level, notif.low_battery_threshold)
        && !entry.low_battery_notified
    {
        entry.low_battery_notified = true;
        return Some(LowBatteryAlert {
            device_id: entry.snapshot.id.clone(),
            device_name: entry.snapshot.name.clone(),
            level: entry.snapshot.level,
        });
    }

    None
}

/// Handle to the running background device polling manager.
pub struct ManagerHandle {
    cmd_tx: Sender<UiCommand>,
    event_rx: Receiver<ManagerEvent>,
    join_handle: Option<JoinHandle<()>>,
}

impl ManagerHandle {
    /// Sends a command to the background manager thread.
    pub fn send(&self, cmd: UiCommand) -> Result<(), String> {
        self.cmd_tx
            .send(cmd)
            .map_err(|e| format!("failed to send manager command: {e}"))
    }

    /// Returns a cloneable sender for auxiliary listeners (e.g. hotplug monitor).
    pub fn command_sender(&self) -> Sender<UiCommand> {
        self.cmd_tx.clone()
    }

    /// Returns the receiver for manager events.
    pub fn events(&self) -> &Receiver<ManagerEvent> {
        &self.event_rx
    }

    /// Signals shutdown and waits for the background thread to finish.
    pub fn shutdown(mut self) {
        let _ = self.cmd_tx.send(UiCommand::Shutdown);
        if let Some(handle) = self.join_handle.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for ManagerHandle {
    fn drop(&mut self) {
        let _ = self.cmd_tx.send(UiCommand::Shutdown);
        if let Some(handle) = self.join_handle.take() {
            let _ = handle.join();
        }
    }
}

/// Compares two ordered device snapshot slices by display fields only (ignoring `last_updated`).
pub fn snapshots_display_equal(a: &[DeviceSnapshot], b: &[DeviceSnapshot]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b.iter()).all(|(lhs, rhs)| {
        lhs.id == rhs.id
            && lhs.name == rhs.name
            && lhs.device_type == rhs.device_type
            && lhs.connection == rhs.connection
            && lhs.level == rhs.level
            && lhs.state == rhs.state
            && lhs.voltage_mv == rhs.voltage_mv
    })
}

/// Optional callback invoked after enqueueing a [`ManagerEvent`] to wake an event-driven UI.
pub type WakeCallback = Arc<dyn Fn() + Send + Sync>;

struct EventEmitter {
    tx: Sender<ManagerEvent>,
    on_event: Option<WakeCallback>,
}

impl EventEmitter {
    #[cfg(test)]
    fn without_wake(tx: Sender<ManagerEvent>) -> Self {
        Self { tx, on_event: None }
    }

    fn emit(&self, event: ManagerEvent) {
        if self.tx.send(event).is_ok() {
            if let Some(wake) = &self.on_event {
                wake();
            }
        }
    }
}

/// Spawns the background manager thread and returns a [`ManagerHandle`].
pub fn spawn_manager<S, C, D>(
    scanner: S,
    registry: ProviderRegistry,
    initial_config: AppConfig,
    config_backend: C,
    diag_backend: D,
) -> ManagerHandle
where
    S: BusScanner + 'static,
    C: ConfigBackend + 'static,
    D: DiagBackend + 'static,
{
    spawn_manager_with_wake(
        scanner,
        registry,
        initial_config,
        config_backend,
        diag_backend,
        None,
    )
}

/// Spawns the background manager thread with an optional wake callback invoked after each event.
pub fn spawn_manager_with_wake<S, C, D>(
    scanner: S,
    mut registry: ProviderRegistry,
    initial_config: AppConfig,
    mut config_backend: C,
    mut diag_backend: D,
    on_event: Option<WakeCallback>,
) -> ManagerHandle
where
    S: BusScanner + 'static,
    C: ConfigBackend + 'static,
    D: DiagBackend + 'static,
{
    let (cmd_tx, cmd_rx) = unbounded::<UiCommand>();
    let (event_tx, event_rx) = unbounded::<ManagerEvent>();
    let emitter = EventEmitter {
        tx: event_tx,
        on_event,
    };

    let worker = move || {
        let mut bus_scanner = CachedBusScanner::new(scanner);
        let mut config = initial_config.sanitized();
        let mut tracker = BatteryStateTracker::new();
        let mut active_handles: HashMap<String, ActiveHandle> = HashMap::new();
        let mut last_emitted: Option<Vec<DeviceSnapshot>> = None;

        let mut last_poll_at = Instant::now();
        let mut last_full_discovery_at = last_poll_at;
        run_poll_cycle_inner(
            &mut bus_scanner,
            &registry,
            &mut active_handles,
            &mut tracker,
            &config.general,
            &config.notification,
            &emitter,
            PollCycleMode::FullDiscovery,
            &mut last_full_discovery_at,
            Some(&mut last_emitted),
        );

        let mut next_poll_at =
            last_poll_at + tracker.current_poll_interval(&config.general, last_poll_at);

        loop {
            let remaining = next_poll_at.saturating_duration_since(Instant::now());
            select! {
                recv(cmd_rx) -> msg => {
                    match msg {
                        Ok(UiCommand::RefreshNow) => {
                            last_poll_at = Instant::now();
                            run_poll_cycle_inner(
                                &mut bus_scanner,
                                &registry,
                                &mut active_handles,
                                &mut tracker,
                                &config.general,
                                &config.notification,
                                &emitter,
                                PollCycleMode::FullDiscovery,
                                &mut last_full_discovery_at,
                                Some(&mut last_emitted),
                            );
                            next_poll_at = last_poll_at + tracker.current_poll_interval(&config.general, last_poll_at);
                        }
                        Ok(
                            cmd @ (UiCommand::HotplugDetected
                            | UiCommand::SystemResumed
                            | UiCommand::BluetoothTopologyChanged),
                        ) => {
                            if matches!(cmd, UiCommand::SystemResumed) {
                                crate::log_info!("system resume detected; refreshing devices");
                            } else if matches!(cmd, UiCommand::BluetoothTopologyChanged) {
                                crate::log_debug!("bluetooth topology changed; refreshing devices");
                            }
                            let now = Instant::now();
                            tracker.trigger_fast_poll_window(now);
                            active_handles.clear();
                            last_poll_at = now;
                            run_poll_cycle_inner(
                                &mut bus_scanner,
                                &registry,
                                &mut active_handles,
                                &mut tracker,
                                &config.general,
                                &config.notification,
                                &emitter,
                                PollCycleMode::FullDiscovery,
                                &mut last_full_discovery_at,
                                Some(&mut last_emitted),
                            );
                            next_poll_at =
                                last_poll_at + tracker.current_poll_interval(&config.general, last_poll_at);
                        }
                        Ok(UiCommand::BatteryPushUpdate { device_id, level }) => {
                            let now = Instant::now();
                            let (updated, alert) = tracker.apply_push_battery_update(
                                &device_id,
                                level,
                                now,
                                &config.notification,
                            );
                            if updated {
                                let snapshots = tracker.snapshots();
                                last_emitted = Some(snapshots.clone());
                                emitter.emit(ManagerEvent::DevicesUpdated(snapshots));
                                if let Some(alert) = alert {
                                    emitter.emit(ManagerEvent::LowBatteryTriggered {
                                        device_id: alert.device_id,
                                        device_name: alert.device_name,
                                        level: alert.level,
                                    });
                                }
                            } else {
                                active_handles.clear();
                                last_poll_at = now;
                                run_poll_cycle_inner(
                                    &mut bus_scanner,
                                    &registry,
                                    &mut active_handles,
                                    &mut tracker,
                                    &config.general,
                                    &config.notification,
                                    &emitter,
                                    PollCycleMode::FullDiscovery,
                                    &mut last_full_discovery_at,
                                    Some(&mut last_emitted),
                                );
                                next_poll_at = last_poll_at
                                    + tracker.current_poll_interval(&config.general, last_poll_at);
                            }
                        }
                        Ok(UiCommand::SetPollInterval(secs)) => {
                            config.general.poll_interval_secs = secs;
                            config = config.sanitized();
                            if let Err(err) = config_backend.save(&config) {
                                crate::log_warn!("failed to save config after SetPollInterval: {err}");
                            }
                            emitter.emit(ManagerEvent::ConfigSaved(config.clone()));
                            let now = Instant::now();
                            next_poll_at = last_poll_at + tracker.current_poll_interval(&config.general, now);
                        }
                        Ok(UiCommand::SetLowBatteryAlert { enabled, threshold }) => {
                            let old_threshold = config.notification.low_battery_threshold;
                            config.notification.low_battery_enabled = enabled;
                            config.notification.low_battery_threshold = threshold;
                            config = config.sanitized();
                            if let Err(err) = config_backend.save(&config) {
                                crate::log_warn!("failed to save config after SetLowBatteryAlert: {err}");
                            }
                            emitter.emit(ManagerEvent::ConfigSaved(config.clone()));
                            for alert in tracker.on_notification_config_changed(old_threshold, &config.notification) {
                                emitter.emit(ManagerEvent::LowBatteryTriggered {
                                    device_id: alert.device_id,
                                    device_name: alert.device_name,
                                    level: alert.level,
                                });
                            }
                        }
                        Ok(UiCommand::SetUpdateCheckEnabled(enabled)) => {
                            config.update.check_on_startup = enabled;
                            config = config.sanitized();
                            if let Err(err) = config_backend.save(&config) {
                                crate::log_warn!(
                                    "failed to save config after SetUpdateCheckEnabled: {err}"
                                );
                            }
                            emitter.emit(ManagerEvent::ConfigSaved(config.clone()));
                        }
                        Ok(UiCommand::ReloadConfig) => {
                            let old_threshold = config.notification.low_battery_threshold;
                            config = config_backend.load().sanitized();
                            if let Some(new_registry) = config_backend.rebuild_registry(&config) {
                                registry = new_registry;
                                active_handles.clear();
                            }
                            emitter.emit(ManagerEvent::ConfigSaved(config.clone()));
                            for alert in tracker.on_notification_config_changed(old_threshold, &config.notification) {
                                emitter.emit(ManagerEvent::LowBatteryTriggered {
                                    device_id: alert.device_id,
                                    device_name: alert.device_name,
                                    level: alert.level,
                                });
                            }
                            last_poll_at = Instant::now();
                            run_poll_cycle_inner(
                                &mut bus_scanner,
                                &registry,
                                &mut active_handles,
                                &mut tracker,
                                &config.general,
                                &config.notification,
                                &emitter,
                                PollCycleMode::FullDiscovery,
                                &mut last_full_discovery_at,
                                Some(&mut last_emitted),
                            );
                            next_poll_at = last_poll_at + tracker.current_poll_interval(&config.general, last_poll_at);
                        }
                        Ok(UiCommand::ExportDiag(path)) => {
                            let res = diag_backend.export(&path).map(|()| path);
                            emitter.emit(ManagerEvent::DiagExported(res));
                        }
                        Ok(UiCommand::Shutdown) | Err(_) => {
                            break;
                        }
                    }
                }
                recv(after(remaining)) -> _ => {
                    last_poll_at = Instant::now();
                    run_poll_cycle_inner(
                        &mut bus_scanner,
                        &registry,
                        &mut active_handles,
                        &mut tracker,
                        &config.general,
                        &config.notification,
                        &emitter,
                        PollCycleMode::ScheduledTimer,
                        &mut last_full_discovery_at,
                        Some(&mut last_emitted),
                    );
                    next_poll_at = last_poll_at + tracker.current_poll_interval(&config.general, last_poll_at);
                }
            }
        }
    };

    let join_handle = thread::Builder::new()
        .name("wirebatt-manager".to_owned())
        .stack_size(256 * 1024)
        .spawn(worker)
        .expect("failed to spawn manager thread");

    ManagerHandle {
        cmd_tx,
        event_rx,
        join_handle: Some(join_handle),
    }
}

struct ActiveHandle {
    handle: Box<dyn DeviceHandle>,
    event_driven_discovery: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PollCycleMode {
    FullDiscovery,
    ScheduledTimer,
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
fn run_poll_cycle<S: BusScanner>(
    bus_scanner: &mut CachedBusScanner<S>,
    registry: &ProviderRegistry,
    active_handles: &mut HashMap<String, ActiveHandle>,
    tracker: &mut BatteryStateTracker,
    general: &GeneralConfig,
    notif: &NotificationConfig,
    event_tx: &Sender<ManagerEvent>,
    mode: PollCycleMode,
    last_full_discovery_at: &mut Instant,
) {
    let emitter = EventEmitter::without_wake(event_tx.clone());
    run_poll_cycle_inner(
        bus_scanner,
        registry,
        active_handles,
        tracker,
        general,
        notif,
        &emitter,
        mode,
        last_full_discovery_at,
        None,
    );
}

#[allow(clippy::too_many_arguments)]
fn run_poll_cycle_inner<S: BusScanner>(
    bus_scanner: &mut CachedBusScanner<S>,
    registry: &ProviderRegistry,
    active_handles: &mut HashMap<String, ActiveHandle>,
    tracker: &mut BatteryStateTracker,
    general: &GeneralConfig,
    notif: &NotificationConfig,
    emitter: &EventEmitter,
    mode: PollCycleMode,
    last_full_discovery_at: &mut Instant,
    last_emitted: Option<&mut Option<Vec<DeviceSnapshot>>>,
) {
    let cycle_now = Instant::now();
    let do_full_discovery = match mode {
        PollCycleMode::FullDiscovery => true,
        PollCycleMode::ScheduledTimer => {
            active_handles.is_empty()
                || cycle_now.duration_since(*last_full_discovery_at)
                    >= BatteryStateTracker::adaptive_fallback_interval(general)
        }
    };

    let snapshot_res = if mode == PollCycleMode::FullDiscovery {
        bus_scanner.snapshot_force()
    } else {
        bus_scanner.snapshot()
    };

    match snapshot_res {
        Ok(bus) => {
            let discovered = registry.discover_tagged(bus, do_full_discovery);
            let mut present_ids = HashSet::new();
            for (handle, event_driven) in discovered {
                let id = handle.id().to_owned();
                present_ids.insert(id.clone());
                active_handles.entry(id).or_insert(ActiveHandle {
                    handle,
                    event_driven_discovery: event_driven,
                });
            }
            if do_full_discovery {
                active_handles.retain(|id, _| present_ids.contains(id));
                *last_full_discovery_at = cycle_now;
            } else {
                active_handles
                    .retain(|id, active| present_ids.contains(id) || active.event_driven_discovery);
            }
            let tracked_ids: HashSet<String> = active_handles.keys().cloned().collect();
            tracker.prune_missing(&tracked_ids);
        }
        Err(err) => {
            crate::log_warn!("bus scan failed during poll cycle: {err}");
        }
    }
    bus_scanner.clear();

    let mut alerts = Vec::new();
    let now = Instant::now();
    let ids: Vec<String> = active_handles.keys().cloned().collect();
    for id in ids {
        if let Some(active) = active_handles.get_mut(&id) {
            let should_poll = do_full_discovery
                || active.handle.update_capability() == UpdateCapability::PollRequired
                || !tracker.has_online_snapshot(&id);
            let cap = active.handle.update_capability();
            if should_poll {
                match active.handle.poll() {
                    Ok(snap) => {
                        if let Some(alert) = tracker.apply_poll_success(snap, now, notif) {
                            alerts.push(alert);
                        }
                    }
                    Err(err) => {
                        tracker.apply_poll_error(&id, &err, now);
                    }
                }
            }
            tracker.set_device_capability(&id, cap);
        }
    }

    let snapshots = tracker.snapshots();
    let should_emit = match last_emitted {
        Some(slot) => {
            let unchanged = mode == PollCycleMode::ScheduledTimer
                && slot
                    .as_deref()
                    .is_some_and(|prev| snapshots_display_equal(prev, &snapshots));
            if unchanged {
                false
            } else {
                *slot = Some(snapshots.clone());
                true
            }
        }
        None => true,
    };

    if should_emit {
        emitter.emit(ManagerEvent::DevicesUpdated(snapshots));
    }
    for alert in alerts {
        emitter.emit(ManagerEvent::LowBatteryTriggered {
            device_id: alert.device_id,
            device_name: alert.device_name,
            level: alert.level,
        });
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU8, Ordering};
    use std::sync::{Arc, Mutex};

    use crate::core::bus::{BusSnapshot, HidDeviceInfo};
    use crate::core::model::{ConnectionType, DeviceType};
    use crate::core::provider::DeviceProvider;

    use super::*;

    fn mk_snap(id: &str, level: BatteryLevel, state: PowerState) -> DeviceSnapshot {
        DeviceSnapshot {
            id: id.to_owned(),
            name: "Test Mouse".to_owned(),
            device_type: DeviceType::Mouse,
            connection: ConnectionType::Wireless24G,
            level,
            state,
            voltage_mv: Some(3900),
            last_updated: Instant::now(),
        }
    }

    #[test]
    fn sleep_debounce_preserves_last_valid_reading_and_blocks_alerts() {
        let mut tracker = BatteryStateTracker::new();
        let notif = NotificationConfig::default();
        let t0 = Instant::now();

        assert!(tracker
            .apply_poll_success(
                mk_snap("atk:1", BatteryLevel::Percent(86), PowerState::Discharging),
                t0,
                &notif,
            )
            .is_none());

        // Anomalous 0% jump while previously > 5% -> Sleeping with 86% preserved, no alert
        assert!(tracker
            .apply_poll_success(
                mk_snap("atk:1", BatteryLevel::Percent(0), PowerState::Discharging),
                t0 + Duration::from_secs(5),
                &notif,
            )
            .is_none());

        let snaps = tracker.snapshots();
        assert_eq!(snaps.len(), 1);
        assert_eq!(snaps[0].level, BatteryLevel::Percent(86));
        assert_eq!(snaps[0].state, PowerState::Sleeping);

        // Timeout also keeps 86% and Sleeping
        tracker.apply_poll_error("atk:1", &DeviceError::Timeout, t0 + Duration::from_secs(10));
        let snaps2 = tracker.snapshots();
        assert_eq!(snaps2[0].level, BatteryLevel::Percent(86));
        assert_eq!(snaps2[0].state, PowerState::Sleeping);

        // Wake up triggers 30s fast poll window
        tracker.apply_poll_success(
            mk_snap("atk:1", BatteryLevel::Percent(85), PowerState::Discharging),
            t0 + Duration::from_secs(15),
            &notif,
        );
        let general = GeneralConfig::default();
        assert_eq!(
            tracker.current_poll_interval(&general, t0 + Duration::from_secs(20)),
            Duration::from_secs(5)
        );
        assert_eq!(
            tracker.current_poll_interval(&general, t0 + Duration::from_secs(50)),
            Duration::from_secs(60)
        );
    }

    #[test]
    fn low_battery_hysteresis_charging_reset_and_threshold_raise() {
        let mut tracker = BatteryStateTracker::new();
        let notif = NotificationConfig {
            low_battery_enabled: true,
            low_battery_threshold: 20,
            hysteresis_percent: 5,
        };
        let t0 = Instant::now();

        // Drops to 20% -> triggers once
        let a1 = tracker.apply_poll_success(
            mk_snap("atk:1", BatteryLevel::Percent(20), PowerState::Discharging),
            t0,
            &notif,
        );
        assert!(a1.is_some());

        // Oscillates 19% -> 24% -> 20%: still suppressed (< 25%)
        assert!(tracker
            .apply_poll_success(
                mk_snap("atk:1", BatteryLevel::Percent(19), PowerState::Discharging),
                t0 + Duration::from_secs(1),
                &notif,
            )
            .is_none());
        assert!(tracker
            .apply_poll_success(
                mk_snap("atk:1", BatteryLevel::Percent(24), PowerState::Discharging),
                t0 + Duration::from_secs(2),
                &notif,
            )
            .is_none());
        assert!(tracker
            .apply_poll_success(
                mk_snap("atk:1", BatteryLevel::Percent(20), PowerState::Discharging),
                t0 + Duration::from_secs(3),
                &notif,
            )
            .is_none());

        // Recovers to 25% -> resets; drops to 20% -> triggers again
        assert!(tracker
            .apply_poll_success(
                mk_snap("atk:1", BatteryLevel::Percent(25), PowerState::Discharging),
                t0 + Duration::from_secs(4),
                &notif,
            )
            .is_none());
        assert!(tracker
            .apply_poll_success(
                mk_snap("atk:1", BatteryLevel::Percent(20), PowerState::Discharging),
                t0 + Duration::from_secs(5),
                &notif,
            )
            .is_some());

        // User raises threshold from 20% to 30% -> immediately re-notifies for 20%
        let raised = NotificationConfig {
            low_battery_enabled: true,
            low_battery_threshold: 30,
            hysteresis_percent: 5,
        };
        let alerts = tracker.on_notification_config_changed(20, &raised);
        assert_eq!(alerts.len(), 1);

        // Charging resets notified flag
        assert!(tracker
            .apply_poll_success(
                mk_snap("atk:1", BatteryLevel::Percent(20), PowerState::Charging),
                t0 + Duration::from_secs(6),
                &raised,
            )
            .is_none());
        assert!(tracker
            .apply_poll_success(
                mk_snap("atk:1", BatteryLevel::Percent(20), PowerState::Discharging),
                t0 + Duration::from_secs(7),
                &raised,
            )
            .is_some());
    }

    #[test]
    fn coarse_tier_thresholds_respect_15_percent_rule() {
        let mut tracker = BatteryStateTracker::new();
        let t0 = Instant::now();

        let low_10 = NotificationConfig {
            low_battery_enabled: true,
            low_battery_threshold: 10,
            hysteresis_percent: 5,
        };
        assert!(tracker
            .apply_poll_success(
                mk_snap(
                    "xinput:0",
                    BatteryLevel::Tier(BatteryTier::Low),
                    PowerState::Discharging
                ),
                t0,
                &low_10
            )
            .is_none());

        let low_15 = NotificationConfig {
            low_battery_enabled: true,
            low_battery_threshold: 15,
            hysteresis_percent: 5,
        };
        let alerts = tracker.on_notification_config_changed(10, &low_15);
        assert_eq!(alerts.len(), 1);
    }

    struct MockScanner;
    impl BusScanner for MockScanner {
        fn scan(&self) -> Result<Vec<HidDeviceInfo>, DeviceError> {
            Ok(Vec::new())
        }
    }

    struct MockHandle {
        pct: Arc<AtomicU8>,
    }
    impl DeviceHandle for MockHandle {
        fn id(&self) -> &str {
            "mock:1"
        }
        fn display_name(&self) -> &str {
            "Mock Device"
        }
        fn device_type(&self) -> DeviceType {
            DeviceType::Mouse
        }
        fn poll(&mut self) -> Result<DeviceSnapshot, DeviceError> {
            Ok(mk_snap(
                "mock:1",
                BatteryLevel::Percent(self.pct.load(Ordering::SeqCst)),
                PowerState::Discharging,
            ))
        }
    }

    struct MockProvider {
        pct: Arc<AtomicU8>,
    }
    impl DeviceProvider for MockProvider {
        fn name(&self) -> &'static str {
            "mock"
        }
        fn discover(&self, _bus: &BusSnapshot) -> Vec<Box<dyn DeviceHandle>> {
            vec![Box::new(MockHandle {
                pct: Arc::clone(&self.pct),
            })]
        }
    }

    struct MockConfigBackend {
        saved: Arc<Mutex<Vec<AppConfig>>>,
    }
    impl ConfigBackend for MockConfigBackend {
        fn load(&mut self) -> AppConfig {
            AppConfig::default()
        }
        fn save(&mut self, config: &AppConfig) -> Result<(), String> {
            self.saved.lock().expect("lock saved").push(config.clone());
            Ok(())
        }
    }

    struct MockDiagBackend;
    impl DiagBackend for MockDiagBackend {
        fn export(&mut self, _path: &Path) -> Result<(), String> {
            Ok(())
        }
    }

    #[test]
    fn background_manager_handles_commands_and_shuts_down_cleanly() {
        let pct = Arc::new(AtomicU8::new(50));
        let mut registry = ProviderRegistry::new();
        registry.register(Box::new(MockProvider {
            pct: Arc::clone(&pct),
        }));

        let saved = Arc::new(Mutex::new(Vec::new()));
        let handle = spawn_manager(
            MockScanner,
            registry,
            AppConfig::default(),
            MockConfigBackend {
                saved: Arc::clone(&saved),
            },
            MockDiagBackend,
        );

        let initial = handle
            .events()
            .recv_timeout(Duration::from_secs(2))
            .expect("initial snapshot");
        assert!(matches!(initial, ManagerEvent::DevicesUpdated(v) if v.len() == 1));

        handle
            .send(UiCommand::SetPollInterval(15))
            .expect("set poll");
        let saved_ev = handle
            .events()
            .recv_timeout(Duration::from_secs(2))
            .expect("config saved");
        assert!(matches!(
            saved_ev,
            ManagerEvent::ConfigSaved(c) if c.general.poll_interval_secs == 15
        ));

        pct.store(12, Ordering::SeqCst);
        handle.send(UiCommand::RefreshNow).expect("refresh");

        let mut saw_updated = false;
        let mut saw_low = false;
        for _ in 0..2 {
            let ev = handle
                .events()
                .recv_timeout(Duration::from_secs(2))
                .expect("refresh events");
            match ev {
                ManagerEvent::DevicesUpdated(v) if v[0].level == BatteryLevel::Percent(12) => {
                    saw_updated = true
                }
                ManagerEvent::LowBatteryTriggered { device_id, .. } if device_id == "mock:1" => {
                    saw_low = true
                }
                _ => {}
            }
        }
        assert!(saw_updated && saw_low);
        assert_eq!(saved.lock().expect("lock").len(), 1);

        pct.store(55, Ordering::SeqCst);
        handle
            .send(UiCommand::SystemResumed)
            .expect("system resumed");
        let resumed_ev = handle
            .events()
            .recv_timeout(Duration::from_secs(2))
            .expect("resumed event");
        assert!(matches!(
            resumed_ev,
            ManagerEvent::DevicesUpdated(v) if v[0].level == BatteryLevel::Percent(55)
        ));

        handle.shutdown();
    }

    #[test]
    fn battery_push_update_updates_snapshot_and_triggers_alert_without_scanning() {
        let discover_calls = Arc::new(AtomicU8::new(0));
        let poll_calls = Arc::new(AtomicU8::new(0));

        struct CountingHandle {
            poll_calls: Arc<AtomicU8>,
        }
        impl DeviceHandle for CountingHandle {
            fn id(&self) -> &str {
                "bt:aabbccddeeff"
            }
            fn display_name(&self) -> &str {
                "BT Headset"
            }
            fn device_type(&self) -> DeviceType {
                DeviceType::Headset
            }
            fn poll(&mut self) -> Result<DeviceSnapshot, DeviceError> {
                self.poll_calls.fetch_add(1, Ordering::SeqCst);
                Ok(DeviceSnapshot {
                    id: "bt:aabbccddeeff".to_owned(),
                    name: "BT Headset".to_owned(),
                    device_type: DeviceType::Headset,
                    connection: ConnectionType::Bluetooth,
                    level: BatteryLevel::Percent(60),
                    state: PowerState::Discharging,
                    voltage_mv: None,
                    last_updated: Instant::now(),
                })
            }
        }

        struct CountingProvider {
            discover_calls: Arc<AtomicU8>,
            poll_calls: Arc<AtomicU8>,
        }
        impl DeviceProvider for CountingProvider {
            fn name(&self) -> &'static str {
                "bt-counting"
            }
            fn discover(&self, _bus: &BusSnapshot) -> Vec<Box<dyn DeviceHandle>> {
                self.discover_calls.fetch_add(1, Ordering::SeqCst);
                vec![Box::new(CountingHandle {
                    poll_calls: Arc::clone(&self.poll_calls),
                })]
            }
        }

        let mut registry = ProviderRegistry::new();
        registry.register(Box::new(CountingProvider {
            discover_calls: Arc::clone(&discover_calls),
            poll_calls: Arc::clone(&poll_calls),
        }));

        let saved = Arc::new(Mutex::new(Vec::new()));
        let handle = spawn_manager(
            MockScanner,
            registry,
            AppConfig::default(),
            MockConfigBackend { saved },
            MockDiagBackend,
        );

        let _ = handle
            .events()
            .recv_timeout(Duration::from_secs(2))
            .expect("initial snapshot");
        assert_eq!(discover_calls.load(Ordering::SeqCst), 1);
        assert_eq!(poll_calls.load(Ordering::SeqCst), 1);

        handle
            .send(UiCommand::BatteryPushUpdate {
                device_id: "bt:aabbccddeeff".to_owned(),
                level: BatteryLevel::Percent(15),
            })
            .expect("push update");

        let mut saw_push_snap = false;
        let mut saw_low_alert = false;
        for _ in 0..2 {
            let ev = handle
                .events()
                .recv_timeout(Duration::from_secs(2))
                .expect("push events");
            match ev {
                ManagerEvent::DevicesUpdated(v) if v[0].level == BatteryLevel::Percent(15) => {
                    saw_push_snap = true;
                }
                ManagerEvent::LowBatteryTriggered {
                    device_id,
                    level: BatteryLevel::Percent(15),
                    ..
                } if device_id == "bt:aabbccddeeff" => {
                    saw_low_alert = true;
                }
                _ => {}
            }
        }
        assert!(saw_push_snap && saw_low_alert);
        // Push update did NOT invoke discover() or poll()
        assert_eq!(discover_calls.load(Ordering::SeqCst), 1);
        assert_eq!(poll_calls.load(Ordering::SeqCst), 1);

        handle.shutdown();
    }

    #[test]
    fn adaptive_fallback_stretches_interval_for_idle_and_all_push_online() {
        let mut tracker = BatteryStateTracker::new();
        let general = GeneralConfig::default(); // poll=60s, fast=5s
        let notif = NotificationConfig::default();
        let t0 = Instant::now();

        // Empty tracker stretches 60s -> 300s
        assert_eq!(
            tracker.current_poll_interval(&general, t0),
            Duration::from_secs(300)
        );

        // Hotplug/wake fast window overrides adaptive fallback back to 5s temporarily
        tracker.trigger_fast_poll_window(t0);
        assert_eq!(
            tracker.current_poll_interval(&general, t0 + Duration::from_secs(10)),
            Duration::from_secs(5)
        );
        assert_eq!(
            tracker.current_poll_interval(&general, t0 + Duration::from_secs(40)),
            Duration::from_secs(300)
        );

        // All-PushCapable online tracker stays stretched at 300s
        tracker.apply_poll_success(
            mk_snap("bt:1", BatteryLevel::Percent(80), PowerState::Discharging),
            t0 + Duration::from_secs(40),
            &notif,
        );
        tracker.set_device_capability("bt:1", UpdateCapability::PushCapable);
        assert_eq!(
            tracker.current_poll_interval(&general, t0 + Duration::from_secs(40)),
            Duration::from_secs(300)
        );

        // Adding a PollRequired online device returns interval to normal 60s
        tracker.apply_poll_success(
            mk_snap("atk:1", BatteryLevel::Percent(80), PowerState::Discharging),
            t0 + Duration::from_secs(40),
            &notif,
        );
        assert_eq!(
            tracker.current_poll_interval(&general, t0 + Duration::from_secs(40)),
            Duration::from_secs(60)
        );

        // Offline PollRequired device does not prevent adaptive fallback stretching
        tracker.apply_poll_error(
            "atk:1",
            &DeviceError::Disconnected,
            t0 + Duration::from_secs(45),
        );
        assert_eq!(
            tracker.current_poll_interval(&general, t0 + Duration::from_secs(45)),
            Duration::from_secs(300)
        );
    }

    #[test]
    fn scheduled_timer_skips_event_driven_push_poll_and_retains_readonly_event_handles() {
        struct HybridHandle {
            id: &'static str,
            cap: UpdateCapability,
            poll_calls: Arc<AtomicU8>,
        }
        impl DeviceHandle for HybridHandle {
            fn id(&self) -> &str {
                self.id
            }
            fn display_name(&self) -> &str {
                self.id
            }
            fn device_type(&self) -> DeviceType {
                DeviceType::Mouse
            }
            fn poll(&mut self) -> Result<DeviceSnapshot, DeviceError> {
                self.poll_calls.fetch_add(1, Ordering::SeqCst);
                Ok(mk_snap(
                    self.id,
                    BatteryLevel::Percent(75),
                    PowerState::Discharging,
                ))
            }
            fn update_capability(&self) -> UpdateCapability {
                self.cap
            }
        }

        struct HybridProvider {
            name: &'static str,
            event_driven: bool,
            discover_calls: Arc<AtomicU8>,
            handles: Vec<(&'static str, UpdateCapability, Arc<AtomicU8>)>,
        }
        impl DeviceProvider for HybridProvider {
            fn name(&self) -> &'static str {
                self.name
            }
            fn uses_event_driven_discovery(&self) -> bool {
                self.event_driven
            }
            fn discover(&self, _bus: &BusSnapshot) -> Vec<Box<dyn DeviceHandle>> {
                self.discover_calls.fetch_add(1, Ordering::SeqCst);
                self.handles
                    .iter()
                    .map(|(id, cap, calls)| {
                        Box::new(HybridHandle {
                            id,
                            cap: *cap,
                            poll_calls: Arc::clone(calls),
                        }) as Box<dyn DeviceHandle>
                    })
                    .collect()
            }
        }

        let bt_discovers = Arc::new(AtomicU8::new(0));
        let bt_push_polls = Arc::new(AtomicU8::new(0));
        let ble_ro_polls = Arc::new(AtomicU8::new(0));
        let hid_discovers = Arc::new(AtomicU8::new(0));
        let hid_polls = Arc::new(AtomicU8::new(0));

        let mut registry = ProviderRegistry::new();
        registry.register(Box::new(HybridProvider {
            name: "bt-watcher",
            event_driven: true,
            discover_calls: Arc::clone(&bt_discovers),
            handles: vec![
                (
                    "bt:push",
                    UpdateCapability::PushCapable,
                    Arc::clone(&bt_push_polls),
                ),
                (
                    "bt:readonly",
                    UpdateCapability::PollRequired,
                    Arc::clone(&ble_ro_polls),
                ),
            ],
        }));
        registry.register(Box::new(HybridProvider {
            name: "hid-24g",
            event_driven: false,
            discover_calls: Arc::clone(&hid_discovers),
            handles: vec![(
                "atk:1",
                UpdateCapability::PollRequired,
                Arc::clone(&hid_polls),
            )],
        }));

        let mut scanner = CachedBusScanner::new(MockScanner);
        let mut handles = HashMap::new();
        let mut tracker = BatteryStateTracker::new();
        let general = GeneralConfig::default();
        let notif = NotificationConfig::default();
        let (tx, rx) = unbounded();
        let mut last_full = Instant::now();

        // 1. FullDiscovery discovers and polls all 3 handles
        run_poll_cycle(
            &mut scanner,
            &registry,
            &mut handles,
            &mut tracker,
            &general,
            &notif,
            &tx,
            PollCycleMode::FullDiscovery,
            &mut last_full,
        );
        assert_eq!(bt_discovers.load(Ordering::SeqCst), 1);
        assert_eq!(hid_discovers.load(Ordering::SeqCst), 1);
        assert_eq!(bt_push_polls.load(Ordering::SeqCst), 1);
        assert_eq!(ble_ro_polls.load(Ordering::SeqCst), 1);
        assert_eq!(hid_polls.load(Ordering::SeqCst), 1);
        let _ = rx.try_recv().expect("full discovery event");

        // 2. Intermediate ScheduledTimer tick: skips bt-watcher discover() & bt:push poll(),
        // retains bt:readonly (event-driven provider) & polls atk:1 + bt:readonly!
        run_poll_cycle(
            &mut scanner,
            &registry,
            &mut handles,
            &mut tracker,
            &general,
            &notif,
            &tx,
            PollCycleMode::ScheduledTimer,
            &mut last_full,
        );
        assert_eq!(bt_discovers.load(Ordering::SeqCst), 1);
        assert_eq!(hid_discovers.load(Ordering::SeqCst), 2);
        assert_eq!(bt_push_polls.load(Ordering::SeqCst), 1);
        assert_eq!(ble_ro_polls.load(Ordering::SeqCst), 2);
        assert_eq!(hid_polls.load(Ordering::SeqCst), 2);
        assert_eq!(handles.len(), 3);
        let _ = rx.try_recv().expect("scheduled timer event");
    }

    #[test]
    fn snapshots_display_equal_ignores_timestamp_and_scheduled_tick_suppresses_duplicates() {
        let t0 = Instant::now();
        let a = mk_snap("atk:1", BatteryLevel::Percent(80), PowerState::Discharging);
        let mut b = a.clone();
        b.last_updated = t0 + Duration::from_secs(60);
        assert!(snapshots_display_equal(
            std::slice::from_ref(&a),
            std::slice::from_ref(&b)
        ));

        b.level = BatteryLevel::Percent(79);
        assert!(!snapshots_display_equal(
            std::slice::from_ref(&a),
            std::slice::from_ref(&b)
        ));

        let mut c = a.clone();
        c.state = PowerState::Charging;
        assert!(!snapshots_display_equal(std::slice::from_ref(&a), &[c]));

        let mut d = a.clone();
        d.voltage_mv = Some(4000);
        assert!(!snapshots_display_equal(&[a], &[d]));

        let pct = Arc::new(AtomicU8::new(80));
        let mut registry = ProviderRegistry::new();
        registry.register(Box::new(MockProvider {
            pct: Arc::clone(&pct),
        }));
        let mut scanner = CachedBusScanner::new(MockScanner);
        let mut handles = HashMap::new();
        let mut tracker = BatteryStateTracker::new();
        let general = GeneralConfig::default();
        let notif = NotificationConfig::default();
        let (tx, rx) = unbounded();
        let emitter = EventEmitter::without_wake(tx);
        let mut last_full = Instant::now();
        let mut last_emitted: Option<Vec<DeviceSnapshot>> = None;

        // First cycle emits initial snapshot.
        run_poll_cycle_inner(
            &mut scanner,
            &registry,
            &mut handles,
            &mut tracker,
            &general,
            &notif,
            &emitter,
            PollCycleMode::FullDiscovery,
            &mut last_full,
            Some(&mut last_emitted),
        );
        assert!(rx.try_recv().is_ok());

        // Unchanged ScheduledTimer tick suppresses duplicate DevicesUpdated.
        run_poll_cycle_inner(
            &mut scanner,
            &registry,
            &mut handles,
            &mut tracker,
            &general,
            &notif,
            &emitter,
            PollCycleMode::ScheduledTimer,
            &mut last_full,
            Some(&mut last_emitted),
        );
        assert!(rx.try_recv().is_err());

        // Changed battery level emits again.
        pct.store(75, Ordering::SeqCst);
        run_poll_cycle_inner(
            &mut scanner,
            &registry,
            &mut handles,
            &mut tracker,
            &general,
            &notif,
            &emitter,
            PollCycleMode::ScheduledTimer,
            &mut last_full,
            Some(&mut last_emitted),
        );
        assert!(matches!(
            rx.try_recv(),
            Ok(ManagerEvent::DevicesUpdated(v)) if v[0].level == BatteryLevel::Percent(75)
        ));
    }

    #[test]
    fn spawn_manager_with_wake_invokes_callback_for_emitted_events() {
        let pct = Arc::new(AtomicU8::new(80));
        let mut registry = ProviderRegistry::new();
        registry.register(Box::new(MockProvider {
            pct: Arc::clone(&pct),
        }));

        let wakes = Arc::new(AtomicU8::new(0));
        let wakes_cb = Arc::clone(&wakes);
        let saved = Arc::new(Mutex::new(Vec::new()));
        let handle = spawn_manager_with_wake(
            MockScanner,
            registry,
            AppConfig::default(),
            MockConfigBackend { saved },
            MockDiagBackend,
            Some(Arc::new(move || {
                wakes_cb.fetch_add(1, Ordering::SeqCst);
            })),
        );

        let _ = handle
            .events()
            .recv_timeout(Duration::from_secs(2))
            .expect("initial event");
        assert!(wakes.load(Ordering::SeqCst) >= 1);

        let before_cfg = wakes.load(Ordering::SeqCst);
        handle
            .send(UiCommand::SetPollInterval(30))
            .expect("set poll");
        let _ = handle
            .events()
            .recv_timeout(Duration::from_secs(2))
            .expect("config saved event");
        assert!(wakes.load(Ordering::SeqCst) > before_cfg);

        let before_low = wakes.load(Ordering::SeqCst);
        pct.store(10, Ordering::SeqCst);
        handle.send(UiCommand::RefreshNow).expect("refresh low");
        let _ = handle
            .events()
            .recv_timeout(Duration::from_secs(2))
            .expect("update event");
        let _ = handle
            .events()
            .recv_timeout(Duration::from_secs(2))
            .expect("low alert event");
        assert!(wakes.load(Ordering::SeqCst) >= before_low + 2);

        handle.shutdown();
    }
}
