//! Opt-in probe for encrypted SimpleX WebRTC against the pinned browser client.
#[path = "../src/simplex/call_crypto.rs"]
mod call_crypto;
#[path = "../src/simplex/native_call/peer.rs"]
mod peer;
#[path = "../src/simplex/native_call/relay.rs"]
mod relay;
#[path = "../src/simplex/native_call/signal.rs"]
mod signal;

use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use call_crypto::{CallCipher, FrameKind};
use peer::{Action, FRAME, Peer};
use relay::Relay;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, BufReader};

#[tokio::main]
async fn main() -> Result<()> {
    let username = std::env::var("SIMPLEX_TURN_USERNAME").context("set SIMPLEX_TURN_USERNAME")?;
    let password = std::env::var("SIMPLEX_TURN_PASSWORD").context("set SIMPLEX_TURN_PASSWORD")?;
    let mut commands = BufReader::new(tokio::io::stdin()).lines();
    let first = commands.next_line().await?.context("missing start")?;
    let first: Value = serde_json::from_str(&first)?;
    let key = first["key"].as_str().context("missing key")?;
    let relay = Relay::allocate("turn.simplex.im", 443, username, password).await?;
    let (mut peer, description, ice) = Peer::offer(relay.addr(), relay.base(), key)?;
    println!(
        "{}",
        json!({"type":"offer", "offer":description, "iceCandidates":ice})
    );

    let mut connected_at = None;
    let mut reported = false;
    let mut tick = tokio::time::interval(Duration::from_millis(20));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let start = Instant::now();
    let mut samples = 0_u64;
    loop {
        let deadline = loop {
            match peer.poll()? {
                Action::Packet(to, data) => relay.send(to, &data).await?,
                Action::Connected => {
                    connected_at = Some(Instant::now());
                    println!("{}", json!({"type":"connected"}));
                }
                Action::Disconnected => anyhow::bail!("simplex_rtc_disconnected"),
                Action::Audio(pcm) => {
                    if !reported && pcm.iter().any(|v| v.unsigned_abs() > 200) {
                        reported = true;
                        println!("{}", json!({"type":"audible"}));
                    }
                }
                Action::Wait(deadline) => break deadline,
            }
        };
        tokio::select! {
            command = commands.next_line() => {
                let Some(command) = command? else { return Ok(()) };
                let command: Value = serde_json::from_str(&command)?;
                match command["type"].as_str() {
                    Some("answer") => peer.answer(
                        command["answer"].as_str().context("missing answer")?,
                        command["iceCandidates"].as_str().context("missing candidates")?,
                    )?,
                    Some("ice") => peer.ice(command["iceCandidates"].as_str().context("missing candidates")?)?,
                    Some("stop") => return Ok(()),
                    _ => anyhow::bail!("unexpected probe command"),
                }
            },
            packet = relay.recv() => {
                let (source, contents) = packet?;
                peer.receive(source, &contents)?;
            },
            _ = tokio::time::sleep_until(deadline.into()) => peer.timeout()?,
            _ = tick.tick() => {
                anyhow::ensure!(start.elapsed() < Duration::from_secs(45), "simplex_rtc_probe_timeout");
                if connected_at.is_some_and(|t| t.elapsed() > Duration::from_millis(300)) {
                    let pcm = std::array::from_fn::<_, FRAME, _>(|i| {
                        (8000.0 * ((samples + i as u64) as f64 * std::f64::consts::TAU * 440.0 / 48_000.0).sin()) as i16
                    });
                    samples += FRAME as u64;
                    peer.play(&pcm)?;
                }
            }
        }
    }
}
