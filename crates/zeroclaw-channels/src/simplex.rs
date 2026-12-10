//! SimpleX transport adapter. The official CLI owns identities, encrypted
//! messaging and call signaling; its external WebRTC bridge owns live media.
//! Config and peer_groups remain the live policy authority at every boundary.
use crate::voice::live::{LiveVoiceAudio, LiveVoiceCall, LiveVoiceSession};
use anyhow::{Context, Result, ensure};
use async_trait::async_trait;
use base64::Engine as _;
use parking_lot::Mutex;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    sync::Arc,
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    sync::{mpsc, oneshot, watch},
    task::JoinSet,
};
use tokio_util::sync::CancellationToken;
use zeroclaw_api::channel::{Channel, ChannelControl, ChannelMessage, ProgressEvent, SendMessage};
use zeroclaw_config::live::{ConfigRevision, LiveConfigHandle};

#[cfg(feature = "simplex-native-call")]
mod call_crypto;
mod cli;
mod format;
mod ingress;
mod live_text;
#[cfg(feature = "simplex-native-call")]
mod native_call;
mod note_audio;
mod notes;
mod recovery;

const RPC_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_FRAME: u64 = 8 * 1024 * 1024;
const MAX_CONCURRENT_BATCH_TRANSCRIPTIONS: usize = 2;
const MAX_PENDING_ORDERED_MESSAGES: usize = 32;
const SIMPLEX_BOT_COMMANDS: [(&str, &str); 7] = [
    ("new", "channel-simplex-cmd-new-label"),
    ("clear", "channel-simplex-cmd-clear-label"),
    ("stop", "channel-simplex-cmd-stop-label"),
    ("thinking", "channel-simplex-cmd-thinking-label"),
    ("model", "channel-simplex-cmd-model-label"),
    ("models", "channel-simplex-cmd-models-label"),
    ("config", "channel-simplex-cmd-config-label"),
];

fn simplex_bot_commands() -> Vec<Value> {
    SIMPLEX_BOT_COMMANDS
        .into_iter()
        .map(|(keyword, label_key)| {
            json!({
                "type": "command",
                "keyword": keyword,
                "label": zeroclaw_runtime::i18n::get_required_cli_string(label_key),
            })
        })
        .collect()
}

fn bridge_result(value: Value) -> Result<()> {
    if value["ok"] == true {
        return Ok(());
    }
    if value["not_delivered"] == true && value["no_resend"] != true {
        anyhow::bail!("simplex_bridge_command_rejected");
    }
    Err(zeroclaw_api::channel::FinalizeUncertainDelivery {
        reason: "simplex_bridge_acceptance_unconfirmed".into(),
    }
    .into())
}

#[derive(Clone)]
pub struct SimplexChannel {
    inner: Arc<Inner>,
}
struct Inner {
    alias: String,
    config: LiveConfigHandle,
    writer: Mutex<Option<mpsc::Sender<Value>>>,
    pending: Mutex<HashMap<String, oneshot::Sender<Value>>>,
    drafts: Mutex<HashMap<String, VoiceDraft>>,
    native_live: Mutex<HashMap<String, Arc<tokio::sync::Mutex<live_text::LiveText>>>>,
    #[cfg(feature = "simplex-native-call")]
    native_call: Mutex<Option<Arc<native_call::Call>>>,
    native_notes: Mutex<notes::Notes>,
    native_note_uploads: tokio::sync::Semaphore,
    recognition: Mutex<HashMap<String, CallRecognition>>,
    /// Creates the unfinished spoken turn from completed STT chunks. It is
    /// neither durable chat history nor a policy snapshot; only the assembled
    /// turn enters shared dispatch, once silence closes it.
    transcripts: Mutex<HashMap<(String, String), String>>,
    /// Invalidates queued or running call transcription after call control.
    /// Entries exist only for active calls; ordinary text and notes use local
    /// tokens and never allocate here.
    call_transcriptions: Mutex<HashMap<(String, String), CancellationToken>>,
    cancel: Mutex<CancellationToken>,
}
/// Owns the backend connection and its event pump for one call, not policy.
struct CallRecognition {
    audio: LiveVoiceAudio,
    endpoint: String,
    events: tokio::task::JoinHandle<()>,
}
impl Drop for CallRecognition {
    fn drop(&mut self) {
        self.events.abort();
    }
}
struct SimplexLiveCall {
    inner: std::sync::Weak<Inner>,
    contact: String,
    call: String,
    tx: mpsc::Sender<ChannelMessage>,
}

#[async_trait]
impl LiveVoiceCall for SimplexLiveCall {
    fn is_current(&self, endpoint: &str) -> bool {
        self.inner.upgrade().is_some_and(|inner| {
            let channel = SimplexChannel { inner };
            channel.stream_authorized(&self.contact, &self.call)
                && channel
                    .inner
                    .recognition
                    .lock()
                    .get(&self.call)
                    .is_some_and(|resource| resource.endpoint == endpoint)
        })
    }

    async fn interrupt(&self, utterance: &str) -> Result<()> {
        let channel = SimplexChannel {
            inner: self.inner.upgrade().context("simplex_channel_closed")?,
        };
        let (contact, call) = (&self.contact, &self.call);
        let reply = channel.request_reply(json!({"type":"speech_start","contact":contact,"call_id":call,"utterance_id":utterance})).await?;
        let observation = &reply["observation"];
        ensure!(
            observation["contact"] == *contact
                && observation["call_id"] == *call
                && observation["scope"] == format!("{call}/{utterance}"),
            "simplex_playback_scope_mismatch"
        );
        channel
            .playback_observation(observation, &self.tx, true)
            .await?;
        if let Err(error) = channel.cancel_call_drafts(contact, call).await {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                    .with_attrs(json!({"error": error.to_string()})),
                "simplex_live_draft_cancel_failed"
            );
        }
        Ok(())
    }

    async fn dispatch(&self, utterance: &str, text: String) -> Result<()> {
        let channel = SimplexChannel {
            inner: self.inner.upgrade().context("simplex_channel_closed")?,
        };
        let (contact, call) = (&self.contact, &self.call);
        let scope = format!("{call}/{utterance}");
        let message = json!({"contact":contact,"call_id":call,"scope":scope,"id":scope});
        let generation = channel.call_transcription_generation(contact, call);
        channel
            .dispatch_message(&message, text, true, true, &generation, &self.tx)
            .await
    }
}
struct PendingRequest<'a> {
    inner: &'a Inner,
    id: String,
}
impl Drop for PendingRequest<'_> {
    fn drop(&mut self) {
        self.inner.pending.lock().remove(&self.id);
    }
}

fn bridge_command(program: &str, args: &[String]) -> tokio::process::Command {
    let mut command = tokio::process::Command::new(program);
    command
        .args(args)
        .env_clear()
        .envs(std::env::vars_os().filter(|(key, _)| {
            key.to_str().is_some_and(|key| {
                matches!(
                    key,
                    "PATH"
                        | "HOME"
                        | "TMPDIR"
                        | "TMP"
                        | "TEMP"
                        | "LANG"
                        | "LANGUAGE"
                        | "CHROMIUM_PATH"
                        | "SIMPLEX_CALL_ASSETS"
                        | "SystemRoot"
                        | "USERPROFILE"
                        | "XDG_RUNTIME_DIR"
                        | "XDG_CACHE_HOME"
                        | "XDG_CONFIG_HOME"
                        | "XDG_DATA_HOME"
                ) || key.starts_with("LC_")
            })
        }));
    #[cfg(unix)]
    command.process_group(0);
    command
}

async fn stop_bridge(child: &mut tokio::process::Child) -> Result<()> {
    match tokio::time::timeout(Duration::from_secs(3), child.wait()).await {
        Ok(status) => {
            status?;
        }
        Err(_) => {
            #[cfg(unix)]
            if let Some(pid) = child.id().and_then(|id| i32::try_from(id).ok()) {
                // The unreaped child owns this process group. Kill its media
                // subprocesses before reaping the group leader.
                unsafe {
                    libc::kill(-pid, libc::SIGKILL);
                }
            }
            child.kill().await?;
        }
    }
    Ok(())
}

impl SimplexChannel {
    pub fn new(alias: String, config: LiveConfigHandle) -> Self {
        Self {
            inner: Arc::new(Inner {
                alias,
                config,
                writer: Mutex::new(None),
                pending: Mutex::new(HashMap::new()),
                drafts: Mutex::new(HashMap::new()),
                native_live: Mutex::new(HashMap::new()),
                #[cfg(feature = "simplex-native-call")]
                native_call: Mutex::default(),
                native_notes: Mutex::default(),
                native_note_uploads: tokio::sync::Semaphore::new(2),
                recognition: Mutex::new(HashMap::new()),
                transcripts: Mutex::new(HashMap::new()),
                call_transcriptions: Mutex::new(HashMap::new()),
                cancel: Mutex::new(CancellationToken::new()),
            }),
        }
    }
    fn allowed(&self, contact: &str, voice: bool) -> bool {
        if !contact.parse::<u64>().is_ok_and(|id| id > 0)
            || !contact.bytes().all(|b| b.is_ascii_digit())
        {
            return false;
        }
        let config = self.inner.config.read();
        let peers = config.channel_external_peers("simplex", &self.inner.alias);
        config
            .channels
            .simplex
            .get(&self.inner.alias)
            .is_some_and(|c| c.enabled && (!voice || c.calls_enabled))
            && config
                .agent_for_channel(&format!("simplex.{}", self.inner.alias))
                .is_some()
            && peers
                .iter()
                .any(|id| zeroclaw_config::schema::peer_grant_identity(id) == Some(contact))
            && crate::allowlist::is_user_allowed(
                &peers,
                contact,
                crate::allowlist::Match::Sensitive,
            )
    }
    fn uses_native_text(&self) -> bool {
        self.inner
            .config
            .read()
            .channels
            .simplex
            .get(&self.inner.alias)
            .is_some_and(|settings| settings.bridge_command.is_empty())
    }

    async fn send_native_text(&self, message: &SendMessage) -> Result<()> {
        let settings = self
            .inner
            .config
            .read()
            .channels
            .simplex
            .get(&self.inner.alias)
            .cloned()
            .context("simplex_alias_missing")?;
        let mut cli = cli::Cli::connect(&settings, &self.inner.alias).await?;
        for (delivered, text) in format::simplex_text_messages(&message.content)
            .into_iter()
            .enumerate()
        {
            let result = async {
                ensure!(
                    self.allowed(&message.recipient, false),
                    "simplex_contact_not_authorized"
                );
                ensure!(
                    message
                        .cancellation_token
                        .as_ref()
                        .is_none_or(|token| !token.is_cancelled()),
                    "simplex_message_cancelled"
                );
                let content = json!([{"msgContent":{"type":"text","text":text}}]);
                let reply = cli
                    .command(&format!("/_send @{} json {content}", message.recipient))
                    .await
                    .map_err(|_| zeroclaw_api::channel::FinalizeUncertainDelivery {
                        reason: "simplex_cli_delivery_unconfirmed".into(),
                    })?;
                ensure!(
                    reply["type"] == "newChatItems",
                    zeroclaw_api::channel::FinalizeUncertainDelivery {
                        reason: "simplex_cli_delivery_unconfirmed".into(),
                    }
                );
                Ok::<_, anyhow::Error>(())
            }
            .await;
            if let Err(error) = result {
                if delivered != 0 {
                    return Err(zeroclaw_api::channel::FinalizePartialDelivery { delivered }.into());
                }
                return Err(error);
            }
        }
        Ok(())
    }

    async fn request(&self, value: Value) -> Result<()> {
        self.request_reply(value).await.map(|_| ())
    }
    async fn native_live_request(&self, request: &Value) -> Result<Value> {
        let id = request["draft"]
            .as_str()
            .context("simplex_live_id_missing")?;
        let contact = request["contact"]
            .as_str()
            .context("simplex_contact_missing")?;
        let kind = request["type"]
            .as_str()
            .context("simplex_live_command_missing")?;
        let state = {
            let mut drafts = self.inner.native_live.lock();
            if kind == "live_start" {
                ensure!(
                    self.allowed(contact, false),
                    "simplex_contact_not_authorized"
                );
                ensure!(
                    drafts.len() < 32 && !drafts.contains_key(id),
                    "simplex_live_draft_limit"
                );
                drafts.insert(
                    id.to_owned(),
                    Arc::new(tokio::sync::Mutex::new(live_text::LiveText::new(
                        contact.to_owned(),
                    ))),
                );
            }
            drafts
                .get(id)
                .cloned()
                .context("simplex_live_scope_missing")?
        };
        let result = async {
            let settings = self
                .inner
                .config
                .read()
                .channels
                .simplex
                .get(&self.inner.alias)
                .cloned()
                .context("simplex_alias_missing")?;
            let mut state = state.lock().await;
            let mut cli = cli::Cli::connect(&settings, &self.inner.alias).await?;
            state.apply(self, &mut cli, request).await
        }
        .await;
        if (kind == "live_start" && result.is_err())
            || kind == "live_finish"
            || kind == "live_cancel" && result.is_ok()
        {
            self.inner.native_live.lock().remove(id);
        }
        result.map(|()| Value::Null)
    }
    async fn native_cli(&self) -> Result<cli::Cli> {
        let settings = self
            .inner
            .config
            .read()
            .channels
            .simplex
            .get(&self.inner.alias)
            .cloned()
            .context("simplex_alias_missing")?;
        cli::Cli::connect(&settings, &self.inner.alias).await
    }

    fn queue_native_invitation(
        &self,
        jobs: &mut JoinSet<()>,
        event: Value,
        tx: &mpsc::Sender<ChannelMessage>,
    ) {
        if jobs.len() >= MAX_PENDING_ORDERED_MESSAGES {
            return;
        }
        let channel = self.clone();
        let tx = tx.clone();
        jobs.spawn(async move {
            if let Err(error) = channel.event(event.clone(), &tx).await {
                channel
                    .report_event_failure(
                        event["contact"].as_str().unwrap_or_default(),
                        event["type"] == "voice_invitation",
                        error,
                    )
                    .await;
            }
        });
    }

    async fn native_receive_note(&self, request: &Value) -> Result<()> {
        let contact = request["contact"]
            .as_str()
            .context("simplex_contact_missing")?;
        let revision = self.inner.config.revision();
        let mut cli = self.native_cli().await?;
        notes::Notes::receive(&self.inner.native_notes, &mut cli, request, || {
            self.allowed(contact, false) && self.inner.config.revision() == revision
        })
        .await
    }

    async fn native_send_note(
        &self,
        contact: &str,
        text: &str,
        audio: &str,
        duration: u64,
        revision: ConfigRevision,
    ) -> Result<()> {
        let _permit = self.inner.native_note_uploads.try_acquire().map_err(|_| {
            zeroclaw_api::channel::FinalizeUndelivered {
                reason: "simplex_voice_upload_limit".into(),
            }
        })?;
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(audio)
            .context("simplex_voice_encoding")?;
        let mut cli = self.native_cli().await?;
        notes::Notes::send(
            &self.inner.native_notes,
            &mut cli,
            contact,
            text,
            &bytes,
            duration,
            || self.allowed(contact, false) && self.inner.config.revision() == revision,
        )
        .await
    }

    async fn request_reply(&self, mut value: Value) -> Result<Value> {
        if self.uses_native_text() {
            #[cfg(feature = "simplex-native-call")]
            if matches!(
                value["type"].as_str(),
                Some("audio" | "speech_start" | "stop_audio" | "hangup")
            ) {
                let call = self.inner.native_call.lock().clone();
                let call =
                    call.filter(|call| call.matches(value["contact"].as_str().unwrap_or_default()));
                if value["type"] == "stop_audio" && call.is_none() {
                    return Ok(Value::Null);
                }
                return call.context("simplex_call_closed")?.request(value).await;
            }
            if value["type"] == "receive_voice" {
                self.native_receive_note(&value).await?;
                return Ok(Value::Null);
            }
            if value["type"] == "send" {
                ensure!(
                    value["voice"].is_null(),
                    "simplex_native_voice_requires_revision"
                );
                let recipient = value["contact"]
                    .as_str()
                    .context("simplex_contact_missing")?;
                let text = value["text"].as_str().context("simplex_text_missing")?;
                self.send_native_text(&SendMessage::new(text, recipient))
                    .await?;
                return Ok(Value::Null);
            }
        }
        if self.uses_native_text()
            && matches!(
                value["type"].as_str(),
                Some(
                    "live_start"
                        | "live_update"
                        | "live_status"
                        | "live_flush"
                        | "live_finish"
                        | "live_cancel"
                )
            )
        {
            return self.native_live_request(&value).await;
        }
        let id = uuid::Uuid::new_v4().to_string();
        value["id"] = json!(id);
        let writer = self.inner.writer.lock().clone();
        let Some(writer) = writer else {
            self.one_shot_request(value).await.map_err(|error| {
                if error
                    .downcast_ref::<zeroclaw_api::channel::FinalizeUncertainDelivery>()
                    .is_some()
                {
                    error
                } else {
                    zeroclaw_api::channel::FinalizeUncertainDelivery {
                        reason: "simplex_oneshot_delivery_unconfirmed".into(),
                    }
                    .into()
                }
            })?;
            return Ok(Value::Null);
        };
        let (tx, rx) = oneshot::channel();
        self.inner.pending.lock().insert(id.clone(), tx);
        let pending = PendingRequest {
            inner: &self.inner,
            id,
        };
        let timeout = if value["type"] == "audio" {
            Duration::from_secs(200)
        } else {
            RPC_TIMEOUT
        };
        let result = tokio::time::timeout(timeout, async {
            writer.send(value).await.context("simplex_bridge_closed")?;
            let reply = rx
                .await
                .map_err(|_| zeroclaw_api::channel::FinalizeUncertainDelivery {
                    reason: "simplex_bridge_disconnected".into(),
                })?;
            bridge_result(reply.clone())?;
            Ok(reply)
        })
        .await
        .map_err(|_| zeroclaw_api::channel::FinalizeUncertainDelivery {
            reason: "simplex_bridge_timeout".into(),
        })?;
        drop(pending);
        result
    }
    async fn one_shot_request(&self, value: Value) -> Result<()> {
        let settings = self
            .inner
            .config
            .read()
            .channels
            .simplex
            .get(&self.inner.alias)
            .cloned()
            .context("simplex_alias_missing")?;
        settings.validate(&self.inner.alias)?;
        let (program, args) = settings
            .bridge_command
            .split_first()
            .context("simplex_bridge_command_missing")?;
        let mut child = bridge_command(program, args)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true)
            .spawn()?;
        let mut input = child.stdin.take().context("simplex_bridge_stdin_missing")?;
        let mut output = BufReader::new(
            child
                .stdout
                .take()
                .context("simplex_bridge_stdout_missing")?,
        );
        let result = tokio::time::timeout(RPC_TIMEOUT, async {
            for (id, mut command) in [
                (
                    "init",
                    json!({"type":"init", "websocket_url": settings.websocket_url}),
                ),
                ("request", value),
            ] {
                command["id"] = json!(id);
                let mut bytes = serde_json::to_vec(&command)?;
                bytes.push(b'\n');
                input.write_all(&bytes).await?;
                loop {
                    let mut line = String::new();
                    ensure!(
                        (&mut output).take(MAX_FRAME).read_line(&mut line).await? > 0
                            && line.ends_with('\n'),
                        "simplex_bridge_invalid_frame"
                    );
                    let response: Value = serde_json::from_str(&line)?;
                    if response["type"] == "result" && response["id"] == id {
                        bridge_result(response)?;
                        break;
                    }
                }
            }
            Ok::<(), anyhow::Error>(())
        })
        .await;
        drop(input);
        stop_bridge(&mut child).await?;
        result.map_err(|_| zeroclaw_api::channel::FinalizeUncertainDelivery {
            reason: "simplex_bridge_timeout".into(),
        })?
    }
    fn take_draft(&self, recipient: &str, id: &str) -> Result<Option<VoiceDraft>> {
        let mut drafts = self.inner.drafts.lock();
        if let Some(draft) = drafts.get(id) {
            ensure!(draft.contact == recipient, "simplex_draft_scope_mismatch");
        }
        Ok(drafts.remove(id))
    }
    fn take_draft_for_delivery(&self, recipient: &str, id: &str) -> Result<VoiceDraft> {
        let mut drafts = self.inner.drafts.lock();
        let Some(draft) = drafts.get(id) else {
            return Err(zeroclaw_api::channel::FinalizeUndelivered {
                reason: "simplex_draft_not_owned".into(),
            }
            .into());
        };
        ensure!(draft.contact == recipient, "simplex_draft_scope_mismatch");
        ensure!(!draft.cancelled, "simplex_draft_cancelled");
        drafts.remove(id).context("simplex_draft_not_owned")
    }
    async fn cancel_call_drafts(&self, contact: &str, call_id: &str) -> Result<()> {
        let ids: Vec<_> = self
            .inner
            .drafts
            .lock()
            .iter()
            .filter(|(_, draft)| {
                draft.contact == contact && draft.scope.split('/').next() == Some(call_id)
            })
            .map(|(id, _)| id.clone())
            .collect();
        let mut first_error = None;
        for id in ids {
            if let Err(error) = self.cancel_draft(contact, &id).await
                && first_error.is_none()
            {
                first_error = Some(error);
            }
        }
        first_error.map_or(Ok(()), Err)
    }
    fn manager(&self, contact: &str, call: bool) -> Result<crate::tts::TtsManager> {
        ensure!(self.allowed(contact, call), "simplex_voice_not_authorized");
        let config = self.inner.config.read();
        ensure!(config.tts.enabled, "simplex_tts_disabled");
        let owner = config
            .agent_for_channel(&format!("simplex.{}", self.inner.alias))
            .context("simplex_unowned_channel")?;
        crate::tts::TtsManager::from_config_for_agent(&config, Some(owner))
    }
    fn start_note(&self, recipient: &str, force: bool) -> Result<NoteSpeech> {
        // Permissions, modality and the selected provider all come from this
        // publication. A later publication invalidates speculative audio.
        let config = self.inner.config.clone();
        let revision = config.revision();
        ensure!(
            self.wants_note(recipient, force),
            "simplex_voice_not_selected"
        );
        let manager = Arc::new(self.manager(recipient, false)?);
        let check = move || {
            ensure!(
                config.revision() == revision,
                "simplex_voice_policy_changed"
            );
            Ok(())
        };
        check()?;
        Ok(NoteSpeech {
            revision,
            job: crate::tts::SpeechJob::start_guarded(manager.clone(), check),
            manager,
        })
    }
    fn wants_note(&self, contact: &str, force: bool) -> bool {
        use zeroclaw_config::multi_agent::OutputModality;
        let config = self.inner.config.read();
        let matches = |modality| {
            config
                .channel_modality_peers("simplex", &self.inner.alias, modality)
                .iter()
                .any(|peer| zeroclaw_config::schema::peer_grant_identity(peer) == Some(contact))
        };
        !matches(OutputModality::Text) && (force || matches(OutputModality::Voice))
    }
    fn call_transcription_generation(&self, contact: &str, call_id: &str) -> CancellationToken {
        self.inner
            .call_transcriptions
            .lock()
            .entry((contact.to_string(), call_id.to_string()))
            .or_default()
            .clone()
    }
    fn invalidate_call_transcription(&self, contact: &str, call_id: &str) {
        let mut call_transcriptions = self.inner.call_transcriptions.lock();
        if let Some(generation) =
            call_transcriptions.remove(&(contact.to_string(), call_id.to_string()))
        {
            generation.cancel();
        }
        let prefix = format!("{call_id}/");
        self.inner
            .transcripts
            .lock()
            .retain(|(scope_contact, scope), _| {
                scope_contact != contact || !scope.starts_with(&prefix)
            });
    }
    async fn report_event_failure(&self, contact: &str, voice: bool, error: anyhow::Error) {
        if voice && let Err(notice_error) = self.voice_notice(contact, false).await {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                    .with_attrs(json!({"error": notice_error.to_string()})),
                "simplex_voice_note_failure_notice_failed"
            );
        }
        ::zeroclaw_log::record!(
            WARN,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                .with_attrs(json!({"error": error.to_string()})),
            "SimpleX event processing failed"
        );
    }
    async fn voice_notice(&self, contact: &str, outgoing: bool) -> Result<()> {
        if !self.allowed(contact, false) {
            return Ok(());
        }
        let text = zeroclaw_runtime::i18n::get_required_cli_string(if outgoing {
            "channel-simplex-voice-reply-failed"
        } else {
            "channel-simplex-voice-note-failed"
        });
        self.request(json!({"type":"send", "contact":contact, "text":text}))
            .await
    }
    async fn finish_reply(
        &self,
        recipient: &str,
        mut draft: Option<VoiceDraft>,
        draft_id: Option<&str>,
        text: &str,
        suppress_voice: bool,
        force_voice: bool,
    ) -> Result<()> {
        ensure!(
            self.allowed(recipient, false),
            "simplex_contact_not_authorized"
        );
        if let Some(draft) = &draft {
            ensure!(draft.contact == recipient, "simplex_draft_scope_mismatch");
            ensure!(!draft.cancelled, "simplex_draft_cancelled");
        }
        let is_call = draft.as_ref().is_some_and(|d| !d.scope.is_empty());
        let suppress_voice =
            suppress_voice || text.trim() == crate::orchestrator::SESSION_INTERRUPTED_MARKER;
        let live_text = draft.as_mut().and_then(|draft| draft.text.as_mut());
        let text_committed = if let (Some(live), Some(id)) = (live_text, draft_id) {
            live.stop().await?;
            // Commit the text immediately; speech may still be synthesizing.
            // Never replace an uncertain edit with a second full text send.
            self.request(json!({"type":"live_finish","contact":recipient,"draft":id,"text":text}))
                .await
                .map_err(|_| {
                    anyhow::Error::new(zeroclaw_api::channel::FinalizeUncertainDelivery {
                        reason: "simplex_live_finalization_failed".into(),
                    })
                })?;
            true
        } else {
            false
        };
        let mut voice = None;
        if !is_call && !suppress_voice && self.wants_note(recipient, force_voice) {
            let prepared = draft.as_mut().and_then(|d| d.note.take());
            let result = async {
                let note = match prepared {
                    Some(note) if note.revision == self.inner.config.revision() => note,
                    _ => self.start_note(recipient, force_voice)?,
                };
                let parts = note.job.finish(text).await?;
                let (audio, duration) = if self.uses_native_text() {
                    let format = note_audio::ProviderAudioFormat::from_output_format(
                        note.manager.agent_output_format().unwrap_or("wav"),
                    )?;
                    let encoded = tokio::task::spawn_blocking(move || {
                        note_audio::encode_voice_note(&parts, format, Default::default())
                    })
                    .await??;
                    let duration = encoded.message_duration_secs();
                    (encoded.m4a, duration)
                } else {
                    (
                        crate::tts::speech::concat_parts_with_format(
                            &parts,
                            note.manager.agent_output_format().unwrap_or("wav"),
                            crate::tts::speech::SpeechContainer::M4a,
                            tokio::process::Command::new("ffmpeg"),
                        )
                        .await?,
                        0,
                    )
                };
                ensure!(audio.len() <= notes::MAX_AUDIO, "simplex_voice_size_limit");
                ensure!(
                    self.allowed(recipient, false),
                    "simplex_contact_not_authorized"
                );
                Ok::<_, anyhow::Error>((
                    note.revision,
                    base64::engine::general_purpose::STANDARD.encode(audio),
                    duration,
                ))
            }
            .await;
            match result {
                Ok(audio) => voice = Some(audio),
                Err(_) => {
                    // Synthesis has no transport effect. Preserve the text response.
                    ::zeroclaw_log::record!(
                        WARN,
                        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail),
                        "SimpleX voice note synthesis failed; delivering text"
                    );
                }
            }
        }
        // Live text is committed independently. Direct non-draft replies retain
        // their combined text/note boundary; speech failure must not repeat text.
        if !suppress_voice
            && let Some(mut draft) = draft
            && let Err(error) = draft.finish(text).await
        {
            // Text is the final delivery boundary. A handled speech failure
            // must not turn an unattempted text send into uncertain capture.
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                    .with_attrs(json!({"error": error.to_string()})),
                "SimpleX speech failed; delivering final text"
            );
        }
        if self.uses_native_text() {
            let text = if text_committed { "" } else { text };
            if let Some((revision, audio, duration)) = voice
                && self.inner.config.revision() == revision
                && self.allowed(recipient, false)
                && self.wants_note(recipient, force_voice)
            {
                match self
                    .native_send_note(recipient, text, &audio, duration, revision)
                    .await
                {
                    Ok(()) => return Ok(()),
                    Err(error) if text_committed => {
                        let _ = self.voice_notice(recipient, true).await;
                        return if error.is::<zeroclaw_api::channel::FinalizeUncertainDelivery>() {
                            Err(
                                zeroclaw_api::channel::FinalizePartialDelivery { delivered: 1 }
                                    .into(),
                            )
                        } else {
                            Ok(())
                        };
                    }
                    Err(error) if error.is::<zeroclaw_api::channel::FinalizeUndelivered>() => {}
                    Err(error) => return Err(error),
                }
            }
            return if text_committed {
                Ok(())
            } else {
                self.send_native_text(&SendMessage::new(text, recipient))
                    .await
            };
        }
        if text_committed {
            if self.allowed(recipient, false)
                && let Some((revision, audio, _)) = voice
                && self.wants_note(recipient, force_voice)
                && revision == self.inner.config.revision()
                && self
                    .request(json!({"type":"send","contact":recipient,"text":"","voice":audio}))
                    .await
                    .is_err()
            {
                // A failed voice upload/notice cannot authorize a full text resend.
                self.voice_notice(recipient, true).await.map_err(|_| {
                    {
                        anyhow::Error::new(zeroclaw_api::channel::FinalizePartialDelivery {
                            delivered: 1,
                        })
                    }
                })?;
            }
            return Ok(());
        }
        ensure!(
            self.allowed(recipient, false),
            "simplex_contact_not_authorized"
        );
        let voice = voice.and_then(|(revision, audio, _)| {
            (self.wants_note(recipient, force_voice) && revision == self.inner.config.revision())
                .then_some(audio)
        });
        self.request(json!({"type": "send", "contact": recipient, "text": text, "voice":voice}))
            .await
    }

    fn stream_authorized(&self, contact: &str, call: &str) -> bool {
        if !self.allowed(contact, true) {
            return false;
        }
        let config = self.inner.config.read();
        if !config.transcription.enabled {
            return false;
        }
        let selected = config
            .agent_for_channel(&format!("simplex.{}", self.inner.alias))
            .and_then(|owner| config.agents.get(owner))
            .and_then(|agent| {
                config
                    .providers
                    .transcription
                    .compatible_endpoint(&agent.transcription_provider)
            })
            .and_then(|provider| provider.stream_uri.as_deref());
        self.inner
            .recognition
            .lock()
            .get(call)
            .is_some_and(|resource| selected == Some(resource.endpoint.as_str()))
    }
    async fn start_recognition(
        &self,
        contact: &str,
        call_id: &str,
        tx: &mpsc::Sender<ChannelMessage>,
    ) -> Result<bool> {
        let config = self.inner.config.snapshot();
        let owner = config
            .agent_for_channel(&format!("simplex.{}", self.inner.alias))
            .context("simplex_unowned_channel")?;
        if let Some(uri) = config
            .agents
            .get(owner)
            .and_then(|agent| {
                config
                    .providers
                    .transcription
                    .compatible_endpoint(&agent.transcription_provider)
            })
            .and_then(|provider| provider.stream_uri.as_deref())
        {
            ensure!(
                zeroclaw_config::simplex::live_transcription_url_allowed(uri),
                "simplex_live_requires_loopback"
            );
        }
        let Some(session) = LiveVoiceSession::connect(&config, owner).await? else {
            return Ok(false);
        };
        let endpoint = session.endpoint().to_owned();
        let audio = session.audio();
        let call = SimplexLiveCall {
            inner: Arc::downgrade(&self.inner),
            contact: contact.to_owned(),
            call: call_id.to_owned(),
            tx: tx.clone(),
        };
        // Hold registration until the worker is visible to authorization.
        let mut recognition = self.inner.recognition.lock();
        let worker = zeroclaw_spawn::spawn!(async move {
            if let Err(error) = session.run(&call).await {
                let Some(inner) = call.inner.upgrade() else {
                    return;
                };
                let channel = SimplexChannel { inner };
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                        .with_attrs(json!({"error": error.to_string()})),
                    "simplex_live_recognition_failed"
                );
                if channel.allowed(&call.contact, false) {
                    let text = zeroclaw_runtime::i18n::get_required_cli_string(
                        "channel-simplex-live-recognition-failed",
                    );
                    let _ = channel
                        .request(json!({"type":"send","contact":call.contact,"text":text}))
                        .await;
                }
                let _ = channel
                    .request(json!({"type":"hangup","contact":call.contact,"call_id":call.call}))
                    .await;
            }
        });
        recognition.insert(
            call_id.into(),
            CallRecognition {
                audio,
                endpoint,
                events: worker,
            },
        );
        Ok(true)
    }
    async fn playback_observation(
        &self,
        event: &Value,
        tx: &mpsc::Sender<ChannelMessage>,
        interrupt: bool,
    ) -> Result<()> {
        let contact = event["contact"].as_str().unwrap_or("");
        if !self.allowed(contact, true) {
            return Ok(());
        }
        let report = &event["playback"];
        let text = if report["interrupted"] == true {
            let completed = report["completed"]
                .as_array()
                .context("simplex_playback_report_invalid")?
                .iter()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join(" ");
            let partial = report["partial"]["text"].as_str().unwrap_or("");
            ensure!(
                completed.len() + partial.len() <= 262144,
                "simplex_playback_report_limit"
            );
            zeroclaw_runtime::i18n::get_required_cli_string_with_args(
                "channel-simplex-playback-interrupted",
                &[
                    ("completed", completed.as_str()),
                    ("partial", partial),
                    (
                        "played",
                        &report["partial"]["played_ms"]
                            .as_u64()
                            .unwrap_or(0)
                            .to_string(),
                    ),
                    (
                        "duration",
                        &report["partial"]["duration_ms"]
                            .as_u64()
                            .unwrap_or(0)
                            .to_string(),
                    ),
                ],
            )
        } else {
            String::new()
        };
        if !interrupt && text.is_empty() {
            return Ok(());
        }
        tx.send(ChannelMessage {
            id: uuid::Uuid::new_v4().to_string(),
            sender: contact.into(),
            platform_sender_id: Some(contact.into()),
            reply_target: contact.into(),
            channel: "simplex".into(),
            channel_alias: Some(self.inner.alias.clone()),
            content: text,
            passive_context: true,
            control: interrupt.then_some(ChannelControl::Interrupt),
            timestamp: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)?
                .as_secs(),
            thread_ts: event["scope"].as_str().map(str::to_string),
            interruption_scope_id: event["call_id"].as_str().map(str::to_string),
            ..Default::default()
        })
        .await
        .context("simplex_dispatch_closed")
    }
    async fn event(&self, event: Value, tx: &mpsc::Sender<ChannelMessage>) -> Result<()> {
        let kind = event["type"].as_str().unwrap_or("");
        let contact = event["contact"].as_str().unwrap_or("");
        if matches!(kind, "interrupted" | "call_ended") {
            // Only this call's batch work is stale. Ordinary text and notes
            // from the same contact retain their own order and token.
            self.invalidate_call_transcription(contact, event["call_id"].as_str().unwrap_or(""));
        }
        if kind == "live_orphan" {
            if self.allowed(contact, false) {
                self.request(json!({"type":"live_recover","contact":contact,
                    "item_id":event["item_id"],
                    "interrupted":simplex_progress("interrupted"),
                    "placeholders":[simplex_progress("processing"),simplex_progress("thinking"),simplex_progress("working")]})).await?;
            }
            return Ok(());
        }
        if matches!(kind, "interrupted" | "call_ended") {
            // Deliver interruption control before waiting for text cleanup ACKs.
            // A slow platform edit must never delay cancellation of the model.
            self.playback_observation(
                &event,
                tx,
                kind == "interrupted" || event["interrupt_on_end"] == true,
            )
            .await?;
            // The reader cancels speech immediately. Settle text here, where
            // awaiting an edit ACK cannot block the reader that receives it.
            let call_id = event["call_id"].as_str().unwrap_or("");
            self.cancel_call_drafts(contact, call_id).await?;
        }
        if kind == "interrupted" {
            return Ok(());
        }
        if kind == "call_audio" {
            let call = event["call_id"]
                .as_str()
                .context("simplex_call_id_missing")?;
            if !self.stream_authorized(contact, call) {
                return self
                    .request(json!({"type":"hangup","contact":contact,"call_id":call}))
                    .await;
            }
            let sender = self
                .inner
                .recognition
                .lock()
                .get(call)
                .map(|r| r.audio.clone());
            if let Some(sender) = sender {
                let pcm = base64::engine::general_purpose::STANDARD
                    .decode(event["audio"].as_str().context("simplex_audio_missing")?)?;
                if let Err(error) = sender.send_pcm(pcm).await {
                    self.inner.recognition.lock().remove(call);
                    self.request(json!({"type":"hangup","contact":contact,"call_id":call}))
                        .await?;
                    return Err(error.context("simplex_live_audio_failed"));
                }
            }
            return Ok(());
        }
        if kind == "call_ended" {
            if let Some(call) = event["call_id"].as_str() {
                self.inner.recognition.lock().remove(call);
            }
            return Ok(());
        }
        if kind == "voice_transfer_failed" {
            return self.voice_notice(contact, event["outgoing"] == true).await;
        }
        if kind == "voice_invitation" {
            if !self.allowed(contact, false) {
                return Ok(());
            }
            let limits = {
                let config = self.inner.config.read();
                (
                    config.transcription.enabled,
                    config.transcription.max_duration_secs,
                    config
                        .transcription
                        .max_audio_bytes
                        .unwrap_or(5 * 1024 * 1024)
                        .min(5 * 1024 * 1024),
                )
            };
            if !limits.0
                || !event["duration"]
                    .as_u64()
                    .is_some_and(|n| n > 0 && n <= limits.1)
                || !event["bytes"]
                    .as_u64()
                    .is_some_and(|n| n > 0 && n <= limits.2 as u64)
            {
                return self.voice_notice(contact, false).await;
            }
            return self
                .request(json!({"type":"receive_voice", "contact":contact,
                "message_id":event["id"], "file_id":event["file_id"], "filename":event["filename"],
                "max_duration":limits.1, "max_bytes":limits.2}))
                .await;
        }
        if kind == "call_invitation" {
            let accept = self.allowed(contact, true) && self.manager(contact, true).is_ok() && {
                let config = self.inner.config.read();
                config.transcription.enabled
                    && config
                        .agent_for_channel(&format!("simplex.{}", self.inner.alias))
                        .and_then(|a| config.agents.get(a))
                        .is_some_and(|a| !a.transcription_provider.is_empty())
            };
            let call = event["call_id"]
                .as_str()
                .context("simplex_call_id_missing")?;
            let streaming = if accept {
                match self.start_recognition(contact, call, tx).await {
                    Ok(streaming) => streaming,
                    Err(error) => {
                        self.request(json!({"type":"reject","contact":contact,"call_id":call}))
                            .await?;
                        return Err(error);
                    }
                }
            } else {
                false
            };
            let result = self.request(json!({"type": if accept {"accept"} else {"reject"}, "contact": contact, "call_id":call,"streaming":streaming})).await;
            if result.is_err() {
                self.inner.recognition.lock().remove(call);
            }
            return result;
        }
        if !matches!(kind, "message" | "utterance" | "voice_note")
            || !self.allowed(contact, kind == "utterance")
        {
            return Ok(());
        }
        let call = kind == "utterance";
        let voice = call || kind == "voice_note";
        let generation = if call {
            self.call_transcription_generation(
                contact,
                event["call_id"]
                    .as_str()
                    .context("simplex_call_id_missing")?,
            )
        } else {
            CancellationToken::new()
        };
        self.message_event(event, voice, call, generation, tx).await
    }
    async fn message_event(
        &self,
        event: Value,
        voice: bool,
        call: bool,
        generation: CancellationToken,
        tx: &mpsc::Sender<ChannelMessage>,
    ) -> Result<()> {
        ensure!(!generation.is_cancelled(), "simplex_message_cancelled");
        let contact = event["contact"]
            .as_str()
            .context("simplex_contact_missing")?;
        if !self.allowed(contact, call) {
            return Ok(());
        }
        let mut text = if voice {
            let prepare_started = std::time::Instant::now();
            let bytes = base64::engine::general_purpose::STANDARD
                .decode(event["audio"].as_str().context("simplex_audio_missing")?)?;
            ensure!(
                if call {
                    bytes.len() <= 1_000_000 && bytes.starts_with(b"RIFF")
                } else {
                    !bytes.is_empty() && bytes.len() <= 5 * 1024 * 1024
                },
                "simplex_invalid_utterance"
            );
            let manager = {
                let config = self.inner.config.read();
                ensure!(
                    config.transcription.enabled,
                    "simplex_transcription_disabled"
                );
                ensure!(
                    call || event["duration"].as_f64().is_some_and(
                        |n| n > 0.0 && n <= config.transcription.max_duration_secs as f64
                    ),
                    "simplex_voice_duration_limit"
                );
                let owner = config
                    .agent_for_channel(&format!("simplex.{}", self.inner.alias))
                    .context("simplex_unowned_channel")?;
                zeroclaw_providers::transcription::TranscriptionManager::from_config_for_agent(
                    &config,
                    Some(owner),
                )?
            };
            let filename = if call {
                "call.wav"
            } else {
                event["filename"]
                    .as_str()
                    .context("simplex_voice_filename_missing")?
            };
            let transcription_started = std::time::Instant::now();
            let transcription = tokio::select! {
                biased;
                () = generation.cancelled() => return Ok(()),
                result = manager.transcribe(&bytes, filename) => result,
            };
            if !call {
                ::zeroclaw_log::record!(
                    INFO,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                        .with_attrs(json!({
                            "message_id": event["id"].as_str().and_then(|id| id.parse::<u64>().ok()),
                            "audio_bytes": bytes.len(),
                            "audio_duration_secs": event["duration"].as_f64(),
                            "download_ms": event["download_ms"].as_u64(),
                            "bridge_prepare_ms": event["prepare_ms"].as_u64(),
                            "native_prepare_ms": transcription_started.duration_since(prepare_started).as_millis(),
                            "transcription_ms": transcription_started.elapsed().as_millis(),
                            "transcribed": transcription.is_ok(),
                        })),
                    "simplex_voice_ingress_timing"
                );
            }
            transcription?
        } else {
            event["text"]
                .as_str()
                .context("simplex_text_missing")?
                .to_string()
        };
        // Speech recognition is asynchronous. Recheck policy after it returns.
        if generation.is_cancelled()
            || (!voice && text.trim().is_empty())
            || !self.allowed(contact, call)
        {
            return Ok(());
        }
        if call {
            let scope = event["scope"]
                .as_str()
                .context("simplex_voice_scope_missing")?;
            let Some(complete) = self.assemble_transcript(
                contact,
                scope,
                &text,
                event["finished"] == true,
                &generation,
            )?
            else {
                return Ok(());
            };
            text = complete;
        }
        if text.trim().is_empty() {
            return Ok(());
        }
        ensure!(!generation.is_cancelled(), "simplex_message_cancelled");
        self.dispatch_message(&event, text, voice, call, &generation, tx)
            .await
    }
    async fn dispatch_message(
        &self,
        event: &Value,
        text: String,
        voice: bool,
        call: bool,
        generation: &CancellationToken,
        tx: &mpsc::Sender<ChannelMessage>,
    ) -> Result<()> {
        let contact = event["contact"]
            .as_str()
            .context("simplex_contact_missing")?;
        if !self.allowed(contact, call) || text.trim().is_empty() {
            return Ok(());
        }
        let message = ChannelMessage {
            id: event["id"]
                .as_str()
                .map(str::to_owned)
                .unwrap_or_else(|| uuid::Uuid::new_v4().to_string()),
            sender: contact.into(),
            platform_sender_id: Some(contact.into()),
            reply_target: contact.into(),
            content: text,
            channel: "simplex".into(),
            channel_alias: Some(self.inner.alias.clone()),
            timestamp: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)?
                .as_secs(),
            thread_ts: call.then(|| event["scope"].as_str().unwrap_or("").to_string()),
            interruption_scope_id: call
                .then(|| event["call_id"].as_str().unwrap_or("").to_string()),
            voice_origin: voice,
            explicitly_addressed: true,
            ..Default::default()
        };
        tokio::select! {
            biased;
            () = generation.cancelled() => Ok(()),
            result = tx.send(message) => result.context("simplex_dispatch_closed"),
        }
    }
    fn assemble_transcript(
        &self,
        contact: &str,
        scope: &str,
        text: &str,
        finished: bool,
        generation: &CancellationToken,
    ) -> Result<Option<String>> {
        let mut transcripts = self.inner.transcripts.lock();
        ensure!(!generation.is_cancelled(), "simplex_message_cancelled");
        let key = (contact.to_string(), scope.to_string());
        ensure!(
            transcripts.contains_key(&key) || transcripts.len() < 32,
            "simplex_unfinished_turn_limit"
        );
        let combined = transcripts.entry(key.clone()).or_default();
        ensure!(
            combined.len() + text.len() <= 256_000,
            "simplex_transcript_limit"
        );
        if !text.trim().is_empty() {
            if !combined.is_empty() {
                combined.push(' ');
            }
            combined.push_str(text.trim());
        }
        Ok(if finished {
            transcripts.remove(&key)
        } else {
            None
        })
    }
}

/// Runs batch-capable ingress away from the transport control task. At most
/// one task per contact runs, so transcriptions may execute concurrently
/// across contacts without reordering a contact's messages.
struct OrderedMessageIngress {
    channel: SimplexChannel,
    tx: mpsc::Sender<ChannelMessage>,
    max_concurrency: usize,
    workers: JoinSet<(String, bool, Result<()>)>,
    active: HashSet<String>,
    pending: HashMap<String, VecDeque<OrderedMessage>>,
    pending_events: usize,
}

enum OrderedEvent {
    Ready(Value),
    Download(notes::Download),
}

struct OrderedMessage {
    event: OrderedEvent,
    contact: String,
    voice: bool,
    call: bool,
    generation: CancellationToken,
}

impl OrderedMessageIngress {
    fn new(
        channel: SimplexChannel,
        tx: mpsc::Sender<ChannelMessage>,
        max_concurrency: usize,
    ) -> Self {
        Self {
            channel,
            tx,
            max_concurrency: max_concurrency.max(1),
            workers: JoinSet::new(),
            active: HashSet::new(),
            pending: HashMap::new(),
            pending_events: 0,
        }
    }

    fn accepts(event: &Value) -> bool {
        matches!(
            event["type"].as_str(),
            Some("message" | "utterance" | "voice_note")
        )
    }

    fn submit(&mut self, event: Value) -> Result<()> {
        let kind = event["type"]
            .as_str()
            .context("simplex_event_type_missing")?;
        let contact = event["contact"]
            .as_str()
            .context("simplex_contact_missing")?;
        let call = kind == "utterance";
        if !self.channel.allowed(contact, call) {
            return Ok(());
        }
        let generation = if call {
            self.channel.call_transcription_generation(
                contact,
                event["call_id"]
                    .as_str()
                    .context("simplex_call_id_missing")?,
            )
        } else {
            CancellationToken::new()
        };
        let contact = contact.to_string();
        let voice = call || kind == "voice_note";
        self.enqueue(OrderedMessage {
            event: OrderedEvent::Ready(event),
            contact,
            voice,
            call,
            generation,
        })
    }

    fn submit_download(&mut self, download: notes::Download) -> Result<()> {
        let contact = download.contact().to_owned();
        if !self.channel.allowed(&contact, false) {
            return Ok(());
        }
        self.enqueue(OrderedMessage {
            event: OrderedEvent::Download(download),
            contact,
            voice: true,
            call: false,
            generation: CancellationToken::new(),
        })
    }

    fn enqueue(&mut self, message: OrderedMessage) -> Result<()> {
        ensure!(
            self.pending_events < MAX_PENDING_ORDERED_MESSAGES,
            "simplex_ordered_message_limit"
        );
        if self.active.contains(&message.contact) || self.active.len() >= self.max_concurrency {
            self.pending_events += 1;
            self.pending
                .entry(message.contact.clone())
                .or_default()
                .push_back(message);
        } else {
            self.start(message)?;
        }
        Ok(())
    }

    fn start(&mut self, message: OrderedMessage) -> Result<()> {
        ensure!(
            self.active.len() < self.max_concurrency,
            "simplex_ordered_worker_limit"
        );
        ensure!(
            !self.active.contains(&message.contact),
            "simplex_ordered_contact_active"
        );
        self.active.insert(message.contact.clone());
        let channel = self.channel.clone();
        let tx = self.tx.clone();
        self.workers.spawn(async move {
            let event = match message.event {
                OrderedEvent::Ready(event) => event,
                OrderedEvent::Download(download) => download.resolve().await,
            };
            if event["type"] == "voice_transfer_failed" {
                let result = channel.voice_notice(&message.contact, false).await;
                return (message.contact, false, result);
            }
            let result = channel
                .message_event(event, message.voice, message.call, message.generation, &tx)
                .await;
            (message.contact, message.voice, result)
        });
        Ok(())
    }

    fn has_workers(&self) -> bool {
        !self.workers.is_empty()
    }

    async fn join_next(
        &mut self,
    ) -> Option<std::result::Result<(String, bool, Result<()>), tokio::task::JoinError>> {
        self.workers.join_next().await
    }

    fn pop_ready(&mut self) -> Option<OrderedMessage> {
        loop {
            let contact = self
                .pending
                .iter()
                .find(|(contact, pending)| !self.active.contains(*contact) && !pending.is_empty())
                .map(|(contact, _)| contact.clone())?;
            let next = self.pending.get_mut(&contact).and_then(VecDeque::pop_front);
            let Some(message) = next else {
                self.pending.remove(&contact);
                continue;
            };
            self.pending_events -= 1;
            if message.generation.is_cancelled() {
                continue;
            }
            if self.pending.get(&contact).is_some_and(VecDeque::is_empty) {
                self.pending.remove(&contact);
            }
            return Some(message);
        }
    }

    fn fill_slots(&mut self) -> Result<()> {
        while self.active.len() < self.max_concurrency {
            let Some(message) = self.pop_ready() else {
                return Ok(());
            };
            self.start(message)?;
        }
        Ok(())
    }

    async fn complete(
        &mut self,
        joined: std::result::Result<(String, bool, Result<()>), tokio::task::JoinError>,
    ) -> Result<()> {
        let (contact, voice, result) = joined.context("simplex_ordered_message_worker_failed")?;
        self.active.remove(&contact);
        self.fill_slots()?;
        if let Err(error) = result {
            self.channel
                .report_event_failure(&contact, voice, error)
                .await;
        }
        Ok(())
    }

    async fn drain(&mut self) -> Result<()> {
        while self.has_workers() {
            let joined = self
                .join_next()
                .await
                .context("simplex_ordered_message_worker_missing")?;
            self.complete(joined).await?;
        }
        ensure!(
            self.pending_events == 0,
            "simplex_ordered_message_worker_missing"
        );
        Ok(())
    }
}

impl zeroclaw_api::attribution::Attributable for SimplexChannel {
    fn role(&self) -> zeroclaw_api::attribution::Role {
        zeroclaw_api::attribution::Role::Channel(zeroclaw_api::attribution::ChannelKind::Simplex)
    }
    fn alias(&self) -> &str {
        &self.inner.alias
    }
}

#[async_trait]
impl Channel for SimplexChannel {
    fn name(&self) -> &str {
        "simplex"
    }
    fn uses_cancel_token(&self) -> bool {
        true
    }
    fn set_cancel_token(&self, token: CancellationToken) {
        *self.inner.cancel.lock() = token;
    }
    async fn health_check(&self) -> bool {
        if self.inner.writer.lock().is_some() {
            return self.request(json!({"type": "ping"})).await.is_ok();
        }
        let settings = self
            .inner
            .config
            .read()
            .channels
            .simplex
            .get(&self.inner.alias)
            .cloned();
        let Some(settings) = settings else {
            return false;
        };
        match cli::Cli::connect(&settings, &self.inner.alias).await {
            Ok(mut cli) => cli.command("/u").await.is_ok(),
            Err(_) => false,
        }
    }
    fn supports_draft_updates(&self) -> bool {
        true
    }
    fn is_direct_message(&self, message: &ChannelMessage) -> bool {
        message.channel == "simplex"
            && message.platform_sender_id.as_deref() == Some(message.reply_target.as_str())
    }
    async fn listen(&self, tx: mpsc::Sender<ChannelMessage>) -> Result<()> {
        let settings = self
            .inner
            .config
            .read()
            .channels
            .simplex
            .get(&self.inner.alias)
            .cloned()
            .context("simplex_alias_missing")?;
        settings.validate(&self.inner.alias)?;
        if settings.bridge_command.is_empty() {
            ensure!(
                !settings.calls_enabled || cfg!(feature = "simplex-native-call"),
                "simplex_native_calls_not_compiled"
            );
            let mut cli = cli::Cli::connect(&settings, &self.inner.alias).await?;
            let cancel = self.inner.cancel.lock().clone();
            let mut ingress =
                OrderedMessageIngress::new(self.clone(), tx, MAX_CONCURRENT_BATCH_TRANSCRIPTIONS);
            // Profile commands use their own socket so a slow registration
            // cannot delay incoming messages or consume their events.
            let menu = async {
                if let Ok(mut cli) = cli::Cli::connect(&settings, &self.inner.alias).await {
                    let _ = cli.register_bot_menu(&simplex_bot_commands()).await;
                    let _ = recovery::recover(self, &mut cli).await;
                    notes::Notes::recover(&mut cli).await.unwrap_or_default()
                } else {
                    Vec::new()
                }
            };
            tokio::pin!(menu);
            let mut menu_pending = true;
            let mut expiry = tokio::time::interval(Duration::from_secs(5));
            let mut note_tasks = JoinSet::new();
            let mut call_tasks = JoinSet::<Result<()>>::new();
            let listen_result = async {
                loop {
                tokio::select! {
                    () = cancel.cancelled() => return Ok(()),
                    invitations = &mut menu, if menu_pending => {
                        menu_pending = false;
                        for event in invitations {
                            self.queue_native_invitation(&mut note_tasks, event, &ingress.tx);
                        }
                    }
                    _ = expiry.tick(), if note_tasks.len() < MAX_PENDING_ORDERED_MESSAGES => {
                        if let Some(expired) = self.inner.native_notes.lock().expire() {
                            let channel = self.clone();
                            note_tasks.spawn(async move {
                                let event = expired.failure();
                                if let Ok(mut cli) = channel.native_cli().await {
                                    let _ = expired.cancel(&mut cli).await;
                                }
                                let _ = channel.voice_notice(
                                    event["contact"].as_str().unwrap_or_default(),
                                    event["outgoing"] == true,
                                ).await;
                            });
                        }
                    }
                    _ = note_tasks.join_next(), if !note_tasks.is_empty() => {}
                    Some(joined) = call_tasks.join_next(), if !call_tasks.is_empty() => {
                        match joined {
                            Ok(Ok(())) => {}
                            Ok(Err(error)) => self.report_event_failure("", false, error).await,
                            Err(error) => self.report_event_failure("", false, error.into()).await,
                        }
                    }
                    frame = cli.next_event() => {
                        let frame = frame?;
                        #[cfg(feature = "simplex-native-call")]
                        {
                            match frame["type"].as_str() {
                                Some("callInvitation") if call_tasks.len() < 8 => {
                                    let channel = self.clone();
                                    let tx = ingress.tx.clone();
                                    let invitation = frame.clone();
                                    call_tasks.spawn(async move {
                                        native_call::invitation(channel, invitation, tx).await
                                    });
                                }
                                Some("callAnswer" | "callExtraInfo" | "callEnded") => {
                                    let contact = frame["contact"]["contactId"].as_u64().map(|id| id.to_string());
                                    if let Some(call) = self.inner.native_call.lock().as_ref().filter(|call| {
                                        contact.as_deref().is_some_and(|contact| call.matches(contact))
                                    }) {
                                        call.signal(frame.clone());
                                    }
                                }
                                _ => {}
                            }

                        }
                        for event in ingress::text_events(&frame) {
                            ingress.submit(event)?;
                        }
                        if frame["type"] == "newChatItems" {
                            for item in frame["chatItems"].as_array().into_iter().flatten() {
                                if let Some(event) = notes::invitation_event(&item["chatInfo"], &item["chatItem"]) {
                                    self.queue_native_invitation(&mut note_tasks, event, &ingress.tx);
                                }
                            }
                        } else {
                            let event = self.inner.native_notes.lock().event(frame);
                            match event {
                                Some(notes::NoteEvent::Download(download)) => ingress.submit_download(download)?,
                                Some(notes::NoteEvent::Failed(event)) => {
                                    self.queue_native_invitation(&mut note_tasks, event, &ingress.tx);
                                }
                                None => {}
                            }
                        }
                    }
                    Some(joined) = ingress.join_next(), if ingress.has_workers() => {
                        ingress.complete(joined).await?;
                    }
                }
                }
            }.await;
            #[cfg(feature = "simplex-native-call")]
            {
                if let Some(call) = self.inner.native_call.lock().as_ref() {
                    call.cancel();
                }
                let _ = tokio::time::timeout(Duration::from_secs(5), async {
                    while call_tasks.join_next().await.is_some() {}
                })
                .await;
            }
            return listen_result;
        }
        let (program, args) = settings
            .bridge_command
            .split_first()
            .context("simplex_bridge_command_missing")?;
        let mut child = bridge_command(program, args)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .context("simplex_bridge_spawn_failed")?;
        let mut input = child.stdin.take().context("simplex_bridge_stdin_missing")?;
        let output = child
            .stdout
            .take()
            .context("simplex_bridge_stdout_missing")?;
        let (writer, mut writes) = mpsc::channel::<Value>(32);
        let (events, mut reads) = mpsc::channel(32);
        *self.inner.writer.lock() = Some(writer);
        let mut tasks = tokio::task::JoinSet::new();
        tasks.spawn(async move {
            while let Some(value) = writes.recv().await {
                let mut data = serde_json::to_vec(&value)?;
                data.push(b'\n');
                input.write_all(&data).await?;
            }
            Ok::<(), anyhow::Error>(())
        });
        let channel = self.clone();
        tasks.spawn(async move {
            let mut reader = BufReader::new(output);
            loop {
                let mut line = String::new();
                let count = (&mut reader).take(MAX_FRAME).read_line(&mut line).await?;
                ensure!(
                    count > 0 && line.ends_with('\n'),
                    "simplex_bridge_invalid_frame"
                );
                let value: Value =
                    serde_json::from_str(&line).context("simplex_bridge_invalid_json")?;
                if value["type"] == "result" {
                    if let Some(id) = value["id"].as_str()
                        && let Some(waiter) = channel.inner.pending.lock().remove(id)
                        && waiter.send(value).is_err()
                    {
                        continue; // the request owner already cancelled
                    }
                } else {
                    if matches!(value["type"].as_str(), Some("interrupted" | "call_ended")) {
                        // Drop synthesis immediately, even while STT is pending.
                        let contact = value["contact"].as_str().unwrap_or("");
                        let call_id = value["call_id"].as_str().unwrap_or("");
                        for draft in channel.inner.drafts.lock().values() {
                            if draft.contact == contact
                                && draft.scope.split('/').next() == Some(call_id)
                            {
                                draft.cancel.cancel();
                            }
                        }
                    }
                    // Never block the only bridge reply reader on its own event consumer.
                    // Reconnect on overload rather than silently dropping ordered audio.
                    events.try_send(value).map_err(|error| match error {
                        mpsc::error::TrySendError::Full(_) => {
                            anyhow::Error::msg("simplex_bridge_event_overflow")
                        }
                        mpsc::error::TrySendError::Closed(_) => {
                            anyhow::Error::msg("simplex_event_loop_closed")
                        }
                    })?;
                }
            }
        });
        let channel = self.clone();
        tasks.spawn(async move {
            channel
                .request(json!({
                    "type": "init",
                    "websocket_url": settings.websocket_url,
                    "bot_commands": simplex_bot_commands(),
                }))
                .await?;
            let mut ingress = OrderedMessageIngress::new(
                channel.clone(),
                tx.clone(),
                MAX_CONCURRENT_BATCH_TRANSCRIPTIONS,
            );
            loop {
                tokio::select! {
                    event = reads.recv() => {
                        let Some(event) = event else {
                            break;
                        };
                        let note = matches!(
                            event["type"].as_str(),
                            Some("utterance" | "voice_note" | "voice_invitation")
                        );
                        let contact = event["contact"].as_str().unwrap_or("").to_string();
                        if OrderedMessageIngress::accepts(&event) {
                            if let Err(error) = ingress.submit(event) {
                                channel
                                    .report_event_failure(&contact, note, error)
                                    .await;
                            }
                        } else if let Err(error) = channel.event(event, &tx).await {
                            channel
                                .report_event_failure(&contact, note, error)
                                .await;
                        }
                    }
                    Some(joined) = ingress.join_next(), if ingress.has_workers() => {
                        ingress.complete(joined).await?;
                    }
                }
            }
            ingress.drain().await?;
            Ok::<(), anyhow::Error>(())
        });
        let cancel = self.inner.cancel.lock().clone();
        let result = tokio::select! {
            () = cancel.cancelled() => Ok(()),
            result = tasks.join_next() => match result {
                Some(Ok(result)) => result,
                Some(Err(error)) => Err(anyhow::Error::new(error).context("simplex_bridge_task_failed")),
                None => Err(anyhow::Error::msg("simplex_bridge_tasks_missing")),
            },
        };
        self.inner.writer.lock().take();
        self.inner.pending.lock().clear();
        self.inner.drafts.lock().clear();
        self.inner.transcripts.lock().clear();
        self.inner.call_transcriptions.lock().clear();
        self.inner.recognition.lock().clear();
        tasks.abort_all();
        while tasks.join_next().await.is_some() {}
        // Closing stdin gives the helper a chance to close browser/media first.
        stop_bridge(&mut child).await?;
        result
    }
    async fn send(&self, message: &SendMessage) -> Result<()> {
        ensure!(
            self.allowed(&message.recipient, false),
            "simplex_contact_not_authorized"
        );
        if message.thread_ts.is_none() {
            if self.uses_native_text()
                && (message.suppress_voice
                    || !self.wants_note(&message.recipient, message.force_voice))
            {
                return self.send_native_text(message).await;
            }
            return self
                .finish_reply(
                    &message.recipient,
                    None,
                    None,
                    &message.content,
                    message.suppress_voice,
                    message.force_voice,
                )
                .await;
        }
        self.request(
            json!({"type": "send", "contact": message.recipient, "text": message.content}),
        )
        .await?;
        if !message.suppress_voice
            && let Some(scope) = &message.thread_ts
        {
            let mut draft = VoiceDraft::new(self.clone(), message.recipient.clone(), scope.clone());
            draft.finish(&message.content).await?;
        }
        Ok(())
    }
    async fn send_draft(&self, message: &SendMessage) -> Result<Option<String>> {
        ensure!(
            self.allowed(&message.recipient, false),
            "simplex_contact_not_authorized"
        );
        let id = uuid::Uuid::new_v4().to_string();
        // Text-only turns do not allocate a speech worker. The stored draft is
        // only a delivery scope; no model or policy snapshot is retained.
        let mut draft = VoiceDraft::new(
            self.clone(),
            message.recipient.clone(),
            message.thread_ts.clone().unwrap_or_default(),
        );
        // The bridge owns physical item IDs. This reference is created only
        // after its live-start ACK; every subsequent effect rechecks live config.
        let connected = self.uses_native_text() || self.inner.writer.lock().is_some();
        if connected {
            self.request(json!({"type":"live_start","contact":message.recipient,
                "draft":id,"text":simplex_progress("processing")}))
                .await?;
            draft.text = Some(LiveTextDraft::new(
                self.clone(),
                message.recipient.clone(),
                id.clone(),
            ));
        }
        self.inner.drafts.lock().insert(id.clone(), draft);
        Ok(Some(id))
    }
    fn supports_turn_flush_narration(&self) -> bool {
        true
    }
    async fn update_draft(&self, recipient: &str, id: &str, text: &str) -> Result<()> {
        ensure!(
            self.allowed(recipient, false),
            "simplex_contact_not_authorized"
        );
        let drafts = self.inner.drafts.lock();
        if let Some(draft) = drafts.get(id) {
            ensure!(draft.contact == recipient, "simplex_draft_scope_mismatch");
            if draft.cancelled {
                return Ok(());
            }
            if let Some(live) = &draft.text {
                let phase = text
                    .strip_prefix(&draft.narration_delivered)
                    .context("simplex_narration_prefix_mismatch")?
                    .trim();
                if !phase.is_empty() {
                    live.update(phase, false);
                }
            }
        }
        Ok(())
    }
    async fn update_draft_lifecycle(
        &self,
        recipient: &str,
        id: &str,
        event: ProgressEvent,
    ) -> Result<()> {
        ensure!(
            self.allowed(recipient, false),
            "simplex_contact_not_authorized"
        );
        let drafts = self.inner.drafts.lock();
        if let Some(draft) = drafts.get(id) {
            ensure!(draft.contact == recipient, "simplex_draft_scope_mismatch");
            if draft.cancelled {
                return Ok(());
            }
            if let Some(live) = &draft.text {
                live.update(
                    &simplex_progress(match event {
                        ProgressEvent::Reasoning => "thinking",
                        ProgressEvent::RunningTool
                        | ProgressEvent::CompactingContext
                        | ProgressEvent::FinalizingResponse => "working",
                        ProgressEvent::Received
                        | ProgressEvent::Planning
                        | ProgressEvent::WaitingOnModel => "processing",
                    }),
                    true,
                );
            }
        }
        Ok(())
    }
    async fn flush_draft_turn(&self, recipient: &str, id: &str, text: &str) -> Result<()> {
        ensure!(
            self.allowed(recipient, false),
            "simplex_contact_not_authorized"
        );
        let suffix = {
            let drafts = self.inner.drafts.lock();
            let Some(draft) = drafts.get(id) else {
                return Ok(());
            };
            ensure!(draft.contact == recipient, "simplex_draft_scope_mismatch");
            if draft.cancelled {
                return Ok(());
            }
            text.strip_prefix(&draft.narration_delivered)
                .context("simplex_narration_prefix_mismatch")?
                .trim()
                .to_string()
        };
        if suffix.is_empty() {
            return Ok(());
        }
        // The shared updater already applies outbound hooks, protocol filtering,
        // and leak detection. This is a text delivery; call speech and the final
        // voice note retain their existing owners and must not be generated twice.
        let mut live = self
            .inner
            .drafts
            .lock()
            .get_mut(id)
            .and_then(|draft| draft.text.take());
        let result = if let Some(live) = live.as_mut() {
            live.stop().await?;
            self.request(
                json!({"type":"live_flush","contact":recipient,"draft":id,"text":suffix,
                "receipt":format!("{:x}",Sha256::digest(text.as_bytes()))}),
            )
            .await
        } else {
            self.request(json!({"type":"send", "contact":recipient, "text":suffix}))
                .await
        };
        if let Some(draft) = self.inner.drafts.lock().get_mut(id) {
            ensure!(draft.contact == recipient, "simplex_draft_scope_mismatch");
            if result.is_ok() {
                draft.narration_delivered = text.to_string();
                if live.is_some() {
                    live = Some(LiveTextDraft::new(
                        self.clone(),
                        recipient.into(),
                        id.into(),
                    ));
                }
            }
            // Failed flushes suspend previews until a confirmed flush/finalize.
            draft.text = live;
        }
        result
    }
    async fn prepare_voice_draft(
        &self,
        recipient: &str,
        id: &str,
        text: &str,
        force_voice: bool,
    ) -> Result<()> {
        ensure!(
            self.allowed(recipient, false),
            "simplex_contact_not_authorized"
        );
        if text.trim() == crate::orchestrator::SESSION_INTERRUPTED_MARKER {
            return Ok(());
        }
        let mut drafts = self.inner.drafts.lock();
        if let Some(draft) = drafts.get_mut(id) {
            ensure!(draft.contact == recipient, "simplex_draft_scope_mismatch");
            if draft.cancelled {
                return Ok(());
            }
            if draft.scope.is_empty() && self.wants_note(recipient, force_voice) {
                if draft
                    .note
                    .as_ref()
                    .is_none_or(|note| note.revision != self.inner.config.revision())
                {
                    draft.note = Some(self.start_note(recipient, force_voice)?);
                }
                if let Some(note) = &draft.note {
                    note.job.update(text);
                }
            }
        }
        Ok(())
    }
    fn supports_voice_draft_finalization(&self) -> bool {
        true
    }
    async fn finalize_draft_with_modality(
        &self,
        recipient: &str,
        id: &str,
        text: &str,
        suppress_voice: bool,
        force_voice: bool,
    ) -> Result<()> {
        let draft = self.take_draft_for_delivery(recipient, id)?;
        self.finish_reply(
            recipient,
            Some(draft),
            Some(id),
            text,
            suppress_voice,
            force_voice,
        )
        .await
    }
    async fn stream_voice_draft(
        &self,
        recipient: &str,
        id: &str,
        phase: usize,
        text: &str,
        finished: bool,
    ) -> Result<()> {
        ensure!(
            self.allowed(recipient, false),
            "simplex_contact_not_authorized"
        );
        if text.trim() == crate::orchestrator::SESSION_INTERRUPTED_MARKER {
            return Ok(());
        }
        if let Some(draft) = self.inner.drafts.lock().get_mut(id) {
            ensure!(draft.contact == recipient, "simplex_draft_scope_mismatch");
            if draft.cancelled {
                return Ok(());
            }
            if !draft.scope.is_empty() {
                draft.update(phase, text, finished);
            }
        }
        Ok(())
    }
    async fn finalize_draft(
        &self,
        recipient: &str,
        id: &str,
        text: &str,
        suppress_voice: bool,
    ) -> Result<()> {
        let draft = self.take_draft_for_delivery(recipient, id)?;
        self.finish_reply(
            recipient,
            Some(draft),
            Some(id),
            text,
            suppress_voice,
            false,
        )
        .await
    }
    async fn cancel_draft(&self, recipient: &str, id: &str) -> Result<()> {
        let mut draft = self.take_draft(recipient, id)?;
        let Some(draft_ref) = draft.as_mut() else {
            return Ok(());
        };
        draft_ref.cancelled = true;
        draft_ref.cancel.cancel();
        let mut first_error = None;
        let mut text_cleanup_pending = false;
        if let Some(text) = draft_ref.text.as_mut() {
            if let Err(error) = text.stop().await {
                first_error = Some(error);
            }
            // Cleanup remains safe after a live grant is revoked: the command
            // targets only the bridge-owned item previously created for this
            // validated draft. Keep the native owner until this terminal ACK.
            if let Err(error) = self
                .request(json!({"type":"live_cancel","contact":recipient,"draft":id,
                    "interrupted":simplex_progress("interrupted")}))
                .await
            {
                text_cleanup_pending = true;
                if first_error.is_none() {
                    first_error = Some(error);
                }
            }
        }
        if !draft_ref.scope.is_empty()
            && let Err(error) = self
                .request(
                    json!({"type": "stop_audio", "contact": recipient, "scope": draft_ref.scope}),
                )
                .await
            && first_error.is_none()
        {
            first_error = Some(error);
        }
        if text_cleanup_pending {
            let mut drafts = self.inner.drafts.lock();
            ensure!(
                !drafts.contains_key(id),
                "simplex_draft_cancel_owner_conflict"
            );
            drafts.insert(
                id.to_string(),
                draft.context("simplex_draft_cancel_owner_missing")?,
            );
        }
        first_error.map_or(Ok(()), Err)
    }
}

fn simplex_progress(phase: &str) -> String {
    zeroclaw_runtime::i18n::get_required_cli_string(match phase {
        "thinking" => "channel-simplex-progress-thinking",
        "working" => "channel-simplex-progress-working",
        "interrupted" => "channel-simplex-progress-interrupted",
        _ => "channel-simplex-progress-processing",
    })
}

#[derive(Clone)]
struct LiveTextFrame {
    text: String,
    status: bool,
}

/// Owns one coalesced preview stream, never a policy snapshot or transcript.
/// The bridge alone owns physical message IDs. Native dispatch rechecks the
/// canonical live peer grant immediately before each external edit.
struct LiveTextDraft {
    updates: watch::Sender<Option<LiveTextFrame>>,
    cancel: CancellationToken,
    worker: Option<tokio::task::JoinHandle<Result<()>>>,
}
impl Drop for LiveTextDraft {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}
impl LiveTextDraft {
    fn new(channel: SimplexChannel, contact: String, id: String) -> Self {
        let (updates, mut rx) = watch::channel::<Option<LiveTextFrame>>(None);
        let cancel = CancellationToken::new();
        let stop = cancel.clone();
        let channel = Arc::downgrade(&channel.inner);
        let worker = zeroclaw_spawn::spawn!(async move {
            let mut last = tokio::time::Instant::now() - Duration::from_millis(500);
            loop {
                tokio::select! {
                    () = stop.cancelled() => return Ok(()),
                    changed = rx.changed() => { if changed.is_err() { return Ok(()); } }
                }
                tokio::select! {
                    () = stop.cancelled() => return Ok(()),
                    () = tokio::time::sleep_until(last + Duration::from_millis(500)) => {}
                }
                let frame = rx.borrow_and_update().clone();
                let Some(frame) = frame else {
                    continue;
                };
                let Some(inner) = channel.upgrade() else {
                    return Ok(());
                };
                let channel = SimplexChannel { inner };
                if !channel.allowed(&contact, false) {
                    return Ok(());
                }
                // Let admitted edits settle their receipts even if cancellation
                // arrives while the CLI acknowledgement is in flight.
                let result = channel
                    .request(
                        json!({"type":if frame.status {"live_status"} else {"live_update"},
                        "contact":contact,"draft":id,"text":frame.text}),
                    )
                    .await;
                if result.is_err() {
                    ::zeroclaw_log::record!(
                        WARN,
                        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail),
                        "simplex_live_preview_failed"
                    );
                }
                last = tokio::time::Instant::now();
            }
        });
        Self {
            updates,
            cancel,
            worker: Some(worker),
        }
    }
    fn update(&self, text: &str, status: bool) {
        if self.worker.is_some() {
            self.updates.send_replace(Some(LiveTextFrame {
                text: text.into(),
                status,
            }));
        }
    }
    async fn stop(&mut self) -> Result<()> {
        self.cancel.cancel();
        if let Some(worker) = self.worker.take() {
            worker.await.map_err(|_| {
                anyhow::Error::new(zeroclaw_api::channel::FinalizeUndelivered {
                    reason: "simplex_live_worker_join_failed".into(),
                })
            })??;
        }
        Ok(())
    }
}

#[derive(Clone, Default)]
struct SpeechSnapshot {
    text: String,
    finished: bool,
}
// A draft owns its synthesis job and the same per-turn manager needed to join
// its output format. Neither is an additional policy authority.
struct NoteSpeech {
    revision: ConfigRevision,
    manager: Arc<crate::tts::TtsManager>,
    job: crate::tts::SpeechJob,
}
struct VoiceDraft {
    text: Option<LiveTextDraft>,
    // Creates the fact that this guarded narration prefix was accepted by the
    // bridge. Advance only after ACK; this is delivery evidence, not policy.
    narration_delivered: String,
    contact: String,
    scope: String,
    channel: std::sync::Weak<Inner>,
    note: Option<NoteSpeech>,
    phase: usize,
    phase_start: usize,
    updates: watch::Sender<SpeechSnapshot>,
    worker: Option<tokio::task::JoinHandle<Result<()>>>,
    cancel: CancellationToken,
    cancelled: bool,
}
impl Drop for VoiceDraft {
    fn drop(&mut self) {
        // Cancel synthesis immediately, but let an admitted audio delivery
        // settle its receipt. Aborting that future would strand an intent.
        self.cancel.cancel();
    }
}
impl VoiceDraft {
    fn new(channel: SimplexChannel, contact: String, scope: String) -> Self {
        let (updates, _) = watch::channel(SpeechSnapshot::default());
        Self {
            text: None,
            narration_delivered: String::new(),
            contact,
            scope,
            channel: Arc::downgrade(&channel.inner),
            note: None,
            phase: 0,
            phase_start: 0,
            updates,
            worker: None,
            cancel: CancellationToken::new(),
            cancelled: false,
        }
    }
    fn update(&mut self, phase: usize, text: &str, phase_finished: bool) {
        let mut snapshot = self.updates.borrow().clone();
        if phase != self.phase {
            snapshot.text.push_str("\n\n");
            self.phase_start = snapshot.text.len();
            self.phase = phase;
        }
        if !phase_finished {
            snapshot.text.truncate(self.phase_start);
            snapshot.text.push_str(text);
        } else if !snapshot.text.ends_with("\n\n") {
            snapshot.text.push_str("\n\n");
        }
        self.updates.send_replace(snapshot);
        self.start();
    }
    fn start(&mut self) {
        if self.worker.is_some() || self.scope.is_empty() {
            return;
        }
        let channel = self.channel.clone();
        let contact = self.contact.clone();
        let scope = self.scope.clone();
        let mut rx = self.updates.subscribe();
        // Spawned tasks do not inherit task locals. Transfer the existing turn
        // coordinate; its port rechecks live admission at actual delivery.
        let cancel = self.cancel.clone();
        self.worker = Some(zeroclaw_spawn::spawn!(async move {
            let mut spoken = Vec::new();
            loop {
                if cancel.is_cancelled() {
                    return Ok(());
                }
                let snapshot = rx.borrow_and_update().clone();
                let channel = SimplexChannel {
                    inner: channel.upgrade().context("simplex_channel_closed")?,
                };
                let manager = channel.manager(&contact, true)?;
                let cfg = crate::speech_segment::SpeechSegmentConfig::default()
                    .with_max_chars(manager.max_text_length());
                let segments =
                    crate::speech_segment::ready_segments(&snapshot.text, &cfg, snapshot.finished);
                ensure!(
                    segments.starts_with(&spoken),
                    "simplex_live_speech_rewritten"
                );
                if let Some(segment) = segments.get(spoken.len()) {
                    let audio = tokio::select! {
                        () = cancel.cancelled() => return Ok(()),
                        result = manager.synthesize(segment) => result?,
                    };
                    ensure!(
                        !audio.is_empty() && audio.len() <= 5 * 1024 * 1024,
                        "simplex_invalid_tts_audio"
                    );
                    let latest = rx.borrow().clone();
                    let current =
                        crate::speech_segment::ready_segments(&latest.text, &cfg, latest.finished);
                    ensure!(
                        current.starts_with(&spoken) && current.get(spoken.len()) == Some(segment),
                        "simplex_live_speech_rewritten"
                    );
                    ensure!(
                        channel.allowed(&contact, true),
                        "simplex_call_not_authorized"
                    );
                    channel
                            .request(json!({"type": "audio", "contact": contact, "scope": scope,
                        "audio": base64::engine::general_purpose::STANDARD.encode(audio), "text":segment,
                        "format":manager.agent_output_format().unwrap_or("wav")}))
                    .await?;
                    spoken.push(segment.clone());
                    continue;
                }
                if snapshot.finished {
                    return Ok(());
                }
                drop(channel);
                tokio::select! {
                    () = cancel.cancelled() => return Ok(()),
                    changed = rx.changed() => {changed.context("simplex_speech_cancelled")?;}
                }
            }
        }));
    }
    async fn finish(&mut self, text: &str) -> Result<()> {
        if self.scope.is_empty() {
            return Ok(());
        }
        let mut snapshot = self.updates.borrow().clone();
        // Final sanitization can trim whitespace. Preserve earlier, already
        // audible phases and apply the final reply only to its current phase.
        if !snapshot.text.trim().ends_with(text.trim()) {
            snapshot.text.truncate(self.phase_start);
            snapshot.text.push_str(text);
        }
        snapshot.finished = true;
        self.updates.send_replace(snapshot);
        self.start();
        if let Some(worker) = &mut self.worker {
            worker.await.context("simplex_speech_worker_failed")??;
        }
        self.worker.take();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    mod note_policy_tests {
        include!("simplex/note_policy_tests.rs");
    }

    use super::*;
    use zeroclaw_config::{
        live::LiveConfig,
        multi_agent::{PeerGroupConfig, PeerUsername},
        schema::{AliasedAgentConfig, Config, SimplexConfig},
    };

    fn fixture() -> (SimplexChannel, LiveConfig) {
        let mut config = Config::default();
        config.channels.simplex.insert(
            "personal".into(),
            SimplexConfig {
                enabled: true,
                calls_enabled: true,
                websocket_url: "ws://127.0.0.1:5225".into(),
                bridge_command: vec!["fixture".into()],
                ..Default::default()
            },
        );
        config.agents.insert(
            "assistant".into(),
            AliasedAgentConfig {
                channels: vec!["simplex.personal".into()],
                ..Default::default()
            },
        );
        config.peer_groups.insert(
            "owner".into(),
            PeerGroupConfig {
                channel: "simplex.personal".into(),
                external_peers: vec![PeerUsername("17".into())],
                ..Default::default()
            },
        );
        let live = LiveConfig::new(config);
        (SimplexChannel::new("personal".into(), live.handle()), live)
    }

    #[tokio::test]
    async fn native_text_dispatches_and_replies_over_the_cli_socket() {
        use futures_util::{SinkExt, StreamExt};
        use tokio_tungstenite::tungstenite::Message;

        let socket = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let (channel, live) = fixture();
        let mut config = live.snapshot();
        let settings = config.channels.simplex.get_mut("personal").unwrap();
        settings.calls_enabled = false;
        settings.bridge_command.clear();
        settings.websocket_url = format!("ws://{}", socket.local_addr().unwrap()); // nosemgrep: javascript.lang.security.detect-insecure-websocket.detect-insecure-websocket
        live.publish(live.next_revision().unwrap(), config).unwrap();
        let cancel = CancellationToken::new();
        channel.set_cancel_token(cancel.clone());

        tokio::time::timeout(Duration::from_secs(5), async {
            let (tx, mut rx) = mpsc::channel(4);
            let listener = channel.clone();
            let listening = zeroclaw_spawn::spawn!(async move { listener.listen(tx).await });
            let (stream, _) = socket.accept().await.unwrap();
            let mut incoming = tokio_tungstenite::accept_async(stream).await.unwrap();
            let item = |contact, id, body| {
                json!({
                    "chatInfo":{"type":"direct","contact":{"contactId":contact}},
                    "chatItem":{"chatDir":{"type":"directRcv"},"meta":{"itemId":id},
                        "content":{"type":"rcvMsgContent","msgContent":{"type":"text","text":body}}}
                })
            };
            incoming
                .send(Message::Text(
                    json!({"resp":{"type":"newChatItems","chatItems":[
                        item(18, 41, "blocked"), item(17, 42, "hello")
                    ]}})
                    .to_string()
                    .into(),
                ))
                .await
                .unwrap();
            let msg = rx.recv().await.unwrap();
            assert_eq!(msg.content, "hello");
            assert_eq!(msg.reply_target, "17");

            let (stream, _) = socket.accept().await.unwrap();
            let mut profile = tokio_tungstenite::accept_async(stream).await.unwrap();
            let expected = simplex_bot_commands();
            for (command, response) in [
                ("/p".to_owned(), json!({"type":"userProfile","profile":{}})),
                (
                    format!("/set bot commands {}", expected.iter().map(|command| {
                        format!("'{}':{}", command["label"].as_str().unwrap(), command["keyword"].as_str().unwrap())
                    }).collect::<Vec<_>>().join(",")),
                    json!({"type":"cmdOk"}),
                ),
                ("/p".to_owned(), json!({"type":"userProfile","profile":{"peerType":"bot","preferences":{"commands":expected}}})),
            ] {
                let frame = profile.next().await.unwrap().unwrap();
                let frame: Value = serde_json::from_str(frame.to_text().unwrap()).unwrap();
                assert_eq!(frame["cmd"], command);
                profile.send(Message::Text(json!({
                    "corrId":frame["corrId"],"resp":response
                }).to_string().into())).await.unwrap();
            }
            let sending = zeroclaw_spawn::spawn!(async move {
                channel.send(&SendMessage::new("**Hi**", "17")).await
            });
            let (stream, _) = socket.accept().await.unwrap();
            let mut outgoing = tokio_tungstenite::accept_async(stream).await.unwrap();
            let frame = outgoing.next().await.unwrap().unwrap();
            let frame: Value = serde_json::from_str(frame.to_text().unwrap()).unwrap();
            assert_eq!(
                frame["cmd"],
                r#"/_send @17 json [{"msgContent":{"text":"*Hi*","type":"text"}}]"#
            );
            outgoing
                .send(Message::Text(
                    json!({
                        "corrId":frame["corrId"],"resp":{"type":"newChatItems"}
                    })
                    .to_string()
                    .into(),
                ))
                .await
                .unwrap();
            sending.await.unwrap().unwrap();
            assert!(rx.try_recv().is_err());
            cancel.cancel();
            listening.await.unwrap().unwrap();
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn native_live_reply_keeps_one_cli_item() {
        use futures_util::{SinkExt, StreamExt};
        use tokio_tungstenite::tungstenite::Message;
        let socket = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let (channel, live) = fixture();
        let mut config = live.snapshot();
        let settings = config.channels.simplex.get_mut("personal").unwrap();
        settings.calls_enabled = false;
        settings.bridge_command.clear();
        settings.websocket_url = format!("ws://{}", socket.local_addr().unwrap()); // nosemgrep: javascript.lang.security.detect-insecure-websocket.detect-insecure-websocket
        live.publish(live.next_revision().unwrap(), config).unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            let server = zeroclaw_spawn::spawn!(async move {
                for (prefix, response) in [
                    (
                        "/_send @17 live=on json ",
                        json!({"type":"newChatItems","chatItems":[{
                            "chatInfo":{"type":"direct","contact":{"contactId":17}},
                            "chatItem":{"chatDir":{"type":"directSnd"},"meta":{"itemId":77}}
                        }]}),
                    ),
                    (
                        "/_update item @17 77 live=on json ",
                        json!({"type":"chatItemUpdated"}),
                    ),
                    (
                        "/_update item @17 77 json ",
                        json!({"type":"chatItemUpdated"}),
                    ),
                ] {
                    let (stream, _) = socket.accept().await.unwrap();
                    let mut cli = tokio_tungstenite::accept_async(stream).await.unwrap();
                    let frame = cli.next().await.unwrap().unwrap();
                    let frame: Value = serde_json::from_str(frame.to_text().unwrap()).unwrap();
                    assert!(frame["cmd"].as_str().unwrap().starts_with(prefix));
                    cli.send(Message::Text(
                        json!({
                            "corrId":frame["corrId"],"resp":response
                        })
                        .to_string()
                        .into(),
                    ))
                    .await
                    .unwrap();
                }
            });
            let id = channel
                .send_draft(&SendMessage::new("", "17"))
                .await
                .unwrap()
                .unwrap();
            channel
                .request(json!({"type":"live_update","draft":id,"contact":"17","text":"Preview"}))
                .await
                .unwrap();
            channel
                .finalize_draft("17", &id, "Final", true)
                .await
                .unwrap();
            assert!(channel.inner.native_live.lock().is_empty());
            server.await.unwrap();
        })
        .await
        .unwrap();
    }

    #[test]
    fn bridge_rejections_preserve_known_failure_without_guessing_on_lost_acceptance() {
        use zeroclaw_api::channel::FinalizeUncertainDelivery;
        assert!(bridge_result(json!({"ok":true})).is_ok());
        assert!(
            bridge_result(json!({"ok":false,"not_delivered":true}))
                .unwrap_err()
                .downcast_ref::<FinalizeUncertainDelivery>()
                .is_none()
        );
        assert!(
            bridge_result(json!({"ok":false}))
                .unwrap_err()
                .downcast_ref::<FinalizeUncertainDelivery>()
                .is_some()
        );
    }

    #[test]
    fn public_bot_menu_advertises_only_parameterless_session_commands() {
        let commands = simplex_bot_commands();
        let keywords = commands
            .iter()
            .map(|command| command["keyword"].as_str().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(
            keywords,
            [
                "new", "clear", "stop", "thinking", "model", "models", "config"
            ]
        );
        assert!(commands.iter().all(|command| {
            command["type"] == "command"
                && command["label"]
                    .as_str()
                    .is_some_and(|label| !label.is_empty())
                && command.get("params").is_none()
        }));
        assert!(
            keywords
                .iter()
                .all(|keyword| !matches!(*keyword, "compact" | "hindsight"))
        );
    }

    fn record_bridge(
        channel: &SimplexChannel,
    ) -> (Arc<Mutex<Vec<Value>>>, tokio::task::JoinHandle<()>) {
        let (writer, mut requests) = mpsc::channel::<Value>(32);
        *channel.inner.writer.lock() = Some(writer);
        let values = Arc::new(Mutex::new(Vec::new()));
        let recorded = values.clone();
        let channel = channel.clone();
        let worker = zeroclaw_spawn::spawn!(async move {
            while let Some(value) = requests.recv().await {
                recorded.lock().push(value.clone());
                if let Some(waiter) = channel
                    .inner
                    .pending
                    .lock()
                    .remove(value["id"].as_str().unwrap())
                {
                    waiter.send(json!({"ok":true})).ok();
                }
            }
        });
        (values, worker)
    }
    async fn wait_for_live_update(values: &Mutex<Vec<Value>>) {
        tokio::time::timeout(Duration::from_secs(3), async {
            while !values
                .lock()
                .iter()
                .any(|value| value["type"] == "live_update")
            {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
    }
    fn allow_contacts(live: &LiveConfig, contacts: &[&str]) {
        let mut config = live.snapshot();
        config
            .peer_groups
            .get_mut("owner")
            .unwrap()
            .external_peers
            .extend(
                contacts
                    .iter()
                    .map(|contact| PeerUsername((*contact).into())),
            );
        live.publish(live.next_revision().unwrap(), config).unwrap();
    }
    fn configure_batch_transcription(live: &LiveConfig, uri: String) {
        use zeroclaw_config::schema::LocalWhisperTranscriptionProviderConfig;
        let mut config = live.snapshot();
        config.transcription.enabled = true;
        config.transcription.max_duration_secs = 600;
        config
            .agents
            .get_mut("assistant")
            .unwrap()
            .transcription_provider = "local_whisper.fixture".into();
        config.providers.transcription.local_whisper.insert(
            "fixture".into(),
            LocalWhisperTranscriptionProviderConfig {
                uri,
                ..Default::default()
            },
        );
        live.publish(live.next_revision().unwrap(), config).unwrap();
    }
    fn batch_voice_event(contact: &str, id: &str, filename: &str) -> Value {
        json!({
            "type": "voice_note",
            "contact": contact,
            "id": id,
            "audio": base64::engine::general_purpose::STANDARD.encode(b"audio"),
            "filename": filename,
            "duration": 2,
        })
    }
    async fn wait_for_started_requests(started: &Mutex<Vec<String>>, expected: usize) {
        tokio::time::timeout(Duration::from_secs(3), async {
            while started.lock().len() < expected {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
    }
    async fn drain_ingress(ingress: &mut OrderedMessageIngress) {
        while let Some(joined) = ingress.join_next().await {
            ingress.complete(joined).await.unwrap();
        }
        assert_eq!(ingress.pending_events, 0);
    }
    #[tokio::test]
    async fn live_text_waits_in_processing_until_reasoning_is_observed() {
        let (channel, _) = fixture();
        let (values, worker) = record_bridge(&channel);
        let id = channel
            .send_draft(&SendMessage::new("", "17"))
            .await
            .unwrap()
            .unwrap();
        for (event, state) in [
            (ProgressEvent::WaitingOnModel, "processing"),
            (ProgressEvent::Reasoning, "thinking"),
            (ProgressEvent::WaitingOnModel, "processing"),
        ] {
            channel
                .update_draft_lifecycle("17", &id, event)
                .await
                .unwrap();
            tokio::time::timeout(Duration::from_secs(3), async {
                loop {
                    if values.lock().last().is_some_and(|value| {
                        value["type"] == "live_status" && value["text"] == simplex_progress(state)
                    }) {
                        break;
                    }
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap();
        }
        channel.cancel_draft("17", &id).await.unwrap();
        worker.abort();
    }

    #[tokio::test]
    async fn live_text_coalesces_updates_and_finalizes_without_a_duplicate_send() {
        let (channel, _) = fixture();
        let (values, worker) = record_bridge(&channel);
        let id = channel
            .send_draft(&SendMessage::new("", "17"))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(values.lock()[0]["type"], "live_start");
        assert_eq!(values.lock()[0]["text"], simplex_progress("processing"));
        // Legacy progress can contain arguments or provider reasoning; it must
        // never acquire the typed lifecycle display authority.
        channel
            .update_draft_progress("17", &id, "private tool arguments")
            .await
            .unwrap();
        for index in 0..100 {
            channel
                .update_draft("17", &id, &format!("Visible partial {index}"))
                .await
                .unwrap();
        }
        wait_for_live_update(&values).await;
        let frames = values.lock().clone();
        assert!(
            frames
                .iter()
                .filter(|value| value["type"] == "live_update")
                .count()
                < 5
        );
        assert_eq!(frames.last().unwrap()["text"], "Visible partial 99");
        assert!(
            !frames
                .iter()
                .any(|value| value["text"] == "private tool arguments")
        );
        assert!(channel.cancel_draft("18", &id).await.is_err());
        assert!(channel.inner.drafts.lock().contains_key(&id));
        channel
            .finalize_draft("17", &id, "Final answer", true)
            .await
            .unwrap();
        assert_eq!(values.lock().last().unwrap()["type"], "live_finish");
        let before = values.lock().len();
        let error = channel
            .finalize_draft("17", &id, "Final answer", true)
            .await
            .unwrap_err();
        assert!(
            error
                .downcast_ref::<zeroclaw_api::channel::FinalizeUndelivered>()
                .is_some()
        );
        assert_eq!(values.lock().len(), before);
        assert!(!values.lock().iter().any(|value| value["type"] == "send"));
        worker.abort();
    }
    #[tokio::test]
    async fn call_interruption_reaches_dispatch_before_live_text_cleanup_ack() {
        let (channel, _) = fixture();
        let (_, worker) = record_bridge(&channel);
        let id = channel
            .send_draft(&SendMessage::new("", "17").in_thread(Some("call/old".into())))
            .await
            .unwrap()
            .unwrap();
        let (writer, mut requests) = mpsc::channel::<Value>(2);
        *channel.inner.writer.lock() = Some(writer);
        let (tx, mut input) = mpsc::channel(2);
        let copy = channel.clone();
        let event = zeroclaw_spawn::spawn!(async move {
            copy.event(
                json!({"type":"interrupted","contact":"17","call_id":"call",
                "scope":"call/next","playback":{"interrupted":false}}),
                &tx,
            )
            .await
        });
        let cancel = tokio::time::timeout(Duration::from_secs(2), requests.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(cancel["type"], "live_cancel");
        // The platform edit is still in flight; dispatch must already know.
        assert_eq!(
            input.try_recv().unwrap().control,
            Some(ChannelControl::Interrupt)
        );
        let error = channel
            .finalize_draft("17", &id, "stale finalization", true)
            .await
            .unwrap_err();
        assert!(
            error
                .downcast_ref::<zeroclaw_api::channel::FinalizeUndelivered>()
                .is_some(),
            "finalization must be rejected while cancellation owns the draft"
        );
        channel
            .inner
            .pending
            .lock()
            .remove(cancel["id"].as_str().unwrap())
            .unwrap()
            .send(json!({"ok":true}))
            .unwrap();
        let audio = tokio::time::timeout(Duration::from_secs(2), requests.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(audio["type"], "stop_audio");
        channel
            .inner
            .pending
            .lock()
            .remove(audio["id"].as_str().unwrap())
            .unwrap()
            .send(json!({"ok":true}))
            .unwrap();
        event.await.unwrap().unwrap();
        worker.abort();
        assert!(!channel.inner.drafts.lock().contains_key(&id));
    }
    #[tokio::test]
    async fn speech_onset_cancels_live_draft_after_delivering_interrupt() {
        use futures_util::{SinkExt, StreamExt};
        use tokio_tungstenite::tungstenite::Message;
        use zeroclaw_config::schema::LocalWhisperTranscriptionProviderConfig;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let uri = format!(
            "ws://127.0.0.1:{}/stream",
            listener.local_addr().unwrap().port()
        );
        let server = zeroclaw_spawn::spawn!(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let mut socket = tokio_tungstenite::accept_async(tcp).await.unwrap();
            socket
                .send(Message::Text(
                    json!({"type":"ready","sampleRate":16000,"streaming":true})
                        .to_string()
                        .into(),
                ))
                .await
                .unwrap();
            while !matches!(socket.next().await, Some(Ok(Message::Binary(_)))) {}
            socket
                .send(Message::Text(
                    json!({"type":"speech_start","utteranceId":"u1"})
                        .to_string()
                        .into(),
                ))
                .await
                .unwrap();
            let _ = socket.next().await;
        });
        let (channel, live) = fixture();
        let mut config = live.snapshot();
        config.transcription.enabled = true;
        config
            .agents
            .get_mut("assistant")
            .unwrap()
            .transcription_provider = "local_whisper.fixture".into();
        config.providers.transcription.local_whisper.insert(
            "fixture".into(),
            LocalWhisperTranscriptionProviderConfig {
                stream_uri: Some(uri),
                ..Default::default()
            },
        );
        live.publish(live.next_revision().unwrap(), config).unwrap();
        let (_, initial_worker) = record_bridge(&channel);
        let id = channel
            .send_draft(&SendMessage::new("", "17").in_thread(Some("call/old".into())))
            .await
            .unwrap()
            .unwrap();
        let (writer, mut requests) = mpsc::channel::<Value>(4);
        *channel.inner.writer.lock() = Some(writer);
        let observer = channel.clone();
        let draft_id = id.clone();
        let bridge = zeroclaw_spawn::spawn!(async move {
            let speech = requests.recv().await.unwrap();
            assert_eq!(speech["type"], "speech_start");
            observer
                .inner
                .pending
                .lock()
                .remove(speech["id"].as_str().unwrap())
                .unwrap()
                .send(json!({"ok":true, "observation":{
                    "contact":"17","call_id":"call","scope":"call/u1",
                    "playback":{"interrupted":false}
                }}))
                .unwrap();
            let cancel = requests.recv().await.unwrap();
            assert_eq!(cancel["type"], "live_cancel");
            let error = observer
                .finalize_draft("17", &draft_id, "stale finalization", true)
                .await
                .unwrap_err();
            assert!(
                error
                    .downcast_ref::<zeroclaw_api::channel::FinalizeUndelivered>()
                    .is_some(),
                "finalization must be rejected while cancellation owns the draft"
            );
            observer
                .inner
                .pending
                .lock()
                .remove(cancel["id"].as_str().unwrap())
                .unwrap()
                .send(json!({"ok":true}))
                .unwrap();
            let audio = requests.recv().await.unwrap();
            assert_eq!(audio["type"], "stop_audio");
            observer
                .inner
                .pending
                .lock()
                .remove(audio["id"].as_str().unwrap())
                .unwrap()
                .send(json!({"ok":true}))
                .unwrap();
        });
        let (tx, mut rx) = mpsc::channel(4);
        assert!(channel.start_recognition("17", "call", &tx).await.unwrap());
        channel
            .event(
                json!({"type":"call_audio","contact":"17","call_id":"call","audio":"AAAAAA=="}),
                &tx,
            )
            .await
            .unwrap();
        let interrupt = tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(interrupt.control, Some(ChannelControl::Interrupt));
        bridge.await.unwrap();
        assert!(!channel.inner.drafts.lock().contains_key(&id));
        channel.inner.recognition.lock().clear();
        initial_worker.abort();
        tokio::time::timeout(Duration::from_secs(2), server)
            .await
            .unwrap()
            .unwrap();
    }
    #[tokio::test]
    async fn live_text_rechecks_permission_when_coalesced_frame_reaches_delivery() {
        let (channel, live) = fixture();
        let (values, worker) = record_bridge(&channel);
        let id = channel
            .send_draft(&SendMessage::new("", "17"))
            .await
            .unwrap()
            .unwrap();
        channel
            .update_draft("17", &id, "First frame")
            .await
            .unwrap();
        wait_for_live_update(&values).await;
        channel
            .update_draft("17", &id, "Must not leave after revocation")
            .await
            .unwrap();
        let mut config = live.snapshot();
        config
            .peer_groups
            .get_mut("owner")
            .unwrap()
            .external_peers
            .clear();
        live.publish(live.next_revision().unwrap(), config).unwrap();
        tokio::time::sleep(Duration::from_millis(600)).await;
        channel.cancel_draft("17", &id).await.unwrap();
        assert!(
            !values
                .lock()
                .iter()
                .any(|value| value["text"] == "Must not leave after revocation")
        );
        assert_eq!(
            values
                .lock()
                .iter()
                .filter(|value| value["type"] == "live_update")
                .count(),
            1
        );
        worker.abort();
    }
    #[tokio::test]
    async fn live_recovery_requires_current_grant_and_never_creates_a_user_turn() {
        let (channel, _) = fixture();
        let (values, worker) = record_bridge(&channel);
        let (tx, mut rx) = mpsc::channel(4);
        for contact in ["18", "17"] {
            channel
                .event(
                    json!({"type":"live_orphan","contact":contact,"item_id":42}),
                    &tx,
                )
                .await
                .unwrap();
        }
        assert_eq!(values.lock().len(), 1);
        assert_eq!(values.lock()[0]["type"], "live_recover");
        assert_eq!(values.lock()[0]["contact"], "17");
        assert!(rx.try_recv().is_err());
        worker.abort();
    }

    #[test]
    fn continuous_speech_chunks_form_one_input_only_after_silence() {
        let (channel, _) = fixture();
        let generation = CancellationToken::new();
        assert!(
            channel
                .assemble_transcript("17", "call/turn", "First part.", false, &generation)
                .unwrap()
                .is_none()
        );
        assert!(
            channel
                .assemble_transcript("17", "call/turn", "Second part.", false, &generation)
                .unwrap()
                .is_none()
        );
        assert_eq!(
            channel
                .assemble_transcript("17", "call/turn", "", true, &generation)
                .unwrap()
                .as_deref(),
            Some("First part. Second part.")
        );
        assert_eq!(
            channel
                .assemble_transcript("17", "call/next", "Next turn.", true, &generation)
                .unwrap()
                .as_deref(),
            Some("Next turn.")
        );
        assert!(channel.inner.transcripts.lock().is_empty());
    }

    #[tokio::test]
    async fn interrupted_call_clears_partial_transcript_scope_without_losing_future_capacity() {
        let (channel, _) = fixture();
        let abandoned = channel.call_transcription_generation("17", "call");
        channel
            .assemble_transcript("17", "call/abandoned", "stale partial", false, &abandoned)
            .unwrap();
        let other_contact = channel.call_transcription_generation("18", "call");
        channel
            .assemble_transcript(
                "18",
                "call/abandoned",
                "other contact partial",
                false,
                &other_contact,
            )
            .unwrap();
        for index in 0..30 {
            channel
                .assemble_transcript(
                    "18",
                    &format!("other/{index}"),
                    "partial",
                    false,
                    &CancellationToken::new(),
                )
                .unwrap();
        }
        assert_eq!(channel.inner.transcripts.lock().len(), 32);

        let (tx, mut rx) = mpsc::channel(2);
        channel
            .event(
                json!({
                    "type":"interrupted","contact":"17","call_id":"call",
                    "scope":"call/next","playback":{"interrupted":false}
                }),
                &tx,
            )
            .await
            .unwrap();
        assert_eq!(
            rx.recv().await.unwrap().control,
            Some(ChannelControl::Interrupt)
        );
        assert!(
            !channel
                .inner
                .transcripts
                .lock()
                .keys()
                .any(|(contact, scope)| contact == "17" && scope.starts_with("call/"))
        );
        assert!(
            channel
                .inner
                .transcripts
                .lock()
                .contains_key(&("18".into(), "call/abandoned".into()))
        );
        assert!(abandoned.is_cancelled());
        assert!(
            channel
                .assemble_transcript("17", "call/abandoned", "late chunk", false, &abandoned)
                .unwrap_err()
                .to_string()
                .contains("simplex_message_cancelled")
        );

        let fresh = channel.call_transcription_generation("17", "call");
        assert!(
            channel
                .assemble_transcript("17", "call/fresh", "future input", false, &fresh)
                .unwrap()
                .is_none()
        );
        assert!(!fresh.is_cancelled());
        assert!(
            channel
                .inner
                .transcripts
                .lock()
                .contains_key(&("17".into(), "call/fresh".into()))
        );
        assert_eq!(channel.inner.transcripts.lock().len(), 32);
    }

    #[tokio::test]
    async fn call_ended_cleanup_preserves_new_generation_and_other_contact() {
        let (channel, _) = fixture();
        let ending = channel.call_transcription_generation("17", "call");
        channel
            .assemble_transcript("17", "call/old", "abandoned", false, &ending)
            .unwrap();
        let other_contact = channel.call_transcription_generation("18", "call");
        channel
            .assemble_transcript("18", "call/old", "other contact", false, &other_contact)
            .unwrap();

        // Fill the control channel so call_ended pauses after its single
        // invalidation and before completion, opening the replacement race.
        let (tx, mut rx) = mpsc::channel(1);
        tx.send(ChannelMessage::default()).await.unwrap();
        let event_channel = channel.clone();
        let event_tx = tx.clone();
        let event = zeroclaw_spawn::spawn!(async move {
            event_channel
                .event(
                    json!({
                        "type":"call_ended","contact":"17","call_id":"call",
                        "playback":{"interrupted":true,"completed":[],
                            "partial":{"text":"partial","played_ms":1,"duration_ms":2}}
                    }),
                    &event_tx,
                )
                .await
        });
        tokio::time::timeout(Duration::from_secs(2), async {
            while !ending.is_cancelled() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();

        let fresh = channel.call_transcription_generation("17", "call");
        channel
            .assemble_transcript("17", "call/new", "replacement", false, &fresh)
            .unwrap();
        rx.recv().await.unwrap();
        event.await.unwrap().unwrap();

        let transcripts = channel.inner.transcripts.lock();
        assert!(
            transcripts.contains_key(&("17".into(), "call/new".into())),
            "call_ended must not purge a replacement generation"
        );
        assert!(
            transcripts.contains_key(&("18".into(), "call/old".into())),
            "another contact sharing call_id must be isolated"
        );
        drop(transcripts);
        assert!(!fresh.is_cancelled());
        assert!(!other_contact.is_cancelled());
    }

    #[tokio::test]
    async fn private_messages_use_stable_contact_ids_and_live_denies() {
        let (channel, live) = fixture();
        let (tx, mut rx) = mpsc::channel(4);
        channel
            .event(
                json!({"type":"message", "contact":"18", "text":"ignored"}),
                &tx,
            )
            .await
            .unwrap();
        assert!(rx.try_recv().is_err());
        channel
            .event(
                json!({"type":"message", "id":"1", "contact":"17", "text":"Hello"}),
                &tx,
            )
            .await
            .unwrap();
        let message = rx.recv().await.unwrap();
        assert_eq!(message.platform_sender_id.as_deref(), Some("17"));
        assert!(channel.is_direct_message(&message));
        let mut config = live.snapshot();
        config
            .peer_groups
            .get_mut("owner")
            .unwrap()
            .ignore
            .push(PeerUsername("17".into()));
        live.publish(live.next_revision().unwrap(), config).unwrap();
        assert!(!channel.allowed("17", false));
        channel
            .event(
                json!({"type":"message", "contact":"17", "text":"denied"}),
                &tx,
            )
            .await
            .unwrap();
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn wildcards_do_not_authorize_calls_and_disable_is_live() {
        let (channel, live) = fixture();
        assert!(channel.allowed("17", true));
        let mut config = live.snapshot();
        config.peer_groups.get_mut("owner").unwrap().external_peers =
            vec![PeerUsername("*".into())];
        live.publish(live.next_revision().unwrap(), config).unwrap();
        assert!(!channel.allowed("17", true));
        for id in ["0", "-1", "17 ", "@17", "*", "someone"] {
            assert!(!channel.allowed(id, false));
        }
        let mut config = live.snapshot();
        config.peer_groups.get_mut("owner").unwrap().external_peers =
            vec![PeerUsername("17".into())];
        config
            .channels
            .simplex
            .get_mut("personal")
            .unwrap()
            .calls_enabled = false;
        live.publish(live.next_revision().unwrap(), config).unwrap();
        assert!(channel.allowed("17", false));
        assert!(!channel.allowed("17", true));
    }

    #[tokio::test]
    async fn notes_transcribe_with_owning_agent_without_call_scope_or_call_permission() {
        use wiremock::{
            Mock, MockServer, ResponseTemplate,
            matchers::{method, path},
        };
        use zeroclaw_config::schema::LocalWhisperTranscriptionProviderConfig;
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/transcribe"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(json!({"text":"A spoken request"})),
            )
            .mount(&server)
            .await;
        let (channel, live) = fixture();
        let mut config = live.snapshot();
        config
            .channels
            .simplex
            .get_mut("personal")
            .unwrap()
            .calls_enabled = false;
        config.transcription.enabled = true;
        config.transcription.max_duration_secs = 600;
        config
            .agents
            .get_mut("assistant")
            .unwrap()
            .transcription_provider = "local_whisper.fixture".into();
        config.providers.transcription.local_whisper.insert(
            "fixture".into(),
            LocalWhisperTranscriptionProviderConfig {
                uri: format!("{}/transcribe", server.uri()),
                ..Default::default()
            },
        );
        live.publish(live.next_revision().unwrap(), config).unwrap();
        let (tx, mut rx) = mpsc::channel(4);
        let audio = base64::engine::general_purpose::STANDARD.encode(b"audio");
        channel.event(json!({"type":"voice_note","contact":"18","id":"42","audio":audio,"filename":"voice.m4a","duration":27}), &tx).await.unwrap();
        assert!(server.received_requests().await.unwrap().is_empty());
        channel.event(json!({"type":"voice_note","contact":"17","id":"42","audio":audio,"filename":"voice.m4a","duration":27}), &tx).await.unwrap();
        let message = rx.recv().await.unwrap();
        assert_eq!(message.id, "42");
        assert_eq!(message.content, "A spoken request");
        assert!(message.voice_origin);
        assert!(message.thread_ts.is_none());
        assert!(message.interruption_scope_id.is_none());
        assert_eq!(message.channel_alias.as_deref(), Some("personal"));
        assert_eq!(server.received_requests().await.unwrap().len(), 1);
        assert!(channel.event(json!({"type":"voice_note","contact":"17","id":"43","audio":audio,"filename":"voice.m4a","duration":601}), &tx).await.is_err());
        assert_eq!(server.received_requests().await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn batch_transcription_bounds_active_and_pending_workers() {
        use wiremock::{
            Mock, MockServer, ResponseTemplate,
            matchers::{method, path},
        };
        let started = Arc::new(Mutex::new(Vec::new()));
        let responder_started = started.clone();
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/transcribe"))
            .respond_with(move |request: &wiremock::Request| {
                let body = String::from_utf8_lossy(&request.body);
                let filename = ["one.m4a", "two.m4a", "three.m4a"]
                    .into_iter()
                    .find(|filename| body.contains(filename))
                    .unwrap_or("unknown")
                    .to_string();
                responder_started.lock().push(filename.clone());
                ResponseTemplate::new(200)
                    .set_delay(Duration::from_millis(400))
                    .set_body_json(json!({"text":format!("heard {filename}")}))
            })
            .mount(&server)
            .await;
        let (channel, live) = fixture();
        allow_contacts(&live, &["18", "19"]);
        configure_batch_transcription(&live, format!("{}/transcribe", server.uri()));
        let (tx, mut rx) = mpsc::channel(8);
        let mut ingress =
            OrderedMessageIngress::new(channel, tx, MAX_CONCURRENT_BATCH_TRANSCRIPTIONS);
        for (contact, id, filename) in [
            ("17", "1", "one.m4a"),
            ("18", "2", "two.m4a"),
            ("19", "3", "three.m4a"),
        ] {
            ingress
                .submit(batch_voice_event(contact, id, filename))
                .unwrap();
        }
        assert_eq!(ingress.workers.len(), 2);
        assert_eq!(ingress.active.len(), 2);
        assert_eq!(ingress.pending_events, 1);
        wait_for_started_requests(&started, 2).await;
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(
            started.lock().len(),
            2,
            "the third contact must wait for an active worker slot"
        );
        drain_ingress(&mut ingress).await;
        assert_eq!(started.lock().len(), 3);
        assert!(ingress.active.is_empty());
        assert!(ingress.pending.is_empty());
        assert!(ingress.channel.inner.call_transcriptions.lock().is_empty());
        let mut received = Vec::new();
        for _ in 0..3 {
            received.push(rx.recv().await.unwrap().content);
        }
        received.sort();
        assert_eq!(
            received,
            vec![
                "heard one.m4a".to_string(),
                "heard three.m4a".to_string(),
                "heard two.m4a".to_string(),
            ]
        );
    }

    #[tokio::test]
    async fn ordered_ingress_rejects_more_than_the_pending_limit() {
        let (channel, _) = fixture();
        let (tx, mut rx) = mpsc::channel(MAX_PENDING_ORDERED_MESSAGES + 4);
        let mut ingress = OrderedMessageIngress::new(channel, tx, 1);
        ingress
            .submit(json!({"type":"message","contact":"17","id":"0","text":"first"}))
            .unwrap();
        for id in 1..=MAX_PENDING_ORDERED_MESSAGES {
            ingress
                .submit(json!({
                    "type":"message","contact":"17","id":id.to_string(),
                    "text":format!("queued {id}")
                }))
                .unwrap();
        }
        assert_eq!(ingress.workers.len(), 1);
        assert_eq!(ingress.active.len(), 1);
        assert_eq!(ingress.pending_events, MAX_PENDING_ORDERED_MESSAGES);
        let error = ingress
            .submit(json!({"type":"message","contact":"17","id":"overflow","text":"reject"}))
            .unwrap_err();
        assert!(error.to_string().contains("simplex_ordered_message_limit"));
        drain_ingress(&mut ingress).await;
        for index in 0..=MAX_PENDING_ORDERED_MESSAGES {
            let expected = if index == 0 {
                "first".to_string()
            } else {
                format!("queued {index}")
            };
            assert_eq!(rx.recv().await.unwrap().content, expected);
        }
        assert!(rx.try_recv().is_err());
        assert!(ingress.active.is_empty());
        assert!(ingress.pending.is_empty());
    }

    #[tokio::test]
    async fn batch_ingress_keeps_one_ordered_lane_per_contact() {
        use wiremock::{
            Mock, MockServer, ResponseTemplate,
            matchers::{method, path},
        };
        let started = Arc::new(Mutex::new(0usize));
        let responder_started = started.clone();
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/transcribe"))
            .respond_with(move |_: &wiremock::Request| {
                *responder_started.lock() += 1;
                ResponseTemplate::new(200)
                    .set_delay(Duration::from_millis(300))
                    .set_body_json(json!({"text":"transcribed first"}))
            })
            .mount(&server)
            .await;
        let (channel, live) = fixture();
        configure_batch_transcription(&live, format!("{}/transcribe", server.uri()));
        let (tx, mut rx) = mpsc::channel(4);
        let mut ingress =
            OrderedMessageIngress::new(channel, tx, MAX_CONCURRENT_BATCH_TRANSCRIPTIONS);
        ingress
            .submit(batch_voice_event("17", "1", "first.m4a"))
            .unwrap();
        ingress
            .submit(json!({"type":"message","contact":"17","id":"2","text":"text after note"}))
            .unwrap();
        assert_eq!(ingress.workers.len(), 1);
        assert_eq!(ingress.pending_events, 1);
        tokio::time::timeout(Duration::from_secs(2), async {
            while *started.lock() == 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert_eq!(*started.lock(), 1);
        assert!(rx.try_recv().is_err());
        drain_ingress(&mut ingress).await;
        assert_eq!(*started.lock(), 1);
        assert_eq!(rx.recv().await.unwrap().content, "transcribed first");
        assert_eq!(rx.recv().await.unwrap().content, "text after note");
        assert!(ingress.channel.inner.call_transcriptions.lock().is_empty());
    }

    #[tokio::test]
    async fn revoked_queued_voice_note_never_reaches_transcription_provider() {
        use wiremock::{
            Mock, MockServer, ResponseTemplate,
            matchers::{method, path},
        };
        let started = Arc::new(Mutex::new(Vec::new()));
        let responder_started = started.clone();
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/transcribe"))
            .respond_with(move |request: &wiremock::Request| {
                let body = String::from_utf8_lossy(&request.body);
                let filename = ["held.m4a", "revoked.m4a"]
                    .into_iter()
                    .find(|filename| body.contains(filename))
                    .unwrap_or("unknown")
                    .to_string();
                responder_started.lock().push(filename.clone());
                ResponseTemplate::new(200)
                    .set_delay(Duration::from_millis(200))
                    .set_body_json(json!({"text":format!("heard {filename}")}))
            })
            .mount(&server)
            .await;
        let (channel, live) = fixture();
        allow_contacts(&live, &["18"]);
        configure_batch_transcription(&live, format!("{}/transcribe", server.uri()));
        let (tx, mut rx) = mpsc::channel(4);
        let mut ingress = OrderedMessageIngress::new(channel, tx, 1);
        ingress
            .submit(batch_voice_event("17", "held", "held.m4a"))
            .unwrap();
        ingress
            .submit(batch_voice_event("18", "revoked", "revoked.m4a"))
            .unwrap();
        ingress
            .submit(json!({
                "type":"message","contact":"17","id":"text",
                "text":"same-contact text after note"
            }))
            .unwrap();
        wait_for_started_requests(&started, 1).await;
        assert_eq!(started.lock().as_slice(), ["held.m4a"]);

        let mut config = live.snapshot();
        config
            .peer_groups
            .get_mut("owner")
            .unwrap()
            .external_peers
            .retain(|peer| zeroclaw_config::schema::peer_grant_identity(peer) != Some("18"));
        live.publish(live.next_revision().unwrap(), config).unwrap();

        drain_ingress(&mut ingress).await;
        assert_eq!(started.lock().as_slice(), ["held.m4a"]);
        assert_eq!(
            server.received_requests().await.unwrap().len(),
            1,
            "the revoked queued note must be rejected before transcription"
        );
        assert_eq!(rx.recv().await.unwrap().content, "heard held.m4a");
        assert_eq!(
            rx.recv().await.unwrap().content,
            "same-contact text after note"
        );
        assert!(rx.try_recv().is_err());
        assert!(ingress.active.is_empty());
        assert!(ingress.pending.is_empty());
    }

    #[tokio::test]
    async fn call_interruption_only_cancels_that_call_and_not_same_contact_ingress() {
        use wiremock::{
            Mock, MockServer, ResponseTemplate,
            matchers::{method, path},
        };
        let started = Arc::new(Mutex::new(Vec::new()));
        let responder_started = started.clone();
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/transcribe"))
            .respond_with(move |request: &wiremock::Request| {
                let body = String::from_utf8_lossy(&request.body);
                if body.contains("call.wav") {
                    responder_started.lock().push("call".into());
                    ResponseTemplate::new(200)
                        .set_delay(Duration::from_millis(600))
                        .set_body_json(json!({"text":"stale call transcript"}))
                } else {
                    responder_started.lock().push("note".into());
                    ResponseTemplate::new(200)
                        .set_delay(Duration::from_millis(20))
                        .set_body_json(json!({"text":"unrelated note transcript"}))
                }
            })
            .mount(&server)
            .await;
        let (channel, live) = fixture();
        configure_batch_transcription(&live, format!("{}/transcribe", server.uri()));
        let (tx, mut rx) = mpsc::channel(8);
        let mut ingress = OrderedMessageIngress::new(
            channel.clone(),
            tx.clone(),
            MAX_CONCURRENT_BATCH_TRANSCRIPTIONS,
        );
        ingress
            .submit(json!({
                "type":"utterance","contact":"17","call_id":"call","scope":"call/old",
                "finished":true,
                "audio":base64::engine::general_purpose::STANDARD.encode(b"RIFF0000WAVE"),
            }))
            .unwrap();
        ingress
            .submit(batch_voice_event("17", "note", "note.m4a"))
            .unwrap();
        ingress
            .submit(json!({"type":"message","contact":"17","id":"text","text":"fresh text"}))
            .unwrap();
        wait_for_started_requests(&started, 1).await;
        assert_eq!(started.lock().len(), 1);
        assert_eq!(started.lock().first().map(String::as_str), Some("call"));
        let control_channel = channel.clone();
        let control = zeroclaw_spawn::spawn!(async move {
            control_channel
                .event(
                    json!({"type":"interrupted","contact":"17","call_id":"call",
                            "scope":"call/next","playback":{"interrupted":false}}),
                    &tx,
                )
                .await
        });
        let interrupt = tokio::time::timeout(Duration::from_millis(150), rx.recv())
            .await
            .expect("call control must not wait for batch transcription")
            .unwrap();
        assert_eq!(interrupt.control, Some(ChannelControl::Interrupt));
        control.await.unwrap().unwrap();
        assert!(channel.inner.call_transcriptions.lock().is_empty());
        drain_ingress(&mut ingress).await;
        let note = rx.recv().await.unwrap();
        let text = rx.recv().await.unwrap();
        assert!(!note.content.contains("stale call transcript"));
        assert_eq!(note.content, "unrelated note transcript");
        assert_eq!(text.content, "fresh text");
        assert!(
            !channel
                .inner
                .call_transcriptions
                .lock()
                .contains_key(&("17".to_string(), "call".to_string()))
        );
        assert!(ingress.active.is_empty());
        assert!(ingress.pending.is_empty());
    }

    #[tokio::test]
    async fn receive_admission_retains_platform_item_id_and_checks_limits_before_download() {
        let (channel, live) = fixture();
        let mut config = live.snapshot();
        config.transcription.enabled = true;
        config.transcription.max_duration_secs = 600;
        live.publish(live.next_revision().unwrap(), config).unwrap();
        let (writer, mut requests) = mpsc::channel::<Value>(4);
        *channel.inner.writer.lock() = Some(writer);
        let responder = channel.clone();
        let task = zeroclaw_spawn::spawn!(async move {
            let value = requests.recv().await.unwrap();
            assert_eq!(value["type"], "receive_voice");
            assert_eq!(value["message_id"], "42");
            assert_ne!(value["id"], "42");
            assert_eq!(value["max_duration"], 600);
            responder
                .inner
                .pending
                .lock()
                .remove(value["id"].as_str().unwrap())
                .unwrap()
                .send(json!({"ok":true}))
                .unwrap();
        });
        let (tx, _rx) = mpsc::channel(4);
        channel.event(json!({"type":"voice_invitation","contact":"18","id":"42","file_id":7,"filename":"voice.m4a","bytes":2000,"duration":27}),&tx).await.unwrap();
        channel.event(json!({"type":"voice_invitation","contact":"17","id":"42","file_id":7,"filename":"voice.m4a","bytes":2000,"duration":27}),&tx).await.unwrap();
        task.await.unwrap();
    }

    #[tokio::test]
    #[ignore = "requires ffmpeg with AAC; run explicitly for voice deployment"]
    async fn note_synthesis_starts_early_and_force_finalization_keeps_prepared_audio_and_text() {
        use wiremock::{
            Mock, MockServer, ResponseTemplate,
            matchers::{method, path},
        };
        use zeroclaw_config::schema::{OpenAITtsProviderConfig, TtsProviderConfig};
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/speech"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_bytes(crate::tts::speech::tests::silence_wav(2400)),
            )
            .mount(&server)
            .await;
        let (channel, live) = fixture();
        let mut config = live.snapshot();
        config
            .channels
            .simplex
            .get_mut("personal")
            .unwrap()
            .calls_enabled = false;
        config.tts.enabled = true;
        config.agents.get_mut("assistant").unwrap().tts_provider = "openai.fixture".into();
        config.providers.tts.openai.insert(
            "fixture".into(),
            OpenAITtsProviderConfig {
                base: TtsProviderConfig {
                    api_key: Some("fixture".into()),
                    uri: Some(format!("{}/speech", server.uri())),
                    response_format: Some("wav".into()),
                    ..Default::default()
                },
            },
        );
        live.publish(live.next_revision().unwrap(), config).unwrap();
        let (writer, mut requests) = mpsc::channel::<Value>(4);
        *channel.inner.writer.lock() = Some(writer);
        let responder = channel.clone();
        let task = zeroclaw_spawn::spawn!(async move {
            for expected in ["live_start", "live_finish"] {
                let value = requests.recv().await.unwrap();
                assert_eq!(value["type"], expected);
                if expected == "live_finish" {
                    assert!(
                        value["text"]
                            .as_str()
                            .unwrap()
                            .contains("The remaining answer.")
                    );
                }
                responder
                    .inner
                    .pending
                    .lock()
                    .remove(value["id"].as_str().unwrap())
                    .unwrap()
                    .send(json!({"ok":true}))
                    .unwrap();
            }
            let value = requests.recv().await.unwrap();
            assert_eq!(value["type"], "send");
            assert_eq!(
                value["text"], "",
                "the voice upload must not repeat finalized text"
            );
            let audio = base64::engine::general_purpose::STANDARD
                .decode(value["voice"].as_str().unwrap())
                .unwrap();
            assert_eq!(&audio[4..8], b"ftyp");
            responder
                .inner
                .pending
                .lock()
                .remove(value["id"].as_str().unwrap())
                .unwrap()
                .send(json!({"ok":true}))
                .unwrap();
        });
        let draft = channel
            .send_draft(&SendMessage::new("draft", "17").force_voice())
            .await
            .unwrap()
            .unwrap();
        let opener =
            "The opening sentence is long enough to synthesize before the response finishes.";
        channel
            .prepare_voice_draft("17", &draft, &format!("{opener} Still writing"), true)
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(3), async {
            while server.received_requests().await.unwrap().is_empty() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        channel
            .finalize_draft_with_modality(
                "17",
                &draft,
                &format!("{opener} The remaining answer."),
                false,
                true,
            )
            .await
            .unwrap();
        task.await.unwrap();
        let requests = server.received_requests().await.unwrap();
        assert_eq!(
            requests.len(),
            2,
            "the opener must not be synthesized twice"
        );
        assert!(channel.inner.drafts.lock().is_empty());
    }

    #[tokio::test]
    async fn completed_tool_narration_is_delivered_once_before_the_final_reply() {
        for scope in [None, Some("call/u1".to_string())] {
            let (channel, _) = fixture();
            assert!(channel.supports_turn_flush_narration());
            let (writer, mut requests) = mpsc::channel::<Value>(4);
            *channel.inner.writer.lock() = Some(writer);
            let responder = channel.clone();
            let bridge = zeroclaw_spawn::spawn!(async move {
                for (kind, expected) in [
                    ("live_start", simplex_progress("processing")),
                    ("live_flush", "I will check that now.".into()),
                    ("live_flush", "I found the relevant files.".into()),
                    ("live_finish", "Here is the final answer.".into()),
                ] {
                    let value = requests.recv().await.unwrap();
                    assert_eq!(value["type"], kind);
                    assert_eq!(value["text"], expected);
                    assert!(value["voice"].is_null());
                    responder
                        .inner
                        .pending
                        .lock()
                        .remove(value["id"].as_str().unwrap())
                        .unwrap()
                        .send(json!({"ok":true}))
                        .unwrap();
                }
                assert!(requests.try_recv().is_err());
            });
            let id = channel
                .send_draft(&SendMessage::new("", "17").in_thread(scope))
                .await
                .unwrap()
                .unwrap();
            let opener = "I will check that now.";
            channel.flush_draft_turn("17", &id, opener).await.unwrap();
            channel.flush_draft_turn("17", &id, opener).await.unwrap();
            // A hook-cancelled turn is absent from the guarded snapshot. It
            // cannot be resurrected by a later flush; the accepted prefix stays.
            channel.discard_draft_turn("17", &id, opener).await.unwrap();
            channel
                .flush_draft_turn(
                    "17",
                    &id,
                    &format!("{opener}\n\nI found the relevant files."),
                )
                .await
                .unwrap();
            channel
                .finalize_draft("17", &id, "Here is the final answer.", true)
                .await
                .unwrap();
            bridge.await.unwrap();
            assert!(channel.inner.drafts.lock().is_empty());
        }
    }

    #[tokio::test]
    async fn narration_respects_scope_revocation_and_confirmed_delivery() {
        let (channel, live) = fixture();
        let (writer, mut requests) = mpsc::channel::<Value>(4);
        let id = channel
            .send_draft(&SendMessage::new("", "17"))
            .await
            .unwrap()
            .unwrap();
        *channel.inner.writer.lock() = Some(writer);
        assert!(
            channel
                .flush_draft_turn("18", &id, "private")
                .await
                .is_err()
        );
        assert!(requests.try_recv().is_err());
        let responder = channel.clone();
        let bridge = zeroclaw_spawn::spawn!(async move {
            for ok in [false, true] {
                let value = requests.recv().await.unwrap();
                assert_eq!(value["text"], "Checking now.");
                responder
                    .inner
                    .pending
                    .lock()
                    .remove(value["id"].as_str().unwrap())
                    .unwrap()
                    .send(json!({"ok":ok,"not_delivered":!ok}))
                    .unwrap();
            }
        });
        assert!(
            channel
                .flush_draft_turn("17", &id, "Checking now.")
                .await
                .is_err()
        );
        assert!(
            channel.inner.drafts.lock()[&id]
                .narration_delivered
                .is_empty()
        );
        channel
            .flush_draft_turn("17", &id, "Checking now.")
            .await
            .unwrap();
        bridge.await.unwrap();
        assert!(
            channel
                .flush_draft_turn("17", &id, "A rewrite.")
                .await
                .is_err()
        );
        let mut config = live.snapshot();
        config.peer_groups.clear();
        live.publish(live.next_revision().unwrap(), config).unwrap();
        assert!(
            channel
                .flush_draft_turn("17", &id, "Checking now. More.")
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn streaming_speech_orders_playback_receipt_before_final_user_turn() {
        use futures_util::{SinkExt, StreamExt};
        use tokio_tungstenite::tungstenite::Message;
        use zeroclaw_config::schema::LocalWhisperTranscriptionProviderConfig;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        // The production connection gate permits plaintext only for this exact loopback fixture.
        let uri = format!("ws://{}/stream", listener.local_addr().unwrap()); // nosemgrep: javascript.lang.security.detect-insecure-websocket.detect-insecure-websocket
        let server = zeroclaw_spawn::spawn!(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let mut socket = tokio_tungstenite::accept_async(tcp).await.unwrap();
            socket
                .send(Message::Text(
                    json!({"type":"ready","sampleRate":16000,"streaming":true})
                        .to_string()
                        .into(),
                ))
                .await
                .unwrap();
            while !matches!(socket.next().await, Some(Ok(Message::Binary(_)))) {}
            for event in [
                json!({"type":"speech_start","utteranceId":"u1"}),
                json!({"type":"final","utteranceId":"u1","text":"Please explain the last point."}),
            ] {
                socket
                    .send(Message::Text(event.to_string().into()))
                    .await
                    .unwrap();
            }
            let _ = socket.next().await;
        });
        let (channel, live) = fixture();
        let mut config = live.snapshot();
        config.transcription.enabled = true;
        config
            .agents
            .get_mut("assistant")
            .unwrap()
            .transcription_provider = "local_whisper.fixture".into();
        config.providers.transcription.local_whisper.insert(
            "fixture".into(),
            LocalWhisperTranscriptionProviderConfig {
                stream_uri: Some(uri),
                ..Default::default()
            },
        );
        live.publish(live.next_revision().unwrap(), config).unwrap();
        let (writer, mut requests) = mpsc::channel::<Value>(4);
        *channel.inner.writer.lock() = Some(writer);
        let responder = channel.clone();
        let bridge = zeroclaw_spawn::spawn!(async move {
            let request = requests.recv().await.unwrap();
            assert_eq!(request["type"], "speech_start");
            assert_eq!(request["utterance_id"], "u1");
            responder.inner.pending.lock().remove(request["id"].as_str().unwrap()).unwrap().send(json!({"ok":true,
                "observation":{"contact":"17","call_id":"call","scope":"call/u1", "playback":{"interrupted":true,"completed":[],"partial":{"text":"The second point is important.","played_ms":200,"duration_ms":3000}}}})).unwrap();
        });
        let (tx, mut rx) = mpsc::channel(4);
        assert!(channel.start_recognition("17", "call", &tx).await.unwrap());
        channel
            .event(
                json!({"type":"call_audio","contact":"17","call_id":"call","audio":"AAAAAA=="}),
                &tx,
            )
            .await
            .unwrap();
        let observation = tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(observation.control, Some(ChannelControl::Interrupt));
        assert!(observation.passive_context);
        assert!(
            observation
                .content
                .contains("The second point is important.")
        );
        let final_turn = rx.recv().await.unwrap();
        assert_eq!(final_turn.content, "Please explain the last point.");
        assert!(final_turn.voice_origin && !final_turn.passive_context);
        assert_eq!(final_turn.thread_ts.as_deref(), Some("call/u1"));
        assert_eq!(final_turn.interruption_scope_id.as_deref(), Some("call"));
        channel.inner.recognition.lock().clear();
        bridge.await.unwrap();
        tokio::time::timeout(Duration::from_secs(2), server)
            .await
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn finished_generation_can_still_record_a_passive_playback_interruption() {
        let (channel, _) = fixture();
        let (tx, mut rx) = mpsc::channel(4);
        assert!(channel.inner.drafts.lock().is_empty());
        channel.event(json!({"type":"interrupted","contact":"17","call_id":"call", "scope":"call/next",
            "playback":{"interrupted":true,"completed":["An opening sentence."],
            "partial":{"text":"The longer remaining paragraph.","played_ms":1250,"duration_ms":10000}}}), &tx).await.unwrap();
        let report = rx.recv().await.unwrap();
        assert_eq!(report.control, Some(ChannelControl::Interrupt));
        assert!(report.passive_context);
        assert!(report.content.contains("An opening sentence."));
        assert!(report.content.contains("1250"));
        assert!(report.content.contains("only partly played"));
        assert_eq!(report.interruption_scope_id.as_deref(), Some("call"));
        channel.event(json!({"type":"interrupted","contact":"17","call_id":"call","scope":"call/next", "playback":{"interrupted":false}}),&tx).await.unwrap();
        let control = rx.recv().await.unwrap();
        assert!(control.content.is_empty());
        assert_eq!(control.control, Some(ChannelControl::Interrupt));
    }

    #[tokio::test]
    async fn live_speech_is_sent_before_finalization_without_repeating_the_opener() {
        use wiremock::{
            Mock, MockServer, ResponseTemplate,
            matchers::{method, path},
        };
        use zeroclaw_config::schema::{OpenAITtsProviderConfig, TtsProviderConfig};
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/speech"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(b"audio".to_vec()))
            .mount(&server)
            .await;
        let (channel, live) = fixture();
        let mut config = live.snapshot();
        config.tts.enabled = true;
        config.agents.get_mut("assistant").unwrap().tts_provider = "openai.fixture".into();
        config.providers.tts.openai.insert(
            "fixture".into(),
            OpenAITtsProviderConfig {
                base: TtsProviderConfig {
                    api_key: Some("fixture".into()),
                    uri: Some(format!("{}/speech", server.uri())),
                    ..Default::default()
                },
            },
        );
        live.publish(live.next_revision().unwrap(), config).unwrap();
        let (writer, mut requests) = mpsc::channel::<Value>(4);
        *channel.inner.writer.lock() = Some(writer);
        let observer = channel.clone();
        let (audio_tx, mut audio_rx) = mpsc::channel(8);
        let responder = zeroclaw_spawn::spawn!(async move {
            while let Some(value) = requests.recv().await {
                audio_tx.send(value.clone()).await.unwrap();
                if let Some(waiter) = observer
                    .inner
                    .pending
                    .lock()
                    .remove(value["id"].as_str().unwrap())
                {
                    waiter.send(json!({"ok": true})).ok();
                }
            }
        });
        let opener =
            "The opening sentence is long enough to synthesize before the response finishes.";
        let mut draft = VoiceDraft::new(channel, "17".into(), "call/generation".into());
        draft.update(0, &format!("{opener} Still writing"), false);
        let first = tokio::time::timeout(Duration::from_secs(3), audio_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(first["type"], "audio");
        assert_eq!(first["scope"], "call/generation");
        draft
            .finish(&format!("{opener} The remaining answer."))
            .await
            .unwrap();
        assert_eq!(audio_rx.recv().await.unwrap()["type"], "audio");
        assert!(audio_rx.try_recv().is_err());
        assert_eq!(server.received_requests().await.unwrap().len(), 2);
        responder.abort();
    }
}
