//! Gives the agent a short list of what one person has open when they ask how everything is going.
//! Agents answered that with what they had touched last and called it the rest: in 96 replays of a
//! real ask, none of 48 answers without this list covered everything, and 47 of 48 with it did
//! (2 January 2027).
//!
//! The agent's own model is asked whether the message is such an ask, and then to make the list from
//! the asks on its desks' cards. Both run beside the turn, and the list comes with the result of the
//! first text it sends them. Only an ask for everything has the turn wait, for the rest of the list.
//! Handed over as news of its own instead, it made answers wrong more often (96 replays).

use super::applies::{MESSAGE, MOST_TO_READ, field, last, one_line};
use crate::hands::memory_reader::MemoryReader;
use crate::heart::cards::{card_field, live_card_files};
use ouro_core::cut::cut;
use ouro_core::redact::SecretRedactor;
use ouro_core::telemetry::{Level, TelemetryEvent, Turn};
use ouro_core::waiting::Waiting;
use ouro_core::{
    CancelToken, ToolCall, ToolContext, ToolDescriptor, ToolExecutor, ToolOutcome, Trust,
};
use ouro_mind::bundle::DeskRoots;
use ouro_mind::prompt::neutralize_turn_context_tags;
use ouro_sense_host::friends::{BundleFriends, FriendDirectory};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError, mpsc};
use std::time::Duration;

/// How long each answer may take before the turn goes on without the list. Chosen 2 January 2027 by
/// the agent building this: half of 400 first answers took under 1.3 s, which nobody waits for, and
/// the slowest of 12 lists 9.2 s, which the person does. A guess at what a slow one needs.
const ASKING: Duration = Duration::from_secs(20);
const LISTING: Duration = Duration::from_secs(20);

/// How often a turn that waits for the list looks whether it was stopped. A guess: soon enough that
/// nobody notices.
const LOOK: Duration = Duration::from_millis(50);

/// How much of an ask's words, and how many of its open parts and how much of each, the model reads.
/// As in the replays of 2 January 2027, where 140 asks were cut like this.
const WORDS: usize = 220;
const PARTS: usize = 4;
const PART: usize = 140;

const ASKS: &str = r#"Do they ask how everything, or everything else, is going: an overview across their things, so that leaving one of them out would leave the answer incomplete? Not when they ask about one thing or a few they name, or how the rest of one piece of work is going, ask for updates later, ask why something is stuck, or refer back to what was said. Answer with JSON only: {"asked":true} or {"asked":false}"#;

const LIST: &str = r#"When they ask "how's everything?", which things would they expect to hear about? List them from the asks alone.
- A thing is a product or app, or a goal you can see is met or not. An app counts once for each place it runs, and its website is a thing of its own.
- Give a product only its plain name, as they'd say it, without what they want done to it. Give a goal as the result somebody could look up today and find true or not, in their words, never as a theme or a name for how the work is organized.
- Leave out ways of working, promises about how to behave, single chores and one-off fixes. A part, a check or a shared piece of something belongs to that thing. Goals about looking after the same work are one thing: join them, naming each. But something they say keeps going wrong is a thing of its own, named as what goes wrong.
- At most 20, most important first, going by how many asks are about it and how strongly they put it.
Answer with JSON only: {"things":["one to eight plain words", ...]}"#;

/// What the agent is told with the list. Other words did worse in the replays, so a change to these
/// needs new ones.
const USE: &str = r#"They asked how everything is, and these are the main open things of theirs. Name them all in the answer, an app once for each place it runs. Give details only for the few that matter most now, and name the rest in one last line as "still open: a, b, c": that's all this list shows, so don't add that one hasn't happened, hasn't started or has no news unless you read that just now. The one exception is a thing you have news on that you're keeping to tell them at another time: leave it out altogether, and don't say, hint or promise that there is more to come. Keep the whole as short as it would have been without this list."#;

/// What one person has open, as the agent is told it.
#[derive(Debug, PartialEq)]
struct Listed {
    things: Vec<String>,
    note: String,
}

/// The list for one turn, while it is made and until it is shown.
pub(crate) struct OpenThings {
    /// Whether they asked how everything is, so that a list is being made.
    asked: Arc<AtomicBool>,
    made: Mutex<Option<mpsc::Receiver<Listed>>>,
    asking: CancelToken,
}

impl OpenThings {
    /// Starts on the list for `friend`, who wrote `message` and is alone with the agent: what they
    /// asked for is shown to nobody else.
    pub(crate) fn start(
        reader: Arc<MemoryReader>,
        redactor: Arc<SecretRedactor>,
        root: PathBuf,
        friend: String,
        message: String,
        event: TelemetryEvent,
    ) -> Option<Self> {
        if message.trim().is_empty() {
            return None;
        }
        let asking = CancelToken::new();
        let asked = Arc::new(AtomicBool::new(false));
        let (send, made) = mpsc::channel();
        let (cancel, turn) = (asking.clone(), Turn::current());
        let says_so = Arc::clone(&asked);
        std::thread::Builder::new()
            .name("open-things".into())
            .spawn(move || {
                let _turn = Turn::enter(turn);
                let list = list(
                    &reader,
                    &redactor,
                    &root,
                    (&friend, &message),
                    &event,
                    &cancel,
                    &says_so,
                );
                if let Some(list) = list {
                    let _ = send.send(list);
                }
            })
            .ok()?;
        Some(Self {
            asked,
            made: Mutex::new(Some(made)),
            asking,
        })
    }

    /// The list, once. Waits for it only when they are known to have asked how everything is.
    fn take(&self, cancel: &CancelToken) -> Option<Listed> {
        if !self.asked.load(Ordering::SeqCst) {
            return None;
        }
        let made = self.made.lock();
        let made = made.unwrap_or_else(PoisonError::into_inner).take()?;
        loop {
            match made.recv_timeout(LOOK) {
                Ok(list) => return Some(list),
                Err(mpsc::RecvTimeoutError::Timeout) if !cancel.is_cancelled() => {}
                Err(_) => return None,
            }
        }
    }
}

impl Drop for OpenThings {
    /// The turn is over, so nobody is left to read it.
    fn drop(&mut self) {
        self.asking.cancel();
    }
}

/// A turn's tools, where the first text that reaches the person comes back with what they have open.
pub(crate) struct WithOpenThings {
    pub(crate) tools: Arc<dyn ToolExecutor>,
    pub(crate) open: OpenThings,
    pub(crate) chat: Waiting,
}

impl ToolExecutor for WithOpenThings {
    fn descriptors(&self) -> Vec<ToolDescriptor> {
        self.tools.descriptors()
    }

    fn describe_offered(&self, tools: &mut [ToolDescriptor], trust: Trust) {
        self.tools.describe_offered(tools, trust);
    }

    fn execute(&self, call: &ToolCall, ctx: &ToolContext) -> ToolOutcome {
        self.execute_cancellable(call, ctx, &CancelToken::new())
    }

    fn execute_cancellable(
        &self,
        call: &ToolCall,
        ctx: &ToolContext,
        cancel: &CancelToken,
    ) -> ToolOutcome {
        let mut outcome = self.tools.execute_cancellable(call, ctx, cancel);
        if outcome.is_error || !self.chat.reaches_them(call) {
            return outcome;
        }
        let Ok(Value::Object(mut receipt)) = serde_json::from_str(&outcome.content) else {
            return outcome;
        };
        if let Some(list) = self.open.take(cancel) {
            receipt.insert("open_things".into(), json!(list.things));
            receipt.insert("note".into(), list.note.into());
            outcome.content = Value::Object(receipt).to_string();
        }
        outcome
    }

    fn why_missing(&self, tool: &str) -> Option<String> {
        self.tools.why_missing(tool)
    }
}

fn list(
    reader: &MemoryReader,
    redactor: &SecretRedactor,
    root: &Path,
    (friend, message): (&str, &str),
    event: &TelemetryEvent,
    cancel: &CancelToken,
    says_so: &AtomicBool,
) -> Option<Listed> {
    let Asks { open, unread } = asks(root, friend);
    let lines: Vec<String> = open.iter().map(|ask| ask.line(redactor)).collect();
    let mut room = MOST_TO_READ;
    let fit = lines.iter().take_while(|line| {
        let fits = room.checked_sub(line.len());
        room = fits.unwrap_or(0);
        fits.is_some()
    });
    let fit = fit.count();
    if fit == 0 {
        return None;
    }
    let event = |step: &str| event.clone().attr("step", step);
    let message = last(&redactor.redact(message), MESSAGE);
    let text = format!("Somebody wrote this to their assistant:\n{message}\n\n{ASKS}");
    let asked = reader.ask(event("asked"), text, 1, ASKING, cancel, |answer, _| {
        field(answer, "asked")?.as_bool()
    });
    if asked != Ok(true) {
        return None;
    }
    says_so.store(true, Ordering::SeqCst);
    // told: the agent reads below how many didn't fit
    let asks = lines[..fit].join("\n");
    let text = format!(
        "Below is everything one person has asked for that is still open.\n\n{asks}\n\n{LIST}"
    );
    let things = reader.ask(event("list"), text, fit, LISTING, cancel, |answer, _| {
        let things = field(answer, "things")?;
        let things = things.as_array()?.iter().filter_map(Value::as_str);
        let things: Vec<String> = things.map(one_line).filter(|t| !t.is_empty()).collect();
        (!things.is_empty()).then_some(things)
    });
    let things = things.ok()?;
    let mut note = USE.to_string();
    if fit < lines.len() {
        note += &format!(
            " Their {} oldest asks weren't looked through for this, for room.",
            lines.len() - fit
        );
    }
    if unread {
        note += " Some of your cards couldn't be read, so more of theirs may be open.";
    }
    let clean = |text: &String| neutralize_turn_context_tags(text).into_owned();
    Some(Listed {
        things: things.iter().map(clean).collect(),
        note,
    })
}

/// One thing somebody asked for, as the card that keeps it has it.
#[derive(Debug, PartialEq)]
struct Ask {
    updated: String,
    track: String,
    title: String,
    words: String,
    /// What of it isn't done, when the card takes it apart.
    left: Vec<String>,
}

impl Ask {
    fn line(&self, redactor: &SecretRedactor) -> String {
        // Redacted first: half a secret can be too short to know.
        let clean = |text: &str, most| cut(&redactor.redact(&one_line(text)), most);
        let mut line = format!(
            "- {}, \"{}\": they said {}",
            self.track,
            clean(&self.title, WORDS),
            clean(&self.words, WORDS)
        );
        if !self.left.is_empty() {
            let more = self.left.len().saturating_sub(PARTS);
            // told: the line says how many more there are
            let mut left: Vec<String> = self
                .left
                .iter()
                .take(PARTS)
                .map(|p| clean(p, PART))
                .collect();
            if more > 0 {
                left.push(format!("{more} more"));
            }
            line += &format!("; still open: {}", left.join("; "));
        }
        line
    }
}

#[derive(Default)]
struct Asks {
    /// Those on the cards that changed last come first.
    open: Vec<Ask>,
    /// Whether a desk or a card couldn't be read.
    unread: bool,
}

/// What `friend` asked for that is still open, from every card on the agent's desks.
fn asks(root: &Path, friend: &str) -> Asks {
    let desks = DeskRoots::read(root);
    let mut asks = Asks {
        unread: desks.partial,
        ..Asks::default()
    };
    let names = names(root, friend);
    if names.is_empty() {
        return asks;
    }
    for file in desks
        .roots
        .iter()
        .flat_map(|(_, desk)| live_card_files(desk))
    {
        let Ok(card) = std::fs::read_to_string(&file) else {
            asks.unread = true;
            continue;
        };
        if matches!(
            card_field(&card, "status").as_str(),
            "" | "done" | "cancelled"
        ) {
            continue;
        }
        let folder = |up: usize| {
            let name = file.ancestors().nth(up).and_then(Path::file_name);
            name.unwrap_or_default().to_string_lossy().into_owned()
        };
        // A title folded over more lines starts with a mark and not with its words.
        let title = Some(card_field(&card, "title"))
            .filter(|t| !t.is_empty() && !t.starts_with(['>', '|']));
        let (title, updated) = (
            title.unwrap_or_else(|| folder(1)),
            card_field(&card, "updated"),
        );
        asks.open
            .extend(asked_for(&card, &names).map(|(words, left)| Ask {
                updated: updated.clone(),
                track: folder(2),
                title: title.clone(),
                words,
                left,
            }));
    }
    asks.open
        .sort_by(|a, b| (&b.updated, &a.track, &a.title).cmp(&(&a.updated, &b.track, &b.title)));
    asks
}

/// What cards call `friend`, in lowercase: their name, and its first word when nobody else the agent
/// knows has that one.
fn names(root: &Path, friend: &str) -> Vec<String> {
    let first = |name: &str| {
        name.split_whitespace()
            .next()
            .unwrap_or_default()
            .to_lowercase()
    };
    let friends = BundleFriends::new(root).records();
    let Some(own) = friends.iter().find(|f| f.id == friend) else {
        return Vec::new();
    };
    let mut names = vec![own.name.trim().to_lowercase(), first(&own.name)];
    if friends
        .iter()
        .any(|f| f.id != friend && first(&f.name) == names[1])
    {
        names.pop();
    }
    names.retain(|name| !name.is_empty());
    names.dedup();
    names
}

/// Under a card's `## Asked for`, the words of each ask of whoever goes by one of `names` that isn't
/// done, with its open parts. The desk writes one as `- **<when>, <who>:** "<words>"`, or as
/// `- **<when>, <agent> promised <who>:** …`, and its parts as check boxes under it.
fn asked_for(card: &str, names: &[String]) -> impl Iterator<Item = (String, Vec<String>)> {
    let section = card
        .lines()
        .skip_while(|l| l.trim_end() != "## Asked for")
        .skip(1);
    let mut found: Vec<(String, Vec<String>, bool)> = Vec::new();
    let mut theirs = false;
    for line in section.take_while(|l| !l.starts_with("## ")) {
        if let Some((lead, words)) = line.strip_prefix("- **").and_then(|l| l.split_once("**")) {
            theirs = lead.trim_end_matches(':').split(',').any(|part| {
                let part = part.trim().to_lowercase();
                let who = part
                    .rsplit_once(" promised ")
                    .map_or(part.as_str(), |(_, who)| who);
                names.iter().any(|name| name == who)
            });
            if theirs {
                found.push((words.trim_matches([' ', ':']).into(), Vec::new(), false));
            }
        } else if let Some((_, left, done)) = found.last_mut().filter(|_| theirs) {
            let part = line.trim_start();
            if let Some(part) = part.strip_prefix("- [ ] ") {
                left.push(part.into());
            }
            *done |= part.starts_with("- [x]") || part.starts_with("- [X]");
        }
    }
    let open = |(words, left, done): (String, Vec<String>, bool)| {
        (!done || !left.is_empty()).then_some((words, left))
    };
    found.into_iter().filter_map(open)
}

#[cfg(test)]
mod tests;
