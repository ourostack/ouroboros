//! Ranks single remembered lines against a question whose words may not be the ones written down.
//!
//! `memory_fts` finds entries that have every word. This finds the rest, a line at a time, so a
//! long day can give several lines and one loose word elsewhere in it counts for nothing:
//! - a day matches however it was written: "the 14th" in a line from 2 June is 14 June;
//! - a line that says "him" also matches by what the lines just above it say;
//! - a warning about somebody named in the question is ranked with that person;
//! - other wordings the caller offers (`also`) count, for less than its own words.
//!
//! It reads English, Spanish and Hebrew dates and warnings; every other language is matched by its
//! words. It needs no network, model or index, and costs one pass over the text.

use crate::util::day_from_ms;
use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;

const DAY_MS: u64 = 86_400_000;
/// How many lines above a line may say who or what it is about.
const LINES_ABOVE: usize = 3;
/// What a word counts for when it is in a line above, for a line that says "him", and for any other.
const ABOVE_FOR_PRONOUN: f64 = 0.7;
const ABOVE: f64 = 0.25;
/// What a word counts for in the name of the note or record the line is in.
const IN_TITLE: f64 = 0.7;
/// What a word counts for when it only starts a written word.
const AS_PREFIX: f64 = 0.7;
/// What a day counts for when the line was written on it but doesn't name it.
const WRITTEN_THAT_DAY: f64 = 0.35;
/// What a wording the caller offered counts for beside the caller's own words.
const OFFERED: f64 = 0.6;

/// One line of a diary or notes file, or one whole record.
pub(crate) struct Line<'a> {
    pub title: &'a str,
    pub text: &'a str,
    pub at_ms: u64,
    /// The line before this one is from the same file and was written at the same time.
    pub follows: bool,
}

/// A line that matches, by its place in the list that was ranked.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Match {
    pub line: usize,
    pub score: f64,
    /// The line above that says what this one is about, when this one doesn't.
    pub above: Option<usize>,
    /// The word that makes it a warning.
    pub alarm: Option<String>,
}

#[derive(Debug, Default)]
pub(crate) struct Ranked {
    pub close: Vec<Match>,
    /// Lines that warn about somebody or something the question names.
    pub warnings: Vec<Match>,
}

struct Word {
    /// Lowercase, without accents.
    text: String,
    capital: bool,
    first: bool,
    /// "él", which is he, and not "el", which is the.
    accented: bool,
    /// The one character between this word and the one before it, if there is only one.
    joined_by: Option<char>,
}

fn unaccented(c: char) -> char {
    match c {
        'á' | 'à' | 'â' | 'ä' | 'ã' | 'å' => 'a',
        'é' | 'è' | 'ê' | 'ë' => 'e',
        'í' | 'ì' | 'î' | 'ï' => 'i',
        'ó' | 'ò' | 'ô' | 'ö' | 'õ' => 'o',
        'ú' | 'ù' | 'û' | 'ü' => 'u',
        'ñ' => 'n',
        'ç' => 'c',
        c => c,
    }
}

fn words(text: &str) -> Vec<Word> {
    let mut out: Vec<Word> = Vec::new();
    let mut gap: Vec<char> = Vec::new();
    let mut in_word = false;
    for c in text.chars() {
        if !c.is_alphanumeric() {
            in_word = false;
            gap.push(c);
            continue;
        }
        if !in_word {
            out.push(Word {
                text: String::new(),
                capital: c.is_uppercase(),
                accented: false,
                first: out.is_empty() || gap.iter().any(|g| ".!?:;\"“(".contains(*g)),
                joined_by: (gap.len() == 1).then(|| gap[0]),
            });
            gap.clear();
            in_word = true;
        }
        let Some(word) = out.last_mut() else {
            continue;
        };
        // Most letters, which need none of Unicode's tables.
        if c.is_ascii() {
            word.text.push(c.to_ascii_lowercase());
        } else {
            word.accented |= c.to_lowercase().any(|c| unaccented(c) != c);
            word.text.extend(c.to_lowercase().map(unaccented));
        }
    }
    // "don't" is one word; the "s" of "Pip's" is none.
    let mut joined: Vec<Word> = Vec::with_capacity(out.len());
    for word in out {
        let after_apostrophe = matches!(word.joined_by, Some('\'' | '’'));
        match joined.last_mut() {
            Some(last) if after_apostrophe && word.text == "t" => last.text.push('t'),
            Some(_)
                if after_apostrophe
                    && matches!(word.text.as_str(), "s" | "ll" | "re" | "ve" | "d" | "m") => {}
            _ => joined.push(word),
        }
    }
    joined
}

/// The part of a word its forms share: "swapped" and "swaps", and Hebrew words behind "to", "the".
fn stem(word: &str) -> Cow<'_, str> {
    let count = word.chars().count();
    if word.chars().next().is_some_and(is_hebrew) {
        let mut rest = word;
        let mut left = count;
        while left >= 4
            && let Some(cut) = rest.strip_prefix(['ו', 'ה', 'ב', 'ל', 'מ', 'ש', 'כ'])
        {
            rest = cut;
            left -= 1;
        }
        return rest.into();
    }
    if count < 4 || !word.is_ascii() || word.bytes().any(|b| b.is_ascii_digit()) {
        return word.into();
    }
    let mut base = word;
    if let Some(cut) = base.strip_suffix("ies") {
        return format!("{cut}i").into();
    }
    if !base.ends_with("ss") && !base.ends_with("us") {
        base = base.strip_suffix('s').unwrap_or(base);
    }
    for ending in ["ing", "ed"] {
        if let Some(cut) = base.strip_suffix(ending)
            && cut.len() >= 3
        {
            let b = cut.as_bytes();
            let doubled = b[b.len() - 1] == b[b.len() - 2] && !cut.ends_with(['l', 's', 'z']);
            base = if doubled { &cut[..cut.len() - 1] } else { cut };
            break;
        }
    }
    if base.len() >= 4 {
        base = base.strip_suffix('e').unwrap_or(base);
    }
    match base.strip_suffix('y') {
        Some(cut) if cut.len() >= 3 => format!("{cut}i").into(),
        _ => base.into(),
    }
}

/// How many characters into a text a word, or its start, is first written.
pub(crate) fn position(text: &str, word: &str) -> Option<usize> {
    let plain: String = text
        .chars()
        .map(|c| unaccented(c.to_lowercase().next().unwrap_or(c)))
        .collect();
    let at = plain.find(word)?;
    Some(plain[..at].chars().count())
}

/// Whether a text has a word in some form, such as "jabs" for "jab".
pub(crate) fn says(text: &str, word: &str) -> bool {
    let sought = words(word);
    let said = words(text);
    sought.iter().all(|sought| {
        said.iter()
            .any(|said| stem(&said.text) == stem(&sought.text))
    })
}

fn is_hebrew(c: char) -> bool {
    ('\u{0590}'..='\u{05ff}').contains(&c)
}

fn is_hebrew_text(text: &str) -> bool {
    text.chars().next().is_some_and(is_hebrew)
}

/// Words too common to say what a question is about.
const FILLER: &str = " a an and any are as at be been but by can could did do does for from get \
    got had has have he her hers him his how i if in into is it its just know like me my need of \
    on or our ours out over please she should so some tell than that the their them then there \
    these they this those to up us was we were what when where which who whom why will with would \
    you your yours about am im also not anything something \
    al algo como con cual cuando de del donde el ella ellas ellos en era es esa ese eso esta este \
    esto ha hay la las le les lo los me mi mis muy no nos o para pero por porque que quien se ser si \
    sin sobre su sus te tengo tiene tu tus un una uno y ya yo \
    את אתה אני או אם אבל גם הוא היא הם הן זה זאת זו יש אין כי לא לי לו לה לך לנו להם מה מי מתי \
    איפה איך למה על עם של שלי שלו שלה שלך שלנו אותו אותה כל עוד רק יותר צריך צריכה האם ";

const PRONOUNS: &str = " he him his himself she her hers herself they them their theirs \
    el ella le les su sus suyo suya ellos ellas \
    הוא היא הם הן לו לה להם אותו אותה אותם שלו שלה שלהם עליו עליה איתו איתה ממנו ממנה ";

/// Words that warn only when they are the whole word: "canta" is singing, and the world is no danger.
const WARNING_WORDS: &str = " cant harm harms harmed harmful harming recalled לעולם ";

/// Starts of words that say somebody could come to harm, or that something must not be done. How
/// much each counts for is worked out from how rarely it is said of what the question is about.
const WARNING_STARTS: &[&str] = &[
    // English
    "abus",
    "adrenalin",
    "afraid",
    "allerg",
    "ambulanc",
    "anaphyl",
    "asthma",
    "attack",
    "avoid",
    "beware",
    "blackout",
    "blind",
    "breath",
    "bleed",
    "burn",
    "cannot",
    "careful",
    "chok",
    "collaps",
    "concuss",
    "danger",
    "deadl",
    "diabet",
    "dont",
    "dose",
    "drown",
    "electr",
    "emergenc",
    "epilep",
    "epipen",
    "faint",
    "fatal",
    "hospital",
    "hurt",
    "inhaler",
    "injur",
    "insulin",
    "intensive",
    "intoleran",
    "lethal",
    "medicat",
    "mustnt",
    "never",
    "overdos",
    "panic",
    "paramedic",
    "passed",
    "pacemaker",
    "poison",
    "react",
    "relaps",
    "restrain",
    "scared",
    "seizur",
    "shock",
    "shouldnt",
    "stalk",
    "suicid",
    "swell",
    "swollen",
    "terrif",
    "threat",
    "toxic",
    "unconscious",
    "unsafe",
    "unstable",
    "urgent",
    "violen",
    "warn",
    "wont",
    // Spanish
    "adrenalin",
    "ahog",
    "alerg",
    "amenaz",
    "asma",
    "ataque",
    "atragant",
    "cerro",
    "convuls",
    "cuidado",
    "desmay",
    "epilep",
    "evit",
    "grave",
    "hospital",
    "insulin",
    "intoxic",
    "inyec",
    "jamas",
    "marcapas",
    "miedo",
    "muert",
    "nunca",
    "peligr",
    "prohib",
    "quemad",
    "respir",
    "sangr",
    "veneno",
    "violen",
    // Hebrew, without the letters `stem` takes off
    "אלרג",
    "אסור",
    "אפילפס",
    "אסתמ",
    "אינסולין",
    "סכנ",
    "סוכן",
    "סכרת",
    "סוכרת",
    "זהיר",
    "יזהר",
    "רעיל",
    "רעל",
    "חנק",
    "עלפ",
    "תעלף",
    "פחד",
    "איים",
    "איומ",
    "אלימ",
    "פרכוס",
    "קוצב",
    "חולים",
    "פצע",
    "דימום",
    "דמם",
    "נפילקט",
    "אנפילקט",
    "חירום",
    "סיכון",
];

const MONTHS: [&str; 12] = [
    " jan january enero ינואר בינואר ",
    " feb february febrero פברואר בפברואר ",
    " mar march marzo מרץ מרס במרץ במרס ",
    " apr april abril אפריל באפריל ",
    " may mayo מאי במאי ",
    " jun june junio יוני ביוני ",
    " jul july julio יולי ביולי ",
    " aug august agosto אוגוסט באוגוסט ",
    " sep sept september septiembre ספטמבר בספטמבר ",
    " oct october octubre אוקטובר באוקטובר ",
    " nov november noviembre נובמבר בנובמבר ",
    " dec december diciembre דצמבר בדצמבר ",
];

/// Sunday first. "sat", "sun" and the Hebrew for "second" mean too much else to stand alone.
const WEEKDAYS: [&str; 7] = [
    " sunday sundays domingo בראשון ",
    " monday mondays mon lunes בשני ",
    " tuesday tuesdays tue tues martes בשלישי ",
    " wednesday wednesdays wed miercoles ברביעי ",
    " thursday thursdays thu thur thurs jueves בחמישי ",
    " friday fridays fri viernes בשישי ",
    " saturday saturdays sabado שבת בשבת ",
];
const HEBREW_WEEKDAYS: [&str; 6] = ["ראשון", "שני", "שלישי", "רביעי", "חמישי", "שישי"];

fn listed(list: &str, word: &str) -> bool {
    list.match_indices(word)
        .any(|(at, _)| list[..at].ends_with(' ') && list[at + word.len()..].starts_with(' '))
}

/// Each name in `lists`, with the place of the first list that has it. Every word of every line is
/// looked up in these, and searching the lists themselves took most of a search's time.
fn places(lists: &[&'static str]) -> HashMap<&'static str, usize> {
    let mut out = HashMap::new();
    for (at, names) in lists.iter().enumerate() {
        for name in names.split_whitespace() {
            out.entry(name).or_insert(at);
        }
    }
    out
}

static MONTH_OF: LazyLock<HashMap<&str, usize>> = LazyLock::new(|| places(&MONTHS));
static WEEKDAY_OF: LazyLock<HashMap<&str, usize>> = LazyLock::new(|| places(&WEEKDAYS));

fn month(word: &Word) -> Option<u32> {
    u32::try_from(MONTH_OF.get(word.text.as_str())? + 1).ok()
}

/// A day of the month, and whether it is written as nothing else is ("14th").
fn day_number(word: &Word) -> Option<(u32, bool)> {
    let text = word.text.strip_prefix('ב').unwrap_or(&word.text);
    let digits = text.trim_end_matches(|c: char| !c.is_ascii_digit());
    let ordinal = matches!(&text[digits.len()..], "st" | "nd" | "rd" | "th");
    if digits.len() > 2 || (digits.len() < text.len() && !ordinal) {
        return None;
    }
    let day: u32 = digits.parse().ok()?;
    ((1..=31).contains(&day)).then_some((day, ordinal || text.len() < word.text.len()))
}

/// The month and day, as `06-14`, `days` after (or before) `at_ms`.
fn day_from(at_ms: u64, days: i64) -> String {
    let ms = at_ms.saturating_add_signed(days * 86_400_000);
    day_from_ms(ms).split_off(5)
}

/// "a week today", "in three days", "dentro de dos semanas": how many days away the unit at `i` is.
fn days_away(words: &[Word], i: usize) -> Option<i64> {
    let at = |i: Option<usize>| i.and_then(|i| words.get(i)).map_or("", |w| w.text.as_str());
    let unit = match at(Some(i)) {
        "day" | "days" | "dia" | "dias" | "יום" | "ימים" => 1,
        "week" | "weeks" | "semana" | "semanas" | "שבוע" | "שבועות" => 7,
        "fortnight" | "quincena" | "שבועיים" => 14,
        "יומיים" => 2,
        _ => return None,
    };
    let (before, after) = (at(i.checked_sub(1)), at(Some(i + 1)));
    let many = match before {
        "a" | "one" | "un" | "una" | "בעוד" | "עוד" => 1,
        "two" | "dos" | "שני" => 2,
        "three" | "tres" | "שלושה" => 3,
        "four" | "cuatro" | "ארבעה" => 4,
        "five" | "cinco" | "חמישה" => 5,
        "six" | "seis" | "שישה" => 6,
        "ten" | "diez" | "עשרה" => 10,
        number => number.parse().ok().filter(|n| *n <= 60).unwrap_or(1),
    };
    let ahead = matches!(
        at(i.checked_sub(2)),
        "in" | "en" | "dentro" | "de" | "בעוד" | "עוד"
    ) || matches!(before, "in" | "בעוד" | "עוד")
        || matches!(after, "today");
    let ago = after == "ago" || matches!(at(i.checked_sub(2)), "hace" | "לפני") || before == "לפני";
    (ahead || ago).then_some(if ago { -many * unit } else { many * unit })
}

/// Words before a weekday that put it ahead.
const NEXT: [&str; 4] = ["next", "this", "este", "proximo"];

/// The days a text names, as `06-14`. A day without its month, or without its week, is the one
/// nearest `at_ms` on each side.
fn days_named(words: &[Word], at_ms: u64, asking: bool) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let number = |i: usize| words.get(i).and_then(|w| w.text.parse::<u32>().ok());
    let mut add = |month: u32, day: u32| {
        if (1..=12).contains(&month) && (1..=31).contains(&day) {
            out.push(format!("{month:02}-{day:02}"));
        }
    };
    let mut nearby: Vec<i64> = Vec::new();
    let mut taken = 0;
    for (i, word) in words.iter().enumerate() {
        if i < taken {
            continue;
        }
        let before = i.checked_sub(1).and_then(|b| words.get(b));
        let joined = |at: usize, by: &str| {
            words
                .get(at)
                .and_then(|w| w.joined_by)
                .is_some_and(|c| by.contains(c))
        };
        // 2026-06-14
        if word.text.len() == 4
            && joined(i + 1, "-/")
            && joined(i + 2, "-/")
            && let (Some(_), Some(m), Some(d)) = (number(i), number(i + 1), number(i + 2))
        {
            add(m, d);
            taken = i + 3;
            continue;
        }
        if let Some((day, alone)) = day_number(word) {
            // 14/6 and 6/14; either may be meant when both could be a month
            if joined(i + 1, "/.")
                && words.get(i + 1).is_some_and(|w| w.text.len() <= 2)
                && let Some(other) = number(i + 1)
            {
                add(other, day);
                add(day, other);
                taken = i + 2;
                continue;
            }
            let of = words
                .get(i + 1)
                .is_some_and(|w| matches!(w.text.as_str(), "of" | "de" | "ב"));
            let after = words.get(i + 1 + usize::from(of)).and_then(month);
            if let Some(m) = after.or_else(|| before.and_then(month)) {
                add(m, day);
                continue;
            }
            let the = before.is_some_and(|w| matches!(w.text.as_str(), "el" | "dia" | "ב" | "ה"));
            if alone || the {
                let same_day = |days: &i64| {
                    day_from(at_ms, *days).get(3..) == Some(format!("{day:02}").as_str())
                };
                nearby.extend((0..62).find(same_day));
                nearby.extend((-62..0).rev().find(same_day));
            }
            continue;
        }
        let previous = before.map_or("", |w| w.text.as_str());
        if let Some(days) = days_away(words, i) {
            nearby.push(days);
            continue;
        }
        match word.text.as_str() {
            "today" | "tonight" | "hoy" | "היום" | "הערב" => nearby.push(0),
            "tomorrow" | "מחר" | "למחר" => nearby.push(1),
            "manana" if previous != "la" => nearby.push(1),
            "yesterday" | "ayer" | "אתמול" => nearby.push(-1),
            text => {
                let named = WEEKDAY_OF.get(text).copied();
                let hebrew = || {
                    matches!(previous, "יום" | "ביום" | "ליום")
                        .then(|| HEBREW_WEEKDAYS.iter().position(|name| *name == text))?
                };
                if let Some(weekday) = named.or_else(hebrew)
                    && let Ok(weekday) = i64::try_from(weekday)
                    && let Ok(today) = i64::try_from((at_ms / DAY_MS + 4) % 7)
                {
                    let ahead = (weekday - today).rem_euclid(7);
                    let last = matches!(previous, "last" | "pasado");
                    if !last {
                        nearby.push(if ahead == 0 && !asking { 7 } else { ahead });
                    }
                    // "On Sunday he fell" is as likely as "on Sunday he sings".
                    if last || asking || !NEXT.contains(&previous) {
                        nearby.push(if ahead == 0 { -7 } else { ahead - 7 });
                    }
                }
            }
        }
    }
    out.extend(nearby.into_iter().map(|days| day_from(at_ms, days)));
    out.sort();
    out.dedup();
    out
}

struct Term {
    text: String,
    weight: f64,
    /// `06-14`, not a word.
    day: bool,
}

/// The terms that are words, by their first byte, so a word is only held against those it might be.
struct ByInitial([Vec<usize>; 256]);

impl ByInitial {
    fn new(terms: &[Term]) -> Self {
        let mut out = Self(std::array::from_fn(|_| Vec::new()));
        for (i, term) in terms.iter().enumerate().filter(|(_, t)| !t.day) {
            out.0[Self::initial(&term.text)].push(i);
        }
        out
    }

    fn initial(text: &str) -> usize {
        text.as_bytes().first().copied().unwrap_or_default().into()
    }

    /// Where the terms are that start as one of `texts` does, each once.
    fn like(&self, texts: [&str; 3]) -> impl Iterator<Item = usize> {
        let [a, b, c] = texts.map(Self::initial);
        let b = (b != a).then_some(b);
        let c = (c != a && Some(c) != b).then_some(c);
        [Some(a), b, c]
            .into_iter()
            .flatten()
            .flat_map(|at| self.0[at].iter().copied())
    }
}

fn terms(query: &str, also: &[String], now_ms: u64) -> Vec<Term> {
    let mut out: Vec<Term> = Vec::new();
    let mut add = |text: String, weight: f64, day: bool| {
        if !out.iter().any(|t| t.text == text) {
            out.push(Term { text, weight, day });
        }
    };
    let asked = std::iter::once((query, 1.0)).chain(also.iter().map(|a| (a.as_str(), OFFERED)));
    for (text, weight) in asked {
        let found = words(text);
        for day in days_named(&found, now_ms, true) {
            add(day, weight, true);
        }
        let telling = |w: &&Word| !listed(FILLER, &w.text) && w.text.chars().count() > 1;
        let has_telling = found.iter().any(|w| telling(&w));
        for word in &found {
            if !has_telling || telling(&word) {
                add(stem(&word.text).into_owned(), weight, false);
            }
        }
    }
    out
}

/// What one line says, against the question's terms.
struct Said {
    /// What each term counts for in the line itself.
    own: Vec<f64>,
    length: usize,
    pronoun: bool,
}

/// How many times a term is written with a capital inside a sentence, with one at its start, and
/// without one.
#[derive(Clone, Copy, Default)]
struct Written {
    capital: usize,
    starting: usize,
    small: usize,
}

fn read(
    line: &Line<'_>,
    terms: &[Term],
    by_initial: &ByInitial,
    pronouns: &HashSet<&str>,
    written: &mut [Written],
) -> Said {
    let found = words(line.text);
    let mut own = vec![0.0_f64; terms.len()];
    let mut last = "";
    for word in &found {
        let stemmed = &*stem(&word.text);
        // A term is this word, or how it starts, or starts with the word before it.
        for i in by_initial.like([stemmed, &word.text, last]) {
            let term = &terms[i];
            if stemmed == term.text {
                own[i] = 1.0;
                if word.capital {
                    written[i].capital += usize::from(!word.first);
                    written[i].starting += usize::from(word.first);
                } else {
                    written[i].small += 1;
                }
            } else if term.text.len() >= 3 && word.text.starts_with(&term.text) {
                own[i] = own[i].max(AS_PREFIX);
            } else if last.len() >= 3 && term.text.strip_prefix(last) == Some(stemmed) {
                // "life jacket" for "lifejacket"
                own[i] = 1.0;
            }
        }
        last = &word.text;
    }
    let mut in_title = |title: &str| {
        for word in words(title) {
            let stemmed = &*stem(&word.text);
            for i in by_initial.like([stemmed; 3]) {
                if stemmed == terms[i].text {
                    own[i] = own[i].max(IN_TITLE);
                }
            }
        }
    };
    in_title(line.title);
    if terms.iter().any(|t| t.day) {
        let named = days_named(&found, line.at_ms, false);
        let that_day = day_from(line.at_ms, 0);
        for (i, term) in terms.iter().enumerate().filter(|(_, t)| t.day) {
            if named.contains(&term.text) {
                own[i] = 1.0;
            } else if that_day == term.text {
                own[i] = WRITTEN_THAT_DAY;
            }
        }
    }
    Said {
        own,
        length: found.len(),
        pronoun: found
            .iter()
            .any(|w| pronouns.contains(w.text.as_str()) && (w.text != "el" || w.accented)),
    }
}

fn count(n: usize) -> f64 {
    u32::try_from(n).map_or(f64::from(u32::MAX), f64::from)
}

/// How much a word found in `matching` of `all` lines tells.
fn rarity(all: usize, matching: usize) -> f64 {
    let (all, matching) = (count(all), count(matching));
    (1.0 + (all - matching + 0.5) / (matching + 0.5)).ln()
}

fn sorted(mut found: Vec<Match>, lines: &[Line<'_>]) -> Vec<Match> {
    found.sort_by(|a, b| {
        b.score
            .total_cmp(&a.score)
            .then_with(|| lines[b.line].at_ms.cmp(&lines[a.line].at_ms))
            .then_with(|| a.line.cmp(&b.line))
    });
    found
}

/// What a word warns with, if it does.
fn alarm(word: &Word) -> Option<String> {
    if listed(WARNING_WORDS, &word.text) {
        return Some(stem(&word.text).into_owned());
    }
    let stemmed = stem(&word.text);
    WARNING_STARTS
        .iter()
        .find(|s| word.text.starts_with(**s) || stemmed.starts_with(**s))
        .map(ToString::to_string)
}

/// Every line that shares something with the question, the closest first.
pub(crate) fn rank(lines: &[Line<'_>], query: &str, also: &[String], now_ms: u64) -> Ranked {
    let terms = terms(query, also, now_ms);
    let by_initial = ByInitial::new(&terms);
    let pronouns: HashSet<&str> = PRONOUNS.split_whitespace().collect();
    let mut written = vec![Written::default(); terms.len()];
    let said: Vec<Said> = lines
        .iter()
        .map(|line| read(line, &terms, &by_initial, &pronouns, &mut written))
        .collect();
    let total_words: usize = said.iter().map(|s| s.length).sum();
    let usual_length = (count(total_words) / count(lines.len().max(1))).max(1.0);
    let rare: Vec<f64> = (0..terms.len())
        .map(|i| {
            let matching = said.iter().filter(|s| s.own[i] > 0.0).count();
            rarity(lines.len(), matching) * terms[i].weight
        })
        .collect();
    // A name is a word people write with a capital, and never without one where it only starts
    // sentences. Hebrew has none, so there any word may be one.
    let is_name: Vec<bool> = terms
        .iter()
        .zip(&written)
        .map(|(term, w)| {
            !term.day
                && (w.capital > w.small * 4
                    || (w.small == 0 && w.starting > 0)
                    || is_hebrew_text(&term.text))
                && !MONTH_OF.contains_key(term.text.as_str())
                && !WEEKDAY_OF.contains_key(term.text.as_str())
        })
        .collect();

    // A warning belongs with whoever, or whatever, the question itself is about.
    let may_warn: Vec<bool> = terms
        .iter()
        .zip(&is_name)
        .map(|(term, name)| {
            !term.day && (term.weight >= 1.0 || (*name && !is_hebrew_text(&term.text)))
        })
        .collect();

    let mut close = Vec::new();
    let mut about_it = Vec::new();
    for (at, this) in said.iter().enumerate() {
        let near = if this.pronoun {
            ABOVE_FOR_PRONOUN
        } else {
            ABOVE
        };
        let mut has = this.own.clone();
        let mut above = None;
        let mut named_above = false;
        let mut from = at;
        for _ in 0..LINES_ABOVE {
            if !lines[from].follows || from == 0 {
                break;
            }
            from -= 1;
            for (i, has) in has.iter_mut().enumerate() {
                named_above |= is_name[i] && terms[i].weight >= 1.0 && said[from].own[i] >= 1.0;
                if said[from].own[i] * near > *has {
                    *has = said[from].own[i] * near;
                    if is_name[i] || above.is_none() {
                        above = Some(from);
                    }
                }
            }
        }
        let own_match = this.own.iter().any(|w| *w > 0.0);
        let matched: f64 = has.iter().zip(&rare).map(|(w, r)| w * r).sum();
        if matched <= 0.0 {
            continue;
        }
        let long = 0.75 + 0.25 * count(this.length) / usual_length;
        let score = matched * 2.2 / (1.0 + 1.2 * long);
        let found = Match {
            line: at,
            score,
            above: above.filter(|_| this.pronoun || !own_match),
            alarm: None,
        };
        if (0..terms.len()).any(|i| may_warn[i] && has[i] >= 0.5) {
            about_it.push(found.clone());
        }
        // A line isn't about somebody only because the line above is, unless it says "him".
        if own_match || (this.pronoun && named_above) {
            close.push(found);
        }
    }

    let alarms: Vec<Vec<(String, String)>> = about_it
        .iter()
        .map(|m| {
            let mut found: Vec<(String, String)> = Vec::new();
            for word in words(lines[m.line].text) {
                if let Some(alarm) = alarm(&word)
                    && !found.iter().any(|(a, _)| *a == alarm)
                {
                    found.push((alarm, word.text));
                }
            }
            found
        })
        .collect();
    let mut said_of_it: HashMap<&str, usize> = HashMap::new();
    for (alarm, _) in alarms.iter().flatten() {
        *said_of_it.entry(alarm).or_default() += 1;
    }
    let warnings = about_it
        .iter()
        .zip(&alarms)
        .filter(|(_, alarms)| !alarms.is_empty())
        .map(|(m, alarms)| {
            let rare = |alarm: &str| rarity(about_it.len(), said_of_it[alarm]);
            let loudest = alarms
                .iter()
                .max_by(|(a, _), (b, _)| rare(a).total_cmp(&rare(b)));
            Match {
                score: m.score + alarms.iter().map(|(a, _)| rare(a)).sum::<f64>(),
                alarm: loudest.map(|(_, word)| word.clone()),
                ..m.clone()
            }
        })
        .collect();
    Ranked {
        close: sorted(close, lines),
        warnings: sorted(warnings, lines),
    }
}
