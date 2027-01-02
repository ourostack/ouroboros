use super::super::voice::{FALLBACK, Line, OPENAI_ACCOUNT, TWILIO_ACCOUNT, VOICE, rings};
use super::*;
use std::sync::atomic::{AtomicUsize, Ordering};

const SID: &str = "ACaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const AUTH: &str = "t0k-right";
const KEY: &str = "sk-right";
const PUBLIC: &str = "https://voice.example.com";
pub(super) const ANSWER: &str = "https://voice.example.com/incoming";

pub(super) fn line(listen: &str) -> Line<'_> {
    Line {
        account: Some(SID),
        listen,
        public: Some(PUBLIC),
        number: None,
        voice: None,
        speech_model: None,
        realtime_model: None,
    }
}

pub(super) fn both() -> String {
    json!({"twilioToken": AUTH, "openaiKey": KEY}).to_string()
}

pub(super) fn number(last: u8, set: Value) -> Value {
    let mut number = json!({"sid": format!("PN{last}"), "phone_number": format!("+1555000000{last}"),
        "capabilities": {"voice": true}, "voice_url": "", "voice_method": "POST",
        "voice_application_sid": "", "trunk_sid": null});
    for (key, value) in set.as_object().unwrap() {
        number[key] = value.clone();
    }
    number
}

/// Twilio and OpenAI, which take `AUTH` and `KEY`, and the account's numbers.
pub(super) struct Phones {
    numbers: Arc<Mutex<Vec<Value>>>,
    /// What OpenAI was asked to say.
    spoken: Arc<Mutex<Vec<Value>>>,
    /// How often a number was set.
    posts: Arc<AtomicUsize>,
    pub(super) mac: Mac,
}

impl Phones {
    pub(super) fn new(numbers: Vec<Value>) -> Self {
        Self::that(numbers, true)
    }

    /// `takes`: Twilio does what it is told.
    fn that(numbers: Vec<Value>, takes: bool) -> Self {
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let at = format!("http://{}", server.server_addr().to_ip().unwrap());
        let numbers = Arc::new(Mutex::new(numbers));
        let shared = numbers.clone();
        let spoken = Arc::new(Mutex::new(vec![]));
        let said = spoken.clone();
        let posts = Arc::new(AtomicUsize::new(0));
        let posted = posts.clone();
        let http = Http::serve(server, move |server| {
            for mut request in server.incoming_requests() {
                let mut body = String::new();
                request.as_reader().read_to_string(&mut body).unwrap();
                let mut headers = request.headers().iter();
                let who = headers.find(|h| h.field.equiv("Authorization"));
                let who = who
                    .map(|h| h.value.as_str().to_string())
                    .unwrap_or_default();
                use base64::Engine;
                let basic = base64::engine::general_purpose::STANDARD;
                let basic = format!("Basic {}", basic.encode(format!("{SID}:{AUTH}")));
                let path = request.url().to_string();
                let account = format!("/2010-04-01/Accounts/{SID}");
                let mut numbers = shared.lock().unwrap();
                let (status, answer) = match path.strip_prefix(&account) {
                    None if path == "/v1/audio/speech" => {
                        let say: Value = serde_json::from_str(&body).unwrap();
                        said.lock().unwrap().push(say.clone());
                        match who.as_str() {
                            "Bearer sk-no-speech" => (
                                401,
                                json!({"error": {"message": "sk-no-speech lacks a scope"}}),
                            ),
                            "Bearer sk-busy" => (429, json!({})),
                            _ if say["model"] == "gpt-realtime" => (400, json!({})),
                            _ => (200, json!("sound")),
                        }
                    }
                    None if ["Bearer sk-no-speech", "Bearer sk-busy"].contains(&who.as_str()) => {
                        (200, json!({"id": "gpt-realtime"}))
                    }
                    None if who == "Bearer sk-no-model" => (404, json!({})),
                    None if who == "Bearer sk-old" && path != "/v1/models/gpt-realtime" => {
                        (404, json!({}))
                    }
                    None if who == "Bearer sk-old" => (200, json!({"id": "gpt-realtime"})),
                    None if who == format!("Bearer {KEY}") => (200, json!({"id": "gpt-realtime"})),
                    Some(".json") if who == "Basic " => (500, json!({})),
                    Some(".json") if who == basic => (200, json!({"sid": SID})),
                    Some(path) if who == basic && path.contains(".json?") => {
                        (200, json!({"incoming_phone_numbers": *numbers}))
                    }
                    Some(path) if who == basic => {
                        let own = |n: &&mut Value| path.contains(n["sid"].as_str().unwrap());
                        let number = numbers.iter_mut().find(own).unwrap();
                        posted.fetch_add(usize::from(!body.is_empty()), Ordering::SeqCst);
                        for pair in body.split('&').filter(|_| takes && !body.is_empty()) {
                            let (key, value) = pair.split_once('=').unwrap();
                            let key = match key {
                                "VoiceUrl" => "voice_url",
                                "VoiceMethod" => "voice_method",
                                "VoiceApplicationSid" => "voice_application_sid",
                                "TrunkSid" => "trunk_sid",
                                "VoiceFallbackUrl" => "voice_fallback_url",
                                _ => "voice_receive_mode",
                            };
                            let value = value.replace("%3A", ":").replace("%2F", "/");
                            let value = value.replace("%3F", "?").replace("%3D", "=");
                            let value = value.replace("%25", "%");
                            number[key] = json!(value);
                        }
                        (200, number.clone())
                    }
                    _ => (401, json!({"message": format!("{AUTH} no")})),
                };
                drop(numbers);
                let answer = match body.contains("tts-silent") {
                    true => "\0".repeat(4800),
                    false => answer.to_string(),
                };
                let answer = tiny_http::Response::from_string(answer);
                let _ = request.respond(answer.with_status_code(status));
            }
        });
        let mut mac = Mac::new();
        mac.api = at;
        mac.servers.push(http);
        Self {
            numbers,
            spoken,
            posts,
            mac,
        }
    }

    pub(super) fn connect(&self, given: &str, line: &Line) -> (&'static str, String) {
        let (state, said) = self.mac.set_up(&VOICE, |here| {
            let here = Connect {
                asked: line.flags(),
                ..*here
            };
            here.voice(given, line)
        });
        for secret in [AUTH, KEY] {
            assert!(!said.contains(secret), "{said}");
        }
        (state, said)
    }

    pub(super) fn now(&self, at: usize) -> Value {
        self.numbers.lock().unwrap()[at].clone()
    }

    fn posts(&self) -> usize {
        self.posts.load(Ordering::SeqCst)
    }

    fn called(&self, what: &str) -> usize {
        let calls = self.mac.calls.borrow();
        calls.iter().filter(|c| c.contains(what)).count()
    }
}

#[test]
fn a_new_number_ends_answered_by_the_agent() {
    let demo =
        json!({"voice_url": "https://demo.twilio.com/welcome/voice/", "voice_method": "GET"});
    let no_calls = json!({"capabilities": {"voice": false}});
    let phones = Phones::new(vec![number(1, no_calls), number(2, demo)]);
    let listen = free();
    let (state, said) = phones.connect(&both(), &line(&listen));
    assert_eq!(state, "done", "{said}");
    assert!(said.contains("Call +15550000002"), "{said}");
    assert!(said.contains("--provider imessage-handle"), "{said}");
    assert!(!said.contains("before."), "{said}");
    let audio = phones.mac.bundle().join("state/senses/voice/audio");
    assert_eq!(
        phones.mac.job_of("voice"),
        [
            "--agent-id",
            "ada",
            "--listen",
            &listen,
            "--public-base-url",
            PUBLIC,
            "--keychain",
            "ouroboros-v2.ada",
            "--audio-root-dir",
            &audio.to_string_lossy(),
            "--twilio-account-sid",
            SID,
            "--speech-model",
            "gpt-4o-mini-tts",
            "--realtime-model",
            "gpt-realtime-2.1",
            "--talks",
        ]
    );
    assert_eq!(phones.mac.kept(TWILIO_ACCOUNT).as_deref(), Some(AUTH));
    assert_eq!(phones.mac.kept(OPENAI_ACCOUNT).as_deref(), Some(KEY));
    assert_eq!(phones.now(1)["voice_url"], ANSWER);
    assert_eq!(phones.now(1)["voice_method"], "POST");
    assert_eq!(phones.now(1)["voice_fallback_url"], FALLBACK.trim());
    let agent = std::fs::read_to_string(phones.mac.bundle().join("agent.json")).unwrap();
    assert!(agent.contains("\"voice\""), "{agent}");
}

/// A run with nothing new must not restart what may be on a call.
#[test]
fn asking_again_checks_everything_and_restarts_nothing() {
    let phones = Phones::new(vec![number(1, json!({}))]);
    let listen = free();
    let first = Line {
        voice: Some("marin"),
        ..line(&listen)
    };
    assert_eq!(phones.connect(&both(), &first).0, "done");
    let started = phones.called("bootstrap");
    // Someone sent its calls elsewhere since.
    phones.numbers.lock().unwrap()[0]["voice_method"] = json!("GET");
    let again = Line {
        account: None,
        public: None,
        ..line(&listen)
    };
    let (state, said) = phones.connect("", &again);
    assert_eq!(state, "done", "{said}");
    assert_eq!(phones.called("bootstrap"), started);
    assert_eq!(phones.now(0)["voice_method"], "POST");

    let new = json!({"openaiKey": "sk-no-model"}).to_string();
    let (_, said) = phones.connect(&new, &again);
    assert!(said.contains("can't use gpt-realtime"), "{said}");
    assert_eq!(phones.mac.kept(OPENAI_ACCOUNT).as_deref(), Some(KEY));

    // A voice of its own does restart it, once nobody is on the phone.
    let server = tiny_http::Server::http(&*listen).unwrap();
    let _http = Http::serve(server, move |server| {
        for (calls, request) in [1, 0].into_iter().zip(server.incoming_requests()) {
            let answer = json!({"active_calls": calls}).to_string();
            let answer = tiny_http::Response::from_string(answer).with_status_code(503);
            let _ = request.respond(answer);
        }
    });
    let other = Line {
        voice: Some("ash"),
        ..again
    };
    let (_, said) = phones.connect("", &other);
    assert!(said.contains("is on a call"), "{said}");
    assert_eq!(phones.called("bootstrap"), started);
    assert_eq!(phones.connect("", &other).0, "done");
    assert_eq!(phones.called("bootstrap"), started + 1);
    let job = phones.mac.job_of("voice");
    let has = ["--voice", "ash", "--speech-model", "gpt-4o-mini-tts"];
    assert!(job.windows(4).any(|w| w == has), "{job:?}");
}

#[test]
fn a_new_line_whose_key_has_no_speech_model_still_takes_calls() {
    let phones = Phones::new(vec![number(1, json!({}))]);
    let listen = free();
    let keys = |key: &str| json!({"twilioToken": AUTH, "openaiKey": key}).to_string();
    let (state, said) = phones.connect(&keys("sk-busy"), &line(&listen));
    assert_eq!(state, "failed", "{said}");
    assert!(said.contains("HTTP 429"), "{said}");
    phones.mac.untouched();

    let (state, said) = phones.connect(&keys("sk-no-speech"), &line(&listen));
    assert_eq!(state, "done", "{said}");
    for says in [
        "can't use gpt-4o-mini-tts (HTTP 401, <the key> lacks a scope)",
        "`ouro connect voice --agent ada --speech-model gpt-4o-mini-tts`",
    ] {
        assert!(said.contains(says), "{says}: {said}");
    }
    let job = phones.mac.job_of("voice");
    assert!(!job.contains(&"--speech-model".into()), "{job:?}");
    assert_eq!(phones.now(0)["voice_url"], ANSWER);

    // Checking it again asks for no speech and leaves it alone.
    let started = phones.called("bootstrap");
    let asked = phones.spoken.lock().unwrap().len();
    let (state, said) = phones.connect("", &line(&listen));
    assert_eq!(state, "done", "{said}");
    assert!(said.contains("--speech-model gpt-4o-mini-tts"), "{said}");
    assert_eq!(phones.called("bootstrap"), started);
    assert_eq!(phones.spoken.lock().unwrap().len(), asked);
    assert_eq!(phones.mac.job_of("voice"), job);

    // Asked for by name, it has to work.
    let named = Line {
        speech_model: Some("gpt-4o-mini-tts"),
        ..line(&listen)
    };
    let (state, said) = phones.connect("", &named);
    assert_eq!(state, "failed", "{said}");
    assert!(said.contains("nothing was changed"), "{said}");
    assert_eq!(phones.mac.job_of("voice"), job);
    let (state, said) = phones.connect(&keys(KEY), &named);
    assert_eq!(state, "done", "{said}");
    assert!(said.contains("gpt-4o-mini-tts reads its replies"), "{said}");
}

#[test]
fn a_line_keeps_its_speech_model_and_only_takes_a_key_that_can_use_it() {
    let phones = Phones::new(vec![number(1, json!({}))]);
    let listen = free();
    let named = Line {
        voice: Some("ash"),
        speech_model: Some("tts-other"),
        ..line(&listen)
    };
    assert_eq!(phones.connect(&both(), &named).0, "done");
    let said = phones.spoken.lock().unwrap().pop().unwrap();
    assert_eq!(
        (&said["model"], &said["voice"]),
        (&json!("tts-other"), &json!("ash"))
    );
    let job = phones.mac.job_of("voice");
    let started = phones.called("bootstrap");
    let (state, said) = phones.connect("", &line(&listen));
    assert_eq!(state, "done", "{said}");
    assert!(said.contains("tts-other reads its replies"), "{said}");

    let other = json!({"openaiKey": "sk-no-speech"}).to_string();
    let (state, said) = phones.connect(&other, &line(&listen));
    assert_eq!(state, "failed", "{said}");
    assert!(said.contains("won't have tts-other read"), "{said}");
    for (model, says) in [("gpt-realtime", "HTTP 400"), ("tts-silent", "no speech")] {
        let wrong = Line {
            speech_model: Some(model),
            ..line(&listen)
        };
        let (state, said) = phones.connect("", &wrong);
        assert_eq!(state, "failed", "{said}");
        assert!(said.contains(says), "{said}");
    }
    assert_eq!(phones.mac.job_of("voice"), job);
    assert_eq!(phones.called("bootstrap"), started);
    assert_eq!(phones.mac.kept(OPENAI_ACCOUNT).as_deref(), Some(KEY));

    // Such a key is still enough for calls.
    let without = Line {
        speech_model: Some("none"),
        ..line(&listen)
    };
    assert_eq!(phones.connect(&other, &without).0, "done");
    let job = phones.mac.job_of("voice");
    assert!(!job.contains(&"--speech-model".into()), "{job:?}");
}

#[test]
fn only_a_key_that_can_use_it_gets_a_model_that_holds_calls() {
    let phones = Phones::new(vec![number(1, json!({}))]);
    let listen = free();
    let old = json!({"twilioToken": AUTH, "openaiKey": "sk-old"}).to_string();
    let plain = Line {
        speech_model: Some("none"),
        ..line(&listen)
    };
    let named = |model| Line {
        realtime_model: Some(model),
        ..line(&listen)
    };
    let (state, said) = phones.connect(&old, &plain);
    assert_eq!(state, "done", "{said}");
    for says in [
        "can't use gpt-realtime-2.1, so each reply takes seconds",
        "`ouro connect voice --agent ada --realtime-model gpt-realtime-2.1`",
    ] {
        assert!(said.contains(says), "{says}: {said}");
    }
    let job = phones.mac.job_of("voice");
    assert!(!job.contains(&"--talks".into()), "{job:?}");

    // Asked for by name, it has to work.
    for model in ["gpt-realtime-2.1", "../files"] {
        let (state, said) = phones.connect("", &named(model));
        assert_eq!(state, "failed", "{said}");
        assert!(said.contains("nothing was changed"), "{said}");
        assert!(said.contains("--realtime-model none"), "{said}");
    }
    // A line without one stays as it is, also with a key that could.
    assert_eq!(phones.connect(&both(), &line(&listen)).0, "done");
    assert_eq!(phones.mac.job_of("voice"), job);

    let (state, said) = phones.connect("", &named("gpt-realtime-2.1"));
    assert_eq!(state, "done", "{said}");
    assert!(said.contains("gpt-realtime-2.1 can hold a call"), "{said}");
    let talks = ["--realtime-model", "gpt-realtime-2.1", "--talks"].map(String::from);
    assert!(phones.mac.job_of("voice").ends_with(&talks));
    assert_eq!(phones.connect("", &line(&listen)).0, "done");
    assert!(phones.mac.job_of("voice").ends_with(&talks));

    assert_eq!(phones.connect("", &named("none")).0, "done");
    assert_eq!(phones.mac.job_of("voice"), job);
}

#[test]
fn a_model_the_sense_cannot_use_says_how_to_do_without() {
    let phones = Phones::new(vec![number(1, json!({}))]);
    *phones.mac.says.borrow_mut() = vec![broken()];
    let listen = free();
    let (state, said) = phones.connect(&both(), &line(&listen));
    assert_eq!(state, "failed", "{said}");
    assert!(
        said.contains("run `ouro connect voice --agent ada --realtime-model none`"),
        "{said}"
    );
}

#[test]
fn a_line_with_half_of_what_holds_calls_is_someones_own() {
    for cut in [1, 3] {
        let phones = Phones::new(vec![number(1, json!({}))]);
        let listen = free();
        assert_eq!(phones.connect(&both(), &line(&listen)).0, "done");
        let job = phones
            .mac
            .dir
            .path()
            .join("agents/bot.ouro.v2.ada.voice.plist");
        let mut now: Value = serde_json::from_str(&std::fs::read_to_string(&job).unwrap()).unwrap();
        let args = now["ProgramArguments"].as_array_mut().unwrap();
        // `--talks` alone goes first, then the model with its name.
        match cut {
            1 => args.truncate(args.len() - 1),
            _ => drop(args.drain(args.len() - 3..args.len() - 1)),
        }
        std::fs::write(&job, now.to_string()).unwrap();
        let (state, said) = phones.connect("", &line(&listen));
        assert_eq!(state, "failed", "{said}");
        assert!(said.contains("set up by hand"), "{said}");
    }
}

#[test]
fn a_number_that_rings_elsewhere_is_only_taken_when_named() {
    let shop = json!({"voice_url": "https://me:hunter2@shop.example.com/ring?key=hunter2"});
    let app = json!({"voice_application_sid": "AP1", "voice_url": ANSWER,
        "voice_fallback_url": "https://shop.example.com/oops"});
    let trunk = json!({"trunk_sid": "TK1"});
    let phones = Phones::new(vec![number(1, shop), number(2, app), number(3, trunk)]);
    let listen = free();
    let (state, said) = phones.connect(&both(), &line(&listen));
    assert_eq!(state, "failed", "{said}");
    for says in [
        "+15550000001 (rings shop.example.com)",
        "+15550000002 (rings the Twilio application AP1)",
        "+15550000003 (rings the SIP trunk TK1)",
        "--number",
    ] {
        assert!(said.contains(says), "{says}: {said}");
    }
    assert!(!said.contains("hunter2"), "{said}");
    phones.mac.untouched();
    let named = |number| Line {
        number: Some(number),
        ..line(&listen)
    };
    let (_, said) = phones.connect(&both(), &named("+15559999999"));
    assert!(said.contains("no number +15559999999"), "{said}");
    let out: Value = serde_json::from_str(&said).unwrap();
    let fix = out["error"]["fix"].as_str().unwrap();
    assert_eq!(fix.matches("--number").count(), 1, "{fix}");
    assert!(!fix.contains("+1555"), "{fix}");
    assert!(!fix.contains("ouro connect") && !fix.contains('<'), "{fix}");
    assert!(fix.contains("stop ringing"), "{fix}");
    phones.mac.untouched();

    let (state, said) = phones.connect(&both(), &named("+1 (555) 000-0002"));
    assert_eq!(state, "done", "{said}");
    assert!(
        said.contains("It rang the Twilio application AP1 before."),
        "{said}"
    );
    let now = phones.now(1);
    assert_eq!(now["voice_url"], ANSWER);
    assert_eq!(now["voice_application_sid"], "");
    assert_eq!(now["voice_fallback_url"], FALLBACK.trim());
    assert!(
        phones.now(0)["voice_url"]
            .as_str()
            .unwrap()
            .contains("shop")
    );
}

#[test]
fn a_fallback_the_owner_set_stays_and_is_no_reason_to_set_the_number_again() {
    const OWNERS: &str = "https://owner.example.com/oops";
    const V1: &str = "https://old.example.com/incoming";
    for rings in ["", V1] {
        let set = json!({"voice_url": rings, "voice_fallback_url": OWNERS});
        let phones = Phones::new(vec![number(1, set)]);
        let listen = free();
        let given = json!({"twilioToken": AUTH, "openaiKey": KEY, "was": [V1]}).to_string();
        let (state, said) = phones.connect(&given, &line(&listen));
        assert_eq!(state, "done", "{said}");
        assert_eq!(phones.now(0)["voice_url"], ANSWER);
        assert_eq!(phones.now(0)["voice_fallback_url"], OWNERS);
        assert_eq!(phones.posts(), 1);

        let (state, said) = phones.connect("", &line(&listen));
        assert_eq!(state, "done", "{said}");
        assert_eq!(phones.posts(), 1, "{said}");

        let moved = Line {
            public: Some("https://new.example.com"),
            ..line(&listen)
        };
        let (state, said) = phones.connect("", &moved);
        assert_eq!(state, "done", "{said}");
        assert_eq!(phones.posts(), 2);
        assert_eq!(phones.now(0)["voice_fallback_url"], OWNERS);
    }
}

#[test]
fn a_move_from_v1_that_stopped_halfway_still_keeps_the_owners_fallback() {
    const OWNERS: &str = "https://owner.example.com/oops";
    const V1: &str = "https://old.example.com/incoming";
    let set = json!({"voice_url": V1, "voice_fallback_url": OWNERS});
    let mut phones = Phones::new(vec![number(1, set)]);
    let listen = free();
    let given = json!({"twilioToken": AUTH, "openaiKey": KEY, "was": [V1]}).to_string();
    phones.mac.tunnel = false;
    let (state, said) = phones.connect(&given, &line(&listen));
    assert_ne!(state, "done", "{said}");
    assert_eq!(phones.now(0)["voice_url"], V1);
    phones.mac.tunnel = true;
    let (state, said) = phones.connect("", &line(&listen));
    assert_eq!(state, "done", "{said}");
    assert_eq!(phones.now(0)["voice_url"], ANSWER);
    assert_eq!(phones.now(0)["voice_fallback_url"], OWNERS);
}

#[test]
fn a_wrong_number_can_be_replaced_by_the_accounts_free_number() {
    let phones = Phones::new(vec![
        number(1, json!({})),
        number(2, json!({"trunk_sid": "TK2"})),
    ]);
    let listen = free();
    let wrong = Line {
        number: Some("+15559999999"),
        voice: Some("marin"),
        ..line(&listen)
    };
    let port = listen.parse::<SocketAddr>().unwrap().port();
    let (state, said) = phones.connect(&both(), &wrong);
    assert_eq!(state, "failed");
    phones.mac.untouched();
    let out: Value = serde_json::from_str(&said).unwrap();
    let fix = out["error"]["fix"].as_str().unwrap();
    let retry = fix.split('`').nth(1).unwrap();
    assert_eq!(
        retry,
        format!(
            "ouro connect voice --agent ada --account-sid {SID} --public-url {PUBLIC} --port {port} --voice marin --number +15550000001 --api-key-file /dev/stdin"
        )
    );
    let replacement = retry
        .split_once("--number ")
        .unwrap()
        .1
        .split_whitespace()
        .next()
        .unwrap();
    let corrected = Line {
        number: Some(replacement),
        ..wrong
    };
    assert_eq!(phones.connect(&both(), &corrected).0, "done");
    assert_eq!(phones.now(0)["voice_url"], ANSWER);
    assert_eq!(phones.now(1)["trunk_sid"], "TK2");

    *phones.numbers.lock().unwrap() = vec![number(3, json!({}))];
    let (_, said) = phones.connect("", &wrong);
    assert!(said.contains("--number +15550000003`"), "{said}");
    assert!(!said.contains("--api-key-file"), "{said}");
}

#[test]
fn the_caller_chooses_between_runnable_retries_for_free_numbers_only() {
    let phones = Phones::new(vec![
        number(1, json!({})),
        number(2, json!({"trunk_sid": "TK2"})),
        number(
            3,
            json!({"voice_url": "https://demo.twilio.com/welcome/voice/"}),
        ),
        number(4, json!({"capabilities": {"voice": false}})),
    ]);
    let listen = free();
    for number in [Some("+15559999999"), None] {
        let wrong = Line {
            number,
            ..line(&listen)
        };
        let (state, said) = phones.connect(&both(), &wrong);
        assert_eq!(state, "failed");
        let out: Value = serde_json::from_str(&said).unwrap();
        let fix = out["error"]["fix"].as_str().unwrap();
        let commands: Vec<_> = fix.split('`').filter(|s| s.starts_with("ouro ")).collect();
        assert_eq!(commands.len(), 2, "{fix}");
        for (command, choice) in commands.iter().zip(["+15550000001", "+15550000003"]) {
            assert!(
                command.contains(&format!("--number {choice} ")),
                "{command}"
            );
            assert_eq!(command.matches("--number").count(), 1, "{command}");
            assert!(command.ends_with("--api-key-file /dev/stdin"), "{command}");
            assert!(!command.contains(['<', '>']), "{command}");
        }
        phones.mac.untouched();
        assert_eq!(phones.now(0)["voice_url"], "");
        assert_eq!(phones.now(1)["trunk_sid"], "TK2");
        assert!(
            phones.now(2)["voice_url"]
                .as_str()
                .unwrap()
                .starts_with("https://demo.twilio.com/")
        );
    }
}

struct CannotSave(&'static str);

impl KeychainBackend for CannotSave {
    fn get(&self, _: &str, _: &str) -> Result<Option<String>, String> {
        Ok(None)
    }
    fn set(&self, _: &str, _: &str, _: &str) -> Result<(), String> {
        Err(self.0.into())
    }
    fn delete(&self, _: &str, _: &str) -> Result<(), String> {
        unreachable!()
    }
    fn backend_name(&self) -> &'static str {
        "macos-keychain"
    }
}

#[test]
fn a_missing_default_keychain_is_not_a_locked_keychain() {
    use ouro_core::macos_keychain as mac;
    for reason in [mac::NO_DEFAULT, mac::MISSING_FILE, "it is locked"] {
        let phones = Phones::new(vec![number(1, json!({}))]);
        let (state, said) = phones.mac.set_up(&VOICE, |here| {
            let here = Connect {
                keychain: &CannotSave(reason),
                asked: String::new(),
                ..*here
            };
            here.voice(&both(), &line(&free()))
        });
        assert_eq!(state, "failed", "{said}");
        assert!(said.contains(reason), "{said}");
        let locked = reason == "it is locked";
        assert_eq!(said.contains(mac::CHOOSE_DEFAULT), !locked, "{said}");
        assert_eq!(said.contains("unlock the login keychain"), locked, "{said}");
        let out: Value = serde_json::from_str(&said).unwrap();
        if !locked {
            assert_eq!(out["error"]["repair"]["actor"], "human-required");
            assert_eq!(out["error"]["repair"]["action"], mac::CHOOSE_DEFAULT);
        }
        phones.mac.untouched();
        assert_eq!(phones.now(0)["voice_url"], "");
    }
}

#[test]
fn the_number_v1_answered_moves_by_itself() {
    let was = "https://old.example.com/voice/agents/ada/twilio/incoming";
    let shop = json!({"voice_url": "https://shop.example.com/ring"});
    let phones = Phones::new(vec![number(1, shop), number(2, json!({"voice_url": was}))]);
    let given = json!({"twilioToken": AUTH, "openaiKey": KEY, "was": [was]}).to_string();
    let listen = free();
    let (state, said) = phones.connect(&given, &line(&listen));
    assert_eq!(state, "done", "{said}");
    assert_eq!(phones.now(1)["voice_url"], ANSWER);

    // A new tunnel takes the number along too.
    let moved = Line {
        public: Some("https://new.example.com/"),
        ..line(&listen)
    };
    let (state, said) = phones.connect("", &moved);
    assert_eq!(state, "done", "{said}");
    let now = phones.now(1);
    assert_eq!(now["voice_url"], "https://new.example.com/incoming");
}

/// The job already has the new address then, so it can't tell which number was the agent's.
#[test]
fn a_move_that_stopped_halfway_still_knows_its_numbers() {
    let mut phones = Phones::new(vec![
        number(1, json!({})),
        number(2, json!({"voice_url": ANSWER})),
        number(3, json!({"voice_url": ANSWER})),
    ]);
    let listen = free();
    let (state, said) = phones.connect(&both(), &line(&listen));
    assert_eq!(state, "done", "{said}");
    assert!(said.contains("Call +15550000002 or +15550000003"), "{said}");
    let new = "https://new.example.com";
    let moved = Line {
        public: Some(new),
        ..line(&listen)
    };
    phones.mac.tunnel = false;
    let (_, said) = phones.connect("", &moved);
    assert!(
        said.contains("calls to +15550000002 or +15550000003 don't get in"),
        "{said}"
    );
    assert!(said.contains("--public-url"), "{said}");
    phones.mac.tunnel = true;
    let (state, said) = phones.connect("", &moved);
    assert_eq!(state, "done", "{said}");
    assert_eq!(phones.now(0)["voice_url"], "");
    for at in [1, 2] {
        assert_eq!(phones.now(at)["voice_url"], format!("{new}/incoming"));
    }
    let started = phones.called("bootstrap");
    assert_eq!(phones.connect("", &moved).0, "done");
    assert_eq!(phones.called("bootstrap"), started);
}

/// Agents on v1 could share an address, so a number there isn't surely this one's.
#[test]
fn an_address_v1_agents_shared_comes_second() {
    let own = "https://old.example.com/voice/agents/ada/twilio/incoming";
    let shared = "https://old.example.com/voice/twilio/incoming";
    let rings = |last, at: &str| number(last, json!({"voice_url": at}));
    let given = json!({"twilioToken": AUTH, "openaiKey": KEY, "was": [own, shared]}).to_string();
    let both = Phones::new(vec![rings(1, shared), rings(2, own)]);
    let (state, said) = both.connect(&given, &line(&free()));
    assert_eq!(state, "done", "{said}");
    assert_eq!(both.now(0)["voice_url"], shared);
    assert_eq!(both.now(1)["voice_url"], ANSWER);
    let unclear = Phones::new(vec![rings(1, shared), rings(2, shared)]);
    let (_, said) = unclear.connect(&given, &line(&free()));
    assert!(said.contains("isn't clear"), "{said}");
    assert!(said.contains("--number"), "{said}");
    assert!(!said.contains("<one of them>"), "{said}");
    unclear.mac.untouched();
}

/// A mistyped address may be another agent's, whose number must not be taken along later.
#[test]
fn an_address_that_never_led_here_claims_no_number() {
    let theirs = json!({"voice_url": "https://bob.example.com/incoming"});
    let mut phones = Phones::new(vec![
        number(1, theirs),
        number(2, json!({})),
        number(3, json!({})),
    ]);
    phones.mac.tunnel = false;
    let listen = free();
    let wrong = Line {
        public: Some("https://bob.example.com"),
        number: Some("+15550000002"),
        ..line(&listen)
    };
    assert_eq!(phones.connect(&both(), &wrong).0, "failed");
    // Bob sets his line up, with the number that had been picked here.
    let bobs = "https://bob.example.com/incoming";
    phones.numbers.lock().unwrap()[1]["voice_url"] = json!(bobs);
    let (_, said) = phones.connect("", &wrong);
    assert!(said.contains("+15550000002 was left as it is"), "{said}");
    phones.mac.tunnel = true;
    let named = Line {
        number: Some("+15550000003"),
        ..line(&listen)
    };
    let (state, said) = phones.connect("", &named);
    assert_eq!(state, "done", "{said}");
    assert!(phones.now(0)["voice_url"].as_str().unwrap().contains("bob"));
    assert_eq!(phones.now(1)["voice_url"], bobs);
    assert_eq!(phones.now(2)["voice_url"], ANSWER);
}

/// A try with another account in between has only noted that one's numbers.
#[test]
fn a_number_that_rang_the_agent_stays_its_own() {
    let phones = Phones::new(vec![number(1, json!({})), number(2, json!({}))]);
    let listen = free();
    let first = Line {
        number: Some("+15550000001"),
        ..line(&listen)
    };
    assert_eq!(phones.connect(&both(), &first).0, "done");
    let noted = json!({"numbers": {"PN9": ""}, "used": [ANSWER], "accounts": [SID]}).to_string();
    let own = phones.mac.bundle().join("state/senses/voice");
    std::fs::write(own.join("unfinished.json"), noted).unwrap();
    let new = "https://new.example.com";
    let moved = Line {
        public: Some(new),
        ..line(&listen)
    };
    let (state, said) = phones.connect("", &moved);
    assert_eq!(state, "done", "{said}");
    assert_eq!(phones.now(0)["voice_url"], format!("{new}/incoming"));
    assert_eq!(phones.now(1)["voice_url"], "");
}

#[test]
fn numbers_of_the_account_it_leaves_are_said_until_the_move_is_done() {
    let old = "ACbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    let mut phones = Phones::new(vec![number(1, json!({}))]);
    let listen = free();
    assert_eq!(phones.connect(&both(), &line(&listen)).0, "done");
    let job = phones
        .mac
        .dir
        .path()
        .join("agents/bot.ouro.v2.ada.voice.plist");
    let text = std::fs::read_to_string(&job).unwrap();
    std::fs::write(&job, text.replace(SID, old)).unwrap();
    for (tunnel, ends) in [(false, "failed"), (true, "done")] {
        phones.mac.tunnel = tunnel;
        let (state, said) = phones.connect("", &line(&listen));
        assert_eq!(state, ends, "{said}");
        assert!(said.contains(old), "{said}");
    }
    let (_, said) = phones.connect("", &line(&listen));
    assert!(!said.contains(old), "{said}");
}

/// No number of an account leads here before the address is known to.
#[test]
fn an_account_only_tried_lost_no_calls() {
    let other = "ACbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    let mut phones = Phones::new(vec![number(1, json!({}))]);
    let listen = free();
    phones.mac.tunnel = false;
    assert_eq!(phones.connect(&both(), &line(&listen)).0, "failed");
    let agents = phones.mac.dir.path().join("agents");
    let job = agents.join("bot.ouro.v2.ada.voice.plist");
    let text = std::fs::read_to_string(&job).unwrap();
    std::fs::write(&job, text.replace(SID, other)).unwrap();
    phones.mac.tunnel = true;
    let (state, said) = phones.connect("", &line(&listen));
    assert_eq!(state, "done", "{said}");
    assert!(!said.contains(other), "{said}");
}

/// Its job answers at the new address by then, and the numbers still ring the old one.
#[test]
fn a_move_whose_sense_does_not_start_says_which_calls_are_lost() {
    let mut phones = Phones::new(vec![number(1, json!({}))]);
    let listen = free();
    assert_eq!(phones.connect(&both(), &line(&listen)).0, "done");
    let broken = json!({"status": "error", "detail": "Conflict"});
    let broken = json!({"id": "voice", "connected": true, "health": broken});
    phones.mac.says = std::cell::RefCell::new(vec![broken]);
    let moved = Line {
        public: Some("https://new.example.com"),
        ..line(&listen)
    };
    let (state, said) = phones.connect("", &moved);
    assert_eq!(state, "failed", "{said}");
    assert!(
        said.contains("calls to +15550000001 don't get in"),
        "{said}"
    );
    // What was noted stays when it can't be written again.
    let own = phones.mac.bundle().join("state/senses/voice");
    let noted = std::fs::read_to_string(own.join("unfinished.json")).unwrap();
    std::fs::create_dir(own.join("unfinished.json.new")).unwrap();
    let (_, said) = phones.connect("", &moved);
    assert!(said.contains("can't write"), "{said}");
    let now = std::fs::read_to_string(own.join("unfinished.json")).unwrap();
    assert_eq!(now, noted);
}

/// Without the file, running it again would use the old keys, or ask for a terminal.
#[test]
fn keys_that_are_not_saved_yet_have_to_be_given_again() {
    let mut phones = Phones::new(vec![number(1, json!({}))]);
    let listen = free();
    let twilio = std::mem::replace(&mut phones.mac.api, format!("http://{}", free()));
    let (_, said) = phones.connect(&both(), &line(&listen));
    assert!(said.contains("Twilio could not be used"), "{said}");
    assert!(said.contains("--api-key-file"), "{said}");
    phones.mac.untouched();
    phones.mac.api = twilio;
    // v1's keys are for when there are no others.
    let v1 = json!({"twilioToken": AUTH, "openaiKey": KEY, "v1": {"openaiKey": "sk-v1"}});
    let (state, said) = phones.connect(&v1.to_string(), &line(&listen));
    assert_eq!(state, "done", "{said}");
    assert!(said.contains("keys you gave work"), "{said}");
    let v1 = json!({"v1": {"twilioToken": "t-old", "openaiKey": "sk-v1"}}).to_string();
    let loud = Line {
        voice: Some("Marin"),
        ..line(&listen)
    };
    let (state, said) = phones.connect(&v1, &loud);
    assert_eq!(state, "done", "{said}");
    assert!(said.contains("speaks with the voice marin"), "{said}");
    assert!(!said.contains("keys you gave"), "{said}");
    assert_eq!(phones.mac.kept(OPENAI_ACCOUNT).as_deref(), Some(KEY));
}

/// The keychain has the new secret by then, and the sense still runs with the old one.
#[test]
fn a_secret_changed_halfway_still_restarts_the_sense() {
    let phones = Phones::new(vec![number(1, json!({}))]);
    let listen = free();
    assert_eq!(phones.connect(&both(), &line(&listen)).0, "done");
    let service = "ouroboros-v2.ada";
    let keychain = &phones.mac.keychain;
    keychain.set(service, OPENAI_ACCOUNT, "sk-old").unwrap();
    let agent = phones.mac.bundle().join("agent.json");
    let good = std::fs::read_to_string(&agent).unwrap();
    std::fs::write(&agent, "{").unwrap();
    let started = phones.called("bootstrap");
    assert_eq!(phones.connect(&both(), &line(&listen)).0, "failed");
    assert_eq!(phones.mac.kept(OPENAI_ACCOUNT).as_deref(), Some(KEY));
    assert_eq!(phones.called("bootstrap"), started);
    std::fs::write(&agent, good).unwrap();
    assert_eq!(phones.connect("", &line(&listen)).0, "done");
    assert_eq!(phones.called("bootstrap"), started + 1);
}

#[test]
fn what_would_not_answer_calls_changes_nothing() {
    let phones = Phones::new(vec![number(1, json!({}))]);
    let listen = free();
    let new = |token: &str, key: &str| json!({"twilioToken": token, "openaiKey": key}).to_string();
    let good = || line(&listen);
    let all = both();
    let cases = [
        (new("t-wrong", KEY), good(), "does not take this auth token"),
        (new(AUTH, "sk-wrong"), good(), "does not take this API key"),
        (new(AUTH, ""), good(), "there is no OpenAI API key"),
        (String::new(), good(), "there is no Twilio auth token"),
        (
            all.clone(),
            Line {
                account: None,
                ..good()
            },
            "Account SID is missing",
        ),
        (
            all.clone(),
            Line {
                account: Some("AC12"),
                ..good()
            },
            "not a Twilio Account SID",
        ),
        (
            all.clone(),
            Line {
                public: None,
                ..good()
            },
            "is missing",
        ),
        (
            all.clone(),
            Line {
                public: Some("http://127.0.0.1:1"),
                ..good()
            },
            "needs an https",
        ),
        (
            all.clone(),
            Line {
                voice: Some("bob"),
                ..good()
            },
            "no voice called `bob`",
        ),
        (
            all.clone(),
            Line {
                listen: "0.0.0.0:18910",
                ..good()
            },
            "not a port of this Mac",
        ),
    ];
    for (given, line, says) in cases {
        let (state, said) = phones.connect(&given, &line);
        assert_eq!(state, "failed", "{said}");
        assert!(said.contains(says), "{says}: {said}");
        assert!(said.contains("nothing was changed"), "{said}");
        phones.mac.untouched();
    }
    let taken = std::net::TcpListener::bind(&listen).unwrap();
    let (_, said) = phones.connect(&all, &good());
    assert!(said.contains("already uses that port"), "{said}");
    drop(taken);
    let job =
        json!({"ProgramArguments": ["/x/sense-voice", "--public-base-url", format!("{PUBLIC}/")]});
    let other = phones.mac.dir.path().join("agents/bob.plist");
    std::fs::write(other, job.to_string()).unwrap();
    let (_, said) = phones.connect(&all, &good());
    assert!(said.contains("already leads to another agent"), "{said}");
    phones.mac.untouched();
    let none = Phones::new(vec![]);
    let (_, said) = none.connect(&all, &good());
    assert!(said.contains("no number that takes calls"), "{said}");
    none.mac.untouched();
}

#[test]
fn the_number_stays_as_it_is_until_calls_would_get_in() {
    let mut phones = Phones::new(vec![number(1, json!({}))]);
    phones.mac.tunnel = false;
    let listen = free();
    let (state, said) = phones.connect(&both(), &line(&listen));
    assert_eq!(state, "failed", "{said}");
    assert!(said.contains("+15550000001 was left as it is"), "{said}");
    assert!(said.contains("start the tunnel"), "{said}");
    assert_eq!(phones.now(0)["voice_url"], "");
    // Saved keys without a job: `ouro connect voice` would still want them given.
    std::fs::remove_file(
        phones
            .mac
            .dir
            .path()
            .join("agents/bot.ouro.v2.ada.voice.plist"),
    )
    .unwrap();
    phones.mac.api = format!("http://{}", free());
    let (_, said) = phones.connect(&both(), &line(&listen));
    assert!(said.contains("--api-key-file"), "{said}");

    let half = |last| number(last, json!({"voice_url": ANSWER, "voice_method": "GET"}));
    let mut busy = Phones::new(vec![half(1), half(2)]);
    busy.mac.by_launchd = true;
    busy.mac.turns = Cell::new(Some(1));
    let (state, said) = busy.connect(&both(), &line(&free()));
    assert_eq!(state, "queued", "{said}");
    assert!(
        said.contains("+15550000001 or +15550000002 don't"),
        "{said}"
    );
    assert_eq!(busy.now(0)["voice_method"], "GET");

    let stubborn = Phones::that(vec![number(1, json!({"trunk_sid": "TK1"})), half(2)], false);
    let named = free();
    let named = Line {
        number: Some("+15550000001"),
        ..line(&named)
    };
    let (state, said) = stubborn.connect(&both(), &named);
    assert_eq!(state, "failed", "{said}");
    for name in ["+15550000001", "+15550000002"] {
        let says = format!("{name} doesn't lead to it: Twilio kept its old setting");
        assert!(said.contains(&says), "{said}");
    }
    let refused = Phones::that(vec![number(1, json!({}))], false);
    assert_eq!(refused.connect(&both(), &line(&free())).0, "failed");
    let noted = refused
        .mac
        .bundle()
        .join("state/senses/voice/unfinished.json");
    let noted: Value = serde_json::from_str(&std::fs::read_to_string(noted).unwrap()).unwrap();
    assert_eq!(noted["accounts"], json!([]));
    assert!(said.contains("Twilio console"), "{said}");
}

/// Answers each post with what `says` gives for its signature, and calls itself `instance`.
fn web(
    servers: &mut Vec<Http>,
    instance: &'static str,
    says: fn(&str) -> (u16, &'static str),
) -> String {
    let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
    let at = format!("http://{}", server.server_addr().to_ip().unwrap());
    servers.push(Http::serve(server, move |server| {
        for request in server.incoming_requests() {
            let mut headers = request.headers().iter();
            let signature = headers.find(|h| h.field.equiv("X-Twilio-Signature"));
            let signature = signature.map(|h| h.value.as_str().to_string());
            let who = json!({"instance": instance}).to_string();
            let (status, answer) = match request.url() {
                "/health" => (503, who.as_str()),
                _ => says(&signature.unwrap_or_default()),
            };
            let answer = tiny_http::Response::from_string(answer).with_status_code(status);
            let _ = request.respond(answer);
        }
    }));
    at
}

#[test]
fn only_a_sense_with_the_token_proves_an_address() {
    const HANGS_UP: &str = "<Response><Say>no</Say><Hangup/></Response>";
    let checks = |signature: &str| match signature {
        "not Twilio's" => (401, "unauthorized"),
        _ => (200, HANGS_UP),
    };
    let mut servers = vec![];
    let sense = web(&mut servers, "a", checks);
    let at = sense.strip_prefix("http://").unwrap().parse().unwrap();
    assert_eq!(rings(&sense, at, AUTH), Ok(()));
    for (other, says) in [
        (
            web(&mut servers, "b", checks),
            "another agent or another Mac",
        ),
        (
            web(&mut servers, "a", |_| (200, HANGS_UP)),
            "something else answers there",
        ),
        (web(&mut servers, "a", |_| (200, "hello")), "HTTP 200"),
        (
            web(&mut servers, "a", |_| (401, "unauthorized")),
            "HTTP 401",
        ),
        (format!("http://{}", free()), "no connection"),
    ] {
        let why = rings(&other, at, AUTH).unwrap_err();
        assert!(why.contains(says), "{says}: {why}");
    }
}
