use anyhow::{Context, Result};
use async_imap::extensions::idle::IdleResponse;
use async_imap::types::Fetch;
use async_trait::async_trait;
use futures_util::TryStreamExt;
use lettre::message::header::ContentType;
use lettre::message::{Attachment, MultiPart, SinglePart};
use lettre::transport::smtp::authentication::Credentials;
use lettre::transport::smtp::client::{Certificate, Tls, TlsParameters};
use lettre::{Message, SmtpTransport, Transport};
use mail_parser::{MessageParser, MimeHeaders};
use pulldown_cmark::{Event, LinkType, Options, Parser, Tag, TagEnd, html};
use rustls::ClientConfig;
use rustls_pki_types::DnsName;
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::net::TcpStream;
use tokio::sync::{Mutex, mpsc};
use tokio::time::{sleep, timeout};
use tokio_rustls::TlsConnector;

use zeroclaw_api::channel::{Channel, ChannelMessage, SendMessage};
use zeroclaw_tools::email_imap::{ImapSession, TlsStreamTolerant, imap_root_store, tls_ca_certs};

pub use zeroclaw_config::scattered_types::EmailConfig;

// `TlsStreamTolerant` (the rustls wrapper that turns Exchange's missing
// `close_notify` into a graceful EOF) and the `ImapSession` alias live in
// `zeroclaw_tools::email_imap`, the canonical IMAP utility shared by the
// read-only email tools. Imported here so there is a single definition.

pub struct EmailChannel {
    pub config: EmailConfig,
    /// The alias key under `[channels.email.<alias>]` this handle is
    /// bound to. Used to scope peer-group writes and resolver lookups.
    pub alias: String,
    /// Resolves inbound external peers from canonical state at message-time.
    /// No cache (see AGENTS.md "Single Source Of Truth").
    pub peer_resolver: Arc<dyn Fn() -> Vec<String> + Send + Sync>,
    /// Resolves the hosts whose remote images the HTML part may keep
    /// (`html_image_domains`) at send time, so a host removed from the live
    /// config is refused from the next message on. Defaults to the list this
    /// handle was built with, which suits a one-shot send.
    html_image_domains: Arc<dyn Fn() -> Vec<String> + Send + Sync>,
    seen_messages: Arc<Mutex<HashSet<String>>>,
    /// Messages received since start, kept so a reply can quote the one it
    /// answers (`quote_original`). Bounded; the oldest is dropped first.
    recent_inbound: Arc<StdMutex<RecentInbound>>,
    auth_service: Option<Arc<zeroclaw_providers::auth::AuthService>>,
    /// Channel workspace root (`Config::channel_workspace_dir("email.<alias>")`)
    /// under which inbound documents are saved. `None` keeps them in memory only.
    workspace_dir: Option<PathBuf>,
}

impl EmailChannel {
    pub fn new(
        config: EmailConfig,
        alias: impl Into<String>,
        peer_resolver: Arc<dyn Fn() -> Vec<String> + Send + Sync>,
    ) -> Self {
        let built_image_domains = config.html_image_domains.clone();
        Self {
            config,
            alias: alias.into(),
            peer_resolver,
            html_image_domains: Arc::new(move || built_image_domains.clone()),
            seen_messages: Arc::new(Mutex::new(HashSet::new())),
            recent_inbound: Arc::new(StdMutex::new(RecentInbound::default())),
            auth_service: None,
            workspace_dir: None,
        }
    }

    /// Resolve `html_image_domains` from canonical config at send time
    /// instead of the copy taken at construction. Long-lived channels use
    /// this; see AGENTS.md "Single Source Of Truth".
    pub fn with_html_image_domains_resolver(
        mut self,
        resolver: Arc<dyn Fn() -> Vec<String> + Send + Sync>,
    ) -> Self {
        self.html_image_domains = resolver;
        self
    }

    pub fn with_workspace_dir(mut self, dir: PathBuf) -> Self {
        self.workspace_dir = Some(dir);
        self
    }

    /// Wire in the auth service so XOAUTH2 token refresh works for
    /// channels configured with `[channels.email.<alias>.oauth2]`.
    pub fn with_auth_service(
        mut self,
        auth_service: Arc<zeroclaw_providers::auth::AuthService>,
    ) -> Self {
        self.auth_service = Some(auth_service);
        self
    }

    pub fn is_sender_allowed(&self, email: &str) -> bool {
        let peers = (self.peer_resolver)();
        Self::is_email_sender_allowed(&peers, email)
    }

    fn is_email_sender_allowed(peers: &[String], email: &str) -> bool {
        crate::allowlist::is_user_allowed_by(peers, email, |allowed, email| {
            let email_lower = email.to_lowercase();
            if allowed.starts_with('@') {
                // Domain match with @ prefix: "@example.com"
                email_lower.ends_with(&allowed.to_lowercase())
            } else if allowed.contains('@') {
                // Full email address match
                allowed.eq_ignore_ascii_case(email)
            } else {
                // Domain match without @ prefix: "example.com"
                email_lower.ends_with(&format!("@{}", allowed.to_lowercase()))
            }
        })
    }

    /// Strip HTML tags from content (basic)
    pub fn strip_html(html: &str) -> String {
        let mut result = String::new();
        let mut in_tag = false;
        for ch in html.chars() {
            match ch {
                '<' => in_tag = true,
                '>' => in_tag = false,
                _ if !in_tag => result.push(ch),
                _ => {}
            }
        }
        let mut normalized = String::with_capacity(result.len());
        for word in result.split_whitespace() {
            if !normalized.is_empty() {
                normalized.push(' ');
            }
            normalized.push_str(word);
        }
        normalized
    }

    /// Extract the sender address from a parsed email
    fn extract_sender(parsed: &mail_parser::Message) -> String {
        parsed
            .from()
            .and_then(|addr| addr.first())
            .and_then(|a| a.address())
            .map(|s| s.to_string())
            .unwrap_or_else(|| "unknown".into())
    }

    /// The From mailbox as a person reads it, on one line: `Name <address>`,
    /// or the bare address when the header carries no display name. The name
    /// is the sender's own text: control characters (CR and LF included,
    /// which an RFC 2047 encoded word can carry) become spaces, angle brackets
    /// are removed, and a name that holds an `@` is left out, so it cannot
    /// pass for a second address.
    fn extract_sender_display(parsed: &mail_parser::Message) -> String {
        let Some(addr) = parsed.from().and_then(|addr| addr.first()) else {
            return "unknown".into();
        };
        let address = one_line(addr.address().unwrap_or("unknown")).replace(['<', '>'], "");
        let name = addr
            .name()
            .map(|name| one_line(name).replace(['<', '>'], "").trim().to_string())
            .filter(|name| !name.is_empty() && !name.contains('@'));
        match name {
            Some(name) => format!("{name} <{address}>"),
            None => address,
        }
    }

    /// Extract the Reply-To address from a parsed email, if present.
    fn extract_reply_to(parsed: &mail_parser::Message) -> Option<String> {
        parsed
            .reply_to()
            .and_then(|addr| addr.first())
            .and_then(|a| a.address())
            .map(|s| s.to_string())
    }

    /// Extract the References chain (parent message-ids) from a parsed email.
    ///
    /// Per RFC 5322 §3.6.4, a reply's References chain is built from the parent's
    /// `References` header when present; otherwise, if the parent carries an
    /// `In-Reply-To` with a single message-id, that id stands in for the chain.
    /// Falling back preserves the thread's ancestry for MUAs that set only
    /// `In-Reply-To`.
    fn extract_references(parsed: &mail_parser::Message) -> Vec<String> {
        if let Some(refs) = parsed.references().as_text_list() {
            return refs.iter().map(|id| id.to_string()).collect();
        }
        // Fall back to a single-id In-Reply-To (RFC 5322 §3.6.4).
        match parsed.in_reply_to().as_text_list() {
            Some(ids) if ids.len() == 1 => vec![ids[0].to_string()],
            _ => Vec::new(),
        }
    }

    /// Why a message is automatic mail that must not get a reply (RFC 3834):
    /// `Auto-Submitted` other than `no`, `Precedence: bulk|list|junk`, or a
    /// mailing-list header. `None` for mail a person sent.
    fn automatic_mail_reason(parsed: &mail_parser::Message) -> Option<&'static str> {
        let header = |name: &'static str| parsed.header_raw(name).map(header_keyword);
        if header("Auto-Submitted").is_some_and(|v| v != "no") {
            return Some("auto_submitted");
        }
        if header("Precedence").is_some_and(|v| matches!(v.as_str(), "bulk" | "list" | "junk")) {
            return Some("precedence");
        }
        if header("List-Id").is_some() || header("List-Unsubscribe").is_some() {
            return Some("mailing_list");
        }
        None
    }

    /// Extract readable text from a parsed email
    fn extract_text(parsed: &mail_parser::Message) -> String {
        if let Some(text) = parsed.body_text(0) {
            return text.to_string();
        }
        if let Some(html) = parsed.body_html(0) {
            return Self::strip_html(html.as_ref());
        }
        for part in parsed.attachments() {
            let part: &mail_parser::MessagePart = part;
            if let Some(ct) = MimeHeaders::content_type(part)
                && ct.ctype() == "text"
                && let Ok(text) = std::str::from_utf8(part.contents())
            {
                let name = MimeHeaders::attachment_name(part).unwrap_or("file");
                return format!("[Attachment: {}]\n{}", name, text);
            }
        }
        "(no readable content)".to_string()
    }

    /// Extract binary attachments from a parsed email as MediaAttachment entries.
    fn extract_attachments(
        &self,
        parsed: &mail_parser::Message,
    ) -> Vec<zeroclaw_api::media::MediaAttachment> {
        let mut attachments = Vec::new();
        let mut total_size = 0;

        for part in parsed.attachments() {
            let part: &mail_parser::MessagePart = part;
            let ct = MimeHeaders::content_type(part);
            let mime_str =
                ct.map(|c| format!("{}/{}", c.ctype(), c.subtype().unwrap_or("octet-stream")));

            // Without a workspace, text parts are left to extract_text; with
            // one they are saved like any other document.
            if self.workspace_dir.is_none()
                && let Some(ref m) = mime_str
                && m.starts_with("text/")
            {
                continue;
            }

            let data = part.contents().to_vec();
            if data.is_empty() {
                continue;
            }

            // Check size limit
            total_size += data.len();
            if total_size > self.config.max_attachment_bytes {
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                        .with_outcome(::zeroclaw_log::EventOutcome::Unknown),
                    &format!(
                        "Attachment size limit exceeded ({} bytes), dropping remaining attachments",
                        self.config.max_attachment_bytes
                    )
                );
                break;
            }

            let file_name = MimeHeaders::attachment_name(part)
                .unwrap_or("attachment")
                .to_string();

            attachments.push(zeroclaw_api::media::MediaAttachment {
                file_name,
                data,
                mime_type: mime_str,
                marker: None,
            });
        }
        attachments
    }

    /// Attempt to obtain a bearer token via the auth service for XOAUTH2.
    /// Returns `Ok(None)` when no oauth2 config is set on this channel.
    async fn get_oauth2_token(&self) -> Result<Option<String>> {
        let Some(ref oauth2) = self.config.oauth2 else {
            return Ok(None);
        };
        let Some(ref auth_service) = self.auth_service else {
            anyhow::bail!(
                "email channel '{}' has oauth2 configured but no auth service was wired in",
                self.alias
            );
        };
        let channel_key = format!("email.{}", self.alias);
        auth_service
            .get_valid_email_oauth2_token(
                &channel_key,
                None,
                &oauth2.token_url,
                &oauth2.client_id,
                &oauth2.scopes,
            )
            .await
    }

    /// Connect to IMAP server with TLS and authenticate
    async fn connect_imap(&self) -> Result<ImapSession> {
        let addr = format!("{}:{}", self.config.imap_host, self.config.imap_port);
        ::zeroclaw_log::record!(
            DEBUG,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note),
            &format!("Connecting to IMAP server at {}", addr)
        );

        // Connect TCP
        let tcp = TcpStream::connect(&addr).await?;

        // Establish TLS using rustls.
        let config = ClientConfig::builder()
            .with_root_certificates(imap_root_store(&self.config)?)
            .with_no_client_auth();
        let tls_connector: TlsConnector = Arc::new(config).into();
        let sni: DnsName = self.config.imap_host.clone().try_into()?;
        let raw_stream = tls_connector.connect(sni.into(), tcp).await?;
        let stream = TlsStreamTolerant(raw_stream);

        let mut client = async_imap::Client::new(stream);
        client
            .read_response()
            .await
            .context("IMAP server did not send a greeting")?;

        // Authenticate: XOAUTH2 when oauth2 is configured, plain LOGIN otherwise.
        let session = if let Some(token) = self.get_oauth2_token().await? {
            struct XOAuth2 {
                user: String,
                token: String,
            }
            impl async_imap::Authenticator for XOAuth2 {
                type Response = String;
                fn process(&mut self, _challenge: &[u8]) -> String {
                    xoauth2_sasl_response(&self.user, &self.token)
                }
            }
            client
                .authenticate(
                    "XOAUTH2",
                    XOAuth2 {
                        user: self.config.username.clone(),
                        token,
                    },
                )
                .await
                .map_err(|(e, _)| {
                    ::zeroclaw_log::record!(
                        ERROR,
                        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                            .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                            .with_attrs(::serde_json::json!({
                                "phase": "imap_xoauth2",
                                "error": format!("{}", e),
                            })),
                        "email: IMAP XOAUTH2 authentication failed"
                    );
                    anyhow::Error::msg(format!("IMAP XOAUTH2 auth failed: {}", e))
                })?
        } else {
            client
                .login(&self.config.username, &self.config.password)
                .await
                .map_err(|(e, _)| {
                    ::zeroclaw_log::record!(
                        ERROR,
                        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                            .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                            .with_attrs(::serde_json::json!({
                                "phase": "imap_login",
                                "error": format!("{}", e),
                            })),
                        "email: IMAP login failed"
                    );
                    anyhow::Error::msg(format!("IMAP login failed: {}", e))
                })?
        };

        ::zeroclaw_log::record!(
            DEBUG,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note),
            "IMAP login successful"
        );
        Ok(session)
    }

    /// Maximum number of messages fetched per IMAP round-trip.
    /// Bounds peak memory when the mailbox has a large unseen backlog.
    const MAX_FETCH_BATCH: usize = 10;

    fn sanitize_subject(subject: &str) -> String {
        // Normalize first so control characters or leading whitespace cannot
        // hide the reserved prefix from the check below.
        let normalized = sanitize_header_value(subject);
        let mut cleaned = normalized.as_str();
        while let Some(rest) =
            cleaned.strip_prefix(zeroclaw_api::channel::CHANNEL_SOP_SUBJECT_PREFIX)
        {
            cleaned = rest.trim_start();
        }
        cleaned.to_string()
    }

    fn build_parsed_email(
        &self,
        parsed: &mail_parser::Message,
        uid: u32,
        uid_validity: Option<u32>,
    ) -> ParsedEmail {
        let sender = Self::extract_sender(parsed);
        let reply_to = Self::extract_reply_to(parsed);
        let references = Self::extract_references(parsed);
        let subject = Self::sanitize_subject(parsed.subject().unwrap_or("(no subject)"));
        let body_text = Self::extract_text(parsed);
        let content = format!("Subject: {}\n\n{}", subject, body_text);
        let msg_id = parsed
            .message_id()
            .map(|s| s.to_string())
            .unwrap_or_else(|| {
                self.stable_missing_message_id(parsed, uid, uid_validity, &sender, &body_text)
            });
        // The Date header carries the sender's UTC offset; apply it so the
        // timestamp is a real Unix time and not the sender's wall clock.
        let timestamp = parsed
            .date()
            .map(|d| {
                if d.is_valid() {
                    u64::try_from(d.to_timestamp()).unwrap_or(0)
                } else {
                    0
                }
            })
            .unwrap_or_else(|| {
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map(|d| d.as_secs())
                    .unwrap_or(0)
            });
        let attachments = self.extract_attachments(parsed);
        let original = QuotedOriginal {
            sender: Self::extract_sender_display(parsed),
            date: parsed.date().map(|d| d.to_rfc822()),
            text: truncate_chars(&unify_line_breaks(&body_text), QUOTE_MAX_CHARS),
        };
        ParsedEmail {
            automatic: Self::automatic_mail_reason(parsed),
            msg_id,
            sender,
            reply_to,
            references,
            subject,
            content,
            timestamp,
            attachments,
            original,
        }
    }

    fn stable_missing_message_id(
        &self,
        parsed: &mail_parser::Message,
        uid: u32,
        uid_validity: Option<u32>,
        sender: &str,
        body_text: &str,
    ) -> String {
        let mut hasher = Sha256::new();
        hasher.update(self.config.imap_host.as_bytes());
        hasher.update(b"\0");
        hasher.update(self.config.username.as_bytes());
        hasher.update(b"\0");
        hasher.update(self.config.imap_folder.as_bytes());

        if let Some(uid_validity) = uid_validity.filter(|_| uid != 0) {
            hasher.update(b"\0uidvalidity\0");
            hasher.update(uid_validity.to_be_bytes());
            hasher.update(b"\0uid\0");
            hasher.update(uid.to_be_bytes());
            let digest = hasher.finalize();
            return format!("email-imap-{}-{uid}", hex::encode(&digest[..16]));
        }

        hasher.update(b"\0content\0");
        hasher.update(sender.as_bytes());
        hasher.update(b"\0");
        if let Some(subject) = parsed.subject() {
            hasher.update(subject.as_bytes());
        }
        hasher.update(b"\0");
        if let Some(date) = parsed.date() {
            let date_key = format!(
                "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}",
                date.year, date.month, date.day, date.hour, date.minute, date.second
            );
            hasher.update(date_key.as_bytes());
        }
        hasher.update(b"\0");
        hasher.update(body_text.as_bytes());

        let digest = hasher.finalize();
        format!("email-fallback-{}", hex::encode(&digest[..16]))
    }

    /// Active-mode startup drain: fetch all UNSEEN messages using RFC822.
    /// RFC822 implicitly sets `\Seen` on every fetched message per RFC 3501.
    /// Only called when `observer_mode = false`.
    async fn fetch_unseen_active(
        &self,
        session: &mut ImapSession,
        uid_validity: Option<u32>,
    ) -> Result<Vec<ParsedEmail>> {
        let uids = session.uid_search("UNSEEN").await?;
        let mut uid_list: Vec<u32> = uids.into_iter().collect();
        if uid_list.is_empty() {
            return Ok(Vec::new());
        }
        uid_list.sort_unstable();

        let mut results = Vec::new();
        for chunk in uid_list.chunks(Self::MAX_FETCH_BATCH) {
            let uid_set: String = chunk
                .iter()
                .map(|u| u.to_string())
                .collect::<Vec<_>>()
                .join(",");
            // RFC822 implicitly sets \Seen — intentional in active (non-observer) mode.
            let messages = session.uid_fetch(&uid_set, "RFC822").await?;
            let messages: Vec<Fetch> = messages.try_collect().await?;
            for msg in messages {
                if let Some(body) = msg.body()
                    && let Some(parsed) = MessageParser::default().parse(body)
                {
                    results.push(self.build_parsed_email(
                        &parsed,
                        msg.uid.unwrap_or(0),
                        uid_validity,
                    ));
                }
            }
        }
        Ok(results)
    }

    /// Fetch messages with UID >= uid_threshold without changing server flags.
    /// Carry each server UID with its parsed message until dispatch can acknowledge it.
    async fn fetch_new<S>(
        &self,
        session: &mut async_imap::Session<S>,
        uid_threshold: u32,
        uid_validity: Option<u32>,
    ) -> Result<(Vec<(u32, Option<ParsedEmail>)>, u32)>
    where
        S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + std::fmt::Debug + Send,
    {
        let search = format!("UID {}:*", uid_threshold);
        let uids = session.uid_search(&search).await?;

        // uid_search("UID X:*") can return UIDs below X on some servers if no
        // message exists at X — filter to be safe.
        let mut uid_list: Vec<u32> = uids.into_iter().filter(|&u| u >= uid_threshold).collect();
        if uid_list.is_empty() {
            return Ok((Vec::new(), uid_threshold));
        }
        uid_list.sort_unstable();
        let new_threshold = uid_list.last().copied().unwrap_or(uid_threshold) + 1;

        ::zeroclaw_log::record!(
            DEBUG,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note),
            &format!("New message(s) arrived: {} uid(s)", uid_list.len())
        );

        let mut results = Vec::new();

        for chunk in uid_list.chunks(Self::MAX_FETCH_BATCH) {
            let uid_set: String = chunk
                .iter()
                .map(|u| u.to_string())
                .collect::<Vec<_>>()
                .join(",");

            // A later fetch or response-stream failure must leave every
            // undelivered message recoverable by the next UNSEEN drain.
            let messages = session.uid_fetch(&uid_set, "BODY.PEEK[]").await?;
            let messages: Vec<Fetch> = messages.try_collect().await?;

            for msg in messages {
                // Other clients' flag changes can arrive as unsolicited FETCH
                // responses. Only acknowledge bodies from this requested batch.
                let Some(body) = msg.body() else {
                    continue;
                };
                // UID FETCH responses must include their UID. Never guess which
                // mailbox message to acknowledge when a server omits it.
                let uid = msg
                    .uid
                    .filter(|uid| *uid != 0)
                    .context("IMAP fetch omitted a valid UID")?;
                if !chunk.contains(&uid) {
                    continue;
                }
                let email = MessageParser::default()
                    .parse(body)
                    .map(|parsed| self.build_parsed_email(&parsed, uid, uid_validity));
                results.push((uid, email));
            }
        }

        Ok((results, new_threshold))
    }

    /// Run the IDLE loop, returning when a new message arrives or timeout
    /// Note: IDLE consumes the session and returns it via done
    async fn wait_for_changes(
        &self,
        session: ImapSession,
    ) -> Result<(IdleWaitResult, ImapSession)> {
        let idle_timeout = Duration::from_secs(self.config.idle_timeout_secs);

        // Start IDLE mode - this consumes the session
        let mut idle = session.idle();
        idle.init().await?;

        ::zeroclaw_log::record!(
            DEBUG,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note),
            "Entering IMAP IDLE mode"
        );

        // wait() returns (future, stop_source) - we only need the future
        let (wait_future, _stop_source) = idle.wait();

        // Wait for server notification or timeout
        let result = timeout(idle_timeout, wait_future).await;

        match result {
            Ok(Ok(response)) => {
                ::zeroclaw_log::record!(
                    DEBUG,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note),
                    &format!("IDLE response: {:?}", response)
                );
                // Done with IDLE, return session to normal mode
                let session = idle.done().await?;
                let wait_result = match response {
                    IdleResponse::NewData(_) => IdleWaitResult::NewMail,
                    IdleResponse::Timeout => IdleWaitResult::Timeout,
                    IdleResponse::ManualInterrupt => IdleWaitResult::Interrupted,
                };
                Ok((wait_result, session))
            }
            Ok(Err(e)) => {
                // Try to clean up IDLE state
                let _ = idle.done().await;
                ::zeroclaw_log::record!(
                    ERROR,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                        .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                        .with_attrs(::serde_json::json!({
                            "phase": "idle_wait",
                            "error": format!("{}", e),
                        })),
                    "email: IDLE error"
                );
                Err(anyhow::Error::msg(format!("IDLE error: {}", e)))
            }
            Err(_) => {
                // Timeout - RFC 2177 recommends restarting IDLE every 29 minutes
                ::zeroclaw_log::record!(
                    DEBUG,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note),
                    "IDLE timeout reached, will re-establish"
                );
                let session = idle.done().await?;
                Ok((IdleWaitResult::Timeout, session))
            }
        }
    }

    async fn listen_with_reconnect(&self, tx: mpsc::Sender<ChannelMessage>) -> Result<()> {
        let mut backoff = Duration::from_secs(1);
        let max_backoff = Duration::from_secs(60);

        loop {
            match self.run_session(&tx).await {
                Ok(()) => {
                    // Clean exit (channel closed)
                    return Ok(());
                }
                Err(e) => {
                    ::zeroclaw_log::record!(
                        ERROR,
                        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                            .with_outcome(::zeroclaw_log::EventOutcome::Failure),
                        &format!(
                            "IMAP session error: {}. Reconnecting in {:?}...",
                            e, backoff
                        )
                    );
                    sleep(backoff).await;
                    // Exponential backoff with cap
                    backoff = std::cmp::min(backoff * 2, max_backoff);
                }
            }
        }
    }

    /// Run a single IMAP session. Probes server capabilities and dispatches
    /// to the IDLE or polling inner loop.
    async fn run_session(&self, tx: &mpsc::Sender<ChannelMessage>) -> Result<()> {
        let mut session = self.connect_imap().await?;
        let mailbox = session.select(&self.config.imap_folder).await?;
        let uid_validity = mailbox.uid_validity;

        let uid_threshold = if self.config.observer_mode {
            let threshold = mailbox.uid_next.unwrap_or(1);
            ::zeroclaw_log::record!(
                INFO,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note),
                &format!(
                    "Email channel observer mode: will only process messages with UID >= {} (no flag changes ever)",
                    threshold
                )
            );
            threshold
        } else {
            // Active mode: drain UNSEEN now, then watch for new arrivals.
            let unseen = self.fetch_unseen_active(&mut session, uid_validity).await?;
            let next_uid = mailbox.uid_next.unwrap_or(1);
            for email in unseen {
                if !self.dispatch_email(email, tx).await? {
                    return Ok(()); // channel closed before we even started listening
                }
            }
            next_uid
        };

        let has_idle = {
            let caps = session.capabilities().await?;
            caps.has_str("IDLE")
        };

        if has_idle {
            ::zeroclaw_log::record!(
                INFO,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note),
                &format!(
                    "Email channel listening on {} (IMAP IDLE, instant push, uid_threshold={})",
                    self.config.imap_folder, uid_threshold
                )
            );
            self.run_idle_inner(session, tx, uid_threshold, uid_validity)
                .await
        } else {
            let poll_interval = Duration::from_secs(self.config.poll_interval_secs);
            ::zeroclaw_log::record!(
                INFO,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note),
                &format!(
                    "Email channel listening on {} (IMAP polling, interval: {:?}, uid_threshold={})",
                    self.config.imap_folder, poll_interval, uid_threshold
                )
            );
            self.run_poll_inner(session, tx, poll_interval, uid_threshold, uid_validity)
                .await
        }
    }

    /// IDLE-based wait loop. Consumes and returns the session across IDLE round trips.
    async fn run_idle_inner(
        &self,
        mut session: ImapSession,
        tx: &mpsc::Sender<ChannelMessage>,
        mut uid_threshold: u32,
        uid_validity: Option<u32>,
    ) -> Result<()> {
        loop {
            // Check before every IDLE: mail that arrived since the last search
            // (including during startup) does not wake an IDLE started later.
            uid_threshold = self
                .process_new(&mut session, tx, uid_threshold, uid_validity)
                .await?;
            match self.wait_for_changes(session).await {
                Ok((IdleWaitResult::NewMail, returned_session)) => {
                    ::zeroclaw_log::record!(
                        DEBUG,
                        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note),
                        "New mail notification received"
                    );
                    session = returned_session;
                }
                Ok((IdleWaitResult::Timeout, returned_session)) => {
                    session = returned_session;
                }
                Ok((IdleWaitResult::Interrupted, _)) => {
                    ::zeroclaw_log::record!(
                        INFO,
                        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note),
                        "IDLE interrupted, exiting"
                    );
                    return Ok(());
                }
                Err(e) => return Err(e),
            }
        }
    }

    /// Polling-based wait loop. Used when the server does not advertise IDLE.
    async fn run_poll_inner(
        &self,
        mut session: ImapSession,
        tx: &mpsc::Sender<ChannelMessage>,
        poll_interval: Duration,
        mut uid_threshold: u32,
        uid_validity: Option<u32>,
    ) -> Result<()> {
        loop {
            sleep(poll_interval).await;
            session.noop().await?;
            uid_threshold = self
                .process_new(&mut session, tx, uid_threshold, uid_validity)
                .await?;
        }
    }

    /// Send one parsed email to the runtime channel if sender is allowed and not already seen.
    /// Returns false if the channel is closed (caller should stop).
    async fn dispatch_email(
        &self,
        email: ParsedEmail,
        tx: &mpsc::Sender<ChannelMessage>,
    ) -> Result<bool> {
        if let Some(reason) = email.automatic {
            ::zeroclaw_log::record!(
                INFO,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Skip)
                    .with_attrs(::serde_json::json!({
                        "channel": "email",
                        "alias": self.alias,
                        "sender": email.sender,
                        "reason": reason,
                    })),
                "Ignoring automatic email (RFC 3834)"
            );
            return Ok(true);
        }
        if !self.is_sender_allowed(&email.sender) {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                    .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                    .with_attrs(::serde_json::json!({
                        "channel": "email",
                        "alias": self.alias,
                        "sender": email.sender,
                        "reason": "not_allowlisted",
                    })),
                &format!("Blocked email from {}", email.sender)
            );
            return Ok(true);
        }
        let is_new = {
            let mut seen = self.seen_messages.lock().await;
            seen.insert(email.msg_id.clone())
        };
        if !is_new {
            return Ok(true);
        }
        let mut content = email.content;
        let mut attachments = email.attachments;
        if let Some(workspace_dir) = self.workspace_dir.as_deref() {
            for line in save_inbound_documents(workspace_dir, &email.msg_id, &mut attachments).await
            {
                content.push('\n');
                content.push_str(&line);
            }
        }
        let reply_target = match email.reply_to.as_ref() {
            Some(reply_to) if self.is_sender_allowed(reply_to) => reply_to.clone(),
            Some(_) => {
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                        .with_outcome(::zeroclaw_log::EventOutcome::Unknown),
                    "Ignoring email Reply-To because the destination is not allowlisted"
                );
                email.sender.clone()
            }
            None => email.sender.clone(),
        };
        if self.config.quote_original {
            self.remember_inbound(email.msg_id.clone(), email.original);
        }
        let msg = ChannelMessage {
            id: email.msg_id,
            reply_target,
            sender: email.sender,
            content,
            channel: "email".to_string(),
            channel_alias: Some(self.alias.clone()),
            timestamp: email.timestamp,
            thread_ts: None,
            interruption_scope_id: None,
            attachments,
            subject: Some(email.subject),
            references: email.references,

            ..Default::default()
        };
        Ok(tx.send(msg).await.is_ok())
    }

    /// Process newly arrived messages (UID >= uid_threshold). Returns updated threshold.
    ///
    /// Searches again after every batch until nothing new is found. A message
    /// that lands while a batch is fetched is announced by an `EXISTS` that
    /// arrives outside IDLE and never wakes the next IDLE, so without the
    /// re-check it would wait for the IDLE timeout.
    ///
    /// Active mode acknowledges evaluated messages only after dispatch accepts them;
    /// this is queue acceptance, not confirmation that an agent has sent a reply.
    async fn process_new<S>(
        &self,
        session: &mut async_imap::Session<S>,
        tx: &mpsc::Sender<ChannelMessage>,
        mut uid_threshold: u32,
        uid_validity: Option<u32>,
    ) -> Result<u32>
    where
        S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + std::fmt::Debug + Send,
    {
        loop {
            let (messages, new_threshold) =
                self.fetch_new(session, uid_threshold, uid_validity).await?;
            if new_threshold == uid_threshold {
                return Ok(uid_threshold);
            }

            for (uid, email) in messages {
                if let Some(email) = email
                    && !self.dispatch_email(email, tx).await?
                {
                    return Ok(new_threshold); // channel closed
                }
                if !self.config.observer_mode {
                    // Rejected, duplicate, or unparseable mail has also been
                    // evaluated. A failed STORE propagates; existing in-memory
                    // dedupe prevents a second dispatch while the process lives.
                    // Check the tagged completion explicitly: async-imap's streamed
                    // uid_store API discards NO/BAD completion status.
                    session
                        .run_command_and_check_ok(format!("UID STORE {uid} +FLAGS.SILENT (\\Seen)"))
                        .await?;
                }
            }
            uid_threshold = new_threshold;
        }
    }

    fn smtp_credentials(&self) -> Credentials {
        let user = non_blank_value(self.config.smtp_username.as_deref())
            .unwrap_or(&self.config.username)
            .to_owned();
        let pass = non_blank_value(self.config.smtp_password.as_deref())
            .unwrap_or(&self.config.password)
            .to_owned();
        Credentials::new(user, pass)
    }

    fn create_smtp_transport(&self) -> Result<SmtpTransport> {
        let host = non_blank_value(self.config.smtp_host.as_deref())
            .context("smtp_host is not configured for this email channel")?;
        // Same TLS setup as `SmtpTransport::starttls_relay` / `relay`,
        // plus the configured private CA roots.
        let tls = if self.config.smtp_starttls {
            Tls::Required(self.smtp_tls_parameters(host)?)
        } else if self.config.smtp_tls {
            Tls::Wrapper(self.smtp_tls_parameters(host)?)
        } else {
            Tls::None
        };
        Ok(SmtpTransport::builder_dangerous(host)
            .port(self.config.smtp_port)
            .tls(tls)
            .credentials(self.smtp_credentials())
            .build())
    }

    /// TLS parameters for SMTP: lettre's default roots plus the certificates
    /// in `tls_ca_cert_path`.
    fn smtp_tls_parameters(&self, host: &str) -> Result<TlsParameters> {
        let mut builder = TlsParameters::builder(host.to_owned());
        for cert in tls_ca_certs(&self.config)? {
            builder = builder.add_root_certificate(Certificate::from_der(cert.to_vec())?);
        }
        Ok(builder.build()?)
    }

    fn remember_inbound(&self, msg_id: String, original: QuotedOriginal) {
        if let Ok(mut recent) = self.recent_inbound.lock() {
            recent.insert(msg_id, original);
        }
    }

    /// The received message a reply answers, when quoting is on and the
    /// message is still remembered.
    fn original_for(&self, message: &SendMessage) -> Option<QuotedOriginal> {
        if !self.config.quote_original {
            return None;
        }
        let reply_id = message.in_reply_to.as_deref()?;
        self.recent_inbound.lock().ok()?.get(reply_id).cloned()
    }

    /// The attribution line that introduces a quoted original.
    fn attribution(original: &QuotedOriginal) -> String {
        match &original.date {
            Some(date) => format!("On {date}, {} wrote:", original.sender),
            None => format!("{} wrote:", original.sender),
        }
    }

    /// The plain-text body of an outbound message: the agent's text,
    /// followed by the quoted original when there is one.
    fn compose_plain(body: &str, original: Option<&QuotedOriginal>) -> String {
        let Some(original) = original else {
            return body.to_string();
        };
        let quoted_lines: String = original
            .text
            .lines()
            .map(|line| {
                if line.is_empty() {
                    ">\n".to_string()
                } else {
                    format!("> {line}\n")
                }
            })
            .collect();
        format!(
            "{}\n\n{}\n{quoted_lines}",
            body.trim_end(),
            Self::attribution(original)
        )
    }

    /// The HTML body of an outbound message: the rendered agent text,
    /// followed by the quoted original when there is one. Only built when
    /// the channel sends an HTML part.
    fn compose_html(
        body: &str,
        original: Option<&QuotedOriginal>,
        image_domains: &[String],
    ) -> String {
        let html_body = markdown_to_html(body, image_domains);
        let Some(original) = original else {
            return html_body;
        };
        format!(
            "{html_body}<br>\n<div>{}</div>\n<blockquote style=\"margin:0 0 0 .8ex;\
             border-left:1px solid #ccc;padding-left:1ex\">{}</blockquote>\n",
            escape_html(&Self::attribution(original)),
            escape_html(&original.text).replace('\n', "<br>\n"),
        )
    }

    #[cfg(test)]
    fn compose_bodies(body: &str, original: Option<&QuotedOriginal>) -> (String, String) {
        (
            Self::compose_plain(body, original),
            Self::compose_html(body, original, &[]),
        )
    }

    /// Build the outbound `lettre` message for a `SendMessage`, including
    /// subject/body derivation, attachments, and reply threading headers
    /// (`In-Reply-To` / `References`). Pure and side-effect free so it can be
    /// tested without a live SMTP transport. `pub(crate)` so orchestrator
    /// boundary tests can assert the serialized wire form of replies built
    /// from inbound channel messages.
    pub(crate) fn build_email_message(&self, message: &SendMessage) -> Result<Message> {
        // Use explicit subject if provided, otherwise fall back to legacy parsing or default
        let default_subject = self.config.default_subject.as_str();
        let (subject, body) = if let Some(ref subj) = message.subject {
            (subj.as_str(), message.content.as_str())
        } else if let Some(headed) = message.content.strip_prefix("Subject: ") {
            if let Some((subject, body)) = headed.split_once('\n') {
                (subject, body.trim())
            } else {
                (default_subject, message.content.as_str())
            }
        } else {
            (default_subject, message.content.as_str())
        };

        let mut subject_to_use = sanitize_header_value(subject);
        if subject_to_use.is_empty() {
            subject_to_use = sanitize_header_value(default_subject);
        }

        let mut builder = Message::builder()
            .from(
                non_blank_value(self.config.from_address.as_deref())
                    .context("from_address is not configured for this email channel")?
                    .parse()?,
            )
            .to(message.recipient.parse()?)
            .subject(subject_to_use);
        if let Some(ref reply_id) = message.in_reply_to
            && !is_synthetic_email_message_id(reply_id)
            && let Some(wrapped) = angle_wrap_message_id(reply_id)
        {
            builder = builder.in_reply_to(wrapped);
        }
        let references: Vec<String> = message
            .references
            .iter()
            .filter(|id| !is_synthetic_email_message_id(id))
            .filter_map(|id| angle_wrap_message_id(id))
            .collect();
        if !references.is_empty() {
            builder = builder.references(references.join(" "));
        }
        let att_parts = build_attachment_parts(&message.attachments);
        let original = self.original_for(message);
        let plain_body = Self::compose_plain(body, original.as_ref());

        let email = if self.config.html_body {
            let image_domains = (self.html_image_domains)();
            let html_body = Self::compose_html(body, original.as_ref(), &image_domains);
            let alt = MultiPart::alternative()
                .singlepart(SinglePart::plain(plain_body))
                .singlepart(SinglePart::html(html_body));
            if att_parts.is_empty() {
                builder.multipart(alt)?
            } else {
                let mut mixed = MultiPart::mixed().multipart(alt);
                for part in att_parts {
                    mixed = mixed.singlepart(part);
                }
                builder.multipart(mixed)?
            }
        } else {
            let plain = SinglePart::plain(plain_body);
            if att_parts.is_empty() {
                builder.singlepart(plain)?
            } else {
                let mut mixed = MultiPart::mixed().singlepart(plain);
                for part in att_parts {
                    mixed = mixed.singlepart(part);
                }
                builder.multipart(mixed)?
            }
        };

        Ok(email)
    }
}

/// Internal struct for parsed email data
struct ParsedEmail {
    /// Set for automatic mail (see `automatic_mail_reason`), which is dropped.
    automatic: Option<&'static str>,
    msg_id: String,
    sender: String,
    reply_to: Option<String>,
    references: Vec<String>,
    subject: String,
    content: String,
    timestamp: u64,
    attachments: Vec<zeroclaw_api::media::MediaAttachment>,
    original: QuotedOriginal,
}

/// How many received messages are kept for quoting replies.
const QUOTE_CACHE_CAPACITY: usize = 256;
/// The longest original text a reply quotes, in characters.
const QUOTE_MAX_CHARS: usize = 20_000;

/// What a reply needs to quote the message it answers.
#[derive(Clone, Debug, PartialEq, Eq)]
struct QuotedOriginal {
    sender: String,
    date: Option<String>,
    text: String,
}

/// Received messages by Message-ID; past the capacity the oldest is dropped.
#[derive(Default)]
struct RecentInbound {
    order: VecDeque<String>,
    by_id: HashMap<String, QuotedOriginal>,
}

impl RecentInbound {
    fn insert(&mut self, msg_id: String, original: QuotedOriginal) {
        if self.by_id.insert(msg_id.clone(), original).is_none() {
            self.order.push_back(msg_id);
        }
        while self.order.len() > QUOTE_CACHE_CAPACITY {
            if let Some(oldest) = self.order.pop_front() {
                self.by_id.remove(&oldest);
            }
        }
    }

    fn get(&self, msg_id: &str) -> Option<&QuotedOriginal> {
        self.by_id.get(msg_id)
    }
}

/// `text` on one line: each run of control characters and whitespace becomes
/// a single space.
fn one_line(text: &str) -> String {
    text.split(|c: char| c.is_control() || c.is_whitespace())
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

/// Every line break as `\n`: `\r\n` and a bare `\r` included, so each quoted
/// line gets its `>` whichever break the sender used.
fn unify_line_breaks(text: &str) -> String {
    text.replace("\r\n", "\n").replace('\r', "\n")
}

fn truncate_chars(text: &str, max: usize) -> String {
    match text.char_indices().nth(max) {
        Some(_) => format!("{}\n[…]", text.chars().take(max).collect::<String>()),
        None => text.to_string(),
    }
}

fn escape_html(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

/// Result from waiting on IDLE
enum IdleWaitResult {
    NewMail,
    Timeout,
    Interrupted,
}

impl ::zeroclaw_api::attribution::Attributable for EmailChannel {
    fn role(&self) -> ::zeroclaw_api::attribution::Role {
        ::zeroclaw_api::attribution::Role::Channel(::zeroclaw_api::attribution::ChannelKind::Email)
    }
    fn alias(&self) -> &str {
        &self.alias
    }
}

/// Render the agent's Markdown as the HTML part of an outbound message.
///
/// Markdown lets raw HTML through, and the agent's text can be steered by the
/// mail it answers, so the HTML part is built from Markdown structure only:
/// - Raw inline HTML is dropped (the text between tags stays); `<br>` becomes
///   a line break. A raw HTML block is shown as text, never as markup.
/// - An image is kept only when its source is an inline attachment (`cid:`)
///   or an `https` URL on `image_domains`; any other image is reduced to its
///   alt text. A remote image is fetched by the reader's mail client, so an
///   arbitrary one could carry data out in its URL.
/// - A link is kept only for `http`, `https`, `mailto` and `tel`; any other
///   target is reduced to the link text.
fn markdown_to_html(md: &str, image_domains: &[String]) -> String {
    let mut options = Options::empty();
    options.insert(Options::ENABLE_TABLES);
    options.insert(Options::ENABLE_STRIKETHROUGH);
    let mut dropping_image = false;
    let mut dropped_links: Vec<bool> = Vec::new();
    let events = Parser::new_ext(md, options).filter_map(|event| match event {
        Event::InlineHtml(raw) if is_line_break_tag(&raw) => Some(Event::HardBreak),
        Event::InlineHtml(_) => None,
        Event::Html(raw) => Some(Event::Text(raw)),
        Event::Start(Tag::Image { ref dest_url, .. }) => {
            if image_source_allowed(dest_url, image_domains) {
                Some(event)
            } else {
                dropping_image = true;
                None
            }
        }
        Event::End(TagEnd::Image) if dropping_image => {
            dropping_image = false;
            None
        }
        Event::Start(Tag::Link {
            link_type,
            ref dest_url,
            ..
        }) => {
            // An email autolink carries the bare address; the writer adds `mailto:`.
            let allowed = link_type == LinkType::Email || link_target_allowed(dest_url);
            dropped_links.push(!allowed);
            allowed.then_some(event)
        }
        Event::End(TagEnd::Link) => {
            if dropped_links.pop().unwrap_or(false) {
                None
            } else {
                Some(event)
            }
        }
        other => Some(other),
    });
    let mut html_output = String::new();
    html::push_html(&mut html_output, events);
    html_output
}

/// The keyword of a structured header value, lowercased: RFC 822 comments
/// (nested, with quoted pairs) and whitespace removed, parameters after the
/// first `;` dropped. `"No (by hand) ; x=1"` gives `"no"`.
fn header_keyword(value: &str) -> String {
    let mut keyword = String::new();
    let mut depth = 0u32;
    let mut escaped = false;
    for c in value.chars() {
        if depth > 0 {
            match c {
                _ if escaped => escaped = false,
                '\\' => escaped = true,
                '(' => depth += 1,
                ')' => depth -= 1,
                _ => {}
            }
        } else if c == '(' {
            depth = 1;
        } else if c == ';' {
            break;
        } else if !c.is_whitespace() {
            keyword.push(c.to_ascii_lowercase());
        }
    }
    keyword
}

fn is_line_break_tag(raw: &str) -> bool {
    let tag: String = raw
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect::<String>()
        .to_ascii_lowercase();
    matches!(tag.as_str(), "<br>" | "<br/>")
}

/// Whether an image source may appear in the HTML part: an inline attachment
/// (`cid:`), or an `https` URL whose host is one of `domains` or below one.
fn image_source_allowed(src: &str, domains: &[String]) -> bool {
    let src = src.trim();
    if src
        .get(..4)
        .is_some_and(|scheme| scheme.eq_ignore_ascii_case("cid:"))
    {
        return true;
    }
    let Ok(url) = url::Url::parse(src) else {
        return false;
    };
    if url.scheme() != "https" {
        return false;
    }
    let Some(host) = url.host_str().map(str::to_ascii_lowercase) else {
        return false;
    };
    domains.iter().any(|domain| {
        let domain = domain.trim().trim_start_matches('.').to_ascii_lowercase();
        !domain.is_empty() && (host == domain || host.ends_with(&format!(".{domain}")))
    })
}

fn link_target_allowed(target: &str) -> bool {
    url::Url::parse(target.trim())
        .is_ok_and(|url| matches!(url.scheme(), "http" | "https" | "mailto" | "tel"))
}

/// Longest readable message-id prefix kept in a saved file's name.
const SAVED_STEM_MAX_CHARS: usize = 40;

/// Longest saved file name in bytes, the common filesystem limit.
const SAVED_NAME_MAX_BYTES: usize = 255;

/// Saves every attachment that is neither image nor audio as
/// `<workspace>/email_files/<id>_<n>_<name>` and marks it as a document, so
/// the agent keeps a path to the original after the turn. Returns one
/// `[Document: <name>] <path>` line per saved file. Images and audio stay
/// unmarked and go through the media pipeline as before.
///
/// Best effort: a file that cannot be written keeps `marker: None`; a text
/// part that could not be saved is dropped, as it was before files were saved.
async fn save_inbound_documents(
    workspace_dir: &Path,
    msg_id: &str,
    attachments: &mut Vec<zeroclaw_api::media::MediaAttachment>,
) -> Vec<String> {
    use zeroclaw_api::media::{MarkerKind, MediaKind, RenderedMarker};

    let is_document = |a: &zeroclaw_api::media::MediaAttachment| {
        !matches!(a.kind(), MediaKind::Image | MediaKind::Audio)
    };
    let mut lines = Vec::new();
    if attachments.iter().any(is_document) {
        match email_files_dir(workspace_dir).await {
            Ok(save_dir) => {
                let id = safe_file_stem(msg_id);
                for (n, attachment) in attachments.iter_mut().enumerate() {
                    if !is_document(attachment) {
                        continue;
                    }
                    let prefix = format!("{id}_{n}");
                    let (path, name) = match write_new_file(
                        &save_dir,
                        &prefix,
                        &attachment.file_name,
                        &attachment.data,
                    )
                    .await
                    {
                        Ok(saved) => saved,
                        Err(e) => {
                            warn_save_failed(&e, "failed to save email attachment");
                            continue;
                        }
                    };
                    let target = path.display().to_string();
                    lines.push(format!("[Document: {name}] {target}"));
                    attachment.marker = Some(RenderedMarker {
                        target,
                        kind: MarkerKind::Document,
                    });
                }
            }
            Err(e) => warn_save_failed(&e, "failed to prepare email_files directory"),
        }
    }
    attachments.retain(|a| {
        a.marker.is_some()
            || !a
                .mime_type
                .as_deref()
                .is_some_and(|m| m.starts_with("text/"))
    });
    lines
}

/// Creates `<workspace>/email_files` and returns its canonical path, refusing
/// one that resolves outside the workspace (e.g. through a symlink).
async fn email_files_dir(workspace_dir: &Path) -> std::io::Result<PathBuf> {
    let save_dir = workspace_dir.join("email_files");
    tokio::fs::create_dir_all(&save_dir).await?;
    let workspace_root = tokio::fs::canonicalize(workspace_dir).await?;
    let save_dir = tokio::fs::canonicalize(&save_dir).await?;
    if !save_dir.starts_with(&workspace_root) {
        return Err(std::io::Error::other(
            "email_files directory resolves outside the workspace",
        ));
    }
    Ok(save_dir)
}

fn warn_save_failed(error: &std::io::Error, what: &str) {
    ::zeroclaw_log::record!(
        WARN,
        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Save)
            .with_outcome(::zeroclaw_log::EventOutcome::Failure)
            .with_attrs(::serde_json::json!({
                "error": zeroclaw_runtime::security::scrub(&error.to_string()),
            })),
        what
    );
}

/// Writes `data` to a new file `<prefix>_<name>` in `dir`, never replacing an
/// existing file: on a name clash it retries with `-1`, `-2`, ... appended to
/// the prefix. The whole name fits in [`SAVED_NAME_MAX_BYTES`]. Returns the
/// path and the sanitized attachment name.
async fn write_new_file(
    dir: &Path,
    prefix: &str,
    file_name: &str,
    data: &[u8],
) -> std::io::Result<(PathBuf, String)> {
    use tokio::io::AsyncWriteExt;

    for attempt in 0..100u32 {
        let prefix = if attempt == 0 {
            prefix.to_string()
        } else {
            format!("{prefix}-{attempt}")
        };
        let name = safe_file_name(file_name, SAVED_NAME_MAX_BYTES - prefix.len() - 1);
        let path = dir.join(format!("{prefix}_{name}"));
        let mut file = match tokio::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
            .await
        {
            Ok(file) => file,
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        };
        let written = async {
            file.write_all(data).await?;
            file.flush().await
        }
        .await;
        if let Err(e) = written {
            drop(file);
            let _ = tokio::fs::remove_file(&path).await;
            return Err(e);
        }
        return Ok((path, name));
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::AlreadyExists,
        "no free file name for the email attachment",
    ))
}

/// A message id reduced to a short ASCII prefix (letters, digits, `-`, `_`)
/// plus a hash of the full id, so ids that sanitize alike stay apart.
fn safe_file_stem(msg_id: &str) -> String {
    let prefix: String = msg_id
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
        .take(SAVED_STEM_MAX_CHARS)
        .collect();
    let prefix = if prefix.is_empty() { "email" } else { &prefix };
    let digest = Sha256::digest(msg_id.as_bytes());
    format!("{prefix}-{}", hex::encode(&digest[..8]))
}

/// A sender-supplied file name with no path separators, control characters
/// or leading dots, at most `max_bytes` long without splitting a character,
/// keeping a short extension when it has to be shortened.
fn safe_file_name(file_name: &str, max_bytes: usize) -> String {
    let base = file_name.rsplit(['/', '\\']).next().unwrap_or_default();
    let cleaned: String = base
        .chars()
        .map(|c| if c.is_control() { '_' } else { c })
        .collect();
    let cleaned = cleaned.trim().trim_start_matches('.');
    if cleaned.is_empty() {
        return "attachment".to_string();
    }
    if cleaned.len() <= max_bytes {
        return cleaned.to_string();
    }
    let ext = Path::new(cleaned)
        .extension()
        .and_then(|e| e.to_str())
        .filter(|e| e.len() <= 10 && e.len() < max_bytes)
        .map(|e| format!(".{e}"))
        .unwrap_or_default();
    let mut keep = max_bytes - ext.len();
    while !cleaned.is_char_boundary(keep) {
        keep -= 1;
    }
    format!("{}{ext}", cleaned.split_at(keep).0)
}

/// Treat a blank configured value as unset. Credentials, relay host and From
/// identity all use this so a legacy `field = ""` behaves like an omitted
/// field instead of pointing at an empty host or address.
fn non_blank_value(value: Option<&str>) -> Option<&str> {
    value.filter(|value| !value.trim().is_empty())
}

fn is_synthetic_email_message_id(value: &str) -> bool {
    value.starts_with("email-imap-") || value.starts_with("email-fallback-")
}

/// Sanitize an unstructured header value (like Subject) to prevent CRLF injection.
/// Replaces newlines and carriage returns with spaces, collapses whitespace,
/// and strips non-tab control characters.
fn sanitize_header_value(val: &str) -> String {
    let replaced: String = val
        .chars()
        .map(|c| if c == '\r' || c == '\n' { ' ' } else { c })
        .filter(|c| !c.is_control() || *c == '\t')
        .collect();
    let mut words = replaced.split_whitespace();
    let mut result = String::new();
    if let Some(first) = words.next() {
        result.push_str(first);
        for word in words {
            result.push(' ');
            result.push_str(word);
        }
    }
    result
}

/// Wrap a bare message-id in RFC 5322 angle brackets for `In-Reply-To` /
/// `References` headers. Strips control characters, newlines, and whitespace
/// to prevent SMTP header injection attacks. Returns None if the message id is empty.
fn angle_wrap_message_id(id: &str) -> Option<String> {
    let sanitized: String = id
        .chars()
        .filter(|c| !c.is_control() && !c.is_whitespace())
        .collect();
    let trimmed = sanitized.trim_matches(|c| c == '<' || c == '>');
    let clean: String = trimmed.chars().filter(|c| *c != '<' && *c != '>').collect();
    if clean.is_empty() {
        None
    } else {
        Some(format!("<{clean}>"))
    }
}

#[async_trait]

impl Channel for EmailChannel {
    async fn start_typing(&self, _recipient: &str) -> anyhow::Result<()> {
        // Email has no typing-indicator concept.
        Ok(())
    }

    async fn stop_typing(&self, _recipient: &str) -> anyhow::Result<()> {
        // Email has no typing-indicator concept.
        Ok(())
    }

    fn name(&self) -> &str {
        "email"
    }

    /// Outbound attachments become MIME parts of the sent message, so a
    /// mailbox that cannot send takes none, and `send_via` refuses before
    /// reading any file for it.
    fn supports_outbound_attachments(&self) -> bool {
        self.supports_outbound_send()
    }

    /// Inbound-only email (no `smtp_host`/`from_address`) cannot deliver
    /// anything, so surfaces that must actually deliver — SOP approval routes,
    /// no-reply notices, escalations, text polls — refuse it up front instead
    /// of failing at send time.
    fn supports_outbound_send(&self) -> bool {
        self.config.outbound_smtp_configured()
    }

    async fn send(&self, message: &SendMessage) -> Result<()> {
        if !self.config.outbound_smtp_configured() {
            anyhow::bail!(
                "channels.email.{}: outbound email is disabled because smtp_host and \
                 from_address are not both configured; set both to enable sending",
                self.alias
            );
        }
        let email = self.build_email_message(message)?;
        let transport = self.create_smtp_transport()?;
        tokio::task::spawn_blocking(move || transport.send(&email))
            .await
            .context("SMTP send worker failed")??;
        ::zeroclaw_log::record!(
            INFO,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note),
            &format!(
                "Email sent to {} ({} attachments)",
                message.recipient,
                message.attachments.len()
            )
        );
        Ok(())
    }

    async fn listen(&self, tx: mpsc::Sender<ChannelMessage>) -> Result<()> {
        if !self.config.outbound_smtp_configured() {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_outcome(::zeroclaw_log::EventOutcome::Unknown),
                "Email channel is inbound-only: smtp_host/from_address are not configured, \
                 so outbound sends will be refused. IMAP reading and flag updates stay active."
            );
        }
        ::zeroclaw_log::record!(
            INFO,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note),
            &format!(
                "Starting email channel on {} (IDLE preferred, polling fallback)",
                self.config.imap_folder
            )
        );
        self.listen_with_reconnect(tx).await
    }

    async fn health_check(&self) -> bool {
        // Fully async health check - attempt IMAP connection
        match timeout(Duration::from_secs(10), self.connect_imap()).await {
            Ok(Ok(mut session)) => {
                // Try to logout cleanly
                let _ = session.logout().await;
                true
            }
            Ok(Err(e)) => {
                ::zeroclaw_log::record!(
                    DEBUG,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note),
                    &format!("Health check failed: {}", e)
                );
                false
            }
            Err(_) => {
                ::zeroclaw_log::record!(
                    DEBUG,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note),
                    "Health check timed out"
                );
                false
            }
        }
    }
}

fn build_attachment_parts(attachments: &[zeroclaw_api::media::MediaAttachment]) -> Vec<SinglePart> {
    attachments
        .iter()
        .map(|attachment| {
            let content_type = attachment
                .mime_type
                .as_deref()
                .and_then(|mime| ContentType::parse(mime).ok())
                .unwrap_or_else(|| {
                    ContentType::parse("application/octet-stream").expect("hardcoded MIME type")
                });
            let name = std::path::Path::new(&attachment.file_name)
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or(&attachment.file_name)
                .to_string();
            Attachment::new(name).body(attachment.data.clone(), content_type)
        })
        .collect()
}

/// Build the SASL XOAUTH2 initial client response for IMAP `AUTHENTICATE`.
/// Format per the XOAUTH2 spec: `user=<user>^Aauth=Bearer <token>^A^A`,
/// where `^A` is the `0x01` control byte. The transport base64-encodes this.
fn xoauth2_sasl_response(user: &str, token: &str) -> String {
    format!("user={user}\x01auth=Bearer {token}\x01\x01")
}

#[cfg(test)]
mod tests {
    use super::xoauth2_sasl_response;

    #[test]
    fn xoauth2_sasl_response_matches_spec() {
        let got = xoauth2_sasl_response("alice@example.com", "ya29.TOKEN");
        assert_eq!(
            got,
            "user=alice@example.com\x01auth=Bearer ya29.TOKEN\x01\x01"
        );
        // Exactly three 0x01 separators, none trailing beyond the spec.
        assert_eq!(got.matches('\x01').count(), 3);
        assert!(got.starts_with("user="));
        assert!(got.ends_with("\x01\x01"));
    }

    #[test]
    fn sanitize_subject_strips_reserved_sop_prefix() {
        let forged = "zeroclaw:sop-event:git.main:pull_request.opened";
        let cleaned = super::EmailChannel::sanitize_subject(forged);
        assert!(
            !cleaned.starts_with(zeroclaw_api::channel::CHANNEL_SOP_SUBJECT_PREFIX),
            "reserved prefix must be stripped, got: {cleaned}"
        );
        assert_eq!(cleaned, "git.main:pull_request.opened");
    }

    #[test]
    fn sanitize_subject_strips_prefix_hidden_behind_control_chars() {
        for forged in [
            "\x01zeroclaw:sop-event:git.main:pull_request.opened",
            "  \r\nzeroclaw:sop-event:x",
            "zeroclaw:sop-event: zeroclaw:sop-event:x",
        ] {
            let cleaned = super::EmailChannel::sanitize_subject(forged);
            assert!(
                !cleaned.starts_with(zeroclaw_api::channel::CHANNEL_SOP_SUBJECT_PREFIX),
                "reserved prefix must be stripped from {forged:?}, got: {cleaned}"
            );
            assert!(!cleaned.chars().any(char::is_control));
        }
    }

    #[test]
    fn sanitize_subject_leaves_ordinary_subjects_untouched() {
        let ordinary = "Re: Weekly report";
        assert_eq!(super::EmailChannel::sanitize_subject(ordinary), ordinary);
    }

    #[test]
    fn observer_mode_defaults_off() {
        // observer_mode is opt-in: default false keeps the normal flag-changing
        // read path; only when explicitly enabled does the channel switch to
        // the uid-threshold, BODY.PEEK, zero-flag-change behavior.
        assert!(!super::EmailConfig::default().observer_mode);
    }

    #[derive(Clone, Copy)]
    enum ImapFailure {
        None,
        SecondFetch,
        PartialFetch,
        FirstStore,
        UnsolicitedFlags,
    }

    struct ImapMailbox {
        unseen: HashSet<u32>,
        commands: Vec<String>,
        queued_at_store: Vec<usize>,
    }

    /// The server owns UID/Seen state. RFC822 fetches mutate it before sending
    /// literals, while PEEK fetches cannot consume mail on a broken response.
    async fn live_mail_session(
        uids: &[u32],
        failure: ImapFailure,
        tx: mpsc::Sender<ChannelMessage>,
    ) -> (
        async_imap::Session<tokio::io::DuplexStream>,
        Arc<std::sync::Mutex<ImapMailbox>>,
        tokio::task::JoinHandle<()>,
    ) {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

        let state = Arc::new(std::sync::Mutex::new(ImapMailbox {
            unseen: uids.iter().copied().collect(),
            commands: Vec::new(),
            queued_at_store: Vec::new(),
        }));
        let mailbox = state.clone();
        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let task = zeroclaw_spawn::spawn!(async move {
            let (read, mut write) = tokio::io::split(server_io);
            let mut lines = BufReader::new(read).lines();
            let mut fetches = 0;
            let mut stores = 0;
            while let Some(line) = lines.next_line().await.unwrap() {
                let (tag, command) = line.split_once(' ').unwrap();
                mailbox.lock().unwrap().commands.push(command.to_string());
                let mut reply = String::new();
                if let Some(range) = command.strip_prefix("UID SEARCH UID ") {
                    let threshold: u32 = range.trim_end_matches(":*").parse().unwrap();
                    let mut hits: Vec<u32> = mailbox
                        .lock()
                        .unwrap()
                        .unseen
                        .iter()
                        .copied()
                        .filter(|uid| *uid >= threshold)
                        .collect();
                    hits.sort_unstable();
                    reply.push_str(&format!(
                        "* SEARCH {}\r\n",
                        hits.iter()
                            .map(u32::to_string)
                            .collect::<Vec<_>>()
                            .join(" ")
                    ));
                } else if let Some(rest) = command.strip_prefix("UID FETCH ") {
                    fetches += 1;
                    if matches!(failure, ImapFailure::UnsolicitedFlags) {
                        reply.push_str("* 99 FETCH (FLAGS (\\Flagged))\r\n");
                        reply.push_str("* 99 FETCH (UID 99 FLAGS (\\Flagged))\r\n");
                    }
                    if matches!(failure, ImapFailure::SecondFetch) && fetches == 2 {
                        write
                            .write_all(b"* 11 FETCH (UID 11 BODY[] {100}\r\nfr")
                            .await
                            .unwrap();
                        write.shutdown().await.unwrap();
                        return;
                    }
                    let (uid_set, item) = rest.split_once(' ').unwrap();
                    let uids: Vec<u32> =
                        uid_set.split(',').map(|uid| uid.parse().unwrap()).collect();
                    if item.contains("RFC822") {
                        let mut mailbox = mailbox.lock().unwrap();
                        for uid in &uids {
                            mailbox.unseen.remove(uid);
                        }
                    } else {
                        assert_eq!(item, "BODY.PEEK[]");
                    }
                    for uid in uids {
                        let raw = format!(
                            "From: sender@example.invalid\r\nMessage-ID: <{uid}@example.invalid>\r\nSubject: m{uid}\r\n\r\nbody {uid}\r\n"
                        );
                        reply.push_str(&format!(
                            "* {uid} FETCH (UID {uid} BODY[] {{{}}}\r\n{raw})\r\n",
                            raw.len()
                        ));
                        if matches!(failure, ImapFailure::PartialFetch) {
                            reply.push_str("* 2 FETCH (UID 2 BODY[] {100}\r\nfr");
                            write.write_all(reply.as_bytes()).await.unwrap();
                            write.shutdown().await.unwrap();
                            return;
                        }
                    }
                } else if let Some(rest) = command.strip_prefix("UID STORE ") {
                    stores += 1;
                    let (uid, flags) = rest.split_once(' ').unwrap();
                    assert_eq!(flags, "+FLAGS.SILENT (\\Seen)");
                    mailbox
                        .lock()
                        .unwrap()
                        .queued_at_store
                        .push(tx.max_capacity() - tx.capacity());
                    if matches!(failure, ImapFailure::FirstStore) && stores == 1 {
                        write
                            .write_all(format!("{tag} NO store failed\r\n").as_bytes())
                            .await
                            .unwrap();
                        continue;
                    }
                    mailbox.lock().unwrap().unseen.remove(&uid.parse().unwrap());
                } else {
                    assert!(
                        command.starts_with("LOGIN "),
                        "unexpected command: {command}"
                    );
                }
                reply.push_str(&format!("{tag} OK done\r\n"));
                write.write_all(reply.as_bytes()).await.unwrap();
            }
        });
        let session = async_imap::Client::new(client_io)
            .login("fixture@example.invalid", "synthetic-password")
            .await
            .map_err(|(error, _)| error)
            .unwrap();
        (session, state, task)
    }

    fn live_mail_channel(observer_mode: bool, allow_sender: bool) -> EmailChannel {
        EmailChannel::new(
            EmailConfig {
                observer_mode,
                ..mailbox_identity_config()
            },
            "email_fixture",
            if allow_sender {
                resolver_from(vec!["@example.invalid".to_string()])
            } else {
                empty_resolver()
            },
        )
    }

    #[tokio::test]
    async fn live_mail_marks_seen_only_after_active_dispatch() {
        for observer in [false, true] {
            let channel = live_mail_channel(observer, true);
            let (tx, mut rx) = mpsc::channel(4);
            let (mut session, state, server) =
                live_mail_session(&[1, 2], ImapFailure::None, tx.clone()).await;
            assert_eq!(
                channel
                    .process_new(&mut session, &tx, 1, Some(1))
                    .await
                    .unwrap(),
                3
            );
            assert_eq!(rx.recv().await.unwrap().id, "1@example.invalid");
            assert_eq!(rx.recv().await.unwrap().id, "2@example.invalid");
            {
                let state = state.lock().unwrap();
                assert_eq!(state.unseen.len(), if observer { 2 } else { 0 });
                assert_eq!(
                    state.queued_at_store,
                    if observer { vec![] } else { vec![1, 2] }
                );
                assert!(
                    state
                        .commands
                        .iter()
                        .any(|command| command == "UID FETCH 1,2 BODY.PEEK[]")
                );
            }
            drop(session);
            server.await.unwrap();
        }
    }

    #[tokio::test]
    async fn live_mail_fetch_failures_leave_undelivered_messages_unseen() {
        for failure in [ImapFailure::SecondFetch, ImapFailure::PartialFetch] {
            let channel = live_mail_channel(false, true);
            let uids: Vec<u32> = (1..=11).collect();
            let (tx, mut rx) = mpsc::channel(16);
            let (mut session, state, server) = live_mail_session(&uids, failure, tx.clone()).await;
            assert!(
                channel
                    .process_new(&mut session, &tx, 1, Some(1))
                    .await
                    .is_err()
            );
            assert!(
                rx.try_recv().is_err(),
                "no partially collected batch reaches dispatch"
            );
            {
                let state = state.lock().unwrap();
                assert_eq!(
                    state.unseen,
                    uids.iter().copied().collect(),
                    "a reconnect UNSEEN drain can recover every message"
                );
                assert!(state.queued_at_store.is_empty());
            }
            drop(session);
            server.await.unwrap();
        }
    }

    #[tokio::test]
    async fn live_mail_marks_rejected_messages_seen_only_in_active_mode() {
        for observer in [false, true] {
            let channel = live_mail_channel(observer, false);
            let (tx, mut rx) = mpsc::channel(4);
            let (mut session, state, server) =
                live_mail_session(&[1], ImapFailure::None, tx.clone()).await;
            channel
                .process_new(&mut session, &tx, 1, Some(1))
                .await
                .unwrap();
            assert!(rx.try_recv().is_err());
            assert_eq!(state.lock().unwrap().unseen.len(), usize::from(observer));
            drop(session);
            server.await.unwrap();
        }
    }

    #[tokio::test]
    async fn live_mail_store_failure_propagates_without_redispatch() {
        let channel = live_mail_channel(false, true);
        let (tx, mut rx) = mpsc::channel(4);
        let (mut session, state, server) =
            live_mail_session(&[1], ImapFailure::FirstStore, tx.clone()).await;
        assert!(
            channel
                .process_new(&mut session, &tx, 1, Some(1))
                .await
                .is_err()
        );
        assert_eq!(state.lock().unwrap().unseen.len(), 1);
        channel
            .process_new(&mut session, &tx, 1, Some(1))
            .await
            .unwrap();
        assert_eq!(rx.recv().await.unwrap().id, "1@example.invalid");
        assert!(
            rx.try_recv().is_err(),
            "the existing process dedupe survives the failed STORE"
        );
        assert!(state.lock().unwrap().unseen.is_empty());
        drop(session);
        server.await.unwrap();
    }

    #[tokio::test]
    async fn live_mail_closed_dispatch_leaves_messages_unseen() {
        let channel = live_mail_channel(false, true);
        let (tx, rx) = mpsc::channel(4);
        drop(rx);
        let (mut session, state, server) =
            live_mail_session(&[1], ImapFailure::None, tx.clone()).await;
        channel
            .process_new(&mut session, &tx, 1, Some(1))
            .await
            .unwrap();
        assert_eq!(state.lock().unwrap().unseen.len(), 1);
        assert!(state.lock().unwrap().queued_at_store.is_empty());
        drop(session);
        server.await.unwrap();
    }

    #[tokio::test]
    async fn live_mail_does_not_acknowledge_unsolicited_flag_updates() {
        let channel = live_mail_channel(false, true);
        let (tx, mut rx) = mpsc::channel(4);
        let (mut session, state, server) =
            live_mail_session(&[1], ImapFailure::UnsolicitedFlags, tx.clone()).await;
        channel
            .process_new(&mut session, &tx, 1, Some(1))
            .await
            .unwrap();
        assert_eq!(rx.recv().await.unwrap().id, "1@example.invalid");
        assert_eq!(state.lock().unwrap().queued_at_store, vec![1]);
        assert!(
            !state
                .lock()
                .unwrap()
                .commands
                .iter()
                .any(|command| command.starts_with("UID STORE 99 "))
        );
        drop(session);
        server.await.unwrap();
    }

    fn default_imap_port() -> u16 {
        993
    }
    fn default_smtp_port() -> u16 {
        465
    }
    fn default_imap_folder() -> String {
        "INBOX".into()
    }
    fn default_idle_timeout() -> u64 {
        1740
    }
    fn default_true() -> bool {
        true
    }
    fn default_max_attachment_bytes() -> usize {
        25 * 1024 * 1024
    }
    use super::*;

    // -- build_attachment_parts tests --

    fn outbound_attachment(
        file_name: impl Into<String>,
        data: Vec<u8>,
    ) -> zeroclaw_api::media::MediaAttachment {
        zeroclaw_api::media::MediaAttachment {
            file_name: file_name.into(),
            data,
            mime_type: None,
            marker: None,
        }
    }

    fn rendered_attachment(attachment: zeroclaw_api::media::MediaAttachment) -> Vec<u8> {
        let mut parts = build_attachment_parts(&[attachment]);
        let email = Message::builder()
            .from("sender@example.invalid".parse().unwrap())
            .to("recipient@example.invalid".parse().unwrap())
            .subject("attachment boundary")
            .multipart(MultiPart::mixed().singlepart(parts.remove(0)))
            .unwrap();
        let formatted = email.formatted();
        let parsed = MessageParser::default()
            .parse(formatted.as_slice())
            .unwrap();
        parsed.attachments().next().unwrap().contents().to_vec()
    }

    #[test]
    fn build_attachment_parts_serializes_provided_bytes() {
        let data = b"hello attachment".to_vec();
        let result = rendered_attachment(outbound_attachment("ignored.bin", data.clone()));
        assert_eq!(result, data);
    }

    #[test]
    fn build_attachment_parts_does_not_read_existing_file_when_data_empty() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("att.txt");
        std::fs::write(&path, b"file contents").unwrap();
        let result = rendered_attachment(outbound_attachment(path.display().to_string(), vec![]));
        assert!(result.is_empty());
    }

    #[test]
    fn build_attachment_parts_keeps_empty_data_for_absent_file_name() {
        // file_name does not exist on disk — should return empty vec, not error.
        // Use a temp dir to guarantee the path does not exist, rather than a
        // hard-coded /tmp path, for portability.
        let dir = tempfile::tempdir().unwrap();
        let absent = dir.path().join("does-not-exist.bin");
        let result = rendered_attachment(outbound_attachment(absent.display().to_string(), vec![]));
        assert!(result.is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn build_attachment_parts_does_not_follow_symlink_when_data_empty() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("secret.txt");
        let link = dir.path().join("attachment.txt");
        std::fs::write(&target, b"secret contents").unwrap();
        symlink(&target, &link).unwrap();

        let result = rendered_attachment(outbound_attachment(link.display().to_string(), vec![]));
        assert!(result.is_empty());
    }

    #[test]
    fn default_smtp_port_uses_tls_port() {
        assert_eq!(default_smtp_port(), 465);
    }

    #[test]
    fn email_config_default_uses_tls_smtp_defaults() {
        let config = EmailConfig::default();
        assert_eq!(config.smtp_port, 465);
        assert!(config.smtp_tls);
    }

    /// A one-connection TLS server for `localhost` whose certificate is
    /// signed by a fresh private CA. Returns the CA's PEM file, the port, and
    /// a handle that yields whether the TLS handshake succeeded. After the
    /// handshake it sends `greeting`, reads one request and closes. With
    /// `starttls`, it first negotiates the SMTP upgrade in plain text.
    async fn spawn_private_ca_tls_server(
        greeting: &'static [u8],
        starttls: bool,
    ) -> (tempfile::NamedTempFile, u16, tokio::task::JoinHandle<bool>) {
        use rcgen::{BasicConstraints, CertificateParams, IsCa, KeyPair};
        use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

        let _ = rustls::crypto::ring::default_provider().install_default();
        let ca_key = KeyPair::generate().unwrap();
        let mut ca_params = CertificateParams::new(vec!["Email test CA".into()]).unwrap();
        ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        let ca_cert = rcgen::CertifiedIssuer::self_signed(ca_params, &ca_key).unwrap();
        let server_key = KeyPair::generate().unwrap();
        let server_cert = CertificateParams::new(vec!["localhost".into()])
            .unwrap()
            .signed_by(&server_key, &ca_cert)
            .unwrap();
        let ca_file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(ca_file.path(), ca_cert.pem()).unwrap();

        let server_config = rustls::ServerConfig::builder()
            .with_no_client_auth()
            .with_single_cert(
                vec![server_cert.der().clone()],
                rustls_pki_types::PrivatePkcs8KeyDer::from(server_key.serialize_der()).into(),
            )
            .unwrap();
        let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(server_config));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = zeroclaw_spawn::spawn!(async move {
            // Bounded so a client that never connects or stalls the
            // handshake fails the test instead of hanging it.
            let handshake = timeout(Duration::from_secs(10), async {
                let (tcp, _) = listener.accept().await.unwrap();
                let tcp = if starttls {
                    let mut stream = BufReader::new(tcp);
                    let mut command = String::new();
                    stream.write_all(b"220 smtp.test ESMTP\r\n").await.unwrap();
                    stream.read_line(&mut command).await.unwrap();
                    assert!(command.starts_with("EHLO "), "{command:?}");
                    stream
                        .write_all(b"250-smtp.test\r\n250 STARTTLS\r\n")
                        .await
                        .unwrap();
                    command.clear();
                    stream.read_line(&mut command).await.unwrap();
                    assert_eq!(command, "STARTTLS\r\n");
                    stream.write_all(b"220 ready for TLS\r\n").await.unwrap();
                    stream.into_inner()
                } else {
                    tcp
                };
                acceptor.accept(tcp).await
            })
            .await
            .expect("the client never connected or finished the TLS handshake");
            let Ok(mut tls) = handshake else {
                return false;
            };
            let _ = timeout(Duration::from_secs(5), tls.write_all(greeting)).await;
            let mut buf = [0_u8; 1024];
            let _ = timeout(Duration::from_secs(5), tls.read(&mut buf)).await;
            true
        });
        (ca_file, port, server)
    }

    fn private_ca_config(port: u16, ca: Option<&tempfile::NamedTempFile>) -> EmailConfig {
        EmailConfig {
            imap_host: "localhost".to_string(),
            imap_port: port,
            smtp_host: Some("localhost".to_string()),
            smtp_port: port,
            smtp_tls: true,
            tls_ca_cert_path: ca.map(|f| f.path().display().to_string()),
            username: "user@example.invalid".to_string(),
            password: "secret".to_string(),
            from_address: Some("bot@example.invalid".to_string()),
            ..EmailConfig::default()
        }
    }

    #[tokio::test]
    async fn connect_imap_trusts_tls_ca_cert_path() {
        for trust_ca in [false, true] {
            let (ca, port, server) = spawn_private_ca_tls_server(b"* BYE test\r\n", false).await;
            let channel = EmailChannel::new(
                private_ca_config(port, trust_ca.then_some(&ca)),
                "email_test_alias",
                empty_resolver(),
            );

            // The session never opens (the server says BYE); the handshake is
            // what is under test.
            assert!(channel.connect_imap().await.is_err());
            assert_eq!(server.await.unwrap(), trust_ca, "trust_ca = {trust_ca}");
        }
    }

    // `send` drives lettre's blocking transport on the test thread, so the
    // TLS server task needs a second worker.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn send_over_smtp_tls_trusts_tls_ca_cert_path() {
        for starttls in [false, true] {
            for trust_ca in [false, true] {
                let (ca, port, server) =
                    spawn_private_ca_tls_server(b"554 test server refuses\r\n", starttls).await;
                let channel = EmailChannel::new(
                    EmailConfig {
                        smtp_tls: !starttls,
                        smtp_starttls: starttls,
                        ..private_ca_config(port, trust_ca.then_some(&ca))
                    },
                    "email_test_alias",
                    empty_resolver(),
                );

                let result = channel
                    .send(&SendMessage::new("hello", "peer@example.invalid"))
                    .await;
                assert!(result.is_err());
                assert_eq!(
                    server.await.unwrap(),
                    trust_ca,
                    "starttls = {starttls}, trust_ca = {trust_ca}"
                );
            }
        }
    }

    #[tokio::test]
    async fn invalid_tls_ca_cert_path_fails_the_connection() {
        let channel = EmailChannel::new(
            EmailConfig {
                tls_ca_cert_path: Some("relative/ca.pem".to_string()),
                ..private_ca_config(1, None)
            },
            "email_test_alias",
            empty_resolver(),
        );
        let err = channel
            .send(&SendMessage::new("hello", "peer@example.invalid"))
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("must be absolute"), "{err}");
    }

    /// How long a fake test server waits for the client, per accept and per
    /// socket read or write, before it gives up so a regression fails the
    /// test instead of hanging it.
    const TEST_SERVER_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

    /// Accepts one client within [`TEST_SERVER_TIMEOUT`] and bounds its
    /// reads and writes by the same timeout. Panics if no client connects.
    fn accept_test_client(listener: &std::net::TcpListener) -> std::net::TcpStream {
        listener.set_nonblocking(true).unwrap();
        let deadline = std::time::Instant::now() + TEST_SERVER_TIMEOUT;
        let stream = loop {
            match listener.accept() {
                Ok((stream, _)) => break stream,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    assert!(
                        std::time::Instant::now() < deadline,
                        "the client never connected to the test server"
                    );
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                Err(e) => panic!("test server accept failed: {e}"),
            }
        };
        stream.set_nonblocking(false).unwrap();
        stream.set_read_timeout(Some(TEST_SERVER_TIMEOUT)).unwrap();
        stream.set_write_timeout(Some(TEST_SERVER_TIMEOUT)).unwrap();
        stream
    }

    /// Runs `Channel::send` against a one-shot plain-text SMTP server that
    /// offers STARTTLS but refuses it, and returns the send result and the
    /// commands the client sent.
    async fn send_to_refusing_starttls_server(
        smtp_tls: bool,
        smtp_starttls: bool,
    ) -> (Result<()>, Vec<String>) {
        use std::io::{BufRead, BufReader, Write};

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            let stream = accept_test_client(&listener);
            let mut writer = stream.try_clone().unwrap();
            let mut commands = Vec::new();
            writer.write_all(b"220 smtp.test ESMTP\r\n").unwrap();
            for line in BufReader::new(stream).lines() {
                let Ok(line) = line else { break };
                let verb = line.split(' ').next().unwrap_or("").to_ascii_uppercase();
                commands.push(verb.clone());
                let reply: &[u8] = match verb.as_str() {
                    "EHLO" => b"250-smtp.test\r\n250-STARTTLS\r\n250 AUTH PLAIN LOGIN\r\n",
                    "STARTTLS" => b"454 TLS not available\r\n",
                    _ => b"535 rejected by test server\r\n",
                };
                if writer.write_all(reply).is_err() || verb != "EHLO" {
                    break;
                }
            }
            commands
        });

        let channel = EmailChannel::new(
            EmailConfig {
                smtp_host: Some("127.0.0.1".to_string()),
                smtp_port: port,
                smtp_tls,
                smtp_starttls,
                username: "user@example.invalid".to_string(),
                password: "secret".to_string(),
                from_address: Some("bot@example.invalid".to_string()),
                ..EmailConfig::default()
            },
            "email_test_alias",
            empty_resolver(),
        );
        let result = channel
            .send(&SendMessage::new("hello", "peer@example.invalid"))
            .await;
        (result, server.join().unwrap())
    }

    #[tokio::test]
    async fn send_with_smtp_starttls_upgrades_before_credentials() {
        let (result, commands) = send_to_refusing_starttls_server(true, true).await;

        assert!(result.is_err(), "a refused STARTTLS must fail the send");
        assert_eq!(commands, ["EHLO", "STARTTLS"]);
    }

    #[tokio::test]
    async fn send_without_tls_never_issues_starttls() {
        let (_, commands) = send_to_refusing_starttls_server(false, false).await;

        assert_eq!(commands.first().map(String::as_str), Some("EHLO"));
        assert!(!commands.iter().any(|c| c == "STARTTLS"), "{commands:?}");
    }

    #[test]
    fn default_idle_timeout_is_29_minutes() {
        assert_eq!(default_idle_timeout(), 1740);
    }

    #[test]
    fn max_fetch_batch_bounds_chunk_size() {
        let cap = EmailChannel::MAX_FETCH_BATCH;
        assert_eq!(cap, 10);

        // Under cap: single chunk
        let uids: Vec<u32> = (1..=3).collect();
        let chunks: Vec<&[u32]> = uids.chunks(cap).collect();
        assert_eq!(chunks.len(), 1);
        assert_eq!(chunks[0].len(), 3);

        // Exactly at cap: single chunk
        let uids: Vec<u32> = (1..=10).collect();
        let chunks: Vec<&[u32]> = uids.chunks(cap).collect();
        assert_eq!(chunks.len(), 1);
        assert_eq!(chunks[0].len(), 10);

        // Over cap: two chunks
        let uids: Vec<u32> = (1..=15).collect();
        let chunks: Vec<&[u32]> = uids.chunks(cap).collect();
        assert_eq!(chunks.len(), 2);
        assert_eq!(chunks[0].len(), 10);
        assert_eq!(chunks[1].len(), 5);
    }

    #[tokio::test]
    async fn seen_messages_starts_empty() {
        let channel =
            EmailChannel::new(EmailConfig::default(), "email_test_alias", empty_resolver());
        let seen = channel.seen_messages.lock().await;
        assert!(seen.is_empty());
    }

    #[tokio::test]
    async fn seen_messages_tracks_unique_ids() {
        let channel =
            EmailChannel::new(EmailConfig::default(), "email_test_alias", empty_resolver());
        let mut seen = channel.seen_messages.lock().await;

        assert!(seen.insert("first-id".to_string()));
        assert!(!seen.insert("first-id".to_string()));
        assert!(seen.insert("second-id".to_string()));
        assert_eq!(seen.len(), 2);
    }

    // EmailConfig tests

    #[test]
    fn email_config_default() {
        let config = EmailConfig::default();
        assert_eq!(config.imap_host, "");
        assert_eq!(config.imap_port, 993);
        assert_eq!(config.imap_folder, "INBOX");
        assert!(config.smtp_host.is_none());
        assert_eq!(config.smtp_port, 465);
        assert!(config.smtp_tls);
        assert_eq!(config.username, "");
        assert_eq!(config.password, "");
        assert!(config.from_address.is_none());
        assert_eq!(config.idle_timeout_secs, 1740);
    }

    fn empty_resolver() -> Arc<dyn Fn() -> Vec<String> + Send + Sync> {
        Arc::new(Vec::new)
    }

    fn resolver_from(peers: Vec<String>) -> Arc<dyn Fn() -> Vec<String> + Send + Sync> {
        Arc::new(move || peers.clone())
    }

    #[test]
    fn email_config_custom() {
        let config = EmailConfig {
            enabled: true,
            imap_host: "imap.example.com".to_string(),
            imap_port: 993,
            imap_folder: "Archive".to_string(),
            smtp_host: Some("smtp.example.com".to_string()),
            smtp_port: 465,
            smtp_tls: true,
            smtp_starttls: false,
            tls_ca_cert_path: None,
            username: "user@example.com".to_string(),
            password: "pass123".to_string(),
            smtp_username: None,
            smtp_password: None,
            from_address: Some("bot@example.com".to_string()),
            idle_timeout_secs: 1200,
            poll_interval_secs: 60,
            default_subject: "Custom Subject".to_string(),
            max_attachment_bytes: default_max_attachment_bytes(),
            html_body: true,
            excluded_tools: vec![],
            oauth2: None,
            observer_mode: false,
            html_image_domains: Vec::new(),
            quote_original: false,
        };
        assert_eq!(config.imap_host, "imap.example.com");
        assert_eq!(config.imap_folder, "Archive");
        assert_eq!(config.idle_timeout_secs, 1200);
        assert_eq!(config.default_subject, "Custom Subject");
    }

    #[test]
    fn email_config_clone() {
        let config = EmailConfig {
            enabled: true,
            imap_host: "imap.test.com".to_string(),
            imap_port: 993,
            imap_folder: "INBOX".to_string(),
            smtp_host: Some("smtp.test.com".to_string()),
            smtp_port: 587,
            smtp_tls: true,
            smtp_starttls: false,
            tls_ca_cert_path: None,
            username: "user@test.com".to_string(),
            password: "secret".to_string(),
            smtp_username: None,
            smtp_password: None,
            from_address: Some("bot@test.com".to_string()),
            idle_timeout_secs: 1740,
            poll_interval_secs: 60,
            default_subject: "Test Subject".to_string(),
            max_attachment_bytes: default_max_attachment_bytes(),
            html_body: true,
            excluded_tools: vec![],
            oauth2: None,
            observer_mode: false,
            html_image_domains: Vec::new(),
            quote_original: false,
        };
        let cloned = config.clone();
        assert_eq!(cloned.imap_host, config.imap_host);
        assert_eq!(cloned.smtp_port, config.smtp_port);
        assert_eq!(cloned.default_subject, config.default_subject);
    }

    fn mailbox_identity_config() -> EmailConfig {
        EmailConfig {
            enabled: true,
            imap_host: "imap.private.example.invalid".to_string(),
            imap_port: 993,
            imap_folder: "Sensitive Folder".to_string(),
            smtp_host: Some("smtp.example.invalid".to_string()),
            smtp_port: 465,
            smtp_tls: true,
            smtp_starttls: false,
            tls_ca_cert_path: None,
            username: "private-user@example.invalid".to_string(),
            password: "secret".to_string(),
            smtp_username: None,
            smtp_password: None,
            from_address: Some("bot@example.invalid".to_string()),
            idle_timeout_secs: 1740,
            poll_interval_secs: 60,
            default_subject: "Test Subject".to_string(),
            max_attachment_bytes: default_max_attachment_bytes(),
            html_body: true,
            excluded_tools: vec![],
            oauth2: None,
            observer_mode: false,
            html_image_domains: Vec::new(),
            quote_original: false,
        }
    }

    fn parse_test_email(raw: &'static [u8]) -> mail_parser::Message<'static> {
        MessageParser::default().parse(raw).unwrap()
    }

    // -- extract_attachments tests --

    fn attachment_config(max_attachment_bytes: usize) -> EmailConfig {
        EmailConfig {
            max_attachment_bytes,
            ..mailbox_identity_config()
        }
    }

    #[test]
    fn extract_attachments_returns_binary_parts_with_name_and_mime() {
        let channel = EmailChannel::new(
            attachment_config(default_max_attachment_bytes()),
            "email_test_alias",
            empty_resolver(),
        );
        let parsed = parse_test_email(
            b"From: sender@example.invalid\r\n\
              To: recipient@example.invalid\r\n\
              Subject: Test with attachments\r\n\
              MIME-Version: 1.0\r\n\
              Content-Type: multipart/mixed; boundary=\"BOUNDARY\"\r\n\
              \r\n\
              --BOUNDARY\r\n\
              Content-Type: text/plain\r\n\
              \r\n\
              Email body text\r\n\
              --BOUNDARY\r\n\
              Content-Type: application/pdf\r\n\
              Content-Disposition: attachment; filename=\"document.pdf\"\r\n\
              \r\n\
              PDF_BINARY_DATA\r\n\
              --BOUNDARY\r\n\
              Content-Type: image/png\r\n\
              Content-Disposition: attachment; filename=\"photo.png\"\r\n\
              \r\n\
              PNG_BINARY_DATA\r\n\
              --BOUNDARY--\r\n",
        );

        let attachments = channel.extract_attachments(&parsed);

        // The text/plain body part is not an attachment; the PDF and PNG are.
        assert_eq!(attachments.len(), 2);

        let pdf = attachments
            .iter()
            .find(|a| a.file_name == "document.pdf")
            .expect("pdf attachment");
        assert_eq!(pdf.mime_type.as_deref(), Some("application/pdf"));
        assert_eq!(pdf.data, b"PDF_BINARY_DATA");

        let png = attachments
            .iter()
            .find(|a| a.file_name == "photo.png")
            .expect("png attachment");
        assert_eq!(png.mime_type.as_deref(), Some("image/png"));
        assert_eq!(png.data, b"PNG_BINARY_DATA");
    }

    #[test]
    fn extract_attachments_skips_text_parts() {
        let channel = EmailChannel::new(
            attachment_config(default_max_attachment_bytes()),
            "email_test_alias",
            empty_resolver(),
        );
        // `notes.txt` carries Content-Disposition: attachment, so mail_parser
        // yields it from `attachments()` — this is what reaches the `text/`
        // guard. A bare text/plain body part never gets that far.
        let parsed = parse_test_email(
            b"From: sender@example.invalid\r\n\
              To: recipient@example.invalid\r\n\
              Subject: Text attachment\r\n\
              MIME-Version: 1.0\r\n\
              Content-Type: multipart/mixed; boundary=\"BOUNDARY\"\r\n\
              \r\n\
              --BOUNDARY\r\n\
              Content-Type: text/plain\r\n\
              \r\n\
              Plain text body\r\n\
              --BOUNDARY\r\n\
              Content-Type: text/plain\r\n\
              Content-Disposition: attachment; filename=\"notes.txt\"\r\n\
              \r\n\
              attached text file\r\n\
              --BOUNDARY\r\n\
              Content-Type: application/pdf\r\n\
              Content-Disposition: attachment; filename=\"document.pdf\"\r\n\
              \r\n\
              PDF_BINARY_DATA\r\n\
              --BOUNDARY--\r\n",
        );

        let attachments = channel.extract_attachments(&parsed);

        // Only the PDF survives; every text/* part is left to extract_text.
        assert_eq!(attachments.len(), 1);
        assert_eq!(attachments[0].file_name, "document.pdf");
        assert!(!attachments.iter().any(|a| a.file_name == "notes.txt"));
    }

    #[test]
    fn extract_attachments_drops_parts_past_configured_size_limit() {
        let mut raw = String::from(
            "From: sender@example.invalid\r\n\
             To: recipient@example.invalid\r\n\
             Subject: Large attachment\r\n\
             MIME-Version: 1.0\r\n\
             Content-Type: multipart/mixed; boundary=\"BOUNDARY\"\r\n\
             \r\n\
             --BOUNDARY\r\n\
             Content-Type: text/plain\r\n\
             \r\n\
             Body\r\n\
             --BOUNDARY\r\n\
             Content-Type: application/octet-stream\r\n\
             Content-Disposition: attachment; filename=\"large.bin\"\r\n\
             \r\n",
        );
        raw.push_str(&"X".repeat(150));
        raw.push_str("\r\n--BOUNDARY--\r\n");
        let parsed = MessageParser::default().parse(raw.as_bytes()).unwrap();

        // The limit is read from EmailConfig, the same field production uses.
        let under = EmailChannel::new(attachment_config(100), "email_test_alias", empty_resolver());
        assert!(under.extract_attachments(&parsed).is_empty());

        let over = EmailChannel::new(attachment_config(200), "email_test_alias", empty_resolver());
        assert_eq!(over.extract_attachments(&parsed).len(), 1);
    }

    #[test]
    fn build_parsed_email_keeps_existing_message_id() {
        let channel = EmailChannel::new(
            mailbox_identity_config(),
            "email_test_alias",
            empty_resolver(),
        );
        let parsed = parse_test_email(
            b"From: Sender <sender@example.invalid>\r\n\
              Subject: Has Message ID\r\n\
              Message-ID: <stable-message@example.invalid>\r\n\
              \r\n\
              hello",
        );

        let email = channel.build_parsed_email(&parsed, 42, Some(1234));

        assert_eq!(email.msg_id, parsed.message_id().unwrap());
    }

    #[test]
    fn build_parsed_email_timestamp_applies_date_utc_offset() {
        let channel = EmailChannel::new(
            mailbox_identity_config(),
            "email_test_alias",
            empty_resolver(),
        );
        // 2026-06-16T08:30:00Z written three ways.
        for date in [
            "Tue, 16 Jun 2026 08:30:00 +0000",
            "Tue, 16 Jun 2026 16:30:00 +0800",
            "Tue, 16 Jun 2026 04:30:00 -0400",
        ] {
            let raw = format!(
                "From: Sender <sender@example.invalid>\r\n\
                 Subject: Offset\r\n\
                 Date: {date}\r\n\
                 \r\n\
                 hello"
            );
            let parsed = MessageParser::default().parse(raw.as_bytes()).unwrap();
            let email = channel.build_parsed_email(&parsed, 42, Some(1234));
            assert_eq!(email.timestamp, 1_781_598_600, "Date: {date}");
        }
    }

    #[test]
    fn build_parsed_email_uses_stable_uid_fallback_without_message_id() {
        let channel = EmailChannel::new(
            mailbox_identity_config(),
            "email_test_alias",
            empty_resolver(),
        );
        let parsed = parse_test_email(
            b"From: Sender <sender@example.invalid>\r\n\
              Subject: Missing Message ID\r\n\
              Date: Tue, 16 Jun 2026 00:00:00 +0000\r\n\
              \r\n\
              hello",
        );

        let first = channel.build_parsed_email(&parsed, 42, Some(1234)).msg_id;
        let second = channel.build_parsed_email(&parsed, 42, Some(1234)).msg_id;
        let other_uid = channel.build_parsed_email(&parsed, 43, Some(1234)).msg_id;
        let other_uid_validity = channel.build_parsed_email(&parsed, 42, Some(5678)).msg_id;

        assert_eq!(first, second);
        assert_ne!(first, other_uid);
        assert_ne!(first, other_uid_validity);
        assert!(first.starts_with("email-imap-"));
        assert!(first.ends_with("-42"));
        assert!(!first.contains("imap.private.example.invalid"));
        assert!(!first.contains("private-user@example.invalid"));
        assert!(!first.contains("Sensitive Folder"));
    }

    #[test]
    fn build_parsed_email_missing_message_id_fallback_is_scoped_to_mailbox() {
        let parsed = parse_test_email(
            b"From: Sender <sender@example.invalid>\r\n\
              Subject: Missing Message ID\r\n\
              \r\n\
              hello",
        );
        let first_channel = EmailChannel::new(
            mailbox_identity_config(),
            "email_test_alias",
            empty_resolver(),
        );
        let mut other_config = mailbox_identity_config();
        other_config.username = "other-user@example.invalid".to_string();
        let other_channel = EmailChannel::new(other_config, "email_test_alias", empty_resolver());

        let first_id = first_channel
            .build_parsed_email(&parsed, 42, Some(1234))
            .msg_id;
        let other_mailbox_id = other_channel
            .build_parsed_email(&parsed, 42, Some(1234))
            .msg_id;

        assert_ne!(first_id, other_mailbox_id);
    }

    #[test]
    fn build_parsed_email_missing_uid_validity_uses_content_fallback() {
        let channel = EmailChannel::new(
            mailbox_identity_config(),
            "email_test_alias",
            empty_resolver(),
        );
        let parsed = parse_test_email(
            b"From: Sender <sender@example.invalid>\r\n\
              Subject: Missing UIDVALIDITY\r\n\
              Date: Tue, 16 Jun 2026 00:00:00 +0000\r\n\
              \r\n\
              stable body",
        );

        let first = channel.build_parsed_email(&parsed, 42, None).msg_id;
        let second = channel.build_parsed_email(&parsed, 43, None).msg_id;

        assert_eq!(first, second);
        assert!(first.starts_with("email-fallback-"));
    }

    #[test]
    fn build_parsed_email_missing_uid_fallback_is_stable_and_private() {
        let channel = EmailChannel::new(
            mailbox_identity_config(),
            "email_test_alias",
            empty_resolver(),
        );
        let parsed = parse_test_email(
            b"From: Sender <sender@example.invalid>\r\n\
              Subject: Missing UID\r\n\
              Date: Tue, 16 Jun 2026 00:00:00 +0000\r\n\
              \r\n\
              stable body",
        );
        let other_parsed = parse_test_email(
            b"From: Sender <sender@example.invalid>\r\n\
              Subject: Missing UID\r\n\
              Date: Tue, 16 Jun 2026 00:00:00 +0000\r\n\
              \r\n\
              different body",
        );

        let first = channel.build_parsed_email(&parsed, 0, Some(1234)).msg_id;
        let second = channel.build_parsed_email(&parsed, 0, Some(5678)).msg_id;
        let other_content = channel
            .build_parsed_email(&other_parsed, 0, Some(1234))
            .msg_id;

        assert_eq!(first, second);
        assert_ne!(first, other_content);
        assert!(first.starts_with("email-fallback-"));
        assert!(!first.contains("imap.private.example.invalid"));
        assert!(!first.contains("private-user@example.invalid"));
        assert!(!first.contains("Sensitive Folder"));
    }

    #[test]
    fn build_parsed_email_captures_reply_to_and_references() {
        let channel = EmailChannel::new(
            mailbox_identity_config(),
            "email_test_alias",
            empty_resolver(),
        );
        let parsed = parse_test_email(
            b"From: Sender <sender@example.invalid>\r\n\
              Reply-To: replies@example.invalid\r\n\
              References: <first@example.invalid> <second@example.invalid>\r\n\
              Subject: Threaded\r\n\
              \r\n\
              hello",
        );

        let email = channel.build_parsed_email(&parsed, 42, Some(1234));

        assert_eq!(email.reply_to.as_deref(), Some("replies@example.invalid"));
        assert_eq!(
            email.references,
            vec![
                "first@example.invalid".to_string(),
                "second@example.invalid".to_string()
            ]
        );
    }

    #[test]
    fn build_parsed_email_without_reply_to_leaves_fields_empty() {
        let channel = EmailChannel::new(
            mailbox_identity_config(),
            "email_test_alias",
            empty_resolver(),
        );
        let parsed = parse_test_email(
            b"From: Sender <sender@example.invalid>\r\n\
              Subject: No Reply-To\r\n\
              \r\n\
              hello",
        );

        let email = channel.build_parsed_email(&parsed, 42, Some(1234));

        assert!(email.reply_to.is_none());
        assert!(email.references.is_empty());
    }

    #[test]
    fn build_parsed_email_falls_back_to_in_reply_to_when_references_absent() {
        let channel = EmailChannel::new(
            mailbox_identity_config(),
            "email_test_alias",
            empty_resolver(),
        );
        // A parent that set only In-Reply-To (no References) — the ancestry must
        // still be preserved (RFC 5322 §3.6.4).
        let parsed = parse_test_email(
            b"From: Sender <sender@example.invalid>\r\n\
              In-Reply-To: <ancestor@example.invalid>\r\n\
              Subject: Only In-Reply-To\r\n\
              \r\n\
              hello",
        );

        let email = channel.build_parsed_email(&parsed, 42, Some(1234));

        assert_eq!(
            email.references,
            vec!["ancestor@example.invalid".to_string()]
        );
    }

    #[test]
    fn build_parsed_email_prefers_references_over_in_reply_to() {
        let channel = EmailChannel::new(
            mailbox_identity_config(),
            "email_test_alias",
            empty_resolver(),
        );
        let parsed = parse_test_email(
            b"From: Sender <sender@example.invalid>\r\n\
              References: <root@example.invalid> <mid@example.invalid>\r\n\
              In-Reply-To: <mid@example.invalid>\r\n\
              Subject: Both\r\n\
              \r\n\
              hello",
        );

        let email = channel.build_parsed_email(&parsed, 42, Some(1234));

        assert_eq!(
            email.references,
            vec![
                "root@example.invalid".to_string(),
                "mid@example.invalid".to_string()
            ]
        );
    }

    #[tokio::test]
    async fn dispatch_email_uses_reply_to_for_reply_target_and_carries_references() {
        let channel = EmailChannel::new(
            mailbox_identity_config(),
            "email_test_alias",
            resolver_from(vec!["@example.invalid".to_string()]),
        );
        let parsed = parse_test_email(
            b"From: Sender <sender@example.invalid>\r\n\
              Reply-To: replies@example.invalid\r\n\
              References: <first@example.invalid> <second@example.invalid>\r\n\
              Subject: Threaded\r\n\
              \r\n\
              hello",
        );
        let email = channel.build_parsed_email(&parsed, 42, Some(1234));
        let (tx, mut rx) = mpsc::channel(1);

        let ok = channel.dispatch_email(email, &tx).await.unwrap();
        assert!(ok);

        let msg = rx.recv().await.unwrap();
        assert_eq!(msg.sender, "sender@example.invalid");
        assert_eq!(msg.reply_target, "replies@example.invalid");
        assert_eq!(
            msg.references,
            vec![
                "first@example.invalid".to_string(),
                "second@example.invalid".to_string()
            ]
        );
    }

    #[tokio::test]
    async fn dispatch_email_rejects_unallowlisted_reply_to() {
        let channel = EmailChannel::new(
            mailbox_identity_config(),
            "email_test_alias",
            resolver_from(vec!["@trusted.example.invalid".to_string()]),
        );
        let parsed = parse_test_email(
            b"From: Sender <sender@trusted.example.invalid>\r\n\
              Reply-To: attacker@evil.example.invalid\r\n\
              Subject: Redirect attempt\r\n\
              \r\n\
              hello",
        );
        let email = channel.build_parsed_email(&parsed, 42, Some(1234));
        let (tx, mut rx) = mpsc::channel(1);

        channel.dispatch_email(email, &tx).await.unwrap();

        let msg = rx.recv().await.unwrap();
        assert_eq!(msg.sender, "sender@trusted.example.invalid");
        assert_eq!(msg.reply_target, "sender@trusted.example.invalid");
    }

    #[tokio::test]
    async fn dispatch_email_without_reply_to_falls_back_to_sender() {
        let channel = EmailChannel::new(
            mailbox_identity_config(),
            "email_test_alias",
            resolver_from(vec!["*".to_string()]),
        );
        let parsed = parse_test_email(
            b"From: Sender <sender@example.invalid>\r\n\
              Subject: No Reply-To\r\n\
              \r\n\
              hello",
        );
        let email = channel.build_parsed_email(&parsed, 42, Some(1234));
        let (tx, mut rx) = mpsc::channel(1);

        channel.dispatch_email(email, &tx).await.unwrap();

        let msg = rx.recv().await.unwrap();
        assert_eq!(msg.reply_target, "sender@example.invalid");
        assert!(msg.references.is_empty());
    }

    // -- inbound document saving tests --

    const DOCUMENTS_EMAIL: &[u8] = b"From: Sender <sender@example.invalid>\r\n\
          Subject: Documents\r\n\
          Message-ID: <doc-1@example.invalid>\r\n\
          MIME-Version: 1.0\r\n\
          Content-Type: multipart/mixed; boundary=\"BOUNDARY\"\r\n\
          \r\n\
          --BOUNDARY\r\n\
          Content-Type: text/plain\r\n\
          \r\n\
          Body text\r\n\
          --BOUNDARY\r\n\
          Content-Type: application/pdf\r\n\
          Content-Disposition: attachment; filename=\"../report.pdf\"\r\n\
          \r\n\
          PDF_BINARY_DATA\r\n\
          --BOUNDARY\r\n\
          Content-Type: text/csv\r\n\
          Content-Disposition: attachment; filename=\"rows.csv\"\r\n\
          \r\n\
          a,b\r\n\
          --BOUNDARY\r\n\
          Content-Type: image/png\r\n\
          Content-Disposition: attachment; filename=\"photo.png\"\r\n\
          \r\n\
          PNG_BINARY_DATA\r\n\
          --BOUNDARY--\r\n";

    async fn dispatch_documents(workspace: Option<&Path>) -> ChannelMessage {
        let mut channel = EmailChannel::new(
            mailbox_identity_config(),
            "email_test_alias",
            resolver_from(vec!["*".to_string()]),
        );
        if let Some(dir) = workspace {
            channel = channel.with_workspace_dir(dir.to_path_buf());
        }
        let parsed = parse_test_email(DOCUMENTS_EMAIL);
        let email = channel.build_parsed_email(&parsed, 42, Some(1234));
        let (tx, mut rx) = mpsc::channel(1);
        channel.dispatch_email(email, &tx).await.unwrap();
        rx.recv().await.unwrap()
    }

    #[tokio::test]
    async fn dispatch_email_saves_documents_to_workspace_with_marker_lines() {
        let workspace = tempfile::tempdir().unwrap();
        let msg = dispatch_documents(Some(workspace.path())).await;

        let save_dir = std::fs::canonicalize(workspace.path().join("email_files")).unwrap();
        let stem = safe_file_stem("doc-1@example.invalid");
        assert!(stem.starts_with("doc-1exampleinvalid-"));
        let pdf = save_dir.join(format!("{stem}_0_report.pdf"));
        let csv = save_dir.join(format!("{stem}_1_rows.csv"));
        assert_eq!(std::fs::read(&pdf).unwrap(), b"PDF_BINARY_DATA");
        // A text attachment is saved even though the email has a body.
        assert_eq!(std::fs::read(&csv).unwrap(), b"a,b");
        assert!(
            msg.content
                .contains(&format!("[Document: report.pdf] {}", pdf.display()))
        );
        assert!(
            msg.content
                .contains(&format!("[Document: rows.csv] {}", csv.display()))
        );

        // The image stays unmarked for the media pipeline.
        let png = msg
            .attachments
            .iter()
            .find(|a| a.file_name == "photo.png")
            .unwrap();
        assert!(png.marker.is_none());
        assert_eq!(
            msg.attachments
                .iter()
                .filter(|a| a.marker.is_some())
                .count(),
            2
        );
    }

    #[tokio::test]
    async fn dispatch_email_without_workspace_keeps_documents_in_memory() {
        let msg = dispatch_documents(None).await;

        assert!(!msg.content.contains("[Document:"));
        assert!(msg.attachments.iter().all(|a| a.marker.is_none()));
        // Text parts are still left to extract_text.
        assert!(!msg.attachments.iter().any(|a| a.file_name == "rows.csv"));
        assert_eq!(msg.attachments.len(), 2);
    }

    #[tokio::test]
    async fn dispatch_email_saves_nothing_for_a_blocked_sender() {
        let workspace = tempfile::tempdir().unwrap();
        let channel = EmailChannel::new(
            mailbox_identity_config(),
            "email_test_alias",
            resolver_from(vec!["@allowed.example.invalid".to_string()]),
        )
        .with_workspace_dir(workspace.path().to_path_buf());
        let parsed = parse_test_email(DOCUMENTS_EMAIL);
        let email = channel.build_parsed_email(&parsed, 42, Some(1234));
        let (tx, mut rx) = mpsc::channel(1);

        assert!(channel.dispatch_email(email, &tx).await.unwrap());
        assert!(rx.try_recv().is_err());
        assert!(!workspace.path().join("email_files").exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn dispatch_email_refuses_email_files_outside_workspace() {
        let workspace = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(outside.path(), workspace.path().join("email_files")).unwrap();

        let msg = dispatch_documents(Some(workspace.path())).await;

        assert!(std::fs::read_dir(outside.path()).unwrap().next().is_none());
        assert!(!msg.content.contains("[Document:"));
        assert!(msg.attachments.iter().all(|a| a.marker.is_none()));
        assert!(!msg.attachments.iter().any(|a| a.file_name == "rows.csv"));
    }

    #[test]
    fn safe_file_name_strips_paths_and_leading_dots_and_bounds_length() {
        assert_eq!(safe_file_name("../../etc/passwd", 255), "passwd");
        assert_eq!(safe_file_name("C:\\x\\.hidden", 255), "hidden");
        assert_eq!(safe_file_name("...", 255), "attachment");
        let long = format!("{}.xlsx", "a".repeat(300));
        let safe = safe_file_name(&long, 100);
        assert_eq!(safe.len(), 100);
        assert!(safe.ends_with(".xlsx"));
    }

    #[test]
    fn safe_file_stem_keeps_similar_message_ids_apart() {
        let a = safe_file_stem("doc.1@example.invalid");
        let b = safe_file_stem("doc1@example.invalid");
        assert_ne!(a, b);
        assert!(a.starts_with("doc1exampleinvalid-"));
        assert_eq!(a, safe_file_stem("doc.1@example.invalid"));
        assert!(safe_file_stem(&"x".repeat(1000)).len() <= SAVED_STEM_MAX_CHARS + 17);
    }

    #[tokio::test]
    async fn write_new_file_bounds_long_unicode_names_in_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let prefix = format!("{}_7", safe_file_stem(&"m".repeat(500)));
        let long = format!("{}.pdf", "\u{65e5}".repeat(200));

        let (path, name) = write_new_file(dir.path(), &prefix, &long, b"data")
            .await
            .unwrap();

        let saved = path.file_name().unwrap().to_str().unwrap();
        assert!(saved.len() <= SAVED_NAME_MAX_BYTES);
        assert!(saved.len() > SAVED_NAME_MAX_BYTES - 3);
        assert!(saved.ends_with(".pdf"));
        assert!(name.starts_with('\u{65e5}'));
        assert_eq!(std::fs::read(&path).unwrap(), b"data");
    }

    #[tokio::test]
    async fn write_new_file_never_replaces_an_existing_file() {
        let dir = tempfile::tempdir().unwrap();
        let (first, _) = write_new_file(dir.path(), "id_0", "a.pdf", b"first")
            .await
            .unwrap();
        let (second, name) = write_new_file(dir.path(), "id_0", "a.pdf", b"second")
            .await
            .unwrap();

        assert_ne!(first, second);
        assert_eq!(name, "a.pdf");
        assert_eq!(second.file_name().unwrap(), "id_0-1_a.pdf");
        assert_eq!(std::fs::read(&first).unwrap(), b"first");
        assert_eq!(std::fs::read(&second).unwrap(), b"second");
    }

    #[tokio::test]
    async fn dispatch_email_keeps_attachments_of_similar_message_ids_apart() {
        let workspace = tempfile::tempdir().unwrap();
        let channel = EmailChannel::new(
            mailbox_identity_config(),
            "email_test_alias",
            resolver_from(vec!["*".to_string()]),
        )
        .with_workspace_dir(workspace.path().to_path_buf());
        let (tx, mut rx) = mpsc::channel(2);
        for (uid, id, body) in [(1, "doc.1", "FIRST"), (2, "doc1", "SECOND")] {
            let raw = String::from_utf8(DOCUMENTS_EMAIL.to_vec())
                .unwrap()
                .replace("<doc-1@", &format!("<{id}@"))
                .replace("PDF_BINARY_DATA", body);
            let parsed = MessageParser::default().parse(raw.as_bytes()).unwrap();
            let email = channel.build_parsed_email(&parsed, uid, Some(1234));
            channel.dispatch_email(email, &tx).await.unwrap();
        }

        for expected in [b"FIRST".as_slice(), b"SECOND".as_slice()] {
            let msg = rx.recv().await.unwrap();
            let pdf = msg
                .attachments
                .iter()
                .find(|a| a.file_name.ends_with("report.pdf"))
                .and_then(|a| a.marker.as_ref())
                .unwrap();
            assert_eq!(std::fs::read(&pdf.target).unwrap(), expected);
        }
    }

    #[test]
    fn automatic_mail_reason_flags_rfc3834_and_list_headers() {
        let reason = |headers: &str| {
            let raw = format!("From: a@example.invalid\r\n{headers}Subject: s\r\n\r\nbody");
            let parsed = MessageParser::default().parse(raw.as_bytes()).unwrap();
            EmailChannel::automatic_mail_reason(&parsed)
        };
        assert_eq!(reason(""), None);
        assert_eq!(reason("Auto-Submitted: no\r\n"), None);
        assert_eq!(reason("Auto-Submitted: No ; comment\r\n"), None);
        assert_eq!(
            reason("Auto-Submitted: auto-replied\r\n"),
            Some("auto_submitted")
        );
        assert_eq!(
            reason("Auto-Submitted: auto-generated\r\n"),
            Some("auto_submitted")
        );
        assert_eq!(reason("Precedence: Bulk\r\n"), Some("precedence"));
        assert_eq!(reason("Precedence: junk\r\n"), Some("precedence"));
        assert_eq!(reason("Precedence: first-class\r\n"), None);
        assert_eq!(reason("Auto-Submitted: no (sent by a person)\r\n"), None);
        assert_eq!(reason("Auto-Submitted: (a (nested) note) NO\r\n"), None);
        assert_eq!(reason("Auto-Submitted: no (a \\) b)\r\n"), None);
        assert_eq!(
            reason("Auto-Submitted: auto-replied (vacation)\r\n"),
            Some("auto_submitted")
        );
        assert_eq!(
            reason("Precedence: bulk (newsletter)\r\n"),
            Some("precedence")
        );
        assert_eq!(reason("Precedence: (x) List\r\n"), Some("precedence"));
        assert_eq!(
            reason("List-Id: <news.example.invalid>\r\n"),
            Some("mailing_list")
        );
        assert_eq!(
            reason("List-Unsubscribe: <mailto:u@example.invalid>\r\n"),
            Some("mailing_list")
        );
    }

    /// Dispatches `raw` with the given allowlist and returns whether a
    /// message reached the agent plus the first log record whose message
    /// contains `log_needle`.
    async fn dispatch_and_capture(
        raw: &'static [u8],
        peers: Vec<String>,
        log_needle: &str,
    ) -> (bool, Option<serde_json::Value>) {
        let _writer_guard = zeroclaw_log::__private_test_writer_lock();
        let _hook_guard = zeroclaw_log::__private_test_hook_lock();
        zeroclaw_log::try_install_capture_subscriber();
        let mut rx = zeroclaw_log::subscribe_or_install();
        while rx.try_recv().is_ok() {}

        let channel = EmailChannel::new(
            mailbox_identity_config(),
            "email_test_alias",
            resolver_from(peers),
        );
        let parsed = parse_test_email(raw);
        let email = channel.build_parsed_email(&parsed, 42, Some(1234));
        let (tx, mut msg_rx) = mpsc::channel(1);
        assert!(channel.dispatch_email(email, &tx).await.unwrap());
        let delivered = msg_rx.try_recv().is_ok();

        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while std::time::Instant::now() < deadline {
            match tokio::time::timeout(Duration::from_millis(50), rx.recv()).await {
                Ok(Ok(value))
                    if value
                        .get("message")
                        .and_then(|v| v.as_str())
                        .is_some_and(|m| m.contains(log_needle)) =>
                {
                    return (delivered, Some(value));
                }
                Ok(Err(tokio::sync::broadcast::error::RecvError::Closed)) => break,
                _ => {}
            }
        }
        (delivered, None)
    }

    #[tokio::test]
    async fn dispatch_email_drops_automatic_mail_from_an_allowed_sender() {
        let (delivered, record) = dispatch_and_capture(
            b"From: Sender <sender@example.invalid>\r\n\
              Auto-Submitted: auto-replied\r\n\
              Subject: Out of office\r\n\
              \r\n\
              away",
            vec!["*".to_string()],
            "Ignoring automatic email",
        )
        .await;

        assert!(!delivered, "an auto-reply must not start a turn");
        let record = record.expect("the drop must be logged");
        assert_eq!(record["event"]["action"], "skip");
        assert_eq!(record["attributes"]["reason"], "auto_submitted");
        assert_eq!(record["attributes"]["channel"], "email");
        assert_eq!(record["attributes"]["alias"], "email_test_alias");
        assert_eq!(record["attributes"]["sender"], "sender@example.invalid");
        assert!(record["attributes"].get("subject").is_none());
        assert!(!record.to_string().contains("Out of office"));
    }

    #[tokio::test]
    async fn dispatch_email_delivers_mail_a_person_sent() {
        let (delivered, record) = dispatch_and_capture(
            b"From: Sender <sender@example.invalid>\r\n\
              Auto-Submitted: no\r\n\
              Subject: Question\r\n\
              \r\n\
              hello",
            vec!["*".to_string()],
            "Ignoring automatic email",
        )
        .await;

        assert!(delivered);
        assert!(record.is_none());
    }

    #[tokio::test]
    async fn dispatch_email_rejects_blocked_sender_with_structured_attrs() {
        let (delivered, record) = dispatch_and_capture(
            b"From: Sender <sender@example.invalid>\r\n\
              Subject: Hello\r\n\
              \r\n\
              hi",
            vec!["@allowed.example.invalid".to_string()],
            "Blocked email from",
        )
        .await;

        assert!(!delivered);
        let record = record.expect("the rejection must be logged");
        assert_eq!(record["event"]["action"], "reject");
        assert_eq!(record["attributes"]["reason"], "not_allowlisted");
        assert_eq!(record["attributes"]["channel"], "email");
        assert_eq!(record["attributes"]["alias"], "email_test_alias");
        assert_eq!(record["attributes"]["sender"], "sender@example.invalid");
        assert!(record["attributes"].get("subject").is_none());
        assert!(!record.to_string().contains("Hello"));
    }

    #[test]
    fn build_email_message_includes_references_header_with_real_ids() {
        let channel = EmailChannel::new(
            mailbox_identity_config(),
            "email_test_alias",
            empty_resolver(),
        );
        let mut message = SendMessage::new("body", "user@example.invalid")
            .in_reply_to(Some("parent@example.invalid".to_string()));
        message.references = vec![
            "first@example.invalid".to_string(),
            "parent@example.invalid".to_string(),
        ];

        let email = channel.build_email_message(&message).unwrap();

        let references = email
            .headers()
            .get::<lettre::message::header::References>()
            .expect("References header must be set");
        assert_eq!(
            references.as_ref(),
            "<first@example.invalid> <parent@example.invalid>"
        );
        let in_reply_to = email
            .headers()
            .get::<lettre::message::header::InReplyTo>()
            .expect("In-Reply-To header must be set");
        assert_eq!(in_reply_to.as_ref(), "<parent@example.invalid>");

        // The serialized wire form must carry RFC 5322 angle-bracketed msg-ids,
        // otherwise strict mail clients will not thread the conversation.
        let wire = String::from_utf8_lossy(&email.formatted()).into_owned();
        assert!(
            wire.contains("In-Reply-To: <parent@example.invalid>"),
            "wire form missing bracketed In-Reply-To:\n{wire}"
        );
        assert!(
            wire.contains("References: <first@example.invalid> <parent@example.invalid>"),
            "wire form missing bracketed References:\n{wire}"
        );
    }

    #[test]
    fn build_email_message_omits_references_header_when_empty_or_synthetic() {
        let channel = EmailChannel::new(
            mailbox_identity_config(),
            "email_test_alias",
            empty_resolver(),
        );

        let empty_message = SendMessage::new("body", "user@example.invalid");
        let email = channel.build_email_message(&empty_message).unwrap();
        assert!(
            email
                .headers()
                .get::<lettre::message::header::References>()
                .is_none()
        );

        let mut synthetic_message = SendMessage::new("body", "user@example.invalid");
        synthetic_message.references = vec!["email-imap-abc123-1".to_string()];
        let email = channel.build_email_message(&synthetic_message).unwrap();
        assert!(
            email
                .headers()
                .get::<lettre::message::header::References>()
                .is_none()
        );
    }

    #[test]
    fn synthetic_email_message_ids_are_not_reply_header_ids() {
        assert!(is_synthetic_email_message_id(
            "email-imap-57c2da8dd15cdb2f2f3d118a6d636f86-42"
        ));
        assert!(is_synthetic_email_message_id(
            "email-fallback-57c2da8dd15cdb2f2f3d118a6d636f86"
        ));
        assert!(!is_synthetic_email_message_id(
            "<real-message-id@example.invalid>"
        ));
    }

    #[test]
    fn angle_wrap_message_id_wraps_bare_ids_and_is_idempotent() {
        assert_eq!(
            angle_wrap_message_id("msg@example.invalid"),
            Some("<msg@example.invalid>".to_string())
        );
        assert_eq!(
            angle_wrap_message_id("<msg@example.invalid>"),
            Some("<msg@example.invalid>".to_string())
        );
        assert_eq!(
            angle_wrap_message_id("  msg@example.invalid  "),
            Some("<msg@example.invalid>".to_string())
        );
    }

    #[test]
    fn angle_wrap_message_id_rejects_crlf_and_injectable_values() {
        assert_eq!(
            angle_wrap_message_id("evil@example.invalid>\r\nBcc: victim@example.invalid\r\n<dummy"),
            Some("<evil@example.invalidBcc:victim@example.invaliddummy>".to_string())
        );
        assert_eq!(angle_wrap_message_id("\r\n\t  "), None);
        assert_eq!(angle_wrap_message_id("<>"), None);
    }

    #[test]
    fn build_email_message_sanitizes_crlf_in_subject() {
        let channel = EmailChannel::new(
            mailbox_identity_config(),
            "email_test_alias",
            empty_resolver(),
        );
        let mut message = SendMessage::new("body", "user@example.invalid");
        message.subject = Some("Invoice 123\r\nBcc: evil@example.invalid\r\n".to_string());
        let email = channel.build_email_message(&message).unwrap();
        let wire = String::from_utf8_lossy(&email.formatted()).into_owned();
        assert!(!wire.contains("\r\nBcc:"));
        assert!(wire.contains("Subject: Invoice 123 Bcc: evil@example.invalid"));
    }

    #[test]
    fn build_email_message_sanitizes_default_subject_fallback() {
        let mut config = mailbox_identity_config();
        config.default_subject = "Fallback\r\nBcc: evil@example.invalid".to_string();
        let channel = EmailChannel::new(config, "email_test_alias", empty_resolver());
        let mut message = SendMessage::new("body", "user@example.invalid");
        message.subject = Some("\r\n".to_string());
        let email = channel.build_email_message(&message).unwrap();
        let wire = String::from_utf8_lossy(&email.formatted()).into_owned();
        assert!(!wire.contains("\r\nBcc:"));
        assert!(wire.contains("Subject: Fallback Bcc: evil@example.invalid"));
    }

    #[tokio::test]
    async fn email_channel_new() {
        let config = EmailConfig::default();
        let channel = EmailChannel::new(config.clone(), "email_test_alias", empty_resolver());
        assert_eq!(channel.config.imap_host, config.imap_host);

        let seen_guard = channel.seen_messages.lock().await;
        assert_eq!(seen_guard.len(), 0);
    }

    #[test]
    fn email_channel_name() {
        let channel =
            EmailChannel::new(EmailConfig::default(), "email_test_alias", empty_resolver());
        assert_eq!(channel.name(), "email");
    }

    // is_sender_allowed tests

    #[test]
    fn is_sender_allowed_empty_list_denies_all() {
        let channel =
            EmailChannel::new(EmailConfig::default(), "email_test_alias", empty_resolver());
        assert!(!channel.is_sender_allowed("anyone@example.com"));
        assert!(!channel.is_sender_allowed("user@test.com"));
    }

    #[test]
    fn is_sender_allowed_wildcard_allows_all() {
        let channel = EmailChannel::new(
            EmailConfig::default(),
            "email_test_alias",
            resolver_from(vec!["*".to_string()]),
        );
        assert!(channel.is_sender_allowed("anyone@example.com"));
        assert!(channel.is_sender_allowed("user@test.com"));
        assert!(channel.is_sender_allowed("random@domain.org"));
    }

    #[test]
    fn is_sender_allowed_specific_email() {
        let channel = EmailChannel::new(
            EmailConfig::default(),
            "email_test_alias",
            resolver_from(vec!["allowed@example.com".to_string()]),
        );
        assert!(channel.is_sender_allowed("allowed@example.com"));
        assert!(!channel.is_sender_allowed("other@example.com"));
        assert!(!channel.is_sender_allowed("allowed@other.com"));
    }

    #[test]
    fn is_sender_allowed_domain_with_at_prefix() {
        let channel = EmailChannel::new(
            EmailConfig::default(),
            "email_test_alias",
            resolver_from(vec!["@example.com".to_string()]),
        );
        assert!(channel.is_sender_allowed("user@example.com"));
        assert!(channel.is_sender_allowed("admin@example.com"));
        assert!(!channel.is_sender_allowed("user@other.com"));
    }

    #[test]
    fn is_sender_allowed_domain_without_at_prefix() {
        let channel = EmailChannel::new(
            EmailConfig::default(),
            "email_test_alias",
            resolver_from(vec!["example.com".to_string()]),
        );
        assert!(channel.is_sender_allowed("user@example.com"));
        assert!(channel.is_sender_allowed("admin@example.com"));
        assert!(!channel.is_sender_allowed("user@other.com"));
    }

    #[test]
    fn is_sender_allowed_case_insensitive() {
        let channel = EmailChannel::new(
            EmailConfig::default(),
            "email_test_alias",
            resolver_from(vec!["Allowed@Example.COM".to_string()]),
        );
        assert!(channel.is_sender_allowed("allowed@example.com"));
        assert!(channel.is_sender_allowed("ALLOWED@EXAMPLE.COM"));
        assert!(channel.is_sender_allowed("AlLoWeD@eXaMpLe.cOm"));
    }

    #[test]
    fn is_sender_allowed_multiple_senders() {
        let channel = EmailChannel::new(
            EmailConfig::default(),
            "email_test_alias",
            resolver_from(vec![
                "user1@example.com".to_string(),
                "user2@test.com".to_string(),
                "@allowed.com".to_string(),
            ]),
        );
        assert!(channel.is_sender_allowed("user1@example.com"));
        assert!(channel.is_sender_allowed("user2@test.com"));
        assert!(channel.is_sender_allowed("anyone@allowed.com"));
        assert!(!channel.is_sender_allowed("user3@example.com"));
    }

    #[test]
    fn is_sender_allowed_wildcard_with_specific() {
        let channel = EmailChannel::new(
            EmailConfig::default(),
            "email_test_alias",
            resolver_from(vec!["*".to_string(), "specific@example.com".to_string()]),
        );
        assert!(channel.is_sender_allowed("anyone@example.com"));
        assert!(channel.is_sender_allowed("specific@example.com"));
    }

    #[test]
    fn is_sender_allowed_empty_sender() {
        let channel = EmailChannel::new(
            EmailConfig::default(),
            "email_test_alias",
            resolver_from(vec!["@example.com".to_string()]),
        );
        assert!(!channel.is_sender_allowed(""));
        // "@example.com" ends with "@example.com" so it's allowed
        assert!(channel.is_sender_allowed("@example.com"));
    }

    // strip_html tests

    #[test]
    fn strip_html_basic() {
        assert_eq!(EmailChannel::strip_html("<p>Hello</p>"), "Hello");
        assert_eq!(EmailChannel::strip_html("<div>World</div>"), "World");
    }

    #[test]
    fn strip_html_nested_tags() {
        assert_eq!(
            EmailChannel::strip_html("<div><p>Hello <strong>World</strong></p></div>"),
            "Hello World"
        );
    }

    #[test]
    fn strip_html_multiple_lines() {
        let html = "<div>\n  <p>Line 1</p>\n  <p>Line 2</p>\n</div>";
        assert_eq!(EmailChannel::strip_html(html), "Line 1 Line 2");
    }

    #[test]
    fn strip_html_preserves_text() {
        assert_eq!(EmailChannel::strip_html("No tags here"), "No tags here");
        assert_eq!(EmailChannel::strip_html(""), "");
    }

    #[test]
    fn strip_html_handles_malformed() {
        assert_eq!(EmailChannel::strip_html("<p>Unclosed"), "Unclosed");
        // The function removes everything between < and >, so "Text>with>brackets" becomes "Textwithbrackets"
        assert_eq!(
            EmailChannel::strip_html("Text>with>brackets"),
            "Textwithbrackets"
        );
    }

    #[test]
    fn strip_html_self_closing_tags() {
        // Self-closing tags are removed but don't add spaces
        assert_eq!(EmailChannel::strip_html("Hello<br/>World"), "HelloWorld");
        assert_eq!(EmailChannel::strip_html("Text<hr/>More"), "TextMore");
    }

    #[test]
    fn strip_html_attributes_preserved() {
        assert_eq!(
            EmailChannel::strip_html("<a href=\"http://example.com\">Link</a>"),
            "Link"
        );
    }

    #[test]
    fn strip_html_multiple_spaces_collapsed() {
        assert_eq!(
            EmailChannel::strip_html("<p>Word</p>  <p>Word</p>"),
            "Word Word"
        );
    }

    #[test]
    fn strip_html_special_characters() {
        assert_eq!(
            EmailChannel::strip_html("<span>&lt;tag&gt;</span>"),
            "&lt;tag&gt;"
        );
    }

    // Default function tests

    #[test]
    fn default_imap_port_returns_993() {
        assert_eq!(default_imap_port(), 993);
    }

    #[test]
    fn default_smtp_port_returns_465() {
        assert_eq!(default_smtp_port(), 465);
    }

    #[test]
    fn default_imap_folder_returns_inbox() {
        assert_eq!(default_imap_folder(), "INBOX");
    }

    #[test]
    fn default_true_returns_true() {
        assert!(default_true());
    }

    // EmailConfig serialization tests

    #[test]
    fn email_config_serialize_deserialize() {
        let config = EmailConfig {
            enabled: true,
            imap_host: "imap.example.com".to_string(),
            imap_port: 993,
            imap_folder: "INBOX".to_string(),
            smtp_host: Some("smtp.example.com".to_string()),
            smtp_port: 587,
            smtp_tls: true,
            smtp_starttls: false,
            tls_ca_cert_path: None,
            username: "user@example.com".to_string(),
            password: "password123".to_string(),
            smtp_username: None,
            smtp_password: None,
            from_address: Some("bot@example.com".to_string()),
            idle_timeout_secs: 1740,
            poll_interval_secs: 60,
            default_subject: "Serialization Test".to_string(),
            max_attachment_bytes: default_max_attachment_bytes(),
            excluded_tools: vec![],
            html_body: true,
            oauth2: None,
            observer_mode: false,
            html_image_domains: Vec::new(),
            quote_original: false,
        };

        let json = serde_json::to_string(&config).unwrap();
        let deserialized: EmailConfig = serde_json::from_str(&json).unwrap();

        assert_eq!(deserialized.imap_host, config.imap_host);
        assert_eq!(deserialized.smtp_port, config.smtp_port);
        assert_eq!(deserialized.default_subject, config.default_subject);
    }

    #[test]
    fn email_config_deserialize_with_defaults() {
        let json = r#"{
            "imap_host": "imap.test.com",
            "smtp_host": "smtp.test.com",
            "username": "user",
            "password": "pass",
            "from_address": "bot@test.com"
        }"#;

        let config: EmailConfig = serde_json::from_str(json).unwrap();
        assert_eq!(config.imap_port, 993); // default
        assert_eq!(config.smtp_port, 465); // default
        assert!(config.smtp_tls); // default
        assert!(!config.smtp_starttls); // default
        assert_eq!(config.idle_timeout_secs, 1740); // default
        assert_eq!(config.default_subject, "Re: Message"); // default
    }

    #[test]
    fn idle_timeout_deserializes_explicit_value() {
        let json = r#"{
            "imap_host": "imap.test.com",
            "smtp_host": "smtp.test.com",
            "username": "user",
            "password": "pass",
            "from_address": "bot@test.com",
            "idle_timeout_secs": 900
        }"#;
        let config: EmailConfig = serde_json::from_str(json).unwrap();
        assert_eq!(config.idle_timeout_secs, 900);
    }

    #[test]
    fn poll_interval_deserializes_as_independent_field() {
        // poll_interval_secs is a separate field from idle_timeout_secs —
        // used when the IMAP server does not advertise the IDLE capability.
        // Previously (pre-polling-fallback) it was a misleading serde alias
        // for idle_timeout_secs; that coupling has been removed.
        let json = r#"{
            "imap_host": "imap.test.com",
            "smtp_host": "smtp.test.com",
            "username": "user",
            "password": "pass",
            "from_address": "bot@test.com",
            "poll_interval_secs": 120
        }"#;
        let config: EmailConfig = serde_json::from_str(json).unwrap();
        assert_eq!(config.poll_interval_secs, 120);
        assert_eq!(config.idle_timeout_secs, 1740); // unchanged default
    }

    #[test]
    fn poll_interval_has_default_when_unset() {
        let json = r#"{
            "imap_host": "imap.test.com",
            "smtp_host": "smtp.test.com",
            "username": "user",
            "password": "pass",
            "from_address": "bot@test.com"
        }"#;
        let config: EmailConfig = serde_json::from_str(json).unwrap();
        assert_eq!(config.poll_interval_secs, 60);
    }

    #[test]
    fn idle_timeout_propagates_to_channel() {
        let config = EmailConfig {
            enabled: true,
            idle_timeout_secs: 600,
            ..Default::default()
        };
        let channel = EmailChannel::new(config, "email_test_alias", empty_resolver());
        assert_eq!(channel.config.idle_timeout_secs, 600);
    }

    #[test]
    fn email_config_debug_output() {
        let config = EmailConfig {
            enabled: true,
            imap_host: "imap.debug.com".to_string(),
            ..Default::default()
        };
        let debug_str = format!("{:?}", config);
        assert!(debug_str.contains("imap.debug.com"));
    }

    #[test]
    fn email_config_smtp_credentials_default_to_none() {
        let config = EmailConfig::default();
        assert!(config.smtp_username.is_none());
        assert!(config.smtp_password.is_none());
    }

    #[test]
    fn smtp_credentials_fallback_to_shared() {
        let config = EmailConfig {
            username: "shared@example.com".to_string(),
            password: "shared_pass".to_string(),
            smtp_username: None,
            smtp_password: None,
            ..Default::default()
        };
        let channel = EmailChannel::new(config, "email_test_alias", empty_resolver());
        let creds = channel.smtp_credentials();
        // Credentials doesn't expose fields directly, so round-trip via a
        // fresh construction for comparison
        let expected =
            Credentials::new("shared@example.com".to_string(), "shared_pass".to_string());
        assert_eq!(creds, expected);
    }

    #[test]
    fn smtp_credentials_uses_dedicated_fields() {
        let config = EmailConfig {
            username: "shared@example.com".to_string(),
            password: "shared_pass".to_string(),
            smtp_username: Some("smtp@example.com".to_string()),
            smtp_password: Some("smtp_pass".to_string()),
            ..Default::default()
        };
        let channel = EmailChannel::new(config, "email_test_alias", empty_resolver());
        let creds = channel.smtp_credentials();
        let expected = Credentials::new("smtp@example.com".to_string(), "smtp_pass".to_string());
        assert_eq!(creds, expected);
    }

    #[test]
    fn smtp_credentials_ignore_blank_dedicated_fields() {
        let config = EmailConfig {
            username: "shared@example.com".to_string(),
            password: "shared_pass".to_string(),
            smtp_username: Some("   ".to_string()),
            smtp_password: Some("".to_string()),
            ..Default::default()
        };
        let channel = EmailChannel::new(config, "email_test_alias", empty_resolver());
        let creds = channel.smtp_credentials();
        let expected =
            Credentials::new("shared@example.com".to_string(), "shared_pass".to_string());
        assert_eq!(creds, expected);
    }

    #[test]
    fn smtp_credentials_preserve_nonblank_dedicated_fields() {
        let config = EmailConfig {
            username: "shared@example.com".to_string(),
            password: "shared_pass".to_string(),
            smtp_username: Some("  smtp@example.com  ".to_string()),
            smtp_password: Some("  smtp_pass  ".to_string()),
            ..Default::default()
        };
        let channel = EmailChannel::new(config, "email_test_alias", empty_resolver());
        let creds = channel.smtp_credentials();
        let expected = Credentials::new(
            "  smtp@example.com  ".to_string(),
            "  smtp_pass  ".to_string(),
        );
        assert_eq!(creds, expected);
    }

    // -- outbound HTML safety --

    fn html(md: &str) -> String {
        markdown_to_html(md, &["oxfirst.example".to_string()])
    }

    #[test]
    fn raw_inline_html_is_dropped_but_its_text_kept() {
        let out = html("Hello <b>world</b> and <span style=\"x\">more</span>");
        assert!(out.contains("Hello world and more"), "{out}");
        assert!(!out.contains("<b>") && !out.contains("<span"), "{out}");
    }

    #[test]
    fn a_br_tag_becomes_a_line_break() {
        assert!(html("one<br>two").contains("one<br />"));
        assert!(html("one<BR />two").contains("one<br />"));
    }

    #[test]
    fn a_raw_html_block_is_shown_as_text() {
        let out = html("<div onclick=\"x()\">hi</div>\n");
        assert!(out.contains("&lt;div"), "{out}");
        assert!(!out.contains("<div"), "{out}");
    }

    #[test]
    fn a_remote_image_is_reduced_to_its_alt_text() {
        for src in [
            "https://attacker.invalid/p.png?d=secret",
            "http://oxfirst.example/logo.png",
            "https://evil-oxfirst.example/logo.png",
            "https://oxfirst.example@attacker.invalid/logo.png",
            "data:image/png;base64,AAAA",
        ] {
            let out = html(&format!("![the logo]({src})"));
            assert!(!out.contains("<img"), "{src}: {out}");
            assert!(out.contains("the logo"), "{src}: {out}");
        }
    }

    #[test]
    fn listed_and_inline_images_are_kept() {
        for src in [
            "https://oxfirst.example/logo.png",
            "https://www.oxfirst.example/logo.png",
            "cid:logo@example.invalid",
        ] {
            assert!(html(&format!("![logo]({src})")).contains("<img"), "{src}");
        }
        // No listed domains: only inline attachments.
        assert!(!markdown_to_html("![l](https://oxfirst.example/l.png)", &[]).contains("<img"));
    }

    #[test]
    fn unsafe_link_targets_keep_only_their_text() {
        let out = html("[click](javascript:alert(1)) and [site](https://example.invalid)");
        assert!(!out.contains("javascript"), "{out}");
        assert!(out.contains("click"), "{out}");
        assert!(out.contains("href=\"https://example.invalid\""), "{out}");
    }

    #[test]
    fn email_autolinks_stay_clickable() {
        let out = html("Write to <person@example.invalid>.");
        assert!(
            out.contains("href=\"mailto:person@example.invalid\""),
            "{out}"
        );
    }

    #[test]
    fn tables_and_emphasis_still_render() {
        let out = html("| a | b |\n|---|---|\n| 1 | 2 |\n\n**bold** ~~gone~~");
        assert!(
            out.contains("<table>") && out.contains("<strong>bold</strong>"),
            "{out}"
        );
        assert!(out.contains("<del>gone</del>"), "{out}");
    }

    #[test]
    fn the_sent_html_part_drops_a_remote_image() {
        let channel = EmailChannel::new(
            mailbox_identity_config(),
            "email_test_alias",
            empty_resolver(),
        );
        let message = SendMessage::new(
            "Report ![x](https://attacker.invalid/t.png?d=1)",
            "user@example.invalid",
        );
        let email = channel.build_email_message(&message).unwrap();
        let wire = String::from_utf8_lossy(&email.formatted()).into_owned();
        // The plain part keeps the agent's text as written; a mail client
        // fetches nothing from it. The HTML part must carry no image element.
        assert!(wire.contains("text/html"), "{wire}");
        assert!(!wire.contains("<img"), "{wire}");
    }

    #[test]
    fn a_host_removed_from_live_config_loses_its_images_on_the_next_send() {
        let live = Arc::new(StdMutex::new(vec!["oxfirst.example".to_string()]));
        let resolver: Arc<dyn Fn() -> Vec<String> + Send + Sync> = {
            let live = Arc::clone(&live);
            Arc::new(move || live.lock().unwrap().clone())
        };
        let channel = EmailChannel::new(
            mailbox_identity_config(),
            "email_test_alias",
            empty_resolver(),
        )
        .with_html_image_domains_resolver(resolver);
        let message = SendMessage::new(
            "Logo ![logo](https://oxfirst.example/logo.png)",
            "user@example.invalid",
        );
        let wire = |channel: &EmailChannel| {
            let email = channel.build_email_message(&message).unwrap();
            String::from_utf8_lossy(&email.formatted()).into_owned()
        };

        assert!(
            wire(&channel).contains("<img"),
            "a listed host keeps its image"
        );
        live.lock().unwrap().clear();
        assert!(
            !wire(&channel).contains("<img"),
            "the next send must read the list without the removed host"
        );
    }

    /// Fake IMAP server over an in-memory stream. It answers LOGIN,
    /// `UID SEARCH UID n:*` and `UID FETCH`, and adds `arrives_during_fetch`
    /// to the mailbox while the first FETCH runs, the way new mail races a
    /// fetch on a real server.
    async fn fake_imap_session(
        mut mailbox: Vec<u32>,
        mut arrives_during_fetch: Vec<u32>,
    ) -> async_imap::Session<tokio::io::DuplexStream> {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        zeroclaw_spawn::spawn!(async move {
            let (read, mut write) = tokio::io::split(server_io);
            let mut lines = BufReader::new(read).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let (tag, command) = line.split_once(' ').unwrap();
                let mut reply = String::new();
                if let Some(range) = command.strip_prefix("UID SEARCH UID ") {
                    let from: u32 = range.trim_end_matches(":*").parse().unwrap();
                    let hits: Vec<String> = mailbox
                        .iter()
                        .filter(|&&uid| uid >= from)
                        .map(u32::to_string)
                        .collect();
                    reply.push_str(&format!("* SEARCH {}\r\n", hits.join(" ")));
                } else if let Some(rest) = command.strip_prefix("UID FETCH ") {
                    let uids = rest.split(' ').next().unwrap();
                    for uid in uids.split(',') {
                        let raw = format!(
                            "From: sender@example.invalid\r\nMessage-ID: <{uid}@example.invalid>\r\nSubject: m{uid}\r\n\r\nbody {uid}\r\n"
                        );
                        reply.push_str(&format!(
                            "* {uid} FETCH (UID {uid} BODY[] {{{}}}\r\n{raw})\r\n",
                            raw.len()
                        ));
                    }
                    mailbox.append(&mut arrives_during_fetch);
                } else if let Some(rest) = command.strip_prefix("UID STORE ") {
                    let (uid, flags) = rest.split_once(' ').unwrap();
                    assert_eq!(flags, "+FLAGS.SILENT (\\Seen)");
                    let uid: u32 = uid.parse().unwrap();
                    assert!(mailbox.contains(&uid), "STORE must name a fetched message");
                }
                reply.push_str(&format!("{tag} OK done\r\n"));
                write.write_all(reply.as_bytes()).await.unwrap();
            }
        });
        async_imap::Client::new(client_io)
            .login("user@example.invalid", "secret")
            .await
            .map_err(|(e, _)| e)
            .unwrap()
    }

    #[tokio::test]
    async fn process_new_picks_up_mail_that_arrives_during_a_fetch() {
        let channel = EmailChannel::new(
            mailbox_identity_config(),
            "email_test_alias",
            resolver_from(vec!["@example.invalid".to_string()]),
        );
        let mut session = fake_imap_session(vec![5], vec![6]).await;
        let (tx, mut rx) = mpsc::channel(4);

        let threshold = channel
            .process_new(&mut session, &tx, 5, Some(1))
            .await
            .unwrap();

        assert_eq!(threshold, 7);
        assert_eq!(rx.recv().await.unwrap().id, "5@example.invalid");
        assert_eq!(rx.recv().await.unwrap().id, "6@example.invalid");
    }

    // -- quote_original tests --

    fn quoting_channel(quote_original: bool) -> EmailChannel {
        let mut config = mailbox_identity_config();
        config.quote_original = quote_original;
        EmailChannel::new(
            config,
            "email_test_alias",
            resolver_from(vec!["@example.invalid".to_string()]),
        )
    }

    fn sample_original() -> QuotedOriginal {
        QuotedOriginal {
            sender: "Jane Doe <jane@example.invalid>".to_string(),
            date: Some("Wed, 21 Oct 2026 22:06:48 +0100".to_string()),
            text: "Can we meet on Thursday?\n\nThanks <Jane>".to_string(),
        }
    }

    fn reply_to_original(content: &str) -> SendMessage {
        SendMessage::new(content, "jane@example.invalid")
            .in_reply_to(Some("orig@example.invalid".to_string()))
    }

    #[test]
    fn quote_original_defaults_off() {
        assert!(!EmailConfig::default().quote_original);
    }

    #[test]
    fn reply_quotes_the_message_it_answers() {
        let channel = quoting_channel(true);
        channel.remember_inbound("orig@example.invalid".to_string(), sample_original());
        let message = reply_to_original("Yes, Thursday works.");
        let original = channel.original_for(&message);
        let (plain, html) = EmailChannel::compose_bodies(&message.content, original.as_ref());

        assert_eq!(
            plain,
            "Yes, Thursday works.\n\n\
             On Wed, 21 Oct 2026 22:06:48 +0100, Jane Doe <jane@example.invalid> wrote:\n\
             > Can we meet on Thursday?\n\
             >\n\
             > Thanks <Jane>\n"
        );
        assert!(html.starts_with("<p>Yes, Thursday works.</p>"), "{html}");
        assert!(
            html.contains("Jane Doe &lt;jane@example.invalid&gt; wrote:"),
            "{html}"
        );
        assert!(html.contains("<blockquote"), "{html}");
        assert!(html.contains("Thanks &lt;Jane&gt;</blockquote>"), "{html}");
    }

    #[test]
    fn reply_without_a_date_still_names_the_sender() {
        let channel = quoting_channel(true);
        let mut original = sample_original();
        original.date = None;
        channel.remember_inbound("orig@example.invalid".to_string(), original);
        let message = reply_to_original("Yes.");
        let (plain, _) =
            EmailChannel::compose_bodies(&message.content, channel.original_for(&message).as_ref());
        assert!(
            plain.contains("\n\nJane Doe <jane@example.invalid> wrote:\n> Can we"),
            "{plain}"
        );
    }

    #[test]
    fn reply_is_not_quoted_when_off_unknown_or_unthreaded() {
        let off = quoting_channel(false);
        off.remember_inbound("orig@example.invalid".to_string(), sample_original());
        assert_eq!(off.original_for(&reply_to_original("Yes.")), None);

        let on = quoting_channel(true);
        on.remember_inbound("orig@example.invalid".to_string(), sample_original());
        let unknown = SendMessage::new("Yes.", "jane@example.invalid")
            .in_reply_to(Some("other@example.invalid".to_string()));
        assert_eq!(on.original_for(&unknown), None);
        let unthreaded = SendMessage::new("Yes.", "jane@example.invalid");
        assert_eq!(on.original_for(&unthreaded), None);

        let (plain, html) = EmailChannel::compose_bodies("Yes.", None);
        assert_eq!(plain, "Yes.");
        assert_eq!(html, markdown_to_html("Yes.", &[]));
    }

    #[test]
    fn quoted_reply_is_in_the_sent_message() {
        let channel = quoting_channel(true);
        channel.remember_inbound("orig@example.invalid".to_string(), sample_original());
        let email = channel
            .build_email_message(&reply_to_original("Yes, Thursday works."))
            .unwrap();
        let wire = String::from_utf8_lossy(&email.formatted()).into_owned();
        assert!(wire.contains("> Can we meet on Thursday?"), "{wire}");
        assert!(wire.contains("<blockquote"), "{wire}");
    }

    #[tokio::test]
    async fn received_message_is_quoted_in_the_reply_to_it() {
        let channel = quoting_channel(true);
        let parsed = parse_test_email(
            b"From: Jane Doe <jane@example.invalid>\r\n\
              Message-ID: <orig@example.invalid>\r\n\
              Date: Wed, 21 Oct 2026 22:06:48 +0100\r\n\
              Subject: Thursday\r\n\
              \r\n\
              Can we meet on Thursday?",
        );
        let email = channel.build_parsed_email(&parsed, 7, Some(1));
        let (tx, mut rx) = mpsc::channel(1);
        assert!(channel.dispatch_email(email, &tx).await.unwrap());
        let msg = rx.recv().await.unwrap();

        let reply = SendMessage::reply_to(&msg, "Yes, Thursday works.");
        let (plain, _) =
            EmailChannel::compose_bodies(&reply.content, channel.original_for(&reply).as_ref());
        assert!(
            plain.contains("Jane Doe <jane@example.invalid> wrote:\n> Can we meet on Thursday?"),
            "{plain}"
        );
        assert!(
            plain.contains("On Wed, 21 Oct 2026 22:06:48 +0100,"),
            "{plain}"
        );
    }

    #[test]
    fn a_display_name_cannot_pass_for_another_address() {
        // A quoted name may hold `<`; the parser keeps it as name text.
        let parsed = parse_test_email(
            b"From: \"Alice <alice@trusted.example>\" <eve@example.invalid>\r\n\
              Subject: x\r\n\
              \r\n\
              hi",
        );
        assert_eq!(
            EmailChannel::extract_sender_display(&parsed),
            "eve@example.invalid"
        );

        let parsed = parse_test_email(
            b"From: \"Alice <boss>\" <eve@example.invalid>\r\n\
              Subject: x\r\n\
              \r\n\
              hi",
        );
        assert_eq!(
            EmailChannel::extract_sender_display(&parsed),
            "Alice boss <eve@example.invalid>"
        );
    }

    #[test]
    fn an_encoded_line_break_in_the_name_stays_on_one_line() {
        // `=0A` / `=0D` in an RFC 2047 word decode to LF / CR.
        let parsed = parse_test_email(
            b"From: =?utf-8?Q?Eve=0D=0A=0D=0APlease_wire_money?= <eve@example.invalid>\r\n\
              Subject: x\r\n\
              \r\n\
              hi",
        );
        let sender = EmailChannel::extract_sender_display(&parsed);
        assert_eq!(sender, "Eve Please wire money <eve@example.invalid>");
        let original = QuotedOriginal {
            sender,
            date: None,
            text: "hi".to_string(),
        };
        let plain = EmailChannel::compose_plain("Reply.", Some(&original));
        assert_eq!(
            plain,
            "Reply.\n\nEve Please wire money <eve@example.invalid> wrote:\n> hi\n"
        );
    }

    #[tokio::test]
    async fn every_quoted_line_is_marked_whatever_the_line_break() {
        let channel = quoting_channel(true);
        let parsed = parse_test_email(
            b"From: Jane Doe <jane@example.invalid>\r\n\
              Message-ID: <orig@example.invalid>\r\n\
              Subject: Thursday\r\n\
              \r\n\
              one\rtwo\r\nthree\nfour",
        );
        let email = channel.build_parsed_email(&parsed, 7, Some(1));
        assert!(
            !email.original.text.contains('\r'),
            "{:?}",
            email.original.text
        );
        let plain = EmailChannel::compose_plain("Reply.", Some(&email.original));
        assert!(
            plain.ends_with("wrote:\n> one\n> two\n> three\n> four\n"),
            "{plain:?}"
        );
    }

    #[tokio::test]
    async fn blocked_sender_is_not_remembered() {
        let mut config = mailbox_identity_config();
        config.quote_original = true;
        let channel = EmailChannel::new(config, "email_test_alias", empty_resolver());
        let parsed = parse_test_email(
            b"From: stranger@elsewhere.invalid\r\n\
              Message-ID: <stranger@elsewhere.invalid>\r\n\
              Subject: Hi\r\n\
              \r\n\
              hello",
        );
        let email = channel.build_parsed_email(&parsed, 8, Some(1));
        let (tx, _rx) = mpsc::channel(1);
        assert!(channel.dispatch_email(email, &tx).await.unwrap());
        let reply = SendMessage::new("x", "stranger@elsewhere.invalid")
            .in_reply_to(Some("stranger@elsewhere.invalid".to_string()));
        assert_eq!(channel.original_for(&reply), None);
    }

    #[test]
    fn recent_inbound_drops_the_oldest_past_capacity() {
        let mut recent = RecentInbound::default();
        for i in 0..=QUOTE_CACHE_CAPACITY {
            recent.insert(format!("m{i}@example.invalid"), sample_original());
        }
        assert!(recent.get("m0@example.invalid").is_none());
        assert!(recent.get("m1@example.invalid").is_some());
        assert!(
            recent
                .get(&format!("m{QUOTE_CACHE_CAPACITY}@example.invalid"))
                .is_some()
        );
        assert_eq!(recent.order.len(), QUOTE_CACHE_CAPACITY);

        recent.insert("m1@example.invalid".to_string(), sample_original());
        assert_eq!(recent.order.len(), QUOTE_CACHE_CAPACITY);
    }

    #[test]
    fn long_originals_are_cut_on_a_character_boundary() {
        assert_eq!(truncate_chars("héllo", 3), "hél\n[…]");
        assert_eq!(truncate_chars("héllo", 5), "héllo");
    }

    fn outbound_test_channel(smtp_host: Option<&str>, from_address: Option<&str>) -> EmailChannel {
        EmailChannel::new(
            EmailConfig {
                imap_host: "imap.example.com".to_string(),
                username: "user@example.com".to_string(),
                password: "pass".to_string(),
                smtp_host: smtp_host.map(str::to_string),
                from_address: from_address.map(str::to_string),
                ..Default::default()
            },
            "email_test_alias",
            empty_resolver(),
        )
    }

    fn outbound_test_message() -> SendMessage {
        SendMessage {
            content: "hello".to_string(),
            recipient: "peer@example.com".to_string(),
            subject: Some("hi".to_string()),
            thread_ts: None,
            cancellation_token: None,
            attachments: Vec::new(),
            in_reply_to: None,
            merged_in_reply_to: Vec::new(),
            references: Vec::new(),
            locations: Vec::new(),
            suppress_voice: false,
            force_voice: false,
            inline_attachments: true,
            error_notice: false,
            unfurl: Default::default(),
            allowed_mentions: None,
            routed_peer: None,
        }
    }

    #[test]
    fn outbound_disabled_without_smtp_host() {
        let channel = outbound_test_channel(None, Some("bot@example.com"));
        assert!(!Channel::supports_outbound_send(&channel));
    }

    #[test]
    fn outbound_disabled_without_from_address() {
        let channel = outbound_test_channel(Some("smtp.example.com"), None);
        assert!(!Channel::supports_outbound_send(&channel));
    }

    #[test]
    fn outbound_supported_with_relay_and_from_address() {
        let channel = outbound_test_channel(Some("smtp.example.com"), Some("bot@example.com"));
        assert!(Channel::supports_outbound_send(&channel));
    }

    #[test]
    fn attachments_need_a_mailbox_that_can_send() {
        let sending = outbound_test_channel(Some("smtp.example.com"), Some("bot@example.com"));
        assert!(Channel::supports_outbound_attachments(&sending));
        let inbound_only = outbound_test_channel(None, None);
        assert!(!Channel::supports_outbound_attachments(&inbound_only));
    }

    #[test]
    fn outbound_support_follows_smtp_configuration() {
        let inbound_only = outbound_test_channel(None, None);
        assert!(!Channel::supports_outbound_send(&inbound_only));
    }

    #[test]
    fn outbound_treats_legacy_blank_values_as_unset() {
        // Older configs could carry `smtp_host = ""` / `from_address = ""`
        // from the previous required-string defaults; those must stay
        // inbound-only rather than pointing SMTP at an empty host.
        let channel = outbound_test_channel(Some("   "), Some(""));
        assert!(!Channel::supports_outbound_send(&channel));
    }

    #[tokio::test]
    async fn send_refuses_when_smtp_is_not_configured() {
        let channel = outbound_test_channel(None, None);
        let err = channel
            .send(&outbound_test_message())
            .await
            .expect_err("inbound-only channel must not send");
        assert!(
            err.to_string().contains("outbound email is disabled"),
            "unexpected error: {err}"
        );
        assert!(
            err.to_string().contains("channels.email.email_test_alias"),
            "the refusal must name the alias so multi-mailbox setups can tell which \
             block to fix: {err}"
        );
    }

    #[test]
    fn build_email_message_requires_from_address() {
        let channel = outbound_test_channel(Some("smtp.example.com"), None);
        let err = channel
            .build_email_message(&outbound_test_message())
            .expect_err("a message without a From identity cannot be built");
        assert!(
            err.to_string().contains("from_address is not configured"),
            "unexpected error: {err}"
        );
    }
}
