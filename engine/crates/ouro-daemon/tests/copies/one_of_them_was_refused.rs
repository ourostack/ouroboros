//! A message both machines have, which the model of one of them refuses.
//!
//! Most start from a database copied from one machine to the other, as when an agent is given its
//! second one. Each message says where its chat is reached, as every one from Teams does, so a
//! machine that took it over, or comes back to it, asks the others.

use super::*;

impl World {
    /// [`World::in_teams`] as sense-teams hands it on.
    fn in_real_teams(&self) -> InboundParams {
        InboundParams {
            transport_meta: json!({"route": {"service_url": "https://example.test"}}),
            ..self.in_teams()
        }
    }

    /// [`World::hang_next`] for the next call that no habit makes: [`World::pass`] waits for a
    /// habit's turn.
    fn hang_next_in_chat(&self) -> Arc<AtomicBool> {
        let hangs = Arc::new(AtomicBool::new(true));
        *self.chat_hang.lock().unwrap() = Some(Arc::clone(&hangs));
        hangs
    }
}

impl ModelCall {
    /// What it was asked last, without the harness's context, whose now board quotes what the
    /// agent's other machines said lately.
    fn asked_about(&self) -> String {
        let Some(last) = &self.last else {
            return String::new();
        };
        let skip = usize::from(ouro_mind::prompt::turn_context_of(last).is_some());
        format!("{:?}", &last.content[skip..])
    }
}

/// A daemon says at once what it is on. A note of the same moment as its last isn't news.
fn says_what_it_is_on(w: &World, copy: &Copy) {
    w.clock.advance(1);
    copy.copies.beat();
}

/// Lets `up` hear each other until `copy` is done: a turn whose message another machine may have
/// taken over asks the others before it writes, and waits for their notes.
#[track_caller]
fn ends(w: &World, copy: &Copy, up: &[&Copy]) {
    // 40 steps are 10 made-up minutes, far more than the 90 s it waits with no word of them.
    for _ in 0..40 {
        if copy.host.wait_idle(Duration::from_millis(500)) {
            return;
        }
        w.pass(15 * SECOND, up);
    }
    panic!("it still waits");
}

/// The first machine is answering a Teams message, and has said so, when its database is copied.
/// Returns what lets its model go on.
fn copied_in(
    w: World,
    teams: impl FnOnce(&World, &Copy) -> Chatting,
) -> (World, Copy, Chatting, Arc<AtomicBool>) {
    let first = w.start("mini");
    let teams = teams(&w, &first);
    w.pass(MINUTE, &[&first]);
    let hangs = w.hang_next_in_chat();
    assert!(
        teams
            .sense
            .send_inbound(&w.in_real_teams())
            .unwrap()
            .accepted
    );
    crate::patience::until("the turn began", || first.asked("question one") > 0);
    says_what_it_is_on(&w, &first);
    w.copy_database();
    (w, first, teams, hangs)
}

fn copied_with(
    teams: impl FnOnce(&World, &Copy) -> Chatting,
) -> (World, Copy, Chatting, Arc<AtomicBool>) {
    copied_in(World::new(), teams)
}

fn copied_while_answering() -> (World, Copy, Arc<AtomicBool>) {
    let (w, first, teams, hangs) = copied_with(World::teams_on);
    teams.sense.shutdown();
    until_teams_is_gone(&first);
    (w, first, hangs)
}

fn trusts_the_asker(w: &World, machine: &str) {
    let asker = w.root(machine).join("friends/asker.json");
    let known = std::fs::read_to_string(&asker).unwrap();
    assert!(known.contains("acquaintance"));
    std::fs::write(asker, known.replace("acquaintance", "family")).unwrap();
}

/// What became of the questions zero and one, which the first machine owes, when the other machine
/// answers `answered` of them while the first one's turn on both is under way and then refused.
struct Owing {
    /// What the first machine sent of that turn, and all it sent.
    of_that_turn: usize,
    in_all: usize,
    /// All it sent, word for word.
    said: Vec<String>,
}

fn refused_while_owing(answered: &[&str]) -> Owing {
    let w = World::new();
    let first = w.start("mini");
    trusts_the_asker(&w, "mini");
    w.pass(MINUTE, &[&first]);
    w.copy_database();
    gives_up_on(&w, &first, &also_in_teams(&w, "zero"));
    gives_up_on(&w, &first, &w.in_real_teams());
    let hangs = w.hang_next_in_chat();
    let teams = w.teams_on(&first);
    let until = std::time::Instant::now() + Duration::from_secs(60);
    while first.asked("question one") == 0 {
        assert!(std::time::Instant::now() < until, "it never tried again");
        w.pass_for_chats_while_busy(30 * SECOND, &[&first]);
    }
    assert!(shown_beside(&first, "question zero", "question one"));
    let second = w.start("studio");
    let there = w.teams_on(&second);
    for id in answered {
        let message = match *id {
            "one" => w.in_real_teams(),
            id => also_in_teams(&w, id),
        };
        assert!(there.sense.send_inbound(&message).unwrap().accepted);
        assert!(second.host.wait_idle(Duration::from_secs(30)));
    }
    w.pass_for_chats_while_busy(3 * MINUTE, &[&second]);
    assert_eq!(sent_by(&there), answered.len());
    first.model.declines.store(true, SeqCst);
    assert_eq!(sent_by(&teams), 0);
    hangs.store(false, SeqCst);
    ends(&w, &first, &[&first, &second]);
    let of_that_turn = sent_by(&teams);
    w.pass_for_chats(10 * MINUTE, &[&first, &second]);
    assert!(first.store.owed_inbound(0).unwrap().is_empty());
    Owing {
        of_that_turn,
        in_all: sent_by(&teams),
        said: teams.sent.lock().unwrap().clone(),
    }
}

fn also_in_teams(w: &World, id: &str) -> InboundParams {
    InboundParams {
        idempotency_key: format!("teams:chat:{id}"),
        content_blocks: w.message(id).content_blocks,
        ..w.in_real_teams()
    }
}

/// Records on `copy` that its turn on the Teams message `p` failed for good, and gives its key.
fn gives_up_on(w: &World, copy: &Copy, p: &InboundParams) -> String {
    let key = format!("teams:teams:{}", p.idempotency_key);
    let event = ouro_arc::InboundEvent {
        transport: "teams",
        idempotency_key: &key,
        payload: &json!({"sense_id": "teams", "params": p}),
    };
    copy.store.record_inbound(&event, w.clock.now_ms()).unwrap();
    copy.store.fail_turn(&key, "down", 0).unwrap();
    key
}

/// Whether the turn on the message `about`, on `copy`, was shown `owed` too.
fn shown_beside(copy: &Copy, about: &str, owed: &str) -> bool {
    let asked = copy.model.asked.lock().unwrap();
    let mut shown = asked.iter().map(ModelCall::asked_about);
    shown.any(|last| last.contains(about) && last.contains(owed))
}

/// The first machine was cut off while it answered a question, and the other one's model refuses
/// it: at once, or once it has answered `by_hand`. That machine stops while the turn that tells
/// the person of it hangs. How many messages it sent.
fn refused_by_the_other(by_hand: bool) -> (World, usize, [Arc<AtomicBool>; 2]) {
    let (w, first, hangs) = copied_while_answering();
    drop(first);
    let second = w.start("studio");
    let there = w.teams_on(&second);
    let telling = Arc::new(AtomicBool::new(true));
    *second.model.hangs_once_refused.lock().unwrap() = Some(Arc::clone(&telling));
    *second.model.refuses_in_chat.lock().unwrap() = Some(by_hand);
    if by_hand {
        trusts_the_asker(&w, "studio");
        let to = json!({"sense": "teams", "conversation_id": "a:chat", "text": "By hand"});
        *second.model.chat_tool.lock().unwrap() = Some(("send_message", to));
    }
    w.pass_for_chats_while_busy(8 * MINUTE, &[&second]);
    let question = format!("teams:teams:{}", w.in_real_teams().idempotency_key);
    assert!(
        second.store.turn_refused(&question).unwrap(),
        "the question itself was refused"
    );
    let hung = second.model.hung.lock().unwrap();
    let tells = format!("{question}#refused");
    assert!(
        hung.iter().any(|(key, ..)| *key == tells),
        "the turn that tells them runs"
    );
    drop(hung);
    let sent = sent_by(&there);
    there.sense.shutdown();
    until_teams_is_gone(&second);
    drop(second);
    (w, sent, [hangs, telling])
}

/// The same with no database copied: the other machine took the message over from the notes, as
/// any two machines of an agent do.
#[test]
fn a_question_refused_by_the_machine_that_took_it_over_is_answered_by_its_own_while_nobody_was_told()
 {
    let (w, [a, b], mut reach, hangs) = goes_quiet_in_a_turn();
    let telling = Arc::new(AtomicBool::new(true));
    *b.model.hangs_once_refused.lock().unwrap() = Some(Arc::clone(&telling));
    *b.model.refuses_in_chat.lock().unwrap() = Some(false);
    w.pass_for_chats_while_busy(5 * MINUTE, &[&b]);
    let hung = b.model.hung.lock().unwrap();
    assert!(
        hung.iter().any(|(key, ..)| key.ends_with("#refused")),
        "the turn that tells them runs"
    );
    drop(hung);
    assert_eq!(by(&reach.teams()), [""; 0]);
    // It stops for good, and the first one wakes.
    reach.stop("studio");
    drop(b);
    hangs.store(false, SeqCst);
    w.pass_for_chats(5 * MINUTE, &[&a]);
    assert_eq!(by(&reach.teams()), ["mini"]);
    telling.store(false, SeqCst);
}

/// Once its own machine has answered it, the other one doesn't say that it was blocked.
#[test]
fn a_cut_off_question_refused_elsewhere_is_answered_here_while_nobody_was_told() {
    let (w, sent, hangs) = refused_by_the_other(false);
    assert_eq!(sent, 0);
    let first = w.start("mini");
    let back = w.teams_on(&first);
    w.pass_for_chats_while_busy(5 * MINUTE, &[&first]);
    assert_eq!(sent_by(&back), 1);
    let second = w.start("studio");
    let there = w.teams_on(&second);
    w.pass_for_chats_while_busy(5 * MINUTE, &[&first, &second]);
    assert_eq!((sent_by(&back), sent_by(&there)), (1, 0));
    hangs.iter().for_each(|hang| hang.store(false, SeqCst));
}

#[test]
fn a_cut_off_question_answered_by_hand_and_then_refused_elsewhere_is_not_answered_again() {
    let (w, sent, hangs) = refused_by_the_other(true);
    assert_eq!(sent, 1);
    let first = w.start("mini");
    let back = w.teams_on(&first);
    w.pass_for_chats_while_busy(5 * MINUTE, &[&first]);
    assert_eq!(sent_by(&back), 0);
    hangs.iter().for_each(|hang| hang.store(false, SeqCst));
}

#[test]
fn a_refusal_of_owed_questions_is_told_unless_the_other_machine_answered_them() {
    // Of that turn, and in all: an earlier question nobody answered then has a try of its own.
    let cases: [(&[&str], usize, usize); 4] = [
        (&[], 1, 2),
        (&["zero"], 1, 1),
        (&["one"], 0, 1),
        (&["zero", "one"], 0, 0),
    ];
    for (answered, of_that_turn, in_all) in cases {
        let now = refused_while_owing(answered);
        let sent = (now.of_that_turn, now.in_all);
        assert_eq!(sent, (of_that_turn, in_all), "{answered:?}: {:?}", now.said);
    }
}

#[test]
fn a_refusal_is_not_told_once_the_other_machine_answered_the_question() {
    let (w, first, teams, hangs) = copied_with(World::teams_on);
    let second = w.start("studio");
    let there = w.teams_on(&second);
    assert!(
        there
            .sense
            .send_inbound(&w.in_real_teams())
            .unwrap()
            .accepted
    );
    // The first is asleep for long enough that this one takes its question over.
    w.pass_for_chats_while_busy(8 * MINUTE, &[&second]);
    first.model.declines.store(true, SeqCst);
    hangs.store(false, SeqCst);
    ends(&w, &first, &[&first, &second]);
    assert_eq!((sent_by(&teams), sent_by(&there)), (0, 1));
}

/// It wrote "on it" and its machine fell asleep. The other one answered, and then the model of the
/// first refused the question.
#[test]
fn a_refusal_after_a_first_word_is_not_told_once_the_other_machine_answered() {
    let w = World::new();
    let (a, b) = (w.start("mini"), w.start("studio"));
    trusts_the_asker(&w, "mini");
    let reach = w.reach(&[&a, &b]);
    w.pass(3 * MINUTE, &[&a, &b]);
    let input = json!({"sense": "teams", "conversation_id": "a:1-chat-one",
        "text": "on it", "as_said": "They wait for it."});
    *a.model.chat_tool.lock().unwrap() = Some(("send_message", input));
    let hangs = Arc::new(AtomicBool::new(true));
    *a.model.hangs_after_a_tool.lock().unwrap() = Some(Arc::clone(&hangs));
    reach.teams_to(&a, &reach.teams_message("one"), w.clock.now_ms());
    crate::patience::until("it goes on after its first word", || {
        !a.model.hung.lock().unwrap().is_empty()
    });
    // It is signed by neither.
    assert_eq!(by(&reach.teams()), ["nobody"]);
    w.clock.advance(1);
    a.copies.beat();
    b.copies.beat();
    w.pass_for_chats(5 * MINUTE, &[&b]);
    assert_eq!(by(&reach.teams()), ["nobody", "studio"]);
    for _ in 0..2 {
        [&a, &b].iter().for_each(|copy| copy.copies.beat());
    }
    a.model.declines.store(true, SeqCst);
    hangs.store(false, SeqCst);
    w.pass_for_chats(5 * MINUTE, &[&a, &b]);
    let question = "teams:teams:";
    let refused = |key: &str| key.starts_with(question) && a.store.turn_refused(key).unwrap();
    let hung = a.model.hung.lock().unwrap();
    assert!(refused(&hung[0].0), "the question itself was refused");
    let chat = reach.teams();
    assert_eq!(by(&chat), ["nobody", "studio"], "{chat:?}");
}
