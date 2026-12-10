use std::{
    collections::VecDeque,
    time::{Duration, Instant},
};

#[derive(Default)]
pub(super) struct Vad {
    pre: VecDeque<i16>,
    samples: Vec<i16>,
    voiced: usize,
    silence: usize,
    active: bool,
    last_packet: Option<Instant>,
}

pub(super) enum Speech {
    Start,
    Chunk(Vec<u8>, bool),
}

impl Vad {
    pub(super) fn push(&mut self, pcm: &[i16], now: Instant) -> Option<Speech> {
        self.last_packet = Some(now);
        let energy = pcm.iter().map(|&v| i64::from(v).pow(2)).sum::<i64>();
        let speech = !pcm.is_empty() && energy >= 155_000 * pcm.len() as i64;
        if !self.active {
            self.pre.extend(pcm);
            self.pre.drain(..self.pre.len().saturating_sub(4096));
            self.voiced = if speech { self.voiced + pcm.len() } else { 0 };
            if self.voiced < 1600 {
                return None;
            }
            self.active = true;
            self.samples.extend(self.pre.drain(..));
            return Some(Speech::Start);
        }
        self.samples.extend(pcm);
        self.silence = if speech { 0 } else { self.silence + pcm.len() };
        let finished = self.silence >= 11200;
        if !finished && self.samples.len() < 480000 {
            return None;
        }
        let wav = wav(&self.samples);
        self.samples.clear();
        if finished {
            *self = Self::default();
        }
        Some(Speech::Chunk(wav, finished))
    }

    pub(super) fn on_idle(&mut self, now: Instant) -> Option<Speech> {
        if !self.active
            || !self.last_packet.is_some_and(|last| {
                now.saturating_duration_since(last) >= Duration::from_millis(700)
            })
        {
            return None;
        }
        let audio = wav(&self.samples);
        *self = Self::default();
        Some(Speech::Chunk(audio, true))
    }
}

fn wav(pcm: &[i16]) -> Vec<u8> {
    let size = pcm.len() as u32 * 2;
    let mut bytes = Vec::with_capacity(size as usize + 44);
    bytes.extend(b"RIFF");
    bytes.extend((size + 36).to_le_bytes());
    bytes.extend(b"WAVEfmt ");
    bytes.extend(16_u32.to_le_bytes());
    bytes.extend([1, 0, 1, 0]);
    bytes.extend(16000_u32.to_le_bytes());
    bytes.extend(32000_u32.to_le_bytes());
    bytes.extend([2, 0, 16, 0]);
    bytes.extend(b"data");
    bytes.extend(size.to_le_bytes());
    bytes.extend(pcm.iter().flat_map(|sample| sample.to_le_bytes()));
    bytes
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dtx_gap_finishes_active_speech() {
        let now = Instant::now();
        let mut vad = Vad::default();
        assert!(matches!(vad.push(&[1000; 1600], now), Some(Speech::Start)));
        assert!(vad.on_idle(now + Duration::from_millis(699)).is_none());
        let Some(Speech::Chunk(wav, true)) = vad.on_idle(now + Duration::from_millis(700)) else {
            panic!("missing utterance");
        };
        assert_eq!(wav.len(), 44 + 3200);
        assert!(vad.on_idle(now + Duration::from_secs(1)).is_none());
    }
}
