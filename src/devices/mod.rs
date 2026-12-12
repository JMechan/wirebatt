//! Device-specific drivers built on top of reusable protocol modules.

pub mod atk;
pub mod gamesir;
pub mod leadjoy;

use crate::config::AppConfig;
use crate::core::provider::ProviderRegistry;

/// Builds the default [`ProviderRegistry`] configured from `config`.
///
/// Order matters: Vendor HID providers are registered before XInput fallback.
pub fn build_default_registry(config: &AppConfig) -> ProviderRegistry {
    let mut registry = ProviderRegistry::new();
    registry.register(Box::new(atk::AtkProvider::from_config(config)));
    registry.register(Box::new(gamesir::GameSirHidProvider::from_config(config)));
    registry.register(Box::new(leadjoy::LeadJoyHidProvider::from_config(config)));
    registry.register(Box::new(leadjoy::LeadJoyXInputProvider::from_config(
        config,
    )));
    registry
}
