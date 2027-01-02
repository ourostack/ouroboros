#![allow(clippy::unwrap_used)]

use super::*;
use crate::person::Scripted;
use std::cell::RefCell;

/// An agent called `ada`, and stand-ins for the commands this runs.
struct World {
    home: tempfile::TempDir,
    senses: Value,
    doctor: Value,
    models: Value,
    searches_with: RefCell<Vec<String>>,
    job: bool,
    mac: bool,
    /// What a search service answers.
    search: Result<u16, String>,
    searched: RefCell<Vec<&'static str>>,
    /// Each command that changes something, with what went to its standard input.
    ran: RefCell<Vec<(String, String)>>,
}

impl World {
    fn new() -> Self {
        let home = tempfile::tempdir().unwrap();
        std::fs::create_dir(home.path().join("ada.ouro")).unwrap();
        Self {
            home,
            senses: json!({"senses": []}),
            doctor: json!({"senses": []}),
            models: json!({"lanes": [{"lane": "outward", "provider": "anthropic", "model": "m1",
                "answered_ms": 12, "error": null}]}),
            searches_with: RefCell::default(),
            job: false,
            mac: true,
            search: Ok(200),
            searched: RefCell::default(),
            ran: RefCell::default(),
        }
    }

    /// It has `what` on, and doctor says `found` of it.
    fn with(what: &str, mut found: Value) -> Self {
        found["sense"] = json!(what);
        Self {
            senses: json!({"senses": [{"id": what, "enabled": true}]}),
            doctor: json!({"senses": [found]}),
            ..Self::new()
        }
    }

    fn connect(&self, args: &str, piped: &str, person: &Scripted) -> Result<Answer, Usage> {
        let words: Vec<String> = args.split_whitespace().map(str::to_string).collect();
        let p = parse(&words).map_err(|(usage, _)| usage)?;
        let run = |words: &[&str], given: &str| {
            let mut out = OutcomeBuilder::done(words[0], "did it");
            out.data = Some(match words {
                ["senses"] => self.senses.clone(),
                ["doctor", ..] => self.doctor.clone(),
                ["models", ..] => self.models.clone(),
                ["auth", _, provider, "--check"] => {
                    let has = self.searches_with.borrow();
                    json!({"configured": has.iter().any(|one| one == provider)})
                }
                _ => {
                    let line = (words.join(" "), given.to_string());
                    self.ran.borrow_mut().push(line);
                    if let ["auth", _, provider, _] = words {
                        self.searches_with.borrow_mut().push((*provider).into());
                    }
                    json!({})
                }
            });
            Ok((Box::new(out), "did it".to_string()))
        };
        let search = |service: &Service, _: &str| {
            self.searched.borrow_mut().push(service.name);
            self.search.clone()
        };
        let hands = Hands {
            person,
            run: &run,
            search: &search,
            has_job: &|_| self.job,
            sets_up: self.mac,
        };
        let root = self.home.path().join("ada.ouro");
        match connect(&p, &root, &mut piped.as_bytes(), &hands)? {
            ExecResult::Outcome { outcome, text } => Ok((outcome, text)),
            _ => unreachable!(),
        }
    }

    fn says(&self, args: &str, answers: &[&'static str]) -> String {
        let Ok((_, text)) = self.connect(args, "", &Scripted::who_says(answers)) else {
            unreachable!("{args}")
        };
        text
    }

    /// What was refused without a person there: its code, and the whole line.
    fn refusal(&self, args: &str, piped: &str) -> (String, String) {
        let Ok((outcome, text)) = self.connect(args, piped, &Scripted::default()) else {
            unreachable!("{args}")
        };
        (outcome.error.unwrap().code, text)
    }

    fn ran(&self) -> Vec<(String, String)> {
        self.ran.take()
    }
}

fn ran(line: &str, given: &str) -> Vec<(String, String)> {
    vec![(line.into(), given.into())]
}

#[test]
fn a_search_key_is_tried_before_it_is_saved() {
    let world = World::new();
    let text = world.says("connect search", &["tvly-made-up"]);
    assert!(text.contains("Tavily answered a test search"), "{text}");
    let saved = ran("auth --provider tavily --credential-stdin", "tvly-made-up");
    assert_eq!(world.ran(), saved);

    // A second key, piped in, and the order it then searches in.
    let nobody = Scripted::default();
    let args = "connect web-search --api-key-file /dev/stdin";
    let Ok((outcome, text)) = world.connect(args, "BSA-made-up\n", &nobody) else {
        unreachable!()
    };
    assert_eq!(outcome.data.unwrap()["tested"], true);
    assert!(
        text.contains("a Brave Search key, then a Tavily key"),
        "{text}"
    );
    assert_eq!(world.searched.take(), ["Tavily", "Brave Search"]);
    world.ran();

    for (status, tavily) in [(401, true), (403, true), (422, false)] {
        let world = World {
            search: Ok(status),
            ..World::new()
        };
        let key = if tavily { "tvly-old" } else { "BSA-old" };
        let (code, text) = world.refusal(args, key);
        assert_eq!(code, "key_refused");
        assert!(text.contains(&format!("HTTP {status}")), "{text}");
        assert!(!text.contains(key), "{text}");
        assert!(world.ran().is_empty());
    }
    for search in [Ok(500), Ok(422), Err("ConnectionFailed".to_string())] {
        let world = World {
            search,
            ..World::new()
        };
        let text = world.says("connect search", &["tvly-made-up"]);
        assert!(text.contains("saved without a test"), "{text}");
        assert_eq!(world.ran().len(), 1);
    }
}

#[test]
fn a_key_that_is_not_for_search_is_never_sent() {
    let world = World::new();
    for (key, says) in [
        ("pplx-1", "Perplexity"),
        ("sk-1", "model provider"),
        ("ghp_1", "GitHub token"),
        ("github_pat_1", "GitHub token"),
        ("tvly-1 tvly-2", "isn't one key"),
    ] {
        let (code, text) = world.refusal("connect search --api-key-file /dev/stdin", key);
        assert_eq!(code, "key_refused");
        assert!(text.contains(says) && !text.contains(key), "{text}");
    }
    let (code, _) = world.refusal("connect search --api-key-file /dev/stdin", " \n");
    assert_eq!(code, "credential_error");
    assert!(world.searched.take().is_empty() && world.ran().is_empty());
}

#[test]
fn nobody_to_ask_gets_the_command_that_needs_nobody() {
    let world = World::new();
    for (args, run) in [
        ("connect search", "connect search --api-key-file"),
        ("connect telegram", "connect telegram --api-key-file"),
        ("connect imessage", "connect imessage --api-key-file"),
        (
            "connect teams",
            "connect teams --app-id <id> --tenant <id> --api-key-file",
        ),
        (
            "connect voice",
            "--public-url <https address> --api-key-file",
        ),
        ("connect providers", "auth --bundle"),
    ] {
        let (code, text) = world.refusal(args, "");
        assert_eq!(code, "connect_needs_a_person", "{args}");
        let text = text.replace(
            &format!(" {}", shortest_name(&world.home.path().join("ada.ouro"))),
            "",
        );
        let run = run.replace("auth --bundle", "--provider anthropic --credential-stdin");
        assert!(text.contains(&run), "{args}: {text}");
    }
    assert!(world.ran().is_empty());
}

#[test]
fn each_channel_asks_for_what_it_needs() {
    let world = World::new();
    world.says("connect telegram", &["123:abc"]);
    assert_eq!(world.ran(), ran("senses --connect telegram", "123:abc"));
    world.says(
        "connect bluebubbles --server-url http://localhost:1",
        &["pass"],
    );
    let line = "senses --connect imessage --listen 127.0.0.1:18790 --server-url http://localhost:1";
    assert_eq!(world.ran(), ran(line, "pass"));
    world.says("connect teams", &["app", "org", "secret"]);
    let line = "senses --connect teams --listen 127.0.0.1:18791 --app-id app --allowed-tenant org";
    assert_eq!(world.ran(), ran(line, "secret"));
    world.says("account ensure", &["token", ""]);
    assert_eq!(world.ran(), ran("senses --connect mail", "token"));
    world.says("connect mail", &["token", "ada@example.com example.org"]);
    let line = "senses --connect mail --may-write ada@example.com example.org";
    assert_eq!(world.ran(), ran(line, "token"));
    let twilio = "0123456789abcdef0123456789abcdef";
    world.says(
        "connect voice --port 7",
        &["AC1", "https://a.example", twilio, "sk-1"],
    );
    let line = "senses --connect voice --listen 127.0.0.1:7 --account-sid AC1 --public-url https://a.example";
    let keys = json!({"twilioToken": twilio, "openaiKey": "sk-1"}).to_string();
    assert_eq!(world.ran(), ran(line, &keys));
    // No questions at all.
    world
        .connect("connect a2a", "", &Scripted::default())
        .ok()
        .unwrap();
    let line = format!(
        "senses --connect a2a --listen 127.0.0.1:{}",
        a2a_port("ada")
    );
    assert_eq!(world.ran(), ran(&line, ""));
}

#[test]
fn what_is_not_given_again_stays() {
    let world = World {
        job: true,
        ..World::new()
    };
    let agent =
        json!({"senses": {"teams": {"listen": "127.0.0.1:9"}, "a2a": {"listen": "[::1]:8"}}});
    let root = world.home.path().join("ada.ouro");
    std::fs::write(root.join("agent.json"), agent.to_string()).unwrap();
    let person = Scripted::who_says(&[""]);
    world
        .connect("connect teams --public-url https://a.example", "", &person)
        .ok()
        .unwrap();
    let line = "senses --connect teams --listen 127.0.0.1:9 --public-url https://a.example";
    assert_eq!(world.ran(), ran(line, ""));
    assert!(person.asked.borrow()[0].contains("Press Return to keep"));

    let args = "connect mail --may-write ada@example.com --may-write example.org";
    world.says(args, &["not asked for"]);
    let line = "senses --connect mail --may-write ada@example.com example.org";
    assert_eq!(world.ran(), ran(line, ""));
    world.says("connect a2a --port 5", &["not asked for"]);
    assert_eq!(
        world.ran(),
        ran("senses --connect a2a --listen [::1]:5", "")
    );
    world.says("connect voice --voice marin", &["not asked for"]);
    let line = "senses --connect voice --listen 127.0.0.1:18910 --voice marin";
    assert_eq!(world.ran(), ran(line, "{}"));
}

#[test]
fn neither_of_two_phone_keys_goes_to_the_others_service() {
    let token = "0123456789abcdef0123456789abcdef";
    let world = World::new();
    let line = ["AC1", "https://a.example"];
    for (twilio, openai) in [
        ("sk-1", "azure-key"),
        ("", token),
        (token, "fedcba98765432100123456789abcdef"),
    ] {
        let person = Scripted::who_says(&[line[0], line[1], twilio, openai]);
        let (outcome, text) = world.connect("connect voice", "", &person).ok().unwrap();
        assert_eq!(outcome.error.unwrap().code, "key_refused", "{text}");
        assert!(!text.contains(openai), "{text}");
    }
    assert!(world.ran().is_empty());
}

#[test]
fn a_channel_that_works_is_left_as_it_is() {
    let world = World::with("telegram", json!({"ok": true, "says": "it answers"}));
    let text = world.says("connect telegram", &["not asked for"]);
    assert!(
        text.starts_with("Telegram is set up. it answers."),
        "{text}"
    );
    assert!(text.contains("To give it another bot, run"), "{text}");
    let away = json!({"ok": true, "says": "it answers", "runs_on": "attic"});
    let text = World::with("mail", away).says("connect mail", &["not asked for"]);
    assert!(
        text.contains("Runs on attic, so leave it off here"),
        "{text}"
    );
    assert!(!text.contains("may write"), "{text}");
    assert!(world.ran().is_empty());

    // Twilio, not this Mac, says where a number leads.
    let voice = World::with("voice", json!({"ok": true, "says": "it answers"}));
    voice.says("connect voice", &["not asked for"]);
    let line = "senses --connect voice --listen 127.0.0.1:18910";
    assert_eq!(voice.ran(), ran(line, "{}"));
}

#[test]
fn a_channel_that_does_not_work_is_set_up_again_only_by_a_person() {
    let broken = || World {
        job: true,
        ..World::with(
            "telegram",
            json!({"ok": false, "says": "it stopped", "code": "sense_disconnected"}),
        )
    };
    let world = broken();
    let (code, text) = world.refusal("connect telegram", "");
    assert_eq!(code, "connect_not_working");
    assert!(
        text.contains("it stopped") && text.contains("doctor --fix"),
        "{text}"
    );
    assert!(world.ran().is_empty());
    world.says("connect telegram", &["123:abc"]);
    assert_eq!(world.ran(), ran("senses --connect telegram", "123:abc"));

    // Nothing to give, so it needs nobody.
    let found = json!({"ok": false, "says": "it stopped", "code": "other"});
    let world = World {
        job: true,
        ..World::with("a2a", found)
    };
    world
        .connect("connect a2a", "", &Scripted::default())
        .ok()
        .unwrap();
    assert_eq!(world.ran().len(), 1);

    let found = json!({"ok": false, "says": "no", "code": "daemon_not_running"});
    let world = World::with("telegram", found);
    let (_, text) = world.refusal("connect telegram", "");
    assert!(
        text.contains("isn't running here") && text.contains(" up "),
        "{text}"
    );

    // v1 turned it on, and nothing here listens for it yet.
    let world = World {
        job: false,
        ..broken()
    };
    assert_eq!(
        world.refusal("connect telegram", "").0,
        "connect_needs_a_person"
    );
}

#[test]
fn off_a_mac_it_says_who_has_to_run_the_program() {
    let world = World {
        mac: false,
        ..World::new()
    };
    for args in ["connect teams", "connect a2a --port 5"] {
        let (code, text) = world.refusal(args, "");
        assert_eq!(code, "needs_a_mac", "{text}");
        assert!(text.contains("service manager"), "{text}");
    }
    let text = world.says("connect search", &["tvly-1"]);
    assert!(text.contains("uses it from its next search"), "{text}");
}

#[test]
fn the_menu_shows_how_things_are_and_goes_where_the_person_says() {
    let found = json!({"ok": false, "says": "BlueBubbles is closed", "code": "sense_probe_failed",
        "fix": "open BlueBubbles"});
    let world = World {
        job: true,
        ..World::with("imessage", found)
    };
    let nobody = Scripted::default();
    let (outcome, text) = world.connect("connect", "", &nobody).ok().unwrap();
    assert!(
        text.contains("1. Providers: works. outward: anthropic / m1 answered"),
        "{text}"
    );
    assert!(text.contains("2. Web search: not set up."), "{text}");
    let row = "3. iMessage: needs attention. BlueBubbles is closed. To fix it: open BlueBubbles.";
    assert!(text.contains(row), "{text}");
    assert!(text.contains("Next, iMessage: ouro-v2 doctor "), "{text}");
    assert!(text.contains("\nouro-v2 connect telegram "), "{text}");
    let data = outcome.data.unwrap();
    assert_eq!(
        data["connections"].as_array().unwrap().len(),
        CONNECTIONS.len()
    );
    assert_eq!(data["connections"][2]["state"], "needs attention");

    for chosen in ["6", "Telegram"] {
        world.says("connect", &[chosen, "123:abc"]);
        assert_eq!(world.ran(), ran("senses --connect telegram", "123:abc"));
    }
    let person = Scripted::who_says(&["", "not asked for"]);
    let (_, text) = world.connect("connect", "", &person).ok().unwrap();
    assert_eq!(text, "Nothing was changed.");
    for wrong in ["0", "9", "fax"] {
        assert!(
            world
                .connect("connect", "", &Scripted::who_says(&[wrong]))
                .is_err()
        );
    }
    assert!(world.ran().is_empty());
}

#[test]
fn the_menu_says_what_to_do_about_a_model_that_does_not_answer() {
    let lane = |more: Value| {
        let mut models = json!({"lanes": [{"lane": "inner", "provider": "minimax", "model": "m2",
            "answered_ms": null, "error": "HTTP 401", "busy": false}]});
        for (key, value) in more.as_object().unwrap() {
            models[key] = value.clone();
        }
        let world = World {
            models,
            ..World::new()
        };
        world.says("connect", &["", "not asked for"]);
        let person = Scripted::who_says(&["", "not asked for"]);
        world.connect("connect", "", &person).ok().unwrap();
        person.asked.take().remove(0)
    };
    let refused = lane(json!({"providers": [{"provider": "minimax", "error": "HTTP 401"}]}));
    assert!(
        refused.contains("Next, Providers: ouro-v2 connect providers"),
        "{refused}"
    );
    let took_the_key = lane(json!({"providers": [{"provider": "minimax", "error": null}]}));
    assert!(
        took_the_key.contains("Next, Providers: ouro-v2 models --test"),
        "{took_the_key}"
    );
}

#[test]
fn a_provider_is_chosen_by_name_and_its_key_kept_by_auth() {
    let world = World::new();
    let text = world.says("connect providers", &["Anthropic", "sk-ant-1"]);
    assert!(text.contains("models --test"), "{text}");
    let line = "auth --provider anthropic --credential-stdin";
    assert_eq!(world.ran(), ran(line, "sk-ant-1"));
    let text = world.says("connect providers", &["anthropic", "sk-ant-oat01-1"]);
    assert!(text.contains("only for agents on v1"), "{text}");
    world.says("connect providers", &["fax"]);
    world.says("connect providers", &["minimax", ""]);
    assert!(world.ran().is_empty());
}

#[test]
fn a_flag_the_connection_does_not_take_is_refused() {
    let world = World::new();
    for args in [
        "connect telegram --port 5",
        "connect --api-key-file key",
        "connect search --app-id 1",
        "connect fax",
        "connect perplexity",
        "connect workbench",
    ] {
        assert!(
            world.connect(args, "", &Scripted::default()).is_err(),
            "{args}"
        );
    }
    let Err(usage) = world.connect("connect telegram --public-url x", "", &Scripted::default())
    else {
        unreachable!()
    };
    assert!(
        usage.fix.contains("connect teams` or `voice` or `a2a`"),
        "{}",
        usage.fix
    );
}
