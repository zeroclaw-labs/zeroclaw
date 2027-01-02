//! Channel adapter: `WasmChannel` implements `zeroclaw_api::channel::Channel`
//! backed by the `channel-plugin` component world.

use crate::component::InboundQueue;
use crate::component::bindings::channel::ChannelPlugin;
use crate::component::bindings::channel::exports::zeroclaw::plugin::channel::{
    ApprovalPosition as WitApprovalPosition, ApprovalRequest as WitApprovalRequest,
    ApprovalResponse as WitApprovalResponse, ChannelCapabilities,
    InboundMessage as WitInboundMessage, MediaAttachment as WitMediaAttachment,
    SendMessage as WitSendMessage, WebhookRejection as WitWebhookRejection,
    WebhookRequest as WitWebhookRequest, WebhookResponse as WitWebhookResponse,
};
use crate::component::{
    PluginState, PluginStoreSpec, WarmPluginState, call_channel, call_channel_store, call_store,
    engine, load_component, wt, wt_instantiate,
};
use crate::endpoint::PluginChannelEndpoint;
use crate::host::AdmittedComponent;
use crate::services::PluginHostServices;
use anyhow::Result;
use async_trait::async_trait;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, PoisonError};
use std::time::Duration;
use tokio::sync::{Mutex, mpsc};
use tokio::time::Instant;
use wasmtime::Store;
use wasmtime::component::Component;
use wasmtime::component::Linker;
use zeroclaw_api::attribution::{Attributable, ChannelKind, Role};
use zeroclaw_api::channel::{
    Channel, ChannelApprovalRequest, ChannelApprovalResponse, ChannelMessage, ListenerHealth,
    SendMessage,
};
use zeroclaw_api::media::MediaAttachment;
use zeroclaw_api::webhook::{
    MAX_WEBHOOK_RESPONSE_BODY_BYTES, RawWebhook, WebhookIdempotency, WebhookOutcome, WebhookReject,
    WebhookReservation, WebhookReservationStatus, WebhookReservationToken,
};

/// Live host policy for a normalized channel-plugin sender.
pub type SenderAuthorizer = Arc<dyn Fn(&str) -> bool + Send + Sync>;

/// A channel backed by a WIT component-model plugin.
pub struct WasmChannel {
    endpoint: PluginChannelEndpoint,
    capabilities: ChannelCapabilities,
    state: Arc<Mutex<WarmPluginState<ChannelPlugin>>>,
    factory: ChannelInstanceFactory,
    inbound: InboundQueue,
    // Static component metadata, fixed for one admitted logical binding.
    // Changing the external account or these capabilities requires rebuilding
    // the channel; point-of-use config refresh is only for that same binding.
    cached_self_handle: Option<String>,
    cached_self_addressed_mention: Option<String>,
    cached_multi_message_delay_ms: u64,
    poll_healthy: AtomicBool,
    /// The guest's latest `health-check` answer, recorded by the listener and
    /// read by `listener_health`. Only kept for a component that advertises
    /// `HEALTH_CHECK`.
    guest_health: std::sync::Mutex<GuestHealth>,
    /// The rebuild budget of the warm instance. Only calls holding the
    /// `state` lock change it.
    rebuild_budget: Arc<std::sync::Mutex<RebuildBudget>>,
    /// Applied at the final host boundary for polling and webhook delivery.
    sender_authorizer: SenderAuthorizer,
    /// Drain end of the bounded gateway-to-plugin queue. Set once by runtime
    /// route publication and taken by the supervised listener.
    webhook_rx: std::sync::Mutex<Option<mpsc::Receiver<RawWebhook>>>,
}

#[derive(Clone)]
struct ChannelInstanceFactory {
    component: Arc<Component>,
    /// Required host-service bundle carrying the live config resolver. A
    /// rebuilt instance re-runs the no-arg `configure()` and re-resolves
    /// config and secrets through these services at each point of use, so an
    /// interrupted instance is reconstructed against the same canonical config
    /// source rather than a captured plaintext snapshot. The reinstantiation
    /// metadata check still guards against the external account or capabilities
    /// drifting under a rebuilt instance.
    services: PluginHostServices,
    /// Host-owned egress authority for this instance, threaded into every store
    /// this factory builds so a rebuilt instance is governed by the same policy
    /// as the original. `None` is deny-by-default: the `wasi:http` surface is
    /// still attached for an `HttpClient`-granted scope, but every destination
    /// is refused. The service resolves reach from canonical config at request
    /// time, so it is never a snapshot.
    egress: Option<crate::egress::EgressHostService>,
    limits: crate::component::PluginLimits,
    /// Raised by every store this factory builds when one of its `wasi:http`
    /// requests is answered. The poll loop waits on it between polls.
    responses: crate::component::ResponseSignal,
}

struct ChannelInstance {
    state: (Store<PluginState>, ChannelPlugin),
    capabilities: ChannelCapabilities,
    self_handle: Option<String>,
    self_addressed_mention: Option<String>,
    multi_message_delay_ms: u64,
}

/// Whether the listen loop's last `poll-message` did not trap. A channel whose
/// poll bridge is trapping is reported unhealthy even when the plugin exposes no
/// `health-check` export, so a broken plugin cannot masquerade as idle forever.
fn poll_health_ok(flag: &AtomicBool) -> bool {
    flag.load(Ordering::Relaxed)
}

fn mark_poll_healthy(flag: &AtomicBool, healthy: bool) {
    flag.store(healthy, Ordering::Relaxed);
}

/// How often a listening channel asks the guest's `health-check` export. It
/// matches the channel supervisor's health heartbeat, so each heartbeat reads
/// an answer at most one interval old, and it bounds the guest's cost to one
/// extra call per interval however busy the poll loop is.
const GUEST_HEALTH_INTERVAL: Duration = Duration::from_secs(30);

/// The longest wait between asks while asks keep failing. A failed ask
/// discards the instance and the next call rebuilds it with `configure`, which
/// reconnects a gateway-style plugin, so a check that always fails must not
/// trigger that every interval.
const GUEST_HEALTH_MAX_BACKOFF: Duration = Duration::from_secs(600);

/// The wait before the next ask: the regular interval after an ask that
/// completed, and twice the previous wait, up to the cap, after one that
/// failed.
fn next_guest_health_interval(previous: Duration, completed: bool) -> Duration {
    if completed {
        GUEST_HEALTH_INTERVAL
    } else {
        previous.saturating_mul(2).min(GUEST_HEALTH_MAX_BACKOFF)
    }
}

/// How long a `health-check` answer stays evidence. The next answer is due one
/// interval after the last and lands after a poll and an ask that may each run
/// up to the call deadline; one more interval absorbs waits behind other calls
/// on the same instance. A listener with no answer for longer has stalled.
fn guest_health_stale_after(call_timeout: Duration) -> Duration {
    GUEST_HEALTH_INTERVAL
        .saturating_add(call_timeout)
        .saturating_mul(2)
}

/// The guest's latest `health-check` answer, as the listener recorded it.
///
/// `listener_health` is synchronous and must not reach the guest: guest calls
/// share one warm store behind an async lock and a call deadline, so the
/// listener asks between polls and leaves its answer here to be read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum GuestHealth {
    /// The guest has not answered yet.
    Unasked,
    /// The guest's only answer so far was `false`. A plugin that connects over
    /// several polls answers so until it is connected, so the host waits for a
    /// second answer before calling it unhealthy.
    Unconfirmed(Instant),
    /// An answer that stands, and when it arrived.
    Answered { healthy: bool, at: Instant },
}

impl GuestHealth {
    /// The state after the guest answers `healthy` at `at`.
    fn answered(self, healthy: bool, at: Instant) -> Self {
        if !healthy && self == Self::Unasked {
            Self::Unconfirmed(at)
        } else {
            Self::Answered { healthy, at }
        }
    }

    /// The state after an ask traps, misses its deadline, or cannot rebuild
    /// the instance. The host saw that failure itself, so it is not the
    /// plugin's own "not connected yet" and gets no second chance.
    fn failed(at: Instant) -> Self {
        Self::Answered { healthy: false, at }
    }

    fn observe(self, now: Instant, stale_after: Duration) -> ListenerHealth {
        match self {
            Self::Unasked => ListenerHealth::Pending,
            Self::Unconfirmed(at) | Self::Answered { healthy: true, at }
                if now.saturating_duration_since(at) >= stale_after =>
            {
                ListenerHealth::Unhealthy
            }
            Self::Unconfirmed(_) => ListenerHealth::Pending,
            Self::Answered { healthy: true, .. } => ListenerHealth::Healthy,
            Self::Answered { healthy: false, .. } => ListenerHealth::Unhealthy,
        }
    }
}

/// Combine the two health signals a plugin channel has. A trapping poll bridge
/// is unhealthy whatever the guest last answered, and whether or not the guest
/// answers at all; `guest` is `None` for a component without `HEALTH_CHECK`,
/// which otherwise offers no signal.
fn listener_verdict(
    poll_ok: bool,
    guest: Option<GuestHealth>,
    now: Instant,
    stale_after: Duration,
) -> Option<ListenerHealth> {
    if !poll_ok {
        return Some(ListenerHealth::Unhealthy);
    }
    guest.map(|guest| guest.observe(now, stale_after))
}

/// The average spacing the rebuild budget allows between failures. Each
/// rebuild runs `configure` again, which reconnects a gateway-style plugin,
/// and platforms limit how many sessions an account may open in a day. One
/// rebuild per five minutes, at most 291 a day, is a conservative target
/// well under limits such as Discord's 1,000 gateway logins a day.
const REBUILD_INTERVAL: Duration = Duration::from_secs(300);

/// Failures in quick succession that are each rebuilt at once before the
/// budget makes a rebuild wait.
const REBUILD_BURST: u32 = 3;

/// The rebuild budget of a channel's warm instance. A call that fails inside
/// Wasmtime or misses its deadline discards the instance, and the next call
/// rebuilds it unless failures have outrun the budget, in which case the call
/// is refused.
///
/// Each failure adds `REBUILD_INTERVAL` of debt, which drains in real time,
/// and a rebuild may start while the debt is at most `REBUILD_BURST`
/// intervals. Failures at most one per interval are therefore always rebuilt
/// at once, a burst of `REBUILD_BURST` is too, and beyond that rebuilds come
/// one interval apart. No pattern of counted failures gets more than
/// `REBUILD_BURST` rebuilds plus one per elapsed interval.
#[derive(Clone, Copy, Debug)]
struct RebuildBudget {
    /// When the debt from counted failures is paid off.
    paid_off_at: Instant,
}

impl RebuildBudget {
    fn new(now: Instant) -> Self {
        Self { paid_off_at: now }
    }

    /// Count a failure at `now`.
    fn failed(&mut self, now: Instant) {
        self.paid_off_at = self.paid_off_at.max(now) + REBUILD_INTERVAL;
    }

    /// How long a rebuild must still wait at `now`.
    fn wait(&self, now: Instant) -> Duration {
        self.paid_off_at
            .saturating_duration_since(now)
            .saturating_sub(REBUILD_INTERVAL.saturating_mul(REBUILD_BURST))
    }

    /// Whether a failure at `now` would still be rebuilt at once.
    fn absorbs_failure(&self, now: Instant) -> bool {
        let mut after = *self;
        after.failed(now);
        after.wait(now).is_zero()
    }
}

/// Whether the listener asks the guest's `health-check` after a poll: when
/// an ask is due, after a poll that completed, and while the rebuild budget
/// would absorb a trap.
///
/// A failed poll has discarded the instance, and asking then would rebuild
/// it ahead of the next poll or, while a rebuild waits, record a failure the
/// guest's check never had. The ask is the host's own check, so it waits
/// rather than spend the budget down to where a trap makes a rebuild wait:
/// a check that traps now and then must not hold back the channel's other
/// calls. A due ask stays due, and runs once the budget recovers.
fn health_ask_due(
    poll_completed: bool,
    budget_absorbs_trap: bool,
    next_ask: Option<Instant>,
    now: Instant,
) -> bool {
    poll_completed && budget_absorbs_trap && next_ask.is_some_and(|due| now >= due)
}

/// Error for a call refused while the rebuild budget holds the rebuild back.
fn rebuild_delayed_error(wait: Duration) -> anyhow::Error {
    anyhow::Error::msg(format!(
        "plugin instance is unavailable: it keeps failing, and the host rebuilds it in {} ms",
        wait.as_millis()
    ))
}

fn deny_all_senders() -> SenderAuthorizer {
    Arc::new(|_| false)
}

impl Attributable for WasmChannel {
    fn role(&self) -> Role {
        Role::Channel(ChannelKind::Plugin)
    }
    fn alias(&self) -> &str {
        self.endpoint.alias()
    }
}

fn build_linker(imports: crate::component::OptionalImports) -> Result<Linker<PluginState>> {
    let mut linker = Linker::new(engine());
    crate::component::add_wasi(&mut linker)?;
    if imports.http {
        crate::component::add_wasi_http(&mut linker)?;
    }
    let mut options = crate::component::bindings::channel::LinkOptions::default();
    options.plugins_wit_v0(true);
    options.plugins_wit_v0_sockets(imports.sockets);
    options.plugins_wit_v0_websocket(imports.websocket);
    wt(
        ChannelPlugin::add_to_linker::<_, wasmtime::component::HasSelf<_>>(
            &mut linker,
            &options,
            |s| s,
        ),
        "failed to add channel plugin imports to linker",
    )?;
    Ok(linker)
}

/// Build the sandboxed store backing a channel plugin.
///
/// Channel outbound HTTP is GOVERNED, not withheld: the store composes the
/// `wasi:http` *surface* with a host-owned *reach* policy, exactly as
/// [`crate::wasm_tool`] wires the tool path.
///
/// - [`PluginStoreSpec::with_granted_http`] attaches the `wasi:http` surface
///   only when this scope was granted `HttpClient`; a channel without the grant
///   still receives no surface at all.
/// - [`PluginStoreSpec::with_egress_policy`] attaches the reach. `egress` is
///   `None` for deny-by-default — the surface links `wasi:http`, but
///   [`crate::wasi_http::PluginEgressHooks`] refuses every destination before a
///   packet leaves or a name is resolved. A `Some(service)` grants exactly the
///   destinations the operator's `[[plugins.entries]].egress_hosts` row lists,
///   resolved from canonical config at request time.
///
/// This is what closes the egress SSRF hole (issue 9395) for channels without
/// withholding the surface: the ungoverned `wasmtime_wasi_http::default_hooks()`
/// is never installed — [`PluginState`] hands `wasi:http` the policy hooks
/// instead — so the host owns reach even though the guest links the import
/// (issue 9582 threads `EgressHostService` through channel construction).
fn new_channel_store(
    scope: crate::instance::PluginInstanceScope,
    services: PluginHostServices,
    limits: crate::component::PluginLimits,
    inbound: InboundQueue,
    egress: Option<crate::egress::EgressHostService>,
    responses: crate::component::ResponseSignal,
) -> Store<PluginState> {
    crate::component::new_store(
        PluginStoreSpec::new(scope, services, limits)
            .with_granted_http()
            .with_egress_policy(egress)
            .with_response_signal(responses)
            .with_inbound(inbound),
    )
}

impl WasmChannel {
    /// Build one admitted channel component.
    ///
    /// Inbound sender policy starts deny-all. A production owner must install
    /// its live host policy with [`Self::with_sender_authorizer`] before calling
    /// [`Channel::listen`].
    pub async fn from_wasm(
        endpoint: PluginChannelEndpoint,
        component: &AdmittedComponent,
        services: &PluginHostServices,
        limits: crate::component::PluginLimits,
        egress: Option<crate::egress::EgressHostService>,
    ) -> Result<Self> {
        // Resolve and validate the operator config before any guest code is
        // loaded, so an invalid section rejects registration rather than
        // reaching a running instance. Config then stays host-owned and is
        // served live through point-of-use imports; the factory replays the
        // no-arg `configure()` against these same services when it rebuilds an
        // interrupted instance, so a rebuilt instance re-resolves config
        // rather than replaying a captured plaintext snapshot.
        services.resolve_config(endpoint.scope())?;
        let inbound = InboundQueue::default();
        let factory = ChannelInstanceFactory {
            component: Arc::new(load_component(component)?),
            services: services.clone(),
            egress,
            limits,
            responses: crate::component::ResponseSignal::default(),
        };
        let instance = factory.instantiate(&endpoint, inbound.clone()).await?;

        Ok(Self {
            endpoint,
            capabilities: instance.capabilities,
            state: Arc::new(Mutex::new(Some(instance.state))),
            factory,
            inbound,
            cached_self_handle: instance.self_handle,
            cached_self_addressed_mention: instance.self_addressed_mention,
            cached_multi_message_delay_ms: instance.multi_message_delay_ms,
            poll_healthy: AtomicBool::new(true),
            guest_health: std::sync::Mutex::new(GuestHealth::Unasked),
            rebuild_budget: Arc::new(std::sync::Mutex::new(RebuildBudget::new(Instant::now()))),
            sender_authorizer: deny_all_senders(),
            webhook_rx: std::sync::Mutex::new(None),
        })
    }

    /// Rebuild the warm instance after a call discarded it, from the
    /// host-owned component, scope, generation-scoped config snapshot, and
    /// limits, reattaching the queued inbound backlog. A message the discarded
    /// call had already dequeued through `inbound-poll` is not requeued:
    /// inbound delivery to the guest is at-most-once across a discard, and
    /// only the still-queued backlog survives reconstruction.
    ///
    /// While the rebuild budget holds the rebuild back, this fails at once
    /// without running guest code. A rebuild that fails counts against the
    /// budget like a failed call.
    /// This does not lock `state`, so the shared call boundary may invoke it
    /// while holding the slot lock.
    async fn reinstantiate(&self) -> Result<(Store<PluginState>, ChannelPlugin)> {
        let wait = self.rebuild_wait();
        if !wait.is_zero() {
            return Err(rebuild_delayed_error(wait));
        }
        let rebuilt = self.rebuild_instance().await;
        if rebuilt.is_err() {
            self.instance_failed();
        }
        rebuilt
    }

    /// Called only while holding the warm-slot lock.
    async fn prepare_instance(&self, state: &mut WarmPluginState<ChannelPlugin>) -> Result<()> {
        if state.is_none() {
            *state = Some(self.reinstantiate().await?);
        }
        Ok(())
    }

    async fn rebuild_instance(&self) -> Result<(Store<PluginState>, ChannelPlugin)> {
        let instance = self
            .factory
            .instantiate(&self.endpoint, self.inbound.clone())
            .await?;
        if instance.capabilities != self.capabilities
            || instance.self_handle != self.cached_self_handle
            || instance.self_addressed_mention != self.cached_self_addressed_mention
            || instance.multi_message_delay_ms != self.cached_multi_message_delay_ms
        {
            anyhow::bail!("channel plugin metadata changed while recreating a discarded instance");
        }
        Ok(instance.state)
    }

    fn rebuild_budget(&self) -> std::sync::MutexGuard<'_, RebuildBudget> {
        self.rebuild_budget
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// How long until the warm instance may be rebuilt; zero when it may be
    /// rebuilt now.
    fn rebuild_wait(&self) -> Duration {
        self.rebuild_budget().wait(Instant::now())
    }

    /// Count a failure against the rebuild budget: a call that failed inside
    /// Wasmtime or missed its deadline, and so discarded the instance, or a
    /// rebuild that failed.
    fn instance_failed(&self) {
        Self::record_instance_failure(&self.endpoint, &self.rebuild_budget);
    }

    fn record_instance_failure(
        endpoint: &PluginChannelEndpoint,
        rebuild_budget: &std::sync::Mutex<RebuildBudget>,
    ) {
        let now = Instant::now();
        let delay = {
            let mut budget = rebuild_budget
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            budget.failed(now);
            budget.wait(now)
        };
        if delay.is_zero() {
            return;
        }
        ::zeroclaw_log::record!(
            WARN,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                .with_attrs(::serde_json::json!({
                    "channel": endpoint.channel_type(),
                    "channel_alias": endpoint.alias(),
                    "retry_in_ms": u64::try_from(delay.as_millis()).unwrap_or(u64::MAX),
                    "error_key": "plugin_channel_rebuild_delayed",
                })),
            "Channel plugin instance keeps failing; waiting before rebuilding it"
        );
    }

    /// Whether the listener asks the guest's `health-check` export at all.
    fn asks_guest_health(&self) -> bool {
        self.capabilities
            .contains(ChannelCapabilities::HEALTH_CHECK)
    }

    fn guest_health(&self) -> GuestHealth {
        *self
            .guest_health
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Call the guest's `health-check` export on the warm instance.
    async fn call_guest_health_check(&self) -> Result<bool> {
        call_channel!(
            self,
            "channel.health-check failed",
            async move |store: &mut Store<PluginState>, bindings: &mut ChannelPlugin| {
                bindings
                    .zeroclaw_plugin_channel()
                    .call_health_check(store)
                    .await
            }
        )
    }

    /// Ask the guest for its health and record the answer for
    /// `listener_health`. Returns whether the call completed; a call that did
    /// not has discarded the instance.
    async fn ask_guest_health(&self) -> bool {
        let answer = self.call_guest_health_check().await;
        let now = Instant::now();
        if let Err(error) = &answer {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(::serde_json::json!({
                        "channel": self.endpoint.channel_type(),
                        "channel_alias": self.endpoint.alias(),
                        "error": bounded_webhook_detail(format!("{error:#}")),
                        "error_key": "plugin_channel_health_check_failed",
                    })),
                "Channel plugin health-check did not complete; replacing the instance and reporting the listener unhealthy"
            );
        }
        let completed = answer.is_ok();
        let mut recorded = self
            .guest_health
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        *recorded = match answer {
            Ok(healthy) => recorded.answered(healthy, now),
            Err(_) => GuestHealth::failed(now),
        };
        completed
    }

    /// Handle to this channel's inbound queue. A host-run listener clones it and
    /// calls [`InboundQueue::enqueue`] for each received message; the plugin
    /// drains them through its imported `inbound` interface.
    pub fn inbound(&self) -> InboundQueue {
        self.inbound.clone()
    }

    /// Install the live host sender policy used by every inbound bridge.
    /// Empty or omitted policy is never interpreted as allow-all.
    #[must_use]
    pub fn with_sender_authorizer(mut self, authorizer: SenderAuthorizer) -> Self {
        self.sender_authorizer = authorizer;
        self
    }

    /// Whether this component advertises host-fed webhook ingress.
    #[must_use]
    pub fn has_webhook_ingress(&self) -> bool {
        self.capabilities
            .contains(ChannelCapabilities::WEBHOOK_INGRESS)
    }

    /// Resolve the guest-declared route before the runtime publishes any sink.
    pub async fn webhook_path(&self) -> Result<Option<String>> {
        if !self.has_webhook_ingress() {
            return Ok(None);
        }
        call_channel!(
            self,
            "channel.webhook-path failed",
            async move |store: &mut Store<PluginState>, bindings: &mut ChannelPlugin| {
                bindings
                    .zeroclaw_plugin_channel()
                    .call_webhook_path(store)
                    .await
            }
        )
    }

    /// Attach the bounded gateway sink before this channel enters `listen`.
    pub fn set_webhook_receiver(&self, receiver: mpsc::Receiver<RawWebhook>) {
        *self
            .webhook_rx
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(receiver);
    }
}

/// Verify a channel component instantiates against this host's `channel-plugin`
/// world, then discard it. This is the install-time load-check: it runs the
/// same import/export type-check the daemon runs at startup — the point where a
/// plugin built against a drifted or wrong WIT ABI actually fails — but stops
/// **before** `configure()` and every other guest export. `configure()` reads
/// operator config that need not exist at install time, so running it would
/// turn "not configured yet" into a spurious load failure; the ABI mismatch we
/// want to catch surfaces at `instantiate_async` regardless.
///
/// The store is built exactly as production channel instantiation builds it
/// (via [`new_channel_store`]): `wasi:http` is linked for an
/// `HttpClient`-granted scope, so a channel importing it instantiates as it
/// would at startup, but with no egress authority every destination is denied,
/// so the load check itself never reaches the network.
pub async fn verify_channel_loads(
    component: &AdmittedComponent,
    scope: &crate::instance::PluginInstanceScope,
    services: &PluginHostServices,
    limits: crate::component::PluginLimits,
) -> Result<()> {
    scope.require_capability(crate::PluginCapability::Channel)?;
    let component = load_component(component)?;
    let mut store = new_channel_store(
        scope.clone(),
        services.clone(),
        limits,
        InboundQueue::default(),
        None,
        crate::component::ResponseSignal::default(),
    );
    let imports = crate::component::OptionalImports::for_store(store.data());
    let linker = build_linker(imports)?;
    crate::component::ensure_imports_coherent(&store, imports)?;
    call_store!(store, async |store: &mut Store<PluginState>| {
        wt_instantiate(
            ChannelPlugin::instantiate_async(store, &component, &linker).await,
            "failed to instantiate channel plugin",
        )
        .map(|_bindings| ())
    })
}

impl ChannelInstanceFactory {
    async fn instantiate(
        &self,
        endpoint: &PluginChannelEndpoint,
        inbound: InboundQueue,
    ) -> Result<ChannelInstance> {
        // Channel outbound HTTP is GOVERNED, not withheld: `new_channel_store`
        // composes the `wasi:http` surface (attached only for an
        // `HttpClient`-granted scope) with this factory's host-owned egress
        // reach. Threading `self.egress` here — the same authority for every
        // store this factory builds — keeps a rebuilt instance governed by the
        // same policy as the original; `None` denies every destination while
        // still linking the surface. `new_channel_store` carries the full
        // rationale (issues 9395/9582). Config and secrets continue to reach the
        // guest through the live host services threaded into the store here.
        let mut store = new_channel_store(
            endpoint.scope().clone(),
            self.services.clone(),
            self.limits,
            inbound,
            self.egress.clone(),
            self.responses.clone(),
        );
        let imports = crate::component::OptionalImports::for_store(store.data());
        let linker = build_linker(imports)?;
        crate::component::ensure_imports_coherent(&store, imports)?;
        let bindings = call_store!(store, async |store: &mut Store<PluginState>| {
            wt_instantiate(
                ChannelPlugin::instantiate_async(store, self.component.as_ref(), &linker).await,
                "failed to instantiate channel plugin",
            )
        })?;

        // Let the plugin initialize before static discovery. Config stays
        // host-owned and is served live through the point-of-use imports in
        // this channel-service frame, so the plugin resolves config and secrets
        // itself rather than receiving them as a `configure` argument.
        call_channel_store!(store, async |store: &mut Store<PluginState>| {
            wt(
                bindings
                    .zeroclaw_plugin_channel()
                    .call_configure(store)
                    .await,
                "channel.configure trapped",
            )?
            .map_err(anyhow::Error::msg)
        })?;

        let capabilities = call_store!(store, async |store: &mut Store<PluginState>| {
            wt(
                bindings
                    .zeroclaw_plugin_channel()
                    .call_get_channel_capabilities(store)
                    .await,
                "channel.get-channel-capabilities failed",
            )
        })?;

        let cached_self_handle = if capabilities.contains(ChannelCapabilities::SELF_HANDLE) {
            call_store!(store, async |store: &mut Store<PluginState>| {
                wt(
                    bindings
                        .zeroclaw_plugin_channel()
                        .call_self_handle(store)
                        .await,
                    "channel.self-handle failed",
                )
            })?
        } else {
            None
        };
        let cached_self_addressed_mention =
            if capabilities.contains(ChannelCapabilities::SELF_ADDRESSED_MENTION) {
                call_store!(store, async |store: &mut Store<PluginState>| {
                    wt(
                        bindings
                            .zeroclaw_plugin_channel()
                            .call_self_addressed_mention(store)
                            .await,
                        "channel.self-addressed-mention failed",
                    )
                })?
            } else {
                None
            };
        let cached_multi_message_delay_ms =
            if capabilities.contains(ChannelCapabilities::MULTI_MESSAGE_DELAY_MS) {
                call_store!(store, async |store: &mut Store<PluginState>| {
                    wt(
                        bindings
                            .zeroclaw_plugin_channel()
                            .call_multi_message_delay_ms(store)
                            .await,
                        "channel.multi-message-delay-ms failed",
                    )
                })?
            } else {
                800
            };

        Ok(ChannelInstance {
            state: (store, bindings),
            capabilities,
            self_handle: cached_self_handle,
            self_addressed_mention: cached_self_addressed_mention,
            multi_message_delay_ms: cached_multi_message_delay_ms,
        })
    }

    /// Run webhook authentication and parsing in a disposable configured
    /// instance. Cancelling this future drops only this store; it cannot poison
    /// the warm poll/send instance.
    async fn parse_webhook(
        &self,
        endpoint: &PluginChannelEndpoint,
        request: &WitWebhookRequest,
    ) -> Result<Result<WitWebhookResponse, WitWebhookRejection>> {
        let instance = self.instantiate(endpoint, InboundQueue::default()).await?;
        let (mut store, bindings) = instance.state;
        call_channel_store!(store, async |store: &mut Store<PluginState>| {
            wt(
                bindings
                    .zeroclaw_plugin_channel()
                    .call_parse_webhook(store, request)
                    .await,
                "channel.parse-webhook trapped",
            )
        })
    }
}

fn to_wit_media(a: &MediaAttachment) -> WitMediaAttachment {
    WitMediaAttachment {
        file_name: a.file_name.clone(),
        data: a.data.clone(),
        mime_type: a.mime_type.clone(),
    }
}

fn from_wit_media(a: WitMediaAttachment) -> MediaAttachment {
    MediaAttachment {
        file_name: a.file_name,
        data: a.data,
        mime_type: a.mime_type,
        // The plugin ABI carries bytes, not the host's text rendering, so a
        // plugin-supplied attachment is unreferenced by definition. Widening
        // the WIT record would be a breaking ABI change for no gain: a plugin
        // channel has no marker for the pipeline to join against.
        marker: None,
    }
}

// `inline_attachments` is not carried: the WIT send-message record has no
// such field, and adding one is an ABI change. A plugin receives the content
// as written and decides itself whether markers in it become media.
fn to_wit_send(msg: &SendMessage) -> WitSendMessage {
    WitSendMessage {
        content: msg.content.clone(),
        recipient: msg.recipient.clone(),
        subject: msg.subject.clone(),
        thread_ts: msg.thread_ts.clone(),
        attachments: msg.attachments.iter().map(to_wit_media).collect(),
        in_reply_to: msg.in_reply_to.clone(),
    }
}

fn from_wit_inbound(msg: WitInboundMessage, endpoint: &PluginChannelEndpoint) -> ChannelMessage {
    ChannelMessage {
        id: msg.id,
        sender: msg.sender,
        reply_target: msg.reply_target,
        content: msg.content,
        // Routing identity is issued by the host. Guest-supplied channel and
        // alias fields cannot select a different owner or session namespace.
        channel: endpoint.channel_type().to_string(),
        channel_alias: Some(endpoint.alias().to_string()),
        timestamp: msg.timestamp,
        thread_ts: msg.thread_ts,
        interruption_scope_id: msg.interruption_scope_id,
        attachments: msg.attachments.into_iter().map(from_wit_media).collect(),
        subject: msg.subject,
        ..Default::default()
    }
}

fn sender_is_authorized(
    authorizer: &SenderAuthorizer,
    endpoint: &PluginChannelEndpoint,
    message: &ChannelMessage,
    ingress: &str,
) -> bool {
    if authorizer(&message.sender) {
        return true;
    }

    ::zeroclaw_log::record!(
        WARN,
        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
            .with_outcome(::zeroclaw_log::EventOutcome::Failure)
            .with_attrs(::serde_json::json!({
                "plugin": endpoint.instance_id().package(),
                "channel_alias": endpoint.alias(),
                "ingress": ingress,
                // The ID the operator has to admit. Guest-supplied, so it is
                // bounded like the webhook diagnostics.
                "sender": bounded_webhook_detail(&message.sender),
                "error_key": "plugin_channel_sender_denied",
            })),
        "Ignoring channel-plugin inbound from an unauthorized sender"
    );
    false
}

struct OwnedWebhookReservation {
    idempotency: WebhookIdempotency,
    token: Option<WebhookReservationToken>,
}

impl OwnedWebhookReservation {
    fn new(idempotency: WebhookIdempotency, token: WebhookReservationToken) -> Self {
        Self {
            idempotency,
            token: Some(token),
        }
    }

    fn commit(mut self) -> bool {
        let Some(token) = self.token.take() else {
            return false;
        };
        self.idempotency.commit(&token)
    }
}

impl Drop for OwnedWebhookReservation {
    fn drop(&mut self) {
        if let Some(token) = self.token.take() {
            let _ = self.idempotency.rollback(&token);
        }
    }
}

enum DeliveryReservation {
    Untracked,
    Owner(OwnedWebhookReservation),
    Duplicate,
}

const WEBHOOK_DIAGNOSTIC_MAX_CHARS: usize = 2_048;

fn bounded_webhook_detail(detail: impl AsRef<str>) -> String {
    let detail = detail.as_ref();
    if detail.chars().count() <= WEBHOOK_DIAGNOSTIC_MAX_CHARS {
        return detail.to_string();
    }
    let mut bounded: String = detail
        .chars()
        .take(WEBHOOK_DIAGNOSTIC_MAX_CHARS.saturating_sub(1))
        .collect();
    bounded.push('…');
    bounded
}

fn log_webhook_rejection(endpoint: &PluginChannelEndpoint, rejection: &WebhookReject) {
    let (error_key, detail) = match rejection {
        WebhookReject::Unauthorized(detail) => {
            ("plugin_webhook_unauthorized", Some(detail.as_str()))
        }
        WebhookReject::BadRequest(detail) => ("plugin_webhook_invalid", Some(detail.as_str())),
        WebhookReject::Unavailable(detail) => ("plugin_webhook_unavailable", Some(detail.as_str())),
        WebhookReject::InvalidResponse => ("plugin_webhook_invalid_response", None),
        WebhookReject::Timeout => ("plugin_webhook_timeout", None),
    };
    ::zeroclaw_log::record!(
        WARN,
        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
            .with_outcome(::zeroclaw_log::EventOutcome::Failure)
            .with_attrs(::serde_json::json!({
                "plugin": endpoint.instance_id().package(),
                "channel_alias": endpoint.alias(),
                "error": detail,
                "error_key": error_key,
            })),
        "Channel-plugin webhook request rejected"
    );
}

async fn reserve_webhook_delivery(
    idempotency: Option<&WebhookIdempotency>,
    message_id: &str,
    cancellation: &zeroclaw_api::webhook::WebhookCancellation,
) -> Result<DeliveryReservation, WebhookReject> {
    let Some(idempotency) = idempotency else {
        return Ok(DeliveryReservation::Untracked);
    };
    if message_id.is_empty() {
        return Ok(DeliveryReservation::Untracked);
    }

    loop {
        match idempotency.begin(message_id) {
            WebhookReservation::Owner(token) => {
                return Ok(DeliveryReservation::Owner(OwnedWebhookReservation::new(
                    idempotency.clone(),
                    token,
                )));
            }
            WebhookReservation::Committed => return Ok(DeliveryReservation::Duplicate),
            WebhookReservation::Unavailable => {
                return Err(WebhookReject::Unavailable(
                    "plugin webhook idempotency store is saturated".to_string(),
                ));
            }
            WebhookReservation::InFlight(mut waiter) => {
                let status = tokio::select! {
                    biased;
                    () = cancellation.cancelled() => return Err(WebhookReject::Timeout),
                    status = waiter.wait() => status,
                };
                match status {
                    WebhookReservationStatus::Committed => {
                        return Ok(DeliveryReservation::Duplicate);
                    }
                    WebhookReservationStatus::RolledBack => continue,
                    WebhookReservationStatus::InFlight => {
                        return Err(WebhookReject::Unavailable(
                            "plugin webhook idempotency waiter remained in flight".to_string(),
                        ));
                    }
                }
            }
        }
    }
}

async fn deliver_webhook_messages(
    messages: Vec<WitInboundMessage>,
    tx: &mpsc::Sender<ChannelMessage>,
    authorizer: &SenderAuthorizer,
    endpoint: &PluginChannelEndpoint,
    cancellation: &zeroclaw_api::webhook::WebhookCancellation,
    idempotency: Option<&WebhookIdempotency>,
) -> Result<(), WebhookReject> {
    for message in messages {
        let message = from_wit_inbound(message, endpoint);
        if !sender_is_authorized(authorizer, endpoint, &message, "webhook") {
            continue;
        }

        let reservation =
            reserve_webhook_delivery(idempotency, message.id.trim(), cancellation).await?;
        if matches!(reservation, DeliveryReservation::Duplicate) {
            ::zeroclaw_log::record!(
                INFO,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_attrs(::serde_json::json!({
                        "plugin": endpoint.instance_id().package(),
                        "channel_alias": endpoint.alias(),
                        "error_key": "plugin_webhook_duplicate",
                    })),
                "Duplicate plugin webhook message ignored"
            );
            continue;
        }

        let sent = tokio::select! {
            biased;
            () = cancellation.cancelled() => return Err(WebhookReject::Timeout),
            result = tx.send(message) => result,
        };
        sent.map_err(|_| {
            WebhookReject::Unavailable("channel inbound receiver closed".to_string())
        })?;

        if let DeliveryReservation::Owner(owner) = reservation
            && !owner.commit()
        {
            ::zeroclaw_log::record!(
                ERROR,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(::serde_json::json!({
                        "plugin": endpoint.instance_id().package(),
                        "channel_alias": endpoint.alias(),
                        "error_key": "plugin_webhook_reservation_lost",
                    })),
                "Plugin webhook delivery completed after its idempotency ownership was lost"
            );
        }
    }

    Ok(())
}

fn to_wit_approval_request(req: &ChannelApprovalRequest) -> WitApprovalRequest {
    WitApprovalRequest {
        tool_name: req.tool_name.clone(),
        arguments_summary: req.arguments_summary.clone(),
        raw_arguments: req.raw_arguments.as_ref().map(|v| v.to_string()),
        position: req.position.map(|p| WitApprovalPosition {
            index: p.index,
            total: p.total,
        }),
    }
}

fn from_wit_approval_response(r: WitApprovalResponse) -> ChannelApprovalResponse {
    match r {
        WitApprovalResponse::Approve => ChannelApprovalResponse::Approve,
        WitApprovalResponse::Deny => ChannelApprovalResponse::Deny,
        WitApprovalResponse::AlwaysApprove => ChannelApprovalResponse::AlwaysApprove,
        WitApprovalResponse::DenyWithEdit(s) => {
            ChannelApprovalResponse::DenyWithEdit { replacement: s }
        }
    }
}

#[async_trait]
impl Channel for WasmChannel {
    fn name(&self) -> &str {
        self.endpoint.channel_type()
    }

    async fn send(&self, message: &SendMessage) -> Result<()> {
        let wit_msg = to_wit_send(message);
        call_channel!(
            self,
            "channel.send trapped",
            async move |store: &mut Store<PluginState>, bindings: &mut ChannelPlugin| {
                bindings
                    .zeroclaw_plugin_channel()
                    .call_send(store, &wit_msg)
                    .await
            }
        )?
        .map_err(anyhow::Error::msg)
    }

    async fn listen(&self, tx: tokio::sync::mpsc::Sender<ChannelMessage>) -> Result<()> {
        let webhook_receiver = self
            .webhook_rx
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();

        // Keep both bridges inside Channel::listen. The orchestrator owns
        // cancellation and restart supervision; detached tasks would outlive
        // the channel generation that published their route.
        let poll_loop = async {
            const INITIAL_BACKOFF: Duration = Duration::from_millis(50);
            const MAX_BACKOFF: Duration = Duration::from_millis(500);
            // A poll made ahead of the pause because a request was answered
            // may come a moment before the guest can collect that answer, so
            // it is repeated once, this much later. The repeat is a second
            // look, with no promise that the answer can be collected by then.
            const EARLY_RETRY: Duration = Duration::from_millis(5);
            // The most polls one pause is cut short for: four answered
            // requests, each looked at twice. A message with a file takes
            // three requests to receive, and a guest whose requests keep
            // being answered cannot turn the signal into a busy loop. Every
            // poll doubles the pause, so such a guest is polled no more often
            // than the plugin contract's "~50 ms" allows.
            const MAX_EARLY_POLLS: u8 = 8;
            let mut backoff = INITIAL_BACKOFF;
            // Polls made ahead of the pause since the last message or the
            // last full pause.
            let mut early: u8 = 0;
            // The last poll was asked for by the signal and found nothing,
            // so the next one is its repeat.
            let mut repeat_due = false;
            // The first ask follows the first poll that completes, so a plugin
            // that connects lazily has had one poll to start; later asks wait
            // a full interval, longer while asks keep failing. Asking on this
            // task keeps it between polls, so it never overlaps `poll-message`
            // and a busy poll loop cannot skip it.
            let mut next_health_ask = self.asks_guest_health().then(Instant::now);
            let mut health_ask_interval = GUEST_HEALTH_INTERVAL;
            loop {
                let polled: Result<Option<WitInboundMessage>> = call_channel!(
                    self,
                    "channel.poll-message trapped",
                    async move |store: &mut Store<PluginState>, bindings: &mut ChannelPlugin| {
                        bindings
                            .zeroclaw_plugin_channel()
                            .call_poll_message(store)
                            .await
                    }
                );
                let now = Instant::now();
                let budget_absorbs_trap = self.rebuild_budget().absorbs_failure(now);
                if health_ask_due(polled.is_ok(), budget_absorbs_trap, next_health_ask, now) {
                    let completed = self.ask_guest_health().await;
                    health_ask_interval =
                        next_guest_health_interval(health_ask_interval, completed);
                    next_health_ask = Some(Instant::now() + health_ask_interval);
                }
                let mut pause = backoff;
                let polled_ok = polled.is_ok();
                match polled {
                    Ok(Some(wit_msg)) => {
                        mark_poll_healthy(&self.poll_healthy, true);
                        backoff = INITIAL_BACKOFF;
                        early = 0;
                        repeat_due = false;
                        let message = from_wit_inbound(wit_msg, &self.endpoint);
                        if !sender_is_authorized(
                            &self.sender_authorizer,
                            &self.endpoint,
                            &message,
                            "poll",
                        ) {
                            continue;
                        }
                        if tx.send(message).await.is_err() {
                            return Ok(());
                        }
                        continue;
                    }
                    Ok(None) => mark_poll_healthy(&self.poll_healthy, true),
                    Err(error) => {
                        mark_poll_healthy(&self.poll_healthy, false);
                        // The failed poll left no instance, and polling again
                        // before it may be rebuilt would only fail again.
                        pause = pause.max(self.rebuild_wait());
                        ::zeroclaw_log::record!(
                            WARN,
                            ::zeroclaw_log::Event::new(
                                module_path!(),
                                ::zeroclaw_log::Action::Inbound
                            )
                            .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                            .with_attrs(::serde_json::json!({
                                "channel": self.endpoint.channel_type(),
                                "channel_alias": self.endpoint.alias(),
                                "error": bounded_webhook_detail(format!("{error:#}")),
                                "retry_in_ms": u64::try_from(pause.as_millis()).unwrap_or(u64::MAX),
                            })),
                            "Channel plugin poll-message failed; backing off"
                        );
                    }
                }

                // A guest may leave a receive request open between polls. When
                // it is answered there is something to collect now, so the
                // pause ends early. After a failed poll the pause stands: it
                // is how long the instance needs before it can be rebuilt.
                let repeating = polled_ok && repeat_due;
                let wait = if repeating {
                    pause.min(EARLY_RETRY)
                } else {
                    pause
                };
                let answers_cut_the_pause = polled_ok && !repeat_due && early < MAX_EARLY_POLLS;
                tokio::select! {
                    () = tx.closed() => return Ok(()),
                    () = tokio::time::sleep(wait) => {
                        if repeating {
                            early += 1;
                        } else {
                            // A full pause passed, so the count starts over.
                            early = 0;
                        }
                        repeat_due = false;
                    }
                    () = self.factory.responses.raised(), if answers_cut_the_pause => {
                        early += 1;
                        repeat_due = true;
                    }
                }
                backoff = (backoff * 2).min(MAX_BACKOFF);
            }
        };
        tokio::pin!(poll_loop);

        let Some(mut webhook_receiver) = webhook_receiver else {
            return poll_loop.await;
        };
        let webhook_factory = self.factory.clone();
        let webhook_endpoint = self.endpoint.clone();
        let webhook_authorizer = Arc::clone(&self.sender_authorizer);
        let webhook_tx = tx.clone();
        let webhook_loop = async move {
            while let Some(RawWebhook {
                method,
                query,
                headers,
                body,
                cancellation,
                idempotency,
                reply,
            }) = webhook_receiver.recv().await
            {
                let request = WitWebhookRequest {
                    method,
                    query,
                    headers,
                    body,
                };
                let parsed = tokio::select! {
                    biased;
                    () = cancellation.cancelled() => None,
                    result = webhook_factory.parse_webhook(&webhook_endpoint, &request) => {
                        Some(result)
                    }
                };
                let outcome = match parsed {
                    Some(Ok(Ok(WitWebhookResponse::Messages(messages)))) => {
                        deliver_webhook_messages(
                            messages,
                            &webhook_tx,
                            &webhook_authorizer,
                            &webhook_endpoint,
                            &cancellation,
                            idempotency.as_ref(),
                        )
                        .await
                        .map(|()| WebhookOutcome::Ack)
                    }
                    Some(Ok(Ok(WitWebhookResponse::Reply(body)))) => {
                        if body.len() > MAX_WEBHOOK_RESPONSE_BODY_BYTES {
                            Err(WebhookReject::InvalidResponse)
                        } else {
                            Ok(WebhookOutcome::Body(body))
                        }
                    }
                    Some(Ok(Err(WitWebhookRejection::Unauthorized(detail)))) => {
                        Err(WebhookReject::Unauthorized(bounded_webhook_detail(detail)))
                    }
                    Some(Ok(Err(WitWebhookRejection::BadRequest(detail)))) => {
                        Err(WebhookReject::BadRequest(bounded_webhook_detail(detail)))
                    }
                    Some(Err(error)) => Err(WebhookReject::Unavailable(bounded_webhook_detail(
                        format!("{error:#}"),
                    ))),
                    None => Err(WebhookReject::Timeout),
                };
                if let Err(rejection) = &outcome {
                    log_webhook_rejection(&webhook_endpoint, rejection);
                }
                let _ = reply.send(outcome);
            }
        };
        tokio::pin!(webhook_loop);

        tokio::select! {
            result = &mut poll_loop => result,
            () = &mut webhook_loop => poll_loop.await,
        }
    }

    async fn health_check(&self) -> bool {
        if !poll_health_ok(&self.poll_healthy) {
            return false;
        }
        if !self.asks_guest_health() {
            return true;
        }
        self.call_guest_health_check().await.unwrap_or(false)
    }

    /// Read what the listener last recorded, without calling the guest: the
    /// poll bridge's latest outcome, and for a component that advertises
    /// `HEALTH_CHECK`, the guest's latest `health-check` answer. The
    /// listener asks for that answer every `GUEST_HEALTH_INTERVAL` (less often
    /// while asks fail, which already reads as unhealthy); an answer older
    /// than `guest_health_stale_after` means the listener has stalled, and
    /// reads as unhealthy.
    fn listener_health(&self) -> Option<ListenerHealth> {
        listener_verdict(
            poll_health_ok(&self.poll_healthy),
            self.asks_guest_health().then(|| self.guest_health()),
            Instant::now(),
            guest_health_stale_after(self.factory.limits.call_timeout),
        )
    }

    fn self_handle(&self) -> Option<String> {
        self.cached_self_handle.clone()
    }

    fn self_addressed_mention(&self) -> Option<String> {
        self.cached_self_addressed_mention.clone()
    }

    fn drop_self_messages(&self, msg: &ChannelMessage) -> bool {
        let Some(handle) = self.self_handle() else {
            return false;
        };
        let handle_norm = handle.trim_start_matches('@').to_ascii_lowercase();
        let sender_norm = msg.sender.trim_start_matches('@').to_ascii_lowercase();
        !handle_norm.is_empty() && handle_norm == sender_norm
    }

    async fn start_typing(&self, recipient: &str) -> Result<()> {
        if !self
            .capabilities
            .contains(ChannelCapabilities::START_TYPING)
        {
            return Ok(());
        }
        // Waiting for the slot (including any necessary rebuild) remains
        // cancellable. Once admitted, finish the bounded guest export even if
        // the scoped typing controller drops its refresh future. The owned
        // lock stays with the task, so an advertised stop-typing export
        // cannot overtake this call.
        let mut guard = Arc::clone(&self.state).lock_owned().await;
        self.prepare_instance(&mut guard).await?;
        let endpoint = self.endpoint.clone();
        let rebuild_budget = Arc::clone(&self.rebuild_budget);
        let recipient = recipient.to_string();
        zeroclaw_spawn::spawn!(level = DEBUG, async move {
            call_channel!(
                @admitted guard,
                || Self::record_instance_failure(&endpoint, &rebuild_budget),
                true,
                "channel.start-typing trapped",
                async move |store: &mut Store<PluginState>, bindings: &mut ChannelPlugin| {
                    bindings
                        .zeroclaw_plugin_channel()
                        .call_start_typing(store, &recipient)
                        .await
                }
            )?
            .map_err(anyhow::Error::msg)
        })
        .await?
    }

    async fn stop_typing(&self, recipient: &str) -> Result<()> {
        if !self.capabilities.contains(ChannelCapabilities::STOP_TYPING) {
            return Ok(());
        }
        let recipient = recipient.to_string();
        call_channel!(
            self,
            "channel.stop-typing trapped",
            async move |store: &mut Store<PluginState>, bindings: &mut ChannelPlugin| {
                bindings
                    .zeroclaw_plugin_channel()
                    .call_stop_typing(store, &recipient)
                    .await
            }
        )?
        .map_err(anyhow::Error::msg)
    }

    fn supports_draft_updates(&self) -> bool {
        self.capabilities
            .contains(ChannelCapabilities::SUPPORTS_DRAFT_UPDATES)
    }

    async fn send_draft(&self, message: &SendMessage) -> Result<Option<String>> {
        if !self.capabilities.contains(ChannelCapabilities::SEND_DRAFT) {
            return Ok(None);
        }
        let wit_msg = to_wit_send(message);
        call_channel!(
            self,
            "channel.send-draft trapped",
            async move |store: &mut Store<PluginState>, bindings: &mut ChannelPlugin| {
                bindings
                    .zeroclaw_plugin_channel()
                    .call_send_draft(store, &wit_msg)
                    .await
            }
        )?
        .map_err(anyhow::Error::msg)
    }

    async fn update_draft(&self, recipient: &str, message_id: &str, text: &str) -> Result<()> {
        if !self
            .capabilities
            .contains(ChannelCapabilities::UPDATE_DRAFT)
        {
            return Ok(());
        }
        let (recipient, message_id, text) = (
            recipient.to_string(),
            message_id.to_string(),
            text.to_string(),
        );
        call_channel!(
            self,
            "channel.update-draft trapped",
            async move |store: &mut Store<PluginState>, bindings: &mut ChannelPlugin| {
                bindings
                    .zeroclaw_plugin_channel()
                    .call_update_draft(store, &recipient, &message_id, &text)
                    .await
            }
        )?
        .map_err(anyhow::Error::msg)
    }

    async fn update_draft_progress(
        &self,
        recipient: &str,
        message_id: &str,
        text: &str,
    ) -> Result<()> {
        if !self
            .capabilities
            .contains(ChannelCapabilities::UPDATE_DRAFT_PROGRESS)
        {
            return Ok(());
        }
        let (recipient, message_id, text) = (
            recipient.to_string(),
            message_id.to_string(),
            text.to_string(),
        );
        call_channel!(
            self,
            "channel.update-draft-progress trapped",
            async move |store: &mut Store<PluginState>, bindings: &mut ChannelPlugin| {
                bindings
                    .zeroclaw_plugin_channel()
                    .call_update_draft_progress(store, &recipient, &message_id, &text)
                    .await
            }
        )?
        .map_err(anyhow::Error::msg)
    }

    async fn finalize_draft(
        &self,
        recipient: &str,
        message_id: &str,
        text: &str,
        _suppress_voice: bool,
    ) -> Result<()> {
        if !self
            .capabilities
            .contains(ChannelCapabilities::FINALIZE_DRAFT)
        {
            return Ok(());
        }
        let (recipient, message_id, text) = (
            recipient.to_string(),
            message_id.to_string(),
            text.to_string(),
        );
        call_channel!(
            self,
            "channel.finalize-draft trapped",
            async move |store: &mut Store<PluginState>, bindings: &mut ChannelPlugin| {
                bindings
                    .zeroclaw_plugin_channel()
                    .call_finalize_draft(store, &recipient, &message_id, &text)
                    .await
            }
        )?
        .map_err(anyhow::Error::msg)
    }

    async fn cancel_draft(&self, recipient: &str, message_id: &str) -> Result<()> {
        if !self
            .capabilities
            .contains(ChannelCapabilities::CANCEL_DRAFT)
        {
            return Ok(());
        }
        let (recipient, message_id) = (recipient.to_string(), message_id.to_string());
        call_channel!(
            self,
            "channel.cancel-draft trapped",
            async move |store: &mut Store<PluginState>, bindings: &mut ChannelPlugin| {
                bindings
                    .zeroclaw_plugin_channel()
                    .call_cancel_draft(store, &recipient, &message_id)
                    .await
            }
        )?
        .map_err(anyhow::Error::msg)
    }

    fn supports_multi_message_streaming(&self) -> bool {
        // WASM plugins only advertise a rendering capability; the ABI has no
        // confirmed-delivery coordinate to reconcile against a sanitized final
        // response. Keep the generic finalizer on the canonical-response path
        // until that contract exists rather than treating attempted updates as
        // confirmed paragraphs.
        false
    }

    fn multi_message_delay_ms(&self) -> u64 {
        self.cached_multi_message_delay_ms
    }

    async fn add_reaction(&self, channel_id: &str, message_id: &str, emoji: &str) -> Result<()> {
        if !self
            .capabilities
            .contains(ChannelCapabilities::ADD_REACTION)
        {
            return Ok(());
        }
        let (channel_id, message_id, emoji) = (
            channel_id.to_string(),
            message_id.to_string(),
            emoji.to_string(),
        );
        call_channel!(
            self,
            "channel.add-reaction trapped",
            async move |store: &mut Store<PluginState>, bindings: &mut ChannelPlugin| {
                bindings
                    .zeroclaw_plugin_channel()
                    .call_add_reaction(store, &channel_id, &message_id, &emoji)
                    .await
            }
        )?
        .map_err(anyhow::Error::msg)
    }

    async fn remove_reaction(&self, channel_id: &str, message_id: &str, emoji: &str) -> Result<()> {
        if !self
            .capabilities
            .contains(ChannelCapabilities::REMOVE_REACTION)
        {
            return Ok(());
        }
        let (channel_id, message_id, emoji) = (
            channel_id.to_string(),
            message_id.to_string(),
            emoji.to_string(),
        );
        call_channel!(
            self,
            "channel.remove-reaction trapped",
            async move |store: &mut Store<PluginState>, bindings: &mut ChannelPlugin| {
                bindings
                    .zeroclaw_plugin_channel()
                    .call_remove_reaction(store, &channel_id, &message_id, &emoji)
                    .await
            }
        )?
        .map_err(anyhow::Error::msg)
    }

    async fn pin_message(&self, channel_id: &str, message_id: &str) -> Result<()> {
        if !self.capabilities.contains(ChannelCapabilities::PIN_MESSAGE) {
            return Ok(());
        }
        let (channel_id, message_id) = (channel_id.to_string(), message_id.to_string());
        call_channel!(
            self,
            "channel.pin-message trapped",
            async move |store: &mut Store<PluginState>, bindings: &mut ChannelPlugin| {
                bindings
                    .zeroclaw_plugin_channel()
                    .call_pin_message(store, &channel_id, &message_id)
                    .await
            }
        )?
        .map_err(anyhow::Error::msg)
    }

    async fn unpin_message(&self, channel_id: &str, message_id: &str) -> Result<()> {
        if !self
            .capabilities
            .contains(ChannelCapabilities::UNPIN_MESSAGE)
        {
            return Ok(());
        }
        let (channel_id, message_id) = (channel_id.to_string(), message_id.to_string());
        call_channel!(
            self,
            "channel.unpin-message trapped",
            async move |store: &mut Store<PluginState>, bindings: &mut ChannelPlugin| {
                bindings
                    .zeroclaw_plugin_channel()
                    .call_unpin_message(store, &channel_id, &message_id)
                    .await
            }
        )?
        .map_err(anyhow::Error::msg)
    }

    async fn redact_message(
        &self,
        channel_id: &str,
        message_id: &str,
        reason: Option<String>,
    ) -> Result<()> {
        if !self
            .capabilities
            .contains(ChannelCapabilities::REDACT_MESSAGE)
        {
            return Ok(());
        }
        let (channel_id, message_id) = (channel_id.to_string(), message_id.to_string());
        call_channel!(
            self,
            "channel.redact-message trapped",
            async move |store: &mut Store<PluginState>, bindings: &mut ChannelPlugin| {
                bindings
                    .zeroclaw_plugin_channel()
                    .call_redact_message(store, &channel_id, &message_id, reason.as_deref())
                    .await
            }
        )?
        .map_err(anyhow::Error::msg)
    }

    async fn request_approval(
        &self,
        recipient: &str,
        request: &ChannelApprovalRequest,
    ) -> Result<Option<ChannelApprovalResponse>> {
        if !self
            .capabilities
            .contains(ChannelCapabilities::REQUEST_APPROVAL)
        {
            return Ok(None);
        }
        let recipient = recipient.to_string();
        let wit_req = to_wit_approval_request(request);
        let response = call_channel!(
            self,
            waits_on_person,
            "channel.request-approval trapped",
            async move |store: &mut Store<PluginState>, bindings: &mut ChannelPlugin| {
                bindings
                    .zeroclaw_plugin_channel()
                    .call_request_approval(store, &recipient, &wit_req)
                    .await
            }
        )?
        .map_err(anyhow::Error::msg)?;
        Ok(response.map(from_wit_approval_response))
    }

    async fn request_choice(
        &self,
        question: &str,
        choices: &[String],
        timeout: Duration,
    ) -> Result<Option<String>> {
        if !self
            .capabilities
            .contains(ChannelCapabilities::REQUEST_CHOICE)
        {
            return Ok(None);
        }
        let question = question.to_string();
        let choices = choices.to_vec();
        let timeout_secs = timeout.as_secs();
        call_channel!(
            self,
            waits_on_person,
            "channel.request-choice trapped",
            async move |store: &mut Store<PluginState>, bindings: &mut ChannelPlugin| {
                bindings
                    .zeroclaw_plugin_channel()
                    .call_request_choice(store, &question, &choices, timeout_secs)
                    .await
            }
        )?
        .map_err(anyhow::Error::msg)
    }

    fn supports_free_form_ask(&self) -> bool {
        self.capabilities
            .contains(ChannelCapabilities::SUPPORTS_FREE_FORM_ASK)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::PluginCapability;
    use crate::config::PluginConfigResolver;

    #[test]
    fn media_round_trip() {
        let ma = MediaAttachment {
            file_name: "photo.jpg".into(),
            data: vec![0xFF, 0xD8, 0xFF],
            mime_type: Some("image/jpeg".into()),
            marker: None,
        };
        let back = from_wit_media(to_wit_media(&ma));
        assert_eq!(back.file_name, "photo.jpg");
        assert_eq!(back.data, vec![0xFF_u8, 0xD8, 0xFF]);
        assert_eq!(back.mime_type.as_deref(), Some("image/jpeg"));
    }

    #[test]
    fn capabilities_bitfield() {
        let caps = ChannelCapabilities::HEALTH_CHECK | ChannelCapabilities::SEND_DRAFT;
        assert!(caps.contains(ChannelCapabilities::HEALTH_CHECK));
        assert!(!caps.contains(ChannelCapabilities::PIN_MESSAGE));
    }

    #[test]
    fn webhook_diagnostics_are_utf8_safe_and_bounded() {
        let detail = "λ".repeat(WEBHOOK_DIAGNOSTIC_MAX_CHARS + 50);
        let bounded = bounded_webhook_detail(detail);

        assert_eq!(bounded.chars().count(), WEBHOOK_DIAGNOSTIC_MAX_CHARS);
        assert!(bounded.ends_with('…'));
    }

    #[test]
    fn sender_denial_record_names_the_bounded_sender() {
        let _writer_guard = zeroclaw_log::__private_test_writer_lock();
        let _hook_guard = zeroclaw_log::__private_test_hook_lock();
        zeroclaw_log::try_install_capture_subscriber();
        let mut rx = zeroclaw_log::subscribe_or_install();
        while rx.try_recv().is_ok() {}

        let scope = crate::instance::test_scope(PluginCapability::Channel, "denial-record", []);
        let endpoint = PluginChannelEndpoint::new(scope, "plugin").unwrap();
        let oversized = "λ".repeat(WEBHOOK_DIAGNOSTIC_MAX_CHARS + 50);
        for (ingress, sender) in [("poll", "1234567890"), ("webhook", oversized.as_str())] {
            let message = ChannelMessage {
                sender: sender.to_string(),
                ..Default::default()
            };
            assert!(!sender_is_authorized(
                &deny_all_senders(),
                &endpoint,
                &message,
                ingress
            ));
        }

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        let mut senders = std::collections::HashMap::new();
        while senders.len() < 2 {
            while let Ok(event) = rx.try_recv() {
                let attributes = &event["attributes"];
                if attributes["error_key"] == "plugin_channel_sender_denied"
                    && attributes["channel_alias"] == "denial-record"
                {
                    senders.insert(
                        attributes["ingress"].as_str().unwrap().to_string(),
                        attributes["sender"].clone(),
                    );
                }
            }
            assert!(
                std::time::Instant::now() < deadline,
                "each denial should emit a plugin_channel_sender_denied record; got {senders:?}"
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        }

        assert_eq!(senders["poll"], "1234567890");
        let bounded = senders["webhook"]
            .as_str()
            .expect("the denial record names the sender");
        assert_eq!(bounded.chars().count(), WEBHOOK_DIAGNOSTIC_MAX_CHARS);
        assert!(bounded.ends_with('…'));
    }

    #[test]
    fn direct_channel_construction_has_no_implicit_webhook_sender_grant() {
        assert!(!deny_all_senders()("any-sender"));
    }

    #[test]
    fn poll_trap_marks_channel_unhealthy() {
        let flag = AtomicBool::new(true);
        assert!(poll_health_ok(&flag), "starts healthy");

        // A trapping poll clears the flag; a broken plugin can no longer look
        // like a quiet, idle one.
        mark_poll_healthy(&flag, false);
        assert!(!poll_health_ok(&flag), "trap surfaces as unhealthy");

        // A subsequent successful poll clears the condition.
        mark_poll_healthy(&flag, true);
        assert!(poll_health_ok(&flag), "recovers after a clean poll");
    }

    const STALE: Duration = Duration::from_secs(90);

    #[test]
    fn guest_health_is_pending_until_the_guest_answers() {
        let now = Instant::now();
        assert_eq!(
            GuestHealth::Unasked.observe(now, STALE),
            ListenerHealth::Pending
        );
        assert_eq!(
            GuestHealth::Unasked.observe(now + STALE * 10, STALE),
            ListenerHealth::Pending,
            "no answer is no evidence either way, however long it takes"
        );
    }

    #[test]
    fn a_healthy_answer_holds_until_it_goes_stale() {
        let asked = Instant::now();
        let health = GuestHealth::Unasked.answered(true, asked);

        assert_eq!(health.observe(asked, STALE), ListenerHealth::Healthy);
        assert_eq!(
            health.observe(asked + STALE - Duration::from_secs(1), STALE),
            ListenerHealth::Healthy
        );
        assert_eq!(
            health.observe(asked + STALE, STALE),
            ListenerHealth::Unhealthy,
            "an answer nobody has refreshed stops vouching for the channel"
        );
    }

    #[test]
    fn a_first_false_answer_waits_for_the_next_one() {
        let first = Instant::now();
        let connecting = GuestHealth::Unasked.answered(false, first);
        assert_eq!(connecting, GuestHealth::Unconfirmed(first));
        assert_eq!(
            connecting.observe(first, STALE),
            ListenerHealth::Pending,
            "a plugin still connecting has not failed yet"
        );
        assert_eq!(
            connecting.observe(first + STALE, STALE),
            ListenerHealth::Unhealthy,
            "the grace ends when no second answer arrives"
        );

        let second = first + GUEST_HEALTH_INTERVAL;
        assert_eq!(
            connecting.answered(false, second).observe(second, STALE),
            ListenerHealth::Unhealthy,
            "a second false answer is a verdict"
        );
        assert_eq!(
            connecting.answered(true, second).observe(second, STALE),
            ListenerHealth::Healthy
        );
    }

    #[test]
    fn a_false_answer_after_a_healthy_one_is_unhealthy_at_once() {
        let asked = Instant::now();
        let later = asked + GUEST_HEALTH_INTERVAL;
        let health = GuestHealth::Unasked
            .answered(true, asked)
            .answered(false, later);

        assert_eq!(health.observe(later, STALE), ListenerHealth::Unhealthy);
        assert_eq!(
            health
                .answered(true, later + GUEST_HEALTH_INTERVAL)
                .observe(later + GUEST_HEALTH_INTERVAL, STALE),
            ListenerHealth::Healthy,
            "a later healthy answer recovers the channel"
        );
    }

    #[test]
    fn a_failed_ask_is_unhealthy_without_the_startup_grace() {
        let asked = Instant::now();
        assert_eq!(
            GuestHealth::failed(asked).observe(asked, STALE),
            ListenerHealth::Unhealthy
        );
    }

    #[test]
    fn a_failing_poll_bridge_is_unhealthy_whatever_the_guest_answered() {
        let now = Instant::now();
        let healthy = GuestHealth::Unasked.answered(true, now);

        assert_eq!(
            listener_verdict(false, Some(healthy), now, STALE),
            Some(ListenerHealth::Unhealthy)
        );
        assert_eq!(
            listener_verdict(false, None, now, STALE),
            Some(ListenerHealth::Unhealthy),
            "a component without a health check still reports its poll failures"
        );
        assert_eq!(
            listener_verdict(true, Some(healthy), now, STALE),
            Some(ListenerHealth::Healthy)
        );
    }

    #[test]
    fn a_component_without_a_health_check_offers_no_signal_while_polls_succeed() {
        assert_eq!(listener_verdict(true, None, Instant::now(), STALE), None);
    }

    #[test]
    fn failed_asks_back_off_to_a_cap_and_a_completed_ask_resets_the_wait() {
        let mut wait = GUEST_HEALTH_INTERVAL;
        let mut waits = Vec::new();
        for _ in 0..7 {
            wait = next_guest_health_interval(wait, false);
            waits.push(wait.as_secs());
        }
        assert_eq!(waits, [60, 120, 240, 480, 600, 600, 600]);
        assert_eq!(
            next_guest_health_interval(wait, true),
            GUEST_HEALTH_INTERVAL
        );
        assert_eq!(
            next_guest_health_interval(GUEST_HEALTH_INTERVAL, true),
            GUEST_HEALTH_INTERVAL,
            "asks that keep completing stay on the regular interval"
        );
    }

    #[test]
    fn answers_outlive_the_slowest_cadence_that_has_not_stalled() {
        let call_timeout = Duration::from_secs(30);
        let stale_after = guest_health_stale_after(call_timeout);
        assert_eq!(stale_after, (GUEST_HEALTH_INTERVAL + call_timeout) * 2);

        // The next answer is due one interval later and can land after a poll
        // and an ask that each ran right up to the call deadline, plus the
        // poll loop's longest idle back-off.
        let asked = Instant::now();
        let slowest_next_answer =
            asked + GUEST_HEALTH_INTERVAL + call_timeout * 2 + Duration::from_millis(500);
        assert_eq!(
            GuestHealth::Unasked
                .answered(true, asked)
                .observe(slowest_next_answer, stale_after),
            ListenerHealth::Healthy
        );
    }

    #[test]
    fn failures_at_most_one_per_interval_are_always_rebuilt_at_once() {
        let start = Instant::now();
        let mut budget = RebuildBudget::new(start);
        assert_eq!(budget.wait(start), Duration::ZERO, "a new channel");
        for failure in 0..100 {
            let now = start + REBUILD_INTERVAL * failure;
            budget.failed(now);
            assert_eq!(budget.wait(now), Duration::ZERO, "failure {failure}");
        }
    }

    #[test]
    fn a_burst_is_rebuilt_at_once_and_then_rebuilds_come_one_interval_apart() {
        let start = Instant::now();
        let mut budget = RebuildBudget::new(start);
        // Each rebuilt instance fails as soon as it is built.
        let mut now = start + Duration::from_secs(5);
        let mut waits = Vec::new();
        for _ in 0..6 {
            budget.failed(now);
            let wait = budget.wait(now);
            waits.push(wait.as_secs());
            now += wait;
        }
        assert_eq!(waits, [0, 0, 0, 300, 300, 300]);
    }

    #[test]
    fn the_rebuild_budget_refills_as_time_passes() {
        let start = Instant::now();
        let mut budget = RebuildBudget::new(start);
        for _ in 0..=REBUILD_BURST {
            budget.failed(start);
        }
        assert_eq!(budget.wait(start), REBUILD_INTERVAL);
        assert_eq!(
            budget.wait(start + REBUILD_INTERVAL / 2),
            REBUILD_INTERVAL / 2
        );

        // One quiet interval per failure restores the whole burst.
        let rested = start + REBUILD_INTERVAL * (REBUILD_BURST + 1);
        for _ in 0..REBUILD_BURST {
            budget.failed(rested);
            assert_eq!(budget.wait(rested), Duration::ZERO);
        }
    }

    #[test]
    fn no_pattern_of_failures_outruns_the_rebuild_budget() {
        const DAY: Duration = Duration::from_secs(24 * 60 * 60);
        let per_day = REBUILD_BURST
            + u32::try_from(DAY.as_secs() / REBUILD_INTERVAL.as_secs())
                .expect("a day holds a small number of intervals");
        // How long each rebuilt instance runs before it fails, repeated: any
        // steady run time up to twenty minutes, and bursts of instant failures
        // between long runs.
        let mut patterns: Vec<Vec<Duration>> = (0..=1_200)
            .map(|secs| vec![Duration::from_secs(secs)])
            .collect();
        for burst in 1..=10 {
            for run in [300, 600, 601, 720, 1_200] {
                let mut pattern = vec![Duration::ZERO; burst];
                pattern.push(Duration::from_secs(run));
                patterns.push(pattern);
            }
        }
        for pattern in patterns {
            let start = Instant::now();
            let mut budget = RebuildBudget::new(start);
            let mut built = start;
            let mut rebuilds = 0;
            for runs_for in pattern.iter().cycle() {
                let failed = built + *runs_for;
                budget.failed(failed);
                let rebuilt = failed + budget.wait(failed);
                if rebuilt > start + DAY || rebuilds > per_day {
                    break;
                }
                built = rebuilt;
                rebuilds += 1;
            }
            assert!(
                rebuilds <= per_day,
                "instances running {pattern:?}: {rebuilds} rebuilds in a day"
            );
        }
    }

    #[test]
    fn the_listener_asks_only_after_a_completed_poll_and_within_the_budget() {
        let now = Instant::now();
        assert!(health_ask_due(true, true, Some(now), now));
        assert!(
            !health_ask_due(false, true, Some(now), now),
            "a failed poll discarded the instance"
        );
        assert!(
            !health_ask_due(true, false, Some(now), now),
            "a trap now would make a rebuild wait"
        );
        assert!(
            !health_ask_due(true, true, Some(now + GUEST_HEALTH_INTERVAL), now),
            "not due yet"
        );
        assert!(
            !health_ask_due(true, true, None, now),
            "a component without a health check"
        );
    }

    #[test]
    fn the_budget_absorbs_a_failure_only_while_it_would_be_rebuilt_at_once() {
        let start = Instant::now();
        let mut budget = RebuildBudget::new(start);
        for failure in 0..REBUILD_BURST {
            assert!(
                budget.absorbs_failure(start),
                "failure {failure} of the burst"
            );
            budget.failed(start);
        }
        assert!(!budget.absorbs_failure(start));
        assert!(
            budget.absorbs_failure(start + REBUILD_INTERVAL),
            "one quiet interval makes room for one more"
        );
    }

    #[test]
    fn channel_http_is_deny_all_without_an_egress_grant() {
        // Repurposed from the channel-activation withhold regression. Channel
        // outbound HTTP is now GOVERNED, not withheld: the store composes the
        // `wasi:http` *surface* with a host-owned *reach* policy, closing the
        // egress SSRF hole (issue 9395) without dropping the surface (issue
        // 9582). This locks in two properties of that composition:
        //
        // 1. The surface is still PERMISSION-GATED. `with_granted_http` attaches
        //    `wasi:http` only for an `HttpClient`-granted scope; a channel
        //    without the grant receives no surface at all. This is what keeps
        //    re-enabling the surface from silently widening ungranted channels.
        // 2. Built with `egress = None`, the granted channel gets the surface
        //    (`http_enabled()`), but reach is DENY-ALL — every destination is
        //    refused before a packet leaves. The request-time refusal is proven
        //    at the hooks layer by
        //    `wasi_http::tests::a_store_without_an_egress_service_denies_without_spawning`
        //    and end-to-end by `channel_egress_e2e`'s ungranted -> zero-hits
        //    case; here we pin that a granted, ungoverned store still LINKS the
        //    surface (the state on which deny-by-default reach then acts),
        //    rather than reverting to the fail-closed "no surface" model.
        let granted_scope = crate::instance::test_scope(
            PluginCapability::Channel,
            "main",
            [crate::PluginPermission::HttpClient],
        );
        assert!(
            granted_scope
                .grants()
                .allows(crate::PluginPermission::HttpClient),
            "precondition: the channel scope must actually grant HttpClient"
        );

        // Property 2: surface present under the governed model, reach ungoverned.
        let granted_store = new_channel_store(
            granted_scope,
            crate::services::test_host_services(),
            crate::component::test_limits(0),
            InboundQueue::default(),
            None,
            crate::component::ResponseSignal::default(),
        );
        assert!(
            granted_store.data().http_enabled(),
            "a channel that grants HttpClient must now receive the governed \
             `wasi:http` surface; reach is deny-all until an egress policy is \
             attached"
        );

        // Property 1: the surface stays permission-gated. A channel WITHOUT the
        // `HttpClient` grant receives no surface at all, even under the governed
        // model — so re-enabling the surface never widens an ungranted channel.
        let ungranted_scope = crate::instance::test_scope(PluginCapability::Channel, "main", []);
        assert!(
            !ungranted_scope
                .grants()
                .allows(crate::PluginPermission::HttpClient),
            "precondition: the control scope must not grant HttpClient"
        );
        let ungranted_store = new_channel_store(
            ungranted_scope,
            crate::services::test_host_services(),
            crate::component::test_limits(0),
            InboundQueue::default(),
            None,
            crate::component::ResponseSignal::default(),
        );
        assert!(
            !ungranted_store.data().http_enabled(),
            "a channel WITHOUT HttpClient must receive no `wasi:http` surface, \
             even under the governed egress model"
        );
    }

    #[tokio::test]
    async fn channel_validates_config_before_loading_guest_code() {
        let scope = crate::instance::test_scope(PluginCapability::Channel, "main", []);
        let endpoint = PluginChannelEndpoint::new(scope, "plugin").unwrap();
        let services = crate::services::test_services(PluginConfigResolver::new(|_| {
            Err(crate::error::PluginError::InvalidConfig(
                "invalid-before-load".to_string(),
            ))
        }));
        let component = AdmittedComponent::test_component(b"not-a-component");
        let result = WasmChannel::from_wasm(
            endpoint,
            &component,
            &services,
            crate::component::test_limits(0),
            None,
        )
        .await;
        let error = match result {
            Ok(_) => panic!("invalid config must reject registration"),
            Err(error) => error,
        };

        assert!(error.to_string().contains("invalid-before-load"));
    }

    #[test]
    fn host_endpoint_overrides_guest_routing_identity() {
        for (channel_type, alias, guest_alias) in [
            ("plugin", "acme.chat", Some("guest-selected-alias")),
            ("telegram", "work", None),
            ("gmail_push", "main", Some("")),
        ] {
            let scope = crate::instance::test_scope(PluginCapability::Channel, alias, []);
            let endpoint = PluginChannelEndpoint::new(scope, channel_type).unwrap();
            let message = from_wit_inbound(
                WitInboundMessage {
                    id: "evt-1".to_string(),
                    sender: "sender".to_string(),
                    reply_target: "room".to_string(),
                    content: "hello".to_string(),
                    channel: "guest-selected-type".to_string(),
                    channel_alias: guest_alias.map(str::to_string),
                    timestamp: 42,
                    thread_ts: None,
                    interruption_scope_id: None,
                    attachments: Vec::new(),
                    subject: None,
                },
                &endpoint,
            );

            assert_eq!(message.channel, channel_type);
            assert_eq!(message.channel_alias.as_deref(), Some(alias));
            assert_ne!(message.channel, endpoint.instance_id().package());
            assert_eq!(message.content, "hello");
            assert!(message.internal_sop_event.is_none());
            assert!(!message.passive_context);
            assert!(!message.explicitly_addressed);
        }
    }

    #[test]
    fn host_enqueued_inbound_reaches_the_drain_handle() {
        let queue = crate::component::InboundQueue::default();
        let listener_handle = queue.clone();
        assert_eq!(queue.pending(), 0, "starts empty");

        listener_handle.enqueue(crate::component::HostInboundMessage {
            id: "evt-1".into(),
            sender: "+15550100".into(),
            reply_target: "+15550100".into(),
            content: "inbound sms".into(),
            channel: "inkbox".into(),
            channel_alias: Some("on-call".into()),
            timestamp: 0,
            thread_ts: None,
            interruption_scope_id: None,
            subject: None,
        });

        assert_eq!(
            queue.pending(),
            1,
            "host enqueue is visible on the drain side"
        );
        let drained = queue
            .poll()
            .expect("the plugin-side drain sees the message");
        assert_eq!(drained.id, "evt-1");
        assert_eq!(drained.content, "inbound sms");
        assert_eq!(queue.pending(), 0, "draining empties the shared queue");
    }
}
