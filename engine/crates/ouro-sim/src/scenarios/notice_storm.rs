//! Scenario 4: Notice storm & persistent dedup/backoff.
//!
//! Injects 1,000 rapid error notices and 50 identical alerts through real `NoticeRouter` +
//! `ArcStore` SQLite persistence — proving:
//! - Persistent exponential backoff suppresses floods cleanly across bursts and restarts.
//! - Per-channel rate limits cap multi-key error storms.
//! - Advancing the deterministic clock past the backoff window emits a single cleared
//!   summary count (`49` held-back identical alerts) and resets the counter.
//! - Resolving the condition resets the ladder back to step 0.

use crate::prng::SimRng;
use crate::scenarios::{check, fail_err};
use crate::{Scenario, ScenarioReport, SimFailure};
use ouro_arc::{ArcStore, BackoffPolicy};
use ouro_core::exec::{Clock, ManualClock};
use ouro_sense_host::config::HostConfig;
use ouro_sense_host::media::MediaPolicy;
use ouro_sense_host::notice::{Notice, NoticeOutcome, NoticeRouter};

const SCENARIO: Scenario = Scenario::NoticeStormDedupBackoff;

pub fn run(seed: u64) -> Result<ScenarioReport, SimFailure> {
    let mut rng = SimRng::from_seed(SimRng::derive_seed(seed, SCENARIO.as_str()));
    let mut checks = 0u64;
    let mut faults = 0u64;

    let dir = tempfile::tempdir().map_err(|e| fail_err(seed, SCENARIO, "tempdir", e))?;
    let store =
        ArcStore::open_bundle(dir.path()).map_err(|e| fail_err(seed, SCENARIO, "open store", e))?;
    let mut cfg = HostConfig::new("sim-agent", MediaPolicy::new(&dir.path().join("staging")));
    cfg.notice_backoff = BackoffPolicy {
        ladder_ms: vec![300_000, 900_000, 3_600_000, 21_600_000],
    };

    let clock = ManualClock::new(1_700_200_000_000 + rng.gen_range_u64(0, 60_000));
    let router = NoticeRouter::new(store.clone(), &cfg);

    // ---- Part A: 50 identical alerts in rapid succession ----
    let alert_channel = format!("chat:alert-{seed}");
    let alert_key = "provider-429-outage";
    let mut identical_sent = 0u64;
    let mut identical_suppressed = 0u64;
    for _ in 0..50 {
        clock.advance(rng.gen_range_u64(10, 500));
        let out = router
            .admit(
                &Notice {
                    channel: alert_channel.clone(),
                    dedupe_key: alert_key.into(),
                    text: "Provider rate limited".into(),
                },
                clock.now_ms(),
            )
            .map_err(|e| fail_err(seed, SCENARIO, "admit identical alert", e))?;
        match out {
            NoticeOutcome::Sent { .. } => identical_sent += 1,
            NoticeOutcome::Suppressed { .. } => identical_suppressed += 1,
            other => {
                return Err(SimFailure::new(
                    seed,
                    SCENARIO,
                    "identical alert unexpected outcome",
                    format!("got {other:?}"),
                ));
            }
        }
    }
    faults += 50;
    check(
        seed,
        SCENARIO,
        identical_sent == 1 && identical_suppressed == 49,
        "50 identical rapid alerts emit strictly 1 notice and suppress 49",
        || format!("sent={identical_sent}, suppressed={identical_suppressed}"),
        &mut checks,
    )?;

    // Restart NoticeRouter on the same SQLite ArcStore: backoff state must survive restart!
    drop(router);
    let restarted = NoticeRouter::new(store.clone(), &cfg);
    let post_restart = restarted
        .admit(
            &Notice {
                channel: alert_channel.clone(),
                dedupe_key: alert_key.into(),
                text: "Provider rate limited".into(),
            },
            clock.now_ms(),
        )
        .map_err(|e| fail_err(seed, SCENARIO, "admit after restart", e))?;
    check(
        seed,
        SCENARIO,
        matches!(post_restart, NoticeOutcome::Suppressed { .. }),
        "backoff state persists across restart without replaying notice",
        || format!("got {post_restart:?}"),
        &mut checks,
    )?;

    // Advance past the 5-minute step: next notice emits a SINGLE summary count (50 held back: 49 + 1 post-restart).
    clock.advance(301_000);
    let summary_notice = restarted
        .admit(
            &Notice {
                channel: alert_channel.clone(),
                dedupe_key: alert_key.into(),
                text: "Provider rate limited".into(),
            },
            clock.now_ms(),
        )
        .map_err(|e| fail_err(seed, SCENARIO, "admit summary notice", e))?;
    check(
        seed,
        SCENARIO,
        matches!(
            &summary_notice,
            NoticeOutcome::Sent {
                summarized: 50,
                text
            } if text.contains("(50 similar notices held back)")
        ),
        "cleared backoff step emits exact single summary count of suppressed notices",
        || format!("got {summary_notice:?}"),
        &mut checks,
    )?;

    // Next step must now require the widened 15-minute backoff (900_000 ms).
    clock.advance(301_000);
    let widened = restarted
        .admit(
            &Notice {
                channel: alert_channel.clone(),
                dedupe_key: alert_key.into(),
                text: "Provider rate limited".into(),
            },
            clock.now_ms(),
        )
        .map_err(|e| fail_err(seed, SCENARIO, "check widened backoff step", e))?;
    check(
        seed,
        SCENARIO,
        matches!(widened, NoticeOutcome::Suppressed { .. }),
        "exponential backoff widens to 15-minute window on level 1",
        || format!("got {widened:?}"),
        &mut checks,
    )?;

    // Resolving the condition resets the ladder back to step 0 with 0 summarized count.
    let cleared = restarted
        .resolve(&alert_channel, alert_key)
        .map_err(|e| fail_err(seed, SCENARIO, "resolve backoff", e))?;
    let after_resolve = restarted
        .admit(
            &Notice {
                channel: alert_channel.clone(),
                dedupe_key: alert_key.into(),
                text: "Provider rate limited".into(),
            },
            clock.now_ms(),
        )
        .map_err(|e| fail_err(seed, SCENARIO, "admit after resolve", e))?;
    check(
        seed,
        SCENARIO,
        cleared && matches!(after_resolve, NoticeOutcome::Sent { summarized: 0, .. }),
        "resolve clears backoff ladder cleanly",
        || format!("cleared={cleared}, after_resolve={after_resolve:?}"),
        &mut checks,
    )?;

    // ---- Part B: 1,000 rapid error notices storm across mixed keys on one channel ----
    let storm_channel = format!("chat:storm-{seed}");
    let distinct_keys = rng.gen_range(8, 25);
    let storm_start = clock.now_ms();
    let mut storm_sent = 0u64;
    let mut storm_suppressed = 0u64;
    let mut storm_rate_limited = 0u64;

    for _ in 0..1_000 {
        let key_idx = rng.gen_range(0, distinct_keys);
        let key = format!("err-class-{key_idx}");
        // Keep the 1,000 rapid notices within one 30-second burst window.
        let ts = storm_start + rng.gen_range_u64(0, 30_000);
        let out = restarted
            .admit(
                &Notice {
                    channel: storm_channel.clone(),
                    dedupe_key: key,
                    text: format!("Transient error class {key_idx}"),
                },
                ts,
            )
            .map_err(|e| fail_err(seed, SCENARIO, "admit storm notice", e))?;
        match out {
            NoticeOutcome::Sent { .. } => storm_sent += 1,
            NoticeOutcome::Suppressed { .. } => storm_suppressed += 1,
            NoticeOutcome::RateLimited => storm_rate_limited += 1,
            NoticeOutcome::Paused => {
                return Err(SimFailure::new(
                    seed,
                    SCENARIO,
                    "unexpected pause during unpaused storm",
                    "router reported Paused",
                ));
            }
        }
    }
    faults += 1_000;

    // Rate limit is 5 notices per 60s window per channel; 1,000 notices in 30s must emit <= 5!
    check(
        seed,
        SCENARIO,
        storm_sent <= 5
            && storm_sent + storm_suppressed + storm_rate_limited == 1_000
            && (storm_suppressed + storm_rate_limited) >= 995,
        "1,000 rapid error notices capped to <= 5 outbound messages by dedup + rate limit",
        || {
            format!(
                "sent={storm_sent}, suppressed={storm_suppressed}, rate_limited={storm_rate_limited}"
            )
        },
        &mut checks,
    )?;

    Ok(ScenarioReport {
        seed,
        scenario: SCENARIO.as_str().into(),
        checks_passed: checks,
        faults_injected: faults,
    })
}
