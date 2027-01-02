//! What a hatch does with each kind of answer, with stand-ins for the keychain, the model, the
//! daemon and Telegram.

use super::*;
use ouro_core::exec::ManualClock;
use ouro_providers::{FakeResponse, FakeTransport, RecordingSleeper};
use std::cell::{Cell, RefCell};
use std::sync::Arc;

const SECRETS: [&str; 4] = ["sk-secret-1", "77:bot-secret", "gho_made_up", "dev-half"];

/// A computer called `noras-mac`, and everything a hatch did on it.
struct Here {
    home: tempfile::TempDir,
    mac: bool,
    did: RefCell<Vec<String>>,
    /// The step that fails, until it is cleared.
    fails: Cell<&'static str>,
    /// The credential kept from before.
    held: Option<&'static str>,
    /// Whether the keychain won't let go of a credential.
    stuck: Cell<bool>,
    /// What GitHub says once somebody has the code, or None while Ouro has no app there.
    github: Option<Value>,
    /// What was printed while it ran.
    said: RefCell<Vec<u8>>,
}

impl Here {
    fn new() -> Self {
        Self {
            home: tempfile::tempdir().unwrap(),
            mac: true,
            did: RefCell::default(),
            fails: Cell::new(""),
            held: None,
            stuck: Cell::new(false),
            github: None,
            said: RefCell::default(),
        }
    }

    /// Where `ouro-v2` is here: a folder no `PATH` has, with a space in its name.
    fn program(&self) -> PathBuf {
        let name = if cfg!(windows) {
            "ouro-v2.cmd"
        } else {
            "ouro-v2"
        };
        self.home.path().join("Nora's programs").join(name)
    }

    fn step(&self, name: &'static str, said: String) -> bool {
        self.did.borrow_mut().push(said);
        self.fails.get() != name
    }

    fn file(&self) -> String {
        let path = self.home.path().join("answers.json");
        path.to_string_lossy().into_owned()
    }

    fn root(&self) -> PathBuf {
        self.home.path().join("AgentBundles/Juniper.ouro")
    }

    fn text(&self, file: &str) -> String {
        std::fs::read_to_string(self.root().join(file)).unwrap()
    }

    fn json(&self, file: &str) -> Value {
        serde_json::from_str(&self.text(file)).unwrap()
    }

    fn hatch(&self, answers: &Value) -> OutcomeBuilder {
        self.hatch_text(&answers.to_string(), false)
    }

    fn sign_in(&self, answers: &Value) -> OutcomeBuilder {
        self.hatch_text(&answers.to_string(), true)
    }

    fn hatch_text(&self, answers: &str, sign_in_now: bool) -> OutcomeBuilder {
        std::fs::write(self.file(), answers).unwrap();
        self.did.borrow_mut().clear();
        let ran = |name: &'static str, said: String| {
            if self.step(name, said) {
                let mut out = OutcomeBuilder::done("step", "it went well");
                if self.fails.get() == "busy" {
                    out.state = OutcomeState::Queued;
                }
                let startup = match self.fails.get() {
                    "startup" => "Couldn't confirm automatic startup: no systemd.",
                    _ => "",
                };
                out.data = Some(json!({"bot": "@juniper_bot", "startup": startup}));
                return ExecResult::Outcome {
                    outcome: Box::new(out),
                    text: String::new(),
                };
            }
            let fix = match name {
                "telegram" => "run `ouro connect telegram --agent Juniper` again".into(),
                _ => format!("mend {name}"),
            };
            refused(stop("x", format!("{name} broke"), fix))
        };
        let by_code = |show: &dyn Fn(&Code)| {
            self.did.borrow_mut().push("asked for a code".into());
            // Somebody else's setup can go ahead while this one waits on a phone.
            let turn = self.home.path().join("AgentBundles/.hatching.lock");
            if let Ok(turn) = std::fs::File::open(turn) {
                turn.try_lock().unwrap();
            }
            let web = FakeTransport::new();
            let code =
                json!({"device_code": "dev-half", "user_code": "WDJB-MJHT", "expires_in": 900});
            web.push(FakeResponse::json(200, &code));
            web.push(FakeResponse::json(200, self.github.as_ref().unwrap()));
            let clock = Arc::new(ManualClock::new(0));
            let sleeper = RecordingSleeper::advancing(clock.clone());
            sign_in("ouro-app", &web, clock.as_ref(), &sleeper, show)
        };
        let hands = Hands {
            sign_in: self.github.as_ref().map(|_| &by_code as SignIn),
            computer: "noras-mac",
            program: self.program(),
            says: &self.said,
            bundles: self.home.path().join("AgentBundles"),
            account: "nora".into(),
            mac: self.mac,
            keep: &|_, provider, secret| {
                let kept = self.step("keep", format!("kept {provider} {secret}"));
                kept.then_some(()).ok_or_else(|| "keep broke".into())
            },
            held: &|_, _| match self.fails.get() {
                "held" => Err("held broke".into()),
                _ => Ok(self.held.map(|secret| Zeroizing::new(secret.into()))),
            },
            put_back: &|_, provider, before| {
                let was = before.unwrap_or("nothing");
                self.step("put back", format!("put back {provider} {was}")) && !self.stuck.get()
            },
            answers: &|_, switch| {
                let asked = format!("asked {}/{}", switch.provider, switch.model);
                let answered = self.step("answers", asked);
                let failed = |cause, retry_after_ms| SwitchError::TestFailed {
                    lane: LaneName::Inner,
                    error: "the provider's own words".into(),
                    cause,
                    retry_after_ms,
                };
                Err(match self.fails.get() {
                    "busy provider" => failed(Silence::Busy, None),
                    "busy for an hour" => failed(Silence::Busy, Some(3_600_000)),
                    "no network" => failed(Silence::Unreachable, None),
                    "disk full" => SwitchError::Write("no space".into()),
                    _ if answered => return Ok(()),
                    _ => failed(Silence::SignInRefused, None),
                })
            },
            start: &|daemon| {
                if self.fails.get() == "spoilt" {
                    std::fs::write(self.root().join("agent.json"), "{").unwrap();
                }
                ran("start", format!("started {}", daemon.bundle().agent.name))
            },
            telegram: &|_, token| ran("telegram", format!("telegram {token}")),
        };
        let result = hatch(&self.file(), sign_in_now, &hands).unwrap_or_else(refused);
        let ExecResult::Outcome { outcome, text } = result else {
            panic!("a hatch ends in an outcome");
        };
        for secret in SECRETS {
            assert!(!format!("{text}{outcome:?}").contains(secret), "{text}");
        }
        *outcome
    }

    /// Runs a hatch that has to be refused before anything is made.
    fn refuses(&self, answers: &Value) -> AxError {
        let out = self.hatch(answers);
        let error = out.error.unwrap();
        assert!(!self.home.path().join("AgentBundles").exists());
        assert!(self.did.borrow().is_empty());
        AxError {
            code: error.code,
            said: format!("{} Fix: {}", error.problem, error.fix.unwrap()),
        }
    }
}

struct AxError {
    code: String,
    said: String,
}

fn answers() -> Value {
    json!({
        "agentName": "Juniper", "humanName": "Nora Ek", "helpWith": "school emails\nand lunches",
        "manner": "short and warm", "computer": "Noras-Mac.local", "provider": "anthropic",
        "credentials": {"apiKey": "sk-secret-1"},
        "talk": {"on": "telegram", "token": "77:bot-secret", "id": 4242},
    })
}

fn with(change: Value) -> Value {
    let mut all = answers();
    for (key, value) in change.as_object().unwrap() {
        all[key] = value.clone();
    }
    all
}

#[test]
fn the_new_agent_knows_its_person_and_keeps_their_business_private() {
    let here = Here::new();
    let out = here.hatch(&answers());
    assert!(out.error.is_none(), "{out:?}");
    assert!(out.summary.contains("@juniper_bot"), "{}", out.summary);
    assert_eq!(
        *here.did.borrow(),
        [
            "kept anthropic sk-secret-1",
            "asked anthropic/claude-opus-5-5",
            "started Juniper",
            "telegram 77:bot-secret"
        ]
    );
    let friend = here.json("friends/friend-nora-ek.json");
    assert_eq!(friend["trustLevel"], "family");
    let ids: Vec<&str> = friend["externalIds"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|id| id["externalId"].as_str())
        .collect();
    assert_eq!(ids, ["nora", "4242"]);
    let tacit = here.text("psyche/TACIT.md");
    assert!(tacit.contains("> school emails\n> and lunches"), "{tacit}");
    assert!(tacit.contains("> short and warm"), "{tacit}");
    let soul = here.text("psyche/SOUL.md");
    assert!(soul.contains("Who I am is mine to change"), "{soul}");
    // Guests are shown these.
    for open in ["SOUL", "IDENTITY", "LORE", "ASPIRATIONS"] {
        let text = here.text(&format!("psyche/{open}.md"));
        assert!(!text.contains("school emails"), "{open}: {text}");
        assert!(!text.contains("short and warm"), "{open}: {text}");
    }
    let left: Vec<_> = std::fs::read_dir(here.home.path().join("AgentBundles"))
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .filter(|name| name != ".hatching.lock")
        .collect();
    assert_eq!(left, ["Juniper.ouro"]);
}

#[test]
fn a_setup_cut_off_carries_on_from_there() {
    let here = Here::new();
    // Something left by a run that was killed while it wrote.
    let staging = here.home.path().join("AgentBundles/.Juniper.hatching");
    std::fs::create_dir_all(&staging).unwrap();
    std::fs::write(staging.join("agent.json"), "{").unwrap();
    for (step, says) in [
        ("start", "start broke"),
        ("telegram", "it runs, and Telegram isn't connected"),
        ("busy", "Telegram joins once it is done"),
    ] {
        here.fails.set(step);
        let error = here.hatch(&answers()).error.unwrap();
        assert_eq!(error.code, "hatch_unfinished");
        assert!(error.problem.contains(says), "{}", error.problem);
        let fix = error.fix.unwrap();
        assert!(fix.contains("ouro-v2 hatch --answers"), "{fix}");
        assert!(fix.contains("carries on from there"), "{fix}");
        assert!(!fix.contains("ouro connect"), "{fix}");
    }
    // The agent learned something in between, and it isn't made over.
    let lore = here.root().join("psyche/LORE.md");
    std::fs::write(&lore, "We met.").unwrap();
    here.fails.set("");
    let mut moved = answers();
    moved["talk"]["id"] = json!("5353");
    let out = here.hatch(&moved);
    assert!(out.summary.contains("was already made"), "{}", out.summary);
    assert_eq!(out.data.unwrap()["carried_on"], true);
    assert_eq!(here.text("psyche/LORE.md"), "We met.");
    let friend = here.text("friends/friend-nora-ek.json");
    assert!(
        friend.contains("5353") && !friend.contains("4242"),
        "{friend}"
    );

    // Once it got to the end, running it again only sees that it runs.
    let out = here.hatch(&answers());
    assert_eq!(out.data.unwrap()["already_here"], true);
    assert_eq!(*here.did.borrow(), ["started Juniper"]);
    here.fails.set("start");
    let error = here.hatch(&answers()).error.unwrap();
    assert!(error.problem.contains("didn't start"), "{}", error.problem);
    assert_eq!(error.fix.unwrap(), "mend start");
}

#[test]
fn a_restart_the_agent_may_not_come_back_from_is_told() {
    let here = Here::new();
    let trouble = " Couldn't confirm automatic startup: no systemd.";
    here.fails.set("startup");
    let first = here.hatch(&answers()).summary;
    assert!(first.contains(trouble), "{first}");
    let again = here.hatch(&answers()).summary;
    assert!(again.contains("already set up"), "{again}");
    assert!(again.contains(trouble), "{again}");
    here.fails.set("");
    let fine = here.hatch(&answers()).summary;
    assert!(fine.ends_with("Nothing in it was changed."), "{fine}");
}

#[test]
fn a_model_that_doesnt_answer_leaves_nothing_behind() {
    let here = Here::new();
    let wrong = with(json!({"humanName": "Nroa", "helpWith": "scool"}));
    for (step, says, did) in [
        ("held", "held broke", &[][..]),
        (
            "keep",
            "keep broke",
            &["kept anthropic sk-secret-1", "put back anthropic nothing"],
        ),
        (
            "answers",
            "claude-opus-5-5 on `anthropic`",
            &[
                "kept anthropic sk-secret-1",
                "asked anthropic/claude-opus-5-5",
                "put back anthropic nothing",
            ],
        ),
    ] {
        here.fails.set(step);
        let error = here.hatch(&wrong).error.unwrap();
        assert_eq!(error.code, "model_not_ready");
        assert!(error.problem.contains(says), "{}", error.problem);
        assert!(error.fix.unwrap().contains("ouro-v2 hatch --answers"));
        assert_eq!(*here.did.borrow(), did);
        let folder = here.home.path().join("AgentBundles");
        let left = std::fs::read_dir(folder).unwrap();
        let left: Vec<_> = left.map(|e| e.unwrap().file_name()).collect();
        assert_eq!(left, [".hatching.lock"]);
    }
    here.fails.set("");
    let out = here.hatch(&answers());
    assert!(out.error.is_none(), "{out:?}");
    assert!(!out.summary.contains("was already made"));
    assert!(here.text("psyche/TACIT.md").contains("> school emails"));
    assert!(!here.root().join("friends/friend-nroa.json").exists());
}

#[test]
fn what_to_do_about_a_silent_model_fits_why_it_is_silent() {
    let here = Here::new();
    for (why, fix) in [
        ("busy provider", "wait a few minutes, then run"),
        (
            "busy provider",
            "`. If it says the same again, check any `baseUrl`",
        ),
        ("busy for an hour", "wait at least 60 minutes"),
        ("no network", "network connection and any `baseUrl`"),
        ("disk full", "disk has room"),
        ("answers", "credential in the answers file is current"),
    ] {
        here.fails.set(why);
        let error = here.hatch(&answers()).error.unwrap();
        let said = error.fix.unwrap();
        assert!(said.contains(fix), "{why}: {said}");
        assert_eq!(said.contains("can pay"), why == "answers", "{why}: {said}");
        assert!(said.contains("ouro-v2 hatch --answers"), "{why}: {said}");
    }
}

#[test]
fn a_key_kept_from_before_is_put_back() {
    let mut here = Here::new();
    here.held = Some("sk-older");
    here.fails.set("answers");
    let error = here.hatch(&answers()).error.unwrap();
    assert!(!error.problem.contains("still keeps"), "{}", error.problem);
    let did = here.did.borrow().last().cloned();
    assert_eq!(did.unwrap(), "put back anthropic sk-older");
    here.stuck.set(true);
    let error = here.hatch(&answers()).error.unwrap();
    assert!(
        error.problem.contains("still keeps that `anthropic`"),
        "{}",
        error.problem
    );

    here.stuck.set(false);
    here.fails.set("");
    let said = here.hatch(&answers()).summary;
    assert!(said.contains("replaced it"), "{said}");
    let said = Here::new().hatch(&answers()).summary;
    assert!(!said.contains("replaced it"), "{said}");
}

#[test]
fn hatch_turn_releases_with_a_copied_file_retained() {
    let bundles = tempfile::tempdir().unwrap();
    let first = take_turn(bundles.path()).unwrap();
    let copy = first.0.try_clone().unwrap();
    let open = || {
        std::fs::File::options()
            .write(true)
            .open(bundles.path().join(".hatching.lock"))
            .unwrap()
    };
    let observer = open();
    assert!(matches!(
        observer.try_lock(),
        Err(std::fs::TryLockError::WouldBlock)
    ));
    let independent = tempfile::tempdir().unwrap();
    let other = take_turn(independent.path()).unwrap();
    drop(other);
    drop(first);
    observer.try_lock().unwrap();
    drop(copy);
    let contender = open();
    assert!(matches!(
        contender.try_lock(),
        Err(std::fs::TryLockError::WouldBlock)
    ));
    observer.unlock().unwrap();
    // The nonblocking observer proved release before another blocking acquisition.
    let next = take_turn(bundles.path()).unwrap();
    assert!(matches!(
        contender.try_lock(),
        Err(std::fs::TryLockError::WouldBlock)
    ));
    drop(next);
    contender.try_lock().unwrap();
    contender.unlock().unwrap();
}

#[test]
fn a_second_run_at_once_waits_for_the_first() {
    let here = Here::new();
    let bundles = here.home.path().join("AgentBundles");
    let first = take_turn(&bundles).unwrap();
    let (tell, told) = std::sync::mpsc::channel();
    let second = std::thread::spawn(move || {
        let turn = take_turn(&bundles);
        tell.send(turn.is_ok()).unwrap();
    });
    let early = told.recv_timeout(std::time::Duration::from_millis(100));
    assert!(early.is_err());
    drop(first);
    assert!(told.recv().unwrap());
    second.join().unwrap();
}

#[test]
fn no_model_account_says_what_to_get() {
    let here = Here::new();
    for (change, says) in [
        (
            json!({"provider": null, "credentials": null}),
            "name no account",
        ),
        (
            json!({"credentials": null}),
            "no credential for `anthropic`",
        ),
        (
            json!({"provider": "github-copilot"}),
            r#"{"githubToken": "..."}"#,
        ),
    ] {
        let out = here.hatch(&with(change));
        assert!(matches!(out.state, OutcomeState::NeedsHuman));
        let human = out.human.unwrap();
        for account in [
            "platform.claude.com",
            "platform.openai.com",
            "Copilot",
            "MiniMax",
        ] {
            let known = human.reason.to_lowercase();
            assert!(known.contains(&account.to_lowercase()), "{}", human.reason);
        }
        assert!(human.resume.command.contains("ouro-v2 hatch --answers"));
        let said = format!("{} {}", human.reason, human.resume.why);
        assert!(said.contains(says), "{said}");
        assert!(!here.home.path().join("AgentBundles").exists());
    }
}

#[test]
fn nothing_is_installed_where_nobody_asked() {
    let here = Here::new();
    for (computer, says) in [
        (json!("franks-pc"), "chose the computer `franks-pc`"),
        (json!(null), "don't say which computer Nora Ek chose"),
    ] {
        let error = here.refuses(&with(json!({"computer": computer})));
        assert_eq!(error.code, "other_computer");
        assert!(error.said.contains(says), "{}", error.said);
        assert!(error.said.contains("only if they want it here"));
        assert!(error.said.contains("\"computer\": \"noras-mac\""));
    }
}

#[test]
fn a_long_windows_name_is_still_that_computer() {
    let (whole, cut) = ("noras-writing-desktop", "NORAS-WRITING-D");
    assert!(same_computer(whole, cut, true));
    assert!(!same_computer(
        "noras-writing-laptop-2",
        "NORAS-READING-D",
        true
    ));
    assert!(!same_computer(whole, cut, false));
}

#[test]
fn answers_saved_by_powershell_are_read() {
    let text = "{\"humanName\": \"Zo\u{eb}\"}";
    let utf16: Vec<u8> = std::iter::once(0xfeff)
        .chain(text.encode_utf16())
        .flat_map(u16::to_le_bytes)
        .collect();
    let marked = [b"\xef\xbb\xbf".as_slice(), text.as_bytes()].concat();
    for bytes in [text.as_bytes(), &marked, &utf16] {
        assert_eq!(as_text(bytes).unwrap().as_str(), text);
    }
    for bytes in [&utf16[..utf16.len() - 1], b"{\xff}"] {
        let said = as_text(bytes).unwrap_err().to_string();
        assert!(said.contains("save it as UTF-8"), "{said}");
    }
}

#[test]
fn a_wrong_answer_is_named_before_anything_is_made() {
    let here = Here::new();
    for (change, says) in [
        (
            json!({"agentName": " ", "humanName": 7, "helpWith": null}),
            "leave out `humanName` (who they are), `helpWith`",
        ),
        (
            json!({"agentName": "../Juniper"}),
            "can't be an agent's name",
        ),
        (json!({"agentName": "-x"}), "can't be an agent's name"),
        (json!({"apiKey": "sk-secret-1"}), "`apiKey` is not one of"),
        (json!({"provider": "azure"}), "no `azure` provider"),
        (
            json!({"credentials": {"apiKey": "sk-ant-oat01-x"}}),
            "Claude sign-in token",
        ),
        (json!({"talk": {"on": "teams"}}), "Telegram only"),
        (
            json!({"talk": {"on": "telegram", "token": "77:bot-secret", "id": "@nora"}}),
            "`from.id`",
        ),
    ] {
        let error = here.refuses(&with(change));
        assert_eq!(error.code, "answers_wrong");
        assert!(error.said.contains(says), "{}", error.said);
    }
    for (text, says) in [
        ("{\"apiKey\": \"sk-secret-1\"", "not JSON"),
        ("[]", "not a JSON object"),
    ] {
        let error = here.hatch_text(text, false).error.unwrap();
        assert!(error.problem.contains(says), "{}", error.problem);
    }
    let elsewhere = Here {
        mac: false,
        ..Here::new()
    };
    let error = elsewhere.refuses(&answers());
    assert!(error.said.contains("only on a Mac"), "{}", error.said);
}

#[test]
fn an_agent_is_never_made_inside_another() {
    let here = Here::new();
    let folder = here.home.path().join("AgentBundles");
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::write(folder.join("agent.json"), "{}").unwrap();
    let error = here.hatch(&answers()).error.unwrap();
    assert_eq!(error.code, "no_home");
    assert!(!here.root().exists());
}

#[test]
fn somebody_elses_agent_of_that_name_is_left_alone() {
    let here = Here::new();
    here.hatch(&answers());
    let error = here
        .hatch(&with(json!({"humanName": "Kit"})))
        .error
        .unwrap();
    assert_eq!(error.code, "bundle_exists");
    std::fs::remove_file(here.root().join(MARKER)).unwrap();
    let error = here.hatch(&answers()).error.unwrap();
    assert_eq!(error.code, "bundle_exists");
    assert!(here.did.borrow().is_empty());
}

#[test]
fn a_folder_that_cant_be_made_leaves_no_agent() {
    let here = Here::new();
    std::fs::write(here.home.path().join("AgentBundles"), "a file").unwrap();
    let error = here.hatch(&answers()).error.unwrap();
    assert_eq!(error.code, "bundle_not_made");
}

#[test]
fn a_record_of_the_person_that_cant_be_read_is_said() {
    let here = Here::new();
    here.fails.set("start");
    here.hatch(&answers());
    here.fails.set("");
    let record = here.root().join("friends/friend-nora-ek.json");
    for text in ["{", "{}"] {
        std::fs::write(&record, text).unwrap();
        let error = here.hatch(&answers()).error.unwrap();
        assert!(
            error.problem.contains("friend-nora-ek"),
            "{}",
            error.problem
        );
    }
}

#[test]
fn copilot_takes_a_token_with_or_without_its_address() {
    for (credentials, kept) in [
        (json!({"githubToken": "gho_1"}), "kept github-copilot gho_1"),
        (
            json!({"githubToken": "gho_1", "baseUrl": "https://api.example.com"}),
            r#"kept github-copilot {"baseUrl":"https://api.example.com","githubToken":"gho_1"}"#,
        ),
    ] {
        let here = Here::new();
        let given = with(json!({
            "provider": "github-copilot", "model": "m-2", "credentials": credentials,
            "talk": null, "manner": null, "humanName": "李",
        }));
        let out = here.hatch(&given);
        assert!(out.error.is_none(), "{out:?}");
        assert!(out.summary.contains("ouro-v2 chat --agent Juniper"));
        let did = here.did.borrow();
        assert_eq!(
            did[..2],
            [kept.to_string(), "asked github-copilot/m-2".into()]
        );
        assert!(here.root().join("friends/friend-friend.json").exists());
        assert!(here.text("psyche/TACIT.md").contains("hasn't said how"));
    }
}

fn by_code() -> Value {
    with(json!({"provider": "github-copilot", "credentials": null, "talk": null}))
}

#[test]
fn a_code_typed_on_a_phone_gives_the_new_agent_copilot() {
    let mut here = Here::new();
    here.github = Some(json!({"access_token": "gho_made_up"}));
    // First it says how, and asks GitHub for nothing.
    let how = here.hatch(&by_code());
    assert!(matches!(how.state, OutcomeState::NeedsHuman));
    let reason = how.human.unwrap().reason;
    assert!(reason.contains("ten times before"), "{reason}");
    assert!(here.did.borrow().is_empty());
    assert!(!here.home.path().join("AgentBundles").exists());
    let watch = &how.data.unwrap()["watch"];
    assert!(
        watch["command"]
            .as_str()
            .unwrap()
            .contains("--sign-in --json")
    );
    let out = here.sign_in(&by_code());
    assert!(out.error.is_none(), "{out:?}");
    // The clock in this test starts at 0, and the code lasts 900 seconds.
    let line = String::from_utf8(here.said.take()).unwrap();
    assert_eq!(line.lines().count(), 1, "{line}");
    let ends = format!("until {}", clock_time(900_000));
    for says in ["WDJB-MJHT", &ends, "ten times before"] {
        assert!(line.contains(says), "{line}");
    }
    let pattern = watch["match"].as_str().unwrap().replace('\\', "");
    assert!(line.contains(&pattern), "{pattern}");
    assert_eq!(
        here.did.borrow()[..3],
        [
            "asked for a code",
            "kept github-copilot gho_made_up",
            "asked github-copilot/claude-opus-5.5",
        ]
    );
    // The agent is made, so running it again asks nobody for another code.
    let again = here.sign_in(&by_code());
    assert_eq!(again.data.unwrap()["already_here"], true);
    assert_eq!(*here.did.borrow(), ["started Juniper"]);

    // One made on another account hears how to give it this one before the switch.
    let mut other = Here::new();
    other.hatch(&with(json!({})));
    other.github = Some(json!({"access_token": "gho_made_up"}));
    let said = other.hatch(&by_code()).summary;
    let keep = "auth --agent Juniper --provider github-copilot --credential-stdin";
    assert!(said.contains(keep), "{said}");
    let now = other.sign_in(&by_code()).summary;
    assert!(now.contains(keep), "{now}");
}

#[test]
fn a_sign_in_that_ends_without_a_yes_leaves_nothing_behind() {
    for (github, says) in [
        (
            json!({"error": "expired_token"}),
            "the code ended before a yes",
        ),
        (json!({"error": "access_denied"}), "Nora Ek said no"),
        (
            json!({"access_token": "gho_made_up", "expires_in": 28800}),
            "ends within hours",
        ),
        (
            json!({"error": "device_flow_disabled"}),
            "device_flow_disabled",
        ),
    ] {
        let mut here = Here::new();
        here.held = Some("from-before");
        here.github = Some(github);
        let call = here.hatch(&by_code()).data;
        let ended = here.sign_in(&by_code());
        // The next code is one an agent gets to see. A new one can't mend a sign-in that ends soon.
        let another = says != "ends within hours";
        assert_eq!(ended.data, call.filter(|_| another), "{says}");
        let error = ended.error.unwrap();
        assert_eq!(error.code, "sign_in_ended");
        assert!(error.problem.contains(says), "{}", error.problem);
        let fix = error.fix.unwrap();
        assert!(fix.contains("run `ouro-v2 hatch --answers "), "{fix}");
        assert_eq!(fix.contains("`data.watch`"), another, "{fix}");
        assert_eq!(*here.did.borrow(), ["asked for a code"]);
        assert!(!here.home.path().join("AgentBundles").exists());
    }
}

#[test]
fn a_github_account_without_copilot_keeps_the_sign_in_from_before() {
    let mut here = Here::new();
    here.held = Some("from-before");
    here.github = Some(json!({"access_token": "gho_made_up"}));
    here.fails.set("answers");
    let call = here.hatch(&by_code()).data;
    let ended = here.sign_in(&by_code());
    assert_eq!(ended.data, call);
    let error = ended.error.unwrap();
    assert_eq!(error.code, "model_not_ready");
    let fix = error.fix.unwrap();
    for says in [
        "has Copilot",
        "--sign-in`",
        "types a new code",
        "`data.watch`",
    ] {
        assert!(fix.contains(says), "{fix}");
    }
    assert_eq!(
        here.did.borrow().last().unwrap(),
        "put back github-copilot from-before"
    );
    assert!(!here.root().exists());
}

#[test]
fn a_code_is_offered_only_while_ouro_can_ask_for_one() {
    let mut here = Here::new();
    let no_account = with(json!({"provider": null, "credentials": null}));
    for (github, offers) in [(None, false), (Some(json!({})), true)] {
        here.github = github;
        let human = here.hatch(&no_account).human.unwrap();
        assert_eq!(human.reason.contains("typing a code"), offers);
        assert_eq!(human.reason.contains("gh auth token"), !offers);
    }
    here.github = None;
    let human = here.sign_in(&by_code()).human.unwrap();
    for says in ["gh auth token", "`--sign-in` can't get a code yet"] {
        assert!(human.reason.contains(says), "{}", human.reason);
    }
}

#[test]
fn asking_for_a_code_the_answers_have_no_use_for_makes_nothing() {
    let mut here = Here::new();
    here.github = Some(json!({"access_token": "gho_made_up"}));
    let own = json!({"provider": "github-copilot", "credentials": {"githubToken": "sk-secret-1"}});
    for answers in [with(json!({})), with(own)] {
        let error = here.sign_in(&answers).error.unwrap();
        assert!(error.problem.contains("--sign-in"), "{}", error.problem);
        assert!(here.did.borrow().is_empty() && !here.root().exists());
    }
}

/// The skill is what an agent reads before anybody chooses, so it says what Copilot takes today.
#[test]
fn the_skill_says_what_copilot_takes() {
    let skill = include_str!("../../ouro-hands/skills/set-up-an-agent/SKILL.md");
    assert_eq!(
        ["gh auth token", "githubToken"].map(|old| skill.contains(old)),
        [CLIENT_ID.is_none(); 2],
        "with a client ID, the skill's Copilot line is: a GitHub account that has Copilot; they allow it by typing a code on their phone, so leave `credentials` out"
    );
}

/// Makes the call in `data.watch` with the real `shell` tool of an agent that works in another
/// folder. A stand-in for `ouro-v2` prints a code, waits and ends.
#[test]
fn the_watch_brings_every_code_and_the_end() {
    use ouro_core::Trust;
    use ouro_daemon::{BackgroundScheduler, SchedulerConfig, SyntheticModel, TurnRequest};

    let mut here = Here::new();
    here.github = Some(json!({}));
    let watch = here.hatch(&by_code()).data.unwrap()["watch"].clone();
    let program = here.program();
    let folder = program.parent().unwrap();
    std::fs::create_dir_all(folder).unwrap();
    let line = |code: &str| {
        let code = Code {
            user_code: code.into(),
            ends_ms: 900_000,
        };
        std::fs::write(
            folder.join("line"),
            format!("{}\n", code_line("Nora Ek", &code)),
        )
        .unwrap();
    };
    line("AAAA-1111");
    let script = if cfg!(windows) {
        "@echo off\r\n>\"%~dp0args\" echo %~1 %~2 %~3 %~4 %~5\r\ntype \"%~dp0line\" 1>&2\r\n:wait\r\nif exist \"%~dp0go\" goto done\r\nping -n 2 127.0.0.1 >nul\r\ngoto wait\r\n:done\r\necho all set up\r\n"
    } else {
        "#!/bin/sh\nhere=$(dirname \"$0\")\necho \"$*\" > \"$here/args\"\ncat \"$here/line\" >&2\nwhile [ ! -f \"$here/go\" ]; do sleep 0.1; done\necho all set up\n"
    };
    std::fs::write(&program, script).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    let bundle = here.home.path().join("helper.ouro");
    write_bundle(
        &Answers {
            agent: "helper".into(),
            person: "Ada".into(),
            help_with: "setting up agents".into(),
            manner: None,
            provider: SYNTHETIC_PROVIDER.into(),
            model: "synthetic".into(),
            chose_model: true,
            credential: None,
            by_code: false,
            talk: None,
        },
        &bundle,
        "ada",
    )
    .unwrap();
    let clock = Arc::new(ManualClock::new(
        jiff::Timestamp::now().as_millisecond() as u64
    ));
    let daemon = Arc::new(Daemon::open(&bundle).unwrap().with_clock(clock.clone()));
    let call = |tool: &str, input: &Value| {
        clock.advance(1_000);
        let mut turn = TurnRequest::new("cli", &format!("/tool {tool} {input}"));
        turn.trust = Trust::Family;
        let model = Arc::new(SyntheticModel);
        daemon.run_turn_arc(&turn, model).unwrap();
        let history = bundle.join("state/sessions/cli.history.json");
        let history: Vec<Value> =
            serde_json::from_str(&std::fs::read_to_string(history).unwrap()).unwrap();
        let results = history.iter().rev().filter_map(|m| m["content"].as_array());
        let result = results
            .flatten()
            .find(|block| block["type"] == "tool_result")
            .unwrap();
        assert_ne!(result["is_error"], true, "{result}");
        let said = ouro_core::outside::unmarked(result["content"].as_str().unwrap());
        serde_json::from_str::<Value>(said).unwrap()
    };
    let scheduler = BackgroundScheduler::new(
        Arc::clone(&daemon),
        Arc::new(SyntheticModel),
        SchedulerConfig::default(),
    );
    let id = call("shell", &watch)["watch_id"].clone();
    let id = id.as_str().unwrap();
    let monitor = || {
        let arc = daemon.arc_store().unwrap();
        let kept = arc.get_record(ouro_arc::KIND_JOB_MONITORS, id).unwrap();
        serde_json::from_value::<ouro_arc::JobMonitor>(kept.unwrap().body).unwrap()
    };
    let job = || {
        let jobs = daemon.job_manager().unwrap();
        let job = jobs.status(&monitor().job_id).unwrap();
        (
            job.status == ouro_arc::JobStatus::Running,
            jobs.log_tail(&job, 4_000),
        )
    };
    let wakes = |times: u32| {
        let end = std::time::Instant::now() + std::time::Duration::from_secs(60);
        while monitor().wakes < times {
            assert!(std::time::Instant::now() < end, "wake {times}: {:?}", job());
            clock.advance(1_000);
            scheduler.tick();
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        assert_eq!(monitor().wakes, times);
    };

    // What a woken turn was told, in any session the scheduler ran.
    let woken_by = |says: &str| {
        let mut all = Vec::<String>::new();
        for file in std::fs::read_dir(bundle.join("state/sessions")).unwrap() {
            let path = file.unwrap().path();
            if !path.to_string_lossy().ends_with(".history.json") {
                continue;
            }
            let text = std::fs::read_to_string(path).unwrap();
            let history: Vec<Value> = serde_json::from_str(&text).unwrap();
            all.extend(history.iter().filter(|m| m["role"] == "user").map(|m| {
                match &m["content"] {
                    Value::String(text) => text.clone(),
                    blocks => blocks
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(|b| b["text"].as_str())
                        .collect(),
                }
            }));
        }
        all.into_iter()
            .find(|text| text.contains("Watch: background job") && text.contains(says))
    };
    // The turn runs a little after the wake is counted.
    let told = |says: &str| {
        let end = std::time::Instant::now() + std::time::Duration::from_secs(60);
        loop {
            if let Some(woken) = woken_by(says) {
                return woken;
            }
            assert!(std::time::Instant::now() < end, "no turn was told {says}");
            clock.advance(1_000);
            scheduler.tick();
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
    };
    let ends = clock_time(900_000);

    wakes(1);
    let first = monitor().job_id;
    let (running, said) = job();
    assert!(running && said.contains("AAAA-1111"), "{said}");
    let woken = told("AAAA-1111");
    for says in [
        &ends,
        &first,
        "`job_status`",
        "It keeps watching",
        "running with a code, send Nora Ek",
        "the job has ended or shows no code, send nothing",
    ] {
        assert!(woken.contains(says), "{says}: {woken}");
    }
    let args = std::fs::read_to_string(folder.join("args")).unwrap();
    assert_eq!(
        args.trim(),
        format!("hatch --answers {} --sign-in --json", here.file())
    );
    // Stopped and started again, it has a new code, and still somebody waiting for its answer.
    line("BBBB-2222");
    call("tune_watch", &json!({"id": id, "status": "paused"}));
    assert!(!job().0);
    call("tune_watch", &json!({"id": id, "status": "watching"}));
    // Read only now, the first wake names a job that is over. It says to send nothing then.
    let late = call("job_status", &json!({"job_id": first}));
    assert_ne!(late["status"], "running", "{late}");
    wakes(2);
    let (running, said) = job();
    assert!(running && said.contains("BBBB-2222"), "{said}");
    assert!(!said.contains("AAAA-1111"), "{said}");
    let woken = told("BBBB-2222");
    assert!(
        woken.contains("BBBB-2222") && woken.contains(&ends),
        "{woken}"
    );
    assert!(!woken.contains("AAAA-1111"), "{woken}");
    std::fs::write(folder.join("go"), "").unwrap();
    wakes(3);
    let (running, said) = job();
    assert!(!running && said.contains("all set up"), "{said}");
    let woken = told("The watch is finished");
    for says in [
        "the watch is over",
        "all set up",
        "the watch is finished, no code works any more",
    ] {
        assert!(woken.contains(says), "{says}: {woken}");
    }
    assert_eq!(monitor().ended.unwrap().exit_code, Some(0));
}

#[test]
fn the_reply_names_the_model_the_agent_thinks_with() {
    let told = |here: &Here, change: Value| {
        let out = here.hatch(&with(change));
        assert!(out.error.is_none(), "{:?}", out.error);
        (out.data.unwrap()["model"].clone(), out.summary)
    };
    // Nobody chose one, so they are told which they got.
    let (model, said) = told(&Here::new(), json!({}));
    assert_eq!(model, default_model("anthropic"));
    assert!(
        said.contains("Juniper thinks with claude-opus-5-5 on `anthropic`."),
        "{said}"
    );
    let (_, said) = told(
        &Here::new(),
        json!({"provider": "synthetic", "credentials": null}),
    );
    assert!(
        said.contains("Juniper thinks with synthetic on `synthetic`."),
        "{said}"
    );

    // Made on m-2, and then stuck. The next runs carry on, and then find it here.
    let here = Here::new();
    here.fails.set("start");
    let stuck = here.hatch(&with(json!({"model": "m-2"})));
    assert_eq!(stuck.error.unwrap().code, "hatch_unfinished");
    here.fails.set("");
    let ask_for_another = "models --agent Juniper --lane both --provider anthropic --use m-3";
    let finish = json!({"model": "m-3"});
    for change in [finish.clone(), finish, json!({"model": "m-2"}), json!({})] {
        let other = change["model"] == "m-3";
        let (model, said) = told(&here, change);
        assert_eq!(model, "m-2");
        assert!(
            said.contains("Juniper thinks with m-2 on `anthropic`."),
            "{said}"
        );
        assert_eq!(said.contains(ask_for_another), other, "{said}");
        assert_eq!(said.contains("The answers name"), other, "{said}");
    }
    let (model, said) = told(
        &here,
        json!({"provider": "openai-codex", "model": "m-4", "credentials": {"apiKey": "sk-secret-1"}}),
    );
    assert_eq!(model, "m-2");
    for says in [
        "The answers name m-4 on `openai-codex`. If Nora Ek wants that for everything now, give",
        "--provider openai-codex --use m-4`",
    ] {
        assert!(said.contains(says), "{said}");
    }

    // The same model, spelt another way.
    for same in ["M-2", "vendor/m-2"] {
        let (_, said) = told(&here, json!({"model": same}));
        assert!(!said.contains("The answers"), "{said}");
        assert!(said.ends_with("Nothing in it was changed."), "{said}");
    }
    // `hatch` has a model of its own for each provider, and nobody asked for that one.
    let (_, said) = told(&here, json!({"provider": "openai-codex"}));
    assert!(!said.contains(default_model("openai-codex")), "{said}");
    assert!(said.contains("agree on a model"), "{said}");
    assert!(
        said.contains("--provider openai-codex --use <model>`"),
        "{said}"
    );

    // The offline model takes no key.
    let offline = json!({"provider": "synthetic", "credentials": null});
    let (_, said) = told(&here, offline.clone());
    assert!(said.contains("which it doesn't use"), "{said}");
    assert!(!said.contains("ouro-v2 auth"), "{said}");
    let made = Here::new();
    made.hatch(&with(offline.clone()));
    let next = made.hatch(&with(offline)).next[0].command.clone();
    assert_eq!(next, "ouro-v2 chat --agent Juniper");

    // One lane was moved since. It still has the account in the answers, on the other.
    for (moved, provider, model, says) in [
        (
            "inner",
            "anthropic",
            "m-9",
            "m-2 on `anthropic` when it talks to people, and m-9 on `anthropic` otherwise",
        ),
        (
            "inner",
            "minimax",
            "m-9",
            "m-2 on `anthropic` when it talks to people, and m-9 on `minimax` otherwise",
        ),
        (
            "inner",
            "minimax",
            "m-2",
            "m-2 on `anthropic` when it talks to people, and m-2 on `minimax` otherwise",
        ),
        (
            "outward",
            "minimax",
            "m-9",
            "m-9 on `minimax` when it talks to people, and m-2 on `anthropic` otherwise",
        ),
    ] {
        let here = Here::new();
        here.hatch(&with(json!({"model": "m-2"})));
        let mut agent = here.json("agent.json");
        agent[moved] = json!({"provider": provider, "model": model});
        std::fs::write(here.root().join("agent.json"), agent.to_string()).unwrap();
        let (_, said) = told(&here, json!({}));
        assert!(said.contains(says), "{said}");
        assert!(!said.contains("The answers"), "{said}");
        let (_, said) = told(&here, json!({"model": "m-2"}));
        let run = "for everything now, run `ouro-v2 models --agent Juniper --lane both --provider anthropic --use m-2`";
        assert!(said.contains(says) && said.contains(run), "{said}");
    }
}

#[test]
fn an_agent_whose_settings_break_once_it_runs_is_said_to_be_part_set_up() {
    for change in [json!({}), json!({"talk": null})] {
        let here = Here::new();
        assert!(here.hatch(&with(change.clone())).error.is_none());
        let whole = here.text("agent.json");
        let here = Here::new();
        here.fails.set("spoilt");
        let error = here.hatch(&with(change.clone())).error.unwrap();
        assert_eq!(error.code, "hatch_unfinished");
        // The next run finds it still broken, and says the same.
        here.fails.set("");
        for error in [error, here.hatch(&with(change.clone())).error.unwrap()] {
            let problem = error.problem;
            assert!(
                problem.contains("Juniper is only part set up: "),
                "{problem}"
            );
            let fix = error.fix.unwrap();
            assert!(fix.contains("ouro-v2 hatch --answers"), "{fix}");
            // `doctor` can't open it either.
            assert!(problem.contains("agent.json"), "{problem}");
            assert!(!fix.contains("doctor"), "{fix}");
        }
        std::fs::write(here.root().join("agent.json"), &whole).unwrap();
        assert!(here.hatch(&with(change.clone())).error.is_none());

        for (fails, now) in [("", "{"), ("spoilt", whole.as_str())] {
            here.fails.set(fails);
            std::fs::write(here.root().join("agent.json"), now).unwrap();
            let problem = here.hatch(&with(change.clone())).error.unwrap().problem;
            assert!(
                problem.contains("Juniper is already set up, and "),
                "{problem}"
            );
        }
    }
}

#[test]
fn the_commands_it_gives_keep_the_new_key() {
    let copilot = json!({"githubToken": "sk-secret-1", "baseUrl": "https://copilot.invalid"});
    let key = json!({"apiKey": "sk-secret-1"});
    for (provider, credentials, given) in [
        ("anthropic", &key, "the key"),
        ("openai-codex", &key, "the key"),
        ("minimax", &key, "the key"),
        (
            "github-copilot",
            &json!({"githubToken": "sk-secret-1"}),
            "the key",
        ),
        ("github-copilot", &copilot, "all of `credentials`"),
    ] {
        let here = Here::new();
        let first = if provider == "anthropic" {
            "minimax"
        } else {
            "anthropic"
        };
        here.hatch(&with(json!({"provider": first, "credentials": key})));
        let out = here.hatch(&with(
            json!({"provider": provider, "credentials": credentials, "model": "m-4"}),
        ));
        assert!(
            out.summary
                .contains(&format!("give {given} on standard input"))
        );
        let commands: Vec<&str> = out.summary.split('`').skip(1).step_by(2).collect();
        let started = |with: &str| *commands.iter().find(|c| c.starts_with(with)).unwrap();
        let run = |command: &str| {
            let words = command.split_whitespace().skip(1).map(String::from);
            crate::parse(&words.collect::<Vec<_>>()).unwrap_or_else(|_| panic!("{command}"))
        };
        run(started("ouro-v2 models"));
        for (command, to) in [
            (started("ouro-v2 auth"), provider),
            (out.next[0].command.as_str(), first),
        ] {
            let creds = crate::tests::keychain_only();
            let secret = match given {
                "the key" => "sk-secret-1".to_string(),
                _ => credentials.to_string(),
            };
            let kept = crate::run_auth(
                &run(command),
                &creds,
                &here.root(),
                "Juniper",
                &mut secret.as_bytes(),
            );
            assert!(went_wrong(kept).is_none(), "{command}");
            assert!(creds.status(to, false).configured, "{command}");
        }
    }
}

#[test]
fn every_provider_starts_on_a_model_of_its_own() {
    for provider in OURO_PROVIDERS {
        assert_ne!(default_model(provider), "synthetic", "{provider}");
    }
}
