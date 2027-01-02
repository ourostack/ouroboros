//! What a turn's context leaves out when the opening has no room for it, so a busy hour can't put
//! a chat over `OPENING_TOKENS_LIMIT`. Whatever is left out is counted on one line, with the call
//! that reads it. Lines that can't wait never come here as such.

use ouro_mind::now::{Piece, Waits, What};
use std::ops::{Range, RangeInclusive};

/// The lines of one turn's context that can wait, by where they are in it.
#[derive(Default)]
pub(crate) struct CanWait {
    lines: Vec<Line>,
    /// Where the now board is, which also says what was left out.
    board: Range<usize>,
}

struct Line {
    at: Range<usize>,
    waits: Waits,
    hidden: bool,
}

impl CanWait {
    /// Adds `pieces` to `text`, from a line of their own on.
    pub(crate) fn push(&mut self, text: &mut String, pieces: Vec<Piece>) {
        let mut start = text.len();
        if !text.is_empty() && pieces.iter().any(|p| !p.text.is_empty()) {
            text.push('\n');
        }
        for piece in pieces {
            text.push_str(&piece.text);
            self.lines.extend(piece.waits.map(|waits| Line {
                at: start..text.len(),
                waits,
                hidden: false,
            }));
            start = text.len();
        }
    }

    pub(crate) fn push_board(&mut self, text: &mut String, pieces: Vec<Piece>) {
        let start = text.len();
        self.push(text, pieces);
        self.board = start..text.len();
    }

    /// Leaves out every line that can wait, for [`Self::show`] to bring back what there is room for.
    pub(crate) fn hide(&mut self) {
        self.lines.iter_mut().for_each(|line| line.hidden = true);
    }

    /// Brings back the lines that tell of `what` while the context `fits`, in order. Once one of a
    /// kind has no room, no later one of that kind shows: the first are the newest or strongest.
    pub(crate) fn show(
        &mut self,
        what: RangeInclusive<What>,
        now_ms: u64,
        fits: impl Fn(usize) -> bool,
        whole: usize,
    ) {
        let of = |line: &Line| line.waits.what;
        let mut order: Vec<usize> = (0..self.lines.len())
            .filter(|at| self.lines[*at].hidden && what.contains(&of(&self.lines[*at])))
            .collect();
        order.sort_by_key(|at| of(&self.lines[*at]));
        // All of it can fit where a part of it doesn't: the line that counts the rest takes room.
        order.iter().for_each(|at| self.lines[*at].hidden = false);
        if fits(self.bytes(whole, now_ms)) {
            return;
        }
        order.iter().for_each(|at| self.lines[*at].hidden = true);
        let mut full = None;
        for at in order {
            if full == Some(of(&self.lines[at])) {
                continue;
            }
            self.lines[at].hidden = false;
            if !fits(self.bytes(whole, now_ms)) {
                self.lines[at].hidden = true;
                full = Some(of(&self.lines[at]));
            }
        }
    }

    /// What a context of `whole` bytes takes without what is left out.
    pub(crate) fn bytes(&self, whole: usize, now_ms: u64) -> usize {
        let hidden: usize = self.hidden().map(|line| line.at.len()).sum();
        whole - hidden + self.left_out(now_ms).map_or(0, |line| line.len())
    }

    /// Takes what is left out from `text`, and says so at the end of the board, or from `end` on
    /// where there is none. Gives the bytes the board then has.
    pub(crate) fn apply(&self, text: &mut String, end: usize, now_ms: u64) -> usize {
        let mut board = self.board.clone();
        let said = self.left_out(now_ms);
        let end = if board.is_empty() { end } else { board.end };
        // From the end, so that what is before keeps its place.
        let (after, before): (Vec<_>, Vec<_>) =
            self.hidden().partition(|line| line.at.start >= end);
        for line in after.into_iter().rev() {
            text.replace_range(line.at.clone(), "");
        }
        if let Some(said) = said {
            text.insert_str(end, &said);
            if !board.is_empty() {
                board.end += said.len();
            }
        }
        for line in before.into_iter().rev() {
            text.replace_range(line.at.clone(), "");
            if self.board.contains(&line.at.start) {
                board.end -= line.at.len();
            }
        }
        board.len()
    }

    fn hidden(&self) -> impl Iterator<Item = &Line> {
        self.lines.iter().filter(|line| line.hidden)
    }

    /// The line that counts what is left out, from its line break on.
    /// It gives the calls and no advice: told to read what the turn depends on, a model made three
    /// times the calls and started a job beside the one it had just found.
    fn left_out(&self, now_ms: u64) -> Option<String> {
        let mut all: Vec<Waits> = Vec::new();
        for Waits {
            what,
            count,
            read,
            ago_ms,
        } in self.hidden().map(|line| &line.waits)
        {
            match all.iter_mut().find(|w| (w.what, &w.read) == (*what, read)) {
                Some(w) => {
                    w.count += count;
                    let spans = w.ago_ms.zip(*ago_ms);
                    w.ago_ms = spans.map(|(a, b)| (a.0.max(b.0), a.1.min(b.1)));
                }
                None => all.push(Waits {
                    what: *what,
                    count: *count,
                    read: read.clone(),
                    ago_ms: *ago_ms,
                }),
            }
        }
        all.sort_by_key(|w| w.what);
        let mut said: Vec<(String, String)> = Vec::new();
        for w in all {
            let read = match w.ago_ms {
                // A second more on each side, as a time in a call has no smaller part.
                Some((first, last)) => {
                    let at = |ms: u64| ouro_arc::format_iso8601_utc(ms);
                    let since = at(now_ms.saturating_sub(first).saturating_sub(1_000));
                    let until = at(now_ms.saturating_sub(last) + 1_000);
                    let span = serde_json::json!({"since": since, "until": until});
                    format!("`peek_session {span}`")
                }
                None => w.read,
            };
            let things = counted(w.what, w.count);
            match said.iter_mut().find(|(_, told)| *told == read) {
                Some((told, _)) => *told = format!("{told}, {things}"),
                None => said.push((things, read)),
            }
        }
        let said: Vec<_> = said
            .into_iter()
            .map(|(things, read)| format!("{things} ({read})"))
            .collect();
        (!said.is_empty()).then(|| format!("\n- not shown, for room: {}.", said.join("; ")))
    }
}

fn counted(what: What, n: usize) -> String {
    let of = |one: &str, more: &str| format!("{n} {}", if n == 1 { one } else { more });
    match what {
        What::Sent => of("send to another chat", "sends to other chats"),
        What::Running => of("turn in flight", "turns in flight"),
        What::About => of(
            "thing about the people here",
            "things about the people here",
        ),
        What::Where => of("person's whereabouts", "people's whereabouts"),
        What::Clock => of("person's local time", "people's local times"),
        What::Rested => of("session that rested", "sessions that rested"),
        What::Alive => "how lively this chat is".into(),
        What::Backlog => of("thing in the backlog", "things in the backlog"),
    }
}

/// `pieces` with their secrets out. One that runs from a piece into the next is found only in the
/// whole, and then the whole is one piece that can't wait.
pub(crate) fn redacted(pieces: Vec<Piece>, redact: impl Fn(&str) -> String) -> Vec<Piece> {
    let text = |pieces: &[Piece]| pieces.iter().map(|p| p.text.as_str()).collect::<String>();
    let whole = redact(&text(&pieces));
    let pieces: Vec<Piece> = pieces
        .into_iter()
        .map(|p| Piece {
            text: redact(&p.text),
            ..p
        })
        .collect();
    if text(&pieces) == whole {
        pieces
    } else {
        vec![whole.into()]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: u64 = 1_798_000_000_000;

    fn stays(text: &str) -> Piece {
        text.to_owned().into()
    }

    fn sent(text: &str, ago_ms: u64) -> Piece {
        let mut piece = Piece::waits(text.into(), What::Sent, 1, "");
        piece.waits.as_mut().unwrap().ago_ms = Some((ago_ms, ago_ms));
        piece
    }

    /// A context with something that waits before its board, on it and after it.
    fn context(board: bool) -> (String, CanWait) {
        let about = |text: &str| Piece::waits(text.into(), What::About, 2, "`perceive {}`");
        let alive = Piece::waits("alive".into(), What::Alive, 1, "look");
        let running = Piece::waits("\nbusy".into(), What::Running, 3, "`peek_session {}`");
        let (mut text, mut waits) = ("who".to_owned(), CanWait::default());
        waits.push(
            &mut text,
            vec![stays("Sam"), about(": tea"), stays("\na limit")],
        );
        if board {
            let sends = [sent("\nsent b", 5_000), sent("\nsent a", 9_000)];
            let lines = [stays("now:"), running].into_iter().chain(sends);
            waits.push_board(&mut text, lines.chain([stays("\nowed")]).collect());
        }
        waits.push(&mut text, vec![alive]);
        (text, waits)
    }

    #[test]
    fn what_is_left_out_is_gone_and_counted_once_and_the_rest_is_whole() {
        let (whole, mut waits) = context(true);
        assert_eq!(
            whole,
            "who\nSam: tea\na limit\nnow:\nbusy\nsent b\nsent a\nowed\nalive"
        );
        waits.hide();
        let mut text = whole.clone();
        let board = waits.apply(&mut text, whole.len(), NOW);
        let at = |ago: u64| ouro_arc::format_iso8601_utc(NOW - ago);
        let (since, until) = (at(10_000), at(4_000));
        let said = format!(
            "- not shown, for room: 2 sends to other chats \
             (`peek_session {{\"since\":\"{since}\",\"until\":\"{until}\"}}`); 3 turns in flight (`peek_session {{}}`); \
             2 things about the people here (`perceive {{}}`); how lively this chat is (look)."
        );
        assert_eq!(text, format!("who\nSam\na limit\nnow:\nowed\n{said}"));
        assert_eq!(text.len(), waits.bytes(whole.len(), NOW));
        assert_eq!(board, format!("\nnow:\nowed\n{said}").len());

        // With no board it goes where what follows starts.
        let (whole, mut waits) = context(false);
        waits.hide();
        let mut text = whole.clone();
        assert_eq!(waits.apply(&mut text, whole.len(), NOW), 0);
        assert!(text.starts_with("who\nSam\na limit\n- not shown"), "{text}");
        assert_eq!(text.len(), waits.bytes(whole.len(), NOW));
    }

    #[test]
    fn what_another_machine_does_is_counted_apart_with_the_call_that_reads_it_there() {
        let there = |what| Piece::waits("\nthere".into(), what, 2, "`there`");
        let here = Piece::waits("\nhere".into(), What::Running, 3, "`here`");
        let (mut text, mut waits) = (String::new(), CanWait::default());
        let lines = vec![
            here,
            there(What::Running),
            sent("\nb", 0),
            there(What::Sent),
        ];
        waits.push_board(&mut text, lines);
        waits.hide();
        waits.apply(&mut text, 0, NOW);
        let said =
            "; 2 sends to other chats, 2 turns in flight (`there`); 3 turns in flight (`here`).";
        assert!(
            text.contains(": 1 send to another chat (`peek_session {"),
            "{text}"
        );
        assert!(text.ends_with(said), "{text}");
    }

    #[test]
    fn every_size_keeps_to_its_room_and_shows_the_first_kinds_first() {
        let (whole, mut waits) = context(true);
        waits.hide();
        let least = waits.bytes(whole.len(), NOW);
        let mut shown = Vec::new();
        for room in least..least + 200 {
            waits.hide();
            waits.show(What::Sent..=What::Backlog, NOW, |b| b <= room, whole.len());
            let mut text = whole.clone();
            waits.apply(&mut text, whole.len(), NOW);
            assert!(text.len() <= room, "{room}: {text}");
            assert!(
                text.contains("\na limit") && text.contains("\nowed"),
                "{text}"
            );
            // The older send never shows without the newer one.
            assert!(
                !text.contains("sent a") || text.contains("sent b"),
                "{text}"
            );
            // The line that counts what is gone never takes the place of text that had room.
            assert!(room < whole.len() || text == whole, "{room}: {text}");
            shown.push(text);
        }
        assert_eq!(shown.last(), Some(&whole));
    }

    #[test]
    fn a_secret_that_runs_from_one_piece_into_the_next_is_still_taken_out() {
        let hide = |text: &str| text.replace("open sesame", "[hidden]");
        let pieces = || vec![stays("say open"), sent(" sesame", 1)];
        let told = redacted(pieces(), hide);
        assert_eq!(told, [stays("say [hidden]")]);
        let told = redacted(pieces(), |text| text.replace("sesame", "[hidden]"));
        assert_eq!(told, [stays("say open"), sent(" [hidden]", 1)]);
    }
}
