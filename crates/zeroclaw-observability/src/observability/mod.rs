pub mod broadcast;
pub mod log;
pub mod multi;
pub mod noop;
#[cfg(feature = "observability-otel")]
pub mod otel;
#[cfg(feature = "observability-otel")]
pub mod otel_config;
#[cfg(feature = "observability-otel")]
mod otel_logs;
#[cfg(feature = "observability-prometheus")]
pub mod prometheus;
pub mod runtime_trace;
pub mod traits;
pub mod verbose;

pub use self::log::LogObserver;
pub use self::multi::MultiObserver;
#[cfg(feature = "observability-otel")]
use self::otel_config::OtelContentConfig;
pub use broadcast::{BroadcastObserver, EventBuffer, EventBus};
pub use noop::NoopObserver;
#[cfg(feature = "observability-otel")]
pub use otel::OtelObserver;
#[cfg(feature = "observability-prometheus")]
pub use prometheus::PrometheusObserver;
pub use traits::{Observer, ObserverEvent};
pub use verbose::VerboseObserver;

use std::any::Any;
use std::sync::{Arc, OnceLock};
use std::time::Instant;

use parking_lot::RwLock;
use traits::ObserverMetric;
use zeroclaw_config::schema::{ObservabilityBackend, ObservabilityConfig};

/// Drop-safe lifecycle bracket for one logical agent turn.
///
/// Construction emits exactly one [`ObserverEvent::AgentStart`]. Calling
/// [`finish`](Self::finish), or dropping the guard during an error or panic,
/// emits exactly one matching [`ObserverEvent::AgentEnd`]. Entry points that
/// invoke the tool loop directly should use this guard instead of open-coding
/// lifecycle events so in-flight observers cannot be left unbalanced.
#[must_use = "hold the guard for the lifetime of the agent turn"]
pub struct AgentTurnGuard<'a> {
    observer: &'a dyn Observer,
    model_provider: String,
    model: String,
    channel: Option<String>,
    agent_alias: Option<String>,
    turn_id: Option<String>,
    turn_started_at: Instant,
    tokens_used: Option<zeroclaw_api::observability_traits::TurnTokenUsage>,
    cost_usd: Option<f64>,
    done: bool,
}

impl<'a> AgentTurnGuard<'a> {
    /// Open a lifecycle bracket and emit its start event.
    pub fn start(
        observer: &'a dyn Observer,
        model_provider: impl Into<String>,
        model: impl Into<String>,
        channel: Option<String>,
        agent_alias: Option<String>,
        turn_id: Option<String>,
    ) -> Self {
        let model_provider = model_provider.into();
        let model = model.into();
        observer.record_event(&ObserverEvent::AgentStart {
            model_provider: model_provider.clone(),
            model: model.clone(),
            channel: channel.clone(),
            agent_alias: agent_alias.clone(),
            turn_id: turn_id.clone(),
        });
        Self {
            observer,
            model_provider,
            model,
            channel,
            agent_alias,
            turn_id,
            turn_started_at: Instant::now(),
            tokens_used: None,
            cost_usd: None,
            done: false,
        }
    }

    /// Attribute the closing event to the model route actually used.
    pub fn set_model_route(&mut self, model_provider: impl Into<String>, model: impl Into<String>) {
        self.model_provider = model_provider.into();
        self.model = model.into();
    }

    /// Attach aggregate usage to the closing event.
    pub fn set_usage(
        &mut self,
        tokens_used: Option<zeroclaw_api::observability_traits::TurnTokenUsage>,
        cost_usd: Option<f64>,
    ) {
        self.tokens_used = tokens_used;
        self.cost_usd = cost_usd;
    }

    /// Emit the matching end event once. Later calls and `Drop` are no-ops.
    pub fn finish(&mut self) {
        if self.done {
            return;
        }
        self.done = true;
        self.observer.record_event(&ObserverEvent::AgentEnd {
            model_provider: self.model_provider.clone(),
            model: self.model.clone(),
            duration: self.turn_started_at.elapsed(),
            tokens_used: self.tokens_used.clone(),
            cost_usd: self.cost_usd,
            channel: self.channel.clone(),
            agent_alias: self.agent_alias.clone(),
            turn_id: self.turn_id.clone(),
        });
    }
}

impl Drop for AgentTurnGuard<'_> {
    fn drop(&mut self) {
        self.finish();
    }
}

/// Process-wide broadcast hooks installed by long-running subsystems (the
/// daemon's [`EventBus`], or a standalone gateway's) so that events emitted by
/// observers built in *other* subsystems — notably the agent loop's
/// `process_message` — also fan out to them. Without this, observers created
/// per call site stay isolated and `/api/events` only sees the gateway's own
/// direct emissions.
///
/// Every live hook receives every event: concurrently installed hooks fan out
/// rather than shadowing each other, so a process-level consumer (e.g. a
/// lifecycle projection worker) can coexist with the daemon or gateway SSE
/// layer.
///
/// Uses `parking_lot::RwLock` so the event-recording path never has to handle
/// lock poisoning: a panic inside a hook would not silently disable the entire
/// observability channel on subsequent calls.
static BROADCAST_HOOK: OnceLock<RwLock<BroadcastHookState>> = OnceLock::new();

struct BroadcastHookEntry {
    scoped_id: Option<u64>,
    observer: Arc<dyn Observer>,
}

#[derive(Default)]
struct BroadcastHookState {
    next_scoped_id: u64,
    entries: Vec<BroadcastHookEntry>,
    /// Precomputed fan-out over `entries`, rebuilt on every install/remove so
    /// the per-event path stays a single `Arc` clone under the read lock.
    composite: Option<Arc<dyn Observer>>,
}

impl BroadcastHookState {
    fn current(&self) -> Option<Arc<dyn Observer>> {
        self.composite.clone()
    }

    fn rebuild_composite(&mut self) {
        self.composite = match self.entries.as_slice() {
            [] => None,
            [single] => Some(single.observer.clone()),
            many => Some(Arc::new(MultiObserver::from_shared(
                many.iter().map(|entry| entry.observer.clone()).collect(),
            ))),
        };
    }
}

fn broadcast_hook_slot() -> &'static RwLock<BroadcastHookState> {
    BROADCAST_HOOK.get_or_init(|| RwLock::new(BroadcastHookState::default()))
}

/// Install a process-wide observer that will receive every event recorded
/// through observers built by [`create_observer`]. Calling this again replaces
/// every previously installed hook, scoped ones included; prefer
/// [`set_scoped_broadcast_hook`] when other hooks must keep receiving events.
pub fn set_broadcast_hook(observer: Arc<dyn Observer>) {
    let mut slot = broadcast_hook_slot().write();
    slot.entries.clear();
    slot.entries.push(BroadcastHookEntry {
        scoped_id: None,
        observer,
    });
    slot.rebuild_composite();
}

#[must_use = "hold the guard for as long as the broadcast hook should remain installed"]
pub struct BroadcastHookGuard {
    scoped_id: u64,
}

impl Drop for BroadcastHookGuard {
    fn drop(&mut self) {
        let mut slot = broadcast_hook_slot().write();
        slot.entries
            .retain(|entry| entry.scoped_id != Some(self.scoped_id));
        slot.rebuild_composite();
    }
}

/// Install a process-wide observer and return a guard that removes it on drop.
/// Multiple scoped hooks may be live at once; every live hook receives every
/// event, so independent subsystems can install their own without shadowing
/// each other.
#[must_use = "hold the guard for as long as the broadcast hook should remain installed"]
pub fn set_scoped_broadcast_hook(observer: Arc<dyn Observer>) -> BroadcastHookGuard {
    let mut slot = broadcast_hook_slot().write();
    let scoped_id = slot.next_scoped_id;
    slot.next_scoped_id = slot.next_scoped_id.wrapping_add(1);
    slot.entries.push(BroadcastHookEntry {
        scoped_id: Some(scoped_id),
        observer,
    });
    slot.rebuild_composite();
    BroadcastHookGuard { scoped_id }
}

/// Remove all broadcast hooks, if any. Intended for tests and orderly shutdown.
pub fn clear_broadcast_hook() {
    let mut slot = broadcast_hook_slot().write();
    slot.entries.clear();
    slot.rebuild_composite();
}

fn current_broadcast_hook() -> Option<Arc<dyn Observer>> {
    broadcast_hook_slot().read().current()
}

/// Guard that flushes its observer on drop — the telemetry analogue of
/// [`AgentTurnGuard`]. Held for the lifetime of a short-lived agent
/// invocation (today: the CLI one-shot, `zeroclaw agent -m ...`), whose
/// process exits before the OTLP batch exporter / metric
/// `PeriodicReader`'s background interval fires. Without this flush all
/// buffered telemetry — including the never-ended `gen_ai.agent.invoke`
/// span, which is only `.end()`'d inside [`Observer::flush`] — is lost
/// when the runtime is torn down.
///
/// Long-lived callers (daemon heartbeat/cron, channel `process_message`,
/// subagent spawns) pass `interactive = false` and skip this guard: they
/// rely on the periodic export firing on its own cadence, and a flush
/// per turn would add a synchronous OTLP HTTP POST to every invocation.
///
/// Backend-agnostic: calls `Observer::flush()`, which is a no-op for
/// synchronous backends (`Log`/`Verbose`/`Noop`) and meaningless-but-
/// harmless for pull backends (`Prometheus` — see startup warning).
#[must_use = "hold the guard for the lifetime of the agent invocation; dropping it flushes"]
pub struct FlushGuard {
    observer: Arc<dyn Observer>,
    done: bool,
}

impl FlushGuard {
    /// Construct a guard that will flush `observer` when dropped.
    pub fn new(observer: Arc<dyn Observer>) -> Self {
        Self {
            observer,
            done: false,
        }
    }

    /// Flush immediately and mark the guard spent so a later `Drop` is a no-op.
    pub fn fire(&mut self) {
        if self.done {
            return;
        }
        self.done = true;
        self.observer.flush();
    }
}

impl Drop for FlushGuard {
    fn drop(&mut self) {
        self.fire();
    }
}

/// Wrapper that forwards every event to a primary observer plus the
/// process-wide broadcast hooks (when installed). Metrics flow only to the
/// primary. Flush reaches the hooks too, so background consumers attached at
/// the hook get a drain signal from the same [`FlushGuard`]/shutdown paths
/// that flush the primary.
struct TeeObserver {
    primary: Box<dyn Observer>,
}

impl Observer for TeeObserver {
    fn record_event(&self, event: &ObserverEvent) {
        self.primary.record_event(event);
        if let Some(hook) = current_broadcast_hook() {
            hook.record_event(event);
        }
    }

    fn record_metric(&self, metric: &ObserverMetric) {
        self.primary.record_metric(metric);
    }

    fn flush(&self) {
        self.primary.flush();
        if let Some(hook) = current_broadcast_hook() {
            hook.flush();
        }
    }

    fn name(&self) -> &str {
        // Delegate so callers (and tests) see the underlying backend name,
        // not the internal wrapper.
        self.primary.name()
    }

    fn as_any(&self) -> &dyn Any {
        // Expose the primary so downcasts (e.g. to PrometheusObserver in the
        // gateway's /metrics handler) keep working transparently.
        self.primary.as_any()
    }
}

/// Emit startup warnings for any non-`Off` OTel content policy. Behavior is
/// unchanged from the pre-isolation inline block: a non-`Off` GenAI or tool
/// I/O policy surfaces a privacy reminder at observer construction time.
#[cfg(feature = "observability-otel")]
fn warn_otel_content_policy(config: OtelContentConfig) {
    use zeroclaw_config::schema::OtelContentPolicy;

    let genai_warning = match config.genai_policy {
        OtelContentPolicy::Redacted => Some(
            "otel_genai_content=redacted: OTel GenAI input/output will be captured with sensitive-content processing and per-field truncation. Processed content may still contain information that could lead to leakage. Enable only when necessary.",
        ),
        OtelContentPolicy::Full => Some(
            "otel_genai_content=full: OTel GenAI input/output will be captured with sensitive-content processing but WITHOUT truncation. Use only in controlled environments.",
        ),
        OtelContentPolicy::Off => None,
    };
    if let Some(msg) = genai_warning {
        ::zeroclaw_log::record!(
            WARN,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                .with_outcome(::zeroclaw_log::EventOutcome::Unknown),
            msg
        );
    }
    let tool_io_warning = match config.tool_io_policy {
        OtelContentPolicy::Redacted => Some(
            "otel_tool_io=redacted: OTel tool input/output will be captured with sensitive-content processing and per-field truncation. Processed content may still contain information that could lead to leakage. Enable only when necessary.",
        ),
        OtelContentPolicy::Full => Some(
            "otel_tool_io=full: OTel tool input/output will be captured with sensitive-content processing but WITHOUT truncation. Use only in controlled environments.",
        ),
        OtelContentPolicy::Off => None,
    };
    if let Some(msg) = tool_io_warning {
        ::zeroclaw_log::record!(
            WARN,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                .with_outcome(::zeroclaw_log::EventOutcome::Unknown),
            msg
        );
    }
}

/// Factory: create the right observer from config
pub fn create_observer(config: &ObservabilityConfig) -> Box<dyn Observer> {
    create_observer_with_tool_scrubber(config, zeroclaw_infra::redact::scrub_for_export)
}

/// Create an observer using the host's tool-content export scrubber.
pub fn create_observer_with_tool_scrubber(
    config: &ObservabilityConfig,
    scrub_tool_content: fn(&str) -> String,
) -> Box<dyn Observer> {
    Box::new(TeeObserver {
        primary: create_primary_observer(config, scrub_tool_content),
    })
}

fn create_primary_observer(
    config: &ObservabilityConfig,
    scrub_tool_content: fn(&str) -> String,
) -> Box<dyn Observer> {
    #[cfg(not(feature = "observability-otel"))]
    let _ = scrub_tool_content;
    match config.backend {
        ObservabilityBackend::Log => Box::new(LogObserver::new()),
        ObservabilityBackend::Verbose => Box::new(VerboseObserver::new()),
        ObservabilityBackend::Prometheus => {
            #[cfg(feature = "observability-prometheus")]
            {
                Box::new(PrometheusObserver::shared())
            }
            #[cfg(not(feature = "observability-prometheus"))]
            {
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                        .with_outcome(::zeroclaw_log::EventOutcome::Unknown),
                    "Prometheus backend requested but this build was compiled without `observability-prometheus`; falling back to noop."
                );
                Box::new(NoopObserver)
            }
        }
        ObservabilityBackend::Otel => {
            #[cfg(feature = "observability-otel")]
            {
                let content_config = OtelContentConfig::from_observability_config(config);

                match OtelObserver::new(
                    config.otel_endpoint.as_deref(),
                    config.otel_service_name.as_deref(),
                    config.otel_headers.clone(),
                    content_config,
                ) {
                    Ok(mut obs) => {
                        obs.scrub_tool_content = scrub_tool_content;
                        warn_otel_content_policy(content_config);

                        ::zeroclaw_log::record!(
                            INFO,
                            ::zeroclaw_log::Event::new(
                                module_path!(),
                                ::zeroclaw_log::Action::Note
                            )
                            .with_attrs(
                                ::serde_json::json!({"endpoint": config
                                .otel_endpoint
                                .as_deref()
                                .unwrap_or("http://localhost:4318")})
                            ),
                            "OpenTelemetry observer initialized"
                        );
                        Box::new(obs)
                    }
                    Err(e) => {
                        ::zeroclaw_log::record!(
                            ERROR,
                            ::zeroclaw_log::Event::new(
                                module_path!(),
                                ::zeroclaw_log::Action::Fail
                            )
                            .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                            .with_attrs(::serde_json::json!({"error": e.to_string()})),
                            "Failed to create OTel observer. Falling back to noop."
                        );
                        Box::new(NoopObserver)
                    }
                }
            }
            #[cfg(not(feature = "observability-otel"))]
            {
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                        .with_outcome(::zeroclaw_log::EventOutcome::Unknown),
                    "OpenTelemetry backend requested but this build was compiled without `observability-otel`; falling back to noop."
                );
                Box::new(NoopObserver)
            }
        }
        ObservabilityBackend::None => Box::new(NoopObserver),
    }
}

/// Serializes tests (in this module and elsewhere in the crate, e.g. the
/// `agent::loop_` lifecycle-bracket tests that drive `run()` end to end)
/// that install the process-wide broadcast hook, so concurrent test runs
/// don't observe each other's installations. A `tokio::sync::Mutex` (not
/// `parking_lot`) so async tests can hold the guard across the `.await` on
/// `run()` without tripping `clippy::await_holding_lock`; plain `#[test]`s
/// use [`tokio::sync::Mutex::blocking_lock`].
pub static HOOK_TEST_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn factory_none_returns_noop() {
        let cfg = ObservabilityConfig {
            backend: ObservabilityBackend::None,
            ..ObservabilityConfig::default()
        };
        assert_eq!(create_observer(&cfg).name(), "noop");
    }

    #[test]
    fn factory_noop_returns_noop() {
        let cfg = ObservabilityConfig {
            backend: ObservabilityBackend::None,
            ..ObservabilityConfig::default()
        };
        assert_eq!(create_observer(&cfg).name(), "noop");
    }

    #[test]
    fn factory_log_returns_log() {
        let cfg = ObservabilityConfig {
            backend: ObservabilityBackend::Log,
            ..ObservabilityConfig::default()
        };
        assert_eq!(create_observer(&cfg).name(), "log");
    }

    #[test]
    fn factory_verbose_returns_verbose() {
        let cfg = ObservabilityConfig {
            backend: ObservabilityBackend::Verbose,
            ..ObservabilityConfig::default()
        };
        assert_eq!(create_observer(&cfg).name(), "verbose");
    }

    #[test]
    fn factory_prometheus_returns_prometheus() {
        let cfg = ObservabilityConfig {
            backend: ObservabilityBackend::Prometheus,
            ..ObservabilityConfig::default()
        };
        let expected = if cfg!(feature = "observability-prometheus") {
            "prometheus"
        } else {
            "noop"
        };
        assert_eq!(create_observer(&cfg).name(), expected);
    }

    #[test]
    fn factory_otel_returns_otel() {
        let cfg = ObservabilityConfig {
            backend: ObservabilityBackend::Otel,
            otel_endpoint: Some("http://127.0.0.1:19999".into()),
            otel_service_name: Some("test".into()),
            ..ObservabilityConfig::default()
        };
        let expected = if cfg!(feature = "observability-otel") {
            "otel"
        } else {
            "noop"
        };
        assert_eq!(create_observer(&cfg).name(), expected);
    }

    #[test]
    fn factory_opentelemetry_alias() {
        let cfg = ObservabilityConfig {
            backend: ObservabilityBackend::Otel,
            otel_endpoint: Some("http://127.0.0.1:19999".into()),
            otel_service_name: Some("test".into()),
            ..ObservabilityConfig::default()
        };
        let expected = if cfg!(feature = "observability-otel") {
            "otel"
        } else {
            "noop"
        };
        assert_eq!(create_observer(&cfg).name(), expected);
    }

    #[test]
    fn factory_otlp_alias() {
        let cfg = ObservabilityConfig {
            backend: ObservabilityBackend::Otel,
            otel_endpoint: Some("http://127.0.0.1:19999".into()),
            otel_service_name: Some("test".into()),
            ..ObservabilityConfig::default()
        };
        let expected = if cfg!(feature = "observability-otel") {
            "otel"
        } else {
            "noop"
        };
        assert_eq!(create_observer(&cfg).name(), expected);
    }

    #[test]
    fn unknown_backend_falls_back_to_noop_at_load() {
        let bad: ObservabilityConfig = toml::from_str("backend = \"xyzzy_unknown\"").unwrap();
        assert_eq!(bad.backend, ObservabilityBackend::None);
        let empty: ObservabilityConfig = toml::from_str("backend = \"\"").unwrap();
        assert_eq!(empty.backend, ObservabilityBackend::None);
        assert_eq!(create_observer(&bad).name(), "noop");
    }

    use std::sync::atomic::{AtomicUsize, Ordering};

    /// Test observer that counts events, metrics, and flushes, used to
    /// verify the broadcast hook fan-out, that downcasts pass through
    /// `TeeObserver`, and that `FlushGuard` drives `Observer::flush`.
    #[derive(Default)]
    struct CountingObserver {
        events: AtomicUsize,
        metrics: AtomicUsize,
        flushes: AtomicUsize,
    }

    impl Observer for CountingObserver {
        fn record_event(&self, _event: &ObserverEvent) {
            self.events.fetch_add(1, Ordering::SeqCst);
        }

        fn record_metric(&self, _metric: &ObserverMetric) {
            self.metrics.fetch_add(1, Ordering::SeqCst);
        }

        fn flush(&self) {
            self.flushes.fetch_add(1, Ordering::SeqCst);
        }

        fn name(&self) -> &str {
            "counting"
        }

        fn as_any(&self) -> &dyn Any {
            self
        }
    }

    #[test]
    fn broadcast_hook_receives_events_from_factory_observer() {
        let _guard = HOOK_TEST_LOCK.blocking_lock();
        clear_broadcast_hook();

        let hook = Arc::new(CountingObserver::default());
        set_broadcast_hook(hook.clone());

        let cfg = ObservabilityConfig {
            backend: ObservabilityBackend::None,
            ..ObservabilityConfig::default()
        };
        let observer = create_observer(&cfg);

        observer.record_event(&ObserverEvent::HeartbeatTick);
        observer.record_event(&ObserverEvent::Error {
            component: "x".into(),
            message: "y".into(),
        });

        assert_eq!(hook.events.load(Ordering::SeqCst), 2);

        clear_broadcast_hook();
    }

    #[test]
    fn broadcast_hook_does_not_receive_metrics() {
        let _guard = HOOK_TEST_LOCK.blocking_lock();
        clear_broadcast_hook();

        let hook = Arc::new(CountingObserver::default());
        set_broadcast_hook(hook.clone());

        let cfg = ObservabilityConfig {
            backend: ObservabilityBackend::None,
            ..ObservabilityConfig::default()
        };
        let observer = create_observer(&cfg);

        observer.record_metric(&ObserverMetric::TokensUsed(10));
        observer.record_metric(&ObserverMetric::TokensUsed(20));

        assert_eq!(hook.events.load(Ordering::SeqCst), 0);
        assert_eq!(hook.metrics.load(Ordering::SeqCst), 0);

        clear_broadcast_hook();
    }

    #[test]
    fn broadcast_hook_unset_means_only_primary_runs() {
        let _guard = HOOK_TEST_LOCK.blocking_lock();
        clear_broadcast_hook();

        let cfg = ObservabilityConfig {
            backend: ObservabilityBackend::None,
            ..ObservabilityConfig::default()
        };
        let observer = create_observer(&cfg);

        // No hook installed; recording must not panic and must be a no-op.
        observer.record_event(&ObserverEvent::HeartbeatTick);
        observer.record_metric(&ObserverMetric::TokensUsed(1));
    }

    #[test]
    fn scoped_broadcast_hook_guard_clears_installed_hook_on_drop() {
        let _guard = HOOK_TEST_LOCK.blocking_lock();
        clear_broadcast_hook();

        let hook = Arc::new(CountingObserver::default());
        let broadcast_guard = set_scoped_broadcast_hook(hook.clone());

        let cfg = ObservabilityConfig {
            backend: ObservabilityBackend::None,
            ..ObservabilityConfig::default()
        };
        let observer = create_observer(&cfg);
        observer.record_event(&ObserverEvent::HeartbeatTick);
        assert_eq!(hook.events.load(Ordering::SeqCst), 1);

        drop(broadcast_guard);
        observer.record_event(&ObserverEvent::HeartbeatTick);
        assert_eq!(hook.events.load(Ordering::SeqCst), 1);

        clear_broadcast_hook();
    }

    #[test]
    fn scoped_broadcast_hook_guard_preserves_replacement_hook() {
        let _guard = HOOK_TEST_LOCK.blocking_lock();
        clear_broadcast_hook();

        let old_hook = Arc::new(CountingObserver::default());
        let old_guard = set_scoped_broadcast_hook(old_hook.clone());

        let new_hook = Arc::new(CountingObserver::default());
        set_broadcast_hook(new_hook.clone());
        drop(old_guard);

        let cfg = ObservabilityConfig {
            backend: ObservabilityBackend::None,
            ..ObservabilityConfig::default()
        };
        let observer = create_observer(&cfg);
        observer.record_event(&ObserverEvent::HeartbeatTick);

        assert_eq!(old_hook.events.load(Ordering::SeqCst), 0);
        assert_eq!(new_hook.events.load(Ordering::SeqCst), 1);

        clear_broadcast_hook();
    }

    #[test]
    fn concurrent_scoped_broadcast_hooks_all_receive_events() {
        let _guard = HOOK_TEST_LOCK.blocking_lock();
        clear_broadcast_hook();

        let old_hook = Arc::new(CountingObserver::default());
        let old_guard = set_scoped_broadcast_hook(old_hook.clone());

        let new_hook = Arc::new(CountingObserver::default());
        let new_guard = set_scoped_broadcast_hook(new_hook.clone());

        let cfg = ObservabilityConfig {
            backend: ObservabilityBackend::None,
            ..ObservabilityConfig::default()
        };
        let observer = create_observer(&cfg);
        observer.record_event(&ObserverEvent::HeartbeatTick);
        assert_eq!(old_hook.events.load(Ordering::SeqCst), 1);
        assert_eq!(new_hook.events.load(Ordering::SeqCst), 1);

        drop(new_guard);
        observer.record_event(&ObserverEvent::HeartbeatTick);
        assert_eq!(old_hook.events.load(Ordering::SeqCst), 2);
        assert_eq!(new_hook.events.load(Ordering::SeqCst), 1);

        drop(old_guard);
        observer.record_event(&ObserverEvent::HeartbeatTick);
        assert_eq!(old_hook.events.load(Ordering::SeqCst), 2);
        assert_eq!(new_hook.events.load(Ordering::SeqCst), 1);

        clear_broadcast_hook();
    }

    #[test]
    fn tee_flush_reaches_every_live_broadcast_hook() {
        let _guard = HOOK_TEST_LOCK.blocking_lock();
        clear_broadcast_hook();

        let hook_a = Arc::new(CountingObserver::default());
        let guard_a = set_scoped_broadcast_hook(hook_a.clone());
        let hook_b = Arc::new(CountingObserver::default());
        let guard_b = set_scoped_broadcast_hook(hook_b.clone());

        let cfg = ObservabilityConfig {
            backend: ObservabilityBackend::None,
            ..ObservabilityConfig::default()
        };
        let observer = create_observer(&cfg);
        observer.flush();
        assert_eq!(hook_a.flushes.load(Ordering::SeqCst), 1);
        assert_eq!(hook_b.flushes.load(Ordering::SeqCst), 1);

        drop(guard_b);
        observer.flush();
        assert_eq!(hook_a.flushes.load(Ordering::SeqCst), 2);
        assert_eq!(hook_b.flushes.load(Ordering::SeqCst), 1);

        drop(guard_a);
        clear_broadcast_hook();
    }

    #[test]
    fn factory_observer_downcasts_through_tee() {
        let _guard = HOOK_TEST_LOCK.blocking_lock();
        clear_broadcast_hook();

        let cfg = ObservabilityConfig {
            backend: ObservabilityBackend::Log,
            ..ObservabilityConfig::default()
        };
        let observer = create_observer(&cfg);

        // `as_any` must surface the primary observer so existing downcasts
        // (e.g. PrometheusObserver in /metrics) keep working through the tee.
        assert!(observer.as_any().downcast_ref::<LogObserver>().is_some());
    }

    #[test]
    fn flush_guard_flushes_on_drop() {
        let observer = Arc::new(CountingObserver::default());
        let guard = FlushGuard::new(observer.clone());
        assert_eq!(observer.flushes.load(Ordering::SeqCst), 0);
        drop(guard);
        assert_eq!(observer.flushes.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn flush_guard_fire_is_idempotent() {
        let observer = Arc::new(CountingObserver::default());
        let mut guard = FlushGuard::new(observer.clone());
        guard.fire();
        assert_eq!(observer.flushes.load(Ordering::SeqCst), 1);
        // Second explicit fire is a no-op.
        guard.fire();
        assert_eq!(observer.flushes.load(Ordering::SeqCst), 1);
        // Dropping after fire must not flush again.
        drop(guard);
        assert_eq!(observer.flushes.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn agent_turn_guard_closes_once_during_panic_unwind() {
        let observer = CountingObserver::default();
        let unwind = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = AgentTurnGuard::start(
                &observer,
                "provider",
                "model",
                Some("channel".into()),
                Some("agent".into()),
                Some("turn".into()),
            );
            panic!("test unwind");
        }));

        assert!(unwind.is_err());
        assert_eq!(
            observer.events.load(Ordering::SeqCst),
            2,
            "panic unwind must emit one start and one end"
        );
    }

    #[test]
    fn agent_turn_guard_explicit_finish_is_idempotent() {
        let observer = CountingObserver::default();
        let mut guard = AgentTurnGuard::start(
            &observer,
            "provider",
            "model",
            Some("channel".into()),
            Some("agent".into()),
            Some("turn".into()),
        );
        guard.finish();
        guard.finish();
        drop(guard);

        assert_eq!(
            observer.events.load(Ordering::SeqCst),
            2,
            "explicit finish and drop must still emit one matched pair"
        );
    }
}
