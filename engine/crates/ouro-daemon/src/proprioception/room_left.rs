//! What a turn's context leaves out when the opening has no room for it, so a busy hour can't put
//! a chat over `OPENING_TOKENS_LIMIT`. Whatever is left out is counted on one line, with one call
//! that reads all of it. Lines that can't wait never come here as such.

use super::shown::Audience;
use ouro_mind::now::{Piece, Waits, What};
use std::collections::BTreeMap;
use std::ops::{Range, RangeInclusive};
use std::path::{Path, PathBuf};

/// The lines of one turn's context that can wait, by where they are in it.
#[derive(Default)]
pub(crate) struct CanWait {
    lines: Vec<Line>,
    /// Where the now board is, which also says what was left out.
    board: Range<usize>,
    /// The call that reads what is left out, and what it does.
    pub(crate) read: String,
    /// The room whose norms and promises `impressions` reads, where `read` doesn't name it.
    pub(crate) room: Option<String>,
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
        if fits(self.bytes(whole)) {
            return;
        }
        order.iter().for_each(|at| self.lines[*at].hidden = true);
        let mut full = None;
        for at in order {
            if full == Some(of(&self.lines[at])) {
                continue;
            }
            self.lines[at].hidden = false;
            if !fits(self.bytes(whole)) {
                self.lines[at].hidden = true;
                full = Some(of(&self.lines[at]));
            }
        }
    }

    /// What a context of `whole` bytes takes without what is left out.
    pub(crate) fn bytes(&self, whole: usize) -> usize {
        let hidden: usize = self.hidden().map(|line| line.at.len()).sum();
        whole - hidden + self.left_out().map_or(0, |line| line.len())
    }

    /// Takes what is left out from `text`, and says so at the end of the board, or from `end` on
    /// where there is none. Gives the bytes the board then has.
    pub(crate) fn apply(&self, text: &mut String, end: usize) -> usize {
        let mut board = self.board.clone();
        let said = self.left_out();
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

    /// The lines of `text`, before [`Self::apply`], that lose something, each whole so that it
    /// says whom it is about.
    pub(crate) fn left_out_of(&self, text: &str) -> String {
        let mut start = 0;
        let mut lines = Vec::new();
        for line in text.split('\n') {
            let end = start + line.len();
            if self.hidden().any(|l| l.at.start < end && l.at.end > start) {
                lines.push(line);
            }
            start = end + 1;
        }
        lines.join("\n")
    }

    /// The line that counts what is left out, from its line break on.
    /// It gives the call and no advice: told to read what the turn depends on, a model made three
    /// times the calls and started a job beside the one it had just found. Norms and promises keep
    /// their room, once for both: without it, two models guessed one and called two or three times.
    fn left_out(&self) -> Option<String> {
        let mut all: BTreeMap<What, usize> = BTreeMap::new();
        for Waits { what, count } in self.hidden().map(|line| line.waits) {
            *all.entry(what).or_default() += count;
        }
        let of_friends = [What::Norms, What::Promises].map(|what| all.contains_key(&what));
        let one_by_one = self.room.as_ref().filter(|_| of_friends.contains(&true));
        let one_by_one = one_by_one.map_or(String::new(), |room| {
            let both = if of_friends == [true; 2] {
                "for both, "
            } else {
                ""
            };
            format!(" ({both}call impressions with the person, or with room \"{room}\")")
        });
        let said: Vec<_> = all.into_iter().map(|(what, n)| counted(what, n)).collect();
        (!said.is_empty()).then(|| {
            let read = match self.read.as_str() {
                "" => String::new(),
                read => format!(" {read}."),
            };
            let said = said.join(", ");
            format!("\n- not shown, for room: {said}{one_by_one}.{read}")
        })
    }
}

/// Keeps `text` at `path`, whole or not at all: an older turn's lines never pass for this one's.
pub(crate) fn save(path: &Path, text: &str) -> std::io::Result<()> {
    use ouro_core::private_files;
    match std::fs::remove_file(path) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e),
        _ if text.is_empty() => return Ok(()),
        _ => private_files::create_dir(path.parent().unwrap_or(path))?,
    }
    private_files::write(path, text).inspect_err(|_| {
        let _ = std::fs::remove_file(path);
    })
}

/// `text` as it is kept, after a line that says whom it was for.
pub(crate) fn kept(text: &str, audience: &Audience) -> String {
    if text.is_empty() {
        return String::new();
    }
    format!("{}\n{text}", serde_json::json!(audience))
}

/// What is kept at `path`, for `now`. While a turn waits, somebody can join the chat or ask for
/// more to be held back, and nothing says which line came from where. The reason isn't said: it
/// could tell that there is a secret.
pub(crate) fn given_back(path: &Path, now: &Audience) -> Option<String> {
    let kept = std::fs::read_to_string(path).ok()?;
    let (audience, text) = kept.split_once('\n')?;
    let audience: Audience = serde_json::from_str(audience).ok()?;
    Some(if audience.covers(now) {
        text.to_owned()
    } else {
        "These can't be given back any more. `newest_first` has what was said lately, and your \
         next turn here opens with a new count."
            .to_owned()
    })
}

/// Where what the last turn of `session` left out is kept, for `peek_session`.
pub(crate) fn path(bundle_root: &Path, session: &str) -> PathBuf {
    let name = format!("{}.txt", crate::sanitize(session));
    bundle_root.join("state").join("left-out").join(name)
}

/// Where a turn that waits for the answer to `approval` keeps it until then.
pub(crate) fn paused(bundle_root: &Path, approval: &str) -> PathBuf {
    let name = format!("{}.txt", crate::sanitize(approval));
    bundle_root.join("state/left-out/paused").join(name)
}

/// Every copy a turn keeps for its approval, as [`paused`] names them.
pub(crate) fn all_paused(bundle_root: &Path) -> Vec<PathBuf> {
    let kept = std::fs::read_dir(bundle_root.join("state/left-out/paused"));
    (kept.into_iter().flatten().flatten())
        .map(|file| file.path())
        .collect()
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
        What::Norms => of("more norm or impression", "more norms and impressions"),
        What::Promises => of("more promise", "more promises") + ", not due yet",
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

    fn stays(text: &str) -> Piece {
        text.to_owned().into()
    }

    fn sent(text: &str) -> Piece {
        Piece::waits(text.into(), What::Sent, 1)
    }

    /// A context with something that waits before its board, on it and after it.
    fn context(board: bool) -> (String, CanWait) {
        let about = |text: &str| Piece::waits(text.into(), What::About, 2);
        let alive = Piece::waits("alive".into(), What::Alive, 1);
        let running = Piece::waits("\nbusy".into(), What::Running, 3);
        let (mut text, mut waits) = ("who".to_owned(), CanWait::default());
        waits.read = "`look {}` reads them".into();
        waits.push(
            &mut text,
            vec![stays("Sam"), about(": tea"), stays("\na limit")],
        );
        if board {
            let sends = [sent("\nsent b"), sent("\nsent a")];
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
        assert_eq!(waits.left_out_of(&whole), "");
        waits.hide();
        // The whole line, as ": tea" alone wouldn't say whose.
        let gone = waits.left_out_of(&whole);
        assert_eq!(gone, "Sam: tea\nbusy\nsent b\nsent a\nalive");
        let mut text = whole.clone();
        let board = waits.apply(&mut text, whole.len());
        let said = "- not shown, for room: 2 sends to other chats, 3 turns in flight, 2 things \
                    about the people here, how lively this chat is. `look {}` reads them.";
        assert_eq!(text, format!("who\nSam\na limit\nnow:\nowed\n{said}"));
        assert_eq!(text.len(), waits.bytes(whole.len()));
        assert_eq!(board, format!("\nnow:\nowed\n{said}").len());

        // With no board it goes where what follows starts.
        let (whole, mut waits) = context(false);
        waits.hide();
        let mut text = whole.clone();
        assert_eq!(waits.apply(&mut text, whole.len()), 0);
        assert!(text.starts_with("who\nSam\na limit\n- not shown"), "{text}");
        assert_eq!(text.len(), waits.bytes(whole.len()));
    }

    #[test]
    fn norms_and_promises_name_their_room_once() {
        let said = |kinds: &[What], room: Option<&str>| {
            let (mut text, mut waits) = (String::new(), CanWait::default());
            waits.room = room.map(str::to_owned);
            let pieces = kinds.iter().map(|what| Piece::waits("x".into(), *what, 2));
            waits.push(&mut text, pieces.collect());
            waits.hide();
            waits.left_out().unwrap()
        };
        let call = |both: &str| {
            format!(" ({both}call impressions with the person, or with room \"a2a:fern\").")
        };
        let room = Some("a2a:fern");
        assert!(said(&[What::Norms, What::Promises], room).ends_with(&call("for both, ")));
        assert!(said(&[What::Promises], room).ends_with(&call("")));
        assert!(!said(&[What::Sent], room).contains("impressions"));
        assert!(!said(&[What::Norms], None).contains("call"));
    }

    #[test]
    fn every_size_keeps_to_its_room_and_shows_the_first_kinds_first() {
        let (whole, mut waits) = context(true);
        waits.hide();
        let least = waits.bytes(whole.len());
        let mut shown = Vec::new();
        for room in least..least + 200 {
            waits.hide();
            waits.show(What::Sent..=What::Promises, |b| b <= room, whole.len());
            let mut text = whole.clone();
            waits.apply(&mut text, whole.len());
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
        let pieces = || vec![stays("say open"), sent(" sesame")];
        let told = redacted(pieces(), hide);
        assert_eq!(told, [stays("say [hidden]")]);
        let told = redacted(pieces(), |text| text.replace("sesame", "[hidden]"));
        assert_eq!(told, [stays("say open"), sent(" [hidden]")]);
    }
}
