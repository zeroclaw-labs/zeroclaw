//! The application layer's runtime capabilities.
//!
//! The runtime obtains model providers, memory, tools, outbound channels and
//! the observer through [`RuntimeCapabilities`] rather than constructing
//! concrete providers or memory itself. This module is that construction for
//! the `zeroclaw` binary. See `docs/book/src/architecture/runtime-composition.md`.

use std::sync::Arc;

use zeroclaw_config::schema::Config;
use zeroclaw_runtime::composition::{ConfigBackedFactory, RuntimeCapabilities};

mod config_backed;

/// The config-backed sources this binary composes.
///
/// [`zeroclaw_runtime::composition::defaults`] keeps the same names as
/// forwarding shells so open callers do not churn; the implementations live
/// here.
pub mod defaults {
    pub use super::config_backed::{
        ConfigMemory, ConfigProviders, NoOutboundChannels, NoSuppliedTools,
    };
}

/// The capabilities the `zeroclaw` binary runs the runtime with.
///
/// These are the config-backed sources in this module, with the observer the
/// config selects: the same set the runtime's compatibility adapters build
/// after [`install`], so an entry point that moves from an adapter onto this
/// set constructs and switches providers, opens memory and builds tools exactly
/// as before.
pub struct DefaultCapabilities;

impl DefaultCapabilities {
    /// Build the capabilities for one config generation.
    ///
    /// A config apply that changes capability wiring builds a new set for the
    /// new generation; a turn keeps the set it started with.
    pub fn from_config(config: &Config) -> RuntimeCapabilities {
        config_backed::capabilities(config)
    }

    /// The same sources with `observer`, for a caller that already owns the
    /// observer's lifetime.
    pub fn from_observer(
        observer: Arc<dyn zeroclaw_api::observability_traits::Observer>,
    ) -> RuntimeCapabilities {
        config_backed::capabilities_with_observer(observer)
    }
}

/// Register this crate's config-backed recipe with the runtime.
///
/// Compatibility adapters (`RuntimeCapabilities::config_backed` and the old
/// entry points that call it) build through that registration. The first
/// registration wins; calling this again is a no-op. The binary calls it
/// before any adapter runs.
pub fn install() {
    zeroclaw_runtime::install_default_ports();
    let _ =
        zeroclaw_runtime::composition::register_config_backed_factory(ConfigBackedFactory::new(
            config_backed::capabilities,
            config_backed::capabilities_with_observer,
            config_backed::unobserved_capabilities,
        ));
}

#[cfg(test)]
mod tests {
    use zeroclaw_config::schema::Config;
    use zeroclaw_runtime::composition::{ProviderRequest, RuntimeCapabilities};

    #[test]
    fn registered_factory_builds_providers_from_the_application_recipe() {
        super::install();
        let config = Config::default();
        let capabilities = RuntimeCapabilities::config_backed(&config);
        let built = capabilities.providers.model_provider(&ProviderRequest {
            config: &config,
            agent_alias: "missing-application-recipe-agent",
            provider_ref: None,
            model: None,
            principal: None,
        });
        let error = match built {
            Ok(_) => panic!("an unconfigured agent must not construct a provider"),
            Err(error) => error,
        };
        assert!(
            error
                .to_string()
                .contains("does not resolve to a configured"),
            "application recipe did not serve the adapter: {error}"
        );
    }
}
