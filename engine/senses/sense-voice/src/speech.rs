//! What a speech model is asked to say, and what it says on its way to a phone: 24 kHz 16-bit PCM
//! in, 8 kHz mu-law out.

use ouro_voice_sense::floor::{mulaw_to_pcm16, pcm16_to_mulaw};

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

/// Never ends a sentence, for all its full stop.
const LEADS_ON: &str = " approx e.g i.e vs Mr Mrs Ms ";
/// Leads on to a number.
const DATED: &str = " Jan Feb Mar Apr Jun Jul Aug Sep Sept Oct Nov Dec Mon Tue Tues Wed Thu Thur \
    Thurs Fri Sat Sun ";
/// Leads on to a word in lowercase.
const SHORT: &str = " St Ave Rd Dr Jr Sr Inc Ltd Co etc ";

/// The loudness that is a voice. 80 answers to "No." and "Sorry." were under 60 throughout when
/// silent and reached 2,900 when not. Chosen by the agent on issue 3862 on 2026-12-28.
const VOICE: f32 = 500.0;

/// Whether there is a voice in this phone audio.
pub fn has_voice(mulaw: &[u8]) -> bool {
    let squares: f32 = mulaw
        .iter()
        .map(|&b| f32::from(mulaw_to_pcm16(b)).powi(2))
        .sum();
    squares > VOICE.powi(2) * mulaw.len() as f32
}

/// A reply's sentences, in order, each to be asked for alone. `gpt-4o-mini-tts` leaves off the last
/// of several: in 24 of 50 whole replies of about five, and a short one in 3 to 33 of 40 after a
/// single other (issue 3862, Azure, 2026-12-28). Where it's unclear whether one ends, it does:
/// a pause in the wrong place costs the caller less than a lost sentence.
pub fn sentences(reply: &str) -> Vec<&str> {
    let mut found = Vec::new();
    let mut start = 0;
    // Some agents start sentences in lowercase, and then it says nothing about where one ends.
    let first = reply.chars().find(|c| c.is_alphabetic());
    let cased = first.is_some_and(char::is_uppercase);
    let listed = |n: usize| reply.split_whitespace().any(|w| w == format!("{n}."));
    let mut chars = reply.char_indices().peekable();
    while let Some((at, c)) = chars.next() {
        let mut end = at + c.len_utf8();
        let wide = matches!(c, '。' | '！' | '？' | '।' | '؟' | '۔');
        if !wide && !matches!(c, '.' | '!' | '?' | '…' | '\n') {
            continue;
        }
        while let Some((i, more)) =
            chars.next_if(|(_, next)| ".!?…。！？۔\"')]”’»」』*_~".contains(*next))
        {
            end = i + more.len_utf8();
        }
        let sentence = &reply[start..end];
        let rest = &reply[end..];
        let ends = c == '\n'
            || wide
            // An emoji may come straight after the mark.
            || rest.starts_with(|c: char| !c.is_alphanumeric() && !c.is_ascii_punctuation())
                && !goes_on(sentence, rest, cased, listed);
        // A line of dashes goes with what follows.
        if ends && sentence.contains(char::is_alphanumeric) {
            found.push(sentence.trim());
            start = end;
        }
    }
    let rest = reply[start..].trim();
    if found.is_empty() || rest.contains(char::is_alphanumeric) {
        found.push(rest);
    }
    found
}

/// Whether a sentence surely goes on after the mark that `before` ends with.
fn goes_on(before: &str, after: &str, cased: bool, listed: impl Fn(usize) -> bool) -> bool {
    let next = after.trim_start().chars().next();
    let lowercase = cased && next.is_some_and(char::is_lowercase);
    let Some(words) = before.strip_suffix('.') else {
        // `"Are you coming?" she asked.`
        return lowercase && before.ends_with(['"', '”', '’', '»', ')']);
    };
    let mut words = words
        .split_whitespace()
        .map(|w| w.trim_start_matches(|c: char| !c.is_alphanumeric()));
    let word = words.next_back().unwrap_or_default();
    let previous = words.next_back();
    // A list's "2." belongs to what it numbers.
    if let Ok(n) = word.parse::<usize>() {
        return previous.is_none() && listed(1) && listed(if n == 1 { 2 } else { n.max(1) - 1 });
    }
    let digit = next.is_some_and(char::is_numeric);
    let one_of = |list: &str| list.contains(&format!(" {word} "));
    // "Ask Dr. Lee", but not "It's at 12 Oak Dr."
    let a_name = |w: &str| !w.starts_with(char::is_lowercase);
    let doctor = word == "Dr" && !(previous.is_some_and(a_name) && words.next_back().is_some());
    one_of(LEADS_ON)
        || doctor
        || digit && (one_of(DATED) || word == "No" && previous.is_some())
        // "p.m.", "U.S." and "J." too.
        || lowercase
            && (one_of(SHORT)
                || one_of(DATED)
                || word.split('.').all(|part| part.chars().count() == 1))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_reply_is_split_where_its_sentences_end() {
        for (reply, expected) in [
            ("Goodbye.", vec!["Goodbye."]),
            (
                "No. Sorry. I can't do that today. Shall I ask again tomorrow?  Bye",
                vec![
                    "No.",
                    "Sorry.",
                    "I can't do that today.",
                    "Shall I ask again tomorrow?",
                    "Bye",
                ],
            ),
            (
                "Dr. Lee is on Main St. at 4.30 p.m. on Monday. Shall I book it for you?",
                vec![
                    "Dr. Lee is on Main St. at 4.30 p.m. on Monday.",
                    "Shall I book it for you?",
                ],
            ),
            (
                "You want bus No. 5, e.g. the blue one... Is that really all of it?!",
                vec![
                    "You want bus No. 5, e.g. the blue one...",
                    "Is that really all of it?!",
                ],
            ),
            (
                "Then she said \"Wait for me!\" So I did, for an hour (or two.) Shall I go?",
                vec![
                    "Then she said \"Wait for me!\"",
                    "So I did, for an hour (or two.)",
                    "Shall I go?",
                ],
            ),
            (
                "Two things:\n1. Milk\n2. Bread\n",
                vec!["Two things:", "1. Milk", "2. Bread"],
            ),
            (
                "火车四点半从第二站台开出，请带上蓝色的车票。要我现在帮你预订吗？",
                vec![
                    "火车四点半从第二站台开出，请带上蓝色的车票。",
                    "要我现在帮你预订吗？",
                ],
            ),
            (
                "It's all at example.com and it's free",
                vec!["It's all at example.com and it's free"],
            ),
            (
                "it leaves at half past 4.30. bring the blue ticket... or the red one. ok?",
                vec![
                    "it leaves at half past 4.30.",
                    "bring the blue ticket...",
                    "or the red one.",
                    "ok?",
                ],
            ),
            (
                "It's on Mon. 5 Jan. at 4.30 p.m. in town. She asked \"Are you coming?\" and left.",
                vec![
                    "It's on Mon. 5 Jan. at 4.30 p.m. in town.",
                    "She asked \"Are you coming?\" and left.",
                ],
            ),
            (
                "It leaves at 4.30 p.m. Shall I book it? Enjoy the sun. Bye.",
                vec![
                    "It leaves at 4.30 p.m.",
                    "Shall I book it?",
                    "Enjoy the sun.",
                    "Bye.",
                ],
            ),
            (
                "it leaves at 4.30 p.m. shall i book it?",
                vec!["it leaves at 4.30 p.m.", "shall i book it?"],
            ),
            (
                "Here is your code. 4921. Got it? It leaves at 5. The next is at 6. Bye.",
                vec![
                    "Here is your code.",
                    "4921.",
                    "Got it?",
                    "It leaves at 5.",
                    "The next is at 6.",
                    "Bye.",
                ],
            ),
            (
                "You can have 1. Tuesday at four, 2. Wednesday at five. Which one?",
                vec![
                    "You can have 1.",
                    "Tuesday at four, 2.",
                    "Wednesday at five.",
                    "Which one?",
                ],
            ),
            (
                "Here is the plan for today:\n--------------------\nThe bus leaves at four.",
                vec![
                    "Here is the plan for today:",
                    "--------------------\nThe bus leaves at four.",
                ],
            ),
            (
                "1. Four o'clock\n2. Five o'clock\nI'd take number 2. Shall I book it?",
                vec![
                    "1. Four o'clock",
                    "2. Five o'clock",
                    "I'd take number 2.",
                    "Shall I book it?",
                ],
            ),
            (
                "**It's booked.** Shall I text you? Done!👍 Anything else?",
                vec![
                    "**It's booked.**",
                    "Shall I text you?",
                    "Done!",
                    "👍 Anything else?",
                ],
            ),
            (
                "Ask Dr. Lee. It's at 12 Oak Dr. Shall I book it? The delay is 40 ms. That's fine.",
                vec![
                    "Ask Dr. Lee.",
                    "It's at 12 Oak Dr.",
                    "Shall I book it?",
                    "The delay is 40 ms.",
                    "That's fine.",
                ],
            ),
            (
                "i asked Sam at 4.30 p.m. want me to book it?",
                vec!["i asked Sam at 4.30 p.m.", "want me to book it?"],
            ),
            (
                "I checked with Sam... want me to book it?",
                vec!["I checked with Sam...", "want me to book it?"],
            ),
            (
                "No. 7 is the first. I'd go at 5 p.m. 20 of us can. Enjoy the sun. 5 days are left.",
                vec![
                    "No.",
                    "7 is the first.",
                    "I'd go at 5 p.m.",
                    "20 of us can.",
                    "Enjoy the sun.",
                    "5 days are left.",
                ],
            ),
            (
                "بس ساڑھے چار بجے چلتی ہے۔ کیا میں ٹکٹ لے لوں؟",
                vec!["بس ساڑھے چار بجے چلتی ہے۔", "کیا میں ٹکٹ لے لوں؟"],
            ),
            (
                "That is the last of them. ...",
                vec!["That is the last of them."],
            ),
            ("", vec![""]),
        ] {
            assert_eq!(sentences(reply), expected, "{reply:?}");
        }
    }
}
