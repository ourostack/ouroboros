//! A message both machines have, where one of them was cut off or away, or answered it too.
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

    /// Teams as it is, which shows an answer while it is written. Each piece counts as sent. It
    /// shows no typing, so that no side turn says how it stands whenever a test's clock jumps.
    fn live_teams_on(&self, copy: &Copy) -> Chatting {
        let sent = Arc::default();
        let phone = Phone {
            sent: Arc::clone(&sent),
            chat: Arc::default(),
            clock: self.clock.clone(),
            unconfirmed: false,
        };
        let capabilities = Capabilities {
            typing: false,
            ..sense_teams::capabilities()
        };
        let sense = self.connect(copy, capabilities, Arc::new(phone));
        Chatting { sense, sent }
    }

    /// Whether a machine has asked another one to make a call.
    fn has_a_call_left(&self) -> bool {
        let refs = Command::new("git")
            .arg("--git-dir")
            .arg(self.dir.path().join("remote.git"))
            .args(["for-each-ref", "refs/ouro/calls/"])
            .output();
        !refs.unwrap().stdout.is_empty()
    }

    /// [`World::hang_next`] for the next call that no habit makes: [`World::pass`] waits for a
    /// habit's turn.
    fn hang_next_in_chat(&self) -> Arc<AtomicBool> {
        let hangs = Arc::new(AtomicBool::new(true));
        *self.chat_hang.lock().unwrap() = Some(Arc::clone(&hangs));
        hangs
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

#[derive(Clone, Copy, Debug, PartialEq)]
enum Says {
    AtTheEnd,
    AsItWrites,
    WithSendMessage,
    /// Its model refuses.
    Refuses,
}

/// What became of the questions zero and one, which the first machine owes, when the other machine
/// answers `answered` of them while the first one's turn on both is under way.
struct Owing {
    /// What the first machine sent of that turn, and all it sent.
    of_that_turn: usize,
    in_all: usize,
    there: usize,
    /// All it sent, word for word.
    said: Vec<String>,
    /// The newest message of each request it made afterwards.
    asked_then: Vec<String>,
}

fn answered_while_owing(says: Says, answered: &[&str], can_look: bool) -> Owing {
    let w = if can_look {
        World::new()
    } else {
        World::with_remote()
    };
    let first = w.start("mini");
    trusts_the_asker(&w, "mini");
    w.pass(MINUTE, &[&first]);
    w.copy_database();
    gives_up_on(&w, &first, &also_in_teams(&w, "zero"));
    gives_up_on(&w, &first, &w.in_real_teams());
    let hangs = w.hang_next_in_chat();
    let teams = match says {
        Says::AsItWrites => w.live_teams_on(&first),
        _ => w.teams_on(&first),
    };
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
    if says == Says::Refuses {
        first.model.declines.store(true, SeqCst);
    }
    if says == Says::WithSendMessage {
        let to = json!({"sense": "teams", "conversation_id": "a:chat", "text": "By hand"});
        *w.tool.lock().unwrap() = Some(("send_message", to));
    }
    if !can_look {
        w.lose_remote();
    }
    let before = first.model.asked.lock().unwrap().len();
    assert_eq!(sent_by(&teams), 0);
    hangs.store(false, SeqCst);
    ends(&w, &first, &[&first, &second]);
    let of_that_turn = sent_by(&teams);
    if !can_look {
        w.find_remote();
    }
    w.pass_for_chats(10 * MINUTE, &[&first, &second]);
    assert!(first.store.owed_inbound(0).unwrap().is_empty());
    let asked = first.model.asked.lock().unwrap();
    let asked_then = asked[before..].iter().map(ModelCall::asked_about);
    Owing {
        of_that_turn,
        in_all: sent_by(&teams),
        there: sent_by(&there),
        said: teams.sent.lock().unwrap().clone(),
        asked_then: asked_then.collect(),
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Answered {
    Never,
    Before,
    /// After the first machine left its message for this one to post.
    OnceAsked,
}

/// The first machine loses its Teams while it answers a question. Its turn then sends "By hand" to
/// `chat` with `send_message`, which only the other machine can post. What that one posted, when it
/// answers the question itself at `answered`.
fn posted_through_the_other(chat: &str, answered: Answered) -> Vec<String> {
    let (w, first, teams, hangs) = copied_with(|w, first| {
        trusts_the_asker(w, "mini");
        w.teams_on(first)
    });
    teams.sense.shutdown();
    until_teams_is_gone(&first);
    let second = w.start("studio");
    let there = w.teams_on(&second);
    let up = [&first, &second];
    let theirs = (answered == Answered::OnceAsked).then(|| w.hang_next_in_chat());
    if answered != Answered::Never {
        assert!(
            there
                .sense
                .send_inbound(&w.in_real_teams())
                .unwrap()
                .accepted
        );
        w.pass_for_chats_while_busy(8 * MINUTE, &[&second]);
        assert_eq!(second.asked("question one"), 1);
    }
    // The first hears that the other one has Teams.
    w.pass_for_chats_while_busy(MINUTE, &up);
    assert_eq!(sent_by(&there), usize::from(answered == Answered::Before));
    let to = json!({"sense": "teams", "conversation_id": chat, "text": "By hand"});
    *first.model.chat_tool.lock().unwrap() = Some(("send_message", to));
    hangs.store(false, SeqCst);
    let until = std::time::Instant::now() + Duration::from_secs(120);
    if let Some(theirs) = theirs {
        while !w.has_a_call_left() {
            assert!(std::time::Instant::now() < until, "it never asked");
            w.pass(SECOND, &up);
        }
        theirs.store(false, SeqCst);
        assert!(second.host.wait_idle(Duration::from_secs(30)));
        assert_eq!(sent_by(&there), 1);
    }
    while !first.host.wait_idle(Duration::from_millis(100)) {
        assert!(std::time::Instant::now() < until, "it still waits");
        // As in [`until_sent`], the clock waits for the one that looks for its answer.
        if w.behind().is_none_or(|by| by < MINUTE) {
            w.pass(15 * SECOND, &up);
        }
        second.copies.make_calls();
    }
    there.sent.lock().unwrap().clone()
}

#[test]
fn an_answer_the_other_machine_would_post_is_not_sent_once_that_one_answered() {
    let by_hand = |sent: &[String]| sent.iter().filter(|text| text.contains("By hand")).count();
    for answered in [Answered::Before, Answered::OnceAsked] {
        let sent = posted_through_the_other("a:chat", answered);
        assert_eq!((sent.len(), by_hand(&sent)), (1, 0), "{sent:?}");
        let sent = posted_through_the_other("a:other", answered);
        assert_eq!((sent.len(), by_hand(&sent)), (2, 1), "{sent:?}");
    }
    let sent = posted_through_the_other("a:chat", Answered::Never);
    assert_eq!(by_hand(&sent), 1, "{sent:?}");
}

/// Another message in the Teams chat of [`World::in_real_teams`].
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

/// How often a Teams message was answered by its own machine, cut off while answering it, and by
/// the other one, which has Teams and is up for `away` before the first is back.
fn answers_to_a_cut_off_question(away: u64) -> (usize, usize) {
    let (w, first, hangs) = copied_while_answering();
    drop(first);
    let second = w.start("studio");
    let there = w.teams_on(&second);
    if away > 0 {
        w.pass_for_chats_while_busy(away, &[&second]);
        assert_eq!(sent_by(&there), 1, "the other machine took it over");
    }
    let first = w.start("mini");
    let back = w.teams_on(&first);
    w.pass_for_chats_while_busy(5 * MINUTE, &[&first, &second]);
    hangs.store(false, SeqCst);
    (sent_by(&back), sent_by(&there))
}

#[test]
fn a_cut_off_question_answered_elsewhere_is_not_answered_again_when_its_machine_is_back() {
    assert_eq!(answers_to_a_cut_off_question(8 * MINUTE), (0, 1));
}

#[test]
fn a_cut_off_question_nobody_answered_is_answered_when_its_machine_is_back() {
    assert_eq!(answers_to_a_cut_off_question(0), (1, 0));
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
fn a_message_the_other_machine_never_had_is_answered_after_one_it_answered() {
    let (w, first, teams, hangs) = copied_with(World::teams_on);
    // The other machine's database is a copy from before this one.
    let two = also_in_teams(&w, "two");
    assert!(teams.sense.send_inbound(&two).unwrap().accepted);
    teams.sense.shutdown();
    until_teams_is_gone(&first);
    drop(first);
    let second = w.start("studio");
    let there = w.teams_on(&second);
    w.pass_for_chats_while_busy(8 * MINUTE, &[&second]);
    assert_eq!(sent_by(&there), 1);
    let first = w.start("mini");
    let back = w.teams_on(&first);
    w.pass_for_chats_while_busy(5 * MINUTE, &[&first, &second]);
    assert_eq!((sent_by(&back), sent_by(&there)), (1, 1));
    assert_eq!(first.asked("question two"), 1);
    hangs.store(false, SeqCst);
}

/// What happens on a machine that wakes with its turn still running, before its model goes on.
#[derive(Clone, Copy, PartialEq)]
enum Waking {
    Quietly,
    /// Its first look at the notes fails, for its network comes back a little later.
    WithoutNetwork,
    /// The model then answers with `send_message`.
    ToSendMessage,
    /// The model then refuses to answer.
    Refused,
}

/// The same for a machine that sleeps for `asleep` while it answers in a Teams that shows an
/// answer as it is written. `other` says whether the other machine is up meanwhile. What the first
/// one showed after it woke, and how many answers the other one gave.
fn answers_after_a_sleep(other: bool, waking: Waking) -> (Vec<String>, usize) {
    let asleep = 8 * MINUTE;
    let world = if waking == Waking::WithoutNetwork {
        World::with_remote()
    } else {
        World::new()
    };
    let (w, first, teams, hangs) = copied_in(world, |w, first| {
        if waking == Waking::ToSendMessage {
            // An acquaintance's turn can't use it.
            let asker = w.root("mini").join("friends/asker.json");
            let known = std::fs::read_to_string(&asker).unwrap();
            assert!(known.contains("acquaintance"));
            std::fs::write(asker, known.replace("acquaintance", "family")).unwrap();
        }
        w.live_teams_on(first)
    });
    let second = other.then(|| w.start("studio"));
    let there = second.as_ref().map(|second| w.teams_on(second));
    match &second {
        Some(second) => w.pass_for_chats_while_busy(asleep, &[second]),
        None => w.clock.advance(asleep),
    }
    let before = teams.sent.lock().unwrap().len();
    match waking {
        Waking::Quietly => {}
        Waking::WithoutNetwork => {
            w.lose_remote();
            first.copies.beat();
            w.find_remote();
        }
        Waking::ToSendMessage => {
            let to = json!({"sense": "teams", "conversation_id": "a:chat", "text": "By hand"});
            *w.tool.lock().unwrap() = Some(("send_message", to));
        }
        Waking::Refused => first.model.declines.store(true, SeqCst),
    }
    hangs.store(false, SeqCst);
    let up: Vec<&Copy> = std::iter::once(&first).chain(&second).collect();
    ends(&w, &first, &up);
    let shown = teams.sent.lock().unwrap()[before..].to_vec();
    (shown, there.map_or(0, |there| sent_by(&there)))
}

#[test]
fn a_machine_that_wakes_shows_nothing_of_an_answer_the_other_one_gave() {
    for waking in [
        Waking::Quietly,
        Waking::WithoutNetwork,
        Waking::ToSendMessage,
        Waking::Refused,
    ] {
        let (here, there) = answers_after_a_sleep(true, waking);
        assert_eq!((here, there), (vec![], 1));
    }
}

#[test]
fn a_question_nobody_answered_while_its_machine_slept_is_answered_when_it_wakes() {
    let (here, _) = answers_after_a_sleep(false, Waking::Quietly);
    assert!(here.last().unwrap().contains("question one"), "{here:?}");
    let (here, _) = answers_after_a_sleep(false, Waking::ToSendMessage);
    assert!(here.iter().any(|said| said == "By hand"), "{here:?}");
    let (here, _) = answers_after_a_sleep(false, Waking::Refused);
    assert_eq!(here.len(), 1, "{here:?}");
}

#[test]
fn a_follow_up_the_other_machine_is_on_is_answered_once() {
    let (w, first, teams, hangs) = copied_with(World::live_teams_on);
    let two = also_in_teams(&w, "two");
    assert!(teams.sense.send_inbound(&two).unwrap().accepted);
    *w.tool.lock().unwrap() = Some(("no_such_tool", json!({})));
    let again = w.hang_next_in_chat();
    hangs.store(false, SeqCst);
    let until = std::time::Instant::now() + Duration::from_secs(30);
    while first.asked("question two") == 0 {
        assert!(std::time::Instant::now() < until, "it never read it");
        std::thread::sleep(Duration::from_millis(20));
    }
    // The other machine answers the first question and is still on the second.
    let second = w.start("studio");
    let there = w.teams_on(&second);
    let on_one = w.hang_next_in_chat();
    w.pass_for_chats_while_busy(8 * MINUTE, &[&second]);
    assert!(second.asked("question one") > 0);
    assert!(there.sense.send_inbound(&two).unwrap().accepted);
    let on_two = w.hang_next_in_chat();
    on_one.store(false, SeqCst);
    w.pass_for_chats_while_busy(5 * MINUTE, &[&second]);
    assert_eq!(sent_by(&there), 1);
    assert!(second.asked("question two") > 0);
    again.store(false, SeqCst);
    ends(&w, &first, &[&first, &second]);
    assert_eq!(sent_by(&teams), 1);
    on_two.store(false, SeqCst);
    ends(&w, &second, &[&first, &second]);
    assert_eq!((sent_by(&teams), sent_by(&there)), (1, 1));
}

#[test]
fn an_answer_from_the_other_machine_leaves_an_earlier_question_only_this_one_had_owed() {
    let w = World::new();
    let first = w.start("mini");
    let teams = w.live_teams_on(&first);
    w.pass(MINUTE, &[&first]);
    w.copy_database();
    // It fails as it would, so the host has booked when to look at it again.
    first.model.fails.store(true, SeqCst);
    let zero = also_in_teams(&w, "zero");
    assert!(teams.sense.send_inbound(&zero).unwrap().accepted);
    assert!(first.host.wait_idle(crate::patience::PATIENCE));
    first.model.fails.store(false, SeqCst);
    let store = &first.store;
    let hangs = w.hang_next_in_chat();
    assert!(
        teams
            .sense
            .send_inbound(&w.in_real_teams())
            .unwrap()
            .accepted
    );
    let until = std::time::Instant::now() + Duration::from_secs(30);
    while first.asked("question one") == 0 {
        assert!(std::time::Instant::now() < until, "the turn never began");
        std::thread::sleep(Duration::from_millis(20));
    }
    says_what_it_is_on(&w, &first);
    // Its machine sleeps, and the other one gets the later question and answers it.
    let second = w.start("studio");
    let there = w.teams_on(&second);
    assert!(
        there
            .sense
            .send_inbound(&w.in_real_teams())
            .unwrap()
            .accepted
    );
    w.pass_for_chats_while_busy(8 * MINUTE, &[&second]);
    assert_eq!(sent_by(&there), 1);
    hangs.store(false, SeqCst);
    ends(&w, &first, &[&first, &second]);
    // It drops its answer to that, and then answers the earlier one.
    w.pass_for_chats(15 * MINUTE, &[&first, &second]);
    assert!(store.owed_inbound(0).unwrap().is_empty());
    assert_eq!(first.asked("question one"), 1);
    assert!(first.asked("question zero") > 0);
    assert!(sent_by(&teams) > 0);
    assert_eq!(sent_by(&there), 1);
}

#[test]
fn a_machine_that_only_slept_does_not_answer_what_it_gave_up_and_the_other_answered() {
    hears_the_next_question_while_owing(false);
}

/// The same once it has the other one's notes, which say that the question was answered.
#[test]
fn a_machine_that_knows_the_other_answered_does_not_answer_that_with_the_next_question() {
    hears_the_next_question_while_owing(true);
}

fn hears_the_next_question_while_owing(heard: bool) {
    let w = World::new();
    let first = w.start("mini");
    let teams = w.teams_on(&first);
    w.pass(MINUTE, &[&first]);
    w.copy_database();
    gives_up_on(&w, &first, &w.in_real_teams());
    let second = w.start("studio");
    let there = w.teams_on(&second);
    assert!(
        there
            .sense
            .send_inbound(&w.in_real_teams())
            .unwrap()
            .accepted
    );
    w.pass_for_chats_while_busy(3 * MINUTE, &[&second]);
    assert_eq!(sent_by(&there), 1);
    if heard {
        (0..2).for_each(|_| [&first, &second].iter().for_each(|copy| copy.copies.beat()));
        let key = format!("teams:teams:{}", w.in_real_teams().idempotency_key);
        assert!(first.copies.done(&key), "it read that the other answered");
    }
    let two = also_in_teams(&w, "two");
    assert!(teams.sense.send_inbound(&two).unwrap().accepted);
    ends(&w, &first, &[&first, &second]);
    assert_eq!(sent_by(&teams), 1);
    assert_eq!(first.asked("question two"), 1);
    assert_eq!(first.asked("question one"), 0);
    assert!(first.store.owed_inbound(0).unwrap().is_empty());
}

#[test]
fn an_unconfirmed_answer_the_other_machine_gave_too_leaves_an_earlier_question_owed() {
    let w = World::new();
    let first = w.start("mini");
    let teams = w.teams_that(&first, true);
    w.pass(MINUTE, &[&first]);
    w.copy_database();
    gives_up_on(&w, &first, &also_in_teams(&w, "zero"));
    assert!(
        teams
            .sense
            .send_inbound(&w.in_real_teams())
            .unwrap()
            .accepted
    );
    assert!(first.host.wait_idle(crate::patience::PATIENCE));
    teams.sense.shutdown();
    until_teams_is_gone(&first);
    drop(first);
    let second = w.start("studio");
    let there = w.teams_on(&second);
    assert!(
        there
            .sense
            .send_inbound(&w.in_real_teams())
            .unwrap()
            .accepted
    );
    w.pass_for_chats_while_busy(8 * MINUTE, &[&second]);
    assert_eq!(sent_by(&there), 1);
    let first = w.start("mini");
    let back = w.teams_on(&first);
    w.pass_for_chats(3 * MINUTE, &[&first, &second]);
    assert_eq!(sent_by(&there), 1);
    assert_eq!(sent_by(&back), 1, "only the earlier question is answered");
    assert!(first.asked("question zero") > 0);
    assert!(first.store.owed_inbound(0).unwrap().is_empty());
}

#[test]
fn a_copy_of_this_machines_own_unconfirmed_answer_does_not_settle_the_question() {
    let w = World::new();
    let first = w.start("mini");
    let teams = w.teams_that(&first, true);
    w.pass(MINUTE, &[&first]);
    let zero = also_in_teams(&w, "zero");
    assert!(teams.sense.send_inbound(&zero).unwrap().accepted);
    // Its answer is sent again under the same key until the host gives up hearing that it arrived,
    // and so is the one to what it then owes.
    w.pass_for_chats(8 * MINUTE, &[&first]);
    let key = format!("teams:teams:{}", zero.idempotency_key);
    let owes = || {
        let chats = first.store.owed_inbound(0).unwrap();
        let mut owed = chats.iter().flat_map(|chat| &chat.messages);
        owed.any(|m| m.inbound_key == key)
    };
    assert!(owes(), "nothing says that it arrived");
    w.copy_database();
    let second = w.start("studio");
    w.pass_for_chats(3 * MINUTE, &[&first, &second]);
    let two = also_in_teams(&w, "two");
    assert!(teams.sense.send_inbound(&two).unwrap().accepted);
    assert!(first.host.wait_idle(crate::patience::PATIENCE));
    assert!(shown_beside(&first, "question two", "question zero"));
}

#[test]
fn an_owed_question_that_waited_for_a_place_is_not_settled_by_a_copy_of_this_machines_answer() {
    let mut w = World::new();
    w.one_turn = Some("mini");
    let first = w.start("mini");
    let teams = w.teams_that(&first, true);
    w.pass(MINUTE, &[&first]);
    let zero = also_in_teams(&w, "zero");
    assert!(teams.sense.send_inbound(&zero).unwrap().accepted);
    assert!(first.host.wait_idle(crate::patience::PATIENCE));
    // The copy holds the answer as given: nothing has given up hearing that it arrived.
    w.copy_database();
    let second = w.start("studio");
    // Another chat has the only place by the time this machine gives up, so the next try waits.
    let hangs = w.hang_next_in_chat();
    let two = InboundParams {
        conversation_id: "a:other".into(),
        ..also_in_teams(&w, "two")
    };
    assert!(teams.sense.send_inbound(&two).unwrap().accepted);
    let until = std::time::Instant::now() + Duration::from_secs(30);
    while first.asked("question two") == 0 {
        assert!(std::time::Instant::now() < until, "the turn never began");
        std::thread::sleep(Duration::from_millis(20));
    }
    w.pass_for_chats_while_busy(5 * MINUTE, &[&first, &second]);
    let key = format!("teams:teams:{}", zero.idempotency_key);
    let copied = second.store.recent_turns(0, 100).unwrap();
    let said = copied.iter().find(|t| t.key == key).unwrap();
    assert!(
        said.state == "done" && said.went_out != Some(false),
        "{said:?}"
    );
    assert_eq!(first.asked("question zero"), 1, "the place is still taken");
    hangs.store(false, SeqCst);
    w.pass_for_chats(3 * MINUTE, &[&first, &second]);
    assert!(first.asked("question zero") > 1, "it was tried again");
}

#[test]
fn a_question_settled_by_this_machines_own_unconfirmed_answer_stays_owed_here() {
    let w = World::new();
    let first = w.start("mini");
    let teams = w.teams_on(&first);
    w.pass(MINUTE, &[&first]);
    w.copy_database();
    gives_up_on(&w, &first, &w.in_real_teams());
    let second = w.start("studio");
    let there = w.teams_that(&second, true);
    assert!(
        there
            .sense
            .send_inbound(&w.in_real_teams())
            .unwrap()
            .accepted
    );
    w.pass_for_chats(3 * MINUTE, &[&first, &second]);
    let mut answers = there.sent.lock().unwrap().clone();
    answers.dedup();
    assert_eq!(answers.len(), 1, "one answer, sent again: {answers:?}");
    // The first machine settles its question, and says so in its note. The other one gives up
    // hearing that its answer arrived, and then that the one to what it still owes did.
    teams.sense.shutdown();
    until_teams_is_gone(&first);
    let back = w.teams_on(&first);
    w.pass_for_chats(8 * MINUTE, &[&first, &second]);
    assert_eq!(sent_by(&back), 0);
    let two = also_in_teams(&w, "two");
    assert!(there.sense.send_inbound(&two).unwrap().accepted);
    assert!(second.host.wait_idle(crate::patience::PATIENCE));
    assert!(shown_beside(&second, "question two", "question one"));
}

#[test]
fn a_question_given_up_here_is_answered_when_the_other_machines_answer_never_left() {
    let w = World::new();
    let first = w.start("mini");
    w.pass(MINUTE, &[&first]);
    w.copy_database();
    let key = gives_up_on(&w, &first, &w.in_real_teams());
    let second = w.start("studio");
    let event = ouro_arc::InboundEvent {
        transport: "teams",
        idempotency_key: &key,
        payload: &json!({"sense_id": "teams", "params": w.in_real_teams()}),
    };
    let (store, now) = (&second.store, w.clock.now_ms());
    store.record_inbound(&event, now).unwrap();
    store.begin_turn(&key, 5, now).unwrap();
    let answer = format!("out:{key}:1");
    let send = ouro_arc::SideEffectAttempt {
        idempotency_key: &answer,
        action: "send_message",
        digest: "digest",
        supports_idempotency: false,
        can_reconcile: false,
    };
    store.begin_side_effect(&send, now).unwrap();
    store.mark_unsent(&answer, now).unwrap();
    store.complete_turn(&key).unwrap();
    w.pass(MINUTE, &[&first, &second]);
    drop(second);
    let teams = w.teams_on(&first);
    w.pass_for_chats(8 * MINUTE, &[&first]);
    assert_eq!(sent_by(&teams), 1);
    assert!(first.store.owed_inbound(0).unwrap().is_empty());
}

#[test]
fn an_answer_is_checked_again_when_the_first_look_failed() {
    let (w, first, teams, hangs) = copied_in(World::with_remote(), World::teams_on);
    teams.sense.shutdown();
    until_teams_is_gone(&first);
    drop(first);
    let second = w.start("studio");
    let there = w.teams_on(&second);
    w.pass_for_chats_while_busy(8 * MINUTE, &[&second]);
    w.lose_remote();
    let first = w.start("mini");
    let again = w.hang_next_in_chat();
    let back = w.live_teams_on(&first);
    let until = std::time::Instant::now() + Duration::from_secs(30);
    while first.asked("question one") == 0 {
        assert!(std::time::Instant::now() < until, "the turn never began");
        std::thread::sleep(Duration::from_millis(20));
    }
    // The network is back while the model works.
    w.find_remote();
    again.store(false, SeqCst);
    ends(&w, &first, &[&first, &second]);
    assert_eq!((sent_by(&back), sent_by(&there)), (0, 1));
    hangs.store(false, SeqCst);
}

#[test]
fn a_question_that_failed_here_and_was_answered_there_is_not_answered_again_as_owed() {
    failed_here_and_answered_there(5);
}

#[test]
fn a_question_given_up_here_and_answered_there_is_not_answered_again_as_owed() {
    failed_here_and_answered_there(0);
}

/// `mini` owes an earlier question that only it has. Its try at the next one fails, with `tries`
/// allowed, and `studio` answers that one before `mini` starts again.
fn failed_here_and_answered_there(tries: u32) {
    let w = World::new();
    let first = w.start("mini");
    let teams = w.teams_on(&first);
    w.pass(MINUTE, &[&first]);
    w.copy_database();
    let hangs = w.hang_next_in_chat();
    gives_up_on(&w, &first, &also_in_teams(&w, "zero"));
    let store = first.store.clone();
    let message = w.in_real_teams();
    assert!(teams.sense.send_inbound(&message).unwrap().accepted);
    let until = std::time::Instant::now() + Duration::from_secs(30);
    while first.asked("question one") == 0 {
        assert!(std::time::Instant::now() < until, "the turn never began");
        std::thread::sleep(Duration::from_millis(20));
    }
    says_what_it_is_on(&w, &first);
    // Its try fails, and it stops before it tries again.
    teams.sense.shutdown();
    until_teams_is_gone(&first);
    drop(first);
    let key = format!("teams:teams:{}", message.idempotency_key);
    store.fail_turn(&key, "down", tries).unwrap();
    drop(store);
    let second = w.start("studio");
    let there = w.teams_on(&second);
    assert!(there.sense.send_inbound(&message).unwrap().accepted);
    w.pass_for_chats_while_busy(8 * MINUTE, &[&second]);
    assert_eq!(sent_by(&there), 1);

    let first = w.start("mini");
    let back = w.teams_on(&first);
    w.pass_for_chats(3 * MINUTE, &[&first, &second]);
    assert_eq!(sent_by(&there), 1);
    assert_eq!(sent_by(&back), 1, "only the earlier question is answered");
    assert!(first.asked("question zero") > 0);
    assert!(first.store.owed_inbound(0).unwrap().is_empty());
    hangs.store(false, SeqCst);
}

/// The same Teams or A2A message reaches a second copy if a delivery is retried after the bot
/// was pointed at another machine, or a peer tries it again at the agent's new address. The
/// second copy leaves it once a note says the first answered it. With no word of that, the person
/// and the peer each get two answers.
#[test]
fn a_teams_or_a2a_message_that_reaches_both_copies_is_answered_once_if_the_notes_say_so() {
    for notes in [Notes::SayAnswered, Notes::RemoteAway, Notes::FirstStopped] {
        let w = World::with_remote();
        let (a, b) = (w.start("mini"), w.start("studio"));
        let mut reach = w.reach(&[&a, &b]);
        w.pass(3 * MINUTE, &[&a, &b]);
        if notes == Notes::RemoteAway {
            w.lose_remote();
            w.pass(MINUTE, &[&a, &b]);
        }
        let (message, sealed) = (
            reach.teams_message("one"),
            reach.peer_message("question two"),
        );
        let teams = reach.teams_to(&a, &message, w.clock.now_ms());
        let a2a = reach.a2a_to(&a, &sealed);
        assert!(a.host.wait_idle(crate::patience::PATIENCE), "{notes:?}");
        assert_eq!(by(&reach.teams()), ["mini"], "{notes:?}");
        assert_eq!(by(&reach.peer().0), ["mini"], "{notes:?}");
        match notes {
            Notes::SayAnswered => {
                w.pass(2 * MINUTE, &[&a, &b]);
                for id in [&teams, &a2a] {
                    let turn = turn_for(&a, id).unwrap();
                    assert!(
                        b.copies.done(&turn),
                        "the studio read that the mini answered {id}"
                    );
                }
            }
            Notes::RemoteAway => w.pass(2 * MINUTE, &[&a, &b]),
            Notes::FirstStopped => {
                reach.stop("mini");
                drop(a);
            }
        }
        assert_eq!(reach.teams_to(&b, &message, w.clock.now_ms()), teams);
        assert_eq!(reach.a2a_to(&b, &sealed), a2a);
        assert!(b.host.wait_idle(crate::patience::PATIENCE), "{notes:?}");
        let (chat, (took, refused)) = (reach.teams(), reach.peer());
        let answered: &[&str] = match notes {
            Notes::SayAnswered => &["mini"],
            Notes::RemoteAway | Notes::FirstStopped => &["mini", "studio"],
        };
        assert_eq!(by(&chat), answered, "{notes:?}");
        assert_eq!(by(&took), answered, "{notes:?}");
        assert!(chat.iter().all(|r| r.from == BOT), "{chat:?}");
        assert!(took.iter().all(|r| r.from == reach.agent.did), "{took:?}");
        assert!(refused.is_empty(), "{notes:?}: {refused:?}");
    }
}

#[test]
fn a_turn_on_owed_questions_stops_when_the_other_machine_answers_one() {
    for says in [Says::AtTheEnd, Says::AsItWrites, Says::WithSendMessage] {
        let now = answered_while_owing(says, &["one"], true);
        assert_eq!((now.of_that_turn, now.there), (0, 1), "{says:?}");
        assert!(
            now.in_all > 0,
            "{says:?}: only this machine had the earlier one"
        );
        let again = now
            .asked_then
            .iter()
            .filter(|m| m.contains("harness: owed"));
        let again: Vec<_> = again.collect();
        assert!(!again.is_empty(), "{says:?}: {:?}", now.asked_then);
        for shown in again {
            assert!(shown.contains("question zero"), "{says:?}: {shown}");
            assert!(!shown.contains("question one"), "{says:?}: {shown}");
        }
    }
}

#[test]
fn a_turn_on_owed_questions_still_answers_its_own_when_the_other_machine_answered_an_earlier_one() {
    for says in [Says::AtTheEnd, Says::AsItWrites, Says::WithSendMessage] {
        let now = answered_while_owing(says, &["zero"], true);
        assert_eq!((now.of_that_turn, now.there), (0, 1), "{says:?}");
        // Not the reply to both that it had written.
        let said = now.said.concat();
        assert!(!said.is_empty(), "{says:?}");
        assert!(!said.contains("question zero"), "{says:?}: {said}");
        assert!(
            says == Says::AsItWrites || now.in_all == 1,
            "{says:?}: {said}"
        );
        let again = now.asked_then.last().unwrap();
        assert!(again.contains("question one"), "{says:?}: {again}");
        assert!(!again.contains("question zero"), "{says:?}: {again}");
    }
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
        let now = answered_while_owing(Says::Refuses, answered, true);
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

#[test]
fn a_turn_on_owed_questions_answers_them_when_no_other_machine_is_known_to_have() {
    for says in [Says::AtTheEnd, Says::WithSendMessage] {
        let now = answered_while_owing(says, &[], true);
        assert!(now.of_that_turn > 0, "{says:?}");
        assert_eq!((now.in_all, now.there), (now.of_that_turn, 0), "{says:?}");
    }
    let now = answered_while_owing(Says::AtTheEnd, &["one"], false);
    assert_eq!((now.of_that_turn, now.in_all), (1, 1));
}

/// The first machine is on questions zero and one, which only it has, and loses its Teams. The
/// other one answers one of them, and so won't post what the first then sends about both. That
/// ends the first one's turn without a word, which says nothing of the question nobody answered.
#[test]
fn a_question_nobody_answered_stays_owed_when_the_other_machine_would_not_post_the_answer() {
    for recovering in [false, true] {
        let w = World::new();
        let first = w.start("mini");
        trusts_the_asker(&w, "mini");
        w.pass(MINUTE, &[&first]);
        w.copy_database();
        let zero = also_in_teams(&w, "zero");
        let until = std::time::Instant::now() + Duration::from_secs(180);
        // The other machine answers the question whose turn failed, or the earlier one.
        let (teams, hangs, theirs, left) = if recovering {
            let teams = w.teams_on(&first);
            gives_up_on(&w, &first, &zero);
            first.model.breaks.store(true, SeqCst);
            let hangs = w.hang_next_in_chat();
            assert!(
                teams
                    .sense
                    .send_inbound(&w.in_real_teams())
                    .unwrap()
                    .accepted
            );
            (teams, hangs, w.in_real_teams(), "question zero")
        } else {
            gives_up_on(&w, &first, &zero);
            gives_up_on(&w, &first, &w.in_real_teams());
            let hangs = w.hang_next_in_chat();
            (w.teams_on(&first), hangs, zero, "question one")
        };
        let (kind, answered) = if recovering {
            ("harness: recovery", "question one")
        } else {
            ("question zero", "question zero")
        };
        while !shown_beside(&first, kind, "question one") {
            assert!(std::time::Instant::now() < until, "it never tried again");
            w.pass_for_chats_while_busy(30 * SECOND, &[&first]);
        }
        assert!(shown_beside(&first, "question zero", "question one"));
        teams.sense.shutdown();
        until_teams_is_gone(&first);
        let second = w.start("studio");
        let there = w.teams_on(&second);
        let up = [&first, &second];
        let answering = w.hang_next_in_chat();
        assert!(there.sense.send_inbound(&theirs).unwrap().accepted);
        while second.asked(answered) == 0 {
            assert!(std::time::Instant::now() < until, "nobody else answers");
            w.pass_for_chats_while_busy(30 * SECOND, &[&second]);
        }
        // The first hears that the other one has Teams.
        w.pass_for_chats_while_busy(MINUTE, &up);
        let to = json!({"sense": "teams", "conversation_id": "a:chat", "text": "By hand"});
        *w.tool.lock().unwrap() = Some(("send_message", to));
        first.model.done_after_tools.store(true, SeqCst);
        hangs.store(false, SeqCst);
        while !w.has_a_call_left() {
            assert!(std::time::Instant::now() < until, "it never asked");
            w.pass(SECOND, &up);
        }
        answering.store(false, SeqCst);
        assert!(second.host.wait_idle(crate::patience::PATIENCE));
        assert_eq!(sent_by(&there), 1);
        while !first.host.wait_idle(Duration::from_millis(100)) {
            assert!(std::time::Instant::now() < until, "it still waits");
            w.pass(15 * SECOND, &up);
            second.copies.make_calls();
        }
        assert_eq!((sent_by(&teams), sent_by(&there)), (0, 1), "{recovering}");
        let before = first.model.asked.lock().unwrap().len();
        let back = w.teams_on(&first);
        w.pass_for_chats(10 * MINUTE, &up);
        assert_eq!((sent_by(&back), sent_by(&there)), (1, 1), "{recovering}");
        assert!(first.store.owed_inbound(0).unwrap().is_empty());
        let asked = first.model.asked.lock().unwrap();
        let then = asked[before..].iter().map(ModelCall::asked_about);
        let then: Vec<_> = then.filter(|m| m.contains("harness: owed")).collect();
        assert_eq!(then.len(), 1, "{recovering}: {then:?}");
        assert!(
            then[0].contains(left) && !then[0].contains(answered),
            "{then:?}"
        );
    }
}

#[test]
fn a_control_phrase_on_the_other_machine_answers_no_question_before_it() {
    for (phrase, cut_off) in [("/resume", false), ("resume checking in", true)] {
        let (w, first) = if cut_off {
            let (w, first, _hangs) = copied_while_answering();
            (w, first)
        } else {
            let w = World::new();
            let first = w.start("mini");
            w.pass(MINUTE, &[&first]);
            w.copy_database();
            gives_up_on(&w, &first, &w.in_real_teams());
            (w, first)
        };
        drop(first);
        trusts_the_asker(&w, "studio");
        let second = w.start("studio");
        let there = w.teams_on(&second);
        let question = gives_up_on(&w, &second, &w.in_real_teams());
        let control = InboundParams {
            content_blocks: vec![ouro_sense_sdk::ContentBlock::Text {
                text: phrase.into(),
            }],
            ..also_in_teams(&w, "control")
        };
        assert!(there.sense.send_inbound(&control).unwrap().accepted);
        assert!(second.host.wait_idle(crate::patience::PATIENCE));
        assert_eq!(sent_by(&there), 1, "{phrase}: only that it resumed");
        let owed = second.store.owed_anywhere(0).unwrap();
        let mut owed = owed.iter().flat_map(|chat| &chat.messages);
        assert!(owed.any(|m| m.inbound_key == question), "{phrase}");
        second.copies.beat();

        let first = w.start("mini");
        let back = w.teams_on(&first);
        w.pass_for_chats(8 * MINUTE, &[&first, &second]);
        assert_eq!(sent_by(&back) + sent_by(&there), 2, "{phrase}");
        for copy in [&first, &second] {
            assert!(copy.store.owed_inbound(0).unwrap().is_empty(), "{phrase}");
        }
    }
}
