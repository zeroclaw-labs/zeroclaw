//! A relay-only, audio-only WebRTC peer for the SimpleX call wire protocol.
use std::{net::SocketAddr, time::Instant};

use anyhow::{Context, Result, ensure};
use opus_rs::{Application, OpusDecoder, OpusEncoder};
use str0m::{
    Candidate, CandidateKind, Event, IceConnectionState, Input, Output, Rtc,
    change::{SdpAnswer, SdpPendingOffer},
    format::Codec,
    media::{Direction, Frequency, MediaKind, MediaTime, Mid},
    net::{Protocol, Receive},
};

use super::{CallCipher, FrameKind, signal};

const SAMPLE_RATE: u64 = 48_000;
pub(super) const FRAME: usize = 960;
const MAX_OPUS: usize = 1275;
const MAX_CANDIDATES: usize = 64;

pub(super) struct Peer {
    rtc: Rtc,
    pending: Option<SdpPendingOffer>,
    mids: [Mid; 4],
    address: SocketAddr,
    cipher: CallCipher,
    encoder: OpusEncoder,
    decoder: OpusDecoder,
    next_audio_timestamp: u64,
}

pub(super) enum Action {
    Packet(SocketAddr, Vec<u8>),
    Audio(Vec<i16>),
    Connected,
    Disconnected,
    Wait(Instant),
}

impl Peer {
    pub(super) fn offer(
        address: SocketAddr,
        base: SocketAddr,
        key: &str,
    ) -> Result<(Self, String, String)> {
        let cipher = CallCipher::from_base64url(key)?;
        let started = Instant::now();
        let mut rtc = Rtc::builder()
            // With a single active track the SSRC is sufficient. Avoid
            // emitting the internal MID in the encrypted RTP header.
            .clear_extension_map()
            .clear_codecs()
            .enable_opus(true, false)
            .enable_vp8(true)
            .build(started);
        let relay = Candidate::relayed(address, base, Protocol::Udp)?;
        let candidate = relay.to_sdp_string();
        rtc.add_local_candidate(relay)
            .context("simplex_local_relay_candidate_rejected")?;
        let mut changes = rtc.sdp_api();
        let mids = [
            changes.add_media(MediaKind::Audio, Direction::SendRecv, None, None, None),
            changes.add_media(MediaKind::Video, Direction::Inactive, None, None, None),
            changes.add_media(MediaKind::Audio, Direction::Inactive, None, None, None),
            changes.add_media(MediaKind::Video, Direction::Inactive, None, None, None),
        ];
        let (offer, pending) = changes.apply().context("simplex_missing_offer")?;
        let offer = signal::encode(&signal::Description {
            kind: "offer".into(),
            sdp: translate_mids(&offer.to_sdp_string(), &mids, true),
        })?;
        let ice = signal::encode(&[signal::Candidate {
            candidate,
            sdp_mid: Some("0".into()),
            sdp_m_line_index: Some(0),
            username_fragment: None,
        }])?;
        Ok((
            Self {
                rtc,
                pending: Some(pending),
                mids,
                address,
                cipher,
                encoder: OpusEncoder::new(SAMPLE_RATE as i32, 1, Application::Voip)
                    .map_err(anyhow::Error::msg)?,
                decoder: OpusDecoder::new(16_000, 1).map_err(anyhow::Error::msg)?,
                next_audio_timestamp: 0,
            },
            offer,
            ice,
        ))
    }

    pub(super) fn answer(&mut self, description: &str, candidates: &str) -> Result<()> {
        let description: signal::Description = signal::decode(description)?;
        ensure!(description.kind == "answer", "simplex_expected_answer");
        // ICE carried in SDP is admitted by str0m automatically. Route every
        // remote candidate through the same relay-only filter instead.
        let sdp = description
            .sdp
            .lines()
            .filter(|line| !line.starts_with("a=candidate:") && *line != "a=end-of-candidates")
            .collect::<Vec<_>>()
            .join("\r\n");
        let answer = SdpAnswer::from_sdp_string(&translate_mids(&sdp, &self.mids, false))?;
        let pending = self.pending.take().context("simplex_unexpected_answer")?;
        self.rtc.sdp_api().accept_answer(pending, answer)?;
        self.ice(candidates)
    }

    pub(super) fn ice(&mut self, candidates: &str) -> Result<()> {
        let candidates: Vec<signal::Candidate> = signal::decode(candidates)?;
        ensure!(
            candidates.len() <= MAX_CANDIDATES,
            "simplex_candidate_limit"
        );
        for candidate in candidates {
            if candidate.candidate.is_empty() {
                continue;
            }
            let Ok(parsed) = Candidate::from_sdp_string(&candidate.candidate) else {
                continue;
            };
            if parsed.kind() == CandidateKind::Relayed && parsed.proto() == Protocol::Udp {
                self.rtc.add_remote_candidate(parsed);
            }
        }
        Ok(())
    }

    pub(super) fn receive(&mut self, source: SocketAddr, bytes: &[u8]) -> Result<()> {
        if let Ok(packet) = Receive::new(Protocol::Udp, source, self.address, bytes) {
            let input = Input::Receive(Instant::now(), packet);
            if self.rtc.accepts(&input) {
                self.rtc.handle_input(input)?;
            }
        }
        Ok(())
    }

    pub(super) fn timeout(&mut self) -> Result<()> {
        self.rtc.handle_input(Input::Timeout(Instant::now()))?;
        Ok(())
    }

    pub(super) fn play(&mut self, samples: &[i16; FRAME]) -> Result<()> {
        if !self.rtc.is_connected() {
            return Ok(());
        }
        let writer = self
            .rtc
            .writer(self.mids[0])
            .context("simplex_missing_audio_track")?;
        let pt = writer
            .payload_params()
            .find(|p| p.spec().codec == Codec::Opus)
            .context("simplex_missing_opus")?
            .pt();
        let mut packet = [0; MAX_OPUS];
        let n = self
            .encoder
            .encode_i16(samples, FRAME, &mut packet)
            .map_err(anyhow::Error::msg)?;
        let encrypted = self.cipher.encrypt_frame(FrameKind::Audio, &packet[..n])?;
        let now = Instant::now();
        // Each packet represents exactly FRAME samples, even if the async
        // sender wakes early or late. Wall time is only the send-time anchor.
        let timestamp = self.next_audio_timestamp;
        writer.write(
            pt,
            now,
            MediaTime::new(timestamp, Frequency::FORTY_EIGHT_KHZ),
            encrypted,
        )?;
        self.next_audio_timestamp += FRAME as u64;
        Ok(())
    }

    pub(super) fn poll(&mut self) -> Result<Action> {
        loop {
            match self.rtc.poll_output()? {
                Output::Timeout(until) => return Ok(Action::Wait(until)),
                Output::Transmit(packet) => {
                    ensure!(
                        packet.source == self.address && packet.proto == Protocol::Udp,
                        "simplex_nonrelay_transmit"
                    );
                    return Ok(Action::Packet(packet.destination, packet.contents.into()));
                }
                Output::Event(Event::Connected) => return Ok(Action::Connected),
                Output::Event(Event::IceConnectionStateChange(
                    IceConnectionState::Disconnected,
                )) => {
                    return Ok(Action::Disconnected);
                }
                Output::Event(Event::MediaData(data))
                    if data.mid == self.mids[0] && data.params.spec().codec == Codec::Opus =>
                {
                    ensure!(
                        data.data.len() <= MAX_OPUS + 28,
                        "simplex_opus_packet_limit"
                    );
                    let opus = self.cipher.decrypt_frame(FrameKind::Audio, &data.data)?;
                    // A header-only frame is unauthenticated by SimpleX's wire format.
                    if opus.len() <= 1 {
                        continue;
                    }
                    let mut pcm = [0.0; 1920]; // Max 120 ms, mono at 16 kHz.
                    let n = self
                        .decoder
                        .decode(&opus, pcm.len(), &mut pcm)
                        .map_err(anyhow::Error::msg)?;
                    ensure!(n <= pcm.len(), "simplex_opus_pcm_limit");
                    return Ok(Action::Audio(
                        pcm[..n]
                            .iter()
                            .map(|sample| (sample * 32768.0).clamp(-32768.0, 32767.0) as i16)
                            .collect(),
                    ));
                }
                _ => {}
            }
        }
    }
}

// SimpleX uses numeric MIDs to distinguish mic, camera and screen tracks.
// str0m assigns its own MIDs; translate only SDP fields that carry them.
fn translate_mids(sdp: &str, mids: &[Mid; 4], outbound: bool) -> String {
    let names = mids.map(|mid| mid.to_string());
    let numeric = ["0", "1", "2", "3"];
    let names = names.each_ref().map(String::as_str);
    let (from, to) = if outbound {
        (names, numeric)
    } else {
        (numeric, names)
    };
    let replace = |id: &str| from.iter().position(|entry| *entry == id).map(|i| to[i]);
    let mut converted = String::with_capacity(sdp.len());
    for line in sdp.lines() {
        if let Some(mid) = line.strip_prefix("a=mid:").and_then(replace) {
            converted.push_str("a=mid:");
            converted.push_str(mid);
        } else if let Some(group) = line.strip_prefix("a=group:BUNDLE ") {
            converted.push_str("a=group:BUNDLE");
            for id in group.split_ascii_whitespace() {
                converted.push(' ');
                converted.push_str(replace(id).unwrap_or(id));
            }
        } else {
            converted.push_str(line);
        }
        converted.push_str("\r\n");
    }
    converted
}
