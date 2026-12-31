//! Deterministic control phrases, matched before any model is invoked so that pausing works
//! while the provider is down, rate limited or out of credits.

use ouro_core::exec::Trust;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ControlIntent {
    Pause,
    Resume,
}

/// Trust needed to flip the switch; anyone below it is treated as an ordinary message.
pub const CONTROL_MIN_TRUST: Trust = Trust::Friend;

const PAUSE: &[&str] = &[
    "/pause",
    "pause",
    "pause checking in",
    "stop checking",
    "stop checking in",
    "stop checking in on me",
    "stop checking on me",
];
const RESUME: &[&str] = &[
    "/resume",
    "resume",
    "resume checking in",
    "start checking",
    "start checking in",
    "start checking in again",
];

/// Exact phrase match, case-insensitive, ignoring surrounding punctuation and spacing. A
/// phrase inside a longer sentence is not a command.
pub fn classify(text: &str) -> Option<ControlIntent> {
    let normalized: String = text
        .trim()
        .trim_matches(|c: char| c.is_ascii_punctuation() && c != '/')
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase();
    if PAUSE.contains(&normalized.as_str()) {
        Some(ControlIntent::Pause)
    } else if RESUME.contains(&normalized.as_str()) {
        Some(ControlIntent::Resume)
    } else {
        None
    }
}

pub fn acknowledgement(intent: ControlIntent) -> &'static str {
    match intent {
        ControlIntent::Pause => {
            "Paused. I won't check in or send proactive notes until you say /resume."
        }
        ControlIntent::Resume => "Resumed. I'll pick check-ins back up.",
    }
}

/// A message that only tells the agent to wait, or to go on after it waited.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WaitWord {
    Wait,
    GoOn,
}

const WAIT: &[&str] = &[
    // English
    "stop",
    "stop it",
    "stop that",
    "stop this",
    "stop now",
    "stop everything",
    "stop there",
    "wait",
    "wait up",
    "wait a sec",
    "wait a second",
    "wait a minute",
    "wait a moment",
    "wait a bit",
    "one sec",
    "one second",
    "one moment",
    "hang on",
    "hang on a sec",
    "hang on a second",
    "hang on a minute",
    "hold on",
    "hold on a sec",
    "hold on a second",
    "hold on a minute",
    "hold up",
    "hold it",
    "hold off",
    "halt",
    // Spanish and Portuguese
    "para",
    "pará",
    "párate",
    "pare",
    "alto",
    "detente",
    "deténgase",
    "basta",
    "espera",
    "esperá",
    "espérate",
    "espere",
    "espera un momento",
    "espera un segundo",
    "un momento",
    "peraí",
    "espera aí",
    "espera um pouco",
    "um momento",
    // French
    "arrête",
    "arrete",
    "arrêtez",
    "attends",
    "attendez",
    "attends une minute",
    "un instant",
    // German
    "stopp",
    "warte",
    "warte mal",
    "warte kurz",
    "warten sie",
    "moment",
    "moment mal",
    "hör auf",
    "einen moment",
    // Italian
    "ferma",
    "fermati",
    "fermo",
    "aspetta",
    "aspetta un attimo",
    "un attimo",
    // Hebrew
    "עצור",
    "עצרי",
    "עצרו",
    "תעצור",
    "תעצרי",
    "סטופ",
    "חכה",
    "חכי",
    "תחכה",
    "תחכי",
    "רגע",
    "רגע אחד",
    "חכה רגע",
    "חכי רגע",
    "עצור רגע",
    "די",
    // Russian
    "стоп",
    "стой",
    "стойте",
    "подожди",
    "подождите",
    "погоди",
    "хватит",
    "остановись",
    // Arabic
    "توقف",
    "توقفي",
    "قف",
    "انتظر",
    "انتظري",
    "استنى",
    "لحظة",
    "وقف",
    // Chinese, Japanese and Korean
    "停",
    "停下",
    "停止",
    "停一下",
    "等等",
    "等一下",
    "等一等",
    "等下",
    "稍等",
    "住手",
    "待って",
    "待ってください",
    "ちょっと待って",
    "ちょっと待ってください",
    "ストップ",
    "止めて",
    "止まって",
    "やめて",
    "멈춰",
    "잠깐",
    "잠깐만",
    "잠깐만요",
    "기다려",
    "기다려줘",
    "그만",
    "스톱",
    // Hindi
    "रुको",
    "रुकिए",
    "रुक जाओ",
    "ठहरो",
    "एक मिनट",
];

const GO_ON: &[&str] = &[
    "carry on",
    "go on",
    "go ahead",
    "keep going",
    "continue",
    "proceed",
    "you can continue",
    "you can carry on",
    "you can go on",
    "continúa",
    "continua",
    "continúe",
    "sigue",
    "seguí",
    "adelante",
    "pode continuar",
    "vas y",
    "weiter",
    "mach weiter",
    "vai avanti",
    "תמשיך",
    "תמשיכי",
    "המשך",
    "אפשר להמשיך",
    "продолжай",
    "продолжайте",
    "أكمل",
    "اكمل",
    "تابع",
    "استمر",
    "继续",
    "続けて",
    "続けてください",
    "계속",
    "계속해",
    "계속해줘",
    "जारी रखो",
];

/// What may stand beside them and changes nothing.
const BESIDE_THEM: &[&str] = &[
    "please",
    "pls",
    "plz",
    "hey",
    "no",
    "ok",
    "okay",
    "oh",
    "actually",
    "now",
    "just",
    "por",
    "favor",
    "bitte",
    "s",
    "il",
    "te",
    "vous",
    "plaît",
    "בבקשה",
    "לא",
];

/// `word` with a letter held down, as in "waaait", typed once.
fn unstretched(word: &str) -> String {
    let letters: Vec<char> = word.chars().collect();
    let runs = letters.chunk_by(|a, b| a == b);
    runs.flat_map(|run| if run.len() > 2 { &run[..1] } else { run })
        .collect()
}

/// What `text` says when it is nothing but such words, in any case and however often. `me` is
/// what the agent is called.
pub fn wait_word(text: &str, me: &str) -> Option<WaitWord> {
    // Quoted, somebody else said it.
    let quotes = ['"', '“', '”', '„', '«', '»', '`'];
    if text.contains(quotes) || text.lines().any(|line| line.trim_start().starts_with('>')) {
        return None;
    }
    let words = |text: &str| -> Vec<String> {
        let text = text.to_lowercase();
        let words = text.split(|c: char| !c.is_alphanumeric());
        words.filter(|w| !w.is_empty()).map(unstretched).collect()
    };
    let (said, me) = (words(text), words(me));
    let only = |phrases: &[&str]| {
        let phrases: Vec<_> = phrases.iter().map(|phrase| words(phrase)).collect();
        let (mut left, mut found) = (said.as_slice(), false);
        while let Some(next) = left.first() {
            let longest = (phrases.iter().filter(|phrase| left.starts_with(phrase)))
                .map(Vec::len)
                .max();
            left = match longest {
                Some(n) => {
                    found = true;
                    &left[n..]
                }
                None if !me.is_empty() && left.starts_with(&me) => &left[me.len()..],
                None if BESIDE_THEM.contains(&next.as_str()) => &left[1..],
                None => return false,
            };
        }
        found
    };
    if only(WAIT) {
        Some(WaitWord::Wait)
    } else {
        only(GO_ON).then_some(WaitWord::GoOn)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_message_that_says_nothing_else_is_a_wait_word() {
        for text in [
            "stop",
            "STOP!!",
            "Wait.",
            "waaaait",
            "wait wait wait",
            "hang on",
            "Hold on a sec…",
            "no, stop please",
            "Pip, stop",
            "עצור",
            "רגע!",
            "¡Para!",
            "espera, por favor",
            "停停停",
            "待って",
            "Arrête !",
        ] {
            assert_eq!(wait_word(text, "pip"), Some(WaitWord::Wait), "{text}");
        }
        for text in ["> stop", "Ann wrote:\n> wait", "`go on`", "“go on”"] {
            assert_eq!(wait_word(text, "pip"), None, "{text}");
        }
        for text in ["carry on", "ok, go ahead", "Continúa", "תמשיך", "继续"] {
            assert_eq!(wait_word(text, "pip"), Some(WaitWord::GoOn), "{text}");
        }
        for text in [
            "",
            "?",
            "ok",
            "pip",
            "please",
            "wait for me",
            "stop checking in",
            "don't stop",
            "where's the bus stop?",
            "I can't wait",
            "stop at two, then carry on",
            "pause",
        ] {
            assert_eq!(wait_word(text, "pip"), None, "{text}");
        }
    }
}
