//! Channel component that leaves `wasi:http` requests open between polls, used
//! by the host's test of polling when a request is answered.
//!
//! The guest never blocks on a request. Each `poll-message` looks at what it
//! has open and returns at once, in one of two modes chosen by its config:
//!
//! - `held_url` and `mark_url`: the first poll opens a GET to `held_url` and
//!   keeps it. Each poll listed in `MARK_POLLS` opens a GET to `mark_url`,
//!   which tells the test server that this poll has just been made; the server
//!   never answers a mark. The poll that finds the held request answered
//!   returns one inbound message carrying its status, the value of its
//!   `x-held` header and how many polls it took.
//! - `chatter_url`: every poll opens one more GET to `chatter_url` and keeps
//!   it, so every poll causes a request that the server answers.

#[cfg(target_family = "wasm")]
mod component {
    wit_bindgen::generate!({
        path: "../../../../../wit/v0",
        world: "channel-plugin",
        features: ["plugins-wit-v0"],
    });

    use exports::zeroclaw::plugin::channel::{
        ApprovalRequest, ApprovalResponse, ChannelCapabilities, Guest as Channel, InboundMessage,
        SendMessage, WebhookRejection, WebhookRequest, WebhookResponse,
    };
    use exports::zeroclaw::plugin::plugin_info::Guest as PluginInfo;
    use zeroclaw::plugin::config::get as config_get;

    use std::cell::RefCell;

    use wasi::http::outgoing_handler;
    use wasi::http::types::{
        Fields, FutureIncomingResponse, Method, OutgoingBody, OutgoingRequest, Scheme,
    };

    /// The polls that tell the server they were made. Two in a row let the
    /// test measure one ordinary pause of the listener, between them, and
    /// know that the next pause, which is at least as long, has just begun.
    const MARK_POLLS: [u32; 2] = [4, 5];

    #[derive(Default)]
    struct State {
        held_url: Option<String>,
        mark_url: Option<String>,
        chatter_url: Option<String>,
        polls: u32,
        held: Option<FutureIncomingResponse>,
        /// Requests opened and never collected. Dropping one would cancel it.
        kept: Vec<FutureIncomingResponse>,
        delivered: bool,
    }

    thread_local! {
        // Guest globals persist across calls within one instance, which is
        // what lets a request opened in one poll be collected in a later one.
        static STATE: RefCell<State> = RefCell::new(State::default());
    }

    struct OpenRequestChannel;

    impl PluginInfo for OpenRequestChannel {
        fn plugin_name() -> String {
            "channel-open-request-fixture".to_string()
        }

        fn plugin_version() -> String {
            "0.0.0".to_string()
        }
    }

    impl Channel for OpenRequestChannel {
        fn name() -> String {
            "channel-open-request-fixture".to_string()
        }

        fn configure() -> Result<(), String> {
            let config = config_get().map_err(|_| "expected point-of-use config".to_string())?;
            STATE.with_borrow_mut(|state| {
                *state = State {
                    held_url: extract_string(&config, "held_url"),
                    mark_url: extract_string(&config, "mark_url"),
                    chatter_url: extract_string(&config, "chatter_url"),
                    ..State::default()
                };
            });
            Ok(())
        }

        fn send(_message: SendMessage) -> Result<(), String> {
            Ok(())
        }

        fn poll_message() -> Option<InboundMessage> {
            STATE.with_borrow_mut(|state| {
                state.polls += 1;

                if let Some(url) = state.chatter_url.clone() {
                    if let Ok(request) = open(&url) {
                        state.kept.push(request);
                    }
                    return None;
                }

                let held_url = state.held_url.clone()?;
                if state.delivered {
                    return None;
                }
                if state.polls == 1 {
                    return match open(&held_url) {
                        Ok(request) => {
                            state.held = Some(request);
                            None
                        }
                        Err(error) => {
                            state.delivered = true;
                            Some(inbound(format!("held:error={error}"), state.polls))
                        }
                    };
                }

                let held = state.held.as_ref()?;
                // `ready` asks without waiting, so a poll never blocks here.
                let answered = {
                    let pollable = held.subscribe();
                    pollable.ready()
                };
                if answered {
                    let outcome = match held.get() {
                        Some(Ok(Ok(response))) => {
                            let token = {
                                let headers = response.headers();
                                headers.get(&"x-held".to_string())
                            };
                            let token = token
                                .first()
                                .map(|value| String::from_utf8_lossy(value).into_owned())
                                .unwrap_or_default();
                            format!("status={} token={token}", response.status())
                        }
                        Some(Ok(Err(code))) => format!("error={code:?}"),
                        Some(Err(())) => "error=future-already-taken".to_string(),
                        None => "error=future-not-ready".to_string(),
                    };
                    state.held = None;
                    state.delivered = true;
                    return Some(inbound(format!("held:{outcome}"), state.polls));
                }

                if MARK_POLLS.contains(&state.polls)
                    && let Some(url) = state.mark_url.clone()
                    && let Ok(request) = open(&format!("{url}?poll={}", state.polls))
                {
                    state.kept.push(request);
                }
                None
            })
        }

        fn get_channel_capabilities() -> ChannelCapabilities {
            // No health check: the test measures the poll loop alone, and a
            // health ask is one more call between polls.
            ChannelCapabilities::empty()
        }

        fn health_check() -> bool {
            true
        }

        fn self_handle() -> Option<String> {
            None
        }

        fn self_addressed_mention() -> Option<String> {
            None
        }

        fn drop_self_message(_msg: InboundMessage) -> bool {
            false
        }

        fn start_typing(_recipient: String) -> Result<(), String> {
            Ok(())
        }

        fn stop_typing(_recipient: String) -> Result<(), String> {
            Ok(())
        }

        fn supports_draft_updates() -> bool {
            false
        }

        fn send_draft(_message: SendMessage) -> Result<Option<String>, String> {
            Ok(None)
        }

        fn update_draft(
            _recipient: String,
            _message_id: String,
            _text: String,
        ) -> Result<(), String> {
            Ok(())
        }

        fn update_draft_progress(
            _recipient: String,
            _message_id: String,
            _text: String,
        ) -> Result<(), String> {
            Ok(())
        }

        fn finalize_draft(
            _recipient: String,
            _message_id: String,
            _final_text: String,
        ) -> Result<(), String> {
            Ok(())
        }

        fn cancel_draft(_recipient: String, _message_id: String) -> Result<(), String> {
            Ok(())
        }

        fn supports_multi_message_streaming() -> bool {
            false
        }

        fn multi_message_delay_ms() -> u64 {
            0
        }

        fn add_reaction(
            _channel: String,
            _message_id: String,
            _emoji: String,
        ) -> Result<(), String> {
            Ok(())
        }

        fn remove_reaction(
            _channel: String,
            _message_id: String,
            _emoji: String,
        ) -> Result<(), String> {
            Ok(())
        }

        fn pin_message(_channel: String, _message_id: String) -> Result<(), String> {
            Ok(())
        }

        fn unpin_message(_channel: String, _message_id: String) -> Result<(), String> {
            Ok(())
        }

        fn redact_message(
            _channel: String,
            _message_id: String,
            _reason: Option<String>,
        ) -> Result<(), String> {
            Ok(())
        }

        fn request_approval(
            _recipient: String,
            _request: ApprovalRequest,
        ) -> Result<Option<ApprovalResponse>, String> {
            Ok(None)
        }

        fn request_choice(
            _question: String,
            _choices: Vec<String>,
            _timeout_secs: u64,
        ) -> Result<Option<String>, String> {
            Ok(None)
        }

        fn supports_free_form_ask() -> bool {
            true
        }

        // The channel WIT contract requires these exports even from a
        // component with no webhook ingress.
        fn webhook_path() -> Option<String> {
            None
        }

        fn parse_webhook(_request: WebhookRequest) -> Result<WebhookResponse, WebhookRejection> {
            Err(WebhookRejection::BadRequest("unsupported".to_string()))
        }
    }

    fn inbound(content: String, polls: u32) -> InboundMessage {
        InboundMessage {
            id: format!("poll-{polls}"),
            sender: "open-request".to_string(),
            reply_target: "open-request".to_string(),
            content: format!("{content} polls={polls}"),
            channel: "open-request".to_string(),
            channel_alias: None,
            timestamp: 0,
            thread_ts: None,
            interruption_scope_id: None,
            attachments: Vec::new(),
            subject: None,
        }
    }

    /// Open one `wasi:http` GET and return without waiting for its answer.
    fn open(url: &str) -> Result<FutureIncomingResponse, String> {
        let (scheme, rest) = split_scheme(url).ok_or_else(|| "unparsable-url".to_string())?;
        let (authority, path) = match rest.find('/') {
            Some(idx) => (&rest[..idx], &rest[idx..]),
            None => (rest, "/"),
        };

        let outgoing = OutgoingRequest::new(Fields::new());
        if outgoing.set_method(&Method::Get).is_err()
            || outgoing.set_scheme(Some(&scheme)).is_err()
            || outgoing.set_authority(Some(authority)).is_err()
            || outgoing.set_path_with_query(Some(path)).is_err()
        {
            return Err("request-setup-failed".to_string());
        }
        let body = outgoing
            .body()
            .map_err(|()| "body-unavailable".to_string())?;
        let future =
            outgoing_handler::handle(outgoing, None).map_err(|code| format!("{code:?}"))?;
        let _ = OutgoingBody::finish(body, None);
        Ok(future)
    }

    fn split_scheme(url: &str) -> Option<(Scheme, &str)> {
        if let Some(rest) = url.strip_prefix("http://") {
            Some((Scheme::Http, rest))
        } else {
            url.strip_prefix("https://")
                .map(|rest| (Scheme::Https, rest))
        }
    }

    /// Pull `"key":"value"` out of a flat JSON object. The host test controls
    /// the exact config text, so a JSON parser would add a dependency without
    /// adding coverage.
    fn extract_string(json: &str, key: &str) -> Option<String> {
        let needle = format!("\"{key}\"");
        let after_key = &json[json.find(&needle)? + needle.len()..];
        let after_colon = &after_key[after_key.find(':')? + 1..];
        let open = after_colon.find('"')?;
        let value = &after_colon[open + 1..];
        let close = value.find('"')?;
        Some(value[..close].to_string())
    }

    export!(OpenRequestChannel);
}
