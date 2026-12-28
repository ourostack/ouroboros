//! What a speech model says, on its way to a phone: 24 kHz 16-bit PCM in, 8 kHz mu-law out.

use ouro_voice_sense::floor::pcm16_to_mulaw;

/// The phone line carries every third sample.
const KEEP_EVERY: usize = 3;
/// Enough to silence what is above 5 kHz, which would otherwise fold back into speech as noise.
const TAPS: usize = 63;
/// Speech passes to here; the phone line itself stops at 3.4 kHz.
const CUTOFF_HZ: f32 = 3_600.0;
const SPEECH_HZ: f32 = 24_000.0;

/// Turns one reply's PCM, in pieces of any size, into what the phone line plays.
pub struct ToPhone {
    taps: Vec<f32>,
    samples: Vec<f32>,
    /// The first byte of a sample whose second is in the next piece.
    half: Option<u8>,
}

impl Default for ToPhone {
    fn default() -> Self {
        let middle = (TAPS / 2) as f32;
        let turn = std::f32::consts::TAU;
        let mut taps: Vec<f32> = (0..TAPS)
            .map(|i| {
                let from_middle = i as f32 - middle;
                let ideal = if from_middle == 0.0 {
                    2.0 * CUTOFF_HZ / SPEECH_HZ
                } else {
                    (turn * CUTOFF_HZ / SPEECH_HZ * from_middle).sin() / (turn / 2.0 * from_middle)
                };
                ideal * (0.54 - 0.46 * (turn * i as f32 / (TAPS - 1) as f32).cos())
            })
            .collect();
        let gain: f32 = taps.iter().sum();
        taps.iter_mut().for_each(|t| *t /= gain);
        Self {
            taps,
            samples: vec![0.0; TAPS / 2],
            half: None,
        }
    }
}

impl ToPhone {
    pub fn feed(&mut self, pcm: &[u8]) -> Vec<u8> {
        for &byte in pcm {
            match self.half.take() {
                None => self.half = Some(byte),
                Some(low) => self
                    .samples
                    .push(f32::from(i16::from_le_bytes([low, byte]))),
            }
        }
        let mut mulaw = Vec::with_capacity(self.samples.len() / KEEP_EVERY);
        let mut at = 0;
        while at + TAPS <= self.samples.len() {
            let heard: f32 = self.samples[at..at + TAPS]
                .iter()
                .zip(&self.taps)
                .map(|(sample, tap)| sample * tap)
                .sum();
            mulaw.push(pcm16_to_mulaw(heard.round() as i16));
            at += KEEP_EVERY;
        }
        self.samples.drain(..at);
        mulaw
    }

    /// The reply's last few samples, once no more is coming.
    pub fn finish(&mut self) -> Vec<u8> {
        self.half = None;
        self.feed(&[0; TAPS / 2 * 2])
    }
}
