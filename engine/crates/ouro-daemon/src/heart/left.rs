//! Gives a card's step that nobody is on a turn to go on with it: one whose helper stopped, whose
//! date has come, that nobody ever started, or whose question was never asked. Where Desk's work
//! starter (`work serve`) serves the desk, that opens a worker for them, so this starts nothing.

use super::asks_to_cards::{NOT_HERE, slashed};
use super::cards::{card_field, find_card, live_card_files};
use super::untold::{Step, steps, time, waits_until};
use crate::proprioception::card_words::CardDesks;
use crate::proprioception::now_board::{View, names};
use crate::proprioception::related::step;
use ouro_arc::{ArcStore, ScheduledTask};
use ouro_core::Trust;
use ouro_core::exec::OutputOnceEnded;
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

const MINUTE: u64 = 60 * 1000;
/// Whoever wrote on the card last may still be at it. Chosen for #6389 on 2027-01-02; a guess,
/// not measured.
const QUIET_MS: u64 = 60 * MINUTE;
/// On a desk the agent shares, people and other agents work in sessions that can't be seen here.
/// Chosen for #6389 on 2027-01-02; a guess, not measured.
const SHARED_QUIET_MS: u64 = 24 * 60 * MINUTE;
const AGAIN_AFTER_MS: u64 = 60 * MINUTE;
// 3 turns: the worker on #6389 2027-01-02, so that with ASK_TURNS_LIMIT a step where nothing
// changes gets the five turns the issue allows at most; guess, not measured
const TURNS_LIMIT: usize = 3;
// 2 turns: the worker on #6389 2027-01-02, one and another if that one broke off or the step got
// another question; guess, not measured
const ASK_TURNS_LIMIT: usize = 2;
// 3 turns: the worker on #6389 2027-01-02, so that a desk full of old cards doesn't keep the
// agent from everything else; guess, not measured
const AT_ONCE_LIMIT: usize = 3;
const TASK: &str = "left-";

/// How long after its last look a starter still counts as running: it looks at least every 10
/// minutes, and a look can take a while.
pub(super) const STARTER_MS: u64 = 30 * MINUTE;
/// How many looks in a row, 5 minutes apart, don't find a starter before it counts as gone. After
/// the machine slept it has yet to look again, and its last look seems long ago.
const STARTER_GONE_LOOKS: u8 = 6;

/// The repositories of the desks a starter serves, and how many looks each still counts for. `None`
/// before the first look.
pub(crate) type Starters = Option<BTreeMap<String, u8>>;

/// Whether the task `id` is such a turn, as [`super::untold::is_turn`]. One that says what a chat's
/// turn left out begins with `left-out-`.
pub(super) fn is_turn(id: &str) -> bool {
    id.strip_prefix(TASK)
        .is_some_and(|rest| !rest.starts_with("out-"))
}

/// Where Desk's work starter keeps what it knows, as its `workHome` has it.
pub(crate) fn work_home() -> Option<PathBuf> {
    let set = std::env::var_os("XDG_STATE_HOME").map(PathBuf::from);
    let state = set.filter(|dir| dir.is_absolute()).or_else(|| {
        let home = ouro_mind::user_home_dir()?;
        Some(home.join(".local/state"))
    })?;
    Some(state.join("ouroboros-skills/desk/work"))
}

/// The repository that `dir` is a clone of, however its address is written.
fn repo_of(dir: &Path) -> Option<String> {
    let mut git = super::git::git_in(dir);
    git.args(["config", "--get", "remote.origin.url"]);
    let out = git.output_once_ended().ok()?;
    if !out.status.success() {
        return None;
    }
    let url = String::from_utf8(out.stdout).ok()?.trim().to_lowercase();
    let (web, rest) = match url.split_once("://") {
        Some((_, rest)) => (true, rest.to_string()),
        None => (false, url),
    };
    let (host, path) = rest.split_once('/').unwrap_or((&rest, ""));
    let host = host.rsplit('@').next().unwrap_or_default();
    // `git@github.com:her/desk.git`
    let host = if web {
        host.into()
    } else {
        host.replacen(':', "/", 1)
    };
    let repo = format!("{host}/{path}");
    let repo = repo.trim_end_matches('/');
    Some(repo.strip_suffix(".git").unwrap_or(repo).to_string()).filter(|r| !r.is_empty())
}

/// The repositories of the desks that a starter running on this machine serves. It writes
/// `serve.json` at each look and keeps a clone of each desk beside it. With `ever`, one that
/// stopped looking counts too.
fn served_here(work_home: &Path, ever: bool) -> Vec<String> {
    let looked = std::fs::metadata(work_home.join("serve.json")).and_then(|m| m.modified());
    let Ok(looked) = looked else {
        return Vec::new();
    };
    let since = SystemTime::now().duration_since(looked).unwrap_or_default();
    if !ever && since >= Duration::from_millis(STARTER_MS) {
        return Vec::new();
    }
    let found = std::fs::read_dir(work_home).into_iter().flatten().flatten();
    let desks = found.filter(|entry| {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        // One with a dot is still being cloned.
        name.starts_with("desk-") && !name.contains('.')
    });
    let mut repos: Vec<_> = desks.filter_map(|desk| repo_of(&desk.path())).collect();
    repos.sort();
    repos
}

/// What people asked for, in the words the card keeps.
fn asked(card: &str) -> String {
    let mut within = false;
    let lines = card.lines().filter(|line| {
        if let Some(title) = line.strip_prefix("## ") {
            within = title.starts_with("Asked") || title.trim_end() == "The ask";
        }
        within
    });
    lines.collect::<Vec<_>>().join("\n")
}

/// A card without a table of steps is one step: its next one.
fn whole(card: &str, status: &str) -> Step {
    let next = card.split_once("Next step").map_or("", |(_, next)| next);
    Step {
        name: "the whole card, which has no steps".into(),
        depends_on: Vec::new(),
        state: if status == "blocked" {
            "blocked"
        } else {
            "pending"
        }
        .into(),
        evidence: next.split("\n#").next().unwrap_or_default().into(),
    }
}

/// The cards a step was handed to.
fn handed_to(evidence: &str) -> impl Iterator<Item = &str> {
    let ends = |c: char| c.is_whitespace() || "`,;)".contains(c);
    let cards = evidence.split("task:").skip(1);
    let cards = cards.filter_map(move |rest| rest.split(ends).next());
    let there = evidence.contains(NOT_HERE).then_some(evidence);
    let there = there.and_then(|e| e.split_once("` on `")?.1.split('`').next());
    cards.map(|id| id.trim_end_matches('.')).chain(there)
}

/// The card's next step, without the log that can follow it or quote one.
fn next_step(card: &str) -> String {
    const LABEL: &str = "**Next step:**";
    let lines: Vec<_> = card.lines().collect();
    let at = lines
        .iter()
        .position(|l| l.starts_with(LABEL) || l.trim_end() == "## Next step");
    let Some(at) = at else {
        return String::new();
    };
    let mut next = lines[at + 1..].to_vec();
    match lines[at].strip_prefix(LABEL) {
        Some(said) => next.insert(0, said),
        None => next = next.into_iter().skip_while(|l| l.is_empty()).collect(),
    }
    if next.first().is_some_and(|l| l.starts_with('#')) {
        return String::new();
    }
    step(&next).0.join("\n")
}

/// The card `id`, unless it is over.
fn open_card(bundle_root: &Path, id: &str) -> Option<String> {
    let card = find_card(bundle_root, id).filter(|card| !card.archived)?;
    let over = matches!(&*card_field(&card.text, "status"), "done" | "cancelled");
    (!over).then_some(card.text)
}

/// An open step of another card that is the same work.
struct Also {
    card: String,
    step: String,
    /// The other steps of that card.
    others: Vec<String>,
}

impl Also {
    /// What `link`, such as `trips/boat#book`, points to, if that is still open.
    fn of(bundle_root: &Path, link: &str) -> Option<Self> {
        let (card, step) = link.split_once('#')?;
        let step = step.trim_end_matches(['.', ':']);
        let card = plain_id(card)?;
        let all = steps(&open_card(bundle_root, &card)?)?;
        let (this, others): (Vec<_>, Vec<_>) = all.into_iter().partition(|s| s.name == step);
        this.iter().any(|s| !s.settled()).then(|| Self {
            card,
            step: step.into(),
            others: others.into_iter().map(|s| s.name).collect(),
        })
    }

    /// Whether the live task `id` with these `words` is at it. One that names another step or card
    /// too may be at that, and only mention this one.
    fn is_at(&self, id: &str, words: &str, desks: &CardDesks) -> bool {
        if is_turn(id) {
            let about = about_in(words);
            return about["step"] == *self.step
                && about["card"].as_str().and_then(plain_id).as_ref() == Some(&self.card);
        }
        // A name of one word, such as `book`, can stand in a text that means something else.
        let stated = self.step.contains('-') && names(words, &self.step)
            || names(words, &of_card(&self.card, &self.step));
        stated
            && names(words, &self.card)
            && !self.others.iter().any(|other| names(words, other))
            && desks.named(words, []).iter().all(|card| *card == self.card)
    }
}

/// `track/slug`, without the desk or the folders before it.
fn plain_id(card: &str) -> Option<String> {
    let mut path = card.rsplit('/');
    let (slug, track) = (path.next()?, path.next()?);
    Some(format!("{track}/{slug}"))
}

/// What the card says of who has one of its open steps.
struct Says {
    /// Where the id of whatever has it can stand.
    who: String,
    also: Vec<Also>,
}

impl Says {
    /// `evidence` is what the step's row says, if the card has rows. `alone` is whether no other
    /// work is open on the card: what it says as a whole can be about any of it.
    fn of(bundle_root: &Path, card: &str, step: &str, evidence: Option<&str>, alone: bool) -> Self {
        let ask = card.lines().skip_while(|l| l.trim_end() != "## The ask");
        let ask = ask.skip(1).take_while(|l| !l.starts_with("## "));
        let part = format!("- `{step}`:");
        let (mut who, mut also) = (vec![evidence.unwrap_or_default().to_string()], None);
        for line in ask {
            if line.starts_with("- Kept by:") && alone {
                who.push(line.into());
            } else if line.starts_with(&part) {
                let link = line.split_once("(also `").map(|(_, link)| link);
                also = link.and_then(|link| link.split('`').next());
            }
        }
        if alone {
            who.push(next_step(card));
        }
        let who = who.join("\n");
        let ends = |c: char| c.is_whitespace() || "`,;()".contains(c);
        let links = who.split(ends).chain(also);
        Self {
            also: links.filter_map(|l| Also::of(bundle_root, l)).collect(),
            who,
        }
    }

    /// Whether any of `live`, each an id and its words, has the step.
    fn has_any(&self, live: &[(String, String)], desks: &CardDesks) -> bool {
        live.iter().any(|(id, words)| {
            // An id of one word, such as `harbour`, can stand in a text that means something else.
            id.contains('-') && names(&self.who, id)
                || (self.also.iter()).any(|also| also.is_at(id, words, desks))
        })
    }
}

/// A step that may have nobody on it.
struct Left {
    /// `track/slug`, as a task or a watch names it.
    id: String,
    /// The same after its desk's name.
    card: String,
    step: String,
    asked: String,
    /// It has a question for somebody, and nothing says when to look again.
    asks: bool,
    /// The same while nothing came of it: what the agent notes on the step doesn't change it.
    key: String,
    due_ms: u64,
    /// What the step says, up to its last question mark if it has one.
    question: String,
    says: Says,
}

/// A step as the copies tell each other that something has it.
fn of_card(id: &str, step: &str) -> String {
    format!("{id}#{step}")
}

/// The unsettled steps of the card `id` that its words don't say anybody else has.
fn open_steps(bundle_root: &Path, id: &str, text: &str, quiet_ms: u64) -> Vec<Left> {
    let status = card_field(text, "status");
    // A `drafting` card is still being talked through.
    if !matches!(&*status, "processing" | "validating" | "blocked") {
        return Vec::new();
    }
    let rows = text.lines().any(|l| l.trim_end() == "## Steps");
    let all = match rows {
        true => steps(text).unwrap_or_default(),
        false => vec![whole(text, &status)],
    };
    let asked = asked(text);
    let mut settled: Vec<_> = all
        .iter()
        .filter(|s| s.settled())
        .map(|s| &*s.name)
        .collect();
    settled.sort_unstable();
    let updated = time(&card_field(text, "updated")).unwrap_or_default();
    let live = |id: &str| open_card(bundle_root, id).is_some();
    let alone = all.iter().filter(|s| !s.settled() && !s.tells()).count() == 1;
    let left = |step: &Step| {
        // What it said before it got its reason no longer counts.
        let evidence = step.evidence.split("(was: ").next().unwrap_or_default();
        let until = waits_until(evidence);
        let mut handed = handed_to(evidence).peekable();
        let waits = until.is_some()
            || handed.peek().is_some()
            || evidence.to_lowercase().contains("waits for ");
        let free = |name: &String| all.iter().all(|s| s.name != *name || s.settled());
        let (stage, open) = match &*step.state {
            "pending" => ("open", step.depends_on.iter().all(free)),
            "blocked" => ("open", step.depends_on.iter().all(free)),
            "in progress" => ("open", true),
            stage @ ("in review" | "merged") => (stage, true),
            _ => ("", false),
        };
        // On a card that waits as a whole, only what it waits for can be looked at.
        let open = open && (status != "blocked" || step.state == "blocked" || until.is_some());
        if step.settled() || step.tells() || !open || handed.any(live) {
            return None;
        }
        let asks = step.state == "blocked" && !waits;
        // A question is asked once, whatever else on the card moves.
        let around = if asks { &[][..] } else { &settled[..] };
        let tried = json!([id, step.name, asks, stage, asked, around]).to_string();
        Some(Left {
            id: id.into(),
            card: id.into(),
            step: step.name.clone(),
            asked: asked.clone(),
            asks,
            key: crate::sha256_hex(tried.as_bytes())[..16].into(),
            question: evidence
                .rfind('?')
                .map_or(evidence, |mark| &evidence[..=mark])
                .trim()
                .into(),
            due_ms: (updated + quiet_ms).max(until.unwrap_or_default()),
            says: Says::of(
                bundle_root,
                text,
                &step.name,
                rows.then_some(evidence),
                alone,
            ),
        })
    };
    all.iter().filter_map(left).collect()
}

/// [`open_steps`] of every card on the desk at `root`.
fn left_on(bundle_root: &Path, root: &Path, quiet_ms: u64) -> Vec<Left> {
    let mut left = Vec::new();
    for file in live_card_files(root) {
        let Ok(text) = std::fs::read_to_string(&file) else {
            continue;
        };
        let id = file.parent().and_then(|dir| dir.strip_prefix(root).ok());
        let id = slashed(id.unwrap_or(&file));
        left.extend(open_steps(bundle_root, &id, &text, quiet_ms));
    }
    left
}

/// When the step's next turn is due, by the `last` of the `had` it had. None while one is under way
/// or nothing is left to try.
fn next_due(left: &Left, had: usize, last: Option<&ScheduledTask>) -> Option<u64> {
    let Some(last) = last else {
        return Some(left.due_ms);
    };
    let ran = last.last_run_ms.or(last.created_at_ms).unwrap_or_default();
    let before = question_in(&last.prompt);
    // Without a question mark, nothing shows where a need ends and a note on it begins.
    let noted = !before.is_empty() && !before.ends_with('?') && left.question.starts_with(&before);
    let asked = last.status == "completed" && (left.question == before || noted);
    let enough = match left.asks {
        true => asked || had >= ASK_TURNS_LIMIT,
        false => had >= TURNS_LIMIT,
    };
    if enough || matches!(&*last.status, "active" | "running" | "cancelled") {
        return None;
    }
    Some(left.due_ms.max(ran + AGAIN_AFTER_MS))
}

/// What `prompt` told a turn of its step.
fn about_in(prompt: &str) -> serde_json::Value {
    let about = prompt.find('{').map_or("", |at| &prompt[at..]);
    let about = about.lines().next().unwrap_or_default();
    serde_json::from_str(about).unwrap_or_default()
}

/// The question that `prompt` gave a turn.
fn question_in(prompt: &str) -> String {
    let about = about_in(prompt);
    about["question"].as_str().unwrap_or_default().into()
}

fn prompt(left: &Left, had: usize) -> String {
    let what = match left.asks {
        true => {
            "A step on a desk card is blocked, and nothing on the card says what it waits for. \
             This turn was started to see that its question really reaches somebody"
        }
        false => {
            "A step on a desk card is still open, and nobody seems to be on it: nothing that is \
             running, scheduled or watching names the card. This turn was started to go on with it"
        }
    };
    let mut about = json!({"card": left.card, "step": left.step, "asked": left.asked});
    if left.asks {
        about["question"] = json!(left.question);
    }
    let mut prompt = format!(
        "{what}: {}\n\n\
         Read the card and its log first, as they are now. If the step is settled, or somebody \
         is at it after all, stop and leave it to them.\n\n\
         If the step or a chat shows that its question was handed to that chat, look there for \
         what came of it, and don't send it there again. If they have answered, go on with the \
         step now. If the step was only to tell them and the chat did, settle it. If they were \
         asked and haven't answered, or nothing shows what the chat did, \
         leave the step `blocked`, say so on it, and take its `Look again by:` off. If the chat \
         decided not to ask, go by its reason.\n\n",
        about
    );
    prompt.push_str(match left.asks {
        true => {
            "Find the question, and look in the chat of the person it is for. If it was asked \
             there and they haven't answered, don't ask again: say on the step when and where it \
             was asked, and leave it `blocked`. If they have answered, go on with the step now. \
             If it was never asked or handed over, ask it there now with `send_message`, in your \
             own words and with what they need to answer it. Then say so on the step, as below.\n\n\
             If you can settle it without them, don't ask: do that and go on with the step."
        }
        false => {
            "Then read what the person asked for, in their own words. If they were only thinking \
             aloud and nobody told you to go ahead, don't start: set the step to `dropped` and \
             give that as the reason, or set the card to `drafting` if all of it is still being \
             talked through.\n\n\
             Otherwise go on with the step now. If somebody was on it before, find out why they \
             stopped, and go on from what they left. Don't do again what is done."
        }
    });
    prompt.push_str(&format!(
        "\n\nA note on the card wakes nobody, so before you stop, leave the step in one of \
         these ways:\n\
         - Finished: settle it, with what shows it. If the card has no step for telling the \
         person, tell them, unless it says not to send them a separate message. If the result of \
         `send_message` says `handed`, they haven't been told yet: that chat decides what to say. \
         So if this step is to tell them, leave it `pending` instead, say on it when you handed \
         it to which chat, and add `Look again by:` and a time about an hour from now. What the \
         step or a chat shows was handed over already, don't send again: look in that chat and settle the \
         step with what came of it.\n\
         - Waiting for something that will happen: set a watch or a scheduled task whose words \
         name `{}`, and say on the step what it waits for. If you can only look again later, \
         write `Look again by:` and a time such as 2027-01-05T10:00Z on the step: a turn starts \
         then.\n\
         - Needing the person: ask them in their chat in this same turn, then set the step to \
         `blocked` with the question and when and where you asked it. If the result of \
         `send_message` says `handed`, they haven't been asked yet: that chat decides what to say. \
         Then say on the step when you handed it to which chat instead, with `Look again by:` and \
         a time about an hour from now.\n\
         - Not possible for you: open an issue where it can be fixed, link it on the step, set \
         the step to `dropped` with why, and tell the person once.",
        left.id
    ));
    if had > 0 {
        prompt.push_str(
            "\n\nAn earlier turn was started for this and nothing came of it. Find out why \
             before you try the same again.",
        );
    }
    if !left.asks && had + 1 >= TURNS_LIMIT {
        prompt.push_str(
            " This is the last one that starts by itself, whatever time the step names, until \
             another step is settled or they ask for more. So don't put it off again: finish it, \
             ask the person for what only they can decide or must approve, or open the issue. If \
             what you ask or tell them is only handed to a chat, set the step to `blocked` with \
             what you handed over, when and to which chat, and leave `Look again by:` out: one \
             more turn then looks what came of it.",
        );
    }
    prompt
}

impl crate::Daemon {
    /// The repositories of the desks a starter on this machine serves.
    pub(super) fn desks_served_here(&self) -> Vec<String> {
        self.work_home
            .as_deref()
            .map(|home| served_here(home, false))
            .unwrap_or_default()
    }

    /// The repositories of the desks that a starter serves, here or on the machine of another copy.
    fn desks_served(&self) -> Vec<String> {
        let mut starters = self.starters.lock().unwrap_or_else(|e| e.into_inner());
        let first = starters.is_none();
        let known = starters.get_or_insert_default();
        known.retain(|_, looks| {
            *looks -= 1;
            *looks > 0
        });
        let here = self.work_home.as_deref();
        let here = here.map(|home| served_here(home, first));
        let there = self.copies().map(|copies| copies.desks_served(first));
        let found = here.into_iter().chain(there).flatten();
        known.extend(found.map(|repo| (repo, STARTER_GONE_LOOKS)));
        known.keys().cloned().collect()
    }

    /// The open cards that something is on, and as [`of_card`] the steps that something has whose
    /// words needn't name their card.
    fn what_is_on(
        &self,
        arc: &ArcStore,
        copies: Option<&super::copies::Copies>,
        now_ms: u64,
    ) -> ouro_arc::Result<BTreeSet<String>> {
        let bundle = self.bundle();
        let view = View {
            arc,
            copies,
            bundle_root: bundle.root(),
            steering: &self.steering,
            session: "",
            friend_id: None,
            whole: true,
            // It only finds which cards are busy; nobody is shown its words.
            shown: Default::default(),
            hours: 0,
            no_calls: None,
        };
        let mut on = view.busy_cards(now_ms)?;
        let live = view.live_work(now_ms)?;
        let desks = CardDesks::read(bundle.root());
        for (_, root) in ouro_mind::bundle::desk_roots(bundle.root()) {
            let left = left_on(bundle.root(), &root, 0);
            let held = left.iter().filter(|step| step.says.has_any(&live, &desks));
            on.extend(held.map(|step| of_card(&step.id, &step.step)));
        }
        Ok(on)
    }

    /// The other copies look at the same cards, and can't see what goes on here.
    pub(super) fn tell_copies_what_is_on(
        &self,
        arc: &ArcStore,
        now_ms: u64,
    ) -> ouro_arc::Result<()> {
        if self.copies().is_some() {
            let on = self.what_is_on(arc, None, now_ms)?.into_iter().collect();
            *self.on_cards.lock().unwrap_or_else(|e| e.into_inner()) = on;
        }
        Ok(())
    }

    /// Starts at most one turn a look, and none for a card that anything is on or a step that
    /// anything has.
    pub(super) fn go_on_with_left_steps(
        &self,
        arc: &ArcStore,
        now_ms: u64,
    ) -> ouro_arc::Result<()> {
        let served = self.desks_served();
        self.tell_copies_what_is_on(arc, now_ms)?;
        let bundle = self.bundle();
        let copies = self.copies();
        let unsure = copies.is_some_and(|c| c.turn("left") == super::copies::Turn::Unsure);
        if arc.flag(crate::PAUSE_CONTROL_FLAG)? || unsure {
            return Ok(());
        }
        let mut left = Vec::new();
        for (desk, root) in ouro_mind::bundle::desk_roots(bundle.root()) {
            let quiet_ms = if desk.is_some() {
                SHARED_QUIET_MS
            } else {
                QUIET_MS
            };
            let mut here = left_on(bundle.root(), &root, quiet_ms);
            here.retain(|step| step.due_ms <= now_ms);
            if here.is_empty() || repo_of(&root).is_some_and(|repo| served.contains(&repo)) {
                continue;
            }
            if let Some(desk) = &desk {
                for step in &mut here {
                    step.card = format!("{desk}/{}", step.id);
                    step.key = crate::sha256_hex(format!("{desk} {}", step.key).as_bytes());
                    // unseen: a hash, for the id of the task
                    step.key.truncate(16);
                }
            }
            left.extend(here);
        }
        if left.is_empty() {
            return Ok(());
        }
        let mut turns: Vec<_> = arc.list_scheduled_tasks()?;
        turns.retain(|t| is_turn(&t.id));
        let number = |t: &ScheduledTask| t.id.rsplit('-').next()?.parse::<usize>().ok();
        turns.sort_by_key(number);
        let under_way = |t: &&ScheduledTask| matches!(&*t.status, "active" | "running");
        if turns.iter().filter(under_way).count() >= AT_ONCE_LIMIT {
            return Ok(());
        }
        let due = left.iter().filter_map(|step| {
            let id = format!("{TASK}{}-", step.key);
            let last = turns.iter().rfind(|t| t.id.starts_with(&id));
            // A copy that was away may know only the later ones.
            let had = last.and_then(number).map_or(0, |n| n + 1);
            let due_ms = next_due(step, had, last).filter(|due| *due <= now_ms)?;
            Some((had, due_ms, step))
        });
        let mut due: Vec<_> = due.collect();
        if due.is_empty() {
            return Ok(());
        }
        let on = self.what_is_on(arc, copies, now_ms)?;
        due.retain(|(.., step)| {
            !on.contains(&step.id) && !on.contains(&of_card(&step.id, &step.step))
        });
        // What was left last comes first, as somebody may still wait for it.
        let first = due
            .into_iter()
            .min_by_key(|(had, due_ms, step)| (*had, std::cmp::Reverse(*due_ms), &step.key));
        let Some((had, due_ms, step)) = first else {
            return Ok(());
        };
        // As in `tell_of_finished_cards`: every copy makes the same one, and one of them runs it.
        let mut task = arc.wake_task(
            format!("{TASK}{}-{had}", step.key),
            "Go on with a card's step that nobody is on".into(),
            prompt(step, had),
            Trust::Family.as_str(),
            now_ms,
        );
        task.next_run_ms = Some(due_ms);
        task.machine_id = None;
        arc.create_local_task(&task, None)?;
        self.mark_snapshots_dirty();
        Ok(())
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn a_desk_is_the_same_however_its_address_is_written() {
        let dir = tempfile::tempdir().unwrap();
        let git = |args: &[&str]| {
            let mut git = super::super::git::git_in(dir.path());
            assert!(git.args(args).status().unwrap().success());
        };
        git(&["init", "-q"]);
        assert_eq!(repo_of(dir.path()), None);
        for url in [
            "https://github.com/Her/desk.git",
            "https://x@github.com/her/desk/",
            "git@github.com:her/desk.git",
            "ssh://git@github.com/her/desk",
        ] {
            git(&["config", "remote.origin.url", url]);
            let repo = repo_of(dir.path()).unwrap();
            assert_eq!(repo, "github.com/her/desk", "{url}");
        }
    }

    /// Which steps are due a turn at noon, and whether it is to ask.
    fn due(status: &str, rows: &str) -> Vec<(String, bool)> {
        let dir = tempfile::tempdir().unwrap();
        let other = |slug: &str, status: &str| {
            let dir = dir.path().join("desk/trips").join(slug);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("task.md"), format!("---\nstatus: {status}\n---\n")).unwrap();
        };
        other("party", "processing");
        other("lunch", "done");
        let card = format!(
            "---\nstatus: {status}\nupdated: '2026-12-10T10:00:00Z'\n---\n{}",
            match rows.starts_with('|') {
                true => format!(
                    "## Steps\n\n| Step | Depends on | Repo | State | Evidence |\n\
                     |---|---|---|---|---|\n{rows}\n"
                ),
                false => rows.into(),
            }
        );
        let noon = time("2026-12-10T12:00:00Z").unwrap();
        let left = open_steps(dir.path(), "trips/boat", &card, QUIET_MS);
        let due = left.into_iter().filter(|s| s.due_ms <= noon);
        due.map(|s| (s.step, s.asks)).collect()
    }

    #[test]
    fn a_step_is_left_unless_the_card_says_who_has_it_or_what_it_waits_for() {
        let go = || vec![("book".to_string(), false)];
        let ask = || vec![("book".to_string(), true)];
        for (state, evidence, left) in [
            ("in progress", "", go()),
            ("in review", "https://github.com/a/b/pull/1", go()),
            ("pending", "", go()),
            ("pending", "Waits for a/b#1 to merge", go()),
            ("pending", "Waits for 2026-12-10T11:30Z", go()),
            ("in progress", "Look again by: 2026-12-11", vec![]),
            ("blocked", "Waits for 2026-12-11", vec![]),
            ("blocked", "Look again by: 2026-12-10T11:30Z", go()),
            ("blocked", "Which boat?", ask()),
            (
                "blocked",
                "Which boat? (was: Look again by: 2026-12-11)",
                ask(),
            ),
            ("blocked", "task:trips/party", vec![]),
            ("blocked", "task:trips/lunch", go()),
            (
                "blocked",
                "Step `cake` on `trips/party`: do it there, not here",
                vec![],
            ),
            (
                "blocked",
                "Step `cake` on `trips/lunch`: do it there, not here",
                go(),
            ),
            ("delivered", "", vec![]),
            ("dropped", "", vec![]),
        ] {
            let row = format!("| book | — | — | {state} | {evidence} |");
            assert_eq!(due("processing", &row), left, "{state}: {evidence}");
        }
        assert_eq!(
            due("processing", "| tell-the-person | — | — | pending | |"),
            []
        );
        let after = "| book | — | — | in progress | |\n| pack | book | — | pending | |";
        assert_eq!(due("processing", after), go());
    }

    #[test]
    fn only_a_card_that_got_a_go_has_steps_left() {
        let row = "| book | — | — | pending | Look again by: 2026-12-10T09:00Z |";
        assert_eq!(due("drafting", row), []);
        assert_eq!(due("paused", row), []);
        assert_eq!(due("blocked", "| book | — | — | pending | |"), []);
        assert_eq!(
            due("blocked", "| book | — | — | blocked | Which? |").len(),
            1
        );
        assert_eq!(due("processing", "## Next step\n\nBook it.\n").len(), 1);
        assert_eq!(
            due("processing", "**Next step:** Waits for 2026-12-11\n"),
            []
        );
    }
}
