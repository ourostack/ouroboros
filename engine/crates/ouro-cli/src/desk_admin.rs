//! `ouro-v2 desk invite`, `desk access` and `desk delete-account`, for whoever looks after Hosted
//! Desk. They need no agent.
//!
//! Each signs the person in to Ouro identity (Entra External ID) in the browser, with an
//! authorization code and PKCE on a loopback redirect (RFC 8252), then calls one admin route of the
//! gateway with that access token. The gateway, not this program, decides who is an admin (the
//! `ouro.admin` role).
//!
//! The gateway says what the sign-in needs at [`CONFIG_PATH`]. The default one must name Ouro's own
//! tenant. Any other is handed an admin token, so it needs `--trust-gateway`. The token lives for
//! the one command and is never printed or kept. An invite link lets whoever has it in once, so
//! `--out` writes it to a new file only its owner can read, instead of the screen.

use crate::ax::{AxEffect, AxRef, OutcomeBuilder, Postcondition};
use crate::memory_cli::finish;
use crate::printing::{print, say_err};
use crate::{ExecResult, Parsed, Stdout, Usage, arg, failure, flag, has};
use ouro_core::redact::SecretRedactor;
use ouro_core::{OsRng, random_hex};
use ouro_mcp::Pkce;
use ouro_mcp::util::{Url, form_decode, form_encode, percent_encode};
use serde_json::{Value, json};
use std::fs::File;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::{Duration, Instant};

const DEFAULT_GATEWAY: &str = "https://desk.ouro.bot";
/// Ouro's production tenant, which the default gateway must name.
const PRODUCTION_TENANT: &str = "de8841c3-7799-4523-bbad-44f8a2426eaa";
const CONFIG_PATH: &str = "/.well-known/ouro-desk-admin";
/// 5 min to sign in and 15 s for an answer: the Node program's own limits (desk-admin.ts), kept the
/// same. Nobody wrote down why; they read as guesses.
const SIGN_IN_WITHIN: Duration = Duration::from_secs(5 * 60);
const ANSWER_WITHIN: Duration = Duration::from_secs(15);
/// 10 s for a browser to send the request it opened a connection for: Claude 2027-01-02, a guess.
/// It runs out on connections a browser opens ahead and never uses, which hold up nothing.
const REQUEST_WITHIN: Duration = Duration::from_secs(10);

const SIGN_IN_FIX: &str = "run the command again and finish signing in in the browser";

/// What a command says when it fails: the code, the problem and the fix.
type Failed = (&'static str, String, String);

/// The gateway's and the identity provider's answers.
trait Web {
    /// The status and body of an answer, or why there was none. Follows no redirect, which would
    /// take a token elsewhere.
    fn send(
        &self,
        method: &str,
        url: &str,
        headers: &[(&str, &str)],
        body: Option<&str>,
    ) -> Result<(u16, String), String>;
}

struct Internet;

impl Web for Internet {
    fn send(
        &self,
        method: &str,
        url: &str,
        headers: &[(&str, &str)],
        body: Option<&str>,
    ) -> Result<(u16, String), String> {
        let agent = ureq::AgentBuilder::new().redirects(0).build();
        let mut request = agent.request(method, url).timeout(ANSWER_WITHIN);
        for (name, value) in headers {
            request = request.set(name, value);
        }
        let answer = match body {
            Some(body) => request.send_string(body),
            None => request.call(),
        };
        match answer {
            Ok(answer) | Err(ureq::Error::Status(_, answer)) => Ok((
                answer.status(),
                answer.into_string().map_err(|e| e.to_string())?,
            )),
            Err(ureq::Error::Transport(e)) => Err(format!("no connection ({})", e.kind())),
        }
    }
}

/// What the commands reach outside this process, so a test can stand in for it.
struct Outside<'a> {
    web: &'a dyn Web,
    open: &'a dyn Fn(&str),
    say: &'a mut dyn FnMut(&str),
    sign_in_within: Duration,
}

/// Text from a server, made safe to print: no control characters, and no longer than `max`.
fn shown(text: &str, max: usize) -> String {
    text.chars().filter(|c| !c.is_control()).take(max).collect()
}

fn is_account(id: &str) -> bool {
    id.len() <= 128
        && id.starts_with(|c: char| c.is_ascii_alphanumeric())
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

fn is_tenant(id: &str) -> bool {
    let parts: Vec<&str> = id.split('-').collect();
    parts.iter().map(|part| part.len()).eq([8, 4, 4, 4, 12])
        && parts
            .iter()
            .all(|part| part.chars().all(|c| c.is_ascii_hexdigit()))
}

fn is_subdomain(name: &str) -> bool {
    (1..=63).contains(&name.len())
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
        && !name.starts_with('-')
        && !name.ends_with('-')
}

fn is_https(url: &str) -> bool {
    !url.contains(|c: char| c.is_control() || c.is_whitespace())
        && Url::parse(url).is_some_and(|url| url.scheme == "https" && !url.host.is_empty())
}

/// The gateway's origin, when `value` is nothing but an https origin.
fn gateway_origin(value: &str) -> Option<String> {
    let value = value.to_ascii_lowercase();
    let url = Url::parse(&value)
        .filter(|url| url.scheme == "https" && url.path == "/" && url.query.is_none())?;
    let host = |c: char| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | ':');
    if value.contains('#') || url.host.is_empty() || !url.host.chars().all(host) {
        return None;
    }
    let port = url.port.filter(|port| *port != 443);
    Some(Url { port, ..url }.origin())
}

fn text<'a>(from: &'a Value, key: &str) -> Option<&'a str> {
    from[key].as_str().filter(|text| !text.trim().is_empty())
}

fn get_json(web: &dyn Web, url: &str) -> Result<Value, String> {
    let (status, body) = web
        .send("GET", url, &[("Accept", "application/json")], None)
        .map_err(|why| format!("{url} can't be reached: {why}"))?;
    if !(200..300).contains(&status) {
        return Err(format!("{url} answered {status}"));
    }
    serde_json::from_str(&body).map_err(|_| format!("{url} didn't answer with JSON"))
}

/// The browser's way back: its answer, once a request carries this sign-in's `state`. A stray
/// request to the port gets a page and settles nothing.
fn answer_browser(mut stream: TcpStream, state: &str, found: &Sender<Vec<(String, String)>>) {
    let _ = stream.set_nonblocking(false);
    let _ = stream.set_read_timeout(Some(REQUEST_WITHIN));
    let mut request = Vec::new();
    let mut chunk = [0u8; 2048];
    // 64 KiB: what the longest redirect needs many times over; Claude 2027-01-02, a guess.
    while !request.windows(4).any(|end| end == b"\r\n\r\n") && request.len() < 64 * 1024 {
        match stream.read(&mut chunk) {
            Ok(n) if n > 0 => request.extend_from_slice(&chunk[..n]),
            _ => return,
        }
    }
    let request = String::from_utf8_lossy(&request);
    let target = request.split_whitespace().nth(1).unwrap_or_default();
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    let query = form_decode(query);
    let value = |name: &str| query.iter().find(|(n, _)| n == name).map(|(_, v)| v);
    let ours = path == "/callback" && value("state").is_some_and(|given| given == state);
    let (status, heading, detail) = if path != "/callback" {
        ("404 Not Found", "Nothing here", "")
    } else if !ours {
        (
            "400 Bad Request",
            "Not this sign-in",
            "This link does not belong to the sign-in the terminal is waiting for.",
        )
    } else if value("code").is_some() && value("error").is_none() {
        (
            "200 OK",
            "Signed in to Ouro",
            "You can close this tab and go back to the terminal.",
        )
    } else {
        (
            "200 OK",
            "Sign-in did not finish",
            "Go back to the terminal to see why.",
        )
    };
    let page = format!(
        "<!doctype html><meta charset=\"utf-8\"><title>Ouro sign-in</title><body style=\"font-family:system-ui;margin:3rem\"><h1>{heading}</h1><p>{detail}</p></body>"
    );
    let _ = write!(
        stream,
        "HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n{page}",
        page.len()
    );
    let _ = stream.flush();
    if ours {
        let _ = found.send(query);
    }
}

/// Answers each request on a thread of its own, since a browser can open a connection ahead and
/// leave it unused.
fn wait_for_browser(
    listener: &TcpListener,
    state: &str,
    within: Duration,
) -> Result<Vec<(String, String)>, String> {
    let give_up = Instant::now() + within;
    let (found, answers): (_, Receiver<Vec<(String, String)>>) = channel();
    loop {
        if let Ok((stream, _)) = listener.accept() {
            let (state, found) = (state.to_string(), found.clone());
            std::thread::spawn(move || answer_browser(stream, &state, &found));
        }
        if let Ok(answer) = answers.recv_timeout(Duration::from_millis(50)) {
            return Ok(answer);
        }
        if Instant::now() >= give_up {
            return Err(format!(
                "the Ouro sign-in timed out after {} seconds",
                within.as_secs()
            ));
        }
    }
}

/// Signs the person in for `gateway`'s admin scope and returns the access token. The gateway must
/// name `tenant`, when one is given.
fn sign_in(gateway: &str, tenant: Option<&str>, out: &mut Outside) -> Result<String, String> {
    let config_url = format!("{gateway}{CONFIG_PATH}");
    let config = get_json(out.web, &config_url)?;
    let (Some(named), Some(subdomain), Some(client), Some(scope)) = (
        text(&config, "tenantId").filter(|id| is_tenant(id)),
        text(&config, "subdomain").filter(|name| is_subdomain(name)),
        text(&config, "clientId"),
        text(&config, "scope"),
    ) else {
        return Err(format!(
            "{config_url} is not a valid admin sign-in configuration"
        ));
    };
    // Entra's discovery names the tenant in lowercase.
    let named = named.to_ascii_lowercase();
    if let Some(tenant) = tenant.filter(|tenant| !tenant.eq_ignore_ascii_case(&named)) {
        return Err(format!(
            "{gateway} names Ouro identity tenant {named}, not Ouro's production tenant {tenant}"
        ));
    }
    let issuer = format!("https://{named}.ciamlogin.com/{named}/v2.0");
    let discovery = get_json(
        out.web,
        &format!("https://{subdomain}.ciamlogin.com/{named}/v2.0/.well-known/openid-configuration"),
    )?;
    if discovery["issuer"] != json!(issuer) {
        return Err(format!(
            "Ouro identity's discovery document names issuer {}, but Hosted Desk expects {issuer}",
            shown(discovery["issuer"].as_str().unwrap_or("nobody"), 200)
        ));
    }
    let endpoint = |key| text(&discovery, key).filter(|url| is_https(url));
    let (Some(authorize), Some(token)) = (
        endpoint("authorization_endpoint"),
        endpoint("token_endpoint"),
    ) else {
        return Err(
            "Ouro identity's discovery document has no https authorization and token endpoints"
                .into(),
        );
    };

    let pkce = Pkce::generate(&OsRng);
    let state = random_hex(&OsRng, 16);
    let no_port = |e: std::io::Error| {
        format!("no port on this computer for the browser to come back to: {e}")
    };
    let listener = TcpListener::bind("127.0.0.1:0").map_err(no_port)?;
    listener.set_nonblocking(true).map_err(no_port)?;
    let port = listener.local_addr().map_err(no_port)?.port();
    let back = format!("http://127.0.0.1:{port}/callback");
    let asked = form_encode(&[
        ("client_id", client),
        ("response_type", "code"),
        ("redirect_uri", &back),
        ("scope", scope),
        ("state", &state),
        ("code_challenge", &pkce.challenge),
        ("code_challenge_method", "S256"),
        ("prompt", "select_account"),
    ]);
    let join = if authorize.contains('?') { '&' } else { '?' };
    let page = format!("{authorize}{join}{asked}");
    let host = gateway.trim_start_matches("https://");
    (out.say)(&format!(
        "Sign in to Ouro in your browser to manage {host}. If it does not open, visit:\n{page}"
    ));
    (out.open)(&page);

    let answer = wait_for_browser(&listener, &state, out.sign_in_within)?;
    let value = |name: &str| {
        let found = answer.iter().find(|(n, v)| n == name && !v.is_empty());
        found.map(|(_, v)| v.as_str())
    };
    if let Some(error) = value("error") {
        return Err(format!(
            "the Ouro sign-in was cancelled: {}",
            shown(error, 80)
        ));
    }
    let code = value("code").ok_or("the Ouro sign-in returned no code")?;
    let grant = form_encode(&[
        ("grant_type", "authorization_code"),
        ("client_id", client),
        ("code", code),
        ("redirect_uri", &back),
        ("code_verifier", &pkce.verifier),
    ]);
    let headers = [
        ("Content-Type", "application/x-www-form-urlencoded"),
        ("Accept", "application/json"),
    ];
    let unfinished = |why: String| format!("the Ouro sign-in could not finish: {why}");
    let (status, body) = out
        .web
        .send("POST", token, &headers, Some(&grant))
        .map_err(unfinished)?;
    let granted: Value = serde_json::from_str(&body).unwrap_or_default();
    if !(200..300).contains(&status) {
        return Err(unfinished(match text(&granted, "error") {
            Some(error) => shown(error, 80),
            None => format!("the token endpoint answered {status}"),
        }));
    }
    text(&granted, "access_token")
        .filter(|token| !token.contains(char::is_control))
        .map(str::to_string)
        .ok_or_else(|| unfinished("no access token".into()))
}

/// Whether the switch `name` is on. `--yes=false` is not a yes.
fn on(p: &Parsed, name: &str) -> bool {
    has(p, name) && flag(p, name).is_none_or(|value| value == "true")
}

enum Job {
    /// Invite somebody new by name.
    Invite(String),
    /// Invite an account again whose invite went unused.
    InviteAgain(String),
    Access(String, bool),
    Delete(String),
}

impl Job {
    fn of(p: &Parsed) -> Result<Self, Usage> {
        let usage = |problem: String, fix: &str| Usage {
            thing: p.command.clone(),
            problem,
            fix: fix.into(),
            valid: Vec::new(),
        };
        let account = |id: Option<&str>| {
            let id = id.unwrap_or_default();
            if is_account(id) {
                return Ok(id.to_string());
            }
            Err(usage(
                format!("`{}` is not an account id", shown(id, 80)),
                "use the id Hosted Desk gave the account",
            ))
        };
        match p.command.as_str() {
            "desk invite" => {
                let name = flag(p, "name").map(str::trim).filter(|n| !n.is_empty());
                match (name, flag(p, "account")) {
                    (Some(name), None) => Ok(Self::Invite(name.to_string())),
                    (None, Some(id)) => Ok(Self::InviteAgain(account(Some(id))?)),
                    _ => Err(usage(
                        "it needs who to invite, once".into(),
                        "pass --name <name> for somebody new, or --account <id> for one who hasn't signed up yet",
                    )),
                }
            }
            "desk access" => {
                let id = account(arg(p, "account"))?;
                match arg(p, "state") {
                    Some("on") => Ok(Self::Access(id, true)),
                    Some("off") => Ok(Self::Access(id, false)),
                    _ => Err(usage(
                        "access is either on or off".into(),
                        "put `on` or `off` after the account's id",
                    )),
                }
            }
            _ => {
                let id = account(arg(p, "account"))?;
                if !on(p, "yes") {
                    return Err(usage(
                        format!(
                            "deleting account {id} removes its Hosted Desk account and sign-ins and cannot be undone"
                        ),
                        "pass --yes once the person has agreed to it",
                    ));
                }
                Ok(Self::Delete(id))
            }
        }
    }

    fn request(&self) -> (&'static str, String, Option<Value>) {
        let of = |id: &str| format!("/admin/accounts/{}", percent_encode(id));
        match self {
            Self::Invite(name) => (
                "POST",
                "/admin/invites".into(),
                Some(json!({"displayName": name})),
            ),
            Self::InviteAgain(id) => (
                "POST",
                "/admin/invites".into(),
                Some(json!({"accountId": id})),
            ),
            Self::Access(id, on) => (
                "POST",
                format!("{}/access", of(id)),
                Some(json!({"on": on})),
            ),
            Self::Delete(id) => ("DELETE", of(id), None),
        }
    }
}

/// The file an invite link goes to. It is made before the invite, so a bad path costs no live link,
/// and goes again unless the link is in it.
struct LinkFile {
    path: PathBuf,
    file: File,
    keep: bool,
}

impl LinkFile {
    fn new(path: &Path) -> Result<Self, Failed> {
        let mut options = File::options();
        options.write(true).create_new(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let file = options.open(path).map_err(|e| {
            let problem = match e.kind() {
                std::io::ErrorKind::AlreadyExists => format!("{} already exists", path.display()),
                _ => format!("{} can't be made: {e}", path.display()),
            };
            let fix = "choose a new file for the invite link, in a folder you can write to";
            ("invite_file_failed", problem, fix.to_string())
        })?;
        Ok(Self {
            path: path.to_path_buf(),
            file,
            keep: false,
        })
    }

    fn write(&mut self, link: &str) -> std::io::Result<()> {
        self.file.write_all(format!("{link}\n").as_bytes())?;
        self.file.sync_all()?;
        self.keep = true;
        Ok(())
    }
}

impl Drop for LinkFile {
    fn drop(&mut self) {
        if !self.keep {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

/// What a command did: its text, and the same as data.
struct Did {
    text: String,
    account: String,
    data: Value,
}

fn refusal(status: u16, body: &str) -> Failed {
    let (problem, fix) = match status {
        401 => (
            "Hosted Desk did not accept the Ouro sign-in (401)".into(),
            "sign in again; if it keeps failing, the gateway's admin sign-in settings are wrong",
        ),
        403 => (
            "Hosted Desk refused the request (403)".into(),
            "sign in with an Ouro account that has the ouro.admin role",
        ),
        _ => {
            let body: Value = serde_json::from_str(body).unwrap_or_default();
            let why = text(&body, "message")
                .or_else(|| text(&body, "error"))
                .map(|why| format!(": {}", shown(why, 200)))
                .unwrap_or_default();
            (
                format!("Hosted Desk refused the request ({status}){why}"),
                "clear what it says, then run the command again",
            )
        }
    };
    ("hosted_desk_refused", problem, fix.into())
}

fn unexpected(what: &str) -> Failed {
    (
        "hosted_desk_unexpected",
        format!("Hosted Desk sent an unexpected {what} response, so what it did isn't known"),
        "look at the account in Hosted Desk before running this again".into(),
    )
}

fn carry_out(
    job: &Job,
    gateway: &str,
    trusted: bool,
    out_file: Option<&Path>,
    out: &mut Outside,
) -> Result<Did, Failed> {
    let Some(origin) = gateway_origin(gateway) else {
        return Err((
            "gateway_refused",
            format!(
                "the gateway must be a bare https origin, not {}",
                shown(gateway, 120)
            ),
            format!("pass one such as {DEFAULT_GATEWAY}"),
        ));
    };
    let default = origin == DEFAULT_GATEWAY;
    if !default && !trusted {
        return Err((
            "gateway_refused",
            format!(
                "{origin} is not {DEFAULT_GATEWAY}, and signing in sends it an Ouro admin token"
            ),
            "pass --trust-gateway only for a Hosted Desk we run, such as staging".into(),
        ));
    }
    let mut file = out_file.map(LinkFile::new).transpose()?;
    let token = sign_in(&origin, default.then_some(PRODUCTION_TENANT), out)
        .map_err(|why| ("sign_in_failed", why, SIGN_IN_FIX.to_string()))?;

    let (method, path, body) = job.request();
    let bearer = format!("Bearer {token}");
    let mut headers = vec![
        ("Authorization", bearer.as_str()),
        ("Accept", "application/json"),
    ];
    if body.is_some() {
        headers.push(("Content-Type", "application/json"));
    }
    let body = body.map(|body| body.to_string());
    let (status, answer) = out
        .web
        .send(
            method,
            &format!("{origin}{path}"),
            &headers,
            body.as_deref(),
        )
        .map_err(|why| {
            (
                "hosted_desk_unreachable",
                format!(
                    "Hosted Desk at {origin} gave no answer, so what it did isn't known: {why}"
                ),
                "look at the account in Hosted Desk before running this again".to_string(),
            )
        })?;
    if !(200..300).contains(&status) {
        let (code, problem, fix) = refusal(status, &answer);
        return Err((code, problem.replace(&token, "<the token>"), fix));
    }
    let answer: Value = serde_json::from_str(&answer).unwrap_or_default();
    let again = match job {
        Job::Access(id, _) => {
            let on = answer["deskAccess"]
                .as_bool()
                .ok_or_else(|| unexpected("access"))?;
            return Ok(Did {
                text: format!(
                    "Desk access for {id} is now {}.",
                    if on { "on" } else { "off" }
                ),
                account: id.clone(),
                data: json!({"account": id, "desk_access": on}),
            });
        }
        Job::Delete(id) => {
            if answer["deleted"] != true {
                return Err(unexpected("delete"));
            }
            let left = answer["deskRemoved"] == false;
            let leftover = match left {
                true => " Its desk could not be removed from the gateway; the gateway logged why.",
                false => "",
            };
            return Ok(Did {
                text: format!("Deleted account {id}.{leftover}"),
                account: id.clone(),
                data: json!({"account": id, "deleted": true, "desk_left_behind": left}),
            });
        }
        Job::Invite(_) => None,
        Job::InviteAgain(id) => Some(id.as_str()),
    };

    let (Some(link), Some(expires), Some(id)) = (
        text(&answer, "inviteUrl").filter(|url| is_https(url)),
        text(&answer, "expiresAt").map(|at| shown(at, 40)),
        text(&answer, "accountId")
            .filter(|id| is_account(id) && again.is_none_or(|again| again == *id)),
    ) else {
        return Err(unexpected("invite"));
    };
    let who = match job {
        Job::Invite(name) => format!("{} (account {id})", shown(name, 200)),
        _ => format!("account {id}"),
    };
    let lead = format!("Invite for {who}, single use, expires {expires}.");
    let mut data = json!({"account": id, "expires_at": expires});
    let text = if let Some(file) = file.as_mut() {
        let path = file.path.display().to_string();
        file.write(link).map_err(|e| {
            (
                "invite_file_failed",
                format!(
                    "the invite for account {id} was issued, but {path} could not be written: {e}"
                ),
                format!("issue a new link with `ouro-v2 desk invite --account {id}`"),
            )
        })?;
        data["file"] = json!(path);
        format!("{lead} The link is in {path} (mode 0600).")
    } else {
        data["invite_url"] = json!(link);
        format!("{lead}\n{link}")
    };
    Ok(Did {
        text,
        account: id.to_string(),
        data,
    })
}

/// Starts the computer's own way to open a page. One that stays in front, as some do until the
/// browser closes, is left to itself.
fn open_in_browser(url: &str) {
    let (program, before): (&str, &[&str]) = if cfg!(target_os = "macos") {
        ("open", &[])
    } else if cfg!(windows) {
        ("rundll32", &["url.dll,FileProtocolHandler"])
    } else {
        ("xdg-open", &[])
    };
    let mut command = std::process::Command::new(program);
    command
        .args(before)
        .arg(url)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    ouro_core::hooks::own_process_group(&mut command);
    // The address is on the screen already, for when this can't open it.
    let _ = command.spawn();
}

fn reply(action: &str, did: Result<Did, Failed>) -> ExecResult {
    let did = match did {
        Ok(did) => did,
        Err((code, problem, fix)) => {
            return finish(
                failure(action, code, problem, fix),
                "",
                &SecretRedactor::new(),
            );
        }
    };
    let first = did.text.lines().next().unwrap_or_default();
    let mut out = OutcomeBuilder::done(action, first);
    out.effect = AxEffect::Others;
    out.target = Some(AxRef {
        kind: "hosted-desk-account".into(),
        id: did.account,
        name: None,
    });
    out.postcondition = Postcondition {
        checked: true,
        holds: Some(true),
        how: "Hosted Desk answered with what it recorded".into(),
    };
    out.data = Some(did.data);
    // Not redacted: an invite's link is the answer.
    ExecResult::Outcome {
        outcome: Box::new(out),
        text: did.text,
    }
}

/// Runs the admin command `p`. The sign-in's address goes to `stdout` at once, as the person needs
/// it then, or to stderr beside JSON.
pub(crate) fn run(p: &Parsed, mut stdout: Stdout) -> Result<ExecResult, Usage> {
    let job = Job::of(p)?;
    let mut say = |line: &str| match stdout.as_mut().filter(|_| !p.json) {
        Some(to) => print(to, &format!("{line}\n")),
        None => say_err!("{line}"),
    };
    let mut outside = Outside {
        web: &Internet,
        open: &open_in_browser,
        say: &mut say,
        sign_in_within: SIGN_IN_WITHIN,
    };
    let did = carry_out(
        &job,
        flag(p, "gateway").unwrap_or(DEFAULT_GATEWAY),
        on(p, "trust-gateway"),
        flag(p, "out").map(Path::new),
        &mut outside,
    );
    Ok(reply(&p.command, did))
}

#[cfg(test)]
#[path = "desk_admin_tests.rs"]
mod tests;
