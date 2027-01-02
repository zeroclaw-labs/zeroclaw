use std::{
    collections::VecDeque,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, ensure};
use base64::Engine as _;
use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;

use super::{
    ChannelMessage, SimplexChannel,
    call_crypto::{CallCipher, FrameKind},
    note_audio,
};

mod peer;
mod relay;
mod signal;
mod vad;

pub(super) struct Call {
    contact: String,
    id: String,
    messages: mpsc::Sender<Command>,
    stop: CancellationToken,
    remote_ended: std::sync::atomic::AtomicBool,
}
struct Command(Value, oneshot::Sender<Result<Value>>);

struct ActiveCall<'a> {
    channel: &'a SimplexChannel,
    call: &'a Call,
}

impl Drop for ActiveCall<'_> {
    fn drop(&mut self) {
        self.call.stop.cancel();
        self.channel.inner.recognition.lock().remove(&self.call.id);
        self.channel
            .invalidate_call_transcription(&self.call.contact, &self.call.id);
        self.channel.inner.native_call.lock().take();
    }
}

impl Call {
    pub(super) fn cancel(&self) {
        self.stop.cancel();
    }

    pub(super) fn matches(&self, contact: &str) -> bool {
        self.contact == contact
    }

    pub(super) fn signal(&self, frame: Value) {
        if frame["type"] == "callEnded" {
            self.remote_ended
                .store(true, std::sync::atomic::Ordering::Release);
            self.stop.cancel();
            return;
        }
        let (reply, _) = oneshot::channel();
        if self.messages.try_send(Command(frame, reply)).is_err() {
            self.stop.cancel();
        }
    }

    pub(super) async fn request(&self, value: Value) -> Result<Value> {
        if value["type"] == "hangup" {
            ensure!(value["call_id"] == self.id, "simplex_stale_call");
            self.stop.cancel();
            return Ok(Value::Null);
        }
        if value["type"] == "stop_audio" && self.stop.is_cancelled() {
            return Ok(Value::Null);
        }
        let (reply, result) = oneshot::channel();
        self.messages
            .try_send(Command(value, reply))
            .context("simplex_call_queue_full")?;
        result.await.context("simplex_call_closed")?
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    /// Install a local media-command receiver at the same boundary used by
    /// an admitted call. No relay, credentials or provider services are used.
    pub(in crate::simplex) fn command_fixture(
        channel: &SimplexChannel,
        id: &str,
        mut handle: impl FnMut(Value) -> Result<Value> + Send + 'static,
    ) -> tokio::task::JoinHandle<()> {
        let (messages, mut rx) = mpsc::channel(16);
        *channel.inner.native_call.lock() = Some(std::sync::Arc::new(Call {
            contact: "17".into(),
            id: id.into(),
            messages,
            stop: CancellationToken::new(),
            remote_ended: std::sync::atomic::AtomicBool::new(false),
        }));
        zeroclaw_spawn::spawn!(async move {
            while let Some(Command(value, reply)) = rx.recv().await {
                let _ = reply.send(handle(value));
            }
        })
    }

    #[test]
    fn playback_stop_reports_partial_clip_and_discards_queued_audio() {
        let (messages, _rx) = mpsc::channel(1);
        let call = Call {
            contact: "17".into(),
            id: "call".into(),
            messages,
            stop: CancellationToken::new(),
            remote_ended: std::sync::atomic::AtomicBool::new(false),
        };
        let mut playback = Playback {
            generation: "old".into(),
            completed: vec!["Completed sentence.".into()],
            decoding: 1,
            clips: VecDeque::from([
                Clip {
                    pcm: vec![0; 48000],
                    sent: 24000,
                    text: "Partial sentence.".into(),
                    reply: None,
                },
                Clip {
                    pcm: vec![0; 960],
                    sent: 0,
                    text: "Not played.".into(),
                    reply: None,
                },
            ]),
        };
        let observation = playback.stop(&call, "next");
        assert_eq!(observation["scope"], "call/next");
        assert_eq!(
            observation["playback"],
            json!({
                "interrupted":true,"completed":["Completed sentence."],
                "partial":{"text":"Partial sentence.","scope":"call/old","played_ms":500,"duration_ms":1000},"queued":1
            })
        );
        assert!(playback.clips.is_empty());
        assert!(playback.completed.is_empty());
        assert_eq!(playback.decoding, 0);
        assert_eq!(playback.generation, "next");
    }
}

pub(super) async fn invitation(
    channel: SimplexChannel,
    frame: Value,
    tx: mpsc::Sender<ChannelMessage>,
) -> Result<()> {
    ::zeroclaw_log::record!(
        INFO,
        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note),
        "SimpleX call invitation received"
    );
    let invitation = &frame["callInvitation"];
    let id = invitation["contact"]["contactId"]
        .as_u64()
        .filter(|v| *v > 0)
        .context("simplex_invalid_call_contact")?;
    let contact = id.to_string();
    let key = invitation["sharedKey"].as_str().unwrap_or_default();
    let allowed = channel.allowed(&contact, true)
        && channel.manager(&contact, true).is_ok()
        && invitation["callType"]["media"] == "audio"
        && invitation["callType"]["capabilities"]["encryption"] == true
        && CallCipher::from_base64url(key).is_ok();
    let credentials = std::env::var("SIMPLEX_TURN_USERNAME")
        .ok()
        .zip(std::env::var("SIMPLEX_TURN_PASSWORD").ok());
    let stt = {
        let config = channel.inner.config.read();
        config.transcription.enabled
            && config
                .agent_for_channel(&format!("simplex.{}", channel.inner.alias))
                .and_then(|a| config.agents.get(a))
                .is_some_and(|a| !a.transcription_provider.is_empty())
    };
    let (messages, rx) = mpsc::channel(16);
    let call = std::sync::Arc::new(Call {
        contact,
        id: uuid::Uuid::new_v4().to_string(),
        messages,
        stop: CancellationToken::new(),
        remote_ended: std::sync::atomic::AtomicBool::new(false),
    });
    let admitted = {
        let mut current = channel.inner.native_call.lock();
        if allowed && stt && credentials.is_some() && current.is_none() {
            *current = Some(call.clone());
            true
        } else {
            false
        }
    };
    if !admitted {
        if !channel
            .inner
            .native_call
            .lock()
            .as_ref()
            .is_some_and(|c| c.matches(&call.contact))
        {
            channel
                .native_cli()
                .await?
                .command(&format!("/_call reject @{}", call.contact))
                .await?;
        }
        return Ok(());
    }
    let _active = ActiveCall {
        channel: &channel,
        call: &call,
    };
    let (username, password) = credentials.context("simplex_turn_credentials_missing")?;
    let cancel = channel.inner.cancel.lock().clone();
    let mut playback = Playback::default();
    let end = async {
        // Recognition and relay setup are independent prerequisites. Open
        // them together to shorten the time before we can answer the phone.
        let (streaming, relay) = tokio::try_join!(
            channel.start_recognition(&call.contact, &call.id, &tx),
            relay::Relay::allocate("turn.simplex.im", 443, username, password),
        )?;
        let (peer, offer, ice) = peer::Peer::offer(relay.addr(), relay.base(), key)?;
        ensure!(
            channel.allowed(&call.contact, true),
            "simplex_call_not_authorized"
        );
        let mut cli = channel.native_cli().await?;
        ensure!(
            channel.allowed(&call.contact, true),
            "simplex_call_not_authorized"
        );
        cli.command(&format!(
            "/_call offer @{} {}",
            call.contact,
            json!({
                "callType":{"media":"audio","capabilities":{"encryption":true}},
                "rtcSession":{"rtcSession":offer,"rtcIceCandidates":ice}
            })
        ))
        .await?;
        ::zeroclaw_log::record!(
            INFO,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note),
            "SimpleX call offer acknowledged"
        );
        media(
            &channel,
            &call,
            &tx,
            &relay,
            peer,
            rx,
            streaming,
            &mut playback,
        )
        .await
    };
    let result = tokio::select! {
        () = cancel.cancelled() => Ok(()),
        () = call.stop.cancelled() => Ok(()),
        result = end => result,
    };
    call.stop.cancel();
    let observation = playback.stop(&call, "ended");
    // Finish vendor signaling while the reservation still belongs to this call.
    // A new call can begin once local media and that signaling have stopped.
    let notify = async {
        if !call.remote_ended.load(std::sync::atomic::Ordering::Acquire)
            && let Ok(mut cli) = channel.native_cli().await
            && !call.remote_ended.load(std::sync::atomic::Ordering::Acquire)
        {
            cli.command(&format!("/_call end @{}", call.contact))
                .await?;
        }
        Ok::<_, anyhow::Error>(())
    };
    let notified = tokio::time::timeout(Duration::from_secs(3), notify).await;
    drop(_active);
    let report = channel.event(
        json!({"type":"call_ended","contact":call.contact,"call_id":call.id,
            "scope":observation["scope"],"playback":observation["playback"],"interrupt_on_end":true}),
        &tx,
    );
    let reported = tokio::time::timeout(Duration::from_secs(4), report).await;
    if let Err(error) = &result {
        ::zeroclaw_log::record!(
            WARN,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                .with_attrs(json!({"error": error.to_string()})),
            "SimpleX native call ended with an error"
        );
    }
    result?;
    reported.context("simplex_call_cleanup_timeout")??;
    notified.context("simplex_call_end_timeout")??;
    Ok(())
}

struct Clip {
    pcm: Vec<i16>,
    sent: usize,
    text: String,
    reply: Option<oneshot::Sender<Result<Value>>>,
}

#[derive(Default)]
struct Playback {
    generation: String,
    clips: VecDeque<Clip>,
    completed: Vec<String>,
    decoding: usize,
}

impl Playback {
    fn stop(&mut self, call: &Call, next: &str) -> Value {
        let scope = format!("{}/{}", call.id, self.generation);
        let event = interrupt(
            call,
            &scope,
            next,
            &mut self.clips,
            &mut self.completed,
            std::mem::take(&mut self.decoding),
        );
        self.generation = next.to_owned();
        event
    }
}

async fn media(
    channel: &SimplexChannel,
    call: &Call,
    tx: &mpsc::Sender<ChannelMessage>,
    relay: &relay::Relay,
    mut peer: peer::Peer,
    mut rx: mpsc::Receiver<Command>,
    streaming: bool,
    playback: &mut Playback,
) -> Result<()> {
    let start = Instant::now();
    let mut connected = false;
    let mut tick = tokio::time::interval(Duration::from_millis(20));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    playback.generation = uuid::Uuid::new_v4().to_string();
    let mut vad = vad::Vad::default();
    let mut decoding = tokio::task::JoinSet::new();
    let mut playback_revision = 0_u64;
    let mut started_reply: Option<oneshot::Sender<Result<Value>>> = None;
    let (events, mut reader) = mpsc::channel::<Value>(16);
    let dispatch_channel = channel.clone();
    let dispatch_tx = tx.clone();
    let mut dispatch = tokio::task::JoinSet::new();
    let mut status = tokio::task::JoinSet::new();
    dispatch.spawn(async move {
        let mut ingress =
            super::OrderedMessageIngress::new(dispatch_channel.clone(), dispatch_tx.clone(), 1);
        loop {
            tokio::select! {
                event = reader.recv() => {
                    let Some(event) = event else { break; };
                    if super::OrderedMessageIngress::accepts(&event) {
                        ingress.submit(event)?;
                    } else {
                        dispatch_channel.event(event, &dispatch_tx).await?;
                    }
                }
                Some(joined) = ingress.join_next(), if ingress.has_workers() => {
                    ingress.complete(joined).await?;
                }
            }
        }
        Ok::<_, anyhow::Error>(())
    });
    loop {
        ensure!(
            channel.allowed(&call.contact, true),
            "simplex_call_not_authorized"
        );
        let deadline = loop {
            match peer.poll()? {
                peer::Action::Packet(to, data) => relay.send(to, &data).await?,
                peer::Action::Connected => {
                    connected = true;
                    ::zeroclaw_log::record!(
                        INFO,
                        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note),
                        "SimpleX call media connected"
                    );

                    let channel = channel.clone();
                    let contact = call.contact.clone();
                    status.spawn(async move {
                        if let Ok(mut cli) = channel.native_cli().await {
                            let _ = cli
                                .command(&format!("/_call status @{contact} connected"))
                                .await;
                        }
                    });
                }
                peer::Action::Disconnected => anyhow::bail!("simplex_call_disconnected"),
                peer::Action::Wait(deadline) => break deadline,
                peer::Action::Audio(pcm) => {
                    let event = if streaming {
                        let bytes = pcm.iter().flat_map(|s| s.to_le_bytes()).collect::<Vec<_>>();
                        Some(
                            json!({"type":"call_audio","contact":call.contact,"call_id":call.id,
                            "audio":base64::engine::general_purpose::STANDARD.encode(bytes)}),
                        )
                    } else {
                        match vad.push(&pcm, Instant::now()) {
                            Some(vad::Speech::Start) => {
                                playback_revision = playback_revision.wrapping_add(1);
                                decoding.abort_all();
                                Some(playback.stop(call, &uuid::Uuid::new_v4().to_string()))
                            }
                            Some(vad::Speech::Chunk(bytes, finished)) => Some(json!({
                                "type":"utterance","contact":call.contact,"call_id":call.id,
                                "scope":format!("{}/{}",call.id,playback.generation),"finished":finished,
                                "audio":base64::engine::general_purpose::STANDARD.encode(bytes)
                            })),
                            None => None,
                        }
                    };
                    if let Some(event) = event {
                        // RTP can arrive in bursts. Give the recognition worker a
                        // bounded window to drain before ending a stalled call.
                        tokio::time::timeout(Duration::from_secs(1), events.send(event))
                            .await
                            .context("simplex_call_ingress_timeout")?
                            .context("simplex_call_ingress_closed")?;
                    }
                }
            }
        };
        if let Some(reply) = started_reply.take() {
            let _ = reply.send(Ok(Value::Null));
        }
        tokio::select! {
            _ = status.join_next(), if !status.is_empty() => {}
            joined = dispatch.join_next() => {
                joined.context("simplex_call_dispatch_closed")???;
                break;
            }
            command = rx.recv() => {
                let Some(Command(value, reply)) = command else { break; };
                let scope = format!("{}/{}", call.id, playback.generation);
                match value["type"].as_str() {
                    Some("callAnswer") => peer.answer(value["answer"]["rtcSession"].as_str().context("simplex_call_answer_missing")?, value["answer"]["rtcIceCandidates"].as_str().context("simplex_call_ice_missing")?)?,
                    Some("callExtraInfo") => peer.ice(value["extraInfo"]["rtcIceCandidates"].as_str().context("simplex_call_ice_missing")?)?,
                    Some("callEnded" | "hangup") => { let _ = reply.send(Ok(Value::Null)); break; }
                    Some("speech_start") if value["call_id"] == call.id => {
                        let next = value["utterance_id"].as_str().filter(|s| !s.is_empty() && s.len() <= 128 && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'))
                            .context("simplex_invalid_speech_start")?;
                        let observation = playback.stop(call, next);
                        playback_revision = playback_revision.wrapping_add(1);
                        decoding.abort_all();
                        let _ = reply.send(Ok(json!({"observation":observation})));
                    }
                    Some("stop_audio") => {
                        if value["scope"] == scope {
                            playback.clips.clear();
                            playback.completed.clear();
                            playback.decoding = 0;
                            playback_revision = playback_revision.wrapping_add(1);
                            decoding.abort_all();
                        }
                        let _ = reply.send(Ok(Value::Null));
                    }
                    Some("audio") if value["scope"] == scope && playback.clips.len() + decoding.len() < 2 => {
                        let format = note_audio::ProviderAudioFormat::from_output_format(value["format"].as_str().unwrap_or("wav"));
                        let text = value["text"].as_str().unwrap_or_default().to_owned();
                        ensure!(text.len() <= 16_000, "simplex_call_clip_text_limit");
                        let revision = playback_revision;
                        playback.decoding += 1;
                        decoding.spawn_blocking(move || {
                            let audio = base64::engine::general_purpose::STANDARD
                                .decode(value["audio"].as_str().unwrap_or_default());
                            let pcm = format.and_then(|format| note_audio::decode_playback(audio?, format));
                            (revision, text, pcm, reply)
                        });
                    }
                    _ => { let _ = reply.send(Err(anyhow::Error::msg("simplex_stale_call_audio"))); }
                }
            }
            Some(joined) = decoding.join_next(), if !decoding.is_empty() => {
                if let Ok((revision, text, pcm, reply)) = joined && revision == playback_revision {
                    playback.decoding -= 1;
                    match pcm {
                        Ok(pcm) => playback.clips.push_back(Clip { pcm, sent: 0, text, reply: Some(reply) }),
                        Err(error) => { let _ = reply.send(Err(error)); }
                    }
                }
            }
            packet = relay.recv() => { let (source,data) = packet?; peer.receive(source,&data)?; }
            _ = tokio::time::sleep_until(deadline.into()) => peer.timeout()?,
            _ = tick.tick() => {
                ensure!(connected || start.elapsed() < Duration::from_secs(30), "simplex_call_connect_timeout");
                if !streaming && let Some(vad::Speech::Chunk(bytes, finished)) = vad.on_idle(Instant::now()) {
                    events.try_send(json!({
                        "type":"utterance","contact":call.contact,"call_id":call.id,
                        "scope":format!("{}/{}",call.id,playback.generation),"finished":finished,
                        "audio":base64::engine::general_purpose::STANDARD.encode(bytes)
                    })).context("simplex_call_ingress_full")?;
                }
                if connected {
                    let mut packet = [0; peer::FRAME];
                    if let Some(clip) = playback.clips.front_mut() {
                        let n = (clip.pcm.len() - clip.sent).min(packet.len());
                        packet[..n].copy_from_slice(&clip.pcm[clip.sent..clip.sent+n]);
                        peer.play(&packet)?;
                        started_reply = clip.reply.take();
                        clip.sent += n;
                        if clip.sent == clip.pcm.len()
                            && let Some(clip) = playback.clips.pop_front()
                        {
                                while !playback.completed.is_empty() && (playback.completed.len() == 256
                                    || playback.completed.iter().map(String::len).sum::<usize>() + clip.text.len() > 240_000)
                                {
                                    playback.completed.remove(0);
                                }
                                playback.completed.push(clip.text);
                        }
                    } else { peer.play(&packet)?; }
                }
            }
        }
    }
    Ok(())
}

fn interrupt(
    call: &Call,
    scope: &str,
    next: &str,
    clips: &mut VecDeque<Clip>,
    completed: &mut Vec<String>,
    decoding: usize,
) -> Value {
    let partial = clips.front().filter(|clip| clip.sent > 0).map(|clip| json!({
        "text":clip.text,"scope":scope,"played_ms":clip.sent / 48,"duration_ms":clip.pcm.len().div_ceil(48)
    }));
    let queued = clips.iter().filter(|clip| clip.sent == 0).count();
    clips.clear();
    json!({"type":"interrupted","contact":call.contact,"call_id":call.id,
    "scope":format!("{}/{next}",call.id),"playback":{
        "interrupted":partial.is_some() || queued > 0 || decoding > 0,
        "completed":std::mem::take(completed),"partial":partial,"queued":queued
    }})
}
