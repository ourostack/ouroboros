//! Ouro Composed UI fallback: a native card when the sense can draw one, otherwise plain
//! text a phone renders cleanly, with numbered replies for the actions.
//!
//! A choice card ([`choice_card`]) asks a person to pick one of 1 to 5 options. Its text form
//! is an Ouro letter's, and a person answers it the way they answer a letter, with the card's
//! code and an option's number ("L7 2"). Ouro UI core's chat choice adapter
//! (`docs/decisions/2026-12-13-chat-choice-cards.md` there) holds the same shape, limits and
//! answer form, so a card reads the same in every chat.

use ouro_sense_sdk::{Capabilities, ComposedUi, UiAction, UiFact, UiStyle};

#[derive(Debug, Clone, PartialEq)]
pub enum Rendered {
    Native(ComposedUi),
    Text(String),
}

pub fn render(ui: &ComposedUi, caps: &Capabilities) -> Rendered {
    if caps.composed_ui {
        Rendered::Native(ui.clone())
    } else {
        Rendered::Text(text_fallback(ui))
    }
}

/// The text every outbound carries beside a card (and alone for senses without cards). A
/// choice card's is its own text form, which ends with the replies that answer it.
pub fn text_fallback(ui: &ComposedUi) -> String {
    if let Some(choice) = read_choice(ui) {
        return choice.text();
    }
    let mut out = format!("**{}**", ui.title.trim());
    if !ui.body.trim().is_empty() {
        out.push_str("\n\n");
        out.push_str(ui.body.trim());
    }
    if !ui.facts.is_empty() {
        out.push('\n');
        for f in &ui.facts {
            out.push_str(&format!("\n- {}: {}", f.label, f.value));
        }
    }
    if !ui.actions.is_empty() {
        out.push('\n');
        for (i, a) in ui.actions.iter().enumerate() {
            out.push_str(&format!("\nReply {} to {}", i + 1, a.label));
        }
    }
    out
}

/// What a typed reply answers on a card.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReplyMatch<'a> {
    /// The reply picks `action`, the `number`th on the card. `note` is what the person added
    /// after a dash in a coded answer, as in "L7 2 — after lunch".
    Picked {
        action: &'a UiAction,
        number: usize,
        note: Option<String>,
    },
    /// The reply fits more than one action, numbered here, so it answers none of them.
    Ambiguous { numbers: Vec<usize> },
    /// The reply answers nothing on the card.
    Unmatched,
}

/// Reads a typed reply against a card, in any case: an action's number ("2"), its id or its
/// label ("approve"), or, on a choice card, the card's code and a number ("L7 2"), which may
/// add a note after a dash ("L7 2 — after lunch"). Quotes and stray punctuation around the
/// reply, and fullwidth letters and digits, read as the plain reply. A reply that fits two
/// actions answers neither, rather than guessing which was meant.
pub fn read_reply<'a>(ui: &'a ComposedUi, text: &str) -> ReplyMatch<'a> {
    let count = ui.actions.len();
    let mut fits: Vec<(usize, Option<String>)> = Vec::new();
    if let Some(choice) = read_choice(ui)
        && let Some(answer) = coded_answer(text)
        && answer.code.eq_ignore_ascii_case(&choice.code)
        && (1..=count).contains(&answer.number)
    {
        fits.push((answer.number, answer.note));
    }
    let reply = reply_key(text);
    if !reply.is_empty() {
        if let Ok(n) = reply.parse::<usize>()
            && (1..=count).contains(&n)
        {
            fits.push((n, None));
        }
        for (i, a) in ui.actions.iter().enumerate() {
            if reply_key(&a.id) == reply || reply_key(&a.label) == reply {
                fits.push((i + 1, None));
            }
        }
    }
    let mut numbers: Vec<usize> = fits.iter().map(|(n, _)| *n).collect();
    numbers.sort_unstable();
    numbers.dedup();
    match numbers.as_slice() {
        [] => ReplyMatch::Unmatched,
        [number] => match number.checked_sub(1).and_then(|i| ui.actions.get(i)) {
            Some(action) => ReplyMatch::Picked {
                action,
                number: *number,
                note: fits.into_iter().find_map(|(_, note)| note),
            },
            None => ReplyMatch::Unmatched,
        },
        _ => ReplyMatch::Ambiguous { numbers },
    }
}

/// The action a typed reply answers, when it answers exactly one and says nothing more ("1",
/// "approve", "L7 2"). A reply that fits two actions, or adds a note, gives `None`, so it goes
/// to whoever reads it whole; [`read_reply`] tells those apart and keeps the note.
pub fn match_reply<'a>(ui: &'a ComposedUi, text: &str) -> Option<&'a UiAction> {
    match read_reply(ui, text) {
        ReplyMatch::Picked {
            action, note: None, ..
        } => Some(action),
        _ => None,
    }
}

// ---- choice cards ---------------------------------------------------------------------------

/// The line above a choice card's options in its text form. Only the card writes it, so no
/// field may hold it.
pub const OPTIONS_LINE: &str = "Options (from Ouro):";

/// Between a choice card's code and its title, in its heading: "L7 · Which name ships?".
const HEADING_GAP: &str = " · ";

/// The longest each choice card field may be, in characters, and the most options a card holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChoiceLimits {
    pub code: usize,
    pub title: usize,
    pub prompt: usize,
    pub id: usize,
    pub label: usize,
    pub effect: usize,
    pub options: usize,
}

/// An Ouro letter's own limits, which Ouro UI core's choice cards share.
pub const CHOICE_LIMITS: ChoiceLimits = ChoiceLimits {
    code: 12,
    title: 200,
    prompt: 200,
    id: 40,
    label: 40,
    effect: 160,
    options: 5,
};

/// One option on a choice card: the id the harness knows it by, the label its button says,
/// and what picking it does, in one line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChoiceOption {
    pub id: String,
    pub label: String,
    pub effect: String,
}

impl ChoiceOption {
    pub fn new(id: impl Into<String>, label: impl Into<String>, effect: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            label: label.into(),
            effect: effect.into(),
        }
    }
}

/// A choice card's fields, as [`choice_card`] checked them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Choice {
    /// What a person types to answer, with an option's number: `L7`.
    pub code: String,
    pub title: String,
    /// The line of context under the title, when there is one.
    pub prompt: Option<String>,
    /// 1 to 5, numbered in order from 1.
    pub options: Vec<ChoiceOption>,
}

impl Choice {
    fn heading(&self) -> String {
        format!("{}{HEADING_GAP}{}", self.code, self.title)
    }

    /// The card a sense draws: the heading, the prompt, each option's effect as a fact under
    /// its label, and a button per option.
    fn ui(&self) -> ComposedUi {
        ComposedUi {
            title: self.heading(),
            body: self.prompt.clone().unwrap_or_default(),
            facts: self
                .options
                .iter()
                .map(|o| UiFact {
                    label: o.label.clone(),
                    value: o.effect.clone(),
                })
                .collect(),
            actions: self
                .options
                .iter()
                .map(|o| UiAction {
                    id: o.id.clone(),
                    label: o.label.clone(),
                    style: UiStyle::Secondary,
                    approval_digest: None,
                })
                .collect(),
        }
    }

    /// The card as text, for a chat with no buttons: an Ouro letter's text form, ending with
    /// the exact replies that answer it.
    fn text(&self) -> String {
        let mut lines = vec![self.heading()];
        lines.extend(self.prompt.clone());
        lines.push(OPTIONS_LINE.into());
        for (i, o) in self.options.iter().enumerate() {
            lines.push(format!("{} {} \u{2014} {}", i + 1, o.label, o.effect));
        }
        let answers: Vec<String> = (1..=self.options.len())
            .map(|n| format!("\"{} {n}\"", self.code))
            .collect();
        let replies = match answers.split_last() {
            Some((last, [])) => last.clone(),
            Some((last, rest)) => format!("{} or {last}", rest.join(", ")),
            None => String::new(),
        };
        lines.push(format!("Reply {replies}."));
        lines.join("\n")
    }
}

/// Why [`choice_card`] refused a card, with the fix.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ChoiceError {
    #[error(
        "choice card code {code:?}: a person types it to answer, so it is a capital letter, then capitals or digits, at most {max}. Fix: such as \"L7\".",
        max = CHOICE_LIMITS.code
    )]
    Code { code: String },
    #[error(
        "choice card code \"{code}\" reads as a machine id (7 or more hex characters in a row, with a letter and a digit), and Ouro HX never shows a person one. Fix: a short code such as \"L7\"."
    )]
    MachineCode { code: String },
    #[error("choice card {code}: {field} is missing. Fix: {fix}")]
    Missing {
        code: String,
        field: String,
        fix: &'static str,
    },
    #[error(
        "choice card {code}: {field} breaks the line or holds a control or direction character, which would show the person something other than what was checked. Fix: one line of plain text."
    )]
    NotOneLine { code: String, field: String },
    #[error("choice card {code}: {field} is {chars} characters, over {limit}. Fix: shorten it.")]
    TooLong {
        code: String,
        field: String,
        chars: usize,
        limit: usize,
    },
    #[error(
        "choice card {code}: {field} holds \"Options (from Ouro):\", which only the card writes. Fix: say it another way."
    )]
    OptionsLine { code: String, field: String },
    #[error(
        "choice card {code}: the prompt starts with a number, which would read as one of the options. Fix: start it with a word."
    )]
    PromptLikeOption { code: String },
    #[error(
        "choice card {code} has {count} options. Fix: give it 1 to {max}.",
        max = CHOICE_LIMITS.options
    )]
    OptionCount { code: String, count: usize },
    #[error(
        "choice card {code}: option {option}'s label is only digits, which would read as an answer. Fix: name the choice in words."
    )]
    LabelDigits { code: String, option: usize },
    #[error(
        "choice card {code}: option {option}'s label has a dash that isn't a hyphen inside a word, which reads as the dash between a label and its effect. Fix: drop the dash."
    )]
    LabelDash { code: String, option: usize },
    #[error(
        "choice card {code}: options {first} and {second} are both labelled \"{label}\". Fix: give each its own label."
    )]
    SameLabel {
        code: String,
        first: usize,
        second: usize,
        label: String,
    },
    #[error(
        "choice card {code}: option {option}'s id \"{id}\" is a number, which a person reads as another option. Fix: give it a word, or its own number {option}."
    )]
    IdNumber {
        code: String,
        option: usize,
        id: String,
    },
    #[error(
        "choice card {code}: options {first} and {second} both have the id \"{id}\". Fix: give each its own id."
    )]
    SameId {
        code: String,
        first: usize,
        second: usize,
        id: String,
    },
    #[error(
        "choice card {code}: the reply \"{reply}\" would fit both options {first} and {second}, so it would answer neither. Fix: give each option a label and an id no other option has."
    )]
    Overlap {
        code: String,
        first: usize,
        second: usize,
        reply: String,
    },
}

/// A card that asks a person to pick one of 1 to 5 options, from fields the harness checked,
/// such as a letter it filed. `code` is what a person types to answer (`L7`), `title` the
/// question, `prompt` one optional line of context (empty for none), and each option has the
/// id the harness knows it by, the label its button says and what picking it does.
///
/// Every field is trimmed and stays on one line, so the text form reads as the card and nothing
/// else. Refused, with the fix: a code a person couldn't type or that reads as a machine id; a
/// field that is missing, too long or more than one line; a field holding [`OPTIONS_LINE`]; a
/// prompt that starts like an option; a label of only digits, or with a dash that isn't a
/// hyphen inside a word; fewer than 1 or more than 5 options; two options with one label or
/// one id; and an id or label that would make one reply fit two options.
pub fn choice_card(
    code: &str,
    title: &str,
    prompt: &str,
    options: &[ChoiceOption],
) -> Result<ComposedUi, ChoiceError> {
    Ok(check_choice(code, title, prompt, options)?.ui())
}

/// The choice `ui` asks, when it is a card [`choice_card`] built: its heading starts with the
/// code, each option's effect is the fact under its label, and every field passes the same
/// checks again. Anything else, an approval card or a hand-made card included, is not one.
pub fn read_choice(ui: &ComposedUi) -> Option<Choice> {
    let (code, title) = ui.title.split_once(HEADING_GAP)?;
    if ui.facts.len() != ui.actions.len() {
        return None;
    }
    let options: Vec<ChoiceOption> = ui
        .actions
        .iter()
        .zip(&ui.facts)
        .map(|(a, f)| ChoiceOption::new(a.id.clone(), a.label.clone(), f.value.clone()))
        .collect();
    let choice = check_choice(code, title, &ui.body, &options).ok()?;
    (choice.ui() == *ui).then_some(choice)
}

fn check_choice(
    code: &str,
    title: &str,
    prompt: &str,
    options: &[ChoiceOption],
) -> Result<Choice, ChoiceError> {
    let typeable = code.chars().count() <= CHOICE_LIMITS.code
        && code.starts_with(|c: char| c.is_ascii_uppercase())
        && code
            .chars()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit());
    if !typeable {
        return Err(ChoiceError::Code { code: code.into() });
    }
    if reads_as_machine_id(code) {
        return Err(ChoiceError::MachineCode { code: code.into() });
    }
    let title = line(
        code,
        "title",
        title,
        CHOICE_LIMITS.title,
        "ask the question, such as \"Slugger asks: Which name ships?\".",
    )?;
    let prompt = if prompt.trim().is_empty() {
        None
    } else {
        let prompt = line(
            code,
            "prompt",
            prompt,
            CHOICE_LIMITS.prompt,
            "one line of context, or leave it empty.",
        )?;
        if starts_like_option(&prompt) {
            return Err(ChoiceError::PromptLikeOption { code: code.into() });
        }
        Some(prompt)
    };
    if options.is_empty() || options.len() > CHOICE_LIMITS.options {
        return Err(ChoiceError::OptionCount {
            code: code.into(),
            count: options.len(),
        });
    }
    let mut checked: Vec<ChoiceOption> = Vec::with_capacity(options.len());
    for (i, option) in options.iter().enumerate() {
        let n = i + 1;
        let label = line(
            code,
            &format!("option {n}'s label"),
            &option.label,
            CHOICE_LIMITS.label,
            "name the choice in a word or two.",
        )?;
        if label.chars().all(char::is_numeric) {
            return Err(ChoiceError::LabelDigits {
                code: code.into(),
                option: n,
            });
        }
        if stray_dash(&label) {
            return Err(ChoiceError::LabelDash {
                code: code.into(),
                option: n,
            });
        }
        if let Some(twin) = checked
            .iter()
            .position(|o| fold_lower(&o.label) == fold_lower(&label))
        {
            return Err(ChoiceError::SameLabel {
                code: code.into(),
                first: twin + 1,
                second: n,
                label,
            });
        }
        let effect = line(
            code,
            &format!("option {n}'s effect"),
            &option.effect,
            CHOICE_LIMITS.effect,
            "say in one line what picking it does.",
        )?;
        let id = line(
            code,
            &format!("option {n}'s id"),
            &option.id,
            CHOICE_LIMITS.id,
            "the id the harness knows the option by, such as \"orca\".",
        )?;
        if id.chars().all(char::is_numeric) && id != n.to_string() {
            return Err(ChoiceError::IdNumber {
                code: code.into(),
                option: n,
                id,
            });
        }
        if let Some(twin) = checked
            .iter()
            .position(|o| fold_lower(&o.id) == fold_lower(&id))
        {
            return Err(ChoiceError::SameId {
                code: code.into(),
                first: twin + 1,
                second: n,
                id,
            });
        }
        checked.push(ChoiceOption { id, label, effect });
    }
    // Every reply that picks an option must pick only that one.
    let replies: Vec<[String; 4]> = checked
        .iter()
        .enumerate()
        .map(|(i, o)| {
            let n = i + 1;
            [
                n.to_string(),
                format!("{} {n}", code.to_ascii_lowercase()),
                reply_key(&o.id),
                reply_key(&o.label),
            ]
        })
        .collect();
    for (i, mine) in replies.iter().enumerate() {
        for (j, theirs) in replies.iter().enumerate().skip(i + 1) {
            if let Some(reply) = mine.iter().find(|r| !r.is_empty() && theirs.contains(*r)) {
                return Err(ChoiceError::Overlap {
                    code: code.into(),
                    first: i + 1,
                    second: j + 1,
                    reply: reply.clone(),
                });
            }
        }
    }
    Ok(Choice {
        code: code.into(),
        title,
        prompt,
        options: checked,
    })
}

/// A field a person reads, trimmed: there, on one line, within its limit, and never the
/// options line, which only the card writes.
fn line(
    code: &str,
    field: &str,
    value: &str,
    limit: usize,
    fix: &'static str,
) -> Result<String, ChoiceError> {
    let text = value.trim();
    if text.is_empty() {
        return Err(ChoiceError::Missing {
            code: code.into(),
            field: field.into(),
            fix,
        });
    }
    if text.chars().any(breaks_line) {
        return Err(ChoiceError::NotOneLine {
            code: code.into(),
            field: field.into(),
        });
    }
    let chars = text.chars().count();
    if chars > limit {
        return Err(ChoiceError::TooLong {
            code: code.into(),
            field: field.into(),
            chars,
            limit,
        });
    }
    if holds_options_line(text) {
        return Err(ChoiceError::OptionsLine {
            code: code.into(),
            field: field.into(),
        });
    }
    Ok(text.to_string())
}

/// A line break, a control character or a direction override, any of which would show the
/// person something other than what was checked.
fn breaks_line(c: char) -> bool {
    c.is_control() || matches!(c, '\u{2028}' | '\u{2029}') || is_direction(c)
}

fn is_direction(c: char) -> bool {
    matches!(
        c,
        '\u{061C}' | '\u{200E}' | '\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}'
    )
}

/// Whether `text` holds the options line, in any case or spacing.
fn holds_options_line(text: &str) -> bool {
    let squeezed: String = fold_lower(text)
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect();
    squeezed.contains("options(fromouro):")
}

/// A run Ouro HX's machine-ids rule reads as a hex id: 7 or more hex characters with a letter
/// and a digit.
fn reads_as_machine_id(code: &str) -> bool {
    code.split(|c: char| !matches!(c, '0'..='9' | 'A'..='F'))
        .any(|run| {
            run.len() >= 7
                && run.contains(|c: char| c.is_ascii_digit())
                && run.contains(|c: char| c.is_ascii_uppercase())
        })
}

/// Whether a prompt starts like an option line: a number of one or two digits, then a space,
/// a full stop or a bracket.
fn starts_like_option(prompt: &str) -> bool {
    let folded = fold_width(prompt);
    let mut chars = folded.chars();
    let ends_number =
        |c: Option<char>| c.is_some_and(|c| c.is_whitespace() || c == '.' || c == ')');
    match (chars.next(), chars.next(), chars.next()) {
        (Some(first), second, third) if first.is_numeric() => {
            ends_number(second) || (second.is_some_and(char::is_numeric) && ends_number(third))
        }
        _ => false,
    }
}

/// Whether a label has a dash other than a hyphen inside a word ("Re-run"): any other reads as
/// the dash between a label and its effect.
fn stray_dash(label: &str) -> bool {
    let chars: Vec<char> = label.chars().collect();
    let word = |i: Option<usize>| {
        i.and_then(|i| chars.get(i))
            .is_some_and(|c| c.is_alphanumeric())
    };
    chars.iter().enumerate().any(|(i, &c)| {
        is_dash(c)
            && !(matches!(c, '-' | '\u{2010}') && word(i.checked_sub(1)) && word(Some(i + 1)))
    })
}

/// Unicode's dash punctuation (Pd), and the minus sign.
fn is_dash(c: char) -> bool {
    matches!(
        c,
        '-' | '\u{058A}' | '\u{05BE}' | '\u{1400}' | '\u{1806}' | '\u{2010}'
            ..='\u{2015}'
                | '\u{2E17}'
                | '\u{2E1A}'
                | '\u{2E3A}'
                | '\u{2E3B}'
                | '\u{2E40}'
                | '\u{2E5D}'
                | '\u{301C}'
                | '\u{3030}'
                | '\u{30A0}'
                | '\u{FE31}'
                | '\u{FE32}'
                | '\u{FE58}'
                | '\u{FE63}'
                | '\u{FF0D}'
                | '\u{10D6E}'
                | '\u{10EAD}'
                | '\u{2212}'
    )
}

/// Fullwidth forms folded to ASCII, as a CJK keyboard types them ("Ｌ７ ２" is "L7 2"): the
/// part of Unicode's compatibility folding a typed answer needs.
fn fold_width(s: &str) -> String {
    s.chars()
        .map(|c| match c {
            '\u{FF01}'..='\u{FF5E}' => char::from_u32(c as u32 - 0xFEE0).unwrap_or(c),
            '\u{3000}' => ' ',
            _ => c,
        })
        .collect()
}

fn fold_lower(s: &str) -> String {
    fold_width(s).to_lowercase()
}

/// Straight and curly quotes, which a person may copy from the text form's reply line.
const QUOTES: [char; 6] = ['"', '\'', '\u{201C}', '\u{201D}', '\u{2018}', '\u{2019}'];

/// A reply, label or id as replies are compared: fullwidth folded, without quotes, spaces or
/// ASCII punctuation at either end, each run of spaces as one, in lower case.
fn reply_key(s: &str) -> String {
    fold_width(s)
        .trim()
        .trim_matches(|c: char| c.is_ascii_punctuation() || QUOTES.contains(&c))
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

/// A coded answer: a card's code, an option's number and an optional note.
struct CodedAnswer {
    code: String,
    number: usize,
    note: Option<String>,
}

/// An Ouro letter's answer form: the code, a space, an option's number (1 to 5), and nothing
/// after it but a closing stop or a note after a dash, on one line ("L7 2", "“L7 2”.",
/// "L7 2 — after lunch"). The note comes back without direction or control characters.
fn coded_answer(text: &str) -> Option<CodedAnswer> {
    let folded = fold_width(text);
    let s = folded.trim().trim_start_matches(QUOTES);
    let code_end = s
        .find(|c: char| !c.is_ascii_alphanumeric())
        .unwrap_or(s.len());
    let (code, rest) = s.split_at(code_end);
    if !code.starts_with(|c: char| c.is_ascii_alphabetic()) {
        return None;
    }
    let spaced = rest.trim_start_matches([' ', '\t']);
    if spaced.len() == rest.len() {
        return None;
    }
    let mut chars = spaced.chars();
    let number = match chars.next()? {
        d @ '1'..='5' => d.to_digit(10)? as usize,
        _ => return None,
    };
    let tail = chars.as_str().trim_start_matches(QUOTES);
    if tail.chars().all(|c| c == '.' || c == '!') {
        return Some(CodedAnswer {
            code: code.into(),
            number,
            note: None,
        });
    }
    let mut dashed = tail.trim_start_matches([' ', '\t']).chars();
    if !matches!(dashed.next()?, '\u{2014}' | '\u{2013}' | '-') {
        return None;
    }
    let raw = dashed.as_str().trim_start_matches([' ', '\t']);
    let starts_with_words = raw
        .chars()
        .next()
        .is_some_and(|c| !c.is_whitespace() && c != '\u{FEFF}');
    let one_line = !raw
        .chars()
        .any(|c| matches!(c, '\n' | '\r' | '\u{2028}' | '\u{2029}'));
    if !starts_with_words || !one_line {
        return None;
    }
    let note: String = raw
        .chars()
        .filter(|c| !is_direction(*c))
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let note = note.trim();
    Some(CodedAnswer {
        code: code.into(),
        number,
        note: (!note.is_empty()).then(|| note.to_string()),
    })
}
