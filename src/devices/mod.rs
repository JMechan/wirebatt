//! Device-specific drivers built on top of reusable protocol modules.

pub mod atk;
pub mod bluetooth;
pub mod corsair;
pub mod gamesir;
pub mod hyperx;
pub mod leadjoy;
pub mod logitech;
pub mod playstation;
pub mod razer;
pub mod steelseries;

use std::sync::Arc;

use crate::config::AppConfig;
use crate::core::provider::ProviderRegistry;
use crate::platform::bluetooth_notify::BluetoothPushRegistry;

/// Builds the default [`ProviderRegistry`] configured from `config`.
///
/// Order matters: Vendor HID providers are registered before standard Bluetooth and XInput fallback.
pub fn build_default_registry(config: &AppConfig) -> ProviderRegistry {
    build_default_registry_with_bt_push(config, Arc::new(BluetoothPushRegistry::new()))
}

/// Builds the default [`ProviderRegistry`] sharing a [`BluetoothPushRegistry`] with live watchers.
pub fn build_default_registry_with_bt_push(
    config: &AppConfig,
    bt_push: Arc<BluetoothPushRegistry>,
) -> ProviderRegistry {
    let mut registry = ProviderRegistry::new();
    registry.register(Box::new(atk::AtkProvider::from_config(config)));
    registry.register(Box::new(logitech::LogitechProvider::from_config(config)));
    registry.register(Box::new(razer::RazerProvider::from_config(config)));
    registry.register(Box::new(steelseries::SteelSeriesProvider::from_config(
        config,
    )));
    registry.register(Box::new(corsair::CorsairProvider::from_config(config)));
    registry.register(Box::new(hyperx::HyperXProvider::from_config(config)));
    registry.register(Box::new(gamesir::GameSirHidProvider::from_config(config)));
    registry.register(Box::new(leadjoy::LeadJoyHidProvider::from_config(config)));
    registry.register(Box::new(playstation::PlayStationProvider::from_config(
        config,
    )));
    registry.register(Box::new(
        bluetooth::BluetoothProvider::from_config_with_push(config, bt_push),
    ));
    registry.register(Box::new(leadjoy::LeadJoyXInputProvider::from_config(
        config,
    )));
    registry
}
