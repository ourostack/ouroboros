//! Whether somebody said go to what a card plans, and to which of its steps.
//!
//! A go is a line of its own on the card: `**Go:** Nora, message 812: "do it". Covers: menu,
//! hours`. The agent writes it, so a turn that works with the card is told what the journal here
//! says of it: who sent those words and when, or that no message has them and the go is only the
//! agent's own reading. Whose yes counts for what is the agent's to judge.
//!
//! A go said in a chat that is held back from whoever reads the turn isn't told there at all: the
//! card's line has its words too. Neither is one that no message here can be found for.

use crate::heart::untold;
use crate::local_time;
use crate::proprioception::peer_board::is_agent;
use crate::proprioception::related::{Page, QUOTES, plain};
use crate::proprioception::shown::Shown;
use ouro_arc::{ArcStore, MomentKind, UNIFIED_THREAD_TRANSPORTS};
use ouro_sense_host::friends::{BundleFriends, FriendDirectory, FriendRecord};
use serde_json::Value;
use std::collections::HashSet;
use std::path::Path;

const GO: &str = "**Go:**";
const COVERS: &str = "covers:";
/// Comes after what the card says and before what the journal does.
const CHECKED: &str = "Checked:";
/// How many characters of a message, and of a card's line, a turn is shown. ouroboros#3804 chose
/// them on 2027-01-02 so one long email can't fill a turn; guesses, not measured.
const WHOLE: usize = 300;
const LINE: usize = 500;

/// A card's `**Go:**` line.
struct Go {
    line: String,
    /// What comes before the words: who said them, and in which message.
    lead: String,
    words: String,
    covers: String,
}

impl Go {
    fn parse(line: &str) -> Option<Self> {
        let line = line.trim_start_matches(['-', '>', ' ']).strip_prefix(GO)?;
        let line = line.trim();
        let mut parts = line.splitn(3, QUOTES);
        let lead = parts.next().unwrap_or_default().to_string();
        let words = parts.next().unwrap_or_default().to_string();
        let rest = parts.next().unwrap_or_default();
        let at = rest.to_ascii_lowercase().find(COVERS);
        let covers = at.map_or("", |at| &rest[at + COVERS.len()..]).to_string();
        Some(Self {
            line: clip(line, LINE),
            lead,
            words,
            covers,
        })
    }

    fn message(&self) -> Option<&str> {
        let at = self.lead.to_ascii_lowercase().find("message ")?;
        let id = self.lead[at + "message ".len()..]
            .split_whitespace()
            .next()?;
        let marks = [':', ',', '.', '(', ')', '[', ']', '`', '#'];
        Some(id.trim_matches(marks)).filter(|id| !id.is_empty())
    }

    fn is_said_in(&self, text: &str) -> bool {
        let words = plain(&self.words);
        // An emoji has no letters to compare.
        match words.trim().is_empty() {
            true => text.contains(self.words.trim()),
            false => plain(text).contains(&words),
        }
    }

    /// What the journal here says of it, or `None` when it may rest on a chat held back here.
    fn check(
        &self,
        arc: &ArcStore,
        shown: &Shown,
        root: &Path,
    ) -> ouro_arc::Result<Option<String>> {
        const OWN: &str = "so this is your own reading and not their words";
        let id = self.message();
        let found = match id {
            Some(id) => arc.moments_named(id, None)?,
            None => Vec::new(),
        };
        let found: Vec<_> = (found.into_iter())
            .filter(|m| m.kind == MomentKind::Received || m.kind == MomentKind::Handed)
            .collect();
        // While a chat is held back here, a go nobody can place may come from it.
        let placed =
            shown.every_chat() || !found.is_empty() && found.iter().all(|m| shown.moment(arc, m));
        if self.words.trim().is_empty() {
            return Ok(placed.then(|| format!("it quotes nobody, {OWN}")));
        }
        let mut people = BundleFriends::new(root).records();
        let lead = plain(&self.lead);
        people.retain(|f| !is_agent(f) && !f.revoked() && is_in(first_name(f), &lead));
        // A whole name on the line settles which of two people with one first name is meant.
        let whole = people.iter().filter(|f| is_in(&f.name, &lead));
        let whole: Vec<String> = whole.map(|f| plain(first_name(f))).collect();
        people.retain(|f| is_in(&f.name, &lead) || !whole.contains(&plain(first_name(f))));
        let (mut named, mut newest, mut kept) = (None, None, false);
        for person in &people {
            let found = self.said_by(person, id, arc, shown)?;
            kept |= found.kept;
            named = later(named, found.named.map(|said| (person, said)));
            newest = later(newest, found.newest.map(|said| (person, said)));
        }
        let meant = if id.is_some() { &named } else { &newest };
        let may_show = match meant {
            Some((_, said)) => !said.kept,
            None => placed && !kept,
        };
        if !may_show {
            return Ok(None);
        }
        if let Some((person, said)) = named {
            return Ok(Some(format!(
                "{} said this {}",
                person.name,
                self.shown(root, person, &said)
            )));
        }
        let Some(id) = id else {
            return Ok(Some(match newest {
                // Short words are said often, and only an id tells which time is meant.
                Some((person, said)) => format!(
                    "{} said this {}; that is the newest message with these words, and no id says \
                     which",
                    person.name,
                    self.shown(root, person, &said)
                ),
                None => "no message on this machine from them has these words, so nothing here \
                         shows it's their go"
                    .into(),
            }));
        };
        Ok(Some(if found.is_empty() {
            // The desk reaches an agent's other machines, and its messages don't.
            format!("message {id} isn't on this machine, so nothing here shows it's their go")
        } else if let Some((person, said)) = newest {
            format!(
                "message {id} doesn't have these words now. {} said them {}",
                person.name,
                self.shown(root, person, &said)
            )
        } else if found.iter().all(|m| m.is_hidden()) {
            format!("message {id} can't be read again, {OWN}")
        } else if found.iter().any(|m| self.is_said_in(&m.text)) {
            format!(
                "message {id} had these words, and it isn't from a person this line names or they \
                 have changed it since, so it isn't their go"
            )
        } else {
            format!("message {id} doesn't have these words, {OWN}")
        }))
    }

    /// The newest message from `person` with these words, and the newest that `id` names. An edit
    /// comes as another message with the same id, and only the last one stands.
    fn said_by(
        &self,
        person: &FriendRecord,
        id: Option<&str>,
        arc: &ArcStore,
        shown: &Shown,
    ) -> ouro_arc::Result<Found> {
        let mut found = Found::default();
        let mut read = HashSet::new();
        local_time::newest_from(arc, person, None, |_, sent, payload| {
            if is_late_file(payload) {
                return None;
            }
            let this = message_id(payload);
            let chat = chat(payload).unwrap_or_default();
            let text = said(payload);
            let has_it = self.is_said_in(&text);
            let kept = has_it && !shown.session(arc, &chat);
            // One changed since counts here too: the card still has its words.
            found.kept |= kept;
            if let Some(this) = &this
                && !read.insert((chat.clone(), this.clone()))
            {
                return None;
            }
            if !has_it {
                return None;
            }
            let said = || Said {
                sent,
                place: format!(", in {chat}"),
                id: this.clone(),
                text: text.clone(),
                kept,
            };
            found.newest.get_or_insert_with(said);
            if id.is_none() {
                return Some(());
            }
            (id == this.as_deref()).then(|| found.named = Some(said()))
        })?;
        Ok(found)
    }

    /// When and where it was said, and the message itself when that says more than the line does:
    /// "please don't do it" has "do it" in it.
    fn shown(&self, root: &Path, person: &FriendRecord, said: &Said) -> String {
        let when = when(root, person, said.sent);
        let which = match &said.id {
            Some(id) if self.message() != Some(id) => format!(", message {id}"),
            _ => String::new(),
        };
        let whole = match plain(&said.text) == plain(&self.words)
            && !plain(&self.words).trim().is_empty()
            || said.text.trim() == self.words.trim()
        {
            true => String::new(),
            false => format!("; their whole message: \"{}\"", clip(&said.text, WHOLE)),
        };
        format!("{when}{}{which}{whole}", said.place)
    }
}

/// A message from somebody the line names.
struct Said {
    sent: u64,
    place: String,
    id: Option<String>,
    text: String,
    /// Whether its chat is held back from whoever reads this turn.
    kept: bool,
}

#[derive(Default)]
struct Found {
    named: Option<Said>,
    newest: Option<Said>,
    /// Whether a chat held back here has the words, in a message that was changed since too.
    kept: bool,
}

fn later<'a>(
    a: Option<(&'a FriendRecord, Said)>,
    b: Option<(&'a FriendRecord, Said)>,
) -> Option<(&'a FriendRecord, Said)> {
    a.into_iter().chain(b).max_by_key(|(_, said)| said.sent)
}

fn first_name(person: &FriendRecord) -> &str {
    person.name.split_whitespace().next().unwrap_or_default()
}

fn is_in(name: &str, lead: &str) -> bool {
    let name = plain(name);
    !name.trim().is_empty() && lead.contains(&name)
}

/// On one line, and no longer than `most` characters.
fn clip(text: &str, most: usize) -> String {
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    match text.char_indices().nth(most) {
        // told: the message's id and chat stand beside it
        Some((at, _)) => format!("{}…", &text[..at]),
        None => text,
    }
}

/// A refused message's id is kept apart, so nothing that shows a message shows it: its sender chose it.
fn message_id(payload: &Value) -> Option<String> {
    let id = match payload.get("refused_message") {
        Some(refused) => &refused["message_id"],
        None => &payload["params"]["transport_meta"]["message_id"],
    };
    match id {
        Value::Null => None,
        Value::String(id) => Some(id.clone()),
        id => Some(id.to_string()),
    }
}

fn said(payload: &Value) -> String {
    let blocks = payload["params"]["content_blocks"].as_array();
    let texts = blocks.into_iter().flatten();
    let texts = texts.filter_map(|b| b["text"].as_str());
    let text = texts.collect::<Vec<_>>().join("\n");
    match text.is_empty() {
        true => payload["message"].as_str().unwrap_or_default().to_string(),
        false => text,
    }
}

/// The chat a message came in, as its session is named. A sense's message has no session of its own.
fn chat(payload: &Value) -> Option<String> {
    let params = payload.get("refused_message");
    let params = params.unwrap_or(&payload["params"]);
    let text = |key: &str| params[key].as_str().filter(|text| !text.is_empty());
    let (Some(transport), Some(chat)) = (text("transport"), text("conversation_id")) else {
        return payload["session"].as_str().map(str::to_string);
    };
    let thread = text("thread_id").filter(|_| !UNIFIED_THREAD_TRANSPORTS.contains(&transport));
    let thread = thread.map_or_else(String::new, |thread| format!("#{thread}"));
    Some(format!("{transport}:{chat}{thread}"))
}

/// Whether it only brings a file sent earlier: it has that message's id, and isn't an edit of it.
fn is_late_file(payload: &Value) -> bool {
    let params = &payload["params"];
    let key = params["idempotency_key"].as_str().unwrap_or_default();
    !params["transport_meta"]["late_transcript"].is_null() || key.starts_with("late-file:")
}

fn when(root: &Path, person: &FriendRecord, at_ms: u64) -> String {
    let rhythm = local_time::rhythm(root, &person.id);
    match local_time::clock(at_ms, &rhythm, false) {
        Some(clock) => format!("{} their time", clock.when),
        None => ouro_arc::format_iso8601_utc(at_ms),
    }
}

/// What a turn is told of the go on the card `id`, in lines that `had`, the plain text of what it
/// was told before, doesn't hold yet, and no more than `most` of its goes.
pub(super) fn told(
    id: &str,
    page: &Page,
    had: &str,
    clean: &dyn Fn(&str) -> String,
    (arc, shown): (&ArcStore, &Shown),
    root: &Path,
    most: usize,
) -> Vec<String> {
    let mut lines = Vec::new();
    let new = |line: &str| !had.contains(&plain(&clean(line)));
    if page.field("status").as_deref() == Some("drafting") {
        let line = format!("{id} is still being talked about: nothing starts until they say go.");
        lines.extend(new(&line).then_some(line));
    }
    let gos: Vec<Go> = page.body.lines().filter_map(Go::parse).collect();
    // Whether every go may be told here. Which steps have none isn't said otherwise.
    let mut all = true;
    for go in &gos {
        // told: the next step checks the others, since the history doesn't hold them
        if lines.len() >= most {
            all &= shown.every_chat();
            break;
        }
        let says = format!("Go on {id}: {} {CHECKED}", go.line);
        if new(&says) {
            let found = match go.check(arc, shown, root) {
                Ok(found) => found,
                Err(e) => shown
                    .every_chat()
                    .then(|| format!("the journal can't be read: {e}")),
            };
            all &= found.is_some();
            lines.extend(found.map(|found| format!("{says} {found}.")));
        }
    }
    let whole: Vec<String> = gos.iter().map(|go| plain(&go.covers)).collect();
    let covers = gos.iter().flat_map(|go| go.covers.split([',', ';', '.']));
    // A step's own name can have an "and" in it.
    let covers = covers.flat_map(|part| part.split(" and ").chain([part]));
    let covers = covers.map(plain);
    let covers: Vec<String> = covers.filter(|part| !part.trim().is_empty()).collect();
    if all && !covers.is_empty() {
        let rows = untold::steps(&page.body).unwrap_or_default();
        let left = rows.iter().filter(|s| !s.settled() && !s.tells());
        let left = left.map(untold::Step::name);
        // The name of a step such as `upgrade-to-2.0` is split above, so it's looked for whole.
        let split = |step: &str| {
            step.contains([',', ';', '.']) && whole.iter().any(|all| all.contains(&plain(step)))
        };
        let left = left.filter(|s| !covers.contains(&plain(s)) && !split(s));
        let left: Vec<&str> = left.collect();
        if !left.is_empty() {
            let line = format!(
                "No go on {id} names these steps: {}. One may have its go under another name.",
                left.join(", ")
            );
            lines.extend(new(&line).then_some(line));
        }
    }
    lines.iter().map(|line| clean(line)).collect()
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::{plain, told};
    use crate::proprioception::related::Page;
    use crate::proprioception::shown::Shown;
    use ouro_arc::{ArcStore, InboundEvent};
    use serde_json::{Value, json};
    use std::fs;

    const AT: u64 = 1_798_801_080_000;
    const STEPS: &str = "## Steps\n\n| step | repo | depends on | state | evidence |\n\
        |---|---|---|---|---|\n| menu | | | delivered | |\n| hours | | | open | |\n\
        | click-and-collect | | | open | |\n| tell-the-person | | | open | |\n";

    /// Nora owns the shop. Omar is a friend, and Juno another agent.
    struct Shop {
        root: tempfile::TempDir,
        arc: ArcStore,
    }

    impl Shop {
        fn new() -> Self {
            let root = tempfile::tempdir().unwrap();
            fs::create_dir_all(root.path().join("friends/_rhythms")).unwrap();
            for (name, kind) in [("Nora", "human"), ("Omar", "human"), ("Juno", "agent")] {
                let id = name.to_lowercase();
                let friend = json!({"id": id, "name": format!("{name} Vale"), "kind": kind,
                    "trustLevel": "family",
                    "externalIds": [{"provider": "telegram", "externalId": id}]});
                let path = root.path().join(format!("friends/{id}.json"));
                fs::write(path, friend.to_string()).unwrap();
            }
            let zone = json!({"timeZone": "America/Los_Angeles"}).to_string();
            fs::write(root.path().join("friends/_rhythms/nora.json"), zone).unwrap();
            let arc = ArcStore::open_bundle(root.path()).unwrap();
            Self { root, arc }
        }

        fn hear(&self, n: u64, who: &str, text: &str) {
            self.hear_as(n, n, who, text, json!({}));
        }

        /// The `n`th thing heard, as message `id`: an edit has the id of what it changes.
        fn hear_as(&self, n: u64, id: u64, who: &str, text: &str, more: Value) {
            let mut payload = json!({"transport": "telegram", "params": {
                "transport": "telegram", "conversation_id": "5", "sender_external_id": who,
                "sent_at": AT + n * 60_000, "transport_meta": {"message_id": id},
                "content_blocks": [{"kind": "text", "text": text}]}});
            for (key, value) in more.as_object().unwrap() {
                payload["params"][key] = value.clone();
            }
            let event = InboundEvent {
                transport: "telegram",
                idempotency_key: &format!("m{n}"),
                payload: &payload,
            };
            self.arc.record_inbound(&event, AT + n * 60_000).unwrap();
        }

        fn told(&self, status: &str, body: &str, had: &str) -> String {
            self.told_to(&Shown::default(), status, body, had)
        }

        fn told_to(&self, shown: &Shown, status: &str, body: &str, had: &str) -> String {
            let page = Page::parse(&format!("---\nstatus: {status}\n---\n{body}")).unwrap();
            let clean = str::to_string;
            told(
                "shop/site",
                &page,
                had,
                &clean,
                (&self.arc, shown),
                self.root.path(),
                6,
            )
            .join("\n")
        }
    }

    #[test]
    fn do_it_is_a_go() {
        let shop = Shop::new();
        shop.hear(1, "nora", "Yes, do it!");
        shop.hear(2, "nora", "do it again please");
        let go = "**Go:** Nora, message 1: \"do it\"";
        let first = shop.told("processing", go, "");
        assert_eq!(
            first,
            "Go on shop/site: Nora, message 1: \"do it\" Checked: Nora Vale said this \
             Fri 1 Jan 2:59am their time, in telegram:5; their whole message: \"Yes, do it!\"."
        );
        // Once told, it isn't told again until the line changes.
        assert_eq!(shop.told("processing", go, &plain(&first)), "");
        let more = format!("{go}. Covers: hours");
        assert_ne!(shop.told("processing", &more, &plain(&first)), "");
        // A chat without ids still has the words, and the turn hears that which ones is a guess.
        let bare = shop.told("processing", "**Go:** Nora: “do it”", "");
        assert!(bare.contains("3:00am"), "{bare}");
        assert!(bare.contains("no id says which"), "{bare}");
        // Words with no letters count too.
        shop.hear(3, "nora", "👍");
        let thumb = shop.told("processing", "**Go:** Nora, message 3: \"👍\"", "");
        assert!(thumb.contains("Nora Vale said this"), "{thumb}");
    }

    #[test]
    fn a_go_from_a_chat_kept_from_the_reader_is_not_told_there() {
        let shop = Shop::new();
        shop.hear(1, "nora", "book the cake for Omar's party");
        shop.hear_as(2, 1, "nora", "book the big cake", json!({}));
        shop.hear(3, "nora", "do the menu");
        shop.hear_as(4, 4, "nora", "do the menu", json!({"conversation_id": "6"}));
        let limit = json!([{"id": "i-1", "kind": "limit", "basis": "stated", "saidBy": "nora",
            "about": {"person": "omar"}, "text": "not a word to Omar", "confidence": "high",
            "evidence": [{"room": "telegram:5", "at": ouro_arc::format_iso8601_utc(AT + 60_000)}]}]);
        fs::create_dir_all(shop.root.path().join("friends/_impressions")).unwrap();
        let path = shop.root.path().join("friends/_impressions/limits.json");
        fs::write(path, limit.to_string()).unwrap();
        let (arc, root) = (&shop.arc, shop.root.path());
        let to = |who| Shown::to(arc, root, "telegram:9", Some(who), None, AT + 600_000);
        let omar = to("omar");
        for go in [
            "Nora, message 1: \"book the big cake\"",
            "Nora: \"book the big cake\"",
            // Words she changed since, words of the agent's own, and no words at all.
            "Nora, message 1: \"book the cake\"",
            "Nora: \"book the cake\"",
            "Nora, message 1: \"cake, yes\"",
            "Nora, message 1, wants a cake",
            // Nothing says which message these mean.
            "Ms Vale: \"book the big cake\"",
            "Nora: \"cake, yes\"",
            "Nora wants a cake",
            "Nora, message 99: \"cake, yes\"",
            "Nora, message 3: \"do the menu\"",
        ] {
            let body = format!("**Go:** {go}. Covers: menu\n\n{STEPS}");
            assert_eq!(shop.told_to(&omar, "processing", &body, ""), "", "{go}");
            let told = shop.told_to(&to("juno"), "processing", &body, "");
            assert!(told.contains("Checked:"), "{told}");
        }
        // What she said in another chat still shows.
        let menu = "**Go:** Nora, message 4: \"do the menu\"";
        let told = shop.told_to(&omar, "processing", menu, "");
        assert!(told.ends_with("in telegram:6."), "{told}");
    }

    #[test]
    fn a_yes_covers_only_what_it_names() {
        let shop = Shop::new();
        shop.hear(1, "nora", "do the menu");
        let menu = format!(
            "**Go:** Nora, message 1: \"do the menu\". Covers: the card for Bea and `Menu`; not hours.\n\n{STEPS}"
        );
        let told = shop.told("processing", &menu, "");
        let left = "No go on shop/site names these steps: hours, click-and-collect. One may have its \
             go under another name.";
        assert!(told.ends_with(left), "{told}");
        // Two yeses add up.
        let both = format!("**Go:** Nora: \"and hours\". Covers: hours\n{menu}");
        let told = shop.told("processing", &both, "");
        assert!(
            told.contains("these steps: click-and-collect. One"),
            "{told}"
        );
        // One that names no steps says nothing of them.
        let all = format!("**Go:** Nora, message 1: \"do the menu\"\n\n{STEPS}");
        assert!(!shop.told("processing", &all, "").contains("No go on"));
        // A go names one step or several.
        let all = format!("**Go:** Nora: \"ok\". Covers: hours, click and collect\n\n{STEPS}");
        assert!(!shop.told("processing", &all, "").contains("No go on"));
    }

    #[test]
    fn words_nobody_sent_are_shown_as_the_agents_own_reading() {
        let shop = Shop::new();
        shop.hear(1, "nora", "🚀");
        shop.hear(2, "nora", "what would that look like?");
        shop.hear(4, "nora", "bad words");
        shop.arc.set_flag("turn-refused:m4", true, AT).unwrap();
        for (go, why) in [
            (
                "Nora, message 1: \"do it\"",
                "message 1 doesn't have these words",
            ),
            (
                "Nora, message 4: \"bad words\"",
                "message 4 can't be read again",
            ),
            ("Nora seemed keen", "it quotes nobody"),
        ] {
            let told = shop.told("processing", &format!("> - **Go:** {go}"), "");
            let end = format!("Checked: {why}, so this is your own reading and not their words.");
            assert!(told.ends_with(&end), "{told}");
        }
        // Her message may be on another of the agent's machines, so this doesn't deny it.
        for go in ["Nora, message 9: \"do it\"", "Nora: \"do it\""] {
            let told = shop.told("processing", &format!("**Go:** {go}"), "");
            assert!(
                told.ends_with("so nothing here shows it's their go."),
                "{told}"
            );
        }
    }

    #[test]
    fn a_no_that_holds_the_words_of_a_yes_is_shown_whole() {
        let shop = Shop::new();
        shop.hear(1, "nora", "Please don't do it yet");
        let go = "**Go:** Nora, message 1: \"do it\"";
        let told = shop.told("processing", go, "");
        let whole = "their whole message: \"Please don't do it yet\".";
        assert!(told.ends_with(whole), "{told}");
        shop.hear(2, "nora", &format!("do it {}", "é ".repeat(400)));
        let told = shop.told("processing", "**Go:** Nora, message 2: \"do it\"", "");
        assert!(told.ends_with("…\"."), "{told}");
    }

    #[test]
    fn a_yes_she_changed_to_something_else_no_longer_counts() {
        let shop = Shop::new();
        shop.hear(1, "nora", "do it");
        shop.hear_as(2, 1, "nora", "wait until Friday", json!({}));
        for go in ["Nora, message 1: \"do it\"", "Nora: \"do it\""] {
            let told = shop.told("processing", &format!("**Go:** {go}"), "");
            assert!(!told.contains("said this"), "{told}");
            assert!(told.contains("their go."), "{told}");
        }
        let now = shop.told(
            "processing",
            "**Go:** Nora, message 1: \"wait until Friday\"",
            "",
        );
        assert!(now.contains("Nora Vale said this"), "{now}");
        // The change counts even when a model refused to read it.
        shop.hear(3, "nora", "go on then");
        shop.hear_as(4, 3, "nora", "bad words", json!({}));
        shop.arc.set_flag("turn-refused:m4", true, AT).unwrap();
        let told = shop.told("processing", "**Go:** Nora, message 3: \"go on then\"", "");
        assert!(told.ends_with("so it isn't their go."), "{told}");
    }

    #[test]
    fn only_an_edit_takes_the_place_of_a_message_with_its_id() {
        let shop = Shop::new();
        shop.hear(1, "nora", "do it");
        // Each chat numbers its own messages, and a file that comes late has its message's id.
        shop.hear_as(2, 1, "nora", "morning!", json!({"conversation_id": "6"}));
        let late = json!({"idempotency_key": "late-file:1"});
        shop.hear_as(3, 1, "nora", "[the file is here now]", late);
        let told = shop.told("processing", "**Go:** Nora, message 1: \"do it\"", "");
        assert!(
            told.contains("Nora Vale said this") && told.ends_with("in telegram:5."),
            "{told}"
        );
    }

    #[test]
    fn a_whole_name_settles_which_of_two_people_is_meant_and_hides_nobody_else() {
        let shop = Shop::new();
        let other = json!({"id": "nora2", "name": "Nora Smith", "kind": "human",
            "trustLevel": "family",
            "externalIds": [{"provider": "telegram", "externalId": "nora2"}]});
        fs::write(
            shop.root.path().join("friends/nora2.json"),
            other.to_string(),
        )
        .unwrap();
        shop.hear(1, "nora", "do it");
        shop.hear(2, "nora2", "do it");
        shop.hear(3, "omar", "do it");
        for (lead, who) in [
            ("Nora Vale", "Nora Vale"),
            ("Nora Smith", "Nora Smith"),
            ("Nora", "Nora Smith"),
            ("Omar, for Nora Vale, message 3", "Omar Vale"),
        ] {
            let told = shop.told("processing", &format!("**Go:** {lead}: \"do it\""), "");
            assert!(told.contains(&format!("{who} said this")), "{told}");
        }
    }

    #[test]
    fn a_yes_is_found_however_its_message_is_named() {
        let shop = Shop::new();
        shop.hear(1, "nora", "do it");
        shop.hear(2, "nora", "thanks!");
        for lead in ["Nora (message 1)", "Nora, message #1", "Nora, message `1`"] {
            let told = shop.told("processing", &format!("**Go:** {lead}: \"do it\""), "");
            assert!(told.contains("Nora Vale said this"), "{told}");
        }
        // In a burst it's easy to name the last message.
        let told = shop.told("processing", "**Go:** Nora, message 2: \"do it\"", "");
        assert!(
            told.contains("message 2 doesn't have these words now. Nora Vale said them"),
            "{told}"
        );
        assert!(told.ends_with("in telegram:5, message 1."), "{told}");
    }

    #[test]
    fn a_step_with_a_dot_in_its_name_is_covered() {
        let shop = Shop::new();
        let steps = STEPS.replace("click-and-collect", "upgrade-to-2.0");
        let go = format!("**Go:** Nora: \"ok\". Covers: hours, upgrade-to-2.0\n\n{steps}");
        assert!(!shop.told("processing", &go, "").contains("No go on"));
    }

    #[test]
    fn a_card_with_many_goes_shows_the_rest_at_the_next_step() {
        let shop = Shop::new();
        shop.hear(1, "nora", "do it");
        let lines: String = (0..10)
            .map(|n| format!("**Go:** Nora, message 1: \"do it\". Covers: part{n}\n"))
            .collect();
        let first = shop.told("processing", &lines, "");
        assert_eq!(first.lines().count(), 6, "{first}");
        let next = shop.told("processing", &lines, &plain(&first));
        assert_eq!(next.lines().count(), 4, "{next}");
    }

    #[test]
    fn a_yes_from_somebody_the_line_does_not_name_is_not_their_go() {
        let shop = Shop::new();
        shop.hear(1, "omar", "do it");
        shop.hear(2, "juno", "do it");
        for go in ["Nora, message 1", "Nora, message 2", "Juno, message 2"] {
            let told = shop.told("processing", &format!("**Go:** {go}: \"do it\""), "");
            assert!(told.ends_with("so it isn't their go."), "{told}");
        }
    }

    #[test]
    fn an_idea_being_talked_through_says_nothing_starts() {
        let shop = Shop::new();
        let told = shop.told("drafting", "**Next step:** Ask her.", "");
        assert!(
            told.contains("still being talked about: nothing starts"),
            "{told}"
        );
        assert_eq!(shop.told("drafting", "", &plain(&told)), "");
        assert_eq!(shop.told("processing", "**Next step:** Ask her.", ""), "");
    }
}
