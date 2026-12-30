//! Replies carry the real subject and threading headers, Screener notices stay owner-private,
//! and reply threads survive a restart.

use ouro_sense_sdk::telemetry::Level;
use ouro_sense_sdk::testing::{MockConnector, MockHost};
use ouro_sense_sdk::{
    ActionName, ActionRequest, ActionResult, ActionStatus, Frame, Limits, MemorySink, OutboundKind,
    OutboundParams, RpcError, code, method, now_ms,
};
use sense_mail::adapters::{MailAdapter, MailOutboundRequest, MailPoll, MailPollItem, WaitingMail};
use sense_mail::contract::{
    MailAuthenticationState, MailAuthenticationSummary, MailAutonomyPolicy, MailAutonomyRateLimit,
    MailCompartmentKind, MailConfigError, MailPlacement, MailSenderPolicyAction,
    MailSenderPolicyMatch, MailSenderPolicyRecord, PrivateMailEnvelope, ResolvedMailAddress,
    SenderPolicyMatchKind,
};
use sense_mail::threads::{
    MAX_REFERENCES, MAX_THREADS, ReplyContext, ThreadBook, message_id, message_ids, reply_subject,
    thread_root,
};
use sense_mail::{
    MailSense, MailSenseConfig, OWNER_PRIVATE_SCREENER, SCREENER_SENDER_ID, resolve_threads_file,
    threads_file_in,
};
use serde_json::{Value, json};
use std::collections::{BTreeMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const MAILBOX: &str = "assistant@ouro.bot";

/// A mail service in memory: lists the mail queued so far and who was decided on, and records
/// what was sent. `friend@example.com` starts let in.
struct FakeMail {
    inbox: Mutex<Vec<MailPollItem>>,
    policies: Mutex<Vec<MailSenderPolicyRecord>>,
    sent: Mutex<Vec<MailOutboundRequest>>,
    /// How many more parts of a sender's waiting mail it hands over before it fails.
    parts_left: Mutex<usize>,
}

impl Default for FakeMail {
    fn default() -> Self {
        Self {
            inbox: Mutex::default(),
            policies: Mutex::new(vec![decision(
                "friend@example.com",
                MailSenderPolicyAction::Allow,
            )]),
            sent: Mutex::default(),
            parts_left: Mutex::new(usize::MAX),
        }
    }
}

fn decision(sender: &str, action: MailSenderPolicyAction) -> MailSenderPolicyRecord {
    MailSenderPolicyRecord {
        schema_version: 1,
        policy_id: format!("policy-{sender}"),
        agent_id: "assistant".into(),
        scope: "native".into(),
        matcher: MailSenderPolicyMatch {
            kind: SenderPolicyMatchKind::Email,
            value: sender.into(),
        },
        action,
        reason: "known".into(),
        created_at: "2026-12-08T00:00:00Z".into(),
    }
}

impl FakeMail {
    fn deliver(&self, item: MailPollItem) {
        self.inbox.lock().unwrap().push(item);
    }

    fn sent(&self) -> Vec<MailOutboundRequest> {
        self.sent.lock().unwrap().clone()
    }
}

impl MailAdapter for FakeMail {
    fn name(&self) -> &'static str {
        "fake"
    }

    fn poll_inbound(&self) -> Result<MailPoll, RpcError> {
        // The mail service hands over the newest 25.
        let mut messages = self.inbox.lock().unwrap().clone();
        messages.sort_by_key(|m| std::cmp::Reverse(m.received_at_ms));
        messages.truncate(25);
        Ok(MailPoll {
            messages,
            sender_policies: self.policies.lock().unwrap().clone(),
        })
    }

    fn send_outbound(&self, req: &MailOutboundRequest) -> Result<String, RpcError> {
        self.sent.lock().unwrap().push(req.clone());
        Ok(format!("sent:{}", req.idempotency_key))
    }

    fn decide_sender(
        &self,
        sender: &str,
        action: MailSenderPolicyAction,
        reason: &str,
    ) -> Result<bool, RpcError> {
        if reason != "Ari asked" {
            return Err(RpcError::new(code::TERMINAL, "the mail service said no"));
        }
        let mut policies = self.policies.lock().unwrap();
        let before = std::mem::replace(&mut *policies, vec![decision(sender, action)]);
        Ok(before != *policies)
    }

    /// Two at a time, oldest first.
    fn waiting_from(&self, sender: &str, after: Option<&str>) -> Result<WaitingMail, RpcError> {
        let mut parts = self.parts_left.lock().unwrap();
        if *parts == 0 {
            return Err(RpcError::new(code::RETRYABLE, "the mail service is away"));
        }
        *parts -= 1;
        let mut theirs = self.inbox.lock().unwrap().clone();
        theirs.retain(|m| m.sender == sender);
        theirs.sort_by_key(|m| m.received_at_ms);
        let from = after.map_or(0, |a| a.parse::<usize>().unwrap());
        let next = (from + 2 < theirs.len()).then(|| (from + 2).to_string());
        let messages = theirs.into_iter().skip(from).take(2).collect();
        Ok(WaitingMail { messages, next })
    }
}

fn envelope(
    message_id: Option<&str>,
    in_reply_to: Option<&str>,
    references: Option<&str>,
    subject: &str,
) -> PrivateMailEnvelope {
    PrivateMailEnvelope {
        message_id: message_id.map(str::to_string),
        in_reply_to: in_reply_to.map(str::to_string),
        references: references.map(|r| vec![r.to_string()]),
        from: vec!["friend@example.com".into()],
        to: vec![MAILBOX.into()],
        cc: vec![],
        subject: subject.into(),
        date: None,
        text: "Does 7 work?".into(),
        html: None,
        snippet: "Does 7 work?".into(),
        attachments: vec![],
        untrusted_content_warning: "untrusted".into(),
    }
}

fn mail(id: &str, sender: &str, envelope: PrivateMailEnvelope) -> MailPollItem {
    MailPollItem {
        message_id: id.into(),
        sender: sender.into(),
        recipient: MAILBOX.into(),
        received_at_ms: 1_700_000_000_000,
        raw_size: 400,
        authentication: Some(MailAuthenticationSummary {
            spf: MailAuthenticationState::Pass,
            dkim: MailAuthenticationState::Pass,
            dmarc: MailAuthenticationState::Pass,
            arc: MailAuthenticationState::None,
        }),
        encrypted: None,
        plaintext: Some(envelope),
    }
}

fn autonomy_policy() -> MailAutonomyPolicy {
    MailAutonomyPolicy {
        schema_version: 1,
        policy_id: "auto".into(),
        agent_id: "assistant".into(),
        mailbox_address: MAILBOX.into(),
        enabled: true,
        kill_switch: false,
        allowed_recipients: vec!["friend@example.com".into()],
        allowed_domains: vec![],
        max_recipients_per_message: 1,
        rate_limit: MailAutonomyRateLimit {
            max_sends: 50,
            window_ms: 60_000,
        },
    }
}

fn config(threads_file: Option<PathBuf>) -> MailSenseConfig {
    MailSenseConfig {
        resolved_mailbox: ResolvedMailAddress {
            address: MAILBOX.into(),
            agent_id: "assistant".into(),
            mailbox_id: "mb-1".into(),
            compartment_kind: MailCompartmentKind::Native,
            compartment_id: "native".into(),
            key_id: "k1".into(),
            public_key_pem: String::new(),
            default_placement: MailPlacement::Screener,
            source: None,
        },
        private_keys: BTreeMap::new(),
        autonomy_policy: Some(autonomy_policy()),
        poll_interval: Duration::ZERO,
        embedded_smtp_enabled: false,
        threads_file,
    }
}

struct Rig {
    host: MockHost,
    sense: MailSense,
    mail: Arc<FakeMail>,
    telemetry: Arc<MemorySink>,
    /// Turns the host got while an action's answer was awaited.
    turns: Mutex<VecDeque<Value>>,
    connector: MockConnector,
}

impl Rig {
    fn start(cfg: MailSenseConfig) -> Rig {
        let (host, connector) = MockHost::new("tok-mail", Limits::default(), true);
        Self::on(cfg, host, connector, Arc::new(FakeMail::default()))
    }

    /// The same mailbox and host, with the sense restarted.
    fn restart(self) -> Rig {
        self.sense.stop();
        // The host lets go of the old connection a moment after the sense does.
        let deadline = Instant::now() + Duration::from_secs(10);
        while self.host.is_connected() {
            assert!(Instant::now() < deadline, "the sense never hung up");
            std::thread::sleep(Duration::from_millis(10));
        }
        Self::on(config(None), self.host, self.connector, self.mail)
    }

    fn on(
        cfg: MailSenseConfig,
        host: MockHost,
        connector: MockConnector,
        mail: Arc<FakeMail>,
    ) -> Rig {
        let telemetry = Arc::new(MemorySink::default());
        let sense = MailSense::start(
            cfg,
            "tok-mail",
            Arc::new(connector.share()),
            mail.clone(),
            telemetry.clone(),
        )
        .unwrap();
        assert!(sense.client().wait_connected(Duration::from_secs(3)));
        Rig {
            host,
            sense,
            mail,
            telemetry,
            turns: Mutex::default(),
            connector,
        }
    }

    /// Delivers one message and returns the inbound turn the host got for it.
    fn receive(&self, item: MailPollItem) -> Value {
        self.mail.deliver(item);
        assert_eq!(self.sense.poll_now().unwrap(), 1);
        self.inbound()
    }

    /// The next inbound turn the host got.
    fn inbound(&self) -> Value {
        if let Some(turn) = self.turns.lock().unwrap().pop_front() {
            return turn;
        }
        let Some(Frame::Request { params, .. }) = self
            .host
            .recv_method(method::INBOUND, Duration::from_secs(3))
        else {
            panic!("the host got no inbound turn");
        };
        params
    }

    /// Asks the sense to do `action` and returns what it said.
    fn act(&self, id: &str, action: ActionName, args: Value) -> ActionResult {
        let request = ActionRequest {
            meta: self.host.meta(),
            request_id: id.into(),
            action,
            args,
            deadline: now_ms() + 60_000,
        };
        self.send(&request)
    }

    fn send(&self, request: &ActionRequest) -> ActionResult {
        assert!(self.host.push(method::ACTION_REQUEST, request, None));
        loop {
            match self.host.recv(Duration::from_secs(3)) {
                Some(
                    Frame::Request { method, params, .. } | Frame::Notification { method, params },
                ) => {
                    if method == method::ACTION_RESULT {
                        return serde_json::from_value(params).unwrap();
                    }
                    if method == method::INBOUND {
                        self.turns.lock().unwrap().push_back(params);
                    }
                }
                Some(_) => {}
                None => panic!("the sense gave no result"),
            }
        }
    }

    fn reply(&self, id: u64, conversation: &str, thread: Option<&str>) -> Result<Value, RpcError> {
        let params = OutboundParams {
            asked_by: None,
            meta: self.host.meta(),
            idempotency_key: format!("out-{id}"),
            transport: "mail".into(),
            conversation_id: conversation.into(),
            thread_id: thread.map(str::to_string),
            in_reply_to: None,
            kind: OutboundKind::Message,
            stream_id: None,
            text: "Seven works.".into(),
            composed_ui: None,
            attachments: vec![],
        };
        assert!(self.host.push(method::OUTBOUND, &params, Some(id)));
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            let left = deadline
                .checked_duration_since(Instant::now())
                .expect("no response to the outbound");
            match self.host.recv(left) {
                Some(Frame::Response { id: got, outcome }) if got == id => return outcome,
                Some(_) => {}
                None => panic!("no response to the outbound"),
            }
        }
    }

    fn events(&self, name: &str) -> Vec<ouro_sense_sdk::telemetry::TelemetryEvent> {
        self.telemetry
            .events()
            .into_iter()
            .filter(|e| e.name == name)
            .collect()
    }
}

fn strings(ids: &[&str]) -> Vec<String> {
    ids.iter().map(|s| s.to_string()).collect()
}

#[test]
fn an_imbox_reply_carries_the_real_subject_and_threading_headers() {
    let rig = Rig::start(config(None));

    // A reply in a thread the agent started: the thread is named by its root.
    let turn = rig.receive(mail(
        "ws-2",
        "Friend <FRIEND@example.com>",
        envelope(
            Some("<m2@example.com>"),
            Some("<m1@ouro.bot>"),
            Some("<m0@example.com> <m1@ouro.bot>"),
            "Re: Dinner Friday",
        ),
    ));
    assert_eq!(turn["conversation_id"], "friend@example.com");
    assert_eq!(turn["sender_external_id"], "friend@example.com");
    assert_eq!(turn["thread_id"], "<m0@example.com>");
    // The Screener let them in; a Screener notice says nothing of the kind.
    assert_eq!(turn["transport_meta"]["admitted"], true);

    let receipt = rig
        .reply(1, "friend@example.com", Some("<m0@example.com>"))
        .unwrap();
    assert_eq!(receipt["external_message_id"], "sent:out-1");
    let sent = rig.mail.sent();
    assert_eq!(sent[0].to, strings(&["friend@example.com"]));
    assert_eq!(sent[0].subject, "Re: Dinner Friday");
    assert_eq!(sent[0].in_reply_to.as_deref(), Some("<m2@example.com>"));
    assert_eq!(
        sent[0].references,
        strings(&["<m0@example.com>", "<m1@ouro.bot>", "<m2@example.com>"])
    );

    // A new thread from the friend: its own id names it, brackets added.
    let turn = rig.receive(mail(
        "ws-3",
        "friend@example.com",
        envelope(Some("m3@example.com"), None, None, "Lunch?"),
    ));
    assert_eq!(turn["thread_id"], "<m3@example.com>");
    rig.reply(2, "friend@example.com", Some("<m3@example.com>"))
        .unwrap();
    let sent = rig.mail.sent();
    assert_eq!(sent[1].subject, "Re: Lunch?");
    assert_eq!(sent[1].in_reply_to.as_deref(), Some("<m3@example.com>"));
    assert_eq!(sent[1].references, strings(&["<m3@example.com>"]));

    // A message outside any thread starts one.
    rig.reply(3, "friend@example.com", None).unwrap();
    let sent = rig.mail.sent();
    assert_eq!(sent[2].subject, "Message from agent");
    assert_eq!(sent[2].in_reply_to, None);
    assert!(sent[2].references.is_empty());
    assert!(rig.events("reply_context_missing").is_empty());
    rig.sense.stop();
}

#[test]
fn a_screener_notice_is_owner_private_and_a_reply_to_it_is_never_emailed() {
    let rig = Rig::start(config(None));
    let mut unscreened = envelope(Some("<s1@example.org>"), None, None, "Secret subject line");
    unscreened.text = "secret body text".into();
    let turn = rig.receive(mail("ws-9", "stranger@example.org", unscreened));

    assert_eq!(turn["conversation_id"], OWNER_PRIVATE_SCREENER);
    assert_eq!(turn["sender_external_id"], SCREENER_SENDER_ID);
    assert!(turn["thread_id"].is_null());
    let text = turn["content_blocks"][0]["text"].as_str().unwrap();
    assert!(text.contains("stranger@example.org"), "{text}");
    assert!(text.contains("not emailed"), "{text}");
    assert!(!text.contains("Secret subject"), "{text}");
    assert!(!text.contains("secret body"), "{text}");
    let meta = &turn["transport_meta"];
    assert_eq!(meta["owner_private"], true);
    assert_eq!(meta["audience"], "owner");
    assert_eq!(meta["reply_policy"], "withheld");
    assert_eq!(meta["screened_sender"], "stranger@example.org");
    assert_eq!(meta["placement"], "screener");
    assert!(meta["admitted"].is_null());
    assert_eq!(meta["body_redacted"], true);

    // The reply completes the turn but goes nowhere, even into a conversation shaped like
    // an address.
    let receipt = rig.reply(1, OWNER_PRIVATE_SCREENER, None).unwrap();
    assert_eq!(
        receipt["external_message_id"],
        "withheld:owner-private:out-1"
    );
    let receipt = rig
        .reply(2, "owner-private:stranger@example.org", None)
        .unwrap();
    assert_eq!(
        receipt["external_message_id"],
        "withheld:owner-private:out-2"
    );
    assert!(rig.mail.sent().is_empty());
    assert_eq!(rig.events("owner_private_reply_withheld").len(), 2);
    rig.sense.stop();
}

#[test]
fn a_notice_about_an_unproven_address_does_not_offer_to_let_it_in() {
    let rig = Rig::start(config(None));
    let env = envelope(None, None, None, "Hello");
    let notice = rig.receive(mail("u1", "bo@example.org (unverified)", env));
    let text = notice["content_blocks"][0]["text"].as_str().unwrap();
    assert!(text.contains("nothing proves"), "{text}");
    assert!(!text.contains("mail_sender"), "{text}");
    rig.sense.stop();
}

#[test]
fn waiting_mail_starts_a_turn_once_its_sender_is_let_in_and_not_after_they_are_turned_away() {
    let rig = Rig::start(config(None));
    let from_new = |id: &str| {
        let env = envelope(Some(&format!("<{id}@example.org>")), None, None, "Hello");
        mail(id, "new@example.org", env)
    };
    let notice = rig.receive(from_new("n1"));
    assert_eq!(notice["conversation_id"], OWNER_PRIVATE_SCREENER);
    // Still waiting: the next reads say nothing more about it.
    assert_eq!(rig.sense.poll_now().unwrap(), 0);

    let args = |action: &str, reason: &str| json!({"sender": "new@example.org", "action": action, "reason": reason});
    let mail_decides = ActionName::MailDecideSender;
    let done = rig.act("a1", mail_decides, args("allow", "Ari asked"));
    assert_eq!(done.status, ActionStatus::Ok);
    assert_eq!(done.result.unwrap(), brought(true, 1, false));
    let turn = rig.inbound();
    assert_eq!(turn["conversation_id"], "new@example.org");
    assert_eq!(turn["thread_id"], "<n1@example.org>");
    assert_eq!(turn["transport_meta"]["admitted"], true);
    assert_eq!(rig.sense.poll_now().unwrap(), 0);

    // Turned away, their next mail starts nothing; let in again, it does, oldest first.
    let away = rig.act("a2", mail_decides, args("discard", "Ari asked"));
    assert_eq!(away.result.unwrap(), json!({"changed": true}));
    let mut newest = from_new("n3");
    newest.received_at_ms += 1;
    rig.mail.deliver(newest);
    rig.mail.deliver(from_new("n2"));
    assert_eq!(rig.sense.poll_now().unwrap(), 0);
    let back = rig.act("a3", mail_decides, args("allow", "Ari asked"));
    assert_eq!(back.result.unwrap(), brought(true, 2, false));
    assert_eq!(rig.sense.poll_now().unwrap(), 0);
    assert_eq!(rig.inbound()["thread_id"], "<n2@example.org>");
    assert_eq!(rig.inbound()["thread_id"], "<n3@example.org>");

    // What went wrong comes back in words, for a refusal and for an action mail doesn't have.
    let refused = rig.act("a4", mail_decides, args("allow", "no idea"));
    assert_eq!(refused.error.unwrap().message, "the mail service said no");
    let unread = rig.act("a5", mail_decides, json!({"sender": "new@example.org"}));
    assert!(unread.error.unwrap().message.contains("missing field"));
    let wrong = rig.act("a6", ActionName::PersonLocate, json!({}));
    assert_eq!(wrong.error.unwrap().code, code::UNSUPPORTED);
    rig.sense.stop();
}

/// Delivers `count` made-up messages from `sender`, the first `age` minutes old and each next one
/// a minute newer.
fn write(rig: &Rig, sender: &str, count: u64, age: u64) {
    for n in 0..count {
        let id = format!("{sender}-{age}-{n}");
        let mut item = mail(&id, sender, envelope(None, None, None, "Hello"));
        item.received_at_ms += (1_000 - age + n) * 60_000;
        rig.mail.deliver(item);
    }
}

fn brought(changed: bool, started: u64, more: bool) -> Value {
    json!({"changed": changed, "started": started, "could_not_start": 0, "more": more})
}

fn let_in(rig: &Rig, id: &str) -> ActionResult {
    let args = json!({"sender": "bo@example.org", "action": "allow", "reason": "Ari asked"});
    rig.act(id, ActionName::MailDecideSender, args)
}

#[test]
fn mail_older_than_the_newest_25_starts_a_turn_when_its_sender_is_let_in() {
    let rig = Rig::start(config(None));
    write(&rig, "bo@example.org", 1, 900);
    write(&rig, "cy@example.org", 25, 500);
    assert_eq!(rig.sense.poll_now().unwrap(), 25);

    let done = let_in(&rig, "a1").result.unwrap();
    assert_eq!(done, brought(true, 1, false));
    let turns = rig.turns.lock().unwrap().split_off(0);
    let theirs: Vec<_> = (turns.iter())
        .filter(|t| t["conversation_id"] == "bo@example.org")
        .collect();
    assert_eq!(theirs.len(), 1);
    assert_eq!(
        theirs[0]["transport_meta"]["message_id"],
        "bo@example.org-900-0"
    );

    // Again, and again once the sense has forgotten: nothing starts twice.
    let nothing = brought(false, 0, false);
    assert_eq!(let_in(&rig, "a2").result.unwrap(), nothing);
    assert!(rig.turns.lock().unwrap().is_empty());
    let rig = rig.restart();
    assert_eq!(let_in(&rig, "a3").result.unwrap(), nothing);
    rig.sense.stop();
}

#[test]
fn a_long_backlog_comes_25_at_a_time_and_says_what_could_not_start() {
    let rig = Rig::start(config(None));
    write(&rig, "bo@example.org", 28, 900);
    let mut forged = mail(
        "forged",
        "bo@example.org",
        envelope(None, None, None, "Hello"),
    );
    forged.authentication.as_mut().unwrap().dmarc = MailAuthenticationState::Fail;
    rig.mail.deliver(forged);
    let mut done = brought(true, 25, true);
    done["could_not_start"] = json!(1);
    assert_eq!(let_in(&rig, "a1").result.unwrap(), done);
    assert_eq!(let_in(&rig, "a2").result.unwrap(), brought(false, 3, false));
    rig.sense.stop();
}

#[test]
fn a_decision_that_waited_too_long_is_not_saved() {
    let rig = Rig::start(config(None));
    let request = ActionRequest {
        meta: rig.host.meta(),
        request_id: "late".into(),
        action: ActionName::MailDecideSender,
        args: json!({"sender": "bo@example.org", "action": "allow", "reason": "Ari asked"}),
        deadline: now_ms() + 10_000,
    };
    let error = rig.send(&request).error.unwrap();
    assert!(error.message.contains("nothing was decided"), "{error:?}");
    assert_eq!(
        rig.mail.policies.lock().unwrap()[0].matcher.value,
        "friend@example.com"
    );
    rig.sense.stop();
}

#[test]
fn a_sender_let_in_while_the_mail_service_fails_gets_the_rest_on_a_repeat() {
    let rig = Rig::start(config(None));
    write(&rig, "bo@example.org", 5, 900);
    *rig.mail.parts_left.lock().unwrap() = 1;
    let error = let_in(&rig, "a1").error.unwrap();
    assert_eq!(error.code, code::RETRYABLE);
    for says in ["let in", "2 of their", "the mail service is away", "Repeat"] {
        assert!(error.message.contains(says), "{error:?}");
    }
    *rig.mail.parts_left.lock().unwrap() = usize::MAX;
    let done = let_in(&rig, "a2").result.unwrap();
    assert_eq!(done, brought(false, 3, false));
    rig.sense.stop();
}

#[test]
fn a_reply_into_a_conversation_that_is_not_an_address_is_refused() {
    let rig = Rig::start(config(None));
    let err = rig.reply(1, "not an address", None).unwrap_err();
    assert_eq!(err.code, code::TERMINAL);
    assert!(err.message.contains("not an email address"), "{err:?}");
    assert!(rig.mail.sent().is_empty());
    rig.sense.stop();
}

#[test]
fn a_forgotten_thread_still_threads_by_its_root_and_says_so() {
    let rig = Rig::start(config(None));
    rig.reply(1, "friend@example.com", Some("<root@example.com>"))
        .unwrap();
    rig.reply(2, "friend@example.com", Some("hey:42")).unwrap();
    let sent = rig.mail.sent();
    assert_eq!(sent[0].subject, "Re: your message");
    assert_eq!(sent[0].in_reply_to.as_deref(), Some("<root@example.com>"));
    assert_eq!(sent[0].references, strings(&["<root@example.com>"]));
    assert_eq!(sent[1].subject, "Re: your message");
    assert_eq!(sent[1].in_reply_to, None);
    assert!(sent[1].references.is_empty());
    let missing = rig.events("reply_context_missing");
    assert_eq!(missing.len(), 2);
    assert_eq!(missing[0].level, Level::Warn);
    rig.sense.stop();
}

#[test]
fn reply_threads_survive_a_restart_and_a_broken_file_fails_fast() {
    let dir = tempfile::tempdir().unwrap();
    let file = threads_file_in(dir.path());

    let first = Rig::start(config(Some(file.clone())));
    assert_eq!(first.events("threads_loaded")[0].attrs["count"], 0);
    first.receive(mail(
        "ws-1",
        "friend@example.com",
        envelope(Some("<m1@example.com>"), None, None, "Dinner Friday"),
    ));
    first.sense.stop();
    let saved: Vec<ReplyContext> =
        serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
    assert_eq!(saved.len(), 1);
    assert_eq!(saved[0].subject, "Dinner Friday");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&file).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    let second = Rig::start(config(Some(file.clone())));
    assert_eq!(second.events("threads_loaded")[0].attrs["count"], 1);
    second
        .reply(1, "friend@example.com", Some("<m1@example.com>"))
        .unwrap();
    let sent = second.mail.sent();
    assert_eq!(sent[0].subject, "Re: Dinner Friday");
    assert_eq!(sent[0].in_reply_to.as_deref(), Some("<m1@example.com>"));
    second.sense.stop();

    std::fs::write(&file, "{not json").unwrap();
    let (_host, connector) = MockHost::new("tok-mail", Limits::default(), true);
    let broken = MailSense::start(
        config(Some(file)),
        "tok-mail",
        Arc::new(connector),
        Arc::new(FakeMail::default()),
        Arc::new(MemorySink::default()),
    );
    match broken {
        Err(MailConfigError::Invalid(detail)) => {
            assert!(detail.contains("move it aside"), "{detail}")
        }
        Err(other) => panic!("expected an invalid threads file, got {other:?}"),
        Ok(_) => panic!("a broken threads file must not start the sense"),
    }
}

#[test]
fn startup_says_when_threads_are_not_kept_and_outbound_is_not_gated() {
    let mut cfg = config(None);
    cfg.autonomy_policy = None;
    let rig = Rig::start(cfg);
    assert_eq!(rig.events("threads_not_persisted")[0].level, Level::Warn);
    let gate = rig.events("autonomy_gate_off");
    assert_eq!(gate[0].level, Level::Warn);
    assert!(
        gate[0].attrs["detail"]
            .as_str()
            .unwrap()
            .contains("--autonomy-policy-file")
    );
    rig.sense.stop();

    let gated = Rig::start(config(None));
    assert!(gated.events("autonomy_gate_off").is_empty());
    gated.sense.stop();
}

#[test]
fn the_threads_file_lives_under_the_state_dir_or_the_bundle_layout() {
    let state = Path::new("/bundles/a.ouro/state");
    let want = state.join("senses").join("mail").join("threads.json");
    assert_eq!(
        resolve_threads_file(Some(state), None, None),
        Some(want.clone())
    );
    let token = state.join("sense-tokens").join("mail.token");
    assert_eq!(
        resolve_threads_file(None, Some(&token), None),
        Some(want.clone())
    );
    let socket = state.join("sense.sock");
    assert_eq!(resolve_threads_file(None, None, Some(&socket)), Some(want));
    let elsewhere = Path::new("/tmp/mail.token");
    assert_eq!(
        resolve_threads_file(None, Some(elsewhere), Some(Path::new("/tmp/s.sock"))),
        None
    );
    let explicit = Path::new("/elsewhere");
    assert_eq!(
        resolve_threads_file(Some(explicit), Some(&token), None),
        Some(threads_file_in(explicit))
    );
}

#[test]
fn threading_headers_follow_rfc_5322_and_refuse_header_injection() {
    assert_eq!(message_id("<a@b>").as_deref(), Some("<a@b>"));
    assert_eq!(message_id(" a@b ").as_deref(), Some("<a@b>"));
    assert_eq!(message_id("hey:42"), None);
    assert_eq!(message_id("<@b>"), None);
    assert_eq!(message_id(""), None);
    assert_eq!(message_id("<a@b>\r\nBcc: evil@example.com"), None);
    assert_eq!(
        message_ids("<a@b><c@d>  <e@f> junk"),
        strings(&["<a@b>", "<c@d>", "<e@f>"])
    );

    assert_eq!(reply_subject("Dinner"), "Re: Dinner");
    assert_eq!(reply_subject("RE: Dinner"), "RE: Dinner");
    assert_eq!(reply_subject("re:Dinner"), "re:Dinner");
    assert_eq!(
        reply_subject("Hi\r\nBcc: evil@example.com"),
        "Re: Hi Bcc: evil@example.com"
    );
    assert_eq!(reply_subject("  "), "Re: (no subject)");

    // The thread is named by its References root, else what it answers, else itself.
    let full = envelope(Some("<c@x>"), Some("<b@x>"), Some("<a@x> <b@x>"), "s");
    assert_eq!(thread_root(&full, "fallback"), "<a@x>");
    let answer = envelope(Some("<c@x>"), Some("<b@x>"), None, "s");
    assert_eq!(thread_root(&answer, "fallback"), "<b@x>");
    let fresh = envelope(Some("<c@x>"), None, None, "s");
    assert_eq!(thread_root(&fresh, "fallback"), "<c@x>");
    let bare = envelope(Some("hey:42"), None, None, "s");
    assert_eq!(thread_root(&bare, "hey:42"), "hey:42");

    // With no References, the reply refers to what the parent answered, then the parent.
    let book = ThreadBook::in_memory();
    book.remember(ReplyContext::from_envelope("f@x.io", "<b@x>", &answer, 1))
        .unwrap();
    let headers = book.reply_headers("f@x.io", Some("<b@x>"));
    assert_eq!(headers.references, strings(&["<b@x>", "<c@x>"]));
    assert_eq!(headers.in_reply_to.as_deref(), Some("<c@x>"));

    // A long chain keeps its root and the newest ids, ending with the parent.
    let chain: Vec<String> = (0..30).map(|i| format!("<r{i}@x>")).collect();
    let long = envelope(Some("<last@x>"), None, Some(&chain.join(" ")), "s");
    book.remember(ReplyContext::from_envelope("f@x.io", "<r0@x>", &long, 1))
        .unwrap();
    let headers = book.reply_headers("f@x.io", Some("<r0@x>"));
    assert_eq!(headers.references.len(), MAX_REFERENCES);
    assert_eq!(headers.references[0], "<r0@x>");
    assert_eq!(headers.references[MAX_REFERENCES - 2], "<r29@x>");
    assert_eq!(headers.references[MAX_REFERENCES - 1], "<last@x>");
}

#[test]
fn older_mail_never_replaces_the_newest_and_the_book_is_bounded() {
    let book = ThreadBook::in_memory();
    let newer = envelope(Some("<n@x>"), None, None, "Newer");
    let older = envelope(Some("<o@x>"), None, None, "Older");
    book.remember(ReplyContext::from_envelope("f@x.io", "t", &newer, 200))
        .unwrap();
    book.remember(ReplyContext::from_envelope("f@x.io", "t", &older, 100))
        .unwrap();
    assert_eq!(book.reply_headers("f@x.io", Some("t")).subject, "Re: Newer");

    for i in 0..MAX_THREADS {
        let e = envelope(Some(&format!("<{i}@x>")), None, None, "s");
        book.remember(ReplyContext::from_envelope(
            "f@x.io",
            &format!("t{i}"),
            &e,
            300,
        ))
        .unwrap();
    }
    assert_eq!(book.len(), MAX_THREADS);
    assert!(!book.reply_headers("f@x.io", Some("t")).thread_known);
    assert!(book.reply_headers("f@x.io", Some("t0")).thread_known);
}
