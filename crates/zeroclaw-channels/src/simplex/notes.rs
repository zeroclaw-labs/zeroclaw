//! Private, short-lived SimpleX voice-note artifacts.
//!
//! The official CLI owns transfer IDs, encryption, and the asynchronous file
//! upload/download state machines. This module owns only the local media
//! artifact and the mapping needed to turn terminal CLI events into one
//! transport result. Policy remains in the parent: `authorize` is rechecked at
//! the last await before either transfer command is admitted.
//!
//! Native codec handling is still outstanding. For now ffprobe bounds duration
//! and ffmpeg packet-copies the first audio stream into a finalized M4A for
//! outbound notes. That interim path depends on AAC input for the M4A remux; a
//! native decoder/container inspector should replace the external tools.

use anyhow::{Context, Result, ensure};
use base64::Engine as _;
use parking_lot::Mutex;
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    fs::{self, OpenOptions},
    io::Read as _,
    path::{Path, PathBuf},
    process::Stdio,
    time::{Duration, Instant},
};
use tempfile::TempDir;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    process::Command,
};

use super::{cli::Cli, format::simplex_text_messages};

pub(super) const MAX_AUDIO: usize = 5 * 1024 * 1024;
const MAX_ARTIFACTS: usize = 16;
const ARTIFACT_TTL: Duration = Duration::from_secs(5 * 60);
const PROBE_TIMEOUT: Duration = Duration::from_secs(15);
const REMUX_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_PROBE_OUTPUT: usize = 16 * 1024;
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
    max_duration: Option<u64>,
    max_bytes: Option<u64>,
    started: Instant,
    deadline: Instant,
}

impl Artifact {
    fn failure_event(&self) -> Value {
        let mut event = json!({
            "type": "voice_transfer_failed",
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

pub(super) struct Download(Artifact, Value, Instant);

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
        let max_duration = required_u64(request, "max_duration")?;
        let max_bytes = required_u64(request, "max_bytes")?.min(MAX_AUDIO as u64);
        let filename = request["filename"]
            .as_str()
            .context("simplex_voice_filename_missing")?;
        let extension = allowed_extension(filename)?;

        let mut artifact =
            Self::artifact(Direction::Receive, contact, Some(item_id), Some(file_id))?;
        artifact.max_duration = Some(max_duration);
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
        if let Err(error) = result {
            if error.to_string() == "simplex_cli_command_rejected" {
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
            // The command may already have been accepted. Wait for a terminal
            // event or expiry instead of admitting the same invitation again.
        }
        Ok(())
    }

    /// Send formatted text and one voice note in the same CLI batch.
    ///
    /// Audio preparation, ffprobe, and the authorization/config-revision
    /// recheck all finish before the `_send` admission. A rejected command may
    /// still have been accepted by the CLI, so the artifact is retained until a
    /// terminal upload event or expiry.
    pub(super) async fn send(
        state: &Mutex<Self>,
        cli: &mut Cli,
        contact: &str,
        text: &str,
        audio: &[u8],
        authorize: impl Fn() -> bool + Send,
    ) -> Result<()> {
        let result = Self::prepare_and_send(state, cli, contact, text, audio, authorize).await;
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
        authorize: impl Fn() -> bool + Send,
    ) -> std::result::Result<(), (bool, anyhow::Error)> {
        if !valid_contact(contact) {
            return Err((false, anyhow::anyhow!("simplex_invalid_voice_invitation")));
        }
        if audio.is_empty() || audio.len() > MAX_AUDIO {
            return Err((false, anyhow::anyhow!("simplex_voice_size_limit")));
        }
        let mut artifact = Self::artifact(Direction::Send, contact.to_owned(), None, None)
            .map_err(|error| (false, error))?;
        let input = artifact.dir.path().join("encoded.m4a");
        artifact.path = artifact.dir.path().join("reply.m4a");
        write_private(&input, audio)
            .await
            .map_err(|error| (false, error))?;
        finalize_voice_container(&input, &artifact.path)
            .await
            .map_err(|error| (false, error))?;
        tokio::fs::remove_file(&input)
            .await
            .map_err(|error| (false, error.into()))?;
        let seconds = duration(&artifact.path)
            .await
            .map_err(|error| (false, error))?;
        let output_size = tokio::fs::metadata(&artifact.path)
            .await
            .map_err(|error| (false, error.into()))?
            .len();
        if output_size == 0 || output_size > MAX_AUDIO as u64 {
            return Err((false, anyhow::anyhow!("simplex_voice_size_limit")));
        }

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
                "duration": seconds.ceil() as u64,
            },
        }));
        let payload = serde_json::to_string(&messages).map_err(|error| (false, error.into()))?;
        let command = format!("/_send @{contact} json {payload}");

        let path = artifact.path.clone();
        {
            let mut notes = state.lock();
            if notes.receiving.len() + notes.sending.len() >= MAX_ARTIFACTS {
                return Err((false, anyhow::anyhow!("simplex_voice_transfer_limit")));
            }
            if !authorize() {
                return Err((false, anyhow::anyhow!("simplex_voice_not_authorized")));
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
            return Err((true, anyhow::anyhow!("simplex_voice_upload_ack_missing")));
        }
        if let Some(artifact) = state.lock().sending.get_mut(&path) {
            artifact.file_id = file_id;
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
                let Some(file_id) = positive_json_u64(&item["chatItem"]["file"]["fileId"]) else {
                    return None;
                };
                let Some(artifact) = self.receiving.get(&file_id) else {
                    return None;
                };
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
                let Some(file_id) = positive_json_u64(&item["chatItem"]["file"]["fileId"]) else {
                    return None;
                };
                let Some(artifact) = self.receiving.get(&file_id) else {
                    return None;
                };
                if !received_item_matches(artifact, item) {
                    return None;
                }
                let Some(artifact) = self.receiving.remove(&file_id) else {
                    return None;
                };
                Some(NoteEvent::Download(Download(
                    artifact,
                    response["chatItem"].take(),
                    Instant::now(),
                )))
            }
            Some("rcvFileError" | "rcvFileSndCancelled") => {
                let file_id =
                    positive_json_u64(&response["rcvFileTransfer"]["fileId"]).or_else(|| {
                        positive_json_u64(&response["chatItem"]["chatItem"]["file"]["fileId"])
                    });
                let Some(file_id) = file_id else {
                    return None;
                };
                let Some(artifact) = self.receiving.get(&file_id) else {
                    return None;
                };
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
                let Some(path) = path else {
                    return None;
                };
                let Some(artifact) = self.sending.get(&path) else {
                    return None;
                };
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
                    if item["file"]["fileStatus"]["type"] != "rcvInvitation" {
                        return None;
                    }
                    let created =
                        chrono::DateTime::parse_from_rfc3339(item["meta"]["createdAt"].as_str()?)
                            .ok()?;
                    (created >= oldest && created <= now).then_some((created, item))
                })
                .collect::<Vec<_>>();
            pending.sort_by(|left, right| right.0.cmp(&left.0));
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
        let seconds = duration(&artifact.path).await?;
        ensure!(
            artifact
                .max_duration
                .is_some_and(|maximum| seconds <= maximum as f64),
            "simplex_voice_duration_limit"
        );
        let extension = artifact
            .path
            .extension()
            .and_then(|extension| extension.to_str())
            .context("simplex_voice_filename_missing")?;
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
            max_duration: None,
            max_bytes: None,
            started,
            deadline: started + ARTIFACT_TTL,
        })
    }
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
        || content["msgContent"]["type"] != "voice"
    {
        return None;
    }
    let (contact, id) = identity(&json!({
        "chatInfo": chat_info,
        "chatItem": item,
    }))?;
    let file = &item["file"];
    Some(json!({
        "type": "voice_invitation",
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

fn create_private_file(path: &Path) -> Result<()> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    options.open(path)?.sync_all()?;
    Ok(())
}

fn media_command(program: &str) -> Command {
    let mut command = Command::new(program);
    command
        .env_clear()
        .envs(std::env::vars_os().filter(|(key, _)| {
            key.to_str().is_some_and(|key| {
                matches!(
                    key,
                    "PATH" | "TMPDIR" | "TMP" | "TEMP" | "LANG" | "LANGUAGE"
                ) || key.starts_with("LC_")
            })
        }))
        .stdin(Stdio::null())
        .kill_on_drop(true);
    command
}

async fn probe_duration(path: &Path) -> Result<f64> {
    let mut command = media_command("ffprobe");
    command
        .args([
            "-v",
            "error",
            "-threads",
            "1",
            "-protocol_whitelist",
            "file,pipe",
            "-show_entries",
            "format=duration",
            "-of",
            "default=noprint_wrappers=1:nokey=1",
        ])
        .arg(path)
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let mut child = command.spawn().context("simplex_voice_probe_failed")?;
    let stdout = child.stdout.take().context("simplex_voice_probe_failed")?;
    let result = tokio::time::timeout(PROBE_TIMEOUT, async {
        let read = async {
            let mut bytes = Vec::new();
            stdout
                .take((MAX_PROBE_OUTPUT + 1) as u64)
                .read_to_end(&mut bytes)
                .await?;
            Ok::<_, std::io::Error>(bytes)
        };
        let (status, bytes) = tokio::try_join!(child.wait(), read)?;
        Ok::<_, std::io::Error>((status, bytes))
    })
    .await;
    let (status, bytes) = match result {
        Ok(Ok(output)) => output,
        Ok(Err(error)) => {
            let _ = child.kill().await;
            let _ = child.wait().await;
            return Err(error).context("simplex_voice_probe_failed");
        }
        Err(_) => {
            let _ = child.kill().await;
            let _ = child.wait().await;
            anyhow::bail!("simplex_voice_probe_timeout");
        }
    };
    ensure!(status.success(), "simplex_voice_probe_failed");
    ensure!(
        bytes.len() <= MAX_PROBE_OUTPUT,
        "simplex_voice_probe_output_limit"
    );
    let text = std::str::from_utf8(&bytes)
        .context("simplex_voice_invalid_duration")?
        .trim();
    let seconds = text
        .parse::<f64>()
        .context("simplex_voice_invalid_duration")?;
    ensure!(
        seconds.is_finite() && seconds > 0.0,
        "simplex_voice_invalid_duration"
    );
    Ok(seconds)
}

async fn duration(path: &Path) -> Result<f64> {
    probe_duration(path).await
}

async fn finalize_voice_container(input: &Path, output: &Path) -> Result<()> {
    create_private_file(output)?;
    let mut command = media_command("ffmpeg");
    command
        .args([
            "-v",
            "error",
            "-nostdin",
            "-y",
            "-threads",
            "1",
            "-protocol_whitelist",
            "file,pipe",
            "-i",
        ])
        .arg(input)
        .args([
            "-map",
            "0:a:0",
            "-vn",
            "-c:a",
            "copy",
            "-movflags",
            "+faststart",
            "-f",
            "ipod",
        ])
        .arg(output)
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let mut child = command.spawn().context("simplex_voice_remux_failed")?;
    match tokio::time::timeout(REMUX_TIMEOUT, child.wait()).await {
        Ok(Ok(status)) if status.success() => Ok(()),
        Ok(Ok(_)) => anyhow::bail!("simplex_voice_remux_failed"),
        Ok(Err(error)) => Err(error).context("simplex_voice_remux_failed"),
        Err(_) => {
            let _ = child.kill().await;
            let _ = child.wait().await;
            anyhow::bail!("simplex_voice_remux_timeout")
        }
    }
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
            websocket_url: format!("ws://{}", listener.local_addr().unwrap()),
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
    #[ignore = "requires SIMPLEX_CLI_PATH, ffmpeg, and access to SimpleX relays"]
    async fn official_cli_round_trips_native_voice_note() {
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
            let child = Command::new(binary)
                .args(["-d"])
                .arg(root.join(name))
                .args([
                    "-p",
                    &port.to_string(),
                    "--create-bot-display-name",
                    name,
                    "--mute",
                ])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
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
            let commands = Cli::connect(&settings, name).await.unwrap();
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
            let fixture = media_command("ffmpeg")
                .args([
                    "-v",
                    "error",
                    "-f",
                    "lavfi",
                    "-i",
                    "anullsrc=r=16000:cl=mono",
                    "-t",
                    "0.4",
                    "-c:a",
                    "aac",
                    "-movflags",
                    "frag_keyframe+empty_moov",
                    "-f",
                    "mp4",
                    "pipe:1",
                ])
                .output()
                .await
                .unwrap();
            assert!(fixture.status.success());
            let outgoing = Mutex::new(Notes::default());
            let incoming = Mutex::new(Notes::default());
            Notes::send(
                &outgoing,
                &mut a,
                &recipient,
                "**Rust** voice",
                &fixture.stdout,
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
