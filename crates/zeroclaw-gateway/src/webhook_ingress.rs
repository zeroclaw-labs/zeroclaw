//! Authenticated webhook ingress: the typed boundary between transport-level
//! request verification and shared gateway-webhook dispatch.
//!
//! Channel webhook handlers used to treat "this request was verified" as a
//! per-handler convention: each handler carried its own signature check and
//! its own copy of the parse, autosave, chat, reply lifecycle, and nothing
//! stopped a handler from skipping verification or treating a missing secret
//! as optional. This module makes the requirement structural:
//!
//! - [`VerifiedWebhookIngress`] is an unforgeable proof value. Its fields are
//!   private, it implements neither `Clone` nor `Default`, and the only way to
//!   obtain one is a successful [`authenticate`] call. Its
//!   [`VerifiedWebhookIngress::parse_messages`] method gives the parser the
//!   exact verified bytes and returns the only value accepted by dispatch.
//! - [`authenticate`] owns the fail-closed credential policy: a missing,
//!   blank, or unresolvable required credential refuses the request before
//!   any payload byte is parsed. The provider-specific signature algorithm
//!   stays with the transport adapter as a closure, but the closure only runs
//!   after the credential resolves, and only over the exact bytes the proof
//!   will carry.
//! - [`dispatch_verified_webhook`] is the shared gateway-webhook helper for
//!   the current inbound log, session key, autosave, agent chat, and
//!   reply/error-delivery path. It consumes the parsed proof, so messages
//!   cannot be supplied independently of a successfully verified request. It
//!   remains an intermediate boundary until gateway webhooks enter the shared
//!   channel turn lifecycle.
//! - [`MESSAGE_DISPATCHING_WEBHOOKS`] is the canonical registry of every
//!   message-dispatching webhook adapter and its authentication mode.
//!   [`authenticate`] refuses specs that are not registered, and the drift
//!   guard tests derive the allowed route surface from this registry.
//!
//! Transport adapters keep ownership of route and alias resolution, signature
//! algorithms and header formats, challenge/verification endpoints, body
//! decoding, payload parsing, and HTTP response policy for non-authentication
//! failures. This module owns only the trust decision and the current
//! gateway-specific post-trust dispatch path.

#[cfg(any(
    feature = "channel-linq",
    feature = "channel-sendblue",
    feature = "channel-nextcloud",
    feature = "channel-whatsapp-cloud"
))]
use std::sync::Arc;

#[cfg(any(
    feature = "channel-linq",
    feature = "channel-sendblue",
    feature = "channel-nextcloud",
    feature = "channel-whatsapp-cloud"
))]
use axum::body::Bytes;
#[cfg(any(
    feature = "channel-linq",
    feature = "channel-sendblue",
    feature = "channel-nextcloud",
    feature = "channel-whatsapp-cloud"
))]
use axum::http::HeaderMap;
use axum::http::StatusCode;
use axum::response::Json;

#[cfg(any(
    feature = "channel-linq",
    feature = "channel-sendblue",
    feature = "channel-nextcloud",
    feature = "channel-whatsapp-cloud"
))]
use zeroclaw_api::channel::{Channel, ChannelMessage, SendMessage};
#[cfg(any(
    feature = "channel-linq",
    feature = "channel-sendblue",
    feature = "channel-nextcloud",
    feature = "channel-whatsapp-cloud"
))]
use zeroclaw_memory::MemoryCategory;

#[cfg(any(
    feature = "channel-linq",
    feature = "channel-sendblue",
    feature = "channel-nextcloud",
    feature = "channel-whatsapp-cloud"
))]
use crate::{
    AppState, GatewayChatOutcome, is_needs_quickstart_err, needs_quickstart_channel_reply,
    run_gateway_chat_with_tools, sender_session_id,
};

/// How a message-dispatching webhook adapter authenticates inbound requests.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum CredentialPolicy {
    /// The adapter requires a per-alias secret and verifies every request
    /// against it. `display` names the config field in refusal responses.
    #[cfg(any(
        feature = "channel-linq",
        feature = "channel-sendblue",
        feature = "channel-nextcloud",
        feature = "channel-whatsapp-cloud"
    ))]
    Required { display: &'static str },
}

/// One message-dispatching webhook adapter's ingress contract.
///
/// This registry entry is the canonical place where an adapter declares its
/// authentication mode. Handlers reference their spec when authenticating,
/// [`authenticate`] refuses unregistered specs, and the drift guard tests
/// cross-check the gateway route table against `dispatch_routes`.
#[derive(Debug)]
pub(crate) struct WebhookAdapterSpec {
    /// Stable channel id used in log attributes and session keys.
    pub(crate) channel: &'static str,
    /// Human-readable name used in operator-facing log text.
    #[cfg(any(
        feature = "channel-linq",
        feature = "channel-sendblue",
        feature = "channel-nextcloud",
        feature = "channel-whatsapp-cloud"
    ))]
    pub(crate) display_name: &'static str,
    /// Fail-closed credential policy for inbound requests.
    pub(crate) credential: CredentialPolicy,
    /// The header carrying the request signature, when the scheme has one.
    /// Only used to report "missing" vs "invalid" in refusal logs.
    #[cfg(any(
        feature = "channel-linq",
        feature = "channel-sendblue",
        feature = "channel-nextcloud",
        feature = "channel-whatsapp-cloud"
    ))]
    pub(crate) signature_header: Option<&'static str>,
    /// Session-key policy owned by this adapter contract.
    #[cfg(any(
        feature = "channel-linq",
        feature = "channel-sendblue",
        feature = "channel-nextcloud",
        feature = "channel-whatsapp-cloud"
    ))]
    session_key: Option<SessionKeyPolicy>,
    /// Router paths (POST) whose requests dispatch inbound messages.
    #[cfg(test)]
    pub(crate) dispatch_routes: &'static [&'static str],
}

/// How an authenticated adapter derives the conversation session key.
#[cfg(any(
    feature = "channel-linq",
    feature = "channel-sendblue",
    feature = "channel-nextcloud",
    feature = "channel-whatsapp-cloud"
))]
#[derive(Debug, Clone, Copy)]
enum SessionKeyPolicy {
    /// Preserve the existing `<channel>_<sender>` key.
    #[cfg(any(feature = "channel-nextcloud", feature = "channel-whatsapp-cloud"))]
    ChannelSender,
    /// Include the resolved alias and sanitize the result for persisted
    /// multi-tenant session isolation.
    #[cfg(any(feature = "channel-linq", feature = "channel-sendblue"))]
    AliasSenderSanitized,
}

#[cfg(feature = "channel-whatsapp-cloud")]
pub(crate) static WHATSAPP_WEBHOOK: WebhookAdapterSpec = WebhookAdapterSpec {
    channel: "whatsapp",
    display_name: "WhatsApp",
    credential: CredentialPolicy::Required {
        display: "app_secret",
    },
    signature_header: Some("X-Hub-Signature-256"),
    session_key: Some(SessionKeyPolicy::ChannelSender),
    #[cfg(test)]
    dispatch_routes: &["/whatsapp", "/whatsapp/{alias}"],
};

#[cfg(feature = "channel-linq")]
pub(crate) static LINQ_WEBHOOK: WebhookAdapterSpec = WebhookAdapterSpec {
    channel: "linq",
    display_name: "Linq",
    credential: CredentialPolicy::Required {
        display: "signing_secret",
    },
    signature_header: Some("X-Webhook-Signature"),
    session_key: Some(SessionKeyPolicy::AliasSenderSanitized),
    #[cfg(test)]
    dispatch_routes: &["/linq", "/linq/{alias}"],
};

/// Sendblue authenticates a webhook one of two ways, and which one arrives
/// depends on the webhook type. A signed delivery carries
/// `X-Sendblue-Signature: t=…,v1=HMAC_SHA256(secret, "<t>.<raw body>")`; a
/// message webhook instead echoes the configured secret verbatim in
/// `sb-signing-secret`, with nothing binding it to the body.
///
/// `signature_header` names the echo header because that is the one a message
/// channel is documented to receive; it only selects the "missing" vs "invalid"
/// wording in refusal logs. The verifier accepts either mechanism and treats a
/// present signature as authoritative.
#[cfg(feature = "channel-sendblue")]
pub(crate) static SENDBLUE_WEBHOOK: WebhookAdapterSpec = WebhookAdapterSpec {
    channel: "sendblue",
    display_name: "Sendblue",
    credential: CredentialPolicy::Required {
        display: "signing_secret",
    },
    signature_header: Some("sb-signing-secret"),
    session_key: Some(SessionKeyPolicy::AliasSenderSanitized),
    #[cfg(test)]
    dispatch_routes: &["/sendblue", "/sendblue/{alias}"],
};

#[cfg(feature = "channel-nextcloud")]
pub(crate) static NEXTCLOUD_TALK_WEBHOOK: WebhookAdapterSpec = WebhookAdapterSpec {
    channel: "nextcloud_talk",
    display_name: "Nextcloud Talk",
    credential: CredentialPolicy::Required {
        display: "bot secret",
    },
    signature_header: Some("X-Nextcloud-Talk-Signature"),
    session_key: Some(SessionKeyPolicy::ChannelSender),
    #[cfg(test)]
    dispatch_routes: &["/nextcloud-talk", "/nextcloud-talk/{alias}"],
};

/// Canonical registry of every message-dispatching webhook adapter.
///
/// Adding a webhook route that dispatches inbound messages requires adding
/// its spec here: [`authenticate`] asserts membership at runtime and the
/// drift guard fails when the route table and this registry disagree.
#[cfg(any(
    test,
    feature = "channel-linq",
    feature = "channel-sendblue",
    feature = "channel-nextcloud",
    feature = "channel-whatsapp-cloud"
))]
pub(crate) static MESSAGE_DISPATCHING_WEBHOOKS: &[&WebhookAdapterSpec] = &[
    #[cfg(feature = "channel-whatsapp-cloud")]
    &WHATSAPP_WEBHOOK,
    #[cfg(feature = "channel-linq")]
    &LINQ_WEBHOOK,
    #[cfg(feature = "channel-sendblue")]
    &SENDBLUE_WEBHOOK,
    #[cfg(feature = "channel-nextcloud")]
    &NEXTCLOUD_TALK_WEBHOOK,
];

/// Why an inbound webhook request was refused before dispatch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum IngressRefusal {
    /// The adapter requires a credential and none is configured (missing,
    /// blank, or unresolved) for the target alias.
    #[cfg(any(
        feature = "channel-linq",
        feature = "channel-sendblue",
        feature = "channel-nextcloud",
        feature = "channel-whatsapp-cloud"
    ))]
    MissingCredential,
    /// A credential is configured but the request failed verification.
    #[cfg(any(
        feature = "channel-linq",
        feature = "channel-sendblue",
        feature = "channel-nextcloud",
        feature = "channel-whatsapp-cloud"
    ))]
    InvalidSignature,
}

impl IngressRefusal {
    /// The transport response for a refused request. Deliberately terse:
    /// refusal bodies never echo request contents or credential material.
    pub(crate) fn into_response(
        self,
        spec: &WebhookAdapterSpec,
    ) -> (StatusCode, Json<serde_json::Value>) {
        let error = match (self, &spec.credential) {
            #[cfg(any(
                feature = "channel-linq",
                feature = "channel-sendblue",
                feature = "channel-nextcloud",
                feature = "channel-whatsapp-cloud"
            ))]
            (IngressRefusal::InvalidSignature, _) => "Invalid signature".to_string(),
            #[cfg(any(
                feature = "channel-linq",
                feature = "channel-sendblue",
                feature = "channel-nextcloud",
                feature = "channel-whatsapp-cloud"
            ))]
            (IngressRefusal::MissingCredential, CredentialPolicy::Required { display }) => {
                format!(
                    "{}: no {} configured; refusing to accept an unverified webhook",
                    spec.channel, display
                )
            }
        };
        (
            StatusCode::UNAUTHORIZED,
            Json(serde_json::json!({ "error": error })),
        )
    }
}

/// Emit the refusal log. One WARN per refused request, shaped so operators
/// can tell authentication refusals apart from normal inbound dispatch and
/// from delivery failures. Never logs body bytes or credential material.
fn log_refusal(
    spec: &WebhookAdapterSpec,
    alias: &str,
    refusal: IngressRefusal,
    signature_state: Option<&'static str>,
) {
    let reason = match refusal {
        #[cfg(any(
            feature = "channel-linq",
            feature = "channel-sendblue",
            feature = "channel-nextcloud",
            feature = "channel-whatsapp-cloud"
        ))]
        IngressRefusal::MissingCredential => "missing_credential",
        #[cfg(any(
            feature = "channel-linq",
            feature = "channel-sendblue",
            feature = "channel-nextcloud",
            feature = "channel-whatsapp-cloud"
        ))]
        IngressRefusal::InvalidSignature => "invalid_signature",
    };
    let mut attrs = serde_json::json!({
        "channel": spec.channel,
        "alias": alias,
        "reason": reason,
    });
    if let (Some(map), Some(signature_state)) = (attrs.as_object_mut(), signature_state) {
        map.insert(
            "signature".to_string(),
            serde_json::Value::from(signature_state),
        );
    }
    ::zeroclaw_log::record!(
        WARN,
        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
            .with_outcome(::zeroclaw_log::EventOutcome::Failure)
            .with_attrs(attrs),
        "webhook ingress refused: request not authenticated"
    );
}

/// Proof that one inbound webhook request passed its adapter's required
/// verification. Carries the exact bytes that were verified and can mint a
/// dispatch value only by parsing those bytes. Cannot be constructed or
/// cloned outside this module.
#[cfg(any(
    feature = "channel-linq",
    feature = "channel-sendblue",
    feature = "channel-nextcloud",
    feature = "channel-whatsapp-cloud"
))]
pub(crate) struct VerifiedWebhookIngress {
    spec: &'static WebhookAdapterSpec,
    alias: String,
    body: Bytes,
}

#[cfg(any(
    feature = "channel-linq",
    feature = "channel-sendblue",
    feature = "channel-nextcloud",
    feature = "channel-whatsapp-cloud"
))]
impl VerifiedWebhookIngress {
    /// Parse the exact verified bytes into normalized messages. Consuming the
    /// proof and keeping the resulting fields private prevents dispatch from
    /// accepting a separately supplied message vector. Transport-specific
    /// routing may discard messages from the parsed batch, but it cannot add a
    /// message that was not derived from these verified bytes.
    pub(crate) fn parse_messages<E>(
        self,
        parse: impl FnOnce(&[u8]) -> Result<Vec<ChannelMessage>, E>,
    ) -> Result<VerifiedWebhookMessages, E> {
        let Self { spec, alias, body } = self;
        let messages = parse(&body)?;
        Ok(VerifiedWebhookMessages {
            spec,
            alias,
            messages,
        })
    }
}

/// Normalized messages derived from one verified webhook body. Only
/// [`VerifiedWebhookIngress::parse_messages`] can construct this value, and
/// the dispatch helper consumes it.
#[cfg(any(
    feature = "channel-linq",
    feature = "channel-sendblue",
    feature = "channel-nextcloud",
    feature = "channel-whatsapp-cloud"
))]
pub(crate) struct VerifiedWebhookMessages {
    spec: &'static WebhookAdapterSpec,
    alias: String,
    messages: Vec<ChannelMessage>,
}

#[cfg(any(
    feature = "channel-linq",
    feature = "channel-sendblue",
    feature = "channel-nextcloud",
    feature = "channel-whatsapp-cloud"
))]
impl VerifiedWebhookMessages {
    #[cfg(any(feature = "channel-linq", feature = "channel-sendblue"))]
    pub(crate) fn is_empty(&self) -> bool {
        self.messages.is_empty()
    }

    /// Retain only messages from the parsed, authenticated batch after an
    /// asynchronous transport-specific routing decision. The callback only
    /// borrows each parsed message, so it can discard an existing message but
    /// cannot inject a separately constructed message into the authenticated
    /// dispatch path.
    #[cfg(feature = "channel-whatsapp-cloud")]
    pub(crate) async fn retain_messages<F>(&mut self, mut should_retain: F)
    where
        F: for<'message> FnMut(
            &'message ChannelMessage,
        ) -> std::pin::Pin<
            Box<dyn std::future::Future<Output = bool> + Send + 'message>,
        >,
    {
        let messages = std::mem::take(&mut self.messages);
        let mut retained = Vec::with_capacity(messages.len());
        for message in messages {
            if should_retain(&message).await {
                retained.push(message);
            }
        }
        self.messages = retained;
    }

    /// Borrow the verified batch for Sendblue read receipts before dispatch.
    #[cfg(feature = "channel-sendblue")]
    pub(crate) fn messages(&self) -> &[ChannelMessage] {
        &self.messages
    }
}

/// Hand verified Sendblue messages to the channel server's live listener so
/// they get the full conversational path: per-sender history, session
/// persistence, and interrupt-on-new-message. With no listener, the gateway
/// dispatches the verified batch through its shared webhook helper.
///
/// Admission never waits, so nothing between the caller's de-duplication claim
/// and this decision can be cancelled by the request deadline.
#[cfg(feature = "channel-sendblue")]
pub(crate) fn try_forward_to_channel_server(
    ingress: VerifiedWebhookMessages,
) -> Result<usize, ForwardFailure> {
    use zeroclaw_channels::sendblue::ForwardError;

    let VerifiedWebhookMessages {
        spec,
        alias,
        messages,
    } = ingress;

    let mut queue = messages.into_iter();
    let mut forwarded = 0usize;
    while let Some(msg) = queue.next() {
        match zeroclaw_channels::sendblue::forward_inbound_to_listener(&alias, msg) {
            Ok(()) => forwarded += 1,
            Err(ForwardError::QueueFull(unsent)) => {
                let mut remainder = vec![*unsent];
                remainder.extend(queue);
                return Err(ForwardFailure::QueueFull(remainder));
            }
            Err(ForwardError::NoListener(unsent)) => {
                let mut remainder = vec![*unsent];
                remainder.extend(queue);
                return Err(ForwardFailure::NoListener(VerifiedWebhookMessages {
                    spec,
                    alias,
                    messages: remainder,
                }));
            }
        }
    }
    Ok(forwarded)
}

/// Messages [`try_forward_to_channel_server`] could not hand to the channel
/// server. Earlier messages in the batch may already have been forwarded.
#[cfg(feature = "channel-sendblue")]
pub(crate) enum ForwardFailure {
    /// No live listener (gateway-only mode, the channel server has not started
    /// yet, or it is shutting down). The caller dispatches these itself.
    NoListener(VerifiedWebhookMessages),
    /// The listener's queue is full. Nothing here was admitted; the caller
    /// releases their claims and asks the provider to retry.
    QueueFull(Vec<ChannelMessage>),
}

/// Authenticate one inbound webhook request against its adapter's registered
/// credential policy.
///
/// Fail-closed order, enforced structurally:
/// 1. the spec must be registered in [`MESSAGE_DISPATCHING_WEBHOOKS`];
/// 2. a required credential that is missing, blank, or unresolved refuses
///    without running the verifier;
/// 3. only then does the adapter's `verify` closure run, with the resolved
///    credential and the exact body bytes the proof will carry.
///
/// The closure owns the provider-specific algorithm (headers, HMAC scheme,
/// timestamp rules). Returning `true` mints the proof for `body`.
#[cfg(any(
    feature = "channel-linq",
    feature = "channel-sendblue",
    feature = "channel-nextcloud",
    feature = "channel-whatsapp-cloud"
))]
pub(crate) fn authenticate(
    spec: &'static WebhookAdapterSpec,
    alias: &str,
    secret: Option<&str>,
    headers: &HeaderMap,
    body: Bytes,
    verify: impl FnOnce(&str, &HeaderMap, &[u8]) -> bool,
) -> Result<VerifiedWebhookIngress, IngressRefusal> {
    // Invariant: only registered adapters can mint ingress proofs. A spec
    // constructed outside the registry is a wiring bug, not a request-time
    // condition, so this is an assert rather than a refusal.
    assert!(
        MESSAGE_DISPATCHING_WEBHOOKS
            .iter()
            .any(|registered| std::ptr::eq(*registered, spec)),
        "webhook adapter spec for '{}' is not in MESSAGE_DISPATCHING_WEBHOOKS; \
         register it before authenticating requests with it",
        spec.channel
    );

    let display_secret = match &spec.credential {
        CredentialPolicy::Required { .. } => secret.map(str::trim).filter(|s| !s.is_empty()),
    };

    let Some(secret) = display_secret else {
        log_refusal(spec, alias, IngressRefusal::MissingCredential, None);
        return Err(IngressRefusal::MissingCredential);
    };

    if !verify(secret, headers, &body) {
        let signature_state = spec.signature_header.map(|header| {
            if headers.get(header).is_some() {
                "invalid"
            } else {
                "missing"
            }
        });
        log_refusal(
            spec,
            alias,
            IngressRefusal::InvalidSignature,
            signature_state,
        );
        return Err(IngressRefusal::InvalidSignature);
    }

    Ok(VerifiedWebhookIngress {
        spec,
        alias: alias.to_string(),
        body,
    })
}

/// Whether the shared gateway-webhook helper blocks the response on dispatch.
#[cfg(any(
    feature = "channel-linq",
    feature = "channel-sendblue",
    feature = "channel-nextcloud",
    feature = "channel-whatsapp-cloud"
))]
pub(crate) enum WebhookDispatchMode {
    /// Process every message before acknowledging the webhook.
    #[cfg(any(feature = "channel-linq", feature = "channel-whatsapp-cloud"))]
    Synchronous,
    /// Acknowledge immediately and process each message in a background
    /// task, for providers that cancel slow webhook deliveries.
    #[cfg(any(feature = "channel-nextcloud", feature = "channel-sendblue"))]
    FastAck,
}

/// Handler-supplied wiring for the shared gateway-webhook dispatch helper.
#[cfg(any(
    feature = "channel-linq",
    feature = "channel-sendblue",
    feature = "channel-nextcloud",
    feature = "channel-whatsapp-cloud"
))]
pub(crate) struct WebhookDispatchContext {
    /// Reply-delivery channel for agent responses and error fallbacks.
    pub(crate) channel: Arc<dyn Channel>,
    /// Autosave key derivation for inbound messages.
    pub(crate) memory_key: fn(&ChannelMessage) -> String,
    /// Configured agent alias override; `None` uses the gateway default
    /// resolution.
    pub(crate) agent_override: Option<String>,
    /// Response-blocking behavior.
    pub(crate) mode: WebhookDispatchMode,
    /// Handler tests exercise auth, parsing, and dispatch without contacting
    /// provider APIs. Shared lifecycle tests leave this false and assert
    /// delivery through a capturing channel.
    #[cfg(test)]
    pub(crate) suppress_reply_send: bool,
}

/// The shared gateway-webhook dispatch helper: inbound log, session key,
/// autosave, agent chat, reply delivery, and quickstart/error fallback.
///
/// Consuming [`VerifiedWebhookMessages`] is the contract: this is the only
/// path from a channel webhook into gateway agent chat, and the value is
/// unreachable without a successful [`authenticate`] result followed by
/// parsing the verified bytes. This helper still uses the gateway chat path;
/// it does not replace the shared channel turn lifecycle.
#[cfg(any(
    feature = "channel-linq",
    feature = "channel-sendblue",
    feature = "channel-nextcloud",
    feature = "channel-whatsapp-cloud"
))]
pub(crate) async fn dispatch_verified_webhook(
    state: &AppState,
    ingress: VerifiedWebhookMessages,
    ctx: WebhookDispatchContext,
) -> (StatusCode, Json<serde_json::Value>) {
    let VerifiedWebhookMessages {
        spec,
        alias,
        messages,
    } = ingress;

    match ctx.mode {
        #[cfg(any(feature = "channel-linq", feature = "channel-whatsapp-cloud"))]
        WebhookDispatchMode::Synchronous => {
            for msg in &messages {
                process_verified_message(
                    state,
                    spec,
                    &alias,
                    ctx.channel.as_ref(),
                    ctx.memory_key,
                    ctx.agent_override.as_deref(),
                    #[cfg(test)]
                    ctx.suppress_reply_send,
                    msg,
                )
                .await;
            }
        }
        #[cfg(any(feature = "channel-nextcloud", feature = "channel-sendblue"))]
        WebhookDispatchMode::FastAck => {
            // The provider cancels webhook requests that do not complete
            // quickly; slow local models routinely exceed that. Each message
            // gets its own task so the model call and reply delivery are
            // independent of the acknowledgement.
            for msg in messages {
                let state = state.clone();
                let channel = Arc::clone(&ctx.channel);
                let alias = alias.clone();
                let agent_override = ctx.agent_override.clone();
                let memory_key = ctx.memory_key;
                #[cfg(test)]
                let suppress_reply_send = ctx.suppress_reply_send;
                zeroclaw_spawn::spawn!(async move {
                    process_verified_message(
                        &state,
                        spec,
                        &alias,
                        channel.as_ref(),
                        memory_key,
                        agent_override.as_deref(),
                        #[cfg(test)]
                        suppress_reply_send,
                        &msg,
                    )
                    .await;
                });
            }
        }
    }

    (StatusCode::OK, Json(serde_json::json!({"status": "ok"})))
}

/// Whether `message` reads as the synthetic trim breadcrumb. Only the text can
/// be compared here, and a user can send that text as a real message, so the
/// text alone never makes a stored row the marker: the recorded trim state
/// does. It is used once, when that state says there is a marker, to tell
/// whether the first row is already it (then no second marker is inserted).
fn is_trim_breadcrumb(message: &zeroclaw_providers::ChatMessage) -> bool {
    message.role == "user"
        && zeroclaw_runtime::agent::history::is_history_trim_breadcrumb_text(&message.content)
}

/// A restored transcript and the one fact its rows cannot carry: whether the
/// first row is the synthetic trim marker.
struct WebhookHistory {
    messages: Vec<zeroclaw_providers::ChatMessage>,
    /// The recorded trim state, after the rows were made to agree with it.
    has_marker: bool,
}

/// How [`trim_webhook_transcript`] left the transcript.
struct Trimmed {
    /// The transcript now opens on the synthetic trim marker.
    has_marker: bool,
    /// This call dropped turns from the front.
    dropped: bool,
}

/// Bound `transcript` to the orchestrator's history budget, dropping turns
/// from the front two rows at a time and keeping a leading trim breadcrumb the
/// model sees. Two rows are one `[user, assistant]` turn only when the stored
/// rows alternate; with an odd count (a row another writer added) a drain can
/// remove a user row and leave its reply, which `normalize_webhook_history`
/// then removes. `has_marker` is the recorded state: the first row is the
/// marker. The result is self-consistent: the leading row is a marker iff
/// earlier turns were dropped (or the transcript already carried one).
fn trim_webhook_transcript(
    transcript: &mut Vec<zeroclaw_providers::ChatMessage>,
    has_marker: bool,
) -> Trimmed {
    // Strip a leading marker structurally so the turn body below is uniform
    // pairs; it is re-added below when the transcript is trimmed or already
    // carried one.
    let had_crumb = has_marker && !transcript.is_empty();
    if had_crumb {
        transcript.remove(0);
    }
    let cap = zeroclaw_channels::orchestrator::MAX_CHANNEL_HISTORY;
    // Rounded up: another writer's row leaves an odd count, which must still
    // fit the budget.
    let turns = transcript.len().div_ceil(2);
    // A breadcrumb consumes one message slot, so the turn budget is one lower
    // when a crumb is (or will become) present. Without a crumb the body may
    // use the full `cap`.
    let no_crumb_turns = cap / 2;
    let crumb_turns = cap.saturating_sub(1) / 2;
    let trimmed = if had_crumb {
        turns > crumb_turns
    } else {
        turns > no_crumb_turns
    };
    if trimmed {
        // A crumb is inserted below, so trim to the crumb-aware budget, two
        // rows per turn. With an odd count that can cut a pair; see above.
        transcript.drain(..(turns - crumb_turns) * 2);
    }
    let has_marker = trimmed || had_crumb;
    if has_marker {
        transcript.insert(0, zeroclaw_runtime::agent::history_trim::breadcrumb());
    }
    Trimmed {
        has_marker,
        dropped: trimmed,
    }
}

/// Load the prior conversation transcript for a webhook session, or an empty
/// one when no session backend is configured or the session is new. The
/// transcript is the source of multi-turn continuity for webhook-backed
/// channels (Nextcloud Talk, WhatsApp Cloud, Linq).
///
/// The transcript is keyed by the orchestrator's canonical
/// [`zeroclaw_channels::orchestrator::conversation_history_key`] (room-scoped),
/// not the per-sender `session_id` used for memory autosave: two rooms from the
/// same sender must not share a transcript. The load is capped to
/// [`zeroclaw_channels::orchestrator::MAX_CHANNEL_HISTORY`] so an over-long
/// durable transcript never exceeds the in-memory budget, and the leading trim
/// breadcrumb is reconciled against the recorded trim state so the returned
/// transcript is always self-consistent.
///
/// A read error (transcript or provenance) is surfaced as `Err` so the caller
/// can fail closed: an unreadable transcript must not be treated as empty, or
/// the agent would answer without the room's history.
fn load_webhook_history(
    backend: Option<&dyn zeroclaw_infra::session_backend::SessionBackend>,
    history_key: &str,
) -> Result<WebhookHistory, std::io::Error> {
    let Some(backend) = backend else {
        return Ok(WebhookHistory {
            messages: Vec::new(),
            has_marker: false,
        });
    };
    let mut messages = match backend.try_load(history_key) {
        Ok(messages) => messages,
        Err(error) => {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                    .with_attrs(::serde_json::json!({
                        "history_key": history_key,
                        "error": format!("{}", error),
                    })),
                &format!("Failed to load webhook transcript for {history_key}; failing closed")
            );
            return Err(error);
        }
    };

    // The recorded trim state is authoritative and a row's text never
    // overrides it. An unset state means there is no marker, as the
    // `SessionBackend` contract says, so a first message equal to the notice
    // stays what the user wrote.
    let recorded = match backend.get_session_trim_breadcrumb(history_key) {
        Ok(recorded) => recorded,
        Err(error) => {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                    .with_attrs(::serde_json::json!({
                        "history_key": history_key,
                        "error": format!("{}", error),
                    })),
                &format!("Failed to read trim provenance for {history_key}; failing closed")
            );
            return Err(error);
        }
    };
    let has_marker = normalize_webhook_history(&mut messages, recorded);
    Ok(WebhookHistory {
        messages,
        has_marker,
    })
}

/// Turn a stored transcript into what the model is given: the leading marker
/// agrees with the recorded state, only `user`/`assistant` rows remain, the
/// body opens on a user turn and the history budget holds. The one exception to
/// the body opening on a user turn is a recorded marker followed directly by a
/// reply: nothing was dropped, so the reply is kept rather than deleted.
/// Returns whether the result opens on the synthetic trim marker.
///
/// `recorded` is the trim state the backend holds. `None` means no marker.
fn normalize_webhook_history(
    messages: &mut Vec<zeroclaw_providers::ChatMessage>,
    recorded: Option<bool>,
) -> bool {
    let mut has_marker = recorded.unwrap_or(false) && !messages.is_empty();
    // The record and the rows can be split (a crash between the two JSONL
    // files). The text is read only here, to tell whether the marker the
    // record promises is already in front.
    if has_marker && !messages.first().is_some_and(is_trim_breadcrumb) {
        messages.insert(0, zeroclaw_runtime::agent::history_trim::breadcrumb());
    }

    // Defensive role sanitization: the restored transcript must only ever feed
    // `user`/`assistant` rows into the model. Drop any stray `system`/`tool`
    // rows (tampered or legacy) and a leading orphaned `assistant`, so the body
    // always opens on a user turn.
    messages.retain(|message| message.role == "user" || message.role == "assistant");
    while messages
        .first()
        .is_some_and(|message| message.role == "assistant")
    {
        messages.remove(0);
    }

    let trimmed = trim_webhook_transcript(messages, has_marker);
    has_marker = trimmed.has_marker;
    if trimmed.dropped {
        // The trim drops two rows at a time, and another writer's row shifts
        // the pairing it counts on, so a reply can be first again.
        let body_start = usize::from(has_marker);
        while messages
            .get(body_start)
            .is_some_and(|message| message.role == "assistant")
        {
            messages.remove(body_start);
        }
    }
    has_marker
}

/// Persist a completed turn (inbound user message + the agent's reply): append
/// the two rows, then normalise and cap what storage holds in one step. Nothing
/// is rewritten from an earlier read, so a row another writer appended while
/// the agent ran is kept.
fn persist_webhook_turn(
    backend: Option<&dyn zeroclaw_infra::session_backend::SessionBackend>,
    history_key: &str,
    user: &str,
    assistant: &str,
) {
    use zeroclaw_infra::session_backend::ConversationReconciliation;
    let Some(backend) = backend else {
        return;
    };
    let exchange = [
        zeroclaw_providers::ChatMessage::user(user),
        zeroclaw_providers::ChatMessage::assistant(assistant),
    ];
    let written = backend
        .append_exchange(history_key, &exchange)
        .and_then(|()| {
            backend.reconcile_conversation_state(history_key, &mut |stored, flag| {
                let mut messages = stored.clone();
                // Returned by the same pass that trimmed, so state and rows agree.
                let breadcrumb_present = normalize_webhook_history(&mut messages, flag);
                let unchanged = messages.len() == stored.len()
                    && messages
                        .iter()
                        .zip(&stored)
                        .all(|(a, b)| a.role == b.role && a.content == b.content);
                if !unchanged {
                    ConversationReconciliation::Replace {
                        messages,
                        breadcrumb_present,
                    }
                } else if flag != Some(breadcrumb_present) {
                    ConversationReconciliation::Amend {
                        append: None,
                        breadcrumb_present: Some(breadcrumb_present),
                    }
                } else {
                    ConversationReconciliation::Unchanged
                }
            })
        });
    if let Err(error) = written {
        ::zeroclaw_log::record!(
            ERROR,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                .with_attrs(::serde_json::json!({
                    "history_key": history_key,
                    "error": format!("{}", error),
                })),
            &format!("Failed to persist webhook transcript for {history_key}")
        );
    }
}

/// Persist a completed turn under the session-actor lock, so two turns for the
/// same room/sender do not interleave their rows. The agent run itself stays
/// outside the lock, so a slow turn does not block a sibling message's queue
/// slot; only the (fast) durable write is serialized.
async fn persist_webhook_turn_serialized(
    state: &AppState,
    history_key: &str,
    user: &str,
    assistant: &str,
) {
    // No backend means nothing to persist; skip the lock entirely.
    if state.session_backend.is_none() {
        return;
    }
    let _guard = match state.session_queue.acquire(history_key).await {
        Ok(guard) => guard,
        Err(error) => {
            // A reply is about to be delivered but its transcript write was
            // refused; log at ERROR so the audit gap is not silent.
            ::zeroclaw_log::record!(
                ERROR,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(::serde_json::json!({
                        "history_key": history_key,
                        "error": format!("{}", error),
                    })),
                &format!(
                    "Webhook transcript write not admitted for {history_key}; turn not persisted"
                )
            );
            return;
        }
    };
    persist_webhook_turn(
        state.session_backend.as_deref(),
        history_key,
        user,
        assistant,
    );
}

/// One verified message through the shared gateway-webhook dispatch helper.
#[cfg(any(
    feature = "channel-linq",
    feature = "channel-sendblue",
    feature = "channel-nextcloud",
    feature = "channel-whatsapp-cloud"
))]
async fn process_verified_message(
    state: &AppState,
    spec: &'static WebhookAdapterSpec,
    alias: &str,
    channel: &dyn Channel,
    memory_key: fn(&ChannelMessage) -> String,
    agent_override: Option<&str>,
    #[cfg(test)] suppress_reply_send: bool,
    msg: &ChannelMessage,
) {
    ::zeroclaw_log::record!(
        INFO,
        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note).with_attrs(
            ::serde_json::json!({
                "channel": spec.channel,
                "alias": alias,
                "sender": msg.sender,
                "content": msg.content,
            })
        ),
        "inbound webhook message"
    );

    let session_id = match spec
        .session_key
        .expect("authenticated dispatch adapters define a session-key policy")
    {
        #[cfg(any(feature = "channel-nextcloud", feature = "channel-whatsapp-cloud"))]
        SessionKeyPolicy::ChannelSender => sender_session_id(spec.channel, msg),
        #[cfg(any(feature = "channel-linq", feature = "channel-sendblue"))]
        SessionKeyPolicy::AliasSenderSanitized => {
            let channel_ref = format!("{}.{}", spec.channel, alias);
            zeroclaw_api::session_keys::sanitize_session_key(&sender_session_id(&channel_ref, msg))
        }
    };

    // The conversation transcript is room-scoped (the orchestrator's canonical
    // key), distinct from the per-sender `session_id` used for memory autosave:
    // two rooms from the same sender must not share a transcript.
    let history_key = zeroclaw_channels::orchestrator::conversation_history_key(msg);

    // Load the prior conversation transcript for this room/sender so the turn
    // continues the conversation instead of starting a one-shot prompt. Fail
    // closed: an unreadable transcript aborts before the agent runs or
    // anything is persisted, rather than appending to durable state we could
    // not see.
    let prior_history = match load_webhook_history(state.session_backend.as_deref(), &history_key) {
        Ok(WebhookHistory {
            messages,
            has_marker,
        }) => zeroclaw_runtime::agent::loop_::PriorHistory {
            messages,
            has_trim_breadcrumb: has_marker,
        },
        Err(_) => return,
    };

    if state.auto_save && !zeroclaw_memory::should_skip_autosave_content(&msg.content) {
        let key = memory_key(msg);
        let _ = state
            .mem
            .store(
                &key,
                &msg.content,
                MemoryCategory::Conversation,
                Some(&session_id),
            )
            .await;
    }

    match Box::pin(run_gateway_chat_with_tools(
        state,
        &msg.content,
        Some(&session_id),
        agent_override,
        Some(&history_key),
        prior_history,
    ))
    .await
    {
        Ok(GatewayChatOutcome { response, .. }) => {
            // Persist this turn (user + assistant) under the session lock, so
            // the next message reloads it as conversation history and a
            // concurrent turn's write is not overwritten.
            persist_webhook_turn_serialized(state, &history_key, &msg.content, &response).await;
            #[cfg(test)]
            if suppress_reply_send {
                return;
            }
            if let Err(e) = channel
                .send(&SendMessage::new(response, &msg.reply_target))
                .await
            {
                ::zeroclaw_log::record!(
                    ERROR,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                        .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                        .with_attrs(::serde_json::json!({
                            "channel": spec.channel,
                            "error": format!("{}", e),
                        })),
                    &format!("Failed to send {} reply", spec.display_name)
                );
            }
        }
        Err(e) => {
            let reply = if is_needs_quickstart_err(&e) {
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                        .with_outcome(::zeroclaw_log::EventOutcome::Unknown),
                    &format!(
                        "{} chat refused: gateway has no model configured; visit /quickstart",
                        spec.display_name
                    )
                );
                needs_quickstart_channel_reply()
            } else {
                ::zeroclaw_log::record!(
                    ERROR,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                        .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                        .with_attrs(::serde_json::json!({
                            "channel": spec.channel,
                            "error": format!("{}", e),
                        })),
                    "LLM error"
                );
                "Sorry, I couldn't process your message right now.".to_string()
            };
            #[cfg(test)]
            if suppress_reply_send {
                return;
            }
            let _ = channel
                .send(&SendMessage::new(reply, &msg.reply_target))
                .await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(feature = "channel-linq")]
    use std::cell::Cell;

    #[cfg(feature = "channel-linq")]
    fn header_map(pairs: &[(&'static str, &str)]) -> HeaderMap {
        let mut headers = HeaderMap::new();
        for (name, value) in pairs {
            headers.insert(
                axum::http::HeaderName::from_static(name),
                axum::http::HeaderValue::from_str(value).expect("test header value"),
            );
        }
        headers
    }

    #[test]
    #[cfg(feature = "channel-linq")]
    fn missing_credential_refuses_before_running_the_verifier() {
        let verifier_ran = Cell::new(false);
        let result = authenticate(
            &LINQ_WEBHOOK,
            "default",
            None,
            &HeaderMap::new(),
            Bytes::from_static(b"{}"),
            |_, _, _| {
                verifier_ran.set(true);
                true
            },
        );
        assert!(matches!(result, Err(IngressRefusal::MissingCredential)));
        assert!(
            !verifier_ran.get(),
            "verifier must not run without a resolved credential"
        );
    }

    #[test]
    #[cfg(feature = "channel-linq")]
    fn blank_credential_refuses_before_running_the_verifier() {
        let verifier_ran = Cell::new(false);
        let result = authenticate(
            &LINQ_WEBHOOK,
            "default",
            Some("   "),
            &HeaderMap::new(),
            Bytes::from_static(b"{}"),
            |_, _, _| {
                verifier_ran.set(true);
                true
            },
        );
        assert!(matches!(result, Err(IngressRefusal::MissingCredential)));
        assert!(
            !verifier_ran.get(),
            "a blank credential is not a credential"
        );
    }

    #[test]
    #[cfg(feature = "channel-linq")]
    fn failed_verification_refuses() {
        let result = authenticate(
            &LINQ_WEBHOOK,
            "default",
            Some("secret"),
            &HeaderMap::new(),
            Bytes::from_static(b"{}"),
            |_, _, _| false,
        );
        assert!(matches!(result, Err(IngressRefusal::InvalidSignature)));
    }

    #[test]
    #[cfg(feature = "channel-linq")]
    fn successful_verification_mints_a_proof_carrying_the_verified_bytes() {
        let body = Bytes::from_static(b"{\"payload\":1}");
        let observed = Cell::new(0usize);
        let verified = authenticate(
            &LINQ_WEBHOOK,
            "work",
            Some(" secret "),
            &header_map(&[("x-webhook-signature", "sha256=abc")]),
            body.clone(),
            |secret, headers, bytes| {
                observed.set(bytes.len());
                assert_eq!(secret, "secret", "credential reaches the verifier trimmed");
                assert!(headers.get("x-webhook-signature").is_some());
                true
            },
        )
        .expect("verification succeeded");
        assert_eq!(observed.get(), body.len());
        let parsed = verified
            .parse_messages(|bytes| {
                assert_eq!(
                    bytes,
                    body.as_ref(),
                    "the parser must receive exactly the bytes the verifier saw"
                );
                Ok::<_, ()>(Vec::new())
            })
            .expect("verified bytes should parse");
        assert!(parsed.is_empty());
    }

    #[test]
    #[cfg(feature = "channel-linq")]
    #[should_panic(expected = "not in MESSAGE_DISPATCHING_WEBHOOKS")]
    fn unregistered_specs_cannot_mint_proofs() {
        static ROGUE: WebhookAdapterSpec = WebhookAdapterSpec {
            channel: "rogue",
            display_name: "Rogue",
            credential: CredentialPolicy::Required { display: "secret" },
            signature_header: None,
            session_key: Some(SessionKeyPolicy::AliasSenderSanitized),
            dispatch_routes: &["/rogue"],
        };
        let _ = authenticate(
            &ROGUE,
            "default",
            Some("secret"),
            &HeaderMap::new(),
            Bytes::new(),
            |_, _, _| true,
        );
    }

    #[test]
    #[cfg(all(feature = "channel-linq", feature = "channel-nextcloud"))]
    fn refusal_responses_are_401_and_never_echo_request_material() {
        let (status, Json(body)) =
            IngressRefusal::MissingCredential.into_response(&NEXTCLOUD_TALK_WEBHOOK);
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(
            body["error"],
            "nextcloud_talk: no bot secret configured; refusing to accept an unverified webhook"
        );

        let (status, Json(body)) = IngressRefusal::InvalidSignature.into_response(&LINQ_WEBHOOK);
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(body["error"], "Invalid signature");
    }

    #[test]
    fn webhook_history_roundtrips_through_the_session_backend() {
        let dir = tempfile::tempdir().expect("webhook history temp dir");
        let backend: Arc<dyn zeroclaw_infra::session_backend::SessionBackend> = Arc::new(
            zeroclaw_infra::session_sqlite::SqliteSessionBackend::new(dir.path())
                .expect("sqlite session backend"),
        );
        let key = "nextcloud_talk.default_room-token-123_alice";

        // First turn starts from an empty transcript.
        persist_webhook_turn(
            Some(backend.as_ref()),
            key,
            "List SOPs",
            "Only one SOP: update-triage",
        );

        // Second turn reloads the first and appends its own exchange.
        let prior = load_webhook_history(Some(backend.as_ref()), key)
            .expect("load webhook history")
            .messages;
        assert_eq!(prior.len(), 2, "the first turn must reload as two messages");
        assert!(
            !is_trim_breadcrumb(&prior[0]),
            "no trimming has happened yet"
        );
        persist_webhook_turn(
            Some(backend.as_ref()),
            key,
            "Can you run it",
            "Running update-triage",
        );

        let loaded = load_webhook_history(Some(backend.as_ref()), key)
            .expect("load webhook history")
            .messages;
        assert_eq!(loaded.len(), 4, "the transcript must keep every turn");
        assert!(!is_trim_breadcrumb(&loaded[0]));
        assert_eq!(loaded[0].role, "user");
        assert_eq!(loaded[0].content, "List SOPs");
        assert_eq!(loaded[1].role, "assistant");
        assert_eq!(loaded[1].content, "Only one SOP: update-triage");
        assert_eq!(loaded[2].role, "user");
        assert_eq!(loaded[2].content, "Can you run it");
        assert_eq!(loaded[3].role, "assistant");
        assert_eq!(loaded[3].content, "Running update-triage");
    }

    /// Appends through a second handle right after the exchange lands, before
    /// the transcript is capped, the way `sessions_send` does.
    struct SendsAfterExchange {
        inner: zeroclaw_infra::session_sqlite::SqliteSessionBackend,
        other: zeroclaw_infra::session_sqlite::SqliteSessionBackend,
    }

    impl zeroclaw_infra::session_backend::SessionBackend for SendsAfterExchange {
        fn load(&self, key: &str) -> Vec<zeroclaw_providers::ChatMessage> {
            zeroclaw_infra::session_backend::SessionBackend::load(&self.inner, key)
        }
        fn append(
            &self,
            key: &str,
            message: &zeroclaw_providers::ChatMessage,
        ) -> std::io::Result<()> {
            zeroclaw_infra::session_backend::SessionBackend::append(&self.inner, key, message)
        }
        fn remove_last(&self, key: &str) -> std::io::Result<bool> {
            zeroclaw_infra::session_backend::SessionBackend::remove_last(&self.inner, key)
        }
        fn list_sessions(&self) -> Vec<String> {
            Vec::new()
        }
        fn append_exchange(
            &self,
            key: &str,
            messages: &[zeroclaw_providers::ChatMessage],
        ) -> std::io::Result<()> {
            self.inner.append_exchange(key, messages)?;
            self.other.append(
                key,
                &zeroclaw_providers::ChatMessage::user("sent after the exchange"),
            )
        }
        fn reconcile_conversation_state(
            &self,
            key: &str,
            decide: &mut zeroclaw_infra::session_backend::ConversationDecision<'_>,
        ) -> std::io::Result<()> {
            zeroclaw_infra::session_backend::SessionBackend::reconcile_conversation_state(
                &self.inner,
                key,
                decide,
            )
        }
    }

    #[test]
    fn a_webhook_turn_keeps_rows_another_writer_appended() {
        use zeroclaw_infra::session_backend::SessionBackend;
        let dir = tempfile::tempdir().expect("webhook history temp dir");
        let open = || {
            zeroclaw_infra::session_sqlite::SqliteSessionBackend::new(dir.path())
                .expect("sqlite session backend")
        };
        let backend = SendsAfterExchange {
            inner: open(),
            other: open(),
        };
        let key = "webhook_kept";
        // Lands while the agent is still running, before the turn is persisted.
        backend
            .append(
                key,
                &zeroclaw_providers::ChatMessage::user("sent during the run"),
            )
            .unwrap();

        persist_webhook_turn(Some(&backend), key, "asked", "answered");

        let stored: Vec<String> = SessionBackend::load(&backend, key)
            .into_iter()
            .map(|message| message.content)
            .collect();
        assert_eq!(
            stored,
            [
                "sent during the run",
                "asked",
                "answered",
                "sent after the exchange"
            ]
        );
    }

    #[test]
    fn a_capped_webhook_transcript_never_opens_on_a_reply() {
        let dir = tempfile::tempdir().expect("webhook history temp dir");
        let backend = zeroclaw_infra::session_sqlite::SqliteSessionBackend::new(dir.path())
            .expect("sqlite session backend");
        let cap = zeroclaw_channels::orchestrator::MAX_CHANNEL_HISTORY;
        let key = "webhook_odd";
        // One extra row from another writer breaks the pairing the cap counts.
        zeroclaw_infra::session_backend::SessionBackend::append(
            &backend,
            key,
            &zeroclaw_providers::ChatMessage::user("sent by another agent"),
        )
        .unwrap();

        for i in 0..(cap + 4) {
            persist_webhook_turn(
                Some(&backend),
                key,
                &format!("turn {i}"),
                &format!("reply {i}"),
            );
            let loaded = load_webhook_history(Some(&backend), key)
                .expect("load webhook history")
                .messages;
            let first = usize::from(loaded.first().is_some_and(is_trim_breadcrumb));
            assert_eq!(loaded[first].role, "user", "after turn {i}");
            assert!(loaded.len() <= cap, "after turn {i}");
        }
    }

    #[test]
    fn webhook_history_caps_growth_and_records_a_breadcrumb() {
        let dir = tempfile::tempdir().expect("webhook history temp dir");
        let backend: Arc<dyn zeroclaw_infra::session_backend::SessionBackend> = Arc::new(
            zeroclaw_infra::session_sqlite::SqliteSessionBackend::new(dir.path())
                .expect("sqlite session backend"),
        );
        let key = "nextcloud_talk.default_room-token-123_alice";
        let cap = zeroclaw_channels::orchestrator::MAX_CHANNEL_HISTORY;

        for i in 0..(cap + 10) {
            persist_webhook_turn(
                Some(backend.as_ref()),
                key,
                &format!("turn {i}"),
                &format!("reply {i}"),
            );
        }

        let loaded = load_webhook_history(Some(backend.as_ref()), key)
            .expect("load webhook history")
            .messages;
        assert!(
            is_trim_breadcrumb(&loaded[0]),
            "the breadcrumb must lead the trimmed transcript"
        );
        assert!(
            loaded.len() <= cap,
            "the durable transcript must not exceed the history budget of {cap}, got {}",
            loaded.len()
        );
        // The most recent turn survives; the oldest were dropped by the cap.
        assert_eq!(loaded.last().unwrap().content, format!("reply {}", cap + 9));
    }

    #[test]
    fn webhook_history_reconciles_a_missing_breadcrumb_from_the_flag() {
        let dir = tempfile::tempdir().expect("webhook history temp dir");
        let backend: Arc<dyn zeroclaw_infra::session_backend::SessionBackend> = Arc::new(
            zeroclaw_infra::session_sqlite::SqliteSessionBackend::new(dir.path())
                .expect("sqlite session backend"),
        );
        let key = "nextcloud_talk.default_room-token-123_alice";
        // A transcript with no leading crumb but a provenance flag claiming one
        // (a metadata/transcript split): load must reconcile the marker in.
        backend
            .append(key, &zeroclaw_providers::ChatMessage::user("turn 1"))
            .unwrap();
        backend
            .append(key, &zeroclaw_providers::ChatMessage::assistant("reply 1"))
            .unwrap();
        backend.set_session_trim_breadcrumb(key, true).unwrap();

        let loaded = load_webhook_history(Some(backend.as_ref()), key)
            .expect("load webhook history")
            .messages;
        assert!(
            is_trim_breadcrumb(&loaded[0]),
            "the durable flag must reconcile a missing leading crumb"
        );
        assert_eq!(loaded[1].content, "turn 1");
        assert_eq!(loaded[2].content, "reply 1");
    }

    #[test]
    fn webhook_history_does_not_trim_an_at_cap_transcript_without_a_crumb() {
        let cap = zeroclaw_channels::orchestrator::MAX_CHANNEL_HISTORY;
        // Exactly `cap` messages (cap / 2 whole turns), no breadcrumb: trimming
        // must not fabricate a crumb or drop anything, since cap <= cap.
        let mut transcript = Vec::new();
        for i in 0..(cap / 2) {
            transcript.push(zeroclaw_providers::ChatMessage::user(format!("turn {i}")));
            transcript.push(zeroclaw_providers::ChatMessage::assistant(format!(
                "reply {i}"
            )));
        }
        trim_webhook_transcript(&mut transcript, false);
        assert_eq!(
            transcript.len(),
            cap,
            "an at-cap transcript must not be trimmed"
        );
        assert!(!is_trim_breadcrumb(&transcript[0]));
        assert_eq!(transcript[0].content, "turn 0");
        assert_eq!(
            transcript.last().unwrap().content,
            format!("reply {}", cap / 2 - 1)
        );
    }

    #[test]
    fn webhook_history_does_not_fabricate_a_crumb_on_an_empty_session() {
        let dir = tempfile::tempdir().expect("webhook history temp dir");
        let backend: Arc<dyn zeroclaw_infra::session_backend::SessionBackend> = Arc::new(
            zeroclaw_infra::session_sqlite::SqliteSessionBackend::new(dir.path())
                .expect("sqlite session backend"),
        );
        let key = "nextcloud_talk.default_room-token-123_alice";
        // A provenance flag with no transcript behind it must not turn into a
        // lone synthetic breadcrumb.
        backend.set_session_trim_breadcrumb(key, true).unwrap();

        let loaded = load_webhook_history(Some(backend.as_ref()), key)
            .expect("load webhook history")
            .messages;
        assert!(
            loaded.is_empty(),
            "an empty session must not fabricate a crumb"
        );
    }

    #[test]
    fn webhook_history_sanitizes_roles_and_a_leading_orphan() {
        let dir = tempfile::tempdir().expect("webhook history temp dir");
        let backend: Arc<dyn zeroclaw_infra::session_backend::SessionBackend> = Arc::new(
            zeroclaw_infra::session_sqlite::SqliteSessionBackend::new(dir.path())
                .expect("sqlite session backend"),
        );
        let key = "nextcloud_talk.default_room-token-123_alice";
        // A tampered/legacy transcript: a leading orphaned assistant and a stray
        // system row must not leak into the restored context.
        backend
            .append(key, &zeroclaw_providers::ChatMessage::assistant("orphan"))
            .unwrap();
        backend
            .append(key, &zeroclaw_providers::ChatMessage::user("turn 1"))
            .unwrap();
        backend
            .append(
                key,
                &zeroclaw_providers::ChatMessage::system("SHOULD NOT LEAK"),
            )
            .unwrap();
        backend
            .append(key, &zeroclaw_providers::ChatMessage::assistant("reply 1"))
            .unwrap();

        let loaded = load_webhook_history(Some(backend.as_ref()), key)
            .expect("load webhook history")
            .messages;
        assert_eq!(
            loaded.len(),
            2,
            "system rows and a leading orphan must be dropped"
        );
        assert_eq!(loaded[0].role, "user");
        assert_eq!(loaded[0].content, "turn 1");
        assert_eq!(loaded[1].role, "assistant");
        assert_eq!(loaded[1].content, "reply 1");
    }

    // The recorded trim state, not a row's text, says whether a row is the
    // synthetic trim marker. A user can send the notice text as a real message.

    use zeroclaw_infra::session_backend::SessionBackend;

    const NOTICE: &str = zeroclaw_runtime::agent::history::HISTORY_TRIM_BREADCRUMB_CANONICAL;

    /// Runs `check` once per built-in backend, each on its own empty directory.
    fn on_each_backend(check: impl Fn(&dyn SessionBackend, &str)) {
        let dir = tempfile::tempdir().expect("webhook history temp dir");
        let sqlite = zeroclaw_infra::session_sqlite::SqliteSessionBackend::new(dir.path())
            .expect("sqlite session backend");
        check(&sqlite, "sqlite");
        let dir = tempfile::tempdir().expect("webhook history temp dir");
        let jsonl = zeroclaw_infra::session_store::SessionStore::new(dir.path())
            .expect("jsonl session store");
        check(&jsonl, "jsonl");
    }

    fn stored_texts(backend: &dyn SessionBackend, key: &str) -> Vec<String> {
        backend
            .try_load(key)
            .expect("stored rows")
            .into_iter()
            .map(|message| message.content)
            .collect()
    }

    fn loaded_rows(
        backend: &dyn SessionBackend,
        key: &str,
    ) -> Vec<zeroclaw_providers::ChatMessage> {
        load_webhook_history(Some(backend), key)
            .expect("load webhook history")
            .messages
    }

    fn loaded_texts(backend: &dyn SessionBackend, key: &str) -> Vec<String> {
        loaded_rows(backend, key)
            .into_iter()
            .map(|message| message.content)
            .collect()
    }

    fn recorded_state(backend: &dyn SessionBackend, key: &str) -> Option<bool> {
        backend
            .get_session_trim_breadcrumb(key)
            .expect("recorded trim state")
    }

    #[test]
    fn a_first_turn_that_equals_the_trim_notice_keeps_its_reply() {
        on_each_backend(|backend, label| {
            let key = "webhook_notice_first";
            persist_webhook_turn(Some(backend), key, NOTICE, "the answer");

            assert_eq!(
                stored_texts(backend, key),
                [NOTICE, "the answer"],
                "{label}: stored rows"
            );
            assert_eq!(recorded_state(backend, key), Some(false), "{label}: state");
            assert_eq!(
                loaded_texts(backend, key),
                [NOTICE, "the answer"],
                "{label}: reloaded pair"
            );

            persist_webhook_turn(Some(backend), key, "and now?", "sure");
            let all = [NOTICE, "the answer", "and now?", "sure"];
            assert_eq!(
                stored_texts(backend, key),
                all,
                "{label}: after a follow-up"
            );
            assert_eq!(loaded_texts(backend, key), all, "{label}: reloaded");
            assert_eq!(recorded_state(backend, key), Some(false), "{label}: state");
        });
    }

    #[test]
    fn a_recorded_no_marker_state_keeps_a_first_message_equal_to_the_notice() {
        on_each_backend(|backend, label| {
            let key = "webhook_recorded_false";
            backend
                .append(key, &zeroclaw_providers::ChatMessage::user(NOTICE))
                .unwrap();
            backend
                .append(key, &zeroclaw_providers::ChatMessage::assistant("reply"))
                .unwrap();
            backend.set_session_trim_breadcrumb(key, false).unwrap();

            assert_eq!(loaded_texts(backend, key), [NOTICE, "reply"], "{label}");
            assert_eq!(
                stored_texts(backend, key),
                [NOTICE, "reply"],
                "{label}: a load writes nothing"
            );
        });
    }

    #[test]
    fn a_transcript_stored_with_the_wrong_state_keeps_its_reply() {
        on_each_backend(|backend, label| {
            // The shape an earlier version stored for a first turn equal to the
            // notice: the user's row, its reply, and a recorded marker.
            let key = "webhook_stored_true";
            backend
                .append(key, &zeroclaw_providers::ChatMessage::user(NOTICE))
                .unwrap();
            backend
                .append(key, &zeroclaw_providers::ChatMessage::assistant("reply"))
                .unwrap();
            backend.set_session_trim_breadcrumb(key, true).unwrap();

            assert_eq!(
                loaded_texts(backend, key),
                [NOTICE, "reply"],
                "{label}: load"
            );

            persist_webhook_turn(Some(backend), key, "next", "ok");
            assert_eq!(
                stored_texts(backend, key),
                [NOTICE, "reply", "next", "ok"],
                "{label}: after a turn"
            );
        });
    }

    #[test]
    fn a_leading_orphan_does_not_turn_the_next_row_into_a_marker() {
        on_each_backend(|backend, label| {
            let key = "webhook_orphan_then_notice";
            backend
                .append(key, &zeroclaw_providers::ChatMessage::assistant("orphan"))
                .unwrap();
            backend
                .append(key, &zeroclaw_providers::ChatMessage::user(NOTICE))
                .unwrap();
            backend
                .append(key, &zeroclaw_providers::ChatMessage::assistant("reply"))
                .unwrap();

            assert_eq!(
                loaded_texts(backend, key),
                [NOTICE, "reply"],
                "{label}: load"
            );

            persist_webhook_turn(Some(backend), key, "q", "a");
            assert_eq!(
                stored_texts(backend, key),
                [NOTICE, "reply", "q", "a"],
                "{label}: stored"
            );
            assert_eq!(recorded_state(backend, key), Some(false), "{label}: state");
        });
    }

    #[test]
    fn a_marker_with_no_recorded_state_is_an_ordinary_row_and_nothing_is_lost() {
        on_each_backend(|backend, label| {
            // An unset state means no synthetic marker (the backend contract).
            let key = "webhook_unset_state";
            backend
                .append(key, &zeroclaw_runtime::agent::history_trim::breadcrumb())
                .unwrap();
            backend
                .append(key, &zeroclaw_providers::ChatMessage::user("q"))
                .unwrap();
            backend
                .append(key, &zeroclaw_providers::ChatMessage::assistant("a"))
                .unwrap();

            assert_eq!(
                loaded_texts(backend, key),
                [NOTICE, "q", "a"],
                "{label}: load"
            );

            persist_webhook_turn(Some(backend), key, "q2", "a2");
            assert_eq!(
                stored_texts(backend, key),
                [NOTICE, "q", "a", "q2", "a2"],
                "{label}: stored"
            );
            assert_eq!(recorded_state(backend, key), Some(false), "{label}: state");
        });
    }

    #[test]
    fn a_conversation_that_opened_with_the_notice_trims_to_one_marker_and_no_orphan() {
        on_each_backend(|backend, label| {
            let key = "webhook_notice_then_cap";
            let cap = zeroclaw_channels::orchestrator::MAX_CHANNEL_HISTORY;
            persist_webhook_turn(Some(backend), key, NOTICE, "first answer");
            for i in 0..(cap + 2) {
                persist_webhook_turn(
                    Some(backend),
                    key,
                    &format!("turn {i}"),
                    &format!("reply {i}"),
                );
            }

            let rows = loaded_rows(backend, key);
            assert!(rows.len() <= cap, "{label}: within the budget");
            assert_eq!(rows[0].content, NOTICE, "{label}: the marker leads");
            assert_eq!(
                rows[1].role, "user",
                "{label}: no reply right after the marker"
            );
            assert_eq!(
                rows.iter().filter(|row| row.content == NOTICE).count(),
                1,
                "{label}: exactly one row reads as the notice"
            );
            assert_eq!(recorded_state(backend, key), Some(true), "{label}: state");
            assert_eq!(
                rows.last().unwrap().content,
                format!("reply {}", cap + 1),
                "{label}: newest row"
            );
        });
    }

    #[test]
    fn an_ordinary_conversation_past_the_cap_records_one_marker_on_each_backend() {
        on_each_backend(|backend, label| {
            let key = "webhook_cap_both_backends";
            let cap = zeroclaw_channels::orchestrator::MAX_CHANNEL_HISTORY;
            for i in 0..(cap + 10) {
                persist_webhook_turn(
                    Some(backend),
                    key,
                    &format!("turn {i}"),
                    &format!("reply {i}"),
                );
            }

            let rows = loaded_rows(backend, key);
            assert_eq!(rows[0].content, NOTICE, "{label}: the marker leads");
            assert!(rows.len() <= cap, "{label}: within the budget");
            assert_eq!(rows[1].role, "user", "{label}: opens on a user turn");
            assert_eq!(recorded_state(backend, key), Some(true), "{label}: state");
            assert_eq!(
                rows.last().unwrap().content,
                format!("reply {}", cap + 9),
                "{label}: newest row"
            );
        });
    }

    #[test]
    fn an_odd_row_count_past_the_cap_never_leaves_a_reply_after_the_marker() {
        on_each_backend(|backend, label| {
            let key = "webhook_odd_both_backends";
            let cap = zeroclaw_channels::orchestrator::MAX_CHANNEL_HISTORY;
            backend
                .append(
                    key,
                    &zeroclaw_providers::ChatMessage::user("sent by another agent"),
                )
                .unwrap();
            for i in 0..(cap + 4) {
                persist_webhook_turn(
                    Some(backend),
                    key,
                    &format!("turn {i}"),
                    &format!("reply {i}"),
                );
                let rows = loaded_rows(backend, key);
                let marked =
                    rows[0].content == NOTICE && recorded_state(backend, key) == Some(true);
                let first = usize::from(marked);
                assert_eq!(rows[first].role, "user", "{label}: after turn {i}");
                assert!(rows.len() <= cap, "{label}: after turn {i}");
            }
        });
    }

    #[test]
    fn rows_another_handle_wrote_survive_a_turn_that_opened_with_the_notice() {
        let dir = tempfile::tempdir().expect("webhook history temp dir");
        let open = || {
            zeroclaw_infra::session_sqlite::SqliteSessionBackend::new(dir.path())
                .expect("sqlite session backend")
        };
        let (turns, other) = (open(), open());
        let key = "webhook_notice_other_writer";

        persist_webhook_turn(Some(&turns), key, NOTICE, "a1");
        other
            .append(
                key,
                &zeroclaw_providers::ChatMessage::user("sent by another agent"),
            )
            .unwrap();
        persist_webhook_turn(Some(&turns), key, "q", "a");

        assert_eq!(
            stored_texts(&turns, key),
            [NOTICE, "a1", "sent by another agent", "q", "a"]
        );
    }

    #[test]
    fn conversation_history_key_isolates_rooms_for_the_same_sender() {
        // The webhook path keys durable history on the orchestrator's canonical
        // room-scoped key; two rooms from the same sender must never collide.
        let message = |room: &str| zeroclaw_api::channel::ChannelMessage {
            channel: "nextcloud_talk".to_string(),
            channel_alias: Some("default".to_string()),
            sender: "alice".to_string(),
            reply_target: room.to_string(),
            ..Default::default()
        };
        let room_a = zeroclaw_channels::orchestrator::conversation_history_key(&message("room-a"));
        let room_b = zeroclaw_channels::orchestrator::conversation_history_key(&message("room-b"));
        assert_ne!(
            room_a, room_b,
            "two rooms from the same sender must not share a transcript"
        );
    }

    struct FailingLoadBackend;
    impl zeroclaw_infra::session_backend::SessionBackend for FailingLoadBackend {
        fn load(&self, _session_key: &str) -> Vec<zeroclaw_providers::ChatMessage> {
            Vec::new()
        }
        fn try_load(
            &self,
            _session_key: &str,
        ) -> std::io::Result<Vec<zeroclaw_providers::ChatMessage>> {
            Err(std::io::Error::other("synthetic load failure"))
        }
        fn append(
            &self,
            _session_key: &str,
            _message: &zeroclaw_providers::ChatMessage,
        ) -> std::io::Result<()> {
            Ok(())
        }
        fn remove_last(&self, _session_key: &str) -> std::io::Result<bool> {
            Ok(false)
        }
        fn list_sessions(&self) -> Vec<String> {
            Vec::new()
        }
    }

    struct FailingFlagBackend;
    impl zeroclaw_infra::session_backend::SessionBackend for FailingFlagBackend {
        fn load(&self, _session_key: &str) -> Vec<zeroclaw_providers::ChatMessage> {
            Vec::new()
        }
        fn append(
            &self,
            _session_key: &str,
            _message: &zeroclaw_providers::ChatMessage,
        ) -> std::io::Result<()> {
            Ok(())
        }
        fn remove_last(&self, _session_key: &str) -> std::io::Result<bool> {
            Ok(false)
        }
        fn list_sessions(&self) -> Vec<String> {
            Vec::new()
        }
        fn get_session_trim_breadcrumb(&self, _session_key: &str) -> std::io::Result<Option<bool>> {
            Err(std::io::Error::other("synthetic provenance failure"))
        }
    }

    #[test]
    fn webhook_history_fails_closed_on_read_errors() {
        assert!(
            load_webhook_history(Some(&FailingLoadBackend), "k").is_err(),
            "a transcript read error must fail closed"
        );
        assert!(
            load_webhook_history(Some(&FailingFlagBackend), "k").is_err(),
            "a provenance read error must fail closed"
        );
    }

    // ── Drift guards ──────────────────────────────────────────────────────
    //
    // The registry above is the canonical owner of the webhook ingress
    // surface. These tests derive the allowed gateway route table and the
    // allowed agent-dispatch callsites from it, so a new webhook route or a
    // handler that bypasses the funnel fails loudly here instead of shipping
    // as an unauthenticated dispatch path.

    /// Channel webhook routes that intentionally do not dispatch inbound
    /// messages and therefore sit outside the authenticated-ingress
    /// contract. Every entry needs a reason a reviewer can check.
    const NON_DISPATCHING_WEBHOOK_ROUTES: &[(&str, &str, &str)] = &[
        #[cfg(feature = "channel-whatsapp-cloud")]
        (
            "/whatsapp",
            "get",
            "Meta webhook verification challenge echo; dispatches nothing",
        ),
        #[cfg(feature = "channel-whatsapp-cloud")]
        (
            "/whatsapp/{alias}",
            "get",
            "Meta webhook verification challenge echo; dispatches nothing",
        ),
        #[cfg(feature = "channel-email")]
        (
            "/webhook/gmail",
            "post",
            "poll trigger: the envelope carries a numeric history cursor, \
             never dispatchable content; mail is fetched with operator \
             credentials and sender-allowlisted",
        ),
    ];

    /// Extract `(path, method)` pairs from every `.route("...", method(...))`
    /// registration in a router-construction source region.
    fn parse_routes(region: &str) -> Vec<(String, String)> {
        let mut routes = Vec::new();
        let mut cursor = 0;
        while let Some(found) = region[cursor..].find(".route(") {
            let after = cursor + found + ".route(".len();
            let rest = &region[after..];
            let Some(open_quote) = rest.find('"') else {
                break;
            };
            let path_start = open_quote + 1;
            let Some(path_len) = rest[path_start..].find('"') else {
                break;
            };
            let path = &rest[path_start..path_start + path_len];
            let tail = &rest[path_start + path_len..];
            let method = ["get(", "post(", "put(", "delete(", "patch("]
                .iter()
                .filter_map(|needle| tail.find(needle).map(|at| (at, *needle)))
                .min_by_key(|(at, _)| *at)
                .map(|(_, needle)| needle.trim_end_matches('(').to_string());
            let Some(method) = method else {
                break;
            };
            routes.push((path.to_string(), method));
            cursor = after;
        }
        routes
    }

    /// Whether one Cargo feature used by `optional_channel_routes` is active
    /// in this test build. Keeping this mapping separate from route paths lets
    /// the source scanner honor the route table's own `#[cfg]` ownership
    /// without introducing a second route inventory.
    fn optional_route_feature_enabled(feature: &str) -> bool {
        match feature {
            "channel-whatsapp-cloud" => cfg!(feature = "channel-whatsapp-cloud"),
            "channel-linq" => cfg!(feature = "channel-linq"),
            "channel-sendblue" => cfg!(feature = "channel-sendblue"),
            "channel-nextcloud" => cfg!(feature = "channel-nextcloud"),
            "channel-email" => cfg!(feature = "channel-email"),
            other => panic!(
                "optional_channel_routes uses unrecognized feature {other:?}; \
                 teach the drift-guard source scanner how to evaluate it"
            ),
        }
    }

    /// Materialize only the route statements enabled in this feature build.
    /// Each `#[cfg(feature = "...")]` in `optional_channel_routes` owns the
    /// following `let router = ...;` statement.
    fn active_optional_route_source(region: &str) -> String {
        const CFG_PREFIX: &str = "#[cfg(feature = \"";
        const CFG_SUFFIX: &str = "\")]";

        let mut active = true;
        let mut inside_cfg_statement = false;
        let mut source = String::new();
        for line in region.lines() {
            let trimmed = line.trim();
            if trimmed.starts_with("#[cfg(") {
                let feature = trimmed
                    .strip_prefix(CFG_PREFIX)
                    .and_then(|value| value.strip_suffix(CFG_SUFFIX))
                    .unwrap_or_else(|| {
                        panic!(
                            "unsupported optional_channel_routes cfg {trimmed:?}; \
                             keep the drift-guard parser aligned with the route owner"
                        )
                    });
                active = optional_route_feature_enabled(feature);
                inside_cfg_statement = true;
                continue;
            }
            if active {
                source.push_str(line);
                source.push('\n');
            }
            if inside_cfg_statement && trimmed.ends_with(';') {
                active = true;
                inside_cfg_statement = false;
            }
        }
        assert!(
            !inside_cfg_statement,
            "optional_channel_routes ended inside a cfg-gated statement"
        );
        source
    }

    #[test]
    fn every_channel_webhook_route_is_classified_by_the_registry() {
        let source = include_str!("lib.rs");
        let start = source.find("fn optional_channel_routes(").expect(
            "gateway router must keep optional_channel_routes as the channel webhook route owner",
        );
        let end = source[start..]
            .find("fn sop_webhook_routes(")
            .map(|offset| start + offset)
            .expect("route owner after optional_channel_routes moved; update this drift guard");
        let region = &source[start..end];

        let all_routes = parse_routes(region);
        // Tripwire on the scanner itself: if parsing breaks, this count
        // collapses and the guard must fail rather than pass vacuously.
        assert!(
            all_routes.len() >= 9,
            "route scanner found only {} routes in optional_channel_routes; \
             the parser or the source region marker is broken",
            all_routes.len()
        );
        let found = parse_routes(&active_optional_route_source(region));

        let mut allowed: Vec<(String, String)> = Vec::new();
        for spec in MESSAGE_DISPATCHING_WEBHOOKS {
            for path in spec.dispatch_routes {
                allowed.push(((*path).to_string(), "post".to_string()));
            }
        }
        for (path, method, _reason) in NON_DISPATCHING_WEBHOOK_ROUTES {
            allowed.push(((*path).to_string(), (*method).to_string()));
        }

        for route in &found {
            assert!(
                allowed.contains(route),
                "unclassified channel webhook route {route:?}: declare it in \
                 MESSAGE_DISPATCHING_WEBHOOKS (and authenticate it) or, if it \
                 provably dispatches no inbound message, add it to \
                 NON_DISPATCHING_WEBHOOK_ROUTES with a reason"
            );
        }
        for route in &allowed {
            assert!(
                found.contains(route),
                "registry entry {route:?} has no matching route in \
                 optional_channel_routes; remove the stale entry or restore \
                 the route"
            );
        }
    }

    /// Every gateway source file that mentions the shared agent chat entry
    /// point, with the number of expected mentions. The funnel in this
    /// module is the only permitted webhook-side caller; the others are
    /// operator-authenticated surfaces with their own auth (bearer pairing
    /// for the generic webhook API, agent-card auth for agent-to-agent).
    #[test]
    fn agent_chat_dispatch_callsites_are_pinned_to_authenticated_surfaces() {
        let needle: String = ["run_gateway_chat_with_tools", "("].concat();
        let mut counts: Vec<(String, usize)> = Vec::new();
        let src_root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut stack = vec![src_root.clone()];
        while let Some(dir) = stack.pop() {
            for entry in std::fs::read_dir(&dir).expect("gateway src dir is readable") {
                let path = entry.expect("readable dir entry").path();
                if path.is_dir() {
                    stack.push(path);
                } else if path.extension().is_some_and(|ext| ext == "rs") {
                    let source = std::fs::read_to_string(&path).expect("readable source file");
                    let hits = source.match_indices(&needle).count();
                    if hits > 0 {
                        let rel = path
                            .strip_prefix(&src_root)
                            .expect("source path under src root")
                            .to_string_lossy()
                            .into_owned();
                        counts.push((rel, hits));
                    }
                }
            }
        }
        counts.sort();

        let expected: Vec<(String, usize)> = vec![
            ("a2a.rs".to_string(), 1),
            ("lib.rs".to_string(), 2),
            ("webhook_ingress.rs".to_string(), 1),
        ];
        assert_eq!(
            counts, expected,
            "agent chat dispatch callsites changed. Channel webhook handlers \
             must reach agent chat only through dispatch_verified_webhook so \
             the authenticated-ingress proof stays mandatory. If you added a \
             legitimate operator-authenticated (non channel-webhook) caller, \
             update this pinned inventory deliberately"
        );
    }

    #[test]
    fn registry_channels_are_unique_and_routes_do_not_overlap() {
        let mut channels: Vec<&str> = MESSAGE_DISPATCHING_WEBHOOKS
            .iter()
            .map(|spec| spec.channel)
            .collect();
        channels.sort_unstable();
        let mut deduped = channels.clone();
        deduped.dedup();
        assert_eq!(channels, deduped, "duplicate channel ids in the registry");

        let mut routes: Vec<&str> = MESSAGE_DISPATCHING_WEBHOOKS
            .iter()
            .flat_map(|spec| spec.dispatch_routes.iter().copied())
            .collect();
        routes.sort_unstable();
        let mut deduped = routes.clone();
        deduped.dedup();
        assert_eq!(routes, deduped, "two adapters claim the same route");
    }
}
