//! A Teams or A2A message that reaches both machines, after the first one's notes said what became
//! of it there. When the notes can't say, both answer it:
//! `a_message_that_reaches_both_copies_is_answered_twice_unless_its_answer_is_in_the_notes`. An
//! assertion that starts with "setup" is about the test itself.

use super::*;

#[derive(Debug, Clone, Copy, PartialEq)]
enum Way {
    Teams,
    A2a,
}

/// A message as its platform has it, which can deliver it twice.
enum Written {
    Teams(Box<Activity>),
    A2a(Box<SealedEnvelope>),
}

const TEAMS_CHAT: &str = "a:1-chat-shared";

/// `text` as somebody writes it to the agent, in one chat however many they write.
fn write(reach: &Reach, way: Way, id: &str, text: &str) -> Written {
    match way {
        Way::Teams => {
            let mut message = reach.teams_message(id);
            message.conversation = reach.teams_message("shared").conversation;
            assert_eq!(message.conversation.id, TEAMS_CHAT, "setup");
            message.text = Some(text.into());
            Written::Teams(Box::new(message))
        }
        Way::A2a => Written::A2a(Box::new(reach.peer_message(text))),
    }
}

/// Delivers `message` to `copy`, lets it do all it will, and returns the turn's key.
fn deliver(w: &World, reach: &Reach, copy: &Copy, message: &Written) -> String {
    let id = match message {
        Written::Teams(message) => reach.teams_to(copy, message, w.clock.now_ms()),
        Written::A2a(sealed) => reach.a2a_to(copy, sealed),
    };
    assert!(copy.host.wait_idle(crate::patience::PATIENCE), "setup");
    turn_for(copy, &id).expect("setup: it was taken in")
}

/// The answers the sender got.
fn got(reach: &Reach, way: Way) -> Vec<Reply> {
    match way {
        Way::Teams => reach.teams(),
        Way::A2a => reach.peer().0,
    }
}

/// How many of them `machine`'s model wrote.
fn got_from(reach: &Reach, way: Way, machine: &str) -> usize {
    let got = got(reach, way);
    got.iter().filter(|reply| reply.by == machine).count()
}

fn peer_did() -> String {
    A2AIdentity::from_seed(Zeroizing::new([9; 32])).did
}

/// Both machines know the person and the peer this well.
fn trusts(w: &World, trust: &str) {
    for machine in ["mini", "studio"] {
        let asker = w.root(machine).join("friends/asker.json");
        let friend = std::fs::read_to_string(&asker).unwrap();
        std::fs::write(&asker, friend.replace("acquaintance", trust)).unwrap();
        knows_peer(w, machine, trust);
    }
}

fn knows_peer(w: &World, machine: &str, trust: &str) {
    let peer = json!({"id": "peer", "name": "Peer", "trustLevel": trust,
        "externalIds": [{"provider": "a2a", "externalId": peer_did()}]});
    let file = w.root(machine).join("friends/peer.json");
    std::fs::write(file, peer.to_string()).unwrap();
}

/// Both machines up, having heard each other.
fn two_up(w: &World) -> ([Copy; 2], Reach) {
    let (a, b) = (w.start("mini"), w.start("studio"));
    let reach = w.reach(&[&a, &b]);
    w.pass(3 * MINUTE, &[&a, &b]);
    ([a, b], reach)
}

/// The notes of each reach the other, in less time than a failed turn waits for its next try.
fn hear_each_other(w: &World, copies: [&Copy; 2]) {
    for _ in 0..3 {
        w.clock.advance(16 * SECOND);
        copies.iter().for_each(|copy| copy.copies.beat());
    }
}

const LOOKS_IT_UP: &str = "look it up";

/// The mini answers a message that calls a tool, its note gets to the studio, and then the same
/// message reaches the studio.
fn repeated(way: Way) -> (World, [Copy; 2], Reach) {
    let w = World {
        looks_up: Some(LOOKS_IT_UP),
        ..World::new()
    };
    let ([a, b], reach) = two_up(&w);
    let message = write(&reach, way, "one", LOOKS_IT_UP);
    let turn = deliver(&w, &reach, &a, &message);
    assert_eq!(by(&got(&reach, way)), ["mini"], "setup");
    assert_eq!(w.looked_up.load(SeqCst), 1, "setup");
    w.pass(2 * MINUTE, &[&a, &b]);
    assert!(
        b.copies.done(&turn),
        "setup: the studio read that it's answered"
    );
    deliver(&w, &reach, &b, &message);
    w.pass_for_chats(5 * MINUTE, &[&a, &b]);
    (w, [a, b], reach)
}

#[test]
fn a_repeated_teams_message_gets_one_answer() {
    let (_w, _copies, reach) = repeated(Way::Teams);
    assert_eq!(by(&got(&reach, Way::Teams)), ["mini"]);
}

#[test]
fn a_repeated_a2a_message_gets_one_answer() {
    let (_w, _copies, reach) = repeated(Way::A2a);
    assert_eq!(by(&got(&reach, Way::A2a)), ["mini"]);
}

fn repeat_runs_nothing(way: Way) {
    let (w, [_a, b], _reach) = repeated(way);
    let asked = b.model.asked.lock().unwrap();
    let last = asked.iter().filter_map(|call| call.last.as_ref());
    let asked = last.filter(|m| says(m, LOOKS_IT_UP)).count();
    assert_eq!(
        (w.looked_up.load(SeqCst), asked),
        (1, 0),
        "tool runs on both machines, and times the studio's model read the message"
    );
}

#[test]
fn a_repeated_teams_message_runs_no_tool_a_second_time() {
    repeat_runs_nothing(Way::Teams);
}

#[test]
fn a_repeated_a2a_message_runs_no_tool_a_second_time() {
    repeat_runs_nothing(Way::A2a);
}

fn pause_works_on_both(way: Way) {
    let w = World::new();
    trusts(&w, "friend");
    let ([a, b], reach) = two_up(&w);
    let pause = write(&reach, way, "one", "/pause");
    let turn = deliver(&w, &reach, &a, &pause);
    assert!(a.store.flag("paused").unwrap(), "setup");
    w.pass(MINUTE, &[&a, &b]);
    assert!(b.copies.done(&turn), "setup");
    assert!(
        !b.store.flag("paused").unwrap(),
        "setup: each has its own pause"
    );
    deliver(&w, &reach, &b, &pause);
    assert!(b.store.flag("paused").unwrap());
}

#[test]
fn a_repeated_teams_pause_pauses_the_machine_it_reaches() {
    pause_works_on_both(Way::Teams);
}

#[test]
fn a_repeated_a2a_pause_pauses_the_machine_it_reaches() {
    pause_works_on_both(Way::A2a);
}

/// The mini's sense-a2a without the peer in its contacts.
fn joins_without_the_contact(w: &World, mini: &Copy, reach: &mut Reach) {
    joins_with_the_peer_at(w, mini, reach, None);
}

/// The mini's sense-a2a, which has the peer at `url` if at all.
fn joins_with_the_peer_at(w: &World, mini: &Copy, reach: &mut Reach, url: Option<&str>) {
    let hub = Arc::new(Hub::new());
    let teams = w.bot_on(mini, Arc::clone(&hub));
    let mut cfg = A2AConfig::new("twin", "127.0.0.1:0", ORIGIN);
    if let Some(url) = url {
        let contact = PeerEndpoint {
            peer_did: peer_did(),
            direct_url: Some(url.into()),
            name: None,
        };
        cfg.peers.insert(peer_did(), contact);
    }
    let (_, token) = ensure_sense_token(&w.root(mini.machine), "a2a").unwrap();
    let seen: Arc<dyn SeenLedger> = Arc::new(MemorySeenLedger::default());
    let host = Arc::new(Wire(mini.host.clone(), None));
    let started = A2ASense::start(
        cfg,
        &token,
        reach.agent.clone(),
        seen,
        None,
        host,
        Arc::new(NullSink),
    );
    let a2a = started.unwrap();
    assert!(a2a.client().wait_connected(crate::patience::PATIENCE));
    let side = Side {
        hub,
        teams,
        a2a: Some(a2a),
    };
    reach.sides.insert(mini.machine, side);
}

/// The peer posts `message` to the mini, which doesn't know it. It is told so with a 403 and gets no
/// id, and the mini keeps the message. Returns the turn's key.
fn turned_away(reach: &Reach, mini: &Copy, message: &SealedEnvelope) -> String {
    let sense = reach.sides[mini.machine].a2a.as_ref().unwrap();
    let url = format!("http://{}/", sense.local_addr().unwrap());
    let rpc = message_send_request("1", "message/send", message, &reach.agent.did);
    let posted = ureq::post(&url)
        .set("Content-Type", "application/json")
        .send_string(&rpc.to_string());
    assert!(
        matches!(posted, Err(ureq::Error::Status(403, _))),
        "setup: {posted:?}"
    );
    assert!(mini.host.wait_idle(crate::patience::PATIENCE), "setup");
    let turns = mini.store.recent_turns(T0, 50).unwrap();
    let kept = turns.into_iter().find(|t| t.key.starts_with("a2a:"));
    kept.expect("setup: it was kept").key
}

/// The mini doesn't know who wrote, and the studio does.
fn strangers_message_is_answered_where_they_are_known(way: Way) {
    let w = World::new();
    let asker = w.root("mini").join("friends/asker.json");
    let friend = std::fs::read_to_string(&asker).unwrap();
    std::fs::write(&asker, friend.replace("aad-ari", "aad-somebody-else")).unwrap();
    let (a, b) = (w.start("mini"), w.start("studio"));
    let mut reach = w.reach(&[&b]);
    joins_without_the_contact(&w, &a, &mut reach);
    w.pass(3 * MINUTE, &[&a, &b]);
    let message = write(&reach, way, "one", "question one");
    let turn = match &message {
        Written::Teams(_) => deliver(&w, &reach, &a, &message),
        Written::A2a(sealed) => turned_away(&reach, &a, sealed),
    };
    let held = a.store.get_side_effect(&format!("stranger:{turn}"));
    assert!(held.unwrap().is_some(), "setup: the mini knows nobody");
    assert_eq!(a.asked("question one"), 0, "setup");
    w.pass(2 * MINUTE, &[&a, &b]);
    deliver(&w, &reach, &b, &message);
    w.pass_for_chats(5 * MINUTE, &[&a, &b]);
    let got = got(&reach, way);
    let answers = got_from(&reach, way, "studio");
    assert_eq!(answers, 1, "{got:?}");
}

#[test]
fn a_teams_message_held_as_a_strangers_is_answered_by_the_machine_that_knows_them() {
    strangers_message_is_answered_where_they_are_known(Way::Teams);
}

#[test]
fn an_a2a_message_held_as_a_strangers_is_answered_by_the_machine_that_knows_them() {
    strangers_message_is_answered_where_they_are_known(Way::A2a);
}

#[test]
fn an_a2a_message_with_nowhere_to_answer_is_answered_by_the_other_machine() {
    let w = World::new();
    for machine in ["mini", "studio"] {
        knows_peer(&w, machine, "friend");
    }
    let (a, b) = (w.start("mini"), w.start("studio"));
    let mut reach = w.reach(&[&b]);
    joins_without_the_contact(&w, &a, &mut reach);
    w.pass(3 * MINUTE, &[&a, &b]);
    let message = write(&reach, Way::A2a, "one", "question one");
    let turn = deliver(&w, &reach, &a, &message);
    assert!(a.asked("question one") > 0, "setup: the mini wrote one");
    let sent = a.store.get_side_effect(&format!("out:{turn}:1"));
    let receipt = sent.unwrap().and_then(|sent| sent.receipt);
    let receipt = format!("{receipt:?}");
    assert!(receipt.contains("a2a-no-reply:"), "setup: {receipt}");
    assert_eq!(by(&reach.peer().0), [""; 0], "setup: it went nowhere");
    w.pass(2 * MINUTE, &[&a, &b]);
    deliver(&w, &reach, &b, &message);
    w.pass_for_chats(5 * MINUTE, &[&a, &b]);
    let got = reach.peer().0;
    assert_eq!(got_from(&reach, Way::A2a, "studio"), 1, "{got:?}");
}

/// Brings `message`, which the mini settled without an answer the peer has, to the studio too.
fn studio_answers(w: &World, reach: &Reach, [a, b]: [&Copy; 2], turn: &str, message: &Written) {
    assert_eq!(by(&reach.peer().0), [""; 0], "setup: the peer has nothing");
    w.pass(2 * MINUTE, &[a, b]);
    assert!(b.copies.done(turn), "setup: the mini is through with it");
    deliver(w, reach, b, message);
    w.pass_for_chats(5 * MINUTE, &[a, b]);
    let got = reach.peer().0;
    assert_eq!(got_from(reach, Way::A2a, "studio"), 1, "{got:?}");
}

/// The peer moved, and what is at its old address refuses the mini's answer or says nothing of it.
#[test]
fn an_a2a_message_whose_answer_did_not_arrive_is_answered_by_the_other_machine() {
    let refuses = json!({"jsonrpc": "2.0", "error": {"code": -32001, "message": "not here"}});
    for says in [refuses, json!({})] {
        let w = World::new();
        for machine in ["mini", "studio"] {
            knows_peer(&w, machine, "friend");
        }
        let (a, b) = (w.start("mini"), w.start("studio"));
        let mut reach = w.reach(&[&b]);
        let old = serve(Arc::new(move |_: &str, _: &str, rpc: Value| {
            let mut says = says.clone();
            if says.get("error").is_some() {
                says["id"] = rpc["id"].clone();
            }
            says
        }));
        joins_with_the_peer_at(&w, &a, &mut reach, Some(&old.url));
        w.pass(3 * MINUTE, &[&a, &b]);
        let message = write(&reach, Way::A2a, "one", "question one");
        let turn = deliver(&w, &reach, &a, &message);
        let sent = a.store.get_side_effect(&format!("out:{turn}:1")).unwrap();
        let sent = sent.expect("setup: the mini sent one");
        assert_eq!(sent.status, ouro_arc::SideEffectStatus::Unknown, "setup");
        studio_answers(&w, &reach, [&a, &b], &turn, &message);
    }
}

/// The mini's model refuses the message, which it can tell nobody, or the agent there rests on it.
#[test]
fn an_a2a_message_the_mini_said_nothing_to_is_answered_by_the_other_machine() {
    for refused in [true, false] {
        let w = World::new();
        for machine in ["mini", "studio"] {
            knows_peer(&w, machine, "friend");
        }
        let (a, b) = (w.start("mini"), w.start("studio"));
        let mut reach = w.reach(&[&b]);
        joins_without_the_contact(&w, &a, &mut reach);
        w.pass(3 * MINUTE, &[&a, &b]);
        match refused {
            true => a.model.refuses_words.store(true, SeqCst),
            false => *w.says.lock().unwrap() = Some(ouro_core::SILENT_REPLY.into()),
        }
        let message = write(&reach, Way::A2a, "one", "question one");
        let turn = deliver(&w, &reach, &a, &message);
        let sent = a.store.get_side_effect(&format!("out:{turn}:1")).unwrap();
        assert!(sent.is_none(), "setup, refused: {refused}: {sent:?}");
        studio_answers(&w, &reach, [&a, &b], &turn, &message);
    }
}

/// The mini turned the peer away and was switched off. Its last note is from a build that can't say
/// whether anything was delivered.
#[test]
fn an_a2a_message_in_the_note_of_an_older_build_is_answered_by_the_other_machine() {
    let w = World::new();
    let (a, b) = (w.start("mini"), w.start("studio"));
    let mut reach = w.reach(&[&b]);
    joins_without_the_contact(&w, &a, &mut reach);
    w.pass(3 * MINUTE, &[&a, &b]);
    let message = write(&reach, Way::A2a, "one", "question one");
    let Written::A2a(sealed) = &message else {
        unreachable!()
    };
    let turn = turned_away(&reach, &a, sealed);
    w.pass(MINUTE, &[&a]);
    let mut note = note_of(&w, "mini");
    let told = note["turns"].as_array_mut().unwrap();
    let told = told.iter_mut().find(|t| t["key"] == turn.as_str()).unwrap();
    told["went_out"] = Value::Null;
    told.as_object_mut().unwrap().remove("delivered");
    note["at_ms"] = (w.clock.now_ms() + 1).into();
    say_as(&w, "mini", &note);
    w.pass(MINUTE, &[&b]);
    assert!(b.copies.done(&turn), "setup: the studio read it");
    deliver(&w, &reach, &b, &message);
    w.pass_for_chats(5 * MINUTE, &[&b]);
    let got = reach.peer().0;
    assert_eq!(got_from(&reach, Way::A2a, "studio"), 1, "{got:?}");
}

/// Hands over what a stranger wrote. The host keeps it, and says that it isn't accepted.
fn hear_stranger(copy: &Copy, text: &InboundParams) {
    assert!(
        copy.sense
            .wait_connected(std::time::Duration::from_secs(40))
    );
    let ack = copy.sense.send_inbound(text).unwrap();
    assert!(!ack.accepted && !ack.duplicate, "setup: {ack:?}");
}

/// Each machine keeps for itself whom it told that it doesn't know them, so a text that one held
/// must not be held again where its channel goes.
#[test]
fn a_strangers_text_held_on_one_machine_is_left_alone_when_its_channel_moves() {
    let w = World::with_remote();
    let (a, b) = (w.start("mini"), w.start("studio"));
    w.pass(3 * MINUTE, &[&a, &b]);
    let mut text = w.message("one");
    text.sender_external_id = "+15550123".into();
    text.conversation_id = "iMessage;-;+15550123".into();
    hear_stranger(&a, &text);
    assert!(a.host.wait_idle(crate::patience::PATIENCE), "setup");
    let turn = turn_for(&a, &text.idempotency_key).expect("setup: it was kept");
    let held = |copy: &Copy| {
        let held = copy.store.get_side_effect(&format!("stranger:{turn}"));
        held.unwrap().is_some()
    };
    // The studio may be first in line, and never heard it.
    w.pass_for_chats(6 * MINUTE, &[&a, &b]);
    assert!(held(&a) && !held(&b), "setup: the mini held it");
    w.takes("studio");
    w.pass(MINUTE, &[&a, &b]);
    assert_eq!(a.refusal(), Some(Refusal::Has("studio".into())), "setup");
    hear_stranger(&b, &text);
    w.pass_for_chats(5 * MINUTE, &[&a, &b]);
    assert!(turn_for(&b, &turn).is_some(), "setup: it came in there");
    assert!(!held(&b), "held a second time");
}

/// The studio asks whether it may pay. Returns the yes that somebody then writes.
fn asks_to_pay(w: &World, reach: &Reach, way: Way, b: &Copy) -> Written {
    *w.tool.lock().unwrap() = Some(("pay", json!({})));
    let turn = deliver(w, reach, b, &write(reach, way, "ask", "pay for it"));
    let waiting = b.store.list_approvals(None).unwrap();
    assert_eq!(waiting.len(), 1, "setup: the studio asked");
    assert_eq!(got_from(reach, way, "studio"), 0, "setup");
    write(reach, way, "yes", &number_on_card(b, &turn))
}

/// The number that approves the card `turn` sent. Teams shows the card itself, so it is read from
/// what the host gave the sense.
fn number_on_card(copy: &Copy, turn: &str) -> String {
    let card = copy.store.side_effect_payload(&format!("out:{turn}:1"));
    let card = card.unwrap().expect("setup: the card went out");
    let text = card["text"].as_str().unwrap();
    let (before, _) = text.split_once(" to Approve").expect("setup: it is a card");
    before.rsplit(' ').next().unwrap().into()
}

/// The mini, which asked nothing, answers the yes as it would any message.
fn mini_answers(w: &World, reach: &Reach, way: Way, [a, b]: [&Copy; 2], yes: &Written) {
    let turn = deliver(w, reach, a, yes);
    assert_eq!(got_from(reach, way, "mini"), 1, "setup");
    hear_each_other(w, [a, b]);
    assert!(b.copies.done(&turn), "setup: the studio read that");
}

fn case(answered: bool) -> &'static str {
    match answered {
        false => "setup, with no answer from the mini",
        true => "once the mini answered",
    }
}

/// Whether the approved call ran, going by what the studio's model was told.
fn paid(b: &Copy) -> bool {
    let asked = b.model.asked.lock().unwrap();
    let last = asked.iter().filter_map(|call| call.last.as_ref());
    let mut blocks = last.flat_map(|m| &m.content);
    blocks.any(|block| {
        matches!(block, ouro_core::ContentBlock::ToolResult { content, .. }
            if content.contains("paid"))
    })
}

fn yes_is_acted_on_where_the_card_is(way: Way) {
    for answered in [false, true] {
        let mut w = World::new();
        w.pays = true;
        trusts(&w, "family");
        let ([a, b], reach) = two_up(&w);
        let yes = asks_to_pay(&w, &reach, way, &b);
        if answered {
            mini_answers(&w, &reach, way, [&a, &b], &yes);
        }
        deliver(&w, &reach, &b, &yes);
        let case = case(answered);
        assert!(paid(&b), "{case}: it paid");
        let got = got(&reach, way);
        assert_eq!(got_from(&reach, way, "studio"), 1, "{case}: {got:?}");
    }
}

#[test]
fn a_repeated_teams_yes_is_acted_on_and_told_where_the_card_is() {
    yes_is_acted_on_where_the_card_is(Way::Teams);
}

#[test]
fn a_repeated_a2a_yes_is_acted_on_and_told_where_the_card_is() {
    yes_is_acted_on_where_the_card_is(Way::A2a);
}

/// Who is there besides the studio, whose card is answered.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Mini {
    Absent,
    Silent,
    Answers,
}

const MINIS: [Mini; 3] = [Mini::Absent, Mini::Silent, Mini::Answers];

fn paying() -> World {
    let w = World {
        pays: true,
        ..World::new()
    };
    trusts(&w, "family");
    w
}

/// The studio, and the mini unless it is absent, having heard each other.
fn studio_with(w: &World, mini: Mini) -> (Option<Copy>, Copy, Reach) {
    let a = (mini != Mini::Absent).then(|| w.start("mini"));
    let b = w.start("studio");
    let up: Vec<&Copy> = a.iter().chain([&b]).collect();
    let reach = w.reach(&up);
    w.pass(3 * MINUTE, &up);
    (a, b, reach)
}

/// What the studio saved and what its model read, to tell from a failure why nothing came.
fn why(w: &World, b: &Copy) -> String {
    let asked = b.model.asked.lock().unwrap();
    let read: Vec<_> = asked.iter().map(|call| &call.last).collect();
    format!("{}\n{read:#?}", rows(w, "studio"))
}

/// The approved call ran and the turn failed before it could say so. The mini answers the yes before
/// the studio tries again. Each case runs before any is judged, so one failure shows whether it
/// takes a second machine.
#[test]
fn what_came_of_an_a2a_yes_is_told_at_a_later_try_though_the_mini_answered() {
    let way = Way::A2a;
    let told = MINIS.map(|mini| {
        let w = paying();
        let (a, b, reach) = studio_with(&w, mini);
        let yes = asks_to_pay(&w, &reach, way, &b);
        b.model.fails.store(true, SeqCst);
        deliver(&w, &reach, &b, &yes);
        assert!(paid(&b), "setup: it paid");
        assert_eq!(got_from(&reach, way, "studio"), 0, "setup: and failed");
        if let Some(a) = a.as_ref().filter(|_| mini == Mini::Answers) {
            mini_answers(&w, &reach, way, [a, &b], &yes);
        }
        b.model.fails.store(false, SeqCst);
        let up: Vec<&Copy> = a.iter().chain([&b]).collect();
        w.pass_for_chats(20 * MINUTE, &up);
        let told = got_from(&reach, way, "studio");
        if told != 1 {
            eprintln!("{mini:?}: {:?}\n{}", got(&reach, way), why(&w, &b));
        }
        (mini, told)
    });
    assert_eq!(told, MINIS.map(|mini| (mini, 1)));
}
