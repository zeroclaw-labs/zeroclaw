//! Registers the application config-backed recipe for runtime integration tests.
//!
//! Those tests enter through compatibility adapters (`agent::run`). The
//! adapters no longer construct providers themselves; they call the factory
//! the application registers. This includes the canonical application source
//! so the tests exercise that recipe rather than a third copy.

mod recipe {
    include!("../../../../src/composition/config_backed.rs");
}

pub fn install() {
    zeroclaw_runtime::install_default_ports();
    let _ = zeroclaw_runtime::composition::register_config_backed_factory(
        zeroclaw_runtime::composition::ConfigBackedFactory::new(
            recipe::capabilities,
            recipe::capabilities_with_observer,
            recipe::unobserved_capabilities,
        ),
    );
}
