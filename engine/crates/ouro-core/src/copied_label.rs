//! Only the harness says who answered ([`crate::exec::ModelFallback::label`]) and what a turn ran.
//! Earlier messages in a chat carry those lines, and a model copies them, though a stand-in's note
//! says to leave its own out. What a model writes loses them here, so the harness's are the only
//! ones, and the usual model's answer never claims that another wrote it.

use crate::exec::{ModelError, ModelEvent, ModelStream};

/// How a label begins, and what comes after the name of the model that answered.
pub(crate) const START: &str = "[Answered by ";
pub(crate) const WHY: &str = ", because a safety check stopped ";
/// What follows the names when a model gave its own reason, which may have brackets in it.
pub(crate) const SAID: &str = " It said, in its own words: “";
pub(crate) const ALSO: &str = " Also asked: ";

/// How the line on a message to another agent begins that says what its turn ran.
pub const RAN: &str = "[harness: before this, its turn ran ";

/// Whether `line` is a label, whoever it names, or says what a turn ran, and nothing else.
fn is_label(line: &str) -> bool {
    if line.trim().starts_with(RAN) {
        return line.trim_end().ends_with(']');
    }
    let Some((_, rest)) = line
        .trim()
        .strip_prefix(START)
        .and_then(|l| l.split_once(WHY))
    else {
        return false;
    };
    match rest.split_once(']') {
        Some((_, "")) => true,
        Some((names, _)) => rest.ends_with(']') && (names.contains(SAID) || names.contains(ALSO)),
        None => false,
    }
}

/// `text` without the labels it ends with. One that is quoted there goes too: nothing tells it from a
/// copy, and where the line is true it is put back.
pub(crate) fn without(text: &str) -> &str {
    let mut kept = text;
    loop {
        let end = kept.trim_end();
        let (before, line) = end.split_at(end.rfind('\n').map_or(0, |at| at + 1));
        if !is_label(line) {
            return kept;
        }
        kept = before.trim_end();
    }
}

/// How much of `text` can be shown while it is still being written: all but the lines at its end
/// that are labels, or may become one, and the line breaks before them.
fn sure(text: &str) -> usize {
    let mut from = text.len();
    for line in text.split_inclusive('\n').rev() {
        let said = line.trim_start();
        let open = from == text.len() && !line.ends_with('\n');
        let begins = |label: &&str| label.starts_with(said) || said.starts_with(label);
        if !said.is_empty() && !(open && [START, RAN].iter().any(begins)) && !is_label(line) {
            return match open {
                true => text.len(),
                false => text[..from].trim_end().len(),
            };
        }
        from -= line.len();
    }
    0
}

/// The part of `text` that can be shown while it is still being written.
pub(crate) fn shown(text: &str) -> &str {
    &text[..sure(text)]
}

/// What a model writes, without labels at the end of any stretch of its text.
pub(crate) fn dropped_from(stream: ModelStream) -> ModelStream {
    Box::new(Dropped {
        stream,
        text: String::new(),
        shown: 0,
        next: None,
    })
}

struct Dropped {
    stream: ModelStream,
    /// The stretch of text being written, and how much of it went on.
    text: String,
    shown: usize,
    /// What ended the last stretch, once the rest of that has gone on.
    next: Option<Result<ModelEvent, ModelError>>,
}

impl Dropped {
    /// The text up to `end` that hasn't gone on yet.
    fn show(&mut self, end: usize) -> Option<Result<ModelEvent, ModelError>> {
        let words = self.text.get(self.shown..end).filter(|w| !w.is_empty())?;
        let words = words.to_string();
        self.shown = end;
        Some(Ok(ModelEvent::TextDelta(words)))
    }

    /// The end of a stretch: what was kept back of it, without its labels.
    fn finish(&mut self) -> Option<Result<ModelEvent, ModelError>> {
        let rest = self.show(without(&self.text).len());
        self.text.clear();
        self.shown = 0;
        rest
    }
}

impl Iterator for Dropped {
    type Item = Result<ModelEvent, ModelError>;

    fn next(&mut self) -> Option<Self::Item> {
        if let Some(event) = self.next.take() {
            return Some(event);
        }
        loop {
            match self.stream.next() {
                Some(Ok(ModelEvent::TextDelta(words))) => {
                    self.text.push_str(&words);
                    if let Some(words) = self.show(sure(&self.text)) {
                        return Some(words);
                    }
                }
                Some(event @ Ok(ModelEvent::Block(_) | ModelEvent::Stop(_))) => {
                    return match self.finish() {
                        Some(rest) => {
                            self.next = Some(event);
                            Some(rest)
                        }
                        None => Some(event),
                    };
                }
                None => return self.finish(),
                event => return event,
            }
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::exec::{ModelFallback, Said, StopReason, TriedModel};

    fn label(said: Option<&str>) -> String {
        let tried = |model: &str, said: Option<&str>| TriedModel {
            model: model.into(),
            outcome: "cyber".into(),
            said: said.map(|s| Said::Model(s.into())),
        };
        ModelFallback {
            from: "claude-opus-5.6".into(),
            to: "claude-opus-5".into(),
            tried: vec![
                tried("claude-opus-5.6", said),
                tried("claude-opus-5.5", None),
            ],
            ..ModelFallback::default()
        }
        .label()
    }

    #[test]
    fn every_label_at_the_end_goes_and_words_about_one_stay() {
        let (short, long) = (label(None), label(Some("whose [sign-in] is it?")));
        assert!(long.contains(SAID) && long.contains(ALSO), "{long}");
        for line in [&short, &long] {
            assert_eq!(without(&format!("Done.\n\n{line}\n\n{short}\n")), "Done.");
            assert_eq!(without(line), "");
            for kept in [
                format!("It ended with {line}"),
                format!("You got this:\n\n{line}\n\nRight?"),
                format!("{line}\n\nTwice."),
                format!("{line} That was it."),
            ] {
                assert_eq!(without(&kept), kept);
            }
        }
        let link = format!("{short} The fix is in [#1]");
        assert_eq!(without(&link), link);
        assert_eq!(without("Done. \n"), "Done. \n");
    }

    /// However the words are cut up, what goes on is what [`without`] leaves, and a line waits only
    /// while it begins like a label.
    #[test]
    fn a_label_is_never_shown_and_taken_back() {
        let (short, long) = (label(None), label(Some("whose [sign-in] is it?")));
        for text in [
            format!("Done.\n\n{short}"),
            format!("Done.\n\n{long}\n\n{short}\n"),
            format!("You got this:\n{short}"),
            format!("{short}\n\nTwice."),
            "Dé [x] and\n[Answered by me]\n\n".to_string(),
            short.clone(),
            format!("Done.\n\n{short}\n\n{RAN}shell, grep]"),
            format!("{RAN}on and on"),
        ] {
            for size in [1, 2, 7, 1000] {
                let chars: Vec<char> = text.chars().collect();
                let mut events: Vec<_> = (chars.chunks(size))
                    .map(|c| Ok(ModelEvent::TextDelta(c.iter().collect())))
                    .collect();
                events.push(Ok(ModelEvent::Stop(StopReason::EndTurn)));
                let mut shown = String::new();
                let mut stopped = false;
                for event in dropped_from(Box::new(events.into_iter())) {
                    match event.unwrap() {
                        ModelEvent::TextDelta(words) => shown += &words,
                        ModelEvent::Stop(_) => stopped = true,
                        other => panic!("{other:?}"),
                    }
                }
                assert!(stopped);
                assert_eq!(shown, without(&text), "{size}");
            }
        }
        assert_eq!(sure("Looking at [it "), "Looking at [it ".len());
        assert_eq!(sure("Looking.\n\n[Answ"), "Looking.".len());
    }
}
