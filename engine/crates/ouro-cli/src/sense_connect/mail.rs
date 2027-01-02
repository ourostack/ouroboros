//! Mail: an address of the agent's own at the hosted mail service, and who it may write to.

use super::*;
use std::collections::BTreeMap;

/// Where the mail service answers when nobody names another.
pub(super) const SERVICE: &str = "https://mail.ouro.bot";

pub(super) const MAIL: Channel = Channel {
    id: "mail",
    name: "mail",
    options: &[
        "--agent-id",
        "--mailbox",
        "--work-substrate-url",
        "--keychain",
        "--private-key-id",
        "--autonomy-policy-file",
        "--health-listen",
    ],
    by_hand: "to change its token or who it may write to, edit the files that job names",
    stuck: "keep the login keychain unlocked",
    one_address: false,
};

/// The mail an agent gets. What isn't given stays as the job here has it.
pub(crate) struct Mail<'a> {
    /// Where the sense says whether it works. Not given, the one it has, or a free port.
    pub listen: Option<&'a str>,
    pub server: Option<&'a str>,
    /// Who it may write to, with spaces or commas between; `nobody` clears the list.
    pub may_write: Option<&'a str>,
    /// Whether to replace a key this Mac doesn't have.
    pub rotate: bool,
}

/// Gives the agent mail. `given` is the service's token, or empty for the one saved here, or JSON
/// with `token`, and v1's `v1Token`, `privateKeys` and `autonomousSendPolicy`. A token saved here is
/// newer than v1's, so v1's is only for when there is none.
pub(crate) fn mail(
    daemon: &Daemon,
    given: Result<impl AsRef<str>, String>,
    mail: &Mail,
) -> ExecResult {
    let mut asked = String::new();
    if let Some(Ok(at)) = mail.listen.map(str::parse::<SocketAddr>) {
        asked = format!(" --port {}", at.port());
    }
    if let Some(server) = mail.server {
        asked = format!("{asked} --server-url {}", shell_word(server));
    }
    if let Some(who) = mail.may_write {
        asked = format!("{asked} --may-write {}", shell_word(who));
    }
    if mail.rotate {
        asked = format!("{asked}{ROTATE}");
    }
    set_up(daemon, &MAIL, asked, |here| match given {
        Ok(given) => here.mail(given.as_ref().trim(), mail),
        Err(problem) => Err((problem, here.again())),
    })
}

const ROTATE: &str = " --rotate-missing-mail-keys";

/// What the login keychain takes in one item, once written.
// 3800: Claude 12-24, `security -i` was seen to break a line longer than 4096 bytes in two, and
// the command around the secret needs the rest; measured.
const LONGEST: usize = 3800;

/// The service's host is part of the name, so a token only ever goes to the service it was given
/// for. `sense-mail` reads it under the same name.
pub(super) fn token_account(server: &str) -> String {
    format!("senses/mail@{}", parts(server).1.to_ascii_lowercase())
}

pub(super) fn key_account(id: &str) -> String {
    format!("senses/mail-key/{id}")
}

/// People and domains an agent may write to.
#[derive(Default)]
struct Allowed {
    people: Vec<String>,
    domains: Vec<String>,
}

impl Allowed {
    fn read(said: &str) -> Result<Self, String> {
        let words: Vec<String> = said
            .split(|c: char| c.is_whitespace() || c == ',')
            .filter(|word| !word.is_empty())
            .map(str::to_ascii_lowercase)
            .collect();
        let mut allowed = Self::default();
        if words == ["nobody"] {
            return Ok(allowed);
        }
        if words.is_empty() {
            return Err(said.to_string());
        }
        for word in words {
            let (person, domain) = word.rsplit_once('@').unwrap_or(("", &word));
            let label = |l: &str| {
                !l.is_empty() && l.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
            };
            let plain = |b: u8| b.is_ascii_alphanumeric() || b"._%+-'".contains(&b);
            if !domain.contains('.') || !domain.split('.').all(label) || !person.bytes().all(plain)
            {
                return Err(word);
            }
            match person {
                "" => allowed.domains.push(domain.to_string()),
                _ => allowed.people.push(word),
            }
        }
        Ok(allowed)
    }

    fn of(policy: &Value) -> Self {
        let list = |key: &str| -> Vec<String> {
            let all = policy[key].as_array().into_iter().flatten();
            all.filter_map(Value::as_str).map(str::to_string).collect()
        };
        Self {
            people: list("allowedRecipients"),
            domains: list("allowedDomains"),
        }
    }

    fn names(&self) -> Vec<String> {
        let domains = self.domains.iter();
        let domains = domains.map(|d| format!("anyone at {}", d.trim_start_matches('@')));
        self.people.iter().cloned().chain(domains).collect()
    }
}

/// A port nobody has to choose: only this Mac asks there whether mail works.
fn free_port() -> Result<SocketAddr, Stop> {
    let on = |port| SocketAddr::from(([127, 0, 0, 1], port));
    // 18795 is the docs' example; 100 to try: Claude 12-24, more than the agents on one Mac; a guess.
    let mut ports = (18795..18895).map(on);
    let free = ports.find(|at| free_to_listen(*at, *at).is_ok());
    free.map_or_else(
        || free_to_listen(on(18795), on(18795)).map(|()| on(18795)),
        Ok,
    )
}

impl Connect<'_> {
    pub(super) fn mail(&self, given: &str, mail: &Mail) -> Result<ExecResult, Stop> {
        let given_at = mail.listen.map(|listen| {
            let at = listen.parse::<SocketAddr>().ok();
            at.filter(|at| at.ip().is_loopback()).ok_or(listen)
        });
        let given_at = given_at.transpose().map_err(|listen| {
            (
                format!("`{listen}` is not a port of this Mac alone, such as 127.0.0.1:18795; nothing was changed"),
                "give the port with `--port`".into(),
            )
        })?;
        let had = self.option("--work-substrate-url");
        let server = mail.server.or(had.as_deref()).unwrap_or(self.api);
        let server = server.trim_end_matches('/');
        let safe = server == self.api || parts(server).0 == "https" && reachable(server);
        if !safe || parts(server).1.contains('@') {
            return Err((
                format!(
                    "the token only goes to an https address, so not to {server}; nothing was changed"
                ),
                "give `--server-url` the mail service's https address, or leave it out".into(),
            ));
        }
        let may_write = mail.may_write.map(Allowed::read).transpose().map_err(|word| {
            (
                format!("`{word}` is neither an address nor a domain; nothing was changed"),
                "give `--may-write` addresses or domains, such as sam@example.com or example.com, or `nobody`".to_string(),
            )
        })?;
        let from_v1: Value = match given.starts_with('{') {
            true => serde_json::from_str(given).map_err(|_| {
                (
                    "what was given is neither a token nor v1's mail settings; nothing was changed"
                        .to_string(),
                    self.again(),
                )
            })?,
            false => json!({ "token": given }),
        };
        let kept = self.policy(may_write.is_some(), &from_v1["autonomousSendPolicy"])?;
        let ready = self.ready()?;

        let service = format!("ouroboros-v2.{}", self.agent);
        let locked = |e: String| {
            (
                format!("the login keychain can't be used: {e}"),
                "unlock the login keychain, then run this again; nothing was changed".into(),
            )
        };
        let account = token_account(server);
        let host = parts(server).1;
        let token = match from_v1["token"].as_str().unwrap_or_default().trim() {
            "" => {
                let saved = self.keychain.get(&service, &account).map_err(locked)?;
                saved.or_else(|| from_v1["v1Token"].as_str().map(str::to_string))
            }
            token => Some(token.to_string()),
        };
        let token = token.ok_or_else(|| {
            (
                format!("no token for {host} is saved on this Mac; nothing was changed"),
                format!(
                    "run `{0}{1}` in a terminal, which asks for it, or put it in a file and run `{0}{1} --api-key-file <path>`",
                    self.command(),
                    self.asked
                ),
            )
        })?;
        let hosted = Hosted {
            server,
            token: &token,
        };
        let refused = |(status, problem): (u16, String)| match status {
            401 | 403 => (
                format!("{host} does not take this token"),
                format!(
                    "get the right one from whoever runs the mail service, put it in a file and run `{}{} --api-key-file <path>`",
                    self.command(),
                    self.asked
                ),
            ),
            _ => (format!("{host} could not be used: {problem}"), self.again()),
        };
        let messages = format!("v1/mail/{}/messages", self.agent);
        hosted.ask("GET", &messages, None).map_err(|e| {
            let (problem, fix) = refused(e);
            (format!("{problem}; nothing was changed"), fix)
        })?;
        let now = self
            .option("--health-listen")
            .and_then(|now| now.parse().ok());
        let now: Option<SocketAddr> = match now {
            Some(_) if self.job()?.loaded(self.run) => now,
            _ => None,
        };
        let at = match given_at.or(now) {
            Some(at) if now == Some(at) => at,
            Some(at) => {
                free_to_listen(at, at)?;
                at
            }
            None => free_port()?,
        };
        let listen = &at.to_string();

        // First what can be saved again; the service gives a new key only once.
        self.save(&service, &account, &token).map_err(locked)?;
        let half = |problem: String| {
            (
                format!("the mail service's token is saved, and the rest is not done: {problem}"),
                self.again(),
            )
        };
        let mut ids = self.options_named("--private-key-id");
        for (id, pem) in keys(&from_v1["privateKeys"]) {
            self.save(&service, &key_account(&id), &pem).map_err(half)?;
            ids.push(id);
        }
        let ensure = json!({"agentId": self.agent});
        let mut mailbox = hosted
            .ask("POST", "v1/mailboxes/ensure", Some(ensure))
            .map_err(refused)?;
        ids.extend(self.keep_new(&service, &mailbox)?);
        let current = mailbox["mailbox"]["keyId"].as_str().unwrap_or_default();
        let has = |id: &str| matches!(self.keychain.get(&service, &key_account(id)), Ok(Some(_)));
        if !has(current) {
            if !mail.rotate {
                return Err((
                    format!(
                        "`{}` has a mailbox already, and the key that opens it is not on this Mac; the mail service's token is saved, and mail is not set up",
                        self.agent
                    ),
                    format!(
                        "run this on the machine that has its mail, or give it a new key here with `{}{}{ROTATE}`; mail it already has can't be read without the old one",
                        self.command(),
                        self.asked
                    ),
                ));
            }
            let rotate = json!({"agentId": self.agent, "rotateMailbox": true,
                "reason": "the key is not on the machine that has its mail"});
            mailbox = hosted
                .ask("POST", "v1/mailboxes/rotate-keys", Some(rotate))
                .map_err(refused)?;
            ids.extend(self.keep_new(&service, &mailbox)?);
        }
        // An earlier run may have saved it and stopped before the job was written.
        ids.extend(mailbox["mailbox"]["keyId"].as_str().map(str::to_string));
        ids.sort();
        ids.dedup();
        ids.retain(|id| has(id));
        let address = mailbox["mailboxAddress"].as_str().unwrap_or_default();
        if address.is_empty() || ids.is_empty() {
            return Err(half(format!("{host} gave no mailbox and key")));
        }

        let policy = self.write_policy(kept, may_write, address).map_err(half)?;
        ouro_daemon::agent_json::enable_sense(self.bundle, "mail", Some(("health_listen", listen)))
            .map_err(half)?;
        let file = self.policy_file();
        let file = file.to_string_lossy();
        let mut options = vec!["--agent-id", self.agent, "--mailbox", address];
        options.extend(["--work-substrate-url", server, "--keychain", &service]);
        options.extend(ids.iter().flat_map(|id| ["--private-key-id", id]));
        options.extend(["--autonomy-policy-file", &file, "--health-listen", listen]);
        self.start_job(&ready, &options).map_err(half)?;

        let writes = self.writes_to(&policy);
        let waits = format!(
            "Mail from a new address waits, yours and your friends' included, until `{}` lets it in: ask for that in `ouro chat {}`.",
            self.agent,
            ouro_core::ouro_cli::agent_word(self.bundle)
        );
        let data = json!({"sense": "mail", "address": address, "server": server,
            "may_write": Allowed::of(&policy).names(), "listen": listen});
        if self.taken(&ready).map_err(half)? {
            let rest = format!(" Its address is {address}. {writes} {waits}");
            return Ok(self.queued("Mail", &rest, data));
        }
        self.listens()?;
        let text = format!(
            "`{}` has mail: {address}. To try it, send an email there. {writes} {waits}",
            self.agent
        );
        Ok(self.outcome(OutcomeState::Done, data, text))
    }

    /// Saves a secret and checks that the keychain gives it back.
    pub(super) fn save(&self, service: &str, account: &str, secret: &str) -> Result<(), String> {
        let written = secret.len() + secret.bytes().filter(|b| b"\\\"".contains(b)).count();
        if written > LONGEST {
            return Err(format!("{account} is too long for the login keychain"));
        }
        self.keychain.set(service, account, secret)?;
        match self.keychain.get(service, account)? {
            Some(saved) if saved == secret => Ok(()),
            _ => Err(format!("the login keychain did not keep {account}")),
        }
    }

    /// Saves the keys in `answer`, which the service gives only this once.
    fn keep_new(&self, service: &str, answer: &Value) -> Result<Vec<String>, Stop> {
        let mut ids = vec![];
        for (id, pem) in keys(&answer["generatedPrivateKeys"]) {
            let mut problem = None;
            let mut told = false;
            let kept = (self.wait_for_mail_key)(self.limit, self.pause, &mut || {
                problem = self.save(service, &key_account(&id), &pem).err();
                if let Some(problem) = problem.as_ref().filter(|_| !told) {
                    crate::printing::say_err!(
                        "The login keychain didn't take the mailbox's key ({problem}). Unlock it now; this keeps trying."
                    );
                    told = true;
                }
                problem.is_none()
            });
            if !kept {
                return Err((
                    format!(
                        "the mail service gave `{}` a key, which it does only once, and it could not be saved: {}",
                        self.agent,
                        problem.unwrap_or_default()
                    ),
                    format!(
                        "unlock the login keychain, then run `{}{}{ROTATE}` for a new key",
                        self.command(),
                        self.asked.replace(ROTATE, "")
                    ),
                ));
            }
            ids.push(id);
        }
        Ok(ids)
    }

    pub(super) fn policy_file(&self) -> PathBuf {
        self.own().join("may-write.json")
    }

    /// The policy it has here, or v1's. One that can't be read only stops this when nothing
    /// takes its place.
    fn policy(&self, replaced: bool, from_v1: &Value) -> Result<Value, Stop> {
        let file = self.policy_file();
        let text = match std::fs::read_to_string(&file) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(from_v1.clone()),
            Err(_) => String::new(),
        };
        match serde_json::from_str::<Value>(&text) {
            Ok(policy) if policy.is_object() => Ok(policy),
            _ if replaced => Ok(Value::Null),
            _ => Err((
                format!(
                    "{}, which says who `{}` may write to, can't be read; nothing was changed",
                    file.display(),
                    self.agent
                ),
                format!(
                    "say it again with `{} --may-write <address or domain>`",
                    self.command()
                ),
            )),
        }
    }

    /// Always writes one, because the sense lets everything out without it.
    fn write_policy(
        &self,
        kept: Value,
        may_write: Option<Allowed>,
        address: &str,
    ) -> Result<Value, String> {
        let mut policy = match kept.is_object() {
            true => kept,
            false => json!({
                "schemaVersion": 1,
                "policyId": format!("mail_auto_{}", self.agent),
                "enabled": true,
                "killSwitch": false,
                "allowedRecipients": [],
                "allowedDomains": [],
                // 3 people, 2 a minute: docs/agent-mail-setup.md's example; a guess that keeps a
                // runaway agent small.
                "maxRecipientsPerMessage": 3,
                "rateLimit": {"maxSends": 2, "windowMs": 60_000},
            }),
        };
        policy["agentId"] = json!(self.agent);
        policy["mailboxAddress"] = json!(address);
        if let Some(Allowed { people, domains }) = may_write {
            policy["enabled"] = json!(true);
            policy["allowedRecipients"] = json!(people);
            policy["allowedDomains"] = json!(domains);
        }
        let file = self.policy_file();
        let new = file.with_extension("new");
        std::fs::create_dir_all(self.own())
            .and_then(|()| std::fs::write(&new, format!("{policy:#}\n")))
            .and_then(|()| std::fs::rename(&new, &file))
            .map_err(|e| format!("can't write {}: {e}", file.display()))?;
        Ok(policy)
    }

    fn writes_to(&self, policy: &Value) -> String {
        let names = Allowed::of(policy).names();
        let change = format!(
            "`{} --may-write <address or domain>`, once for each",
            self.command()
        );
        if policy["killSwitch"] == true {
            return format!(
                "It writes to nobody while `killSwitch` is on in {}.",
                self.policy_file().display()
            );
        }
        if names.is_empty() || policy["enabled"] != true {
            return format!("It writes to nobody; to let it, run {change}.");
        }
        format!(
            "It writes only to {}; to replace that list, run {change}, or with `nobody` to empty it.",
            names.join(", ")
        )
    }
}

/// Private keys by their ID, each on one line, as the keychain needs it; `sense-mail` puts the
/// line breaks back.
fn keys(from: &Value) -> BTreeMap<String, String> {
    let all = from.as_object().into_iter().flatten();
    all.filter_map(|(id, pem)| {
        let pem = pem.as_str()?.trim().replace("\r\n", "\n");
        Some((id.clone(), pem.replace('\n', "\\n")))
    })
    .collect()
}

/// The hosted mail service.
struct Hosted<'a> {
    server: &'a str,
    token: &'a str,
}

impl Hosted<'_> {
    /// Its answer, or the HTTP status (0 for no answer) and what went wrong. It follows no
    /// redirect, which would take the token elsewhere.
    fn ask(&self, method: &str, path: &str, body: Option<Value>) -> Result<Value, (u16, String)> {
        let agent = ureq::AgentBuilder::new().redirects(0).build();
        let request = agent
            .request(method, &format!("{}/{path}", self.server))
            .set("Authorization", &format!("Bearer {}", self.token))
            // 20 s: Claude 12-24, someone is waiting at a prompt; a guess.
            .timeout(Duration::from_secs(20));
        let answer = match body {
            Some(body) => request
                .set("Content-Type", "application/json")
                .send_string(&body.to_string()),
            None => request.call(),
        };
        let (status, answer) = match answer {
            Ok(answer) | Err(ureq::Error::Status(_, answer)) => (answer.status(), answer),
            Err(ureq::Error::Transport(e)) => {
                return Err((0, format!("no connection ({})", e.kind())));
            }
        };
        let answer = answer.into_string().unwrap_or_default();
        let answer: Value = serde_json::from_str(&answer).unwrap_or_default();
        match (status, answer["ok"] == true) {
            (300..=399, _) => Err((status, "it sends this on to another address".into())),
            (200..=299, true) => Ok(answer),
            (200..=299, false) => Err((0, "what answers there is not the mail service".into())),
            _ => {
                let says = answer["error"].as_str().unwrap_or("no reason given");
                let says = says.replace(self.token, "<the token>");
                Err((status, format!("HTTP {status}, {says}")))
            }
        }
    }
}
