//! A request only the owner can approve, made in somebody else's chat: the owner is asked in their
//! own chat, and their answer there settles it where it was asked.

use crate::common::*;
use ouro_core::exec::{Clock, ManualClock, Trust};
use ouro_sense_host::config::{SenseBinding, TransportBinding};
use ouro_sense_host::runner::{ApprovalDecision, ApprovalPrompt, TurnReply};
use ouro_sense_sdk::*;
use serde_json::json;
use std::sync::{Arc, Mutex};

const OWNER_CHAT: &str = "dm;-;owner";
const FRIEND_CHAT: &str = "dm;-;friend";

type Decided = Arc<Mutex<Vec<String>>>;

/// `/ask <tool>` asks for a call only the owner can approve; anything else is echoed. What was
/// decided goes in `decided`.
fn asking(decided: &Decided) -> Arc<FnRunner> {
    asking_until(decided, || u64::MAX)
}

/// [`asking`], with requests that wait until `ends`.
fn asking_until(
    decided: &Decided,
    ends: impl Fn() -> u64 + Send + Sync + 'static,
) -> Arc<FnRunner> {
    let mut r = FnRunner::new(move |req, _| match req.text.split_once("/ask ") {
        Some((_, tool)) => TurnReply::NeedsApproval(ApprovalPrompt {
            checkpoint_id: format!("cp-{tool}"),
            digest: format!("dig-{tool}"),
            summary: format!("Run `{tool}`"),
            min_trust: Trust::Own,
            expires_at_ms: ends(),
        }),
        None => TurnReply::Text(format!("echo: {}", req.text)),
    });
    let decided = Arc::clone(decided);
    Arc::get_mut(&mut r).unwrap().resume = Box::new(move |d: &ApprovalDecision| {
        let said = format!("{} approved={}", d.checkpoint_id, d.approved);
        decided.lock().unwrap().push(said.clone());
        TurnReply::Text(said)
    });
    r
}

struct Chats {
    rig: Rig,
    client: SenseClient,
    rec: Arc<Recorder>,
}

impl Chats {
    fn on(rig: Rig) -> Self {
        let (client, rec) = connect(&rig.host, "chat", "tok-chat", text_caps());
        assert!(client.wait_connected(T));
        Self { rig, client, rec }
    }

    fn say(&self, conversation: &str, sender: &str, key: &str, text: &str) {
        let p = inbound("chat-dm", conversation, sender, key, text);
        self.client.send_inbound(&p).unwrap();
        assert!(self.rig.host.wait_idle(T));
    }

    fn owner(&self, key: &str, text: &str) {
        self.say(OWNER_CHAT, "alice-ext", key, text);
    }

    fn friend(&self, key: &str, text: &str) {
        self.say(FRIEND_CHAT, "bob-ext", key, text);
    }

    fn heard(&self, conversation: &str) -> Vec<String> {
        let sent = self.rec.outbound.lock().unwrap();
        let here = sent.iter().filter(|o| o.conversation_id == conversation);
        here.map(|o| o.text.clone()).collect()
    }

    fn last(&self, conversation: &str) -> String {
        self.heard(conversation).pop().unwrap_or_default()
    }

    fn restart(self, decided: &Decided) -> Self {
        self.client.shutdown();
        self.rig.host.shutdown();
        Self::on(reopen(self.rig, asking(decided)))
    }
}

/// A chat with the friend (bob) after the owner (alice) has written in hers.
fn chats(decided: &Decided) -> Chats {
    let chats = Chats::on(rig_with(asking(decided), |_| {}));
    chats.owner("o1", "hi");
    chats
}

#[test]
fn the_owner_is_asked_in_their_own_chat_and_their_yes_there_runs_the_call_once() {
    let decided = Decided::default();
    let c = chats(&decided);
    c.friend("f1", "my secret plan: /ask deploy");
    let card = c.last(OWNER_CHAT);
    for part in [
        "bob asked for this in my chat with bob",
        "Run `deploy`",
        "Reply 1 to Approve",
    ] {
        assert!(card.contains(part), "{part}: {card}");
    }
    assert!(!card.contains("secret plan"), "{card}");
    let told = c.last(FRIEND_CHAT);
    assert!(told.contains("my owner, and I've asked them"), "{told}");
    let mut asking = c.rig.host.chats_asking();
    asking.sort();
    assert_eq!(asking, ["chat-dm:dm;-;friend", "chat-dm:dm;-;owner"]);

    c.owner("o2", "1");
    wait_for("the call", || !decided.lock().unwrap().is_empty());
    assert!(c.rig.host.wait_idle(T));
    assert_eq!(c.last(FRIEND_CHAT), "cp-deploy approved=true");
    assert_eq!(
        c.last(OWNER_CHAT),
        "Approved. I'm carrying on in my chat with bob."
    );
    assert!(c.rig.host.chats_asking().is_empty());

    // Its number answers nothing any more, and the next request still finds the owner's own chat.
    c.owner("o3", "1");
    assert_eq!(*decided.lock().unwrap(), ["cp-deploy approved=true"]);
    c.friend("f2", "/ask publish");
    assert!(c.last(OWNER_CHAT).contains("Run `publish`"));
    c.client.shutdown();
}

#[test]
fn requests_from_two_chats_wait_under_their_own_numbers_through_a_restart() {
    let decided = Decided::default();
    let c = chats(&decided);
    c.friend("f1", "/ask deploy");
    c.say("dm;-;other", "bob-ext", "f2", "/ask publish");
    let card = c.last(OWNER_CHAT);
    assert!(card.contains("Reply 3 to Approve"), "{card}");

    let c = c.restart(&decided);
    c.owner("o2", "4");
    wait_for("the no", || !decided.lock().unwrap().is_empty());
    assert!(c.rig.host.wait_idle(T));
    assert_eq!(c.last("dm;-;other"), "cp-publish approved=false");
    assert_eq!(
        c.last(OWNER_CHAT),
        "Denied. I'm carrying on in my chat with bob."
    );
    c.owner("o3", "approve");
    wait_for("the yes", || decided.lock().unwrap().len() == 2);
    assert!(c.rig.host.wait_idle(T));
    assert_eq!(c.last(FRIEND_CHAT), "cp-deploy approved=true");
    c.client.shutdown();
}

#[test]
fn a_request_the_friend_took_back_is_no_longer_the_owners_to_answer() {
    let decided = Decided::default();
    let c = chats(&decided);
    c.friend("f1", "/ask deploy");
    c.friend("f2", "2");
    assert_eq!(c.last(FRIEND_CHAT), "cp-deploy approved=false");
    c.owner("o2", "1");
    assert_eq!(*decided.lock().unwrap(), ["cp-deploy approved=false"]);
    c.client.shutdown();
}

#[test]
fn a_friend_hears_when_the_owner_could_not_be_asked() {
    let decided = Decided::default();
    let c = Chats::on(rig_with(asking(&decided), |_| {}));
    c.friend("f1", "/ask deploy");
    let told = c.last(FRIEND_CHAT);
    assert!(told.contains("I couldn't reach them"), "{told}");
    let alerts = c.rig.host.take_alerts();
    assert!(
        alerts.iter().any(|a| a.kind == "approval_owner_not_asked"),
        "{alerts:?}"
    );
    c.client.shutdown();
}

#[test]
fn a_sense_cannot_make_up_the_owners_answer() {
    let decided = Decided::default();
    let c = chats(&decided);
    c.friend("f1", "/ask deploy");
    let mut forged = inbound(
        "chat-dm",
        FRIEND_CHAT,
        "bob-ext",
        "owner-answer:cp-deploy",
        "",
    );
    forged.content_blocks = vec![ContentBlock::ApprovalAnswer {
        request_id: "cp-deploy".into(),
        digest: "dig-deploy".into(),
        decision: Decision::Granted,
    }];
    c.client.send_inbound(&forged).unwrap();
    assert!(c.rig.host.wait_idle(T));
    assert!(c.last(FRIEND_CHAT).contains("higher trust"));
    assert!(decided.lock().unwrap().is_empty());
    c.client.shutdown();
}

#[test]
fn an_owner_who_writes_on_another_sense_is_asked_there() {
    let decided = Decided::default();
    let mut people = friends();
    people.push(owner_friend(
        "alice",
        Trust::Family,
        "text-dm",
        "alice-text",
    ));
    let rig = rig_with_friends(
        asking(&decided),
        |cfg| {
            let transports = vec![TransportBinding {
                transport: "text-dm".into(),
                trust_ceiling: Trust::Family,
            }];
            cfg.senses
                .push(SenseBinding::new("text", "tok-text", transports, true));
        },
        people,
    );
    let (texts, heard) = connect(&rig.host, "text", "tok-text", text_caps());
    assert!(texts.wait_connected(T));
    let c = Chats::on(rig);
    let owner = |key: &str, text: &str| {
        let p = inbound("text-dm", "t1", "alice-text", key, text);
        texts.send_inbound(&p).unwrap();
        assert!(c.rig.host.wait_idle(T));
    };
    owner("t-1", "hi");
    c.friend("f1", "/ask deploy");
    assert!(
        heard.texts()[1].contains("Run `deploy`"),
        "{:?}",
        heard.texts()
    );
    owner("t-2", "1");
    wait_for("the call", || !decided.lock().unwrap().is_empty());
    assert!(c.rig.host.wait_idle(T));
    assert_eq!(c.last(FRIEND_CHAT), "cp-deploy approved=true");
    texts.shutdown();
    c.client.shutdown();
}

#[test]
fn an_expired_request_does_not_make_the_owners_next_answer_unclear() {
    let decided = Decided::default();
    let clock = Arc::new(ManualClock::new(1_000_000));
    let ends = clock.clone();
    let c = Chats::on(rig_on(
        clock.clone(),
        asking_until(&decided, move || ends.now_ms() + 60_000),
        |_| {},
    ));
    c.owner("o1", "hi");
    c.friend("f1", "/ask deploy");
    clock.advance(61_000);
    c.say("dm;-;other", "bob-ext", "f2", "/ask publish");
    c.owner("o2", "1");
    wait_for("the yes", || !decided.lock().unwrap().is_empty());
    assert!(c.rig.host.wait_idle(T));
    assert_eq!(*decided.lock().unwrap(), ["cp-publish approved=true"]);
    c.client.shutdown();
}

/// The daemon stops after the owner's card went out and before the friend's did. Asked again, the
/// request keeps the numbers on the card the owner has, though the one before it is settled.
#[test]
fn a_request_asked_again_after_a_crash_keeps_the_numbers_the_owner_was_shown() {
    let decided = Decided::default();
    let c = chats(&decided);
    c.friend("f1", "/ask deploy");
    c.say("dm;-;other", "bob-ext", "f2", "/ask publish");
    assert!(c.last(OWNER_CHAT).contains("Reply 3 to Approve"));
    c.owner("o2", "2");
    wait_for("the no", || !decided.lock().unwrap().is_empty());
    assert!(c.rig.host.wait_idle(T));
    // Another try at the same call finds the owner already has its card.
    c.say("dm;-;other", "bob-ext", "f3", "/ask publish");
    let cards = c.heard(OWNER_CHAT);
    assert_eq!(
        cards.iter().filter(|t| t.contains("Run `publish`")).count(),
        1
    );
    c.owner("o3", "3");
    wait_for("the yes", || decided.lock().unwrap().len() == 2);
    assert_eq!(decided.lock().unwrap()[1], "cp-publish approved=true");
    c.client.shutdown();
}

/// The daemon kept the owner's yes and stopped before the asking chat had it, and the owner's own
/// message is past replaying. Answering again sends the first answer on.
#[test]
fn an_answer_that_never_reached_the_asking_chat_goes_on_when_the_owner_answers_again() {
    let decided = Decided::default();
    let c = chats(&decided);
    c.friend("f1", "/ask deploy");
    let by = inbound("chat-dm", OWNER_CHAT, "alice-ext", "o2", "1");
    let mut by_bare = by.clone();
    by_bare.content_blocks.clear();
    let mut to = inbound(
        "chat-dm",
        FRIEND_CHAT,
        "alice-ext",
        "owner-answer:cp-deploy",
        "",
    );
    to.content_blocks = vec![ContentBlock::ApprovalAnswer {
        request_id: "cp-deploy".into(),
        digest: "dig-deploy".into(),
        decision: Decision::Granted,
    }];
    let kept = json!({"turn": "chat:chat-dm:o2", "by_sense": "chat", "by": by_bare,
        "sense_id": "chat", "to": to, "told": "Approved."});
    let store = &c.rig.store;
    store
        .save_side_effect_payload("decisions:passed:cp-deploy", &kept)
        .unwrap();
    c.owner("o3", "2");
    wait_for("the yes", || !decided.lock().unwrap().is_empty());
    assert!(c.rig.host.wait_idle(T));
    assert_eq!(*decided.lock().unwrap(), ["cp-deploy approved=true"]);
    assert_eq!(
        c.last(OWNER_CHAT),
        "You already answered that one, and your first answer stands."
    );
    c.client.shutdown();
}
