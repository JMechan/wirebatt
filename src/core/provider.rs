//! Device handle/provider traits and central provider registry.

use std::collections::HashSet;

use crate::core::bus::BusSnapshot;
use crate::core::model::{DeviceError, DeviceSnapshot, DeviceType};

/// Describes whether a device relies on polling or supports live event push updates.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum UpdateCapability {
    /// Device state must be polled periodically (2.4G HID, XInput, read-only BLE).
    #[default]
    PollRequired,
    /// Device delivers live updates via WinRT watchers or BLE GATT `ValueChanged` Notify.
    PushCapable,
}

/// Active polling handle for a single discovered peripheral.
pub trait DeviceHandle: Send {
    /// Stable unique identifier (e.g. `"atk:373b:1216"`).
    fn id(&self) -> &str;
    /// Display name shown in CLI and tray UI.
    fn display_name(&self) -> &str;
    /// Peripheral category.
    fn device_type(&self) -> DeviceType;
    /// Queries current battery and power state from the device.
    fn poll(&mut self) -> Result<DeviceSnapshot, DeviceError>;
    /// Reports whether this handle receives event-driven push updates.
    fn update_capability(&self) -> UpdateCapability {
        UpdateCapability::PollRequired
    }
}

/// Protocol or brand driver that claims devices from a shared [`BusSnapshot`].
pub trait DeviceProvider: Send + Sync {
    /// Human-readable provider name for logging and diagnostics.
    fn name(&self) -> &'static str;
    /// Discovers matching devices using the shared bus snapshot.
    fn discover(&self, bus: &BusSnapshot) -> Vec<Box<dyn DeviceHandle>>;
    /// Returns `true` when device arrival/removal is tracked by a live platform watcher,
    /// allowing scheduled timer ticks between fallback intervals to skip re-scanning.
    fn uses_event_driven_discovery(&self) -> bool {
        false
    }
}

/// Ordered registry of device providers with duplicate-ID suppression.
#[derive(Default)]
pub struct ProviderRegistry {
    providers: Vec<Box<dyn DeviceProvider>>,
}

impl ProviderRegistry {
    /// Creates an empty provider registry.
    pub fn new() -> Self {
        Self {
            providers: Vec::new(),
        }
    }

    /// Registers a provider; earlier providers take precedence on conflicting IDs.
    pub fn register(&mut self, provider: Box<dyn DeviceProvider>) {
        self.providers.push(provider);
    }

    /// Returns the number of registered providers.
    pub fn len(&self) -> usize {
        self.providers.len()
    }

    /// Returns true if no providers have been registered.
    pub fn is_empty(&self) -> bool {
        self.providers.is_empty()
    }

    /// Runs discovery across all registered providers and deduplicates by device ID.
    pub fn discover_all(&self, bus: &BusSnapshot) -> Vec<Box<dyn DeviceHandle>> {
        self.discover_tagged(bus, true)
            .into_iter()
            .map(|(h, _)| h)
            .collect()
    }

    /// Runs discovery optionally skipping providers backed by live event watchers,
    /// returning `(handle, provider_uses_event_driven_discovery)` pairs.
    pub fn discover_tagged(
        &self,
        bus: &BusSnapshot,
        include_event_driven: bool,
    ) -> Vec<(Box<dyn DeviceHandle>, bool)> {
        let mut seen_ids = HashSet::new();
        let mut handles = Vec::new();
        for provider in &self.providers {
            let event_driven = provider.uses_event_driven_discovery();
            if !include_event_driven && event_driven {
                continue;
            }
            for handle in provider.discover(bus) {
                if seen_ids.insert(handle.id().to_owned()) {
                    handles.push((handle, event_driven));
                }
            }
        }
        handles
    }
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use crate::core::model::{BatteryLevel, ConnectionType, PowerState};

    use super::*;

    struct StubHandle {
        id: String,
        name: String,
        device_type: DeviceType,
    }

    impl DeviceHandle for StubHandle {
        fn id(&self) -> &str {
            &self.id
        }

        fn display_name(&self) -> &str {
            &self.name
        }

        fn device_type(&self) -> DeviceType {
            self.device_type
        }

        fn poll(&mut self) -> Result<DeviceSnapshot, DeviceError> {
            Ok(DeviceSnapshot {
                id: self.id.clone(),
                name: self.name.clone(),
                device_type: self.device_type,
                connection: ConnectionType::Wireless24G,
                level: BatteryLevel::Percent(85),
                state: PowerState::Discharging,
                voltage_mv: Some(4050),
                last_updated: Instant::now(),
            })
        }
    }

    struct StubProvider {
        name: &'static str,
        items: Vec<(&'static str, &'static str, DeviceType)>,
    }

    impl DeviceProvider for StubProvider {
        fn name(&self) -> &'static str {
            self.name
        }

        fn discover(&self, _bus: &BusSnapshot) -> Vec<Box<dyn DeviceHandle>> {
            self.items
                .iter()
                .map(|(id, name, dt)| {
                    Box::new(StubHandle {
                        id: (*id).to_owned(),
                        name: (*name).to_owned(),
                        device_type: *dt,
                    }) as Box<dyn DeviceHandle>
                })
                .collect()
        }
    }

    #[test]
    fn registry_discovers_and_deduplicates_by_id_with_priority() {
        let mut registry = ProviderRegistry::new();
        assert!(registry.is_empty());

        registry.register(Box::new(StubProvider {
            name: "primary",
            items: vec![("dev:1", "Primary One", DeviceType::Mouse)],
        }));
        registry.register(Box::new(StubProvider {
            name: "fallback",
            items: vec![
                ("dev:1", "Fallback One", DeviceType::Gamepad),
                ("dev:2", "Fallback Two", DeviceType::Gamepad),
            ],
        }));

        assert_eq!(registry.len(), 2);
        let bus = BusSnapshot::from_hid_devices(Vec::new());
        let handles = registry.discover_all(&bus);
        assert_eq!(handles.len(), 2);
        assert_eq!(handles[0].id(), "dev:1");
        assert_eq!(handles[0].display_name(), "Primary One");
        assert_eq!(handles[1].id(), "dev:2");
        assert_eq!(handles[1].display_name(), "Fallback Two");
    }
}
