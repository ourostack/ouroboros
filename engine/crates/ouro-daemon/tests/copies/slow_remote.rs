//! Git that takes long to reach the remote, as it does on a busy machine (#6357). Each remote here
//! is a real one, and what is slow is what git starts to get there.

use super::*;
use ouro_sense_host::host::Say;
use std::collections::BTreeMap;
use std::time::Instant;

/// Longer than one git command could take when every slow one was ended.
const SLOW_S: u64 = 25;

/// How long ago, in seconds, the last note of the other copy that this one has was written.
pub(super) fn heard_s_ago(w: &World, listener: &str) -> u64 {
    other_copy(w, listener)["seen_s_ago"].as_u64().unwrap()
}

pub(super) fn other_copy(w: &World, listener: &str) -> Value {
    let said = w.report(listener);
    let mut copies = said.as_array().unwrap().iter();
    let other = copies.find(|c| c["name"] != listener);
    other.unwrap_or_else(|| panic!("{said}")).clone()
}

/// A copy unheard for this long counts as silent, and another may do its work.
pub(super) const SILENT_S: u64 = 3 * 60;

/// A file that holds git up for as long as it is there, and one that shows that git got to it.
pub(super) struct Hold {
    file: PathBuf,
    entered: PathBuf,
}

impl Hold {
    pub(super) fn new(w: &World, name: &str) -> Self {
        let at = |what: &str| w.dir.path().join(format!("{name}-{what}"));
        let hold = Self {
            file: at("hold"),
            entered: at("entered"),
        };
        std::fs::write(&hold.file, "").unwrap();
        hold
    }

    /// Shell for the first process that gets here to wait, and any later one to go on at once. The
    /// calls between machines have git in a folder of their own, and never wait here.
    pub(super) fn first(&self) -> String {
        format!(
            "if test \"${{PWD##*/}}\" = copies.git && mkdir '{}' 2>/dev/null; then echo $$ > '{}'; while test -e '{}'; do sleep 0.05; done; fi",
            self.entered.display(),
            self.pid().display(),
            self.file.display()
        )
    }

    fn pid(&self) -> PathBuf {
        self.entered.join("pid")
    }

    /// Waits for the process that is held, and returns its id.
    pub(super) fn until_entered(&self) -> String {
        let pid = || std::fs::read_to_string(self.pid()).ok();
        let held = crate::patience::until_some("git got to where it is held", || {
            pid().filter(|pid| pid.ends_with('\n'))
        });
        held.trim().to_string()
    }

    pub(super) fn release(&self) {
        let _ = std::fs::remove_file(&self.file);
    }
}

impl Drop for Hold {
    fn drop(&mut self) {
        self.release();
    }
}

/// Has `machine`'s git run `first` before each `side` of the remote answers it.
pub(super) fn before(w: &World, machine: &str, side: &str, first: &str) {
    let setting = format!("remote.origin.{}", side.replace('-', ""));
    let command = format!("{first}; exec git-{side}");
    git(&w.root(machine), &["config", &setting, &command]);
}

const PUSH: &str = "receive-pack";
pub(super) const FETCH: &str = "upload-pack";

/// Both copies up, each having heard the other.
pub(super) fn met() -> (World, Copy, Copy) {
    let w = World::with_remote();
    let (a, b) = (w.start("mini"), w.start("studio"));
    for copy in [&a, &b, &a, &b] {
        copy.copies.beat();
        w.clock.advance(SECOND);
    }
    assert!(heard_s_ago(&w, "mini") < SILENT_S && heard_s_ago(&w, "studio") < SILENT_S);
    (w, a, b)
}

#[test]
fn a_slow_push_gets_through_and_the_other_copy_goes_on_hearing_this_one() {
    let (w, a, b) = met();
    before(&w, "studio", PUSH, &format!("sleep {SLOW_S}"));
    for _ in 0..2 {
        w.clock.advance(2 * MINUTE);
        b.copies.beat();
        a.copies.beat();
        assert!(heard_s_ago(&w, "mini") < SILENT_S);
    }
}

#[test]
fn a_slow_read_gets_through_and_this_copy_goes_on_hearing_the_other_one() {
    let (w, a, b) = met();
    before(&w, "studio", FETCH, &format!("sleep {SLOW_S}"));
    for _ in 0..2 {
        w.clock.advance(2 * MINUTE);
        a.copies.beat();
        b.copies.beat();
        assert!(heard_s_ago(&w, "studio") < SILENT_S && b.copies.observing());
    }
}

/// What the copy's model is told when a message comes in while its `side` is held.
fn asked_while_held(side: &str) -> String {
    let w = World::with_remote();
    let (a, b) = (w.start("mini"), w.start("studio"));
    let (here, there) = (w.teams_on(&a), w.teams_on(&b));
    let personal = || json!({"conversation_type":"personal","tenant_id":"one"});
    for copy in [&a, &b, &a, &b] {
        copy.copies.beat();
        w.clock.advance(SECOND);
    }
    next_in_chat(&w, &a, &here, "the spare is blue", personal());
    a.copies.beat();
    let hold = Hold::new(&w, side);
    before(&w, "studio", side, &hold.first());
    w.clock.advance(SECOND);
    std::thread::scope(|s| {
        let beat = s.spawn(|| b.copies.beat());
        hold.until_entered();
        let asked = next_in_chat(&w, &b, &there, "which spare?", personal());
        let waits = !beat.is_finished();
        hold.release();
        assert!(waits, "the answer came only once git was through");
        asked
    })
}

#[test]
fn a_message_during_a_slow_push_is_answered_meanwhile_from_all_that_was_said() {
    let asked = asked_while_held(PUSH);
    assert!(asked.contains("the spare is blue"), "{asked}");
    assert!(!asked.contains("history may be missing"), "{asked}");
}

#[test]
fn a_message_during_a_slow_read_is_answered_meanwhile_from_all_that_was_said() {
    let asked = asked_while_held(FETCH);
    assert!(asked.contains("the spare is blue"), "{asked}");
    assert!(!asked.contains("history may be missing"), "{asked}");
}

/// How `copy`'s last turn got ready, as its `turn_preparation` row says.
pub(super) fn got_ready(copy: &Copy) -> BTreeMap<String, Value> {
    let rows = copy.daemon.telemetry().into_iter();
    let mut rows = rows.filter(|e| e.name == "turn_preparation");
    rows.next_back().unwrap().attrs
}

#[test]
fn a_turn_says_how_long_it_read_the_notes_and_that_it_has_them() {
    let (w, a, b) = met();
    let there = w.teams_on(&b);
    before(&w, "studio", FETCH, "sleep 0.2");
    a.copies.beat();
    w.clock.advance(SECOND);
    next_in_chat(&w, &b, &there, "which spare?", json!({}));
    let row = got_ready(&b);
    let read = &row["notes_read"];
    assert_eq!(read["ended"], "read", "{row:?}");
    assert!(read["fetch_ms"].as_u64().unwrap() >= 200, "{row:?}");
    for part in ["git_ms", "take_in_ms", "chat_ms"] {
        assert!(read[part].is_u64(), "{row:?}");
    }
    // Only what was left of the read when the turn got to it, which can be less than its parts.
    let phases = &row["phases_ms"];
    assert!(phases["notes"].is_u64(), "{row:?}");
    assert!(phases["unconfirmed_sends"].is_u64(), "{row:?}");
}

#[test]
fn a_turn_says_why_it_went_on_without_the_newest_notes() {
    let (w, _a, b) = met();
    let there = w.teams_on(&b);
    let hold = Hold::new(&w, FETCH);
    before(&w, "studio", FETCH, &hold.first());
    next_in_chat(&w, &b, &there, "which spare?", json!({}));
    let row = got_ready(&b);
    let read = &row["notes_read"];
    assert_eq!(read["ended"], "gave_up", "{row:?}");
    assert!(
        read["fetch_ms"].as_u64() > read["git_ms"].as_u64(),
        "{row:?}"
    );
    hold.release();
    w.lose_remote();
    next_in_chat(&w, &b, &there, "and now?", json!({}));
    assert_eq!(got_ready(&b)["notes_read"]["ended"], "failed");
    b.copies.beat();
    w.clock.advance(SECOND);
    next_in_chat(&w, &b, &there, "still there?", json!({}));
    assert_eq!(got_ready(&b)["notes_read"]["ended"], "remote_away");
}

/// Says that it was asked whether a send arrived, and knows once `known` is there.
struct Unsure {
    asked: PathBuf,
    known: PathBuf,
}

impl Unsure {
    fn new(w: &World) -> Self {
        let at = |name: &str| w.dir.path().join(name);
        Self {
            asked: at("asked"),
            known: at("known"),
        }
    }
}

impl SenseHandler for Unsure {
    fn outbound(&self, _: OutboundParams) -> Result<DeliveryReceipt, RpcError> {
        Err(RpcError::new(code::INTERNAL_ERROR, "the word was lost"))
    }

    fn outbound_receipt(&self, _: OutboundParams) -> Result<DeliveryReceipt, RpcError> {
        let known = self.known.exists();
        std::fs::write(&self.asked, "").unwrap();
        if !known {
            return Err(RpcError::new(code::INTERNAL_ERROR, "no word yet"));
        }
        Ok(DeliveryReceipt {
            external_message_id: "sent-1".into(),
            delivered_at: 1,
            other_message_ids: Vec::new(),
        })
    }
}

/// A turn of `a` in a chat with a send nobody confirmed, which `sense` is asked about while the
/// turn is made ready. The remote answers once `until` is there.
fn after_an_unsure_send(w: &World, a: &mut Copy, sense: Unsure, until: &Path) -> TurnRequest {
    let asked = sense.asked.clone();
    a.sense = w.connect_as("imessage", a, Capabilities::default(), Arc::new(sense));
    let chat = w.message("one").conversation_id;
    (a.host)
        .send_proactive_with_attachments("imessage", &chat, None, "Shuttle at four", &[], "k-1")
        .unwrap_err();
    let _ = std::fs::remove_file(asked);
    let wait = format!("while ! test -e '{}'; do sleep 0.05; done", until.display());
    before(w, "mini", FETCH, &wait);
    w.clock.advance(SECOND);
    let mut turn = TurnRequest::new(&format!("imessage:{chat}"), "is it on its way?");
    turn.inbound_key = Some("one".into());
    turn.transport = Some("imessage".into());
    turn.trust = Trust::Friend;
    turn
}

/// The remote answers only once the sense is asked, which takes for ever if one waits for the other.
#[test]
fn the_notes_are_read_while_the_sense_is_asked_whether_a_send_arrived() {
    let (w, mut a, _b) = met();
    let sense = Unsure::new(&w);
    let asked = sense.asked.clone();
    let turn = after_an_unsure_send(&w, &mut a, sense, &asked);
    a.daemon.run_turn(&turn, &SyntheticModel).unwrap();
    let row = got_ready(&a);
    assert!(asked.exists(), "nobody asked the sense");
    assert_eq!(row["notes_read"]["ended"], "read", "{row:?}");
}

/// The sense didn't know when the turn asked it. Its word comes while the turn waits for the notes.
#[test]
fn word_of_a_send_that_comes_during_the_read_is_told() {
    let (w, mut a, _b) = met();
    let sense = Unsure::new(&w);
    let (asked, known) = (sense.asked.clone(), sense.known.clone());
    let settled = w.dir.path().join("settled");
    let turn = after_an_unsure_send(&w, &mut a, sense, &settled);
    let (host, chat) = (a.host.clone(), turn.session.clone());
    std::thread::scope(|s| {
        s.spawn(|| {
            crate::patience::until("the turn asks the sense", || asked.exists());
            std::fs::write(&known, "").unwrap();
            crate::patience::until("the send is settled", || {
                let sends = host.check_sends(&chat).unwrap();
                sends
                    .iter()
                    .all(|s| s.kind != ouro_arc::MomentKind::Unconfirmed)
            });
            std::fs::write(&settled, "").unwrap();
        });
        a.daemon.run_turn(&turn, &*a.model).unwrap();
    });
    let told = a.last_asked();
    let mut lines = told.lines();
    let line = lines.find(|l| l.contains("[Outgoing")).unwrap_or(&told);
    assert!(line.contains("now confirmed"), "{line}");
}

/// Writes down what it is asked about its chat, in order.
#[derive(Default)]
struct Asked(Arc<Mutex<Vec<&'static str>>>);

impl SenseHandler for Asked {
    fn outbound(&self, _: OutboundParams) -> Result<DeliveryReceipt, RpcError> {
        Err(RpcError::new(code::INTERNAL_ERROR, "the word was lost"))
    }

    fn outbound_receipt(&self, _: OutboundParams) -> Result<DeliveryReceipt, RpcError> {
        self.0.lock().unwrap().push("did it arrive?");
        Err(RpcError::new(code::INTERNAL_ERROR, "no word yet"))
    }

    fn said_after(&self, _: &str, _: u64) -> Result<Vec<String>, RpcError> {
        self.0.lock().unwrap().push("what does it show?");
        Ok(Vec::new())
    }
}

/// A sense answers about one chat in turn, so the look would wait for as long as the sense takes to
/// find out about the send.
#[test]
fn a_look_at_the_chat_does_not_wait_behind_an_unsure_send() {
    let (w, mut a, mut b) = met();
    for copy in [&mut a, &mut b] {
        let other = Arc::new(Asked::default());
        let other = w.connect_as("teams", copy, Capabilities::default(), other);
        std::mem::replace(&mut copy.sense, other).shutdown();
        until_gone(copy, "imessage");
    }
    let asked: Arc<Mutex<Vec<_>>> = Arc::default();
    let sense = Arc::new(Asked(Arc::clone(&asked)));
    let phone = w.connect_as("imessage", &a, Capabilities::default(), sense);
    w.clock.advance(MINUTE);
    let old = InboundParams {
        sent_at: w.clock.now_ms() - MINUTE,
        transport_meta: json!({"is_group": false}),
        ..w.message("one")
    };
    let chat = &old.conversation_id;
    (a.host)
        .send_proactive_with_attachments("imessage", chat, None, "Shuttle at four", &[], "k-1")
        .unwrap_err();
    asked.lock().unwrap().clear();
    assert!(phone.send_inbound(&old).unwrap().accepted);
    crate::patience::until("the message is answered", || {
        a.copies.beat();
        b.copies.beat();
        w.clock.advance(SECOND);
        a.asked("question one") > 0
    });
    let asked = asked.lock().unwrap().clone();
    let first = ["what does it show?", "did it arrive?"];
    assert!(asked.starts_with(&first), "{asked:?}");
}

/// The first read never ends, and began before the newest words were out.
#[test]
fn somebody_who_writes_more_is_answered_from_a_read_of_their_own() {
    let (w, a, mut b) = met();
    let here = w.teams_on(&a);
    let phone = Phone {
        sent: Arc::default(),
        chat: Arc::default(),
        heard: Arc::default(),
        clock: w.clock.clone(),
        unconfirmed: false,
    };
    let capabilities = Capabilities {
        typing: true,
        ..Capabilities::default()
    };
    b.sense = w.connect(&b, capabilities, Arc::new(phone));
    let personal = || json!({"conversation_type":"personal","tenant_id":"one"});
    let hold = Hold::new(&w, FETCH);
    before(&w, "studio", FETCH, &hold.first());
    let say = |id: &str| {
        let message = InboundParams {
            idempotency_key: format!("teams:chat:{id}"),
            content_blocks: vec![ContentBlock::Text { text: id.into() }],
            transport_meta: personal(),
            ..w.in_teams()
        };
        assert!(b.sense.send_inbound(&message).unwrap().accepted);
    };
    w.clock.advance(SECOND);
    say("hello");
    hold.until_entered();
    next_in_chat(&w, &a, &here, "the spare is blue", personal());
    a.copies.beat();
    say("which spare?");
    crate::patience::until("the model is asked", || {
        w.clock.advance(100);
        !b.model.asked.lock().unwrap().is_empty()
    });
    assert!(b.host.wait_idle(crate::patience::PATIENCE));
    let asked = b.last_asked();
    assert!(asked.contains("the spare is blue"), "{asked}");
    assert!(asked.contains("which spare?"), "{asked}");
    assert!(!asked.contains("history may be missing"), "{asked}");
    assert_eq!(got_ready(&b)["notes_read"]["ended"], "read");
}

/// A message that another copy may take up is first claimed: this copy's note has to go out and
/// the others' has to be read after it. A push or a read that never ends mustn't hold that up for
/// longer than when it was ended after 20 s.
fn claimed_while_held(side: &str) {
    let (w, _a, b) = met();
    w.clock.advance(2 * MINUTE - 10 * SECOND);
    let hold = Hold::new(&w, side);
    before(&w, "studio", side, &hold.first());
    let beating = b.copies.start();
    hold.until_entered();
    // One this copy is first in line for, so it waits for nothing but its claim.
    let mut chats = (10..).map(|n| format!("imessage:iMessage;-;+155501{n}"));
    let chat = &chats.find(|c| b.copies.turn(c) == Turn::First).unwrap();
    let asked = Instant::now();
    crate::patience::until("the message is this copy's to answer", || {
        let say = b
            .copies
            .say_again("imessage:bb:msg:one", chat, "imessage", None);
        say == Say::Act
    });
    // The clock stands still, so the rule for a copy that can't write its note isn't what let it.
    assert!(hold.file.exists());
    println!("claimed {:?} into a held {side}", asked.elapsed());
    hold.release();
    drop(beating);
}

#[test]
fn a_message_to_claim_does_not_wait_for_a_push_that_hangs() {
    claimed_while_held(PUSH);
}

#[test]
fn a_message_to_claim_does_not_wait_for_a_read_that_hangs() {
    claimed_while_held(FETCH);
}

/// The commit of `machine`'s note on the remote.
pub(super) fn note_on_the_remote(w: &World, machine: &str) -> String {
    let out = Command::new("git")
        .arg("--git-dir")
        .arg(w.notes_remote())
        .args(["rev-parse", &format!("refs/ouro/copies/{machine}")])
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    String::from_utf8(out.stdout).unwrap()
}

#[test]
fn an_older_note_that_reaches_the_remote_later_does_not_replace_a_newer_one() {
    let (w, _a, b) = met();
    let hold = Hold::new(&w, "older");
    before(&w, "studio", PUSH, &hold.first());
    let was = note_on_the_remote(&w, "studio");
    std::thread::scope(|s| {
        let older = s.spawn(|| b.copies.beat());
        hold.until_entered();
        w.clock.advance(SECOND);
        b.copies.beat();
        let newer = note_on_the_remote(&w, "studio");
        assert_ne!(newer, was, "the newer note is out");
        hold.release();
        older.join().unwrap();
        assert_eq!(note_on_the_remote(&w, "studio"), newer);
    });
    // And the next one goes out as usual.
    let before = note_on_the_remote(&w, "studio");
    w.clock.advance(SECOND);
    b.copies.beat();
    assert_ne!(note_on_the_remote(&w, "studio"), before);
}

/// Notes that are on the way together, as they are when each takes longer than a beat. None of them
/// may cost another its way: what the others hear is the time between those that arrive.
#[test]
fn slow_notes_that_overlap_each_get_out_in_turn() {
    const NOTES: usize = 4;
    let (w, _a, b) = met();
    let at = |name: String| w.dir.path().join(name);
    let (here, go) = (at("here".into()), |n| at(format!("go-{n}")));
    std::fs::create_dir(&here).unwrap();
    // Each waits for a file of its own, numbered in the order they get here.
    let wait = format!(
        "n=1; while ! mkdir '{0}'/$n 2>/dev/null; do n=$((n+1)); done; while ! test -e '{1}'-$n; do sleep 0.05; done",
        here.display(),
        at("go".into()).display()
    );
    before(&w, "studio", PUSH, &wait);
    let first = note_on_the_remote(&w, "studio");
    let mut was = first.clone();
    std::thread::scope(|s| {
        for n in 1..=NOTES {
            w.clock.advance(SECOND);
            s.spawn(|| b.copies.beat());
            crate::patience::until("the note is on its way", || {
                here.join(n.to_string()).exists()
            });
        }
        assert_eq!(note_on_the_remote(&w, "studio"), first);
        let mut stuck = None;
        for n in 1..=NOTES {
            std::fs::write(go(n), "").unwrap();
            let since = Instant::now();
            while note_on_the_remote(&w, "studio") == was && since.elapsed().as_secs() < 15 {
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            let now = note_on_the_remote(&w, "studio");
            if now == was {
                stuck.get_or_insert(n);
            }
            was = now;
        }
        // Whatever goes a second time isn't held.
        for n in NOTES + 1..=NOTES * 3 {
            std::fs::write(go(n), "").unwrap();
        }
        assert_eq!(
            stuck, None,
            "this note was turned away by the one before it"
        );
    });
}

/// The remote has the last word: a newer note can get there after git saw that an older one is
/// there, and before it is replaced.
fn overtaken_at_the_last_moment(w: &World, b: &Copy) {
    let hold = Hold::new(w, "update");
    let hook = w.notes_remote().join("hooks/pre-receive");
    std::fs::create_dir_all(hook.parent().unwrap()).unwrap();
    let wait = hold.first().replace("copies.git", "remote.git");
    std::fs::write(&hook, format!("#!/bin/sh\n{wait}\nexit 0\n")).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let was = note_on_the_remote(w, "studio");
    w.clock.advance(SECOND);
    std::thread::scope(|s| {
        let older = s.spawn(|| b.copies.beat());
        hold.until_entered();
        w.clock.advance(SECOND);
        b.copies.beat();
        let newer = note_on_the_remote(w, "studio");
        assert_ne!(newer, was, "the newer note is out");
        hold.release();
        older.join().unwrap();
        assert_eq!(note_on_the_remote(w, "studio"), newer);
    });
}

#[test]
fn an_older_note_that_is_overtaken_at_the_last_moment_does_not_replace_the_newer_one() {
    let (w, _a, b) = met();
    overtaken_at_the_last_moment(&w, &b);
}

#[test]
fn an_older_note_that_is_overtaken_over_http_does_not_replace_the_newer_one() {
    let (w, _a, b) = met();
    let url = over_http(&w);
    let url = url.replace("http://", "http://someone:made-up@");
    git(&w.notes_remote(), &["config", "http.receivepack", "true"]);
    let url = format!("{url}/remote.git");
    git(&w.root("studio"), &["remote", "set-url", "origin", &url]);
    overtaken_at_the_last_moment(&w, &b);
}

/// Takes five minutes, so it runs only when asked for: each push and each read takes longer than two
/// minutes, as measured on a busy machine, and the beats go as they do in a daemon.
#[test]
#[ignore = "takes five minutes"]
fn copies_hear_each_other_while_each_trip_takes_longer_than_two_minutes() {
    const TRIP_S: u64 = 130;
    let (w, a, b) = met();
    for side in [PUSH, FETCH] {
        before(&w, "studio", side, &format!("sleep {TRIP_S}"));
    }
    let beating = [a.copies.start(), b.copies.start()];
    let (began, mut told) = (Instant::now(), 0);
    let (mut was, mut arrived, mut gaps) = (String::new(), Instant::now(), Vec::new());
    while began.elapsed().as_secs() < 2 * TRIP_S + 40 {
        std::thread::sleep(std::time::Duration::from_millis(500));
        let now = began.elapsed().as_millis() as u64;
        w.clock.advance(now - told);
        told = now;
        let note = note_on_the_remote(&w, "studio");
        if note != was {
            gaps.push(arrived.elapsed().as_secs());
            (was, arrived) = (note, Instant::now());
        }
    }
    println!("s between the notes that arrived: {gaps:?}");
    let heard = [heard_s_ago(&w, "mini"), heard_s_ago(&w, "studio")];
    println!("heard s ago: {heard:?}");
    assert!(gaps.iter().all(|gap| *gap < SILENT_S), "{gaps:?}");
    assert!(gaps.len() >= 4, "{gaps:?}");
    assert!(heard.iter().all(|ago| *ago < SILENT_S), "{heard:?}");
    assert!(b.copies.observing());
    drop(beating);
}

/// What the remote has can change without this copy knowing: a push that was ended may have got
/// there all the same.
#[test]
fn a_note_goes_out_when_the_remote_has_another_older_one_than_this_copy_knows() {
    let (w, a, b) = met();
    let (remote, at) = (w.notes_remote(), "refs/ouro/copies/studio");
    let old = note_on_the_remote(&w, "studio");
    w.clock.advance(MINUTE);
    b.copies.beat();
    git(&remote, &["update-ref", at, old.trim()]);
    w.clock.advance(MINUTE);
    b.copies.beat();
    a.copies.beat();
    let studio = other_copy(&w, "mini");
    assert_eq!(studio["seen_s_ago"], 0, "{studio}");
    git(&remote, &["update-ref", "-d", at]);
    w.clock.advance(MINUTE);
    b.copies.beat();
    note_on_the_remote(&w, "studio");
}

/// Serves the folder of `w`'s remote over HTTP to whoever signs in, for as long as the test runs.
fn over_http(w: &World) -> String {
    let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
    let url = format!("http://{}", server.server_addr());
    let root = w.dir.path().to_path_buf();
    std::thread::spawn(move || {
        for request in server.incoming_requests() {
            let root = root.clone();
            std::thread::spawn(move || answer_git(request, &root));
        }
    });
    url
}

fn answer_git(mut request: tiny_http::Request, root: &Path) {
    let header = |request: &tiny_http::Request, name: &'static str| {
        let found = request.headers().iter().find(|h| h.field.equiv(name));
        found.map(|h| h.value.to_string()).unwrap_or_default()
    };
    if header(&request, "Authorization").is_empty() {
        let ask = tiny_http::Header::from_bytes("WWW-Authenticate", "Basic realm=\"here\"");
        let answer = tiny_http::Response::empty(401).with_header(ask.unwrap());
        let _ = request.respond(answer);
        return;
    }
    let mut body = Vec::new();
    request.as_reader().read_to_end(&mut body).unwrap();
    let url = request.url().to_string();
    let (path, query) = url.split_once('?').unwrap_or((&url, ""));
    let mut backend = Command::new("git")
        .arg("http-backend")
        .env("GIT_PROJECT_ROOT", root)
        .env("GIT_HTTP_EXPORT_ALL", "1")
        .env("PATH_INFO", path)
        .env("QUERY_STRING", query)
        .env("REQUEST_METHOD", request.method().to_string())
        .env("CONTENT_TYPE", header(&request, "Content-Type"))
        .env("CONTENT_LENGTH", body.len().to_string())
        .env(
            "HTTP_CONTENT_ENCODING",
            header(&request, "Content-Encoding"),
        )
        .env("GIT_PROTOCOL", header(&request, "Git-Protocol"))
        .env("REMOTE_USER", "someone")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let _ = backend.stdin.take().unwrap().write_all(&body);
    let said = backend.wait_with_output().unwrap().stdout;
    let end = said.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
    let head = String::from_utf8_lossy(&said[..end]).into_owned();
    let mut answer = tiny_http::Response::from_data(&said[end + 4..]);
    for line in head.lines() {
        let (name, value) = line.split_once(": ").unwrap();
        if name == "Status" {
            answer = answer.with_status_code(value[..3].parse::<u16>().unwrap());
        } else {
            answer.add_header(tiny_http::Header::from_bytes(name, value).unwrap());
        }
    }
    let _ = request.respond(answer);
}

/// Most of the slow time seen was in the credential helper, which git starts through a program of
/// its own: ended alone, git leaves both behind.
#[test]
fn a_push_that_is_ended_takes_what_it_started_with_it_and_the_last_note_still_goes_out() {
    let (w, a, b) = met();
    let url = format!("{}/remote.git", over_http(&w));
    git(&w.notes_remote(), &["config", "http.receivepack", "true"]);
    let hold = Hold::new(&w, "sign-in");
    let sign_in = format!(
        "!f() {{ test \"$1\" = get || exit 0; {}; echo username=someone; echo password=made-up; }}; f",
        hold.first()
    );
    let set = |args: &[&str]| git(&w.root("studio"), args);
    set(&["remote", "set-url", "origin", &url]);
    // The empty one drops the helpers set up for whoever runs the test.
    set(&["config", "--add", "credential.helper", ""]);
    set(&["config", "--add", "credential.helper", &sign_in]);

    w.clock.advance(SECOND);
    let beating = b.copies.start();
    let helper = hold.until_entered();
    let runs = || {
        let found = Command::new("ps")
            .args(["-o", "stat=", "-p", &helper])
            .output()
            .unwrap();
        let state = String::from_utf8_lossy(&found.stdout).trim().to_string();
        !state.is_empty() && !state.starts_with('Z')
    };
    assert!(runs());
    drop(beating);
    let left = runs();
    a.copies.beat();
    let studio = other_copy(&w, "mini");
    assert_eq!(studio["stopped"], true, "{studio}");
    assert!(!left, "the sign-in of the push that was ended still runs");
}
