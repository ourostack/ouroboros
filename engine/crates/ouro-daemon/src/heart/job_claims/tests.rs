//! Each of these is a job with one claim, a made-up `gh` that keeps the claim, and a clock.

use super::*;
use ouro_arc::{KIND_HAND_OFFS, KIND_JOB_MONITORS, KIND_SCHEDULED_TASKS, NewJob, TASK_WATCHING};
use serde_json::{Value, json};
use std::cell::RefCell;

const ID: &str = "handoff-1700000000000-0a1b2c3d";
const ISSUE: &str = "https://github.com/o/r/issues/7";
const NAME: &str = "trams-1";
/// A Monday morning, in whole minutes.
const START: u64 = 1_700_000_040_000;

/// The claim as GitHub has it, and the job's notes of it.
#[derive(Default)]
struct GitHub {
    holder: Option<String>,
    claimed_ms: u64,
    active_ms: u64,
    link: String,
    says: String,
    ran: Vec<String>,
    down: bool,
}

struct World {
    arc: ArcStore,
    dir: tempfile::TempDir,
    github: RefCell<GitHub>,
    now: RefCell<u64>,
}

fn world() -> World {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(folder(dir.path())).unwrap();
    let arc = ArcStore::open(&dir.path().join("state").join("ouro.db")).unwrap();
    let w = World {
        arc,
        dir,
        github: RefCell::default(),
        now: RefCell::new(START),
    };
    w.job(json!({"job": format!("Ref {NAME}. Compare the trams."), "began_ms": START, "moved_ms": START}));
    w.task("running");
    w
}

impl World {
    fn put(&self, kind: &str, id: &str, body: &Value) {
        self.arc.put_record(kind, id, body).unwrap();
    }

    fn job(&self, change: Value) {
        let rec = self.arc.get_record(KIND_HAND_OFFS, ID).unwrap();
        let mut body = rec.map_or(json!({}), |r| r.body);
        for (key, value) in change.as_object().unwrap() {
            body[key] = value.clone();
        }
        self.put(KIND_HAND_OFFS, ID, &body);
    }

    fn a_task(&self, id: &str, status: &str, next: Option<u64>) -> Value {
        let by = (id != ID).then(|| format!("scheduled:{ID}"));
        json!({
            "id": id, "title": "t", "prompt": "p", "schedule": "once", "next_run_ms": next,
            "last_run_ms": null, "enabled": true, "one_shot": true, "created_by_session": by,
            "status": status, "trust": "family", "machine_id": self.arc.machine(),
        })
    }

    fn task(&self, status: &str) {
        self.put(KIND_SCHEDULED_TASKS, ID, &self.a_task(ID, status, None));
    }

    /// The job ends its turn and waits for what it set up.
    fn sleeps(&self) {
        self.task(TASK_WATCHING);
        self.job(json!({"ended": {"text": "I wait."}}));
    }

    fn wakes_at(&self, ms: u64) {
        let id = "task-1700000000001-aaaa";
        self.put(
            KIND_SCHEDULED_TASKS,
            id,
            &self.a_task(id, "active", Some(ms)),
        );
    }

    /// The job waits for `command`, which has just started. Answers the file it prints to.
    fn watches(&self, command: &str) -> PathBuf {
        let now_ms = *self.now.borrow();
        let log = self.dir.path().join("out.log");
        std::fs::write(&log, "").unwrap();
        self.arc
            .register_job(&NewJob {
                job_id: "job-1".into(),
                pid: 1,
                pgid: None,
                start_time_ns: 1,
                start_unix_us: Some(now_ms * 1_000),
                command: command.into(),
                sandbox_profile: "none".into(),
                log_path: log.to_string_lossy().into_owned(),
                source: ouro_arc::Source::default(),
            })
            .unwrap();
        let id = "watch-1700000000001-aaaa";
        self.put(
            KIND_SCHEDULED_TASKS,
            id,
            &self.a_task(id, TASK_WATCHING, None),
        );
        let watch = json!({
            "job_id": "job-1", "command": command, "cwd": "/", "wake_on": "exit",
            "expires_at_ms": now_ms + 24 * HOUR, "max_wakes": 1, "done": false,
        });
        self.put(KIND_JOB_MONITORS, id, &watch);
        log
    }

    /// The job ran `command` and finished a step.
    fn did(&self, command: &str) {
        let session = format!("scheduled:{ID}");
        let generation = self.arc.session_history_generation(&session).unwrap();
        let mut history = hand_off::saved_history(&self.arc, &session);
        let call = format!("call-{}", history.len());
        let shell = ContentBlock::tool_use(&call, "shell", json!({"command": command}));
        history.push(Message::assistant(vec![shell]));
        history.push(Message::user(vec![ContentBlock::tool_result(
            &call, "ok", false,
        )]));
        let text = serde_json::to_string(&history).unwrap();
        let saved = (self.arc).put_session_history_blob_cas(&session, &text, generation);
        assert!(saved.unwrap().is_some());
        self.job(json!({"moved_ms": *self.now.borrow()}));
    }

    fn note(&self, line: &str) {
        let path = notes_of(self.dir.path(), ID);
        let was = std::fs::read_to_string(&path).unwrap_or_default();
        std::fs::write(path, format!("{was}{line}\n")).unwrap();
    }

    /// `gh ouro-pr` as far as this needs it, notes included.
    fn gh(&self, args: &[&str], by: &str) -> Result<String, String> {
        let now_ms = *self.now.borrow();
        let mut it = self.github.borrow_mut();
        it.ran.push(args.join(" "));
        if it.down {
            return Err("no answer in 600 s".into());
        }
        let at = |ms| format_iso8601_utc(ms);
        let name = args.iter().position(|a| *a == "--as").map(|i| args[i + 1]);
        let said = args
            .iter()
            .position(|a| *a == "--says")
            .map(|i| args[i + 1]);
        let note = |did: &str, link: &str, says: &str| {
            let says = says.replace('\\', "\\\\").replace('\n', "\\n");
            let name = name.unwrap();
            self.note(&format!(
                "{}\t{did}\t{ISSUE}\t{name}\t{link}\t{by}\t{says}",
                now_ms / 1_000
            ));
        };
        match args {
            ["status", _, "--claim"] => Ok(match &it.holder {
                Some(holder) => format!(
                    "ouro-claim-reader 4\nclaimed {holder} since {} comment {} last-activity {}\n",
                    at(it.claimed_ms),
                    it.link,
                    at(it.active_ms)
                ),
                None => "ouro-claim-reader 4\nfree no-release\n".into(),
            }),
            ["api", "repos/o/open", ..] => Ok("false\n".into()),
            ["api", ..] => Ok("true\n".into()),
            ["release", ..] => {
                it.holder = None;
                note("released", "-", "");
                Ok(String::new())
            }
            ["claim", ..] if said.is_some() => {
                it.says = said.unwrap().into();
                note("says", &it.link, &it.says);
                Ok(String::new())
            }
            ["claim", ..] => {
                let did = match it.holder {
                    Some(_) => "renewed",
                    None => "claimed",
                };
                it.holder = name.map(Into::into);
                (it.claimed_ms, it.active_ms) = (now_ms, now_ms);
                it.link = format!("https://github.com/o/r/commit/{}{by}", now_ms);
                note(did, &it.link, "");
                Ok(String::new())
            }
            _ => panic!("{args:?}"),
        }
    }

    fn claims_it(&self) {
        self.gh(&["claim", ISSUE, "--as", NAME], "job").unwrap();
    }

    /// Lets this many minutes go by, with a look in each. Answers what was run on GitHub, without
    /// the reads.
    fn minutes(&self, minutes: u64) -> Vec<String> {
        self.github.borrow_mut().ran.clear();
        for _ in 0..minutes {
            *self.now.borrow_mut() += MINUTE;
            let now_ms = *self.now.borrow();
            let gh = |args: &[&str], _: &Path| self.gh(args, "daemon");
            let errors = pass(&self.arc, self.dir.path(), now_ms, &gh);
            assert!(errors.is_empty() || self.github.borrow().down, "{errors:?}");
        }
        let ran = self.github.borrow().ran.clone();
        ran.into_iter()
            .filter(|r| !r.starts_with("status"))
            .collect()
    }

    fn runs_out_ms(&self) -> u64 {
        self.github.borrow().active_ms + 2 * HOUR
    }

    fn told(&self) -> String {
        news(&self.arc, ID, &[]).join("\n")
    }
}

const RENEW: &str = "claim https://github.com/o/r/issues/7 --as trams-1 --renew";

#[test]
fn a_job_that_gets_things_done_keeps_its_claim() {
    let w = world();
    w.claims_it();
    for hour in 0..8 {
        for _ in 0..6 {
            w.did("gh issue view 7");
            w.minutes(10);
            assert!(*w.now.borrow() < w.runs_out_ms(), "lost in hour {hour}");
        }
        w.did("git -C /tmp/wt push origin HEAD");
    }
    assert_eq!(w.told(), "");
}

#[test]
fn one_command_that_hangs_lets_the_claim_run_out() {
    let w = world();
    w.claims_it();
    w.minutes(10);
    w.did("git fetch");
    // The next command never comes back.
    assert_eq!(w.minutes(600), [RENEW]);
    assert!(w.runs_out_ms() < START + 4 * HOUR);
}

#[test]
fn a_busy_loop_that_shows_nothing_is_not_renewed_for_ever_and_the_job_is_told_why() {
    let w = world();
    w.claims_it();
    let mut renewed = 0;
    for _ in 0..60 {
        w.did("cat notes.txt");
        renewed += w.minutes(10).len();
    }
    assert_eq!(renewed, MOST_UNSHOWN);
    assert!(w.runs_out_ms() < START + 5 * HOUR);
    let told = w.told();
    assert!(told.contains("isn't renewed for you any more"), "{told}");
    assert!(told.contains(RENEW), "{told}");
    // Told once: what the history shows isn't told again.
    let shows = [Message::user_text(told)];
    assert!(news(&w.arc, ID, &shows).is_empty());
    assert_eq!(w.told(), "");
    // It gets somewhere after all.
    w.did("gh issue comment 7 --body 'Half of it is done.'");
    assert_eq!(w.minutes(15), [RENEW]);
}

#[test]
fn a_push_by_a_script_of_its_own_counts_as_getting_somewhere() {
    let w = world();
    w.claims_it();
    for _ in 0..60 {
        w.did("./land.sh");
        w.minutes(10);
        w.github.borrow_mut().active_ms = *w.now.borrow();
    }
    assert_eq!(w.told(), "");
}

#[test]
fn a_long_command_that_prints_something_new_keeps_the_claim() {
    let w = world();
    w.claims_it();
    w.sleeps();
    let log = w.watches("bash claims.sh");
    // 123 minutes, as the real one took.
    for test in 0..123_u8 {
        let name = char::from(b'a' + test % 26).to_string() + &"b".repeat(usize::from(test / 26));
        let was = std::fs::read_to_string(&log).unwrap();
        std::fs::write(&log, format!("{was}ok {test} {name}\n")).unwrap();
        w.minutes(1);
    }
    assert!(w.runs_out_ms() > *w.now.borrow() + 30 * MINUTE);
}

#[test]
fn a_command_that_repeats_itself_is_taken_to_hang() {
    let w = world();
    w.claims_it();
    w.sleeps();
    let log = w.watches("bash claims.sh");
    for minute in 0..600 {
        let was = std::fs::read_to_string(&log).unwrap();
        std::fs::write(&log, format!("{was}12:{minute:02} try {minute} failed\n")).unwrap();
        w.minutes(1);
    }
    assert!(w.runs_out_ms() < START + 5 * HOUR);
}

#[test]
fn a_silent_command_is_taken_to_work_for_two_hours() {
    let w = world();
    w.claims_it();
    w.sleeps();
    w.watches("cargo test > out.txt");
    assert_eq!(w.minutes(100), [RENEW]);
    // From then on it can only hang.
    assert_eq!(w.minutes(600), Vec::<String>::new());
    assert!(w.runs_out_ms() < START + 4 * HOUR);
}

#[test]
fn a_sleeping_job_has_its_claim_say_what_it_waits_for() {
    let w = world();
    w.claims_it();
    w.gh(
        &["claim", ISSUE, "--as", NAME, "--says", "On branch trams."],
        "job",
    )
    .unwrap();
    w.sleeps();
    w.watches("until gh pr view https://github.com/o/open/pull/9; do sleep 60; done");
    let ran = w.minutes(300);
    assert!(ran.iter().all(|r| !r.contains("--renew")), "{ran:?}");
    let says = w.github.borrow().says.clone();
    let (notes, wait) = says.split_once("\n\n").unwrap();
    assert_eq!(notes, "On branch trams.");
    assert!(
        wait.starts_with("Waiting for https://github.com/o/open/pull/9\nLook again by: "),
        "{wait}"
    );
    // It wakes and goes on, so the claim is renewed first and then stops saying it.
    w.task("running");
    w.did("gh pr view 9");
    let ran = w.minutes(3);
    assert_eq!(ran[0], RENEW);
    assert!(ran[1].ends_with("--says On branch trams."), "{ran:?}");
    assert_eq!(ran.len(), 2);
}

#[test]
fn a_private_repository_is_not_named_on_the_claim() {
    let w = world();
    w.claims_it();
    w.sleeps();
    w.watches("until gh pr view https://github.com/o/secret/pull/9; do sleep 60; done");
    w.minutes(70);
    let says = w.github.borrow().says.clone();
    assert!(says.starts_with("Waiting for a date: "), "{says}");
    assert!(!says.contains("secret"), "{says}");
}

#[test]
fn a_job_between_two_wakes_has_not_ended() {
    let w = world();
    w.claims_it();
    w.sleeps();
    w.wakes_at(START + 8 * HOUR);
    let ran = w.minutes(70);
    assert_eq!(ran.len(), 1, "{ran:?}");
    let until = format_iso8601_utc(START + 8 * HOUR + WAKES_WITHIN);
    assert!(ran[0].contains("Waiting for a date: "), "{ran:?}");
    assert!(
        ran[0].ends_with(&format!("Look again by: {until}")),
        "{ran:?}"
    );
    assert_eq!(w.minutes(300), Vec::<String>::new());
}

#[test]
fn what_the_job_says_it_waits_for_is_left_alone() {
    let w = world();
    w.claims_it();
    let own = "Waiting for #9\nLook again by: 2030-01-01T00:00Z";
    w.gh(&["claim", ISSUE, "--as", NAME, "--says", own], "job")
        .unwrap();
    w.sleeps();
    w.wakes_at(START + 8 * HOUR);
    assert_eq!(w.minutes(300), Vec::<String>::new());
    w.task("completed");
    assert_eq!(w.minutes(30), Vec::<String>::new());
}

#[test]
fn a_job_that_has_ended_or_was_cancelled_lets_go() {
    for status in ["completed", "failed", "cancelled"] {
        let w = world();
        w.claims_it();
        w.minutes(5);
        w.task(status);
        w.job(json!({"ended": {"text": "Done."}}));
        let ran = w.minutes(1);
        assert_eq!(ran, [format!("release {ISSUE} {LEFT} --as {NAME}")]);
        assert_eq!(w.minutes(60), Vec::<String>::new(), "{status}");
    }
}

#[test]
fn a_claim_for_another_worker_outlives_the_job_that_made_it() {
    // In the builder's name, and the builder renews it from a session of its own.
    let w = world();
    w.gh(&["claim", ISSUE, "--as", "builder-5"], "job").unwrap();
    w.minutes(30);
    {
        let mut it = w.github.borrow_mut();
        it.link = "https://github.com/o/r/commit/theirs".into();
        it.claimed_ms = *w.now.borrow();
        it.active_ms = it.claimed_ms;
    }
    w.did("cat notes.txt");
    assert_eq!(w.minutes(60), Vec::<String>::new());

    // The same before it has renewed once, when the job ends.
    let w = world();
    w.gh(&["claim", ISSUE, "--as", "builder-5"], "job").unwrap();
    w.minutes(5);
    w.task("completed");
    w.job(json!({"ended": {"text": "Handed on."}}));
    assert_eq!(w.minutes(30), Vec::<String>::new());
    assert!(w.github.borrow().holder.is_some());
}

#[test]
fn a_job_that_lost_its_issue_is_told_and_touches_nothing() {
    let w = world();
    w.claims_it();
    w.github.borrow_mut().holder = Some("someone-else".into());
    w.did("cat notes.txt");
    w.minutes(60);
    w.did("cat notes.txt");
    assert_eq!(w.minutes(60), Vec::<String>::new());
    let told = w.told();
    assert!(told.contains("someone-else has it since"), "{told}");
    assert!(told.contains("branch of your own"), "{told}");
    // It claims another one, or this one once it is free, and that is looked after again.
    w.github.borrow_mut().holder = None;
    w.claims_it();
    w.minutes(60);
    w.did("git commit -m x");
    assert_eq!(w.minutes(10), [RENEW]);
}

#[test]
fn a_claim_that_could_not_be_read_is_tried_again_in_time() {
    let w = world();
    w.claims_it();
    w.minutes(60);
    w.did("git commit -m x");
    w.github.borrow_mut().down = true;
    w.minutes(35);
    assert!(w.github.borrow().ran.len() <= 4);
    w.github.borrow_mut().down = false;
    assert_eq!(w.minutes(10), [RENEW]);
    assert!(*w.now.borrow() < START + 2 * HOUR);
}

#[test]
fn what_shows_work_is_told_from_what_only_looks() {
    let history = |command: &str, failed: bool| {
        let call = ContentBlock::tool_use("c", "shell", json!({"command": command}));
        [
            Message::assistant(vec![call]),
            Message::user(vec![ContentBlock::tool_result("c", "", failed)]),
        ]
    };
    for shows in [
        "git commit -qm x",
        "cd wt && git -C a/b -c user.name=x push origin HEAD",
        "gh ouro-pr --title x --body-file - <<'EOF'",
        "gh ouro-pr",
        "gh ouro-pr claim 7 --as a --says 'half done'",
        "gh issue comment 7 --body-file -",
    ] {
        assert!(shown(&history(shows, false)).is_some(), "{shows}");
        assert!(shown(&history(shows, true)).is_none(), "{shows}");
    }
    for looks in [
        "git status",
        "git log --grep push",
        "gh ouro-pr status 7",
        "gh ouro-pr watch 7",
        "gh pr view 7",
    ] {
        assert!(shown(&history(looks, false)).is_none(), "{looks}");
    }
}

#[test]
fn only_a_loop_that_looks_is_a_wait() {
    let pull = "https://github.com/o/r/pull/9";
    let waits = |command: String| waits_for(&command);
    assert_eq!(
        waits(format!("gh ouro-pr watch {pull}")).as_deref(),
        Some(pull)
    );
    assert_eq!(
        waits(format!("until x {pull}; do sleep 60; done")).as_deref(),
        Some(pull)
    );
    assert_eq!(waits(format!("sleep 5; cargo test # {pull}")), None);
    assert_eq!(waits(format!("bash claims.sh {pull}")), None);
    assert!(same_thing("https://github.com/O/r/issues/9", pull));
}
