//! Private, short-lived SimpleX voice-note artifacts.
//!
//! The official CLI owns transfer IDs, encryption, and the asynchronous file
//! upload/download state machines. This module owns only the local media
//! artifact and the mapping needed to turn terminal CLI events into one
//! transport result. Policy remains in the parent: `authorize` is rechecked at
//! the last await before either transfer command is admitted.
//!
use anyhow::{Context, Result, ensure};
use base64::Engine as _;
use parking_lot::Mutex;
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    fs,
    io::Read as _,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};
use tempfile::TempDir;
use tokio::io::AsyncWriteExt;

use super::{
    cli::Cli,
    format::simplex_text_messages,
    note_audio::{self, ProviderAudioFormat, VoiceNoteLimits},
};

pub(super) const MAX_AUDIO: usize = 5 * 1024 * 1024;
const MAX_ARTIFACTS: usize = 16;
const ARTIFACT_TTL: Duration = Duration::from_secs(5 * 60);
const RECOVERY_CHATS: usize = 20;
const RECOVERY_ITEMS: usize = 20;
const RECOVERY_WINDOW: chrono::Duration = chrono::Duration::hours(1);
const ALLOWED_EXTENSIONS: [&str; 9] = [
    ".m4a", ".mp4", ".wav", ".mp3", ".ogg", ".oga", ".opus", ".webm", ".flac",
];

/// Owns only admitted local transfer artifacts. It never stores conversation
/// history or a policy snapshot.
#[derive(Default)]
pub(super) struct Notes {
    receiving: HashMap<u64, Artifact>,
    sending: HashMap<PathBuf, Artifact>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Direction {
    Receive,
    Send,
}

struct Artifact {
    dir: TempDir,
    path: PathBuf,
    direction: Direction,
    contact: String,
    item_id: Option<String>,
    file_id: Option<u64>,
    filename: Option<String>,
    max_duration: Option<u64>,
    max_bytes: Option<u64>,
    started: Instant,
    deadline: Instant,
}

impl Artifact {
    fn failure_event(&self) -> Value {
        let mut event = json!({
            "type": if self.filename.is_some(){"file_transfer_failed"}else{"voice_transfer_failed"},
            "contact": self.contact,
            "outgoing": self.direction == Direction::Send,
        });
        if let Some(file_id) = self.file_id {
            event["file_id"] = json!(file_id);
        }
        event
    }
}

pub(super) enum NoteEvent {
    Failed(Value),
    Download(Download),
}

pub(super) struct Download(Box<Artifact>, Value, Instant);

impl Download {
    pub(super) fn contact(&self) -> &str {
        &self.0.contact
    }

    pub(super) async fn resolve(self) -> Value {
        Notes::complete_receive(&self.0, &self.1, self.2, elapsed_ms(self.0.started, self.2))
            .await
            .unwrap_or_else(|_| self.0.failure_event())
    }
}

pub(super) struct Expired(Artifact);

impl Expired {
    pub(super) fn failure(&self) -> Value {
        self.0.failure_event()
    }

    pub(super) async fn cancel(self, cli: &mut Cli) -> Result<()> {
        if let Some(id) = self.0.file_id {
            cli.command(&format!("/fcancel {id}")).await?;
        }
        Ok(())
    }
}

impl Notes {
    /// Admit one incoming voice-note download into a private artifact.
    ///
    /// The request is the bounded metadata emitted by synchronous invitation
    /// parsing: `contact`, `message_id`, `file_id`, `filename`, and
    /// `max_duration`.
    pub(super) async fn receive(
        state: &Mutex<Self>,
        cli: &mut Cli,
        request: &Value,
        authorize: impl Fn() -> bool + Send,
    ) -> Result<()> {
        let contact = required_digits(request, "contact")?;
        let item_id = required_digits(request, "message_id")?;
        let file_id = required_u64(request, "file_id")?;
        let generic = request["type"] == "receive_file";
        let max_duration = if generic {
            None
        } else {
            Some(required_u64(request, "max_duration")?)
        };
        let max_bytes = required_u64(request, "max_bytes")?.min(MAX_AUDIO as u64);
        let filename = request["filename"]
            .as_str()
            .context("simplex_voice_filename_missing")?;
        let extension = if generic {
            ensure!(valid_filename(filename), "simplex_invalid_filename");
            ".bin".into()
        } else {
            allowed_extension(filename)?
        };

        let mut artifact =
            Self::artifact(Direction::Receive, contact, Some(item_id), Some(file_id))?;
        artifact.max_duration = max_duration;
        artifact.filename = generic.then(|| filename.to_owned());
        artifact.max_bytes = Some(max_bytes);
        artifact.path = artifact.dir.path().join(format!("input{extension}"));
        let path = artifact.path.clone();
        let path_str = path.to_str().context("simplex_voice_path_not_utf8")?;
        {
            let mut notes = state.lock();
            if let Some(existing) = notes.receiving.get(&file_id) {
                ensure!(
                    existing.contact == artifact.contact && existing.item_id == artifact.item_id,
                    "simplex_invalid_voice_invitation"
                );
                return Ok(());
            }
            ensure!(
                notes.receiving.len() + notes.sending.len() < MAX_ARTIFACTS,
                "simplex_voice_transfer_limit"
            );
            ensure!(authorize(), "simplex_voice_not_authorized");
            notes.receiving.insert(file_id, artifact);
        }
        // Register before admission: a terminal event can beat the command reply.
        let result = cli
            .command(&format!("/freceive {file_id} encrypt=off {path_str}"))
            .await;
        // A command with uncertain acceptance remains registered until a terminal
        // event or expiry; only a definite rejection permits immediate cleanup.
        if let Err(error) = result
            && error.to_string() == "simplex_cli_command_rejected"
        {
            let mut notes = state.lock();
            if notes
                .receiving
                .get(&file_id)
                .is_some_and(|record| record.path == path)
            {
                notes.receiving.remove(&file_id);
            }
            return Err(error);
        }
        Ok(())
    }

    /// Send formatted text and one voice note in the same CLI batch.
    ///
    /// Audio preparation and the authorization/config-revision
    /// recheck all finish before the `_send` admission. A rejected command may
    /// still have been accepted by the CLI, so the artifact is retained until a
    /// terminal upload event or expiry.
    pub(super) async fn send(
        state: &Mutex<Self>,
        cli: &mut Cli,
        contact: &str,
        text: &str,
        audio: &[u8],
        duration: u64,
        authorize: impl Fn() -> bool + Send,
    ) -> Result<()> {
        let result =
            Self::prepare_and_send(state, cli, contact, text, audio, duration, authorize).await;
        match result {
            Ok(()) => Ok(()),
            Err((admitted, error)) => {
                if admitted {
                    Err(zeroclaw_api::channel::FinalizeUncertainDelivery {
                        reason: format!("simplex_voice_upload_unconfirmed: {error}"),
                    }
                    .into())
                } else {
                    Err(zeroclaw_api::channel::FinalizeUndelivered {
                        reason: error.to_string(),
                    }
                    .into())
                }
            }
        }
    }

    async fn prepare_and_send(
        state: &Mutex<Self>,
        cli: &mut Cli,
        contact: &str,
        text: &str,
        audio: &[u8],
        duration: u64,
        authorize: impl Fn() -> bool + Send,
    ) -> std::result::Result<(), (bool, anyhow::Error)> {
        if !valid_contact(contact) {
            return Err((
                false,
                anyhow::Error::msg("simplex_invalid_voice_invitation"),
            ));
        }
        if audio.is_empty() || audio.len() > MAX_AUDIO {
            return Err((false, anyhow::Error::msg("simplex_voice_size_limit")));
        }
        let mut artifact = Self::artifact(Direction::Send, contact.to_owned(), None, None)
            .map_err(|error| (false, error))?;
        artifact.path = artifact.dir.path().join("reply.m4a");
        write_private(&artifact.path, audio)
            .await
            .map_err(|error| (false, error))?;

        artifact.started = Instant::now();
        artifact.deadline = artifact.started + ARTIFACT_TTL;
        let mut messages: Vec<Value> = simplex_text_messages(text)
            .into_iter()
            .map(|text| json!({"msgContent":{"type":"text","text":text}}))
            .collect();
        messages.push(json!({
            "fileSource": {"filePath": artifact.path},
            "msgContent": {
                "type": "voice",
                "text": "",
                "duration": duration,
            },
        }));
        let payload = serde_json::to_string(&messages).map_err(|error| (false, error.into()))?;
        let command = format!("/_send @{contact} json {payload}");

        let path = artifact.path.clone();
        {
            let mut notes = state.lock();
            if notes.receiving.len() + notes.sending.len() >= MAX_ARTIFACTS {
                return Err((false, anyhow::Error::msg("simplex_voice_transfer_limit")));
            }
            if !authorize() {
                return Err((false, anyhow::Error::msg("simplex_voice_not_authorized")));
            }
            notes.sending.insert(path.clone(), artifact);
        }
        let response = match cli.command(&command).await {
            Ok(response) => response,
            Err(error) => return Err((true, error)),
        };

        let file_id = response["chatItems"]
            .as_array()
            .into_iter()
            .flatten()
            .find_map(|item| positive_json_u64(&item["chatItem"]["file"]["fileId"]));
        if response["type"] != "newChatItems" || file_id.is_none() {
            return Err((true, anyhow::Error::msg("simplex_voice_upload_ack_missing")));
        }
        if let Some(artifact) = state.lock().sending.get_mut(&path) {
            artifact.file_id = file_id;
        }
        Ok(())
    }

    pub(super) async fn send_file(
        state: &Mutex<Self>,
        cli: &mut Cli,
        contact: &str,
        file: &zeroclaw_api::media::MediaAttachment,
        authorize: impl Fn() -> bool + Send,
    ) -> Result<()> {
        ensure!(
            valid_contact(contact)
                && valid_filename(&file.file_name)
                && !file.data.is_empty()
                && file.data.len() <= MAX_AUDIO,
            "simplex_invalid_file"
        );
        let mut artifact = Self::artifact(Direction::Send, contact.to_owned(), None, None)?;
        artifact.filename = Some(file.file_name.clone());
        artifact.path = artifact.dir.path().join(&file.file_name);
        write_private(&artifact.path, &file.data).await?;
        let body = if matches!(
            zeroclaw_api::media::image_mime_from_magic(&file.data),
            Some("image/jpeg" | "image/png" | "image/webp")
        ) {
            let bytes = file.data.clone();
            let preview = tokio::task::spawn_blocking(move || image_preview(&bytes)).await??;
            json!({"type":"image","text":"","image":preview})
        } else {
            json!({"type":"file","text":""})
        };
        let path = artifact.path.clone();
        let payload = json!([{"fileSource":{"filePath":path},"msgContent":body}]);
        {
            let mut notes = state.lock();
            ensure!(
                notes.receiving.len() + notes.sending.len() < MAX_ARTIFACTS && authorize(),
                "simplex_file_not_admitted"
            );
            notes.sending.insert(path.clone(), artifact);
        }
        let response = cli
            .command(&format!("/_send @{contact} json {payload}"))
            .await?;
        ensure!(
            response["type"] == "newChatItems",
            "simplex_upload_ack_missing"
        );
        let id = positive_json_u64(&response["chatItems"][0]["chatItem"]["file"]["fileId"])
            .context("simplex_upload_id_missing")?;
        if let Some(artifact) = state.lock().sending.get_mut(&path) {
            artifact.file_id = Some(id);
        }
        Ok(())
    }

    /// Convert one CLI event into at most one parent-facing terminal event.
    ///
    /// Recognized terminal events always consume their matching artifact,
    /// whether the transfer succeeds or fails.
    pub(super) fn event(&mut self, mut response: Value) -> Option<NoteEvent> {
        match response["type"].as_str() {
            Some("chatItemUpdated") => {
                let item = &response["chatItem"];
                let file_id = positive_json_u64(&item["chatItem"]["file"]["fileId"])?;
                let artifact = self.receiving.get(&file_id)?;
                let reset = matches!(
                    item["chatItem"]["file"]["fileStatus"]["type"].as_str(),
                    Some("rcvInvitation" | "rcvAborted" | "rcvCancelled" | "rcvError")
                );
                if !reset || !received_item_matches(artifact, item) {
                    return None;
                }
                let failure = artifact.failure_event();
                self.receiving.remove(&file_id);
                Some(NoteEvent::Failed(failure))
            }
            Some("rcvFileComplete") => {
                let item = &response["chatItem"];
                let file_id = positive_json_u64(&item["chatItem"]["file"]["fileId"])?;
                let artifact = self.receiving.get(&file_id)?;
                if !received_item_matches(artifact, item) {
                    return None;
                }
                let artifact = self.receiving.remove(&file_id)?;
                Some(NoteEvent::Download(Download(
                    Box::new(artifact),
                    response["chatItem"].take(),
                    Instant::now(),
                )))
            }
            Some("rcvFileError" | "rcvFileSndCancelled") => {
                let file_id =
                    positive_json_u64(&response["rcvFileTransfer"]["fileId"]).or_else(|| {
                        positive_json_u64(&response["chatItem"]["chatItem"]["file"]["fileId"])
                    });
                let file_id = file_id?;
                let artifact = self.receiving.get(&file_id)?;
                if response.get("chatItem").is_some_and(|item| {
                    identity(item)
                        .is_some_and(|matched| !received_identity_matches(artifact, &matched))
                }) {
                    return None;
                }
                let failure = artifact.failure_event();
                self.receiving.remove(&file_id);
                Some(NoteEvent::Failed(failure))
            }
            Some(
                "sndFileComplete" | "sndFileCompleteXFTP" | "sndFileError" | "sndFileCancelled",
            ) => {
                let path = response
                    .get("chatItem")
                    .or_else(|| response.get("chatItem_"))
                    .and_then(|item| item["chatItem"]["file"]["fileSource"]["filePath"].as_str())
                    .or_else(|| response["fileTransferMeta"]["filePath"].as_str())
                    .map(PathBuf::from);
                let path = path?;
                let artifact = self.sending.get(&path)?;
                let event_file_id =
                    positive_json_u64(&response["chatItem"]["chatItem"]["file"]["fileId"])
                        .or_else(|| positive_json_u64(&response["fileTransferMeta"]["fileId"]));
                if artifact
                    .file_id
                    .is_some_and(|expected| event_file_id.is_some_and(|actual| actual != expected))
                {
                    return None;
                }
                let failed = matches!(
                    response["type"].as_str(),
                    Some("sndFileError" | "sndFileCancelled")
                );
                let failure = failed.then(|| artifact.failure_event());
                self.sending.remove(&path);
                failure.map(NoteEvent::Failed)
            }
            _ => None,
        }
    }

    /// Expire one admitted transfer. The parent should poll this from its
    /// ordinary timeout branch until it returns `None`.
    pub(super) fn expire(&mut self) -> Option<Expired> {
        self.expire_at(Instant::now())
    }

    fn expire_at(&mut self, now: Instant) -> Option<Expired> {
        let receiving = self
            .receiving
            .iter()
            .find(|(_, artifact)| artifact.deadline <= now)
            .map(|(file_id, _)| *file_id);
        if let Some(file_id) = receiving
            && let Some(artifact) = self.receiving.remove(&file_id)
        {
            return Some(Expired(artifact));
        }

        let sending = self
            .sending
            .iter()
            .find(|(_, artifact)| artifact.deadline <= now)
            .map(|(path, _)| path.clone());
        sending
            .and_then(|path| self.sending.remove(&path))
            .map(Expired)
    }

    /// Recover only the newest recent pending voice invitation per direct chat.
    ///
    /// This reads bounded metadata from the CLI. It never downloads a file;
    /// `receive` remains the authorization and admission boundary.
    pub(super) async fn recover(cli: &mut Cli) -> Result<Vec<Value>> {
        let active = cli.command("/u").await?;
        if active["type"] != "activeUser" {
            return Ok(Vec::new());
        }
        let Some(user_id) = active["user"]["userId"].as_u64().filter(|id| *id > 0) else {
            return Ok(Vec::new());
        };
        let chats = cli
            .command(&format!("/_get chats {user_id} count={RECOVERY_CHATS}"))
            .await?;
        if chats["type"] != "apiChats" {
            return Ok(Vec::new());
        }
        let now = chrono::Utc::now();
        let oldest = now - RECOVERY_WINDOW;
        let mut invitations = Vec::new();
        for chat in chats["chats"]
            .as_array()
            .into_iter()
            .flatten()
            .take(RECOVERY_CHATS)
        {
            if chat["chatInfo"]["type"] != "direct" {
                continue;
            }
            let Some(contact) = chat["chatInfo"]["contact"]["contactId"]
                .as_u64()
                .filter(|id| *id > 0)
            else {
                continue;
            };
            let history = cli
                .command(&format!("/_get chat @{contact} count={RECOVERY_ITEMS}"))
                .await?;
            if history["type"] != "apiChat" {
                continue;
            }
            let mut pending = history["chat"]["chatItems"]
                .as_array()
                .into_iter()
                .flatten()
                .take(RECOVERY_ITEMS)
                .filter_map(|item| {
                    if item["file"]["fileStatus"]["type"] != "rcvInvitation"
                        || item["content"]["msgContent"]["type"] != "voice"
                    {
                        return None;
                    }
                    let created =
                        chrono::DateTime::parse_from_rfc3339(item["meta"]["createdAt"].as_str()?)
                            .ok()?;
                    (created >= oldest && created <= now).then_some((created, item))
                })
                .collect::<Vec<_>>();
            pending.sort_by_key(|entry| std::cmp::Reverse(entry.0));
            if let Some((_, item)) = pending.first()
                && let Some(invitation) = invitation_event(&chat["chatInfo"], item)
            {
                invitations.push(invitation);
            }
        }
        Ok(invitations)
    }

    async fn complete_receive(
        artifact: &Artifact,
        item: &Value,
        download_completed: Instant,
        download_ms: u64,
    ) -> Result<Value> {
        let (contact, item_id) = identity(item).context("simplex_voice_transfer_mismatch")?;
        ensure!(
            contact == artifact.contact && artifact.item_id.as_deref() == Some(item_id.as_str()),
            "simplex_voice_transfer_mismatch"
        );
        let file = &item["chatItem"]["file"];
        ensure!(
            file["fileSource"]["cryptoArgs"].is_null(),
            "simplex_voice_transfer_mismatch"
        );
        let reported = file["fileSource"]["filePath"]
            .as_str()
            .context("simplex_voice_transfer_mismatch")?;
        let reported = fs::canonicalize(reported).context("simplex_voice_transfer_mismatch")?;
        let expected =
            fs::canonicalize(&artifact.path).context("simplex_voice_transfer_mismatch")?;
        ensure!(reported == expected, "simplex_voice_transfer_mismatch");
        let metadata = fs::symlink_metadata(&artifact.path)?;
        ensure!(
            metadata.file_type().is_file() && metadata.len() > 0,
            "simplex_voice_size_limit"
        );
        ensure!(
            artifact.max_bytes.is_some_and(|max| metadata.len() <= max),
            "simplex_voice_size_limit"
        );

        let audio = read_capability_bounded(artifact.dir.path(), &artifact.path).await?;
        ensure!(
            !audio.is_empty()
                && artifact
                    .max_bytes
                    .is_some_and(|max| audio.len() as u64 <= max),
            "simplex_voice_size_limit"
        );
        if let Some(filename) = &artifact.filename {
            return Ok(
                json!({"type":"attachment","id":item_id,"contact":contact,"filename":filename,
                "text":item["chatItem"]["content"]["msgContent"]["text"].as_str().unwrap_or_default(),
                "bytes":base64::engine::general_purpose::STANDARD.encode(audio)}),
            );
        }
        let extension = artifact
            .path
            .extension()
            .and_then(|value| value.to_str())
            .context("simplex_voice_filename_missing")?;
        let format = ProviderAudioFormat::from_output_format(extension)?;
        let limits = VoiceNoteLimits {
            max_input_bytes: artifact.max_bytes.context("simplex_voice_size_limit")? as usize,
            max_duration: Duration::from_secs(
                artifact
                    .max_duration
                    .context("simplex_voice_duration_limit")?,
            ),
            ..Default::default()
        };
        let (audio, seconds) = tokio::task::spawn_blocking(move || {
            let info = note_audio::inspect_audio(&audio, format, limits)?;
            Ok::<_, anyhow::Error>((audio, info.duration().as_secs_f64()))
        })
        .await??;
        Ok(json!({
            "type": "voice_note",
            "contact": artifact.contact,
            "id": item_id,
            "audio": base64::engine::general_purpose::STANDARD.encode(audio),
            "filename": format!("voice.{extension}"),
            "duration": seconds,
            "download_ms": download_ms,
            "prepare_ms": elapsed_ms(download_completed, Instant::now()),
        }))
    }

    fn artifact(
        direction: Direction,
        contact: String,
        item_id: Option<String>,
        file_id: Option<u64>,
    ) -> Result<Artifact> {
        let dir = tempfile::Builder::new()
            .prefix("zeroclaw-simplex-voice-")
            .tempdir()
            .context("simplex_voice_artifact_failed")?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700))
                .context("simplex_voice_artifact_failed")?;
        }
        let started = Instant::now();
        Ok(Artifact {
            path: dir.path().to_path_buf(),
            dir,
            direction,
            contact,
            item_id,
            file_id,
            filename: None,
            max_duration: None,
            max_bytes: None,
            started,
            deadline: started + ARTIFACT_TTL,
        })
    }
}

pub(super) fn valid_filename(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 180
        && !name.starts_with('.')
        && !name.contains(['/', '\\', ':', '[', ']', '<', '>'])
        && !name.chars().any(char::is_control)
}

fn valid_contact(contact: &str) -> bool {
    !contact.is_empty()
        && contact.bytes().all(|byte| byte.is_ascii_digit())
        && contact.parse::<u64>().is_ok_and(|contact| contact > 0)
}

fn required_digits(value: &Value, field: &str) -> Result<String> {
    let text = value[field]
        .as_str()
        .with_context(|| format!("simplex_voice_{field}_missing"))?;
    ensure!(valid_contact(text), "simplex_invalid_voice_invitation");
    Ok(text.to_owned())
}

fn positive_json_u64(value: &Value) -> Option<u64> {
    value.as_u64().filter(|value| *value > 0)
}

fn required_u64(value: &Value, field: &str) -> Result<u64> {
    positive_json_u64(&value[field]).with_context(|| format!("simplex_voice_{field}_missing"))
}

fn allowed_extension(filename: &str) -> Result<String> {
    let extension = Path::new(filename)
        .extension()
        .and_then(|extension| extension.to_str())
        .and_then(|extension| {
            let extension = format!(".{}", extension.to_ascii_lowercase());
            ALLOWED_EXTENSIONS
                .contains(&extension.as_str())
                .then_some(extension)
        })
        .context("simplex_invalid_voice_invitation")?;
    Ok(extension)
}

fn identity(item: &Value) -> Option<(String, String)> {
    let contact = item["chatInfo"]["contact"]["contactId"].as_u64()?;
    let id = item["chatItem"]["meta"]["itemId"].as_u64()?;
    (contact > 0 && id > 0).then(|| (contact.to_string(), id.to_string()))
}

fn received_item_matches(artifact: &Artifact, item: &Value) -> bool {
    identity(item).is_some_and(|matched| received_identity_matches(artifact, &matched))
}

fn received_identity_matches(artifact: &Artifact, (contact, id): &(String, String)) -> bool {
    artifact.contact == *contact && artifact.item_id.as_deref() == Some(id.as_str())
}

pub(super) fn invitation_event(chat_info: &Value, item: &Value) -> Option<Value> {
    let content = &item["content"];
    if chat_info["type"] != "direct"
        || item["chatDir"]["type"] != "directRcv"
        || content["type"] != "rcvMsgContent"
        || !matches!(
            content["msgContent"]["type"].as_str(),
            Some("voice" | "file" | "image")
        )
    {
        return None;
    }
    let (contact, id) = identity(&json!({
        "chatInfo": chat_info,
        "chatItem": item,
    }))?;
    let file = &item["file"];
    Some(json!({
        "type":if content["msgContent"]["type"]=="voice"{"voice_invitation"}else{"file_invitation"},
        "contact": contact,
        "id": id,
        "file_id": positive_json_u64(&file["fileId"])?,
        "bytes": file["fileSize"],
        "duration": content["msgContent"]["duration"],
        "filename": file["fileName"],
    }))
}

fn elapsed_ms(start: Instant, end: Instant) -> u64 {
    u64::try_from(end.saturating_duration_since(start).as_millis()).unwrap_or(u64::MAX)
}

async fn write_private(path: &Path, bytes: &[u8]) -> Result<()> {
    let mut options = tokio::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        options.mode(0o600);
    }
    let mut file = options.open(path).await?;
    file.write_all(bytes).await?;
    file.flush().await?;
    Ok(())
}

async fn read_capability_bounded(dir: &Path, path: &Path) -> Result<Vec<u8>> {
    let dir = dir.to_path_buf();
    let path = path.to_path_buf();
    tokio::task::spawn_blocking(move || -> Result<Vec<u8>> {
        let directory = cap_std::fs::Dir::open_ambient_dir(&dir, cap_std::ambient_authority())
            .context("simplex_voice_transfer_mismatch")?;
        let name = path
            .file_name()
            .context("simplex_voice_transfer_mismatch")?;
        let file = directory
            .open(name)
            .context("simplex_voice_transfer_mismatch")?;
        let metadata = file.metadata()?;
        ensure!(
            metadata.is_file() && metadata.len() > 0 && metadata.len() <= MAX_AUDIO as u64,
            "simplex_voice_size_limit"
        );
        let mut audio = Vec::with_capacity(metadata.len() as usize);
        file.take((MAX_AUDIO + 1) as u64)
            .read_to_end(&mut audio)
            .context("simplex_voice_read_failed")?;
        ensure!(
            !audio.is_empty() && audio.len() <= MAX_AUDIO,
            "simplex_voice_size_limit"
        );
        Ok(audio)
    })
    .await
    .context("simplex_voice_read_failed")?
}

fn image_preview(bytes: &[u8]) -> Result<String> {
    use image::ImageDecoder as _;
    let mut reader = image::ImageReader::new(std::io::Cursor::new(bytes)).with_guessed_format()?;
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(16384);
    limits.max_image_height = Some(16384);
    limits.max_alloc = Some(64 * 1024 * 1024);
    reader.limits(limits);
    let mut decoder = reader.into_decoder()?;
    ensure!(
        decoder.total_bytes() <= 64 * 1024 * 1024,
        "simplex_image_decode_limit"
    );
    let orientation = decoder.orientation()?;
    let mut image = image::DynamicImage::from_decoder(decoder)?;
    image.apply_orientation(orientation);
    let preview = image.thumbnail(96, 96).to_rgb8();
    let mut jpeg = Vec::new();
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg, 60).encode_image(&preview)?;
    ensure!(jpeg.len() <= 14000, "simplex_image_preview_limit");
    Ok(format!(
        "data:image/jpeg;base64,{}",
        base64::engine::general_purpose::STANDARD.encode(jpeg)
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn voice_item() -> Value {
        json!({
            "chatInfo": {
                "type": "direct",
                "contact": {"contactId": 17}
            },
            "chatItem": {
                "meta": {"itemId": 42},
                "chatDir": {"type": "directRcv"},
                "content": {
                    "type": "rcvMsgContent",
                    "msgContent": {"type": "voice", "text": "", "duration": 27}
                },
                "file": {
                    "fileId": 7,
                    "fileName": "voice.m4a",
                    "fileSize": 2000
                }
            }
        })
    }

    #[tokio::test]
    async fn file_transfer_checks_identity_before_resolving_and_deletes_staging() {
        let mut item = voice_item();
        item["chatItem"]["content"]["msgContent"] = json!({"type":"file","text":"report"});
        item["chatItem"]["file"]["fileName"] = json!("notes.txt");
        let invitation = invitation_event(&item["chatInfo"], &item["chatItem"]).unwrap();
        assert_eq!(invitation["type"], "file_invitation");
        let mut state = Notes::default();
        let mut artifact =
            Notes::artifact(Direction::Receive, "17".into(), Some("42".into()), Some(7)).unwrap();
        artifact.max_bytes = Some(5);
        artifact.filename = Some("notes.txt".into());
        artifact.path = artifact.dir.path().join("input.bin");
        let path = artifact.path.clone();
        write_private(&path, b"hello").await.unwrap();
        state.receiving.insert(7, artifact);
        item["chatItem"]["file"]["fileSource"] = json!({"filePath":path});
        item["chatInfo"]["contact"]["contactId"] = json!(18);
        assert!(
            state
                .event(json!({"type":"rcvFileComplete","chatItem":item}))
                .is_none()
        );
        item["chatInfo"]["contact"]["contactId"] = json!(17);
        let Some(NoteEvent::Download(d)) =
            state.event(json!({"type":"rcvFileComplete","chatItem":item}))
        else {
            panic!("missing transfer")
        };
        let event = d.resolve().await;
        assert_eq!(event["type"], "attachment");
        assert_eq!(event["bytes"], "aGVsbG8=");
        assert!(!path.exists());
    }
    #[test]
    fn file_names_cannot_escape_or_inject_media_markers() {
        for name in ["../file", "x/y", "x\\y", "[IMAGE:file]", "a\nb", ".env", ""] {
            assert!(!valid_filename(name));
        }
        assert!(valid_filename("Example 1.png"));
    }

    #[test]
    fn invitation_metadata_is_synchronous_and_input_is_checked_later() {
        let item = voice_item();
        assert_eq!(
            invitation_event(&item["chatInfo"], &item["chatItem"]).unwrap(),
            json!({
                "type":"voice_invitation",
                "contact":"17",
                "id":"42",
                "file_id":7,
                "bytes":2000,
                "duration":27,
                "filename":"voice.m4a"
            })
        );
        assert!(allowed_extension("VOICE.M4A").is_ok());
        assert!(allowed_extension("voice.exe").is_err());
        assert!(!valid_contact("0"));
        assert!(!valid_contact("../17"));
    }

    #[tokio::test]
    async fn recovery_returns_only_recent_pending_voice_metadata() {
        use futures_util::{SinkExt, StreamExt};
        use tokio_tungstenite::tungstenite::Message;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let settings = zeroclaw_config::simplex::SimplexConfig {
            enabled: true,
            // This mock listens only on loopback and does not serve TLS.
            websocket_url: format!("ws://{}", listener.local_addr().unwrap()), // nosemgrep: javascript.lang.security.detect-insecure-websocket.detect-insecure-websocket
            ..Default::default()
        };
        let server = zeroclaw_spawn::spawn!(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
            let now = chrono::Utc::now();
            let item = |id, age, status| {
                let mut item = voice_item()["chatItem"].clone();
                item["meta"] = json!({"itemId":id,"createdAt":(now - chrono::Duration::minutes(age)).to_rfc3339()});
                item["file"]["fileStatus"] = json!({"type":status});
                item
            };
            for (command, response) in [
                ("/u", json!({"type":"activeUser","user":{"userId":1}})),
                (
                    "/_get chats 1 count=20",
                    json!({"type":"apiChats","chats":[voice_item(),{"chatInfo":{"type":"group"}}]}),
                ),
                (
                    "/_get chat @17 count=20",
                    json!({"type":"apiChat","chat":{"chatItems":[
                        item(40, 90, "rcvInvitation"), item(41, 20, "rcvInvitation"),
                        item(42, 10, "rcvInvitation"), item(43, 1, "rcvComplete")
                    ]}}),
                ),
            ] {
                let frame: Value =
                    serde_json::from_str(socket.next().await.unwrap().unwrap().to_text().unwrap())
                        .unwrap();
                assert_eq!(frame["cmd"], command);
                socket
                    .send(Message::Text(
                        json!({"corrId":frame["corrId"],"resp":response})
                            .to_string()
                            .into(),
                    ))
                    .await
                    .unwrap();
            }
            // Recovery must not initiate any transfer on this socket.
            assert!(!matches!(socket.next().await, Some(Ok(Message::Text(_)))));
        });
        tokio::time::timeout(Duration::from_secs(5), async {
            let mut cli = Cli::connect(&settings, "test").await.unwrap();
            let invitations = Notes::recover(&mut cli).await.unwrap();
            assert_eq!(
                invitations,
                vec![
                    invitation_event(&voice_item()["chatInfo"], &voice_item()["chatItem"]).unwrap()
                ]
            );
            drop(cli);
            server.await.unwrap();
        })
        .await
        .unwrap();
    }

    #[test]
    fn expiry_removes_one_artifact_and_emits_one_terminal_failure() {
        let mut notes = Notes::default();
        let mut artifact =
            Notes::artifact(Direction::Receive, "17".into(), Some("42".into()), Some(7)).unwrap();
        let path = artifact.dir.path().to_path_buf();
        artifact.deadline = Instant::now();
        notes.receiving.insert(7, artifact);

        let expired = notes.expire().unwrap();
        let event = expired.failure();
        drop(expired);
        assert_eq!(event["type"], "voice_transfer_failed");
        assert_eq!(event["contact"], "17");
        assert_eq!(event["outgoing"], false);
        assert_eq!(event["file_id"], 7);
        assert!(!path.exists());
        assert!(notes.expire().is_none());
    }

    #[tokio::test]
    async fn download_completion_can_arrive_before_cli_receipt() {
        use futures_util::{SinkExt, StreamExt};
        use tokio_tungstenite::tungstenite::Message;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let settings = zeroclaw_config::simplex::SimplexConfig {
            enabled: true,
            websocket_url: format!("ws://{}", listener.local_addr().unwrap()), // nosemgrep: javascript.lang.security.detect-insecure-websocket.detect-insecure-websocket
            ..Default::default()
        };
        let state = Mutex::new(Notes::default());
        let (received, command_received) = tokio::sync::oneshot::channel();
        let (allow_reply, reply_allowed) = tokio::sync::oneshot::channel();
        let server = async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            let frame = ws.next().await.unwrap().unwrap();
            let frame: Value = serde_json::from_str(frame.to_text().unwrap()).unwrap();
            let path = frame["cmd"]
                .as_str()
                .unwrap()
                .strip_prefix("/freceive 7 encrypt=off ")
                .unwrap();
            received.send(path.to_owned()).unwrap();
            reply_allowed.await.unwrap();
            ws.send(Message::Text(
                json!({
                    "corrId":frame["corrId"], "resp":{"type":"rcvFileAccepted"}
                })
                .to_string()
                .into(),
            ))
            .await
            .unwrap();
        };
        let client = async {
            let mut cli = Cli::connect(&settings, "test").await.unwrap();
            Notes::receive(
                &state,
                &mut cli,
                &json!({
                    "contact":"17", "message_id":"42", "file_id":7,
                    "filename":"voice.m4a", "max_duration":60, "max_bytes":2000,
                }),
                || true,
            )
            .await
            .unwrap();
        };
        let event = async {
            let path = command_received.await.unwrap();
            let mut item = voice_item();
            item["chatItem"]["file"]["fileSource"] = json!({"filePath":path});
            let Some(NoteEvent::Download(download)) = state
                .lock()
                .event(json!({"type":"rcvFileComplete","chatItem":item}))
            else {
                panic!("completion should match the pending admission");
            };
            assert_eq!(download.contact(), "17");
            allow_reply.send(()).unwrap();
            assert_eq!(download.resolve().await["type"], "voice_transfer_failed");
            assert!(!std::path::Path::new(&path).parent().unwrap().exists());
        };
        tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(server, client, event);
        })
        .await
        .unwrap();
        assert!(state.lock().receiving.is_empty());
    }

    #[tokio::test]
    #[ignore = "requires SIMPLEX_CLI_PATH and access to SimpleX relays"]
    async fn official_cli_round_trips_native_voice_note() {
        round_trip(false).await;
    }

    #[tokio::test]
    #[ignore = "requires SIMPLEX_CLI_PATH and access to SimpleX and Flux relays"]
    async fn official_cli_receives_voice_from_flux() {
        round_trip(true).await;
    }

    async fn round_trip(flux: bool) {
        async fn start(
            root: &Path,
            binary: &Path,
            name: &str,
        ) -> (tokio::process::Child, Cli, Cli) {
            let port = tokio::net::TcpListener::bind("127.0.0.1:0")
                .await
                .unwrap()
                .local_addr()
                .unwrap()
                .port();
            let child = tokio::process::Command::new(binary)
                .args(["-d"])
                .arg(root.join(name))
                .args([
                    "-p",
                    &port.to_string(),
                    "--create-bot-display-name",
                    name,
                    "--mute",
                ])
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .kill_on_drop(true)
                .spawn()
                .unwrap();
            let settings = zeroclaw_config::simplex::SimplexConfig {
                enabled: true,
                websocket_url: format!("ws://127.0.0.1:{port}"),
                ..Default::default()
            };
            let events = loop {
                if let Ok(cli) = Cli::connect(&settings, name).await {
                    break cli;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            };
            let commands = events
                .route(settings.websocket_url.clone())
                .client(&settings.websocket_url)
                .unwrap()
                .unwrap();
            (child, events, commands)
        }

        async fn event(cli: &mut Cli, kind: &str) -> Value {
            loop {
                let event = cli.next_event().await.unwrap();
                if event["type"] == kind {
                    return event;
                }
            }
        }

        let binary = std::env::var_os("SIMPLEX_CLI_PATH").expect("set SIMPLEX_CLI_PATH");
        let root = tempfile::tempdir().unwrap();
        tokio::time::timeout(Duration::from_secs(120), async {
            let (_a, mut a_events, mut a) =
                start(root.path(), Path::new(&binary), "RustVoiceA").await;
            let (_b, mut b_events, mut b) =
                start(root.path(), Path::new(&binary), "RustVoiceB").await;
            if flux {
                use crate::simplex::flux;
                flux::configure(&mut b, 1).await.unwrap();
                flux::configure(&mut b, 1).await.unwrap();
                a.command(&format!("/xftp {}", flux::PRESETS[4]))
                    .await
                    .unwrap();
            }
            let invitation = a.command("/_connect 1").await.unwrap();
            let link = invitation["connLinkInvitation"]["connFullLink"]
                .as_str()
                .unwrap();
            b.command(&format!("/_connect 1 {link}")).await.unwrap();
            let (a_contact, b_contact) = tokio::join!(
                event(&mut a_events, "contactConnected"),
                event(&mut b_events, "contactConnected")
            );
            let recipient = a_contact["contact"]["contactId"]
                .as_u64()
                .unwrap()
                .to_string();
            let sender = b_contact["contact"]["contactId"]
                .as_u64()
                .unwrap()
                .to_string();
            let wav = crate::tts::speech::tests::silence_wav(6400);
            let fixture =
                note_audio::encode_voice_note(&[wav], ProviderAudioFormat::Wav, Default::default())
                    .unwrap();
            let outgoing = Mutex::new(Notes::default());
            let incoming = Mutex::new(Notes::default());
            Notes::send(
                &outgoing,
                &mut a,
                &recipient,
                "**Rust** voice",
                &fixture.m4a,
                fixture.message_duration_secs(),
                || true,
            )
            .await
            .unwrap();
            let mut saw_text = false;
            let mut note = loop {
                let frame = event(&mut b_events, "newChatItems").await;
                let mut note = None;
                for item in frame["chatItems"].as_array().unwrap() {
                    saw_text |= item["chatItem"]["content"]["msgContent"]["text"] == "*Rust* voice";
                    note = note.or_else(|| invitation_event(&item["chatInfo"], &item["chatItem"]));
                }
                if let Some(note) = note {
                    break note;
                }
            };
            assert!(saw_text);
            assert_eq!(note["contact"], sender);
            note["message_id"] = note["id"].clone();
            note["max_duration"] = json!(5);
            note["max_bytes"] = json!(MAX_AUDIO);
            Notes::receive(&incoming, &mut b, &note, || true)
                .await
                .unwrap();

            let completed = event(&mut b_events, "rcvFileComplete").await;
            let Some(NoteEvent::Download(download)) = incoming.lock().event(completed) else {
                panic!("official CLI completion should match the receiving transfer");
            };
            let note = download.resolve().await;
            assert_eq!(note["type"], "voice_note");
            assert_eq!(note["contact"], sender);
            let audio = base64::engine::general_purpose::STANDARD
                .decode(note["audio"].as_str().unwrap())
                .unwrap();
            assert!(audio.windows(4).any(|bytes| bytes == b"moov"));
            assert!(!audio.windows(4).any(|bytes| bytes == b"moof"));
            while !outgoing.lock().sending.is_empty() {
                let frame = a_events.next_event().await.unwrap();
                outgoing.lock().event(frame);
            }
        })
        .await
        .expect("SimpleX CLI voice round trip timed out");
    }

    #[tokio::test]
    async fn only_a_matching_terminal_update_consumes_an_incoming_artifact() {
        let mut notes = Notes::default();
        let artifact =
            Notes::artifact(Direction::Receive, "17".into(), Some("42".into()), Some(7)).unwrap();
        notes.receiving.insert(7, artifact);
        let mut item = voice_item();
        let update = json!({"type":"chatItemUpdated","chatItem":item});
        assert!(notes.event(update).is_none());
        assert!(notes.receiving.contains_key(&7));

        item["chatItem"]["file"]["fileStatus"] = json!({"type":"rcvAborted"});
        item["chatInfo"]["contact"]["contactId"] = json!(18);
        let mismatch = json!({"type":"chatItemUpdated","chatItem":item});
        assert!(notes.event(mismatch).is_none());
        assert!(notes.receiving.contains_key(&7));

        item["chatInfo"]["contact"]["contactId"] = json!(17);
        let terminal = json!({"type":"chatItemUpdated","chatItem":item});
        let Some(NoteEvent::Failed(event)) = notes.event(terminal) else {
            panic!("expected transfer failure");
        };
        assert_eq!(event["type"], "voice_transfer_failed");
        assert!(!notes.receiving.contains_key(&7));
    }
}
