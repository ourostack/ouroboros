//! The admin commands against a made-up gateway and identity provider. Only the loopback port the
//! browser comes back to is real.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use super::*;
use std::sync::Mutex;

const GATEWAY: &str = "https://desk-staging.example.test";
const TENANT: &str = "c12edfb6-0000-4000-8000-000000000001";
const TOKEN: &str = "made-up-admin-token";

#[derive(Clone)]
struct Sent {
    method: String,
    url: String,
    headers: Vec<(String, String)>,
    body: Option<String>,
}

struct Fake {
    tenant: String,
    discovery: Value,
    grant: (u16, Value),
    /// The admin route's answer.
    admin: Result<(u16, String), String>,
    sent: Mutex<Vec<Sent>>,
}

impl Fake {
    fn new(status: u16, admin: Value) -> Self {
        let login = format!("https://made-up.ciamlogin.com/{TENANT}/oauth2/v2.0");
        Self {
            tenant: TENANT.into(),
            discovery: json!({
                "issuer": format!("https://{TENANT}.ciamlogin.com/{TENANT}/v2.0"),
                "authorization_endpoint": format!("{login}/authorize"),
                "token_endpoint": format!("{login}/token"),
            }),
            grant: (200, json!({"access_token": TOKEN})),
            admin: Ok((status, admin.to_string())),
            sent: Mutex::default(),
        }
    }

    fn sent(&self, part: &str) -> Vec<Sent> {
        let all = self.sent.lock().unwrap();
        all.iter()
            .filter(|s| s.url.contains(part))
            .cloned()
            .collect()
    }
}

impl Web for Fake {
    fn send(
        &self,
        method: &str,
        url: &str,
        headers: &[(&str, &str)],
        body: Option<&str>,
    ) -> Result<(u16, String), String> {
        self.sent.lock().unwrap().push(Sent {
            method: method.into(),
            url: url.into(),
            headers: headers
                .iter()
                .map(|(k, v)| ((*k).into(), (*v).into()))
                .collect(),
            body: body.map(str::to_string),
        });
        if url.ends_with(CONFIG_PATH) {
            let config = json!({"tenantId": self.tenant, "subdomain": "made-up",
                "clientId": "cli", "scope": "api://made-up/desk.admin"});
            return Ok((200, config.to_string()));
        }
        if url.ends_with("/openid-configuration") {
            return Ok((200, self.discovery.to_string()));
        }
        if url.ends_with("/token") {
            return Ok((self.grant.0, self.grant.1.to_string()));
        }
        assert!(url.contains("/admin/"), "{url}");
        self.admin.clone()
    }
}

fn asked(page: &str) -> Vec<(String, String)> {
    form_decode(page.split_once('?').unwrap().1)
}

fn of(page: &str, name: &str) -> String {
    let all = asked(page);
    all.into_iter().find(|(n, _)| n == name).unwrap().1
}

fn get(page: &str, path: &str) -> String {
    let back = Url::parse(&of(page, "redirect_uri")).unwrap();
    let mut stream = TcpStream::connect(back.host_port()).unwrap();
    write!(stream, "GET {path} HTTP/1.1\r\nHost: x\r\n\r\n").unwrap();
    let mut answer = String::new();
    stream.read_to_string(&mut answer).unwrap();
    answer
}

/// A browser that comes back at once with `query` and this sign-in's own state.
fn comes_back(query: &'static str) -> impl Fn(&str) {
    move |page: &str| {
        let page = page.to_string();
        std::thread::spawn(move || {
            let state = of(&page, "state");
            get(&page, &format!("/callback?{query}&state={state}"))
        });
    }
}

fn run_job(job: &Job, fake: &Fake, file: Option<&Path>) -> (Result<Did, Failed>, String) {
    let mut said = String::new();
    let mut say = |line: &str| said.push_str(line);
    let mut outside = Outside {
        web: fake,
        open: &comes_back("code=the-code"),
        say: &mut say,
        sign_in_within: Duration::from_secs(60),
    };
    let did = carry_out(job, GATEWAY, true, file, &mut outside);
    (did, said)
}

fn did(job: &Job, fake: &Fake) -> String {
    run_job(job, fake, None).0.ok().unwrap().text
}

fn failed(job: &Job, fake: &Fake) -> Failed {
    let Err(failed) = run_job(job, fake, None).0 else {
        panic!("it should have failed");
    };
    failed
}

fn sign_in_error(fake: &Fake, tenant: Option<&str>, open: &dyn Fn(&str)) -> String {
    let mut outside = Outside {
        web: fake,
        open,
        say: &mut |_| {},
        sign_in_within: Duration::from_secs(60),
    };
    sign_in(GATEWAY, tenant, &mut outside).unwrap_err()
}

fn invited() -> Value {
    json!({"accountId": "acct-1", "expiresAt": "2027-02-01T00:00:00Z",
        "inviteUrl": "https://desk-staging.example.test/join/made-up"})
}

#[test]
fn an_admin_signs_in_with_pkce_and_the_account_is_deleted() {
    let fake = Fake::new(200, json!({"deleted": true}));
    let (did, said) = run_job(&Job::Delete("acct-1".into()), &fake, None);
    assert_eq!(did.ok().unwrap().text, "Deleted account acct-1.");
    assert!(said.contains("manage desk-staging.example.test"), "{said}");
    assert!(!said.contains(TOKEN));

    let page = said.lines().last().unwrap();
    assert_eq!(of(page, "code_challenge_method"), "S256");
    assert_eq!(of(page, "scope"), "api://made-up/desk.admin");
    let exchange = fake.sent("/token").remove(0).body.unwrap();
    let exchange = form_decode(&exchange);
    let given = |name: &str| &exchange.iter().find(|(n, _)| n == name).unwrap().1;
    assert_eq!(given("code"), "the-code");
    assert_eq!(*given("redirect_uri"), of(page, "redirect_uri"));
    assert_eq!(
        ouro_mcp::challenge_s256(given("code_verifier")),
        of(page, "code_challenge")
    );

    let calls = fake.sent("/admin/");
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].method, "DELETE");
    assert_eq!(calls[0].url, format!("{GATEWAY}/admin/accounts/acct-1"));
    assert_eq!(calls[0].body, None);
    let auth = ("Authorization".to_string(), format!("Bearer {TOKEN}"));
    assert!(calls[0].headers.contains(&auth));

    let left = Fake::new(200, json!({"deleted": true, "deskRemoved": false}));
    let text = self::did(&Job::Delete("acct-1".into()), &left);
    assert!(text.contains("could not be removed"), "{text}");
}

#[test]
fn access_says_what_the_gateway_recorded() {
    let fake = Fake::new(200, json!({"deskAccess": false}));
    let job = Job::Access("acct-1".into(), false);
    assert_eq!(did(&job, &fake), "Desk access for acct-1 is now off.");
    let call = fake.sent("/admin/").remove(0);
    assert_eq!(call.url, format!("{GATEWAY}/admin/accounts/acct-1/access"));
    assert_eq!(call.body.unwrap(), r#"{"on":false}"#);
}

#[test]
fn an_invite_is_for_a_name_or_an_account_and_shows_its_link_once() {
    let fake = Fake::new(200, invited());
    assert_eq!(
        did(&Job::Invite("Ada".into()), &fake),
        "Invite for Ada (account acct-1), single use, expires 2027-02-01T00:00:00Z.\nhttps://desk-staging.example.test/join/made-up"
    );
    did(&Job::InviteAgain("acct-1".into()), &fake);
    let bodies: Vec<_> = fake.sent("/admin/").into_iter().map(|s| s.body).collect();
    assert_eq!(bodies[0].as_deref(), Some(r#"{"displayName":"Ada"}"#));
    assert_eq!(bodies[1].as_deref(), Some(r#"{"accountId":"acct-1"}"#));
    let other = failed(&Job::InviteAgain("acct-2".into()), &fake);
    assert_eq!(other.0, "hosted_desk_unexpected");
}

#[test]
fn an_invites_file_holds_the_link_and_goes_again_when_there_is_none() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("invite.txt");
    let job = Job::Invite("Ada".into());
    let refused = Fake::new(409, json!({"message": "no\u{1b} seats"}));
    let (result, _) = run_job(&job, &refused, Some(&path));
    let problem = result.err().unwrap().1;
    assert_eq!(problem, "Hosted Desk refused the request (409): no seats");
    assert!(!path.exists());

    let fake = Fake::new(200, invited());
    let (result, _) = run_job(&job, &fake, Some(&path));
    let text = result.ok().unwrap().text;
    assert!(!text.contains("/join/"), "{text}");
    let link = "https://desk-staging.example.test/join/made-up\n";
    assert_eq!(std::fs::read_to_string(&path).unwrap(), link);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    let again = Fake::new(200, invited());
    let (result, _) = run_job(&job, &again, Some(&path));
    assert_eq!(result.err().unwrap().0, "invite_file_failed");
    assert!(again.sent("").is_empty());
    assert_eq!(std::fs::read_to_string(&path).unwrap(), link);
}

#[test]
fn a_gateway_has_to_be_a_trusted_https_origin_before_anything_is_sent() {
    let fake = Fake::new(200, json!({"deleted": true}));
    let job = Job::Delete("acct-1".into());
    for (gateway, trusted) in [
        (GATEWAY, false),
        ("http://desk.ouro.bot", true),
        ("https://desk.ouro.bot/admin", true),
        ("https://desk.ouro.bot?x=1", true),
        ("https://desk.ouro.bot#x", true),
        ("https://someone@desk.ouro.bot", true),
        ("https://desk.ouro.bot\\.example.test", true),
        ("desk.ouro.bot", true),
    ] {
        let mut outside = Outside {
            web: &fake,
            open: &|_| panic!("opened a browser"),
            say: &mut |_| {},
            sign_in_within: Duration::ZERO,
        };
        let result = carry_out(&job, gateway, trusted, None, &mut outside);
        assert_eq!(result.err().unwrap().0, "gateway_refused", "{gateway}");
    }
    assert!(fake.sent("").is_empty());
    assert_eq!(
        gateway_origin("https://Desk.Ouro.Bot:443/").as_deref(),
        Some(DEFAULT_GATEWAY)
    );
}

#[test]
fn the_default_gateway_has_to_name_ouros_own_tenant() {
    let mut fake = Fake::new(200, json!({}));
    let never = |_: &str| panic!("opened a browser");
    let why = sign_in_error(&fake, Some(PRODUCTION_TENANT), &never);
    assert!(why.contains("not Ouro's production tenant"), "{why}");
    fake.discovery["issuer"] = json!("https://elsewhere.example.test");
    let why = sign_in_error(&fake, None, &never);
    assert!(why.contains("names issuer https://elsewhere"), "{why}");
    fake.tenant = "nobody".into();
    let why = sign_in_error(&fake, None, &never);
    assert!(why.contains("not a valid admin sign-in"), "{why}");
}

#[test]
fn only_this_sign_ins_own_answer_ends_the_wait() {
    let fake = Fake::new(200, json!({}));
    let mut outside = Outside {
        web: &fake,
        open: &|page| {
            let page = page.to_string();
            std::thread::spawn(move || {
                // A connection a browser opens ahead and never uses.
                let back = Url::parse(&of(&page, "redirect_uri")).unwrap();
                let _unused = TcpStream::connect(back.host_port()).unwrap();
                assert!(get(&page, "/favicon.ico").starts_with("HTTP/1.1 404"));
                let stray = get(&page, "/callback?code=stolen&state=wrong");
                assert!(stray.starts_with("HTTP/1.1 400"), "{stray}");
                let state = of(&page, "state");
                get(&page, &format!("/callback?code=mine&state={state}"));
            });
        },
        say: &mut |_| {},
        sign_in_within: Duration::from_secs(60),
    };
    assert_eq!(sign_in(GATEWAY, None, &mut outside).unwrap(), TOKEN);
    let exchange = fake.sent("/token").remove(0).body.unwrap();
    assert!(exchange.contains("code=mine"), "{exchange}");
}

#[test]
fn a_sign_in_that_fails_says_why_and_asks_hosted_desk_for_nothing() {
    let mut fake = Fake::new(200, json!({}));
    let why = sign_in_error(&fake, None, &comes_back("error=access_denied"));
    assert_eq!(why, "the Ouro sign-in was cancelled: access_denied");
    let why = sign_in_error(&fake, None, &comes_back("nothing=1"));
    assert_eq!(why, "the Ouro sign-in returned no code");
    fake.grant = (400, json!({"error": "invalid_grant"}));
    let (code, why, _) = failed(&Job::Delete("acct-1".into()), &fake);
    assert_eq!(code, "sign_in_failed");
    assert_eq!(why, "the Ouro sign-in could not finish: invalid_grant");
    assert!(fake.sent("/admin/").is_empty());

    let mut outside = Outside {
        web: &fake,
        open: &|_| {},
        say: &mut |_| {},
        sign_in_within: Duration::ZERO,
    };
    let why = sign_in(GATEWAY, None, &mut outside).unwrap_err();
    assert!(why.contains("timed out"), "{why}");
}

#[test]
fn what_hosted_desk_refuses_or_leaves_unsaid_is_never_called_done() {
    let job = Job::Delete("acct-1".into());
    for (status, answer, code, says) in [
        (401, json!({}), "hosted_desk_refused", "sign in again"),
        (403, json!({}), "hosted_desk_refused", "ouro.admin role"),
        (
            200,
            json!({}),
            "hosted_desk_unexpected",
            "before running this again",
        ),
    ] {
        let (got, _, fix) = failed(&job, &Fake::new(status, answer));
        assert_eq!(got, code);
        assert!(fix.contains(says), "{fix}");
    }
    let echoed = Fake::new(500, json!({"message": format!("bad {TOKEN}")}));
    assert!(!failed(&job, &echoed).1.contains(TOKEN));
    let mut silent = Fake::new(200, json!({}));
    silent.admin = Err("no connection (Dns Failed)".into());
    let (code, problem, _) = failed(&job, &silent);
    assert_eq!(code, "hosted_desk_unreachable");
    assert!(problem.contains("what it did isn't known"), "{problem}");
}
