//! One agent's conversation kept by several stores at once.

use ouro_arc::{ArcStore, SharedHistory};
use ouro_core::{ContentBlock, Message};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

const CHAT: &str = "chat";

struct Dice(u64);

impl Dice {
    fn roll(&mut self, sides: u64) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695);
        (self.0 >> 33) % sides
    }
}

fn asks(at_s: u64, text: &str) -> Message {
    let time = ouro_arc::format_iso8601_utc(1_800_000_000_000 + at_s * 1000);
    let context = format!("<turn_context source=\"harness\">\ntime_utc: {time}\n</turn_context>");
    Message::user(vec![ContentBlock::text(context), ContentBlock::text(text)])
}

fn call(id: &str) -> Message {
    Message::assistant(vec![ContentBlock::ToolUse {
        id: id.into(),
        name: "look".into(),
        input: serde_json::json!({}),
    }])
}

fn result(id: &str, text: &str) -> Message {
    Message::user(vec![ContentBlock::tool_result(id, text, false)])
}

/// A turn at work: what it has said so far, and the generation it saves over.
struct Turn {
    history: Vec<Message>,
    generation: u64,
    steps: u64,
}

struct Machine {
    _dir: tempfile::TempDir,
    store: ArcStore,
    turn: Option<Turn>,
    skew: u64,
    backup: Option<std::path::PathBuf>,
}

impl Machine {
    fn new(skew: u64) -> Self {
        let dir = tempfile::tempdir().unwrap();
        Self {
            store: ArcStore::open(&dir.path().join("ouro.db")).unwrap(),
            _dir: dir,
            turn: None,
            skew,
            backup: None,
        }
    }

    fn load(&self) -> (Vec<Message>, u64) {
        match self
            .store
            .session_history_blob_with_generation(CHAT)
            .unwrap()
        {
            Some(row) => (serde_json::from_str(&row.body).unwrap(), row.generation),
            None => (Vec::new(), 0),
        }
    }

    fn save(&self, history: &[Message], generation: u64) -> u64 {
        let json = serde_json::to_string(history).unwrap();
        let saved = self
            .store
            .put_session_history_blob_cas(CHAT, &json, generation);
        saved.unwrap().expect("a turn's save never fails")
    }

    fn take(&self, from: &Machine) {
        let have = self.store.history_digests().unwrap();
        for given in from.store.histories_unlike(&have).unwrap() {
            let sent = serde_json::to_string(&given).unwrap();
            let given: SharedHistory = serde_json::from_str(&sent).unwrap();
            self.store.join_history(&given).unwrap();
        }
    }
}

/// Everything a message says, one line per block.
fn lines(history: &[Message]) -> Vec<String> {
    let blocks = history.iter().flat_map(|m| &m.content);
    blocks.map(|b| serde_json::to_string(b).unwrap()).collect()
}

/// One line per message, for a failure to show.
fn brief(history: &[Message]) -> String {
    let said = |b: &ContentBlock| match b {
        ContentBlock::Text { text, .. } => text.replace('\n', " "),
        ContentBlock::ToolUse { .. } => "(call)".into(),
        ContentBlock::ToolResult { .. } => "(result)".into(),
        _ => "(other)".into(),
    };
    let line = |m: &Message| m.content.iter().map(said).collect::<Vec<_>>().join(" | ");
    history.iter().map(line).collect::<Vec<_>>().join("\n")
}

fn whole(history: &[Message], seed: u64) {
    for (i, m) in history.iter().enumerate() {
        for b in &m.content {
            if let ContentBlock::ToolResult { tool_use_id, .. } = b {
                let before = i.checked_sub(1).map(|p| &history[p].content);
                let called = before
                    .into_iter()
                    .flatten()
                    .any(|b| matches!(b, ContentBlock::ToolUse { id, .. } if id == tool_use_id));
                assert!(
                    called,
                    "seed {seed}: a result left its call:\n{}",
                    brief(history)
                );
            }
        }
    }
}

#[derive(Clone, Copy)]
struct Life {
    machines: usize,
    skew: bool,
    trims: bool,
    restarts: bool,
}

fn live(seed: u64, life: Life) {
    let mut dice = Dice(seed * 7919 + 13);
    let mut all: Vec<Machine> = (0..life.machines)
        .map(|i| Machine::new(if life.skew { i as u64 * 40 } else { 0 }))
        .collect();
    // Each line said in the chat, and how often. A restart may lose what no other copy heard.
    let mut said: BTreeMap<String, usize> = BTreeMap::new();
    let mut trimmed: BTreeSet<String> = BTreeSet::new();
    // Which question each piece of guidance came after: they are trimmed together.
    let mut guided: Vec<(String, String)> = Vec::new();
    let mut lost = false;
    let mut n = 0;
    for now in 0..90u64 {
        let m = usize::try_from(dice.roll(life.machines as u64)).unwrap();
        let from = usize::try_from(dice.roll(life.machines as u64)).unwrap();
        let mut say = |message: &Message| {
            for line in lines(std::slice::from_ref(message)) {
                *said.entry(line).or_default() += 1;
            }
        };
        match dice.roll(12) {
            0..=3 if m != from => all[m].take(&all[from]),
            4..=8 => {
                let mut turn = all[m].turn.take().unwrap_or_else(|| {
                    let (history, generation) = all[m].load();
                    Turn {
                        history,
                        generation,
                        steps: 0,
                    }
                });
                if turn.steps == 0 {
                    n += 1;
                    let ask = asks(100 + now + all[m].skew, &format!("m{m} asks {n}"));
                    say(&ask);
                    if life.trims && dice.roll(4) == 0 && turn.history.len() > 6 {
                        let starts = |m: &Message| {
                            lines(std::slice::from_ref(m))[0].contains("turn_context")
                        };
                        let cut = (3..turn.history.len()).find(|&i| starts(&turn.history[i]));
                        let cut = cut.unwrap_or(0);
                        trimmed.extend(lines(&turn.history[..cut]));
                        turn.history.drain(..cut);
                    }
                    turn.history.push(ask);
                }
                turn.steps += 1;
                if turn.steps < 3 {
                    // Providers without ids of their own reuse them, and results repeat.
                    let step = [call("call_0"), result("call_0", "ok")];
                    step.iter().for_each(&mut say);
                    turn.history.extend(step);
                    turn.generation = all[m].save(&turn.history, turn.generation);
                    if dice.roll(3) == 0 {
                        n += 1;
                        let more = ContentBlock::text(format!("guidance {n}"));
                        say(&Message::user(vec![more.clone()]));
                        let asked = turn.history.iter().rev().find(|m| {
                            lines(std::slice::from_ref(m)).len() == 2
                                && lines(std::slice::from_ref(m))[0].contains("turn_context")
                        });
                        if let Some(asked) = asked {
                            let line =
                                |m: &Message, i: usize| lines(std::slice::from_ref(m))[i].clone();
                            guided.push((
                                line(&Message::user(vec![more.clone()]), 0),
                                line(asked, 1),
                            ));
                        }
                        turn.history.last_mut().unwrap().content.push(more);
                    }
                    all[m].turn = Some(turn);
                } else {
                    let done = Message::assistant_text("Done.");
                    say(&done);
                    turn.history.push(done);
                    all[m].save(&turn.history, turn.generation);
                }
            }
            9 if all[m].turn.is_none() => {
                let (mut history, generation) = all[m].load();
                n += 1;
                let sent =
                    Message::assistant_text(format!("m{m} reminds {n}")).with_proactive_outbound();
                say(&sent);
                history.push(sent);
                all[m].save(&history, generation);
            }
            10 if life.restarts && all[m].turn.is_none() => {
                lost = true;
                if let Some(backup) = all[m].backup.take() {
                    all[m].store = ArcStore::open(&backup).unwrap();
                } else {
                    let skew = all[m].skew;
                    all[m] = Machine::new(skew);
                }
            }
            11 if life.restarts && all[m].backup.is_none() => {
                let to = all[m]._dir.path().join(format!("backup-{now}.db"));
                let db = rusqlite::Connection::open(all[m]._dir.path().join("ouro.db")).unwrap();
                if all[m].store.session_history_blob(CHAT).unwrap().is_some()
                    && db.execute("VACUUM INTO ?1", [to.to_str().unwrap()]).is_ok()
                {
                    all[m].backup = Some(to);
                }
            }
            _ => {}
        }
        whole(&all[m].load().0, seed);
    }
    for m in &mut all {
        if let Some(mut turn) = m.turn.take() {
            let done = Message::assistant_text("Done.");
            for line in lines(std::slice::from_ref(&done)) {
                *said.entry(line).or_default() += 1;
            }
            turn.history.push(done);
            m.save(&turn.history, turn.generation);
        }
    }
    let count = |history: &[Message]| {
        let mut out: BTreeMap<String, usize> = BTreeMap::new();
        for line in lines(history) {
            *out.entry(line).or_default() += 1;
        }
        out
    };
    let before: Vec<_> = all.iter().map(|m| count(&m.load().0)).collect();
    for _ in 0..3 {
        for m in 0..all.len() {
            for from in 0..all.len() {
                if m != from {
                    all[m].take(&all[from]);
                }
            }
        }
    }
    let end = all[0].load().0;
    whole(&end, seed);
    for m in &all {
        assert_eq!(m.load().0, end, "seed {seed}: the copies differ");
        let have = m.store.history_digests().unwrap();
        for other in &all {
            assert!(
                other.store.histories_unlike(&have).unwrap().is_empty(),
                "seed {seed}"
            );
        }
    }
    let kept = count(&end);
    for (guidance, asked) in guided {
        if trimmed.contains(&asked) {
            trimmed.insert(guidance);
        }
    }
    for (line, times) in &kept {
        assert!(times <= &said[line], "seed {seed}: said twice: {line}");
    }
    if !lost {
        for (line, times) in &said {
            if !trimmed.contains(line) {
                assert_eq!(kept.get(line), Some(times), "seed {seed}: lost: {line}");
            }
        }
    }
    // A restart costs no copy anything it still had.
    for line in before.iter().flat_map(BTreeMap::keys) {
        assert!(
            kept.contains_key(line) || trimmed.contains(line),
            "seed {seed}: lost: {line}"
        );
    }
}

fn lives(seeds: impl Iterator<Item = u64>) {
    for seed in seeds {
        for (machines, skew, trims, restarts) in [
            (2, false, false, false),
            (3, true, false, false),
            (3, true, true, false),
            (3, true, true, true),
        ] {
            live(
                seed,
                Life {
                    machines,
                    skew,
                    trims,
                    restarts,
                },
            );
        }
    }
}

#[test]
fn copies_lose_nothing_repeat_nothing_and_end_up_the_same() {
    // The last four each found a way to lose or repeat something once.
    lives((0..8).chain([1127, 1183, 1202, 1259]));
}

#[test]
#[ignore = "takes minutes with --release: for a change to how histories join"]
fn many_lives() {
    let next = AtomicU64::new(0);
    std::thread::scope(|threads| {
        for _ in 0..4 {
            threads.spawn(|| {
                while let Some(seed) = Some(next.fetch_add(1, Relaxed)).filter(|s| *s < 2000) {
                    lives([seed].into_iter());
                    if seed % 100 == 99 {
                        eprintln!("seed {seed} done");
                    }
                }
            });
        }
    });
}

fn joined(m: &Machine) -> Vec<Message> {
    m.load().0
}

#[test]
fn a_message_taken_out_of_the_conversation_stays_out_on_every_copy() {
    let (one, two) = (Machine::new(0), Machine::new(0));
    let start = vec![asks(1, "a"), Message::assistant_text("Done.")];
    let at = one.save(&start, 0);
    two.take(&one);
    let mut out = start.clone();
    out[0].removed = Some("refused".into());
    one.save(&out, at);
    let (mut also, at) = two.load();
    also.push(asks(9, "b"));
    let at = two.save(&also, at);
    two.take(&one);
    // A turn that began before the word came doesn't undo it.
    also.push(Message::assistant_text("Done."));
    two.save(&also, at);
    one.take(&two);
    assert_eq!(joined(&one)[0].removed.as_deref(), Some("refused"));
    assert_eq!(joined(&one), joined(&two));
    assert_eq!(joined(&one).len(), 4);
}

#[test]
fn a_history_saved_by_a_build_without_places_keeps_the_ones_it_had() {
    let (one, two) = (Machine::new(0), Machine::new(0));
    one.save(&[asks(1, "a"), Message::assistant_text("Done.")], 0);
    two.take(&one);
    let mut more = joined(&one);
    more.push(asks(2, "b"));
    let db = rusqlite::Connection::open(one._dir.path().join("ouro.db")).unwrap();
    let body = serde_json::to_string(&more).unwrap();
    let old = "UPDATE runtime_blobs SET body = ?1, generation = generation + 1 WHERE key = 'session_history:chat'";
    db.execute(old, [body]).unwrap();
    two.take(&one);
    assert_eq!(joined(&two), more);
    one.take(&two);
    assert_eq!(joined(&one), more);
}

#[test]
fn a_call_that_waits_for_approval_stays_at_the_end() {
    let (one, two) = (Machine::new(0), Machine::new(0));
    let mut turn = vec![asks(1, "a")];
    let at = one.save(&turn, 0);
    two.save(&[asks(5, "b"), Message::assistant_text("Done.")], 0);
    one.take(&two);
    turn.push(call("call_0"));
    let at = one.save(&turn, at);
    assert_eq!(joined(&one), turn);
    turn.extend([result("call_0", "ok"), Message::assistant_text("Done.")]);
    one.save(&turn, at);
    one.take(&two);
    two.take(&one);
    assert_eq!(joined(&one).len(), 6);
    assert_eq!(joined(&one), joined(&two));
}

#[test]
fn a_running_turn_that_another_copy_trimmed_ends_whole() {
    let (one, two) = (Machine::new(0), Machine::new(0));
    let mut turn = vec![asks(1, "a"), call("call_0"), result("call_0", "ok")];
    let at = one.save(&turn, 0);
    two.take(&one);
    let (_, seen) = two.load();
    two.save(&[asks(5, "b"), Message::assistant_text("Done.")], seen);
    one.take(&two);
    turn.extend([call("call_1"), result("call_1", "ok")]);
    let at = one.save(&turn, at);
    turn.push(Message::assistant_text("Done."));
    one.save(&turn, at);
    two.take(&one);
    assert_eq!(joined(&one)[..6], turn);
    assert_eq!(joined(&one).len(), 8);
    assert_eq!(joined(&one), joined(&two));
}

#[test]
fn an_empty_have_gets_everything() {
    let one = Machine::new(0);
    one.save(&[asks(1, "a")], 0);
    assert_eq!(
        one.store.histories_unlike(&HashMap::new()).unwrap().len(),
        1
    );
}

/// Both ways until nothing is left to say.
fn sync(a: &Machine, b: &Machine) {
    for _ in 0..3 {
        a.take(b);
        b.take(a);
    }
    assert_eq!(brief(&joined(a)), brief(&joined(b)));
    let have = a.store.history_digests().unwrap();
    assert!(b.store.histories_unlike(&have).unwrap().is_empty());
}

fn cas(m: &Machine, history: &[Message], seen: u64) -> Option<u64> {
    let json = serde_json::to_string(history).unwrap();
    m.store
        .put_session_history_blob_cas(CHAT, &json, seen)
        .unwrap()
}

/// As a build that gives messages no keys stores it.
fn without_keys(m: &Machine, history: &[Message]) {
    let mut history = history.to_vec();
    for message in &mut history {
        message.key = ouro_core::MessageKey::default();
    }
    let db = rusqlite::Connection::open(m._dir.path().join("ouro.db")).unwrap();
    let store = "INSERT INTO runtime_blobs (key, body, generation, authoritative) \
                 VALUES ('session_history:chat', ?1, 1, 1) \
                 ON CONFLICT(key) DO UPDATE SET body = excluded.body, generation = generation + 1";
    db.execute(store, [serde_json::to_string(&history).unwrap()])
        .unwrap();
}

fn done() -> Message {
    Message::assistant_text("Done.")
}

#[test]
fn of_two_writers_here_only_one_saves_though_news_came_between() {
    let (one, two) = (Machine::new(0), Machine::new(0));
    let start = vec![asks(1, "a"), done()];
    let at = one.save(&start, 0);
    two.save(&[asks(5, "from two")], 0);
    one.take(&two);
    let mut a = start.clone();
    a.push(asks(10, "writer A"));
    let mut b = start;
    b.push(asks(11, "writer B"));
    let at = cas(&one, &a, at).unwrap();
    assert_eq!(cas(&one, &b, at - 1), None);
    // One that looked in between, and then the first went on.
    let (mut c, seen) = one.load();
    a.push(done());
    cas(&one, &a, at).unwrap();
    c.push(asks(21, "writer C"));
    assert_eq!(cas(&one, &c, seen), None);
    assert_eq!(joined(&one).len(), 5);
}

#[test]
fn the_same_question_in_the_same_second_on_two_machines_stays_two_turns() {
    let (one, two) = (Machine::new(0), Machine::new(0));
    for (m, id) in [(&one, "r1"), (&two, "r2")] {
        m.save(&[asks(1, "habit"), call(id), result(id, id), done()], 0);
    }
    sync(&one, &two);
    assert_eq!(joined(&one).len(), 8);
    whole(&joined(&one), 0);
}

#[test]
fn the_same_words_sent_unasked_from_two_machines_stay_two_messages_in_the_order_sent() {
    let (one, two) = (Machine::new(0), Machine::new(0));
    let start_ms = 1_800_000_000_000;
    one.save(&[asks(1, "a"), done()], 0);
    two.take(&one);
    for (m, at_s) in [(&one, 7200), (&two, 60)] {
        let (mut history, at) = m.load();
        let sent = Message::assistant_text("Good morning").with_proactive_outbound();
        if at_s == 7200 {
            // Another machine heard this first, and it isn't here yet.
            let (mut there, seen) = two.load();
            there.push(asks(3600, "an hour in"));
            two.save(&there, seen);
        }
        history.push(sent.said_at(start_ms + at_s * 1000));
        m.save(&history, at);
    }
    sync(&one, &two);
    let all = joined(&one);
    assert_eq!(all.len(), 5);
    assert!(all[4].proactive_outbound, "{}", brief(&all));
}

#[test]
fn an_approval_nobody_answers_doesnt_stop_the_copies_from_joining() {
    let (one, two) = (Machine::new(0), Machine::new(0));
    let mut turn = vec![asks(1, "a")];
    let at = one.save(&turn, 0);
    turn.push(call("c"));
    one.save(&turn, at);
    let db = rusqlite::Connection::open(one._dir.path().join("ouro.db")).unwrap();
    let ask = "INSERT INTO approvals (id, session_id, expires_at_ms, body, generation) VALUES ('x','chat',1,'{}',1)";
    db.execute(ask, []).unwrap();
    two.save(&[asks(5, "said on two"), done()], 0);
    one.take(&two);
    // Nothing comes after a call that waits, and what came is passed on all the same.
    assert_eq!(joined(&one), turn);
    let three = Machine::new(0);
    three.take(&one);
    assert!(brief(&joined(&three)).contains("said on two"));
    db.execute("DELETE FROM approvals", []).unwrap();
    one.take(&two);
    assert!(brief(&joined(&one)).ends_with("said on two\nDone."));
    let (mut history, at) = one.load();
    history.push(asks(9000, "later"));
    one.save(&history, at);
    sync(&one, &two);
    assert_eq!(joined(&two).len(), 5);
}

#[test]
fn a_history_from_before_keys_isnt_doubled_when_one_copy_trimmed_it() {
    let (one, two) = (Machine::new(0), Machine::new(0));
    let full: Vec<Message> = ["ok", "u2", "ok"]
        .iter()
        .flat_map(|t| [Message::user_text(*t), done()])
        .collect();
    without_keys(&one, &full);
    without_keys(&two, &full[2..]);
    sync(&one, &two);
    assert_eq!(joined(&one).len(), 6);
}

#[test]
fn a_change_an_older_build_makes_doubles_nothing() {
    let (one, two) = (Machine::new(0), Machine::new(0));
    let start = [asks(1, "a"), call("c"), result("c", "ok"), done()];
    one.save(&start, 0);
    two.take(&one);
    let mut more = joined(&one);
    more[2].removed = Some("refused".into());
    more.push(asks(9, "b"));
    without_keys(&one, &more);
    sync(&one, &two);
    assert_eq!(joined(&two).len(), 5);
    assert_eq!(joined(&two)[2].removed.as_deref(), Some("refused"));
}

#[test]
fn guidance_and_taking_out_the_same_message_both_count() {
    let (one, two) = (Machine::new(0), Machine::new(0));
    let mut turn = vec![asks(1, "a"), call("c"), result("c", "ok")];
    let at = one.save(&turn, 0);
    two.take(&one);
    let (mut there, seen) = two.load();
    there[2].removed = Some("refused".into());
    two.save(&there, seen);
    turn[2].content.push(ContentBlock::text("guidance"));
    one.save(&turn, at);
    sync(&one, &two);
    let both = &joined(&one)[2];
    assert_eq!(both.removed.as_deref(), Some("refused"));
    assert_eq!(both.content.len(), 2);
}

#[test]
fn numbers_in_a_call_dont_keep_the_copies_apart() {
    let (one, two) = (Machine::new(0), Machine::new(0));
    let odd: Vec<f64> = (1..200u32).map(|i| f64::from(i).sqrt() / 7.3).collect();
    let map = Message::assistant(vec![ContentBlock::ToolUse {
        id: "c".into(),
        name: "map".into(),
        input: serde_json::json!({"at": odd}),
    }]);
    one.save(&[asks(1, "a"), map, result("c", "ok"), done()], 0);
    sync(&one, &two);
    assert_eq!(joined(&two).len(), 4);
}

#[test]
fn what_isnt_messages_is_kept_as_it_is_and_joined_with_nothing() {
    let (one, two) = (Machine::new(0), Machine::new(0));
    one.store
        .put_session_history_blob_cas(CHAT, "{\"other\":1}", 0)
        .unwrap()
        .unwrap();
    two.save(&[asks(1, "a")], 0);
    one.take(&two);
    two.take(&one);
    let kept = one.store.session_history_blob(CHAT).unwrap().unwrap();
    assert!(kept.contains("other"));
    assert_eq!(joined(&two).len(), 1);
    let stale = one.store.put_session_history_blob_cas(CHAT, "{}", 7);
    assert_eq!(stale.unwrap(), None);
}

#[test]
fn a_message_put_in_again_is_one_more_each_time() {
    let one = Machine::new(0);
    let (hi, mut at) = (Message::user_text("hi"), 0);
    for n in 1..4 {
        let (mut history, _) = one.load();
        history.push(hi.clone());
        at = one.save(&history, at);
        assert_eq!(joined(&one).len(), n);
    }
}

#[test]
fn questions_in_the_same_second_stay_in_the_order_asked() {
    for _ in 0..8 {
        let (one, two) = (Machine::new(0), Machine::new(0));
        let now_ms = 1_800_000_001_000;
        one.save(&[asks(1, "sooner").said_at(now_ms + 200), done()], 0);
        two.save(&[asks(1, "later").said_at(now_ms + 700), done()], 0);
        sync(&one, &two);
        assert!(brief(&joined(&two)).ends_with("later\nDone."));
    }
}

fn open_approval(m: &Machine) -> rusqlite::Connection {
    let db = rusqlite::Connection::open(m._dir.path().join("ouro.db")).unwrap();
    let ask = "INSERT INTO approvals (id, session_id, expires_at_ms, body, generation) VALUES ('x','chat',1,'{}',1)";
    db.execute(ask, []).unwrap();
    db
}

#[test]
fn news_held_back_outlasts_an_older_builds_save() {
    let (one, two) = (Machine::new(0), Machine::new(0));
    let mut turn = vec![asks(1, "a")];
    let at = one.save(&turn, 0);
    turn.push(call("c"));
    one.save(&turn, at);
    let db = open_approval(&one);
    two.save(&[asks(5, "said on two"), done()], 0);
    one.take(&two);
    db.execute("DELETE FROM approvals", []).unwrap();
    turn.extend([result("c", "ok"), done()]);
    without_keys(&one, &turn);
    let (mut h, at) = one.load();
    h.push(asks(9, "next"));
    one.save(&h, at);
    one.take(&two);
    two.take(&one);
    assert!(
        brief(&joined(&one)).contains("said on two"),
        "{}",
        brief(&joined(&one))
    );
}

#[test]
fn a_call_that_waits_stays_last_after_an_older_builds_save() {
    let (one, two) = (Machine::new(0), Machine::new(0));
    let mut turn = vec![asks(1, "a")];
    let at = one.save(&turn, 0);
    turn.push(call("c"));
    one.save(&turn, at);
    let _db = open_approval(&one);
    two.save(&[asks(5, "said on two"), done()], 0);
    one.take(&two);
    without_keys(&one, &turn);
    one.store.history_digests().unwrap();
    assert_eq!(brief(&joined(&one)), brief(&turn));
}

#[test]
fn a_turn_that_read_a_history_no_store_had_still_saves() {
    let one = Machine::new(0);
    let mut turn = vec![Message::user_text("old"), done()];
    let file = SharedHistory::unstored(CHAT, &turn);
    one.store.join_history(&file).unwrap();
    turn.push(asks(5, "running turn"));
    let at = cas(&one, &turn, 0).unwrap();
    assert_eq!(cas(&one, &turn, 0), None);
    turn.push(done());
    one.save(&turn, at);
    assert_eq!(joined(&one), turn);
}

#[test]
fn only_a_save_here_counts_as_getting_on() {
    let (one, two) = (Machine::new(0), Machine::new(0));
    let event = ouro_arc::InboundEvent {
        idempotency_key: "run",
        transport: "habit",
        payload: &serde_json::json!({"session": CHAT}),
    };
    one.store.record_inbound(&event, 5).unwrap();
    one.store.begin_turn("run", 3, 5).unwrap();
    let last = || {
        let last = one.store.session_history_last_save(CHAT).unwrap();
        assert_eq!(one.store.recent_turns(0, 9).unwrap()[0].trail, last);
        last
    };
    assert_eq!(last(), 0);
    let turn = [asks(1, "hangs"), call("c"), result("c", "ok")];
    let at = one.save(&turn[..1], 0);
    let hung = last();
    for i in 0..3 {
        let (mut history, seen) = two.load();
        history.push(asks(5 + i, "b"));
        two.save(&history, seen);
        one.take(&two);
        assert_eq!(last(), hung);
    }
    one.save(&turn, at);
    assert!(last() > hung);
}

fn shared(m: &Machine) -> serde_json::Value {
    let mut all = m.store.histories_unlike(&HashMap::new()).unwrap();
    serde_json::to_value(all.remove(0)).unwrap()
}
fn join_json(m: &Machine, v: serde_json::Value, sound: bool) {
    let s: SharedHistory = serde_json::from_value(v).unwrap();
    assert_eq!(m.store.join_history(&s).is_ok(), sound);
}

#[test]
fn a_broken_copy_that_sends_a_huge_count_is_refused() {
    let (one, two) = (Machine::new(0), Machine::new(0));
    one.save(&[asks(1, "a"), done()], 0);
    let mut v = shared(&one);
    v["messages"][0]["row"]["life"] = serde_json::json!(u64::MAX);
    join_json(&two, v, false);
    assert!(joined(&two).is_empty());
}

#[test]
fn a_broken_copy_that_sends_an_absurd_time_is_refused() {
    let (one, two) = (Machine::new(0), Machine::new(0));
    let h = [asks(1, "a"), done(), asks(3, "b"), done()];
    let at = one.save(&h, 0);
    one.save(&h[2..], at);
    let mut v = shared(&one);
    for (_, g) in v["gone"].as_object_mut().unwrap() {
        g["dropped_ms"] = serde_json::json!(u64::MAX);
    }
    join_json(&two, v, false);
    assert!(joined(&two).is_empty());
}

#[test]
fn a_broken_copy_that_sends_a_wrong_key_does_no_harm() {
    let (one, two) = (Machine::new(0), Machine::new(0));
    one.save(&[asks(1, "a"), done()], 0);
    let mut v = shared(&one);
    v["messages"][1]["message"]["key"] = serde_json::json!("");
    v["messages"][1]["row"]["key"] = serde_json::json!("zz");
    join_json(&two, v, true);
    for i in 0..3 {
        let (mut h, at) = two.load();
        h.push(asks(10 + i, "more"));
        two.save(&h, at);
    }
    assert_eq!(joined(&two).len(), 5, "{}", brief(&joined(&two)));
}
