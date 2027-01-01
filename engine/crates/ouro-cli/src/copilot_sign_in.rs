//! Signs somebody in to GitHub by a code they type on their own phone (GitHub's device flow,
//! <https://docs.github.com/en/apps/oauth-apps/building-oauth-apps/authorizing-oauth-apps#device-flow>,
//! read 2026-12-29), so an agent can use their Copilot. It uses Ouro's own GitHub app, and never
//! runs `gh` or reads another program's token, so nobody's other sign-ins are touched.

use ouro_core::exec::{CancelToken, Clock};
use ouro_mcp::util::form_encode;
use ouro_providers::{HttpRequest, HttpTransport, Sleeper};
use serde_json::Value;
use zeroize::Zeroizing;

/// The client ID of Ouro's GitHub app, which is `Ov23ctbQRDytv6E2PQOK`. None until Copilot has been
/// shown to accept a sign-in from it (<https://github.com/ourostack/ouroboros/issues/4900>), and
/// until then nobody is offered a code.
/// The `set-up-an-agent` skill says what Copilot takes, so it changes with this. Never
/// put another program's here: undoing an app's access ends every token made through that app.
pub(crate) const CLIENT_ID: Option<&str> = None;

const CODE_URL: &str = "https://github.com/login/device/code";
const TOKEN_URL: &str = "https://github.com/login/oauth/access_token";
/// How long one request may take to answer. A longer silence is a lost connection, and the next
/// request finds out more than waiting would.
// 20 s: agent slugger-mini 2026-12-29, for ouroboros#4900; GitHub answers in under a second; guess
pub(crate) const ANSWER_MS: u64 = 20_000;
/// The errors GitHub documents that no later request would clear. Anything else it says, an outage
/// or a rate limit included, may have passed by the next one.
const FINAL: [&str; 4] = [
    "unsupported_grant_type",
    "incorrect_client_credentials",
    "incorrect_device_code",
    "device_flow_disabled",
];
const GRANT: &str = "urn:ietf:params:oauth:grant-type:device_code";

/// Where GitHub has people type a code. A watcher of the output looks for it.
pub(crate) const TYPE_IT_AT: &str = "https://github.com/login/device";

/// What the person needs, and nothing that could stand in for them.
#[derive(Debug)]
pub(crate) struct Code {
    pub user_code: String,
    /// When it stops working, in Unix milliseconds.
    pub ends_ms: u64,
}

/// Why there is no token.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum NoToken {
    /// The code ended and no yes got here. They may have typed it while GitHub was out of reach.
    RanOut,
    SaidNo,
    /// GitHub gave one that ends within hours, which would leave the agent silent by then.
    EndsSoon,
    Failed(String),
}

/// Shows a code and waits until its person approves it, refuses it or lets it run out. The half
/// that turns an approval into a token stays in this process, so stopping it ends the sign-in.
pub(crate) fn sign_in(
    client_id: &str,
    github: &dyn HttpTransport,
    clock: &dyn Clock,
    sleeper: &dyn Sleeper,
    show: &dyn Fn(&Code),
) -> Result<Zeroizing<String>, NoToken> {
    // No scopes: Copilot needs none, and the agent gets no reach into their repositories.
    let given = ask(github, CODE_URL, &[("client_id", client_id)])
        .map_err(|e| NoToken::Failed(format!("GitHub gave no code: {e}")))?;
    let (Some(device), Some(user_code), Some(lasts)) = (
        given["device_code"].as_str(),
        given["user_code"].as_str(),
        given["expires_in"].as_u64(),
    ) else {
        return Err(NoToken::Failed(format!(
            "GitHub gave no code: {}",
            said(&given)
        )));
    };
    let device = Zeroizing::new(device.to_string());
    let ends = clock.now_ms().saturating_add(lasts.saturating_mul(1000));
    let mut pause = given["interval"].as_u64().unwrap_or(5).max(1);
    show(&Code {
        user_code: user_code.into(),
        ends_ms: ends,
    });
    let form = [
        ("client_id", client_id),
        ("device_code", device.as_str()),
        ("grant_type", GRANT),
    ];
    loop {
        // One look always comes after the end, so a yes isn't missed because the computer slept.
        let left = ends.saturating_sub(clock.now_ms());
        sleeper.sleep(
            pause.saturating_mul(1000).min(left),
            &CancelToken::default(),
        );
        let answer = ask(github, TOKEN_URL, &form).unwrap_or_default();
        if let Some(token) = answer["access_token"].as_str().filter(|t| !t.is_empty()) {
            return match answer["expires_in"].is_null() {
                true => Ok(Zeroizing::new(token.into())),
                false => Err(NoToken::EndsSoon),
            };
        }
        match answer["error"].as_str() {
            Some("slow_down") => pause = answer["interval"].as_u64().unwrap_or(0).max(pause + 5),
            Some("expired_token") => return Err(NoToken::RanOut),
            Some("access_denied") => return Err(NoToken::SaidNo),
            Some(error) if FINAL.contains(&error) => return Err(NoToken::Failed(said(&answer))),
            // Not typed yet, or a GitHub that is down for a moment.
            _ => {}
        }
        if left == 0 {
            return Err(NoToken::RanOut);
        }
    }
}

/// GitHub's own name for what went wrong. The rest of its answer can hold a token.
fn said(answer: &Value) -> String {
    match answer["error"].as_str() {
        Some(error) => format!("GitHub answered `{error}`"),
        None => "GitHub's answer made no sense".into(),
    }
}

fn ask(github: &dyn HttpTransport, url: &str, form: &[(&str, &str)]) -> Result<Value, String> {
    let request = HttpRequest {
        method: "POST".into(),
        url: url.into(),
        headers: vec![
            ("accept".into(), "application/json".into()),
            (
                "content-type".into(),
                "application/x-www-form-urlencoded".into(),
            ),
            ("user-agent".into(), "ouro-v2".into()),
        ],
        body: form_encode(form).into_bytes(),
    };
    let answer = github.send(request).map_err(|e| e.to_string())?;
    let status = answer.status;
    // Far longer than any answer GitHub documents here.
    let text = Zeroizing::new(answer.read_body_capped(64 * 1024));
    serde_json::from_str(&text).map_err(|_| format!("HTTP {status}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use ouro_core::exec::ManualClock;
    use ouro_providers::{FakeResponse, FakeTransport, RecordingSleeper, TransportError};
    use serde_json::json;
    use std::cell::RefCell;
    use std::sync::Arc;

    /// A pretend GitHub that gives a code and then these answers, and what came of it: the
    /// result, the waits in seconds and the requests.
    fn github(
        answers: &[Value],
    ) -> (
        Result<Zeroizing<String>, NoToken>,
        Vec<u64>,
        Vec<HttpRequest>,
    ) {
        let web = FakeTransport::new();
        web.push(FakeResponse::json(
            200,
            &json!({"device_code": "dev-half", "user_code": "WDJB-MJHT",
                    "verification_uri": TYPE_IT_AT, "expires_in": 900, "interval": 5}),
        ));
        for answer in answers {
            match answer {
                Value::Null => web.push_error(TransportError::Connect("gone".into())),
                Value::String(page) => web.push(FakeResponse::new(502, page)),
                busy if busy["status"].is_u64() => web.push(FakeResponse::json(
                    busy["status"].as_u64().unwrap() as u16,
                    &json!({"message": "try again later"}),
                )),
                answer => web.push(FakeResponse::json(200, answer)),
            };
        }
        let clock = Arc::new(ManualClock::new(1_000));
        let sleeper = RecordingSleeper::advancing(clock.clone());
        let shown = RefCell::new(Vec::new());
        let ended = sign_in("ouro-app", &web, clock.as_ref(), &sleeper, &|code| {
            shown.borrow_mut().push(format!("{code:?}"));
        });
        let shown = shown.into_inner();
        assert_eq!(shown.len(), 1);
        assert!(shown[0].contains("WDJB-MJHT") && !shown[0].contains("dev-half"));
        let waits = sleeper.waits().iter().map(|ms| ms / 1000).collect();
        (ended, waits, web.requests())
    }

    fn error(name: &str) -> Value {
        json!({"error": name})
    }

    #[test]
    fn an_approved_code_becomes_a_token_at_the_pace_github_asks() {
        let (ended, waits, asked) = github(&[
            error("authorization_pending"),
            json!({"error": "slow_down", "interval": 12}),
            Value::Null,
            json!("<html>bad gateway</html>"),
            json!({"status": 503}),
            json!({"status": 429}),
            error("server_error"),
            json!({"access_token": "gho_made_up", "token_type": "bearer", "scope": ""}),
        ]);
        assert_eq!(ended.unwrap().as_str(), "gho_made_up");
        assert_eq!(waits, [5, 5, 12, 12, 12, 12, 12, 12]);
        let body = |at: usize| String::from_utf8(asked[at].body.clone()).unwrap();
        assert_eq!(asked[0].url, CODE_URL);
        assert_eq!(body(0), "client_id=ouro-app");
        assert_eq!(asked[1].url, TOKEN_URL);
        assert!(body(1).contains("device_code=dev-half"));
        assert!(
            body(1).contains("grant_type=urn%3Aietf%3Aparams%3Aoauth%3Agrant-type%3Adevice_code")
        );
        // Nobody else's sign-in is read, used or ended.
        for request in &asked {
            assert!([CODE_URL, TOKEN_URL].contains(&request.url.as_str()));
            assert!(request.header("authorization").is_none());
        }
    }

    #[test]
    fn no_token_says_why() {
        for (answer, why) in [
            (error("access_denied"), NoToken::SaidNo),
            (error("expired_token"), NoToken::RanOut),
            (
                json!({"access_token": "gho_made_up", "expires_in": 28800}),
                NoToken::EndsSoon,
            ),
            (
                error("incorrect_client_credentials"),
                NoToken::Failed("GitHub answered `incorrect_client_credentials`".into()),
            ),
        ] {
            assert_eq!(github(&[answer]).0.unwrap_err(), why);
        }
    }

    #[test]
    fn a_code_nobody_types_runs_out_even_with_github_out_of_reach() {
        let (ended, waits, _) = github(&[]);
        assert_eq!(ended.unwrap_err(), NoToken::RanOut);
        assert_eq!(waits.iter().sum::<u64>(), 900);
    }

    /// The computer sleeps through the first wait, past the code's end.
    #[test]
    fn a_yes_given_while_the_computer_slept_is_still_found() {
        struct Slept(Arc<ManualClock>);
        impl Sleeper for Slept {
            fn sleep(&self, _: u64, _: &CancelToken) -> bool {
                self.0.advance(3_600_000);
                true
            }
        }
        for (after, found) in [(None, true), (Some("lost"), true), (Some("no"), false)] {
            let web = FakeTransport::new();
            web.push(FakeResponse::json(
                200,
                &json!({"device_code": "d", "user_code": "WDJB-MJHT", "expires_in": 900}),
            ));
            if after == Some("lost") {
                web.push_error(TransportError::Connect("not back yet".into()));
            }
            if found {
                web.push(FakeResponse::json(
                    200,
                    &json!({"access_token": "gho_made_up"}),
                ));
            }
            let clock = Arc::new(ManualClock::new(0));
            let ended = sign_in("x", &web, clock.as_ref(), &Slept(clock.clone()), &|_| {});
            assert_eq!(ended.is_ok(), found, "{after:?}");
        }
    }

    #[test]
    fn without_a_code_there_is_nothing_to_show() {
        let web = FakeTransport::new();
        web.push(FakeResponse::json(404, &error("Not Found")));
        let clock = ManualClock::new(0);
        let ended = sign_in("x", &web, &clock, &RecordingSleeper::new(), &|_| {
            panic!("no code to show")
        });
        let NoToken::Failed(why) = ended.unwrap_err() else {
            panic!("it failed");
        };
        assert!(why.contains("gave no code"), "{why}");
    }
}
