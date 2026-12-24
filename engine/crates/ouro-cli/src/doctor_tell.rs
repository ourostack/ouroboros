//! `ouro-v2 doctor --all --tell <agent>`: the fleet's doctor, run on a schedule, tells one agent
//! what turned red. Each red line is sent once, when it first turns red; when it is green again
//! the agent hears that it cleared. What was told lives in `~/.ouro-cli/doctor-told.json`, and a
//! line counts as told only once the message reached the agent, so a failed send tries again on
//! the next run. Each red line is read again just before it is sent.
//!
//! The first run after this Mac restarted finds services that haven't started yet. It names them
//! in one line, and the next run sends the ones still red. A restart is one since that file was
//! last written, which every run that told what it had does.

use crate::doctor_fleet::{INFRA, Member};
use crate::doctor_report::Line;
use ouro_daemon::senses::peers;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

/// Where what was told is kept: a line's key, and what it said when it was told.
pub(crate) fn told_path(home: &Path) -> PathBuf {
    home.join(".ouro-cli").join("doctor-told.json")
}

/// A red line's identity across runs: its agent and which [`peers::problem`] it is.
fn key(agent: &str, l: &Line) -> String {
    let problem = peers::problem(&l.area, l.problem.as_deref(), &l.says);
    format!("{agent} {problem}")
}

/// Whether this run could not read the line told as `key`: its agent's doctor gave no report, or
/// that area says part of it went unread.
fn unread(key: &str, results: &[(Member, Vec<Line>)]) -> bool {
    results.iter().any(|(m, lines)| {
        let Some(line) = key.strip_prefix(&format!("{} ", m.agent)) else {
            return false;
        };
        let reported = m.agent == INFRA || lines.iter().any(|l| l.area == "lanes");
        !reported
            || lines
                .iter()
                .any(|l| l.unread && line.starts_with(&format!("{}:", l.area)))
    })
}

/// What is new since `told`: each red line not yet told (with its key), and each told key whose
/// line is no longer red. A line that wasn't read this time has not cleared.
pub(crate) fn news<'a>(
    results: &'a [(Member, Vec<Line>)],
    told: &BTreeMap<String, String>,
) -> (Vec<(String, &'a Member, &'a Line)>, Vec<String>) {
    let red: Vec<(String, &Member, &Line)> = results
        .iter()
        .flat_map(|(m, lines)| {
            lines
                .iter()
                .filter(|l| {
                    !l.ok
                        && (m.ssh.is_none() || peers::concerns_a_peer(&l.area, l.actor.as_deref()))
                })
                .map(move |l| (key(&m.agent, l), m, l))
        })
        .collect();
    // One problem can have a line per lane; it is told once.
    let mut fresh: Vec<(String, &Member, &Line)> = Vec::new();
    for line in &red {
        if !told.contains_key(&line.0) && !fresh.iter().any(|(k, _, _)| *k == line.0) {
            fresh.push(line.clone());
        }
    }
    let cleared = told
        .keys()
        .filter(|k| !red.iter().any(|(r, _, _)| r == *k) && !unread(k, results))
        .cloned()
        .collect();
    (fresh, cleared)
}

/// Members with the lines read from each.
type Read = Vec<(Member, Vec<Line>)>;

/// The message the agent gets: each newly red line with its fix, then what cleared.
pub(crate) fn message(
    fresh: &[(String, &Member, &Line)],
    cleared: &[String],
    told: &BTreeMap<String, String>,
    restart: Option<(u64, Vec<String>)>,
) -> String {
    let mut out = Vec::new();
    if let Some((at_ms, starting)) = restart {
        out.push(format!(
            "Doctor: this Mac restarted at {}. Not working yet, and maybe still starting: {}. Nothing to do now: any still red on the next run is sent then, with its fix.",
            ouro_arc::format_iso8601_utc(at_ms),
            starting.join(", ")
        ));
    }
    if !fresh.is_empty() {
        out.push(format!(
            "Doctor: {} line(s) turned red. Each is sent once; you'll hear when it clears.",
            fresh.len()
        ));
        for (_, m, l) in fresh {
            let fix = match (&l.fix, &l.actor) {
                (Some(f), Some(a)) => format!(" Fix ({a}): {f}"),
                (Some(f), None) => format!(" Fix: {f}"),
                _ => String::new(),
            };
            out.push(format!("- {} {}: {}.{fix}", m.agent, l.area, l.says));
        }
    }
    if !cleared.is_empty() {
        out.push("Doctor: cleared, now green:".into());
        for k in cleared {
            let was = told.get(k).map_or(k.as_str(), String::as_str);
            out.push(format!("- {was}"));
        }
    }
    out.push("The whole picture: `ouro-v2 doctor --all`.".into());
    out.join("\n")
}

/// Tells `target` (an agent on this machine in the fleet) what is new, through its running
/// daemon, and records it. `again` reads members once more, and `booted_ms` is when this Mac
/// started; `send` is [`send`]. Answers what it did, for the outcome's `data.told`.
pub(crate) fn tell(
    target: &str,
    members: &[Member],
    results: &mut Read,
    home: &Path,
    booted_ms: Option<u64>,
    again: &dyn Fn(&[Member]) -> Read,
    send: &dyn Fn(&str) -> Result<(), String>,
) -> Value {
    let path = told_path(home);
    let told: BTreeMap<String, String> = std::fs::read_to_string(&path)
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_default();
    let was_red: Vec<(Member, String)> = news(results, &told)
        .0
        .into_iter()
        .map(|(_, m, l)| (m.clone(), l.area.clone()))
        .collect();
    let mut doubted: Vec<Member> = was_red.iter().map(|(m, _)| m.clone()).collect();
    doubted.dedup();
    if !doubted.is_empty() {
        // A second look that got no report says nothing about what the first one read.
        let reported = |(_, lines): &(Member, Vec<Line>)| !lines.iter().any(|l| l.area == "doctor");
        for (m, lines) in again(&doubted).into_iter().filter(reported) {
            if let Some(read) = results.iter_mut().find(|(r, _)| *r == m) {
                read.1 = lines;
            }
        }
    }
    let results = &*results;
    let (mut fresh, cleared) = news(results, &told);
    // Red both times, though a fault may word itself anew. A first look that got no report
    // (`doctor`) can't say which of these it would have seen.
    fresh.retain(|(_, m, l)| {
        let mut seen = was_red.iter().filter(|(was, _)| was == *m);
        seen.any(|(_, area)| *area == l.area || area == "doctor")
    });
    let last_run = std::fs::metadata(&path).and_then(|m| m.modified()).ok();
    let restarted = booted_ms.filter(|&at| last_run.is_some_and(|last| at > ms(last)));
    // One elsewhere that can't be reached may be waiting for this Mac's network.
    let (starting, fresh): (Vec<_>, Vec<_>) = fresh
        .into_iter()
        .partition(|(_, m, l)| restarted.is_some() && (m.ssh.is_none() || l.area == "doctor"));
    let starting: Vec<String> = starting
        .iter()
        .map(|(_, m, l)| format!("{} {}", m.agent, l.area))
        .collect();
    let record = |told: &BTreeMap<String, String>| {
        std::fs::create_dir_all(path.parent().unwrap_or(home))
            .and_then(|()| {
                std::fs::write(&path, serde_json::to_vec_pretty(told).unwrap_or_default())
            })
            .is_ok()
    };
    // Its own watch on these agents needn't read them again, once this run has told what it read.
    let heard = || {
        let read = results
            .iter()
            .filter(|(m, lines)| m.ssh.is_some() && lines.iter().any(|l| l.area == "lanes"));
        let read: Vec<&str> = read.map(|(m, _)| m.agent.as_str()).collect();
        if let Some(m) = members
            .iter()
            .find(|m| m.agent == target && m.ssh.is_none())
        {
            let _ = peers::told(&m.local_root(Some(home)), &read, now_ms());
        }
    };
    if fresh.is_empty() && cleared.is_empty() && starting.is_empty() {
        heard();
        let recorded = record(&told);
        return json!({"agent": target, "sent": false, "new_red": 0, "cleared": 0,
            "recorded": recorded});
    }
    let waiting = starting.len();
    let restart = restarted.filter(|_| waiting > 0).map(|at| (at, starting));
    let sent = send(&message(&fresh, &cleared, &told, restart));
    if let Err(error) = &sent {
        return json!({"agent": target, "sent": false, "error": error,
            "new_red": fresh.len(), "cleared": cleared.len(), "starting": waiting});
    }
    heard();
    let mut next = told;
    for k in &cleared {
        next.remove(k);
    }
    for (k, m, l) in &fresh {
        next.insert(k.clone(), format!("{} {}: {}", m.agent, l.area, l.says));
    }
    json!({"agent": target, "sent": true, "new_red": fresh.len(), "cleared": cleared.len(),
        "starting": waiting, "recorded": record(&next)})
}

pub(crate) fn ms(at: SystemTime) -> u64 {
    at.duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

fn now_ms() -> u64 {
    ms(SystemTime::now())
}

/// Posts `text` to `target`'s running daemon as a turn in its `mcp:local:doctor` conversation.
pub(crate) fn send(
    target: &str,
    members: &[Member],
    home: &Path,
    text: &str,
) -> Result<(), String> {
    let m = members
        .iter()
        .find(|m| m.agent == target && m.ssh.is_none() && !m.v1)
        .ok_or_else(|| format!("{target} isn't a v2 agent on this machine in the fleet"))?;
    let root = m.local_root(Some(home));
    let (_, client) =
        crate::live_client_for(&root).ok_or_else(|| format!("{target}'s daemon isn't running"))?;
    // The message would wait too, and each run would leave another. The next run after tells it.
    let waits = client.status()?["credential_waits"].take();
    if waits.as_array().is_some_and(|w| !w.is_empty()) {
        return Err(format!("{target} can't read its credential yet"));
    }
    let key = format!("doctor:{}", now_ms());
    client
        .post_message(
            "mcp:local:doctor",
            &json!({
                "message": text,
                "lane": "outward",
                "trust": "friend",
                "inbound_key": key,
                "transport": "mcp",
            }),
        )
        .map(drop)
        .or_else(|error| arrived(&root, &key).then_some(()).ok_or(error))
}

/// Whether the agent holds the message sent as `key` though no reply came back: a daemon that
/// stops while it answers runs the turn again when it starts.
fn arrived(root: &Path, key: &str) -> bool {
    let sql = format!(
        "SELECT 1 FROM turn_attempts WHERE inbound_key = '{key}' \
         AND status <> 'abandoned' AND last_error IS NULL"
    );
    ouro_arc::query_readonly_sql(&ouro_arc::bundle_db_path(root), &sql, Default::default())
        .is_ok_and(|found| !found.rows.is_empty())
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn member(agent: &str) -> Member {
        Member {
            agent: agent.into(),
            ssh: None,
            bundle: None,
            binary: None,
            v1: false,
        }
    }

    fn line(area: &str, ok: bool, says: &str) -> Line {
        Line {
            area: area.into(),
            ok,
            says: says.into(),
            fix: (!ok).then(|| "answer the person".into()),
            actor: (!ok).then(|| "agent-runnable".into()),
            ..Line::default()
        }
    }

    #[test]
    fn a_red_line_is_told_once_through_its_streak_and_its_clearing_is_told() {
        let run = |says: &str, red: bool| {
            vec![(
                member("slugger"),
                vec![
                    line("imessage", !red, says),
                    line("lanes", true, "all answered"),
                ],
            )]
        };
        let mut told = BTreeMap::new();

        let first = run("latest message 12 min ago, no reply", true);
        let (fresh, cleared) = news(&first, &told);
        assert_eq!(fresh.len(), 1);
        assert!(cleared.is_empty());
        assert_eq!(
            message(&fresh, &cleared, &told, None),
            "Doctor: 1 line(s) turned red. Each is sent once; you'll hear when it clears.\n\
             - slugger imessage: latest message 12 min ago, no reply. Fix (agent-runnable): answer the person\n\
             The whole picture: `ouro-v2 doctor --all`."
        );
        told.insert(
            fresh[0].0.clone(),
            "slugger imessage: latest message 12 min ago, no reply".into(),
        );

        // Fifteen minutes on, the same problem with a bigger number is not news.
        let later = run("latest message 27 min ago, no reply", true);
        let (fresh, cleared) = news(&later, &told);
        assert!(fresh.is_empty() && cleared.is_empty());

        // Nor is its age reaching the next unit.
        let hours = run("latest message 2 h ago, no reply", true);
        let (fresh, cleared) = news(&hours, &told);
        assert!(fresh.is_empty() && cleared.is_empty());

        // Green again: it cleared, and says what it was.
        let green = run("connected", false);
        let (fresh, cleared) = news(&green, &told);
        assert!(fresh.is_empty());
        assert_eq!(
            message(&fresh, &cleared, &told, None),
            "Doctor: cleared, now green:\n\
             - slugger imessage: latest message 12 min ago, no reply\n\
             The whole picture: `ouro-v2 doctor --all`."
        );
    }

    #[test]
    fn a_message_cut_off_by_a_restart_was_told_and_one_that_failed_was_not() {
        let dir = tempfile::tempdir().unwrap();
        let store = ouro_arc::ArcStore::open_bundle(dir.path()).unwrap();
        let took = |key: &str| {
            let event = ouro_arc::InboundEvent {
                transport: "mcp",
                idempotency_key: key,
                payload: &json!({"session": "mcp:local:doctor"}),
            };
            store.record_inbound(&event, 1).unwrap();
            store.begin_turn(key, 3, 1).unwrap();
        };
        took("doctor:1");
        took("doctor:2");
        store.fail_turn("doctor:2", "no model", 3).unwrap();
        assert!(arrived(dir.path(), "doctor:1"));
        assert!(!arrived(dir.path(), "doctor:2"));
        assert!(!arrived(dir.path(), "doctor:3"), "it never got there");
    }

    #[test]
    fn of_an_agent_elsewhere_only_what_a_peer_can_act_on_is_told() {
        let known = Line {
            actor: Some("human-choice".into()),
            ..line("copies", false, "one copy")
        };
        let lines = vec![
            known,
            line("work", false, "a turn failed"),
            line("teams", false, "no reply"),
        ];
        let told = |ssh: Option<&str>| -> Vec<String> {
            let m = Member {
                ssh: ssh.map(String::from),
                ..member("ouroboros")
            };
            let results = vec![(m, lines.clone())];
            let (fresh, _) = news(&results, &BTreeMap::new());
            fresh.iter().map(|(_, _, l)| l.area.clone()).collect()
        };
        assert_eq!(told(Some("aris-mac-mini")), ["teams"]);
        assert_eq!(told(None), ["copies", "work", "teams"]);
    }

    #[test]
    fn a_failed_turn_is_news_when_another_fails_not_when_it_ages_or_the_count_drops() {
        let keys = |started: u64, message: &str, main: &str| -> Vec<String> {
            let data = json!({
                "diagnostics": [{"severity": "warning", "code": "turn_failed_recently",
                    "message": message, "repair": "fix it", "actor": "agent-runnable"}],
                "self_healing": {"failed_turns": {"latest_started_ms": started}},
                "build": {"ok": false, "says": format!("daemon runs a81c7d826, {main}"),
                    "fix": format!("install main {main}: update")},
            });
            crate::doctor_report::lines(&data)
                .iter()
                .filter(|l| matches!(l.area.as_str(), "work" | "build"))
                .map(|l| key("slugger", l))
                .collect()
        };
        let first = keys(
            7,
            "2 turn(s) failed; the latest 64 min ago: the provider refused the model",
            "9c564ab06",
        );
        assert_eq!(
            first,
            [
                "slugger work: turn failed at 7",
                "slugger build: install main update"
            ]
        );
        let aged = keys(
            7,
            "1 turn(s) failed; the latest 2 h ago: the provider refused the model",
            "5213fbf66",
        );
        assert_eq!(aged, first);
        let another = keys(
            9,
            "2 turn(s) failed; the latest 1 min ago: the provider refused the model",
            "5213fbf66",
        );
        assert_ne!(another[0], first[0]);
    }

    #[test]
    fn each_model_that_goes_red_and_recovers_is_told_and_cleared_once() {
        let run = |models: &[(&str, &str, &str)]| {
            let found: Vec<Value> = models
                .iter()
                .map(|(model, code, why)| {
                    json!({"severity": "error", "code": code, "repair": "r",
                        "actor": "agent-runnable",
                        "message": format!("the `outward` lane's fallback model `{model}` {why}")})
                })
                .collect();
            let lines = crate::doctor_report::lines(&json!({"diagnostics": found, "lanes": {}}));
            let lanes = lines.into_iter().filter(|l| l.area == "lanes").collect();
            vec![(member("slugger"), lanes)]
        };
        let (gpt, sonnet) = ("copilot/gpt-6.1", "copilot/claude-5.5");
        let (silent, busy) = ("lane_model_unanswered", "lane_model_busy");
        let mut told = BTreeMap::new();

        let both = run(&[
            (gpt, silent, "didn't answer"),
            (sonnet, silent, "didn't answer"),
        ]);
        let (fresh, _) = news(&both, &told);
        for (k, _, l) in &fresh {
            told.insert(k.clone(), l.says.clone());
        }
        assert_eq!(told.len(), 2, "{told:?}");

        // Another reason is the same problem, and one model recovering clears only that model.
        let one = run(&[(gpt, busy, "turned a one-line request away")]);
        let (fresh, cleared) = news(&one, &told);
        assert!(fresh.is_empty(), "{fresh:?}");
        assert_eq!(cleared.len(), 1);
        assert!(told.remove(&cleared[0]).unwrap().contains(sonnet));

        let none = run(&[]);
        let (fresh, cleared) = news(&none, &told);
        assert!(fresh.is_empty());
        assert_eq!(cleared.len(), 1);
        assert!(told[&cleared[0]].contains(gpt));
    }

    #[test]
    fn a_send_failure_that_changes_its_words_has_not_cleared() {
        let run = |says: &str| {
            let lines = crate::doctor_report::lines(&json!({"diagnostics": [
                {"severity": "warning", "code": "imessage_send_failing", "message": says}]}));
            vec![(member("slugger"), lines)]
        };
        let first = run("2 failures; last error: BlueBubbles HTTP 500");
        let told: BTreeMap<_, _> = news(&first, &BTreeMap::new())
            .0
            .into_iter()
            .map(|(k, _, l)| (k, l.says.clone()))
            .collect();
        assert_eq!(told.len(), 1, "{told:?}");
        let later = run("3 failures; last error: BlueBubbles request timed out");
        let (fresh, cleared) = news(&later, &told);
        assert!(fresh.is_empty() && cleared.is_empty());
    }

    #[test]
    fn a_model_no_longer_offered_is_told_once_however_many_lanes_and_ways_it_fails() {
        let gone = |lane: &str, model: &str, offers: &str| {
            json!({"severity": "error", "code": "model_not_offered", "repair": "r",
                "actor": "human-choice",
                "message": format!("the `{lane}` lane's model `{model}` is not offered by \
                    `copilot` at u, so every turn on it fails; it offers 1: {offers}")})
        };
        let run = |found: Vec<Value>| {
            let data = json!({"diagnostics": found, "lanes": {}});
            vec![(member("slugger"), crate::doctor_report::lines(&data))]
        };
        let first = run(vec![
            gone("outward", "gpt-6.1", "opus"),
            gone("inner", "gpt-6.1", "opus"),
            gone("outward", "claude-5.5", "opus"),
        ]);
        let (fresh, _) = news(&first, &BTreeMap::new());
        let told: BTreeMap<_, _> = fresh
            .into_iter()
            .map(|(k, _, l)| (k, l.says.clone()))
            .collect();
        assert_eq!(told.len(), 2, "{told:?}");

        let silent = json!({"severity": "error", "code": "lane_model_unanswered",
            "message": "the `outward` lane's model `copilot/gpt-6.1` didn't answer"});
        let later = run(vec![silent, gone("outward", "claude-5.5", "haiku")]);
        let (fresh, cleared) = news(&later, &told);
        assert!(
            fresh.is_empty() && cleared.is_empty(),
            "{fresh:?} {cleared:?}"
        );
    }

    #[test]
    fn what_could_not_be_read_has_not_cleared() {
        let told = BTreeMap::from([
            (
                "slugger imessage: imessage_send_failing".to_string(),
                "i".to_string(),
            ),
            ("slugger custody: copied".to_string(), "c".to_string()),
            ("infra site: down".to_string(), "s".to_string()),
        ]);
        let data = |reachable: bool| {
            json!({"lanes": {}, "senses": [{"sense": "imessage", "ok": true, "says": "connected"}],
                "self_healing": {"imessage_probe": {"reachable": reachable}}})
        };
        let infra = || (member(INFRA), vec![line("site", true, "answers")]);
        let cleared = |lines: Vec<Line>| {
            let results = vec![(member("slugger"), lines), infra()];
            news(&results, &told).1
        };
        // The sense is restarting: only what was read has cleared.
        assert_eq!(
            cleared(crate::doctor_report::lines(&data(false))),
            ["infra site: down", "slugger custody: copied"]
        );
        assert_eq!(cleared(crate::doctor_report::lines(&data(true))).len(), 3);
        // Its whole doctor gave no answer.
        let lost = vec![line("doctor", false, "couldn't reach slugger")];
        assert_eq!(cleared(lost), ["infra site: down"]);
    }

    #[test]
    fn nothing_new_sends_nothing_and_a_failed_send_records_nothing() {
        let home = tempfile::tempdir().unwrap();
        let members = vec![member("slugger")];
        let tell = |target: &str, ok: bool| {
            let mut found = vec![(member("slugger"), vec![line("imessage", ok, "no reply")])];
            let read = found.clone();
            let send = |text: &str| send(target, &members, home.path(), text);
            super::tell(
                target,
                &members,
                &mut found,
                home.path(),
                None,
                &|_| read.clone(),
                &send,
            )
        };
        // No daemon runs for this bundle, so the red line can't be told, and stays untold.
        let did = tell("slugger", false);
        assert_eq!(did["sent"], json!(false));
        assert_eq!(did["error"], json!("slugger's daemon isn't running"));
        assert!(!told_path(home.path()).exists());
        let did = tell("ouroboros", false);
        assert_eq!(
            did["error"],
            json!("ouroboros isn't a v2 agent on this machine in the fleet")
        );
        assert_eq!(tell("slugger", true)["sent"], json!(false));
        assert_eq!(
            std::fs::read_to_string(told_path(home.path())).unwrap(),
            "{}"
        );
    }

    /// Runs of the scheduled doctor over one home: what each found, what a second look found, and
    /// what was sent.
    struct Runs {
        home: tempfile::TempDir,
        sent: std::cell::RefCell<Vec<String>>,
    }

    impl Runs {
        fn run(
            &self,
            booted_ms: Option<u64>,
            found: &[(Member, Vec<Line>)],
            then: &[(Member, Vec<Line>)],
        ) -> Value {
            let again = |doubted: &[Member]| {
                let asked = |m: &Member| doubted.contains(m);
                then.iter().filter(|(m, _)| asked(m)).cloned().collect()
            };
            let send = |text: &str| {
                self.sent.borrow_mut().push(text.to_string());
                Ok(())
            };
            let members = [member("slugger")];
            let mut found = found.to_vec();
            tell(
                "slugger",
                &members,
                &mut found,
                self.home.path(),
                booted_ms,
                &again,
                &send,
            )
        }
    }

    #[test]
    fn a_red_line_that_a_second_look_finds_green_is_not_sent() {
        let runs = Runs {
            home: tempfile::tempdir().unwrap(),
            sent: Default::default(),
        };
        let of = |mail: bool, voice: bool| {
            vec![(
                member("slugger"),
                vec![
                    line("mail", mail, "mail is off"),
                    line("voice", voice, "voice is off"),
                ],
            )]
        };
        assert_eq!(
            runs.run(None, &of(false, true), &of(true, true))["sent"],
            json!(false)
        );
        // Nor is one only the second look finds: the next run looks at it twice.
        assert_eq!(
            runs.run(None, &of(false, true), &of(false, false))["new_red"],
            1
        );
        let sent = runs.sent.borrow();
        assert_eq!(sent.len(), 1);
        assert!(
            sent[0].contains("mail is off") && !sent[0].contains("voice"),
            "{}",
            sent[0]
        );
    }

    #[test]
    fn a_red_that_words_itself_anew_or_that_only_one_look_could_read_is_still_sent() {
        let of = |area: &str, says: &str| vec![(member("slugger"), vec![line(area, false, says)])];
        let silent = of("doctor", "no answer in 90 s");
        for (first, second, sent) in [
            (of("lanes", "timed out"), of("lanes", "refused"), "refused"),
            (silent.clone(), of("mail", "mail is off"), "mail is off"),
            (of("mail", "mail is off"), silent.clone(), "mail is off"),
            (silent.clone(), silent, "no answer in 90 s"),
        ] {
            let runs = Runs {
                home: tempfile::tempdir().unwrap(),
                sent: Default::default(),
            };
            assert_eq!(runs.run(None, &first, &second)["new_red"], 1);
            assert!(runs.sent.borrow()[0].contains(sent));
        }
        // Two entries of one name are two agents: each keeps its own lines.
        let there = Member {
            ssh: Some("box".into()),
            ..member("slugger")
        };
        let mut both = of("copies", "alone here");
        both.push((there, vec![line("a2a", false, "a2a is off")]));
        let runs = Runs {
            home: tempfile::tempdir().unwrap(),
            sent: Default::default(),
        };
        assert_eq!(runs.run(None, &both, &both)["new_red"], 2);
    }

    #[test]
    fn after_a_restart_what_has_not_started_is_one_line_and_what_stays_red_is_sent_next() {
        let runs = Runs {
            home: tempfile::tempdir().unwrap(),
            sent: Default::default(),
        };
        let away = Member {
            ssh: Some("box".into()),
            ..member("ouroboros")
        };
        let of = |up: bool, vault: bool| {
            vec![
                (
                    member("slugger"),
                    vec![
                        line("lanes", true, "ok"),
                        line("mail", up, "the daemon isn't running"),
                        line("voice", up, "the daemon isn't running"),
                    ],
                ),
                (
                    away.clone(),
                    vec![line("lanes", true, "ok"), line("a2a", vault, "a2a is off")],
                ),
                (member(INFRA), vec![line("vault", vault, "no answer")]),
            ]
        };
        let green = of(true, true);
        // A Mac that was up before the first run ever isn't one that just restarted.
        runs.run(Some(1), &green, &green);
        let boot = now_ms() + 60_000;
        let did = runs.run(Some(boot), &of(false, false), &of(false, false));
        assert_eq!(
            (&did["starting"], &did["new_red"]),
            (&json!(3), &json!(1)),
            "{did}"
        );
        {
            let sent = runs.sent.borrow();
            assert_eq!(sent.len(), 1);
            let at = ouro_arc::format_iso8601_utc(boot);
            assert!(
                sent[0].contains(&format!("this Mac restarted at {at}.")),
                "{}",
                sent[0]
            );
            assert!(
                sent[0].contains("slugger mail, slugger voice, infra vault."),
                "{}",
                sent[0]
            );
            assert!(!sent[0].contains("the daemon isn't running"), "{}", sent[0]);
            // Another machine's fault isn't this restart's.
            assert!(
                sent[0].contains("- ouroboros a2a: a2a is off"),
                "{}",
                sent[0]
            );
        }
        // The next run, with the restart behind it: what came up says nothing, the rest is red.
        let did = runs.run(Some(now_ms() - 60_000), &of(true, false), &of(true, false));
        assert_eq!(
            (&did["starting"], &did["new_red"]),
            (&json!(0), &json!(1)),
            "{did}"
        );
        let sent = runs.sent.borrow();
        assert_eq!(sent.len(), 2);
        assert!(sent[1].contains("- infra vault: no answer"), "{}", sent[1]);
        assert!(!sent[1].contains("restarted"), "{}", sent[1]);
    }
}
