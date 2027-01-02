//! #6565: what the owner said yes to is kept with their reason, and speaks for the next ask.

use super::{FAMILY_PHONE, GUEST_PHONE, LEE_PHONE, ROBIN_PHONE, World, a_world_with_an_owner};
use ouro_core::Trust;
use ouro_daemon::SyntheticModel;
use ouro_daemon::TurnRequest;
use serde_json::{Value, json};

const OWN: &str = "imessage:ari";
const REASON: &str = "Whoever is at home needs to let him in";

impl World {
    /// What `tool` answers a turn of `session`: its result whole, or why not.
    fn tool(
        &self,
        tool: &str,
        session: &str,
        trust: Trust,
        input: &Value,
    ) -> Result<Value, String> {
        let mut req = TurnRequest::new(session, &format!("/tool {tool} {input}"));
        req.trust = trust;
        req.inbound_key = Some(self.next_key("turn"));
        self.daemon.run_turn(&req, &SyntheticModel).unwrap();
        let said = self.last_result(session);
        serde_json::from_str(&said).map_err(|_| said)
    }

    /// `phone` asks in `chat` for the `step`, which their turn leaves for Family.
    fn leaves(&self, phone: &str, chat: &str, trust: Trust, step: &str) -> String {
        assert!(self.deliver_from(phone, chat, "Can you look?"));
        assert!(self.daemon.sense_host().unwrap().wait_idle(super::WAIT));
        let ask = json!({"step": step, "why": "They asked", "evidence": "The chat"});
        let left = self.family_request(&format!("imessage:{chat}"), trust, ask);
        left["id"].as_str().unwrap().to_string()
    }

    fn settling(&self, id: &str, mut with: Value) -> Result<Value, String> {
        with["id"] = json!(id);
        let session = format!("scheduled:{}", ouro_arc::family_review_task(id));
        self.tool("family_request", &session, Trust::Family, &with)
    }

    /// What the turn that settles `id` is shown of earlier yeses.
    fn agreed(&self, id: &str) -> Value {
        self.settling(id, json!({})).unwrap()["agreed"].clone()
    }

    /// The turn that settles `id` asks the owner `question`, and records that it did.
    fn asks_the_owner(&self, id: &str, question: &str, goes_by: Option<&str>) {
        let session = format!("scheduled:{}", ouro_arc::family_review_task(id));
        let send = json!({"sense": "imessage", "conversation_id": "ari", "text": question});
        let sent = self.tool("send_message", &session, Trust::Family, &send);
        assert!(format!("{sent:?}").contains("delivered"), "{sent:?}");
        let ask = json!({"status": "asked", "reason": question, "goes_by": goes_by});
        self.settling(id, ask).unwrap();
    }

    /// The owner is asked about `id` and answers in their own chat.
    fn asked_and_told(&self, id: &str, goes_by: Option<&str>, mut answer: Value) -> Value {
        self.asks_the_owner(id, &format!("Ask {id}. ok?"), goes_by);
        self.ari_says("There you are");
        answer["id"] = json!(id);
        let said = self.tool("family_request", OWN, Trust::Family, &answer);
        said.unwrap()
    }

    /// Three yeses to one reason, each about something else. Answers its id.
    fn agrees_three_times(&self) -> String {
        for n in 0..3 {
            let id = self.leaves(ROBIN_PHONE, "robin", Trust::Friend, &format!("Number {n}"));
            let yes =
                json!({"status": "done", "owner_said": format!("sure {n}"), "reason": REASON});
            self.asked_and_told(&id, None, yes);
        }
        self.reasons(&json!({}))["agreed"][0]["id"]
            .as_str()
            .unwrap()
            .into()
    }

    fn reasons(&self, input: &Value) -> Value {
        self.tool("agreed_reasons", OWN, Trust::Family, input)
            .unwrap()
    }
}

#[test]
fn a_yes_is_kept_with_its_words_and_its_reason() {
    let world = a_world_with_an_owner();
    let id = world.leaves(
        ROBIN_PHONE,
        "robin",
        Trust::Friend,
        "Send the plumber's number",
    );
    world.asks_the_owner(&id, "Robin asked for the plumber. ok?", None);
    world.ari_says("sure, she's at home that day");
    // Saying only that it's done would lose what they said, so that isn't taken.
    let bare = json!({"id": id, "status": "done"});
    let why = world
        .tool("family_request", OWN, Trust::Family, &bare)
        .unwrap_err();
    assert!(why.contains("`owner_said`"), "{why}");
    let mut yes = bare;
    yes["owner_said"] = json!("sure, she's at home that day");
    let told = world
        .tool("family_request", OWN, Trust::Family, &yes)
        .unwrap();
    // Without a reason it speaks for nothing, and the agent is told to ask for one.
    assert!(
        told["kept"]["note"]
            .as_str()
            .unwrap()
            .contains("Ask them why"),
        "{told}"
    );
    let next = world.leaves(LEE_PHONE, "lee", Trust::Friend, "Send the painter's number");
    assert_eq!(world.agreed(&next), json!([]));

    let gives = json!({"id": told["kept"]["id"], "reason": REASON});
    world.reasons(&gives);
    let kept = world.agreed(&next);
    assert_eq!(kept[0]["reason"], REASON, "{kept}");
    let yes = &kept[0]["yeses"][0];
    assert_eq!(yes["they_said"], "sure, she's at home that day");
    assert_eq!(yes["to"], "Robin asked for the plumber. ok?");
    assert_eq!(yes["who_for"], json!(["Robin"]));
    assert_eq!(yes["day"].as_str().unwrap().len(), "2027-01-02".len());

    // Nobody else's chat is shown any of it, nor a group the owner is in.
    for (session, trust) in [("imessage:robin", Trust::Friend), ("cli", Trust::Family)] {
        let said = world.tool("agreed_reasons", session, trust, &json!({}));
        assert!(!said.unwrap_err().contains("at home"));
    }
    let read = world.family_request("cli", Trust::Family, json!({"id": next}));
    assert!(read.get("agreed").is_none(), "{read}");
    world.in_the_group(&[ROBIN_PHONE, FAMILY_PHONE]);
    world.group_hears("trip", FAMILY_PHONE, "/tool agreed_reasons {}");
    let said = world.history("imessage:trip").last().unwrap().1.clone();
    assert!(!said.contains("at home"), "{said}");
}

#[test]
fn a_yes_for_one_thing_is_not_a_yes_for_the_next() {
    let world = a_world_with_an_owner();
    let first = world.leaves(
        ROBIN_PHONE,
        "robin",
        Trust::Friend,
        "Send the plumber's number",
    );
    let yes = json!({"status": "done", "owner_said": "sure", "reason": REASON});
    world.asked_and_told(&first, None, yes);
    let next = world.leaves(
        ROBIN_PHONE,
        "robin",
        Trust::Friend,
        "Send the painter's number",
    );
    let kept = world.agreed(&next);
    assert_eq!(kept[0]["next"], "ask", "{kept}");
    // Nor does a family member's turn make a yes of what it was told.
    let said =
        json!({"id": next, "status": "done", "owner_said": "Ari said yes", "reason": REASON});
    let told = world
        .tool("family_request", "cli", Trust::Family, &said)
        .unwrap();
    assert!(
        told["kept"].as_str().unwrap().contains("Not kept"),
        "{told}"
    );
    assert_eq!(world.reasons(&json!({}))["agreed"][0]["agreed_times"], 1);
}

#[test]
fn a_reason_he_has_agreed_with_three_times_lets_it_go_ahead_and_say_so() {
    let world = a_world_with_an_owner();
    let reason = world.agrees_three_times();
    // It was Robin who got the earlier things; the reason carries to Lee.
    let next = world.leaves(LEE_PHONE, "lee", Trust::Friend, "Send the painter's number");
    let kept = world.agreed(&next);
    assert_eq!(kept[0]["next"], "go ahead", "{kept}");
    let went = json!({"status": "done", "goes_by": reason});
    let told = world.settling(&next, went).unwrap();
    let tell = told["tell_the_owner"].as_str().unwrap();
    assert!(
        tell.contains("`owners_chat`") && tell.contains(REASON),
        "{told}"
    );

    world.ari_says("Morning");
    let shown = world.context_of("Morning");
    assert!(
        shown.contains("without asking them") && shown.contains("painter"),
        "{shown}"
    );
    world.deliver_from(LEE_PHONE, "lee", "Thanks for that");
    assert!(world.daemon.sense_host().unwrap().wait_idle(super::WAIT));
    assert!(!world.context_of("Thanks for that").contains(REASON));
    let counts = world.reasons(&json!({}));
    let month = json!({"asked": 3, "went_ahead": 1, "put_right": 0});
    assert_eq!(counts["last_30_days"], month, "{counts}");
}

#[test]
fn being_put_right_goes_back_to_asking() {
    let world = a_world_with_an_owner();
    let reason = world.agrees_three_times();
    world.reasons(&json!({"id": reason, "put_right": true}));
    let next = world.leaves(LEE_PHONE, "lee", Trust::Friend, "Send the painter's number");
    assert_eq!(world.agreed(&next)[0]["next"], "ask");

    // So does a no to a question that named the reason.
    let world = a_world_with_an_owner();
    let reason = world.agrees_three_times();
    let next = world.leaves(LEE_PHONE, "lee", Trust::Friend, "Send the painter's number");
    let no = json!({"status": "declined", "reason": "Not him"});
    world.asked_and_told(&next, Some(&reason), no);
    let other = world.leaves(LEE_PHONE, "lee", Trust::Friend, "Send the roofer's number");
    let kept = world.agreed(&other);
    assert_eq!(
        (&kept[0]["next"], &kept[0]["agreed_times"]),
        (&json!("ask"), &json!(0))
    );
}

#[test]
fn an_acquaintance_is_always_checked() {
    let world = a_world_with_an_owner();
    world.agrees_three_times();
    let ask = |step: &str| world.leaves(GUEST_PHONE, "guest", Trust::Acquaintance, step);
    let first = ask("Send the plumber's number");
    assert_eq!(
        world.agreed(&first),
        json!([]),
        "no reason carries over to them"
    );
    let yes = json!({"status": "done", "owner_said": "ok, him too", "reason": REASON});
    world.asked_and_told(&first, None, yes);
    let kept = world.agreed(&ask("Send the painter's number"));
    assert_eq!(kept[0]["next"], "ask", "{kept}");
    assert_eq!(kept[0]["yeses"].as_array().unwrap().len(), 1, "{kept}");
}

#[test]
fn a_yes_taken_back_is_gone() {
    let world = a_world_with_an_owner();
    let reason = world.agrees_three_times();
    let last = world.reasons(&json!({}))["agreed"][0]["yeses"][0].clone();
    world.reasons(&json!({"id": reason, "take_back": true, "yes": last["yes"]}));
    let next = world.leaves(LEE_PHONE, "lee", Trust::Friend, "Send the painter's number");
    let kept = world.agreed(&next);
    assert_eq!(kept[0]["next"], "ask", "{kept}");
    assert!(
        !kept
            .to_string()
            .contains(last["they_said"].as_str().unwrap())
    );
    world.reasons(&json!({"id": reason, "take_back": true}));
    assert_eq!(world.agreed(&next), json!([]));
}
