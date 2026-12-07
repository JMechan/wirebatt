//! Background polling engine, dynamic tiered cadence, sleep debounce, and low-battery alerts.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crossbeam_channel::{after, select, unbounded, Receiver, Sender};

use crate::config::{AppConfig, GeneralConfig, NotificationConfig};
use crate::core::bus::{BusScanner, CachedBusScanner};
use crate::core::model::{BatteryLevel, BatteryTier, DeviceError, DeviceSnapshot, PowerState};
use crate::core::provider::{DeviceHandle, ProviderRegistry};

/// Duration of elevated 5-second polling after wake-up or USB hotplug.
pub const FAST_POLL_WINDOW: Duration = Duration::from_secs(30);

/// Commands sent from the UI/CLI thread to the background manager thread.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UiCommand {
    RefreshNow,
    HotplugDetected,
    SetPollInterval(u64),
    SetLowBatteryAlert { enabled: bool, threshold: u8 },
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
            low_battery_notified: prior.is_some_and(|p| p.low_battery_notified),
        };
        let alert = evaluate_low_battery(&mut entry, notif);
        self.devices.insert(id, entry);
        alert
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

    /// Computes the active polling interval based on charging, wake, and hotplug state.
    pub fn current_poll_interval(&self, general: &GeneralConfig, now: Instant) -> Duration {
        let any_charging = self
            .devices
            .values()
            .any(|c| c.snapshot.state == PowerState::Charging);
        let in_fast_window = self.fast_poll_until.is_some_and(|until| now < until);

        let secs = if any_charging || in_fast_window {
            general
                .fast_poll_interval_secs
                .min(general.poll_interval_secs)
                .max(1)
        } else {
            general.poll_interval_secs.max(1)
        };
        Duration::from_secs(secs)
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

/// Spawns the background manager thread and returns a [`ManagerHandle`].
pub fn spawn_manager<S, C, D>(
    scanner: S,
    mut registry: ProviderRegistry,
    initial_config: AppConfig,
    mut config_backend: C,
    mut diag_backend: D,
) -> ManagerHandle
where
    S: BusScanner + 'static,
    C: ConfigBackend + 'static,
    D: DiagBackend + 'static,
{
    let (cmd_tx, cmd_rx) = unbounded::<UiCommand>();
    let (event_tx, event_rx) = unbounded::<ManagerEvent>();

    let join_handle = thread::spawn(move || {
        let mut bus_scanner = CachedBusScanner::new(scanner);
        let mut config = initial_config.sanitized();
        let mut tracker = BatteryStateTracker::new();
        let mut active_handles: HashMap<String, Box<dyn DeviceHandle>> = HashMap::new();

        let mut last_poll_at = Instant::now();
        run_poll_cycle(
            &mut bus_scanner,
            &registry,
            &mut active_handles,
            &mut tracker,
            &config.notification,
            &event_tx,
            true,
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
                            run_poll_cycle(
                                &mut bus_scanner,
                                &registry,
                                &mut active_handles,
                                &mut tracker,
                                &config.notification,
                                &event_tx,
                                true,
                            );
                            next_poll_at = last_poll_at + tracker.current_poll_interval(&config.general, last_poll_at);
                        }
                        Ok(UiCommand::HotplugDetected) => {
                            let now = Instant::now();
                            tracker.trigger_fast_poll_window(now);
                            active_handles.clear();
                            last_poll_at = now;
                            run_poll_cycle(
                                &mut bus_scanner,
                                &registry,
                                &mut active_handles,
                                &mut tracker,
                                &config.notification,
                                &event_tx,
                                true,
                            );
                            next_poll_at = last_poll_at + tracker.current_poll_interval(&config.general, last_poll_at);
                        }
                        Ok(UiCommand::SetPollInterval(secs)) => {
                            config.general.poll_interval_secs = secs;
                            config = config.sanitized();
                            if let Err(err) = config_backend.save(&config) {
                                tracing::warn!("failed to save config after SetPollInterval: {err}");
                            }
                            let _ = event_tx.send(ManagerEvent::ConfigSaved(config.clone()));
                            let now = Instant::now();
                            next_poll_at = last_poll_at + tracker.current_poll_interval(&config.general, now);
                        }
                        Ok(UiCommand::SetLowBatteryAlert { enabled, threshold }) => {
                            let old_threshold = config.notification.low_battery_threshold;
                            config.notification.low_battery_enabled = enabled;
                            config.notification.low_battery_threshold = threshold;
                            config = config.sanitized();
                            if let Err(err) = config_backend.save(&config) {
                                tracing::warn!("failed to save config after SetLowBatteryAlert: {err}");
                            }
                            let _ = event_tx.send(ManagerEvent::ConfigSaved(config.clone()));
                            for alert in tracker.on_notification_config_changed(old_threshold, &config.notification) {
                                let _ = event_tx.send(ManagerEvent::LowBatteryTriggered {
                                    device_id: alert.device_id,
                                    device_name: alert.device_name,
                                    level: alert.level,
                                });
                            }
                        }
                        Ok(UiCommand::ReloadConfig) => {
                            let old_threshold = config.notification.low_battery_threshold;
                            config = config_backend.load().sanitized();
                            if let Some(new_registry) = config_backend.rebuild_registry(&config) {
                                registry = new_registry;
                                active_handles.clear();
                            }
                            let _ = event_tx.send(ManagerEvent::ConfigSaved(config.clone()));
                            for alert in tracker.on_notification_config_changed(old_threshold, &config.notification) {
                                let _ = event_tx.send(ManagerEvent::LowBatteryTriggered {
                                    device_id: alert.device_id,
                                    device_name: alert.device_name,
                                    level: alert.level,
                                });
                            }
                            last_poll_at = Instant::now();
                            run_poll_cycle(
                                &mut bus_scanner,
                                &registry,
                                &mut active_handles,
                                &mut tracker,
                                &config.notification,
                                &event_tx,
                                true,
                            );
                            next_poll_at = last_poll_at + tracker.current_poll_interval(&config.general, last_poll_at);
                        }
                        Ok(UiCommand::ExportDiag(path)) => {
                            let res = diag_backend.export(&path).map(|()| path);
                            let _ = event_tx.send(ManagerEvent::DiagExported(res));
                        }
                        Ok(UiCommand::Shutdown) | Err(_) => {
                            break;
                        }
                    }
                }
                recv(after(remaining)) -> _ => {
                    last_poll_at = Instant::now();
                    run_poll_cycle(
                        &mut bus_scanner,
                        &registry,
                        &mut active_handles,
                        &mut tracker,
                        &config.notification,
                        &event_tx,
                        false,
                    );
                    next_poll_at = last_poll_at + tracker.current_poll_interval(&config.general, last_poll_at);
                }
            }
        }
    });

    ManagerHandle {
        cmd_tx,
        event_rx,
        join_handle: Some(join_handle),
    }
}

fn run_poll_cycle<S: BusScanner>(
    bus_scanner: &mut CachedBusScanner<S>,
    registry: &ProviderRegistry,
    active_handles: &mut HashMap<String, Box<dyn DeviceHandle>>,
    tracker: &mut BatteryStateTracker,
    notif: &NotificationConfig,
    event_tx: &Sender<ManagerEvent>,
    force_scan: bool,
) {
    let snapshot_res = if force_scan {
        bus_scanner.snapshot_force()
    } else {
        bus_scanner.snapshot()
    };

    match snapshot_res {
        Ok(bus) => {
            let discovered = registry.discover_all(bus);
            let mut present_ids = HashSet::new();
            for handle in discovered {
                let id = handle.id().to_owned();
                present_ids.insert(id.clone());
                active_handles.entry(id).or_insert(handle);
            }
            active_handles.retain(|id, _| present_ids.contains(id));
            tracker.prune_missing(&present_ids);
        }
        Err(err) => {
            tracing::warn!("bus scan failed during poll cycle: {err}");
        }
    }

    let mut alerts = Vec::new();
    let now = Instant::now();
    let ids: Vec<String> = active_handles.keys().cloned().collect();
    for id in ids {
        if let Some(handle) = active_handles.get_mut(&id) {
            match handle.poll() {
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
    }

    let _ = event_tx.send(ManagerEvent::DevicesUpdated(tracker.snapshots()));
    for alert in alerts {
        let _ = event_tx.send(ManagerEvent::LowBatteryTriggered {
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

        handle.shutdown();
    }
}
