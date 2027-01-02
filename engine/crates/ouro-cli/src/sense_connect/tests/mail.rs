use super::super::mail::{MAIL, Mail, SERVICE};
use super::*;
use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};

const SERVICE_TOKEN: &str = "t-right";
const PEM: &str = "-----BEGIN PRIVATE KEY-----\nabc\ndef\n-----END PRIVATE KEY-----\n";
const ON_ONE_LINE: &str = r"-----BEGIN PRIVATE KEY-----\nabc\ndef\n-----END PRIVATE KEY-----";

/// A mail service that takes `SERVICE_TOKEN` and gives each new key once.
pub(super) struct Service {
    at: String,
    /// What was asked of it, with a change's body.
    asked: Arc<Mutex<Vec<String>>>,
    /// The number of the mailbox's key; 0 before there is a mailbox.
    key: Arc<Mutex<u32>>,
    _http: Http,
}

impl Service {
    pub(super) fn new() -> Self {
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let at = format!("http://{}", server.server_addr().to_ip().unwrap());
        let asked = Arc::new(Mutex::new(vec![]));
        let key = Arc::new(Mutex::new(0));
        let (heard, now) = (asked.clone(), key.clone());
        let http = Http::serve(server, move |server| {
            for mut request in server.incoming_requests() {
                let mut body = String::new();
                request.as_reader().read_to_string(&mut body).unwrap();
                let path = request.url().to_string();
                heard.lock().unwrap().push(format!("{path} {body}"));
                let mut headers = request.headers().iter();
                let bearer = headers.find(|h| h.field.equiv("Authorization"));
                let bearer = bearer.map(|h| h.value.as_str().to_string());
                let bearer = bearer.unwrap_or_default();
                let mut key = now.lock().unwrap();
                let mailbox = |key: u32, new: bool| {
                    let new = match new {
                        true => json!({format!("mail_k{key}"): PEM}),
                        false => json!({}),
                    };
                    json!({"ok": true, "mailboxAddress": "ada@ouro.bot",
                        "mailbox": {"keyId": format!("mail_k{key}")}, "generatedPrivateKeys": new})
                };
                let (status, answer) = match (path.as_str(), bearer.as_str()) {
                    (_, "Bearer t-moved") => (302, json!({})),
                    (_, "Bearer t-odd") => (200, json!({"status": 200})),
                    (_, "Bearer t-down") => (500, json!({"ok": false, "error": "t-down broke"})),
                    (_, bearer) if bearer != format!("Bearer {SERVICE_TOKEN}") => {
                        (401, json!({"ok": false, "error": "unauthorized"}))
                    }
                    ("/v1/mail/ada/messages", _) => (200, json!({"ok": true, "messages": []})),
                    ("/v1/mailboxes/ensure", _) => {
                        let new = *key == 0;
                        *key = (*key).max(1);
                        (200, mailbox(*key, new))
                    }
                    ("/v1/mailboxes/rotate-keys", _) => {
                        *key += 1;
                        (200, mailbox(*key, true))
                    }
                    _ => (404, json!({"ok": false, "error": "not found"})),
                };
                let answer = tiny_http::Response::from_string(answer.to_string());
                let elsewhere = tiny_http::Header::from_bytes("Location", "/elsewhere").unwrap();
                let answer = answer.with_status_code(status).with_header(elsewhere);
                let _ = request.respond(answer);
            }
        });
        Self {
            at,
            asked,
            key,
            _http: http,
        }
    }

    pub(super) fn mac(&self) -> Mac {
        let mut mac = Mac::new();
        mac.api = self.at.clone();
        mac
    }

    fn account(&self) -> String {
        format!("senses/mail@{}", self.at.replace("http://", ""))
    }

    pub(super) fn asked_for(&self, what: &str) -> bool {
        let asked = self.asked.lock().unwrap();
        asked.iter().any(|a| a.contains(what))
    }
}

fn at(listen: &str) -> Mail<'_> {
    Mail {
        listen: Some(listen),
        server: None,
        may_write: None,
        rotate: false,
    }
}

impl Mac {
    fn mail(&self, given: &str, mail: &Mail) -> (&'static str, String) {
        let (state, said) = self.set_up(&MAIL, |here| here.mail(given, mail));
        for secret in [SERVICE_TOKEN, "t-down", "BEGIN PRIVATE"] {
            assert!(!said.contains(secret), "{said}");
        }
        (state, said)
    }

    pub(super) fn kept(&self, account: &str) -> Option<String> {
        self.keychain.get("ouroboros-v2.ada", account).unwrap()
    }

    pub(super) fn may_write(&self) -> Value {
        let file = self.bundle().join("state/senses/mail/may-write.json");
        serde_json::from_str(&std::fs::read_to_string(file).unwrap()).unwrap()
    }
}

#[test]
fn an_agent_gets_a_mailbox_it_alone_can_open() {
    let service = Service::new();
    let mac = service.mac();
    let listen = free();
    let (state, said) = mac.mail(SERVICE_TOKEN, &at(&listen));
    assert_eq!(state, "done", "{said}");
    assert!(said.contains("ada@ouro.bot"), "{said}");
    assert!(said.contains("writes to nobody;"), "{said}");
    assert!(
        said.contains("Mail from a new address waits, yours and your friends' included, until `ada` lets it in: ask for that in `ouro chat ada`."),
        "{said}"
    );
    assert_eq!(mac.kept(&service.account()).as_deref(), Some(SERVICE_TOKEN));
    let key = mac.kept("senses/mail-key/mail_k1");
    assert_eq!(key.as_deref(), Some(ON_ONE_LINE));
    let policy = mac.bundle().join("state/senses/mail/may-write.json");
    assert_eq!(
        mac.job_of("mail"),
        [
            "--agent-id",
            "ada",
            "--mailbox",
            "ada@ouro.bot",
            "--work-substrate-url",
            &service.at,
            "--keychain",
            "ouroboros-v2.ada",
            "--private-key-id",
            "mail_k1",
            "--autonomy-policy-file",
            &policy.to_string_lossy(),
            "--health-listen",
            &listen,
        ]
    );
    let agent = std::fs::read_to_string(mac.bundle().join("agent.json")).unwrap();
    let agent: Value = serde_json::from_str(&agent).unwrap();
    assert_eq!(
        agent["senses"],
        json!({"mail": {"enabled": true, "health_listen": listen}})
    );
    let policy = mac.may_write();
    assert_eq!(policy["enabled"], true);
    assert_eq!(policy["allowedRecipients"], json!([]));
}

#[test]
fn who_it_may_write_to_only_changes_when_that_is_asked() {
    let service = Service::new();
    let mac = service.mac();
    let listen = free();
    let asks = |who| Mail {
        may_write: Some(who),
        ..at(&listen)
    };
    let (state, said) = mac.mail(
        SERVICE_TOKEN,
        &asks("Sam@Example.com, @friends.org other.net"),
    );
    assert_eq!(state, "done", "{said}");
    assert!(
        said.contains("only to sam@example.com, anyone at friends.org, anyone at other.net"),
        "{said}"
    );
    let policy = mac.may_write();
    assert_eq!(policy["allowedRecipients"], json!(["sam@example.com"]));
    assert_eq!(
        policy["allowedDomains"],
        json!(["friends.org", "other.net"])
    );

    // The token it has, and the list it has.
    let (state, said) = mac.mail("", &at(&listen));
    assert_eq!(state, "done", "{said}");
    assert_eq!(mac.may_write(), policy);
    let job = mac.job_of("mail");
    assert_eq!(job.iter().filter(|o| *o == "mail_k1").count(), 1);

    assert_eq!(mac.mail("", &asks("nobody")).0, "done");
    assert_eq!(mac.may_write()["allowedRecipients"], json!([]));
    assert_eq!(mac.may_write()["allowedDomains"], json!([]));

    for bad in [
        "",
        " , ",
        "sam",
        "sam@",
        "c@d@e.com",
        "x..com",
        "s(m@example.com",
    ] {
        let (state, said) = mac.mail("", &asks(bad));
        assert_eq!(state, "failed", "{bad}");
        assert!(said.contains("neither an address nor a domain"), "{said}");
    }

    let file = mac.bundle().join("state/senses/mail/may-write.json");
    std::fs::write(&file, "{").unwrap();
    let (state, said) = mac.mail("", &at(&listen));
    assert_eq!(state, "failed");
    assert!(
        said.contains("can't be read; nothing was changed"),
        "{said}"
    );
    assert_eq!(mac.mail("", &asks("example.com")).0, "done");
    assert_eq!(mac.may_write()["allowedDomains"], json!(["example.com"]));
}

#[test]
fn v1s_mail_moves_with_every_key_and_its_rules() {
    let service = Service::new();
    *service.key.lock().unwrap() = 2;
    let mac = service.mac();
    let from_v1 = json!({
        "v1Token": SERVICE_TOKEN,
        "privateKeys": {"mail_k1": PEM, "mail_k2": PEM},
        "autonomousSendPolicy": {"schemaVersion": 1, "policyId": "p", "agentId": "ada",
            "mailboxAddress": "ada@ouro.bot", "enabled": true, "killSwitch": true,
            "allowedRecipients": ["sam@example.com"], "allowedDomains": [],
            "maxRecipientsPerMessage": 1, "rateLimit": {"maxSends": 1, "windowMs": 5}},
    });
    let (state, said) = mac.mail(&from_v1.to_string(), &at(&free()));
    assert_eq!(state, "done", "{said}");
    assert!(said.contains("nobody while `killSwitch` is on"), "{said}");
    let job = mac.job_of("mail").join(" ");
    assert!(
        job.contains("--private-key-id mail_k1 --private-key-id mail_k2"),
        "{job}"
    );
    assert_eq!(mac.may_write(), from_v1["autonomousSendPolicy"]);
}

#[test]
fn a_mailbox_whose_key_is_elsewhere_gets_a_new_one_only_when_asked() {
    let service = Service::new();
    *service.key.lock().unwrap() = 1;
    let mac = service.mac();
    let listen = free();
    let (state, said) = mac.mail(SERVICE_TOKEN, &at(&listen));
    assert_eq!(state, "failed");
    assert!(said.contains("is not on this Mac"), "{said}");
    assert!(said.contains("--rotate-missing-mail-keys"), "{said}");
    assert!(!service.asked_for("rotate-keys"));
    let agent = std::fs::read_to_string(mac.bundle().join("agent.json")).unwrap();
    assert_eq!(agent, "{\"name\": \"ada\"}");

    let rotate = Mail {
        rotate: true,
        ..at(&listen)
    };
    let (state, said) = mac.mail("", &rotate);
    assert_eq!(state, "done", "{said}");
    assert!(mac.kept("senses/mail-key/mail_k2").is_some());
    // With the key here, asking again changes nothing.
    assert_eq!(mac.mail("", &rotate).0, "done");
    assert_eq!(*service.key.lock().unwrap(), 2);
}

#[test]
fn a_token_saved_here_is_used_before_v1s() {
    let service = Service::new();
    *service.key.lock().unwrap() = 1;
    let mac = service.mac();
    let listen = free();
    let old = json!({"v1Token": "t-wrong"}).to_string();
    let (state, said) = mac.mail(&old, &at(&listen));
    assert_eq!(state, "failed");
    assert!(said.contains("--api-key-file <path>"), "{said}");
    let new = json!({"token": SERVICE_TOKEN, "v1Token": "t-wrong"}).to_string();
    let (_, said) = mac.mail(&new, &at(&listen));
    assert!(said.contains("token is saved"), "{said}");
    let rotate = Mail {
        rotate: true,
        ..at(&listen)
    };
    let (state, said) = mac.mail(&old, &rotate);
    assert_eq!(state, "done", "{said}");
}

#[test]
fn a_run_that_stopped_after_the_key_was_saved_goes_on_with_that_key() {
    let service = Service::new();
    let mac = service.mac();
    let agent = mac.bundle().join("agent.json");
    let good = std::fs::read_to_string(&agent).unwrap();
    std::fs::write(&agent, "{").unwrap();
    let listen = free();
    let (state, said) = mac.mail(SERVICE_TOKEN, &at(&listen));
    assert_eq!(state, "failed", "{said}");
    assert!(mac.kept("senses/mail-key/mail_k1").is_some());

    std::fs::write(&agent, good).unwrap();
    let (state, said) = mac.mail("", &at(&listen));
    assert_eq!(state, "done", "{said}");
    assert!(mac.job_of("mail").contains(&"mail_k1".to_string()));
    assert!(!service.asked_for("rotate-keys"));
}

#[test]
fn a_token_that_does_not_work_changes_nothing() {
    let service = Service::new();
    for (token, says) in [
        ("t-wrong", "does not take this token"),
        ("t-moved", "sends this on to another address"),
        ("t-odd", "is not the mail service"),
        ("t-down", "HTTP 500, <the token> broke"),
        ("", "is saved on this Mac"),
        ("{", "neither a token nor v1's mail settings"),
    ] {
        let mac = service.mac();
        let (state, said) = mac.mail(token, &at(&free()));
        assert_eq!(state, "failed", "{token}");
        assert!(said.contains(says), "{token}: {said}");
        assert!(said.contains("nothing was changed"), "{said}");
        mac.untouched();
        assert_eq!(mac.kept(&service.account()), None);
    }
    assert!(!service.asked_for("/elsewhere"));
    assert!(!service.asked_for("ensure"));

    let mut mac = service.mac();
    mac.api = "http://127.0.0.1:1".into();
    let (state, said) = mac.mail(SERVICE_TOKEN, &at(&free()));
    assert_eq!(state, "failed");
    assert!(said.contains("no connection"), "{said}");
}

#[test]
fn a_token_only_goes_to_the_service_it_was_given_for() {
    let service = Service::new();
    let mac = service.mac();
    let listen = free();
    assert_eq!(mac.mail(SERVICE_TOKEN, &at(&listen)).0, "done");
    let asked = service.asked.lock().unwrap().len();
    for (server, says) in [
        (
            "https://mail.example.com",
            "no token for mail.example.com is saved",
        ),
        ("http://mail.example.com", "only goes to an https address"),
        ("http://127.0.0.1:9", "only goes to an https address"),
        (
            "https://me@mail.example.com",
            "only goes to an https address",
        ),
        ("mail.example.com", "only goes to an https address"),
    ] {
        let elsewhere = Mail {
            server: Some(server),
            ..at(&listen)
        };
        let (state, said) = mac.mail("", &elsewhere);
        assert_eq!(state, "failed", "{server}");
        assert!(said.contains(says), "{server}: {said}");
    }
    assert_eq!(service.asked.lock().unwrap().len(), asked);
    assert!(SERVICE.starts_with("https://"));
}

#[test]
fn a_port_in_use_or_open_to_others_is_refused_first() {
    let service = Service::new();
    let mac = service.mac();
    let busy = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = busy.local_addr().unwrap().to_string();
    for listen in [port.as_str(), "0.0.0.0:18795"] {
        let (state, said) = mac.mail(SERVICE_TOKEN, &at(listen));
        assert_eq!(state, "failed");
        assert!(said.contains("nothing was changed"), "{said}");
        mac.untouched();
    }
    assert!(!service.asked_for("ensure"));
}

#[test]
fn without_a_port_it_takes_a_free_one_and_keeps_it() {
    let service = Service::new();
    let mac = service.mac();
    // Whether or not something here has the first one already, now something does.
    let _busy = std::net::TcpListener::bind("127.0.0.1:18795");
    let any = Mail {
        listen: None,
        ..at("")
    };
    let port = |mac: &Mac| {
        let job = mac.job_of("mail");
        let here = job.iter().position(|a| a == "--health-listen").unwrap();
        job[here + 1].clone()
    };
    let (state, said) = mac.mail(SERVICE_TOKEN, &any);
    assert_eq!(state, "done", "{said}");
    let first = port(&mac);
    assert!(first.starts_with("127.0.0.1:18"), "{first}");
    assert_ne!(first, "127.0.0.1:18795");
    let chosen = free();
    assert_eq!(mac.mail("", &at(&chosen)).0, "done");
    assert_eq!(mac.mail("", &any).0, "done");
    assert_eq!(port(&mac), chosen);
}

/// A login keychain that locks after it took `takes` items.
struct Locks {
    inner: MemoryKeychain,
    takes: AtomicUsize,
    /// How many tries fail before it is unlocked again.
    fails: AtomicUsize,
    stall: Mutex<Option<Duration>>,
}

impl KeychainBackend for Locks {
    fn get(&self, service: &str, account: &str) -> Result<Option<String>, String> {
        self.inner.get(service, account)
    }
    fn set(&self, service: &str, account: &str, secret: &str) -> Result<(), String> {
        let one_less =
            |of: &AtomicUsize| of.try_update(SeqCst, SeqCst, |n| n.checked_sub(1)).is_ok();
        if !one_less(&self.takes) && one_less(&self.fails) {
            if let Some(stall) = self.stall.lock().unwrap().take() {
                std::thread::sleep(stall);
            }
            return Err("it is locked".into());
        }
        self.inner.set(service, account, secret)
    }
    fn delete(&self, service: &str, account: &str) -> Result<(), String> {
        self.inner.delete(service, account)
    }
    fn backend_name(&self) -> &'static str {
        "locks"
    }
}

#[test]
fn a_new_key_the_keychain_does_not_take_is_tried_again_and_never_lost_in_silence() {
    for (fails, state) in [(2, "done"), (usize::MAX, "failed")] {
        let service = Service::new();
        let mac = service.mac();
        let listen = free();
        let (now, said) = mac.set_up(&MAIL, |here| {
            let keychain = Locks {
                inner: MemoryKeychain::new(),
                takes: 1.into(),
                fails: fails.into(),
                stall: Mutex::new((fails == 2).then_some(here.limit)),
            };
            let here = Connect {
                keychain: &keychain,
                asked: String::new(),
                wait_for_mail_key: |_, _, attempt| (0..3).any(|_| attempt()),
                ..*here
            };
            let result = here.mail(SERVICE_TOKEN, &at(&listen));
            if state == "done" {
                assert_eq!(
                    keychain.get("ouroboros-v2.ada", "senses/mail-key/mail_k1"),
                    Ok(Some(ON_ONE_LINE.into()))
                );
                assert_eq!(keychain.fails.load(SeqCst), 0);
            }
            result
        });
        assert_eq!(now, state, "{said}");
        if state == "failed" {
            assert!(said.contains("does only once"), "{said}");
            assert!(said.contains("--rotate-missing-mail-keys"), "{said}");
            assert!(mac.job_of("mail").is_empty());
        }
    }
}

#[test]
fn a_key_too_long_for_the_keychain_is_named() {
    let service = Service::new();
    let mac = service.mac();
    let from_v1 = json!({"token": SERVICE_TOKEN, "privateKeys": {"mail_k9": "x".repeat(3801)}});
    let (state, said) = mac.mail(&from_v1.to_string(), &at(&free()));
    assert_eq!(state, "failed");
    assert!(said.contains("mail-key/mail_k9 is too long"), "{said}");
}

#[test]
fn another_machine_with_its_mail_keeps_it() {
    let service = Service::new();
    let mut mac = service.mac();
    mac.copies = json!([{"name": "mini", "here": false, "seen_s_ago": 3, "senses": ["mail"],
        "alive": true}]);
    let (state, said) = mac.mail(SERVICE_TOKEN, &at(&free()));
    assert_eq!(state, "failed");
    assert!(said.contains("mini"), "{said}");
    mac.untouched();
}

#[test]
fn a_busy_agent_takes_its_mail_after_the_restart() {
    let service = Service::new();
    let mut mac = service.mac();
    mac.by_launchd = true;
    mac.turns.set(Some(1));
    let (state, said) = mac.mail(SERVICE_TOKEN, &at(&free()));
    assert_eq!(state, "queued", "{said}");
    assert!(said.contains("Its address is ada@ouro.bot."), "{said}");
    assert!(said.contains("Mail from a new address waits"), "{said}");
}
