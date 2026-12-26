use super::{MattermostChannel, is_audio_file};
use anyhow::{Context, Result, ensure};
use cap_fs_ext::DirExt;
use cap_std::fs::{Dir, OpenOptions};
use serde_json::Value;
use std::collections::HashSet;
use std::io::Write;
use std::path::PathBuf;
use std::time::Duration;
use uuid::Uuid;
use zeroclaw_api::channel::ChannelMessage;
use zeroclaw_api::media::{
    AttachmentKind, MarkerKind, MediaAttachment, RenderedMarker, image_mime_from_magic,
};
use zeroclaw_config::live::LiveConfigHandle;
use zeroclaw_config::schema::Config;

// The dispatcher receiving this listener's messages belongs to one generation.
// Never stage a file for a different route while a reload is pending.
pub(super) struct AttachmentSource {
    live: LiveConfigHandle,
    owner: String,
    workspace: PathBuf,
}

// Materialized for a single post or cleanup pass. The live alias and its
// owning agent remain authoritative for both the policy and the workspace.
#[derive(Clone)]
struct AttachmentCache {
    workspace: PathBuf,
    directory: String,
    budget: u64,
    image_limit: u64,
    retention: Duration,
}

impl MattermostChannel {
    pub(crate) fn with_attachment_config(
        mut self,
        live: LiveConfigHandle,
        config: &Config,
    ) -> Self {
        let key = format!("mattermost.{}", self.alias);
        self.attachment_config =
            crate::orchestrator::resolve_channel_owner(config, &key).map(|owner| {
                AttachmentSource {
                    live,
                    workspace: config.agent_workspace_dir(&owner),
                    owner,
                }
            });
        self
    }

    fn attachment_cache(&self) -> Option<AttachmentCache> {
        let source = self.attachment_config.as_ref()?;
        let config = source.live.read();
        let mm = config.channels.mattermost.get(&self.alias)?;
        if !mm.enabled
            || mm.max_file_size_mb == 0
            || mm.url.trim_end_matches('/') != self.base_url
            || zeroclaw_config::helpers::validate_alias_key(&self.alias).is_err()
        {
            return None;
        }
        let key = format!("mattermost.{}", self.alias);
        if crate::orchestrator::resolve_channel_owner(&config, &key)? != source.owner
            || config.agent_workspace_dir(&source.owner) != source.workspace
        {
            return None;
        }
        Some(AttachmentCache {
            workspace: std::path::absolute(&source.workspace).ok()?,
            directory: format!("mattermost_files_{}", self.alias),
            budget: mm.max_file_size_mb.min(20) * 1024 * 1024,
            image_limit: config.multimodal.effective_limits().1 as u64 * 1024 * 1024,
            retention: Duration::from_secs(u64::from(mm.file_retention_days.max(1)) * 86400),
        })
    }

    pub(super) async fn maintain_attachment_cache(&self) -> Result<()> {
        loop {
            if let Some(cache) = self.attachment_cache()
                && let Err(error) = tokio::task::spawn_blocking(move || cache.prune())
                    .await
                    .map_err(anyhow::Error::from)
                    .and_then(|result| result)
            {
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                        .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                        .with_attrs(serde_json::json!({"error": error.to_string()})),
                    "Mattermost attachment cleanup failed"
                );
            }
            tokio::time::sleep(Duration::from_secs(3600)).await;
        }
    }

    pub(super) async fn file_response(&self, id: &str) -> Result<reqwest::Response> {
        ensure!(
            !id.is_empty() && id.len() <= 64 && id.bytes().all(|b| b.is_ascii_alphanumeric()),
            "invalid Mattermost file ID"
        );
        let client = zeroclaw_config::schema::apply_channel_proxy_to_builder(
            reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .timeout(Duration::from_secs(30))
                .connect_timeout(Duration::from_secs(10)),
            "channel.mattermost",
            self.proxy_url.as_deref(),
        )
        .build()?;
        let response = client
            .get(format!("{}/api/v4/files/{id}", self.base_url))
            .bearer_auth(self.token().await?)
            .send()
            .await?;
        ensure!(
            response.status().is_success(),
            "Mattermost file returned {}",
            response.status()
        );
        Ok(response)
    }

    async fn download_file(
        &self,
        id: &str,
        metadata: Option<&Value>,
        budget: &mut u64,
    ) -> Result<MediaAttachment> {
        let response = self.file_response(id).await?;
        let name = metadata.and_then(|m| m["name"].as_str()).or_else(|| {
            response
                .headers()
                .get(reqwest::header::CONTENT_DISPOSITION)?
                .to_str()
                .ok()?
                .split(';')
                .find_map(|part| part.trim().strip_prefix("filename="))
                .map(|s| s.trim_matches('"'))
        });
        let file_name = safe_name(name.unwrap_or("attachment"));
        let mime_type = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .or_else(|| metadata.and_then(|m| m["mime_type"].as_str()))
            .map(str::to_owned);
        let data = crate::util::read_response_body_with_budget(response, budget).await?;
        ensure!(!data.is_empty(), "empty Mattermost file");
        Ok(MediaAttachment {
            file_name,
            mime_type,
            data,
            marker: None,
        })
    }

    pub(super) async fn append_attachments(
        &self,
        post: &Value,
        ids: &[Value],
        message: &mut ChannelMessage,
    ) {
        let Some(mut cache) = self.attachment_cache() else {
            return;
        };
        let mut seen = HashSet::new();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        for id in ids.iter().take(10).filter_map(Value::as_str) {
            if cache.budget == 0 {
                break;
            }
            if !seen.insert(id) {
                continue;
            }
            let metadata = post["metadata"]["files"]
                .as_array()
                .and_then(|files| files.iter().find(|file| file["id"].as_str() == Some(id)));
            // Metadata-identified voice files belong to the transcription path.
            if metadata.is_some_and(is_audio_file) {
                continue;
            }
            let result = async {
                let file = tokio::time::timeout_at(
                    deadline,
                    self.download_file(id, metadata, &mut cache.budget),
                )
                .await??;
                cache.save(file).await
            }
            .await;
            match result {
                Ok((file, marker)) => {
                    if !message.content.is_empty() {
                        message.content.push('\n');
                    }
                    message.content.push_str(&marker);
                    message.attachments.push(file);
                }
                Err(error) => {
                    ::zeroclaw_log::record!(
                        WARN,
                        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                            .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                            .with_attrs(serde_json::json!({"error": error.to_string()})),
                        "Mattermost attachment skipped"
                    );
                }
            }
        }
    }
}

fn safe_name(name: &str) -> String {
    let base = name
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or("")
        .trim_matches('.');
    if base.is_empty() {
        return "attachment".into();
    }
    base.chars()
        .take(120)
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') {
                c
            } else {
                '_'
            }
        })
        .collect()
}

impl AttachmentCache {
    fn open(&self, create: bool) -> std::io::Result<Dir> {
        let workspace = Dir::open_ambient_dir(&self.workspace, cap_std::ambient_authority())?;
        if create {
            workspace.create_dir_all(&self.directory)?;
        }
        workspace.open_dir_nofollow(&self.directory)
    }

    async fn save(&self, mut file: MediaAttachment) -> Result<(MediaAttachment, String)> {
        let image = file.data.len() as u64 <= self.image_limit
            && file
                .provider_loadable_image_mime()
                .is_some_and(|mime| Some(mime) == image_mime_from_magic(&file.data));
        let (kind, label) = if image {
            (AttachmentKind::Image, "IMAGE")
        } else {
            (AttachmentKind::Document, "DOCUMENT")
        };
        let name = format!("{}_{}", Uuid::new_v4(), file.file_name);
        let path = self.workspace.join(&self.directory).join(&name);
        let target = path
            .to_str()
            .context("non-UTF8 Mattermost attachment path")?;
        ensure!(
            !target.contains(['[', ']', '\r', '\n']),
            "unrepresentable Mattermost marker"
        );
        file.marker = Some(RenderedMarker {
            target: target.to_owned(),
            kind: match kind {
                AttachmentKind::Image => MarkerKind::Image,
                AttachmentKind::Document => MarkerKind::Document,
                AttachmentKind::Audio => MarkerKind::Audio,
                AttachmentKind::Video => MarkerKind::Video,
            },
        });
        let marker = format!("[{label}:{target}]");
        let cache = self.clone();
        tokio::task::spawn_blocking(move || {
            let dir = cache.open(true)?;
            let mut options = OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(unix)]
            {
                use cap_std::fs::OpenOptionsExt;
                options.mode(0o600);
            }
            let mut output = dir.open_with(&name, &options)?;
            if let Err(error) = output.write_all(&file.data) {
                drop(output);
                dir.remove_file(name)?;
                return Err(error.into());
            }
            Ok((file, marker))
        })
        .await?
    }

    fn prune(&self) -> Result<()> {
        let dir = match self.open(false) {
            Ok(dir) => dir,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error.into()),
        };
        for entry in dir.entries()? {
            let entry = entry?;
            let name = entry.file_name();
            if name
                .to_str()
                .and_then(|s| s.split_once('_'))
                .is_some_and(|(id, _)| Uuid::parse_str(id).is_ok())
                && entry.file_type()?.is_file()
                && entry
                    .metadata()?
                    .modified()?
                    .into_std()
                    .elapsed()
                    .is_ok_and(|age| age >= self.retention)
            {
                dir.remove_file(name)?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::Arc;

    fn file_config(url: &str, workspace: &std::path::Path) -> Config {
        let mut config = zeroclaw_config::schema::Config::default();
        let mm = config
            .channels
            .mattermost
            .entry("default".into())
            .or_default();
        mm.enabled = true;
        mm.url = url.into();
        mm.max_file_size_mb = 1;
        let agent = config.agents.entry("owner".into()).or_default();
        agent.enabled = true;
        agent.channels = vec!["mattermost.default".into()];
        agent.workspace.path = Some(workspace.to_owned());
        config
    }

    fn file_channel(url: String, workspace: &std::path::Path) -> MattermostChannel {
        let config = file_config(&url, workspace);
        MattermostChannel::new(
            url,
            Some("token".into()),
            None,
            None,
            vec![],
            "default",
            Arc::new(|| vec!["peer".into()]),
            false,
            true,
        )
        .with_attachment_config(
            zeroclaw_config::live::LiveConfig::new(config.clone()).handle(),
            &config,
        )
    }

    #[test]
    fn downloads_follow_dispatch_and_pause_on_rebinding() {
        let mut config = file_config("", std::path::Path::new("first"));
        let mut second = config.agents["owner"].clone();
        second.workspace.path = Some("second".into());
        config.agents.insert("second".into(), second);
        let live = zeroclaw_config::live::LiveConfig::new(config.clone());
        let channel = file_channel(String::new(), std::path::Path::new("unused"))
            .with_attachment_config(live.handle(), &config);
        assert_eq!(
            channel.attachment_cache().unwrap().workspace,
            std::path::absolute("second").unwrap()
        );

        config.agents.remove("second");
        config.agents.get_mut("owner").unwrap().channels.clear();
        live.publish(live.next_revision().unwrap(), config.clone())
            .unwrap();
        assert!(channel.attachment_cache().is_none());
        let rebuilt = channel.with_attachment_config(live.handle(), &config);
        assert_eq!(
            rebuilt.attachment_cache().unwrap().workspace,
            std::path::absolute("first").unwrap()
        );
    }

    #[tokio::test]
    async fn posted_image_reaches_agent_with_caption() {
        use base64::{Engine as _, engine::general_purpose::STANDARD};
        use wiremock::matchers::{header, method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        let png = STANDARD.decode("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVR4nGP4z8AAAAMBAQDJ/pLvAAAAAElFTkSuQmCC").unwrap();
        Mock::given(method("GET"))
            .and(path("/api/v4/files/photo"))
            .and(header("Authorization", "Bearer token"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(png.clone()))
            .expect(1)
            .mount(&server)
            .await;
        let workspace = tempfile::tempdir().unwrap();
        let channel = file_channel(server.uri(), workspace.path());
        let event = json!({"event": "posted", "data": {"post": json!({
            "id": "post", "channel_id": "room", "user_id": "peer", "create_at": 1,
            "message": "read this", "file_ids": ["photo"],
        }).to_string()}});
        let post = MattermostChannel::ws_post_from_event(&event).unwrap();
        let (tx, mut rx) = tokio::sync::mpsc::channel(1);
        channel
            .process_inbound_post(&post, "bot", "zerobot", 0, "room", true, &tx)
            .await;
        let message = rx.try_recv().unwrap();
        assert!(
            message.content.starts_with("read this\n[IMAGE:"),
            "{}",
            message.content
        );
        assert_eq!(message.attachments[0].data, png);
        let marker = message.attachments[0].marker.as_ref().unwrap();
        assert_eq!(marker.kind, zeroclaw_api::media::MarkerKind::Image);
        assert_eq!(
            message.content,
            format!("read this\n[IMAGE:{}]", marker.target)
        );
        assert_eq!(std::fs::read(&marker.target).unwrap(), png);
        let prepared = zeroclaw_providers::multimodal::prepare_messages_for_provider(
            &[zeroclaw_api::model_provider::ChatMessage::user(
                &message.content,
            )],
            &zeroclaw_config::schema::MultimodalConfig::default(),
        )
        .await
        .unwrap();
        assert_eq!(prepared.newest_user_image_ids.len(), 1);
        assert!(prepared.messages[0].content.contains(&STANDARD.encode(png)));
    }

    #[tokio::test]
    async fn file_only_post_keeps_the_usable_document_after_failed_downloads() {
        use wiremock::matchers::path;
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let server = MockServer::start().await;
        for (id, response) in [
            (
                "large",
                ResponseTemplate::new(200).set_body_bytes(vec![0; 1024 * 1024 + 1]),
            ),
            ("missing", ResponseTemplate::new(404)),
            (
                "moved",
                ResponseTemplate::new(302).insert_header("Location", "/other"),
            ),
            ("doc", ResponseTemplate::new(200).set_body_bytes(b"report")),
        ] {
            Mock::given(path(format!("/api/v4/files/{id}")))
                .respond_with(response)
                .expect(1)
                .mount(&server)
                .await;
        }
        let workspace = tempfile::tempdir().unwrap();
        let channel = file_channel(server.uri(), workspace.path());
        let post = json!({
            "id": "p", "user_id": "peer", "root_id": "thread", "create_at": 1, "message": "",
            "file_ids": ["large", "missing", "moved", "../invalid", "doc", "doc"],
            "metadata": {"files":[{"id":"doc","name":"../dir\\bad]\n[IMAGE:x.pdf"}]}
        });
        let (tx, mut rx) = tokio::sync::mpsc::channel(1);
        channel
            .process_inbound_post(&post, "bot", "zerobot", 0, "room", true, &tx)
            .await;
        let msg = rx.try_recv().unwrap();
        assert_eq!(msg.reply_target, "room:thread");
        assert_eq!(msg.attachments.len(), 1);
        let file = &msg.attachments[0];
        assert_eq!(file.file_name, "bad___IMAGE_x.pdf");
        let target = file.marker_target().unwrap();
        assert_eq!(msg.content, format!("[DOCUMENT:{target}]"));
        assert!(std::path::Path::new(target).starts_with(workspace.path()));
        assert_eq!(std::fs::read(target).unwrap(), b"report");
        assert_eq!(server.received_requests().await.unwrap().len(), 4);
    }

    #[tokio::test]
    async fn filters_run_before_downloads_and_plain_text_is_unchanged() {
        let server = wiremock::MockServer::start().await;
        let workspace = tempfile::tempdir().unwrap();
        let channel = file_channel(server.uri(), workspace.path());
        let (tx, mut rx) = tokio::sync::mpsc::channel(1);
        for (sender, direct, cursor) in [
            ("stranger", true, 0),
            ("peer", false, 0),
            ("peer", true, 1),
            ("bot", true, 0),
        ] {
            let post = json!({"user_id": sender, "message": "caption", "create_at": 1, "file_ids":["doc"]});
            channel
                .process_inbound_post(&post, "bot", "zerobot", cursor, "room", direct, &tx)
                .await;
            assert!(rx.try_recv().is_err());
        }
        let mut post = json!({"user_id":"peer", "message":"plain text", "create_at":1});
        channel
            .process_inbound_post(&post, "bot", "zerobot", 0, "room", true, &tx)
            .await;
        let msg = rx.try_recv().unwrap();
        assert_eq!(msg.content, "plain text");
        assert!(msg.attachments.is_empty());
        assert!(server.received_requests().await.unwrap().is_empty());

        post["file_ids"] = json!(["missing"]);
        channel
            .process_inbound_post(&post, "bot", "zerobot", 0, "room", true, &tx)
            .await;
        assert_eq!(rx.try_recv().unwrap().content, "plain text");
        post["message"] = json!("");
        channel
            .process_inbound_post(&post, "bot", "zerobot", 0, "room", true, &tx)
            .await;
        assert!(rx.try_recv().is_err());
        assert_eq!(server.received_requests().await.unwrap().len(), 2);
    }

    #[tokio::test]
    async fn cleanup_only_removes_expired_downloads() {
        let workspace = tempfile::tempdir().unwrap();
        let channel = file_channel(String::new(), workspace.path());
        let cache = channel.attachment_cache().unwrap();
        let (file, _) = cache
            .save(MediaAttachment {
                file_name: "report.pdf".into(),
                data: vec![1],
                ..Default::default()
            })
            .await
            .unwrap();
        let path = std::path::Path::new(file.marker_target().unwrap());
        let other = path.with_file_name("keep.txt");
        std::fs::write(&other, "keep").unwrap();
        cache.prune().unwrap();
        assert!(path.exists());
        for entry in [path, &other] {
            std::fs::File::options()
                .write(true)
                .open(entry)
                .unwrap()
                .set_modified(std::time::SystemTime::UNIX_EPOCH)
                .unwrap();
        }
        cache.prune().unwrap();
        assert!(!path.exists());
        assert!(other.exists());
    }

    #[cfg(unix)]
    #[test]
    fn refuses_linked_cache_for_writes_and_cleanup() {
        let workspace = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let channel = file_channel(String::new(), workspace.path());
        let cache = channel.attachment_cache().unwrap();
        std::os::unix::fs::symlink(outside.path(), workspace.path().join(&cache.directory))
            .unwrap();
        assert!(cache.open(true).is_err());
        assert!(cache.prune().is_err());
    }
}
