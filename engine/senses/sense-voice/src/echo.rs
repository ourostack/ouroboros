//! Keeps our own voice, coming back down the phone line, from being taken for the caller.
//!
//! A phone network returns some of what we say about 0.4 s later, and mostly while the line is
//! noisy: at the time station, its own echo control kept the quiet stretches clean. How loud it
//! is and when it comes back change from call to call, so a filter that has to learn the echo
//! misses the first word. This one learns nothing: a part of the sound no louder than our own
//! voice could return is turned down to the line's usual background, and anything louder is the
//! caller, passed on as it came. So talking over us still gets through while the echo is there.

use ouro_voice_sense::floor::{mulaw_to_pcm16, pcm16_to_mulaw};
use rustfft::num_complex::Complex32;
use rustfft::{Fft, FftPlanner};
use std::collections::VecDeque;
use std::sync::Arc;

const WINDOW: usize = 256;
/// 10 ms at 8 kHz.
const HOP: usize = 80;
/// How far what the model hears runs behind the line: 22 ms, the part of the window still open.
pub const LAG: usize = WINDOW - HOP;
const BINS: usize = WINDOW / 2 + 1;
/// When our voice may come back, in hops after Twilio played it: 340-520 ms. The echo took
/// 395-440 ms on three recorded calls (2026-12-25, #3662). Keep it narrow: at 340-1000 ms, one
/// quiet "Stop" in nine over our own voice was missed.
const RETURNS: std::ops::RangeInclusive<usize> = 34..=52;
/// The longest trip to Twilio and back we can follow, 1 s: a guess, several times a usual one.
const LONGEST_TRIP: usize = 100;
/// Names the marks that time that trip, among those that end a reply.
pub const TRIP_MARK: &str = "trip:";
/// The loudest an echo gets, as a share of our own level: -14 dB. The loudest one that cut us
/// off was about 17 dB down (2026-12-25, #3662); 3 dB is margin. An echo above this still
/// counts as the caller, as every echo did before.
const LOUDEST_ECHO: f32 = 0.2;
/// The line's background is learned from the last 1.5 s in which no echo could be heard.
const BACKGROUND_HOPS: usize = 150;

type Spectrum = [f32; BINS];

pub struct EchoGuard {
    fft: Arc<dyn Fft<f32>>,
    inverse: Arc<dyn Fft<f32>>,
    window: [f32; WINDOW],
    /// Our audio Twilio has yet to play. It plays one sample for each one the line sends us.
    queued: VecDeque<u8>,
    /// Samples the line has sent.
    clock: usize,
    /// The mark that times the trip, and when it would return if there were none.
    awaited: Option<(String, usize)>,
    /// Hops from our sending to hearing it played. Unknown until the first mark returns, which
    /// is before the first echo can.
    trip: usize,
    ours: VecDeque<f32>,
    line: VecDeque<f32>,
    /// The line as it came, and whether the filter changed anything still in the window.
    line_bytes: VecDeque<u8>,
    mixed: VecDeque<f32>,
    touched: usize,
    /// How loud our voice was in each band, newest last.
    said: VecDeque<Spectrum>,
    background: VecDeque<Spectrum>,
    pending: Vec<u8>,
    out: VecDeque<u8>,
}

impl Default for EchoGuard {
    fn default() -> Self {
        let mut planner = FftPlanner::new();
        let hann = |i: usize| (std::f32::consts::PI * i as f32 / WINDOW as f32).sin();
        Self {
            fft: planner.plan_fft_forward(WINDOW),
            inverse: planner.plan_fft_inverse(WINDOW),
            window: std::array::from_fn(hann),
            queued: VecDeque::new(),
            clock: 0,
            awaited: None,
            trip: 0,
            ours: VecDeque::from([0.0; WINDOW]),
            line: VecDeque::from([0.0; WINDOW]),
            line_bytes: VecDeque::from([pcm16_to_mulaw(0); WINDOW]),
            mixed: VecDeque::from([0.0; WINDOW]),
            touched: 0,
            said: VecDeque::new(),
            background: VecDeque::new(),
            pending: Vec::new(),
            out: VecDeque::new(),
        }
    }
}

impl EchoGuard {
    /// We sent the caller this mu-law audio. When it starts a stretch of speech, names the mark
    /// to send after it: its return says how long the trip is.
    pub fn said(&mut self, mulaw: &[u8]) -> Option<String> {
        let starts = self.queued.is_empty() && self.awaited.is_none();
        self.queued.extend(mulaw);
        starts.then(|| {
            let name = format!("{TRIP_MARK}{}", self.clock);
            self.awaited = Some((name.clone(), self.clock + mulaw.len()));
            name
        })
    }

    /// Twilio played everything before the mark `name`. Returns the trip it timed, in ms.
    pub fn played(&mut self, name: &str) -> Option<usize> {
        let (_, due) = self.awaited.take_if(|(awaited, _)| awaited == name)?;
        self.trip = (self.clock.saturating_sub(due) / HOP).min(LONGEST_TRIP);
        Some(self.trip * 10)
    }

    /// How many bytes of ours Twilio has yet to play.
    pub fn unplayed(&self) -> usize {
        self.queued.len()
    }

    /// Twilio dropped what it had not played yet, and returns its marks early.
    pub fn cleared(&mut self) {
        self.queued.clear();
        self.awaited = None;
    }

    /// The line's next mu-law audio, without our echo: as many bytes as came in, [`LAG`] behind.
    pub fn hear(&mut self, mulaw: &[u8]) -> Vec<u8> {
        self.pending.extend(mulaw);
        while self.pending.len() >= HOP {
            let hop: Vec<u8> = self.pending.drain(..HOP).collect();
            self.step(&hop);
        }
        // Twilio sends whole hops; an odd frame waits for its rest.
        self.out.drain(..self.out.len().min(mulaw.len())).collect()
    }

    fn step(&mut self, hop: &[u8]) {
        self.clock += HOP;
        for &byte in hop {
            let ours = self.queued.pop_front().map_or(0, mulaw_to_pcm16);
            self.ours.push_back(f32::from(ours));
            self.line.push_back(f32::from(mulaw_to_pcm16(byte)));
            self.line_bytes.push_back(byte);
            self.mixed.push_back(0.0);
        }
        for buffer in [&mut self.ours, &mut self.line, &mut self.mixed] {
            buffer.drain(..HOP);
        }
        self.line_bytes.drain(..HOP);

        let ours = self.spectrum(&self.ours);
        self.said.push_back(std::array::from_fn(|i| ours[i].norm()));
        if self.said.len() > LONGEST_TRIP + RETURNS.end() + 1 {
            self.said.pop_front();
        }
        let mut line = self.spectrum(&self.line);
        let heard: Spectrum = std::array::from_fn(|i| line[i].norm());
        let echo = self.loudest_echo();
        self.touched = self.touched.saturating_sub(1);
        // About -65 dB, far under any phone line's own noise: no echo to hear.
        if echo.iter().all(|&e| e < 300.0) {
            self.background.push_back(heard);
            if self.background.len() > BACKGROUND_HOPS {
                self.background.pop_front();
            }
        } else {
            self.touched = WINDOW.div_ceil(HOP);
            for i in 0..BINS {
                let usual = self.usual_background(i);
                if echo[i] > usual * 0.2 && heard[i] < usual * 1.4 + echo[i] {
                    let gain = (usual / heard[i].max(1.0)).min(1.0);
                    line[i] *= gain;
                    if i > 0 && i < WINDOW / 2 {
                        line[WINDOW - i] *= gain;
                    }
                }
            }
        }
        self.inverse.process(&mut line);
        for (i, sample) in line.iter().enumerate() {
            self.mixed[i] += sample.re * self.window[i] / WINDOW as f32;
        }
        // The first hop of the window is finished: nothing later overlaps it.
        for i in 0..HOP {
            let byte = if self.touched == 0 {
                self.line_bytes[i]
            } else {
                let overlap: f32 = (i..WINDOW)
                    .step_by(HOP)
                    .map(|j| self.window[j] * self.window[j])
                    .sum();
                pcm16_to_mulaw((self.mixed[i] / overlap) as i16)
            };
            self.out.push_back(byte);
        }
    }

    fn spectrum(&self, samples: &VecDeque<f32>) -> Vec<Complex32> {
        let mut bins: Vec<Complex32> = samples
            .iter()
            .zip(&self.window)
            .map(|(s, w)| Complex32::new(s * w, 0.0))
            .collect();
        self.fft.process(&mut bins);
        bins
    }

    /// The most each band could hold of our voice coming back now, neighbours included.
    fn loudest_echo(&self) -> Spectrum {
        let mut loudest = [0.0f32; BINS];
        let window = RETURNS.count();
        let before = self.trip + RETURNS.start();
        for said in self.said.iter().rev().skip(before).take(window) {
            for (i, most) in loudest.iter_mut().enumerate() {
                for near in &said[i.saturating_sub(1)..(i + 2).min(BINS)] {
                    *most = most.max(near * LOUDEST_ECHO);
                }
            }
        }
        loudest
    }

    fn usual_background(&self, bin: usize) -> f32 {
        let mut levels: Vec<f32> = self.background.iter().step_by(3).map(|b| b[bin]).collect();
        levels.sort_by(f32::total_cmp);
        levels.get(levels.len() * 4 / 5).copied().unwrap_or(0.0)
    }
}
