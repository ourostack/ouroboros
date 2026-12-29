//! A person hears a job's news from their chat, not from a second notification turn.

use crate::common::*;
use ouro_arc::TurnStatus;
use ouro_core::Trust;
use ouro_sense_host::relay::{Handed, Relayed};
use ouro_sense_host::runner::TurnReply;
use std::sync::{Arc, Mutex};

#[test]
fn what_is_handed_over_with_nobody_talking_starts_one_turn() {
    let heard = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&heard);
    let runner = FnRunner::new(move |req, _| {
        seen.lock()
            .unwrap()
            .push((req.session_id.clone(), req.text.clone()));
        TurnReply::Text("The synthetic bakery's van arrives at nine.".into())
    });
    let rig = rig_with(runner, |_| {});
    let (client, rec) = connect(&rig.host, "chat", "tok-chat", text_caps());
    assert!(client.wait_connected(T));
    client
        .send_inbound(&inbound(
            "chat-dm",
            "c1",
            "alice-ext",
            "ask",
            "When is the van?",
        ))
        .unwrap();
    assert!(rig.host.wait_idle(T));
    let before = rec.texts().len();
    let line = Handed {
        from: "scheduled:synthetic-job",
        text: "Checked the synthetic dispatch sheet: nine.",
        in_reply_to: None,
        key: "synthetic-job-result",
    };
    assert_eq!(
        rig.host.relay("chat", "c1", &line, Trust::Family).unwrap(),
        Relayed::Handed
    );
    assert!(rig.host.wait_idle(T));
    assert_eq!(rec.texts().len(), before + 1);
    assert_eq!(
        rec.texts().last().unwrap(),
        "The synthetic bakery's van arrives at nine."
    );
    let heard = heard.lock().unwrap();
    assert_eq!(heard.len(), 2);
    assert_eq!(heard[1].0, "chat-dm:c1");
    assert!(heard[1].1.contains(line.text));
    assert_eq!(
        rig.host.relay("chat", "c1", &line, Trust::Family).unwrap(),
        Relayed::AlreadyHanded
    );
    assert_eq!(
        rig.store
            .turn_attempt("chat:chat-dm:relay:synthetic-job-result")
            .unwrap()
            .unwrap()
            .status,
        TurnStatus::Completed
    );
    client.shutdown();
}
