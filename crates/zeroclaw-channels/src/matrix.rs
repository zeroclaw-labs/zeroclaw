//! Matrix channel using matrix-rust-sdk 0.16.

use std::{
    collections::{HashMap, HashSet},
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use anyhow::{Context as _, Result, bail};
use async_trait::async_trait;
use tokio::sync::{Mutex as TokioMutex, RwLock as TokioRwLock, mpsc, oneshot};

use matrix_sdk::{
    Client, RoomMemberships,
    ruma::{
        OwnedEventId, OwnedRoomId, OwnedUserId,
        api::client::{
            membership::invite_user::v3::{
                InvitationRecipient, InviteUserId, Request as InviteUserRequest,
            },
            room::{Visibility as MatrixVisibility, create_room::v3::Request as CreateRoomRequest},
        },
        events::{InitialStateEvent, room::encryption::RoomEncryptionEventContent},
    },
};

use zeroclaw_api::channel::{
    Channel, ChannelApprovalRequest, ChannelApprovalResponse, ChannelMessage, DraftProgress,
    DraftProgressKind, RoomCreationOptions, RoomVisibility, SendMessage,
};
use zeroclaw_config::schema::{MatrixConfig, MatrixStreamMode};
use zeroclaw_runtime::agent::loop_::DRAFT_PLACEHOLDER;

// ─── markers ───────────────────────────────────────────────────────────────
mod markers {
    //! Parse `[image:url]`, `[audio:url]`, `[video:url]`, `[file:url]`, `[voice:url]`
    //! markers from outbound text. Strips them from the body and returns the kinds
    //! + targets so the caller can upload the corresponding media.

    #[derive(Debug, Clone, PartialEq, Eq)]
    pub(super) enum MarkerKind {
        Image,
        Audio,
        Video,
        File,
        Voice,
    }

    impl MarkerKind {
        fn from_keyword(kw: &str) -> Option<Self> {
            match kw.to_ascii_lowercase().as_str() {
                "image" | "img" | "photo" => Some(Self::Image),
                "audio" => Some(Self::Audio),
                "video" => Some(Self::Video),
                "file" | "document" | "doc" => Some(Self::File),
                "voice" => Some(Self::Voice),
                _ => None,
            }
        }
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    pub(super) struct Marker {
        pub kind: MarkerKind,
        pub target: String,
    }

    /// Scan `text` for marker substrings. Returns the cleaned text and any markers.
    /// Malformed/unknown markers are left in the text untouched.
    pub(super) fn parse(text: &str) -> (String, Vec<Marker>) {
        let mut out = String::with_capacity(text.len());
        let mut markers = Vec::new();
        let mut chars = text.char_indices().peekable();

        while let Some((start, ch)) = chars.next() {
            if ch != '[' {
                out.push(ch);
                continue;
            }

            // `start` is the `char_indices` position of a one-byte `[`.
            let Some((inner, _)) = text.get(start + 1..).and_then(|rest| rest.split_once(']'))
            else {
                out.push(ch);
                continue;
            };
            if inner.contains('\n') {
                out.push(ch);
                continue;
            }
            let Some((kw, target)) = inner.split_once(':') else {
                out.push(ch);
                continue;
            };
            let target = target.trim();

            let Some(kind) = MarkerKind::from_keyword(kw) else {
                out.push(ch);
                continue;
            };
            if target.is_empty() {
                out.push(ch);
                continue;
            }

            markers.push(Marker {
                kind,
                target: target.to_string(),
            });
            let consume_until = start + 1 + inner.len() + 1;
            while let Some(&(idx, _)) = chars.peek() {
                if idx >= consume_until {
                    break;
                }
                chars.next();
            }
        }

        // Tidy whitespace left behind by stripped markers.
        let cleaned = out
            .lines()
            .map(|l| l.trim_end().to_string())
            .collect::<Vec<_>>()
            .join("\n");

        (cleaned.trim().to_string(), markers)
    }
}

// ─── mention ───────────────────────────────────────────────────────────────
mod mention {
    use matrix_sdk::ruma::{MatrixToUri, UserId};
    use ruma_html::{Html, NodeRef};

    /// Preserve a Goal command when Matrix placed an authenticated address in
    /// front of it. This deliberately accepts only a leading address that
    /// names this bot; ordinary prose containing `/goal` remains ordinary
    /// chat input.
    pub(super) fn normalize_addressed_goal_command(
        bot_user_id: &UserId,
        bot_display_name: Option<&str>,
        m_mentions_user_ids: Option<&[String]>,
        body: &str,
        formatted_html: Option<&str>,
    ) -> Option<String> {
        let body = body.trim_start();
        let command_start = goal_command_token_start(body)?;
        let (address, command) = body.split_at_checked(command_start)?;
        if address.trim().is_empty() {
            return Some(body.to_string());
        }

        // The room's mention-only gate has already run. Optional event-wide
        // metadata is not proof of a leading address, but an explicit list
        // targeting only other users must not be overridden by a plain alias.
        let targets_only_other_users = m_mentions_user_ids
            .is_some_and(|ids| !ids.is_empty() && !ids.iter().any(|id| id == bot_user_id.as_str()));
        if targets_only_other_users
            || !is_leading_bot_address(address, bot_user_id, bot_display_name, formatted_html)
        {
            return None;
        }

        Some(command.to_string())
    }

    /// Find a complete `/goal` token without imposing syntax on the address
    /// immediately before it; `is_leading_bot_address` owns that validation.
    pub(super) fn goal_command_token_start(content: &str) -> Option<usize> {
        content.match_indices('/').find_map(|(index, _)| {
            let candidate = content.get(index..)?;
            let (token, rest) = candidate.split_at_checked("/goal".len())?;
            (token.eq_ignore_ascii_case("/goal")
                && rest.chars().next().is_none_or(char::is_whitespace))
            .then_some(index)
        })
    }

    fn is_leading_bot_address(
        prefix: &str,
        bot_user_id: &UserId,
        bot_display_name: Option<&str>,
        formatted_html: Option<&str>,
    ) -> bool {
        let address = prefix.trim().trim_end_matches([':', ',']).trim();
        if address.is_empty() {
            return false;
        }

        let plain_target = explicit_plain_target(address, bot_user_id);
        if let Some(matches) = formatted_html
            .and_then(|html| leading_rich_address_matches(html, address, plain_target, bot_user_id))
        {
            return matches;
        }

        plain_target.unwrap_or_else(|| {
            bot_display_name
                .is_some_and(|name| !name.is_empty() && address.eq_ignore_ascii_case(name.trim()))
        })
    }

    // A contradictory link vetoes a display-name fallback. When both forms
    // identify a user, compare the targets, not their presentation labels.
    fn leading_rich_address_matches(
        html: &str,
        address: &str,
        plain_target: Option<bool>,
        bot_user_id: &UserId,
    ) -> Option<bool> {
        let html = Html::parse(html);
        let anchor = leading_link(&html)?;
        let element = anchor.as_element()?;
        let mentions_bot = element.attrs.borrow().iter().any(|attribute| {
            attribute.name.local.as_ref() == "href"
                && matrix_to_targets_bot(attribute.value.as_ref(), bot_user_id)
        });
        if !mentions_bot {
            return Some(false);
        }
        if let Some(matches) = plain_target {
            return Some(matches);
        }
        let mut label = String::new();
        let mut pending = vec![anchor.children()];
        while let Some(children) = pending.last_mut() {
            let Some(node) = children.next() else {
                pending.pop();
                continue;
            };
            if let Some(text) = node.as_text() {
                label.push_str(text.borrow().as_ref());
            } else if node.as_element().is_some() {
                pending.push(node.children());
            }
        }
        Some(label.trim() == address)
    }

    fn leading_link(html: &Html) -> Option<NodeRef> {
        let mut pending = vec![html.children()];
        while let Some(children) = pending.last_mut() {
            let Some(node) = children.next() else {
                pending.pop();
                continue;
            };
            if node
                .as_text()
                .is_some_and(|text| !text.borrow().trim().is_empty())
            {
                return None;
            }
            if let Some(element) = node.as_element() {
                if element.name.local.as_ref() == "a" {
                    return Some(node);
                }
                pending.push(node.children());
            }
        }
        None
    }

    fn explicit_plain_target(address: &str, bot_user_id: &UserId) -> Option<bool> {
        if let Some(url) = markdown_address_url(address) {
            return Some(matrix_to_targets_bot(url, bot_user_id));
        }
        if let Ok(user_id) = <&UserId>::try_from(address) {
            return Some(user_id == bot_user_id);
        }
        let localpart = format!("@{}", bot_user_id.localpart());
        address.eq_ignore_ascii_case(&localpart).then_some(true)
    }

    fn markdown_address_url(address: &str) -> Option<&str> {
        let (label, url) = address.strip_prefix('[')?.split_once("](")?;
        (!label.is_empty()).then_some(url.strip_suffix(')')?)
    }

    fn matrix_to_targets_bot(url: &str, bot_user_id: &UserId) -> bool {
        MatrixToUri::parse(url).is_ok_and(|uri| uri.id() == bot_user_id.matrix_to_uri().id())
    }

    pub(super) fn is_mentioned(
        bot_user_id: &UserId,
        bot_display_name: Option<&str>,
        m_mentions_user_ids: Option<&[String]>,
        body: &str,
    ) -> bool {
        if let Some(ids) = m_mentions_user_ids {
            for id in ids {
                if id == bot_user_id.as_str() {
                    return true;
                }
            }
            // Honour the explicit list when set — older clients without
            // `m.mentions` still hit the body-scan fallback below.
            if !ids.is_empty() {
                return false;
            }
        }

        let body_lc = body.to_ascii_lowercase();
        if body_lc.contains(&bot_user_id.as_str().to_ascii_lowercase()) {
            return true;
        }
        let localpart = bot_user_id.localpart().to_ascii_lowercase();
        if body_lc.contains(&format!("@{localpart}")) {
            return true;
        }
        if let Some(name) = bot_display_name
            && !name.is_empty()
        {
            let n = name.to_ascii_lowercase();
            if body_lc.contains(&n) {
                return true;
            }
        }
        false
    }

    /// Group `mention_only` admits either an explicit mention or a direct reply
    /// to a bot message (Telegram parity: replies are unambiguous intent).
    pub(super) fn admit_group_message(is_mentioned: bool, is_reply_to_bot: bool) -> bool {
        is_mentioned || is_reply_to_bot
    }

    /// True when a Matrix event JSON `sender` equals `user_id`.
    /// Production admission uses `TimelineEvent::sender()`; this helper remains
    /// for focused unit coverage of the JSON sender comparison.
    #[cfg(test)]
    pub(super) fn sender_is_user(raw_json: &str, user_id: &UserId) -> bool {
        let Ok(v) = serde_json::from_str::<serde_json::Value>(raw_json) else {
            return false;
        };
        v.get("sender").and_then(|s| s.as_str()) == Some(user_id.as_str())
    }
}

// ─── allowlist ─────────────────────────────────────────────────────────────
mod allowlist {
    pub(super) fn user_allowed(allowed_users: &[String], sender: &str) -> bool {
        crate::allowlist::is_user_allowed(
            allowed_users,
            sender,
            crate::allowlist::Match::CaseInsensitive,
        )
    }

    /// Matches a voice-peer entry against a joined member's user ID the same
    /// way the runtime matches an inbound sender: a leading `@` is optional on
    /// either side and the comparison ignores ASCII case. Without this, a group
    /// written as `alice:server` would voice ordinary replies (which the
    /// runtime resolves) but silently fail to voice proactive sends (which have
    /// to consult room membership), and a half-working config is exactly the
    /// failure this gate exists to remove.
    pub(super) fn voice_peer_matches(entry: &str, user_id: &str) -> bool {
        entry
            .trim_start_matches('@')
            .eq_ignore_ascii_case(user_id.trim_start_matches('@'))
    }

    /// Voice verdict that needs no member list: an empty voice-peer set voices
    /// nobody, and a `["*"]` set voices every room. `None` means the room's
    /// membership decides, which costs a homeserver round-trip.
    pub(super) fn voice_peers_verdict(voice_peers: &[String]) -> Option<bool> {
        if voice_peers.is_empty() {
            return Some(false);
        }
        if voice_peers.iter().any(|peer| peer == "*") {
            return Some(true);
        }
        None
    }

    fn room_entry_matches(entry: &str, room_id: &str) -> bool {
        entry == room_id || entry.eq_ignore_ascii_case(room_id)
    }

    pub(super) fn room_allowed_static(allowed_rooms: &[String], room_id: &str) -> bool {
        if allowed_rooms.is_empty() {
            return true;
        }
        allowed_rooms
            .iter()
            .any(|entry| room_entry_matches(entry, room_id))
    }

    /// `allowed_rooms` entries that match none of the `joined` room IDs.
    /// A room created through the Admin/Client API with a custom room ID has
    /// no `:server` suffix, and the inbound gate compares literally (ASCII
    /// case-insensitive), so an entry written against such a room with a
    /// suffix — or any typo — silences the channel completely. An empty
    /// allowlist allows every room, so there is nothing to validate.
    pub(super) fn unmatched_allowed_rooms(
        allowed_rooms: &[String],
        joined: &[String],
    ) -> Vec<String> {
        if allowed_rooms.is_empty() {
            return Vec::new();
        }
        allowed_rooms
            .iter()
            .filter(|entry| !joined.iter().any(|room| room_entry_matches(entry, room)))
            .cloned()
            .collect()
    }

    /// The peer list with every `*` grant removed, keeping named grants and
    /// all denies. A sender this list admits was named by the operator rather
    /// than let in by the wildcard.
    pub(super) fn named_peers(peers: &[String]) -> Vec<String> {
        peers
            .iter()
            .filter(|entry| {
                !zeroclaw_config::schema::peer_grant_identity(entry)
                    .is_some_and(zeroclaw_config::schema::peer_is_wildcard)
            })
            .cloned()
            .collect()
    }
}

mod approval_args;

// ─── approval ──────────────────────────────────────────────────────────────
mod approval {
    use rand::{Rng, RngExt};
    use zeroclaw_api::channel::{ChannelApprovalResponse, SendMessage};

    use std::collections::{HashMap, VecDeque};
    use std::sync::Arc;

    use crate::util::PendingApprovalResolution;

    // A bounded race buffer, not an audit log. Recently settled or cancelled
    // prompts still own their protocol replies, but ordinary unknown text does not.
    pub(super) const RETIRED_TOKEN_CAP: usize = 64;

    pub(super) struct Pending {
        pub sender: tokio::sync::oneshot::Sender<ChannelApprovalResponse>,
        pub destination: String,
        pub registration: Arc<()>,
        pub message_id: Option<String>,
        pub strict_session_prompt_approval: bool,
    }

    #[derive(Default)]
    pub(super) struct State {
        pub pending: HashMap<String, Pending>,
        retired: VecDeque<String>,
    }

    impl State {
        pub(super) fn register(
            &mut self,
            sender: tokio::sync::oneshot::Sender<ChannelApprovalResponse>,
            destination: String,
            registration: Arc<()>,
            strict_session_prompt_approval: bool,
            mut generate: impl FnMut() -> String,
        ) -> anyhow::Result<String> {
            for _ in 0..16 {
                let token = generate();
                if self.pending.contains_key(&token) || self.retired.contains(&token) {
                    continue;
                }
                self.pending.insert(
                    token.clone(),
                    Pending {
                        sender,
                        destination,
                        registration,
                        message_id: None,
                        strict_session_prompt_approval,
                    },
                );
                return Ok(token);
            }
            anyhow::bail!("matrix: approval token collision")
        }

        fn remember_retired(&mut self, token: String) {
            if self.retired.len() == RETIRED_TOKEN_CAP {
                self.retired.pop_front();
            }
            self.retired.push_back(token);
        }

        pub(super) fn bind(
            &mut self,
            token: &str,
            registration: &Arc<()>,
            event_id: String,
        ) -> bool {
            let Some(pending) = self.pending.get_mut(token) else {
                return false;
            };
            if !Arc::ptr_eq(&pending.registration, registration) {
                return false;
            }
            pending.message_id = Some(event_id);
            true
        }

        fn retire(&mut self, token: &str, registration: &Arc<()>) {
            if self
                .pending
                .get(token)
                .is_some_and(|pending| Arc::ptr_eq(&pending.registration, registration))
            {
                self.pending.remove(token);
                self.remember_retired(token.to_string());
            }
        }

        pub(super) fn resolve(
            &mut self,
            token: &str,
            response: ChannelApprovalResponse,
            responder_allowed: bool,
            destination: &str,
        ) -> PendingApprovalResolution {
            let Some(pending) = self.pending.get(token) else {
                return PendingApprovalResolution::NotFound;
            };
            if !responder_allowed || destination.is_empty() || pending.destination != destination {
                return PendingApprovalResolution::Rejected;
            }
            if pending.strict_session_prompt_approval
                && response == ChannelApprovalResponse::AlwaysApprove
            {
                return PendingApprovalResolution::Rejected;
            }
            let Some(pending) = self.pending.remove(token) else {
                return PendingApprovalResolution::NotFound;
            };
            self.remember_retired(token.to_string());
            if pending.sender.send(response).is_ok() {
                PendingApprovalResolution::Resolved
            } else {
                PendingApprovalResolution::ReceiverClosed
            }
        }

        pub(super) fn resolve_reply(
            &mut self,
            token: &str,
            response: ChannelApprovalResponse,
            responder_allowed: bool,
            destination: &str,
        ) -> bool {
            if self.retired.iter().any(|retired| retired == token) {
                return true;
            }
            self.resolve(token, response, responder_allowed, destination)
                .suppresses_message()
        }

        pub(super) fn resolve_reaction(
            &mut self,
            event_id: &str,
            response: ChannelApprovalResponse,
            responder_allowed: bool,
            destination: &str,
        ) -> PendingApprovalResolution {
            let Some(token) = self.pending.iter().find_map(|(token, pending)| {
                (pending.message_id.as_deref() == Some(event_id)).then(|| token.clone())
            }) else {
                return PendingApprovalResolution::NotFound;
            };
            self.resolve(&token, response, responder_allowed, destination)
        }
    }

    pub(super) struct Guard {
        state: Arc<tokio::sync::Mutex<State>>,
        token: Option<String>,
        registration: Arc<()>,
    }

    impl Guard {
        pub(super) fn new(
            state: Arc<tokio::sync::Mutex<State>>,
            token: String,
            registration: Arc<()>,
        ) -> Self {
            Self {
                state,
                token: Some(token),
                registration,
            }
        }

        pub(super) fn disarm(&mut self) {
            self.token = None;
        }

        pub(super) async fn remove(&mut self) {
            let Some(token) = self.token.as_deref() else {
                return;
            };
            self.state.lock().await.retire(token, &self.registration);
            self.disarm();
        }
    }

    impl Drop for Guard {
        fn drop(&mut self) {
            let Some(token) = self.token.take() else {
                return;
            };
            let state = Arc::clone(&self.state);
            let registration = Arc::clone(&self.registration);
            if let Ok(mut state) = state.try_lock() {
                state.retire(&token, &registration);
                return;
            }
            zeroclaw_spawn::spawn!(async move {
                state.lock().await.retire(&token, &registration);
            });
        }
    }

    pub(super) const APPROVAL_EMOJI_APPROVE: &str = "✅";
    pub(super) const APPROVAL_EMOJI_ALWAYS: &str = "🔁";
    pub(super) const APPROVAL_EMOJI_DENY: &str = "❌";

    pub(super) fn approval_response_for_emoji(emoji: &str) -> Option<ChannelApprovalResponse> {
        match emoji {
            "✅" | "✅\u{fe0f}" => Some(ChannelApprovalResponse::Approve),
            "🔁" | "🔁\u{fe0f}" => Some(ChannelApprovalResponse::AlwaysApprove),
            "❌" | "❌\u{fe0f}" => Some(ChannelApprovalResponse::Deny),
            _ => None,
        }
    }

    pub(super) fn build_approval_prompt(
        token: &str,
        request: &zeroclaw_api::channel::ChannelApprovalRequest,
        bot_user_id: Option<&matrix_sdk::ruma::UserId>,
        typed_instructions: bool,
    ) -> String {
        if zeroclaw_api::is_strict_session_prompt_approval(request) {
            return crate::util::build_approve_deny_approval_prompt_with_policy(
                token,
                &request.tool_name,
                &request.arguments_summary,
                request.position_counter(),
                true,
            );
        }
        let tool_name = super::approval_args::inert(&request.tool_name);
        let arguments = super::approval_args::inert(&request.arguments_summary);
        if bot_user_id.is_none() {
            return crate::util::build_approve_deny_approval_prompt(
                token,
                &tool_name,
                &arguments,
                request.position_counter(),
            );
        }
        let header = crate::util::build_approval_prompt_header(
            token,
            &tool_name,
            &arguments,
            request.position_counter(),
        );
        let react =
            zeroclaw_runtime::i18n::get_required_cli_string("channel-approval-react-instruction");
        if !typed_instructions {
            return format!("{header}\n\n{react}");
        }
        let reply = crate::util::build_approve_deny_reply_instruction(token);
        format!("{header}\n\n{react}\n{reply}")
    }

    pub(super) struct ReactionPolicy<'a> {
        pub pending: &'a tokio::sync::Mutex<State>,
        pub bot_user_id: Option<&'a matrix_sdk::ruma::UserId>,
        pub peers: &'a [String],
        pub allowed_rooms: &'a [String],
    }

    pub(super) async fn try_resolve_reaction(
        policy: ReactionPolicy<'_>,
        sender: &matrix_sdk::ruma::UserId,
        event_id: &matrix_sdk::ruma::EventId,
        key: &str,
        room_id: &str,
    ) -> bool {
        use crate::util::PendingApprovalResolution;
        let Some(response) = approval_response_for_emoji(key) else {
            return false;
        };
        let reason = if policy.bot_user_id.is_none() {
            Some("unknown_bot_identity")
        } else if policy.bot_user_id == Some(sender) {
            return false;
        } else if !super::allowlist::user_allowed(policy.peers, sender.as_str()) {
            Some("sender_not_allowed")
        } else if !super::allowlist::room_allowed_static(policy.allowed_rooms, room_id) {
            Some("room_not_allowed")
        } else {
            None
        };
        let outcome = policy.pending.lock().await.resolve_reaction(
            event_id.as_str(),
            response,
            reason.is_none(),
            room_id,
        );
        match outcome {
            PendingApprovalResolution::Rejected if reason == Some("unknown_bot_identity") => {
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                        .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                        .with_attrs(::serde_json::json!({
                            "room_id": bounded_log_value(room_id),
                            "event_id": bounded_log_value(event_id.as_str()),
                            "reason": "unknown_bot_identity"
                        })),
                    "matrix: refusing to decide an approval without a trustworthy bot identity"
                );
            }
            PendingApprovalResolution::Rejected => {
                ::zeroclaw_log::record!(
                    INFO,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                        .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                        .with_attrs(::serde_json::json!({
                            "sender": bounded_log_value(sender.as_str()),
                            "room_id": bounded_log_value(room_id),
                            "event_id": bounded_log_value(event_id.as_str()),
                            "reason": reason.unwrap_or("destination_mismatch")
                        })),
                    "matrix: rejected approval reaction"
                );
            }
            PendingApprovalResolution::ReceiverClosed => {
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                        .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                        .with_attrs(::serde_json::json!({
                            "sender": bounded_log_value(sender.as_str()),
                            "room_id": bounded_log_value(room_id),
                            "event_id": bounded_log_value(event_id.as_str())
                        })),
                    "matrix: approval reaction receiver closed"
                );
            }
            PendingApprovalResolution::NotFound | PendingApprovalResolution::Resolved => {}
        }
        outcome == PendingApprovalResolution::Resolved
    }

    pub(super) fn bounded_log_value(value: &str) -> String {
        value.chars().take(256).collect()
    }

    pub(super) async fn catch_up_reactions(
        room: &matrix_sdk::Room,
        event_id: &matrix_sdk::ruma::OwnedEventId,
        pending: &tokio::sync::Mutex<crate::matrix::approval::State>,
        peers: &(dyn Fn() -> Vec<String> + Send + Sync),
        allowed_rooms: &[String],
    ) -> anyhow::Result<()> {
        use matrix_sdk::{
            room::{IncludeRelations, RelationsOptions},
            ruma::{api::Direction, events::relation::RelationType},
        };
        let mut options = RelationsOptions {
            dir: Direction::Backward,
            include_relations: IncludeRelations::RelationsOfType(RelationType::Annotation),
            ..Default::default()
        };
        loop {
            let relations = room.relations(event_id.clone(), options.clone()).await?;
            for event in relations.chunk {
                if let Ok(matrix_sdk::ruma::events::AnySyncTimelineEvent::MessageLike(
                    matrix_sdk::ruma::events::AnySyncMessageLikeEvent::Reaction(
                        matrix_sdk::ruma::events::SyncMessageLikeEvent::Original(event),
                    ),
                )) = event.raw().deserialize()
                    && try_resolve_reaction(
                        ReactionPolicy {
                            pending,
                            bot_user_id: room.client().user_id(),
                            peers: &peers(),
                            allowed_rooms,
                        },
                        &event.sender,
                        &event.content.relates_to.event_id,
                        &event.content.relates_to.key,
                        room.room_id().as_str(),
                    )
                    .await
                {
                    return Ok(());
                }
            }
            // The SDK exposes the continuation for this direction as next_batch_token.
            let Some(next) = relations.next_batch_token else {
                return Ok(());
            };
            if options.from.as_ref() == Some(&next) {
                anyhow::bail!("matrix: repeated approval relations pagination token");
            }
            options.from = Some(next);
        }
    }

    pub(super) const TOKEN_LEN: usize = 8;
    const TOKEN_ALPHABET: &[u8] = b"ABCDEFGHJKMNPQRSTUVWXYZ23456789";

    pub(super) fn generate_token<R: Rng>(rng: &mut R) -> String {
        (0..TOKEN_LEN)
            .map(|_| TOKEN_ALPHABET[rng.random_range(0..TOKEN_ALPHABET.len())] as char)
            .collect()
    }

    pub(super) fn generate_token_default() -> String {
        let mut rng = rand::rng();
        generate_token(&mut rng)
    }

    /// Build the outbound `SendMessage` for an approval prompt: the rendered
    /// prompt text to the requesting recipient, with voice synthesis
    /// suppressed and inline attachments off, so a file marker in the tool's
    /// arguments is shown to the operator rather than uploaded. Kept as a
    /// small, pure helper so tests can assert its shape (recipient, voice
    /// suppression) without standing up a live client.
    pub(super) fn build_prompt_message(
        prompt: String,
        recipient: &str,
        thread_ts: Option<String>,
    ) -> SendMessage {
        SendMessage::new(prompt, recipient)
            .in_thread(thread_ts)
            .suppress_voice()
            .with_inline_attachments(false)
    }

    /// Try to parse an approval reply. Returns `Some((token, response))` if the
    /// body matches `<TOKEN> (approve|deny|always|yes|no)` (case-insensitive).
    pub(super) fn parse_reply(body: &str) -> Option<(String, ChannelApprovalResponse)> {
        let trimmed = body.trim();
        let mut parts = trimmed.split_whitespace();
        let token = parts.next()?;
        if token.len() != TOKEN_LEN {
            return None;
        }
        if !token.chars().all(|c| c.is_ascii_alphanumeric()) {
            return None;
        }
        let verb = parts.next()?.to_ascii_lowercase();
        if parts.next().is_some() {
            return None;
        }
        let response = match verb.as_str() {
            crate::util::APPROVAL_REPLY_APPROVE
            | crate::util::APPROVAL_REPLY_YES
            | crate::util::APPROVAL_REPLY_YES_SHORT => ChannelApprovalResponse::Approve,
            crate::util::APPROVAL_REPLY_DENY
            | crate::util::APPROVAL_REPLY_NO
            | crate::util::APPROVAL_REPLY_NO_SHORT => ChannelApprovalResponse::Deny,
            crate::util::APPROVAL_REPLY_ALWAYS => ChannelApprovalResponse::AlwaysApprove,
            _ => return None,
        };
        Some((token.to_uppercase(), response))
    }
}

// ─── room management ──────────────────────────────────────────────────────
mod room_management {
    use super::*;

    pub(super) fn build_create_room_request(
        options: &RoomCreationOptions,
    ) -> Result<CreateRoomRequest> {
        let mut request = CreateRoomRequest::new();
        request.name = options.name.clone();
        request.topic = options.topic.clone();
        request.invite = options
            .invites
            .iter()
            .map(|user_id| {
                user_id
                    .parse::<OwnedUserId>()
                    .with_context(|| format!("matrix: invalid invite user id '{user_id}'"))
            })
            .collect::<Result<Vec<_>>>()?;
        if let Some(visibility) = options.visibility {
            request.visibility = match visibility {
                RoomVisibility::Private => MatrixVisibility::Private,
                RoomVisibility::Public => MatrixVisibility::Public,
            };
        }
        if options.encryption.unwrap_or(false) {
            request.initial_state.push(
                InitialStateEvent::with_empty_state_key(
                    RoomEncryptionEventContent::with_recommended_defaults(),
                )
                .to_raw_any(),
            );
        }
        Ok(request)
    }

    pub(super) fn build_invite_user_request(
        room_id: &str,
        user_id: &str,
    ) -> Result<InviteUserRequest> {
        let room_id = room_id
            .parse::<OwnedRoomId>()
            .with_context(|| format!("matrix: invalid room id '{room_id}'"))?;
        let user_id = user_id
            .parse::<OwnedUserId>()
            .with_context(|| format!("matrix: invalid user id '{user_id}'"))?;
        Ok(InviteUserRequest::new(
            room_id,
            InvitationRecipient::from(InviteUserId::new(user_id)),
        ))
    }
}

// ─── context (thread-root preamble) ────────────────────────────────────────
mod context {
    //! Inject the thread root as a `[Thread root from @x]: ...` preamble on the
    //! first inbound message we see in each thread. After a restart we re-inject
    //! exactly once per active thread (in-memory tracking only).

    use std::{collections::HashSet, sync::Arc};

    use matrix_sdk::ruma::{OwnedEventId, UserId, events::room::message::MessageType};
    use tokio::sync::RwLock;

    pub(super) fn format_preamble(sender: &str, body: &str) -> String {
        let body = body.trim();
        if body.is_empty() {
            format!("[Thread root from {sender}]\n\n")
        } else {
            format!("[Thread root from {sender}]: {body}\n\n")
        }
    }

    /// Returns `true` iff this thread had not been seen before — caller should
    /// fetch the root and inject the preamble. Also marks the thread seen.
    pub(super) async fn claim_first_visit(
        threads_seen: &Arc<RwLock<HashSet<OwnedEventId>>>,
        thread_id: &OwnedEventId,
    ) -> bool {
        let mut guard = threads_seen.write().await;
        guard.insert(thread_id.clone())
    }

    /// Pre-mark a thread — used when the bot starts the thread itself, so the
    /// next inbound thread message doesn't get a preamble pointing at the bot.
    pub(super) async fn mark_seen(
        threads_seen: &Arc<RwLock<HashSet<OwnedEventId>>>,
        thread_id: OwnedEventId,
    ) {
        threads_seen.write().await.insert(thread_id);
    }

    /// Strips only a recognizable legacy rich-reply fallback. Newer clients
    /// omit it, so leading Markdown quotes alone do not identify a fallback.
    pub(super) fn strip_reply_fallback(body: &str) -> &str {
        let Some(header) = body.lines().next().and_then(|line| line.strip_prefix("> ")) else {
            return body;
        };
        let header = header.strip_prefix("* ").unwrap_or(header);
        let Some((sender, quoted)) = header
            .strip_prefix('<')
            .and_then(|header| header.split_once('>'))
        else {
            return body;
        };
        if UserId::parse(sender).is_err() || !(quoted.is_empty() || quoted.starts_with(' ')) {
            return body;
        }

        let mut rest = body;
        while rest.starts_with("> ") {
            let Some((_, tail)) = rest.split_once('\n') else {
                return body;
            };
            rest = tail;
        }
        let Some(reply) = rest
            .strip_prefix('\n')
            .or_else(|| rest.strip_prefix("\r\n"))
        else {
            return body;
        };
        if reply.trim().is_empty() { body } else { reply }
    }

    pub(super) fn body_for(msg: &MessageType) -> String {
        match msg {
            MessageType::Text(t) => t.body.clone(),
            MessageType::Notice(n) => n.body.clone(),
            MessageType::Emote(e) => e.body.clone(),
            MessageType::Image(_) => "[image]".to_string(),
            MessageType::File(_) => "[file]".to_string(),
            MessageType::Audio(_) => "[audio]".to_string(),
            MessageType::Video(_) => "[video]".to_string(),
            MessageType::Location(_) => "[location]".to_string(),
            other => other.body().to_string(),
        }
    }
}

// ─── streaming ─────────────────────────────────────────────────────────────
mod streaming {
    use std::{
        collections::{HashMap, VecDeque},
        time::{Duration, Instant},
    };

    use anyhow::{Result, bail};
    use matrix_sdk::ruma::{OwnedEventId, OwnedRoomId};
    use zeroclaw_runtime::agent::loop_::{
        DRAFT_PLACEHOLDER, REASONING_FULL_PREFIX, is_thinking_status_text, thinking_status_round,
    };

    use super::{DraftProgress, DraftProgressKind, MatrixStreamMode, markers};

    const MULTI_MESSAGE_SYNTHETIC_PREFIX: &str = "multi_message_synthetic:";

    #[derive(Debug, Clone, PartialEq, Eq, Hash)]
    pub(super) struct DraftKey {
        room_id: OwnedRoomId,
        draft_id: String,
    }

    pub(super) fn draft_key(room_id: OwnedRoomId, draft_id: &str) -> Result<DraftKey> {
        let draft_id = draft_id.trim();
        if draft_id.is_empty() {
            bail!("matrix: draft message id is empty");
        }
        Ok(DraftKey {
            room_id,
            draft_id: draft_id.to_string(),
        })
    }

    pub(super) fn new_multi_message_draft_id() -> String {
        format!(
            "{MULTI_MESSAGE_SYNTHETIC_PREFIX}{}",
            uuid::Uuid::new_v4().simple()
        )
    }

    #[derive(Debug, Clone)]
    pub(super) struct PartialDraft {
        pub event_id: OwnedEventId,
        pub thread_anchor: Option<OwnedEventId>,
        pub last_text: String,
        pub last_edit: Instant,
    }

    #[derive(Debug, PartialEq, Eq)]
    pub(super) enum PartialFinalizeAction {
        EditDraft,
        RedactDraft,
        EmptyError,
    }

    /// Matrix-only progress draft for `stream_mode = "single_message"`.
    /// It owns only live Matrix event state; the canonical config values stay
    /// on `MatrixConfig`. Lines are stored as a deque so enforcing
    /// `stream_draft_lines` is an O(1) pop from the front instead of repeatedly
    /// re-splitting the rendered draft.
    #[derive(Debug, Clone)]
    pub(super) struct SingleDraft {
        pub event_id: OwnedEventId,
        pub thread_anchor: Option<OwnedEventId>,
        /// Source of truth for the current visible progress window.
        pub lines: VecDeque<DraftProgress>,
        /// Last body confirmed by a successful Matrix edit, used to decide
        /// whether retained drafts need a final flush.
        pub last_text: String,
        /// Last edit attempt timestamp, used only for Matrix edit throttling.
        pub last_edit: Instant,
    }

    /// MultiMessage streaming state. The runtime calls `update_draft` repeatedly
    /// with the accumulated agent output; we send each `\n\n`-bounded paragraph
    /// as its own room message, threaded under `thread_anchor` when present.
    /// `confirmed_prefix` holds the exact frame prefix already emitted — the
    /// confirmed byte offset is `confirmed_prefix.len()`. Keeping the bytes
    /// (not just a count) lets `multi_update` detect and remap the offset when
    /// a later sanitizer pass rewrites the frame before it (see
    /// [`crate::orchestrator::remap_confirmed_offset`]).
    #[derive(Debug, Clone)]
    pub(super) struct MultiDraft {
        pub thread_anchor: Option<OwnedEventId>,
        pub confirmed_prefix: String,
    }

    /// Live draft storage for the Matrix stream mode selected at channel
    /// construction. A channel handle has an immutable `MatrixConfig`, so
    /// keeping only the active draft map prevents impossible cross-mode state
    /// while preserving concurrent draft isolation within that mode.
    #[derive(Default, Debug)]
    pub(super) enum State {
        #[default]
        Off,
        Partial(HashMap<DraftKey, PartialDraft>),
        Single(HashMap<DraftKey, SingleDraft>),
        Multi(HashMap<DraftKey, MultiDraft>),
    }

    impl State {
        /// Create the draft store matching the immutable Matrix stream mode.
        pub(super) fn for_stream_mode(mode: MatrixStreamMode) -> Self {
            match mode {
                MatrixStreamMode::Off => Self::Off,
                MatrixStreamMode::Partial => Self::Partial(HashMap::new()),
                MatrixStreamMode::SingleMessage => Self::Single(HashMap::new()),
                MatrixStreamMode::MultiMessage => Self::Multi(HashMap::new()),
            }
        }
    }

    pub(super) fn insert_partial(
        state: &mut State,
        key: DraftKey,
        draft: PartialDraft,
    ) -> Result<()> {
        let State::Partial(drafts) = state else {
            bail!("matrix: partial draft state unavailable");
        };
        drafts.insert(key, draft);
        Ok(())
    }

    pub(super) fn partial_for_update<'a>(
        state: &'a mut State,
        key: &DraftKey,
    ) -> Option<&'a mut PartialDraft> {
        match state {
            State::Partial(drafts) => drafts.get_mut(key),
            _ => None,
        }
    }

    pub(super) fn take_partial(state: &mut State, key: &DraftKey) -> Option<PartialDraft> {
        match state {
            State::Partial(drafts) => drafts.remove(key),
            _ => None,
        }
    }

    #[cfg(test)]
    pub(super) fn partial_contains(state: &State, key: &DraftKey) -> bool {
        matches!(state, State::Partial(drafts) if drafts.contains_key(key))
    }

    #[cfg(test)]
    pub(super) fn partial_len(state: &State) -> usize {
        match state {
            State::Partial(drafts) => drafts.len(),
            _ => 0,
        }
    }

    pub(super) fn insert_single(
        state: &mut State,
        key: DraftKey,
        draft: SingleDraft,
    ) -> Result<()> {
        let State::Single(drafts) = state else {
            bail!("matrix: single-message draft state unavailable");
        };
        drafts.insert(key, draft);
        Ok(())
    }

    /// Return the editable `single_message` draft for this room+draft id, if it
    /// is still active.
    pub(super) fn single_for_update<'a>(
        state: &'a mut State,
        key: &DraftKey,
    ) -> Option<&'a mut SingleDraft> {
        match state {
            State::Single(drafts) => drafts.get_mut(key),
            _ => None,
        }
    }

    /// Remove the `single_message` draft from live state at finalize/cancel so
    /// a late progress update cannot keep editing a completed response.
    pub(super) fn take_single(state: &mut State, key: &DraftKey) -> Option<SingleDraft> {
        match state {
            State::Single(drafts) => drafts.remove(key),
            _ => None,
        }
    }

    #[cfg(test)]
    pub(super) fn single_contains(state: &State, key: &DraftKey) -> bool {
        matches!(state, State::Single(drafts) if drafts.contains_key(key))
    }

    pub(super) fn insert_multi(state: &mut State, key: DraftKey, draft: MultiDraft) -> Result<()> {
        let State::Multi(drafts) = state else {
            bail!("matrix: multi-message draft state unavailable");
        };
        drafts.insert(key, draft);
        Ok(())
    }

    pub(super) fn multi_for_update<'a>(
        state: &'a mut State,
        key: &DraftKey,
    ) -> Option<&'a mut MultiDraft> {
        match state {
            State::Multi(drafts) => drafts.get_mut(key),
            _ => None,
        }
    }

    pub(super) fn take_multi(state: &mut State, key: &DraftKey) -> Option<MultiDraft> {
        match state {
            State::Multi(drafts) => drafts.remove(key),
            _ => None,
        }
    }

    /// Read-only confirmed-delivery offset for a live MultiMessage draft.
    pub(super) fn multi_sent_so_far(state: &State, key: &DraftKey) -> Option<usize> {
        match state {
            State::Multi(drafts) => drafts.get(key).map(|d| d.confirmed_prefix.len()),
            _ => None,
        }
    }

    #[cfg(test)]
    pub(super) fn multi_contains(state: &State, key: &DraftKey) -> bool {
        matches!(state, State::Multi(drafts) if drafts.contains_key(key))
    }

    /// Thread anchor of the live draft for `key`, without consuming it. The
    /// finalize path needs it to place a voice note in the same thread as the
    /// text reply it accompanies.
    pub(super) fn peek_thread_anchor(state: &State, key: &DraftKey) -> Option<OwnedEventId> {
        match state {
            State::Off => None,
            State::Partial(m) => m.get(key).and_then(|d| d.thread_anchor.clone()),
            State::Single(m) => m.get(key).and_then(|d| d.thread_anchor.clone()),
            State::Multi(m) => m.get(key).and_then(|d| d.thread_anchor.clone()),
        }
    }

    pub(super) fn partial_should_edit(
        existing: &PartialDraft,
        new_text: &str,
        now: Instant,
        min_interval: Duration,
    ) -> bool {
        if existing.last_text == new_text {
            return false;
        }
        now.saturating_duration_since(existing.last_edit) >= min_interval
    }

    pub(super) fn partial_visible_text(text: &str) -> Option<String> {
        let (cleaned, _) = markers::parse(text);
        let cleaned = cleaned.trim();
        if cleaned.is_empty() {
            None
        } else {
            Some(cleaned.to_string())
        }
    }

    /// Append one progress update to a single-message draft, dropping the
    /// oldest entries once the configured window is full. A zero limit
    /// intentionally means "unlimited".
    pub(super) fn push_single_progress_line(draft: &mut SingleDraft, text: &str, max_lines: usize) {
        push_single_progress(draft, legacy_single_progress(text), max_lines);
    }

    /// Classify callers of the legacy text-only API using the historical
    /// display convention. Typed callers bypass this heuristic.
    pub(super) fn legacy_single_progress(text: &str) -> DraftProgress {
        let kind = if text.starts_with(REASONING_FULL_PREFIX) && !is_thinking_status_text(text) {
            DraftProgressKind::Reasoning
        } else {
            DraftProgressKind::Status
        };
        DraftProgress {
            kind,
            text: text.to_string(),
        }
    }

    /// Append progress while retaining the source kind supplied by the
    /// orchestrator, including when reasoning renders like generated status.
    pub(super) fn push_single_progress(
        draft: &mut SingleDraft,
        progress: DraftProgress,
        max_lines: usize,
    ) {
        let progress = normalize_matrix_progress(progress);
        if progress.text.is_empty() {
            return;
        }
        if merge_single_progress_line(draft, &progress) {
            trim_single_visible_lines(draft, max_lines);
            return;
        }
        draft.lines.push_back(progress);
        trim_single_visible_lines(draft, max_lines);
    }

    /// Reasoning arrives as provider stream fragments. Keep it as one Matrix
    /// transcript entry and let `draft_update_interval_ms` decide how often
    /// that growing text is edited into the room.
    fn merge_single_progress_line(draft: &mut SingleDraft, progress: &DraftProgress) -> bool {
        if let Some(incoming_round) = single_thinking_status_round(progress)
            && let Some(existing) = draft.lines.back_mut()
            && is_single_thinking_status(existing)
        {
            if incoming_round >= single_thinking_status_round(existing).unwrap_or(0) {
                *existing = progress.clone();
            }
            return true;
        }

        if let Some(fragment) = progress.text.strip_prefix(REASONING_FULL_PREFIX)
            && let Some(existing) = draft.lines.back_mut()
            && is_single_reasoning_progress(existing)
        {
            existing.text.push_str(fragment);
            return true;
        }

        false
    }

    fn single_thinking_status_round(progress: &DraftProgress) -> Option<usize> {
        matches!(progress.kind, DraftProgressKind::Status)
            .then(|| thinking_status_round(&progress.text))
            .flatten()
    }

    fn is_single_thinking_status(progress: &DraftProgress) -> bool {
        single_thinking_status_round(progress).is_some()
    }

    fn is_single_reasoning_progress(progress: &DraftProgress) -> bool {
        matches!(progress.kind, DraftProgressKind::Reasoning)
            && progress.text.starts_with(REASONING_FULL_PREFIX)
    }

    fn visible_line_count(progress: &DraftProgress) -> usize {
        single_render_line(progress).split('\n').count().max(1)
    }

    fn trim_visible_lines_from_front(
        progress: &DraftProgress,
        remove_lines: usize,
    ) -> DraftProgress {
        if remove_lines == 0 {
            return progress.clone();
        }

        let rendered = single_render_line(progress);
        let total = visible_line_count(progress);
        if remove_lines >= total {
            let mut empty = progress.clone();
            empty.text.clear();
            return empty;
        }

        let retained = rendered
            .split('\n')
            .skip(remove_lines)
            .collect::<Vec<_>>()
            .join("\n");
        let text = if is_single_reasoning_progress(progress)
            && !retained.starts_with(REASONING_FULL_PREFIX)
        {
            format!("{REASONING_FULL_PREFIX}{retained}")
        } else {
            retained
        };
        DraftProgress {
            kind: progress.kind,
            text,
        }
    }

    fn trim_single_visible_lines(draft: &mut SingleDraft, max_lines: usize) {
        if max_lines == 0 {
            return;
        }
        let mut total_lines = draft.lines.iter().map(visible_line_count).sum::<usize>();
        while total_lines > max_lines {
            let remove_lines = total_lines - max_lines;
            let Some(front) = draft.lines.front_mut() else {
                break;
            };
            let front_lines = visible_line_count(front);
            if remove_lines >= front_lines {
                draft.lines.pop_front();
                total_lines = total_lines.saturating_sub(front_lines);
            } else {
                *front = trim_visible_lines_from_front(front, remove_lines);
                break;
            }
        }
    }

    /// Keep multiline reasoning readable while preventing progress content from
    /// becoming Matrix Markdown or HTML formatting. This is deliberately an
    /// output transport encoder: it is applied once at insertion, never while
    /// re-rendering a retained draft.
    /// Tool/status progress remains one logical line; only raw reasoning gets
    /// real newlines.
    #[cfg(test)]
    pub(super) fn normalize_matrix_progress_line(text: &str) -> String {
        let kind = if text.starts_with(REASONING_FULL_PREFIX) && !is_thinking_status_text(text) {
            DraftProgressKind::Reasoning
        } else {
            DraftProgressKind::Status
        };
        normalize_matrix_progress(DraftProgress {
            kind,
            text: text.to_string(),
        })
        .text
    }

    fn normalize_matrix_progress(mut progress: DraftProgress) -> DraftProgress {
        if is_single_thinking_status(&progress) {
            return progress;
        }

        let preserve_newlines = is_single_reasoning_progress(&progress);
        let text = progress.text;
        let mut normalized = String::with_capacity(text.len().saturating_mul(2));
        let mut chars = text.trim_end_matches(&['\r', '\n'][..]).chars().peekable();
        let mut line_start = true;
        let mut leading_spaces = 0usize;
        while let Some(ch) = chars.next() {
            match ch {
                '\n' if preserve_newlines => {
                    normalized.push('\n');
                    line_start = true;
                    leading_spaces = 0;
                }
                '\n' => normalized.push('␊'),
                '\r' => {
                    if chars.peek() == Some(&'\n') {
                        chars.next();
                    }
                    if preserve_newlines {
                        normalized.push('\n');
                        line_start = true;
                        leading_spaces = 0;
                    } else {
                        normalized.push('␊');
                    }
                }
                '\t' => normalized.push('␉'),
                '\u{000b}' => normalized.push('␋'),
                '\u{000c}' => normalized.push('␌'),
                '\u{001b}' => normalized.push('␛'),
                '\u{007f}' => normalized.push('␡'),
                c if c.is_control() => normalized.push('�'),
                ' ' if line_start => {
                    leading_spaces += 1;
                    if leading_spaces == 4 {
                        // A non-breaking first indentation space keeps literal
                        // progress out of CommonMark's indented-code mode.
                        let start = normalized.len().saturating_sub(3);
                        normalized.replace_range(start..start + 1, "\u{00a0}");
                        normalized.push(' ');
                    } else {
                        normalized.push(' ');
                    }
                }
                c if c.is_ascii_punctuation() => {
                    normalized.push('\\');
                    normalized.push(c);
                }
                c => normalized.push(c),
            }
            if !matches!(ch, ' ' | '\n' | '\r') {
                line_start = false;
            }
        }
        progress.text = normalized;
        progress
    }

    fn single_render_line(progress: &DraftProgress) -> &str {
        if is_single_thinking_status(progress) {
            progress.text.trim_end_matches('\n')
        } else {
            &progress.text
        }
    }

    #[derive(Clone)]
    struct VisibleProgressUnit {
        text: String,
        reasoning: bool,
    }

    fn visible_progress_units(draft: &SingleDraft) -> Vec<VisibleProgressUnit> {
        draft
            .lines
            .iter()
            .flat_map(|progress| {
                if let Some(reasoning) = progress.text.strip_prefix(REASONING_FULL_PREFIX)
                    && is_single_reasoning_progress(progress)
                {
                    reasoning
                        .split('\n')
                        .map(|text| VisibleProgressUnit {
                            text: text.to_string(),
                            reasoning: true,
                        })
                        .collect::<Vec<_>>()
                } else {
                    vec![VisibleProgressUnit {
                        text: single_render_line(progress).to_string(),
                        reasoning: false,
                    }]
                }
            })
            .collect()
    }

    fn render_visible_progress_units(units: &[VisibleProgressUnit]) -> String {
        let mut text = String::new();
        let mut previous_reasoning = false;
        for unit in units {
            if !text.is_empty() {
                text.push('\n');
            }
            if unit.reasoning && !previous_reasoning {
                text.push_str(REASONING_FULL_PREFIX);
            }
            text.push_str(&unit.text);
            previous_reasoning = unit.reasoning;
        }
        text
    }

    fn oversized_progress_alert(unit: &VisibleProgressUnit) -> String {
        let alert = zeroclaw_runtime::i18n::get_required_cli_string(
            "channel-runtime-matrix-progress-item-too-large",
        );
        if unit.reasoning {
            return format!("{REASONING_FULL_PREFIX}{alert}");
        }
        let text = unit.text.trim_end();
        if let Some((marker, subject)) = text.split_once(' ')
            && matches!(marker, "⏳" | "✅" | "❌")
        {
            let subject = subject
                .split_once("\\:")
                .map_or(subject, |(tool, _)| tool)
                .trim();
            return format!("{marker} {subject}: {alert}");
        }
        format!("⚠️ {alert}")
    }

    fn single_visible_text_with_fit<F>(draft: &SingleDraft, fits: F) -> String
    where
        F: Fn(&str) -> bool,
    {
        let units = visible_progress_units(draft);
        let mut start = units.len();
        while start > 0 {
            let candidate = render_visible_progress_units(&units[start - 1..]);
            if !fits(&candidate) {
                break;
            }
            start -= 1;
        }
        if start == units.len() {
            return units
                .last()
                .map(oversized_progress_alert)
                .filter(|alert| fits(alert))
                .unwrap_or_default();
        }
        render_visible_progress_units(&units[start..])
    }

    /// Render the newest complete physical reasoning lines and atomic progress
    /// entries that fit within a byte budget. A separately supplied exact
    /// Matrix-event fitter is used in production; this source-byte version is
    /// retained for local state tests.
    #[cfg(test)]
    pub(super) fn single_visible_text_with_budget(draft: &SingleDraft, max_bytes: usize) -> String {
        if max_bytes == 0 {
            return String::new();
        }
        single_visible_text_with_fit(draft, |text| text.len() <= max_bytes)
    }

    pub(super) fn single_visible_text_with_edit_budget(
        draft: &SingleDraft,
        max_bytes: usize,
    ) -> String {
        single_visible_text_with_fit(draft, |text| {
            super::outbound::serialized_edit_content_len(text, &draft.event_id)
                .is_some_and(|actual| actual <= max_bytes)
        })
    }

    /// Check the Matrix edit-attempt interval before rendering the draft body.
    /// Progress lines are still recorded first, so retained drafts can flush
    /// the latest transcript during finalization without paying render cost on
    /// every debounced tick.
    pub(super) fn single_edit_interval_elapsed(
        existing: &SingleDraft,
        now: Instant,
        min_interval: Duration,
    ) -> bool {
        now.saturating_duration_since(existing.last_edit) >= min_interval
    }

    /// Avoid duplicate Matrix edits after rendering confirms that the visible
    /// transcript is unchanged.
    pub(super) fn single_render_changed(existing: &SingleDraft, new_text: &str) -> bool {
        existing.last_text != new_text
    }

    /// Mark a rendered single-message draft body as Matrix-visible only after
    /// the edit request succeeds. Keeping `last_text` as a delivery checkpoint
    /// lets retained drafts flush again during finalization after a failed edit.
    pub(super) fn mark_single_edit_delivered(
        existing: &mut SingleDraft,
        event_id: &OwnedEventId,
        visible_text: String,
        delivered_at: Instant,
    ) -> bool {
        if existing.event_id.as_str() != event_id.as_str() {
            return false;
        }
        existing.last_text = visible_text;
        existing.last_edit = delivered_at;
        true
    }

    /// Finalization sequence for Matrix `single_message` mode. Encoding the
    /// delete/send ordering here keeps the user-visible timeline rule testable
    /// without mocking Matrix network calls.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(super) enum SingleFinalizePlan {
        DeleteDraftThenSendFinal,
        KeepDraftThenSendFinal,
        SendFinalOnly,
        Noop,
    }

    /// Cleanup needed for a retained single-message draft before the final
    /// answer can be posted. Retention applies to durable progress transcripts,
    /// not to the initial placeholder.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub(super) enum SingleRetainedDraftAction {
        DeletePlaceholder,
        Flush(String),
        KeepCurrent,
    }

    impl SingleFinalizePlan {
        pub(super) fn deletes_draft_first(self) -> bool {
            matches!(self, Self::DeleteDraftThenSendFinal)
        }

        pub(super) fn keeps_draft(self) -> bool {
            matches!(self, Self::KeepDraftThenSendFinal)
        }

        pub(super) fn sends_final(self) -> bool {
            !matches!(self, Self::Noop)
        }
    }

    /// Choose the single-message finalization sequence from durable state and
    /// operator config. A missing draft only suppresses empty final text; when a
    /// draft existed, final delivery is attempted even if the text is empty so
    /// the normal Matrix send path reports any invalid final body.
    pub(super) fn single_finalize_plan(
        has_draft: bool,
        delete_draft: bool,
        final_has_text: bool,
    ) -> SingleFinalizePlan {
        match (has_draft, delete_draft, final_has_text) {
            (true, true, _) => SingleFinalizePlan::DeleteDraftThenSendFinal,
            (true, false, _) => SingleFinalizePlan::KeepDraftThenSendFinal,
            (false, _, true) => SingleFinalizePlan::SendFinalOnly,
            (false, _, false) => SingleFinalizePlan::Noop,
        }
    }

    /// Decide how to make a retained draft coherent before the final answer is
    /// sent. This bypasses edit debounce at finalize time so a kept progress
    /// transcript cannot lag behind the in-memory sliding buffer.
    pub(super) fn single_retained_draft_action(
        draft: &SingleDraft,
        max_bytes: usize,
    ) -> SingleRetainedDraftAction {
        if draft.lines.is_empty() {
            return SingleRetainedDraftAction::DeletePlaceholder;
        }
        let visible_text = single_visible_text_with_edit_budget(draft, max_bytes);
        if visible_text.is_empty() {
            return if draft.last_text == DRAFT_PLACEHOLDER {
                // The buffered lines are not Matrix-visible until an edit
                // succeeds. Retention must not leave a placeholder behind
                // when no visible progress body can be established.
                SingleRetainedDraftAction::DeletePlaceholder
            } else {
                SingleRetainedDraftAction::KeepCurrent
            };
        }
        if visible_text == draft.last_text {
            SingleRetainedDraftAction::KeepCurrent
        } else {
            SingleRetainedDraftAction::Flush(visible_text)
        }
    }

    /// Cancel removes drafts when the operator requested deletion or when
    /// Matrix still only shows the initial placeholder. The line buffer may
    /// contain undelivered progress after a failed edit, so the delivery
    /// checkpoint is the correct source for the user-visible state.
    pub(super) fn single_cancel_deletes_draft(draft: &SingleDraft, delete_draft: bool) -> bool {
        delete_draft || draft.last_text == DRAFT_PLACEHOLDER
    }

    pub(super) fn decide_partial_finalize_action(
        text_is_empty_after_delivery: bool,
        any_attachment_landed: bool,
    ) -> PartialFinalizeAction {
        match (text_is_empty_after_delivery, any_attachment_landed) {
            (false, _) => PartialFinalizeAction::EditDraft,
            (true, true) => PartialFinalizeAction::RedactDraft,
            (true, false) => PartialFinalizeAction::EmptyError,
        }
    }

    /// Find the next paragraph break (`\n\n`) in `new_text`, ignoring any
    /// breaks that fall inside an open ```fenced``` code block. Returns the
    /// byte offset of the first `\n` of the break, or `None` if no break is
    /// found yet (caller should buffer and retry on the next update).
    pub(super) fn next_paragraph_break(new_text: &str) -> Option<usize> {
        let bytes = new_text.as_bytes();
        let mut in_fence = false;
        let mut i = 0;
        while i < bytes.len() {
            // Detect opening or closing ```code fence``` at line start.
            if bytes[i] == b'`'
                && i + 2 < bytes.len()
                && bytes[i + 1] == b'`'
                && bytes[i + 2] == b'`'
                && (i == 0 || bytes[i - 1] == b'\n')
            {
                in_fence = !in_fence;
                i += 3;
                continue;
            }
            if !in_fence && bytes[i] == b'\n' && i + 1 < bytes.len() && bytes[i + 1] == b'\n' {
                return Some(i);
            }
            i += 1;
        }
        None
    }
}

// ─── session ───────────────────────────────────────────────────────────────
mod session {
    //! Persist the Matrix login session next to the SDK SQLite crypto store so
    //! `restore_session()` can reattach without re-running the login flow.

    use std::path::{Path, PathBuf};

    use serde::{Deserialize, Serialize};

    pub(super) const SESSION_FILE: &str = "session.json";

    #[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
    pub(super) struct SessionBlob {
        pub user_id: String,
        pub device_id: String,
        pub access_token: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub refresh_token: Option<String>,
    }

    pub(super) fn path(state_dir: &Path) -> PathBuf {
        state_dir.join(SESSION_FILE)
    }

    pub(super) fn load(state_dir: &Path) -> anyhow::Result<Option<SessionBlob>> {
        let p = path(state_dir);
        if !p.exists() {
            return Ok(None);
        }
        let bytes = std::fs::read(&p).map_err(|e| {
            ::zeroclaw_log::record!(
                ERROR,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(::serde_json::json!({
                        "path": p.display().to_string(),
                        "error": format!("{}", e),
                    })),
                "matrix: failed to read session blob"
            );
            anyhow::Error::msg(format!("read matrix session blob {}: {e}", p.display()))
        })?;
        match serde_json::from_slice::<SessionBlob>(&bytes) {
            Ok(blob) => Ok(Some(blob)),
            Err(e) => {
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                        .with_outcome(::zeroclaw_log::EventOutcome::Unknown),
                    &format!(
                        "matrix: session blob {} is corrupt JSON ({e}); treating as missing so auto-recovery can re-login",
                        p.display()
                    )
                );
                Ok(None)
            }
        }
    }

    pub(super) fn save(state_dir: &Path, blob: &SessionBlob) -> anyhow::Result<()> {
        std::fs::create_dir_all(state_dir).map_err(|e| {
            ::zeroclaw_log::record!(
                ERROR,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(::serde_json::json!({
                        "path": state_dir.display().to_string(),
                        "error": format!("{}", e),
                    })),
                "matrix: failed to create state dir"
            );
            anyhow::Error::msg(format!(
                "create matrix state dir {}: {e}",
                state_dir.display()
            ))
        })?;
        let p = path(state_dir);
        let json = serde_json::to_vec_pretty(blob)?;
        write_with_owner_only(&p, &json).map_err(|e| {
            ::zeroclaw_log::record!(
                ERROR,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(::serde_json::json!({
                        "path": p.display().to_string(),
                        "error": format!("{}", e),
                    })),
                "matrix: failed to write session blob"
            );
            anyhow::Error::msg(format!("write matrix session blob {}: {e}", p.display()))
        })?;
        Ok(())
    }

    /// Write the session blob with `0o600` permissions on Unix so the
    /// access token isn't world-readable under a permissive umask.
    /// Windows falls back to default ACLs (the std-lib write).
    #[cfg(unix)]
    fn write_with_owner_only(path: &Path, contents: &[u8]) -> std::io::Result<()> {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(path)?;
        file.write_all(contents)
    }

    #[cfg(not(unix))]
    fn write_with_owner_only(path: &Path, contents: &[u8]) -> std::io::Result<()> {
        std::fs::write(path, contents)
    }
}

// ─── client ────────────────────────────────────────────────────────────────
mod client {
    use std::{
        collections::HashMap,
        path::{Path, PathBuf},
        sync::Arc,
        time::Duration,
    };

    use anyhow::{Context as _, Result, bail};
    use matrix_sdk::{
        Client, SessionMeta, SessionTokens,
        authentication::matrix::MatrixSession,
        config::RequestConfig,
        ruma::{OwnedRoomId, RoomAliasId},
    };
    use serde::Deserialize;
    use tokio::sync::RwLock;

    use super::session;
    use zeroclaw_config::schema::MatrixConfig;

    const WHOAMI_ENDPOINT: &str = "_matrix/client/v3/account/whoami";

    pub(super) const CLIENT_REQUEST_TIMEOUT: Duration = Duration::from_secs(60);
    const WHOAMI_TIMEOUT: Duration = Duration::from_secs(30);
    const WHOAMI_ERROR_BODY_PREVIEW_BYTES: usize = 4096;
    const WHOAMI_ERROR_BODY_DISPLAY_CHARS: usize = 256;

    #[derive(Debug, Clone, PartialEq, Eq)]
    pub(super) struct AccessTokenIdentity {
        pub user_id: String,
        pub device_id: Option<String>,
    }

    #[derive(Debug, Deserialize)]
    struct WhoamiResponse {
        user_id: String,
        #[serde(default)]
        device_id: Option<String>,
    }

    #[derive(Debug, Deserialize)]
    struct MatrixErrorResponse {
        #[serde(default)]
        errcode: Option<String>,
        #[serde(default)]
        error: Option<String>,
    }

    pub(super) fn store_dir(state_dir: &Path) -> PathBuf {
        state_dir.join("store")
    }

    pub(super) async fn build(config: &MatrixConfig, state_dir: &Path) -> Result<Client> {
        build_attempt(config, state_dir, 0).await
    }

    fn wipe_state(state_dir: &Path) -> Result<()> {
        let session = session::path(state_dir);
        if session.exists()
            && let Err(e) = std::fs::remove_file(&session)
        {
            ::zeroclaw_log::record!(
                ERROR,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(::serde_json::json!({
                        "path": session.display().to_string(),
                        "phase": "corruption_recovery",
                        "error": format!("{}", e),
                    })),
                "matrix: failed to remove session blob during corruption recovery"
            );
            return Err(anyhow::Error::msg(format!(
                "matrix: failed to remove {} during corruption recovery: {e}. Fix permissions or wipe the directory manually.",
                session.display()
            )));
        }
        let store = store_dir(state_dir);
        if store.exists()
            && let Err(e) = std::fs::remove_dir_all(&store)
        {
            ::zeroclaw_log::record!(
                ERROR,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(::serde_json::json!({
                        "path": store.display().to_string(),
                        "phase": "corruption_recovery",
                        "error": format!("{}", e),
                    })),
                "matrix: failed to remove store dir during corruption recovery"
            );
            return Err(anyhow::Error::msg(format!(
                "matrix: failed to remove {} during corruption recovery: {e}. Fix permissions or wipe the directory manually.",
                store.display()
            )));
        }
        Ok(())
    }

    pub(super) fn store_has_orphan_data(state_dir: &Path) -> bool {
        let store = store_dir(state_dir);
        let Ok(mut entries) = std::fs::read_dir(&store) else {
            return false;
        };
        entries.any(|e| e.is_ok())
    }

    pub(super) fn can_password_relogin(config: &MatrixConfig) -> bool {
        let has_password = config
            .password
            .as_deref()
            .map(|s| !s.is_empty())
            .unwrap_or(false);
        let has_user_id = config
            .user_id
            .as_deref()
            .map(|s| !s.is_empty())
            .unwrap_or(false);
        has_password && has_user_id
    }

    pub(super) fn saved_session_is_foreign(
        config: &MatrixConfig,
        blob: &session::SessionBlob,
    ) -> bool {
        let Some(want) = config.user_id.as_deref().filter(|s| !s.is_empty()) else {
            return false;
        };
        if !want.contains(':') {
            return false;
        }
        want != blob.user_id.as_str()
    }

    async fn build_attempt(
        config: &MatrixConfig,
        state_dir: &Path,
        recovery_attempts: u32,
    ) -> Result<Client> {
        // Hard recursion bound: at most one auto-wipe + relogin cycle per call.
        if recovery_attempts > 1 {
            bail!(
                "matrix: corruption recovery looped — aborting to avoid an infinite restart cycle. \
                 Wipe ~/.zeroclaw/state/matrix/ manually and restart."
            );
        }

        let saved = session::load(state_dir)?;

        // A saved session that belongs to a different account would run this
        // channel block as the wrong Matrix identity. Wipe and re-login fresh
        // under the configured account instead of impersonating.
        if let Some(blob) = saved.as_ref()
            && saved_session_is_foreign(config, blob)
        {
            return recover_or_bail(
                config,
                state_dir,
                recovery_attempts,
                &format!(
                    "saved session user_id ({}) does not match configured channels.matrix user_id ({}); store belongs to a different account.",
                    blob.user_id,
                    config.user_id.as_deref().unwrap_or_default()
                ),
            )
            .await;
        }

        if let (Some(blob), Some(want)) = (
            saved.as_ref(),
            config.device_id.as_deref().filter(|s| !s.is_empty()),
        ) && want != blob.device_id
        {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_outcome(::zeroclaw_log::EventOutcome::Unknown),
                &format!(
                    "matrix: configured channels.matrix.device-id ({want}) differs from the saved session ({}). \
                 Honoring the saved device_id (canonical, assigned by the homeserver). \
                 Update channels.matrix.device-id to match (or clear it) to silence this warning, \
                 or wipe {} entirely to register a different device.",
                    blob.device_id,
                    state_dir.display()
                )
            );
        }

        if saved.is_none() && store_has_orphan_data(state_dir) {
            return recover_or_bail(
                config,
                state_dir,
                recovery_attempts,
                "found crypto store data without a saved session.json — orphan state from a prior install or interrupted run.",
            )
            .await;
        }

        let store = store_dir(state_dir);
        std::fs::create_dir_all(&store)
            .with_context(|| format!("create matrix store dir {}", store.display()))?;

        let client = Client::builder()
            .server_name_or_homeserver_url(&config.homeserver)
            .sqlite_store(&store, None)
            // Widen the per-request timeout past the sync long-poll window so
            // an idle `/sync` never trips the SDK's default 30s request
            // deadline before the homeserver's own long-poll returns.
            .request_config(RequestConfig::new().timeout(CLIENT_REQUEST_TIMEOUT))
            .build()
            .await
            .context("build matrix client")?;

        // Step 1: restore an existing session, or fresh-login.
        if let Some(blob) = saved {
            let saved_device_id = blob.device_id.clone();
            let session = MatrixSession {
                meta: SessionMeta {
                    user_id: blob.user_id.parse().context("parse stored user_id")?,
                    device_id: blob.device_id.into(),
                },
                tokens: SessionTokens {
                    access_token: blob.access_token,
                    refresh_token: blob.refresh_token,
                },
            };
            match client
                .matrix_auth()
                .restore_session(session, matrix_sdk::store::RoomLoadSettings::default())
                .await
            {
                Ok(()) => ::zeroclaw_log::record!(
                    INFO,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note),
                    "matrix: restored session from session.json"
                ),
                Err(e) => {
                    // restore_session failed despite a matching device_id —
                    // the access token is probably revoked, or the saved
                    // session disagrees with the local crypto store.
                    drop(client);
                    return recover_or_bail(
                        config,
                        state_dir,
                        recovery_attempts,
                        &format!(
                            "restore_session failed for device_id {saved_device_id}: {e}. \
                             The access token is likely revoked or the local crypto store is inconsistent."
                        ),
                    )
                    .await;
                }
            }

            let otk_corruption_flagged = client
                .state_store()
                .get_kv_data(matrix_sdk::store::StateStoreDataKey::OneTimeKeyAlreadyUploaded)
                .await
                .ok()
                .flatten()
                .is_some();
            if otk_corruption_flagged {
                drop(client);
                return recover_or_bail(
                    config,
                    state_dir,
                    recovery_attempts,
                    "matrix-sdk has flagged the local crypto store as out-of-sync with server-side one-time keys (StateStoreDataKey::OneTimeKeyAlreadyUploaded). The local store has lost track of OTKs that the server still records — fresh sends would fail to decrypt. The SDK has no in-place fix for this state.",
                )
                .await;
            }
        } else {
            login_fresh(&client, config).await?;
            if let Some(blob) = session_blob_from(&client)
                && let Err(e) = session::save(state_dir, &blob)
            {
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                        .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                        .with_attrs(::serde_json::json!({"error": format!("{}", e)})),
                    "matrix: failed to persist session.json"
                );
            }
        }

        if let Some(key) = config.recovery_key.as_deref()
            && !key.is_empty()
        {
            run_recovery(&client, key).await;
        }

        Ok(client)
    }

    /// Either auto-wipe + retry (when password + user_id are configured) or
    /// bail with operator-actionable instructions.
    async fn recover_or_bail(
        config: &MatrixConfig,
        state_dir: &Path,
        recovery_attempts: u32,
        reason: &str,
    ) -> Result<Client> {
        if can_password_relogin(config) {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_outcome(::zeroclaw_log::EventOutcome::Unknown),
                &format!(
                    "matrix: {reason} Auto-recovering: wiping {} and re-authenticating with password.",
                    state_dir.display()
                )
            );
            wipe_state(state_dir)?;
            return Box::pin(build_attempt(config, state_dir, recovery_attempts + 1)).await;
        }
        bail!(
            "matrix: {reason}\n\
             Cannot auto-recover because channels.matrix.password and channels.matrix.user-id are not both set.\n\
             Either:\n  \
             • configure channels.matrix.password (and user-id) so the next start can re-authenticate, or\n  \
             • wipe the state directory manually:  rm -rf {}",
            state_dir.display(),
        );
    }

    async fn login_fresh(client: &Client, config: &MatrixConfig) -> Result<()> {
        // Prefer password when set: it creates a server-side device matching
        // `config.device_id`, so subsequent crypto operations don't fight with
        // a token bound to a different device.
        if let Some(pw) = config.password.as_deref().filter(|s| !s.is_empty()) {
            return password_login(client, config, pw).await;
        }
        if config
            .access_token
            .as_deref()
            .is_some_and(|t| !t.is_empty())
        {
            return access_token_login(client, config).await;
        }
        bail!("matrix login requires either access_token or user_id+password")
    }

    async fn password_login(client: &Client, config: &MatrixConfig, password: &str) -> Result<()> {
        let user_id = config
            .user_id
            .clone()
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                        .with_outcome(::zeroclaw_log::EventOutcome::Failure),
                    "matrix.user_id is required for password login"
                );
                anyhow::Error::msg("matrix.user_id is required for password login")
            })?;
        let mut login = client
            .matrix_auth()
            .login_username(&user_id, password)
            .initial_device_display_name("ZeroClaw");
        if let Some(d) = config.device_id.as_deref()
            && !d.is_empty()
        {
            login = login.device_id(d);
        }
        login.send().await.context("password login failed")?;
        ::zeroclaw_log::record!(
            INFO,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note),
            "matrix: logged in via password"
        );
        Ok(())
    }

    async fn access_token_login(client: &Client, config: &MatrixConfig) -> Result<()> {
        let identity = resolve_access_token_identity(config, &client.homeserver()).await?;
        let user_id = identity.user_id.parse().context("parse matrix.user_id")?;
        let device_id = identity.device_id.ok_or_else(|| {
            ::zeroclaw_log::record!(
                ERROR,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure),
                "matrix: access-token login requires a Matrix device_id"
            );
            anyhow::Error::msg("matrix: access-token login requires a Matrix device_id")
        })?;
        let session = MatrixSession {
            meta: SessionMeta {
                user_id,
                device_id: device_id.into(),
            },
            tokens: SessionTokens {
                access_token: config.access_token.clone().ok_or_else(|| {
                    ::zeroclaw_log::record!(
                        WARN,
                        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                            .with_outcome(::zeroclaw_log::EventOutcome::Failure),
                        "matrix.access_token is required for token login"
                    );
                    anyhow::Error::msg("matrix.access_token is required for token login")
                })?,
                refresh_token: None,
            },
        };
        client
            .matrix_auth()
            .restore_session(session, matrix_sdk::store::RoomLoadSettings::default())
            .await
            .context("attach matrix session via access_token")?;
        ::zeroclaw_log::record!(
            INFO,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note),
            "matrix: logged in via access_token"
        );
        Ok(())
    }

    fn non_empty_config_value(value: Option<&str>) -> Option<String> {
        value
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
    }

    pub(super) async fn resolve_access_token_identity(
        config: &MatrixConfig,
        homeserver: &reqwest::Url,
    ) -> Result<AccessTokenIdentity> {
        let configured_user_id = non_empty_config_value(config.user_id.as_deref());
        let configured_device_id = non_empty_config_value(config.device_id.as_deref());

        if let (Some(user_id), Some(device_id)) =
            (configured_user_id.as_ref(), configured_device_id.as_ref())
        {
            return Ok(AccessTokenIdentity {
                user_id: user_id.clone(),
                device_id: Some(device_id.clone()),
            });
        }

        let whoami = fetch_access_token_whoami(config, homeserver).await?;

        if let Some(ref configured) = configured_user_id
            && configured != &whoami.user_id
        {
            bail!(
                "matrix: configured channels.matrix.user-id ({configured}) does not match Matrix whoami user_id ({})",
                whoami.user_id
            );
        }

        if let (Some(configured), Some(actual)) = (&configured_device_id, &whoami.device_id)
            && configured != actual
        {
            bail!(
                "matrix: configured channels.matrix.device-id ({configured}) does not match Matrix whoami device_id ({actual})"
            );
        }

        if configured_device_id.is_none() && whoami.device_id.is_none() {
            bail!(
                "matrix: whoami response did not include device_id; configure channels.matrix.device-id for access-token login"
            );
        }

        Ok(AccessTokenIdentity {
            user_id: configured_user_id.unwrap_or(whoami.user_id),
            device_id: configured_device_id.or(whoami.device_id),
        })
    }

    async fn fetch_access_token_whoami(
        config: &MatrixConfig,
        homeserver: &reqwest::Url,
    ) -> Result<WhoamiResponse> {
        let access_token = config
            .access_token
            .as_deref()
            .context("matrix: whoami requires access_token")?;
        let url = matrix_client_api_url(homeserver, WHOAMI_ENDPOINT);
        let response = zeroclaw_config::schema::apply_runtime_proxy_to_builder(
            reqwest::Client::builder().timeout(WHOAMI_TIMEOUT),
            "channel.matrix",
        )
        .build()
        .context("matrix: build whoami HTTP client")?
        .get(url)
        .bearer_auth(access_token)
        .send()
        .await
        .context("matrix: whoami request failed")?;
        let status = response.status();

        if !status.is_success() {
            let body = read_whoami_error_body_preview(response).await;
            bail!("matrix: whoami request failed with HTTP {status}: {body}");
        }

        let mut whoami = response
            .json::<WhoamiResponse>()
            .await
            .context("matrix: failed to parse whoami response")?;
        whoami.user_id = whoami.user_id.trim().to_string();
        if whoami.user_id.is_empty() {
            bail!("matrix: whoami response did not include user_id");
        }
        whoami.device_id = whoami
            .device_id
            .map(|device_id| device_id.trim().to_string())
            .filter(|device_id| !device_id.is_empty());

        Ok(whoami)
    }

    async fn read_whoami_error_body_preview(mut response: reqwest::Response) -> String {
        let mut preview = Vec::new();
        let mut truncated = false;

        while preview.len() < WHOAMI_ERROR_BODY_PREVIEW_BYTES {
            let chunk = match response.chunk().await {
                Ok(Some(chunk)) => chunk,
                Ok(None) => break,
                Err(err) => return format!("failed to read response body: {err}"),
            };
            let remaining = WHOAMI_ERROR_BODY_PREVIEW_BYTES - preview.len();
            if chunk.len() > remaining {
                preview.extend_from_slice(&chunk[..remaining]);
                truncated = true;
                break;
            }
            preview.extend_from_slice(&chunk);
        }

        if preview.len() == WHOAMI_ERROR_BODY_PREVIEW_BYTES {
            truncated = true;
        }

        format_whoami_error_body_preview(&preview, truncated)
    }

    fn format_whoami_error_body_preview(preview: &[u8], truncated: bool) -> String {
        if let Ok(error) = serde_json::from_slice::<MatrixErrorResponse>(preview) {
            let errcode = error
                .errcode
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty());
            let message = error
                .error
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty());
            let formatted = match (errcode, message) {
                (Some(errcode), Some(message)) => Some(format!("{errcode}: {message}")),
                (Some(errcode), None) => Some(errcode.to_string()),
                (None, Some(message)) => Some(message.to_string()),
                (None, None) => None,
            };
            if let Some(formatted) = formatted {
                return truncate_with_ellipsis(&formatted, WHOAMI_ERROR_BODY_DISPLAY_CHARS);
            }
        }

        let body = String::from_utf8_lossy(preview).trim().to_string();
        if body.is_empty() {
            return "<empty response body>".to_string();
        }
        let mut body = truncate_with_ellipsis(&body, WHOAMI_ERROR_BODY_DISPLAY_CHARS);
        if truncated {
            body.push_str(" [truncated]");
        }
        body
    }

    fn truncate_with_ellipsis(value: &str, max_chars: usize) -> String {
        let mut chars = value.chars();
        let mut truncated: String = chars.by_ref().take(max_chars).collect();
        if chars.next().is_some() {
            truncated.push_str("...");
        }
        truncated
    }

    fn matrix_client_api_url(homeserver: &reqwest::Url, endpoint_path: &str) -> reqwest::Url {
        let mut url = homeserver.clone();
        let base_path = url.path().trim_end_matches('/');
        let endpoint_path = endpoint_path.trim_start_matches('/');
        let full_path = if base_path.is_empty() || base_path == "/" {
            format!("/{endpoint_path}")
        } else {
            format!("{base_path}/{endpoint_path}")
        };
        url.set_path(&full_path);
        url.set_query(None);
        url.set_fragment(None);
        url
    }

    fn session_blob_from(client: &Client) -> Option<session::SessionBlob> {
        let session = client.matrix_auth().session()?;
        Some(session::SessionBlob {
            user_id: session.meta.user_id.to_string(),
            device_id: session.meta.device_id.to_string(),
            access_token: session.tokens.access_token,
            refresh_token: session.tokens.refresh_token,
        })
    }

    async fn run_recovery(client: &Client, key: &str) {
        use matrix_sdk::encryption::recovery::RecoveryState;

        let recovery = client.encryption().recovery();
        if matches!(recovery.state(), RecoveryState::Enabled) {
            ::zeroclaw_log::record!(
                DEBUG,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note),
                "matrix: recovery already enabled, skipping recover()"
            );
            return;
        }

        let stripped_len = key.chars().filter(|c| !c.is_whitespace()).count();
        diagnose_secret_storage(client, stripped_len).await;

        match recovery.recover_and_fix_backup(key).await {
            Ok(()) => ::zeroclaw_log::record!(
                INFO,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note),
                "matrix: E2EE recovery completed (cross-signing + room keys imported; key backup repaired if inconsistent)"
            ),
            Err(e) => ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                    .with_attrs(::serde_json::json!({"e": e.to_string()})),
                "matrix: E2EE recovery failed: ; full error chain = . If the input length above is unexpected (base58 keys are typically ~58 chars, passphrases vary), the wrong value may be in channels.matrix.recovery-key."
            ),
        }
    }

    async fn diagnose_secret_storage(client: &Client, input_len: usize) {
        use matrix_sdk::ruma::events::secret_storage::{
            default_key::SecretStorageDefaultKeyEventContent, key::SecretStorageKeyEventContent,
        };
        use matrix_sdk::ruma::events::{GlobalAccountDataEventType, StaticEventContent};

        let account = client.account();
        let default_key = match account
            .fetch_account_data_static::<SecretStorageDefaultKeyEventContent>()
            .await
        {
            Ok(Some(raw)) => match raw.deserialize() {
                Ok(content) => Some(content),
                Err(e) => {
                    ::zeroclaw_log::record!(
                        WARN,
                        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                            .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                            .with_attrs(::serde_json::json!({"error": format!("{}", e)})),
                        "matrix: cannot deserialize default secret-storage key event"
                    );
                    None
                }
            },
            Ok(None) => {
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                        .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                        .with_attrs(::serde_json::json!({"input_len": input_len})),
                    "matrix: server has no m.secret_storage.default_key set; recovery cannot proceed (input_len=). Set up Secure Backup in Element first."
                );
                return;
            }
            Err(e) => {
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                        .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                        .with_attrs(::serde_json::json!({"error": format!("{}", e)})),
                    "matrix: failed to fetch default secret-storage key event"
                );
                return;
            }
        };
        let Some(default_key) = default_key else {
            return;
        };
        let key_id = default_key.key_id;

        // Fetch the actual key event for the default key id so we can see
        // whether it has passphrase info (affects which decode path the SDK
        // tries first inside SecretStorageKey::from_account_data).
        let event_type = GlobalAccountDataEventType::SecretStorageKey(key_id.clone());
        match account.fetch_account_data(event_type).await {
            Ok(Some(raw)) => {
                let json = raw.json().get();
                let has_passphrase =
                    json.contains("\"passphrase\"") && json.contains("\"iterations\"");
                ::zeroclaw_log::record!(
                    INFO,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note),
                    &format!(
                        "matrix: secret-storage diagnostics: default_key_id={key_id}, \
                     has_passphrase_info={has_passphrase}, input_len={input_len}. \
                     {}",
                        if has_passphrase {
                            "SDK will try passphrase derivation first; if your input is a base58 key the passphrase MAC will fail and the error you see may be the passphrase error rather than the base58 fallback's error."
                        } else {
                            "SDK will use base58 decoding directly."
                        }
                    )
                );
                let _ = SecretStorageKeyEventContent::TYPE; // keep import live
            }
            Ok(None) => {
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                        .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                        .with_attrs(::serde_json::json!({"key_id": key_id})),
                    "matrix: default key id has no corresponding key event on the account — secret storage is in an inconsistent state. Re-running Secure Backup setup in Element will repair this."
                );
            }
            Err(e) => {
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                        .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                        .with_attrs(
                            ::serde_json::json!({"error": format!("{}", e), "key_id": key_id})
                        ),
                    "matrix: failed to fetch key event for"
                );
            }
        }
    }

    pub(super) fn normalize_recipient(id_or_alias: &str) -> (&str, bool) {
        if !id_or_alias.contains("||") {
            return (id_or_alias, false);
        }
        let chosen = id_or_alias
            .split("||")
            .map(str::trim)
            .filter(|s| s.starts_with('!') || s.starts_with('#'))
            .last()
            .unwrap_or(id_or_alias);
        (chosen, true)
    }

    pub(super) async fn resolve_room(
        client: &Client,
        cache: &Arc<RwLock<HashMap<String, OwnedRoomId>>>,
        id_or_alias: &str,
    ) -> Result<OwnedRoomId> {
        let (id_or_alias, normalized) = normalize_recipient(id_or_alias);
        if normalized {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                    .with_attrs(::serde_json::json!({"id_or_alias": id_or_alias})),
                "matrix: recipient contains `||`; using as the room target. Update channels.matrix or cron `delivery.to` to a plain room id/alias to silence this warning."
            );
        }
        if id_or_alias.starts_with('!') {
            return id_or_alias
                .parse::<matrix_sdk::ruma::OwnedRoomId>()
                .with_context(|| format!("parse room id {id_or_alias}"));
        }
        if !id_or_alias.starts_with('#') {
            bail!("matrix: not a room id or alias: {id_or_alias}");
        }
        if let Some(id) = cache.read().await.get(id_or_alias) {
            return Ok(id.clone());
        }
        let alias: &RoomAliasId = id_or_alias
            .try_into()
            .with_context(|| format!("parse room alias {id_or_alias}"))?;
        let resp = client
            .resolve_room_alias(alias)
            .await
            .with_context(|| format!("resolve room alias {id_or_alias}"))?;
        cache
            .write()
            .await
            .insert(id_or_alias.to_string(), resp.room_id.clone());
        Ok(resp.room_id)
    }
}

// ─── inbound ───────────────────────────────────────────────────────────────
mod inbound {
    use std::{
        collections::{HashMap, HashSet},
        sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        },
        time::{Duration, SystemTime},
    };

    use matrix_sdk::{
        Client, Room, RoomState,
        config::SyncSettings,
        event_handler::RawEvent,
        ruma::{
            OwnedEventId, OwnedRoomId, OwnedUserId, RoomId, UserId,
            events::{
                AnySyncTimelineEvent,
                direct::DirectEventContent,
                reaction::{OriginalSyncReactionEvent, ReactionEventContent},
                relation::Annotation,
                room::{
                    encrypted::OriginalSyncRoomEncryptedEvent,
                    member::{MembershipState, StrippedRoomMemberEvent},
                    message::{MessageType, OriginalSyncRoomMessageEvent, Relation},
                },
            },
            serde::Raw,
        },
    };
    use serde_json::Value as JsonValue;
    use tokio::sync::{Mutex as TokioMutex, RwLock as TokioRwLock, mpsc};

    use super::{allowlist, approval, context as ctx_mod, mention};
    use zeroclaw_api::{channel::ChannelMessage, media::MediaAttachment};
    use zeroclaw_config::schema::MatrixConfig;

    pub(super) const SYNC_LONGPOLL_TIMEOUT: Duration = Duration::from_secs(30);

    #[derive(Clone)]
    pub(super) struct HandlerCtx {
        pub config: Arc<MatrixConfig>,
        /// ZeroClaw alias for `[channels.matrix.<alias>]` so session_key
        /// construction can scope by bot instance.
        pub alias: String,
        /// Resolves inbound external peers from canonical state at message-time.
        /// No cache (see AGENTS.md "Single Source Of Truth").
        pub peer_resolver: Arc<dyn Fn() -> Vec<String> + Send + Sync>,
        pub transcription: Option<super::TranscriptionResolver>,
        pub workspace_dir: Option<Arc<std::path::PathBuf>>,
        pub tx: mpsc::Sender<ChannelMessage>,
        pub pending_approvals: Arc<TokioMutex<crate::matrix::approval::State>>,
        pub threads_seen: Arc<TokioRwLock<HashSet<OwnedEventId>>>,
        pub bot_user_id: OwnedUserId,
        pub bot_display_name: Arc<TokioRwLock<Option<String>>>,
        pub initial_sync_done: Arc<AtomicBool>,
        /// Event ids of inbound events that arrived as `m.room.encrypted` and
        /// could not be decrypted. Tracked so the bot reacts ❓ exactly once
        /// per event across sync catchup deliveries.
        pub undecryptable_seen: Arc<TokioMutex<HashSet<OwnedEventId>>>,
        /// SDK client for outbound side-effects that must bypass the
        /// orchestrator (the owner notice DM). `None` in unit tests that
        /// drive `handle_message` without a logged-in client.
        pub client: Option<Client>,
        /// Shared with [`super::MatrixChannel`]: DM room cache for the owner
        /// notice, keyed by the configured owner user ID.
        pub owner_notice_room: Arc<TokioMutex<Option<(String, OwnedRoomId)>>>,
        /// Shared with [`super::MatrixChannel`]: owner-notice throttle map.
        pub owner_notice_throttle:
            Arc<std::sync::Mutex<HashMap<(String, String), std::time::Instant>>>,
    }

    /// Register the inbound event handlers on `client`. The returned guards
    /// keep the handlers alive; drop them to deregister.
    pub(super) fn register_event_handlers(
        client: &Client,
        ctx: &HandlerCtx,
    ) -> [matrix_sdk::event_handler::EventHandlerDropGuard; 4] {
        let handler_ctx = ctx.clone();
        let message_handler = client.add_event_handler(
            move |ev: OriginalSyncRoomMessageEvent, room: Room, raw: RawEvent| {
                let ctx = handler_ctx.clone();
                async move {
                    if let Err(e) = handle_message(ctx, ev, room, raw).await {
                        ::zeroclaw_log::record!(
                            WARN,
                            ::zeroclaw_log::Event::new(
                                module_path!(),
                                ::zeroclaw_log::Action::Note
                            )
                            .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                            .with_attrs(::serde_json::json!({"error": format!("{}", e)})),
                            "matrix: handle_message failed"
                        );
                    }
                }
            },
        );
        let message_guard = client.event_handler_drop_guard(message_handler);

        // Surface inbound events the SDK couldn't decrypt by reacting ❓ on
        // the encrypted event so the operator notices a key gap in chat
        // instead of silent dropping. Best-effort: prophylactic in normally-
        // healthy rooms where decryption succeeds.
        let encrypted_ctx = ctx.clone();
        let encrypted_handler =
            client.add_event_handler(move |ev: OriginalSyncRoomEncryptedEvent, room: Room| {
                let ctx = encrypted_ctx.clone();
                async move {
                    handle_undecryptable(ctx, ev, room).await;
                }
            });
        let encrypted_guard = client.event_handler_drop_guard(encrypted_handler);

        // SDK 0.19 dispatches decrypted timeline events by their inner event
        // type, so this receives m.reaction in both encrypted and plain rooms.
        let reaction_ctx = ctx.clone();
        let reaction_handler =
            client.add_event_handler(move |ev: OriginalSyncReactionEvent, room: Room| {
                let ctx = reaction_ctx.clone();
                async move {
                    if room.state() != RoomState::Joined {
                        return;
                    }
                    approval::try_resolve_reaction(
                        approval::ReactionPolicy {
                            pending: &ctx.pending_approvals,
                            bot_user_id: room.client().user_id(),
                            peers: &(ctx.peer_resolver)(),
                            allowed_rooms: &ctx.config.allowed_rooms,
                        },
                        &ev.sender,
                        &ev.content.relates_to.event_id,
                        &ev.content.relates_to.key,
                        room.room_id().as_str(),
                    )
                    .await;
                }
            });
        let reaction_guard = client.event_handler_drop_guard(reaction_handler);

        // matrix-sdk delivers an invite as the invited room's stripped
        // `m.room.member` state event ("invites are special" in the
        // add_event_handler docs). Without an acceptor here the bot stayed in
        // `invited` state forever and silently missed every message in rooms
        // it was invited to — the SDK never joins on the user's behalf.
        let invite_ctx = ctx.clone();
        let invite_handler =
            client.add_event_handler(move |ev: StrippedRoomMemberEvent, room: Room| {
                let ctx = invite_ctx.clone();
                async move {
                    handle_room_invite(&ctx, &ev, room);
                }
            });
        let invite_guard = client.event_handler_drop_guard(invite_handler);

        [message_guard, encrypted_guard, reaction_guard, invite_guard]
    }

    pub(super) async fn run_sync_loop(client: Client, ctx: HandlerCtx) -> anyhow::Result<()> {
        let _handler_guards = register_event_handlers(&client, &ctx);

        ::zeroclaw_log::record!(
            INFO,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note),
            "matrix: starting sync loop"
        );
        let sync_settings = SyncSettings::default().timeout(SYNC_LONGPOLL_TIMEOUT);
        if let Err(e) = client.sync_once(sync_settings.clone()).await {
            ::zeroclaw_log::record!(
                ERROR,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(::serde_json::json!({
                        "phase": "initial_sync",
                        "error": format!("{}", e),
                    })),
                "matrix: initial sync failed"
            );
            return Err(anyhow::Error::msg(format!(
                "matrix initial sync failed: {e}"
            )));
        }
        ctx.initial_sync_done.store(true, Ordering::SeqCst);
        log_effective_gates(&client, &ctx).await;
        client.sync(sync_settings).await.map_err(|e| {
            ::zeroclaw_log::record!(
                ERROR,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(::serde_json::json!({
                        "phase": "sync_loop",
                        "error": format!("{}", e),
                    })),
                "matrix: sync loop failed"
            );
            anyhow::Error::msg(format!("matrix sync loop failed: {e}"))
        })
    }

    /// Log the isolation gates that will actually run, once, right after the
    /// initial sync when the joined-room list is known. Everything is
    /// resolved from the canonical config and client state at this moment
    /// and nothing is retained. Two lines matter for operations:
    /// the INFO summary shows what loaded, and one WARN per `allowed_rooms`
    /// entry that matches no joined room surfaces the class of misconfig
    /// (suffix, typo, foreign room) that otherwise silences the channel
    /// with no visible symptom.
    async fn log_effective_gates(client: &Client, ctx: &HandlerCtx) {
        let joined: Vec<String> = client
            .rooms()
            .into_iter()
            .filter(|room| room.state() == RoomState::Joined)
            .map(|room| room.room_id().to_string())
            .collect();
        let peers = (ctx.peer_resolver)();
        ::zeroclaw_log::record!(
            INFO,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note).with_attrs(
                ::serde_json::json!({
                    "alias": &ctx.alias,
                    "allowed_rooms": &ctx.config.allowed_rooms,
                    "joined_rooms": joined.len(),
                    "peers": peers.len(),
                    "mention_only": ctx.config.mention_only,
                })
            ),
            "matrix: effective gates (allowed_rooms, joined count, peer count, mention_only)"
        );
        for entry in allowlist::unmatched_allowed_rooms(&ctx.config.allowed_rooms, &joined) {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_attrs(::serde_json::json!({
                        "allowed_rooms_entry": entry,
                        "joined_rooms": &joined,
                    })),
                "matrix: allowed_rooms entry matches no joined room"
            );
        }
    }

    /// React ❓ on any inbound event the SDK delivered as still-encrypted
    /// (decryption failed or no keys available). Skips the bot's own
    /// events, non-Joined rooms, and any event already reacted to in this
    /// process. Reaction send failures are warn-logged, not propagated.
    async fn handle_undecryptable(ctx: HandlerCtx, ev: OriginalSyncRoomEncryptedEvent, room: Room) {
        if room.state() != RoomState::Joined {
            return;
        }
        if ev.sender == ctx.bot_user_id {
            return;
        }
        let event_id = ev.event_id.clone();
        let already = {
            let mut seen = ctx.undecryptable_seen.lock().await;
            !seen.insert(event_id.clone())
        };
        if already {
            return;
        }
        ::zeroclaw_log::record!(
            INFO,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note),
            &format!(
                "matrix: reacting ❓ to undecryptable event {} from {}",
                event_id, ev.sender
            )
        );
        let content =
            ReactionEventContent::new(Annotation::new(event_id.clone(), "❓".to_string()));
        if let Err(e) = room.send(content).await {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                    .with_attrs(
                        ::serde_json::json!({"error": format!("{}", e), "event_id": event_id})
                    ),
                "matrix: failed to react ❓ on undecryptable event"
            );
        }
    }

    /// Outcome of [`invite_admission`].
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(super) enum InviteDecision {
        /// Join the room.
        Accept,
        /// The message-path gate refuses the inviter or the room.
        NotAllowed,
        /// The inviter is admitted only by a `*` grant and `allowed_rooms` is
        /// empty, so accepting would let any Matrix user pull the bot into a
        /// room of their choosing.
        WildcardOnly,
    }

    /// Decide whether an invite of the bot into `room_id` by `inviter` should
    /// be auto-accepted.
    ///
    /// First the message-path gate: the inviter must be an allowed peer and,
    /// when `allowed_rooms` is non-empty, the room must be listed, so a sender
    /// who could not talk to the bot in a joined room cannot pull the bot into
    /// a new one either. An empty peer set denies everyone.
    ///
    /// Then, when `allowed_rooms` is empty, the inviter must be admitted by a
    /// *named* grant: a `*` grant lets a sender talk to the bot in rooms the
    /// operator put it in, but not choose new rooms for it. Without this, an
    /// open peer set with no room allowlist would let any account on any
    /// federated homeserver invite the bot into a room it controls.
    ///
    /// Pure so the gate is unit-testable without a homeserver double.
    pub(super) fn invite_admission(
        allowed_peers: &[String],
        allowed_rooms: &[String],
        room_id: &str,
        inviter: &str,
    ) -> InviteDecision {
        if !allowlist::user_allowed(allowed_peers, inviter)
            || !allowlist::room_allowed_static(allowed_rooms, room_id)
        {
            return InviteDecision::NotAllowed;
        }
        if allowed_rooms.is_empty()
            && !allowlist::user_allowed(&allowlist::named_peers(allowed_peers), inviter)
        {
            return InviteDecision::WildcardOnly;
        }
        InviteDecision::Accept
    }

    /// Accept room invites addressed at the bot.
    ///
    /// Invites arrive as stripped `m.room.member` state on the invited room
    /// (`StrippedRoomMemberEvent`). Events for other users' memberships and
    /// non-invite transitions (including the bot's own join echo after a
    /// successful accept) are filtered by the guards below, so the accept loop
    /// terminates in one round-trip.
    ///
    /// The inviter is taken from the bot's stored membership
    /// (`Room::invite_details`), not from the event being handled. matrix-sdk
    /// runs this handler for every event in the room's `invite_state`, and
    /// most of that list is the inviting server's unsigned
    /// `invite_room_state`: a hostile server could include a member event for
    /// the bot naming an allowed peer as `sender`. The store keeps the last
    /// member event for the bot, which is the invite event the bot's own
    /// homeserver appended after checking it (Synapse appends it last). Only
    /// a handled event whose sender matches that stored invite proceeds, so a
    /// forged event naming someone else is ignored.
    ///
    /// Everything past the cheap event filters runs in a spawned task.
    /// matrix-sdk awaits event handlers while it processes a sync response, so
    /// the store read in `invite_details` cannot complete from inside the
    /// handler, and awaiting `/join` here would stall every other event in that
    /// sync for a homeserver round-trip (longer for a DM, which also writes
    /// account data).
    fn handle_room_invite(ctx: &HandlerCtx, ev: &StrippedRoomMemberEvent, room: Room) {
        // Only invites that name the bot as their target concern us.
        if ev.content.membership != MembershipState::Invite || ev.state_key != ctx.bot_user_id {
            return;
        }
        // `join()` is only meaningful from Invited state; stale member events
        // replayed in joined/left rooms must not re-join.
        if room.state() != RoomState::Invited {
            return;
        }
        let ctx = ctx.clone();
        let claimed_sender = ev.sender.clone();
        zeroclaw_spawn::spawn!(async move {
            accept_room_invite(&ctx, &claimed_sender, room).await;
        });
    }

    /// Resolve the stored inviter, apply [`invite_admission`], and join.
    /// Runs off the sync path; see [`handle_room_invite`].
    async fn accept_room_invite(ctx: &HandlerCtx, claimed_sender: &UserId, room: Room) {
        // The room may have left `Invited` while this task waited (joined by
        // a task for a duplicate invite event, or the invite was withdrawn);
        // that is not a failure worth a warning.
        if room.state() != RoomState::Invited {
            return;
        }
        let room_id = room.room_id().as_str();
        let inviter = match room.invite_details().await {
            Ok(invite) => invite.inviter_id,
            Err(e) => {
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                        .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                        .with_attrs(::serde_json::json!({
                            "room": room_id,
                            "error": format!("{e}"),
                        })),
                    "matrix: cannot resolve inviter for room invite"
                );
                return;
            }
        };
        let inviter = inviter.as_str();
        if claimed_sender.as_str() != inviter {
            ::zeroclaw_log::record!(
                DEBUG,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_attrs(::serde_json::json!({
                        "claimed_sender": claimed_sender.as_str(),
                        "inviter": inviter,
                        "room": room_id,
                    })),
                "matrix: ignore stripped invite event that is not the stored invite"
            );
            return;
        }
        let allowed_peers = (ctx.peer_resolver)();
        match invite_admission(&allowed_peers, &ctx.config.allowed_rooms, room_id, inviter) {
            InviteDecision::Accept => {}
            InviteDecision::NotAllowed => {
                ::zeroclaw_log::record!(
                    DEBUG,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                        .with_attrs(::serde_json::json!({"inviter": inviter, "room": room_id})),
                    "matrix: decline invite from non-allowed sender or room"
                );
                return;
            }
            InviteDecision::WildcardOnly => {
                ::zeroclaw_log::record!(
                    INFO,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                        .with_attrs(::serde_json::json!({"inviter": inviter, "room": room_id})),
                    "matrix: decline invite admitted only by wildcard peer grant"
                );
                return;
            }
        }
        match room.join().await {
            Ok(()) => ::zeroclaw_log::record!(
                INFO,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_attrs(::serde_json::json!({"inviter": inviter, "room": room_id})),
                "matrix: accepted room invite"
            ),
            Err(e) => ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                    .with_attrs(::serde_json::json!({
                        "inviter": inviter,
                        "room": room_id,
                        "error": format!("{e}"),
                    })),
                "matrix: failed to accept room invite"
            ),
        }
    }

    /// Minimum interval between owner notices for the same (sender, room)
    /// pair. Matrix has no transport-level flood gate (unlike Telegram's Bot
    /// API), so the channel throttles its own notices — without this a
    /// determined spammer could turn the operator's DM into a firehose.
    const OWNER_NOTICE_THROTTLE: Duration = Duration::from_secs(300);

    /// Sliding-window throttle admission: returns true (and records `now`)
    /// when both the (sender, room) pair and the per-alias aggregate are
    /// outside the [`OWNER_NOTICE_THROTTLE`] window, false otherwise.
    ///
    /// The per-pair slot alone cannot bound the operator's DM: a spammer
    /// rotating senders (or rooms) would keep every pair inside its own
    /// budget while the total flow to the owner stays a firehose. The
    /// aggregate slot caps the whole alias at one notice per window. It
    /// lives in the same map under `(alias, "")` — a real pair can never
    /// collide with it because a room id is never empty. The map stays
    /// bounded in practice because every admission rewrites its slot and
    /// keys are only created by real turn-away events.
    pub(super) fn owner_notice_throttle_admits(
        throttle: &mut HashMap<(String, String), std::time::Instant>,
        alias: &str,
        sender: &str,
        room_id: &str,
        now: std::time::Instant,
    ) -> bool {
        let pair = (sender.to_string(), room_id.to_string());
        let aggregate = (alias.to_string(), String::new());
        let pair_ready = match throttle.get(&pair) {
            Some(last) => now.duration_since(*last) >= OWNER_NOTICE_THROTTLE,
            None => true,
        };
        let aggregate_ready = match throttle.get(&aggregate) {
            Some(last) => now.duration_since(*last) >= OWNER_NOTICE_THROTTLE,
            None => true,
        };
        if !pair_ready || !aggregate_ready {
            return false;
        }
        throttle.insert(pair, now);
        throttle.insert(aggregate, now);
        true
    }

    /// Bounded single-line preview of the turned-away message for the owner
    /// notice: whitespace-collapsed, `PREVIEW_MAX_CHARS` cap with an
    /// ellipsis — the same contract as the Telegram owner notice.
    pub(super) fn owner_notice_preview(body: &str) -> String {
        const PREVIEW_MAX_CHARS: usize = 160;
        let collapsed: String = body.split_whitespace().collect::<Vec<_>>().join(" ");
        let mut preview: String = collapsed.chars().take(PREVIEW_MAX_CHARS).collect();
        if collapsed.chars().count() > PREVIEW_MAX_CHARS {
            preview.push('…');
        }
        preview
    }

    /// Compose the operator-facing heads-up for a message the sender
    /// allowlist turned away. The authorization hint is static copy: Matrix
    /// admits users through `peer_groups` configuration, so unlike the
    /// Telegram notice there is no bind command to name.
    pub(super) fn compose_owner_notice(
        sender: &str,
        room_id: &str,
        preview: &str,
        alias: &str,
    ) -> String {
        zeroclaw_runtime::i18n::get_required_cli_string_with_args(
            "channel-matrix-unauthorized-owner-notice",
            &[
                ("sender", sender),
                ("room", room_id),
                ("preview", preview),
                ("alias", alias),
            ],
        )
    }

    /// Gate and compose an owner notice for a turned-away sender. Returns
    /// `(notice, owner, client)` when the alias configures `owner_user_id`
    /// (non-blank), the (sender, room) pair is outside the throttle window,
    /// and a logged-in client is available; `None` otherwise, in which case
    /// the drop stays exactly as silent as before this feature.
    pub(super) fn prepare_owner_notice(
        ctx: &HandlerCtx,
        sender: &str,
        room_id: &str,
        body: &str,
    ) -> Option<(String, String, Client)> {
        let owner = ctx.config.owner_user_id.as_deref()?.trim();
        if owner.is_empty() {
            return None;
        }
        {
            let mut throttle = ctx.owner_notice_throttle.lock().ok()?;
            if !owner_notice_throttle_admits(
                &mut throttle,
                &ctx.alias,
                sender,
                room_id,
                std::time::Instant::now(),
            ) {
                return None;
            }
        }
        let notice = compose_owner_notice(sender, room_id, &owner_notice_preview(body), &ctx.alias);
        let client = ctx.client.clone()?;
        Some((notice, owner.to_string(), client))
    }

    /// Prepare a replacement for the account's direct-room mapping only
    /// when the existing account data can be read and decoded. A successful
    /// lookup with no event is the only case that starts with an empty map.
    pub(super) fn owner_notice_direct_mapping(
        current: matrix_sdk::Result<Option<Raw<DirectEventContent>>>,
        user_id: &UserId,
        room_id: &RoomId,
    ) -> anyhow::Result<DirectEventContent> {
        let mut direct = current?
            .map(|raw| raw.deserialize())
            .transpose()?
            .unwrap_or_default();
        // Replace only the owner's entry: it may hold a stale room the
        // owner left. Keep every other user's DM classification intact.
        direct.insert(user_id.to_owned().into(), vec![room_id.to_owned()]);
        Ok(direct)
    }

    /// Resolve the persisted owner DM when its delivery is still appropriate.
    async fn reusable_owner_dm(client: &Client, owner: &UserId) -> Option<Room> {
        use matrix_sdk::{RoomMemberships, ruma::events::room::member::MembershipState};

        let room = client.get_dm_room(owner)?;
        let member = room.get_member(owner).await.ok()??;
        match member.membership() {
            MembershipState::Join => Some(room),
            MembershipState::Invite => {
                // The owner cannot read the room yet. Only reuse a pending
                // DM containing the bot and the owner as its active participants.
                let bot = client.user_id()?;
                let members = room.members(RoomMemberships::ACTIVE).await.ok()?;
                let private = members.len() == 2
                    && members
                        .iter()
                        .all(|member| member.user_id() == bot || member.user_id() == owner);
                private.then_some(room)
            }
            _ => None,
        }
    }

    /// Deliver the owner heads-up DM off the serial inbound loop. Reuses the
    /// cached DM room while it still belongs to the configured owner, falls
    /// back to an existing DM with that user, and creates one (`is_direct`,
    /// encrypted when the SDK's e2e feature is on) as a last resort. Any
    /// failure is logged as a failure event — never silently dropped — and
    /// never re-fires anything at the turned-away sender, who by design
    /// receives no public stub.
    async fn deliver_owner_notice(
        client: Client,
        room_cache: Arc<TokioMutex<Option<(String, OwnedRoomId)>>>,
        owner: String,
        notice: String,
        alias: String,
    ) {
        let result = async {
            let user_id: OwnedUserId = owner.parse().map_err(|e| {
                anyhow::Error::msg(format!(
                    "matrix: owner_user_id {owner:?} is not a valid MXID: {e}"
                ))
            })?;
            let room = {
                let mut cache = room_cache.lock().await;
                let cached = cache
                    .as_ref()
                    .filter(|(cached_owner, _)| cached_owner == &owner)
                    .and_then(|(_, room_id)| client.get_room(room_id));
                match cached {
                    Some(room) => room,
                    None => {
                        // `get_dm_room` resolves through the persisted
                        // `m.direct` account data, which can point at a room
                        // the owner already left (typical after a bot
                        // restart): a notice sent there would land in a room
                        // the owner no longer reads, with no error. Reuse a
                        // DM with a joined owner or a safe pending invitation.
                        let existing = reusable_owner_dm(&client, &user_id).await;
                        let room =
                            match existing {
                                Some(room) => room,
                                None => {
                                    let room = client.create_dm(&user_id).await.map_err(|e| {
                                        anyhow::Error::msg(format!(
                                            "matrix: failed to create owner DM: {e}"
                                        ))
                                    })?;
                                    // Classify the fresh room as a DM in the
                                    // bot's account data: the homeserver does
                                    // not manage `m.direct`, so without this
                                    // clients (Element) render the owner notice
                                    // room as an ordinary room instead of under
                                    // People. Best-effort — a failure here only
                                    // degrades presentation, never the notice.
                                    let account = client.account();
                                    let result: anyhow::Result<()> = async {
                                        let direct = owner_notice_direct_mapping(
                                            account.account_data::<DirectEventContent>().await,
                                            &user_id,
                                            room.room_id(),
                                        )?;
                                        account.set_account_data(direct).await?;
                                        Ok(())
                                    }
                                    .await;
                                    if let Err(e) = result {
                                        ::zeroclaw_log::record!(
                                            WARN,
                                            ::zeroclaw_log::Event::new(
                                                module_path!(),
                                                ::zeroclaw_log::Action::Note
                                            )
                                            .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                                            .with_attrs(::serde_json::json!({
                                                "error": e.to_string(),
                                            })),
                                            "matrix: failed to mark owner DM as direct"
                                        );
                                    }
                                    room
                                }
                            };
                        *cache = Some((owner.clone(), room.room_id().to_owned()));
                        room
                    }
                }
            };
            room.send(
                matrix_sdk::ruma::events::room::message::RoomMessageEventContent::text_plain(
                    &notice,
                ),
            )
            .await
            .map_err(|e| anyhow::Error::msg(format!("matrix: owner notice send failed: {e}")))?;
            Ok::<_, anyhow::Error>(())
        }
        .await;
        if let Err(err) = result {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(::serde_json::json!({
                        "alias": alias,
                        "owner": owner,
                        "error": err.to_string(),
                    })),
                "matrix: owner notice delivery failed; owner was not notified"
            );
        }
    }

    async fn handle_message(
        ctx: HandlerCtx,
        ev: OriginalSyncRoomMessageEvent,
        room: Room,
        raw: RawEvent,
    ) -> anyhow::Result<()> {
        if room.state() != RoomState::Joined {
            return Ok(());
        }
        if ev.sender == ctx.bot_user_id {
            return Ok(());
        }

        let reply_target = extract_in_reply_to(&raw);
        let body = ctx_mod::body_for(&ev.content.msgtype);
        // A thread's compatibility relation is not a rich reply.
        let is_thread_fallback = matches!(
            ev.content.relates_to.as_ref(),
            Some(Relation::Thread(thread)) if thread.is_falling_back
        );
        let body = if reply_target.is_some() && !is_thread_fallback {
            ctx_mod::strip_reply_fallback(&body).to_owned()
        } else {
            body
        };
        let sender = ev.sender.as_str();
        let room_id = room.room_id().as_str();
        let allowed_peers = (ctx.peer_resolver)();
        let sender_allowed = allowlist::user_allowed(&allowed_peers, sender);
        let room_allowed = allowlist::room_allowed_static(&ctx.config.allowed_rooms, room_id);

        if let Some((token, response)) = approval::parse_reply(&body)
            && ctx.pending_approvals.lock().await.resolve_reply(
                &token,
                response,
                sender_allowed && room_allowed,
                room_id,
            )
        {
            return Ok(());
        }

        if !sender_allowed {
            // Isolation-gate drops are security-relevant: they must be
            // visible at the default log level, or a misconfigured gate is
            // indistinguishable from a dead channel.
            //
            // Owner heads-up: unlike Telegram's public stub, a Matrix
            // turn-away is invisible to everyone, so when the alias
            // configures `owner_user_id` the operator gets a throttled DM
            // naming the sender, the room, and a bounded preview. Composed
            // inline (deterministic for tests); the DM round-trips off the
            // serial inbound loop so a slow homeserver cannot head-of-line
            // block authorized traffic behind a rejected one.
            if let Some((notice, owner, client)) =
                prepare_owner_notice(&ctx, sender, room_id, &body)
            {
                let delivery = deliver_owner_notice(
                    client,
                    ctx.owner_notice_room.clone(),
                    owner,
                    notice,
                    ctx.alias.clone(),
                );
                #[cfg(test)]
                delivery.await;
                #[cfg(not(test))]
                let _delivery_task = ::zeroclaw_spawn::spawn!(delivery);
            }
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_attrs(::serde_json::json!({"sender": sender})),
                "matrix: drop message from non-allowed sender"
            );
            return Ok(());
        }
        if !room_allowed {
            ::zeroclaw_log::record!(
                INFO,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_attrs(::serde_json::json!({"room_id": room_id})),
                "matrix: drop message from non-allowed room"
            );
            return Ok(());
        }

        // Fetch the reply parent at most once for the mention_only gate and
        // the parent-media path below (Room::event always hits the homeserver).
        let mut cached_reply_parent = None;

        let mention_user_ids = extract_mentions_user_ids(&raw);
        let display_name = ctx.bot_display_name.read().await.clone();
        if ctx.config.mention_only && is_group_room(&room).await {
            let mentioned = mention::is_mentioned(
                &ctx.bot_user_id,
                display_name.as_deref(),
                mention_user_ids.as_deref(),
                &body,
            );
            // Reply-to-bot bypasses the mention gate (Telegram parity). Fetch the
            // parent only when the body/mention list alone would drop the turn.
            let reply_to_bot = if mentioned {
                false
            } else if let Some(reply_id) = reply_target.as_ref() {
                match room.event(reply_id, None).await {
                    Ok(timeline_event) => {
                        let is_bot = timeline_event
                            .sender()
                            .as_ref()
                            .is_some_and(|sender| sender == &ctx.bot_user_id);
                        cached_reply_parent = Some(timeline_event);
                        is_bot
                    }
                    Err(e) => {
                        ::zeroclaw_log::record!(
                            DEBUG,
                            ::zeroclaw_log::Event::new(
                                module_path!(),
                                ::zeroclaw_log::Action::Note
                            )
                            .with_attrs(::serde_json::json!({
                                "error": format!("{e}"),
                                "reply_id": reply_id,
                            })),
                            "matrix: failed to fetch reply parent for mention_only gate"
                        );
                        false
                    }
                }
            } else {
                false
            };
            if !mention::admit_group_message(mentioned, reply_to_bot) {
                ::zeroclaw_log::record!(
                    INFO,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                        .with_attrs(::serde_json::json!({"sender": sender})),
                    "matrix: drop unmentioned message from"
                );
                return Ok(());
            }
        }

        use matrix_sdk::ruma::events::room::message::{FormattedBody, MessageFormat};

        #[derive(serde::Deserialize)]
        struct FormattedEvent {
            content: FormattedBody,
        }

        let formatted_html = mention::goal_command_token_start(&body)
            .filter(|&index| {
                body.get(..index)
                    .is_some_and(|address| !address.trim().is_empty())
            })
            .and_then(|_| serde_json::from_str::<FormattedEvent>(raw.get()).ok())
            .filter(|event| matches!(event.content.format, MessageFormat::Html))
            .map(|event| event.content.body);
        let normalized_goal_command = mention::normalize_addressed_goal_command(
            &ctx.bot_user_id,
            display_name.as_deref(),
            mention_user_ids.as_deref(),
            &body,
            formatted_html.as_deref(),
        );
        let is_goal_command = normalized_goal_command.is_some();
        // An edit (`m.replace`) carries no thread relation of its own and can
        // never be a thread root, so it takes its session and reply anchor
        // from the event it replaces. When that event cannot be fetched the
        // edit's conversation is unknown, so it is dropped rather than
        // filed under a guessed session.
        let (anchor_event_id, thread_id) = match extract_replaced_event_id(&raw) {
            Some(original) => match room.event(&original, None).await {
                Ok(timeline_event) => {
                    let original_json = timeline_event.into_raw().json().get().to_owned();
                    match replacement_target_thread(&original_json, sender) {
                        Ok(thread_id) => (original, thread_id),
                        Err(reason) => {
                            ::zeroclaw_log::record!(
                                DEBUG,
                                ::zeroclaw_log::Event::new(
                                    module_path!(),
                                    ::zeroclaw_log::Action::Note
                                )
                                .with_attrs(::serde_json::json!({
                                    "edit": ev.event_id,
                                    "replaced": original,
                                    "reason": reason,
                                })),
                                "matrix: dropping invalid edit"
                            );
                            return Ok(());
                        }
                    }
                }
                Err(e) => {
                    ::zeroclaw_log::record!(
                        WARN,
                        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                            .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                            .with_attrs(::serde_json::json!({
                                "error": format!("{e}"),
                                "edit": ev.event_id,
                                "replaced": original,
                            })),
                        "matrix: dropping edit whose replaced event could not be fetched"
                    );
                    return Ok(());
                }
            },
            None => (ev.event_id.clone(), extract_thread_id(&raw)),
        };
        let mut content = normalized_goal_command.unwrap_or_else(|| body.clone());
        // The preamble must not change how the runtime reads the message: it
        // goes after a leading `/think:` directive, and runtime slash commands
        // (`/new`, `/stop`) and Goal commands get none. Those still count as
        // the thread's first visit, as their own threaded reply would anyway.
        if let Some(tid) = thread_id.as_ref()
            && ctx_mod::claim_first_visit(&ctx.threads_seen, tid).await
            && !is_goal_command
            && let Some(at) = crate::orchestrator::context_insertion_point("matrix", &content)
        {
            match room.event(tid, None).await {
                Ok(timeline_event) => {
                    if let Some((root_sender, root_body)) =
                        extract_root_summary(timeline_event.into_raw())
                    {
                        content.insert_str(at, &ctx_mod::format_preamble(&root_sender, &root_body));
                    }
                }
                Err(e) => ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                        .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                        .with_attrs(::serde_json::json!({"error": format!("{}", e), "tid": tid})),
                    "matrix: failed to fetch thread root"
                ),
            }
        }

        let media_kind = match &ev.content.msgtype {
            MessageType::Image(m) => Some(MediaInfo::new(
                m.source.clone(),
                m.body.clone(),
                m.info.as_ref().and_then(|i| i.mimetype.clone()),
                MediaCategory::Image,
            )),
            MessageType::File(m) => Some(MediaInfo::new(
                m.source.clone(),
                m.body.clone(),
                m.info.as_ref().and_then(|i| i.mimetype.clone()),
                MediaCategory::File,
            )),
            MessageType::Video(m) => Some(MediaInfo::new(
                m.source.clone(),
                m.body.clone(),
                m.info.as_ref().and_then(|i| i.mimetype.clone()),
                MediaCategory::Video,
            )),
            MessageType::Audio(m) => {
                let kind = if is_voice_message(&raw) {
                    MediaCategory::Voice
                } else {
                    MediaCategory::Audio
                };
                let mime = m.info.as_ref().and_then(|i| i.mimetype.clone());
                let file_name = m
                    .filename
                    .as_deref()
                    .filter(|f| !f.is_empty())
                    .unwrap_or(&m.body)
                    .to_string();
                Some(MediaInfo::new(m.source.clone(), file_name, mime, kind))
            }
            _ => None,
        };
        // Read off this event alone: a reply whose parent is a voice note
        // stays text-origin.
        let voice_origin = media_kind
            .as_ref()
            .is_some_and(|info| matches!(info.kind, MediaCategory::Voice));

        if let Some(info) = media_kind {
            content = attach_media(
                &room,
                &info,
                ctx.workspace_dir.as_deref(),
                &body,
                content,
                ctx.transcription.as_ref(),
            )
            .await;
        } else if !is_goal_command && let Some(reply_id) = reply_target.as_ref() {
            let parent = if let Some(cached) = cached_reply_parent.take() {
                Ok(cached)
            } else {
                room.event(reply_id, None).await
            };
            match parent {
                Ok(timeline_event) => {
                    if let Some(info) = parent_media_info(timeline_event.raw().clone()) {
                        content = attach_media(
                            &room,
                            &info,
                            ctx.workspace_dir.as_deref(),
                            "",
                            content,
                            ctx.transcription.as_ref(),
                        )
                        .await;
                    }
                }
                Err(e) => {
                    ::zeroclaw_log::record!(DEBUG, ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note).with_attrs(::serde_json::json!({"error": format!("{}", e), "reply_target": reply_id})), "matrix: could not fetch in_reply_to parent")
                }
            }
        }
        let attachments: Vec<MediaAttachment> = Vec::new();

        let outbound_anchor = resolve_outbound_anchor(
            thread_id.as_ref(),
            &anchor_event_id,
            ctx.config.reply_in_thread,
        );
        // When the bot is the one starting the thread, mark its root seen
        // so the next inbound that lands inside it does not re-fetch and
        // re-inject a root preamble (the agent already saw the root in this
        // same turn).
        if thread_id.is_none() && ctx.config.reply_in_thread {
            ctx_mod::mark_seen(&ctx.threads_seen, anchor_event_id.clone()).await;
        }

        let interruption_scope =
            interruption_scope_from_anchor(outbound_anchor.as_deref(), &anchor_event_id);

        let msg = ChannelMessage {
            id: ev.event_id.to_string(),
            sender: sender.to_string(),
            reply_target: room.room_id().to_string(),
            content,
            channel: "matrix".to_string(),
            channel_alias: Some(ctx.alias.clone()),
            timestamp: SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs(),
            thread_ts: outbound_anchor.clone(),
            interruption_scope_id: interruption_scope,
            attachments,
            subject: None,
            voice_origin,
            ..Default::default()
        };

        if let Err(e) = ctx.tx.send(msg).await {
            ::zeroclaw_log::record!(
                ERROR,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(::serde_json::json!({"error": format!("{}", e)})),
                "matrix: failed to forward inbound message"
            );
        }
        Ok(())
    }

    #[cfg(test)]
    pub(super) async fn handle_message_for_test(
        ctx: HandlerCtx,
        ev: OriginalSyncRoomMessageEvent,
        room: Room,
        raw: RawEvent,
    ) -> anyhow::Result<()> {
        handle_message(ctx, ev, room, raw).await
    }

    async fn is_group_room(room: &Room) -> bool {
        !matches!(room.is_direct().await, Ok(true))
    }

    pub(super) fn extract_mentions_user_ids(raw: &RawEvent) -> Option<Vec<String>> {
        let v: JsonValue = serde_json::from_str(raw.get()).ok()?;
        let mentions = v.get("content")?.get("m.mentions")?;
        let arr = mentions.get("user_ids")?.as_array()?;
        Some(
            arr.iter()
                .filter_map(|x| x.as_str().map(|s| s.to_string()))
                .collect(),
        )
    }

    pub(super) fn resolve_outbound_anchor(
        thread_id: Option<&OwnedEventId>,
        event_id: &OwnedEventId,
        reply_in_thread: bool,
    ) -> Option<String> {
        thread_id.map(ToString::to_string).or_else(|| {
            if reply_in_thread {
                Some(event_id.to_string())
            } else {
                None
            }
        })
    }

    pub(super) fn interruption_scope_from_anchor(
        outbound_anchor: Option<&str>,
        event_id: &OwnedEventId,
    ) -> Option<String> {
        match outbound_anchor {
            Some(anchor) if anchor == event_id.as_str() => None,
            other => other.map(ToString::to_string),
        }
    }

    pub(super) fn extract_thread_id(raw: &RawEvent) -> Option<OwnedEventId> {
        thread_root_from_json(raw.get())
    }

    pub(super) fn thread_root_from_json(event_json: &str) -> Option<OwnedEventId> {
        related_event_id(event_json, "m.thread")
    }

    /// Validate the event an edit replaces and return its thread root.
    ///
    /// Matrix ignores a replacement whose target has another sender or event
    /// type, is a state event, is itself a replacement, or has been redacted,
    /// so such edits are rejected rather than given the target's conversation.
    pub(super) fn replacement_target_thread(
        original_json: &str,
        edit_sender: &str,
    ) -> Result<Option<OwnedEventId>, &'static str> {
        let v: JsonValue = serde_json::from_str(original_json).map_err(|_| "unparseable target")?;
        if v.get("type").and_then(JsonValue::as_str) != Some("m.room.message") {
            return Err("target is not m.room.message");
        }
        if v.get("sender").and_then(JsonValue::as_str) != Some(edit_sender) {
            return Err("target has another sender");
        }
        if v.get("state_key").is_some() {
            return Err("target is a state event");
        }
        if v.get("unsigned")
            .and_then(|u| u.get("redacted_because"))
            .is_some()
        {
            return Err("target is redacted");
        }
        let target_rel_type = v
            .get("content")
            .and_then(|c| c.get("m.relates_to"))
            .and_then(|r| r.get("rel_type"))
            .and_then(JsonValue::as_str);
        if target_rel_type == Some("m.replace") {
            return Err("target is itself an edit");
        }
        Ok(thread_root_from_json(original_json))
    }

    /// The event an `m.replace` edit replaces.
    pub(super) fn extract_replaced_event_id(raw: &RawEvent) -> Option<OwnedEventId> {
        related_event_id(raw.get(), "m.replace")
    }

    fn related_event_id(event_json: &str, wanted_rel_type: &str) -> Option<OwnedEventId> {
        let v: JsonValue = serde_json::from_str(event_json).ok()?;
        let relates = v.get("content")?.get("m.relates_to")?;
        let rel_type = relates.get("rel_type")?.as_str()?;
        if rel_type != wanted_rel_type {
            return None;
        }
        let target = relates.get("event_id")?.as_str()?;
        target.parse().ok()
    }

    pub(super) fn extract_in_reply_to(raw: &RawEvent) -> Option<OwnedEventId> {
        let v: JsonValue = serde_json::from_str(raw.get()).ok()?;
        let relates = v.get("content")?.get("m.relates_to")?;
        let in_reply_to = relates.get("m.in_reply_to")?;
        let event_id = in_reply_to.get("event_id")?.as_str()?;
        event_id.parse().ok()
    }

    pub(super) fn is_voice_message(raw: &RawEvent) -> bool {
        let v: JsonValue = match serde_json::from_str(raw.get()) {
            Ok(v) => v,
            Err(_) => return false,
        };
        v.get("content")
            .and_then(|c| c.get("org.matrix.msc3245.voice"))
            .is_some()
    }

    fn extract_root_summary(raw: Raw<AnySyncTimelineEvent>) -> Option<(String, String)> {
        let json: JsonValue = serde_json::from_str(raw.json().get()).ok()?;
        let sender = json.get("sender")?.as_str()?.to_string();
        let body = json
            .get("content")
            .and_then(|c| c.get("body"))
            .and_then(|b| b.as_str())
            .unwrap_or("")
            .to_string();
        Some((sender, body))
    }

    pub(super) enum MediaCategory {
        Image,
        Video,
        Audio,
        Voice,
        File,
    }

    /// Voice notes (MSC3245) are the only inbound media ZeroClaw transcribes.
    /// Whether transcription is enabled at all is owned by the channel's
    /// transcription resolver, which reads it from live config.
    pub(super) fn should_transcribe(kind: &MediaCategory) -> bool {
        matches!(kind, MediaCategory::Voice)
    }

    async fn attach_media(
        room: &Room,
        info: &MediaInfo,
        workspace_dir: Option<&std::path::PathBuf>,
        body_hint: &str,
        content: String,
        transcription: Option<&super::TranscriptionResolver>,
    ) -> String {
        let mut content = content;
        match save_media_to_workspace(room, info, workspace_dir).await {
            Ok(Some(path)) => {
                let marker = format_media_marker(info, &path);
                let placeholder = matches!(body_hint, "[image]" | "[file]" | "[audio]" | "[video]");
                content = if body_hint.is_empty() {
                    if content.is_empty() {
                        marker
                    } else {
                        format!("{content}\n\n{marker}")
                    }
                } else if placeholder || body_hint == info.file_name || content == body_hint {
                    marker
                } else {
                    format!("{content}\n\n{marker}")
                };

                if should_transcribe(&info.kind)
                    && let Some(resolver) = transcription
                {
                    let transcribe_name =
                        transcription_safe_filename(&info.file_name, info.mime.as_deref());
                    match transcribe_from_disk(resolver, &path, &transcribe_name).await {
                        Ok(Some(text)) if !text.trim().is_empty() => {
                            content = format!("[voice transcript]: {text}\n\n{content}");
                        }
                        Ok(_) => {}
                        Err(e) => ::zeroclaw_log::record!(
                            WARN,
                            ::zeroclaw_log::Event::new(
                                module_path!(),
                                ::zeroclaw_log::Action::Note
                            )
                            .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                            .with_attrs(::serde_json::json!({"error": format!("{}", e)})),
                            "matrix: voice transcription failed"
                        ),
                    }
                }
            }
            Ok(None) => {}
            Err(e) => ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                    .with_attrs(::serde_json::json!({"error": format!("{}", e)})),
                "matrix: media handling failed"
            ),
        }
        content
    }

    /// Walk a fetched timeline event's raw JSON looking for a media-typed
    /// `m.room.message` payload. Returns `None` if the event is not a
    /// recognized media message.
    pub(super) fn parent_media_info(
        raw: matrix_sdk::ruma::serde::Raw<matrix_sdk::ruma::events::AnySyncTimelineEvent>,
    ) -> Option<MediaInfo> {
        let json: JsonValue = serde_json::from_str(raw.json().get()).ok()?;
        let content = json.get("content")?;
        let msgtype = content.get("msgtype")?.as_str()?;
        let kind = match msgtype {
            "m.image" => MediaCategory::Image,
            "m.video" => MediaCategory::Video,
            "m.audio" if content.get("org.matrix.msc3245.voice").is_some() => MediaCategory::Voice,
            "m.audio" => MediaCategory::Audio,
            "m.file" => MediaCategory::File,
            _ => return None,
        };
        let body_str = content
            .get("body")
            .and_then(|b| b.as_str())
            .unwrap_or("attachment");
        let filename_field = content.get("filename").and_then(|f| f.as_str());
        let mime = content
            .get("info")
            .and_then(|i| i.get("mimetype"))
            .and_then(|m| m.as_str());
        let file_name = filename_field
            .filter(|f| !f.is_empty())
            .unwrap_or(body_str)
            .to_string();
        let mime = mime.map(String::from);
        let source = if let Some(file) = content.get("file") {
            // Encrypted media: rebuild MediaSource::Encrypted from JSON.
            let encrypted: matrix_sdk::ruma::events::room::EncryptedFile =
                serde_json::from_value(file.clone()).ok()?;
            matrix_sdk::ruma::events::room::MediaSource::Encrypted(Box::new(encrypted))
        } else {
            let url = content.get("url").and_then(|u| u.as_str())?;
            matrix_sdk::ruma::events::room::MediaSource::Plain(matrix_sdk::ruma::OwnedMxcUri::from(
                url,
            ))
        };
        Some(MediaInfo::new(source, file_name, mime, kind))
    }

    pub(super) struct MediaInfo {
        pub source: matrix_sdk::ruma::events::room::MediaSource,
        pub file_name: String,
        pub mime: Option<String>,
        pub kind: MediaCategory,
    }

    impl MediaInfo {
        pub fn new(
            source: matrix_sdk::ruma::events::room::MediaSource,
            file_name: String,
            mime: Option<String>,
            kind: MediaCategory,
        ) -> Self {
            Self {
                source,
                file_name,
                mime,
                kind,
            }
        }
    }

    /// Download an inbound media file, persist it to `{workspace}/matrix_files/`,
    /// and return the on-disk path. Returns `Ok(None)` when no `workspace_dir`
    /// is configured (caller logs and falls back to the placeholder body).
    async fn save_media_to_workspace(
        room: &Room,
        info: &MediaInfo,
        workspace: Option<&std::path::PathBuf>,
    ) -> anyhow::Result<Option<std::path::PathBuf>> {
        let Some(workspace) = workspace else {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_outcome(::zeroclaw_log::EventOutcome::Unknown),
                &format!(
                    "matrix: cannot persist {} — channels.matrix workspace_dir not configured. Set ZEROCLAW_DIR or run via the orchestrator.",
                    info.file_name
                )
            );
            return Ok(None);
        };
        let dir = workspace.join("matrix_files");
        std::fs::create_dir_all(&dir).map_err(|e| {
            ::zeroclaw_log::record!(
                ERROR,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(::serde_json::json!({
                        "path": dir.display().to_string(),
                        "phase": "media_dir_create",
                        "error": format!("{}", e),
                    })),
                "matrix: failed to create media dir"
            );
            anyhow::Error::msg(format!("create {}: {e}", dir.display()))
        })?;
        let request = matrix_sdk::media::MediaRequestParameters {
            source: info.source.clone(),
            format: matrix_sdk::media::MediaFormat::File,
        };
        let source_kind = match &info.source {
            matrix_sdk::ruma::events::room::MediaSource::Plain(_) => "plain",
            matrix_sdk::ruma::events::room::MediaSource::Encrypted(_) => "encrypted",
        };
        let bytes = room
            .client()
            .media()
            .get_media_content(&request, true)
            .await
            .map_err(|e| {
                ::zeroclaw_log::record!(
                    ERROR,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                        .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                        .with_attrs(::serde_json::json!({"error": format!("{}", e)})),
                    "get_media_content ()"
                );
                anyhow::Error::msg(format!("get_media_content ({source_kind}): {e}"))
            })?;

        let safe_name = sanitize_filename(&info.file_name, &info.kind, info.mime.as_deref());
        // Disambiguate by uuid prefix to avoid collisions across messages.
        let unique = format!("{}_{safe_name}", uuid::Uuid::new_v4().simple());
        let path = dir.join(unique);
        std::fs::write(&path, &bytes).map_err(|e| {
            ::zeroclaw_log::record!(
                ERROR,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(::serde_json::json!({
                        "path": path.display().to_string(),
                        "phase": "media_write",
                        "error": format!("{}", e),
                    })),
                "matrix: failed to write media file"
            );
            anyhow::Error::msg(format!("write {}: {e}", path.display()))
        })?;
        ::zeroclaw_log::record!(
            INFO,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note),
            &format!(
                "matrix: saved {} bytes ({}) to {}",
                bytes.len(),
                source_kind,
                path.display()
            )
        );
        Ok(Some(path))
    }

    fn sanitize_filename(raw: &str, kind: &MediaCategory, mime: Option<&str>) -> String {
        let trimmed = raw.trim();
        let candidate = if trimmed.is_empty() || trimmed.starts_with('[') {
            // Placeholder body or empty — synthesise a sensible name.
            let ext = default_extension(kind, mime);
            format!("matrix_media.{ext}")
        } else {
            trimmed.to_string()
        };
        candidate
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                    c
                } else {
                    '_'
                }
            })
            .collect()
    }

    fn default_extension(kind: &MediaCategory, mime: Option<&str>) -> &'static str {
        if let Some(m) = mime {
            // Audio MIMEs resolve through the canonical transcription-side
            // mapping; non-audio types are display/on-disk naming only.
            if let Some(ext) = zeroclaw_providers::transcription::extension_for_audio_mime(m) {
                return ext;
            }
            match m.split(';').next().unwrap_or(m).trim() {
                "image/png" => return "png",
                "image/jpeg" | "image/jpg" => return "jpg",
                "image/gif" => return "gif",
                "image/webp" => return "webp",
                "video/mp4" => return "mp4",
                "application/pdf" => return "pdf",
                _ => {}
            }
        }
        match kind {
            MediaCategory::Image => "jpg",
            MediaCategory::Video => "mp4",
            MediaCategory::Audio | MediaCategory::Voice => "ogg",
            MediaCategory::File => "bin",
        }
    }

    /// Internal name for `transcribe()` only — never stored or shown.
    /// Preserves a name whose extension the resolver accepts; substitutes a
    /// MIME-derived stand-in only when the MIME maps to an accepted format;
    /// otherwise passes the unsupported name through so the resolver rejects
    /// it locally before any request is sent.
    pub(super) fn transcription_safe_filename(file_name: &str, mime: Option<&str>) -> String {
        let ext_accepted = file_name.rsplit_once('.').is_some_and(|(_, ext)| {
            zeroclaw_providers::transcription::mime_for_audio(ext).is_some()
        });
        if ext_accepted {
            return file_name.to_string();
        }
        match mime.and_then(zeroclaw_providers::transcription::extension_for_audio_mime) {
            Some(ext) => format!("attachment.{ext}"),
            None => file_name.to_string(),
        }
    }

    fn format_media_marker(info: &MediaInfo, path: &std::path::Path) -> String {
        match info.kind {
            MediaCategory::Image => format!("[IMAGE:{}]", path.display()),
            _ => {
                let display_name = if info.file_name.trim().is_empty() {
                    path.file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or("attachment")
                        .to_string()
                } else {
                    info.file_name.clone()
                };
                format!("[Document: {display_name}] {}", path.display())
            }
        }
    }

    /// Resolves the manager from live config before touching the filesystem.
    /// `Ok(None)` means transcription is currently disabled.
    async fn transcribe_from_disk(
        resolver: &super::TranscriptionResolver,
        path: &std::path::Path,
        file_name: &str,
    ) -> anyhow::Result<Option<String>> {
        let Some(manager) = resolver() else {
            return Ok(None);
        };
        let manager = manager?;
        let bytes = std::fs::read(path).map_err(|e| {
            ::zeroclaw_log::record!(
                ERROR,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(::serde_json::json!({
                        "path": path.display().to_string(),
                        "phase": "transcription_read",
                        "error": format!("{}", e),
                    })),
                "matrix: failed to read media file for transcription"
            );
            anyhow::Error::msg(format!("read {}: {e}", path.display()))
        })?;
        manager.transcribe(&bytes, file_name).await.map(Some)
    }

    #[cfg(test)]
    mod owner_notice_delivery_tests {
        use super::*;
        use matrix_sdk::ruma::{event_id, events::room::member::MembershipState};
        use matrix_sdk::test_utils::mocks::MatrixMockServer;
        use matrix_sdk_test::{JoinedRoomBuilder, TestRoom, User, event_factory::EventFactory};
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, ResponseTemplate};

        #[tokio::test]
        async fn cold_cache_reuses_joined_or_private_pending_owner_dm() {
            let owner = User::Carol;
            let user_id: &UserId = owner.into();
            let room_id: &RoomId = TestRoom::Default.into();
            for (membership, other_member, reuse) in [
                (MembershipState::Join, None, true),
                (MembershipState::Invite, None, true),
                (MembershipState::Leave, None, false),
                (MembershipState::Invite, Some(MembershipState::Join), false),
                (
                    MembershipState::Invite,
                    Some(MembershipState::Invite),
                    false,
                ),
            ] {
                let matrix = MatrixMockServer::new().await;
                let client = matrix.client_builder().build().await;
                let event = EventFactory::new().room(room_id).sender(User::Default);
                let mut room = JoinedRoomBuilder::new(room_id)
                    .add_state_event(event.member(User::Default))
                    .add_state_event(event.member(owner).membership(membership.clone()));
                let mut members = vec![
                    event.member(User::Default).into_raw(),
                    event.member(owner).membership(membership).into_raw(),
                ];
                if let Some(state) = other_member {
                    room = room.add_state_event(event.member(User::Bob).membership(state.clone()));
                    members.push(event.member(User::Bob).membership(state).into_raw());
                }
                matrix
                    .mock_sync()
                    .ok_and_run(&client, |builder| {
                        builder.add_joined_room(room).add_global_account_data(
                            event.direct().add_user(owner, TestRoom::Default),
                        );
                    })
                    .await;
                assert_eq!(client.get_dm_room(user_id).unwrap().room_id(), room_id);
                matrix.mock_get_members().ok(members).mount().await;
                matrix.mock_room_state_encryption().plain().mount().await;
                matrix
                    .mock_room_send()
                    .for_room(room_id)
                    .ok(event_id!("$owner-notice"))
                    .expect(if reuse { 1 } else { 0 })
                    .mount()
                    .await;
                Mock::given(method("POST"))
                    .and(path("/_matrix/client/v3/createRoom"))
                    .respond_with(ResponseTemplate::new(403).set_body_json(serde_json::json!({
                        "errcode": "M_FORBIDDEN", "error": "test prevents actual room creation"
                    })))
                    .expect(if reuse { 0 } else { 1 })
                    .mount(matrix.server())
                    .await;

                let cache = Arc::new(TokioMutex::new(None));
                deliver_owner_notice(
                    client,
                    Arc::clone(&cache),
                    user_id.to_string(),
                    "owner notice".to_owned(),
                    "matrix.test".to_owned(),
                )
                .await;
                assert_eq!(
                    cache.lock().await.as_ref().map(|(_, id)| id.as_str()),
                    reuse.then(|| room_id.as_str())
                );
            }
        }
    }
}

/// Registers every configured provider — legacy `[transcription]` and typed
/// `[providers.transcription.<type>.<alias>]` alike — and binds
/// `agent_provider`.
///
/// When the owning agent states no preference, a lone registered provider is
/// bound so single-provider deployments keep working without an explicit
/// `transcription_provider`.
pub(crate) fn build_transcription_manager(
    config: &zeroclaw_config::schema::Config,
    agent_provider: &str,
) -> anyhow::Result<zeroclaw_providers::transcription::TranscriptionManager> {
    zeroclaw_providers::transcription::build_channel_transcription_manager(config, agent_provider)
}

/// Resolves transcription state from live config at message time. `None` means
/// transcription is currently disabled; the inner `Result` carries provider
/// registration failures.
///
/// Held as a closure rather than a config snapshot so reloadable provider
/// policy is never copied into this long-lived channel handle
/// (see AGENTS.md "Single Source Of Truth").
/// Resolves the TTS manager from live config at send time. `None` means TTS is
/// disabled or the owning agent has no `tts_provider`; the inner `Result`
/// carries provider registration failures.
///
/// A closure rather than a snapshot, so reloadable provider policy is never
/// copied into this long-lived channel handle
/// (see AGENTS.md "Single Source Of Truth").
pub(crate) type TtsResolver =
    Arc<dyn Fn() -> Option<anyhow::Result<zeroclaw_providers::tts::TtsManager>> + Send + Sync>;

pub(crate) type TranscriptionResolver = Arc<
    dyn Fn() -> Option<anyhow::Result<zeroclaw_providers::transcription::TranscriptionManager>>
        + Send
        + Sync,
>;

/// Resolver over a legacy `[transcription]` section alone. Typed
/// `[providers.transcription.<type>.<alias>]` entries are unreachable this way,
/// so production always goes through the channel runtime's live-config
/// resolver; this exists to drive the inbound tests from a bare section.
#[cfg(test)]
pub(crate) fn legacy_transcription_resolver(
    transcription: zeroclaw_config::schema::TranscriptionConfig,
) -> TranscriptionResolver {
    let config = Arc::new(zeroclaw_config::schema::Config {
        transcription,
        ..Default::default()
    });
    Arc::new(move || {
        if !config.transcription.enabled {
            return None;
        }
        Some(build_transcription_manager(&config, ""))
    })
}

// ─── outbound ──────────────────────────────────────────────────────────────
mod outbound {
    use std::{collections::HashMap, sync::Arc};

    use anyhow::{Context as _, Result, bail};
    use futures_util::StreamExt;
    use matrix_sdk::{
        Client, Room, RoomState,
        attachment::{
            AttachmentConfig, AttachmentInfo, BaseAudioInfo, BaseFileInfo, BaseImageInfo,
            BaseVideoInfo,
        },
        room::{
            edit::EditedContent,
            reply::{EnforceThread, Reply},
        },
        ruma::{
            OwnedEventId, OwnedRoomId, UInt,
            events::{
                reaction::ReactionEventContent,
                relation::Annotation,
                room::message::{
                    AddMentions, MessageType, ReplacementMetadata, ReplyWithinThread,
                    RoomMessageEventContent, RoomMessageEventContentWithoutRelation,
                    TextMessageEventContent,
                },
            },
        },
    };
    use std::path::{Path, PathBuf};
    use std::sync::OnceLock;
    use std::time::Duration;
    use tokio::sync::{Mutex as TokioMutex, RwLock as TokioRwLock};

    use super::{client, context as ctx_mod, markers};
    use zeroclaw_api::{channel::SendMessage, media::MediaAttachment};

    pub(super) type ReactionKey = (OwnedRoomId, OwnedEventId, String);

    pub(super) struct Outbox<'a> {
        pub client: &'a Client,
        pub alias_cache: &'a Arc<TokioRwLock<HashMap<String, OwnedRoomId>>>,
        pub threads_seen: &'a Arc<TokioRwLock<std::collections::HashSet<OwnedEventId>>>,
        pub reaction_log: &'a Arc<TokioMutex<HashMap<ReactionKey, OwnedEventId>>>,
        pub reply_in_thread: bool,
        pub workspace_dir: Option<&'a Path>,
        /// Resolved from the canonical Matrix channel config for this send.
        /// Only single-message mode needs a final-response body budget.
        pub message_max_bytes: Option<usize>,
    }

    /// What `outbound::send` should do once all attachment uploads are done
    /// and the marker-stripped text is in hand. Extracted as a small enum so
    /// the empty-text-with-attachments contract can be unit-tested without
    /// the SDK in the loop.
    #[derive(Debug, PartialEq, Eq)]
    pub(super) enum SendOutcome {
        /// Text is non-empty (with or without prior attachments). Caller
        /// proceeds to send the text message and returns its event_id.
        SendText,
        /// Text is empty but at least one attachment uploaded successfully.
        /// Caller skips the text send and returns the carried event_id.
        ReturnAttachment,
        /// Text is empty AND no attachment landed. Caller surfaces an error
        /// to the runtime so it can decide what to do.
        EmptyError,
    }

    fn prefix_utf8_bytes(text: &str, max_bytes: usize) -> &str {
        if text.len() <= max_bytes {
            return text;
        }
        let end = text.floor_char_boundary(max_bytes);
        text.get(..end).unwrap_or_default()
    }

    fn next_prefix_after_oversize(text: &str, actual: usize, max: usize) -> &str {
        let first_scalar_len = text.chars().next().map_or(0, char::len_utf8);
        let proportional = text.len().saturating_mul(max) / actual.max(1);
        let target = proportional.clamp(first_scalar_len, text.len().saturating_sub(1));
        prefix_utf8_bytes(text, target)
    }

    fn bounded_rendered_body<F>(text: &str, message_max_bytes: Option<usize>, render: F) -> String
    where
        F: Fn(&str) -> usize,
    {
        let Some(max_bytes) = message_max_bytes else {
            return text.to_string();
        };
        let mut candidate = text;
        loop {
            let actual = render(candidate);
            if actual <= max_bytes {
                return candidate.to_string();
            }
            let next = next_prefix_after_oversize(candidate, actual, max_bytes);
            // `MATRIX_MIN_MESSAGE_MAX_BYTES` guarantees a one-scalar Matrix
            // event fits. This guard also prevents an accidental infinite loop
            // if a future renderer violates that contract.
            if next.len() == candidate.len() {
                return candidate.to_string();
            }
            candidate = next;
        }
    }

    /// Apply an explicitly selected Matrix response budget after markers and
    /// attachments have been processed. The limit is checked against the
    /// serialized Markdown event, not merely the Markdown source; a large
    /// `formatted_body` must not escape the configured budget.
    pub(super) fn bounded_body(text: &str, message_max_bytes: Option<usize>) -> String {
        bounded_rendered_body(text, message_max_bytes, |candidate| {
            serde_json::to_vec(&RoomMessageEventContent::text_markdown(candidate))
                .map_or(usize::MAX, |serialized| serialized.len())
        })
    }

    /// Apply the same serialized-content budget to Matrix edits. Replacement
    /// events duplicate the rendered new content and add `m.relates_to`, so
    /// their ceiling is checked independently from a plain send.
    #[cfg(test)]
    pub(super) fn bounded_edit_body(
        text: &str,
        event_id: &OwnedEventId,
        message_max_bytes: Option<usize>,
    ) -> String {
        bounded_rendered_body(text, message_max_bytes, |candidate| {
            serialized_edit_content_len(candidate, event_id).unwrap_or(usize::MAX)
        })
    }

    pub(super) fn serialized_edit_content_len(
        text: &str,
        event_id: &OwnedEventId,
    ) -> Option<usize> {
        let new_content = RoomMessageEventContentWithoutRelation::new(MessageType::Text(
            TextMessageEventContent::markdown(text),
        ));
        serde_json::to_vec(
            &new_content.make_replacement(ReplacementMetadata::new(event_id.clone(), None)),
        )
        .ok()
        .map(|serialized| serialized.len())
    }

    /// Decide what `outbound::send` should do given the post-marker-strip
    /// text and whether at least one attachment landed. Pure function.
    pub(super) fn decide_send_outcome(
        text_is_empty_after_strip: bool,
        any_attachment_landed: bool,
    ) -> SendOutcome {
        match (text_is_empty_after_strip, any_attachment_landed) {
            (false, _) => SendOutcome::SendText,
            (true, true) => SendOutcome::ReturnAttachment,
            (true, false) => SendOutcome::EmptyError,
        }
    }

    /// Why a marker upload didn't reach the room. Drives both the textual
    /// "(note: I couldn't deliver…)" line and the emoji reactions on the
    /// agent's outgoing message so a chatter sees a hard refusal at a glance.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(super) enum MarkerFailure {
        /// Trust-boundary refusal: `validate_marker_target` rejected the
        /// target (path escapes workspace, disallowed scheme, etc.). The bot
        /// deliberately did not attempt the fetch.
        Refused,
        /// Post-validation failure: fetch error, file not found, upload
        /// rejected by the server, oversize body, timeout. The bot tried and
        /// couldn't complete the delivery.
        Failed,
    }

    pub(super) struct AttachmentDelivery {
        pub text: String,
        pub last_attachment_id: Option<OwnedEventId>,
        pub failed_markers: Vec<(String, MarkerFailure)>,
    }

    impl AttachmentDelivery {
        pub(super) fn failure_kinds(&self) -> Vec<MarkerFailure> {
            self.failed_markers.iter().map(|(_, kind)| *kind).collect()
        }
    }

    /// Pick the emoji reactions to apply to the agent's outgoing text/event
    /// based on which kinds of marker failures occurred. 🚫 means the bot
    /// refused for safety; ⚠️ means it tried and didn't make it. Both can
    /// fire on the same message when a batch mixes refusals and failures.
    pub(super) fn decide_reactions(failures: &[MarkerFailure]) -> Vec<&'static str> {
        let mut out = Vec::new();
        if failures.iter().any(|f| matches!(f, MarkerFailure::Refused)) {
            out.push("🚫");
        }
        if failures.iter().any(|f| matches!(f, MarkerFailure::Failed)) {
            out.push("⚠️");
        }
        out
    }

    /// 8 MiB cap on the body of an HTTP marker fetch. Matches WebFetchTool's
    /// streaming-cap pattern in `crates/zeroclaw-tools/src/web_fetch.rs`.
    const MAX_MARKER_BYTES: usize = 8 * 1024 * 1024;
    /// 30-second connect+request timeout for HTTP marker fetches. Bounds the
    /// agent-driven fetch path so a hung target cannot stall the channel.
    const MARKER_HTTP_TIMEOUT: Duration = Duration::from_secs(30);

    /// Resolved marker fetch target after sandboxing. `Local` paths are
    /// canonicalised and proven to live within the configured `workspace_dir`.
    /// `Http` URLs have an explicit `http`/`https` scheme.
    #[derive(Debug)]
    pub(super) enum MarkerTarget {
        Local(PathBuf),
        Http(reqwest::Url),
    }

    #[derive(Debug)]
    pub(super) enum ValidateError {
        /// Trust-boundary refusal: disallowed scheme, no workspace
        /// configured, or a path failing workspace containment checks.
        Refused(anyhow::Error),
        /// The path didn't resolve to anything on disk (ENOENT or similar
        /// during canonicalize). Treated as a delivery failure, not a
        /// safety event.
        NotFound(anyhow::Error),
    }

    impl std::fmt::Display for ValidateError {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            match self {
                ValidateError::Refused(e) | ValidateError::NotFound(e) => write!(f, "{e}"),
            }
        }
    }

    impl ValidateError {
        pub(super) fn as_marker_failure(&self) -> MarkerFailure {
            match self {
                ValidateError::Refused(_) => MarkerFailure::Refused,
                ValidateError::NotFound(_) => MarkerFailure::Failed,
            }
        }
    }

    pub(super) fn validate_marker_target(
        target: &str,
        workspace_dir: Option<&Path>,
    ) -> std::result::Result<MarkerTarget, ValidateError> {
        if target.starts_with("http://") || target.starts_with("https://") {
            let url = reqwest::Url::parse(target)
                .with_context(|| format!("parse marker URL {target}"))
                .map_err(ValidateError::Refused)?;
            let host_str = url.host_str().unwrap_or("");
            if zeroclaw_tools::helpers::domain_guard::is_private_or_local_host(host_str) {
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                        .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                        .with_attrs(::serde_json::json!({
                            "target": target,
                            "host": host_str,
                            "reason": "ssrf_private_host",
                        })),
                    "matrix: marker target points to a private/local host"
                );
                return Err(ValidateError::Refused(anyhow::Error::msg(format!(
                    "matrix: marker target {target} resolves to a private or local host ({host_str}); refusing for SSRF safety. \
                     Use a public URL or attach the file from workspace_dir directly."
                ))));
            }
            return Ok(MarkerTarget::Http(url));
        }
        if target.contains("://") {
            let scheme = target.split("://").next().unwrap_or("?");
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(::serde_json::json!({
                        "scheme": scheme,
                        "target": target,
                    })),
                "matrix: marker target uses disallowed scheme"
            );
            return Err(ValidateError::Refused(anyhow::Error::msg(format!(
                "matrix: marker target uses disallowed scheme {scheme:?}; only http/https and workspace-relative paths are accepted"
            ))));
        }
        if target.starts_with("data:") || target.starts_with("file:") {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(::serde_json::json!({
                        "target": target,
                    })),
                "matrix: marker target uses disallowed data: or file: scheme"
            );
            return Err(ValidateError::Refused(anyhow::Error::msg(
                "matrix: marker target uses disallowed scheme; only http/https and workspace-relative paths are accepted",
            )));
        }

        let workspace = workspace_dir.ok_or_else(|| {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(::serde_json::json!({
                        "target": target,
                        "reason": "no_workspace_dir",
                    })),
                "matrix: marker target is local path but channel has no workspace_dir"
            );
            ValidateError::Refused(anyhow::Error::msg(format!(
                "matrix: marker target {target} is a local path but the channel was started without a workspace_dir, refusing for safety"
            )))
        })?;
        let workspace_canon = std::fs::canonicalize(workspace)
            .with_context(|| format!("canonicalize workspace {}", workspace.display()))
            .map_err(ValidateError::Refused)?;

        let (candidate, _) = crate::util::check_workspace_attachment_path(
            Path::new(target),
            workspace,
            &workspace_canon,
        )
        .ok_or_else(|| {
            ValidateError::Refused(anyhow::Error::msg(format!(
                "matrix: marker target {target} is outside workspace_dir {}; refusing",
                workspace_canon.display()
            )))
        })?;
        let target_canon = match std::fs::canonicalize(&candidate) {
            Ok(p) => p,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                        .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                        .with_attrs(::serde_json::json!({
                            "target": target,
                            "reason": "not_found",
                        })),
                    "matrix: marker target not found on disk"
                );
                return Err(ValidateError::NotFound(anyhow::Error::msg(format!(
                    "matrix: marker target {target} not found on disk"
                ))));
            }
            Err(e) => {
                return Err(ValidateError::Refused(
                    anyhow::Error::from(e).context(format!("canonicalize marker target {target}")),
                ));
            }
        };

        if !target_canon.starts_with(&workspace_canon) {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(::serde_json::json!({
                        "target": target,
                        "target_canon": target_canon.display().to_string(),
                        "workspace_canon": workspace_canon.display().to_string(),
                        "reason": "outside_workspace",
                    })),
                "matrix: marker target escapes workspace_dir"
            );
            return Err(ValidateError::Refused(anyhow::Error::msg(format!(
                "matrix: marker target {target} resolves to {} which is outside workspace_dir {}; refusing",
                target_canon.display(),
                workspace_canon.display(),
            ))));
        }
        Ok(MarkerTarget::Local(target_canon))
    }

    /// Maximum number of redirects to follow on a marker HTTP fetch. The
    /// `Policy::custom` closure below rejects any redirect target whose host
    /// is private/local, so the cap mainly bounds the worst-case public-→-public
    /// chain an attacker can construct.
    const MAX_MARKER_REDIRECTS: usize = 10;

    fn marker_http_client() -> &'static reqwest::Client {
        static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
        CLIENT.get_or_init(|| {
            let redirect_policy = reqwest::redirect::Policy::custom(|attempt| {
                if attempt.previous().len() >= MAX_MARKER_REDIRECTS {
                    return attempt.error(std::io::Error::other(format!(
                        "Too many marker redirects (max {MAX_MARKER_REDIRECTS})"
                    )));
                }
                // `attempt.url()` borrows the attempt, so we copy out the
                // bits we need into owned Strings before `attempt.error(...)`,
                // which moves the attempt, can run.
                let target_str = attempt.url().as_str().to_string();
                let host = attempt.url().host_str().unwrap_or("").to_string();
                if zeroclaw_tools::helpers::domain_guard::is_private_or_local_host(&host) {
                    ::zeroclaw_log::record!(
                        WARN,
                        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                            .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                            .with_attrs(::serde_json::json!({
                                "target": target_str,
                                "host": host,
                                "reason": "ssrf_redirect_to_private_host",
                            })),
                        "matrix: marker redirect targets a private/local host"
                    );
                    return attempt.error(std::io::Error::new(
                        std::io::ErrorKind::PermissionDenied,
                        format!(
                            "Blocked marker redirect to private or local host ({host}); \
                             refusing for SSRF safety. Use a public URL or attach the file \
                             from workspace_dir directly."
                        ),
                    ));
                }
                attempt.follow()
            });
            zeroclaw_config::schema::apply_runtime_proxy_to_builder(
                reqwest::Client::builder()
                    .timeout(MARKER_HTTP_TIMEOUT)
                    .redirect(redirect_policy)
                    .user_agent("zeroclaw-matrix/1.0"),
                "channel.matrix",
            )
            .build()
            .expect("default reqwest client config never fails to build")
        })
    }

    pub(super) async fn fetch_http(url: reqwest::Url) -> Result<Vec<u8>> {
        let client = marker_http_client();
        let resp = client
            .get(url.clone())
            .send()
            .await
            .with_context(|| format!("fetch marker URL {url}"))?;
        let status = resp.status();
        if !status.is_success() {
            bail!("matrix: marker URL {url} returned HTTP status {status}");
        }
        let mut stream = resp.bytes_stream();
        let mut buf = Vec::new();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.with_context(|| format!("stream chunk from {url}"))?;
            if buf.len().saturating_add(chunk.len()) > MAX_MARKER_BYTES {
                bail!("matrix: marker URL {url} exceeded {MAX_MARKER_BYTES}-byte cap; refusing");
            }
            buf.extend_from_slice(&chunk);
        }
        Ok(buf)
    }

    pub(super) fn thread_anchor_from_message(
        outbox: &Outbox<'_>,
        message: &SendMessage,
    ) -> Option<OwnedEventId> {
        if outbox.reply_in_thread {
            message
                .thread_ts
                .as_deref()
                .filter(|s| !s.is_empty())
                .and_then(|s| s.parse().ok())
        } else {
            None
        }
    }

    pub(super) async fn deliver_attachments(
        outbox: &Outbox<'_>,
        room: &Room,
        mut text: String,
        markers: &[markers::Marker],
        attachments: &[MediaAttachment],
        thread_anchor: Option<&OwnedEventId>,
    ) -> Result<AttachmentDelivery> {
        let mut last_attachment_id: Option<OwnedEventId> = None;
        for att in attachments {
            let id = upload_attachment(room, att, AttachmentKind::Auto, thread_anchor).await?;
            last_attachment_id = Some(id);
        }

        // Track each failed marker with the reason: Refused (trust-boundary
        // rejection by validate_marker_target) vs Failed (everything else —
        // fetch error, upload rejection). Drives both the textual note and
        // the emoji reactions fired below.
        let mut failed_markers: Vec<(String, MarkerFailure)> = Vec::new();
        for marker in markers {
            let kind = match marker.kind {
                markers::MarkerKind::Image => AttachmentKind::Image,
                markers::MarkerKind::Audio => AttachmentKind::Audio,
                markers::MarkerKind::Video => AttachmentKind::Video,
                markers::MarkerKind::File => AttachmentKind::File,
                markers::MarkerKind::Voice => AttachmentKind::Voice,
            };
            let resolved = match validate_marker_target(&marker.target, outbox.workspace_dir) {
                Ok(t) => t,
                Err(e) => {
                    let kind = e.as_marker_failure();
                    let label = match kind {
                        MarkerFailure::Refused => "trust boundary",
                        MarkerFailure::Failed => "not found",
                    };
                    ::zeroclaw_log::record!(
                        WARN,
                        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                            .with_outcome(::zeroclaw_log::EventOutcome::Unknown),
                        &format!(
                            "matrix: skipping outbound marker for {} ({label}): {e}",
                            marker.target
                        )
                    );
                    failed_markers.push((marker.target.clone(), kind));
                    continue;
                }
            };
            let bytes = match resolved {
                MarkerTarget::Local(path) => match tokio::fs::read(&path).await {
                    Ok(b) => b,
                    Err(e) => {
                        ::zeroclaw_log::record!(
                            WARN,
                            ::zeroclaw_log::Event::new(
                                module_path!(),
                                ::zeroclaw_log::Action::Note
                            )
                            .with_outcome(::zeroclaw_log::EventOutcome::Unknown),
                            &format!(
                                "matrix: skipping outbound marker for {} (read failed): {e}",
                                marker.target
                            )
                        );
                        failed_markers.push((marker.target.clone(), MarkerFailure::Failed));
                        continue;
                    }
                },
                MarkerTarget::Http(url) => match fetch_http(url).await {
                    Ok(b) => b,
                    Err(e) => {
                        ::zeroclaw_log::record!(
                            WARN,
                            ::zeroclaw_log::Event::new(
                                module_path!(),
                                ::zeroclaw_log::Action::Note
                            )
                            .with_outcome(::zeroclaw_log::EventOutcome::Unknown),
                            &format!(
                                "matrix: skipping outbound marker for {} (http failed): {e}",
                                marker.target
                            )
                        );
                        failed_markers.push((marker.target.clone(), MarkerFailure::Failed));
                        continue;
                    }
                },
            };
            let file_name = derive_file_name(&marker.target);
            let mime = mime_for(&file_name, &kind);
            let att = MediaAttachment {
                file_name,
                data: bytes,
                mime_type: Some(mime),
                marker: None,
            };
            match upload_attachment(room, &att, kind, thread_anchor).await {
                Ok(id) => last_attachment_id = Some(id),
                Err(e) => {
                    ::zeroclaw_log::record!(
                        WARN,
                        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                            .with_outcome(::zeroclaw_log::EventOutcome::Unknown),
                        &format!(
                            "matrix: skipping outbound marker for {} (upload failed): {e}",
                            marker.target
                        )
                    );
                    failed_markers.push((marker.target.clone(), MarkerFailure::Failed));
                }
            }
        }

        if !failed_markers.is_empty() {
            let targets: Vec<&str> = failed_markers.iter().map(|(t, _)| t.as_str()).collect();
            let note = if targets.len() == 1 {
                format!("(note: I couldn't deliver the file at {}.)", targets[0])
            } else {
                let joined = targets.join(", ");
                format!("(note: I couldn't deliver these files: {joined}.)")
            };
            text = if text.trim().is_empty() {
                note
            } else {
                format!("{text}\n\n{note}")
            };
        }

        Ok(AttachmentDelivery {
            text,
            last_attachment_id,
            failed_markers,
        })
    }

    /// The text to send for `message` and the markers to deliver from it.
    /// With inline attachments off, the content is sent as written and no
    /// marker is taken from it.
    pub(super) fn outbound_text_and_markers(
        message: &SendMessage,
    ) -> (String, Vec<markers::Marker>) {
        if message.inline_attachments {
            markers::parse(&message.content)
        } else {
            (message.content.clone(), Vec::new())
        }
    }

    pub(super) async fn send(outbox: &Outbox<'_>, message: &SendMessage) -> Result<OwnedEventId> {
        let room =
            resolve_joined_room(outbox.client, outbox.alias_cache, &message.recipient).await?;

        let (text, ms) = outbound_text_and_markers(message);

        // Build the thread anchor used by both attachment uploads and the
        // text reply, so attachments live in the same thread instead of
        // landing in the main timeline.
        let thread_anchor = thread_anchor_from_message(outbox, message);

        let delivery = deliver_attachments(
            outbox,
            &room,
            text,
            &ms,
            &message.attachments,
            thread_anchor.as_ref(),
        )
        .await?;

        // Decide whether to send the text, return the last attachment's
        // event_id, or surface an error. Marker-only messages used to error
        // here even though their attachment had landed; the runtime would
        // see Err and could retry, producing duplicate uploads.
        match decide_send_outcome(
            delivery.text.trim().is_empty(),
            delivery.last_attachment_id.is_some(),
        ) {
            SendOutcome::SendText => {}
            SendOutcome::ReturnAttachment => {
                // Safe by construction: ReturnAttachment is only returned
                // when last_attachment_id is Some.
                let kinds = delivery.failure_kinds();
                let attachment_id = delivery
                    .last_attachment_id
                    .expect("decide_send_outcome guarantees Some when ReturnAttachment");
                emit_failure_reactions(&room, &attachment_id, &kinds).await;
                return Ok(attachment_id);
            }
            SendOutcome::EmptyError => {
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                        .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                        .with_attrs(::serde_json::json!({"phase": "send"})),
                    "matrix: empty message body and no successful attachment"
                );
                return Err(anyhow::Error::msg(
                    "matrix: empty message body and no successful attachment",
                ));
            }
        }

        let event_id = if let (true, Some(anchor)) = (
            outbox.reply_in_thread,
            message.thread_ts.as_deref().filter(|s| !s.is_empty()),
        ) {
            send_threaded_reply(
                &room,
                &delivery.text,
                outbox.message_max_bytes,
                anchor,
                outbox.threads_seen,
            )
            .await?
        } else {
            let text = bounded_body(&delivery.text, outbox.message_max_bytes);
            let content = RoomMessageEventContent::text_markdown(&text);
            room.send(content).await?.response.event_id
        };

        let kinds = delivery.failure_kinds();
        emit_failure_reactions(&room, &event_id, &kinds).await;

        Ok(event_id)
    }

    /// Fires `failed` at the first reaction that cannot be placed, so the
    /// caller can react without waiting for the remaining sends.
    pub(super) async fn seed_approval_reactions(
        room: &Room,
        event_id: &OwnedEventId,
        failed: tokio::sync::oneshot::Sender<()>,
    ) {
        let mut failed = Some(failed);
        for emoji in [
            super::approval::APPROVAL_EMOJI_APPROVE,
            super::approval::APPROVAL_EMOJI_ALWAYS,
            super::approval::APPROVAL_EMOJI_DENY,
        ] {
            let content =
                ReactionEventContent::new(Annotation::new(event_id.clone(), emoji.to_string()));
            if let Err(e) = room.send(content).await {
                if let Some(failed) = failed.take() {
                    let _ = failed.send(());
                }
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                        .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                        .with_attrs(::serde_json::json!({
                            "error": super::approval::bounded_log_value(&e.to_string()),
                            "emoji": emoji,
                            "room_id": super::approval::bounded_log_value(room.room_id().as_str()),
                            "event_id": super::approval::bounded_log_value(event_id.as_str())
                        })),
                    "matrix: failed to seed approval reaction"
                );
            }
        }
    }

    /// Best-effort: apply 🚫 / ⚠️ reactions to the bot's just-sent message
    /// based on which kinds of marker failures occurred. Reaction send
    /// failures are logged but never propagated — the primary message
    /// already landed.
    pub(super) async fn emit_failure_reactions(
        room: &Room,
        event_id: &OwnedEventId,
        failures: &[MarkerFailure],
    ) {
        for emoji in decide_reactions(failures) {
            let content =
                ReactionEventContent::new(Annotation::new(event_id.clone(), emoji.to_string()));
            if let Err(e) = room.send(content).await {
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                        .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                        .with_attrs(
                            ::serde_json::json!({"error": format!("{}", e), "emoji": emoji})
                        ),
                    "matrix: failed to send reaction on outgoing message"
                );
            }
        }
    }

    async fn send_threaded_reply(
        room: &Room,
        text: &str,
        message_max_bytes: Option<usize>,
        anchor_id: &str,
        threads_seen: &Arc<TokioRwLock<std::collections::HashSet<OwnedEventId>>>,
    ) -> Result<OwnedEventId> {
        let anchor: OwnedEventId = anchor_id
            .parse()
            .with_context(|| format!("parse thread anchor {anchor_id}"))?;
        let mut candidate = bounded_body(text, message_max_bytes);
        let reply_event = loop {
            let without_relation = RoomMessageEventContentWithoutRelation::new(MessageType::Text(
                TextMessageEventContent::markdown(candidate.as_str()),
            ));
            let event = room
                .make_reply_event(
                    without_relation,
                    Reply {
                        event_id: anchor.clone(),
                        enforce_thread: EnforceThread::Threaded(ReplyWithinThread::No),
                        add_mentions: AddMentions::No,
                    },
                )
                .await
                .map_err(|e| {
                    ::zeroclaw_log::record!(
                        ERROR,
                        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                            .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                            .with_attrs(::serde_json::json!({"error": format!("{}", e)})),
                        "make_reply_event failed"
                    );
                    anyhow::Error::msg(format!("make_reply_event failed: {e}"))
                })?;
            let Some(max_bytes) = message_max_bytes else {
                break event;
            };
            let actual =
                serde_json::to_vec(&event).map_or(usize::MAX, |serialized| serialized.len());
            if actual <= max_bytes {
                break event;
            }
            let next = next_prefix_after_oversize(&candidate, actual, max_bytes);
            if next.len() == candidate.len() {
                anyhow::bail!(
                    "matrix: configured message_max_bytes cannot contain a threaded reply event"
                );
            }
            candidate = next.to_string();
        };
        ctx_mod::mark_seen(threads_seen, anchor).await;
        let resp = room.send(reply_event).await?;
        Ok(resp.response.event_id)
    }

    pub(super) async fn edit(
        client: &Client,
        room_id: &str,
        event_id: &OwnedEventId,
        text: &str,
        message_max_bytes: Option<usize>,
    ) -> Result<String> {
        let room = client
            .get_room(&room_id.parse::<OwnedRoomId>()?)
            .ok_or_else(|| {
                ::zeroclaw_log::record!(
                    ERROR,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                        .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                        .with_attrs(::serde_json::json!({"room_id": room_id})),
                    "matrix: room not joined"
                );
                anyhow::Error::msg(format!("matrix: room not joined: {room_id}"))
            })?;
        let candidate = text.to_string();
        let edit_event = {
            let new_content = RoomMessageEventContentWithoutRelation::new(MessageType::Text(
                TextMessageEventContent::markdown(candidate.as_str()),
            ));
            let event = room
                .make_edit_event(event_id, EditedContent::RoomMessage(new_content))
                .await
                .map_err(|e| {
                    ::zeroclaw_log::record!(
                        ERROR,
                        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                            .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                            .with_attrs(::serde_json::json!({"error": format!("{}", e)})),
                        "make_edit_event failed"
                    );
                    anyhow::Error::msg(format!("make_edit_event failed: {e}"))
                })?;
            if let Some(max_bytes) = message_max_bytes {
                let actual =
                    serde_json::to_vec(&event).map_or(usize::MAX, |serialized| serialized.len());
                if actual > max_bytes {
                    anyhow::bail!(
                        "matrix: selected single-message progress edit exceeds configured message_max_bytes"
                    );
                }
            }
            event
        };
        room.send(edit_event).await?;
        Ok(candidate)
    }

    pub(super) async fn redact(
        client: &Client,
        room_id: &str,
        event_id: &OwnedEventId,
        reason: Option<String>,
    ) -> Result<()> {
        let room = client
            .get_room(&room_id.parse::<OwnedRoomId>()?)
            .ok_or_else(|| {
                ::zeroclaw_log::record!(
                    ERROR,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                        .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                        .with_attrs(::serde_json::json!({"room_id": room_id})),
                    "matrix: room not joined"
                );
                anyhow::Error::msg(format!("matrix: room not joined: {room_id}"))
            })?;
        room.redact(event_id, reason.as_deref(), None).await?;
        Ok(())
    }

    pub(super) async fn react(
        outbox: &Outbox<'_>,
        room_id: &str,
        event_id: &OwnedEventId,
        emoji: &str,
    ) -> Result<()> {
        let room = resolve_joined_room(outbox.client, outbox.alias_cache, room_id).await?;
        let content =
            ReactionEventContent::new(Annotation::new(event_id.clone(), emoji.to_string()));
        let resp = room.send(content).await?;
        outbox.reaction_log.lock().await.insert(
            (
                room.room_id().to_owned(),
                event_id.clone(),
                emoji.to_string(),
            ),
            resp.response.event_id,
        );
        Ok(())
    }

    pub(super) async fn unreact(
        outbox: &Outbox<'_>,
        room_id: &str,
        event_id: &OwnedEventId,
        emoji: &str,
    ) -> Result<()> {
        let room = resolve_joined_room(outbox.client, outbox.alias_cache, room_id).await?;
        let key = (
            room.room_id().to_owned(),
            event_id.clone(),
            emoji.to_string(),
        );
        let reaction_event_id = outbox.reaction_log.lock().await.remove(&key);
        if let Some(rid) = reaction_event_id {
            room.redact(&rid, Some("removing reaction"), None).await?;
        }
        Ok(())
    }

    pub(super) async fn resolve_joined_room(
        client: &Client,
        cache: &Arc<TokioRwLock<HashMap<String, OwnedRoomId>>>,
        recipient: &str,
    ) -> Result<Room> {
        let id = client::resolve_room(client, cache, recipient).await?;
        let room = client.get_room(&id).ok_or_else(|| {
            ::zeroclaw_log::record!(
                ERROR,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(::serde_json::json!({"recipient": recipient})),
                "matrix: bot is not in room"
            );
            anyhow::Error::msg(format!("matrix: bot is not in room {recipient}"))
        })?;
        if room.state() != RoomState::Joined {
            bail!("matrix: room {recipient} is not in joined state");
        }
        Ok(room)
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(super) enum AttachmentKind {
        Auto,
        Image,
        Audio,
        Video,
        File,
        Voice,
    }

    pub(super) async fn upload_attachment(
        room: &Room,
        att: &MediaAttachment,
        kind: AttachmentKind,
        thread_anchor: Option<&OwnedEventId>,
    ) -> Result<OwnedEventId> {
        let mime = attachment_mime(att);
        let config = attachment_config_for(att, kind, &mime, thread_anchor);
        let resp = room
            .send_attachment(att.file_name.clone(), &mime, att.data.clone(), config)
            .await
            .map_err(|e| {
                ::zeroclaw_log::record!(
                    ERROR,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                        .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                        .with_attrs(::serde_json::json!({"error": format!("{}", e)})),
                    "send_attachment failed"
                );
                anyhow::Error::msg(format!("send_attachment failed: {e}"))
            })?;
        Ok(resp.event_id)
    }

    pub(super) fn attachment_config_for(
        att: &MediaAttachment,
        kind: AttachmentKind,
        mime: &mime_guess::Mime,
        thread_anchor: Option<&OwnedEventId>,
    ) -> AttachmentConfig {
        let mut config = AttachmentConfig::new().info(attachment_info_for(att, kind, mime));
        if let Some(anchor) = thread_anchor {
            config = config.reply(Some(Reply {
                event_id: anchor.clone(),
                enforce_thread: EnforceThread::Threaded(ReplyWithinThread::No),
                add_mentions: AddMentions::No,
            }));
        }
        config
    }

    pub(super) fn attachment_mime(att: &MediaAttachment) -> mime_guess::Mime {
        match att.mime_type.as_deref() {
            Some(m) => m
                .parse()
                .unwrap_or(mime_guess::mime::APPLICATION_OCTET_STREAM),
            None => mime_guess::from_path(&att.file_name)
                .first()
                .unwrap_or(mime_guess::mime::APPLICATION_OCTET_STREAM),
        }
    }

    fn attachment_info_for(
        att: &MediaAttachment,
        kind: AttachmentKind,
        mime: &mime_guess::Mime,
    ) -> AttachmentInfo {
        let size = UInt::try_from(att.data.len()).ok();
        match attachment_info_kind(kind, mime) {
            AttachmentKind::Image => AttachmentInfo::Image(BaseImageInfo {
                size,
                ..Default::default()
            }),
            AttachmentKind::Audio => AttachmentInfo::Audio(BaseAudioInfo {
                size,
                ..Default::default()
            }),
            AttachmentKind::Video => AttachmentInfo::Video(BaseVideoInfo {
                size,
                ..Default::default()
            }),
            // `duration` and `waveform` must both be `Some` for the SDK to emit
            // an `org.matrix.msc1767.audio` block at all, and without a
            // duration clients render a voice bubble stuck at `00:00` with no
            // seek bar. The length is read straight out of the Ogg container by
            // `opus_duration` -- no decoding, and no length asserted when the
            // bytes cannot be read with certainty, in which case the previous
            // zero is still sent. The waveform stays empty: it is optional in
            // MSC1767 and would need decoded PCM.
            AttachmentKind::Voice => AttachmentInfo::Voice(BaseAudioInfo {
                duration: Some(opus_duration(&att.data).unwrap_or(Duration::ZERO)),
                size,
                waveform: Some(Vec::new()),
            }),
            AttachmentKind::File | AttachmentKind::Auto => {
                AttachmentInfo::File(BaseFileInfo { size })
            }
        }
    }

    fn attachment_info_kind(kind: AttachmentKind, mime: &mime_guess::Mime) -> AttachmentKind {
        if kind == AttachmentKind::Voice {
            return AttachmentKind::Voice;
        }
        match mime.type_() {
            mime_guess::mime::IMAGE => AttachmentKind::Image,
            mime_guess::mime::AUDIO => AttachmentKind::Audio,
            mime_guess::mime::VIDEO => AttachmentKind::Video,
            _ => AttachmentKind::File,
        }
    }

    /// Playback length of an Ogg-Opus stream, read from the container alone.
    ///
    /// Opus always ticks at 48 kHz, so the length is the span the granule
    /// positions cover, less the priming samples `OpusHead` asks the decoder to
    /// discard:
    ///
    /// ```text
    /// samples = final_granule - start_granule - pre_skip
    /// ```
    ///
    /// `start_granule` is derived rather than stored. RFC 7845 section 4.5 lets
    /// the first audio page carry a granule larger than the samples completing
    /// on it, which is how a clip keeps the timeline of the recording it was cut
    /// from; taking that page's granule as the origin would report the offset as
    /// playback time. The origin is the granule minus the samples of the packets
    /// completing on the page, counted from Opus table-of-contents metadata
    /// (RFC 6716 section 3.1) without decoding audio.
    ///
    /// That page may instead carry a granule *below* those samples, but only
    /// when it also ends the stream: the tail is trimmed to finish somewhere
    /// other than a frame boundary, and the timeline starts at zero. The same
    /// granule on a page that does not end the stream is invalid.
    ///
    /// Only a single logical stream is measured. A page whose serial differs
    /// from the opening stream's, or a second beginning-of-stream page, belongs
    /// to a chained or multiplexed file, whose length one number cannot honestly
    /// describe.
    ///
    /// Returns `None` -- never a guess -- when the stream cannot be read end to
    /// end: a bad capture pattern, a first page that is not a lone `OpusHead`
    /// marked beginning-of-stream, a segment table or page body running past the
    /// end, an audio page opening mid-packet, a table-of-contents byte that will
    /// not parse, no page carrying a known granule, or a span shorter than
    /// `pre_skip`.
    pub(super) fn opus_duration(bytes: &[u8]) -> Option<Duration> {
        /// `OggS`, version, header type, granule, serial, sequence, checksum,
        /// segment count -- the fixed part of a page header.
        const PAGE_HEADER_LEN: usize = 27;
        /// `OpusHead`, version, channel count, `pre_skip`.
        const OPUS_HEAD_LEN: usize = 12;
        /// Opus granule positions always tick at 48 kHz, whatever the input
        /// sample rate was.
        const GRANULE_HZ: u64 = 48_000;
        /// Header-type bit for a page opening with the tail of a packet carried
        /// over from the page before it.
        const CONTINUED: u8 = 0x01;
        /// Header-type bit for a page that begins a logical stream.
        const BOS: u8 = 0x02;
        /// Header-type bit for a page that ends a logical stream.
        const EOS: u8 = 0x04;
        /// `OpusHead` then `OpusTags` precede the audio; the latter may span
        /// pages, so audio begins once both have completed.
        const HEADER_PACKETS: u32 = 2;

        let mut cursor = 0usize;
        let mut serial: Option<u32> = None;
        let mut pre_skip: Option<u64> = None;
        let mut header_packets = 0u32;
        let mut start_granule: Option<u64> = None;
        let mut last_granule: Option<u64> = None;

        while bytes.len() - cursor >= PAGE_HEADER_LEN {
            let header = bytes.get(cursor..cursor + PAGE_HEADER_LEN)?;
            if &header[..4] != b"OggS" {
                return None;
            }
            let header_type = header[5];
            let granule = u64::from_le_bytes(header[6..14].try_into().ok()?);
            let page_serial = u32::from_le_bytes(header[14..18].try_into().ok()?);
            let segments = usize::from(header[26]);
            // The segment table follows the fixed header; its bytes sum to the
            // page body length.
            let table_start = cursor.checked_add(PAGE_HEADER_LEN)?;
            let body_start = table_start.checked_add(segments)?;
            let table = bytes.get(table_start..body_start)?;
            let body_len = table.iter().map(|&n| usize::from(n)).sum::<usize>();
            let body_end = body_start.checked_add(body_len)?;
            let body = bytes.get(body_start..body_end)?;

            match serial {
                None => {
                    // The identification header opens the stream and holds its
                    // page alone.
                    if header[4] != 0
                        || header_type & BOS == 0
                        || body.len() < OPUS_HEAD_LEN
                        || &body[..8] != b"OpusHead"
                        || completed_packets(table) != 1
                    {
                        return None;
                    }
                    serial = Some(page_serial);
                    pre_skip = Some(u64::from(u16::from_le_bytes([body[10], body[11]])));
                }
                // Another logical stream, concatenated after this one or
                // interleaved with it. A reused serial still starts a new
                // stream when the page is marked beginning-of-stream.
                Some(open) if open != page_serial || header_type & BOS != 0 => return None,
                Some(_) => {}
            }

            if header_packets < HEADER_PACKETS {
                header_packets = header_packets.saturating_add(completed_packets(table));
                if header_packets > HEADER_PACKETS {
                    // Audio riding on the page that finishes `OpusTags`. The
                    // first audio packet opens a page of its own, so there is
                    // no page whose granule the origin can be derived from.
                    return None;
                }
            } else if start_granule.is_none() {
                // The first audio page fixes the origin the rest is measured
                // from, so it has to be whole and timed.
                if header_type & CONTINUED != 0 || granule == u64::MAX {
                    return None;
                }
                let samples = completed_packet_samples(table, body)?;
                start_granule = Some(match granule.checked_sub(samples) {
                    Some(origin) => origin,
                    // A granule below the samples completing on the page trims
                    // the tail, which only a page ending the stream may do. The
                    // timeline then starts at zero rather than being derivable
                    // by working backwards.
                    None if header_type & EOS != 0 => 0,
                    None => return None,
                });
            }

            // `u64::MAX` is the "granule not known for this page" marker.
            if granule != u64::MAX {
                last_granule = Some(granule);
            }
            // Always forward progress: `body_end` is at least one header past
            // `cursor`, even for a page with no segments.
            cursor = body_end;
        }
        if cursor != bytes.len() {
            // Trailing bytes that are not a page: the buffer is truncated or
            // is not what it claims to be.
            return None;
        }

        let samples = last_granule?
            .checked_sub(start_granule?)?
            .checked_sub(pre_skip?)?;
        Some(Duration::new(
            samples / GRANULE_HZ,
            // Exact, and cannot overflow: the remainder is below 48_000.
            ((samples % GRANULE_HZ) * 1_000_000_000 / GRANULE_HZ) as u32,
        ))
    }

    /// How many packets finish on a page, from its segment table.
    ///
    /// A lacing value below 255 ends a packet; a run of 255s carries one onto
    /// the following page.
    fn completed_packets(table: &[u8]) -> u32 {
        u32::try_from(table.iter().filter(|&&lacing| lacing < 255).count()).unwrap_or(u32::MAX)
    }

    /// Samples carried by the packets that finish on one page.
    ///
    /// A trailing run of 255s belongs to a packet continuing onto the next page
    /// and contributes nothing here, which is what makes this a count of the
    /// audio the page's granule position accounts for.
    fn completed_packet_samples(table: &[u8], body: &[u8]) -> Option<u64> {
        let mut total = 0u64;
        let mut offset = 0usize;
        let mut packet_len = 0usize;
        for &lacing in table {
            packet_len = packet_len.checked_add(usize::from(lacing))?;
            if lacing < 255 {
                let end = offset.checked_add(packet_len)?;
                total = total.checked_add(opus_packet_samples(body.get(offset..end)?)?)?;
                offset = end;
                packet_len = 0;
            }
        }
        Some(total)
    }

    /// Samples in one Opus packet, on the 48 kHz granule clock.
    ///
    /// The first byte is the table of contents (RFC 6716 section 3.1): its top
    /// five bits select the frame length and its bottom two how many frames the
    /// packet holds. Length needs nothing further -- the encoded audio itself is
    /// never touched.
    fn opus_packet_samples(packet: &[u8]) -> Option<u64> {
        /// Frame length per table-of-contents configuration, in samples at
        /// 48 kHz: SILK narrow, medium and wideband run 10/20/40/60 ms, hybrid
        /// super-wideband and fullband 10/20 ms, and CELT 2.5/5/10/20 ms per
        /// band. Expressed in samples so the 2.5 ms case stays a whole number.
        const FRAME_SAMPLES: [u64; 32] = [
            480, 960, 1920, 2880, 480, 960, 1920, 2880, 480, 960, 1920, 2880, 480, 960, 480, 960,
            120, 240, 480, 960, 120, 240, 480, 960, 120, 240, 480, 960, 120, 240, 480, 960,
        ];
        /// A packet holds at most 120 ms of audio.
        const MAX_PACKET_SAMPLES: u64 = 5_760;

        let toc = *packet.first()?;
        let frame = *FRAME_SAMPLES.get(usize::from(toc >> 3))?;
        let frames = match toc & 0x03 {
            0 => 1,
            1 | 2 => 2,
            // An arbitrary frame count, in the six low bits of the next byte.
            _ => u64::from(*packet.get(1)? & 0x3F),
        };
        let samples = frame.checked_mul(frames)?;
        (samples > 0 && samples <= MAX_PACKET_SAMPLES).then_some(samples)
    }

    /// Ogg/Opus is what `TtsManager::synthesize_opus` produces and what Matrix
    /// clients expect for a voice note.
    pub(super) const VOICE_NOTE_MIME: &str = "audio/ogg";
    pub(super) const VOICE_NOTE_FILE_NAME: &str = "voice.ogg";

    /// Deliver synthesized speech as an MSC3245 voice note, in the same
    /// thread as the text reply it accompanies.
    pub(super) async fn send_voice_note(
        room: &Room,
        audio: Vec<u8>,
        thread_anchor: Option<&OwnedEventId>,
    ) -> Result<OwnedEventId> {
        let att = MediaAttachment {
            file_name: VOICE_NOTE_FILE_NAME.to_string(),
            data: audio,
            mime_type: Some(VOICE_NOTE_MIME.to_string()),
            marker: None,
        };
        upload_attachment(room, &att, AttachmentKind::Voice, thread_anchor).await
    }

    fn derive_file_name(target: &str) -> String {
        target
            .rsplit_once('/')
            .map(|(_, n)| n.to_string())
            .unwrap_or_else(|| target.to_string())
    }

    fn mime_for(file_name: &str, kind: &AttachmentKind) -> String {
        if let Some(m) = mime_guess::from_path(file_name).first() {
            return m.essence_str().to_string();
        }
        match kind {
            AttachmentKind::Image => "image/jpeg".to_string(),
            AttachmentKind::Audio | AttachmentKind::Voice => "audio/ogg".to_string(),
            AttachmentKind::Video => "video/mp4".to_string(),
            AttachmentKind::File | AttachmentKind::Auto => "application/octet-stream".to_string(),
        }
    }
}

// ─── public type ───────────────────────────────────────────────────────────

/// Matrix channel.
pub struct MatrixChannel {
    config: Arc<MatrixConfig>,
    /// The alias key under `[channels.matrix.<alias>]` this handle is
    /// bound to. Used to scope peer-group writes and resolver lookups.
    alias: String,
    /// Resolves inbound external peers from canonical state at message-time.
    /// No cache (see AGENTS.md "Single Source Of Truth").
    peer_resolver: Arc<dyn Fn() -> Vec<String> + Send + Sync>,
    state_dir: PathBuf,
    workspace_dir: Option<Arc<PathBuf>>,
    transcription: Option<TranscriptionResolver>,
    tts: Option<TtsResolver>,
    /// Recipients the operator placed in a voice-modality peer group.
    /// Resolved from live config on every send, never cached.
    voice_peers: Arc<dyn Fn() -> Vec<String> + Send + Sync>,
    client: tokio::sync::OnceCell<Client>,
    pending_approvals: Arc<TokioMutex<crate::matrix::approval::State>>,
    streaming_state: Arc<TokioRwLock<streaming::State>>,
    threads_seen: Arc<TokioRwLock<HashSet<OwnedEventId>>>,
    alias_cache: Arc<TokioRwLock<HashMap<String, OwnedRoomId>>>,
    reaction_log: Arc<TokioMutex<HashMap<outbound::ReactionKey, OwnedEventId>>>,
    bot_display_name: Arc<TokioRwLock<Option<String>>>,
    initial_sync_done: Arc<AtomicBool>,
    undecryptable_seen: Arc<TokioMutex<HashSet<OwnedEventId>>>,
    /// Cached DM room for the configured owner-notice target: `(owner_user_id,
    /// room_id)`. Refreshed when the configured owner changes, so switching
    /// `owner_user_id` re-targets the notice instead of writing into the
    /// previous owner's DM.
    owner_notice_room: Arc<TokioMutex<Option<(String, OwnedRoomId)>>>,
    /// Sliding-window throttle timestamps for owner notices, keyed by
    /// `(sender, room_id)`: at most one notice per pair per
    /// [`inbound::OWNER_NOTICE_THROTTLE`]. Matrix has no transport-level
    /// flood gate like Telegram's, so without this a determined spammer
    /// would turn the operator's DM into a firehose.
    owner_notice_throttle: Arc<std::sync::Mutex<HashMap<(String, String), std::time::Instant>>>,
    /// Resolved `ack_reactions` for this Matrix instance — the
    /// per-channel `MatrixConfig.ack_reactions` override falls back to
    /// `[channels].ack_reactions` here at construction time, so the
    /// read site doesn't need to re-resolve on every reaction.
    ack_reactions: bool,
}

impl MatrixChannel {
    /// Seeds the approval reactions and catches up on any already sent. When
    /// a reaction cannot be placed, sends the typed commands the prompt left
    /// out without waiting for the catch-up.
    async fn prepare_approval_reactions(
        &self,
        client: &Client,
        room_id: &OwnedRoomId,
        event_id: &OwnedEventId,
        still_live: bool,
        prompt: &SendMessage,
        token: &str,
    ) {
        let attrs = || {
            ::serde_json::json!({
                "room_id": approval::bounded_log_value(room_id.as_str()),
                "event_id": approval::bounded_log_value(event_id.as_str())
            })
        };
        if !still_live || client.user_id().is_none() {
            return;
        }
        if let Some(room) = client.get_room(room_id) {
            let (failed_tx, failed_rx) = oneshot::channel();
            let fallback = async {
                if failed_rx.await.is_ok() {
                    self.send_hidden_typed_commands(client, prompt, token).await;
                }
            };
            tokio::join!(
                outbound::seed_approval_reactions(&room, event_id, failed_tx),
                fallback,
                async {
                    if let Err(error) = approval::catch_up_reactions(
                        &room,
                        event_id,
                        &self.pending_approvals,
                        &*self.peer_resolver,
                        &self.config.allowed_rooms,
                    )
                    .await
                    {
                        let mut fields = attrs();
                        fields["error"] = approval::bounded_log_value(&error.to_string()).into();
                        ::zeroclaw_log::record!(
                            WARN,
                            ::zeroclaw_log::Event::new(
                                module_path!(),
                                ::zeroclaw_log::Action::Note
                            )
                            .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                            .with_attrs(fields),
                            "matrix: failed to catch up approval reactions"
                        );
                    }
                }
            );
        } else {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(attrs()),
                "matrix: approval room missing; skipping reactions"
            );
            self.send_hidden_typed_commands(client, prompt, token).await;
        }
    }

    /// Sends the typed approval commands when `approval_typed_instructions`
    /// left them out of the prompt. Failure is logged; the prompt stands.
    async fn send_hidden_typed_commands(&self, client: &Client, prompt: &SendMessage, token: &str) {
        if self.config.approval_typed_instructions {
            return;
        }
        let reply = crate::util::build_approve_deny_reply_instruction(token);
        let recipient = &prompt.recipient;
        let message = approval::build_prompt_message(reply, recipient, prompt.thread_ts.clone());
        if let Err(error) = outbound::send(&self.outbox(client), &message).await {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(::serde_json::json!({
                        "error": approval::bounded_log_value(&error.to_string()),
                        "recipient": approval::bounded_log_value(recipient)
                    })),
                "matrix: failed to send typed approval commands"
            );
        }
    }

    /// Validate config and prepare the channel. The SDK Client is built lazily
    /// on first `listen()` or `send()` call.
    pub fn new(
        config: MatrixConfig,
        alias: impl Into<String>,
        peer_resolver: Arc<dyn Fn() -> Vec<String> + Send + Sync>,
        state_dir: PathBuf,
    ) -> Result<Self> {
        if config.homeserver.trim().is_empty() {
            bail!("matrix: `homeserver` is required");
        }
        let has_token = config
            .access_token
            .as_deref()
            .is_some_and(|t| !t.trim().is_empty());
        let has_password = config
            .password
            .as_deref()
            .is_some_and(|p| !p.trim().is_empty());
        if !has_token && !has_password {
            bail!("matrix: configure either `access_token` or `password`");
        }
        let ack_reactions = config.ack_reactions.unwrap_or(true);
        let streaming_state = streaming::State::for_stream_mode(config.stream_mode);
        Ok(Self {
            config: Arc::new(config),
            alias: alias.into(),
            peer_resolver,
            state_dir,
            workspace_dir: None,
            transcription: None,
            tts: None,
            voice_peers: Arc::new(Vec::new),
            client: tokio::sync::OnceCell::new(),
            pending_approvals: Arc::new(TokioMutex::new(crate::matrix::approval::State::default())),
            streaming_state: Arc::new(TokioRwLock::new(streaming_state)),
            threads_seen: Arc::new(TokioRwLock::new(HashSet::new())),
            alias_cache: Arc::new(TokioRwLock::new(HashMap::new())),
            reaction_log: Arc::new(TokioMutex::new(HashMap::new())),
            bot_display_name: Arc::new(TokioRwLock::new(None)),
            initial_sync_done: Arc::new(AtomicBool::new(false)),
            undecryptable_seen: Arc::new(TokioMutex::new(HashSet::new())),
            owner_notice_room: Arc::new(TokioMutex::new(None)),
            owner_notice_throttle: Arc::new(
                std::sync::Mutex::new(std::collections::HashMap::new()),
            ),
            ack_reactions,
        })
    }

    /// Return the alias under `[channels.matrix.<alias>]` that this
    /// channel handle is bound to.
    pub fn alias(&self) -> &str {
        &self.alias
    }

    #[must_use]
    pub fn with_ack_reactions(mut self, ack_reactions: bool) -> Self {
        self.ack_reactions = ack_reactions;
        self
    }

    /// Replace the compatibility resolver with the channel runtime's
    /// live-config resolver, so typed provider entries and the owning agent's
    /// `transcription_provider` are honoured.
    pub(crate) fn with_transcription_manager_factory(
        mut self,
        factory: impl Fn() -> Option<
            anyhow::Result<zeroclaw_providers::transcription::TranscriptionManager>,
        > + Send
        + Sync
        + 'static,
    ) -> Self {
        self.transcription = Some(Arc::new(factory));
        self
    }

    /// Install the channel runtime's live-config TTS resolver, so the owning
    /// agent's `tts_provider` and reloaded provider policy are honoured.
    pub(crate) fn with_tts_manager_factory(
        mut self,
        factory: impl Fn() -> Option<anyhow::Result<zeroclaw_providers::tts::TtsManager>>
        + Send
        + Sync
        + 'static,
    ) -> Self {
        self.tts = Some(Arc::new(factory));
        self
    }

    /// Install the resolver for recipients in a voice-modality peer group.
    pub(crate) fn with_voice_peer_resolver(
        mut self,
        voice_peers: Arc<dyn Fn() -> Vec<String> + Send + Sync>,
    ) -> Self {
        self.voice_peers = voice_peers;
        self
    }

    /// Configure the workspace directory used to persist downloaded media so
    /// the agent's vision/document pipelines can read inbound files via
    /// `[IMAGE:path]` / `[Document: name] path` markers.
    pub fn with_workspace_dir(mut self, dir: PathBuf) -> Self {
        self.workspace_dir = Some(Arc::new(dir));
        self
    }

    async fn ensure_client(&self) -> Result<&Client> {
        use ::zeroclaw_log::__private::tracing::Instrument;
        self.client
            .get_or_try_init(|| {
                async {
                    let c = client::build(&self.config, &self.state_dir).await?;
                    if let Ok(Some(name)) = c.account().get_display_name().await {
                        *self.bot_display_name.write().await = Some(name);
                    }
                    Ok::<_, anyhow::Error>(c)
                }
                .instrument(::zeroclaw_log::attribution_span!(self))
            })
            .await
    }

    fn outbox<'a>(&'a self, client: &'a Client) -> outbound::Outbox<'a> {
        outbound::Outbox {
            client,
            alias_cache: &self.alias_cache,
            threads_seen: &self.threads_seen,
            reaction_log: &self.reaction_log,
            reply_in_thread: self.config.reply_in_thread,
            workspace_dir: self.workspace_dir.as_deref().map(|p| p.as_path()),
            message_max_bytes: None,
        }
    }

    fn final_outbox<'a>(&'a self, client: &'a Client) -> outbound::Outbox<'a> {
        let mut outbox = self.outbox(client);
        outbox.message_max_bytes = (self.config.stream_mode == MatrixStreamMode::SingleMessage)
            .then_some(self.config.effective_message_max_bytes());
        outbox
    }

    /// The half of the voice decision that needs no homeserver: `suppress_voice`
    /// always wins, no TTS resolver means never, and an explicit `force_voice`
    /// always does. `None` means the answer depends on the target room.
    fn voice_intent(&self, message: &SendMessage) -> Option<bool> {
        if self.tts.is_none() || message.suppress_voice {
            return Some(false);
        }
        if message.force_voice {
            return Some(true);
        }
        None
    }

    /// Whether `recipient` is a room holding a member of a voice-modality peer
    /// group. Resolved from live config on every call.
    ///
    /// Peer groups name Matrix peers by user ID (`@user:server`), while an
    /// outbound recipient is always a room (`!room:server`), so the two are
    /// never comparable directly. For replies the runtime resolves the sender's
    /// group and reports it as `force_voice`; this path exists for sends with
    /// no inbound sender to consult — cron announcements and other proactive
    /// delivery — where the room is the only identity available.
    async fn room_has_voice_peer(&self, client: &Client, recipient: &str) -> bool {
        let voice_peers = (self.voice_peers)();
        if let Some(verdict) = allowlist::voice_peers_verdict(&voice_peers) {
            return verdict;
        }
        let Ok(room) = outbound::resolve_joined_room(client, &self.alias_cache, recipient).await
        else {
            return false;
        };
        let Ok(members) = room.members(RoomMemberships::JOIN).await else {
            return false;
        };
        members.iter().any(|m| {
            crate::allowlist::is_user_allowed_by(
                &voice_peers,
                m.user_id().as_str(),
                allowlist::voice_peer_matches,
            )
        })
    }

    /// Voice delivery is decided by configuration and the runtime's per-message
    /// intent, never by inspecting the reply text.
    async fn should_voice(&self, client: &Client, message: &SendMessage) -> bool {
        match self.voice_intent(message) {
            Some(verdict) => verdict,
            None => self.room_has_voice_peer(client, &message.recipient).await,
        }
    }

    /// Thread anchor for a voice note accompanying a plain send.
    fn voice_thread_anchor(&self, message: &SendMessage) -> Option<OwnedEventId> {
        if !self.config.reply_in_thread {
            return None;
        }
        message
            .thread_ts
            .as_deref()
            .filter(|s| !s.is_empty())
            .and_then(|s| s.parse().ok())
    }

    /// Thread anchor of a live draft, so a finalized reply's voice note lands
    /// beside its text rather than in the main timeline.
    async fn draft_thread_anchor(&self, recipient: &str, message_id: &str) -> Option<OwnedEventId> {
        let key = streaming_key(recipient, message_id).ok()?;
        let state = self.streaming_state.read().await;
        streaming::peek_thread_anchor(&state, &key)
    }

    /// Synthesize `text` and post it as a voice note beside the text reply.
    ///
    /// Never propagates. The text reply has already landed by this point, so a
    /// synthesis or upload failure must not make the runtime treat the whole
    /// send as failed and retry it.
    async fn deliver_voice_note(
        &self,
        client: &Client,
        recipient: &str,
        text: &str,
        thread_anchor: Option<OwnedEventId>,
    ) {
        let Some(resolver) = self.tts.as_ref() else {
            return;
        };
        let delivered: Result<Option<OwnedEventId>> = async {
            let Some(manager) = resolver() else {
                return Ok(None);
            };
            let manager = manager?;
            // Speak the reply the reader sees: file markers are rendered as
            // attachments, not read aloud.
            let spoken = markers::parse(text).0;
            if spoken.trim().is_empty() {
                return Ok(None);
            }
            let audio = manager.synthesize_opus(&spoken).await?;
            let room = outbound::resolve_joined_room(client, &self.alias_cache, recipient).await?;
            outbound::send_voice_note(&room, audio, thread_anchor.as_ref())
                .await
                .map(Some)
        }
        .await;

        if let Err(e) = delivered {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                    .with_attrs(::serde_json::json!({"error": format!("{}", e)})),
                "matrix: voice reply failed; the text reply was already delivered"
            );
        }
    }

    /// Edit-in-place draft update. Rate-limited per the configured interval.
    async fn partial_update(&self, recipient: &str, message_id: &str, text: &str) -> Result<()> {
        let client = self.ensure_client().await?;
        let key = streaming_key(recipient, message_id)?;
        let Some(visible_text) = streaming::partial_visible_text(text) else {
            return Ok(());
        };
        let event_id = {
            let mut state = self.streaming_state.write().await;
            let Some(draft) = streaming::partial_for_update(&mut state, &key) else {
                return Ok(());
            };
            let now = Instant::now();
            let interval = Duration::from_millis(self.config.draft_update_interval_ms.max(50));
            if !streaming::partial_should_edit(draft, &visible_text, now, interval) {
                return Ok(());
            }
            let event_id = draft.event_id.clone();
            draft.last_text = visible_text.clone();
            draft.last_edit = now;
            event_id
        };
        outbound::edit(client, recipient, &event_id, &visible_text, None)
            .await
            .map(|_| ())
    }

    /// Update the sliding progress transcript for `single_message` mode.
    /// Unlike Partial mode, assistant answer text is intentionally ignored
    /// elsewhere; this draft is only for durable status/progress entries.
    async fn single_update_progress(
        &self,
        recipient: &str,
        message_id: &str,
        text: &str,
    ) -> Result<()> {
        let key = streaming_key(recipient, message_id)?;
        let max_body_bytes = self.config.effective_message_max_bytes();
        let update = {
            let mut state = self.streaming_state.write().await;
            let Some(draft) = streaming::single_for_update(&mut state, &key) else {
                return Ok(());
            };
            streaming::push_single_progress_line(draft, text, self.config.stream_draft_lines);

            let now = Instant::now();
            let interval = Duration::from_millis(self.config.draft_update_interval_ms.max(50));
            if !streaming::single_edit_interval_elapsed(draft, now, interval) {
                return Ok(());
            }

            let visible_text =
                streaming::single_visible_text_with_edit_budget(draft, max_body_bytes);
            if visible_text.is_empty() || !streaming::single_render_changed(draft, &visible_text) {
                return Ok(());
            }
            draft.last_edit = now;
            (draft.event_id.clone(), visible_text)
        };
        let client = self.ensure_client().await?;
        let delivered = outbound::edit(
            client,
            recipient,
            &update.0,
            &update.1,
            Some(max_body_bytes),
        )
        .await?;
        {
            let mut state = self.streaming_state.write().await;
            if let Some(draft) = streaming::single_for_update(&mut state, &key) {
                streaming::mark_single_edit_delivered(draft, &update.0, delivered, Instant::now());
            }
        }
        Ok(())
    }

    /// Apply a burst of single-message progress entries and publish the
    /// coalesced transcript with one Matrix edit. The caller owns pacing.
    async fn single_update_progress_batch(
        &self,
        recipient: &str,
        message_id: &str,
        texts: &[String],
    ) -> Result<()> {
        let progress = texts
            .iter()
            .map(|text| streaming::legacy_single_progress(text))
            .collect::<Vec<_>>();
        self.single_update_typed_progress_batch(recipient, message_id, &progress)
            .await
    }

    /// Publish a coalesced Matrix progress batch while retaining each entry's
    /// semantic source through the channel-local draft buffer.
    async fn single_update_typed_progress_batch(
        &self,
        recipient: &str,
        message_id: &str,
        progress: &[DraftProgress],
    ) -> Result<()> {
        if progress.is_empty() {
            return Ok(());
        }
        let key = streaming_key(recipient, message_id)?;
        let max_body_bytes = self.config.effective_message_max_bytes();
        let update = {
            let mut state = self.streaming_state.write().await;
            let Some(draft) = streaming::single_for_update(&mut state, &key) else {
                return Ok(());
            };
            for entry in progress {
                streaming::push_single_progress(
                    draft,
                    entry.clone(),
                    self.config.stream_draft_lines,
                );
            }

            let visible_text =
                streaming::single_visible_text_with_edit_budget(draft, max_body_bytes);
            if visible_text.is_empty() || !streaming::single_render_changed(draft, &visible_text) {
                return Ok(());
            }
            draft.last_edit = Instant::now();
            (draft.event_id.clone(), visible_text)
        };
        let client = self.ensure_client().await?;
        let delivered = outbound::edit(
            client,
            recipient,
            &update.0,
            &update.1,
            Some(max_body_bytes),
        )
        .await?;
        {
            let mut state = self.streaming_state.write().await;
            if let Some(draft) = streaming::single_for_update(&mut state, &key) {
                streaming::mark_single_edit_delivered(draft, &update.0, delivered, Instant::now());
            }
        }
        Ok(())
    }

    /// MultiMessage paragraph emitter. Loops emitting one paragraph per
    /// `\n\n` boundary until the unsent buffer no longer contains a break,
    /// then returns to wait for more accumulated text. Each paragraph posts
    /// as an independent room message threaded under the captured anchor.
    async fn multi_update(&self, recipient: &str, message_id: &str, text: &str) -> Result<()> {
        let client = self.ensure_client().await?;
        let key = streaming_key(recipient, message_id)?;
        let delay = Duration::from_millis(self.config.multi_message_delay_ms);
        loop {
            let (paragraph, new_confirmed, thread_anchor) = {
                let mut state = self.streaming_state.write().await;
                let Some(multi) = streaming::multi_for_update(&mut state, &key) else {
                    return Ok(());
                };
                if !text
                    .as_bytes()
                    .starts_with(multi.confirmed_prefix.as_bytes())
                {
                    // The frame no longer starts with the confirmed bytes:
                    // either a later sanitizer pass (e.g. a redaction span
                    // completing on this delta) rewrote text before the
                    // confirmed offset, or a DraftEvent::Clear restarted the
                    // accumulation. Remap the offset onto the new frame before
                    // slicing anything with it; a restart remaps to 0.
                    let remapped =
                        crate::orchestrator::remap_confirmed_offset(&multi.confirmed_prefix, text);
                    // A remap lands on a `\n\n` boundary or 0; a miss is
                    // treated as a restart.
                    multi.confirmed_prefix = text.get(..remapped).unwrap_or_default().to_string();
                }
                let sent_so_far = multi.confirmed_prefix.len();
                if text.len() == sent_so_far {
                    return Ok(());
                }
                // `sent_so_far` is a byte-verified prefix of `text` (or a
                // remap result on a `\n\n` boundary) and `break_at` indexes
                // an ASCII newline, so neither split can miss; a miss would
                // leave the rest to finalization.
                let Some(unsent) = text.get(sent_so_far..) else {
                    return Ok(());
                };
                let Some(break_at) = streaming::next_paragraph_break(unsent) else {
                    return Ok(());
                };
                let Some(paragraph) = unsent.get(..break_at) else {
                    return Ok(());
                };
                let paragraph = paragraph.trim().to_string();
                (
                    paragraph,
                    sent_so_far + break_at + 2,
                    multi.thread_anchor.clone(),
                )
            };
            if !paragraph.is_empty() {
                let mut msg = SendMessage::new(paragraph, recipient);
                msg.thread_ts = thread_anchor.as_ref().map(|e| e.to_string());
                outbound::send(&self.outbox(client), &msg).await?;
                if !delay.is_zero() {
                    tokio::time::sleep(delay).await;
                }
            }
            // The confirmed prefix is a confirmed-delivery coordinate, not an
            // attempted-send coordinate. Empty paragraphs have no transport
            // content, so their delimiter can advance immediately; a failed
            // non-empty send returns above and remains eligible for finalization.
            let mut state = self.streaming_state.write().await;
            if let Some(multi) = streaming::multi_for_update(&mut state, &key) {
                // Just past the `\n\n` found above.
                let Some(confirmed) = text.get(..new_confirmed) else {
                    return Ok(());
                };
                multi.confirmed_prefix = confirmed.to_string();
            }
        }
    }

    async fn redact_single_draft_before_final(
        client: &Client,
        recipient: &str,
        event_id: &OwnedEventId,
        reason: &str,
    ) {
        if let Err(err) =
            outbound::redact(client, recipient, event_id, Some(reason.to_string())).await
        {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                    .with_attrs(::serde_json::json!({"err": err.to_string()})),
                "matrix: single-message draft cleanup failed before final send; sending final response anyway"
            );
        }
    }
}

impl ::zeroclaw_api::attribution::Attributable for MatrixChannel {
    fn role(&self) -> ::zeroclaw_api::attribution::Role {
        ::zeroclaw_api::attribution::Role::Channel(::zeroclaw_api::attribution::ChannelKind::Matrix)
    }
    fn alias(&self) -> &str {
        &self.alias
    }
}

#[async_trait]
impl Channel for MatrixChannel {
    fn name(&self) -> &str {
        "matrix"
    }

    fn self_handle(&self) -> Option<String> {
        self.client
            .get()
            .and_then(|c| c.user_id().map(|u| u.to_string()))
    }

    fn self_addressed_mention(&self) -> Option<String> {
        self.self_handle()
    }

    async fn send(&self, message: &SendMessage) -> Result<()> {
        let client = self.ensure_client().await?;
        let _ = outbound::send(&self.outbox(client), message).await?;
        if self.should_voice(client, message).await {
            let anchor = self.voice_thread_anchor(message);
            self.deliver_voice_note(client, &message.recipient, &message.content, anchor)
                .await;
        }
        Ok(())
    }

    async fn send_final(&self, message: &SendMessage) -> Result<()> {
        let client = self.ensure_client().await?;
        let _ = outbound::send(&self.final_outbox(client), message).await?;
        if self.should_voice(client, message).await {
            let anchor = self.voice_thread_anchor(message);
            self.deliver_voice_note(client, &message.recipient, &message.content, anchor)
                .await;
        }
        Ok(())
    }

    async fn listen(&self, tx: mpsc::Sender<ChannelMessage>) -> Result<()> {
        let client = self.ensure_client().await?.clone();
        let user_id = client
            .user_id()
            .ok_or_else(|| {
                ::zeroclaw_log::record!(
                    ERROR,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                        .with_outcome(::zeroclaw_log::EventOutcome::Failure),
                    "matrix: client has no user_id after login"
                );
                anyhow::Error::msg("matrix: client has no user_id after login")
            })?
            .to_owned();
        let ctx = inbound::HandlerCtx {
            config: self.config.clone(),
            alias: self.alias.clone(),
            peer_resolver: self.peer_resolver.clone(),
            transcription: self.transcription.clone(),
            workspace_dir: self.workspace_dir.clone(),
            tx,
            pending_approvals: self.pending_approvals.clone(),
            threads_seen: self.threads_seen.clone(),
            bot_user_id: user_id,
            bot_display_name: self.bot_display_name.clone(),
            initial_sync_done: self.initial_sync_done.clone(),
            undecryptable_seen: self.undecryptable_seen.clone(),
            client: Some(client.clone()),
            owner_notice_room: self.owner_notice_room.clone(),
            owner_notice_throttle: self.owner_notice_throttle.clone(),
        };
        inbound::run_sync_loop(client, ctx).await
    }

    async fn health_check(&self) -> bool {
        match self.client.get() {
            Some(c) => c.matrix_auth().logged_in() && self.initial_sync_done.load(Ordering::SeqCst),
            None => false,
        }
    }

    async fn start_typing(&self, recipient: &str) -> Result<()> {
        let client = self.ensure_client().await?;
        let id = client::resolve_room(client, &self.alias_cache, recipient).await?;
        if let Some(room) = client.get_room(&id) {
            let _ = room.typing_notice(true).await;
        }
        Ok(())
    }

    async fn stop_typing(&self, recipient: &str) -> Result<()> {
        let client = self.ensure_client().await?;
        let id = client::resolve_room(client, &self.alias_cache, recipient).await?;
        if let Some(room) = client.get_room(&id) {
            let _ = room.typing_notice(false).await;
        }
        Ok(())
    }

    /// Outbound attachments are uploaded to the room, in the reply's thread.
    fn supports_outbound_attachments(&self) -> bool {
        true
    }

    fn supports_draft_updates(&self) -> bool {
        // The orchestrator's streaming pipeline is gated on this returning
        // true. Partial, SingleMessage, and MultiMessage all need streaming
        // setup; the channel decides internally whether to edit answer text,
        // edit progress only, or emit paragraphs.
        !matches!(self.config.stream_mode, MatrixStreamMode::Off)
    }

    fn supports_multi_message_streaming(&self) -> bool {
        matches!(self.config.stream_mode, MatrixStreamMode::MultiMessage)
    }

    fn multi_message_delay_ms(&self) -> u64 {
        self.config.multi_message_delay_ms
    }

    async fn multi_message_confirmed_offset(&self, recipient: &str, message_id: &str) -> usize {
        if !matches!(self.config.stream_mode, MatrixStreamMode::MultiMessage) {
            return 0;
        }
        let Ok(key) = streaming_key(recipient, message_id) else {
            return 0;
        };
        let state = self.streaming_state.read().await;
        streaming::multi_sent_so_far(&state, &key).unwrap_or(0)
    }

    async fn send_draft(&self, message: &SendMessage) -> Result<Option<String>> {
        let client = self.ensure_client().await?;
        let room_id = streaming_room(&message.recipient)?;
        match self.config.stream_mode {
            MatrixStreamMode::Off => Ok(None),
            MatrixStreamMode::Partial => {
                // Send the placeholder draft now so subsequent update_draft
                // calls have an event to edit.
                let event_id = outbound::send(&self.outbox(client), message).await?;
                let thread_anchor =
                    outbound::thread_anchor_from_message(&self.outbox(client), message);
                let key = streaming::draft_key(room_id, event_id.as_ref())?;
                let mut state = self.streaming_state.write().await;
                streaming::insert_partial(
                    &mut state,
                    key,
                    streaming::PartialDraft {
                        event_id: event_id.clone(),
                        thread_anchor,
                        last_text: message.content.clone(),
                        last_edit: Instant::now(),
                    },
                )?;
                Ok(Some(event_id.to_string()))
            }
            MatrixStreamMode::SingleMessage => {
                // Single-message mode starts with one editable progress draft.
                // Final answer text is never copied here; finalize_draft sends
                // the answer as a separate Matrix message.
                let event_id = outbound::send(&self.outbox(client), message).await?;
                let thread_anchor =
                    outbound::thread_anchor_from_message(&self.outbox(client), message);
                let key = streaming::draft_key(room_id, event_id.as_ref())?;
                let first_edit_ready = Instant::now();
                let mut state = self.streaming_state.write().await;
                streaming::insert_single(
                    &mut state,
                    key,
                    streaming::SingleDraft {
                        event_id: event_id.clone(),
                        thread_anchor,
                        lines: Default::default(),
                        last_text: message.content.clone(),
                        last_edit: first_edit_ready,
                    },
                )?;
                Ok(Some(event_id.to_string()))
            }
            MatrixStreamMode::MultiMessage => {
                // No initial message — paragraphs are emitted by update_draft
                // as they appear. Capture the thread anchor up front so each
                // paragraph lands in the same thread as the user's message.
                let thread_anchor = message
                    .thread_ts
                    .as_deref()
                    .filter(|s| !s.is_empty())
                    .and_then(|s| s.parse::<OwnedEventId>().ok());
                let draft_id = streaming::new_multi_message_draft_id();
                let key = streaming::draft_key(room_id, &draft_id)?;
                let mut state = self.streaming_state.write().await;
                streaming::insert_multi(
                    &mut state,
                    key,
                    streaming::MultiDraft {
                        thread_anchor,
                        confirmed_prefix: String::new(),
                    },
                )?;
                Ok(Some(draft_id))
            }
        }
    }

    async fn update_draft(&self, recipient: &str, message_id: &str, text: &str) -> Result<()> {
        match self.config.stream_mode {
            MatrixStreamMode::Off => Ok(()),
            MatrixStreamMode::Partial => self.partial_update(recipient, message_id, text).await,
            MatrixStreamMode::SingleMessage => Ok(()),
            MatrixStreamMode::MultiMessage => self.multi_update(recipient, message_id, text).await,
        }
    }

    async fn update_draft_progress(
        &self,
        recipient: &str,
        message_id: &str,
        text: &str,
    ) -> Result<()> {
        match self.config.stream_mode {
            MatrixStreamMode::Partial => self.update_draft(recipient, message_id, text).await,
            MatrixStreamMode::SingleMessage => {
                self.single_update_progress(recipient, message_id, text)
                    .await
            }
            // MultiMessage doesn't have an in-flight draft to update, and Off
            // means the orchestrator should not have created one.
            MatrixStreamMode::Off | MatrixStreamMode::MultiMessage => Ok(()),
        }
    }

    async fn update_draft_progress_batch(
        &self,
        recipient: &str,
        message_id: &str,
        texts: &[String],
    ) -> Result<()> {
        match self.config.stream_mode {
            MatrixStreamMode::SingleMessage => {
                self.single_update_progress_batch(recipient, message_id, texts)
                    .await
            }
            MatrixStreamMode::Off | MatrixStreamMode::MultiMessage => Ok(()),
            MatrixStreamMode::Partial => {
                for text in texts {
                    self.update_draft_progress(recipient, message_id, text)
                        .await?;
                }
                Ok(())
            }
        }
    }

    async fn update_typed_draft_progress_batch(
        &self,
        recipient: &str,
        message_id: &str,
        progress: &[DraftProgress],
    ) -> Result<()> {
        match self.config.stream_mode {
            MatrixStreamMode::SingleMessage => {
                self.single_update_typed_progress_batch(recipient, message_id, progress)
                    .await
            }
            MatrixStreamMode::Off | MatrixStreamMode::MultiMessage => Ok(()),
            MatrixStreamMode::Partial => {
                for entry in progress {
                    self.update_draft_progress(recipient, message_id, &entry.text)
                        .await?;
                }
                Ok(())
            }
        }
    }

    async fn finalize_draft(
        &self,
        recipient: &str,
        message_id: &str,
        text: &str,
        suppress_voice: bool,
    ) -> Result<()> {
        let client = self.ensure_client().await?;
        let key = streaming_key(recipient, message_id)?;
        // Read before the draft is consumed below, so the voice note can be
        // threaded with the text it accompanies.
        let voice_anchor = self.draft_thread_anchor(recipient, message_id).await;
        let finalized = match self.config.stream_mode {
            MatrixStreamMode::Off => Ok(()),
            MatrixStreamMode::Partial => {
                let draft = {
                    let mut state = self.streaming_state.write().await;
                    streaming::take_partial(&mut state, &key)
                };
                if let Some(draft) = draft {
                    let room =
                        outbound::resolve_joined_room(client, &self.alias_cache, recipient).await?;
                    let (cleaned_text, markers) = markers::parse(text);
                    let delivery = outbound::deliver_attachments(
                        &self.outbox(client),
                        &room,
                        cleaned_text,
                        &markers,
                        &[],
                        draft.thread_anchor.as_ref(),
                    )
                    .await?;

                    match streaming::decide_partial_finalize_action(
                        delivery.text.trim().is_empty(),
                        delivery.last_attachment_id.is_some(),
                    ) {
                        streaming::PartialFinalizeAction::EditDraft => {
                            let kinds = delivery.failure_kinds();
                            let any_attachment_landed = delivery.last_attachment_id.is_some();
                            if let Err(edit_err) = outbound::edit(
                                client,
                                recipient,
                                &draft.event_id,
                                &delivery.text,
                                None,
                            )
                            .await
                            {
                                ::zeroclaw_log::record!(
                                    WARN,
                                    ::zeroclaw_log::Event::new(
                                        module_path!(),
                                        ::zeroclaw_log::Action::Note
                                    )
                                    .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                                    .with_attrs(
                                        ::serde_json::json!({"edit_err": edit_err.to_string()})
                                    ),
                                    "matrix: partial finalize edit failed: ; sending cleaned text fallback"
                                );
                                let mut fallback = SendMessage::new(&delivery.text, recipient);
                                fallback.thread_ts =
                                    draft.thread_anchor.as_ref().map(|e| e.to_string());
                                match outbound::send(&self.outbox(client), &fallback).await {
                                    Ok(fallback_id) => {
                                        outbound::emit_failure_reactions(
                                            &room,
                                            &fallback_id,
                                            &kinds,
                                        )
                                        .await;
                                    }
                                    Err(send_err) if any_attachment_landed => {
                                        ::zeroclaw_log::record!(WARN, ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note).with_outcome(::zeroclaw_log::EventOutcome::Unknown).with_attrs(::serde_json::json!({"send_err": send_err.to_string()})), "matrix: partial finalize cleaned text fallback failed after attachment upload: ; suppressing error to avoid duplicate attachment retry");
                                    }
                                    Err(send_err) => {
                                        return Err(edit_err).with_context(|| {
                                            format!(
                                                "matrix: partial finalize cleaned text fallback failed: {send_err}"
                                            )
                                        });
                                    }
                                }
                            } else {
                                outbound::emit_failure_reactions(&room, &draft.event_id, &kinds)
                                    .await;
                            }
                        }
                        streaming::PartialFinalizeAction::RedactDraft => {
                            if let Err(err) = outbound::redact(
                                client,
                                recipient,
                                &draft.event_id,
                                Some("attachment-only response delivered".to_string()),
                            )
                            .await
                            {
                                ::zeroclaw_log::record!(
                                    WARN,
                                    ::zeroclaw_log::Event::new(
                                        module_path!(),
                                        ::zeroclaw_log::Action::Note
                                    )
                                    .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                                    .with_attrs(::serde_json::json!({"err": err.to_string()})),
                                    "matrix: partial finalize redaction failed after attachment-only upload: ; leaving placeholder to avoid duplicate attachment retry"
                                );
                            }
                        }
                        streaming::PartialFinalizeAction::EmptyError => {
                            ::zeroclaw_log::record!(
                                WARN,
                                ::zeroclaw_log::Event::new(
                                    module_path!(),
                                    ::zeroclaw_log::Action::Reject
                                )
                                .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                                .with_attrs(::serde_json::json!({"phase": "partial_finalize"})),
                                "matrix: empty partial draft body and no successful attachment"
                            );
                            return Err(anyhow::Error::msg(
                                "matrix: empty partial draft body and no successful attachment",
                            ));
                        }
                    }
                }
                Ok(())
            }
            MatrixStreamMode::SingleMessage => {
                let draft = {
                    let mut state = self.streaming_state.write().await;
                    streaming::take_single(&mut state, &key)
                };
                let plan = streaming::single_finalize_plan(
                    draft.is_some(),
                    self.config.stream_draft_delete,
                    !text.trim().is_empty(),
                );

                if plan.deletes_draft_first()
                    && let Some(draft) = draft.as_ref()
                {
                    // Matrix implements message deletion through redaction.
                    // Delete before the final send so the user's timeline
                    // lands on the final answer rather than a trailing
                    // "message deleted" event after it.
                    Self::redact_single_draft_before_final(
                        client,
                        recipient,
                        &draft.event_id,
                        "streaming draft replaced by final response",
                    )
                    .await;
                }

                if plan.keeps_draft()
                    && let Some(draft) = draft.as_ref()
                {
                    match streaming::single_retained_draft_action(
                        draft,
                        self.config.effective_message_max_bytes(),
                    ) {
                        streaming::SingleRetainedDraftAction::DeletePlaceholder => {
                            Self::redact_single_draft_before_final(
                                client,
                                recipient,
                                &draft.event_id,
                                "empty streaming draft removed before final response",
                            )
                            .await;
                        }
                        streaming::SingleRetainedDraftAction::Flush(visible_text) => {
                            if let Err(edit_err) = outbound::edit(
                                client,
                                recipient,
                                &draft.event_id,
                                &visible_text,
                                Some(self.config.effective_message_max_bytes()),
                            )
                            .await
                            {
                                ::zeroclaw_log::record!(
                                    WARN,
                                    ::zeroclaw_log::Event::new(
                                        module_path!(),
                                        ::zeroclaw_log::Action::Note
                                    )
                                    .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                                    .with_attrs(::serde_json::json!({"err": edit_err.to_string()})),
                                    "matrix: single-message retained draft flush failed before final send"
                                );
                                if draft.last_text == DRAFT_PLACEHOLDER {
                                    // Buffered progress is not durable until
                                    // an edit succeeds. Remove the still-
                                    // visible placeholder before sending the
                                    // final answer rather than retaining an
                                    // empty progress event.
                                    Self::redact_single_draft_before_final(
                                        client,
                                        recipient,
                                        &draft.event_id,
                                        "unpublished streaming draft removed before final response",
                                    )
                                    .await;
                                }
                                // Once a successful edit establishes a
                                // durable transcript, retention is
                                // best-effort. A stale retained draft is less
                                // harmful than suppressing the separate final
                                // Matrix answer, so final delivery proceeds.
                            }
                        }
                        streaming::SingleRetainedDraftAction::KeepCurrent => {}
                    }
                }

                if plan.sends_final() {
                    let mut msg = SendMessage::new(text, recipient);
                    msg.thread_ts = draft
                        .as_ref()
                        .and_then(|draft| draft.thread_anchor.as_ref())
                        .map(|e| e.to_string());
                    outbound::send(&self.final_outbox(client), &msg).await?;
                }
                Ok(())
            }
            MatrixStreamMode::MultiMessage => {
                // Drain the trailing paragraph (or whatever's left after the
                // last \n\n boundary) as one final message.
                let multi = {
                    let mut state = self.streaming_state.write().await;
                    streaming::take_multi(&mut state, &key)
                };
                let Some(state) = multi else {
                    return Ok(());
                };
                // The reconciled final text is built to preserve the confirmed
                // prefix byte-for-byte; remap defensively so a divergent frame
                // degrades to re-sending whole paragraphs, never a corrupt slice.
                let sent_so_far = if text
                    .as_bytes()
                    .starts_with(state.confirmed_prefix.as_bytes())
                {
                    state.confirmed_prefix.len()
                } else {
                    crate::orchestrator::remap_confirmed_offset(&state.confirmed_prefix, text)
                };
                let remainder = text
                    .get(sent_so_far..)
                    .map(str::trim)
                    .unwrap_or_default()
                    .to_string();
                if !remainder.is_empty() {
                    let mut msg = SendMessage::new(remainder, recipient);
                    msg.thread_ts = state.thread_anchor.as_ref().map(|e| e.to_string());
                    outbound::send(&self.outbox(client), &msg).await?;
                }
                Ok(())
            }
        };

        // `finalize_draft` carries no force_voice: the runtime routes those
        // through send_final instead. Errors skip this by returning early.
        if finalized.is_ok()
            && !suppress_voice
            && self.tts.is_some()
            && self.room_has_voice_peer(client, recipient).await
        {
            self.deliver_voice_note(client, recipient, text, voice_anchor)
                .await;
        }
        finalized
    }

    async fn cancel_draft(&self, recipient: &str, message_id: &str) -> Result<()> {
        let client = self.ensure_client().await?;
        let key = streaming_key(recipient, message_id)?;
        match self.config.stream_mode {
            MatrixStreamMode::Off => Ok(()),
            MatrixStreamMode::Partial => {
                let draft = {
                    let mut state = self.streaming_state.write().await;
                    streaming::take_partial(&mut state, &key)
                };
                if let Some(d) = draft {
                    let _ = outbound::redact(
                        client,
                        recipient,
                        &d.event_id,
                        Some("cancelled".to_string()),
                    )
                    .await;
                }
                Ok(())
            }
            MatrixStreamMode::SingleMessage => {
                let draft = {
                    let mut state = self.streaming_state.write().await;
                    streaming::take_single(&mut state, &key)
                };
                if let Some(draft) = draft
                    && streaming::single_cancel_deletes_draft(
                        &draft,
                        self.config.stream_draft_delete,
                    )
                {
                    let _ = outbound::redact(
                        client,
                        recipient,
                        &draft.event_id,
                        Some("cancelled".to_string()),
                    )
                    .await;
                }
                Ok(())
            }
            MatrixStreamMode::MultiMessage => {
                // Already-sent paragraphs are independent room messages and
                // are not redacted on cancel — partial output is preferable
                // to silent disappearance. Just drop our state.
                let mut state = self.streaming_state.write().await;
                streaming::take_multi(&mut state, &key);
                Ok(())
            }
        }
    }

    async fn add_reaction(&self, channel_id: &str, message_id: &str, emoji: &str) -> Result<()> {
        if !self.ack_reactions {
            return Ok(());
        }
        let client = self.ensure_client().await?;
        let event_id: OwnedEventId = message_id.parse()?;
        outbound::react(&self.outbox(client), channel_id, &event_id, emoji).await
    }

    async fn remove_reaction(&self, channel_id: &str, message_id: &str, emoji: &str) -> Result<()> {
        if !self.ack_reactions {
            return Ok(());
        }
        let client = self.ensure_client().await?;
        let event_id: OwnedEventId = message_id.parse()?;
        outbound::unreact(&self.outbox(client), channel_id, &event_id, emoji).await
    }

    async fn redact_message(
        &self,
        channel_id: &str,
        message_id: &str,
        reason: Option<String>,
    ) -> Result<()> {
        let client = self.ensure_client().await?;
        let event_id: OwnedEventId = message_id.parse()?;
        outbound::redact(client, channel_id, &event_id, reason).await
    }

    async fn create_room(&self, options: &RoomCreationOptions) -> Result<String> {
        let client = self.ensure_client().await?;
        let request = room_management::build_create_room_request(options)?;
        let room = client.create_room(request).await?;
        Ok(room.room_id().to_string())
    }

    async fn invite_user(&self, room_id: &str, user_id: &str) -> Result<()> {
        let client = self.ensure_client().await?;
        let request = room_management::build_invite_user_request(room_id, user_id)?;
        client.send(request).await?;
        Ok(())
    }

    /// Delegates to [`Self::request_approval_attributed`] and drops the
    /// provenance, so the prompt/timeout logic lives in exactly one place.
    async fn request_approval(
        &self,
        recipient: &str,
        request: &ChannelApprovalRequest,
    ) -> Result<Option<ChannelApprovalResponse>> {
        Ok(self
            .request_approval_attributed(recipient, request)
            .await?
            .map(|attributed| attributed.response))
    }

    async fn request_approval_attributed(
        &self,
        recipient: &str,
        request: &ChannelApprovalRequest,
    ) -> Result<Option<zeroclaw_api::channel::AttributedApprovalResponse>> {
        let client = self.ensure_client().await?;
        let strict_session_prompt_approval =
            zeroclaw_api::is_strict_session_prompt_approval(request);
        let room_id = client::resolve_room(client, &self.alias_cache, recipient).await?;
        let destination = room_id.to_string();
        let (tx, rx) = oneshot::channel();
        let registration = Arc::new(());
        let token = self.pending_approvals.lock().await.register(
            tx,
            destination,
            Arc::clone(&registration),
            strict_session_prompt_approval,
            approval::generate_token_default,
        )?;
        let mut guard = approval::Guard::new(
            Arc::clone(&self.pending_approvals),
            token.clone(),
            Arc::clone(&registration),
        );
        let prompt = approval::build_approval_prompt(
            &token,
            request,
            client.user_id(),
            self.config.approval_typed_instructions,
        );

        let send_msg = approval::build_prompt_message(prompt, recipient, request.thread_ts.clone());
        let send_result = if strict_session_prompt_approval {
            // The proposed text is approval data, not an outbound instruction:
            // bypass marker expansion, Markdown rendering and body truncation.
            async {
                let room =
                    outbound::resolve_joined_room(client, &self.alias_cache, recipient).await?;
                let mut content =
                    matrix_sdk::ruma::events::room::message::RoomMessageEventContent::text_plain(
                        &send_msg.content,
                    );
                if let Some(anchor) =
                    outbound::thread_anchor_from_message(&self.outbox(client), &send_msg)
                {
                    use matrix_sdk::ruma::events::{relation::Thread, room::message::Relation};
                    content.relates_to =
                        Some(Relation::Thread(Thread::plain(anchor.clone(), anchor)));
                }
                // An explicit empty mention set also disables legacy push rules
                // that could interpret proposed @room text as a notification.
                content.mentions = Some(matrix_sdk::ruma::events::Mentions::new());
                Ok(room.send(content).await?.response.event_id)
            }
            .await
        } else {
            outbound::send(&self.outbox(client), &send_msg).await
        };
        let event_id = match send_result {
            Ok(event_id) => event_id,
            Err(e) => {
                guard.remove().await;
                return Err(e);
            }
        };
        let still_live = !strict_session_prompt_approval
            && self.pending_approvals.lock().await.bind(
                &token,
                &registration,
                event_id.to_string(),
            );
        if !strict_session_prompt_approval && !still_live {
            ::zeroclaw_log::record!(
                DEBUG,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_outcome(::zeroclaw_log::EventOutcome::Success)
                    .with_attrs(::serde_json::json!({
                        "room_id": approval::bounded_log_value(room_id.as_str()),
                        "event_id": approval::bounded_log_value(event_id.as_str())
                    })),
                "matrix: approval resolved before prompt binding; skipping reactions"
            );
        }
        // Catch-up and seeding must not delay a typed answer or stretch the
        // timeout. Dropping the request cancels both alongside the decision wait.
        let seed = async {
            if !strict_session_prompt_approval {
                self.prepare_approval_reactions(
                    client, &room_id, &event_id, still_live, &send_msg, &token,
                )
                .await;
            }
            std::future::pending().await
        };

        let timeout = Duration::from_secs(self.config.approval_timeout_secs.max(1));
        let result = tokio::time::timeout(timeout, async {
            tokio::select! {
                decision = rx => decision,
                never = seed => never,
            }
        })
        .await;
        // Only the first arm is an operator decision; the other two are the
        // runtime denying because nobody replied, and must say so.
        match result {
            Ok(Ok(resp)) => {
                guard.disarm();
                Ok(Some(
                    zeroclaw_api::channel::AttributedApprovalResponse::operator(resp),
                ))
            }
            Ok(Err(_)) => {
                guard.remove().await;
                Ok(Some(
                    zeroclaw_api::channel::AttributedApprovalResponse::from_runtime(
                        ChannelApprovalResponse::Deny,
                        zeroclaw_api::channel::ApprovalSource::Unreachable,
                    ),
                ))
            }
            Err(_) => {
                guard.remove().await;
                Ok(Some(
                    zeroclaw_api::channel::AttributedApprovalResponse::from_runtime(
                        ChannelApprovalResponse::Deny,
                        zeroclaw_api::channel::ApprovalSource::TimedOut,
                    ),
                ))
            }
        }
    }
}

fn streaming_room(recipient: &str) -> Result<OwnedRoomId> {
    recipient
        .parse::<OwnedRoomId>()
        .with_context(|| format!("parse recipient room id {recipient}"))
}

fn streaming_key(recipient: &str, message_id: &str) -> Result<streaming::DraftKey> {
    streaming::draft_key(streaming_room(recipient)?, message_id)
}

// ─── tests ─────────────────────────────────────────────────────────────────
#[cfg(test)]
mod tests {
    mod strict_approval_delivery {
        use std::sync::Arc;
        use std::time::Duration;

        use matrix_sdk::ruma::{event_id, room_id};
        use matrix_sdk::test_utils::mocks::MatrixMockServer;
        use zeroclaw_api::channel::{
            ApprovalSource, Channel, ChannelApprovalRequest, ChannelApprovalResponse,
        };
        use zeroclaw_config::schema::MatrixConfig;

        use super::super::MatrixChannel;

        /// A refused SDK send releases the pending token rather than parking it.
        #[tokio::test]
        async fn strict_preview_send_failure_removes_pending() {
            use wiremock::matchers::{method, path_regex};
            use wiremock::{Mock, ResponseTemplate};

            let matrix = MatrixMockServer::new().await;
            let client = matrix.client_builder().build().await;
            matrix.mock_room_state_encryption().plain().mount().await;
            let room_id = room_id!("!approval:localhost");
            matrix.sync_joined_room(&client, room_id).await;
            Mock::given(method("PUT"))
                .and(path_regex(r"/send/m\.room\.message/"))
                .respond_with(ResponseTemplate::new(400).set_body_json(
                    serde_json::json!({"errcode": "M_BAD_JSON", "error": "synthetic rejection"}),
                ))
                .expect(1)
                .mount(matrix.server())
                .await;
            let workspace = tempfile::TempDir::new().expect("synthetic workspace");
            let channel = MatrixChannel::new(
                MatrixConfig {
                    homeserver: matrix.server().uri(),
                    access_token: Some("test-token".into()),
                    ..MatrixConfig::default()
                },
                "approval-test",
                Arc::new(Vec::new),
                workspace.path().to_path_buf(),
            )
            .expect("Matrix channel");
            assert!(channel.client.set(client).is_ok());
            let request = ChannelApprovalRequest {
                tool_name: "session_prompt_set".into(),
                arguments_summary: "[FILE:report.txt]".into(),
                raw_arguments: None,
                position: None,
                thread_ts: None,
                strict_session_prompt_approval: true,
            };
            assert!(
                tokio::time::timeout(
                    Duration::from_secs(10),
                    channel.request_approval_attributed(room_id.as_str(), &request),
                )
                .await
                .expect("bounded delivery")
                .is_err()
            );
            assert!(channel.pending_approvals.lock().await.pending.is_empty());
        }

        /// Real SDK delivery must leave proposed file/media markers visible,
        /// without uploading workspace data before the operator decides.
        #[tokio::test]
        async fn strict_preview_is_literal_and_never_expands_attachments() {
            let matrix = MatrixMockServer::new().await;
            let client = matrix.client_builder().build().await;
            matrix.mock_room_state_encryption().plain().mount().await;
            let room_id = room_id!("!approval:localhost");
            matrix.sync_joined_room(&client, room_id).await;
            matrix
                .mock_room_send()
                .ok(event_id!("$approval"))
                .expect(1)
                .mount()
                .await;

            let workspace = tempfile::TempDir::new().expect("synthetic workspace");
            std::fs::write(workspace.path().join("report.txt"), "private-test-report")
                .expect("synthetic attachment");
            let channel = MatrixChannel::new(
                MatrixConfig {
                    homeserver: matrix.server().uri(),
                    access_token: Some("test-token".into()),
                    approval_timeout_secs: 1,
                    ..MatrixConfig::default()
                },
                "approval-test",
                Arc::new(Vec::new),
                workspace.path().to_path_buf(),
            )
            .expect("Matrix channel")
            .with_workspace_dir(workspace.path().to_path_buf());
            assert!(channel.client.set(client).is_ok());
            let marker_host = wiremock::MockServer::start().await;
            let summary = format!(
                "content_escaped: \"[FILE:report.txt] [image:{}/x.png] **literal** @room <b>text</b>\"",
                marker_host.uri()
            );
            let request = ChannelApprovalRequest {
                tool_name: "session_prompt_set".into(),
                arguments_summary: summary.clone(),
                raw_arguments: None,
                position: None,
                thread_ts: None,
                strict_session_prompt_approval: true,
            };

            let response = tokio::time::timeout(
                Duration::from_secs(10),
                channel.request_approval_attributed(room_id.as_str(), &request),
            )
            .await
            .expect("bounded approval delivery")
            .expect("literal send")
            .expect("timeout decision");
            assert_eq!(response.response, ChannelApprovalResponse::Deny);
            assert_eq!(response.source, ApprovalSource::TimedOut);
            assert!(channel.pending_approvals.lock().await.pending.is_empty());

            let requests = matrix
                .server()
                .received_requests()
                .await
                .expect("HTTP requests");
            let sends: Vec<_> = requests
                .iter()
                .filter(|request| request.url.path().contains("/send/m.room.message/"))
                .collect();
            assert_eq!(sends.len(), 1);
            let body: serde_json::Value = sends[0].body_json().expect("message event");
            assert_eq!(body["msgtype"], "m.text");
            assert!(body["body"].as_str().expect("text body").contains(&summary));
            assert!(body.get("formatted_body").is_none());
            assert!(body.get("format").is_none());
            assert_eq!(body["m.mentions"], serde_json::json!({}));
            assert!(
                requests
                    .iter()
                    .all(|request| !(request.url.path().contains("/media/")
                        && request.url.path().contains("/upload"))),
                "unexpected media upload endpoints: {:?}",
                requests
                    .iter()
                    .map(|request| request.url.path())
                    .collect::<Vec<_>>()
            );
            assert!(
                marker_host
                    .received_requests()
                    .await
                    .expect("marker requests")
                    .is_empty()
            );
            assert!(sends.iter().all(|request| request.method == "PUT"));
        }
    }

    /// Regression: Matrix
    /// streams paragraphs via `update_draft` and does NOT implement the
    /// `flush_draft_turn` narration contract, so it must NOT opt into the
    /// orchestrator's narration-policy + flush-barrier path. Otherwise outbound
    /// hooks fire on phantom flushes that deliver nothing while Matrix's real
    /// paragraph sends bypass the policy. `supports_multi_message_streaming` stays
    /// true (its own paragraph streaming); only the turn-flush capability is off.
    #[test]
    fn matrix_does_not_opt_into_turn_flush_narration() {
        use super::MatrixChannel;
        use std::sync::Arc;
        use zeroclaw_api::channel::Channel;
        use zeroclaw_config::schema::{MatrixConfig, MatrixStreamMode};

        let config = MatrixConfig {
            homeserver: "https://matrix.example".to_string(),
            access_token: Some("token".to_string()),
            stream_mode: MatrixStreamMode::MultiMessage,
            ..MatrixConfig::default()
        };
        let ch = MatrixChannel::new(
            config,
            "alias",
            Arc::new(Vec::<String>::new),
            std::env::temp_dir(),
        )
        .expect("matrix channel constructs from valid config");

        assert!(
            ch.supports_multi_message_streaming(),
            "Matrix still streams paragraphs in multi_message mode"
        );
        assert!(
            !ch.supports_turn_flush_narration(),
            "Matrix must not run the orchestrator narration-policy path on phantom flushes"
        );
    }

    mod voice_reply_delivery {
        use std::sync::Arc;

        use matrix_sdk::config::SyncSettings;
        use matrix_sdk::ruma::{owned_room_id, owned_user_id};
        use tempfile::TempDir;
        use wiremock::matchers::{body_partial_json, method, path, path_regex};
        use wiremock::{Mock, MockServer, ResponseTemplate};
        use zeroclaw_api::channel::{Channel, SendMessage};
        use zeroclaw_config::schema::{
            AliasedAgentConfig, Config, MatrixConfig, OpenAITtsProviderConfig, TtsProviderConfig,
        };

        use super::super::MatrixChannel;

        /// Opus is the OpenAI family default, so `synthesize_opus` returns the
        /// provider bytes unchanged and no `ffmpeg` transcode is attempted.
        const OPUS_BYTES: &[u8] = b"OggS-fake-opus-payload";

        async fn homeserver_with_room(room: &str) -> MockServer {
            let server = MockServer::start().await;
            Mock::given(method("GET"))
                .and(path_regex(r"^/_matrix/client/versions$"))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "versions": ["r0.6.0", "v1.1", "v1.2", "v1.3", "v1.4", "v1.5"],
                    "unstable_features": {}
                })))
                .mount(&server)
                .await;
            Mock::given(method("GET"))
                .and(path_regex(
                    r"^/_matrix/client/(v3|r0)/user/.*/account_data/m\.secret_storage\.default_key$",
                ))
                .respond_with(ResponseTemplate::new(404).set_body_json(serde_json::json!({
                    "errcode": "M_NOT_FOUND", "error": "not found"
                })))
                .mount(&server)
                .await;
            Mock::given(method("POST"))
                .and(path_regex(r"^/_matrix/client/(v3|r0)/keys/(upload|query)$"))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "one_time_key_counts": {}, "device_keys": {}
                })))
                .mount(&server)
                .await;
            Mock::given(method("GET"))
                .and(path_regex(r"^/_matrix/client/(v3|r0)/sync$"))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "next_batch": "s1",
                    "rooms": { "join": { room: {
                        "state": { "events": [] },
                        "timeline": { "limited": false, "prev_batch": "t0", "events": [] }
                    }}}
                })))
                .mount(&server)
                .await;
            Mock::given(method("GET"))
                .and(path_regex(
                    r"^/_matrix/client/(v3|r0)/rooms/.*/state/m\.room\.encryption/?$",
                ))
                .respond_with(ResponseTemplate::new(404).set_body_json(serde_json::json!({
                    "errcode": "M_NOT_FOUND", "error": "room is not encrypted"
                })))
                .mount(&server)
                .await;
            // The SDK reads the media config before any upload.
            Mock::given(method("GET"))
                .and(path_regex(r"^/_matrix/media/(v3|r0)/config$"))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "m.upload.size": 10_000_000
                })))
                .mount(&server)
                .await;
            server
        }

        /// A voice group names users, so deciding whether a room should be
        /// voiced costs a member lookup. Proactive sends (cron announces) have
        /// no inbound sender, so this is the only identity available to them.
        async fn mount_room_members(server: &MockServer, room: &str, members: &[&str]) {
            let chunk: Vec<serde_json::Value> = members
                .iter()
                .enumerate()
                .map(|(i, user)| {
                    serde_json::json!({
                        "type": "m.room.member",
                        "sender": user,
                        "state_key": user,
                        "event_id": format!("$member{i}:server"),
                        "origin_server_ts": 0,
                        "room_id": room,
                        "content": { "membership": "join" }
                    })
                })
                .collect();
            Mock::given(method("GET"))
                .and(path_regex(r"^/_matrix/client/(v3|r0)/rooms/.*/members$"))
                .respond_with(
                    ResponseTemplate::new(200).set_body_json(serde_json::json!({"chunk": chunk})),
                )
                .mount(server)
                .await;
        }

        async fn tts_endpoint() -> MockServer {
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .and(path("/v1/audio/speech"))
                .respond_with(ResponseTemplate::new(200).set_body_bytes(OPUS_BYTES))
                .mount(&server)
                .await;
            server
        }

        fn config_with_tts(uri: String) -> Config {
            let mut config = Config::default();
            config.tts.enabled = true;
            config.providers.tts.openai.insert(
                "local".to_string(),
                OpenAITtsProviderConfig {
                    base: TtsProviderConfig {
                        api_key: Some("test-key".to_string()),
                        model: Some("tts-1".to_string()),
                        uri: Some(uri),
                        response_format: Some("opus".to_string()),
                        ..TtsProviderConfig::default()
                    },
                },
            );
            config.agents.insert(
                "default".to_string(),
                AliasedAgentConfig {
                    tts_provider: "openai.local".into(),
                    ..AliasedAgentConfig::default()
                },
            );
            config
        }

        async fn channel_for(
            homeserver: &MockServer,
            tts_config: Config,
            voice_peers: Vec<String>,
            state_dir: &TempDir,
        ) -> MatrixChannel {
            let matrix_config = MatrixConfig {
                homeserver: homeserver.uri(),
                access_token: Some("secret-token".to_string()),
                user_id: Some(owned_user_id!("@bot:server").to_string()),
                device_id: Some("DEVICE".to_string()),
                reply_in_thread: false,
                ack_reactions: Some(false),
                ..MatrixConfig::default()
            };
            let tts_config = Arc::new(tts_config);
            MatrixChannel::new(
                matrix_config,
                "voice",
                Arc::new(Vec::new),
                state_dir.path().to_path_buf(),
            )
            .expect("matrix channel")
            .with_voice_peer_resolver(Arc::new(move || voice_peers.clone()))
            .with_tts_manager_factory(move || {
                if !tts_config.tts.enabled {
                    return None;
                }
                Some(zeroclaw_providers::tts::TtsManager::from_config_for_agent(
                    &tts_config,
                    Some("default"),
                ))
            })
        }

        /// A voice group lists Matrix users (`@user:server`); the reply is
        /// addressed to a room. Before this was a literal comparison of the two,
        /// so a correctly configured group never voiced anything.
        #[tokio::test]
        async fn a_room_holding_a_voice_peer_receives_both_a_voice_note_and_the_text_reply() {
            let room_id = owned_room_id!("!room:server");
            let homeserver = homeserver_with_room(room_id.as_str()).await;
            mount_room_members(&homeserver, room_id.as_str(), &["@alice:server"]).await;
            let tts = tts_endpoint().await;

            Mock::given(method("PUT"))
                .and(path_regex(
                    r"^/_matrix/client/(v3|r0)/rooms/.*/send/m\.room\.message/.*$",
                ))
                .and(body_partial_json(serde_json::json!({"msgtype": "m.text"})))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "event_id": "$text:server"
                })))
                .expect(1)
                .mount(&homeserver)
                .await;
            Mock::given(method("POST"))
                .and(path_regex(r"^.*/upload$"))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "content_uri": "mxc://server/voice"
                })))
                .expect(1)
                .mount(&homeserver)
                .await;
            Mock::given(method("PUT"))
                .and(path_regex(
                    r"^/_matrix/client/(v3|r0)/rooms/.*/send/m\.room\.message/.*$",
                ))
                .and(body_partial_json(serde_json::json!({
                    "msgtype": "m.audio",
                    "org.matrix.msc3245.voice": {}
                })))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "event_id": "$voice:server"
                })))
                .expect(1)
                .mount(&homeserver)
                .await;

            let state_dir = TempDir::new().expect("temp state dir");
            let channel = channel_for(
                &homeserver,
                config_with_tts(format!("{}/v1/audio/speech", tts.uri())),
                vec!["@alice:server".to_string()],
                &state_dir,
            )
            .await;

            let client = channel.ensure_client().await.expect("matrix client");
            client
                .sync_once(SyncSettings::default())
                .await
                .expect("mock sync populates the joined room");

            channel
                .send_final(&SendMessage::new("spoken reply", room_id.as_str()))
                .await
                .expect("text reply is delivered");

            // Mock `.expect(1)` assertions verify on drop: the text message,
            // the media upload and the MSC3245 voice event must each land once.
            assert_eq!(
                tts.received_requests().await.map(|r| r.len()),
                Some(1),
                "the TTS endpoint must be asked to synthesize exactly once"
            );
        }

        /// With inline attachments off, a marker naming a real workspace file
        /// reaches the room as literal text and nothing is uploaded.
        #[tokio::test]
        async fn a_message_without_inline_attachments_sends_its_marker_as_text() {
            let room_id = owned_room_id!("!room:server");
            let homeserver = homeserver_with_room(room_id.as_str()).await;
            mount_room_members(&homeserver, room_id.as_str(), &["@alice:server"]).await;

            Mock::given(method("PUT"))
                .and(path_regex(
                    r"^/_matrix/client/(v3|r0)/rooms/.*/send/m\.room\.message/.*$",
                ))
                .and(body_partial_json(serde_json::json!({
                    "msgtype": "m.text",
                    "body": "see [image:a.png]"
                })))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "event_id": "$text:server"
                })))
                .expect(1)
                .mount(&homeserver)
                .await;
            Mock::given(method("POST"))
                .and(path_regex(r"^.*/upload$"))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "content_uri": "mxc://server/image"
                })))
                .expect(0)
                .mount(&homeserver)
                .await;

            let state_dir = TempDir::new().expect("temp state dir");
            let workspace = TempDir::new().expect("temp workspace");
            std::fs::write(workspace.path().join("a.png"), b"\x89PNG\r\n\x1a\n")
                .expect("write workspace image");
            let channel = channel_for(&homeserver, Config::default(), Vec::new(), &state_dir)
                .await
                .with_workspace_dir(workspace.path().to_path_buf());

            let client = channel.ensure_client().await.expect("matrix client");
            client
                .sync_once(SyncSettings::default())
                .await
                .expect("mock sync populates the joined room");

            channel
                .send(
                    &SendMessage::new("see [image:a.png]", room_id.as_str())
                        .with_inline_attachments(false),
                )
                .await
                .expect("text is delivered");

            // Mock `.expect` assertions verify on drop: one text event with
            // the marker in its body and no media upload.
        }

        /// The event wrapper was always encrypted by `send_raw`; the audio was
        /// not. Uploading the synthesized bytes in the clear hands the
        /// homeserver a playable copy of an otherwise encrypted reply, so the
        /// bytes that leave this process must not be the Opus payload.
        #[tokio::test]
        async fn an_encrypted_room_never_uploads_the_audio_in_the_clear() {
            let room_id = owned_room_id!("!room:server");
            let homeserver = homeserver_with_room(room_id.as_str()).await;
            mount_room_members(&homeserver, room_id.as_str(), &["@alice:server"]).await;
            // The shared fixture answers this route with "not encrypted"; a
            // higher priority (lower number) overrides it for this room only.
            // Everything else about the fixture is unchanged.
            Mock::given(method("GET"))
                .and(path_regex(
                    r"^/_matrix/client/(v3|r0)/rooms/.*/state/m\.room\.encryption/?$",
                ))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "algorithm": "m.megolm.v1.aes-sha2"
                })))
                .with_priority(1)
                .mount(&homeserver)
                .await;
            let tts = tts_endpoint().await;

            Mock::given(method("PUT"))
                .and(path_regex(
                    r"^/_matrix/client/(v3|r0)/rooms/.*/send/m\.room\.(message|encrypted)/.*$",
                ))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "event_id": "$sent:server"
                })))
                .mount(&homeserver)
                .await;
            Mock::given(method("POST"))
                .and(path_regex(r"^.*/upload$"))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "content_uri": "mxc://server/voice"
                })))
                .mount(&homeserver)
                .await;
            // Megolm key sharing runs before the event send. Answering these
            // keeps the test on its first attempt instead of retry backoff.
            Mock::given(method("POST"))
                .and(path_regex(r"^/_matrix/client/(v3|r0)/keys/claim$"))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "failures": {}, "one_time_keys": {}
                })))
                .mount(&homeserver)
                .await;
            Mock::given(method("PUT"))
                .and(path_regex(r"^/_matrix/client/(v3|r0)/sendToDevice/.*$"))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({})))
                .mount(&homeserver)
                .await;

            let state_dir = TempDir::new().expect("temp state dir");
            let channel = channel_for(
                &homeserver,
                config_with_tts(format!("{}/v1/audio/speech", tts.uri())),
                vec!["@alice:server".to_string()],
                &state_dir,
            )
            .await;

            let client = channel.ensure_client().await.expect("matrix client");
            client
                .sync_once(SyncSettings::default())
                .await
                .expect("mock sync populates the joined room");

            channel
                .send_final(&SendMessage::new("spoken reply", room_id.as_str()))
                .await
                .expect("text reply is delivered");

            let requests = homeserver.received_requests().await.unwrap_or_default();
            let uploads: Vec<Vec<u8>> = requests
                .iter()
                .filter(|r| r.url.path().ends_with("/upload"))
                .map(|r| r.body.clone())
                .collect();
            assert!(
                requests
                    .iter()
                    .all(|r| !r.url.path().contains("/send/m.room.message/")),
                "an encrypted room must carry no plaintext room message"
            );
            assert!(
                requests
                    .iter()
                    .any(|r| r.url.path().contains("/send/m.room.encrypted/")),
                "the voice note and its text reply are sent as encrypted events"
            );
            assert!(
                !uploads.is_empty(),
                "the voice note is still uploaded in an encrypted room"
            );
            for body in &uploads {
                assert_ne!(
                    body.as_slice(),
                    OPUS_BYTES,
                    "the synthesized audio must not reach the homeserver verbatim"
                );
                assert!(
                    !body.starts_with(b"OggS"),
                    "ciphertext must not carry the Ogg container magic: {:?}",
                    &body[..body.len().min(8)]
                );
            }
        }

        #[tokio::test]
        async fn suppressed_voice_delivers_text_without_synthesizing() {
            let room_id = owned_room_id!("!room:server");
            let homeserver = homeserver_with_room(room_id.as_str()).await;
            let tts = tts_endpoint().await;

            Mock::given(method("PUT"))
                .and(path_regex(
                    r"^/_matrix/client/(v3|r0)/rooms/.*/send/m\.room\.message/.*$",
                ))
                .and(body_partial_json(serde_json::json!({"msgtype": "m.text"})))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "event_id": "$text:server"
                })))
                .expect(1)
                .mount(&homeserver)
                .await;

            let state_dir = TempDir::new().expect("temp state dir");
            let channel = channel_for(
                &homeserver,
                config_with_tts(format!("{}/v1/audio/speech", tts.uri())),
                vec![room_id.to_string()],
                &state_dir,
            )
            .await;
            let client = channel.ensure_client().await.expect("matrix client");
            client
                .sync_once(SyncSettings::default())
                .await
                .expect("mock sync populates the joined room");

            channel
                .send_final(&SendMessage::new("error notice", room_id.as_str()).suppress_voice())
                .await
                .expect("text reply is delivered");

            assert_eq!(
                tts.received_requests().await.map(|r| r.len()),
                Some(0),
                "suppress_voice must not reach the synthesizer"
            );
        }

        /// Delivery-level regression: a non-member sender's reply must stay
        /// text-only even in a room that also holds a voice-group member.
        /// Before the fix, the orchestrator's no-`send_via` reply arm kept
        /// only the positive sender verdict (`force_voice`); a negative
        /// verdict collapsed to `force_voice = false` with no
        /// `suppress_voice` override, so `should_voice` fell back to
        /// `room_has_voice_peer` and voiced the reply anyway because the
        /// room's *other* occupant, `@alice:server`, was a voice peer.
        ///
        /// Drives the real production mapping
        /// (`orchestrator::voice_override_from_sender_verdict`) — not a
        /// hand-rolled stand-in — with the tri-state a non-member sender like
        /// `@bob:server` actually gets (`Some(false)`, asserted separately in
        /// `orchestrator::tests::matrix_voice_group_member_gets_a_voiced_reply_by_user_id`),
        /// so this test is tied to that mapping and fails to build without
        /// it. `matrix.rs`'s own `suppress_voice` handling predates the fix
        /// and would pass this scenario either way, which is why the room
        /// membership and the mapping call both have to be present here
        /// rather than hand-constructing an already-suppressed `SendMessage`.
        #[tokio::test]
        async fn a_non_member_senders_reply_stays_text_only_in_a_room_with_a_voice_peer() {
            let room_id = owned_room_id!("!room:server");
            let homeserver = homeserver_with_room(room_id.as_str()).await;
            mount_room_members(
                &homeserver,
                room_id.as_str(),
                &["@alice:server", "@bob:server"],
            )
            .await;
            let tts = tts_endpoint().await;

            Mock::given(method("PUT"))
                .and(path_regex(
                    r"^/_matrix/client/(v3|r0)/rooms/.*/send/m\.room\.message/.*$",
                ))
                .and(body_partial_json(serde_json::json!({"msgtype": "m.text"})))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "event_id": "$text:server"
                })))
                .expect(1)
                .mount(&homeserver)
                .await;
            // Alice being a voice peer in this room must not matter for
            // Bob's reply: nothing may ever be uploaded for it.
            Mock::given(method("POST"))
                .and(path_regex(r"^.*/upload$"))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "content_uri": "mxc://server/voice"
                })))
                .expect(0)
                .mount(&homeserver)
                .await;

            let state_dir = TempDir::new().expect("temp state dir");
            let channel = channel_for(
                &homeserver,
                config_with_tts(format!("{}/v1/audio/speech", tts.uri())),
                vec!["@alice:server".to_string()],
                &state_dir,
            )
            .await;
            let client = channel.ensure_client().await.expect("matrix client");
            client
                .sync_once(SyncSettings::default())
                .await
                .expect("mock sync populates the joined room");

            let (suppress, force_voice) =
                crate::orchestrator::voice_override_from_sender_verdict(Some(false));
            assert_eq!(
                (suppress, force_voice),
                (Some(true), false),
                "sanity-check the mapping this test depends on"
            );

            let mut send_msg = SendMessage::new("reply to bob", room_id.as_str());
            if suppress.unwrap_or(false) {
                send_msg = send_msg.suppress_voice();
            } else if force_voice {
                send_msg = send_msg.force_voice();
            }

            channel
                .send_final(&send_msg)
                .await
                .expect("text reply is delivered");

            assert_eq!(
                tts.received_requests().await.map(|r| r.len()),
                Some(0),
                "a non-member sender's reply must never be synthesized, even \
                 though the room also holds voice-group member @alice:server"
            );
        }

        /// Same regression as above, for the streaming-finalization path:
        /// `finalize_draft`'s shared voice-note gate (after the
        /// per-`stream_mode` branch) must also honor the mapped
        /// `suppress_voice` rather than falling back to room membership.
        /// `MatrixStreamMode::Off` (the channel default here) makes the
        /// per-mode branch a no-op, so this needs no live draft — it
        /// exercises exactly the shared gate at issue.
        #[tokio::test]
        async fn finalize_draft_keeps_a_non_member_senders_reply_text_only() {
            let room_id = owned_room_id!("!room:server");
            let homeserver = homeserver_with_room(room_id.as_str()).await;
            mount_room_members(
                &homeserver,
                room_id.as_str(),
                &["@alice:server", "@bob:server"],
            )
            .await;
            let tts = tts_endpoint().await;

            Mock::given(method("POST"))
                .and(path_regex(r"^.*/upload$"))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "content_uri": "mxc://server/voice"
                })))
                .expect(0)
                .mount(&homeserver)
                .await;

            let state_dir = TempDir::new().expect("temp state dir");
            let channel = channel_for(
                &homeserver,
                config_with_tts(format!("{}/v1/audio/speech", tts.uri())),
                vec!["@alice:server".to_string()],
                &state_dir,
            )
            .await;
            let client = channel.ensure_client().await.expect("matrix client");
            client
                .sync_once(SyncSettings::default())
                .await
                .expect("mock sync populates the joined room");

            let (suppress, _force_voice) =
                crate::orchestrator::voice_override_from_sender_verdict(Some(false));

            channel
                .finalize_draft(
                    room_id.as_str(),
                    "draft-1",
                    "reply to bob",
                    suppress.unwrap_or(false),
                )
                .await
                .expect("finalize_draft succeeds with no live draft in Off stream mode");

            assert_eq!(
                tts.received_requests().await.map(|r| r.len()),
                Some(0),
                "streaming finalization must also treat a non-member sender's \
                 negative verdict as authoritative, even though the room \
                 holds voice-group member @alice:server"
            );
        }

        #[tokio::test]
        async fn synthesis_failure_still_delivers_the_text_reply() {
            let room_id = owned_room_id!("!room:server");
            let homeserver = homeserver_with_room(room_id.as_str()).await;
            // The member list has to answer, or the voice gate fails closed
            // before synthesis is ever reached and this asserts nothing.
            mount_room_members(&homeserver, room_id.as_str(), &["@alice:server"]).await;
            // No /v1/audio/speech route mounted: synthesis fails.
            let tts = MockServer::start().await;

            Mock::given(method("PUT"))
                .and(path_regex(
                    r"^/_matrix/client/(v3|r0)/rooms/.*/send/m\.room\.message/.*$",
                ))
                .and(body_partial_json(serde_json::json!({"msgtype": "m.text"})))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "event_id": "$text:server"
                })))
                .expect(1)
                .mount(&homeserver)
                .await;
            // Nothing to upload when there is no audio.
            Mock::given(method("POST"))
                .and(path_regex(r"^.*/upload$"))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "content_uri": "mxc://server/never"
                })))
                .expect(0)
                .mount(&homeserver)
                .await;

            let state_dir = TempDir::new().expect("temp state dir");
            let channel = channel_for(
                &homeserver,
                config_with_tts(format!("{}/v1/audio/speech", tts.uri())),
                vec!["@alice:server".to_string()],
                &state_dir,
            )
            .await;
            let client = channel.ensure_client().await.expect("matrix client");
            client
                .sync_once(SyncSettings::default())
                .await
                .expect("mock sync populates the joined room");

            channel
                .send_final(&SendMessage::new("spoken reply", room_id.as_str()))
                .await
                .expect("a TTS failure must not fail the text reply");

            assert!(
                !tts.received_requests()
                    .await
                    .expect("wiremock records requests")
                    .is_empty(),
                "synthesis has to be attempted for its failure to be the thing under test"
            );
        }

        /// The voice gate asks the homeserver who is in the room. When that
        /// question cannot be answered, the room is not voiced: a shared room
        /// is the wrong place to guess, and the text reply carries the answer
        /// either way.
        #[tokio::test]
        async fn an_unanswerable_member_list_never_voices_the_room() {
            let room_id = owned_room_id!("!room:server");
            let homeserver = homeserver_with_room(room_id.as_str()).await;
            Mock::given(method("GET"))
                .and(path_regex(r"^/_matrix/client/(v3|r0)/rooms/.*/members$"))
                .respond_with(ResponseTemplate::new(500))
                .mount(&homeserver)
                .await;
            // Synthesis would succeed if it were reached, so a voice note here
            // would mean the gate opened on an unverified room.
            let tts = tts_endpoint().await;

            Mock::given(method("PUT"))
                .and(path_regex(
                    r"^/_matrix/client/(v3|r0)/rooms/.*/send/m\.room\.message/.*$",
                ))
                .and(body_partial_json(serde_json::json!({"msgtype": "m.text"})))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "event_id": "$text:server"
                })))
                .expect(1)
                .mount(&homeserver)
                .await;
            Mock::given(method("POST"))
                .and(path_regex(r"^.*/upload$"))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "content_uri": "mxc://server/never"
                })))
                .expect(0)
                .mount(&homeserver)
                .await;

            let state_dir = TempDir::new().expect("temp state dir");
            let channel = channel_for(
                &homeserver,
                config_with_tts(format!("{}/v1/audio/speech", tts.uri())),
                vec!["@alice:server".to_string()],
                &state_dir,
            )
            .await;
            let client = channel.ensure_client().await.expect("matrix client");
            client
                .sync_once(SyncSettings::default())
                .await
                .expect("mock sync populates the joined room");

            channel
                .send_final(&SendMessage::new("spoken reply", room_id.as_str()))
                .await
                .expect("an unreachable member list must not fail the text reply");

            assert!(
                tts.received_requests()
                    .await
                    .expect("wiremock records requests")
                    .is_empty(),
                "a room whose membership could not be read must not be synthesized for"
            );
        }
    }

    mod voice_reply_gate {
        use super::super::{
            MatrixChannel,
            allowlist::{voice_peer_matches, voice_peers_verdict},
        };
        use std::sync::Arc;
        use zeroclaw_api::channel::SendMessage;
        use zeroclaw_config::schema::MatrixConfig;

        const ROOM: &str = "!room:localhost";
        const PEER: &str = "@alice:localhost";

        fn matrix_config(reply_in_thread: bool) -> MatrixConfig {
            MatrixConfig {
                homeserver: "http://127.0.0.1:8008".to_string(),
                access_token: Some("test-token".to_string()),
                reply_in_thread,
                ..MatrixConfig::default()
            }
        }

        /// `tts_wired` mirrors the orchestrator having installed a resolver at
        /// all, independent of whether TTS is enabled right now.
        fn channel(voice_peers: Vec<String>, tts_wired: bool) -> MatrixChannel {
            let channel = MatrixChannel::new(
                matrix_config(false),
                "default",
                Arc::new(Vec::new),
                std::env::temp_dir(),
            )
            .expect("fixture Matrix config is valid");
            let channel = channel.with_voice_peer_resolver(Arc::new(move || voice_peers.clone()));
            if tts_wired {
                channel.with_tts_manager_factory(|| None)
            } else {
                channel
            }
        }

        // ── the half that needs no homeserver ──────────────────────────────

        #[test]
        fn force_voice_reaches_a_text_default_peer() {
            let channel = channel(Vec::new(), true);
            assert_eq!(
                channel.voice_intent(&SendMessage::new("hello", ROOM).force_voice()),
                Some(true)
            );
        }

        #[test]
        fn suppress_voice_beats_force_voice() {
            let channel = channel(Vec::new(), true);
            let message = SendMessage::new("hello", ROOM)
                .force_voice()
                .suppress_voice();
            assert_eq!(channel.voice_intent(&message), Some(false));
        }

        #[test]
        fn suppress_voice_beats_a_voice_peer() {
            let channel = channel(vec![PEER.to_string()], true);
            assert_eq!(
                channel.voice_intent(&SendMessage::new("hello", ROOM).suppress_voice()),
                Some(false)
            );
        }

        #[test]
        fn without_a_tts_resolver_nothing_is_voiced() {
            // The channel runtime never installed one, so the channel has no
            // way to synthesize regardless of configuration.
            let channel = channel(vec![PEER.to_string()], false);
            assert_eq!(
                channel.voice_intent(&SendMessage::new("hello", ROOM)),
                Some(false)
            );
            assert_eq!(
                channel.voice_intent(&SendMessage::new("hello", ROOM).force_voice()),
                Some(false)
            );
        }

        #[test]
        fn an_ordinary_reply_defers_to_the_room() {
            // Nothing about the message settles it, so the target room's
            // membership has to be consulted.
            let channel = channel(vec![PEER.to_string()], true);
            assert_eq!(channel.voice_intent(&SendMessage::new("hello", ROOM)), None);
        }

        // ── the room verdict that avoids a homeserver round-trip ───────────

        #[test]
        fn no_configured_voice_peers_voices_nobody() {
            assert_eq!(voice_peers_verdict(&[]), Some(false));
        }

        #[test]
        fn wildcard_voices_every_room_without_asking_for_members() {
            // The literal comparison this replaces never matched `"*"` against
            // a room id, so a wildcard voice group was silently inert.
            assert_eq!(voice_peers_verdict(&["*".to_string()]), Some(true));
            assert_eq!(
                voice_peers_verdict(&[PEER.to_string(), "*".to_string()]),
                Some(true)
            );
        }

        #[test]
        fn named_peers_require_the_member_list() {
            // A user ID cannot be compared with a room id, so membership is
            // the only thing that can answer this.
            assert_eq!(voice_peers_verdict(&[PEER.to_string()]), None);
        }

        #[test]
        fn membership_matching_accepts_the_same_shapes_the_runtime_does() {
            // The runtime normalizes an inbound sender with
            // `normalize_peer_username`, which strips a leading `@` and
            // lowercases. Membership matching has to agree, or a group written
            // without the `@` voices ordinary replies and silently drops
            // proactive ones.
            assert!(voice_peer_matches(PEER, PEER));
            assert!(voice_peer_matches("alice:localhost", PEER));
            assert!(voice_peer_matches("@ALICE:LOCALHOST", PEER));
            assert!(!voice_peer_matches("@bob:localhost", PEER));
            assert!(
                !voice_peer_matches(ROOM, PEER),
                "a room id is not a peer identity on either side"
            );
        }

        #[test]
        fn voice_peers_resolve_per_call_not_at_construction() {
            // Peer groups are reloadable; a cached list would go stale.
            let peers = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
            let read = Arc::clone(&peers);
            let channel = MatrixChannel::new(
                matrix_config(false),
                "default",
                Arc::new(Vec::new),
                std::env::temp_dir(),
            )
            .expect("fixture Matrix config is valid")
            .with_tts_manager_factory(|| None)
            .with_voice_peer_resolver(Arc::new(move || {
                read.lock().map(|p| p.clone()).unwrap_or_default()
            }));

            assert_eq!(voice_peers_verdict(&(channel.voice_peers)()), Some(false));
            if let Ok(mut p) = peers.lock() {
                p.push("*".to_string());
            }
            assert_eq!(voice_peers_verdict(&(channel.voice_peers)()), Some(true));
        }

        #[test]
        fn thread_anchor_follows_reply_in_thread() {
            let threaded = MatrixChannel::new(
                matrix_config(true),
                "default",
                Arc::new(Vec::new),
                std::env::temp_dir(),
            )
            .expect("fixture Matrix config is valid");
            let mut message = SendMessage::new("hello", ROOM);
            message.thread_ts = Some("$anchor:localhost".to_string());
            assert!(threaded.voice_thread_anchor(&message).is_some());

            let flat = channel(Vec::new(), true);
            assert!(
                flat.voice_thread_anchor(&message).is_none(),
                "reply_in_thread = false must keep the voice note out of a thread"
            );
        }
    }

    mod transcription_provider_resolution {
        use super::super::build_transcription_manager;
        use zeroclaw_config::schema::{
            AliasedAgentConfig, Config, LocalWhisperConfig,
            LocalWhisperTranscriptionProviderConfig, TranscriptionConfig,
        };

        fn local_whisper_config(url: &str) -> LocalWhisperConfig {
            LocalWhisperConfig {
                model: None,
                url: url.to_string(),
                bearer_token: Some("test-token".to_string()),
                max_audio_bytes: 10 * 1024 * 1024,
                timeout_secs: 30,
            }
        }

        fn with_transcription(transcription: TranscriptionConfig) -> Config {
            Config {
                transcription,
                ..Config::default()
            }
        }

        /// A typed `[providers.transcription.local_whisper.stoa]` entry plus the
        /// owning agent's `transcription_provider`, and no legacy provider.
        fn typed_config() -> Config {
            let mut config = with_transcription(TranscriptionConfig {
                enabled: true,
                ..TranscriptionConfig::default()
            });
            config.providers.transcription.local_whisper.insert(
                "stoa".to_string(),
                LocalWhisperTranscriptionProviderConfig {
                    uri: "http://127.0.0.1:9999/v1/transcribe".to_string(),
                    ..LocalWhisperTranscriptionProviderConfig::default()
                },
            );
            config.agents.insert(
                "local".to_string(),
                AliasedAgentConfig {
                    transcription_provider: "local_whisper.stoa".into(),
                    ..AliasedAgentConfig::default()
                },
            );
            config
        }

        #[tokio::test]
        async fn registers_typed_provider_and_binds_the_agent_alias() {
            // Regression: the channel built its manager from the legacy
            // `[transcription]` section alone, so typed entries never
            // registered and the agent's provider was never read — voice
            // ingest failed with "no transcription provider registered".
            let config = typed_config();

            let manager = build_transcription_manager(&config, "local_whisper.stoa").unwrap();

            assert!(
                manager
                    .available_providers()
                    .contains(&"local_whisper.stoa"),
                "typed provider must register, got {:?}",
                manager.available_providers()
            );

            let err = manager
                .transcribe(b"not-real-audio", "voice.aiff")
                .await
                .expect_err("an unsupported format must be rejected");
            assert!(
                !err.to_string()
                    .contains("Agent has no transcription_provider configured"),
                "expected dispatch to the bound alias, got the empty-alias bail: {err}"
            );
            assert!(
                err.to_string().contains("Unsupported audio format"),
                "expected the dispatched provider to reject the format, got: {err}"
            );
        }

        #[tokio::test]
        async fn agent_alias_wins_over_the_sole_provider_heuristic() {
            // Two providers register, so the sole-provider fallback cannot
            // fire; only the agent's explicit alias can bind here.
            let mut config = typed_config();
            config.transcription.local_whisper =
                Some(local_whisper_config("http://127.0.0.1:9998/v1/transcribe"));

            let manager = build_transcription_manager(&config, "local_whisper.stoa").unwrap();
            assert!(
                manager.available_providers().len() > 1,
                "fixture must register more than one provider, got {:?}",
                manager.available_providers()
            );

            let err = manager
                .transcribe(b"not-real-audio", "voice.aiff")
                .await
                .expect_err("an unsupported format must be rejected");
            assert!(
                !err.to_string()
                    .contains("Agent has no transcription_provider configured"),
                "the explicit agent alias must be bound, got: {err}"
            );
        }

        #[tokio::test]
        async fn binds_alias_when_exactly_one_provider_is_configured() {
            let config = with_transcription(TranscriptionConfig {
                enabled: true,
                local_whisper: Some(local_whisper_config("http://127.0.0.1:9999/v1/transcribe")),
                ..TranscriptionConfig::default()
            });

            let manager = build_transcription_manager(&config, "").unwrap();
            assert_eq!(
                manager.available_providers(),
                vec!["local_whisper"],
                "fixture must register exactly one provider"
            );

            let err = manager
                .transcribe(b"not-real-audio", "voice.aiff")
                .await
                .expect_err("an unsupported format must be rejected");
            assert!(
                !err.to_string()
                    .contains("Agent has no transcription_provider configured"),
                "expected dispatch to the sole provider, got the empty-alias bail: {err}"
            );
            assert!(
                err.to_string().contains("Unsupported audio format"),
                "expected the dispatched provider to reject the format, got: {err}"
            );
        }

        #[tokio::test]
        async fn leaves_alias_unbound_when_multiple_providers_are_configured() {
            let config = with_transcription(TranscriptionConfig {
                enabled: true,
                api_key: Some("test-groq-key".to_string()),
                local_whisper: Some(local_whisper_config("http://127.0.0.1:9999/v1/transcribe")),
                ..TranscriptionConfig::default()
            });

            let manager = build_transcription_manager(&config, "").unwrap();
            assert!(
                manager.available_providers().len() > 1,
                "fixture must register more than one provider, got {:?}",
                manager.available_providers()
            );

            let err = manager
                .transcribe(b"not-real-audio", "voice.ogg")
                .await
                .expect_err("an unbound alias must fail");
            assert!(
                err.to_string()
                    .contains("Agent has no transcription_provider configured"),
                "expected the empty-alias bail, got: {err}"
            );
        }
    }

    mod media_filename_resolution {
        use super::super::build_transcription_manager;
        use super::super::inbound::transcription_safe_filename;
        use zeroclaw_config::schema::TranscriptionConfig;

        fn local_whisper_config(url: &str) -> zeroclaw_config::schema::LocalWhisperConfig {
            zeroclaw_config::schema::LocalWhisperConfig {
                model: None,
                url: url.to_string(),
                bearer_token: Some("test-token".to_string()),
                max_audio_bytes: 10 * 1024 * 1024,
                timeout_secs: 30,
            }
        }

        fn config_with(transcription: TranscriptionConfig) -> zeroclaw_config::schema::Config {
            zeroclaw_config::schema::Config {
                transcription,
                ..zeroclaw_config::schema::Config::default()
            }
        }

        #[test]
        fn unaccepted_extension_with_supported_mime_uses_mime_derived_name() {
            let resolved = transcription_safe_filename("recording.bin", Some("audio/ogg"));
            assert_eq!(resolved, "attachment.ogg");
        }

        #[test]
        fn accepted_extension_is_preserved_even_when_mime_differs() {
            let resolved = transcription_safe_filename("recording.mp3", Some("audio/ogg"));
            assert_eq!(resolved, "recording.mp3");
        }

        #[test]
        fn accepted_extension_matching_mime_is_passed_through_unchanged() {
            let resolved = transcription_safe_filename("recording.ogg", Some("audio/ogg"));
            assert_eq!(resolved, "recording.ogg");
        }

        #[test]
        fn accepted_extension_is_matched_case_insensitively() {
            let resolved = transcription_safe_filename("recording.OGG", Some("audio/ogg"));
            assert_eq!(resolved, "recording.OGG");
        }

        #[test]
        fn oga_extension_is_accepted_and_preserved() {
            let resolved = transcription_safe_filename("note.oga", Some("audio/ogg"));
            assert_eq!(resolved, "note.oga");
        }

        #[test]
        fn no_mime_with_an_accepted_extension_is_passed_through() {
            let resolved = transcription_safe_filename("recording.mp3", None);
            assert_eq!(resolved, "recording.mp3");
        }

        #[test]
        fn unaccepted_extension_with_no_mime_is_preserved_for_local_rejection() {
            let resolved = transcription_safe_filename("recording.bin", None);
            assert_eq!(resolved, "recording.bin");
        }

        #[test]
        fn no_mime_and_no_extension_is_preserved_for_local_rejection() {
            let resolved = transcription_safe_filename("Meeting recap", None);
            assert_eq!(resolved, "Meeting recap");
        }

        #[test]
        fn unsupported_mime_and_extension_are_preserved() {
            let resolved = transcription_safe_filename("recording.aac", Some("audio/aac"));
            assert_eq!(resolved, "recording.aac");
        }

        #[test]
        fn synthesizes_extension_from_mime_when_no_extension_at_all() {
            let resolved = transcription_safe_filename("Voice message", Some("audio/ogg"));
            assert_eq!(resolved, "attachment.ogg");
        }

        #[tokio::test]
        async fn caption_only_body_reaches_provider_dispatch_not_format_rejection() {
            let config = TranscriptionConfig {
                enabled: true,
                local_whisper: Some(local_whisper_config("http://127.0.0.1:9999/v1/transcribe")),
                ..TranscriptionConfig::default()
            };
            let manager = build_transcription_manager(&config_with(config), "").unwrap();

            let file_name = transcription_safe_filename("Voice message", Some("audio/ogg"));

            let err = manager
                .transcribe(b"not-real-audio", &file_name)
                .await
                .expect_err("fixture audio bytes are not real, dispatch must still fail");
            assert!(
                !err.to_string()
                    .contains("Agent has no transcription_provider configured"),
                "expected dispatch to the sole provider, got the empty-alias bail: {err}"
            );
            assert!(
                !err.to_string().contains("Unsupported audio format"),
                "expected a resolved .ogg filename to pass format validation, got: {err}"
            );
        }

        #[tokio::test]
        async fn unaccepted_extension_reaches_provider_dispatch_not_format_rejection() {
            let config = TranscriptionConfig {
                enabled: true,
                local_whisper: Some(local_whisper_config("http://127.0.0.1:9999/v1/transcribe")),
                ..TranscriptionConfig::default()
            };
            let manager = build_transcription_manager(&config_with(config), "").unwrap();

            let file_name = transcription_safe_filename("recording.bin", Some("audio/ogg"));

            let err = manager
                .transcribe(b"not-real-audio", &file_name)
                .await
                .expect_err("fixture audio bytes are not real, dispatch must still fail");
            assert!(
                !err.to_string()
                    .contains("Agent has no transcription_provider configured"),
                "expected dispatch to the sole provider, got the empty-alias bail: {err}"
            );
            assert!(
                !err.to_string().contains("Unsupported audio format"),
                "expected the unaccepted .bin extension to be replaced with the MIME-derived .ogg, got: {err}"
            );
        }

        // An unsupported format must be rejected locally by the resolver —
        // the provider endpoint must see zero requests.
        #[tokio::test]
        async fn unsupported_mime_sends_no_request() {
            use wiremock::matchers::{method, path};
            use wiremock::{Mock, MockServer, ResponseTemplate};

            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .and(path("/v1/transcribe"))
                .respond_with(ResponseTemplate::new(200))
                .expect(0)
                .mount(&server)
                .await;

            let config = TranscriptionConfig {
                enabled: true,
                local_whisper: Some(local_whisper_config(&format!(
                    "{}/v1/transcribe",
                    server.uri()
                ))),
                ..TranscriptionConfig::default()
            };
            let manager = build_transcription_manager(&config_with(config), "").unwrap();

            let file_name = transcription_safe_filename("recording.aac", Some("audio/aac"));
            assert_eq!(file_name, "recording.aac");

            let err = manager
                .transcribe(b"not-real-audio", &file_name)
                .await
                .expect_err("unsupported format must be rejected before dispatch");
            assert!(
                err.to_string().contains("Unsupported audio format"),
                "expected local format rejection, got: {err}"
            );
            server.verify().await;
        }

        #[tokio::test]
        async fn missing_mime_and_extension_sends_no_request() {
            use wiremock::matchers::{method, path};
            use wiremock::{Mock, MockServer, ResponseTemplate};

            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .and(path("/v1/transcribe"))
                .respond_with(ResponseTemplate::new(200))
                .expect(0)
                .mount(&server)
                .await;

            let config = TranscriptionConfig {
                enabled: true,
                local_whisper: Some(local_whisper_config(&format!(
                    "{}/v1/transcribe",
                    server.uri()
                ))),
                ..TranscriptionConfig::default()
            };
            let manager = build_transcription_manager(&config_with(config), "").unwrap();

            let file_name = transcription_safe_filename("Voice message", None);
            assert_eq!(file_name, "Voice message");

            let err = manager
                .transcribe(b"not-real-audio", &file_name)
                .await
                .expect_err("missing format must be rejected before dispatch");
            assert!(
                err.to_string().contains("Unsupported audio format"),
                "expected local format rejection, got: {err}"
            );
            server.verify().await;
        }

        // attach_media only inserts non-empty transcripts.
        #[tokio::test]
        async fn caption_only_body_transcript_is_produced_for_insertion() {
            use wiremock::matchers::{method, path};
            use wiremock::{Mock, MockServer, ResponseTemplate};

            let server = MockServer::start().await;

            Mock::given(method("POST"))
                .and(path("/v1/transcribe"))
                .respond_with(ResponseTemplate::new(200).set_body_json(
                    serde_json::json!({"text": "this is the transcribed voice message"}),
                ))
                .mount(&server)
                .await;

            let config = TranscriptionConfig {
                enabled: true,
                local_whisper: Some(local_whisper_config(&format!(
                    "{}/v1/transcribe",
                    server.uri()
                ))),
                ..TranscriptionConfig::default()
            };
            let manager = build_transcription_manager(&config_with(config), "").unwrap();

            let file_name = transcription_safe_filename("Voice message", Some("audio/ogg"));

            let text = manager.transcribe(b"fake-audio", &file_name).await.unwrap();
            assert_eq!(text, "this is the transcribed voice message");
            assert!(!text.trim().is_empty());
        }

        #[test]
        fn transcription_only_name_may_diverge_from_the_real_filename() {
            let real_filename = "recording.bin";
            let transcribe_name = transcription_safe_filename(real_filename, Some("audio/ogg"));
            assert_ne!(transcribe_name, real_filename);
            assert_eq!(transcribe_name, "attachment.ogg");
        }
    }

    // Route-level hermetic coverage: a real (constructed) WAV file travels
    // event parsing → media download/save → attach_media → transcript
    // insertion, with only the homeserver and STT provider mocked at HTTP.
    mod inbound_route {
        use std::collections::HashSet;
        use std::sync::Arc;
        use std::sync::atomic::AtomicBool;
        use std::time::Duration;

        use matrix_sdk::RoomState;
        use matrix_sdk::ruma::events::{AnyStrippedStateEvent, AnySyncTimelineEvent};
        use matrix_sdk::ruma::serde::Raw;
        use matrix_sdk::ruma::{RoomId, room_id, user_id};
        use matrix_sdk::test_utils::mocks::MatrixMockServer;
        use matrix_sdk_test::{InvitedRoomBuilder, JoinedRoomBuilder};
        use tokio::sync::{Mutex as TokioMutex, RwLock as TokioRwLock, mpsc, oneshot};
        use wiremock::matchers::{method, path, path_regex};
        use wiremock::{Mock, ResponseTemplate};
        use zeroclaw_api::channel::ChannelApprovalResponse;
        use zeroclaw_config::schema::{MatrixConfig, TranscriptionConfig};

        use super::super::inbound::{
            HandlerCtx, InviteDecision, invite_admission, register_event_handlers,
        };

        const TRANSCRIPT: &str = "route level transcript of the voice note";

        fn test_room() -> &'static RoomId {
            room_id!("!room:localhost")
        }

        fn timeline_raw(json: &serde_json::Value) -> Raw<AnySyncTimelineEvent> {
            Raw::new(json).expect("event json").cast_unchecked()
        }

        async fn recv_forwarded(
            rx: &mut mpsc::Receiver<zeroclaw_api::channel::ChannelMessage>,
        ) -> zeroclaw_api::channel::ChannelMessage {
            tokio::time::timeout(Duration::from_secs(15), rx.recv())
                .await
                .expect("inbound message must be forwarded before timeout")
                .expect("channel must stay open")
        }

        // 0.1 s of a 440 Hz sine at 16 kHz mono 16-bit PCM: a genuinely
        // valid, decodable WAV file, generated in-test.
        fn build_wav() -> Vec<u8> {
            let sample_rate: u32 = 16_000;
            let samples: Vec<i16> = (0..(sample_rate / 10))
                .map(|i| {
                    let t = i as f32 / sample_rate as f32;
                    ((t * 440.0 * std::f32::consts::TAU).sin() * f32::from(i16::MAX) * 0.5) as i16
                })
                .collect();
            let data_len = (samples.len() * 2) as u32;
            let mut wav = Vec::with_capacity(44 + data_len as usize);
            wav.extend_from_slice(b"RIFF");
            wav.extend_from_slice(&(36 + data_len).to_le_bytes());
            wav.extend_from_slice(b"WAVEfmt ");
            wav.extend_from_slice(&16u32.to_le_bytes());
            wav.extend_from_slice(&1u16.to_le_bytes());
            wav.extend_from_slice(&1u16.to_le_bytes());
            wav.extend_from_slice(&sample_rate.to_le_bytes());
            wav.extend_from_slice(&(sample_rate * 2).to_le_bytes());
            wav.extend_from_slice(&2u16.to_le_bytes());
            wav.extend_from_slice(&16u16.to_le_bytes());
            wav.extend_from_slice(b"data");
            wav.extend_from_slice(&data_len.to_le_bytes());
            for s in &samples {
                wav.extend_from_slice(&s.to_le_bytes());
            }
            wav
        }

        /// The handler context every route test drives, with the
        /// transcription resolver left to the caller so a test can supply the
        /// one a *configured* channel installed instead of the legacy
        /// single-endpoint resolver.
        fn handler_ctx_with_resolver(
            transcription: Option<super::super::TranscriptionResolver>,
            workspace: &std::path::Path,
            tx: mpsc::Sender<zeroclaw_api::channel::ChannelMessage>,
        ) -> HandlerCtx {
            HandlerCtx {
                config: Arc::new(MatrixConfig::default()),
                alias: "test".to_string(),
                peer_resolver: Arc::new(|| vec!["*".to_string()]),
                transcription,
                workspace_dir: Some(Arc::new(workspace.to_path_buf())),
                tx,
                pending_approvals: Arc::new(TokioMutex::new(
                    crate::matrix::approval::State::default(),
                )),
                threads_seen: Arc::new(TokioRwLock::new(HashSet::new())),
                bot_user_id: user_id!("@bot:localhost").to_owned(),
                bot_display_name: Arc::new(TokioRwLock::new(None)),
                initial_sync_done: Arc::new(AtomicBool::new(true)),
                undecryptable_seen: Arc::new(TokioMutex::new(HashSet::new())),
                client: None,
                owner_notice_room: Arc::new(TokioMutex::new(None)),
                owner_notice_throttle: Arc::new(std::sync::Mutex::new(
                    std::collections::HashMap::new(),
                )),
            }
        }

        /// Legacy-resolver context: the single `[transcription]` endpoint at
        /// `stt_url`, which is what most route tests want.
        fn handler_ctx(
            stt_url: &str,
            workspace: &std::path::Path,
            tx: mpsc::Sender<zeroclaw_api::channel::ChannelMessage>,
        ) -> HandlerCtx {
            handler_ctx_with_resolver(
                Some(super::super::legacy_transcription_resolver(
                    TranscriptionConfig {
                        enabled: true,
                        local_whisper: Some(zeroclaw_config::schema::LocalWhisperConfig {
                            model: None,
                            url: stt_url.to_string(),
                            bearer_token: Some("test-token".to_string()),
                            max_audio_bytes: 10 * 1024 * 1024,
                            timeout_secs: 30,
                        }),
                        ..TranscriptionConfig::default()
                    },
                )),
                workspace,
                tx,
            )
        }

        fn voice_event_json(event_id: &str) -> serde_json::Value {
            serde_json::json!({
                "type": "m.room.message",
                "event_id": event_id,
                "sender": "@alice:localhost",
                "origin_server_ts": 1_000_000u64,
                "content": {
                    "msgtype": "m.audio",
                    "body": "Voice message",
                    "filename": "voice.wav",
                    "url": "mxc://localhost/audioblob",
                    "org.matrix.msc3245.voice": {},
                    "info": { "mimetype": "audio/wav" }
                }
            })
        }

        async fn stt_server() -> wiremock::MockServer {
            let stt = wiremock::MockServer::start().await;
            Mock::given(method("POST"))
                .and(path("/v1/transcribe"))
                .respond_with(
                    ResponseTemplate::new(200)
                        .set_body_json(serde_json::json!({ "text": TRANSCRIPT })),
                )
                .expect(1)
                .mount(&stt)
                .await;
            stt
        }

        async fn mount_media_download(matrix: &MatrixMockServer, wav: &[u8]) {
            matrix
                .mock_media_download()
                .respond_with(ResponseTemplate::new(200).set_body_raw(wav.to_vec(), "audio/wav"))
                .mount()
                .await;
            matrix
                .mock_authed_media_download()
                .ok_bytes(wav.to_vec())
                .mount()
                .await;
        }

        fn assert_stt_received_the_wav(reqs: &[wiremock::Request], wav: &[u8]) {
            assert_eq!(reqs.len(), 1, "exactly one transcription request");
            let body = &reqs[0].body;
            assert!(
                body.windows(wav.len()).any(|w| w == wav),
                "request must carry the constructed WAV bytes verbatim"
            );
            let text = String::from_utf8_lossy(body);
            assert!(
                text.contains("filename=\"voice.wav\""),
                "part filename: {text}"
            );
            assert!(text.contains("audio/wav"), "part content-type: {text}");
            assert_eq!(&wav[..4], b"RIFF");
            assert_eq!(&wav[8..12], b"WAVE");
        }

        #[tokio::test]
        async fn direct_voice_note_inserts_transcript_and_keeps_real_filename() {
            let wav = build_wav();

            let matrix = MatrixMockServer::new().await;
            let client = matrix.client_builder().build().await;
            matrix.sync_joined_room(&client, test_room()).await;
            mount_media_download(&matrix, &wav).await;

            let stt = stt_server().await;
            let workspace = tempfile::tempdir().unwrap();
            let (tx, mut rx) = mpsc::channel(4);
            let ctx = handler_ctx(
                &format!("{}/v1/transcribe", stt.uri()),
                workspace.path(),
                tx,
            );

            // The production handlers, registered exactly as `run_sync_loop`
            // does; the event arrives through the real sync-dispatch pipeline.
            let _guards = register_event_handlers(&client, &ctx);
            let json = voice_event_json("$audio1:localhost");
            matrix
                .sync_room(
                    &client,
                    JoinedRoomBuilder::new(test_room()).add_timeline_event(timeline_raw(&json)),
                )
                .await;

            let msg = recv_forwarded(&mut rx).await;
            assert!(
                msg.content
                    .contains(&format!("[voice transcript]: {TRANSCRIPT}")),
                "transcript must be inserted into the inbound content: {}",
                msg.content
            );
            assert!(
                msg.content.contains("voice.wav"),
                "marker must keep the real filename: {}",
                msg.content
            );

            let media_dir = workspace.path().join("matrix_files");
            let saved: Vec<_> = std::fs::read_dir(&media_dir)
                .unwrap()
                .collect::<Result<_, _>>()
                .unwrap();
            assert_eq!(saved.len(), 1, "exactly one saved media file");
            let saved_path = saved[0].path();
            assert!(
                saved_path
                    .file_name()
                    .unwrap()
                    .to_str()
                    .unwrap()
                    .ends_with("voice.wav"),
                "saved file keeps the real-name-derived filename: {saved_path:?}"
            );
            assert_eq!(std::fs::read(&saved_path).unwrap(), wav);

            assert_stt_received_the_wav(&stt.received_requests().await.unwrap(), &wav);
        }

        /// A voice note arriving on a *really configured* Matrix channel must
        /// reach the STT server the owning agent's `transcription_provider`
        /// names — not merely "some" registered provider.
        ///
        /// The channel is built by the production factory
        /// [`crate::orchestrator::build_configured_matrix_channel`], and only
        /// the resolver it installed is handed to the route, so nothing here
        /// short-circuits provider selection.
        ///
        /// Two providers are registered on purpose:
        /// [`super::super::build_transcription_manager`] binds a *sole*
        /// registered provider when the agent states no preference, so a
        /// one-provider fixture passes even with routing completely broken.
        /// The decoy is what makes the assertion mean something.
        #[tokio::test]
        async fn configured_route_transcribes_via_the_agents_provider() {
            use zeroclaw_config::schema::LocalWhisperTranscriptionProviderConfig;

            let wav = build_wav();

            let matrix = MatrixMockServer::new().await;
            let client = matrix.client_builder().build().await;
            matrix.sync_joined_room(&client, test_room()).await;
            mount_media_download(&matrix, &wav).await;

            let wanted = wiremock::MockServer::start().await;
            Mock::given(method("POST"))
                .and(path("/v1/transcribe"))
                .respond_with(
                    ResponseTemplate::new(200)
                        .set_body_json(serde_json::json!({ "text": TRANSCRIPT })),
                )
                .expect(1)
                .mount(&wanted)
                .await;

            let decoy = wiremock::MockServer::start().await;
            Mock::given(method("POST"))
                .and(path("/v1/transcribe"))
                .respond_with(
                    ResponseTemplate::new(200)
                        .set_body_json(serde_json::json!({ "text": "decoy transcript" })),
                )
                .expect(0)
                .mount(&decoy)
                .await;

            // Provider aliases share no name with the channel alias or the
            // agent alias, so nothing can route correctly by coincidence.
            let mut config = zeroclaw_config::schema::Config::default();
            config.transcription.enabled = true;
            config.channels.matrix.insert(
                "home".to_string(),
                MatrixConfig {
                    enabled: true,
                    homeserver: "https://matrix.invalid".to_string(),
                    access_token: Some("test-token".to_string()),
                    ..MatrixConfig::default()
                },
            );
            config.agents.insert(
                "listener".to_string(),
                zeroclaw_config::schema::AliasedAgentConfig {
                    enabled: true,
                    channels: vec!["matrix.home".into()],
                    transcription_provider: "local_whisper.wanted".into(),
                    ..Default::default()
                },
            );
            config.providers.transcription.local_whisper.insert(
                "wanted".to_string(),
                LocalWhisperTranscriptionProviderConfig {
                    uri: format!("{}/v1/transcribe", wanted.uri()),
                    ..Default::default()
                },
            );
            config.providers.transcription.local_whisper.insert(
                "decoy".to_string(),
                LocalWhisperTranscriptionProviderConfig {
                    uri: format!("{}/v1/transcribe", decoy.uri()),
                    ..Default::default()
                },
            );

            let config_arc = zeroclaw_config::live::LiveConfig::new(config).handle();
            let channel = {
                let config = config_arc.read();
                crate::orchestrator::build_configured_matrix_channel(
                    &config_arc,
                    &config,
                    "home",
                    config
                        .channels
                        .matrix
                        .get("home")
                        .expect("configured Matrix alias"),
                )
                .expect("configured Matrix channel builds")
            };

            let workspace = tempfile::tempdir().unwrap();
            let (tx, mut rx) = mpsc::channel(4);
            let ctx =
                handler_ctx_with_resolver(channel.transcription.clone(), workspace.path(), tx);
            assert!(
                ctx.transcription.is_some(),
                "the configured channel must install a transcription resolver"
            );

            let _guards = register_event_handlers(&client, &ctx);
            let json = voice_event_json("$configured1:localhost");
            matrix
                .sync_room(
                    &client,
                    JoinedRoomBuilder::new(test_room()).add_timeline_event(timeline_raw(&json)),
                )
                .await;

            let msg = recv_forwarded(&mut rx).await;
            assert!(
                msg.content
                    .contains(&format!("[voice transcript]: {TRANSCRIPT}")),
                "transcript from the routed provider must land in the inbound content: {}",
                msg.content
            );

            assert_stt_received_the_wav(&wanted.received_requests().await.unwrap(), &wav);
            assert!(
                decoy.received_requests().await.unwrap().is_empty(),
                "the provider the agent did not name must never be called"
            );
            wanted.verify().await;
            decoy.verify().await;
        }

        #[tokio::test]
        async fn reply_to_voice_note_inserts_parent_transcript() {
            let wav = build_wav();

            let matrix = MatrixMockServer::new().await;
            let client = matrix.client_builder().build().await;
            matrix.sync_joined_room(&client, test_room()).await;
            mount_media_download(&matrix, &wav).await;

            // Parent-event fetch: /rooms/{roomId}/event/{eventId} returns the
            // parent m.audio event verbatim.
            let parent = voice_event_json("$parentaudio:localhost");
            mount_parent_event(&matrix, parent, 1).await;

            let stt = stt_server().await;
            let workspace = tempfile::tempdir().unwrap();
            let (tx, mut rx) = mpsc::channel(4);
            let ctx = handler_ctx(
                &format!("{}/v1/transcribe", stt.uri()),
                workspace.path(),
                tx,
            );

            let _guards = register_event_handlers(&client, &ctx);
            let json = serde_json::json!({
                "type": "m.room.message",
                "event_id": "$reply1:localhost",
                "sender": "@alice:localhost",
                "origin_server_ts": 1_000_001u64,
                "content": {
                    "msgtype": "m.text",
                    "body": "what does this say?",
                    "m.relates_to": {
                        "m.in_reply_to": { "event_id": "$parentaudio:localhost" }
                    }
                }
            });
            matrix
                .sync_room(
                    &client,
                    JoinedRoomBuilder::new(test_room()).add_timeline_event(timeline_raw(&json)),
                )
                .await;

            let msg = recv_forwarded(&mut rx).await;
            assert!(
                msg.content
                    .contains(&format!("[voice transcript]: {TRANSCRIPT}")),
                "parent transcript must be inserted: {}",
                msg.content
            );
            assert!(
                msg.content.contains("voice.wav"),
                "marker must keep the parent's real filename: {}",
                msg.content
            );
            assert_stt_received_the_wav(&stt.received_requests().await.unwrap(), &wav);

            for (event_id, command) in [
                ("$goal-status-reply:localhost", "/goal status"),
                (
                    "$goal-start-reply:localhost",
                    "/goal start --unlimited Check the example",
                ),
            ] {
                let json = plain_reply_event(event_id, "$parentaudio:localhost", command);
                matrix
                    .sync_room(
                        &client,
                        JoinedRoomBuilder::new(test_room()).add_timeline_event(timeline_raw(&json)),
                    )
                    .await;
                let msg = recv_forwarded(&mut rx).await;
                assert_eq!(msg.content, command);
            }
            assert_eq!(stt.received_requests().await.unwrap().len(), 1);
            matrix.server().verify().await;
        }

        /// `voice_origin` is the event's own MSC3245 flag, forwarded so the
        /// orchestrator can answer a `mirror` peer in kind.
        #[tokio::test]
        async fn a_voice_message_forwards_voice_origin() {
            let wav = build_wav();

            let matrix = MatrixMockServer::new().await;
            let client = matrix.client_builder().build().await;
            matrix.sync_joined_room(&client, test_room()).await;
            mount_media_download(&matrix, &wav).await;

            let stt = stt_server().await;
            let workspace = tempfile::tempdir().unwrap();
            let (tx, mut rx) = mpsc::channel(4);
            let ctx = handler_ctx(
                &format!("{}/v1/transcribe", stt.uri()),
                workspace.path(),
                tx,
            );

            let _guards = register_event_handlers(&client, &ctx);
            let json = voice_event_json("$audio-origin:localhost");
            matrix
                .sync_room(
                    &client,
                    JoinedRoomBuilder::new(test_room()).add_timeline_event(timeline_raw(&json)),
                )
                .await;

            let msg = recv_forwarded(&mut rx).await;
            assert!(
                msg.voice_origin,
                "an m.audio event carrying org.matrix.msc3245.voice is voice-origin"
            );
        }

        /// A text event is not voice-origin, whatever its body says.
        #[tokio::test]
        async fn a_text_message_does_not_forward_voice_origin() {
            let matrix = MatrixMockServer::new().await;
            let client = matrix.client_builder().build().await;
            matrix.sync_joined_room(&client, test_room()).await;

            let workspace = tempfile::tempdir().unwrap();
            let (tx, mut rx) = mpsc::channel(4);
            let ctx = handler_ctx_with_resolver(None, workspace.path(), tx);
            let _guards = register_event_handlers(&client, &ctx);

            let json = text_parent_event(
                "$text-origin:localhost",
                "@alice:localhost",
                "[voice transcript]: not actually a voice note",
            );
            matrix
                .sync_room(
                    &client,
                    JoinedRoomBuilder::new(test_room()).add_timeline_event(timeline_raw(&json)),
                )
                .await;

            let msg = recv_forwarded(&mut rx).await;
            assert!(
                !msg.voice_origin,
                "an m.text event is text-origin even when its body mimics a transcript"
            );
        }

        /// A text reply whose parent is a voice note borrows the parent's
        /// transcript but not its modality: only the event itself decides.
        #[tokio::test]
        async fn a_reply_to_a_voice_parent_does_not_forward_voice_origin() {
            let wav = build_wav();

            let matrix = MatrixMockServer::new().await;
            let client = matrix.client_builder().build().await;
            matrix.sync_joined_room(&client, test_room()).await;
            mount_media_download(&matrix, &wav).await;
            mount_parent_event(&matrix, voice_event_json("$parent-origin:localhost"), 1).await;

            let stt = stt_server().await;
            let workspace = tempfile::tempdir().unwrap();
            let (tx, mut rx) = mpsc::channel(4);
            let ctx = handler_ctx(
                &format!("{}/v1/transcribe", stt.uri()),
                workspace.path(),
                tx,
            );

            let _guards = register_event_handlers(&client, &ctx);
            let json = plain_reply_event(
                "$reply-origin:localhost",
                "$parent-origin:localhost",
                "what does this say?",
            );
            matrix
                .sync_room(
                    &client,
                    JoinedRoomBuilder::new(test_room()).add_timeline_event(timeline_raw(&json)),
                )
                .await;

            let msg = recv_forwarded(&mut rx).await;
            assert!(
                msg.content
                    .contains(&format!("[voice transcript]: {TRANSCRIPT}")),
                "the parent transcript is still inserted: {}",
                msg.content
            );
            assert!(
                !msg.voice_origin,
                "a text reply to a voice note is text-origin"
            );
        }

        // Encrypted-media variant: the event carries an E2EE `file` source;
        // the homeserver serves ciphertext and the client decrypts during
        // download, so the saved copy and the STT request must contain the
        // original plaintext WAV.
        #[tokio::test]
        async fn encrypted_voice_note_decrypts_and_inserts_transcript() {
            use std::io::Read as _;

            use matrix_sdk::ruma::OwnedMxcUri;
            use matrix_sdk::ruma::events::room::EncryptedFile;
            use matrix_sdk_base::crypto::AttachmentEncryptor;

            let wav = build_wav();
            let mut reader = wav.as_slice();
            let mut encryptor = AttachmentEncryptor::new(&mut reader);
            let mut ciphertext = Vec::new();
            encryptor.read_to_end(&mut ciphertext).unwrap();
            let keys = encryptor.finish();
            let file = EncryptedFile::new(
                OwnedMxcUri::from("mxc://localhost/encryptedaudioblob"),
                keys.encryption_info,
                keys.hashes,
            );

            let matrix = MatrixMockServer::new().await;
            let client = matrix.client_builder().build().await;
            matrix.sync_joined_room(&client, test_room()).await;
            mount_media_download(&matrix, &ciphertext).await;

            let stt = stt_server().await;
            let workspace = tempfile::tempdir().unwrap();
            let (tx, mut rx) = mpsc::channel(4);
            let ctx = handler_ctx(
                &format!("{}/v1/transcribe", stt.uri()),
                workspace.path(),
                tx,
            );

            let _guards = register_event_handlers(&client, &ctx);
            let json = serde_json::json!({
                "type": "m.room.message",
                "event_id": "$encaudio1:localhost",
                "sender": "@alice:localhost",
                "origin_server_ts": 1_000_002u64,
                "content": {
                    "msgtype": "m.audio",
                    "body": "Voice message",
                    "filename": "voice.wav",
                    "file": serde_json::to_value(&file).unwrap(),
                    "org.matrix.msc3245.voice": {},
                    "info": { "mimetype": "audio/wav" }
                }
            });
            matrix
                .sync_room(
                    &client,
                    JoinedRoomBuilder::new(test_room()).add_timeline_event(timeline_raw(&json)),
                )
                .await;

            let msg = recv_forwarded(&mut rx).await;
            assert!(
                msg.content
                    .contains(&format!("[voice transcript]: {TRANSCRIPT}")),
                "transcript must be inserted for encrypted media: {}",
                msg.content
            );
            assert!(
                msg.content.contains("voice.wav"),
                "marker must keep the real filename: {}",
                msg.content
            );

            let media_dir = workspace.path().join("matrix_files");
            let saved: Vec<_> = std::fs::read_dir(&media_dir)
                .unwrap()
                .collect::<Result<_, _>>()
                .unwrap();
            assert_eq!(saved.len(), 1, "exactly one saved media file");
            assert_eq!(
                std::fs::read(saved[0].path()).unwrap(),
                wav,
                "saved copy must be the decrypted plaintext"
            );

            assert_stt_received_the_wav(&stt.received_requests().await.unwrap(), &wav);
        }

        fn mention_only_handler_ctx(
            tx: mpsc::Sender<zeroclaw_api::channel::ChannelMessage>,
        ) -> HandlerCtx {
            let mut ctx = handler_ctx(
                "http://127.0.0.1:9/v1/transcribe",
                std::path::Path::new("/tmp"),
                tx,
            );
            // Clone config Arc contents with mention_only enabled.
            let mut config = (*ctx.config).clone();
            config.mention_only = true;
            ctx.config = Arc::new(config);
            ctx.transcription = None;
            ctx.workspace_dir = None;
            ctx
        }

        fn text_parent_event(event_id: &str, sender: &str, body: &str) -> serde_json::Value {
            serde_json::json!({
                "type": "m.room.message",
                "event_id": event_id,
                "sender": sender,
                "origin_server_ts": 1_000_000u64,
                "content": {
                    "msgtype": "m.text",
                    "body": body
                }
            })
        }

        fn plain_reply_event(event_id: &str, parent_id: &str, body: &str) -> serde_json::Value {
            serde_json::json!({
                "type": "m.room.message",
                "event_id": event_id,
                "sender": "@alice:localhost",
                "origin_server_ts": 1_000_001u64,
                "content": {
                    "msgtype": "m.text",
                    "body": body,
                    "m.relates_to": {
                        "m.in_reply_to": { "event_id": parent_id }
                    }
                }
            })
        }

        #[tokio::test]
        async fn rich_addressed_goal_command_forwards_as_the_exact_command() {
            let matrix = MatrixMockServer::new().await;
            let client = matrix.client_builder().build().await;
            matrix.sync_joined_room(&client, test_room()).await;

            let workspace = tempfile::tempdir().unwrap();
            let (tx, mut rx) = mpsc::channel(4);
            let ctx = handler_ctx_with_resolver(None, workspace.path(), tx);
            *ctx.bot_display_name.write().await = Some("zc-architect".to_string());
            let _guards = register_event_handlers(&client, &ctx);

            let addressed = "Project bot: /goal help";
            for (event_id, mentions, expected) in [
                (
                    "$goal-help:localhost",
                    Some(&["@bot:localhost"][..]),
                    "/goal help",
                ),
                ("$legacy-goal-help:localhost", None, "/goal help"),
                ("$empty-mentions:localhost", Some(&[][..]), "/goal help"),
                (
                    "$only-other-mentioned:localhost",
                    Some(&["@other:localhost"][..]),
                    addressed,
                ),
            ] {
                let mut json = text_parent_event(event_id, "@alice:localhost", addressed);
                if let Some(mentions) = mentions {
                    json["content"]["m.mentions"] = serde_json::json!({"user_ids": mentions});
                }
                json["content"]["format"] = serde_json::json!("org.matrix.custom.html");
                json["content"]["formatted_body"] = serde_json::json!(
                    "<p><a href=\"https://matrix.to/#/@bot:localhost\">Project bot</a>: /goal help</p>"
                );
                matrix
                    .sync_room(
                        &client,
                        JoinedRoomBuilder::new(test_room()).add_timeline_event(timeline_raw(&json)),
                    )
                    .await;
                assert_eq!(recv_forwarded(&mut rx).await.content, expected);
            }

            let body = "Explain /goal help to Project bot";
            let mut json = text_parent_event("$ordinary-help:localhost", "@alice:localhost", body);
            json["content"]["m.mentions"] = serde_json::json!({"user_ids": ["@bot:localhost"]});
            json["content"]["format"] = serde_json::json!("org.matrix.custom.html");
            json["content"]["formatted_body"] = serde_json::json!(
                "Explain /goal help to <a href=\"https://matrix.to/#/@bot:localhost\">Project bot</a>"
            );
            matrix
                .sync_room(
                    &client,
                    JoinedRoomBuilder::new(test_room()).add_timeline_event(timeline_raw(&json)),
                )
                .await;
            assert_eq!(recv_forwarded(&mut rx).await.content, body);

            for (event_id, msgtype, body, formatted, expected) in [
                (
                    "$plain-address:localhost",
                    "m.text",
                    "zc-architect: /goal status",
                    "<p><strong>zc-architect</strong>: /goal status</p>",
                    "/goal status",
                ),
                (
                    "$other-address:localhost",
                    "m.text",
                    "zc-architect: /goal status for Project bot",
                    "<p><strong><a href=\"https://matrix.to/#/@other:localhost\">zc-architect</a></strong>: /goal status for <a href=\"https://matrix.to/#/@bot:localhost\">Project bot</a></p>",
                    "zc-architect: /goal status for Project bot",
                ),
                (
                    "$styled-address:localhost",
                    "m.text",
                    "zc-architect: /goal pause now",
                    "<a href=\"https://matrix.to/#/@bot:localhost\"><strong>zc-architect</strong></a>: /goal pause now",
                    "/goal pause now",
                ),
                (
                    "$markdown-address:localhost",
                    "m.notice",
                    "[Bot account](https://matrix.to/#/@bot:localhost) /goal status",
                    "<a href=\"https://matrix.to/#/@bot:localhost\">Project bot</a> /goal status",
                    "/goal status",
                ),
                (
                    "$full-address:localhost",
                    "m.text",
                    "@bot:localhost: /goal status",
                    "<a href=\"https://matrix.to/#/@bot:localhost\">Project bot</a>: /goal status",
                    "/goal status",
                ),
                (
                    "$different-full-address:localhost",
                    "m.text",
                    "@other:localhost: /goal status",
                    "<a href=\"https://matrix.to/#/@bot:localhost\">@other:localhost</a>: /goal status",
                    "@other:localhost: /goal status",
                ),
                (
                    "$weak-label-mismatch:localhost",
                    "m.text",
                    "Explain /goal status",
                    "<a href=\"https://matrix.to/#/@bot:localhost\">Project bot</a> /goal status",
                    "Explain /goal status",
                ),
                (
                    "$notice-other-address:localhost",
                    "m.notice",
                    "zc-architect: /goal status",
                    "<a href=\"https://matrix.to/#/@other:localhost\">zc-architect</a>: /goal status",
                    "zc-architect: /goal status",
                ),
                (
                    "$emote-other-address:localhost",
                    "m.emote",
                    "zc-architect: /goal status",
                    "<a href=\"https://matrix.to/#/@other:localhost\">zc-architect</a>: /goal status",
                    "zc-architect: /goal status",
                ),
                (
                    "$emote-matching-address:localhost",
                    "m.emote",
                    "Project bot: /goal status",
                    "<a href=\"https://matrix.to/#/@bot:localhost\">Project bot</a>: /goal status",
                    "/goal status",
                ),
                (
                    "$contradictory-serializations:localhost",
                    "m.text",
                    "[Project bot](https://matrix.to/#/@other:localhost) /goal status",
                    "<a href=\"https://matrix.to/#/@bot:localhost\">Project bot</a> /goal status",
                    "[Project bot](https://matrix.to/#/@other:localhost) /goal status",
                ),
            ] {
                let mut json = text_parent_event(event_id, "@alice:localhost", body);
                json["content"]["msgtype"] = serde_json::json!(msgtype);
                json["content"]["m.mentions"] =
                    serde_json::json!({"user_ids": ["@other:localhost", "@bot:localhost"]});
                json["content"]["format"] = serde_json::json!("org.matrix.custom.html");
                json["content"]["formatted_body"] = serde_json::json!(formatted);
                matrix
                    .sync_room(
                        &client,
                        JoinedRoomBuilder::new(test_room()).add_timeline_event(timeline_raw(&json)),
                    )
                    .await;
                assert_eq!(recv_forwarded(&mut rx).await.content, expected);
            }
        }

        async fn mount_parent_event(
            matrix: &MatrixMockServer,
            parent: serde_json::Value,
            expected_gets: u64,
        ) {
            let parent_id = parent["event_id"]
                .as_str()
                .expect("parent event_id")
                .to_string();
            // Event ids in these tests are `$name:localhost` — escape `$` for the regex.
            let pattern = format!(
                r"^/_matrix/client/v3/rooms/.*/event/{}$",
                parent_id.replace('$', r"\$")
            );
            Mock::given(method("GET"))
                .and(path_regex(pattern))
                .respond_with(ResponseTemplate::new(200).set_body_json(parent))
                .expect(expected_gets)
                .mount(matrix.server())
                .await;
        }

        #[tokio::test]
        async fn mention_only_forwards_unmentioned_reply_to_bot_with_one_parent_fetch() {
            let matrix = MatrixMockServer::new().await;
            let client = matrix.client_builder().build().await;
            matrix.sync_joined_room(&client, test_room()).await;

            let parent = text_parent_event("$botparent:localhost", "@bot:localhost", "bot said hi");
            mount_parent_event(&matrix, parent, 1).await;

            let (tx, mut rx) = mpsc::channel(4);
            let ctx = mention_only_handler_ctx(tx);
            let _guards = register_event_handlers(&client, &ctx);

            let json = plain_reply_event(
                "$reply-bot:localhost",
                "$botparent:localhost",
                "thanks, continuing without an @mention",
            );
            matrix
                .sync_room(
                    &client,
                    JoinedRoomBuilder::new(test_room()).add_timeline_event(timeline_raw(&json)),
                )
                .await;

            let msg = recv_forwarded(&mut rx).await;
            assert_eq!(
                msg.content, "thanks, continuing without an @mention",
                "unmentioned reply-to-bot must be forwarded under mention_only"
            );
        }

        #[tokio::test]
        async fn mention_only_drops_unmentioned_reply_to_non_bot_parent() {
            let matrix = MatrixMockServer::new().await;
            let client = matrix.client_builder().build().await;
            matrix.sync_joined_room(&client, test_room()).await;

            let parent = text_parent_event(
                "$aliceparent:localhost",
                "@carol:localhost",
                "human chatter",
            );
            mount_parent_event(&matrix, parent, 1).await;

            let (tx, mut rx) = mpsc::channel(4);
            let ctx = mention_only_handler_ctx(tx);
            let _guards = register_event_handlers(&client, &ctx);

            let json = plain_reply_event(
                "$reply-human:localhost",
                "$aliceparent:localhost",
                "replying to carol, not the bot",
            );
            matrix
                .sync_room(
                    &client,
                    JoinedRoomBuilder::new(test_room()).add_timeline_event(timeline_raw(&json)),
                )
                .await;

            let timed_out = tokio::time::timeout(Duration::from_millis(500), rx.recv())
                .await
                .is_err();
            assert!(
                timed_out,
                "unmentioned reply to a non-bot parent must be dropped"
            );
        }

        #[tokio::test]
        async fn mention_only_reply_to_bot_voice_reuses_single_parent_fetch() {
            let wav = build_wav();

            let matrix = MatrixMockServer::new().await;
            let client = matrix.client_builder().build().await;
            matrix.sync_joined_room(&client, test_room()).await;
            mount_media_download(&matrix, &wav).await;

            // Parent is a bot voice note: gate + parent-media must share one GET.
            let mut parent = voice_event_json("$botvoice:localhost");
            parent["sender"] = serde_json::json!("@bot:localhost");
            mount_parent_event(&matrix, parent, 1).await;

            let stt = stt_server().await;
            let workspace = tempfile::tempdir().unwrap();
            let (tx, mut rx) = mpsc::channel(4);
            let mut ctx = handler_ctx(
                &format!("{}/v1/transcribe", stt.uri()),
                workspace.path(),
                tx,
            );
            let mut config = (*ctx.config).clone();
            config.mention_only = true;
            ctx.config = Arc::new(config);

            let _guards = register_event_handlers(&client, &ctx);
            let json = plain_reply_event(
                "$reply-voice:localhost",
                "$botvoice:localhost",
                "what did you say?",
            );
            matrix
                .sync_room(
                    &client,
                    JoinedRoomBuilder::new(test_room()).add_timeline_event(timeline_raw(&json)),
                )
                .await;

            let msg = recv_forwarded(&mut rx).await;
            assert!(
                msg.content
                    .contains(&format!("[voice transcript]: {TRANSCRIPT}")),
                "admitted reply must still attach parent media once: {}",
                msg.content
            );
            assert_stt_received_the_wav(&stt.received_requests().await.unwrap(), &wav);
        }
        fn text_event(
            event_id: &str,
            body: &str,
            relates_to: serde_json::Value,
        ) -> serde_json::Value {
            let mut content = serde_json::json!({ "msgtype": "m.text", "body": body });
            if !relates_to.is_null() {
                content["m.relates_to"] = relates_to;
            }
            serde_json::json!({
                "type": "m.room.message",
                "event_id": event_id,
                "sender": "@alice:localhost",
                "origin_server_ts": 1_000_000u64,
                "content": content,
            })
        }

        fn edit_event(event_id: &str, replaces: &str) -> serde_json::Value {
            serde_json::json!({
                "type": "m.room.message",
                "event_id": event_id,
                "sender": "@alice:localhost",
                "origin_server_ts": 1_000_010u64,
                "content": {
                    "msgtype": "m.text",
                    "body": "* fixed",
                    "m.new_content": { "msgtype": "m.text", "body": "fixed" },
                    "m.relates_to": { "rel_type": "m.replace", "event_id": replaces },
                }
            })
        }

        async fn mount_room_event(matrix: &MatrixMockServer, response: ResponseTemplate) {
            Mock::given(method("GET"))
                .and(path_regex(format!(
                    r"^/_matrix/client/v3/rooms/{}/event/[^/]+$",
                    test_room()
                )))
                .respond_with(response)
                .mount(matrix.server())
                .await;
        }

        /// Sync `events` through the registered inbound handler and return
        /// what it forwarded. `fetched` answers every `/event/` lookup.
        async fn forward_events(
            fetched: &serde_json::Value,
            events: &[serde_json::Value],
            threads_seen: Arc<TokioRwLock<HashSet<matrix_sdk::ruma::OwnedEventId>>>,
        ) -> Vec<zeroclaw_api::channel::ChannelMessage> {
            let matrix = MatrixMockServer::new().await;
            let client = matrix.client_builder().build().await;
            matrix.sync_joined_room(&client, test_room()).await;
            mount_room_event(&matrix, ResponseTemplate::new(200).set_body_json(fetched)).await;
            let workspace = tempfile::tempdir().unwrap();
            let (tx, mut rx) = mpsc::channel(8);
            let mut ctx = handler_ctx_with_resolver(None, workspace.path(), tx);
            ctx.threads_seen = threads_seen;
            let _guards = register_event_handlers(&client, &ctx);
            let mut builder = JoinedRoomBuilder::new(test_room());
            for event in events {
                builder = builder.add_timeline_event(timeline_raw(event));
            }
            matrix.sync_room(&client, builder).await;
            let mut out = Vec::new();
            for _ in events {
                out.push(recv_forwarded(&mut rx).await);
            }
            out
        }

        #[tokio::test]
        async fn reply_fallback_is_stripped_from_forwarded_content() {
            let parent = text_event(
                "$parent:localhost",
                "first line\nsecond line",
                serde_json::Value::Null,
            );
            for content in ["what about this?", "/goal status"] {
                let reply = text_event(
                    "$reply:localhost",
                    &format!("> <@bob:localhost> first line\n> second line\n\n{content}"),
                    serde_json::json!({ "m.in_reply_to": { "event_id": "$parent:localhost" } }),
                );
                let forwarded = forward_events(
                    &parent,
                    &[reply],
                    Arc::new(TokioRwLock::new(HashSet::new())),
                )
                .await;

                assert_eq!(
                    forwarded[0].content, content,
                    "the quoted reply fallback must not reach the agent"
                );
            }
        }

        #[tokio::test]
        async fn reply_fallback_free_quotes_reach_agent_unchanged() {
            let parent = text_event("$parent:localhost", "parent text", serde_json::Value::Null);
            let bodies = [
                "> quoted text\n\nExplain the quote.",
                "> quote-only message",
            ];
            let replies: Vec<_> = bodies
                .iter()
                .enumerate()
                .map(|(index, body)| {
                    text_event(
                        &format!("$quoted-reply-{index}:localhost"),
                        body,
                        serde_json::json!({ "m.in_reply_to": { "event_id": "$parent:localhost" } }),
                    )
                })
                .collect();
            let forwarded = forward_events(
                &parent,
                &replies,
                Arc::new(TokioRwLock::new(HashSet::new())),
            )
            .await;

            for (message, body) in forwarded.iter().zip(bodies) {
                assert_eq!(message.content, body);
            }
        }

        #[tokio::test]
        async fn thread_reply_fallback_flag_preserves_user_quotes() {
            let root = text_event("$root:localhost", "root text", serde_json::Value::Null);
            let cases = [
                (true, "> thread quote", "> thread quote"),
                (
                    true,
                    "> <@test_user:localhost> authored quote\n\nExplain the quote.",
                    "> <@test_user:localhost> authored quote\n\nExplain the quote.",
                ),
                (
                    false,
                    "> <@test_user:localhost> parent text\n\n> reply quote",
                    "> reply quote",
                ),
            ];
            let replies: Vec<_> = cases
                .iter()
                .enumerate()
                .map(|(index, (is_falling_back, body, _))| {
                    text_event(
                        &format!("$thread-quote-{index}:localhost"),
                        body,
                        serde_json::json!({
                            "rel_type": "m.thread",
                            "event_id": "$root:localhost",
                            "m.in_reply_to": { "event_id": "$root:localhost" },
                            "is_falling_back": is_falling_back,
                        }),
                    )
                })
                .collect();
            let threads_seen = Arc::new(TokioRwLock::new(HashSet::from([
                matrix_sdk::ruma::owned_event_id!("$root:localhost"),
            ])));
            let forwarded = forward_events(&root, &replies, threads_seen).await;

            for (message, (_, _, expected)) in forwarded.iter().zip(cases) {
                assert_eq!(message.content, expected);
                assert_eq!(message.thread_ts.as_deref(), Some("$root:localhost"));
            }
        }

        #[tokio::test]
        async fn thread_command_reaches_runtime_without_root_preamble() {
            let root = text_event("$root:localhost", "root text", serde_json::Value::Null);
            let in_thread =
                serde_json::json!({ "rel_type": "m.thread", "event_id": "$root:localhost" });
            let threads_seen = Arc::new(TokioRwLock::new(HashSet::new()));
            let forwarded = forward_events(
                &root,
                &[text_event("$cmd:localhost", "/NEW@bot", in_thread)],
                Arc::clone(&threads_seen),
            )
            .await;

            assert_eq!(
                forwarded[0].content, "/NEW@bot",
                "a command in an unseen thread must keep its leading slash"
            );
            assert_eq!(forwarded[0].thread_ts.as_deref(), Some("$root:localhost"));
            assert!(
                threads_seen
                    .read()
                    .await
                    .contains(&matrix_sdk::ruma::owned_event_id!("$root:localhost")),
                "the command consumes the thread's first visit"
            );
        }

        #[tokio::test]
        async fn thread_goal_commands_reach_runtime_verbatim_and_consume_first_visit() {
            let root = text_event("$root:localhost", "root text", serde_json::Value::Null);
            let thread =
                |root: &str| serde_json::json!({ "rel_type": "m.thread", "event_id": root });
            let threads_seen = Arc::new(TokioRwLock::new(HashSet::new()));
            let forwarded = forward_events(
                &root,
                &[
                    text_event("$goal:localhost", "/goal status", thread("$root:localhost")),
                    text_event("$next:localhost", "what next?", thread("$root:localhost")),
                    text_event(
                        "$addressed:localhost",
                        "@bot:localhost: /goal status",
                        thread("$root2:localhost"),
                    ),
                ],
                Arc::clone(&threads_seen),
            )
            .await;

            assert_eq!(forwarded[0].content, "/goal status");
            assert_eq!(forwarded[0].thread_ts.as_deref(), Some("$root:localhost"));
            assert_eq!(forwarded[1].content, "what next?");
            assert_eq!(forwarded[2].content, "/goal status");
            assert_eq!(forwarded[2].thread_ts.as_deref(), Some("$root2:localhost"));
            let visited = threads_seen.read().await;
            assert!(visited.contains(&matrix_sdk::ruma::owned_event_id!("$root:localhost")));
            assert!(visited.contains(&matrix_sdk::ruma::owned_event_id!("$root2:localhost")));
        }

        #[tokio::test]
        async fn thread_control_text_keeps_directive_semantics() {
            let root = text_event("$root:localhost", "root text", serde_json::Value::Null);
            let thread =
                |root: &str| serde_json::json!({ "rel_type": "m.thread", "event_id": root });
            let forwarded = forward_events(
                &root,
                &[
                    text_event(
                        "$think:localhost",
                        "/think:off explain briefly",
                        thread("$r1:localhost"),
                    ),
                    text_event("$bare:localhost", "/think:off", thread("$r3:localhost")),
                ],
                Arc::new(TokioRwLock::new(HashSet::new())),
            )
            .await;

            assert_eq!(
                forwarded[0].content,
                "/think:off [Thread root from @alice:localhost]: root text\n\nexplain briefly",
                "the directive stays leading and the question keeps the root context"
            );
            for message in [&forwarded[0], &forwarded[1]] {
                assert_eq!(
                    zeroclaw_runtime::agent::thinking::parse_thinking_directive(&message.content)
                        .map(|(level, _)| level),
                    Some(zeroclaw_runtime::agent::thinking::ThinkingLevel::Off),
                    "the forwarded directive must still parse: {:?}",
                    message.content
                );
            }
        }

        #[tokio::test]
        async fn thread_path_message_still_gets_root_preamble() {
            let root = text_event("$root:localhost", "root text", serde_json::Value::Null);
            let in_thread =
                serde_json::json!({ "rel_type": "m.thread", "event_id": "$root:localhost" });
            let forwarded = forward_events(
                &root,
                &[text_event(
                    "$path:localhost",
                    "/etc/hosts is the one",
                    in_thread,
                )],
                Arc::new(TokioRwLock::new(HashSet::new())),
            )
            .await;

            assert_eq!(
                forwarded[0].content,
                "[Thread root from @alice:localhost]: root text\n\n/etc/hosts is the one",
                "a path is not a command and keeps the root context"
            );
        }

        #[tokio::test]
        async fn edit_in_thread_takes_thread_root_of_replaced_event() {
            let original = text_event(
                "$orig:localhost",
                "typo",
                serde_json::json!({ "rel_type": "m.thread", "event_id": "$root:localhost" }),
            );
            // The root context preamble is already established for this thread.
            let threads_seen = Arc::new(TokioRwLock::new(HashSet::from([
                matrix_sdk::ruma::owned_event_id!("$root:localhost"),
            ])));
            let forwarded = forward_events(
                &original,
                &[edit_event("$edit:localhost", "$orig:localhost")],
                threads_seen,
            )
            .await;

            assert_eq!(forwarded[0].id, "$edit:localhost");
            assert_eq!(
                forwarded[0].thread_ts.as_deref(),
                Some("$root:localhost"),
                "an edit belongs to the thread of the message it replaces"
            );
            assert_eq!(
                forwarded[0].interruption_scope_id.as_deref(),
                Some("$root:localhost")
            );
        }

        #[tokio::test]
        async fn edit_is_dropped_when_replaced_event_cannot_be_fetched() {
            let matrix = MatrixMockServer::new().await;
            let client = matrix.client_builder().build().await;
            matrix.sync_joined_room(&client, test_room()).await;
            mount_room_event(
                &matrix,
                ResponseTemplate::new(404).set_body_json(serde_json::json!({
                    "errcode": "M_NOT_FOUND",
                    "error": "Event not found"
                })),
            )
            .await;
            let workspace = tempfile::tempdir().unwrap();
            let (tx, mut rx) = mpsc::channel(8);
            let ctx = handler_ctx_with_resolver(None, workspace.path(), tx);
            let _guards = register_event_handlers(&client, &ctx);
            matrix
                .sync_room(
                    &client,
                    JoinedRoomBuilder::new(test_room()).add_timeline_event(timeline_raw(
                        &edit_event("$edit:localhost", "$orig:localhost"),
                    )),
                )
                .await;

            assert!(
                tokio::time::timeout(Duration::from_millis(300), rx.recv())
                    .await
                    .is_err(),
                "an edit whose conversation cannot be resolved must not be forwarded"
            );
        }

        #[tokio::test]
        async fn goal_shaped_edit_is_dropped_when_replaced_event_cannot_be_fetched() {
            let matrix = MatrixMockServer::new().await;
            let client = matrix.client_builder().build().await;
            matrix.sync_joined_room(&client, test_room()).await;
            mount_room_event(
                &matrix,
                ResponseTemplate::new(404).set_body_json(serde_json::json!({
                    "errcode": "M_NOT_FOUND",
                    "error": "Event not found"
                })),
            )
            .await;
            let workspace = tempfile::tempdir().unwrap();
            let (tx, mut rx) = mpsc::channel(8);
            let ctx = handler_ctx_with_resolver(None, workspace.path(), tx);
            let _guards = register_event_handlers(&client, &ctx);
            let mut edit = edit_event("$edit:localhost", "$orig:localhost");
            edit["content"]["body"] = serde_json::json!("/goal cancel");
            edit["content"]["m.new_content"]["body"] = serde_json::json!("/goal cancel");
            matrix
                .sync_room(
                    &client,
                    JoinedRoomBuilder::new(test_room()).add_timeline_event(timeline_raw(&edit)),
                )
                .await;

            assert!(
                tokio::time::timeout(Duration::from_millis(300), rx.recv())
                    .await
                    .is_err(),
                "a Goal command must not be forwarded under a guessed edit scope"
            );
            assert!(
                matrix
                    .server()
                    .received_requests()
                    .await
                    .unwrap()
                    .iter()
                    .any(|request| request.url.path().contains("/event/")),
                "the edit must attempt to resolve its original event"
            );
            assert!(ctx.threads_seen.read().await.is_empty());
        }

        #[tokio::test]
        async fn edit_of_another_senders_message_is_dropped() {
            let matrix = MatrixMockServer::new().await;
            let client = matrix.client_builder().build().await;
            matrix.sync_joined_room(&client, test_room()).await;
            let mut original = text_event(
                "$orig:localhost",
                "theirs",
                serde_json::json!({ "rel_type": "m.thread", "event_id": "$root:localhost" }),
            );
            original["sender"] = serde_json::json!("@mallory:localhost");
            mount_room_event(&matrix, ResponseTemplate::new(200).set_body_json(&original)).await;
            let workspace = tempfile::tempdir().unwrap();
            let (tx, mut rx) = mpsc::channel(8);
            let ctx = handler_ctx_with_resolver(None, workspace.path(), tx);
            let _guards = register_event_handlers(&client, &ctx);
            matrix
                .sync_room(
                    &client,
                    JoinedRoomBuilder::new(test_room()).add_timeline_event(timeline_raw(
                        &edit_event("$edit:localhost", "$orig:localhost"),
                    )),
                )
                .await;

            assert!(
                tokio::time::timeout(Duration::from_millis(300), rx.recv())
                    .await
                    .is_err(),
                "an edit Matrix would reject must not inherit the target's conversation"
            );
        }

        #[tokio::test]
        async fn edit_of_top_level_message_anchors_on_replaced_event() {
            let original = text_event("$orig:localhost", "typo", serde_json::Value::Null);
            let forwarded = forward_events(
                &original,
                &[edit_event("$edit:localhost", "$orig:localhost")],
                Arc::new(TokioRwLock::new(HashSet::new())),
            )
            .await;

            assert_eq!(
                forwarded[0].thread_ts.as_deref(),
                Some("$orig:localhost"),
                "an edit is never a thread root; it reuses the replaced message's thread"
            );
            assert_eq!(forwarded[0].interruption_scope_id, None);
        }

        #[tokio::test]
        async fn sync_ingress_reaction_winner_consumes_late_replies_but_preserves_unknown_chat() {
            let matrix = MatrixMockServer::new().await;
            let client = matrix.client_builder().build().await;
            matrix.sync_joined_room(&client, test_room()).await;
            let workspace = tempfile::tempdir().unwrap();
            let (tx, mut messages) = mpsc::channel(4);
            let mut ctx = handler_ctx_with_resolver(None, workspace.path(), tx);
            ctx.peer_resolver = Arc::new(|| vec!["@operator:localhost".to_string()]);
            let (sender, receiver) = oneshot::channel();
            ctx.pending_approvals.lock().await.pending.insert(
                "APPROVAL".to_string(),
                crate::matrix::approval::Pending {
                    strict_session_prompt_approval: false,
                    sender,
                    destination: test_room().to_string(),

                    registration: std::sync::Arc::new(()),
                    message_id: Some("$prompt:localhost".to_string()),
                },
            );
            let _guards = register_event_handlers(&client, &ctx);
            for (id, sender, key) in [
                (
                    "$bot-seed:localhost",
                    client.user_id().unwrap().as_str(),
                    "✅",
                ),
                ("$other:localhost", "@operator:localhost", "👍"),
                ("$unauthorized:localhost", "@intruder:localhost", "✅"),
            ] {
                let event = serde_json::json!({
                    "type":"m.reaction", "event_id":id, "sender":sender, "origin_server_ts":1,
                    "content":{"m.relates_to":{"rel_type":"m.annotation","event_id":"$prompt:localhost","key":key}}
                });
                matrix
                    .sync_room(
                        &client,
                        JoinedRoomBuilder::new(test_room())
                            .add_timeline_event(timeline_raw(&event)),
                    )
                    .await;
                assert_eq!(ctx.pending_approvals.lock().await.pending.len(), 1);
            }
            let event = serde_json::json!({
                "type":"m.reaction", "event_id":"$decision:localhost", "sender":"@operator:localhost", "origin_server_ts":2,
                "content":{"m.relates_to":{"rel_type":"m.annotation","event_id":"$prompt:localhost","key":"❌️"}}
            });
            matrix
                .sync_room(
                    &client,
                    JoinedRoomBuilder::new(test_room()).add_timeline_event(timeline_raw(&event)),
                )
                .await;
            assert_eq!(receiver.await.unwrap(), ChannelApprovalResponse::Deny);
            assert!(ctx.pending_approvals.lock().await.pending.is_empty());
            assert!(messages.try_recv().is_err());

            // A competing typed answer to the settled prompt remains protocol
            // traffic. An unknown token-shaped message is still ordinary chat.
            for (id, sender, body) in [
                (
                    "$late-answer:localhost",
                    "@operator:localhost",
                    "APPROVAL always",
                ),
                (
                    "$late-unauthorized:localhost",
                    "@intruder:localhost",
                    "APPROVAL approve",
                ),
            ] {
                let event = serde_json::json!({
                    "type":"m.room.message", "event_id":id, "sender":sender, "origin_server_ts":3,
                    "content":{"msgtype":"m.text","body":body}
                });
                matrix
                    .sync_room(
                        &client,
                        JoinedRoomBuilder::new(test_room())
                            .add_timeline_event(timeline_raw(&event)),
                    )
                    .await;
            }
            assert!(
                tokio::time::timeout(Duration::from_millis(200), messages.recv())
                    .await
                    .is_err(),
                "a typed loser after a reaction must not dispatch a model turn"
            );
            let unknown = serde_json::json!({
                "type":"m.room.message", "event_id":"$unknown-token:localhost", "sender":"@operator:localhost", "origin_server_ts":4,
                "content":{"msgtype":"m.text","body":"UNKNOWN1 approve"}
            });
            matrix
                .sync_room(
                    &client,
                    JoinedRoomBuilder::new(test_room()).add_timeline_event(timeline_raw(&unknown)),
                )
                .await;
            assert_eq!(
                recv_forwarded(&mut messages).await.content,
                "UNKNOWN1 approve"
            );
        }

        #[tokio::test]
        async fn sync_ingress_consumes_late_replies_after_timeout_or_cancellation_in_any_room() {
            let matrix = MatrixMockServer::new().await;
            let client = matrix.client_builder().build().await;
            let other_room = room_id!("!other:localhost");
            matrix.sync_joined_room(&client, test_room()).await;
            matrix.sync_joined_room(&client, other_room).await;
            let workspace = tempfile::tempdir().unwrap();
            let (tx, mut messages) = mpsc::channel(4);
            let mut ctx = handler_ctx_with_resolver(None, workspace.path(), tx);
            ctx.peer_resolver = Arc::new(|| vec!["@operator:localhost".to_string()]);
            let mut guards = Vec::new();
            for token in ["TIMEOUT1", "CANCEL01"] {
                let (sender, _receiver) = oneshot::channel();
                let registration = Arc::new(());
                ctx.pending_approvals.lock().await.pending.insert(
                    token.to_string(),
                    crate::matrix::approval::Pending {
                        strict_session_prompt_approval: false,
                        sender,
                        destination: test_room().to_string(),
                        registration: Arc::clone(&registration),
                        message_id: Some(format!("${token}:localhost")),
                    },
                );
                guards.push(crate::matrix::approval::Guard::new(
                    Arc::clone(&ctx.pending_approvals),
                    token.to_string(),
                    registration,
                ));
            }
            // The timeout arm calls `remove`; a dropped request runs `Drop`.
            let cancelled = guards.pop().unwrap();
            let mut timed_out = guards.pop().unwrap();
            timed_out.remove().await;
            drop(cancelled);
            assert!(ctx.pending_approvals.lock().await.pending.is_empty());

            let _handlers = register_event_handlers(&client, &ctx);
            for (id, room, body) in [
                ("$late-timeout:localhost", test_room(), "TIMEOUT1 always"),
                ("$late-cancel:localhost", test_room(), "CANCEL01 approve"),
                ("$late-other-room:localhost", other_room, "TIMEOUT1 deny"),
            ] {
                let event = serde_json::json!({
                    "type":"m.room.message", "event_id":id, "sender":"@operator:localhost",
                    "origin_server_ts":1, "content":{"msgtype":"m.text","body":body}
                });
                matrix
                    .sync_room(
                        &client,
                        JoinedRoomBuilder::new(room).add_timeline_event(timeline_raw(&event)),
                    )
                    .await;
            }
            assert!(
                tokio::time::timeout(Duration::from_millis(200), messages.recv())
                    .await
                    .is_err(),
                "a late reply to a retired approval must not dispatch a model turn"
            );
            // The other room still dispatches ordinary chat, so the silence
            // above comes from retired-token consumption, not room admission.
            let chat = serde_json::json!({
                "type":"m.room.message", "event_id":"$chat:localhost", "sender":"@operator:localhost",
                "origin_server_ts":2, "content":{"msgtype":"m.text","body":"hello"}
            });
            matrix
                .sync_room(
                    &client,
                    JoinedRoomBuilder::new(other_room).add_timeline_event(timeline_raw(&chat)),
                )
                .await;
            assert_eq!(recv_forwarded(&mut messages).await.content, "hello");
        }

        #[tokio::test]
        async fn sync_ingress_suppresses_rejected_approval_replies_and_delivers_authorized_one() {
            let matrix = MatrixMockServer::new().await;
            let client = matrix.client_builder().build().await;
            matrix.sync_joined_room(&client, test_room()).await;
            let (tx, mut inbound_rx) = mpsc::channel(4);
            let ctx = HandlerCtx {
                config: Arc::new(MatrixConfig {
                    allowed_rooms: vec![test_room().to_string()],
                    ..MatrixConfig::default()
                }),
                alias: "test".to_string(),
                peer_resolver: Arc::new(|| vec!["@operator:localhost".to_string()]),
                transcription: None,
                workspace_dir: None,
                tx,
                pending_approvals: Arc::new(TokioMutex::new(
                    crate::matrix::approval::State::default(),
                )),
                threads_seen: Arc::new(TokioRwLock::new(HashSet::new())),
                bot_user_id: user_id!("@bot:localhost").to_owned(),
                bot_display_name: Arc::new(TokioRwLock::new(None)),
                initial_sync_done: Arc::new(AtomicBool::new(true)),
                undecryptable_seen: Arc::new(TokioMutex::new(HashSet::new())),
                client: None,
                owner_notice_room: Arc::new(TokioMutex::new(None)),
                owner_notice_throttle: Arc::new(std::sync::Mutex::new(
                    std::collections::HashMap::new(),
                )),
            };
            let (approved_tx, approved_rx) = oneshot::channel();
            let (wrong_tx, _wrong_rx) = oneshot::channel();
            let (unauthorized_tx, _unauthorized_rx) = oneshot::channel();
            {
                let mut approvals = ctx.pending_approvals.lock().await;
                approvals.pending.insert(
                    "AUTH0001".into(),
                    crate::matrix::approval::Pending {
                        strict_session_prompt_approval: false,
                        registration: std::sync::Arc::new(()),
                        message_id: None,
                        sender: approved_tx,
                        destination: test_room().to_string(),
                    },
                );
                approvals.pending.insert(
                    "WRONG001".into(),
                    crate::matrix::approval::Pending {
                        strict_session_prompt_approval: false,
                        registration: std::sync::Arc::new(()),
                        message_id: None,
                        sender: wrong_tx,
                        destination: "!other:localhost".into(),
                    },
                );
                approvals.pending.insert(
                    "OTHER001".into(),
                    crate::matrix::approval::Pending {
                        strict_session_prompt_approval: false,
                        registration: std::sync::Arc::new(()),
                        message_id: None,
                        sender: unauthorized_tx,
                        destination: test_room().to_string(),
                    },
                );
            }

            let _guards = register_event_handlers(&client, &ctx);
            let approved = serde_json::json!({
                "type": "m.room.message",
                "event_id": "$approved:localhost",
                "sender": "@operator:localhost",
                "origin_server_ts": 1_000_000u64,
                "content": { "msgtype": "m.text", "body": "AUTH0001 approve" }
            });
            let wrong_destination = serde_json::json!({
                "type": "m.room.message",
                "event_id": "$wrong-destination:localhost",
                "sender": "@operator:localhost",
                "origin_server_ts": 1_000_001u64,
                "content": { "msgtype": "m.text", "body": "WRONG001 deny" }
            });
            let unauthorized = serde_json::json!({
                "type": "m.room.message",
                "event_id": "$unauthorized:localhost",
                "sender": "@other:localhost",
                "origin_server_ts": 1_000_002u64,
                "content": { "msgtype": "m.text", "body": "OTHER001 deny" }
            });
            matrix
                .sync_room(
                    &client,
                    JoinedRoomBuilder::new(test_room())
                        .add_timeline_event(timeline_raw(&approved))
                        .add_timeline_event(timeline_raw(&wrong_destination))
                        .add_timeline_event(timeline_raw(&unauthorized)),
                )
                .await;

            assert_eq!(
                tokio::time::timeout(Duration::from_secs(5), approved_rx)
                    .await
                    .expect("sync ingress should resolve the authorized approval")
                    .expect("sync ingress should resolve the authorized approval"),
                ChannelApprovalResponse::Approve
            );
            assert!(
                tokio::time::timeout(Duration::from_millis(200), inbound_rx.recv())
                    .await
                    .is_err(),
                "approval-shaped events must not reach agent dispatch"
            );
            let approvals = ctx.pending_approvals.lock().await;
            assert!(approvals.pending.contains_key("WRONG001"));
            assert!(approvals.pending.contains_key("OTHER001"));
        }

        // ── invite auto-accept (StrippedRoomMemberEvent) ──────────────────

        fn invite_room() -> &'static RoomId {
            room_id!("!invite-room:localhost")
        }

        /// The gate must mirror message-path admission: peer allowlist AND
        /// (when configured) the room allowlist decide, with an empty
        /// allowlist meaning "allow all".
        #[test]
        fn invite_admission_mirrors_message_gating() {
            let open = vec!["*".to_string()];
            let listed = vec!["@alice:localhost".to_string()];
            assert_eq!(
                invite_admission(&listed, &[], "!r:localhost", "@alice:localhost"),
                InviteDecision::Accept
            );
            assert_eq!(
                invite_admission(
                    &listed,
                    &["!r:localhost".to_string()],
                    "!r:localhost",
                    "@alice:localhost"
                ),
                InviteDecision::Accept
            );
            assert_eq!(
                invite_admission(&listed, &[], "!r:localhost", "@mallory:localhost"),
                InviteDecision::NotAllowed,
                "a sender outside the peer set must not be able to pull the bot into a room"
            );
            assert_eq!(
                invite_admission(
                    &open,
                    &["!other:localhost".to_string()],
                    "!r:localhost",
                    "@alice:localhost"
                ),
                InviteDecision::NotAllowed,
                "rooms outside a configured allowlist must stay unjoined"
            );
            assert_eq!(
                invite_admission(&[], &[], "!r:localhost", "@alice:localhost"),
                InviteDecision::NotAllowed,
                "an empty peer set must deny every inviter"
            );
        }

        /// A `*` grant lets anyone talk to the bot in rooms it is already in,
        /// but must not let anyone choose a new room for it unless the room
        /// allowlist bounds where it can go.
        #[test]
        fn invite_admission_wildcard_needs_named_inviter_or_room_allowlist() {
            let open = vec!["*".to_string()];
            assert_eq!(
                invite_admission(&open, &[], "!r:localhost", "@anyone:localhost"),
                InviteDecision::WildcardOnly,
                "an open peer set with no room allowlist must not auto-join"
            );
            assert_eq!(
                invite_admission(
                    &open,
                    &["!r:localhost".to_string()],
                    "!r:localhost",
                    "@anyone:localhost"
                ),
                InviteDecision::Accept,
                "a room allowlist bounds the wildcard, so a listed room may be joined"
            );
            let open_and_named = vec!["*".to_string(), "@alice:localhost".to_string()];
            assert_eq!(
                invite_admission(&open_and_named, &[], "!r:localhost", "@alice:localhost"),
                InviteDecision::Accept,
                "an inviter named alongside the wildcard is admitted by name"
            );
            assert_eq!(
                invite_admission(&open_and_named, &[], "!r:localhost", "@bob:localhost"),
                InviteDecision::WildcardOnly
            );
            let open_with_deny = vec!["*".to_string(), "!@alice:localhost".to_string()];
            assert_eq!(
                invite_admission(&open_with_deny, &[], "!r:localhost", "@alice:localhost"),
                InviteDecision::NotAllowed,
                "a deny still wins over the wildcard"
            );
        }

        /// A stripped `m.room.member` event as matrix-sdk delivers it in an
        /// invited room's `invite_state`. Built by hand rather than with
        /// matrix-sdk-test's `stripped_state_event!`, which expands to
        /// `::ruma::…` and so only compiles in crates depending on ruma
        /// directly; this crate reaches ruma through `matrix_sdk::ruma`.
        fn member_event(
            sender: &str,
            target: &str,
            membership: &str,
        ) -> Raw<AnyStrippedStateEvent> {
            Raw::new(&::serde_json::json!({
                "type": "m.room.member",
                "sender": sender,
                "state_key": target,
                "content": { "membership": membership }
            }))
            .expect("a static member event serializes")
            .cast_unchecked()
        }

        fn invite_ctx(peers: Vec<String>, allowed_rooms: Vec<String>) -> HandlerCtx {
            let (tx, _rx) = mpsc::channel(1);
            HandlerCtx {
                config: Arc::new(MatrixConfig {
                    allowed_rooms,
                    ..MatrixConfig::default()
                }),
                alias: "test".to_string(),
                peer_resolver: Arc::new(move || peers.clone()),
                transcription: None,
                workspace_dir: None,
                tx,
                pending_approvals: Arc::new(TokioMutex::new(
                    crate::matrix::approval::State::default(),
                )),
                threads_seen: Arc::new(TokioRwLock::new(HashSet::new())),
                bot_user_id: user_id!("@bot:localhost").to_owned(),
                bot_display_name: Arc::new(TokioRwLock::new(None)),
                initial_sync_done: Arc::new(AtomicBool::new(true)),
                undecryptable_seen: Arc::new(TokioMutex::new(HashSet::new())),
                client: None,
                owner_notice_room: Arc::new(TokioMutex::new(None)),
                owner_notice_throttle: Arc::new(std::sync::Mutex::new(
                    std::collections::HashMap::new(),
                )),
            }
        }

        /// Sync `invite_room()` as an invited room carrying `event`, with a
        /// succeeding `/join` mock mounted, and report how many `/join`
        /// requests reached the homeserver plus the room's resulting state.
        ///
        /// The join is spawned off the sync path, so an admitted invite is
        /// awaited until the room turns `Joined`; a denied one gets a grace
        /// period in which a wrongly spawned join would land on the mock. The
        /// mock answers 200 on purpose: a missing mock would 404 a wrong join
        /// and leave the room `Invited`, so state alone cannot prove denial.
        async fn deliver_invite(
            ctx: &HandlerCtx,
            event: Raw<AnyStrippedStateEvent>,
            expect_join: bool,
        ) -> (usize, RoomState) {
            deliver_invite_state(ctx, vec![event], expect_join).await
        }

        /// [`deliver_invite`] with the whole `invite_state` list, in order.
        async fn deliver_invite_state(
            ctx: &HandlerCtx,
            events: Vec<Raw<AnyStrippedStateEvent>>,
            expect_join: bool,
        ) -> (usize, RoomState) {
            let matrix = MatrixMockServer::new().await;
            // Log in as the bot `invite_ctx` names, so `Room::invite_details`
            // reads the same member event the handler's target guard matched.
            let client = matrix
                .client_builder()
                .logged_in_with_token(
                    "token".to_owned(),
                    user_id!("@bot:localhost").to_owned(),
                    matrix_sdk::ruma::device_id!("BOTDEVICE").to_owned(),
                )
                .build()
                .await;
            let join_mock = matrix
                .mock_room_join(invite_room())
                .ok()
                .named("room join")
                .mount_as_scoped()
                .await;
            let _guards = register_event_handlers(&client, ctx);
            let room = matrix
                .sync_room(
                    &client,
                    InvitedRoomBuilder::new(invite_room()).add_state_bulk(events),
                )
                .await;
            if expect_join {
                tokio::time::timeout(Duration::from_secs(5), async {
                    while room.state() != RoomState::Joined {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                })
                .await
                .expect("an admitted invite must join within 5s");
            } else {
                tokio::time::sleep(Duration::from_millis(250)).await;
            }
            (join_mock.received_requests().await.len(), room.state())
        }

        #[tokio::test]
        async fn sync_ingress_accepts_invite_from_allowed_peer() {
            let ctx = invite_ctx(vec!["@friend:localhost".to_string()], vec![]);
            let event = member_event("@friend:localhost", "@bot:localhost", "invite");
            assert_eq!(
                deliver_invite(&ctx, event, true).await,
                (1, RoomState::Joined),
                "an invite from an allowed peer must join the room exactly once"
            );
        }

        #[tokio::test]
        async fn sync_ingress_declines_invite_from_non_allowed_peer() {
            let ctx = invite_ctx(vec!["@friend:localhost".to_string()], vec![]);
            let event = member_event("@evil:localhost", "@bot:localhost", "invite");
            assert_eq!(
                deliver_invite(&ctx, event, false).await,
                (0, RoomState::Invited),
                "an invite from a non-allowed peer must not join the bot"
            );
        }

        #[tokio::test]
        async fn sync_ingress_declines_invite_into_room_outside_allowlist() {
            let ctx = invite_ctx(
                vec!["*".to_string()],
                vec!["!other-room:localhost".to_string()],
            );
            let event = member_event("@friend:localhost", "@bot:localhost", "invite");
            assert_eq!(
                deliver_invite(&ctx, event, false).await,
                (0, RoomState::Invited),
                "an allowed peer must not pull the bot into a room outside allowed_rooms"
            );
        }

        #[tokio::test]
        async fn sync_ingress_declines_invite_admitted_only_by_wildcard() {
            let ctx = invite_ctx(vec!["*".to_string()], vec![]);
            let event = member_event("@stranger:localhost", "@bot:localhost", "invite");
            assert_eq!(
                deliver_invite(&ctx, event, false).await,
                (0, RoomState::Invited),
                "an open peer set with no room allowlist must not let anyone pull the bot in"
            );
        }

        /// A hostile inviting server can put a member event for the bot that
        /// names an allowed peer into its unsigned `invite_room_state`. The
        /// homeserver appends the real invite last, and only that one decides.
        #[tokio::test]
        async fn sync_ingress_ignores_forged_invite_in_stripped_state() {
            let ctx = invite_ctx(vec!["@friend:localhost".to_string()], vec![]);
            let forged = member_event("@friend:localhost", "@bot:localhost", "invite");
            let real = member_event("@evil:localhost", "@bot:localhost", "invite");
            assert_eq!(
                deliver_invite_state(&ctx, vec![forged, real], false).await,
                (0, RoomState::Invited),
                "a forged stripped invite naming an allowed peer must not join the bot"
            );
        }

        /// A stray member event for the bot earlier in `invite_state` must
        /// neither block the real invite from an allowed peer nor cause a
        /// second join: only the event matching the stored invite proceeds.
        #[tokio::test]
        async fn sync_ingress_accepts_real_invite_after_unrelated_forged_one() {
            let ctx = invite_ctx(vec!["@friend:localhost".to_string()], vec![]);
            let forged = member_event("@evil:localhost", "@bot:localhost", "invite");
            let real = member_event("@friend:localhost", "@bot:localhost", "invite");
            assert_eq!(
                deliver_invite_state(&ctx, vec![forged, real], true).await,
                (1, RoomState::Joined),
                "the stored invite from an allowed peer must join exactly once"
            );
        }

        #[tokio::test]
        async fn sync_ingress_ignores_invites_targeting_other_users() {
            // Even from a named peer, a stripped member event naming someone
            // else is not OUR invite and must not join anything. The peer is
            // named rather than `*` so the wildcard guard cannot mask this one.
            let ctx = invite_ctx(vec!["@alice:localhost".to_string()], vec![]);
            let event = member_event("@alice:localhost", "@carol:localhost", "invite");
            assert_eq!(
                deliver_invite(&ctx, event, false).await,
                (0, RoomState::Invited),
                "an invite for another user must not join the bot"
            );
        }

        #[tokio::test]
        async fn sync_ingress_ignores_non_invite_membership_for_bot() {
            let ctx = invite_ctx(vec!["@alice:localhost".to_string()], vec![]);
            let event = member_event("@alice:localhost", "@bot:localhost", "leave");
            assert_eq!(
                deliver_invite(&ctx, event, false).await,
                (0, RoomState::Invited),
                "only an `invite` membership for the bot may trigger a join"
            );
        }
    }

    mod markers {
        use super::super::markers::{MarkerKind, parse};

        #[test]
        fn empty_text_yields_no_markers() {
            let (text, ms) = parse("");
            assert_eq!(text, "");
            assert!(ms.is_empty());
        }

        #[test]
        fn plain_text_passthrough() {
            let (text, ms) = parse("hello world");
            assert_eq!(text, "hello world");
            assert!(ms.is_empty());
        }

        #[test]
        fn single_image_marker_extracted() {
            let (text, ms) = parse("[image:https://example.com/cat.jpg]");
            assert_eq!(text, "");
            assert_eq!(ms.len(), 1);
            assert_eq!(ms[0].kind, MarkerKind::Image);
            assert_eq!(ms[0].target, "https://example.com/cat.jpg");
        }

        #[test]
        fn voice_marker_distinct_from_audio() {
            let (_, ms) = parse("[voice:/tmp/note.ogg] [audio:/tmp/song.mp3]");
            assert_eq!(ms.len(), 2);
            assert_eq!(ms[0].kind, MarkerKind::Voice);
            assert_eq!(ms[1].kind, MarkerKind::Audio);
        }

        #[test]
        fn echoed_media_placeholder_delivered_as_prose() {
            // A text-only model sees the degradation placeholder in its
            // history and may repeat it; the reply must reach the room as
            // readable text, not as a marker or a stray bracket span.
            let reply = format!(
                "I can't view that, it shows as {}.",
                zeroclaw_providers::multimodal::MEDIA_PLACEHOLDER
            );
            let (text, ms) = parse(&reply);
            assert_eq!(text, reply);
            assert!(ms.is_empty());
            assert!(!text.contains('['));
        }

        #[test]
        fn multiple_markers_with_text_in_between() {
            let (text, ms) =
                parse("before [image:https://x/y.jpg] middle [file:/tmp/doc.pdf] after");
            assert_eq!(text, "before  middle  after");
            assert_eq!(ms.len(), 2);
            assert_eq!(ms[0].kind, MarkerKind::Image);
            assert_eq!(ms[1].kind, MarkerKind::File);
        }

        #[test]
        fn malformed_marker_left_in_text() {
            let (text, ms) = parse("foo [image: bar");
            assert_eq!(text, "foo [image: bar");
            assert!(ms.is_empty());
        }

        #[test]
        fn unknown_keyword_left_in_text() {
            let (text, ms) = parse("[banana:fruit]");
            assert_eq!(text, "[banana:fruit]");
            assert!(ms.is_empty());
        }

        #[test]
        fn empty_target_left_in_text() {
            let (text, ms) = parse("[image:]");
            assert_eq!(text, "[image:]");
            assert!(ms.is_empty());
        }

        #[test]
        fn marker_with_newline_inside_left_in_text() {
            let (text, ms) = parse("[image:a\nb]");
            assert!(text.contains("[image:a"));
            assert!(ms.is_empty());
        }
    }

    mod approval {
        use super::super::approval::{
            TOKEN_LEN, build_prompt_message, generate_token, generate_token_default, parse_reply,
        };
        use rand::SeedableRng;
        use rand::rngs::StdRng;
        use std::collections::HashSet;
        use zeroclaw_api::channel::ChannelApprovalResponse;

        async fn try_resolve_reaction(
            pending: &tokio::sync::Mutex<crate::matrix::approval::State>,
            event: &matrix_sdk::ruma::events::reaction::OriginalSyncReactionEvent,
            bot_user_id: Option<&matrix_sdk::ruma::UserId>,
            peers: &[String],
            allowed_rooms: &[String],
            room_id: &str,
        ) -> bool {
            super::super::approval::try_resolve_reaction(
                super::super::approval::ReactionPolicy {
                    pending,
                    bot_user_id,
                    peers,
                    allowed_rooms,
                },
                &event.sender,
                &event.content.relates_to.event_id,
                &event.content.relates_to.key,
                room_id,
            )
            .await
        }

        fn reaction(
            sender: &str,
            target: &str,
            key: &str,
        ) -> matrix_sdk::ruma::events::reaction::OriginalSyncReactionEvent {
            serde_json::from_value(serde_json::json!({
                "type": "m.reaction", "event_id": "$reaction:example.invalid",
                "sender": sender, "origin_server_ts": 1,
                "content": {"m.relates_to": {"rel_type": "m.annotation", "event_id": target, "key": key}}
            })).unwrap()
        }

        #[test]
        fn approval_emoji_mapping_is_exact() {
            use super::super::approval::approval_response_for_emoji;
            for (key, response) in [
                ("✅", ChannelApprovalResponse::Approve),
                ("✅\u{fe0f}", ChannelApprovalResponse::Approve),
                ("🔁", ChannelApprovalResponse::AlwaysApprove),
                ("🔁\u{fe0f}", ChannelApprovalResponse::AlwaysApprove),
                ("❌", ChannelApprovalResponse::Deny),
                ("❌\u{fe0f}", ChannelApprovalResponse::Deny),
            ] {
                assert_eq!(approval_response_for_emoji(key), Some(response));
            }
            for key in [
                "",
                "always",
                "👍",
                "✔",
                "☑️",
                "❎",
                " ✅",
                "✅✅",
                "✅\u{fe0e}",
                "🔂",
                "🔄",
                "🔁🔁",
                "❌\u{fe0f}\u{fe0f}",
            ] {
                assert_eq!(approval_response_for_emoji(key), None, "{key:?}");
            }
        }

        #[tokio::test]
        async fn approval_reactions_require_identity_authorization_room_and_live_binding() {
            use matrix_sdk::ruma::user_id;
            let bot = user_id!("@bot:example.invalid");
            let operator = "@operator:example.invalid";
            let room = "!origin:example.invalid";
            let peers = vec![operator.to_string(), bot.to_string()];
            let rooms = vec![room.to_string(), "!other:example.invalid".to_string()];
            for (key, expected) in [
                ("✅", ChannelApprovalResponse::Approve),
                ("🔁", ChannelApprovalResponse::AlwaysApprove),
                ("❌️", ChannelApprovalResponse::Deny),
            ] {
                let pending = tokio::sync::Mutex::new(crate::matrix::approval::State::default());
                let (tx, mut rx) = tokio::sync::oneshot::channel();
                pending.lock().await.pending.insert(
                    "APPROVAL".to_string(),
                    crate::matrix::approval::Pending {
                        strict_session_prompt_approval: false,
                        sender: tx,
                        destination: room.to_string(),

                        registration: std::sync::Arc::new(()),
                        message_id: Some("$prompt:example.invalid".to_string()),
                    },
                );
                for (sender, identity, destination, target, emoji) in [
                    (
                        bot.as_str(),
                        Some(bot),
                        room,
                        "$prompt:example.invalid",
                        key,
                    ),
                    (operator, None, room, "$prompt:example.invalid", key),
                    (
                        "@intruder:example.invalid",
                        Some(bot),
                        room,
                        "$prompt:example.invalid",
                        key,
                    ),
                    (
                        operator,
                        Some(bot),
                        "!other:example.invalid",
                        "$prompt:example.invalid",
                        key,
                    ),
                    (operator, Some(bot), room, "$unbound:example.invalid", key),
                    (operator, Some(bot), room, "$prompt:example.invalid", "👍"),
                ] {
                    assert!(
                        !try_resolve_reaction(
                            &pending,
                            &reaction(sender, target, emoji),
                            identity,
                            &peers,
                            &rooms,
                            destination
                        )
                        .await
                    );
                    assert!(matches!(
                        rx.try_recv(),
                        Err(tokio::sync::oneshot::error::TryRecvError::Empty)
                    ));
                    assert_eq!(pending.lock().await.pending.len(), 1);
                }
                let event = reaction(operator, "$prompt:example.invalid", key);
                assert!(
                    try_resolve_reaction(&pending, &event, Some(bot), &peers, &rooms, room).await
                );
                assert_eq!(rx.await.unwrap(), expected);
                assert!(pending.lock().await.pending.is_empty());
                assert!(
                    !try_resolve_reaction(&pending, &event, Some(bot), &peers, &rooms, room).await
                );
                assert_eq!(
                    pending.lock().await.resolve(
                        "APPROVAL",
                        ChannelApprovalResponse::AlwaysApprove,
                        true,
                        room
                    ),
                    crate::util::PendingApprovalResolution::NotFound
                );
            }
        }

        #[tokio::test]
        async fn approval_reaction_rejects_prompt_in_excluded_room() {
            let room = "!origin:example.invalid";
            let pending = tokio::sync::Mutex::new(crate::matrix::approval::State::default());
            let (sender, mut receiver) = tokio::sync::oneshot::channel();
            pending.lock().await.pending.insert(
                "APPROVAL".into(),
                crate::matrix::approval::Pending {
                    strict_session_prompt_approval: false,
                    sender,
                    destination: room.into(),
                    registration: std::sync::Arc::new(()),
                    message_id: Some("$prompt:example.invalid".into()),
                },
            );
            assert!(
                !try_resolve_reaction(
                    &pending,
                    &reaction("@operator:example.invalid", "$prompt:example.invalid", "✅"),
                    Some(matrix_sdk::ruma::user_id!("@bot:example.invalid")),
                    &["@operator:example.invalid".into()],
                    &["!allowed:example.invalid".into()],
                    room,
                )
                .await
            );
            assert!(matches!(
                receiver.try_recv(),
                Err(tokio::sync::oneshot::error::TryRecvError::Empty)
            ));
            assert_eq!(pending.lock().await.pending.len(), 1);
        }

        fn approval_request() -> zeroclaw_api::channel::ChannelApprovalRequest {
            zeroclaw_api::channel::ChannelApprovalRequest {
                tool_name: "shell".into(),
                arguments_summary: "pwd".into(),
                raw_arguments: None,
                position: None,
                thread_ts: None,
                strict_session_prompt_approval: false,
            }
        }

        fn mock_approval_channel(
            matrix: &matrix_sdk::test_utils::mocks::MatrixMockServer,
            client: matrix_sdk::Client,
        ) -> (tempfile::TempDir, super::super::MatrixChannel) {
            let workspace = tempfile::tempdir().unwrap();
            let channel = super::super::MatrixChannel::new(
                zeroclaw_config::schema::MatrixConfig {
                    homeserver: matrix.server().uri(),
                    access_token: Some("test-token".into()),
                    approval_timeout_secs: 1,
                    ack_reactions: Some(false),
                    ..Default::default()
                },
                "test",
                std::sync::Arc::new(|| vec!["@operator:localhost".into()]),
                workspace.path().to_path_buf(),
            )
            .unwrap();
            channel.client.set(client).unwrap();
            (workspace, channel)
        }

        async fn preexisting_reaction(sender: &str, expected: ChannelApprovalResponse) {
            use matrix_sdk::{ruma::room_id, test_utils::mocks::MatrixMockServer};
            use std::time::Duration;
            use wiremock::{
                Mock, ResponseTemplate,
                matchers::{method, path_regex, query_param, query_param_is_missing},
            };
            use zeroclaw_api::channel::{ApprovalSource, Channel};
            let matrix = MatrixMockServer::new().await;
            let client = matrix.client_builder().build().await;
            matrix.mock_room_state_encryption().plain().mount().await;
            let room = matrix
                .sync_joined_room(&client, room_id!("!room:localhost"))
                .await;
            Mock::given(method("PUT"))
                .and(path_regex("/send/m.room.message/"))
                .respond_with(
                    ResponseTemplate::new(200)
                        .set_body_json(serde_json::json!({"event_id":"$prompt:localhost"}))
                        .set_delay(Duration::from_millis(100)),
                )
                .expect(1)
                .mount(matrix.server())
                .await;
            Mock::given(method("PUT"))
                .and(path_regex("/send/m.reaction/"))
                .respond_with(
                    ResponseTemplate::new(200)
                        .set_body_json(serde_json::json!({"event_id":"$seed:localhost"}))
                        .set_delay(Duration::from_secs(30)),
                )
                .mount(matrix.server())
                .await;
            // Pagination must not hide the early operator tap on the next page.
            Mock::given(method("GET"))
                .and(path_regex("/relations/"))
                .and(query_param_is_missing("from"))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "chunk":[], "next_batch":"early-tap"
                })))
                .expect(1)
                .mount(matrix.server())
                .await;
            let early = serde_json::json!({
                "type":"m.reaction", "event_id":"$early:localhost", "sender":sender,
                "origin_server_ts":1, "room_id":"!room:localhost",
                "content":{"m.relates_to":{"rel_type":"m.annotation", "event_id":"$prompt:localhost", "key":"✅"}}
            });
            Mock::given(method("GET"))
                .and(path_regex("/relations/"))
                .and(query_param("from", "early-tap"))
                .respond_with(
                    ResponseTemplate::new(200).set_body_json(serde_json::json!({"chunk":[early]})),
                )
                .expect(1)
                .mount(matrix.server())
                .await;
            let (_workspace, channel) = mock_approval_channel(&matrix, client.clone());
            let request = approval_request();
            let (result, ()) = tokio::time::timeout(Duration::from_secs(5), async {
                tokio::join!(
                    channel.request_approval_attributed(room.room_id().as_str(), &request),
                    async {
                        loop {
                            if !channel.pending_approvals.lock().await.pending.is_empty() {
                                break;
                            }
                            tokio::task::yield_now().await;
                        }
                        assert!(
                            channel
                                .pending_approvals
                                .lock()
                                .await
                                .pending
                                .values()
                                .all(|entry| entry.message_id.is_none())
                        );
                        assert!(
                            !try_resolve_reaction(
                                &channel.pending_approvals,
                                &reaction(sender, "$prompt:localhost", "✅"),
                                client.user_id(),
                                &(channel.peer_resolver)(),
                                &[],
                                room.room_id().as_str(),
                            )
                            .await
                        );
                    }
                )
            })
            .await
            .unwrap();
            let result = result.unwrap().unwrap();
            assert_eq!(result.response, expected);
            assert_eq!(
                result.source,
                if expected == ChannelApprovalResponse::Approve {
                    ApprovalSource::Operator
                } else {
                    ApprovalSource::TimedOut
                }
            );
            assert!(channel.pending_approvals.lock().await.pending.is_empty());
        }

        #[tokio::test]
        async fn preexisting_operator_reaction_resolves_after_prompt_binding() {
            preexisting_reaction("@operator:localhost", ChannelApprovalResponse::Approve).await;
        }

        #[tokio::test]
        async fn preexisting_unauthorized_reaction_does_not_resolve() {
            preexisting_reaction("@intruder:localhost", ChannelApprovalResponse::Deny).await;
        }

        #[tokio::test]
        async fn cancelling_real_approval_during_stalled_seed_retires_binding() {
            use matrix_sdk::{ruma::room_id, test_utils::mocks::MatrixMockServer};
            use std::time::Duration;
            use wiremock::{
                Mock, ResponseTemplate,
                matchers::{method, path_regex},
            };
            use zeroclaw_api::channel::Channel;
            let matrix = MatrixMockServer::new().await;
            let client = matrix.client_builder().build().await;
            matrix.mock_room_state_encryption().plain().mount().await;
            let room = matrix
                .sync_joined_room(&client, room_id!("!room:localhost"))
                .await;
            Mock::given(method("PUT"))
                .and(path_regex("/send/m.room.message/"))
                .respond_with(
                    ResponseTemplate::new(200)
                        .set_body_json(serde_json::json!({"event_id":"$prompt:localhost"})),
                )
                .mount(matrix.server())
                .await;
            Mock::given(method("PUT"))
                .and(path_regex("/send/m.reaction/"))
                .respond_with(
                    ResponseTemplate::new(200)
                        .set_body_json(serde_json::json!({"event_id":"$seed:localhost"}))
                        .set_delay(Duration::from_secs(30)),
                )
                .mount(matrix.server())
                .await;
            let (_workspace, channel) = mock_approval_channel(&matrix, client);
            let request = approval_request();
            let mut approval =
                Box::pin(channel.request_approval_attributed(room.room_id().as_str(), &request));
            tokio::time::timeout(Duration::from_secs(5), async {
                tokio::select! {
                    result = &mut approval => panic!("approval ended before cancellation: {result:?}"),
                    () = async {
                        loop {
                            if matrix.server().received_requests().await.unwrap().iter()
                                .any(|req| req.url.path().contains("/send/m.reaction/")) { break; }
                            tokio::time::sleep(Duration::from_millis(5)).await;
                        }
                    } => {}
                }
            }).await.unwrap();
            // Force Drop onto the deferred cleanup path by holding the map lock.
            let pending = channel.pending_approvals.lock().await;
            assert_eq!(pending.pending.len(), 1);
            let token = pending.pending.keys().next().unwrap().clone();
            assert_eq!(
                pending
                    .pending
                    .values()
                    .next()
                    .unwrap()
                    .message_id
                    .as_deref(),
                Some("$prompt:localhost")
            );
            drop(approval);
            drop(pending);
            tokio::time::timeout(Duration::from_secs(1), async {
                loop {
                    if channel.pending_approvals.lock().await.pending.is_empty() {
                        break;
                    }
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap();
            assert!(channel.pending_approvals.lock().await.resolve_reply(
                &token,
                ChannelApprovalResponse::Approve,
                true,
                room.room_id().as_str()
            ));
        }

        #[test]
        fn reaction_prompt_shows_typed_commands_unless_disabled() {
            use super::super::approval::build_approval_prompt;
            let bot = matrix_sdk::ruma::user_id!("@bot:example.invalid");
            let react = zeroclaw_runtime::i18n::get_required_cli_string(
                "channel-approval-react-instruction",
            );
            let typed = crate::util::build_approve_deny_reply_instruction("APPROVAL");
            for word in ["approve", "deny", "always"] {
                assert!(typed.contains(&format!("APPROVAL {word}")), "{typed:?}");
            }

            let prompt = build_approval_prompt("APPROVAL", &approval_request(), Some(bot), true);
            assert!(
                prompt.starts_with("APPROVAL REQUIRED [APPROVAL]\n"),
                "{prompt:?}"
            );
            assert!(
                prompt.ends_with(&format!("\n\n{react}\n{typed}")),
                "{prompt:?}"
            );

            let prompt = build_approval_prompt("APPROVAL", &approval_request(), Some(bot), false);
            assert!(prompt.ends_with(&format!("\n\n{react}")), "{prompt:?}");
            assert!(!prompt.contains("APPROVAL approve"), "{prompt:?}");

            for typed_instructions in [true, false] {
                assert_eq!(
                    build_approval_prompt(
                        "APPROVAL",
                        &approval_request(),
                        None,
                        typed_instructions
                    ),
                    crate::util::build_approve_deny_approval_prompt(
                        "APPROVAL", "`shell`", "`pwd`", None
                    )
                );
            }
        }

        /// Every prompt form, sent the way `send` sends it: markers parsed out,
        /// then the rest rendered as Markdown. A merge that drops `inert()`
        /// from `build_approval_prompt` fails here.
        #[test]
        fn every_prompt_form_sends_hostile_arguments_as_inert_text() {
            use matrix_sdk::ruma::events::room::message::RoomMessageEventContent;

            let bot = matrix_sdk::ruma::user_id!("@bot:example.invalid");
            let request = zeroclaw_api::channel::ChannelApprovalRequest {
                arguments_summary: concat!(
                    "[Approve](https://example.com) <a href=\"https://example.com\">x</a> ",
                    "[image:https://example.com/x.png] [file:notes.txt]"
                )
                .into(),
                ..approval_request()
            };
            let shown = concat!(
                "`［Approve］(hxxps://example.com) ＜a href=\"hxxps://example.com\"＞x＜/a＞ ",
                "［image:hxxps://example.com/x.png］ ［file:notes.txt］`"
            );
            [
                (Some(bot), true),
                (Some(bot), false),
                (None, true),
                (None, false),
            ]
            .into_iter()
            .for_each(|(bot, typed)| {
                let prompt =
                    super::super::approval::build_approval_prompt("APPROVAL", &request, bot, typed);
                let (text, markers) = super::super::markers::parse(&prompt);
                assert!(markers.is_empty(), "{markers:?} in {prompt:?}");
                assert!(text.contains(shown), "{text:?}");
                assert!(text.contains("`shell`"), "{text:?}");
                let content = serde_json::to_value(RoomMessageEventContent::text_markdown(&text))
                    .expect("content serializes");
                let html = content
                    .get("formatted_body")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or_default();
                assert!(!html.contains("<a"), "{html}");
            });
        }

        #[tokio::test]
        async fn unknown_bot_identity_omits_react_instruction_seed_and_decision() {
            use matrix_sdk::{
                ruma::{event_id, room_id},
                test_utils::mocks::MatrixMockServer,
            };
            let matrix = MatrixMockServer::new().await;
            let client = matrix.client_builder().unlogged().build().await;
            assert!(client.user_id().is_none());
            let prompt = super::super::approval::build_approval_prompt(
                "APPROVAL",
                &approval_request(),
                client.user_id(),
                false,
            );
            assert!(
                !prompt.contains(&zeroclaw_runtime::i18n::get_required_cli_string(
                    "channel-approval-react-instruction"
                ))
            );
            let (_workspace, channel) = mock_approval_channel(&matrix, client.clone());
            let (sender, mut receiver) = tokio::sync::oneshot::channel();
            channel.pending_approvals.lock().await.pending.insert(
                "APPROVAL".into(),
                crate::matrix::approval::Pending {
                    strict_session_prompt_approval: false,
                    sender,
                    destination: "!room:localhost".into(),
                    registration: std::sync::Arc::new(()),
                    message_id: Some("$prompt:localhost".into()),
                },
            );
            channel
                .prepare_approval_reactions(
                    &client,
                    &room_id!("!room:localhost").to_owned(),
                    &event_id!("$prompt:localhost").to_owned(),
                    true,
                    &zeroclaw_api::channel::SendMessage::new(prompt, "!room:localhost"),
                    "APPROVAL",
                )
                .await;
            assert!(
                !try_resolve_reaction(
                    &channel.pending_approvals,
                    &reaction("@operator:localhost", "$prompt:localhost", "✅"),
                    client.user_id(),
                    &(channel.peer_resolver)(),
                    &[],
                    "!room:localhost"
                )
                .await
            );
            assert!(matches!(
                receiver.try_recv(),
                Err(tokio::sync::oneshot::error::TryRecvError::Empty)
            ));
            assert_eq!(channel.pending_approvals.lock().await.pending.len(), 1);
            assert!(
                matrix
                    .server()
                    .received_requests()
                    .await
                    .unwrap()
                    .is_empty()
            );
        }

        #[tokio::test]
        async fn stalled_reaction_seeding_delays_neither_a_typed_answer_nor_the_timeout() {
            use matrix_sdk::ruma::room_id;
            use matrix_sdk::test_utils::mocks::MatrixMockServer;
            use std::{sync::Arc, time::Duration};
            use wiremock::matchers::{method, path_regex};
            use wiremock::{Mock, ResponseTemplate};
            use zeroclaw_api::channel::{ApprovalSource, Channel, ChannelApprovalRequest};
            use zeroclaw_config::schema::MatrixConfig;
            for answer in [true, false] {
                let matrix = MatrixMockServer::new().await;
                let client = matrix.client_builder().build().await;
                matrix.mock_room_state_encryption().plain().mount().await;
                let room = matrix
                    .sync_joined_room(&client, room_id!("!room:localhost"))
                    .await;
                Mock::given(method("PUT"))
                    .and(path_regex("/send/m.room.message/"))
                    .respond_with(
                        ResponseTemplate::new(200)
                            .set_body_json(serde_json::json!({"event_id":"$prompt:localhost"})),
                    )
                    .mount(matrix.server())
                    .await;
                Mock::given(method("PUT"))
                    .and(path_regex("/send/m.reaction/"))
                    .respond_with(
                        ResponseTemplate::new(200)
                            .set_body_json(serde_json::json!({"event_id":"$seed:localhost"}))
                            .set_delay(Duration::from_secs(30)),
                    )
                    .mount(matrix.server())
                    .await;
                Mock::given(method("GET"))
                    .and(path_regex("/relations/"))
                    .respond_with(
                        ResponseTemplate::new(200)
                            .set_body_json(serde_json::json!({"chunk": []}))
                            .set_delay(Duration::from_secs(30)),
                    )
                    .mount(matrix.server())
                    .await;
                let workspace = tempfile::tempdir().unwrap();
                let channel = super::super::MatrixChannel::new(
                    MatrixConfig {
                        homeserver: matrix.server().uri(),
                        access_token: Some("test-token".to_string()),
                        approval_timeout_secs: if answer { 10 } else { 1 },
                        ack_reactions: Some(false),
                        ..MatrixConfig::default()
                    },
                    "test",
                    Arc::new(|| vec!["@operator:localhost".to_string()]),
                    workspace.path().to_path_buf(),
                )
                .unwrap();
                channel.client.set(client).unwrap();
                let request = ChannelApprovalRequest {
                    tool_name: "shell".to_string(),
                    arguments_summary: "pwd".to_string(),
                    raw_arguments: None,
                    position: None,
                    thread_ts: None,
                    strict_session_prompt_approval: false,
                };
                let (result, ()) = tokio::time::timeout(Duration::from_secs(5), async {
                    tokio::join!(
                        channel.request_approval_attributed(room.room_id().as_str(), &request),
                        async {
                            if !answer {
                                return;
                            }
                            let token = loop {
                                let bound = channel
                                    .pending_approvals
                                    .lock()
                                    .await
                                    .pending
                                    .iter()
                                    .find_map(|(token, approval)| {
                                        approval.message_id.as_ref().map(|_| token.clone())
                                    });
                                if let Some(token) = bound {
                                    break token;
                                }
                                tokio::time::sleep(Duration::from_millis(5)).await;
                            };
                            assert_eq!(
                                channel.pending_approvals.lock().await.resolve(
                                    &token,
                                    ChannelApprovalResponse::Deny,
                                    true,
                                    room.room_id().as_str()
                                ),
                                crate::util::PendingApprovalResolution::Resolved
                            );
                        }
                    )
                })
                .await
                .expect("a stalled reaction seed must not hold the approval open");
                let decided = result.unwrap().unwrap();
                assert_eq!(decided.response, ChannelApprovalResponse::Deny);
                if !answer {
                    assert_eq!(decided.source, ApprovalSource::TimedOut);
                }
                assert!(channel.pending_approvals.lock().await.pending.is_empty());
            }
        }

        #[tokio::test]
        async fn failed_reaction_seeding_keeps_typed_approval_available() {
            failed_reaction_seeding(true, Stall::Nothing).await;
        }

        #[tokio::test]
        async fn failed_reaction_seeding_sends_the_hidden_typed_commands() {
            failed_reaction_seeding(false, Stall::Nothing).await;
        }

        #[tokio::test]
        async fn stalled_reaction_catch_up_does_not_delay_the_typed_commands() {
            failed_reaction_seeding(false, Stall::CatchUp).await;
        }

        #[tokio::test]
        async fn stalled_later_reaction_does_not_delay_the_typed_commands() {
            failed_reaction_seeding(false, Stall::LaterReactions).await;
        }

        /// A homeserver request that outlives the approval timeout.
        #[derive(Clone, Copy, PartialEq)]
        enum Stall {
            Nothing,
            /// The catch-up's relations request.
            CatchUp,
            /// Every reaction after the first, rejected one.
            LaterReactions,
        }

        /// Reaction sends fail. With the typed commands in the prompt there is
        /// nothing more to send; without them they follow in a second message
        /// as soon as one reaction fails, even while other homeserver requests
        /// are still waiting. Either way a typed reply resolves the approval.
        async fn failed_reaction_seeding(typed_instructions: bool, stall: Stall) {
            use matrix_sdk::ruma::room_id;
            use matrix_sdk::test_utils::mocks::MatrixMockServer;
            use std::{sync::Arc, time::Duration};
            use wiremock::matchers::{method, path_regex};
            use wiremock::{Mock, ResponseTemplate};
            use zeroclaw_api::channel::{Channel, ChannelApprovalRequest};
            use zeroclaw_config::schema::MatrixConfig;
            let matrix = MatrixMockServer::new().await;
            let client = matrix.client_builder().build().await;
            matrix.mock_room_state_encryption().plain().mount().await;
            let room = matrix
                .sync_joined_room(&client, room_id!("!room:localhost"))
                .await;
            Mock::given(method("PUT"))
                .and(path_regex("/send/m.room.message/"))
                .respond_with(
                    ResponseTemplate::new(200)
                        .set_body_json(serde_json::json!({"event_id":"$prompt:localhost"})),
                )
                .expect(if typed_instructions { 1 } else { 2 })
                .mount(matrix.server())
                .await;
            if stall == Stall::CatchUp {
                Mock::given(method("GET"))
                    .and(path_regex("/relations/"))
                    .respond_with(
                        ResponseTemplate::new(200)
                            .set_body_json(serde_json::json!({"chunk": []}))
                            .set_delay(Duration::from_secs(30)),
                    )
                    .mount(matrix.server())
                    .await;
            }
            let rejected = if stall == Stall::LaterReactions { 1 } else { 3 };
            Mock::given(method("PUT"))
                .and(path_regex("/send/m.reaction/"))
                .respond_with(ResponseTemplate::new(403).set_body_json(
                    serde_json::json!({"errcode":"M_FORBIDDEN","error":"forbidden"}),
                ))
                .up_to_n_times(rejected)
                .expect(rejected)
                .mount(matrix.server())
                .await;
            if stall == Stall::LaterReactions {
                Mock::given(method("PUT"))
                    .and(path_regex("/send/m.reaction/"))
                    .respond_with(
                        ResponseTemplate::new(200)
                            .set_body_json(serde_json::json!({"event_id":"$seed:localhost"}))
                            .set_delay(Duration::from_secs(30)),
                    )
                    .mount(matrix.server())
                    .await;
            }
            let workspace = tempfile::tempdir().unwrap();
            let channel = super::super::MatrixChannel::new(
                MatrixConfig {
                    homeserver: matrix.server().uri(),
                    access_token: Some("test-token".to_string()),
                    approval_timeout_secs: 10,
                    approval_typed_instructions: typed_instructions,
                    ack_reactions: Some(false),
                    ..MatrixConfig::default()
                },
                "test",
                Arc::new(|| vec!["@operator:localhost".to_string()]),
                workspace.path().to_path_buf(),
            )
            .unwrap();
            channel.client.set(client).unwrap();
            let request = ChannelApprovalRequest {
                tool_name: "shell".to_string(),
                arguments_summary: "pwd".to_string(),
                raw_arguments: None,
                position: None,
                thread_ts: None,
                strict_session_prompt_approval: false,
            };
            let expected_messages = if typed_instructions { 1 } else { 2 };
            let (result, ()) = tokio::time::timeout(Duration::from_secs(5), async {
                tokio::join!(
                    channel.request_approval_attributed(room.room_id().as_str(), &request),
                    async {
                        loop {
                            let requests = matrix.server().received_requests().await.unwrap();
                            let sent = |kind: &str| {
                                requests
                                    .iter()
                                    .filter(|req| req.url.path().contains(kind))
                                    .count()
                            };
                            if sent("/send/m.reaction/") >= rejected as usize
                                && sent("/send/m.room.message/") == expected_messages
                            {
                                break;
                            }
                            tokio::time::sleep(Duration::from_millis(5)).await;
                        }
                        if typed_instructions {
                            // Give a wrongly sent follow-up time to reach the
                            // server before the answer cancels seeding.
                            tokio::time::sleep(Duration::from_millis(100)).await;
                        }
                        let token = {
                            let pending = channel.pending_approvals.lock().await;
                            let (token, approval) = pending.pending.iter().next().unwrap();
                            assert_eq!(approval.message_id.as_deref(), Some("$prompt:localhost"));
                            token.clone()
                        };
                        let (token, response) = parse_reply(&format!("{token} always")).unwrap();
                        assert_eq!(
                            channel.pending_approvals.lock().await.resolve(
                                &token,
                                response,
                                true,
                                room.room_id().as_str()
                            ),
                            crate::util::PendingApprovalResolution::Resolved
                        );
                    }
                )
            })
            .await
            .unwrap();
            assert_eq!(
                result.unwrap().unwrap().response,
                ChannelApprovalResponse::AlwaysApprove
            );
            assert!(channel.pending_approvals.lock().await.pending.is_empty());
            let requests = matrix.server().received_requests().await.unwrap();
            let messages: Vec<String> = requests
                .iter()
                .filter(|req| req.url.path().contains("/send/m.room.message/"))
                .map(|req| {
                    req.body_json::<serde_json::Value>().unwrap()["body"]
                        .as_str()
                        .unwrap()
                        .to_string()
                })
                .collect();
            assert_eq!(messages.len(), expected_messages, "{messages:?}");
            let token = messages[0]
                .strip_prefix("APPROVAL REQUIRED [")
                .and_then(|rest| rest.split(']').next())
                .unwrap();
            let typed = crate::util::build_approve_deny_reply_instruction(token);
            assert!(
                messages[0].contains(&zeroclaw_runtime::i18n::get_required_cli_string(
                    "channel-approval-react-instruction"
                ))
            );
            assert_eq!(
                messages[0].contains(&typed),
                typed_instructions,
                "{messages:?}"
            );
            if !typed_instructions {
                assert_eq!(messages[1], typed);
            }
            let annotations: Vec<serde_json::Value> = requests
                .iter()
                .filter(|req| req.url.path().contains("/send/m.reaction/"))
                .map(|req| req.body_json::<serde_json::Value>().unwrap()["m.relates_to"].clone())
                .collect();
            assert!(
                (rejected as usize..=3).contains(&annotations.len()),
                "{annotations:?}"
            );
            for (annotation, key) in annotations.iter().zip(["✅", "🔁", "❌"]) {
                assert_eq!(
                    annotation,
                    &serde_json::json!({"rel_type":"m.annotation","event_id":"$prompt:localhost","key":key})
                );
            }
        }

        #[tokio::test]
        async fn pending_approval_requires_allowed_user_and_origin_room() {
            let pending = tokio::sync::Mutex::new(crate::matrix::approval::State::default());
            let (tx, rx) = tokio::sync::oneshot::channel();
            pending.lock().await.pending.insert(
                "APPROVAL".to_string(),
                crate::matrix::approval::Pending {
                    strict_session_prompt_approval: false,
                    registration: std::sync::Arc::new(()),
                    message_id: None,
                    sender: tx,
                    destination: "!origin:example.invalid".to_string(),
                },
            );

            for response in [
                ChannelApprovalResponse::Approve,
                ChannelApprovalResponse::Deny,
                ChannelApprovalResponse::AlwaysApprove,
            ] {
                assert_eq!(
                    pending.lock().await.resolve(
                        "APPROVAL",
                        response,
                        super::super::allowlist::user_allowed(
                            &["@operator:example.invalid".to_string()],
                            "@other:example.invalid",
                        ),
                        "!origin:example.invalid",
                    ),
                    crate::util::PendingApprovalResolution::Rejected,
                );
                assert!(pending.lock().await.pending.contains_key("APPROVAL"));
            }

            assert_eq!(
                pending.lock().await.resolve(
                    "APPROVAL",
                    ChannelApprovalResponse::Approve,
                    super::super::allowlist::user_allowed(
                        &["@operator:example.invalid".to_string()],
                        "@operator:example.invalid",
                    ),
                    "!other:example.invalid",
                ),
                crate::util::PendingApprovalResolution::Rejected,
            );
            assert!(pending.lock().await.pending.contains_key("APPROVAL"));

            assert_eq!(
                pending.lock().await.resolve(
                    "APPROVAL",
                    ChannelApprovalResponse::AlwaysApprove,
                    super::super::allowlist::user_allowed(
                        &["@operator:example.invalid".to_string()],
                        "@operator:example.invalid",
                    ),
                    "!origin:example.invalid",
                ),
                crate::util::PendingApprovalResolution::Resolved,
            );
            assert_eq!(rx.await.unwrap(), ChannelApprovalResponse::AlwaysApprove);

            let (approve_tx, approve_rx) = tokio::sync::oneshot::channel();
            pending.lock().await.pending.insert(
                "APPROVE2".to_string(),
                crate::matrix::approval::Pending {
                    strict_session_prompt_approval: false,
                    registration: std::sync::Arc::new(()),
                    message_id: None,
                    sender: approve_tx,
                    destination: "!origin:example.invalid".to_string(),
                },
            );
            assert_eq!(
                pending.lock().await.resolve(
                    "APPROVE2",
                    ChannelApprovalResponse::Approve,
                    super::super::allowlist::user_allowed(
                        &["@operator:example.invalid".to_string()],
                        "@operator:example.invalid",
                    ),
                    "!origin:example.invalid",
                ),
                crate::util::PendingApprovalResolution::Resolved,
            );
            assert_eq!(approve_rx.await.unwrap(), ChannelApprovalResponse::Approve);
        }

        #[tokio::test]
        async fn prompt_binding_resolves_only_its_registered_event() {
            use super::super::approval::State;
            use crate::util::PendingApprovalResolution;
            use std::sync::Arc;
            let mut state = State::default();
            let registration = Arc::new(());
            let (sender, receiver) = tokio::sync::oneshot::channel();
            let token = state
                .register(
                    sender,
                    "!room:example.invalid".into(),
                    Arc::clone(&registration),
                    false,
                    || "APPROVAL".into(),
                )
                .unwrap();
            assert!(Arc::ptr_eq(
                &state.pending[&token].registration,
                &registration
            ));
            assert!(!state.bind(&token, &Arc::new(()), "$wrong:example.invalid".into()));
            assert!(state.bind(&token, &registration, "$prompt:example.invalid".into()));
            assert_eq!(
                state.resolve_reaction(
                    "$other:example.invalid",
                    ChannelApprovalResponse::Approve,
                    true,
                    "!room:example.invalid"
                ),
                PendingApprovalResolution::NotFound
            );
            assert_eq!(
                state.resolve_reaction(
                    "$prompt:example.invalid",
                    ChannelApprovalResponse::Approve,
                    true,
                    "!room:example.invalid"
                ),
                PendingApprovalResolution::Resolved
            );
            assert_eq!(receiver.await.unwrap(), ChannelApprovalResponse::Approve);
        }

        #[tokio::test]
        async fn stale_registration_guard_preserves_reused_token() {
            use super::super::approval::{Guard, RETIRED_TOKEN_CAP, State};
            use std::sync::Arc;
            for contended in [false, true] {
                let state = Arc::new(tokio::sync::Mutex::new(State::default()));
                let original = Arc::new(());
                let (sender, receiver) = tokio::sync::oneshot::channel();
                let token = state
                    .lock()
                    .await
                    .register(
                        sender,
                        "!room:example.invalid".into(),
                        Arc::clone(&original),
                        false,
                        || "APPROVAL".into(),
                    )
                    .unwrap();
                let mut guard =
                    Guard::new(Arc::clone(&state), token.clone(), Arc::clone(&original));
                assert!(state.lock().await.resolve_reply(
                    &token,
                    ChannelApprovalResponse::Approve,
                    true,
                    "!room:example.invalid"
                ));
                assert_eq!(receiver.await.unwrap(), ChannelApprovalResponse::Approve);
                // Let this token age out of the bounded race buffer, then reuse
                // it while its original cancellation guard is still alive.
                for index in 0..RETIRED_TOKEN_CAP {
                    let (sender, _receiver) = tokio::sync::oneshot::channel();
                    let mut entries = state.lock().await;
                    let next = entries
                        .register(
                            sender,
                            "!room:example.invalid".into(),
                            Arc::new(()),
                            false,
                            || format!("T{index:07}"),
                        )
                        .unwrap();
                    assert!(entries.resolve_reply(
                        &next,
                        ChannelApprovalResponse::Deny,
                        true,
                        "!room:example.invalid"
                    ));
                }
                let replacement = Arc::new(());
                let (sender, mut receiver) = tokio::sync::oneshot::channel();
                assert_eq!(
                    state
                        .lock()
                        .await
                        .register(
                            sender,
                            "!room:example.invalid".into(),
                            Arc::clone(&replacement),
                            false,
                            || token.clone()
                        )
                        .unwrap(),
                    token
                );
                if contended {
                    let entries = state.lock().await;
                    drop(guard);
                    drop(entries);
                    tokio::time::timeout(std::time::Duration::from_secs(1), async {
                        while Arc::strong_count(&original) != 1 {
                            tokio::task::yield_now().await;
                        }
                    })
                    .await
                    .unwrap();
                } else {
                    guard.remove().await;
                    drop(guard);
                }
                let mut entries = state.lock().await;
                assert!(Arc::ptr_eq(
                    &entries.pending[&token].registration,
                    &replacement
                ));
                assert!(!entries.bind(&token, &original, "$stale:example.invalid".into()));
                assert!(entries.bind(&token, &replacement, "$replacement:example.invalid".into()));
                assert!(matches!(
                    receiver.try_recv(),
                    Err(tokio::sync::oneshot::error::TryRecvError::Empty)
                ));
                assert!(entries.resolve_reply(
                    &token,
                    ChannelApprovalResponse::Deny,
                    true,
                    "!room:example.invalid"
                ));
                assert_eq!(receiver.await.unwrap(), ChannelApprovalResponse::Deny);
            }
        }

        #[tokio::test]
        async fn registration_excludes_live_and_recent_tokens_with_bounded_retention() {
            use super::super::approval::{RETIRED_TOKEN_CAP, State};
            use std::sync::Arc;
            let mut state = State::default();
            let (sender, receiver) = tokio::sync::oneshot::channel();
            state
                .register(
                    sender,
                    "!room:example.invalid".into(),
                    Arc::new(()),
                    false,
                    || "RETIRED1".into(),
                )
                .unwrap();
            assert!(state.resolve_reply(
                "RETIRED1",
                ChannelApprovalResponse::Approve,
                true,
                "!room:example.invalid"
            ));
            assert_eq!(receiver.await.unwrap(), ChannelApprovalResponse::Approve);
            let (sender, _receiver) = tokio::sync::oneshot::channel();
            state
                .register(
                    sender,
                    "!room:example.invalid".into(),
                    Arc::new(()),
                    false,
                    || "LIVE0001".into(),
                )
                .unwrap();
            let (sender, _receiver) = tokio::sync::oneshot::channel();
            let mut tokens = ["RETIRED1", "LIVE0001", "FRESH001"].into_iter();
            assert_eq!(
                state
                    .register(
                        sender,
                        "!room:example.invalid".into(),
                        Arc::new(()),
                        false,
                        || { tokens.next().unwrap().into() }
                    )
                    .unwrap(),
                "FRESH001"
            );
            let (sender, mut receiver) = tokio::sync::oneshot::channel();
            let mut attempts = 0;
            assert!(
                state
                    .register(
                        sender,
                        "!room:example.invalid".into(),
                        Arc::new(()),
                        false,
                        || {
                            attempts += 1;
                            "LIVE0001".into()
                        }
                    )
                    .is_err()
            );
            assert_eq!(attempts, 16);
            assert!(matches!(
                receiver.try_recv(),
                Err(tokio::sync::oneshot::error::TryRecvError::Closed)
            ));
            assert_eq!(state.pending.len(), 2);
            for index in 0..RETIRED_TOKEN_CAP {
                let (sender, receiver) = tokio::sync::oneshot::channel();
                drop(receiver);
                let token = state
                    .register(
                        sender,
                        "!room:example.invalid".into(),
                        Arc::new(()),
                        false,
                        || format!("T{index:07}"),
                    )
                    .unwrap();
                assert_eq!(
                    state.resolve(
                        &token,
                        ChannelApprovalResponse::Deny,
                        true,
                        "!room:example.invalid"
                    ),
                    crate::util::PendingApprovalResolution::ReceiverClosed
                );
            }
            assert!(!state.resolve_reply(
                "RETIRED1",
                ChannelApprovalResponse::Approve,
                true,
                "!room:example.invalid"
            ));
            for index in 0..RETIRED_TOKEN_CAP {
                assert!(state.resolve_reply(
                    &format!("T{index:07}"),
                    ChannelApprovalResponse::Approve,
                    true,
                    "!room:example.invalid"
                ));
            }
            assert!(!state.resolve_reply(
                "UNKNOWN1",
                ChannelApprovalResponse::Approve,
                true,
                "!room:example.invalid"
            ));
        }

        #[test]
        fn token_length_and_alphabet() {
            let mut rng = StdRng::seed_from_u64(42);
            let tok = generate_token(&mut rng);
            assert_eq!(tok.len(), TOKEN_LEN);
            assert!(tok.chars().all(|c| c.is_ascii_alphanumeric()));
        }

        #[test]
        fn tokens_are_diverse() {
            let mut rng = StdRng::seed_from_u64(7);
            let mut seen = HashSet::new();
            for _ in 0..1000 {
                seen.insert(generate_token(&mut rng));
            }
            assert!(
                seen.len() >= 998,
                "too many collisions: {}",
                1000 - seen.len()
            );
        }

        #[test]
        fn default_token_has_correct_length() {
            assert_eq!(generate_token_default().len(), TOKEN_LEN);
        }

        #[test]
        fn parse_approve() {
            let (tok, resp) = parse_reply("ABCDEFGH approve").expect("parses");
            assert_eq!(tok, "ABCDEFGH");
            assert_eq!(resp, ChannelApprovalResponse::Approve);
        }

        #[test]
        fn parse_deny_lowercase() {
            let (_, resp) = parse_reply("abcdefgh deny").expect("parses");
            assert_eq!(resp, ChannelApprovalResponse::Deny);
        }

        #[test]
        fn parse_always() {
            let (_, resp) = parse_reply("ABCDEFGH always").expect("parses");
            assert_eq!(resp, ChannelApprovalResponse::AlwaysApprove);
        }

        #[test]
        fn parse_yes_no_aliases() {
            assert_eq!(
                parse_reply("ABCDEFGH yes").map(|x| x.1),
                Some(ChannelApprovalResponse::Approve)
            );
            assert_eq!(
                parse_reply("ABCDEFGH no").map(|x| x.1),
                Some(ChannelApprovalResponse::Deny)
            );
        }

        #[test]
        fn rejects_wrong_token_length() {
            assert!(parse_reply("ABC approve").is_none());
            assert!(parse_reply("ABCDEFGHIJ approve").is_none());
        }

        #[test]
        fn rejects_unknown_verb() {
            assert!(parse_reply("ABCDEFGH maybe").is_none());
        }

        #[test]
        fn rejects_trailing_garbage() {
            assert!(parse_reply("ABCDEFGH approve please").is_none());
        }

        #[test]
        fn approval_prompt_message_suppresses_voice() {
            let prompt = crate::util::build_approve_deny_approval_prompt(
                &generate_token_default(),
                "shell",
                "ls -la",
                None,
            );

            let message = build_prompt_message(prompt.clone(), "!room:example.invalid", None);

            assert_eq!(message.recipient, "!room:example.invalid");
            assert_eq!(message.content, prompt);
            assert!(
                message.suppress_voice,
                "the approval prompt must suppress voice synthesis"
            );
            assert!(!message.force_voice);
            assert!(
                !message.inline_attachments,
                "the approval prompt must not upload files named in its text"
            );
        }

        #[test]
        fn approval_prompt_keeps_file_markers_from_arguments_as_text() {
            let prompt = crate::util::build_approve_deny_approval_prompt(
                &generate_token_default(),
                "send_via",
                "body: see [image:a.png]",
                None,
            );

            let message = build_prompt_message(prompt.clone(), "!room:example.invalid", None);
            let (text, markers) = super::super::outbound::outbound_text_and_markers(&message);

            assert_eq!(text, prompt);
            assert!(text.contains("[image:a.png]"));
            assert!(markers.is_empty());
        }

        /// Sends one approval prompt through a mock homeserver, lets it time
        /// out, and returns the body of the `m.room.message` it posted.
        async fn sent_approval_prompt(thread_ts: Option<&str>) -> serde_json::Value {
            use matrix_sdk::ruma::room_id;
            use matrix_sdk::test_utils::mocks::MatrixMockServer;
            use std::sync::Arc;
            use wiremock::matchers::{method, path_regex};
            use wiremock::{Mock, ResponseTemplate};
            use zeroclaw_api::channel::{Channel, ChannelApprovalRequest};
            use zeroclaw_config::schema::MatrixConfig;
            let matrix = MatrixMockServer::new().await;
            let client = matrix.client_builder().build().await;
            matrix.mock_room_state_encryption().plain().mount().await;
            matrix
                .sync_joined_room(&client, room_id!("!room:localhost"))
                .await;
            Mock::given(method("PUT"))
                .and(path_regex("/send/m.room.message/"))
                .respond_with(
                    ResponseTemplate::new(200)
                        .set_body_json(serde_json::json!({"event_id":"$prompt:localhost"})),
                )
                .expect(1)
                .mount(matrix.server())
                .await;
            // Threaded sends fetch the thread root to build the relation.
            Mock::given(method("GET"))
                .and(path_regex("/rooms/.*/event/"))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "type": "m.room.message",
                    "event_id": "$root:localhost",
                    "room_id": "!room:localhost",
                    "sender": "@operator:localhost",
                    "origin_server_ts": 1,
                    "content": {"msgtype": "m.text", "body": "check my email"}
                })))
                .mount(matrix.server())
                .await;
            let workspace = tempfile::tempdir().unwrap();
            let channel = super::super::MatrixChannel::new(
                MatrixConfig {
                    homeserver: matrix.server().uri(),
                    access_token: Some("test-token".to_string()),
                    approval_timeout_secs: 1,
                    reply_in_thread: true,
                    ..MatrixConfig::default()
                },
                "test",
                Arc::new(|| vec!["@operator:localhost".to_string()]),
                workspace.path().to_path_buf(),
            )
            .unwrap();
            channel.client.set(client).unwrap();
            let request = ChannelApprovalRequest {
                tool_name: "shell".to_string(),
                arguments_summary: "pwd".to_string(),
                raw_arguments: None,
                position: None,
                thread_ts: thread_ts.map(str::to_owned),
                strict_session_prompt_approval: false,
            };
            channel
                .request_approval_attributed("!room:localhost", &request)
                .await
                .unwrap();
            let requests = matrix.server().received_requests().await.unwrap();
            requests
                .iter()
                .find(|req| req.url.path().contains("/send/m.room.message/"))
                .expect("the prompt was sent")
                .body_json::<serde_json::Value>()
                .unwrap()
        }

        #[tokio::test]
        async fn approval_prompt_stays_in_the_originating_thread() {
            let body = sent_approval_prompt(Some("$root:localhost")).await;
            assert_eq!(body["m.relates_to"]["rel_type"], "m.thread", "{body}");
            assert_eq!(
                body["m.relates_to"]["event_id"], "$root:localhost",
                "{body}"
            );
        }

        #[tokio::test]
        async fn approval_prompt_without_a_thread_goes_to_the_room() {
            let body = sent_approval_prompt(None).await;
            assert!(body.get("m.relates_to").is_none(), "{body}");
        }

        #[test]
        fn localized_request_approval_prompt_still_parses_via_matrix_own_parser() {
            // Localization must not desync the (possibly translated) prompt
            // prose from Matrix's own approve/deny/always parser: the
            // keywords the prompt shows must remain the literal ASCII words
            // `parse_reply` expects, whatever locale is active.
            let token = generate_token_default();
            let prompt =
                crate::util::build_approve_deny_approval_prompt(&token, "shell", "ls -la", None);
            assert!(
                prompt.contains(&token),
                "prompt should echo the token verbatim; got {prompt:?}"
            );

            for (word, expected) in [
                ("approve", ChannelApprovalResponse::Approve),
                ("deny", ChannelApprovalResponse::Deny),
                ("always", ChannelApprovalResponse::AlwaysApprove),
            ] {
                let reply = format!("{token} {word}");
                assert!(
                    prompt.contains(&reply),
                    "prompt should show the exact reply {reply:?}; got {prompt:?}"
                );
                let (parsed_token, response) =
                    parse_reply(&reply).unwrap_or_else(|| panic!("{reply:?} should parse"));
                assert_eq!(parsed_token, token);
                assert_eq!(response, expected);
            }
        }
    }

    mod room_management {
        use super::super::room_management::{build_create_room_request, build_invite_user_request};
        use matrix_sdk::ruma::api::client::room::Visibility as MatrixVisibility;
        use serde_json::json;
        use zeroclaw_api::channel::{RoomCreationOptions, RoomVisibility};

        #[test]
        fn create_room_request_maps_typed_options() {
            let request = build_create_room_request(&RoomCreationOptions {
                name: Some("Ops room".into()),
                topic: Some("Operations".into()),
                invites: vec!["@alice:example.org".into(), "@bob:example.org".into()],
                visibility: Some(RoomVisibility::Public),
                encryption: Some(true),
            })
            .expect("request builds");

            assert_eq!(request.name.as_deref(), Some("Ops room"));
            assert_eq!(request.topic.as_deref(), Some("Operations"));
            assert_eq!(request.visibility, MatrixVisibility::Public);
            assert_eq!(request.invite.len(), 2);
            assert_eq!(request.invite[0].as_str(), "@alice:example.org");
            assert_eq!(request.invite[1].as_str(), "@bob:example.org");
            assert_eq!(request.initial_state.len(), 1);
        }

        #[test]
        fn create_room_request_rejects_invalid_invite_user() {
            let err = build_create_room_request(&RoomCreationOptions {
                invites: vec!["not-a-mxid".into()],
                ..RoomCreationOptions::default()
            })
            .unwrap_err();

            assert!(err.to_string().contains("invalid invite user id"));
        }

        #[test]
        fn invite_user_request_parses_room_and_user_ids() {
            let request =
                build_invite_user_request("!room:example.org", "@alice:example.org").unwrap();

            assert_eq!(request.room_id.as_str(), "!room:example.org");
            assert_eq!(
                serde_json::to_value(&request.recipient).unwrap(),
                json!({"user_id": "@alice:example.org"})
            );
        }

        #[test]
        fn invite_user_request_rejects_invalid_ids() {
            let err = build_invite_user_request("not-a-room", "@alice:example.org").unwrap_err();
            assert!(err.to_string().contains("invalid room id"));

            let err = build_invite_user_request("!room:example.org", "not-a-user").unwrap_err();
            assert!(err.to_string().contains("invalid user id"));
        }
    }

    mod mention {
        use super::super::mention::{
            admit_group_message, is_mentioned, normalize_addressed_goal_command, sender_is_user,
        };
        use matrix_sdk::ruma::user_id;

        #[test]
        fn addressed_goal_command_is_normalized_before_forwarding() {
            use zeroclaw_commands::goal::{GoalCommand, parse_goal_command};

            let bot = user_id!("@zc-architect:example.org");
            assert_eq!(
                normalize_addressed_goal_command(
                    bot,
                    Some("zc-architect"),
                    Some(&["@zc-architect:example.org".to_string()]),
                    "zc-architect: /goal help",
                    None,
                ),
                Some("/goal help".to_string()),
            );
            assert_eq!(
                normalize_addressed_goal_command(
                    bot,
                    Some("zc-architect"),
                    None,
                    "@zc-architect:example.org /goal status",
                    None,
                ),
                Some("/goal status".to_string()),
            );
            assert_eq!(
                normalize_addressed_goal_command(
                    bot,
                    Some("zc-architect"),
                    None,
                    "@zc-architect:example.org:/goal cancel",
                    None,
                ),
                Some("/goal cancel".to_string()),
            );
            assert_eq!(
                normalize_addressed_goal_command(
                    bot,
                    Some("zc-architect"),
                    None,
                    "zc-architect:/GOAL CaNcEl",
                    None,
                ),
                Some("/GOAL CaNcEl".to_string()),
            );
            assert_eq!(
                normalize_addressed_goal_command(
                    bot,
                    Some("zc-architect"),
                    None,
                    "zc-architect,/GoAl ReSuMe Keep This Case\nand this line too",
                    None,
                ),
                Some("/GoAl ReSuMe Keep This Case\nand this line too".to_string()),
            );
            let resumed = normalize_addressed_goal_command(
                bot,
                Some("zc-architect"),
                None,
                "zc-architect,/GoAl ReSuMe Keep This Case\nand this line too",
                None,
            )
            .expect("an authenticated comma-terminated address is preserved");
            assert_eq!(
                parse_goal_command(&resumed),
                Ok(GoalCommand::Resume {
                    response: Some("Keep This Case\nand this line too".to_string()),
                })
            );
            let cancelled = normalize_addressed_goal_command(
                bot,
                Some("zc-architect"),
                None,
                "zc-architect:/GOAL CaNcEl",
                None,
            )
            .expect("an authenticated colon-terminated address is preserved");
            assert_eq!(cancelled, "/GOAL CaNcEl");
            assert_eq!(parse_goal_command(&cancelled), Ok(GoalCommand::Cancel));
            assert_eq!(
                normalize_addressed_goal_command(
                    bot,
                    Some("zc-architect"),
                    Some(&["@zc-architect:example.org".to_string()]),
                    "@zc-architect: /goal help",
                    None,
                ),
                Some("/goal help".to_string()),
            );
            assert_eq!(
                normalize_addressed_goal_command(
                    bot,
                    Some("zc-architect"),
                    Some(&["@zc-architect:example.org".to_string()]),
                    "@zc-architect /goal status",
                    None,
                ),
                Some("/goal status".to_string()),
            );
            assert_eq!(
                normalize_addressed_goal_command(
                    bot,
                    Some("different display name"),
                    Some(&["@zc-architect:example.org".to_string()]),
                    "zc-architect: /goal help",
                    None,
                ),
                None,
            );
            assert_eq!(
                normalize_addressed_goal_command(
                    bot,
                    Some("different display name"),
                    Some(&["@zc-architect:example.org".to_string()]),
                    "[zc-architect](https://matrix.to/#/@zc-architect:example.org) /goal status",
                    None,
                ),
                Some("/goal status".to_string()),
            );
            assert_eq!(
                normalize_addressed_goal_command(
                    bot,
                    Some("different display name"),
                    Some(&["@zc-architect:example.org".to_string()]),
                    "Please zc-architect /goal help",
                    None,
                ),
                None,
            );
            assert_eq!(
                normalize_addressed_goal_command(
                    bot,
                    Some("zc-architect"),
                    None,
                    "@other:example.org /GOAL cancel",
                    None,
                ),
                None,
            );
            assert_eq!(
                normalize_addressed_goal_command(
                    bot,
                    Some("zc-architect"),
                    Some(&["@zc-architect:example.org".to_string()]),
                    "Please ask zc-architect: /goal help",
                    None,
                ),
                None,
            );
            assert_eq!(
                normalize_addressed_goal_command(
                    bot,
                    Some("zc-architect"),
                    None,
                    "@zc-architect:example.org /GOALkeeper cancel",
                    None,
                ),
                None,
            );
        }

        #[test]
        fn first_thread_goal_classifier_matches_complete_case_insensitive_token() {
            use zeroclaw_commands::goal::{GoalCommand, GoalCommandParseError, parse_goal_command};

            let bot = user_id!("@bot:example.org");
            for input in ["/goal status", "/GOAL StAtUs", "\u{2003}/gOaL\tstatus"] {
                let normalized = normalize_addressed_goal_command(bot, None, None, input, None);
                assert_eq!(normalized.as_deref(), Some(input.trim_start()));
                assert_eq!(parse_goal_command(input), Ok(GoalCommand::Status));
            }
            assert_eq!(
                normalize_addressed_goal_command(
                    bot,
                    Some("Помічник"),
                    None,
                    "Помічник: /GOAL status",
                    None,
                )
                .as_deref(),
                Some("/GOAL status")
            );
            assert_eq!(
                parse_goal_command("/goalkeeper status"),
                Err(GoalCommandParseError::NotGoalCommand)
            );
            for input in [
                "/goalkeeper status",
                "/goal/status",
                "/go🙂 status",
                "/goal🙂 status",
                "ordinary prose /GOAL status",
                "ordinary 🙂 /GOAL status",
                "@other:example.org /GOAL status",
            ] {
                assert!(normalize_addressed_goal_command(bot, None, None, input, None).is_none());
            }
        }

        #[test]
        fn explicit_mention_in_user_ids_passes() {
            let bot = user_id!("@bot:example.org");
            assert!(is_mentioned(
                bot,
                None,
                Some(&["@bot:example.org".to_string()]),
                "hi",
            ));
        }

        #[test]
        fn explicit_mention_list_without_bot_rejects() {
            let bot = user_id!("@bot:example.org");
            assert!(!is_mentioned(
                bot,
                None,
                Some(&["@alice:example.org".to_string()]),
                "@bot:example.org help",
            ));
        }

        #[test]
        fn body_fallback_full_id() {
            let bot = user_id!("@bot:example.org");
            assert!(is_mentioned(bot, None, None, "@bot:example.org help"));
        }

        #[test]
        fn body_fallback_localpart_only() {
            let bot = user_id!("@bot:example.org");
            assert!(is_mentioned(bot, None, None, "hey @bot please reply"));
        }

        #[test]
        fn body_fallback_display_name() {
            let bot = user_id!("@bot:example.org");
            assert!(is_mentioned(bot, Some("ZeroClaw"), None, "hi zeroclaw!"));
        }

        #[test]
        fn no_mention_rejects() {
            let bot = user_id!("@bot:example.org");
            assert!(!is_mentioned(
                bot,
                Some("ZeroClaw"),
                None,
                "no mention here"
            ));
        }

        #[test]
        fn admit_group_message_allows_reply_to_bot_without_mention() {
            assert!(admit_group_message(false, true));
            assert!(admit_group_message(true, false));
            assert!(admit_group_message(true, true));
            assert!(!admit_group_message(false, false));
        }

        #[test]
        fn sender_is_user_matches_bot_parent_event() {
            let bot = user_id!("@bot:example.org");
            let parent =
                r#"{"sender":"@bot:example.org","type":"m.room.message","content":{"body":"hi"}}"#;
            let other = r#"{"sender":"@alice:example.org","type":"m.room.message","content":{"body":"hi"}}"#;
            assert!(sender_is_user(parent, bot));
            assert!(!sender_is_user(other, bot));
            assert!(!sender_is_user("not-json", bot));
        }
    }

    mod allowlist {
        use super::super::allowlist::{room_allowed_static, unmatched_allowed_rooms, user_allowed};

        #[test]
        fn empty_user_list_denies_all() {
            assert!(!user_allowed(&[], "@a:b"));
        }

        #[test]
        fn star_user_list_allows_all() {
            assert!(user_allowed(&["*".to_string()], "@a:b"));
        }

        #[test]
        fn user_in_list_allowed() {
            assert!(user_allowed(&["@a:b".to_string()], "@a:b"));
        }

        #[test]
        fn user_not_in_list_denied() {
            assert!(!user_allowed(&["@a:b".to_string()], "@c:d"));
        }

        #[test]
        fn user_in_list_case_insensitive() {
            // Operator-configured case shouldn't matter — Matrix MXIDs are
            // spec-lowercase but tolerated in mixed case by some servers.
            assert!(user_allowed(
                &["@Bot:Example.org".to_string()],
                "@bot:example.org"
            ));
            assert!(user_allowed(
                &["@bot:example.org".to_string()],
                "@Bot:EXAMPLE.org"
            ));
        }

        #[test]
        fn empty_room_list_allows_all() {
            assert!(room_allowed_static(&[], "!any:server"));
        }

        #[test]
        fn room_in_list_allowed() {
            assert!(room_allowed_static(
                &["!ok:server".to_string()],
                "!ok:server"
            ));
        }

        #[test]
        fn room_not_in_list_denied() {
            assert!(!room_allowed_static(
                &["!ok:server".to_string()],
                "!nope:server"
            ));
        }

        #[test]
        fn empty_allowed_rooms_nothing_unmatched() {
            // Empty allowlist admits every room, so startup validation has
            // nothing to flag.
            assert!(unmatched_allowed_rooms(&[], &["!a:b".to_string()]).is_empty());
        }

        #[test]
        fn all_entries_matched_nothing_unmatched() {
            let allowed = vec!["!ok:server".to_string(), "!also:server".to_string()];
            let joined = vec!["!ok:server".to_string(), "!also:server".to_string()];
            assert!(unmatched_allowed_rooms(&allowed, &joined).is_empty());
        }

        #[test]
        fn suffix_entry_against_suffixless_room_is_unmatched() {
            // Room IDs created through the Admin/Client API with a custom
            // localpart carry no `:server` part; an entry written with a
            // suffix is the exact misconfiguration that silenced a channel.
            let allowed = vec!["!room:server.tld".to_string()];
            let joined = vec!["!room".to_string()];
            assert_eq!(
                unmatched_allowed_rooms(&allowed, &joined),
                vec!["!room:server.tld".to_string()]
            );
        }

        #[test]
        fn typo_entry_is_unmatched() {
            let allowed = vec!["!ok:server".to_string(), "!typo:server".to_string()];
            let joined = vec!["!ok:server".to_string()];
            assert_eq!(
                unmatched_allowed_rooms(&allowed, &joined),
                vec!["!typo:server".to_string()]
            );
        }

        #[test]
        fn unmatched_match_is_case_insensitive() {
            // Same rule as the inbound gate: ASCII case must not flag a
            // correctly configured entry.
            let allowed = vec!["!Room:Server".to_string()];
            let joined = vec!["!room:server".to_string()];
            assert!(unmatched_allowed_rooms(&allowed, &joined).is_empty());
        }
    }

    mod ack_reactions {
        use std::sync::Arc;

        use tempfile::TempDir;
        use zeroclaw_api::channel::Channel;
        use zeroclaw_config::schema::MatrixConfig;

        use super::super::MatrixChannel;

        #[tokio::test]
        async fn matrix_remove_reaction_noops_before_parsing_when_ack_disabled() {
            let config = MatrixConfig {
                homeserver: "https://matrix.example.com".to_string(),
                access_token: Some("token".to_string()),
                ack_reactions: Some(false),
                ..MatrixConfig::default()
            };
            let state_dir = TempDir::new().expect("temp state dir");
            let channel = MatrixChannel::new(
                config,
                "matrix",
                Arc::new(Vec::<String>::new),
                state_dir.path().to_path_buf(),
            )
            .expect("matrix channel");

            channel
                .remove_reaction("bad-room", "bad-event", "✅")
                .await
                .expect("ack-disabled reaction removal should be a no-op");
        }
    }

    mod user_boundary {
        use std::sync::Arc;
        use std::time::Duration;

        use matrix_sdk::config::SyncSettings;
        use matrix_sdk::event_handler::RawEvent;
        use matrix_sdk::ruma::events::room::message::OriginalSyncRoomMessageEvent;
        use matrix_sdk::ruma::serde::Raw;
        use matrix_sdk::ruma::{owned_room_id, owned_user_id};
        use tempfile::TempDir;
        use tokio::sync::mpsc;
        use wiremock::matchers::{body_partial_json, method, path_regex};
        use wiremock::{Mock, MockServer, ResponseTemplate};
        use zeroclaw_api::channel::Channel;
        use zeroclaw_config::schema::{Config, MatrixConfig, MatrixStreamMode};

        use super::super::{MatrixChannel, inbound};

        async fn assert_matrix_single_message_crosses_inbound_and_outbound_user_boundary() {
            let server = MockServer::start().await;
            let room_id = owned_room_id!("!room:server");
            let bot_user_id = owned_user_id!("@bot:server");
            let sender = "@alice:server";

            Mock::given(method("GET"))
                .and(path_regex(r"^/_matrix/client/versions$"))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "versions": ["r0.6.0", "v1.1", "v1.2", "v1.3", "v1.4", "v1.5"],
                    "unstable_features": {}
                })))
                .expect(1..)
                .mount(&server)
                .await;
            Mock::given(method("GET"))
                .and(path_regex(
                    r"^/_matrix/client/(v3|r0)/profile/.*/displayname$",
                ))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "displayname": "ZeroClaw Test"
                })))
                .mount(&server)
                .await;
            Mock::given(method("GET"))
                .and(path_regex(
                    r"^/_matrix/client/(v3|r0)/user/.*/account_data/m\.secret_storage\.default_key$",
                ))
                .respond_with(ResponseTemplate::new(404).set_body_json(serde_json::json!({
                    "errcode": "M_NOT_FOUND",
                    "error": "not found"
                })))
                .mount(&server)
                .await;
            Mock::given(method("POST"))
                .and(path_regex(r"^/_matrix/client/(v3|r0)/keys/upload$"))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "one_time_key_counts": {}
                })))
                .mount(&server)
                .await;
            Mock::given(method("POST"))
                .and(path_regex(r"^/_matrix/client/(v3|r0)/keys/query$"))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "device_keys": {}
                })))
                .mount(&server)
                .await;
            Mock::given(method("GET"))
                .and(path_regex(r"^/_matrix/client/(v3|r0)/sync$"))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "next_batch": "s1",
                    "rooms": {
                        "join": {
                            room_id.as_str(): {
                                "state": { "events": [] },
                                "timeline": {
                                    "limited": false,
                                    "prev_batch": "t0",
                                    "events": []
                                }
                            }
                        }
                    }
                })))
                .expect(1)
                .mount(&server)
                .await;
            Mock::given(method("GET"))
                .and(path_regex(
                    r"^/_matrix/client/(v3|r0)/rooms/.*/state/m\.room\.encryption/?$",
                ))
                .respond_with(ResponseTemplate::new(404).set_body_json(serde_json::json!({
                    "errcode": "M_NOT_FOUND",
                    "error": "room is not encrypted"
                })))
                .mount(&server)
                .await;
            Mock::given(method("PUT"))
                .and(path_regex(r"^/_matrix/client/(v3|r0)/rooms/.*/typing/.*$"))
                .and(body_partial_json(serde_json::json!({ "typing": false })))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({})))
                .mount(&server)
                .await;
            Mock::given(method("PUT"))
                .and(path_regex(
                    r"^/_matrix/client/(v3|r0)/rooms/.*/send/m\.room\.message/.*$",
                ))
                .and(body_partial_json(serde_json::json!({ "body": "..." })))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "event_id": "$draft:server"
                })))
                .expect(1)
                .mount(&server)
                .await;
            Mock::given(method("PUT"))
                .and(path_regex(
                    r"^/_matrix/client/(v3|r0)/rooms/.*/redact/.*/.*$",
                ))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "event_id": "$redaction:server"
                })))
                .expect(1)
                .mount(&server)
                .await;
            Mock::given(method("PUT"))
                .and(path_regex(
                    r"^/_matrix/client/(v3|r0)/rooms/.*/send/m\.room\.message/.*$",
                ))
                .and(body_partial_json(serde_json::json!({ "body": "ok" })))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "event_id": "$final:server"
                })))
                .expect(1)
                .mount(&server)
                .await;

            let matrix_config = MatrixConfig {
                homeserver: server.uri(),
                access_token: Some("secret-token".to_string()),
                user_id: Some(bot_user_id.to_string()),
                device_id: Some("DEVICE".to_string()),
                allowed_rooms: vec![room_id.to_string()],
                stream_mode: MatrixStreamMode::SingleMessage,
                stream_draft_delete: true,
                reply_in_thread: false,
                ack_reactions: Some(false),
                ..MatrixConfig::default()
            };
            let state_dir = TempDir::new().expect("temp state dir");
            let channel = Arc::new(
                MatrixChannel::new(
                    matrix_config.clone(),
                    "single",
                    Arc::new(move || vec![sender.to_string()]),
                    state_dir.path().to_path_buf(),
                )
                .expect("matrix channel"),
            );
            let client = channel.ensure_client().await.expect("matrix client");
            client
                .sync_once(SyncSettings::default())
                .await
                .expect("mock sync populates joined room");
            let room = client.get_room(&room_id).expect("joined room");

            let event_json = serde_json::json!({
                "type": "m.room.message",
                "sender": sender,
                "event_id": "$inbound:server",
                "origin_server_ts": 1,
                "content": {
                    "msgtype": "m.text",
                    "body": "hello"
                }
            });
            let event: OriginalSyncRoomMessageEvent =
                serde_json::from_value(event_json.clone()).expect("Matrix room-message event");
            let raw: Raw<serde_json::Value> = Raw::new(&event_json).expect("raw Matrix event");
            let (tx, mut rx) = mpsc::channel(1);
            let handler_ctx = inbound::HandlerCtx {
                config: Arc::clone(&channel.config),
                alias: channel.alias.clone(),
                peer_resolver: Arc::clone(&channel.peer_resolver),
                transcription: channel.transcription.clone(),
                workspace_dir: channel.workspace_dir.clone(),
                tx,
                pending_approvals: Arc::clone(&channel.pending_approvals),
                threads_seen: Arc::clone(&channel.threads_seen),
                bot_user_id: bot_user_id.clone(),
                bot_display_name: Arc::clone(&channel.bot_display_name),
                initial_sync_done: Arc::clone(&channel.initial_sync_done),
                undecryptable_seen: Arc::clone(&channel.undecryptable_seen),
                client: None,
                owner_notice_room: Arc::clone(&channel.owner_notice_room),
                owner_notice_throttle: Arc::clone(&channel.owner_notice_throttle),
            };
            inbound::handle_message_for_test(handler_ctx, event, room, RawEvent(raw.into_json()))
                .await
                .expect("Matrix inbound adapter accepts event");
            let message = rx.recv().await.expect("adapter forwards channel message");

            assert_eq!(message.content, "hello");
            assert_eq!(message.sender, sender);
            assert_eq!(message.reply_target, room_id.as_str());
            assert_eq!(message.channel_alias.as_deref(), Some("single"));

            let mut config = Config::default();
            config
                .channels
                .matrix
                .insert("single".to_string(), matrix_config);
            tokio::time::timeout(
                Duration::from_secs(10),
                crate::orchestrator::tests::process_message_with_dummy_provider(
                    channel as Arc<dyn Channel>,
                    message,
                    config,
                ),
            )
            .await
            .expect("Matrix inbound-to-outbound dispatch completes");
        }

        #[test]
        fn matrix_single_message_crosses_inbound_and_outbound_user_boundary() {
            crate::orchestrator::tests::run_channel_dispatch_test(|| {
                Box::pin(assert_matrix_single_message_crosses_inbound_and_outbound_user_boundary())
            });
        }
    }

    mod context {
        use super::super::context::{claim_first_visit, format_preamble, mark_seen};
        use matrix_sdk::ruma::{OwnedEventId, owned_event_id};
        use std::{collections::HashSet, sync::Arc};
        use tokio::sync::RwLock;

        fn empty() -> Arc<RwLock<HashSet<OwnedEventId>>> {
            Arc::new(RwLock::new(HashSet::new()))
        }

        #[test]
        fn preamble_includes_sender_and_body() {
            let p = format_preamble("@alice:server", "hello");
            assert_eq!(p, "[Thread root from @alice:server]: hello\n\n");
        }

        #[test]
        fn preamble_skips_body_when_empty() {
            let p = format_preamble("@alice:server", "");
            assert_eq!(p, "[Thread root from @alice:server]\n\n");
        }

        #[tokio::test]
        async fn first_visit_returns_true_then_false() {
            let set = empty();
            let id = owned_event_id!("$abc:server");
            assert!(claim_first_visit(&set, &id).await);
            assert!(!claim_first_visit(&set, &id).await);
        }

        #[tokio::test]
        async fn pre_marked_thread_returns_false() {
            let set = empty();
            let id = owned_event_id!("$abc:server");
            mark_seen(&set, id.clone()).await;
            assert!(!claim_first_visit(&set, &id).await);
        }
    }

    mod streaming {
        use super::super::MatrixChannel;
        use super::super::outbound;
        use super::super::streaming;
        use super::super::streaming::{
            MultiDraft, PartialDraft, PartialFinalizeAction, SingleDraft,
            SingleRetainedDraftAction, State, decide_partial_finalize_action, insert_multi,
            insert_partial, insert_single, mark_single_edit_delivered, multi_contains,
            normalize_matrix_progress_line, partial_contains, partial_len, partial_should_edit,
            partial_visible_text, push_single_progress, push_single_progress_line,
            single_cancel_deletes_draft, single_contains, single_edit_interval_elapsed,
            single_finalize_plan, single_render_changed, single_retained_draft_action,
            single_visible_text_with_budget, single_visible_text_with_edit_budget,
        };
        use matrix_sdk::config::SyncSettings;
        use matrix_sdk::ruma::{
            OwnedEventId,
            events::room::message::{
                MessageType, ReplacementMetadata, RoomMessageEventContent,
                RoomMessageEventContentWithoutRelation, TextMessageEventContent,
            },
            owned_event_id, owned_room_id,
        };
        use std::collections::VecDeque;
        use std::sync::Arc;
        use std::time::{Duration, Instant};
        use tempfile::TempDir;
        use wiremock::{
            Mock, MockServer, ResponseTemplate,
            matchers::{body_partial_json, method, path_regex},
        };
        use zeroclaw_api::channel::{Channel, DraftProgress, DraftProgressKind, SendMessage};
        use zeroclaw_config::schema::{MatrixConfig, MatrixStreamMode};
        use zeroclaw_runtime::agent::loop_::{
            DRAFT_PLACEHOLDER, REASONING_FULL_PREFIX, THINKING_STATUS_PREFIX, thinking_status_text,
        };

        fn draft(text: &str, last_edit: Instant) -> PartialDraft {
            PartialDraft {
                event_id: owned_event_id!("$1:server"),
                thread_anchor: None,
                last_text: text.to_string(),
                last_edit,
            }
        }

        fn partial_draft(event_id: OwnedEventId, text: &str) -> PartialDraft {
            PartialDraft {
                event_id,
                thread_anchor: None,
                last_text: text.to_string(),
                last_edit: Instant::now(),
            }
        }

        #[test]
        fn single_message_final_budget_keeps_utf8_safe_rendered_prefix() {
            let text = format!("{}NEWEST", "**x** ".repeat(8_000));
            let budget = 48_000;
            let bounded = outbound::bounded_body(&text, Some(budget));
            let serialized = serde_json::to_vec(&RoomMessageEventContent::text_markdown(&bounded))
                .expect("plain Matrix message serializes");

            assert!(bounded.starts_with("**x** "));
            assert!(!bounded.ends_with("NEWEST"));
            assert!(serialized.len() <= budget);
            assert!(
                serialized.len() > bounded.len(),
                "formatted_body expansion must be included in the budget"
            );

            let event_id = owned_event_id!("$draft:server");
            let bounded_edit = outbound::bounded_edit_body(&text, &event_id, Some(budget));
            let edited = RoomMessageEventContentWithoutRelation::new(MessageType::Text(
                TextMessageEventContent::markdown(&bounded_edit),
            ))
            .make_replacement(ReplacementMetadata::new(event_id, None));
            assert!(bounded_edit.starts_with("**x** "));
            assert!(!bounded_edit.ends_with("NEWEST"));
            assert!(
                serde_json::to_vec(&edited)
                    .expect("replacement Matrix message serializes")
                    .len()
                    <= budget
            );

            for message_max_bytes in [0, 511] {
                let config = MatrixConfig {
                    message_max_bytes,
                    ..Default::default()
                };
                assert_eq!(config.effective_message_max_bytes(), 512);
            }
        }

        fn single_draft(event_id: OwnedEventId) -> SingleDraft {
            SingleDraft {
                event_id,
                thread_anchor: None,
                lines: VecDeque::new(),
                last_text: DRAFT_PLACEHOLDER.to_string(),
                last_edit: Instant::now(),
            }
        }

        #[test]
        fn skip_when_text_unchanged() {
            let now = Instant::now();
            let d = draft("hello", now - Duration::from_secs(60));
            assert!(!partial_should_edit(
                &d,
                "hello",
                now,
                Duration::from_millis(500)
            ));
        }

        #[test]
        fn skip_within_rate_limit() {
            let now = Instant::now();
            let d = draft("hello", now - Duration::from_millis(100));
            assert!(!partial_should_edit(
                &d,
                "world",
                now,
                Duration::from_millis(500)
            ));
        }

        #[test]
        fn allow_after_rate_limit() {
            let now = Instant::now();
            let d = draft("hello", now - Duration::from_millis(600));
            assert!(partial_should_edit(
                &d,
                "world",
                now,
                Duration::from_millis(500)
            ));
        }

        #[test]
        fn partial_visible_text_strips_attachment_markers() {
            assert_eq!(
                partial_visible_text("Report ready [DOCUMENT:report.pdf]").as_deref(),
                Some("Report ready")
            );
        }

        #[test]
        fn partial_visible_text_skips_marker_only_updates() {
            assert_eq!(partial_visible_text("[DOCUMENT:report.pdf]"), None);
        }

        #[test]
        fn single_progress_slides_oldest_entries() {
            let mut draft = single_draft(owned_event_id!("$single:server"));
            push_single_progress_line(&mut draft, "one", 2);
            push_single_progress_line(&mut draft, "two", 2);
            push_single_progress_line(&mut draft, "three", 2);

            assert_eq!(
                single_visible_text_with_budget(&draft, usize::MAX),
                "two\nthree"
            );
        }

        #[test]
        fn single_progress_limit_counts_visible_lines_not_events() {
            let mut draft = single_draft(owned_event_id!("$single:server"));
            push_single_progress_line(
                &mut draft,
                &format!("{REASONING_FULL_PREFIX}one\ntwo\nthree"),
                2,
            );

            assert_eq!(
                single_visible_text_with_budget(&draft, usize::MAX),
                format!("{REASONING_FULL_PREFIX}two\nthree")
            );

            push_single_progress_line(&mut draft, "shell: printf 'a\\nb'\nnext\r\n", 2);

            assert_eq!(
                single_visible_text_with_budget(&draft, usize::MAX),
                format!("{REASONING_FULL_PREFIX}three\nshell\\: printf \\'a\\\\nb\\'␊next")
            );
        }

        #[test]
        fn single_progress_window_keeps_the_newest_physical_reasoning_lines() {
            let mut draft = single_draft(owned_event_id!("$single:server"));
            let reasoning = (1..=20)
                .map(|line| format!("line {line}"))
                .collect::<Vec<_>>()
                .join("\n");
            push_single_progress_line(
                &mut draft,
                &format!("{REASONING_FULL_PREFIX}{reasoning}"),
                5,
            );

            assert_eq!(
                single_visible_text_with_budget(&draft, usize::MAX),
                format!("{REASONING_FULL_PREFIX}line 16\nline 17\nline 18\nline 19\nline 20")
            );
        }

        #[test]
        fn single_reasoning_progress_updates_existing_line() {
            let mut draft = single_draft(owned_event_id!("$single:server"));
            push_single_progress_line(
                &mut draft,
                &format!("{REASONING_FULL_PREFIX}Thinking (round 2) through"),
                10,
            );
            push_single_progress_line(
                &mut draft,
                &format!("{REASONING_FULL_PREFIX} carefully"),
                10,
            );
            push_single_progress_line(&mut draft, &format!("{REASONING_FULL_PREFIX} now"), 10);

            assert_eq!(
                single_visible_text_with_budget(&draft, usize::MAX),
                format!("{REASONING_FULL_PREFIX}Thinking \\(round 2\\) through carefully now")
            );
        }

        #[test]
        fn single_reasoning_progress_keeps_complete_line_until_exact_event_fitting() {
            let mut draft = single_draft(owned_event_id!("$single:server"));
            let max_bytes = format!("{REASONING_FULL_PREFIX}abcd").len();

            push_single_progress_line(&mut draft, &format!("{REASONING_FULL_PREFIX}abcd"), 10);
            push_single_progress_line(&mut draft, &format!("{REASONING_FULL_PREFIX}efgh"), 10);

            let retained = draft.lines.front().expect("reasoning line retained");
            assert_eq!(retained.text, format!("{REASONING_FULL_PREFIX}abcdefgh"));
            assert!(retained.text.len() > max_bytes);
        }

        #[test]
        fn single_reasoning_progress_does_not_merge_into_static_status() {
            let mut draft = single_draft(owned_event_id!("$single:server"));
            push_single_progress_line(
                &mut draft,
                &format!("{THINKING_STATUS_PREFIX}Thinking...\n"),
                10,
            );
            push_single_progress_line(&mut draft, &format!("{REASONING_FULL_PREFIX}The"), 10);
            push_single_progress_line(&mut draft, &format!("{REASONING_FULL_PREFIX} answer"), 10);

            assert_eq!(
                single_visible_text_with_budget(&draft, usize::MAX),
                format!("{THINKING_STATUS_PREFIX}Thinking...\n{REASONING_FULL_PREFIX}The answer")
            );
        }

        #[test]
        fn single_reasoning_preserves_kind_when_text_matches_thinking_status() {
            let mut draft = single_draft(owned_event_id!("$single:server"));
            let status = thinking_status_text(0);
            let reasoning = format!("{REASONING_FULL_PREFIX}Thinking...\n");

            // Preserve source identity even though the two raw strings match.
            push_single_progress(&mut draft, DraftProgress::status(status.clone()), 10);
            push_single_progress(&mut draft, DraftProgress::reasoning(reasoning.clone()), 10);

            assert_eq!(
                status, reasoning,
                "the regression requires an exact collision"
            );
            assert_eq!(draft.lines.len(), 2);
            assert_eq!(draft.lines[0].kind, DraftProgressKind::Status);
            assert_eq!(draft.lines[1].kind, DraftProgressKind::Reasoning);
        }

        #[test]
        fn single_reasoning_progress_starts_new_line_after_tool_progress() {
            let mut draft = single_draft(owned_event_id!("$single:server"));
            push_single_progress_line(&mut draft, &format!("{REASONING_FULL_PREFIX}The"), 10);
            push_single_progress_line(&mut draft, "\u{2705} shell: command=true (0s)\n", 10);
            push_single_progress_line(&mut draft, &format!("{REASONING_FULL_PREFIX} answer"), 10);

            assert_eq!(
                single_visible_text_with_budget(&draft, usize::MAX),
                format!(
                    "{REASONING_FULL_PREFIX}The\n✅ shell\\: command\\=true \\(0s\\)\n{REASONING_FULL_PREFIX} answer"
                )
            );
        }

        #[test]
        fn single_status_progress_remains_one_static_line() {
            let mut draft = single_draft(owned_event_id!("$single:server"));
            let status = thinking_status_text(0);
            push_single_progress_line(&mut draft, &status, 10);
            push_single_progress_line(&mut draft, &status, 10);
            push_single_progress_line(&mut draft, &status, 10);

            assert_eq!(
                single_visible_text_with_budget(&draft, usize::MAX),
                format!("{THINKING_STATUS_PREFIX}Thinking...")
            );
        }

        #[test]
        fn single_status_progress_starts_new_line_after_tool_progress() {
            let mut draft = single_draft(owned_event_id!("$single:server"));
            push_single_progress_line(&mut draft, &thinking_status_text(0), 10);
            push_single_progress_line(&mut draft, "\u{2705} shell: command=true (0s)\n", 10);
            push_single_progress_line(&mut draft, &thinking_status_text(1), 10);

            assert_eq!(
                single_visible_text_with_budget(&draft, usize::MAX),
                format!(
                    "{THINKING_STATUS_PREFIX}Thinking...\n✅ shell\\: command\\=true \\(0s\\)\n{THINKING_STATUS_PREFIX}Thinking (round 2)..."
                )
            );
        }

        #[test]
        fn single_status_progress_does_not_downgrade_round_status() {
            let mut draft = single_draft(owned_event_id!("$single:server"));
            push_single_progress_line(&mut draft, &thinking_status_text(1), 10);
            push_single_progress_line(&mut draft, &thinking_status_text(0), 10);

            assert_eq!(
                single_visible_text_with_budget(&draft, usize::MAX),
                format!("{THINKING_STATUS_PREFIX}Thinking (round 2)...")
            );
        }

        #[test]
        fn single_progress_zero_limit_keeps_all_entries() {
            let mut draft = single_draft(owned_event_id!("$single:server"));
            push_single_progress_line(&mut draft, "one", 0);
            push_single_progress_line(&mut draft, "two", 0);
            push_single_progress_line(&mut draft, "three", 0);

            assert_eq!(
                single_visible_text_with_budget(&draft, usize::MAX),
                "one\ntwo\nthree"
            );
        }

        #[test]
        fn single_progress_byte_budget_drops_oldest_entries_after_line_limit() {
            let mut draft = single_draft(owned_event_id!("$single:server"));
            push_single_progress_line(&mut draft, "one", 0);
            push_single_progress_line(&mut draft, "two", 0);
            push_single_progress_line(&mut draft, "three", 0);

            assert_eq!(
                single_visible_text_with_budget(&draft, "two\nthree".len()),
                "two\nthree"
            );
        }

        #[test]
        fn single_progress_edit_budget_replaces_oversized_utf8_line_with_alert() {
            let mut draft = single_draft(owned_event_id!("$single:server"));
            push_single_progress_line(&mut draft, &"😀".repeat(300), 0);

            let visible = single_visible_text_with_edit_budget(&draft, 512);

            assert!(visible.contains("too large to fit"));
            assert!(
                outbound::serialized_edit_content_len(&visible, &draft.event_id)
                    .is_some_and(|actual| actual <= 512)
            );
        }

        #[test]
        fn single_progress_edit_budget_preserves_tool_identity_in_oversized_alert() {
            let mut draft = single_draft(owned_event_id!("$single:server"));
            push_single_progress_line(&mut draft, &format!("✅ browser: {}", "😀".repeat(300)), 0);

            let visible = single_visible_text_with_edit_budget(&draft, 512);

            assert!(visible.starts_with("✅ browser: "));
            assert!(visible.contains("too large to fit"));
            assert!(
                outbound::serialized_edit_content_len(&visible, &draft.event_id)
                    .is_some_and(|actual| actual <= 512)
            );
        }

        #[test]
        fn single_progress_normalizes_vertical_whitespace_for_matrix_only() {
            assert_eq!(
                normalize_matrix_progress_line("shell: printf 'a\\nb'\nnext\r\n"),
                "shell\\: printf \\'a\\\\nb\\'␊next"
            );
            assert_eq!(
                normalize_matrix_progress_line("delegate: prompt=Check **service**\nthen _report_"),
                "delegate\\: prompt\\=Check \\*\\*service\\*\\*␊then \\_report\\_"
            );
            assert_eq!(
                normalize_matrix_progress_line(&format!(
                    "{REASONING_FULL_PREFIX}Check **service**\nthen _report_"
                )),
                format!("{REASONING_FULL_PREFIX}Check \\*\\*service\\*\\*\nthen \\_report\\_")
            );
        }

        #[test]
        fn single_progress_uses_literal_matrix_markdown_transport_once() {
            let raw = "    **bold** <div data-x=\"1\">&amp;</div> `code`\t\u{001b}[31m";
            let encoded = normalize_matrix_progress_line(raw);

            assert!(encoded.starts_with('\u{00a0}'));
            assert!(
                encoded.starts_with("\u{00a0}   "),
                "indentation width is preserved"
            );
            assert!(encoded.contains("\\*\\*bold\\*\\*"));
            assert!(encoded.contains("\\<div data\\-x\\=\\\"1\\\"\\>\\&amp\\;\\<\\/div\\>"));
            assert!(encoded.contains('␉'));
            assert!(encoded.contains('␛'));

            let mut draft = single_draft(owned_event_id!("$single:server"));
            push_single_progress_line(&mut draft, raw, 0);
            let first_render = single_visible_text_with_budget(&draft, usize::MAX);
            let second_render = single_visible_text_with_budget(&draft, usize::MAX);
            assert_eq!(first_render, encoded);
            assert_eq!(
                second_render, encoded,
                "retained drafts must not double-escape"
            );

            let content = RoomMessageEventContent::text_markdown(&encoded);
            let serialized = serde_json::to_value(content).expect("Matrix content serializes");
            let formatted = serialized
                .get("formatted_body")
                .and_then(serde_json::Value::as_str)
                .expect("Markdown content has formatted body");
            assert!(formatted.contains("&lt;div"));
            assert!(!formatted.contains("<div data-x"));
            assert!(!formatted.contains("<strong>bold</strong>"));
            assert!(!formatted.contains("<pre><code>"));
        }

        #[test]
        fn single_edit_interval_can_skip_render_until_debounce_elapses() {
            let now = Instant::now();
            let mut draft = single_draft(owned_event_id!("$single:server"));
            draft.last_edit = now - Duration::from_millis(100);

            assert!(!single_edit_interval_elapsed(
                &draft,
                now,
                Duration::from_millis(500)
            ));

            draft.last_edit = now - Duration::from_millis(600);
            assert!(single_edit_interval_elapsed(
                &draft,
                now,
                Duration::from_millis(500)
            ));
        }

        #[test]
        fn single_render_changed_skips_duplicate_matrix_edits() {
            let mut draft = single_draft(owned_event_id!("$single:server"));
            draft.last_text = "one\ntwo".to_string();

            assert!(!single_render_changed(&draft, "one\ntwo"));
            assert!(single_render_changed(&draft, "two\nthree"));
        }

        #[test]
        fn failed_single_edit_leaves_retained_draft_flushable() {
            let mut draft = single_draft(owned_event_id!("$single:server"));
            push_single_progress_line(&mut draft, "one", 10);

            // Simulate a rendered edit body whose Matrix request fails: the
            // line buffer advanced, but the delivery checkpoint must not.
            assert_eq!(
                single_retained_draft_action(&draft, usize::MAX),
                SingleRetainedDraftAction::Flush("one".to_string())
            );

            assert!(mark_single_edit_delivered(
                &mut draft,
                &owned_event_id!("$single:server"),
                "one".to_string(),
                Instant::now(),
            ));
            assert_eq!(
                single_retained_draft_action(&draft, usize::MAX),
                SingleRetainedDraftAction::KeepCurrent
            );
        }

        #[test]
        fn single_edit_delivery_ignores_replaced_draft_event() {
            let mut draft = single_draft(owned_event_id!("$current:server"));

            assert!(!mark_single_edit_delivered(
                &mut draft,
                &owned_event_id!("$old:server"),
                "old progress".to_string(),
                Instant::now(),
            ));
            assert_eq!(draft.last_text, DRAFT_PLACEHOLDER);
        }

        #[test]
        fn single_finalize_plan_deletes_draft_before_sending_final_when_enabled() {
            assert_eq!(
                single_finalize_plan(true, true, true),
                streaming::SingleFinalizePlan::DeleteDraftThenSendFinal
            );
        }

        #[test]
        fn single_finalize_plan_keeps_draft_but_still_sends_final_when_disabled() {
            assert_eq!(
                single_finalize_plan(true, false, true),
                streaming::SingleFinalizePlan::KeepDraftThenSendFinal
            );
            assert_eq!(
                single_finalize_plan(false, true, true),
                streaming::SingleFinalizePlan::SendFinalOnly
            );
            assert_eq!(
                single_finalize_plan(false, true, false),
                streaming::SingleFinalizePlan::Noop
            );
        }

        #[test]
        fn single_retained_draft_action_flushes_latest_unflushed_progress() {
            let mut draft = single_draft(owned_event_id!("$single:server"));
            draft.last_text = "one".to_string();
            push_single_progress_line(&mut draft, "one", 10);
            push_single_progress_line(&mut draft, "two", 10);

            assert_eq!(
                single_retained_draft_action(&draft, usize::MAX),
                SingleRetainedDraftAction::Flush("one\ntwo".to_string())
            );
        }

        #[test]
        fn single_retained_draft_action_uses_the_serialized_edit_budget() {
            let mut draft = single_draft(owned_event_id!("$single:server"));
            push_single_progress_line(&mut draft, "old", 0);
            push_single_progress_line(&mut draft, &"😀".repeat(300), 0);

            let action = single_retained_draft_action(&draft, 512);
            let SingleRetainedDraftAction::Flush(visible) = action else {
                panic!("unflushed progress must produce a Matrix edit");
            };

            assert!(visible.contains("too large to fit"));
            assert!(
                outbound::serialized_edit_content_len(&visible, &draft.event_id)
                    .is_some_and(|actual| actual <= 512)
            );
        }

        #[test]
        fn single_retained_draft_action_keeps_current_visible_text() {
            let mut draft = single_draft(owned_event_id!("$single:server"));
            push_single_progress_line(&mut draft, "one", 10);
            draft.last_text = "one".to_string();

            assert_eq!(
                single_retained_draft_action(&draft, usize::MAX),
                SingleRetainedDraftAction::KeepCurrent
            );
        }

        #[test]
        fn single_retained_draft_action_deletes_placeholder_without_progress() {
            let draft = single_draft(owned_event_id!("$single:server"));

            assert_eq!(
                single_retained_draft_action(&draft, usize::MAX),
                SingleRetainedDraftAction::DeletePlaceholder
            );
        }

        #[test]
        fn single_retained_draft_action_deletes_placeholder_when_progress_cannot_fit() {
            let mut draft = single_draft(owned_event_id!("$single:server"));
            push_single_progress_line(&mut draft, "unpublished progress", 10);

            assert_eq!(
                single_retained_draft_action(&draft, 0),
                SingleRetainedDraftAction::DeletePlaceholder
            );
        }

        #[test]
        fn single_cancel_deletes_placeholder_but_retains_durable_progress() {
            let mut draft = single_draft(owned_event_id!("$single:server"));
            assert!(single_cancel_deletes_draft(&draft, false));

            push_single_progress_line(&mut draft, "one", 10);
            assert!(single_cancel_deletes_draft(&draft, false));

            draft.last_text = "one".to_string();
            assert!(!single_cancel_deletes_draft(&draft, false));
            assert!(single_cancel_deletes_draft(&draft, true));
        }

        #[tokio::test]
        async fn single_message_update_draft_ignores_answer_text() {
            let state_dir = TempDir::new().expect("temp state dir");
            let channel = MatrixChannel::new(
                MatrixConfig {
                    homeserver: "https://matrix.invalid".to_string(),
                    access_token: Some("test-token".to_string()),
                    stream_mode: MatrixStreamMode::SingleMessage,
                    ..MatrixConfig::default()
                },
                "matrix",
                Arc::new(Vec::<String>::new),
                state_dir.path().to_path_buf(),
            )
            .expect("matrix channel");
            let key =
                super::super::streaming_key("!room:server", "$draft:server").expect("draft key");

            {
                let mut state = channel.streaming_state.write().await;
                insert_single(
                    &mut state,
                    key.clone(),
                    single_draft(owned_event_id!("$draft:server")),
                )
                .expect("single-message state accepts draft");
            }

            Channel::update_draft(&channel, "!room:server", "$draft:server", "final prose")
                .await
                .expect("single_message answer deltas are ignored without Matrix I/O");

            let mut state = channel.streaming_state.write().await;
            let draft =
                streaming::single_for_update(&mut state, &key).expect("draft remains active");
            assert!(draft.lines.is_empty());
            assert_eq!(draft.last_text, DRAFT_PLACEHOLDER);
        }

        async fn assert_retained_single_draft_flush_failure(
            last_text: &str,
            expect_placeholder_cleanup: bool,
        ) {
            let server = MockServer::start().await;
            let room_id = "!room:server";
            let draft_id = owned_event_id!("$draft:server");

            Mock::given(method("GET"))
                .and(path_regex(r"^/_matrix/client/versions$"))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "versions": ["r0.6.0", "v1.1", "v1.2", "v1.3", "v1.4", "v1.5"],
                    "unstable_features": {}
                })))
                .expect(1..)
                .mount(&server)
                .await;

            Mock::given(method("GET"))
                .and(path_regex(
                    r"^/_matrix/client/(v3|r0)/profile/.*/displayname$",
                ))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "displayname": "ZeroClaw Test"
                })))
                .mount(&server)
                .await;

            Mock::given(method("GET"))
                .and(path_regex(
                    r"^/_matrix/client/(v3|r0)/user/.*/account_data/m\.secret_storage\.default_key$",
                ))
                .respond_with(ResponseTemplate::new(404).set_body_json(serde_json::json!({
                    "errcode": "M_NOT_FOUND",
                    "error": "not found"
                })))
                .mount(&server)
                .await;

            Mock::given(method("POST"))
                .and(path_regex(r"^/_matrix/client/(v3|r0)/keys/upload$"))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "one_time_key_counts": {}
                })))
                .mount(&server)
                .await;

            Mock::given(method("POST"))
                .and(path_regex(r"^/_matrix/client/(v3|r0)/keys/query$"))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "device_keys": {}
                })))
                .mount(&server)
                .await;

            Mock::given(method("GET"))
                .and(path_regex(r"^/_matrix/client/(v3|r0)/sync$"))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "next_batch": "s1",
                    "rooms": {
                        "join": {
                            room_id: {
                                "state": { "events": [] },
                                "timeline": {
                                    "limited": false,
                                    "prev_batch": "t0",
                                    "events": [{
                                        "type": "m.room.message",
                                        "sender": "@bot:server",
                                        "event_id": draft_id.as_str(),
                                        "origin_server_ts": 1,
                                        "content": {
                                            "msgtype": "m.text",
                                            "body": last_text
                                        }
                                    }]
                                }
                            }
                        }
                    }
                })))
                .expect(1)
                .mount(&server)
                .await;

            Mock::given(method("GET"))
                .and(path_regex(r"^/_matrix/client/(v3|r0)/rooms/.*/event/.*$"))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "type": "m.room.message",
                    "sender": "@bot:server",
                    "event_id": draft_id.as_str(),
                    "origin_server_ts": 1,
                    "room_id": room_id,
                    "content": {
                        "msgtype": "m.text",
                        "body": last_text
                    }
                })))
                // The SDK can use the sync-populated event cache or fetch it.
                // The failed edit and final send remain strictly required below.
                .expect(0..=1)
                .mount(&server)
                .await;

            if expect_placeholder_cleanup {
                Mock::given(method("PUT"))
                    .and(path_regex(
                        r"^/_matrix/client/(v3|r0)/rooms/.*/redact/.*/.*$",
                    ))
                    .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                        "event_id": "$redaction:server"
                    })))
                    .expect(1)
                    .mount(&server)
                    .await;
            }

            Mock::given(method("GET"))
                .and(path_regex(
                    r"^/_matrix/client/(v3|r0)/rooms/.*/state/m\.room\.encryption/?$",
                ))
                .respond_with(ResponseTemplate::new(404).set_body_json(serde_json::json!({
                    "errcode": "M_NOT_FOUND",
                    "error": "room is not encrypted"
                })))
                .mount(&server)
                .await;

            Mock::given(method("PUT"))
                .and(path_regex(
                    r"^/_matrix/client/(v3|r0)/rooms/.*/send/m\.room\.message/.*$",
                ))
                .and(body_partial_json(serde_json::json!({
                    "m.relates_to": {
                        "rel_type": "m.replace",
                        "event_id": draft_id.as_str()
                    }
                })))
                .respond_with(ResponseTemplate::new(400).set_body_json(serde_json::json!({
                    "errcode": "M_BAD_JSON",
                    "error": "edit failed"
                })))
                .expect(1)
                .mount(&server)
                .await;

            Mock::given(method("PUT"))
                .and(path_regex(
                    r"^/_matrix/client/(v3|r0)/rooms/.*/send/m\.room\.message/.*$",
                ))
                .and(body_partial_json(serde_json::json!({
                    "body": "final answer"
                })))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "event_id": "$final:server"
                })))
                .expect(1)
                .mount(&server)
                .await;

            let state_dir = TempDir::new().expect("temp state dir");
            let channel = MatrixChannel::new(
                MatrixConfig {
                    homeserver: server.uri(),
                    access_token: Some("secret-token".to_string()),
                    user_id: Some("@bot:server".to_string()),
                    device_id: Some("DEVICE".to_string()),
                    allowed_rooms: vec![room_id.to_string()],
                    stream_mode: MatrixStreamMode::SingleMessage,
                    stream_draft_delete: false,
                    reply_in_thread: false,
                    ack_reactions: Some(false),
                    ..MatrixConfig::default()
                },
                "matrix",
                Arc::new(Vec::<String>::new),
                state_dir.path().to_path_buf(),
            )
            .expect("matrix channel");

            let client = channel.ensure_client().await.expect("matrix client");
            if let Err(err) = client.sync_once(SyncSettings::default()).await {
                let paths = server
                    .received_requests()
                    .await
                    .unwrap_or_default()
                    .into_iter()
                    .map(|request| request.url.path().to_string())
                    .collect::<Vec<_>>();
                panic!("mock sync populates joined room: {err}; received paths: {paths:?}");
            }

            let key = super::super::streaming_key(room_id, draft_id.as_str()).expect("draft key");
            {
                let mut draft = single_draft(draft_id.clone());
                draft.last_text = last_text.to_string();
                push_single_progress_line(&mut draft, "new progress", 10);
                let mut state = channel.streaming_state.write().await;
                insert_single(&mut state, key, draft).expect("single-message state accepts draft");
            }

            match tokio::time::timeout(
                Duration::from_secs(5),
                channel.finalize_draft(room_id, draft_id.as_str(), "final answer", false),
            )
            .await
            {
                Ok(Ok(_)) => {}
                Ok(Err(err)) => {
                    let paths = server
                        .received_requests()
                        .await
                        .unwrap_or_default()
                        .into_iter()
                        .map(|request| request.url.path().to_string())
                        .collect::<Vec<_>>();
                    panic!(
                        "retained draft flush failure must not block final send: {err}; received paths: {paths:?}"
                    );
                }
                Err(_) => {
                    let paths = server
                        .received_requests()
                        .await
                        .unwrap_or_default()
                        .into_iter()
                        .map(|request| request.url.path().to_string())
                        .collect::<Vec<_>>();
                    panic!("retained draft finalize timed out; received paths: {paths:?}");
                }
            }

            let requests = server
                .received_requests()
                .await
                .expect("requests captured by Matrix mock");
            let redaction_index = requests
                .iter()
                .position(|request| request.url.path().contains("/redact/"));
            assert_eq!(
                redaction_index.is_some(),
                expect_placeholder_cleanup,
                "placeholder cleanup must match the Matrix delivery checkpoint"
            );
            if let Some(redaction_index) = redaction_index {
                let final_index = requests
                    .iter()
                    .position(|request| {
                        request.url.path().contains("/send/m.room.message/")
                            && String::from_utf8_lossy(&request.body).contains("final answer")
                    })
                    .expect("final answer request captured");
                assert!(
                    redaction_index < final_index,
                    "placeholder cleanup must be attempted before the final answer"
                );
            }
        }

        #[tokio::test]
        async fn retained_single_draft_flush_failure_still_sends_final() {
            assert_retained_single_draft_flush_failure("old progress", false).await;
        }

        #[tokio::test]
        async fn retained_placeholder_draft_flush_failure_redacts_before_final() {
            assert_retained_single_draft_flush_failure(DRAFT_PLACEHOLDER, true).await;
        }

        async fn assert_single_redact_failure_still_sends_budgeted_final(
            stream_draft_delete: bool,
        ) {
            let server = MockServer::start().await;
            let room_id = "!room:server";
            let draft_id = owned_event_id!("$draft:server");

            Mock::given(method("GET"))
                .and(path_regex(r"^/_matrix/client/versions$"))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "versions": ["r0.6.0", "v1.1", "v1.2", "v1.3", "v1.4", "v1.5"],
                    "unstable_features": {}
                })))
                .expect(1..)
                .mount(&server)
                .await;

            Mock::given(method("GET"))
                .and(path_regex(
                    r"^/_matrix/client/(v3|r0)/profile/.*/displayname$",
                ))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "displayname": "ZeroClaw Test"
                })))
                .mount(&server)
                .await;

            Mock::given(method("GET"))
                .and(path_regex(
                    r"^/_matrix/client/(v3|r0)/user/.*/account_data/m\.secret_storage\.default_key$",
                ))
                .respond_with(ResponseTemplate::new(404).set_body_json(serde_json::json!({
                    "errcode": "M_NOT_FOUND",
                    "error": "not found"
                })))
                .mount(&server)
                .await;

            Mock::given(method("POST"))
                .and(path_regex(r"^/_matrix/client/(v3|r0)/keys/upload$"))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "one_time_key_counts": {}
                })))
                .mount(&server)
                .await;

            Mock::given(method("POST"))
                .and(path_regex(r"^/_matrix/client/(v3|r0)/keys/query$"))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "device_keys": {}
                })))
                .mount(&server)
                .await;

            Mock::given(method("GET"))
                .and(path_regex(r"^/_matrix/client/(v3|r0)/sync$"))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "next_batch": "s1",
                    "rooms": {
                        "join": {
                            room_id: {
                                "state": { "events": [] },
                                "timeline": {
                                    "limited": false,
                                    "prev_batch": "t0",
                                    "events": [{
                                        "type": "m.room.message",
                                        "sender": "@bot:server",
                                        "event_id": draft_id.as_str(),
                                        "origin_server_ts": 1,
                                        "content": {
                                            "msgtype": "m.text",
                                            "body": "old progress"
                                        }
                                    }]
                                }
                            }
                        }
                    }
                })))
                .expect(1)
                .mount(&server)
                .await;

            Mock::given(method("GET"))
                .and(path_regex(
                    r"^/_matrix/client/(v3|r0)/rooms/.*/state/m\.room\.encryption/?$",
                ))
                .respond_with(ResponseTemplate::new(404).set_body_json(serde_json::json!({
                    "errcode": "M_NOT_FOUND",
                    "error": "room is not encrypted"
                })))
                .mount(&server)
                .await;

            Mock::given(method("PUT"))
                .and(path_regex(
                    r"^/_matrix/client/(v3|r0)/rooms/.*/redact/.*/.*$",
                ))
                .respond_with(ResponseTemplate::new(403).set_body_json(serde_json::json!({
                    "errcode": "M_FORBIDDEN",
                    "error": "redact forbidden"
                })))
                .expect(1)
                .mount(&server)
                .await;

            Mock::given(method("PUT"))
                .and(path_regex(
                    r"^/_matrix/client/(v3|r0)/rooms/.*/send/m\.room\.message/.*$",
                ))
                .and(body_partial_json(serde_json::json!({
                    "body": "😀😀"
                })))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "event_id": "$final:server"
                })))
                .expect(2)
                .mount(&server)
                .await;

            let approval_prompt =
                "Approval required: reply approve or deny with token approval-12345";
            Mock::given(method("PUT"))
                .and(path_regex(
                    r"^/_matrix/client/(v3|r0)/rooms/.*/send/m\.room\.message/.*$",
                ))
                .and(body_partial_json(serde_json::json!({
                    "body": approval_prompt
                })))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "event_id": "$approval:server"
                })))
                .expect(1)
                .mount(&server)
                .await;

            let state_dir = TempDir::new().expect("temp state dir");
            let channel = MatrixChannel::new(
                MatrixConfig {
                    homeserver: server.uri(),
                    access_token: Some("secret-token".to_string()),
                    user_id: Some("@bot:server".to_string()),
                    device_id: Some("DEVICE".to_string()),
                    allowed_rooms: vec![room_id.to_string()],
                    stream_mode: MatrixStreamMode::SingleMessage,
                    stream_draft_delete,
                    message_max_bytes: 5,
                    reply_in_thread: false,
                    ack_reactions: Some(false),
                    ..MatrixConfig::default()
                },
                "matrix",
                Arc::new(Vec::<String>::new),
                state_dir.path().to_path_buf(),
            )
            .expect("matrix channel");

            let client = channel.ensure_client().await.expect("matrix client");
            match tokio::time::timeout(
                Duration::from_secs(5),
                client.sync_once(SyncSettings::default()),
            )
            .await
            {
                Ok(Ok(_)) => {}
                Ok(Err(err)) => {
                    let paths = server
                        .received_requests()
                        .await
                        .unwrap_or_default()
                        .into_iter()
                        .map(|request| request.url.path().to_string())
                        .collect::<Vec<_>>();
                    panic!("mock sync populates joined room: {err}; received paths: {paths:?}");
                }
                Err(_) => {
                    let paths = server
                        .received_requests()
                        .await
                        .unwrap_or_default()
                        .into_iter()
                        .map(|request| request.url.path().to_string())
                        .collect::<Vec<_>>();
                    panic!("mock sync timed out; received paths: {paths:?}");
                }
            }

            channel
                .send(&SendMessage::new(approval_prompt, room_id))
                .await
                .expect("ordinary approval-style send remains unbounded");
            channel
                .send_final(&SendMessage::new("😀😀", room_id))
                .await
                .expect("no-draft final uses the single-message budget");

            let key = super::super::streaming_key(room_id, draft_id.as_str()).expect("draft key");
            {
                let draft = single_draft(draft_id.clone());
                let mut state = channel.streaming_state.write().await;
                insert_single(&mut state, key, draft).expect("single-message state accepts draft");
            }

            match tokio::time::timeout(
                Duration::from_secs(5),
                channel.finalize_draft(room_id, draft_id.as_str(), "😀😀", false),
            )
            .await
            {
                Ok(Ok(())) => {}
                Ok(Err(err)) => {
                    let paths = server
                        .received_requests()
                        .await
                        .unwrap_or_default()
                        .into_iter()
                        .map(|request| request.url.path().to_string())
                        .collect::<Vec<_>>();
                    panic!(
                        "redaction failure must not block final send: {err}; received paths: {paths:?}"
                    );
                }
                Err(_) => {
                    let paths = server
                        .received_requests()
                        .await
                        .unwrap_or_default()
                        .into_iter()
                        .map(|request| request.url.path().to_string())
                        .collect::<Vec<_>>();
                    panic!("single-message finalize timed out; received paths: {paths:?}");
                }
            }
        }

        #[tokio::test]
        async fn single_delete_redact_failure_still_sends_utf8_budgeted_final() {
            assert_single_redact_failure_still_sends_budgeted_final(true).await;
        }

        #[tokio::test]
        async fn retained_placeholder_redact_failure_still_sends_utf8_budgeted_final() {
            assert_single_redact_failure_still_sends_budgeted_final(false).await;
        }

        #[test]
        fn marker_only_partial_finalize_redacts_placeholder_after_upload() {
            assert_eq!(
                decide_partial_finalize_action(true, true),
                PartialFinalizeAction::RedactDraft
            );
        }

        #[test]
        fn text_partial_finalize_keeps_editing_draft_after_upload() {
            assert_eq!(
                decide_partial_finalize_action(false, true),
                PartialFinalizeAction::EditDraft
            );
        }

        #[test]
        fn text_only_partial_finalize_keeps_editing_draft() {
            assert_eq!(
                decide_partial_finalize_action(false, false),
                PartialFinalizeAction::EditDraft
            );
        }

        #[test]
        fn empty_partial_finalize_without_upload_reports_empty_error() {
            assert_eq!(
                decide_partial_finalize_action(true, false),
                PartialFinalizeAction::EmptyError
            );
        }

        #[test]
        fn draft_keys_include_message_id_for_same_room_concurrency() {
            let room = owned_room_id!("!room:server");
            let first = streaming::draft_key(room.clone(), "$draft-a:server").unwrap();
            let second = streaming::draft_key(room.clone(), "$draft-b:server").unwrap();

            assert_ne!(first, second);

            let mut state = streaming::State::for_stream_mode(MatrixStreamMode::Partial);
            insert_partial(
                &mut state,
                first.clone(),
                PartialDraft {
                    event_id: owned_event_id!("$draft-a:server"),
                    thread_anchor: None,
                    last_text: "first".to_string(),
                    last_edit: Instant::now(),
                },
            )
            .expect("partial state accepts first draft");
            insert_partial(
                &mut state,
                second.clone(),
                PartialDraft {
                    event_id: owned_event_id!("$draft-b:server"),
                    thread_anchor: None,
                    last_text: "second".to_string(),
                    last_edit: Instant::now(),
                },
            )
            .expect("partial state accepts second draft");

            assert_eq!(partial_len(&state), 2);
            assert_eq!(
                streaming::take_partial(&mut state, &second).map(|draft| draft.event_id),
                Some(owned_event_id!("$draft-b:server"))
            );
            assert!(partial_contains(&state, &first));
        }

        #[test]
        fn partial_lifecycle_lookup_isolates_update_finalize_and_cancel_by_message_id() {
            let recipient = "!room:server";
            let first = super::super::streaming_key(recipient, "$draft-a:server").unwrap();
            let second = super::super::streaming_key(recipient, "$draft-b:server").unwrap();
            let canceled = super::super::streaming_key(recipient, "$draft-c:server").unwrap();

            let mut state = State::for_stream_mode(MatrixStreamMode::Partial);
            insert_partial(
                &mut state,
                first.clone(),
                partial_draft(owned_event_id!("$draft-a:server"), "first"),
            )
            .expect("partial state accepts first draft");
            insert_partial(
                &mut state,
                second.clone(),
                partial_draft(owned_event_id!("$draft-b:server"), "second"),
            )
            .expect("partial state accepts second draft");

            streaming::partial_for_update(&mut state, &second)
                .expect("second draft remains addressable")
                .last_text = "second updated".to_string();

            assert_eq!(
                streaming::partial_for_update(&mut state, &first)
                    .expect("first draft remains isolated")
                    .last_text,
                "first"
            );

            let finalized = streaming::take_partial(&mut state, &second)
                .expect("finalize removes only the addressed draft");
            assert_eq!(finalized.event_id, owned_event_id!("$draft-b:server"));
            assert!(partial_contains(&state, &first));
            assert!(!partial_contains(&state, &second));

            insert_partial(
                &mut state,
                canceled.clone(),
                partial_draft(owned_event_id!("$draft-c:server"), "cancel me"),
            )
            .expect("partial state accepts canceled draft");
            let canceled_draft = streaming::take_partial(&mut state, &canceled)
                .expect("cancel removes only the addressed draft");
            assert_eq!(canceled_draft.event_id, owned_event_id!("$draft-c:server"));
            assert!(partial_contains(&state, &first));
            assert!(!partial_contains(&state, &canceled));
        }

        #[test]
        fn single_message_lifecycle_lookup_isolates_update_finalize_and_cancel_by_message_id() {
            let recipient = "!room:server";
            let first = super::super::streaming_key(recipient, "$draft-a:server").unwrap();
            let second = super::super::streaming_key(recipient, "$draft-b:server").unwrap();
            let canceled = super::super::streaming_key(recipient, "$draft-c:server").unwrap();

            let mut state = State::for_stream_mode(MatrixStreamMode::SingleMessage);
            insert_single(
                &mut state,
                first.clone(),
                single_draft(owned_event_id!("$draft-a:server")),
            )
            .expect("single state accepts first draft");
            insert_single(
                &mut state,
                second.clone(),
                single_draft(owned_event_id!("$draft-b:server")),
            )
            .expect("single state accepts second draft");

            push_single_progress_line(
                streaming::single_for_update(&mut state, &second)
                    .expect("second draft remains addressable"),
                "second updated",
                10,
            );

            assert_eq!(
                streaming::single_for_update(&mut state, &first)
                    .expect("first draft remains isolated")
                    .lines
                    .len(),
                0
            );

            let finalized = streaming::take_single(&mut state, &second)
                .expect("finalize removes only the addressed draft");
            assert_eq!(finalized.event_id, owned_event_id!("$draft-b:server"));
            assert!(single_contains(&state, &first));
            assert!(!single_contains(&state, &second));

            insert_single(
                &mut state,
                canceled.clone(),
                single_draft(owned_event_id!("$draft-c:server")),
            )
            .expect("single state accepts canceled draft");
            let canceled_draft = streaming::take_single(&mut state, &canceled)
                .expect("cancel removes only the addressed draft");
            assert_eq!(canceled_draft.event_id, owned_event_id!("$draft-c:server"));
            assert!(single_contains(&state, &first));
            assert!(!single_contains(&state, &canceled));
        }

        #[test]
        fn multi_message_lifecycle_lookup_isolates_update_finalize_and_cancel_by_message_id() {
            let recipient = "!room:server";
            let first =
                super::super::streaming_key(recipient, "multi_message_synthetic:first").unwrap();
            let second =
                super::super::streaming_key(recipient, "multi_message_synthetic:second").unwrap();
            let canceled =
                super::super::streaming_key(recipient, "multi_message_synthetic:cancel").unwrap();

            let mut state = State::for_stream_mode(MatrixStreamMode::MultiMessage);
            insert_multi(
                &mut state,
                first.clone(),
                MultiDraft {
                    thread_anchor: None,
                    confirmed_prefix: "one\n\n".to_string(),
                },
            )
            .expect("multi state accepts first draft");
            insert_multi(
                &mut state,
                second.clone(),
                MultiDraft {
                    thread_anchor: None,
                    confirmed_prefix: String::new(),
                },
            )
            .expect("multi state accepts second draft");

            streaming::multi_for_update(&mut state, &second)
                .expect("second multi-message draft remains addressable")
                .confirmed_prefix = "second one\n\n".to_string();

            assert_eq!(
                streaming::multi_for_update(&mut state, &first)
                    .expect("first multi-message draft remains isolated")
                    .confirmed_prefix,
                "one\n\n"
            );

            let finalized = streaming::take_multi(&mut state, &second)
                .expect("finalize removes only the addressed multi-message draft");
            assert_eq!(finalized.confirmed_prefix, "second one\n\n");
            assert!(multi_contains(&state, &first));
            assert!(!multi_contains(&state, &second));

            insert_multi(
                &mut state,
                canceled.clone(),
                MultiDraft {
                    thread_anchor: None,
                    confirmed_prefix: "c\n\n".to_string(),
                },
            )
            .expect("multi state accepts canceled draft");
            let canceled_draft = streaming::take_multi(&mut state, &canceled)
                .expect("cancel removes only the addressed multi-message draft");
            assert_eq!(canceled_draft.confirmed_prefix, "c\n\n");
            assert!(multi_contains(&state, &first));
            assert!(!multi_contains(&state, &canceled));
        }

        #[test]
        fn multi_message_synthetic_draft_ids_are_unique() {
            let first = streaming::new_multi_message_draft_id();
            let second = streaming::new_multi_message_draft_id();

            assert_ne!(first, second);
            assert!(first.starts_with("multi_message_synthetic:"));
            assert!(second.starts_with("multi_message_synthetic:"));
        }
    }

    mod live_smoke {
        use std::{
            env,
            sync::Arc,
            time::{Duration, Instant, SystemTime, UNIX_EPOCH},
        };

        use matrix_sdk::config::SyncSettings;
        use tempfile::TempDir;
        use zeroclaw_api::channel::{Channel, SendMessage};
        use zeroclaw_config::schema::{MatrixConfig, MatrixStreamMode};

        use super::super::{
            MatrixChannel, inbound::SYNC_LONGPOLL_TIMEOUT, streaming, streaming_key,
        };

        fn env_first(primary: &str, fallback: &str) -> String {
            env::var(primary)
                .or_else(|_| env::var(fallback))
                .unwrap_or_else(|_| panic!("set {primary} or {fallback} to run Matrix live smoke"))
        }

        #[tokio::test]
        #[ignore = "requires Matrix smoke credentials and a disposable test room"]
        async fn same_room_partial_draft_lifecycle_uses_real_draft_ids() {
            let homeserver = env_first(
                "ZEROCLAW_MATRIX_SMOKE_HOMESERVER",
                "ZEROCLAW_MATRIX_HOMESERVER",
            );
            let room_id = env_first("ZEROCLAW_MATRIX_SMOKE_ROOM_ID", "ZEROCLAW_MATRIX_ROOM_ID");
            let access_token = env_first(
                "ZEROCLAW_MATRIX_SMOKE_ACCESS_TOKEN",
                "ZEROCLAW_MATRIX_ACCESS_TOKEN",
            );
            let device_id = env_first(
                "ZEROCLAW_MATRIX_SMOKE_DEVICE_ID",
                "ZEROCLAW_MATRIX_DEVICE_ID",
            );
            let stamp = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .expect("system time before unix epoch")
                .as_secs();

            let config = MatrixConfig {
                enabled: true,
                homeserver,
                access_token: Some(access_token),
                device_id: Some(device_id),
                allowed_rooms: vec![room_id.clone()],
                stream_mode: MatrixStreamMode::Partial,
                draft_update_interval_ms: 50,
                multi_message_delay_ms: 0,
                stream_draft_lines: 10,
                message_max_bytes: 48_000,
                stream_draft_delete: true,
                reply_in_thread: false,
                ack_reactions: Some(false),
                approval_timeout_secs: 1,
                ..MatrixConfig::default()
            };
            let state_dir = TempDir::new().expect("temp state dir");
            let channel = MatrixChannel::new(
                config,
                "matrix",
                Arc::new(Vec::<String>::new),
                state_dir.path().to_path_buf(),
            )
            .expect("matrix channel");

            let client = channel.ensure_client().await.expect("matrix client");
            client
                .sync_once(SyncSettings::default().timeout(SYNC_LONGPOLL_TIMEOUT))
                .await
                .expect("initial Matrix sync");

            let first = channel
                .send_draft(&SendMessage::new(
                    format!("zeroclaw draft lifecycle smoke {stamp} first"),
                    &room_id,
                ))
                .await
                .expect("send first draft")
                .expect("partial mode returns first draft event id");
            let second = channel
                .send_draft(&SendMessage::new(
                    format!("zeroclaw draft lifecycle smoke {stamp} second"),
                    &room_id,
                ))
                .await
                .expect("send second draft")
                .expect("partial mode returns second draft event id");
            assert_ne!(first, second);

            let first_key = streaming_key(&room_id, &first).expect("first draft key");
            let second_key = streaming_key(&room_id, &second).expect("second draft key");
            {
                let state = channel.streaming_state.read().await;
                assert!(streaming::partial_contains(&state, &first_key));
                assert!(streaming::partial_contains(&state, &second_key));
            }

            tokio::time::sleep(Duration::from_millis(60)).await;
            let first_update = format!("zeroclaw draft lifecycle smoke {stamp} first update");
            channel
                .update_draft(&room_id, &first, &first_update)
                .await
                .expect("update first draft by id");
            {
                let mut state = channel.streaming_state.write().await;
                assert_eq!(
                    streaming::partial_for_update(&mut state, &first_key)
                        .map(|draft| draft.last_text.as_str()),
                    Some(first_update.as_str())
                );
                assert!(streaming::partial_contains(&state, &second_key));
            }

            channel
                .finalize_draft(
                    &room_id,
                    &second,
                    &format!("zeroclaw draft lifecycle smoke {stamp} second final"),
                    false,
                )
                .await
                .expect("finalize second draft by id");
            {
                let state = channel.streaming_state.read().await;
                assert!(streaming::partial_contains(&state, &first_key));
                assert!(!streaming::partial_contains(&state, &second_key));
            }

            channel
                .cancel_draft(&room_id, &first)
                .await
                .expect("cancel first draft by id");
            {
                let state = channel.streaming_state.read().await;
                assert_eq!(streaming::partial_len(&state), 0);
            }
        }

        #[tokio::test]
        #[ignore = "requires Matrix smoke credentials and a disposable test room"]
        async fn same_room_single_message_draft_edits_one_real_event() {
            let homeserver = env_first(
                "ZEROCLAW_MATRIX_SMOKE_HOMESERVER",
                "ZEROCLAW_MATRIX_HOMESERVER",
            );
            let room_id = env_first("ZEROCLAW_MATRIX_SMOKE_ROOM_ID", "ZEROCLAW_MATRIX_ROOM_ID");
            let access_token = env_first(
                "ZEROCLAW_MATRIX_SMOKE_ACCESS_TOKEN",
                "ZEROCLAW_MATRIX_ACCESS_TOKEN",
            );
            let device_id = env_first(
                "ZEROCLAW_MATRIX_SMOKE_DEVICE_ID",
                "ZEROCLAW_MATRIX_DEVICE_ID",
            );
            let stamp = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .expect("system time before unix epoch")
                .as_secs();

            let config = MatrixConfig {
                enabled: true,
                homeserver,
                access_token: Some(access_token),
                device_id: Some(device_id),
                allowed_rooms: vec![room_id.clone()],
                stream_mode: MatrixStreamMode::SingleMessage,
                draft_update_interval_ms: 50,
                stream_draft_lines: 5,
                message_max_bytes: 512,
                stream_draft_delete: true,
                reply_in_thread: false,
                ack_reactions: Some(false),
                approval_timeout_secs: 1,
                ..MatrixConfig::default()
            };
            let state_dir = TempDir::new().expect("temp state dir");
            let channel = MatrixChannel::new(
                config,
                "matrix",
                Arc::new(Vec::<String>::new),
                state_dir.path().to_path_buf(),
            )
            .expect("matrix channel");

            let client = channel.ensure_client().await.expect("matrix client");
            client
                .sync_once(SyncSettings::default().timeout(SYNC_LONGPOLL_TIMEOUT))
                .await
                .expect("initial Matrix sync");

            let draft = channel
                .send_draft(&SendMessage::new(
                    format!("zeroclaw single-message smoke {stamp} draft"),
                    &room_id,
                ))
                .await
                .expect("send single-message draft")
                .expect("single-message mode returns a real draft event id");
            let key = streaming_key(&room_id, &draft).expect("draft key");

            tokio::time::sleep(Duration::from_millis(60)).await;
            channel
                .update_draft_progress(
                    &room_id,
                    &draft,
                    &format!("💭 zeroclaw single-message smoke {stamp} **literal** <tag>"),
                )
                .await
                .expect("edit the same single-message draft event");
            {
                let state = channel.streaming_state.read().await;
                let active = streaming::single_contains(&state, &key);
                assert!(active, "the edited draft remains one active event");
            }

            channel
                .finalize_draft(
                    &room_id,
                    &draft,
                    &format!("zeroclaw single-message smoke {stamp} final"),
                    false,
                )
                .await
                .expect("finalize after editing the single-message draft");
            let state = channel.streaming_state.read().await;
            assert!(
                !streaming::single_contains(&state, &key),
                "finalization removes the local single-message draft state"
            );
        }

        #[tokio::test]
        #[ignore = "requires Matrix smoke credentials and a disposable idle test room"]
        async fn idle_sync_does_not_error_at_30s_cadence() {
            let homeserver = env_first(
                "ZEROCLAW_MATRIX_SMOKE_HOMESERVER",
                "ZEROCLAW_MATRIX_HOMESERVER",
            );
            let room_id = env_first("ZEROCLAW_MATRIX_SMOKE_ROOM_ID", "ZEROCLAW_MATRIX_ROOM_ID");
            let access_token = env_first(
                "ZEROCLAW_MATRIX_SMOKE_ACCESS_TOKEN",
                "ZEROCLAW_MATRIX_ACCESS_TOKEN",
            );
            let device_id = env_first(
                "ZEROCLAW_MATRIX_SMOKE_DEVICE_ID",
                "ZEROCLAW_MATRIX_DEVICE_ID",
            );

            let idle_secs: u64 = env::var("ZEROCLAW_MATRIX_SMOKE_IDLE_SECS")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(35);
            assert!(
                idle_secs > 30,
                "idle soak must exceed 30s to exercise the pre-fix failure window; got {idle_secs}s"
            );
            let min_longpoll_ms: u64 = env::var("ZEROCLAW_MATRIX_SMOKE_MIN_LONGPOLL_MS")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(1_000);

            let config = MatrixConfig {
                enabled: true,
                homeserver,
                access_token: Some(access_token),
                device_id: Some(device_id),
                allowed_rooms: vec![room_id.clone()],
                stream_mode: MatrixStreamMode::Off,
                reply_in_thread: false,
                ack_reactions: Some(false),
                ..MatrixConfig::default()
            };
            let state_dir = TempDir::new().expect("temp state dir");
            let channel = MatrixChannel::new(
                config,
                "matrix",
                Arc::new(Vec::<String>::new),
                state_dir.path().to_path_buf(),
            )
            .expect("matrix channel");

            // Building the client exercises `CLIENT_REQUEST_TIMEOUT` on the
            // underlying `RequestConfig`. If that constant ever regresses below
            // `SYNC_LONGPOLL_TIMEOUT`, the very first long-poll below will
            // error out at the HTTP deadline.
            let client = channel.ensure_client().await.expect("matrix client");

            // Prime the sync token with a single bounded sync_once so the
            // subsequent loop measures true idle long-poll behavior rather
            // than the initial state-fetch round-trip.
            client
                .sync_once(SyncSettings::default().timeout(SYNC_LONGPOLL_TIMEOUT))
                .await
                .expect("initial Matrix sync");

            let soak = Duration::from_secs(idle_secs);
            let min_longpoll = Duration::from_millis(min_longpoll_ms);
            let deadline = Instant::now() + soak;
            let mut call_count: u32 = 0;
            let mut short_longpoll_count: u32 = 0;
            let mut max_call: Duration = Duration::from_millis(0);

            while Instant::now() < deadline {
                let started = Instant::now();
                let result = client
                    .sync_once(SyncSettings::default().timeout(SYNC_LONGPOLL_TIMEOUT))
                    .await;
                let elapsed = started.elapsed();

                // Primary reviewer assertion: idle `/sync` must not error out.
                // The pre-fix bug surfaced as a request-deadline error at ~30s
                // when the HTTP timeout fired before the long-poll returned.
                result.unwrap_or_else(|e| {
                    panic!(
                        "idle sync_once errored after {elapsed:?} (call #{call_count}); this is the 30s-cadence regression \
                         the PR aims to fix: {e}"
                    )
                });

                call_count += 1;
                if elapsed > max_call {
                    max_call = elapsed;
                }
                if elapsed < min_longpoll {
                    short_longpoll_count += 1;
                }
            }

            // Defense-in-depth against the other half of the pre-fix bug: a
            // missing `?timeout=` made the homeserver reply instantly, so the
            // SDK would busy-poll. With `SYNC_LONGPOLL_TIMEOUT` set, an idle
            // room should produce only a handful of round-trips per 30s.
            assert!(
                call_count > 0,
                "expected at least one sync_once call during the {idle_secs}s soak"
            );
            assert!(
                max_call >= min_longpoll,
                "every sync_once call returned in <{min_longpoll:?} (max observed: {max_call:?}); \
                 homeserver appears to be replying without honoring `?timeout=` — likely the pre-fix \
                 busy-poll regression. call_count={call_count}"
            );
            // Allow a couple of legitimate early returns (e.g. presence pings)
            // but flag anything that smells like a tight busy-poll loop.
            let busy_poll_budget = ((idle_secs / 5).max(2)) as u32;
            assert!(
                short_longpoll_count <= busy_poll_budget,
                "{short_longpoll_count} of {call_count} sync_once calls returned in <{min_longpoll:?} \
                 (budget for an idle room over {idle_secs}s is {busy_poll_budget}); this matches the \
                 pre-fix busy-poll pattern"
            );

            // Mirror the validation-evidence shape requested on the PR: emit a
            // concise note so a captured `cargo test -- --nocapture` run reads
            // like the reviewer's "short Matrix smoke result" ask.
            eprintln!(
                "matrix idle-sync smoke: soak={idle_secs}s, sync_once_calls={call_count}, \
                 max_call={max_call:?}, short_calls={short_longpoll_count}, no errors at 30s cadence"
            );
        }
    }

    mod session {
        use super::super::session::{SessionBlob, load, save};
        use tempfile::TempDir;

        #[test]
        fn round_trip() {
            let dir = TempDir::new().unwrap();
            let blob = SessionBlob {
                user_id: "@bot:example.org".to_string(),
                device_id: "DEV1".to_string(),
                access_token: "secret".to_string(),
                refresh_token: Some("refresh".to_string()),
            };
            save(dir.path(), &blob).unwrap();
            let loaded = load(dir.path()).unwrap().unwrap();
            assert_eq!(blob, loaded);
        }

        #[test]
        fn missing_returns_none() {
            let dir = TempDir::new().unwrap();
            assert!(load(dir.path()).unwrap().is_none());
        }

        #[test]
        fn corrupt_returns_none() {
            let dir = TempDir::new().unwrap();
            let p = dir.path().join("session.json");
            std::fs::write(p, "{not valid json").unwrap();
            assert!(load(dir.path()).unwrap().is_none());
        }

        #[cfg(unix)]
        #[test]
        fn save_creates_owner_only_perms() {
            // session.json holds the access token in plaintext. On Unix
            // it must be 0o600 regardless of umask so other local users
            // can't read it.
            use std::os::unix::fs::PermissionsExt;
            let dir = TempDir::new().unwrap();
            let blob = SessionBlob {
                user_id: "@bot:example.org".to_string(),
                device_id: "DEV1".to_string(),
                access_token: "secret".to_string(),
                refresh_token: None,
            };
            save(dir.path(), &blob).unwrap();
            let meta = std::fs::metadata(dir.path().join("session.json")).unwrap();
            let mode = meta.permissions().mode() & 0o777;
            assert_eq!(
                mode, 0o600,
                "expected 0o600, got {mode:o}; session.json must be owner-only"
            );
        }
    }

    mod auth_gating {
        //! Pure-logic tests for the auth-flow gating helpers — keeps
        //! corruption-recovery decisions verifiable without touching the SDK.

        use super::super::client::{
            can_password_relogin, resolve_access_token_identity, saved_session_is_foreign,
            store_has_orphan_data,
        };
        use tempfile::TempDir;
        use wiremock::{
            Mock, MockServer, ResponseTemplate,
            matchers::{header, method, path},
        };
        use zeroclaw_config::schema::MatrixConfig;

        const WHOAMI_PATH: &str = "/_matrix/client/v3/account/whoami";

        fn cfg(password: Option<&str>, user_id: Option<&str>) -> MatrixConfig {
            MatrixConfig {
                ack_reaction_in_progress: None,
                ack_reaction_done: None,
                ack_reaction_error: None,
                enabled: true,
                homeserver: "https://m.org".into(),
                access_token: None,
                user_id: user_id.map(String::from),
                device_id: None,
                allowed_rooms: vec![],
                interrupt_on_new_message: false,
                owner_user_id: None,
                stream_mode: Default::default(),
                stream_tool_arguments: vec![],
                draft_update_interval_ms: 1500,
                multi_message_delay_ms: 800,
                stream_draft_lines: 10,
                message_max_bytes: 48_000,
                stream_draft_delete: true,
                stream_reasoning: zeroclaw_config::schema::StreamReasoningMode::Status,
                mention_only: false,
                recovery_key: None,
                password: password.map(String::from),
                approval_timeout_secs: 300,
                approval_typed_instructions: true,
                reply_in_thread: true,
                session_scope: zeroclaw_config::schema::MatrixSessionScope::default(),
                ack_reactions: Some(true),
                excluded_tools: vec![],
                reply_min_interval_secs: 0,
                reply_queue_depth_max: 0,
            }
        }

        fn access_token_cfg(homeserver: String) -> MatrixConfig {
            MatrixConfig {
                homeserver,
                access_token: Some("secret-token".into()),
                ..cfg(None, None)
            }
        }

        fn resolved_homeserver(url: &str) -> reqwest::Url {
            reqwest::Url::parse(url).unwrap()
        }

        #[test]
        fn relogin_requires_both_password_and_user_id() {
            assert!(can_password_relogin(&cfg(Some("pw"), Some("@bot:m"))));
            assert!(!can_password_relogin(&cfg(None, Some("@bot:m"))));
            assert!(!can_password_relogin(&cfg(Some("pw"), None)));
            assert!(!can_password_relogin(&cfg(None, None)));
        }

        #[test]
        fn relogin_rejects_empty_strings() {
            assert!(!can_password_relogin(&cfg(Some(""), Some("@bot:m"))));
            assert!(!can_password_relogin(&cfg(Some("pw"), Some(""))));
        }

        fn blob_for(user_id: &str) -> super::super::session::SessionBlob {
            super::super::session::SessionBlob {
                user_id: user_id.to_string(),
                device_id: "DEV1".to_string(),
                access_token: "secret".to_string(),
                refresh_token: None,
            }
        }

        #[test]
        fn foreign_session_detected_when_user_ids_differ() {
            let cfg = cfg(Some("pw"), Some("@clamps-bot:matrix.org"));
            let foreign = blob_for("@bender-bending-rodriguez-zeroclaw:matrix.org");
            assert!(saved_session_is_foreign(&cfg, &foreign));
        }

        #[test]
        fn matching_session_not_foreign() {
            let cfg = cfg(Some("pw"), Some("@clamps-bot:matrix.org"));
            let own = blob_for("@clamps-bot:matrix.org");
            assert!(!saved_session_is_foreign(&cfg, &own));
        }

        #[test]
        fn unset_or_bare_user_id_never_flags() {
            // No configured user_id, or a bare localpart that cannot be
            // compared against the canonical MXID, must not false-positive.
            let any = blob_for("@whoever:matrix.org");
            assert!(!saved_session_is_foreign(&cfg(Some("pw"), None), &any));
            assert!(!saved_session_is_foreign(&cfg(Some("pw"), Some("")), &any));
            assert!(!saved_session_is_foreign(
                &cfg(Some("pw"), Some("clamps-bot")),
                &any
            ));
        }

        #[test]
        fn orphan_detection_no_state_dir() {
            let dir = TempDir::new().unwrap();
            // store/ does not exist
            assert!(!store_has_orphan_data(dir.path()));
        }

        #[test]
        fn orphan_detection_empty_store() {
            let dir = TempDir::new().unwrap();
            std::fs::create_dir_all(dir.path().join("store")).unwrap();
            assert!(!store_has_orphan_data(dir.path()));
        }

        #[test]
        fn orphan_detection_populated_store() {
            let dir = TempDir::new().unwrap();
            let store = dir.path().join("store");
            std::fs::create_dir_all(&store).unwrap();
            std::fs::write(store.join("matrix-sdk-crypto.sqlite3"), b"x").unwrap();
            assert!(store_has_orphan_data(dir.path()));
        }

        #[tokio::test]
        async fn access_token_identity_fetches_missing_user_and_device_from_whoami() {
            let server = MockServer::start().await;
            Mock::given(method("GET"))
                .and(path(WHOAMI_PATH))
                .and(header("authorization", "Bearer secret-token"))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "user_id": "@bot:example.org",
                    "device_id": "DEVICE42"
                })))
                .mount(&server)
                .await;

            let identity = resolve_access_token_identity(
                &access_token_cfg(server.uri()),
                &resolved_homeserver(&server.uri()),
            )
            .await
            .unwrap();

            assert_eq!(identity.user_id, "@bot:example.org");
            assert_eq!(identity.device_id.as_deref(), Some("DEVICE42"));
        }

        #[tokio::test]
        async fn access_token_whoami_uses_discovered_delegated_homeserver() {
            let root = MockServer::start().await;
            let delegated = MockServer::start().await;

            Mock::given(method("GET"))
                .and(path("/.well-known/matrix/client"))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "m.homeserver": { "base_url": delegated.uri() }
                })))
                .expect(1)
                .mount(&root)
                .await;
            Mock::given(method("GET"))
                .and(path("/_matrix/client/versions"))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "versions": ["v1.1"],
                    "unstable_features": {}
                })))
                .mount(&delegated)
                .await;
            Mock::given(method("GET"))
                .and(path(WHOAMI_PATH))
                .and(header("authorization", "Bearer secret-token"))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "user_id": "@bot:example.org",
                    "device_id": "DEVICE42"
                })))
                .expect(1)
                .mount(&delegated)
                .await;

            let server_name =
                matrix_sdk::ruma::ServerName::parse(root.address().to_string()).unwrap();
            let client = matrix_sdk::Client::builder()
                .insecure_server_name_no_tls(&server_name)
                .build()
                .await
                .unwrap();
            assert_eq!(
                client.homeserver().as_str().trim_end_matches('/'),
                delegated.uri()
            );

            let identity = resolve_access_token_identity(
                &access_token_cfg(server_name.to_string()),
                &client.homeserver(),
            )
            .await
            .unwrap();

            assert_eq!(identity.user_id, "@bot:example.org");
            assert_eq!(identity.device_id.as_deref(), Some("DEVICE42"));
            assert!(
                root.received_requests()
                    .await
                    .unwrap()
                    .iter()
                    .all(|request| request.url.path() != WHOAMI_PATH)
            );
        }

        #[tokio::test]
        async fn access_token_whoami_preserves_direct_homeserver_url_and_base_path() {
            let server = MockServer::start().await;
            Mock::given(method("GET"))
                .and(path("/matrix/_matrix/client/versions"))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "versions": ["v1.1"],
                    "unstable_features": {}
                })))
                .expect(1)
                .mount(&server)
                .await;
            Mock::given(method("GET"))
                .and(path(format!("/matrix{WHOAMI_PATH}")))
                .and(header("authorization", "Bearer secret-token"))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "user_id": "@bot:example.org",
                    "device_id": "DEVICE42"
                })))
                .expect(1)
                .mount(&server)
                .await;

            let homeserver = format!("{}/matrix", server.uri());
            let client = matrix_sdk::Client::builder()
                .server_name_or_homeserver_url(&homeserver)
                .build()
                .await
                .unwrap();
            let identity =
                resolve_access_token_identity(&access_token_cfg(homeserver), &client.homeserver())
                    .await
                    .unwrap();

            assert_eq!(identity.user_id, "@bot:example.org");
            assert_eq!(identity.device_id.as_deref(), Some("DEVICE42"));
        }

        #[tokio::test]
        async fn access_token_identity_rejects_whoami_without_device_when_not_configured() {
            let server = MockServer::start().await;
            Mock::given(method("GET"))
                .and(path(WHOAMI_PATH))
                .and(header("authorization", "Bearer secret-token"))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "user_id": "@bot:example.org"
                })))
                .mount(&server)
                .await;

            let err = resolve_access_token_identity(
                &access_token_cfg(server.uri()),
                &resolved_homeserver(&server.uri()),
            )
            .await
            .unwrap_err();

            assert!(
                err.to_string()
                    .contains("whoami response did not include device_id"),
                "{err}"
            );
        }

        #[tokio::test]
        async fn access_token_identity_uses_complete_config_without_whoami() {
            let mut config = access_token_cfg("http://127.0.0.1:9".into());
            config.user_id = Some(" @bot:example.org ".into());
            config.device_id = Some(" DEVICE42 ".into());

            let identity =
                resolve_access_token_identity(&config, &resolved_homeserver("http://127.0.0.1:9"))
                    .await
                    .unwrap();

            assert_eq!(identity.user_id, "@bot:example.org");
            assert_eq!(identity.device_id.as_deref(), Some("DEVICE42"));
        }

        #[tokio::test]
        async fn access_token_identity_rejects_configured_user_mismatch() {
            let server = MockServer::start().await;
            Mock::given(method("GET"))
                .and(path(WHOAMI_PATH))
                .and(header("authorization", "Bearer secret-token"))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "user_id": "@actual:example.org",
                    "device_id": "DEVICE42"
                })))
                .mount(&server)
                .await;
            let mut config = access_token_cfg(server.uri());
            config.user_id = Some("@configured:example.org".into());

            let err = resolve_access_token_identity(&config, &resolved_homeserver(&server.uri()))
                .await
                .unwrap_err();

            assert!(
                err.to_string()
                    .contains("does not match Matrix whoami user_id"),
                "{err}"
            );
        }

        #[tokio::test]
        async fn access_token_identity_reports_matrix_error_envelope_without_raw_body() {
            let server = MockServer::start().await;
            Mock::given(method("GET"))
                .and(path(WHOAMI_PATH))
                .and(header("authorization", "Bearer secret-token"))
                .respond_with(ResponseTemplate::new(403).set_body_json(serde_json::json!({
                    "errcode": "M_FORBIDDEN",
                    "error": "token rejected",
                    "access_token": "secret-token"
                })))
                .mount(&server)
                .await;

            let err = resolve_access_token_identity(
                &access_token_cfg(server.uri()),
                &resolved_homeserver(&server.uri()),
            )
            .await
            .unwrap_err();
            let message = err.to_string();

            assert!(message.contains("M_FORBIDDEN: token rejected"), "{message}");
            assert!(!message.contains("access_token"), "{message}");
            assert!(!message.contains("secret-token"), "{message}");
        }

        #[tokio::test]
        async fn access_token_identity_rejects_configured_device_mismatch() {
            let server = MockServer::start().await;
            Mock::given(method("GET"))
                .and(path(WHOAMI_PATH))
                .and(header("authorization", "Bearer secret-token"))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "user_id": "@bot:example.org",
                    "device_id": "ACTUAL_DEVICE"
                })))
                .mount(&server)
                .await;
            let mut config = access_token_cfg(server.uri());
            config.device_id = Some("CONFIGURED_DEVICE".into());

            let err = resolve_access_token_identity(&config, &resolved_homeserver(&server.uri()))
                .await
                .unwrap_err();

            assert!(
                err.to_string()
                    .contains("does not match Matrix whoami device_id"),
                "{err}"
            );
        }
    }

    mod voice {
        use super::super::inbound::is_voice_message;
        use matrix_sdk::event_handler::RawEvent;
        use matrix_sdk::ruma::serde::Raw;

        fn raw(json: serde_json::Value) -> RawEvent {
            let raw: Raw<serde_json::Value> = Raw::new(&json).expect("raw");
            RawEvent(raw.into_json())
        }

        #[test]
        fn audio_with_voice_flag_detected() {
            let r = raw(serde_json::json!({
                "content": {
                    "msgtype": "m.audio",
                    "body": "voice.ogg",
                    "org.matrix.msc3245.voice": {},
                }
            }));
            assert!(is_voice_message(&r));
        }

        #[test]
        fn plain_audio_not_voice() {
            let r = raw(serde_json::json!({
                "content": {
                    "msgtype": "m.audio",
                    "body": "song.mp3",
                }
            }));
            assert!(!is_voice_message(&r));
        }
    }

    mod thread_extraction {
        use super::super::inbound::{
            extract_mentions_user_ids, extract_thread_id, interruption_scope_from_anchor,
            replacement_target_thread, resolve_outbound_anchor,
        };

        fn target(sender: &str, content: serde_json::Value, unsigned: serde_json::Value) -> String {
            serde_json::json!({
                "type": "m.room.message",
                "event_id": "$orig:server",
                "sender": sender,
                "content": content,
                "unsigned": unsigned,
            })
            .to_string()
        }

        #[test]
        fn replacement_target_returns_thread_root_for_valid_targets() {
            let in_thread = target(
                "@alice:server",
                serde_json::json!({
                    "msgtype": "m.text", "body": "typo",
                    "m.relates_to": { "rel_type": "m.thread", "event_id": "$root:server" }
                }),
                serde_json::json!({}),
            );
            assert_eq!(
                replacement_target_thread(&in_thread, "@alice:server")
                    .unwrap()
                    .map(|id| id.to_string())
                    .as_deref(),
                Some("$root:server")
            );
            let top_level = target(
                "@alice:server",
                serde_json::json!({ "msgtype": "m.text", "body": "typo" }),
                serde_json::json!({}),
            );
            assert_eq!(
                replacement_target_thread(&top_level, "@alice:server"),
                Ok(None)
            );
        }

        #[test]
        fn replacement_target_rejects_invalid_targets() {
            let plain = serde_json::json!({ "msgtype": "m.text", "body": "typo" });
            assert!(
                replacement_target_thread(
                    &target("@mallory:server", plain.clone(), serde_json::json!({})),
                    "@alice:server"
                )
                .is_err(),
                "another sender's message"
            );
            assert!(
                replacement_target_thread(
                    &target(
                        "@alice:server",
                        plain.clone(),
                        serde_json::json!({ "redacted_because": {} })
                    ),
                    "@alice:server"
                )
                .is_err(),
                "a redacted message"
            );
            let mut state_event: serde_json::Value = serde_json::from_str(&target(
                "@alice:server",
                plain.clone(),
                serde_json::json!({}),
            ))
            .unwrap();
            state_event["state_key"] = serde_json::json!("");
            assert!(
                replacement_target_thread(&state_event.to_string(), "@alice:server").is_err(),
                "a state event"
            );
            let malformed_edit = serde_json::json!({
                "msgtype": "m.text", "body": "* typo",
                "m.relates_to": { "rel_type": "m.replace", "event_id": "not-an-event-id" }
            });
            assert!(
                replacement_target_thread(
                    &target("@alice:server", malformed_edit, serde_json::json!({})),
                    "@alice:server"
                )
                .is_err(),
                "an edit with a malformed target id is still an edit"
            );
            let edit = serde_json::json!({
                "msgtype": "m.text", "body": "* typo",
                "m.new_content": { "msgtype": "m.text", "body": "typo" },
                "m.relates_to": { "rel_type": "m.replace", "event_id": "$first:server" }
            });
            assert!(
                replacement_target_thread(
                    &target("@alice:server", edit, serde_json::json!({})),
                    "@alice:server"
                )
                .is_err(),
                "an edit of an edit"
            );
            let reaction = serde_json::json!({
                "type": "m.reaction",
                "event_id": "$orig:server",
                "sender": "@alice:server",
                "content": {}
            })
            .to_string();
            assert!(replacement_target_thread(&reaction, "@alice:server").is_err());
        }

        use matrix_sdk::event_handler::RawEvent;
        use matrix_sdk::ruma::serde::Raw;

        fn raw(json: serde_json::Value) -> RawEvent {
            let raw: Raw<serde_json::Value> = Raw::new(&json).expect("raw");
            RawEvent(raw.into_json())
        }

        #[test]
        fn thread_relation_pulls_root_id() {
            let r = raw(serde_json::json!({
                "content": {
                    "msgtype": "m.text",
                    "body": "reply",
                    "m.relates_to": {
                        "rel_type": "m.thread",
                        "event_id": "$root:server",
                    }
                }
            }));
            let id = extract_thread_id(&r).expect("some");
            assert_eq!(id.as_str(), "$root:server");
        }

        #[test]
        fn no_relation_returns_none() {
            let r = raw(serde_json::json!({
                "content": { "msgtype": "m.text", "body": "hi" }
            }));
            assert!(extract_thread_id(&r).is_none());
        }

        #[test]
        fn non_thread_relation_returns_none() {
            let r = raw(serde_json::json!({
                "content": {
                    "msgtype": "m.text",
                    "body": "hi",
                    "m.relates_to": { "rel_type": "m.replace", "event_id": "$x:s" }
                }
            }));
            assert!(extract_thread_id(&r).is_none());
        }

        #[test]
        fn root_inbound_starts_new_thread_when_reply_in_thread_enabled() {
            let event_id = "$root:server".parse().expect("event id");
            assert_eq!(
                resolve_outbound_anchor(None, &event_id, true).as_deref(),
                Some("$root:server")
            );
        }

        #[test]
        fn root_inbound_stays_root_when_reply_in_thread_disabled() {
            let event_id = "$root:server".parse().expect("event id");
            assert_eq!(resolve_outbound_anchor(None, &event_id, false), None);
        }

        #[test]
        fn threaded_inbound_keeps_existing_thread_root() {
            let event_id = "$reply:server".parse().expect("event id");
            let thread_root = "$root:server".parse().expect("thread id");
            assert_eq!(
                resolve_outbound_anchor(Some(&thread_root), &event_id, true).as_deref(),
                Some("$root:server")
            );
            assert_eq!(
                resolve_outbound_anchor(Some(&thread_root), &event_id, false).as_deref(),
                Some("$root:server")
            );
        }

        // ── interruption_scope_from_anchor ──────────────────────────

        #[test]
        fn self_anchored_root_strips_interruption_scope() {
            // when reply_in_thread anchors on the inbound event
            // itself the anchor is a delivery detail, not a conversation
            // boundary — interruption_scope_id should be None so
            // cancellation keys match sender+room.
            let event_id = "$ev:server".parse().expect("event id");
            let outbound = resolve_outbound_anchor(None, &event_id, true);
            // thread_ts stays set to the event_id
            assert_eq!(outbound.as_deref(), Some("$ev:server"));
            // interruption_scope_id is stripped
            assert_eq!(
                interruption_scope_from_anchor(outbound.as_deref(), &event_id),
                None
            );
        }

        #[test]
        fn real_thread_reply_preserves_interruption_scope() {
            // A reply inside an existing thread: outbound anchor is the
            // thread root, not the inbound event itself.
            // interruption_scope_id must stay set to the thread root.
            let event_id = "$reply:server".parse().expect("event id");
            let thread_root = "$root:server".parse().expect("thread root");
            let outbound = resolve_outbound_anchor(Some(&thread_root), &event_id, true);
            assert_eq!(outbound.as_deref(), Some("$root:server"));
            assert_eq!(
                interruption_scope_from_anchor(outbound.as_deref(), &event_id).as_deref(),
                Some("$root:server")
            );
        }

        #[test]
        fn no_anchor_yields_no_interruption_scope() {
            // reply_in_thread disabled on a root event: no anchor at all.
            let event_id = "$ev:server".parse().expect("event id");
            let outbound = resolve_outbound_anchor(None, &event_id, false);
            assert_eq!(outbound, None);
            assert_eq!(
                interruption_scope_from_anchor(outbound.as_deref(), &event_id),
                None
            );
        }

        #[test]
        fn mentions_user_ids_extracted() {
            let r = raw(serde_json::json!({
                "content": {
                    "msgtype": "m.text",
                    "body": "hi",
                    "m.mentions": { "user_ids": ["@a:b", "@c:d"] }
                }
            }));
            let ids = extract_mentions_user_ids(&r).expect("some");
            assert_eq!(ids, vec!["@a:b", "@c:d"]);
        }

        #[test]
        fn no_mentions_field_returns_none() {
            let r = raw(serde_json::json!({
                "content": { "msgtype": "m.text", "body": "hi" }
            }));
            assert!(extract_mentions_user_ids(&r).is_none());
        }
    }

    mod multi_streaming {
        //! `next_paragraph_break` is the heart of MultiMessage streaming —
        //! getting the code-fence detection wrong means agent code blocks
        //! get split mid-block. These cover the corner cases.

        use super::super::streaming::next_paragraph_break;

        #[test]
        fn no_break_returns_none() {
            assert_eq!(next_paragraph_break("hello world"), None);
        }

        #[test]
        fn single_break_at_offset() {
            assert_eq!(next_paragraph_break("first\n\nsecond"), Some(5));
        }

        #[test]
        fn first_break_when_multiple_present() {
            // Caller is expected to consume +2 past the break, so reporting
            // the *first* break is the correct contract — the loop emits one
            // paragraph per iteration.
            assert_eq!(next_paragraph_break("a\n\nb\n\nc"), Some(1));
        }

        #[test]
        fn break_inside_code_fence_ignored() {
            // The `\n\n` after "let x = 1;" is inside ```rust ... ``` and
            // must not be treated as a paragraph boundary.
            let text = "before\n\n```rust\nlet x = 1;\n\nlet y = 2;\n```\n\nafter";
            let break_at = next_paragraph_break(text).expect("first break");
            // First real break is the one between "before" and the fence.
            assert_eq!(&text[..break_at], "before");
        }

        #[test]
        fn break_after_closed_fence_detected() {
            // Once the fence closes, subsequent `\n\n` should be detected.
            let text = "```\ncode\n```\n\nafter";
            assert_eq!(next_paragraph_break(text), Some(12));
        }

        #[test]
        fn fence_must_be_at_line_start() {
            // ``` mid-line is not a fence open — paragraph break still applies.
            let text = "inline ``` not a fence\n\nafter";
            assert!(next_paragraph_break(text).is_some());
        }

        #[test]
        fn unicode_safe() {
            // Byte offset must be on a char boundary so the caller's
            // `text[..break_at]` slice doesn't panic.
            let text = "héllo\n\nwörld";
            let break_at = next_paragraph_break(text).expect("break");
            assert!(text.is_char_boundary(break_at));
            assert_eq!(&text[..break_at], "héllo");
        }
    }

    mod in_reply_to {
        //! Coverage for the mention-only "@bot can you see this image?"
        //! flow: the inbound text event has no media of its own but its
        //! `m.relates_to.m.in_reply_to.event_id` points at an earlier
        //! media-only event the bot ignored.

        use super::super::inbound::{extract_in_reply_to, parent_media_info};
        use matrix_sdk::event_handler::RawEvent;
        use matrix_sdk::ruma::events::AnySyncTimelineEvent;
        use matrix_sdk::ruma::serde::Raw;

        fn raw(json: serde_json::Value) -> RawEvent {
            let r: Raw<serde_json::Value> = Raw::new(&json).expect("raw");
            RawEvent(r.into_json())
        }

        fn parent_raw(json: serde_json::Value) -> Raw<AnySyncTimelineEvent> {
            Raw::new(&json).expect("parent raw").cast_unchecked()
        }

        #[test]
        fn in_reply_to_extracted_from_plain_reply() {
            let r = raw(serde_json::json!({
                "content": {
                    "msgtype": "m.text",
                    "body": "@bot can you see this?",
                    "m.relates_to": {
                        "m.in_reply_to": { "event_id": "$parent:server" }
                    }
                }
            }));
            let id = extract_in_reply_to(&r).expect("some");
            assert_eq!(id.as_str(), "$parent:server");
        }

        #[test]
        fn reply_fallback_strip_follows_spec() {
            use super::super::context::strip_reply_fallback;
            assert_eq!(
                strip_reply_fallback("> <@a:s> quoted\n> more\n\nreply"),
                "reply"
            );
            // Only the leading quote block is the fallback.
            assert_eq!(
                strip_reply_fallback("> <@a:s> quoted\n\nreply\n> not fallback"),
                "reply\n> not fallback"
            );
            assert_eq!(strip_reply_fallback("no fallback"), "no fallback");
            assert_eq!(strip_reply_fallback(">no space"), ">no space");
        }

        #[test]
        fn reply_fallback_strip_preserves_quotes_and_incomplete_fallbacks() {
            use super::super::context::strip_reply_fallback;

            for body in [
                "> quoted text\n\nExplain the quote.",
                "> quote-only message",
                "> <not-a-matrix-user> quoted text\n\nReply",
                "> <@test_user:localhost> quoted text\nReply without a separator",
                "> <@test_user:localhost> quote-only message",
                "> <@test_user:localhost> quoted text\n\n",
                "> <@test_user:localhost> quoted text\n\n \t\n",
            ] {
                assert_eq!(strip_reply_fallback(body), body, "body: {body:?}");
            }
        }

        #[test]
        fn reply_fallback_strip_keeps_reply_quotes_and_legacy_emotes() {
            use super::super::context::strip_reply_fallback;

            assert_eq!(
                strip_reply_fallback("> <@test_user:localhost> parent\n\n> reply quote"),
                "> reply quote"
            );
            assert_eq!(
                strip_reply_fallback("> * <@test_user:localhost> waves\n\nReply"),
                "Reply"
            );
            assert_eq!(
                strip_reply_fallback("> <@test_user:localhost> parent\r\n> more\r\n\r\nReply"),
                "Reply"
            );
        }

        #[test]
        fn in_reply_to_extracted_from_threaded_reply() {
            // Modern threaded replies nest m.in_reply_to *inside* the
            // m.thread relation — extract_in_reply_to should handle both.
            let r = raw(serde_json::json!({
                "content": {
                    "msgtype": "m.text",
                    "body": "...",
                    "m.relates_to": {
                        "rel_type": "m.thread",
                        "event_id": "$root:server",
                        "m.in_reply_to": { "event_id": "$parent:server" }
                    }
                }
            }));
            let id = extract_in_reply_to(&r).expect("some");
            assert_eq!(id.as_str(), "$parent:server");
        }

        #[test]
        fn no_relation_returns_none() {
            let r = raw(serde_json::json!({
                "content": { "msgtype": "m.text", "body": "hi" }
            }));
            assert!(extract_in_reply_to(&r).is_none());
        }

        #[test]
        fn parent_image_plain_url() {
            let p = parent_raw(serde_json::json!({
                "content": {
                    "msgtype": "m.image",
                    "body": "cat.jpg",
                    "url": "mxc://example.org/abc",
                    "info": { "mimetype": "image/jpeg" }
                }
            }));
            let info = parent_media_info(p).expect("media info");
            assert!(matches!(
                info.kind,
                super::super::inbound::MediaCategory::Image
            ));
            assert_eq!(info.file_name, "cat.jpg");
            assert_eq!(info.mime.as_deref(), Some("image/jpeg"));
        }

        #[test]
        fn parent_voice_distinguished_from_audio() {
            let p = parent_raw(serde_json::json!({
                "content": {
                    "msgtype": "m.audio",
                    "body": "voice.ogg",
                    "url": "mxc://example.org/v",
                    "org.matrix.msc3245.voice": {}
                }
            }));
            let info = parent_media_info(p).expect("media info");
            assert!(matches!(
                info.kind,
                super::super::inbound::MediaCategory::Voice
            ));
        }

        #[test]
        fn parent_audio_without_voice_flag_is_audio() {
            let p = parent_raw(serde_json::json!({
                "content": {
                    "msgtype": "m.audio",
                    "body": "song.mp3",
                    "url": "mxc://example.org/m"
                }
            }));
            let info = parent_media_info(p).expect("media info");
            assert!(matches!(
                info.kind,
                super::super::inbound::MediaCategory::Audio
            ));
        }

        #[test]
        fn parent_audio_real_filename_survives_even_with_unrecognized_extension() {
            let p = parent_raw(serde_json::json!({
                "content": {
                    "msgtype": "m.audio",
                    "body": "Meeting recap.",
                    "filename": "recording.bin",
                    "url": "mxc://example.org/m",
                    "info": { "mimetype": "audio/ogg" }
                }
            }));
            let info = parent_media_info(p).expect("media info");
            assert_eq!(info.file_name, "recording.bin");
        }

        #[test]
        fn parent_voice_filename_preferred_over_caption_body() {
            let p = parent_raw(serde_json::json!({
                "content": {
                    "msgtype": "m.audio",
                    "body": "Voice message",
                    "filename": "voice.ogg",
                    "url": "mxc://example.org/v",
                    "org.matrix.msc3245.voice": {},
                    "info": { "mimetype": "audio/ogg" }
                }
            }));
            let info = parent_media_info(p).expect("media info");
            assert_eq!(info.file_name, "voice.ogg");
        }

        #[test]
        fn parent_encrypted_file_decoded() {
            // The `file` key (instead of `url`) signals encrypted media —
            // parent_media_info must decode it as MediaSource::Encrypted.
            let p = parent_raw(serde_json::json!({
                "content": {
                    "msgtype": "m.image",
                    "body": "secret.jpg",
                    "info": { "mimetype": "image/jpeg" },
                    "file": {
                        "url": "mxc://example.org/enc",
                        "v": "v2",
                        "key": {
                            "kty": "oct",
                            "alg": "A256CTR",
                            "ext": true,
                            "k": "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8",
                            "key_ops": ["encrypt", "decrypt"]
                        },
                        "iv": "AAAAAAAAAAAAAAAAAAAAAA",
                        "hashes": { "sha256": "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8" }
                    }
                }
            }));
            let info = parent_media_info(p).expect("media info");
            assert!(matches!(
                info.kind,
                super::super::inbound::MediaCategory::Image
            ));
            assert!(matches!(
                info.source,
                matrix_sdk::ruma::events::room::MediaSource::Encrypted(_)
            ));
        }

        #[test]
        fn parent_text_event_returns_none() {
            let p = parent_raw(serde_json::json!({
                "content": { "msgtype": "m.text", "body": "hi" }
            }));
            assert!(parent_media_info(p).is_none());
        }
    }

    mod cron_recipient {
        //! Cron operators sometimes write `delivery.to` as `<sender>||<room>`.
        //! `client::normalize_recipient` extracts the last `!`/`#`-prefixed
        //! segment and signals whether it changed anything.

        use super::super::client::normalize_recipient;

        #[test]
        fn plain_room_id_unchanged() {
            let (out, normalized) = normalize_recipient("!abc:server");
            assert_eq!(out, "!abc:server");
            assert!(!normalized);
        }

        #[test]
        fn plain_alias_unchanged() {
            let (out, normalized) = normalize_recipient("#room:server");
            assert_eq!(out, "#room:server");
            assert!(!normalized);
        }

        #[test]
        fn sender_pipe_room_extracts_room() {
            let (out, normalized) = normalize_recipient("@bot:server||!abc:server");
            assert_eq!(out, "!abc:server");
            assert!(normalized);
        }

        #[test]
        fn whitespace_around_pipes_trimmed() {
            let (out, _) = normalize_recipient("@bot:server || !abc:server ");
            assert_eq!(out, "!abc:server");
        }

        #[test]
        fn no_room_segment_falls_through_to_input() {
            // If nothing in the split looks like a room, return the original
            // so resolve_room's downstream parser produces a clear error.
            let (out, normalized) = normalize_recipient("alice||bob");
            assert_eq!(out, "alice||bob");
            assert!(normalized);
        }

        #[test]
        fn last_room_segment_wins() {
            let (out, _) = normalize_recipient("!old:s||!new:s");
            assert_eq!(out, "!new:s");
        }
    }

    mod outbound_sandbox {
        //! Trust-boundary tests for `outbound::validate_marker_target`. The
        //! marker target string comes from agent text and is therefore
        //! untrusted; the sandbox must keep local reads inside `workspace_dir`
        //! and refuse non-http(s) schemes outright.

        use super::super::outbound::{MarkerTarget, ValidateError, validate_marker_target};
        use tempfile::TempDir;

        #[test]
        fn accepts_workspace_path() {
            let workspace = TempDir::new().unwrap();
            let inside = workspace.path().join("photo.jpg");
            std::fs::write(&inside, b"x").unwrap();
            let result = validate_marker_target(inside.to_str().unwrap(), Some(workspace.path()));
            match result.expect("validate") {
                MarkerTarget::Local(p) => {
                    assert!(p.starts_with(std::fs::canonicalize(workspace.path()).unwrap()));
                }
                _ => panic!("expected Local"),
            }
        }

        #[test]
        fn accepts_relative_workspace_path() {
            let workspace = TempDir::new().unwrap();
            let inside = workspace.path().join("photo.jpg");
            std::fs::write(&inside, b"x").unwrap();
            // Relative-to-workspace target — no `./` prefix; mimics the form
            // an agent emits when it knows the workspace as cwd.
            let result = validate_marker_target("photo.jpg", Some(workspace.path()));
            match result.expect("validate") {
                MarkerTarget::Local(_) => {}
                _ => panic!("expected Local"),
            }
        }

        #[test]
        fn rejects_absolute_outside_workspace() {
            let workspace = TempDir::new().unwrap();
            let outside = tempfile::NamedTempFile::new().unwrap();
            let result =
                validate_marker_target(outside.path().to_str().unwrap(), Some(workspace.path()));
            assert!(result.is_err(), "expected Err for outside target");
            let msg = result.unwrap_err().to_string();
            assert!(
                msg.contains("outside workspace_dir"),
                "expected 'outside workspace_dir' in error, got: {msg}"
            );
        }

        #[test]
        fn rejects_dotdot_traversal_to_missing_file() {
            let root = TempDir::new().unwrap();
            let workspace = root.path().join("workspace");
            std::fs::create_dir(&workspace).unwrap();
            assert!(matches!(
                validate_marker_target("../missing.jpg", Some(&workspace)),
                Err(ValidateError::Refused(_))
            ));
        }

        #[test]
        fn reports_missing_workspace_file() {
            let workspace = TempDir::new().unwrap();
            assert!(matches!(
                validate_marker_target("missing.jpg", Some(workspace.path())),
                Err(ValidateError::NotFound(_))
            ));
        }

        #[cfg(unix)]
        #[test]
        fn accepts_both_spellings_of_a_symlinked_workspace() {
            let root = TempDir::new().unwrap();
            let workspace = root.path().join("workspace");
            let alias = root.path().join("workspace-alias");
            std::fs::create_dir(&workspace).unwrap();
            std::os::unix::fs::symlink(&workspace, &alias).unwrap();
            let file = workspace.join("photo.jpg");
            std::fs::write(&file, b"x").unwrap();
            let canonical = file.canonicalize().unwrap();

            for target in [alias.join("photo.jpg"), canonical.clone()] {
                let result = validate_marker_target(target.to_str().unwrap(), Some(&alias));
                assert!(matches!(result, Ok(MarkerTarget::Local(p)) if p == canonical));
            }
        }

        #[test]
        fn rejects_file_scheme() {
            let workspace = TempDir::new().unwrap();
            let result = validate_marker_target("file:///etc/hostname", Some(workspace.path()));
            let msg = result.unwrap_err().to_string();
            assert!(
                msg.contains("disallowed scheme"),
                "expected scheme rejection, got: {msg}"
            );
        }

        #[test]
        fn rejects_data_scheme() {
            let workspace = TempDir::new().unwrap();
            let result =
                validate_marker_target("data:text/plain;base64,aGk=", Some(workspace.path()));
            let msg = result.unwrap_err().to_string();
            assert!(
                msg.contains("disallowed scheme"),
                "expected scheme rejection, got: {msg}"
            );
        }

        #[test]
        fn rejects_unknown_scheme() {
            let workspace = TempDir::new().unwrap();
            let result = validate_marker_target("ftp://example.com/x", Some(workspace.path()));
            let msg = result.unwrap_err().to_string();
            assert!(
                msg.contains("disallowed scheme"),
                "expected scheme rejection, got: {msg}"
            );
        }

        #[test]
        fn accepts_http_url() {
            let workspace = TempDir::new().unwrap();
            let result =
                validate_marker_target("http://example.com/photo.jpg", Some(workspace.path()));
            match result.expect("validate") {
                MarkerTarget::Http(u) => assert_eq!(u.scheme(), "http"),
                _ => panic!("expected Http"),
            }
        }

        #[test]
        fn accepts_https_url() {
            let workspace = TempDir::new().unwrap();
            let result =
                validate_marker_target("https://example.com/photo.jpg", Some(workspace.path()));
            match result.expect("validate") {
                MarkerTarget::Http(u) => assert_eq!(u.scheme(), "https"),
                _ => panic!("expected Http"),
            }
        }

        #[test]
        fn local_path_without_workspace_is_refused() {
            // Operator forgot to wire `with_workspace_dir`. Local marker
            // cannot be safely resolved — refuse rather than fall back to
            // process cwd (which would be the daemon working dir, not the
            // workspace).
            let result = validate_marker_target("photo.jpg", None);
            let msg = result.unwrap_err().to_string();
            assert!(
                msg.contains("without a workspace_dir"),
                "expected workspace_dir-not-configured error, got: {msg}"
            );
        }

        #[test]
        fn http_url_works_without_workspace() {
            // HTTP URLs don't depend on a workspace — they should succeed
            // even when workspace_dir is None.
            let result = validate_marker_target("https://example.com/x.jpg", None);
            assert!(matches!(result, Ok(MarkerTarget::Http(_))));
        }

        fn assert_ssr_refused(target: &str) {
            let workspace = TempDir::new().unwrap();
            let result = validate_marker_target(target, Some(workspace.path()));
            let msg = result
                .expect_err(&format!("expected SSRF refusal for {target}"))
                .to_string();
            assert!(
                msg.contains("private or local host"),
                "expected SSRF refusal message for {target}, got: {msg}"
            );
        }

        #[test]
        fn ssrf_refuses_loopback_v4() {
            assert_ssr_refused("http://127.0.0.1/admin");
        }

        #[test]
        fn ssrf_refuses_trailing_dot_local_hosts() {
            for target in [
                "http://localhost./admin",
                "http://printer.local./admin",
                "http://192.168.1.1../admin",
            ] {
                assert_ssr_refused(target);
            }
        }

        #[test]
        fn ssrf_refuses_loopback_v6() {
            assert_ssr_refused("http://[::1]/admin");
        }

        #[test]
        fn ssrf_refuses_rfc1918_v4() {
            for h in ["10.0.0.5", "172.16.0.1", "192.168.1.1"] {
                assert_ssr_refused(&format!("http://{h}/internal"));
            }
        }

        #[test]
        fn ssrf_refuses_link_local_v4() {
            // AWS / GCP / Azure cloud-metadata endpoint.
            assert_ssr_refused("http://169.254.169.254/latest/meta-data/");
        }

        #[test]
        fn ssrf_refuses_cgnat_v4() {
            // RFC 6598 shared address space (100.64.0.0/10).
            assert_ssr_refused("http://100.64.0.1/api");
        }

        #[test]
        fn ssrf_refuses_ipv4_mapped_loopback() {
            // ::ffff:127.0.0.1 — IPv4-mapped loopback, often missed by
            // naive IP-literal checks.
            assert_ssr_refused("http://[::ffff:127.0.0.1]/admin");
        }

        #[test]
        fn ssrf_refuses_localhost_name() {
            assert_ssr_refused("http://localhost/admin");
            assert_ssr_refused("http://foo.localhost/admin");
        }

        #[test]
        fn ssrf_refuses_local_suffix_name() {
            assert_ssr_refused("http://printer.local/");
        }

        #[test]
        fn ssrf_refuses_ipv6_unique_local() {
            // fc00::/7 — RFC 4193 unique local addresses.
            assert_ssr_refused("http://[fd00::1]/");
        }

        #[test]
        fn ssrf_refuses_ipv6_link_local() {
            // fe80::/10 — link-local.
            assert_ssr_refused("http://[fe80::1]/");
        }

        #[test]
        fn ssrf_refuses_https_same_as_http() {
            // The guard is scheme-agnostic; the same private host is
            // refused over https:// too.
            assert_ssr_refused("https://10.0.0.5/secret");
            assert_ssr_refused("https://[::1]/secret");
        }

        #[test]
        fn ssrf_refuses_with_userinfo_attempt() {
            // An attacker who controls the host string might smuggle a
            // private host through userinfo syntax; the SSRF guard fires
            // on the host portion regardless.
            assert_ssr_refused("http://attacker@127.0.0.1/");
        }

        #[test]
        fn accepts_public_host() {
            // Sanity: a normal public-looking host must still pass through.
            for h in ["example.com", "cdn.example.com", "1.1.1.1", "8.8.8.8"] {
                let workspace = TempDir::new().unwrap();
                let result = validate_marker_target(
                    &format!("https://{h}/photo.jpg"),
                    Some(workspace.path()),
                );
                assert!(
                    matches!(result, Ok(MarkerTarget::Http(_))),
                    "public host {h} must be accepted, got: {result:?}"
                );
            }
        }
    }

    mod outbound_redirect_ssrf {

        use super::super::outbound::fetch_http;
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        fn private_redirect_body(location: &str) -> ResponseTemplate {
            ResponseTemplate::new(302).insert_header("Location", location)
        }

        #[tokio::test]
        async fn rejects_redirect_to_cloud_metadata_ip() {
            let server = MockServer::start().await;
            Mock::given(method("GET"))
                .and(path("/photo.jpg"))
                .respond_with(private_redirect_body(
                    "http://169.254.169.254/latest/meta-data/iam/security-credentials/",
                ))
                .expect(1)
                .mount(&server)
                .await;

            let url = reqwest::Url::parse(&format!("{}/photo.jpg", server.uri())).unwrap();
            let err: anyhow::Error = fetch_http(url)
                .await
                .expect_err("redirect to cloud-metadata IP must be rejected");
            let msg = format!("{err:#}");
            assert!(
                msg.contains("private or local host") || msg.contains("PermissionDenied"),
                "expected SSRF redirect refusal, got: {msg}"
            );
            server.verify().await;
        }

        #[tokio::test]
        async fn rejects_redirect_to_loopback() {
            let server = MockServer::start().await;
            Mock::given(method("GET"))
                .and(path("/photo.jpg"))
                .respond_with(private_redirect_body("http://127.0.0.1:9200/_cat/indices"))
                .expect(1)
                .mount(&server)
                .await;

            let url = reqwest::Url::parse(&format!("{}/photo.jpg", server.uri())).unwrap();
            let err: anyhow::Error = fetch_http(url)
                .await
                .expect_err("redirect to loopback must be rejected");
            let msg = format!("{err:#}");
            assert!(
                msg.contains("private or local host") || msg.contains("PermissionDenied"),
                "expected SSRF redirect refusal, got: {msg}"
            );
            server.verify().await;
        }

        #[tokio::test]
        async fn rejects_redirect_to_trailing_dot_localhost() {
            let server = MockServer::start().await;
            Mock::given(method("GET"))
                .and(path("/photo.jpg"))
                .respond_with(private_redirect_body("http://localhost./secret"))
                .expect(1)
                .mount(&server)
                .await;

            let url = reqwest::Url::parse(&format!("{}/photo.jpg", server.uri())).unwrap();
            let err: anyhow::Error = fetch_http(url)
                .await
                .expect_err("redirect to trailing-dot localhost must be rejected");
            let msg = format!("{err:#}");
            assert!(
                msg.contains("private or local host") || msg.contains("PermissionDenied"),
                "expected SSRF redirect refusal, got: {msg}"
            );
            server.verify().await;
        }

        #[tokio::test]
        async fn follows_public_redirect_target() {
            assert!(
                !zeroclaw_tools::helpers::domain_guard::is_private_or_local_host("example.com"),
                "public hostnames must not be classified as private by the per-hop guard"
            );
            assert!(
                !zeroclaw_tools::helpers::domain_guard::is_private_or_local_host("cdn.example.com"),
                "public subdomains must not be classified as private"
            );
        }
    }

    mod transcription_gate {

        use super::super::inbound::{MediaCategory, should_transcribe};
        use super::super::legacy_transcription_resolver;
        use zeroclaw_config::schema::TranscriptionConfig;

        fn enabled_cfg() -> TranscriptionConfig {
            // Construct via Default + struct update so we stay robust to
            // future field additions on TranscriptionConfig.
            TranscriptionConfig {
                enabled: true,
                ..TranscriptionConfig::default()
            }
        }

        fn disabled_cfg() -> TranscriptionConfig {
            TranscriptionConfig::default()
        }

        #[test]
        fn voice_transcribes() {
            assert!(should_transcribe(&MediaCategory::Voice));
        }

        #[test]
        fn audio_does_not_transcribe() {
            // Plain m.audio (no MSC3245 voice flag) is left as a regular
            // audio file — only voice notes get transcribed.
            assert!(!should_transcribe(&MediaCategory::Audio));
        }

        #[test]
        fn image_does_not_transcribe() {
            assert!(!should_transcribe(&MediaCategory::Image));
        }

        #[test]
        fn resolver_yields_nothing_when_disabled() {
            // The enabled gate moved from `should_transcribe` onto the
            // resolver, which reads it from live config on every message.
            let resolver = legacy_transcription_resolver(disabled_cfg());
            assert!(resolver().is_none());
        }

        #[test]
        fn resolver_yields_a_manager_when_enabled() {
            let resolver = legacy_transcription_resolver(TranscriptionConfig {
                local_whisper: Some(zeroclaw_config::schema::LocalWhisperConfig {
                    model: None,
                    url: "http://127.0.0.1:9999/v1/transcribe".to_string(),
                    bearer_token: None,
                    max_audio_bytes: 10 * 1024 * 1024,
                    timeout_secs: 30,
                }),
                ..enabled_cfg()
            });
            assert!(resolver().is_some_and(|manager| manager.is_ok()));
        }
    }

    mod outbound_inline_attachments {
        //! Which markers `outbound::send` takes from a message's text, by its
        //! `inline_attachments` flag.

        use super::super::markers::MarkerKind;
        use super::super::outbound::outbound_text_and_markers;
        use zeroclaw_api::channel::SendMessage;
        use zeroclaw_api::media::MediaAttachment;

        const CONTENT: &str = "hi [image:a.png] [file:https://x/y.pdf]";

        #[test]
        fn default_message_takes_markers_from_text() {
            let (text, markers) = outbound_text_and_markers(&SendMessage::new(CONTENT, "!r:s"));

            assert_eq!(text, "hi");
            assert_eq!(markers.len(), 2);
            assert_eq!(markers[0].kind, MarkerKind::Image);
            assert_eq!(markers[0].target, "a.png");
            assert_eq!(markers[1].kind, MarkerKind::File);
        }

        #[test]
        fn without_inline_attachments_text_is_sent_as_written() {
            let message = SendMessage::new(CONTENT, "!r:s")
                .with_attachments(vec![MediaAttachment {
                    file_name: "explicit.txt".to_string(),
                    data: b"bytes".to_vec(),
                    mime_type: Some("text/plain".to_string()),
                    marker: None,
                }])
                .with_inline_attachments(false);

            let (text, markers) = outbound_text_and_markers(&message);

            assert_eq!(text, CONTENT);
            assert!(markers.is_empty());
            assert_eq!(message.attachments.len(), 1);
        }
    }

    mod outbound_send_outcome {
        //! Decision logic for what `outbound::send` does after attachment
        //! uploads complete. Marker-only messages used to error even though
        //! the attachment had landed; this captures the new contract.

        use super::super::outbound::{SendOutcome, decide_send_outcome};

        #[test]
        fn non_empty_text_with_attachment_sends_text() {
            assert_eq!(decide_send_outcome(false, true), SendOutcome::SendText);
        }

        #[test]
        fn non_empty_text_without_attachment_sends_text() {
            assert_eq!(decide_send_outcome(false, false), SendOutcome::SendText);
        }

        #[test]
        fn empty_text_with_attachment_returns_attachment() {
            // The bug fix: marker-only sends must surface the attachment's
            // event_id, not an error.
            assert_eq!(
                decide_send_outcome(true, true),
                SendOutcome::ReturnAttachment
            );
        }

        #[test]
        fn empty_text_without_attachment_is_error() {
            // True empty-message case: nothing to deliver, surface the error.
            assert_eq!(decide_send_outcome(true, false), SendOutcome::EmptyError);
        }
    }

    mod outbound_attachment_info {
        use super::super::outbound::{AttachmentKind, attachment_config_for};
        use matrix_sdk::{attachment::AttachmentInfo, ruma::UInt};
        use zeroclaw_api::media::MediaAttachment;

        fn attachment(file_name: &str, mime_type: &str, len: usize) -> MediaAttachment {
            MediaAttachment {
                file_name: file_name.to_string(),
                data: vec![0; len],
                mime_type: Some(mime_type.to_string()),
                marker: None,
            }
        }

        fn info_size(info: AttachmentInfo) -> Option<UInt> {
            match info {
                AttachmentInfo::Image(info) => info.size,
                AttachmentInfo::Video(info) => info.size,
                AttachmentInfo::Audio(info) | AttachmentInfo::Voice(info) => info.size,
                AttachmentInfo::File(info) => info.size,
            }
        }

        #[test]
        fn structured_file_attachment_carries_matrix_size_info() {
            let att = attachment("report.pdf", "application/pdf", 4096);

            let mime = super::super::outbound::attachment_mime(&att);
            let config = attachment_config_for(&att, AttachmentKind::Auto, &mime, None);

            let info = config.info.expect("attachment info is populated");
            assert!(matches!(info, AttachmentInfo::File(_)));
            assert_eq!(info_size(info), UInt::try_from(4096usize).ok());
        }

        #[test]
        fn media_markers_use_type_specific_matrix_info_with_size() {
            let cases = [
                (
                    AttachmentKind::Image,
                    attachment("photo.png", "image/png", 17),
                    "image",
                ),
                (
                    AttachmentKind::Audio,
                    attachment("clip.ogg", "audio/ogg", 23),
                    "audio",
                ),
                (
                    AttachmentKind::Video,
                    attachment("movie.mp4", "video/mp4", 31),
                    "video",
                ),
            ];

            for (kind, att, expected_kind) in cases {
                let mime = super::super::outbound::attachment_mime(&att);
                let config = attachment_config_for(&att, kind, &mime, None);
                let info = config.info.expect("attachment info is populated");
                match (&info, expected_kind) {
                    (AttachmentInfo::Image(_), "image") => {}
                    (AttachmentInfo::Audio(_), "audio") => {}
                    (AttachmentInfo::Video(_), "video") => {}
                    _ => panic!("unexpected attachment info kind {info:?}"),
                }
                assert_eq!(info_size(info), UInt::try_from(att.data.len()).ok());
            }
        }

        #[test]
        fn attachment_info_kind_matches_final_mime_type() {
            let image_named_as_file = attachment("photo.png", "image/png", 47);
            let mime = super::super::outbound::attachment_mime(&image_named_as_file);
            let config =
                attachment_config_for(&image_named_as_file, AttachmentKind::File, &mime, None);
            let info = config.info.expect("attachment info is populated");
            assert!(
                matches!(info, AttachmentInfo::Image(_)),
                "info must match the MIME-selected Matrix event type"
            );
            assert_eq!(
                info_size(info),
                UInt::try_from(image_named_as_file.data.len()).ok()
            );

            let image_marker_with_file_mime = attachment("report.pdf", "application/pdf", 53);
            let mime = super::super::outbound::attachment_mime(&image_marker_with_file_mime);
            let config = attachment_config_for(
                &image_marker_with_file_mime,
                AttachmentKind::Image,
                &mime,
                None,
            );
            let info = config.info.expect("attachment info is populated");
            assert!(
                matches!(info, AttachmentInfo::File(_)),
                "file MIME should use file info so SDK preserves size"
            );
            assert_eq!(
                info_size(info),
                UInt::try_from(image_marker_with_file_mime.data.len()).ok()
            );
        }
    }

    /// Gate, throttle, and composition behavior for the owner notice a
    /// sender-allowlist drop can trigger. Delivery itself (DM creation,
    /// send) needs a logged-in client and is exercised by the live test on
    /// the NB stand; here the pure decision layer is pinned.
    mod owner_notice_gates {
        use std::collections::{HashMap, HashSet};
        use std::sync::Arc;
        use std::sync::atomic::AtomicBool;
        use std::time::{Duration, Instant};

        use matrix_sdk::ruma::{room_id, serde::Raw, user_id};
        use tokio::sync::{Mutex as TokioMutex, RwLock as TokioRwLock, mpsc};
        use zeroclaw_config::schema::MatrixConfig;

        use super::super::inbound::{
            HandlerCtx, compose_owner_notice, owner_notice_direct_mapping, owner_notice_preview,
            owner_notice_throttle_admits, prepare_owner_notice,
        };

        fn ctx_with_owner(owner: Option<&str>) -> HandlerCtx {
            let (tx, _rx) = mpsc::channel(1);
            HandlerCtx {
                config: Arc::new(MatrixConfig {
                    owner_user_id: owner.map(str::to_string),
                    ..MatrixConfig::default()
                }),
                alias: "test".to_string(),
                peer_resolver: Arc::new(|| vec!["*".to_string()]),
                transcription: None,
                workspace_dir: None,
                tx,
                pending_approvals: Arc::new(TokioMutex::new(
                    crate::matrix::approval::State::default(),
                )),
                threads_seen: Arc::new(TokioRwLock::new(HashSet::new())),
                bot_user_id: user_id!("@bot:localhost").to_owned(),
                bot_display_name: Arc::new(TokioRwLock::new(None)),
                initial_sync_done: Arc::new(AtomicBool::new(true)),
                undecryptable_seen: Arc::new(TokioMutex::new(HashSet::new())),
                client: None,
                owner_notice_room: Arc::new(TokioMutex::new(None)),
                owner_notice_throttle: Arc::new(std::sync::Mutex::new(
                    std::collections::HashMap::new(),
                )),
            }
        }

        #[test]
        fn preview_collapses_whitespace_and_truncates_with_ellipsis() {
            let collapsed = owner_notice_preview("a\n\n b\t\tc ");
            assert_eq!(collapsed, "a b c");
            let long = "word ".repeat(60);
            let preview = owner_notice_preview(&long);
            assert!(preview.ends_with('…'));
            assert!(preview.chars().count() <= 161);
            assert_eq!(owner_notice_preview("short"), "short");
        }

        #[test]
        fn throttle_admits_first_suppresses_within_window_readmits_after() {
            let mut map = HashMap::new();
            let t0 = Instant::now();
            assert!(owner_notice_throttle_admits(
                &mut map, "bot", "@a:s", "!r:s", t0
            ));
            assert!(!owner_notice_throttle_admits(
                &mut map,
                "bot",
                "@a:s",
                "!r:s",
                t0 + Duration::from_secs(10)
            ));
            // A different (sender, room) pair has its own budget — but the
            // per-alias aggregate caps the total flow to the owner, so a
            // spammer rotating pairs cannot turn the DM into a firehose.
            assert!(!owner_notice_throttle_admits(
                &mut map,
                "bot",
                "@b:s",
                "!r:s",
                t0 + Duration::from_secs(10)
            ));
            assert!(!owner_notice_throttle_admits(
                &mut map,
                "bot",
                "@a:s",
                "!other:s",
                t0 + Duration::from_secs(20)
            ));
            // Past the window the pair is admitted again.
            assert!(owner_notice_throttle_admits(
                &mut map,
                "bot",
                "@a:s",
                "!r:s",
                t0 + Duration::from_secs(301)
            ));
        }

        #[test]
        fn throttle_aggregate_is_per_alias() {
            // Each channel instance owns its throttle map (see HandlerCtx),
            // so aliases never share one — model production with two maps.
            let mut map_a = HashMap::new();
            let mut map_b = HashMap::new();
            let t0 = Instant::now();
            assert!(owner_notice_throttle_admits(
                &mut map_a, "bot-a", "@a:s", "!r:s", t0
            ));
            // A different alias has its own aggregate budget.
            assert!(owner_notice_throttle_admits(
                &mut map_b, "bot-b", "@a:s", "!r:s", t0
            ));
            // ...and each alias's aggregate is still suppressed within the
            // window regardless of which pair rotates in.
            assert!(!owner_notice_throttle_admits(
                &mut map_a,
                "bot-a",
                "@b:s",
                "!r:s",
                t0 + Duration::from_secs(10)
            ));
            assert!(!owner_notice_throttle_admits(
                &mut map_b,
                "bot-b",
                "@b:s",
                "!r:s",
                t0 + Duration::from_secs(10)
            ));
        }

        #[test]
        fn compose_names_sender_room_preview_and_alias() {
            let notice = compose_owner_notice(
                "@alice:example.org",
                "!room:example.org",
                "hi there",
                "mybot",
            );
            assert!(notice.contains("@alice:example.org"));
            assert!(notice.contains("!room:example.org"));
            assert!(notice.contains("hi there"));
            assert!(notice.contains("mybot"));
        }

        #[test]
        fn owner_notice_direct_mapping_preserves_other_dms_and_rejects_unreadable_data() {
            let owner = user_id!("@owner:example.org");
            let room = room_id!("!new:example.org");
            let existing = ::serde_json::json!({
                "@owner:example.org": ["!old:example.org"],
                "@other:example.org": ["!a:example.org", "!b:example.org"],
            });
            let raw = Raw::new(&existing).unwrap().cast_unchecked();
            let updated = owner_notice_direct_mapping(Ok(Some(raw)), owner, room).unwrap();
            assert_eq!(
                ::serde_json::to_value(updated).unwrap(),
                ::serde_json::json!({
                    "@owner:example.org": ["!new:example.org"],
                    "@other:example.org": ["!a:example.org", "!b:example.org"],
                })
            );

            let absent = owner_notice_direct_mapping(Ok(None), owner, room).unwrap();
            assert_eq!(
                ::serde_json::to_value(absent).unwrap(),
                ::serde_json::json!({"@owner:example.org": ["!new:example.org"]})
            );

            // Neither failure may produce a replacement mapping the caller
            // could send to set_account_data.
            let read_error = matrix_sdk::Error::Io(std::io::Error::other("store read failed"));
            assert!(owner_notice_direct_mapping(Err(read_error), owner, room).is_err());

            let malformed = Raw::new(&::serde_json::json!({"@other:example.org": false}))
                .unwrap()
                .cast_unchecked();
            assert!(owner_notice_direct_mapping(Ok(Some(malformed)), owner, room).is_err());
        }

        #[test]
        fn prepare_returns_none_without_owner_or_client() {
            // No owner configured: nothing to send.
            assert!(
                prepare_owner_notice(&ctx_with_owner(None), "@mallory:s", "!r:s", "hello")
                    .is_none()
            );
            // Owner configured but no logged-in client (unit-test ctx): the
            // gate must not pretend a notice was deliverable.
            assert!(
                prepare_owner_notice(
                    &ctx_with_owner(Some("@op:s")),
                    "@mallory:s",
                    "!r:s",
                    "hello"
                )
                .is_none()
            );
            // Blank owner behaves as unset.
            assert!(
                prepare_owner_notice(&ctx_with_owner(Some("   ")), "@mallory:s", "!r:s", "hello")
                    .is_none()
            );
        }
    }

    /// A voice note has to carry its own length or clients render it as a
    /// `00:00` bubble with no seek bar. ZeroClaw reads that length out of the
    /// Ogg container rather than decoding the audio, so these cover the parse
    /// itself, the layouts it refuses to guess at, and the event the send path
    /// actually puts on the wire.
    mod outbound_voice_duration {
        use std::time::Duration;

        use matrix_sdk::attachment::AttachmentInfo;
        use matrix_sdk::ruma::{event_id, mxc_uri, room_id};
        use matrix_sdk::test_utils::mocks::MatrixMockServer;
        use zeroclaw_api::media::MediaAttachment;

        use super::super::outbound::{
            AttachmentKind, attachment_config_for, opus_duration, upload_attachment,
        };

        /// One second of tone encoded by `opusenc`, so the parser is measured
        /// against a real encoder rather than against our own idea of the
        /// format. `opusinfo` reports its playback length as `0m:01.000s`, and
        /// its `OpusTags` carry only encoder strings.
        const VOICE_NOTE: &[u8] = include_bytes!("testdata/voice_note.ogg");
        /// The fixture's length, on the 48 kHz granule clock.
        const VOICE_NOTE_SAMPLES: u64 = 48_000;

        // ---- helpers over real encoded bytes ------------------------------

        /// Ogg's page checksum: polynomial `0x04c1_1db7`, no reflection, zero
        /// initial value, no final inversion.
        fn ogg_crc(page: &[u8]) -> u32 {
            let mut crc = 0u32;
            for &byte in page {
                crc ^= u32::from(byte) << 24;
                for _ in 0..8 {
                    crc = if crc & 0x8000_0000 == 0 {
                        crc << 1
                    } else {
                        (crc << 1) ^ 0x04c1_1db7
                    };
                }
            }
            crc
        }

        /// Split a stream into its pages, as `(offset, end)` pairs.
        fn page_bounds(bytes: &[u8]) -> Vec<(usize, usize)> {
            let mut bounds = Vec::new();
            let mut cursor = 0usize;
            while cursor < bytes.len() {
                let segments = usize::from(bytes[cursor + 26]);
                let body_start = cursor + 27 + segments;
                let body_len: usize = bytes[cursor + 27..body_start]
                    .iter()
                    .map(|&n| usize::from(n))
                    .sum();
                let end = body_start + body_len;
                bounds.push((cursor, end));
                cursor = end;
            }
            bounds
        }

        /// Rebuild every page with a new serial and/or a shifted granule,
        /// restoring each checksum so the result is a file a decoder would
        /// accept, not merely one this parser happens to walk.
        fn rewrite_pages(bytes: &[u8], serial: Option<u32>, granule_offset: u64) -> Vec<u8> {
            let mut out = Vec::with_capacity(bytes.len());
            for (start, end) in page_bounds(bytes) {
                let mut page = bytes[start..end].to_vec();
                let granule =
                    u64::from_le_bytes(page[6..14].try_into().expect("eight granule bytes"));
                if granule != u64::MAX {
                    page[6..14].copy_from_slice(&(granule + granule_offset).to_le_bytes());
                }
                if let Some(serial) = serial {
                    page[14..18].copy_from_slice(&serial.to_le_bytes());
                }
                page[22..26].copy_from_slice(&0u32.to_le_bytes());
                let crc = ogg_crc(&page);
                page[22..26].copy_from_slice(&crc.to_le_bytes());
                out.extend_from_slice(&page);
            }
            out
        }

        /// Whether every page in a stream carries the checksum of its contents.
        fn checksums_hold(bytes: &[u8]) -> bool {
            page_bounds(bytes).into_iter().all(|(start, end)| {
                let mut page = bytes[start..end].to_vec();
                let stored =
                    u32::from_le_bytes(page[22..26].try_into().expect("four checksum bytes"));
                page[22..26].copy_from_slice(&0u32.to_le_bytes());
                ogg_crc(&page) == stored
            })
        }

        /// Rebuild a stream with all of its audio on one page, keeping the
        /// final granule and recomputing the checksum.
        ///
        /// This is the layout `opusenc` emits for any clip shorter than about a
        /// second: a single audio page that also ends the stream, whose granule
        /// trims the tail of the last packet and so sits *below* the samples
        /// completing on it. `header_type` lets a test build the same page
        /// without the end-of-stream flag, which is the invalid form.
        fn repaged_onto_one_audio_page(bytes: &[u8], header_type: u8, granule: u64) -> Vec<u8> {
            let bounds = page_bounds(bytes);
            let (headers, audio) = bounds.split_at(2);
            let mut out: Vec<u8> = headers
                .iter()
                .flat_map(|&(start, end)| bytes[start..end].to_vec())
                .collect();

            let mut table = Vec::new();
            let mut body = Vec::new();
            for &(start, end) in audio {
                let page = &bytes[start..end];
                assert_eq!(
                    page[5] & 0x01,
                    0,
                    "a packet spanning pages cannot be merged naively"
                );
                let segments = usize::from(page[26]);
                table.extend_from_slice(&page[27..27 + segments]);
                body.extend_from_slice(&page[27 + segments..]);
            }
            assert!(table.len() <= 255, "one page holds at most 255 segments");

            let first = &bytes[audio[0].0..audio[0].1];
            let mut page = Vec::from(*b"OggS");
            page.push(0);
            page.push(header_type);
            page.extend_from_slice(&granule.to_le_bytes());
            page.extend_from_slice(&first[14..22]); // serial and sequence
            page.extend_from_slice(&0u32.to_le_bytes()); // checksum
            page.push(u8::try_from(table.len()).expect("segment count below 256"));
            page.extend_from_slice(&table);
            page.extend_from_slice(&body);
            let crc = ogg_crc(&page);
            page[22..26].copy_from_slice(&crc.to_le_bytes());

            out.extend_from_slice(&page);
            out
        }

        // ---- helpers building streams byte by byte ------------------------
        //
        // These carry zero checksums. The parser does not read them, and these
        // fixtures exist to pin down which byte makes a stream unreadable.

        /// Header-type bit for a page opening mid-packet.
        const CONTINUED: u8 = 0x01;
        /// Header-type bit for a page beginning a logical stream.
        const BOS: u8 = 0x02;
        /// Header-type bit for a page ending a logical stream.
        const EOS: u8 = 0x04;
        const PRE_SKIP: u16 = 312;
        const SERIAL: u32 = 0x5a43_0001;
        /// Table of contents for 20 ms of SILK wideband, one frame per packet.
        const AUDIO_TOC: u8 = 0x08;
        /// Samples one `AUDIO_TOC` packet decodes to at 48 kHz.
        const PACKET_SAMPLES: u64 = 960;

        /// `OpusHead` identification packet. Only the magic and `pre_skip`
        /// matter to the parser; the rest is spec-shaped filler.
        fn opus_head(pre_skip: u16) -> Vec<u8> {
            let mut head = Vec::from(*b"OpusHead");
            head.push(1); // version
            head.push(1); // channel count
            head.extend_from_slice(&pre_skip.to_le_bytes());
            head.extend_from_slice(&48_000u32.to_le_bytes()); // input sample rate
            head.extend_from_slice(&0u16.to_le_bytes()); // output gain
            head.push(0); // channel mapping family
            head
        }

        /// `OpusTags` comment packet with an empty vendor string and no
        /// comments.
        fn opus_tags() -> Vec<u8> {
            let mut tags = Vec::from(*b"OpusTags");
            tags.extend_from_slice(&0u32.to_le_bytes()); // vendor string length
            tags.extend_from_slice(&0u32.to_le_bytes()); // user comment count
            tags
        }

        /// An audio packet worth `PACKET_SAMPLES`.
        fn audio_packet() -> Vec<u8> {
            vec![AUDIO_TOC, 0x00, 0x00, 0x00]
        }

        /// One Ogg page with a segment table that really describes `packets`.
        fn page(granule: u64, header_type: u8, packets: &[Vec<u8>]) -> Vec<u8> {
            let mut table = Vec::new();
            let mut body = Vec::new();
            for packet in packets {
                let mut remaining = packet.len();
                while remaining >= 255 {
                    table.push(255u8);
                    remaining -= 255;
                }
                table.push(u8::try_from(remaining).expect("lacing value below 255"));
                body.extend_from_slice(packet);
            }
            raw_page(granule, header_type, SERIAL, &table, &body)
        }

        /// A page with an arbitrary segment table, so tests can claim a body
        /// length the buffer does not actually hold.
        fn raw_page(
            granule: u64,
            header_type: u8,
            serial: u32,
            table: &[u8],
            body: &[u8],
        ) -> Vec<u8> {
            let mut out = Vec::from(*b"OggS");
            out.push(0); // stream structure version
            out.push(header_type);
            out.extend_from_slice(&granule.to_le_bytes());
            out.extend_from_slice(&serial.to_le_bytes());
            out.extend_from_slice(&0u32.to_le_bytes()); // page sequence
            out.extend_from_slice(&0u32.to_le_bytes()); // checksum
            out.push(u8::try_from(table.len()).expect("segment count below 256"));
            out.extend_from_slice(table);
            out.extend_from_slice(body);
            out
        }

        /// The two header pages every Opus stream opens with.
        fn header_pages() -> Vec<u8> {
            let mut bytes = page(0, BOS, &[opus_head(PRE_SKIP)]);
            bytes.extend_from_slice(&page(0, 0, &[opus_tags()]));
            bytes
        }

        /// A spec-shaped stream running `samples` of audio: `OpusHead` alone on
        /// a beginning-of-stream page, then `OpusTags`, then audio. The final
        /// page's granule trims the tail of its packet, which is how an encoder
        /// expresses a length that does not land on a packet boundary.
        fn stream(samples: u64) -> Vec<u8> {
            let final_granule = samples + u64::from(PRE_SKIP);
            let whole_packets = final_granule / PACKET_SAMPLES;
            let packets: Vec<Vec<u8>> = (0..whole_packets).map(|_| audio_packet()).collect();

            let mut bytes = header_pages();
            bytes.extend_from_slice(&page(whole_packets * PACKET_SAMPLES, 0, &packets));
            bytes.extend_from_slice(&page(final_granule, EOS, &[audio_packet()]));
            bytes
        }

        // ---- the parse ----------------------------------------------------

        #[test]
        fn a_real_encoded_stream_measures_its_playback_length() {
            assert!(
                checksums_hold(VOICE_NOTE),
                "the fixture must be a checksum-valid Ogg stream"
            );
            assert_eq!(opus_duration(VOICE_NOTE), Some(Duration::from_secs(1)));
        }

        #[test]
        fn elapsed_time_is_measured_from_the_clip_start_not_the_timeline_origin() {
            // A clip cropped out of a longer recording keeps the granule
            // positions of its source, so the final granule is a timestamp
            // rather than a sample count. One minute of origin must not become
            // one minute of playback.
            let origin = 60 * 48_000;
            let cropped = rewrite_pages(VOICE_NOTE, None, origin);

            assert!(
                checksums_hold(&cropped),
                "the shifted stream must stay checksum-valid"
            );
            assert_eq!(opus_duration(&cropped), opus_duration(VOICE_NOTE));
            assert_eq!(opus_duration(&cropped), Some(Duration::from_secs(1)));
        }

        #[test]
        fn a_lone_end_of_stream_audio_page_may_trim_below_its_packet_samples() {
            // `opusenc` emits this for any clip under about a second: one audio
            // page that also ends the stream, whose granule sits below the
            // samples completing on it because the tail is trimmed. The origin
            // is zero rather than something to derive by working backwards.
            let trimmed = repaged_onto_one_audio_page(VOICE_NOTE, 0x04, 48_312);

            assert!(checksums_hold(&trimmed), "the repaged stream stays valid");
            assert_eq!(opus_duration(&trimmed), opus_duration(VOICE_NOTE));
            assert_eq!(opus_duration(&trimmed), Some(Duration::from_secs(1)));
        }

        #[test]
        fn chained_streams_with_distinct_serials_report_no_duration() {
            // Concatenated logical streams each restart their own granule
            // timeline, so no single duration describes the result.
            let mut chained = VOICE_NOTE.to_vec();
            chained.extend_from_slice(&rewrite_pages(VOICE_NOTE, Some(0x0bad_f00d), 0));

            assert!(checksums_hold(&chained));
            assert_eq!(opus_duration(&chained), None);
        }

        /// Kept apart from the distinct-serial case on purpose: with both in
        /// one test the serial check answers first and this guard is never
        /// the assertion that fires.
        #[test]
        fn a_chain_reusing_the_serial_is_still_a_chain() {
            let mut chained = VOICE_NOTE.to_vec();
            chained.extend_from_slice(VOICE_NOTE);

            // Every page carries the opening stream's serial, so only the
            // second stream's beginning-of-stream page marks the boundary.
            assert!(checksums_hold(&chained));
            assert_eq!(opus_duration(&chained), None);
        }

        #[test]
        fn duration_spans_the_granule_positions_less_the_priming_samples() {
            assert_eq!(
                opus_duration(&stream(144_000)),
                Some(Duration::from_secs(3))
            );
            assert_eq!(
                opus_duration(&stream(72_000)),
                Some(Duration::from_millis(1_500))
            );
            assert_eq!(opus_duration(&stream(720)), Some(Duration::from_millis(15)));
        }

        #[test]
        fn a_length_between_milliseconds_lands_exactly() {
            // A lone audio page holds 960 samples, 312 of which are priming:
            // 648 samples, or 13.5 ms.
            let mut bytes = header_pages();
            bytes.extend_from_slice(&page(PACKET_SAMPLES, EOS, &[audio_packet()]));

            assert_eq!(opus_duration(&bytes), Some(Duration::from_micros(13_500)));
        }

        #[test]
        fn last_page_granule_wins() {
            let mut bytes = header_pages();
            bytes.extend_from_slice(&page(PACKET_SAMPLES, 0, &[audio_packet()]));
            bytes.extend_from_slice(&page(96_312, 0, &[audio_packet()]));
            bytes.extend_from_slice(&page(240_312, EOS, &[audio_packet()]));

            assert_eq!(opus_duration(&bytes), Some(Duration::from_secs(5)));
        }

        #[test]
        fn unknown_granule_pages_are_skipped_but_still_advance() {
            let mut bytes = header_pages();
            bytes.extend_from_slice(&page(PACKET_SAMPLES, 0, &[audio_packet()]));
            // `u64::MAX` means "no granule for this page", not "zero length".
            bytes.extend_from_slice(&page(u64::MAX, 0, &[audio_packet()]));
            bytes.extend_from_slice(&page(48_312, EOS, &[audio_packet()]));

            assert_eq!(opus_duration(&bytes), Some(Duration::from_secs(1)));
        }

        #[test]
        fn empty_body_page_does_not_stall_the_walk() {
            let mut bytes = header_pages();
            bytes.extend_from_slice(&page(PACKET_SAMPLES, 0, &[audio_packet()]));
            bytes.extend_from_slice(&page(u64::MAX, 0, &[]));
            bytes.extend_from_slice(&raw_page(u64::MAX, 0, SERIAL, &[], b""));
            bytes.extend_from_slice(&page(96_312, EOS, &[audio_packet()]));

            assert_eq!(opus_duration(&bytes), Some(Duration::from_secs(2)));
        }

        #[test]
        fn unreadable_streams_report_no_duration_instead_of_guessing() {
            let valid = stream(144_000);

            let mut short_header = Vec::from(*b"OggS");
            short_header.extend_from_slice(&[0u8; 8]);

            let mut table_overruns = header_pages();
            table_overruns.extend_from_slice(&raw_page(48_312, 0, SERIAL, &[255], b"five!"));

            let mut below_pre_skip = header_pages();
            below_pre_skip.extend_from_slice(&page(PACKET_SAMPLES, 0, &[audio_packet()]));
            below_pre_skip.extend_from_slice(&page(
                u64::from(PRE_SKIP) - 1,
                EOS,
                &[audio_packet()],
            ));

            let mut head_too_short = page(0, BOS, &[opus_head(PRE_SKIP)[..9].to_vec()]);
            head_too_short.extend_from_slice(&page(0, 0, &[opus_tags()]));
            head_too_short.extend_from_slice(&page(48_312, EOS, &[audio_packet()]));

            let mut opens_mid_packet = header_pages();
            opens_mid_packet.extend_from_slice(&page(48_312, CONTINUED, &[audio_packet()]));

            let mut first_audio_granule_unknown = header_pages();
            first_audio_granule_unknown.extend_from_slice(&page(u64::MAX, 0, &[audio_packet()]));
            first_audio_granule_unknown.extend_from_slice(&page(48_312, EOS, &[audio_packet()]));

            let mut zero_frame_count = header_pages();
            // Table-of-contents code 3 reads its frame count from the next
            // byte, and a packet of no frames has no length.
            zero_frame_count.extend_from_slice(&page(48_312, EOS, &[vec![AUDIO_TOC | 0x03, 0x00]]));

            let mut packet_too_long = header_pages();
            // 60 ms frames, 48 of them: four times what a packet may hold.
            packet_too_long.extend_from_slice(&page(48_312, EOS, &[vec![0x1b, 48]]));

            let mut audio_shares_the_tags_page = page(0, BOS, &[opus_head(PRE_SKIP)]);
            audio_shares_the_tags_page.extend_from_slice(&page(
                48_312,
                EOS,
                &[opus_tags(), audio_packet()],
            ));

            // The same trimmed page without the end-of-stream flag: a granule
            // below the page's samples is only legal on a page ending the
            // stream.
            let trims_without_ending_the_stream =
                repaged_onto_one_audio_page(VOICE_NOTE, 0, 48_312);
            // Ending the stream does not license a granule below `pre_skip`:
            // that would skip more samples than the stream contains.
            let trimmed_below_pre_skip =
                repaged_onto_one_audio_page(VOICE_NOTE, 0x04, u64::from(PRE_SKIP) - 1);

            let mut head_shares_its_page = page(0, BOS, &[opus_head(PRE_SKIP), opus_tags()]);
            head_shares_its_page.extend_from_slice(&page(48_312, EOS, &[audio_packet()]));

            let mut not_beginning_of_stream = page(0, 0, &[opus_head(PRE_SKIP)]);
            not_beginning_of_stream.extend_from_slice(&page(0, 0, &[opus_tags()]));
            not_beginning_of_stream.extend_from_slice(&page(48_312, EOS, &[audio_packet()]));

            let cases: [(&str, Vec<u8>); 20] = [
                ("empty", Vec::new()),
                ("garbage", b"not an ogg file, just some plain text".to_vec()),
                ("header shorter than a page header", short_header),
                ("truncated mid body", valid[..valid.len() - 3].to_vec()),
                ("trailing junk after the last page", {
                    let mut b = valid.clone();
                    b.extend_from_slice(b"tail");
                    b
                }),
                ("first packet is not OpusHead", {
                    let mut b = page(0, BOS, &[b"VorbisHead padding bytes".to_vec()]);
                    b.extend_from_slice(&page(48_312, EOS, &[audio_packet()]));
                    b
                }),
                ("OpusHead truncated before pre_skip", head_too_short),
                ("OpusHead sharing its page", head_shares_its_page),
                (
                    "audio sharing the OpusTags page",
                    audio_shares_the_tags_page,
                ),
                (
                    "first page not marked beginning-of-stream",
                    not_beginning_of_stream,
                ),
                ("segment table claims more than exists", table_overruns),
                ("span shorter than pre_skip", below_pre_skip),
                (
                    "granule below the page's samples without ending the stream",
                    trims_without_ending_the_stream,
                ),
                (
                    "end-of-stream granule below pre_skip",
                    trimmed_below_pre_skip,
                ),
                ("first audio page opens mid-packet", opens_mid_packet),
                (
                    "first audio page has no granule",
                    first_audio_granule_unknown,
                ),
                ("packet claiming no frames", zero_frame_count),
                ("packet claiming more than 120 ms", packet_too_long),
                (
                    "every granule unknown",
                    page(u64::MAX, BOS, &[opus_head(PRE_SKIP)]),
                ),
                ("header pages but no audio", header_pages()),
            ];

            for (label, bytes) in cases {
                assert_eq!(
                    opus_duration(&bytes),
                    None,
                    "{label} must not yield a duration"
                );
            }
        }

        // ---- the event that ships -----------------------------------------

        fn voice_attachment(data: Vec<u8>) -> MediaAttachment {
            MediaAttachment {
                file_name: "voice.ogg".to_string(),
                data,
                mime_type: Some("audio/ogg".to_string()),
                marker: None,
            }
        }

        fn info_duration(info: AttachmentInfo) -> Option<Duration> {
            match info {
                AttachmentInfo::Audio(info) | AttachmentInfo::Voice(info) => info.duration,
                _ => panic!("unexpected attachment info kind {info:?}"),
            }
        }

        /// The voice arm of `attachment_info_for` is what the SDK send path
        /// hands to `send_attachment`, so the measured length has to land here.
        #[test]
        fn voice_attachment_info_reports_the_measured_length() {
            let att = voice_attachment(VOICE_NOTE.to_vec());
            let mime = super::super::outbound::attachment_mime(&att);

            let config = attachment_config_for(&att, AttachmentKind::Voice, &mime, None);
            let info = config.info.expect("attachment info is populated");

            assert!(matches!(info, AttachmentInfo::Voice(_)));
            assert_eq!(info_duration(info), Some(Duration::from_secs(1)));
        }

        #[test]
        fn unmeasurable_voice_attachment_keeps_the_zero_fallback() {
            let att = voice_attachment(b"OggS-fake-opus-payload".to_vec());
            let mime = super::super::outbound::attachment_mime(&att);

            let config = attachment_config_for(&att, AttachmentKind::Voice, &mime, None);
            let info = config.info.expect("attachment info is populated");

            // Still `Some`: the SDK only emits `org.matrix.msc1767.audio` when
            // duration and waveform are both present.
            assert_eq!(info_duration(info), Some(Duration::ZERO));
        }

        /// Voice attachments go out through the SDK's shared attachment path,
        /// with `AttachmentInfo::Voice` carrying the measured length, so the
        /// proof belongs on the event that reaches the homeserver: both
        /// duration fields must carry the clip's length, next to the
        /// `org.matrix.msc3245.voice` flag that marks it a voice note.
        #[tokio::test]
        async fn the_sent_event_carries_the_measured_length() {
            let matrix = MatrixMockServer::new().await;
            let client = matrix.client_builder().build().await;
            matrix.mock_room_state_encryption().plain().mount().await;
            let room = matrix
                .sync_joined_room(&client, room_id!("!room:localhost"))
                .await;

            matrix
                .mock_authenticated_media_config()
                .ok_default()
                .mount()
                .await;
            matrix
                .mock_upload()
                .ok(mxc_uri!("mxc://localhost/voicenote"))
                .mount()
                .await;
            matrix
                .mock_room_send()
                .ok(event_id!("$voicenote"))
                .expect(1)
                .mount()
                .await;

            let att = voice_attachment(VOICE_NOTE.to_vec());
            upload_attachment(&room, &att, AttachmentKind::Voice, None)
                .await
                .expect("the voice note is sent");

            let sent = matrix
                .server()
                .received_requests()
                .await
                .expect("the mock server records requests")
                .into_iter()
                .filter(|req| req.url.path().contains("/send/"))
                .map(|req| req.body_json::<serde_json::Value>().expect("a JSON event"))
                .next_back()
                .expect("the voice event reached the homeserver");

            assert_eq!(sent["msgtype"], serde_json::json!("m.audio"));
            assert!(sent.get("org.matrix.msc3245.voice").is_some());
            assert_eq!(sent["info"]["duration"], serde_json::json!(1_000));
            assert_eq!(
                sent["org.matrix.msc1767.audio"]["duration"],
                serde_json::json!(1_000)
            );
        }

        #[test]
        fn the_fixture_is_the_length_the_tests_assert() {
            // Guards the fixture against being replaced by a clip of another
            // length without the expectations moving with it.
            assert_eq!(
                opus_duration(VOICE_NOTE),
                Some(Duration::new(
                    VOICE_NOTE_SAMPLES / 48_000,
                    u32::try_from((VOICE_NOTE_SAMPLES % 48_000) * 1_000_000_000 / 48_000)
                        .expect("a remainder below one second")
                ))
            );
        }
    }
}
