//! Each of these is a job with one claim, a made-up `gh` that keeps the claim, and a clock.

use super::*;
use ouro_arc::{KIND_HAND_OFFS, KIND_JOB_MONITORS, KIND_SCHEDULED_TASKS, NewJob, TASK_WATCHING};
use serde_json::{Value, json};

const ID: &str = "handoff-1700000000000-0a1b2c3d";
const ISSUE: &str = "https://github.com/o/r/issues/7";
const NAME: &str = "trams-1";
/// A Monday morning, in whole minutes.
const START: u64 = 1_700_000_040_000;

/// The claim as GitHub has it, by the rules of `gh ouro-pr` from 3 January 2027.
#[derive(Default)]
struct GitHub {
    holder: Option<String>,
    claimed_ms: u64,
    active_ms: u64,
    link: String,
    says: String,
    /// The latest time a wait on it has had, and the words on what was looked at.
    waited_ms: u64,
    checked: Vec<String>,
    /// Until when it stands by what it waits for.
    waits_ms: u64,
    ran: Vec<String>,
    down: bool,
}

struct World {
    arc: ArcStore,
    dir: tempfile::TempDir,
    github: Mutex<GitHub>,
    now: Mutex<u64>,
}

fn world() -> World {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(folder(dir.path())).unwrap();
    let arc = ArcStore::open(&dir.path().join("state").join("ouro.db")).unwrap();
    let w = World {
        arc,
        dir,
        github: Mutex::default(),
        now: Mutex::new(START),
    };
    w.job(json!({"job": format!("Ref {NAME}. Compare the trams."), "began_ms": START, "moved_ms": START}));
    w.task("running");
    w
}

impl GitHub {
    fn runs_out_ms(&self) -> u64 {
        (self.active_ms + 2 * HOUR).max(self.waits_ms)
    }

    /// Takes in what the claim says now. A wait counts only with a time in whole minutes, only while
    /// the claim stands, and a later time than before only with a new word on what was looked at.
    fn hears(&mut self, says: &str, now_ms: u64) {
        self.says = says.into();
        let line = |start: &str| says.lines().find_map(|l| l.strip_prefix(start));
        let until = line("Look again by: ").filter(|t| t.len() == "2027-01-02T10:00Z".len());
        let until = until.and_then(|t| parse_iso8601_utc_ms(&t.replace('Z', ":00Z")).ok());
        let stands = now_ms < self.runs_out_ms();
        self.waits_ms = 0;
        let (Some(until), Some(_), true) = (until, line("Waiting for "), stands) else {
            return;
        };
        let checked = line("Checked: ").filter(|c| !self.checked.iter().any(|old| old == c));
        if self.waited_ms == 0 || until <= self.waited_ms || checked.is_some() {
            self.waits_ms = until;
            self.waited_ms = self.waited_ms.max(until);
        }
        self.checked.extend(checked.map(Into::into));
    }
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

    fn wakes(&self) {
        self.task("running");
        self.job(json!({"ended": null}));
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
        let now_ms = *self.now.lock().unwrap();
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
        self.job(json!({"moved_ms": *self.now.lock().unwrap()}));
    }

    fn note(&self, line: &str) {
        let path = notes_of(self.dir.path(), ID);
        let was = std::fs::read_to_string(&path).unwrap_or_default();
        std::fs::write(path, format!("{was}{line}\n")).unwrap();
    }

    /// `gh ouro-pr` as far as this needs it, notes included.
    fn gh(&self, args: &[&str], by: &str) -> Result<String, String> {
        let now_ms = *self.now.lock().unwrap();
        let mut it = self.github.lock().unwrap();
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
                    at(if it.waits_ms > it.active_ms + 2 * HOUR {
                        it.waits_ms
                    } else {
                        it.active_ms
                    })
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
                it.hears(said.unwrap(), now_ms);
                note("says", &it.link, &it.says);
                Ok(String::new())
            }
            ["claim", ..] if it.holder.as_deref() == name && !args.contains(&"--renew") => {
                note("held", &it.link, "");
                Ok(String::new())
            }
            ["claim", ..] => {
                // It refuses all but the last hour.
                let left = (it.active_ms + 2 * HOUR).saturating_sub(now_ms);
                if it.holder.is_some() && left > HOUR {
                    return Ok(String::new());
                }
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

    fn stands(&self) -> bool {
        *self.now.lock().unwrap() < self.runs_out_ms()
    }

    /// Lets this many minutes go by, with a look in each. Answers what was run on GitHub, without
    /// the reads.
    fn minutes(&self, minutes: u64) -> Vec<String> {
        self.github.lock().unwrap().ran.clear();
        for _ in 0..minutes {
            *self.now.lock().unwrap() += MINUTE;
            let now_ms = *self.now.lock().unwrap();
            let gh = |args: &[&str], _: &Path| self.gh(args, "daemon");
            let errors = pass(&self.arc, self.dir.path(), &|| now_ms, &gh);
            assert!(
                errors.is_empty() || self.github.lock().unwrap().down,
                "{errors:?}"
            );
        }
        let ran = self.github.lock().unwrap().ran.clone();
        ran.into_iter()
            .filter(|r| !r.starts_with("status"))
            .collect()
    }

    fn runs_out_ms(&self) -> u64 {
        self.github.lock().unwrap().runs_out_ms()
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
            assert!(
                *w.now.lock().unwrap() < w.runs_out_ms(),
                "lost in hour {hour}"
            );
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
        w.github.lock().unwrap().active_ms = *w.now.lock().unwrap();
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
    assert!(w.runs_out_ms() > *w.now.lock().unwrap() + 30 * MINUTE);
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
    let says = w.github.lock().unwrap().says.clone();
    let (notes, wait) = says.split_once("\n\n").unwrap();
    assert_eq!(notes, "On branch trams.");
    assert!(
        wait.starts_with("Waiting for https://github.com/o/open/pull/9\nLook again by: "),
        "{wait}"
    );
    assert!(w.stands());
    // It wakes and goes on, so the claim is renewed first and then stops saying it.
    w.wakes();
    w.did("gh pr view 9");
    let ran = w.minutes(3);
    assert_eq!(ran[0], RENEW);
    assert!(ran[1].ends_with("--says On branch trams."), "{ran:?}");
    assert_eq!(ran.len(), 2);
    // It sleeps again, on the same thing and for longer: that counts too.
    w.minutes(70);
    w.sleeps();
    w.minutes(300);
    assert!(w.stands());
}

#[test]
fn a_wait_of_days_is_moved_on_before_it_ends() {
    let w = world();
    w.claims_it();
    w.sleeps();
    w.wakes_at(START + 60 * HOUR);
    for _ in 0..59 {
        w.minutes(60);
        assert!(w.stands());
    }
    assert_eq!(w.told(), "");
}

#[test]
fn a_wait_that_does_not_count_is_not_said_over_and_over() {
    let w = world();
    w.claims_it();
    w.sleeps();
    w.wakes_at(START + 60 * HOUR);
    // As if it had run out while nobody looked.
    w.github.lock().unwrap().active_ms = START - 3 * HOUR;
    let gh = |args: &[&str], _: &Path| w.gh(args, "daemon");
    let errors = pass(&w.arc, w.dir.path(), &|| START + 70 * MINUTE, &gh);
    assert_eq!(errors.len(), 1, "{errors:?}");
    *w.now.lock().unwrap() = START + 70 * MINUTE;
    assert_eq!(w.minutes(60), Vec::<String>::new());
}

#[test]
fn a_job_that_sleeps_and_wakes_with_nothing_to_show_does_not_keep_it_for_ever() {
    let w = world();
    w.claims_it();
    for round in 0..12 {
        w.sleeps();
        let now_ms = *w.now.lock().unwrap();
        w.wakes_at(now_ms + 2 * HOUR);
        w.minutes(120);
        w.wakes();
        w.did("cat notes.txt");
        w.minutes(3);
        if round == 11 {
            assert!(!w.stands());
        }
    }
    assert!(w.told().contains("isn't renewed for you any more"));
}

#[test]
fn a_private_repository_is_not_named_on_the_claim() {
    let w = world();
    w.claims_it();
    w.sleeps();
    w.watches("until gh pr view https://github.com/o/secret/pull/9; do sleep 60; done");
    w.minutes(70);
    let says = w.github.lock().unwrap().says.clone();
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
    let until = to_the_minute(START + 8 * HOUR + WAKES_WITHIN);
    assert!(ran[0].contains("Waiting for a date: "), "{ran:?}");
    assert!(
        ran[0].contains(&format!("Look again by: {until}\n")),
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
    let id = "task-1700000000001-aaaa";
    w.put(KIND_SCHEDULED_TASKS, id, &w.a_task(id, "completed", None));
    w.task("completed");
    assert_eq!(w.minutes(30), Vec::<String>::new());
    assert!(w.github.lock().unwrap().holder.is_some());
}

#[test]
fn a_wait_of_the_jobs_own_that_has_passed_does_not_stop_the_next_one() {
    let w = world();
    w.claims_it();
    let until = to_the_minute(START + 3 * HOUR);
    let own = format!("On branch trams.\nWaiting for #9\nLook again by: {until}");
    w.gh(&["claim", ISSUE, "--as", NAME, "--says", &own], "job")
        .unwrap();
    w.minutes(175);
    w.did("git commit -m x");
    w.minutes(10);
    w.sleeps();
    w.wakes_at(START + 9 * HOUR);
    w.minutes(300);
    assert!(w.stands());
    let says = w.github.lock().unwrap().says.clone();
    assert!(
        says.starts_with("On branch trams.\n\nWaiting for a date"),
        "{says}"
    );
}

#[test]
fn a_job_that_listens_for_an_event_says_until_when() {
    let w = world();
    w.claims_it();
    w.sleeps();
    let id = "watch-1700000000001-aaaa";
    w.put(KIND_SCHEDULED_TASKS, id, &w.a_task(id, TASK_WATCHING, None));
    let watch = json!({
        "job_id": "", "command": "", "cwd": "/", "wake_on": "event", "pattern": "x",
        "expires_at_ms": START + 9 * HOUR, "max_wakes": 1, "done": false,
    });
    w.put(KIND_JOB_MONITORS, id, &watch);
    w.minutes(500);
    assert!(w.stands());
}

#[test]
fn what_the_job_says_while_it_is_looked_up_is_not_overwritten() {
    let w = world();
    w.claims_it();
    w.sleeps();
    w.wakes_at(START + 8 * HOUR);
    w.minutes(70);
    w.wakes();
    w.did("git commit -m x");
    *w.now.lock().unwrap() += MINUTE;
    let now_ms = *w.now.lock().unwrap();
    let own = format!(
        "Waiting for #9\nLook again by: {}",
        to_the_minute(START + 20 * HOUR)
    );
    let gh = |args: &[&str], _: &Path| {
        if args.contains(&"--says") && !w.github.lock().unwrap().says.contains("#9") {
            w.gh(&["claim", ISSUE, "--as", NAME, "--says", &own], "job")?;
        }
        w.gh(args, "daemon")
    };
    let errors = pass(&w.arc, w.dir.path(), &|| now_ms, &gh);
    assert!(errors.is_empty(), "{errors:?}");
    assert_eq!(w.github.lock().unwrap().says, own);
}

#[test]
fn a_job_is_told_when_its_issue_was_freed() {
    let w = world();
    w.claims_it();
    w.github.lock().unwrap().holder = None;
    w.did("git commit -m x");
    *w.now.lock().unwrap() += HOUR;
    w.did("git commit -m y");
    assert_eq!(w.minutes(60), Vec::<String>::new());
    assert!(
        w.told()
            .contains("nobody has https://github.com/o/r/issues/7")
    );
}

#[test]
fn a_job_that_pushed_and_ended_lets_go_soon() {
    let w = world();
    w.claims_it();
    w.minutes(60);
    w.did("./land.sh");
    w.github.lock().unwrap().active_ms = *w.now.lock().unwrap();
    w.minutes(6);
    w.task("completed");
    w.job(json!({"ended": {"text": "Done."}}));
    assert_eq!(w.minutes(12).len(), 1);
}

#[test]
fn a_job_that_has_ended_or_was_cancelled_lets_go() {
    for status in ["completed", "failed", "cancelled"] {
        let w = world();
        w.claims_it();
        w.minutes(5);
        w.task(status);
        w.job(json!({"ended": {"text": "Done."}}));
        // Whoever asked may have it go on.
        assert_eq!(w.minutes(9), Vec::<String>::new());
        let ran = w.minutes(5);
        assert_eq!(ran, [format!("release {ISSUE} {LEFT} --as {NAME}")]);
        assert_eq!(w.minutes(60), Vec::<String>::new(), "{status}");
        // It is told to go on after all, and hears that it has to claim the issue again.
        w.task("running");
        assert!(w.told().contains("was released when you had finished"));
    }
}

#[test]
fn a_job_that_goes_on_soon_after_it_ended_keeps_its_claim() {
    let w = world();
    w.claims_it();
    w.task("completed");
    w.job(json!({"ended": {"text": "Half of it is done."}}));
    w.minutes(8);
    w.task("running");
    w.did("git commit -m x");
    assert_eq!(w.minutes(56), Vec::<String>::new());
    assert!(w.stands());
}

#[test]
fn a_job_whose_turn_has_just_ended_is_not_over_while_its_watch_runs() {
    let w = world();
    w.claims_it();
    w.task("completed");
    w.job(json!({"ended": {"text": "I wait."}}));
    w.watches("cargo test > out.txt");
    assert_eq!(w.minutes(30), Vec::<String>::new());
}

#[test]
fn a_claim_in_another_workers_name_is_neither_renewed_nor_released() {
    let w = world();
    let claim = |w: &World| {
        w.gh(&["claim", ISSUE, "--as", "builder-5"], "job").unwrap();
    };
    claim(&w);
    for _ in 0..12 {
        w.did("cat notes.txt");
        assert_eq!(w.minutes(10), Vec::<String>::new());
    }
    // It is asked once whose it is, and says so by renewing it.
    let told = w.told();
    assert!(told.contains("in the name builder-5"), "{told}");
    let shows = [Message::user_text(told)];
    assert!(news(&w.arc, ID, &shows).is_empty());
    w.gh(&["claim", ISSUE, "--as", "builder-5", "--renew"], "job")
        .unwrap();
    w.minutes(60);
    w.did("git commit -m x");
    assert_eq!(w.minutes(10).len(), 1);

    // The job that made it ends, and its worker goes on.
    let w = world();
    claim(&w);
    w.minutes(5);
    w.task("completed");
    w.job(json!({"ended": {"text": "Handed on."}}));
    assert_eq!(w.minutes(60), Vec::<String>::new());
    assert!(w.github.lock().unwrap().holder.is_some());
}

#[test]
fn a_claim_that_another_session_renewed_is_left_to_it() {
    let w = world();
    w.claims_it();
    w.minutes(30);
    w.github.lock().unwrap().link = "https://github.com/o/r/commit/theirs".into();
    w.did("cat notes.txt");
    assert_eq!(w.minutes(60), Vec::<String>::new());
    w.task("completed");
    w.job(json!({"ended": {"text": "Done."}}));
    assert_eq!(w.minutes(60), Vec::<String>::new());
    assert_eq!(w.told(), "");
}

#[test]
fn the_next_job_on_the_same_work_keeps_the_claim_when_the_first_one_ends() {
    let w = world();
    w.claims_it();
    let next = "handoff-1700000000002-0a1b2c3d";
    let job = json!({"job": format!("Ref {NAME}. Go on."), "began_ms": START, "moved_ms": START});
    w.put(KIND_HAND_OFFS, next, &job);
    let mut task = w.a_task(ID, "running", None);
    task["id"] = json!(next);
    w.put(KIND_SCHEDULED_TASKS, next, &task);
    // It claims too, and hears that it has the issue already.
    w.claims_it();
    let (first, second) = (notes_of(w.dir.path(), ID), notes_of(w.dir.path(), next));
    let notes = std::fs::read_to_string(&first).unwrap();
    let (one, two) = notes.trim_end().split_once('\n').unwrap();
    assert!(two.contains("\theld\t"), "{two}");
    std::fs::write(&first, format!("{one}\n")).unwrap();
    std::fs::write(&second, format!("{two}\n")).unwrap();
    w.task("completed");
    w.job(json!({"ended": {"text": "Done."}}));
    assert_eq!(w.minutes(30), Vec::<String>::new());
    assert!(w.github.lock().unwrap().holder.is_some());
    assert_eq!(notes_in(&second).len(), 1);
}

#[test]
fn what_one_job_renews_stands_for_another_on_the_same_work() {
    let w = world();
    w.claims_it();
    let next = "handoff-1700000000002-0a1b2c3d";
    let moved_ms = START + 64 * MINUTE;
    let job =
        json!({"job": format!("Ref {NAME}. Go on."), "began_ms": START, "moved_ms": moved_ms});
    w.put(KIND_HAND_OFFS, next, &job);
    let mut task = w.a_task(ID, "running", None);
    task["id"] = json!(next);
    w.put(KIND_SCHEDULED_TASKS, next, &task);
    let (first, second) = (notes_of(w.dir.path(), ID), notes_of(w.dir.path(), next));
    std::fs::copy(&first, &second).unwrap();
    w.minutes(64);
    w.did("git commit -m x");
    assert_eq!(w.minutes(30), [RENEW]);
    for id in [ID, next] {
        let kept = open_book(w.dir.path(), id).claims.remove(ISSUE);
        assert!(kept.is_none_or(|kept| kept.over_at.is_none()), "{id}");
    }
}

#[test]
fn a_note_that_is_still_being_written_is_left_for_later() {
    let line = format!("1700000040\tclaimed\t{ISSUE}\t{NAME}\tx\tjob\t\n");
    assert_eq!(claims(&line).len(), 1);
    let half = format!("{line}1700000050\tsays\t{ISSUE}\t{NAME}\tx\tjob\tOn bra");
    assert_eq!(claims(&half)[0].says, "");
}

#[test]
fn a_job_that_lost_its_issue_is_told_and_touches_nothing() {
    let w = world();
    w.claims_it();
    w.github.lock().unwrap().holder = Some("someone-else".into());
    w.did("cat notes.txt");
    w.minutes(60);
    w.did("cat notes.txt");
    assert_eq!(w.minutes(60), Vec::<String>::new());
    let told = w.told();
    assert!(told.contains("someone-else has it since"), "{told}");
    assert!(told.contains("branch of your own"), "{told}");
    // It claims another one, or this one once it is free, and that is looked after again.
    w.github.lock().unwrap().holder = None;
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
    w.github.lock().unwrap().down = true;
    w.minutes(35);
    assert!(w.github.lock().unwrap().ran.len() <= 4);
    w.github.lock().unwrap().down = false;
    assert_eq!(w.minutes(10), [RENEW]);
    assert!(*w.now.lock().unwrap() < START + 2 * HOUR);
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
    for command in [
        "until gh pr view 9 --json state -R o/r | grep MERGED; do sleep 60; done",
        "while sleep 60; do gh api repos/o/r/pulls/9 --jq .merged; done",
    ] {
        assert_eq!(waits(command.into()).as_deref(), Some(pull), "{command}");
    }
    assert!(same_thing("https://github.com/O/r/issues/9", pull));
}
