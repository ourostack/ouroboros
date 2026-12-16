//! Scenario 10: A person is never left in silence behind a long tool call.
//!
//! A real `Host` runs a turn whose tool call blocks for minutes of manual-clock time (2 to 10,
//! seeded). Seeded faults: the presence model is unreachable (fallback line), and a follow-up
//! arrives mid-tool. Proves through the real pipeline and journals:
//! - Nothing is sent inside the window; one reply goes out as soon as the window is over.
//! - Minutes more of the same tool call add nothing; a follow-up during it is answered at once
//!   without cancelling the tool.
//! - The model's reply is used when it answers, the fallback line when it can't.
//! - After the turn's answer, nothing more is ever sent: every send has its own key and the
//!   final answer is the last one.

use crate::prng::SimRng;
use crate::scenarios::{
    SignalRecorder, WAIT_TIMEOUT, check, connect_sense, fail_err, friend, inbound,
};
use crate::{Scenario, ScenarioReport, SimFailure};
use ouro_arc::ArcStore;
use ouro_core::exec::{CancelToken, Clock, ManualClock, Trust};
use ouro_core::telemetry::{TelemetryEvent, TelemetrySink};
use ouro_sense_host::config::{HostConfig, SenseBinding, TransportBinding};
use ouro_sense_host::friends::StaticFriends;
use ouro_sense_host::host::{Host, HostParts};
use ouro_sense_host::media::MediaPolicy;
use ouro_sense_host::presence::PresenceBrief;
use ouro_sense_host::runner::{ApprovalDecision, TurnReply, TurnRequest, TurnRunner};
use ouro_sense_sdk::Capabilities;
use std::collections::HashSet;
use std::sync::{Arc, Condvar, Mutex, PoisonError};

const SCENARIO: Scenario = Scenario::PresenceDuringLongTool;
const MODEL_REPLY: &str = "Heard you. I'm still checking the other Mac and will report back.";
const FINAL: &str = "All three Macs are healthy.";

/// The tool call blocks until the scenario opens the latch.
#[derive(Default)]
struct Latch {
    state: Mutex<(bool, bool)>,
    cv: Condvar,
}

impl Latch {
    fn lock(&self) -> std::sync::MutexGuard<'_, (bool, bool)> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Says the tool started, then waits to be let go.
    fn block(&self) {
        let mut state = self.lock();
        state.0 = true;
        self.cv.notify_all();
        let _ = self
            .cv
            .wait_timeout_while(state, WAIT_TIMEOUT, |s| !s.1)
            .unwrap_or_else(PoisonError::into_inner);
    }

    fn wait_started(&self) -> bool {
        let state = self.lock();
        let (state, _) = self
            .cv
            .wait_timeout_while(state, WAIT_TIMEOUT, |s| !s.0)
            .unwrap_or_else(PoisonError::into_inner);
        state.0
    }

    fn open(&self) {
        self.lock().1 = true;
        self.cv.notify_all();
    }
}

/// Counts `presence_reply_sent` events, which the host emits once the reply is out and the
/// turn has its note, so the scenario can wait for both without sleeping.
#[derive(Default)]
struct SentReplies {
    count: Mutex<usize>,
    cv: Condvar,
}

impl SentReplies {
    fn wait(&self, n: usize) -> bool {
        let count = self.count.lock().unwrap_or_else(PoisonError::into_inner);
        let (count, _) = self
            .cv
            .wait_timeout_while(count, WAIT_TIMEOUT, |c| *c < n)
            .unwrap_or_else(PoisonError::into_inner);
        *count >= n
    }
}

impl TelemetrySink for SentReplies {
    fn emit(&self, event: TelemetryEvent) {
        if event.name == "presence_reply_sent" {
            *self.count.lock().unwrap_or_else(PoisonError::into_inner) += 1;
            self.cv.notify_all();
        }
    }
}

/// One `shell` step on the turn's step log that blocks at the latch, then the answer.
struct LongToolRunner {
    clock: Arc<ManualClock>,
    latch: Arc<Latch>,
    model_up: bool,
    tool_ran: Mutex<u32>,
    /// What the turn heard before its next model step: (host notes, the person's guidance).
    heard: Mutex<(Vec<String>, Vec<String>)>,
}

impl TurnRunner for LongToolRunner {
    fn run(&self, req: &TurnRequest, _on_delta: &mut dyn FnMut(&str)) -> TurnReply {
        let step = req
            .cancel
            .step_started("shell", "ssh mini uptime", self.clock.now_ms());
        self.latch.block();
        req.cancel.step_finished(step, self.clock.now_ms());
        *self.tool_ran.lock().unwrap_or_else(PoisonError::into_inner) += 1;
        // As the turn loop does before its next model step.
        let mut heard = self.heard.lock().unwrap_or_else(PoisonError::into_inner);
        heard.0.extend(req.cancel.take_notes());
        heard.1.extend(req.cancel.take_steering());
        drop(heard);
        if req.cancel.is_cancelled() {
            return TurnReply::Silent;
        }
        TurnReply::Text(FINAL.into())
    }

    fn resume(&self, _s: &str, _d: &ApprovalDecision, _c: &CancelToken) -> TurnReply {
        TurnReply::Silent
    }

    fn presence_reply(&self, _brief: &PresenceBrief, _cancel: &CancelToken) -> Option<String> {
        self.model_up.then(|| MODEL_REPLY.to_string())
    }
}

pub fn run(seed: u64) -> Result<ScenarioReport, SimFailure> {
    let mut rng = SimRng::from_seed(SimRng::derive_seed(seed, SCENARIO.as_str()));
    let mut checks = 0u64;
    let mut faults = 0u64;

    let window_ms = rng.gen_range_u64(5_000, 30_001);
    let long_tool_ms = rng.gen_range_u64(5_000, 15_001);
    let tool_ms = rng.gen_range_u64(2 * 60_000, 10 * 60_000 + 1);
    let model_up = rng.gen_bool(1, 2);
    let follow_up = rng.gen_bool(1, 2);
    faults += 1; // the tool call that blocks for minutes
    if !model_up {
        faults += 1;
    }

    let dir = tempfile::tempdir().map_err(|e| fail_err(seed, SCENARIO, "tempdir", e))?;
    std::fs::create_dir_all(dir.path().join("staging"))
        .map_err(|e| fail_err(seed, SCENARIO, "staging dir", e))?;
    let store =
        ArcStore::open_bundle(dir.path()).map_err(|e| fail_err(seed, SCENARIO, "open store", e))?;
    let mut cfg = HostConfig::new("sim-agent", MediaPolicy::new(&dir.path().join("staging")));
    cfg.senses = vec![SenseBinding::new(
        "chat",
        "tok-chat",
        vec![TransportBinding {
            transport: "chat-dm".into(),
            trust_ceiling: Trust::Family,
        }],
        true,
    )];
    cfg.presence.window_ms = window_ms;
    cfg.presence.long_tool_ms = long_tool_ms;
    cfg.presence.tick = None;
    let clock = Arc::new(ManualClock::new(
        1_700_300_000_000 + rng.gen_range_u64(0, 60_000),
    ));
    let latch = Arc::new(Latch::default());
    let runner = Arc::new(LongToolRunner {
        clock: Arc::clone(&clock),
        latch: Arc::clone(&latch),
        model_up,
        tool_ran: Mutex::new(0),
        heard: Mutex::default(),
    });
    let sent_replies = Arc::new(SentReplies::default());
    let host = Host::new(HostParts {
        config: cfg,
        store,
        friends: Arc::new(StaticFriends(vec![friend(
            "ari",
            Trust::Family,
            "chat-dm",
            "ari-ext",
        )])),
        runner: runner.clone(),
        clock: clock.clone(),
        telemetry: sent_replies.clone(),
    });
    let rec = Arc::new(SignalRecorder::default());
    let client = connect_sense(
        &host,
        "chat",
        "tok-chat",
        Capabilities::default(),
        Arc::clone(&rec),
    );
    check(
        seed,
        SCENARIO,
        client.wait_connected(WAIT_TIMEOUT),
        "the sense connects",
        || "never connected".into(),
        &mut checks,
    )?;

    client
        .send_inbound(&inbound(
            "chat-dm",
            "c1",
            "ari-ext",
            "k1",
            "how are the macs?",
        ))
        .map_err(|e| fail_err(seed, SCENARIO, "send inbound", e))?;
    check(
        seed,
        SCENARIO,
        latch.wait_started(),
        "the turn's tool call is running",
        || "the tool never started".into(),
        &mut checks,
    )?;

    // Inside the window: silence is still fine.
    clock.advance(window_ms - 1);
    let early = host.poll_presence();
    check(
        seed,
        SCENARIO,
        early == 0 && rec.outbound_count() == 0,
        "nothing is sent inside the window",
        || format!("sent={early}, outbound={}", rec.outbound_count()),
        &mut checks,
    )?;

    // The window is over: one reply, at once.
    clock.advance(1);
    let sent = host.poll_presence();
    let expected = if model_up {
        MODEL_REPLY.to_string()
    } else {
        format!(
            "Got your message. I'm still working on it (shell has been running for {}), and \
             I'll reply properly as soon as it's done.",
            ouro_sense_host::presence::duration(window_ms)
        )
    };
    check(
        seed,
        SCENARIO,
        sent == 1 && rec.texts() == vec![expected.clone()],
        "one presence reply goes out the moment the window is over (model or fallback)",
        || format!("sent={sent}, texts={:?}", rec.texts()),
        &mut checks,
    )?;

    // Minutes more of the same tool call: nothing new to answer.
    clock.advance(tool_ms / 2);
    let quiet = host.poll_presence();
    check(
        seed,
        SCENARIO,
        quiet == 0 && rec.outbound_count() == 1,
        "minutes of the same tool call add nothing",
        || format!("sent={quiet}, outbound={}", rec.outbound_count()),
        &mut checks,
    )?;

    let mut replies = 1;
    if follow_up {
        faults += 1;
        let mut p = inbound("chat-dm", "c1", "ari-ext", "k2", "also check disk space");
        p.transport_meta = serde_json::json!({"mode": "steer"});
        client
            .send_inbound(&p)
            .map_err(|e| fail_err(seed, SCENARIO, "send follow-up", e))?;
        // The tool has run far past the long-tool threshold: the follow-up is answered at
        // once, without anyone polling.
        check(
            seed,
            SCENARIO,
            rec.wait_outbound(2, WAIT_TIMEOUT) && sent_replies.wait(2),
            "a follow-up during a long tool call is answered at once",
            || format!("texts={:?}", rec.texts()),
            &mut checks,
        )?;
        replies += 1;
    }

    clock.advance(tool_ms - tool_ms / 2);
    latch.open();
    check(
        seed,
        SCENARIO,
        host.wait_idle(WAIT_TIMEOUT),
        "the turn finishes",
        || "the turn never finished".into(),
        &mut checks,
    )?;
    let ran = *runner
        .tool_ran
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let texts = rec.texts();
    check(
        seed,
        SCENARIO,
        ran == 1 && texts.len() == replies + 1 && texts.last().map(String::as_str) == Some(FINAL),
        "the tool is never cancelled and the answer comes once, last",
        || format!("ran={ran}, texts={texts:?}"),
        &mut checks,
    )?;

    let (notes, guidance) = runner
        .heard
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    let told_the_turn = texts[..replies]
        .iter()
        .all(|sent| notes.contains(&ouro_sense_host::presence::note_for_turn(sent)));
    check(
        seed,
        SCENARIO,
        told_the_turn && notes.len() == replies && guidance.len() == usize::from(follow_up),
        "the turn hears what the host said for it, and the follow-up as guidance",
        || format!("notes={notes:?}, guidance={guidance:?}"),
        &mut checks,
    )?;

    clock.advance(10 * window_ms);
    let after = host.poll_presence();
    let keys: HashSet<String> = rec.keys().into_iter().collect();
    check(
        seed,
        SCENARIO,
        after == 0 && rec.outbound_count() == replies + 1 && keys.len() == replies + 1,
        "nothing is sent after the turn finished, and no send repeats a key",
        || format!("after={after}, keys={keys:?}"),
        &mut checks,
    )?;

    client.shutdown();
    host.shutdown();
    Ok(ScenarioReport {
        seed,
        scenario: SCENARIO.as_str().into(),
        checks_passed: checks,
        faults_injected: faults,
    })
}
