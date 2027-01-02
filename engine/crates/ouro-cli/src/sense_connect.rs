//! `ouro-v2 senses --connect <channel>`: sets a channel up with the job that listens for it.
//! Telegram gets a bot of its own, and running it again with a new token replaces the old one.
//! iMessage gets BlueBubbles' password, and a new one replaces the old one.
//! Mail gets the mail service's token, and keeps each key that opens the mailbox.
//! Teams gets a bot's app ID and client secret, and a new secret replaces the old one.
//! Voice gets a Twilio number, and a new token or OpenAI key replaces the old one.
//! A2A gets an address other agents can write to, and running it again can change that address.

use crate::ax::{AxRef, OutcomeBuilder, OutcomeState, Postcondition};
use crate::backup_cli::reply;
use crate::restart_cli::{self, COMES_BACK, answering_since, turns_running, wait};
use crate::{ExecResult, failure, live_client_for, next_step};
use ouro_core::ouro_cli::{agent_word, shell_word};
use ouro_core::{OsRng, random_hex};
use ouro_daemon::Daemon;
use ouro_daemon::control_api::read_descriptor;
use ouro_daemon::credentials::{KeychainBackend, OsKeychain};
use ouro_daemon::heart::copies::{self, ChannelClaim, Claimed, Place};
use ouro_daemon::heart::launchd::{self, Runner, Service};
use ouro_daemon::sense_bridge::ensure_sense_token;
use ouro_daemon::senses::teams_endpoint::{self, Controller, Unready};
use serde_json::{Value, json};
use std::cell::RefCell;
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

mod carry;
pub(crate) use carry::{bring, keep, not_set_up};
mod mail;
pub(crate) use mail::{Mail, mail};
mod voice;
pub(crate) use voice::{Line, voice};

const TELEGRAM: &str = "https://api.telegram.org";
/// Where the bot's token is in the keychain; `sense-telegram` looks there.
const ACCOUNT: &str = "senses/telegram";
/// Where BlueBubbles' password and the secret its posts carry are in the keychain;
/// `sense-imessage` looks there.
const PASSWORD: &str = "senses/imessage";
/// Where BlueBubbles answers unless its own settings say otherwise.
const BLUEBUBBLES: &str = "http://127.0.0.1:1234";
const WEBHOOK: &str = "senses/imessage-webhook";
/// Who gives a Teams bot its tokens.
const MICROSOFT: &str = "https://login.microsoftonline.com";
/// Where the bot's client secret is in the keychain; `sense-teams` looks there.
const SECRET: &str = "senses/teams";
/// What Microsoft answers when an app is not in the directory it was looked for in.
const NOT_THERE: u64 = 700_016;
/// 3 s: Claude 12-24, a second program on the same bot shows within about one; a guess.
const HOLDS: Duration = Duration::from_secs(3);
/// 4 min: Claude 12-24, a daemon's 2 minutes for its vault, 90 s to settle and some for git; a sum.
const HEARS: Duration = Duration::from_secs(240);
/// 20 min: Claude 12-24, a copy on its own writes a note every 15 minutes; a guess.
const LATELY_S: u64 = 20 * 60;

/// Where an agent's card is on the address it is reached at.
const CARD: &str = "/.well-known/agent-card.json";

/// What stopped it, and what to do.
type Stop = (String, String);
type ClaimResult = Result<Option<ChannelClaim>, String>;

/// A channel this sets up.
struct Channel {
    /// What its sense is called; its program is `sense-<id>`.
    id: &'static str,
    /// What people call it.
    name: &'static str,
    /// The options its job is written with. A job at its place with any other was set up by hand.
    options: &'static [&'static str],
    /// How to change a job set up by hand.
    by_hand: &'static str,
    /// What to try when it is set up and does not work.
    stuck: &'static str,
    /// Its messages all go to one address, so a second machine that has it takes none of them.
    one_address: bool,
}

const TELEGRAM_BOT: Channel = Channel {
    id: "telegram",
    name: "Telegram",
    options: &["--bot-token-keychain", "--offset-file"],
    by_hand: "to change its bot, put the new token in the file that job names",
    stuck: "stop any other program that uses this bot",
    one_address: false,
};

const AGENTS: Channel = Channel {
    id: "a2a",
    name: "A2A",
    options: &["--agent-name", "--listen", "--public-url", "--seen-dir"],
    by_hand: "to change its address, edit that job",
    stuck: "unlock the login keychain, where its key is",
    one_address: false,
};

const MESSAGES: Channel = Channel {
    id: "imessage",
    name: "iMessage",
    options: &["--listen", "--server-url", "--staging-dir", "--keychain"],
    by_hand: "to change its password, put the new one in the file that job names",
    stuck: "keep BlueBubbles and Messages open and the login keychain unlocked",
    one_address: false,
};

const TEAMS: Channel = Channel {
    id: "teams",
    name: "Teams",
    options: &[
        "--app-id",
        "--listen",
        "--app-secret-keychain",
        "--staging-dir",
        "--allowed-tenant",
        "--token-url",
    ],
    by_hand: "to change its secret, put the new one in the file that job names",
    stuck: "keep the login keychain unlocked",
    one_address: true,
};

/// The Teams bot an agent gets. What isn't given stays as the job here has it.
pub(crate) struct Bot<'a> {
    pub app_id: Option<&'a str>,
    /// The organisation whose people it works with, or several with spaces between.
    pub tenant: Option<&'a str>,
    pub listen: &'a str,
    /// The https address that leads to `listen`.
    pub public: Option<&'a str>,
}

/// Gives the agent the Teams `bot`, with its client `secret`, or the one it has when that is empty.
pub(crate) fn teams(
    daemon: &Daemon,
    secret: Result<impl AsRef<str>, String>,
    bot: &Bot,
) -> ExecResult {
    let mut asked = String::new();
    let port = bot.listen.parse::<SocketAddr>().ok();
    let port = port.map(|at| at.port().to_string());
    let given = [
        ("--app-id", bot.app_id),
        ("--tenant", bot.tenant),
        ("--port", port.as_deref()),
        ("--public-url", bot.public),
    ];
    for (flag, value) in given {
        if let Some(value) = value {
            asked = format!("{asked} {flag} {}", shell_word(value));
        }
    }
    set_up(daemon, &TEAMS, asked, |here| match secret {
        Ok(secret) => here.teams(secret.as_ref().trim(), bot),
        Err(problem) => Err((problem, here.again())),
    })
}

/// Gives the agent the Telegram bot `token` belongs to.
pub(crate) fn telegram(daemon: &Daemon, token: Result<impl AsRef<str>, String>) -> ExecResult {
    set_up(daemon, &TELEGRAM_BOT, String::new(), |here| match token {
        Ok(token) => here.telegram(token.as_ref().trim()),
        Err(problem) => Err((problem, here.again())),
    })
}

/// Gives the agent the messages of this Mac's Messages app, through BlueBubbles, which posts them to
/// `listen`. It is at `server`, or else where the job here finds it.
pub(crate) fn imessage(
    daemon: &Daemon,
    password: Result<impl AsRef<str>, String>,
    server: Option<&str>,
    listen: &str,
) -> ExecResult {
    let mut asked = String::new();
    if let Some(server) = server {
        asked = format!(" --server-url {}", shell_word(server));
    }
    if let Ok(at) = listen.parse::<SocketAddr>() {
        asked = format!("{asked} --port {}", at.port());
    }
    set_up(daemon, &MESSAGES, asked, |here| match password {
        Ok(password) => here.imessage(password.as_ref().trim(), server, listen),
        Err(problem) => Err((problem, here.again())),
    })
}

/// Lets other agents write to this one, on `listen` here and at `public` from where they are.
pub(crate) fn a2a(daemon: &Daemon, listen: &str, public: Option<&str>) -> ExecResult {
    let mut asked = String::new();
    if let Ok(at) = listen.parse::<SocketAddr>() {
        asked = format!(" --host {} --port {}", at.ip(), at.port());
    }
    if let Some(public) = public {
        asked = format!("{asked} --public-url {}", shell_word(public));
    }
    set_up(daemon, &AGENTS, asked, |here| here.a2a(listen, public))
}

fn set_up(
    daemon: &Daemon,
    channel: &Channel,
    asked: String,
    how: impl FnOnce(&Connect) -> Result<ExecResult, Stop>,
) -> ExecResult {
    on_this(daemon, channel, asked, |here| {
        if !cfg!(target_os = "macos") {
            return here.failed((
                "this sets up a launchd job, so it only works on a Mac".into(),
                format!(
                    "run `{}` under this system's own service manager; \
                     docs/migrations/v1-to-v2-cutover.md in ourostack/ouroboros has its options",
                    here.program()
                ),
            ));
        }
        how(here).unwrap_or_else(|stop| here.failed(stop))
    })
}

/// Does `what` with `channel` on this computer.
fn on_this<T>(
    daemon: &Daemon,
    channel: &Channel,
    asked: String,
    what: impl FnOnce(&Connect) -> T,
) -> T {
    let bundle = daemon.bundle().root();
    let agent = daemon.bundle().agent.name.as_str();
    let bin = crate::updater::default_install_dir().unwrap_or_default();
    let here = Connect {
        channel,
        asked,
        card: &|url| card(url),
        run: &launchd::system,
        line_unwatched: &crate::push_line_check::needed,
        keychain: &OsKeychain,
        api: match channel.id {
            "teams" => MICROSOFT,
            "mail" => mail::SERVICE,
            "voice" => voice::SERVICE,
            _ => TELEGRAM,
        },
        openai: voice::OPENAI,
        proves: &teams_endpoint::prove,
        rings: &voice::rings,
        agents_dir: &launchd::agents_dir(),
        bin: &bin,
        agent,
        bundle,
        turns: &|| turns_running(bundle),
        started: &|| answering_since(bundle),
        restart: &|ready| match ready.by_launchd {
            true => restart_cli::submit(agent, bundle, false),
            false => restart_cli::start_again(bundle, ready.busy),
        },
        copies: &|| copies::report(bundle, daemon.clock().now_ms()),
        claim: &|sense, gone| {
            let place = Place::of(bundle);
            let claim = |place| copies::claim(&place, sense, daemon.clock().now_ms(), gone);
            place.map(claim).transpose()
        },
        give_back: &|claimed| {
            Place::of(bundle).map_or(Ok(()), |place| copies::give_back(&place, claimed))
        },
        theirs: &RefCell::default(),
        unrecorded: &RefCell::default(),
        senses: &|| {
            let (_, client) = live_client_for(bundle).ok_or("the daemon does not answer")?;
            client.senses()
        },
        hears: &|| {
            let now = live_client_for(bundle).and_then(|(_, client)| client.senses().ok());
            now.is_some_and(|now| now["hears_copies"] == true)
        },
        pause: Duration::from_millis(500),
        limit: COMES_BACK,
        wait_for_mail_key: |limit, pause, attempt| wait(limit, pause, attempt),
        hears_limit: HEARS,
        holds: HOLDS,
        bringing: None,
        stopped_there: false,
        brought: false,
    };
    what(&here)
}

struct Connect<'a> {
    channel: &'a Channel,
    /// The options of `ouro connect` that ask for this again, each after a space.
    asked: String,
    /// The agent card at an address, when one is there.
    card: &'a dyn Fn(&str) -> Option<Value>,
    /// Whether an address leads to a sense, by its health and the bot it serves.
    proves: &'a dyn Fn(&str, &str, &str) -> Result<(), Unready>,
    /// Whether an address leads to the sense that holds a Twilio token.
    rings: &'a dyn Fn(&str, SocketAddr, &str) -> Result<(), String>,
    run: Runner<'a>,
    /// Whether this Mac needs the job that finds a dead line to Apple, and goes without it.
    line_unwatched: &'a dyn Fn() -> bool,
    keychain: &'a dyn KeychainBackend,
    api: &'a str,
    openai: &'a str,
    agents_dir: &'a Path,
    /// The folder the programs are installed in.
    bin: &'a Path,
    agent: &'a str,
    bundle: &'a Path,
    turns: &'a dyn Fn() -> Option<usize>,
    started: &'a dyn Fn() -> u64,
    /// Restarts the daemon, through launchd when that runs it.
    restart: &'a dyn Fn(&Ready) -> Result<(), String>,
    /// What the agent's copies on other machines last said, as [`copies::report`] gives it.
    copies: &'a dyn Fn() -> Value,
    /// Makes this computer the one that has a sense's channel ([`copies::claim`]); `None` without
    /// other computers to ask.
    claim: &'a dyn Fn(&str, &[&str]) -> ClaimResult,
    give_back: &'a dyn Fn(&Claimed) -> Result<(), String>,
    /// The computer that took the channel just before this one tried to.
    theirs: &'a RefCell<Option<String>>,
    /// Why a channel that works here has no record that it is this computer's.
    unrecorded: &'a RefCell<Option<String>>,
    senses: &'a dyn Fn() -> Result<Value, String>,
    pause: Duration,
    /// Whether the daemon has read lately what its copies on other machines are doing.
    hears: &'a dyn Fn() -> bool,
    limit: Duration,
    wait_for_mail_key: fn(Duration, Duration, &mut dyn FnMut() -> bool) -> bool,
    hears_limit: Duration,
    holds: Duration,
    /// Set while [`bring`] sets up several channels: what the one restart they share needs.
    bringing: Option<&'a RefCell<Option<Ready>>>,
    /// A person's word, given to [`bring`], that no other computer runs the agent any more.
    stopped_there: bool,
    /// [`bring`] asked for this, even where `bringing` was cleared.
    brought: bool,
}

/// The other machine that has a channel.
struct Holder {
    machine: String,
    /// How long ago it was last heard from.
    seen_s: u64,
    /// Its last note says that it worked there, not that it was connected just then.
    worked: bool,
}

impl Holder {
    /// Whether it has gone quiet, without saying that it stopped.
    fn silent(&self) -> bool {
        self.seen_s >= copies::SILENT / 1000
    }
}

/// Which of the other `copies` has the channel `id`: the one heard from last, whose
/// silence is also the longest to wait out.
fn holder(copies: &[Value], id: &str) -> Option<Holder> {
    let has = |c: &&Value| {
        let senses = c["senses"].as_array();
        c["here"] == false
            && c["stopped"] != true
            && senses.is_some_and(|all| all.iter().any(|s| s == id))
    };
    let seen = |c: &Value| c["seen_s_ago"].as_u64().unwrap_or_default();
    let found = copies.iter().filter(has).min_by_key(|c| seen(c))?;
    Some(Holder {
        machine: found["name"].as_str()?.into(),
        seen_s: seen(found),
        worked: false,
    })
}

/// Which of the other `copies` may still have the channel `id`, though its last note doesn't name
/// it as connected: a note can go out while a sense restarts, and the sense is back right after.
fn may_hold(copies: &[Value], id: &str) -> Option<Holder> {
    let named: Vec<Value> = copies
        .iter()
        .cloned()
        .map(|mut c| {
            c["senses"] = c["senses_worked"].take();
            c
        })
        .collect();
    holder(&named, id).map(|holder| Holder {
        worked: true,
        ..holder
    })
}

/// `2 minutes`, rounded up, so that waiting this long is always enough.
fn minutes(s: u64) -> String {
    match s.div_ceil(60).max(1) {
        1 => "1 minute".into(),
        n => format!("{n} minutes"),
    }
}

/// How long until a machine that has been silent for `s` seconds no longer counts.
fn minutes_left(s: u64) -> String {
    minutes(LATELY_S.saturating_sub(s))
}

/// What holds once nothing stands in the way of setting a channel up.
#[derive(Clone, Copy)]
struct Ready {
    /// The daemon has this sense already, so it needs no restart.
    bound: bool,
    by_launchd: bool,
    busy: bool,
}

impl Connect<'_> {
    fn telegram(&self, token: &str) -> Result<ExecResult, Stop> {
        let ready = self.ready()?;
        let bot = self.bot(token)?;
        let service = format!("ouroboros-v2.{}", self.agent);
        self.keychain.set(&service, ACCOUNT, token).map_err(|e| {
            (
                format!("the token was not saved in the keychain: {e}"),
                "unlock the login keychain, then run this again; nothing was changed".into(),
            )
        })?;
        let half = |problem: String| {
            (
                format!("the bot's token is saved, and the rest is not done: {problem}"),
                self.again(),
            )
        };
        ouro_daemon::agent_json::enable_sense(self.bundle, "telegram", None).map_err(half)?;
        // Each bot numbers its own messages, so another bot's place would skip some of this one's.
        let id = token.split(':').next().unwrap_or_default();
        let offset = self.own().join(format!("offset-{id}"));
        let offset = offset.to_string_lossy();
        let options = ["--bot-token-keychain", &service, "--offset-file", &offset];
        self.start_job(&ready, &options).map_err(half)?;
        let data = json!({
            "sense": "telegram",
            "bot": format!("@{bot}"),
            "url": format!("https://t.me/{bot}"),
        });
        if self.taken(&ready).map_err(half)? {
            return Ok(self.queued(&format!("@{bot}"), "", data));
        }
        self.listens()?;
        let agent = agent_word(self.bundle);
        let text = format!(
            "`{}` is on Telegram as @{bot}. It holds messages from people it doesn't know: send it one, then tell it in `ouro chat {agent}` that it was you.",
            self.agent
        );
        Ok(self.outcome(OutcomeState::Done, data, text))
    }

    fn imessage(
        &self,
        password: &str,
        server: Option<&str>,
        listen: &str,
    ) -> Result<ExecResult, Stop> {
        let server = server.map(str::to_string);
        let server = server.or_else(|| self.option("--server-url"));
        let server = server.unwrap_or_else(|| BLUEBUBBLES.into());
        let server = server.trim_end_matches('/');
        let at = listen.parse::<SocketAddr>().ok();
        let at = at.filter(|at| at.ip().is_loopback()).ok_or_else(|| {
            (
                format!("`{listen}` is not a port of this Mac alone, such as 127.0.0.1:18790; nothing was changed"),
                "give the port with `--port`".into(),
            )
        })?;
        if parts(server).0 != "http" || !on_this_mac(server) {
            return Err((
                format!(
                    "{server} is not a BlueBubbles on this Mac, and it has to run where the agent does; nothing was changed"
                ),
                "give `--server-url` its local address, such as http://127.0.0.1:1234".into(),
            ));
        }
        let ready = self.ready()?;
        let texts = BlueBubbles { server, password };
        let account = self.account(&texts)?;
        let hooks = texts
            .ask("GET", "webhook", None)
            .map_err(|e| self.refused(&texts, e))?;
        let hooks: Vec<(Value, String)> = hooks
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|h| Some((h["id"].clone(), h["url"].as_str()?.to_string())))
            .collect();
        let now = self.option("--listen").and_then(|now| now.parse().ok());
        let own_port = now.map(|now: SocketAddr| now.port());
        // Two agents that get the same texts would both answer them.
        let other = hooks.iter().find_map(|(_, url)| {
            let to_an_agent =
                url.contains("/webhook?secret=") || url.contains("/bluebubbles-webhook");
            let port = local_port(url).filter(|port| to_an_agent && Some(*port) != own_port)?;
            // One that is stopped listens there again when it starts.
            match self.job_on(port) {
                Some(job) => Some((port, Listener::There, Some(job))),
                None => match listener_of(url) {
                    Listener::Gone => None,
                    listener => Some((port, listener, None)),
                },
            }
        });
        if let Some((port, Listener::Unclear(why), _)) = &other {
            return Err((
                format!(
                    "another agent on this Mac may already get these texts, on port {port}: a test connection there didn't settle it ({why}); nothing was changed"
                ),
                format!(
                    "run this again in a minute; if it says the same and `sudo lsof -nP -iTCP:{port} -sTCP:LISTEN` names no program, delete the webhook for port {port} in BlueBubbles first"
                ),
            ));
        }
        if let Some((port, _, job)) = other {
            let which = job.map_or_else(
                || format!("`lsof -nP -iTCP:{port} -sTCP:LISTEN` names its program"),
                |job| format!("its job is {}", job.display()),
            );
            return Err((
                format!(
                    "another agent on this Mac already gets these texts, on port {port}, and both would answer them; nothing was changed"
                ),
                format!("take iMessage from that agent first ({which}), then run this again"),
            ));
        }
        if !(own_port == Some(at.port()) && self.job()?.loaded(self.run)) {
            free_to_listen(at, at)?;
        }

        let service = format!("ouroboros-v2.{}", self.agent);
        let locked = |e: String| {
            (
                format!("the password was not saved in the keychain: {e}"),
                "unlock the login keychain, then run this again; nothing was changed".into(),
            )
        };
        let secret = self.keychain.get(&service, WEBHOOK).map_err(locked)?;
        let secret = secret.unwrap_or_else(|| random_hex(&OsRng, 32));
        for (account, value) in [(WEBHOOK, secret.as_str()), (PASSWORD, password)] {
            self.keychain
                .set(&service, account, value)
                .map_err(locked)?;
        }
        let half = |problem: String| {
            (
                format!("BlueBubbles' password is saved, and the rest is not done: {problem}"),
                self.again(),
            )
        };
        ouro_daemon::agent_json::enable_sense(self.bundle, "imessage", Some(("listen", listen)))
            .map_err(half)?;
        let staging = self.own().join("staging");
        let staging = staging.to_string_lossy();
        let mut options = vec!["--listen", listen, "--server-url", server];
        options.extend(["--staging-dir", &staging, "--keychain", &service]);
        self.start_job(&ready, &options).map_err(half)?;

        let hook = format!("http://{at}/webhook?secret={secret}");
        let not_posted =
            |(_, e)| half(format!("BlueBubbles did not take where to post texts: {e}"));
        if !hooks.iter().any(|(_, url)| *url == hook) {
            let new = json!({"url": hook, "events": ["*"]});
            texts
                .ask("POST", "webhook", Some(new))
                .map_err(not_posted)?;
        }
        for (id, url) in &hooks {
            // One this agent had before: BlueBubbles would post each text twice, or in vain.
            let old = local_port(url) == Some(at.port()) || url.contains(&secret);
            if old && *url != hook {
                texts
                    .ask("DELETE", &format!("webhook/{id}"), None)
                    .map_err(not_posted)?;
            }
        }

        let data =
            json!({"sense": "imessage", "account": account, "server": server, "listen": listen});
        if self.taken(&ready).map_err(half)? {
            return Ok(self.keeps_line(self.queued("iMessage", "", data)));
        }
        self.listens()?;
        let agent = agent_word(self.bundle);
        let text = format!(
            "`{}` gets the texts sent to {account}. It holds messages from people it doesn't know: send it one, then tell it in `ouro chat {agent}` that it was you.",
            self.agent
        );
        Ok(self.keeps_line(self.outcome(OutcomeState::Done, data, text)))
    }

    /// Adds how to keep texts from waiting at Apple, where nothing finds a dead line to it.
    fn keeps_line(&self, mut done: ExecResult) -> ExecResult {
        if let ExecResult::Outcome { outcome, text } = &mut done
            && (self.line_unwatched)()
        {
            let install = crate::push_line_check::INSTALL;
            let more = format!(
                " One thing is left: texts can wait up to 10 minutes when this Mac's line to Apple dies. Run `{install}` in Terminal on this Mac to add the job that finds a dead one; it asks for an administrator's password once."
            );
            text.push_str(&more);
            outcome.summary.push_str(&more);
            let why = "keep texts from waiting at Apple";
            outcome.next.push(next_step(install, why));
        }
        done
    }

    fn teams(&self, secret: &str, bot: &Bot) -> Result<ExecResult, Stop> {
        let listen = bot.listen;
        let at = listen.parse::<SocketAddr>().ok();
        let at = at.filter(|at| at.ip().is_loopback()).ok_or_else(|| {
            (
                format!("`{listen}` is not a port of this Mac alone, such as 127.0.0.1:18791; nothing was changed"),
                "give the port with `--port`".into(),
            )
        })?;
        let id = |what: &str, flag: &str, given: Option<String>| {
            match given {
            Some(id) if is_guid(&id) => Ok(id.to_ascii_lowercase()),
            given => Err((
                format!(
                    "{}; nothing was changed",
                    given.map_or_else(
                        || format!("the bot's {what} is missing"),
                        |id| format!("`{id}` is not the {what}, which looks like 00000000-0000-0000-0000-000000000000")
                    )
                ),
                format!("copy it from the app's Overview page in the Azure portal, and give it with `{flag}`"),
            )),
        }
        };
        let given = |given: Option<&str>| given.map(str::to_string);
        let had = self.option("--app-id");
        let app = given(bot.app_id).or_else(|| had.clone());
        let app = id("Application (client) ID", "--app-id", app)?;
        let tenants = match bot.tenant {
            Some(tenants) if self.bringing.is_some() => {
                tenants.split_whitespace().map(str::to_string).collect()
            }
            Some(tenant) => vec![tenant.to_string()],
            None => self.options_named("--allowed-tenant"),
        };
        let tenants = match tenants.is_empty() {
            true => vec![id("Directory (tenant) ID", "--tenant", None)?],
            false => tenants
                .into_iter()
                .map(|t| id("Directory (tenant) ID", "--tenant", Some(t)))
                .collect::<Result<_, _>>()?,
        };
        let endpoint = match bot.public.map(|url| url.trim_end_matches('/')) {
            Some(url) if parts(url).0 != "https" || !reachable(url) => {
                return Err((
                    format!(
                        "Teams only writes to an https address, so not to {url}; nothing was changed"
                    ),
                    "give `--public-url` the https address that leads here, such as your tunnel's"
                        .into(),
                ));
            }
            Some(url) if url.ends_with("/api/messages") => Some(url.to_string()),
            Some(url) => Some(format!("{url}/api/messages")),
            None => None,
        };
        let ready = self.ready()?;

        let service = format!("ouroboros-v2.{}", self.agent);
        let locked = |e: String| {
            (
                format!("the login keychain can't be used: {e}"),
                "unlock the login keychain, then run this again; nothing was changed".into(),
            )
        };
        let saved = match secret {
            "" => self.keychain.get(&service, SECRET).map_err(locked)?,
            _ => None,
        };
        let secret = saved.as_deref().unwrap_or(secret);
        let token_url = self.signs_in(&app, secret, &tenants)?;
        let now = self.option("--listen").and_then(|now| now.parse().ok());
        if !(now == Some(at) && self.job()?.loaded(self.run)) {
            free_to_listen(at, at)?;
        }

        self.keychain
            .set(&service, SECRET, secret)
            .map_err(locked)?;
        let half = |problem: String| {
            (
                format!("the bot's secret is saved, and the rest is not done: {problem}"),
                self.again(),
            )
        };
        ouro_daemon::agent_json::enable_sense(self.bundle, "teams", Some(("listen", listen)))
            .map_err(half)?;
        let staging = self.own().join("staging");
        let staging = staging.to_string_lossy();
        let mut options = vec!["--app-id", &app, "--listen", listen];
        options.extend(["--app-secret-keychain", &service, "--staging-dir", &staging]);
        for tenant in &tenants {
            options.extend(["--allowed-tenant", tenant]);
        }
        if let Some(url) = &token_url {
            options.extend(["--token-url", url]);
        }
        self.start_job(&ready, &options).map_err(half)?;

        let left = self.left_in_azure(&app, at.port(), endpoint.as_deref());
        let data = json!({"sense": "teams", "app_id": app, "tenants": tenants, "listen": listen,
            "endpoint": endpoint});
        if self.taken(&ready).map_err(half)? {
            let unproved = match endpoint {
                Some(url) => format!(
                    " Whether {url} leads here isn't checked yet: run `{}{}` again after the restart.",
                    self.command(),
                    self.asked
                ),
                None => String::new(),
            };
            return Ok(self.queued("Teams", &format!("{unproved} {left}"), data));
        }
        self.listens()?;
        if let Some(endpoint) = &endpoint
            && let Err(why) = (self.proves)(endpoint, &format!("http://{at}/health"), &app)
        {
            let problem = match why {
                Unready::AddressUnproved => format!(
                    "Teams is ready on this Mac, but {endpoint} doesn't lead to port {}",
                    at.port()
                ),
                _ => format!("Teams is set up, but its health at http://{at}/health isn't good"),
            };
            return Err((
                problem,
                format!(
                    "start the tunnel to port {}, then {}",
                    at.port(),
                    self.again()
                ),
            ));
        }
        let text = format!("`{}` is ready for Teams on this Mac. {left}", self.agent);
        Ok(self.outcome(OutcomeState::Done, data, text))
    }

    /// What this can't do: Azure sends the bot's messages where a person points it.
    fn left_in_azure(&self, app: &str, port: u16, endpoint: Option<&str>) -> String {
        let listed = (self.run)("launchctl", &["list"]).ok();
        let moved = matches!(
            teams_endpoint::controller_in(listed.as_deref()),
            Controller::V1 | Controller::Other
        );
        let there = match endpoint {
            Some(endpoint) => endpoint.to_string(),
            None => format!("https://<the address of your tunnel to port {port}>/api/messages"),
        };
        let by_itself = if moved && endpoint.is_none() {
            " A tunnel job from v1 runs on this Mac and points the bot itself, so leave the endpoint as it is if that job leads to this port."
        } else {
            ""
        };
        format!(
            "Two things are done on the bot's page in the Azure portal, unless they are already: under Channels, add Microsoft Teams; under Configuration, set the messaging endpoint to {there}.{by_itself} Then write to it: https://teams.microsoft.com/l/chat/0/0?users=28:{app}. An answer there is the proof that it works."
        )
    }

    /// The token address the bot has to use, when it isn't the one bots share, once Microsoft
    /// takes its secret. Bots made since 2025 are known in their own organisation alone.
    fn signs_in(
        &self,
        app: &str,
        secret: &str,
        tenants: &[String],
    ) -> Result<Option<String>, Stop> {
        let new_one = "make a new one in the Azure portal, on the app's page under Certificates & secrets, copy its Value (not its Secret ID), then run this again and give it that one, typed or with `--api-key-file <path, or /dev/stdin>`";
        if secret.is_empty() {
            return Err((
                "there is no client secret; nothing was changed".into(),
                new_one.into(),
            ));
        }
        let url = |directory: &str| format!("{}/{directory}/oauth2/v2.0/token", self.api);
        let mut last = match token(&url("botframework.com"), app, secret) {
            Ok(()) => return Ok(None),
            Err(refusal) => refusal,
        };
        for tenant in tenants {
            if last.code != Some(NOT_THERE) {
                break;
            }
            match token(&url(tenant), app, secret) {
                Ok(()) => return Ok(Some(url(tenant))),
                Err(refusal) => last = refusal,
            }
        }
        let organisation = tenants.join(" or ");
        let overview = "copy both IDs from the app's Overview page in the Azure portal, and give them with `--app-id` and `--tenant`";
        let (problem, fix) = match last.code {
            Some(7_000_215) => ("Microsoft does not take this client secret".into(), new_one),
            Some(7_000_222) => ("this client secret has expired".into(), new_one),
            Some(NOT_THERE) => (
                format!("Microsoft knows no app {app} in the organisation {organisation}"),
                overview,
            ),
            Some(90_002) => (
                format!("Microsoft knows no organisation {organisation}"),
                overview,
            ),
            Some(53_003) => (
                "the organisation's Conditional Access rules block this bot from signing in".into(),
                "ask its administrator to let this app sign in from here, then run this again",
            ),
            _ => (
                format!("Microsoft could not sign the bot in: {}", last.says),
                "put that right, then run this again",
            ),
        };
        Err((format!("{problem}; nothing was changed"), fix.into()))
    }

    /// Whose texts BlueBubbles gives, once it takes the password and can send.
    fn account(&self, texts: &BlueBubbles) -> Result<String, Stop> {
        if texts.password.is_empty() {
            return Err((
                "there is no password; nothing was changed".into(),
                "copy it from BlueBubbles > Settings, then run this again".into(),
            ));
        }
        let info = texts
            .ask("GET", "server/info", None)
            .map_err(|e| self.refused(texts, e))?;
        let computer = info["computer_id"].as_str().unwrap_or_default();
        let user = computer.split('@').next().filter(|user| !user.is_empty());
        let user = user.unwrap_or("this Mac's user");
        if info["private_api"] == false {
            return Err((
                "BlueBubbles can't send while its Private API is off; nothing was changed".into(),
                "turn it on in BlueBubbles > Settings, as https://docs.bluebubbles.app/private-api shows, then run this again".into(),
            ));
        }
        if info["helper_connected"] == false {
            return Err((
                "BlueBubbles' Private API has not reached Messages, so it can't send; nothing was changed".into(),
                "open Messages, wait until BlueBubbles > Settings says the helper is connected, then run this again".into(),
            ));
        }
        let account = texts.ask("GET", "icloud/account", None).unwrap_or_default();
        let none = |key: &str| account.get(key).is_some_and(Value::is_null);
        if none("apple_id") && none("active_alias") {
            return Err((
                format!("iMessage is signed out for {user}; nothing was changed"),
                "sign in to Messages there with this agent's Apple account, then run this again"
                    .into(),
            ));
        }
        Ok(address_of(&account).unwrap_or_else(|| format!("{user}'s Messages account")))
    }

    /// What BlueBubbles' refusal means, before anything was changed.
    fn refused(&self, texts: &BlueBubbles, (status, problem): (u16, String)) -> Stop {
        match status {
            401 | 403 => (
                "BlueBubbles does not take this password; nothing was changed".into(),
                "copy it from BlueBubbles > Settings, then run this again".into(),
            ),
            0 => (
                format!(
                    "BlueBubbles does not answer at {}: {problem}; nothing was changed",
                    texts.server
                ),
                "open BlueBubbles, or give the local address it shows with `--server-url`, then run this again".into(),
            ),
            _ => (
                format!("BlueBubbles could not answer: {problem}; nothing was changed"),
                self.again(),
            ),
        }
    }

    fn a2a(&self, listen: &str, public: Option<&str>) -> Result<ExecResult, Stop> {
        let at: SocketAddr = listen.parse().map_err(|_| {
            (
                format!(
                    "`{listen}` is not an IP address and a port to listen on; nothing was changed"
                ),
                "give `--host` an address of this Mac, such as 127.0.0.1".into(),
            )
        })?;
        let here = match at.ip() {
            ip if ip.is_unspecified() => SocketAddr::new(IpAddr::from([127, 0, 0, 1]), at.port()),
            _ => at,
        };
        if let Some(public) = public
            && !reachable(public)
        {
            return Err((
                format!(
                    "other agents only write to an https address, so not to {public}; nothing was changed"
                ),
                "give `--public-url` the https address that leads here, such as your tunnel's"
                    .into(),
            ));
        }
        let ready = self.ready()?;
        // The address of this Mac alone follows the port, so only one from outside is kept.
        let kept = self.option("--public-url").filter(|url| !on_this_mac(url));
        let relay = self.relay();
        let public = public.map(str::to_string).or(kept);
        if public.is_none() && relay.is_none() && !here.ip().is_loopback() {
            return Err((
                format!(
                    "agents elsewhere can't write to http://{here}, which is not https; nothing was changed"
                ),
                "add `--public-url` with the https address that leads there".into(),
            ));
        }
        let url = public.or_else(|| relay.is_none().then(|| format!("http://{here}")));
        let now = self
            .option("--listen")
            .and_then(|now| now.parse::<SocketAddr>().ok());
        // The job this replaces has the port until it stops.
        let own_port = now.is_some_and(|now| now.port() == at.port());
        if !(own_port && self.job()?.loaded(self.run)) {
            free_to_listen(at, here)?;
        }

        let half = |problem: String| (format!("it is half set up: {problem}"), self.again());
        ouro_daemon::agent_json::enable_sense(self.bundle, "a2a", Some(("listen", listen)))
            .map_err(half)?;
        let seen = self.own().join("seen");
        let seen = seen.to_string_lossy();
        let mut options = vec!["--agent-name", self.agent, "--listen", listen];
        options.extend(["--seen-dir", &seen]);
        if let Some(url) = &url {
            options.extend(["--public-url", url]);
        }
        self.start_job(&ready, &options).map_err(half)?;
        let mut data = json!({
            "sense": "a2a",
            "url": url,
            "card": url.as_deref().map(card_at),
            "relay": relay,
        });
        if self.taken(&ready).map_err(half)? {
            return Ok(self.queued("A2A", "", data));
        }
        self.listens()?;
        // The job before this one may still answer for a moment, with its own address.
        let local = format!("http://{here}");
        let mut mine = None;
        let answers = wait(self.limit, self.pause, || {
            mine = (self.card)(&local).filter(|card| card["url"] == json!(url));
            mine.is_some()
        });
        if !answers {
            return Err(self.stuck(&format!("nothing gives its card at {local}")));
        }
        data["did"] = mine.unwrap_or_default()["did"].take();
        let did = data["did"].as_str().unwrap_or_default();
        let agent = self.agent;
        let text = match (&url, &relay) {
            (None, Some(relay)) => format!(
                "`{agent}` listens through the relay {relay}. Give other agents that address and its DID, {did}."
            ),
            (Some(url), _) if on_this_mac(url) => format!(
                "`{agent}` is listening on this Mac. Share its card: {}. For agents on other machines, run `{} --public-url <https address that leads to {here}>`.",
                card_at(url),
                self.command()
            ),
            (url, _) => {
                let card = card_at(url.as_deref().unwrap_or_default());
                match (self.card)(&card).is_some_and(|seen| seen["did"] == data["did"]) {
                    true => format!("`{agent}` is listening. Share its card: {card}."),
                    false => format!(
                        "`{agent}` listens on {here}, and its card did not come back from {card} when asked from this Mac. Check that the address leads to {here}; then give other agents that card."
                    ),
                }
            }
        };
        let peer = if url.is_some() {
            "--card-url <the other agent's card URL>"
        } else {
            "--did <the other agent's DID> --name <name>"
        };
        let text = format!(
            "{text} Before another agent can write, add it here: `ouro a2a onboard --agent {} {peer}`.",
            agent_word(self.bundle)
        );
        Ok(self.outcome(OutcomeState::Done, data, text))
    }

    /// The relay the agent collects its messages from, when it has one.
    fn relay(&self) -> Option<String> {
        let peers = std::fs::read(self.own().join("peers.json")).ok()?;
        let peers: Value = serde_json::from_slice(&peers).ok()?;
        peers["relay"].as_str().map(str::to_string)
    }

    fn program(&self) -> String {
        format!("sense-{}", self.channel.id)
    }

    /// Where the sense keeps its own files.
    fn own(&self) -> PathBuf {
        self.bundle.join("state/senses").join(self.channel.id)
    }

    fn ready(&self) -> Result<Ready, Stop> {
        let program = self.bin.join(self.program());
        if !program.is_file() {
            return Err((
                format!("{} is not installed", program.display()),
                "run `ouro update`, then this again".into(),
            ));
        }
        self.nothing_else_listens()?;
        // It can only bind a sense when it starts, and one that has this sense keeps it.
        let bound = self.sense().is_some_and(|s| s["connected"] == true);
        if bound && !self.job()?.loaded(self.run) {
            return Err((
                format!(
                    "{} already runs for `{}`, started by hand; nothing was changed",
                    self.channel.name, self.agent
                ),
                format!(
                    "to have it set up here, stop that `{}`, then run this again",
                    self.program()
                ),
            ));
        }
        if !bound && !self.channel.one_address {
            self.no_other_machine()?;
        }
        let by_launchd = launchd::runs_daemon(self.run, self.agents_dir, self.agent, self.bundle)
            .map_err(|e| (e, self.again()))?;
        let busy = (self.turns)() != Some(0);
        if !bound {
            self.would_come_back(by_launchd)?;
        }
        Ok(Ready {
            bound,
            by_launchd,
            busy,
        })
    }

    /// Has the daemon take the sense, with a restart when it needs one; whether that is still to
    /// come, because the agent was busy.
    fn taken(&self, ready: &Ready) -> Result<bool, String> {
        if ready.bound {
            return Ok(false);
        }
        if let Some(later) = self.bringing {
            later.replace(Some(*ready));
            return Ok(true);
        }
        self.restarted(ready)
    }

    /// Restarts the daemon; whether that is still to come.
    fn restarted(&self, ready: &Ready) -> Result<bool, String> {
        let old = (self.started)();
        (self.restart)(ready).map_err(|e| {
            format!(
                "`{}` has to restart to take it, and did not: {e}",
                self.agent
            )
        })?;
        if ready.busy {
            return Ok(true);
        }
        if wait(self.limit, self.pause, || (self.started)() > old) {
            return Ok(false);
        }
        Err(format!(
            "`{}` was restarted and has not answered in {} seconds",
            self.agent,
            self.limit.as_secs()
        ))
    }

    fn queued(&self, what: &str, rest: &str, data: Value) -> ExecResult {
        let text = format!(
            "{what} is set up. `{}` is restarting to take it, which cuts off the turns it is running, yours too if this is one; it goes on with each from its last saved step.{rest}",
            self.agent
        );
        self.outcome(OutcomeState::Queued, data, text)
    }

    /// Two copies could answer the same person, so another machine that has it keeps it.
    fn no_other_machine(&self) -> Result<(), Stop> {
        match self.elsewhere(true)? {
            None => Ok(()),
            Some(holder) if !holder.silent() => {
                let machine = holder.machine;
                Err((
                    format!(
                        "`{}` is on {} from {machine}; nothing was changed",
                        self.agent, self.channel.name
                    ),
                    format!("leave it off here, or run this on {machine} to change it"),
                ))
            }
            Some(Holder {
                machine, seen_s: s, ..
            }) => Err((
                format!(
                    "{machine} had `{}` on {} and may still; it was last heard from {} ago. Nothing was changed",
                    self.agent,
                    self.channel.name,
                    minutes(s)
                ),
                format!(
                    "if `{}` no longer runs there, run this again in {}; or start it there and stop it with `ouro-v2 down`, and run this 3 minutes later",
                    self.agent,
                    minutes_left(s)
                ),
            )),
        }
    }

    /// The other machine that has this channel, when one does. With `to_take`, for who can set it up
    /// here, it also waits until no other machine can turn out to have it.
    fn elsewhere(&self, to_take: bool) -> Result<Option<Holder>, Stop> {
        let word = agent_word(self.bundle);
        let copies = (self.copies)();
        let unknown = |why: &str, fix: String| {
            Err((
                format!(
                    "`{}` {why}, so another machine may have it on {}; nothing was changed",
                    self.agent, self.channel.name
                ),
                fix,
            ))
        };
        let doctor = format!(
            "run `ouro doctor --agent {word}`, fix what it says about its copies, then run this again"
        );
        if let Some(why) = copies["unread"].as_str() {
            let why = format!("can't read its other machines' notes ({why})");
            return unknown(&why, doctor);
        }
        if !copies.is_array() {
            // Nobody asked for this one channel, so nobody vouched that no other machine has it.
            return match self.bringing {
                None => Ok(None),
                Some(_) => Err((
                    format!(
                        "`{}` can't see its other machines, because {}, so one may still have it on {}; nothing was changed",
                        self.agent,
                        match copies["off"].as_str() {
                            Some(copies::NO_REMOTE) => "its bundle's git has no remote",
                            Some(copies::NO_MACHINE_ID) => "this one has no id",
                            _ => "its sync is off",
                        },
                        self.channel.name
                    ),
                    format!(
                        "fix that and restart it, then run `{}` again; or, if no other machine has it, run `{}`",
                        self.bring_again(),
                        self.command()
                    ),
                )),
            };
        }
        if (self.started)() == 0 {
            return unknown(
                "isn't running here",
                format!("run `ouro up --agent {word}`, then this again"),
            );
        }
        let recent = |copies: &Value| -> Vec<Value> {
            let mut all = copies.as_array().cloned().unwrap_or_default();
            // Whoever asks for one channel by name knows where it was. Bringing them all goes by
            // what each machine said, and one that only sleeps is quiet too.
            all.retain(|c| {
                let lately = || c["seen_s_ago"].as_u64().is_some_and(|s| s < LATELY_S);
                c["gone"] != true && (self.bringing.is_some() || lately())
            });
            all
        };
        // One that stopped just now may only be restarting, and then has it again.
        let may_return = |all: &[Value]| {
            all.iter().any(|c| {
                c["here"] != true
                    && c["stopped"] == true
                    && c["seen_s_ago"].as_u64() < Some(copies::SILENT / 1000)
            })
        };
        let has = |all: &[Value]| {
            let id = self.channel.id;
            holder(all, id).or_else(|| self.bringing.and_then(|_| may_hold(all, id)))
        };
        let known = || {
            let all = recent(&(self.copies)());
            ((self.hears)() && !may_return(&all)) || has(&all).is_some()
        };
        if to_take && !known() {
            crate::printing::say_err!(
                "Checking whether another machine has `{}` on {}; this can take a few minutes.",
                self.agent,
                self.channel.name
            );
            wait(self.hears_limit, self.pause, known);
        }
        // One last look answers everything: one of several that failed would pass for nobody
        // having it.
        // Asked again when no: one call that failed would refuse what the wait just found well.
        let hears = !to_take || (self.hears)() || (self.hears)();
        let last = (self.copies)();
        if let Some(why) = last["unread"].as_str() {
            return unknown(
                &format!("can't read its other machines' notes ({why})"),
                doctor,
            );
        }
        let last = recent(&last);
        if let Some(holder) = has(&last) {
            return Ok(Some(holder));
        }
        if !hears || to_take && may_return(&last) {
            return unknown("can't hear its copies on other machines", doctor);
        }
        if last.iter().any(|c| c["unreadable"] == true) {
            let mut doctor = doctor;
            if self.bringing.is_some() {
                doctor += &format!(
                    "; or, if no other computer runs `{}` any more, run `{} --stopped-there`",
                    self.agent,
                    carry::command(self.bundle)
                );
            }
            return unknown("can't read what another copy of it says", doctor);
        }
        Ok(None)
    }

    /// Whether a restart brings back the daemon that runs now: through its LaunchAgent, or
    /// started again plainly. One someone started with options of its own would lose them.
    fn would_come_back(&self, by_launchd: bool) -> Result<(), Stop> {
        let not = |e: String| {
            (
                format!(
                    "`{}` has to restart to take it and would not start: {e}; nothing was changed",
                    self.agent
                ),
                "fix what that names, then run this again".into(),
            )
        };
        let mut job = String::new();
        if by_launchd {
            let (service, _) =
                launchd::find(self.run, self.agents_dir, self.agent, self.bundle).map_err(not)?;
            job = (self.run)("launchctl", &["print", &service.target()]).unwrap_or_default();
        }
        let known = read_descriptor(self.bundle).map(|desc| desc.pid);
        for (pid, command) in launchd::daemons(self.run, self.bundle, known) {
            if job.lines().any(|l| l.trim() == format!("pid = {pid}")) {
                continue;
            }
            let command = command.replace(" --lane outward", "");
            let asked = crate::UP_SETUP.map(|flag| format!(" --{flag}"));
            if let Some(flag) = asked.iter().find(|flag| command.contains(*flag)) {
                return Err((
                    format!(
                        "`{}` was started by hand with{flag}, which this would lose when it restarts it; nothing was changed",
                        self.agent
                    ),
                    format!(
                        "stop it, start it with `ouro up --agent {}`, then run this again",
                        agent_word(self.bundle)
                    ),
                ));
            }
        }
        if by_launchd {
            return Ok(());
        }
        let program = self.bin.join("ouro-v2");
        let bundle = self.bundle.to_string_lossy();
        let args = ["up", "--bundle", &bundle, "--check"];
        (self.run)(&program.to_string_lossy(), &args)
            .map(drop)
            .map_err(not)
    }

    fn job(&self) -> Result<Service, Stop> {
        Service::new(self.run, &self.label(), self.plist()).map_err(|e| (e, self.again()))
    }

    fn plist(&self) -> PathBuf {
        self.agents_dir.join(format!("{}.plist", self.label()))
    }

    fn label(&self) -> String {
        format!("{}.{}", launchd::label_for(self.agent), self.channel.id)
    }

    /// The command line of the job at this channel's own place, when there is one.
    fn job_options(&self) -> Vec<String> {
        self.options_of(&self.plist())
    }

    /// Another agent's job for this channel that listens on `port`, whether or not it runs now.
    fn job_on(&self, port: u16) -> Option<PathBuf> {
        let port = format!(":{port}");
        self.job_with("--listen", |at| at.ends_with(&port))
    }

    /// Another agent's job for this channel that has `option` with a value like this.
    fn job_with(&self, option: &str, like: impl Fn(&str) -> bool) -> Option<PathBuf> {
        let program = format!("sense-{}", self.channel.id);
        let has = |plist: &PathBuf| {
            let job = self.options_of(plist);
            job.iter().any(|a| a.ends_with(&program))
                && job.windows(2).any(|w| w[0] == option && like(&w[1]))
        };
        let files = std::fs::read_dir(self.agents_dir).into_iter().flatten();
        files
            .flatten()
            .map(|file| file.path())
            .filter(|path| path.extension().is_some_and(|e| e == "plist"))
            .filter(|path| *path != self.plist())
            .find(has)
    }

    fn options_of(&self, plist: &Path) -> Vec<String> {
        let args = ["-convert", "json", "-o", "-", &plist.to_string_lossy()];
        let text = (self.run)("plutil", &args).unwrap_or_default();
        launchd::plist_arguments(&text).unwrap_or_default()
    }

    /// What the job at this channel's own place gives `option`.
    fn option(&self, option: &str) -> Option<String> {
        let mut job = self.job_options().into_iter();
        job.find(|a| a == option)?;
        job.next()
    }

    /// Every value of an option the job is written with more than once.
    fn options_named(&self, option: &str) -> Vec<String> {
        let job = self.job_options();
        let pairs = job.windows(2).filter(|pair| pair[0] == option);
        pairs.map(|pair| pair[1].clone()).collect()
    }

    /// Only one program can have the channel, so a job someone else set up stays as it is.
    fn nothing_else_listens(&self) -> Result<(), Stop> {
        let mine = self.plist();
        let ours = || {
            let args = self.job_options();
            let mut options = args.iter().filter(|a| a.starts_with("--"));
            let common = ["--sense-socket", "--token-file"];
            let known = |a: &str| common.contains(&a) || self.channel.options.contains(&a);
            // The phone line's are written together, so one alone is somebody's own choice.
            let has = |option: &str| args.iter().any(|a| a == option);
            !args.is_empty()
                && options.all(|a| known(a))
                && has("--talks") == has("--realtime-model")
        };
        let jobs = launchd::defined_senses(self.run, self.agents_dir, self.bundle);
        let mut found = jobs
            .into_iter()
            .filter(|(id, _)| id == self.channel.id)
            .map(|(_, service)| service.plist)
            .chain(mine.exists().then(|| mine.clone()));
        match found.find(|plist| *plist != mine || !ours()) {
            None => Ok(()),
            Some(plist) => Err((
                format!(
                    "{} already runs {} for `{}`, set up by hand; nothing was changed",
                    plist.display(),
                    self.channel.name,
                    self.agent
                ),
                format!(
                    "{}; to have it set up here, unload that job and move its file away, then run this again",
                    self.channel.by_hand
                ),
            )),
        }
    }

    /// The bot's name on Telegram, once `token` is known to be good and free to use.
    fn bot(&self, token: &str) -> Result<String, Stop> {
        let from_botfather = || {
            "copy the token again from @BotFather in Telegram (`/newbot` makes a bot, `/mybots` shows yours), then run this again".to_string()
        };
        let (id, key) = token.split_once(':').unwrap_or_default();
        let digits = !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit());
        let plain = |b: u8| b.is_ascii_alphanumeric() || b"_-".contains(&b);
        if !digits || key.is_empty() || !key.bytes().all(plain) {
            return Err((
                "that is not a Telegram bot token, which looks like 123456:ABC-DEF; nothing was changed".into(),
                from_botfather(),
            ));
        }
        let ask = |method: &str| match ask(self.api, token, method) {
            Ok(answer) => Ok(answer["result"].clone()),
            Err((401 | 404, _)) => Err((
                "Telegram does not know this token; nothing was changed".into(),
                from_botfather(),
            )),
            Err((_, problem)) => Err((
                format!("Telegram could not check the token: {problem}; nothing was changed"),
                self.again(),
            )),
        };
        let bot = ask("getMe")?["username"]
            .as_str()
            .unwrap_or("your bot")
            .to_string();
        let webhook = ask("getWebhookInfo")?;
        // Only the host: the rest of the address often holds that service's own secret.
        let url = webhook["url"].as_str().filter(|url| !url.is_empty());
        if let Some(url) = url {
            let rest = url.split_once("://").map_or(url, |(_, rest)| rest);
            let host = rest.split(['/', '?', '#']).next().unwrap_or_default();
            let host = host.rsplit('@').next().unwrap_or_default();
            return Err((
                format!("another service already gets @{bot}'s messages, at {host}; nothing was changed"),
                "make a new bot with @BotFather in Telegram (`/newbot`) for this agent, then run this again with its token".into(),
            ));
        }
        Ok(bot)
    }

    /// Runs the sense with `options` here, once this computer has its channel.
    fn start_job(&self, ready: &Ready, options: &[&str]) -> Result<(), String> {
        let claimed = self.claimed(ready)?;
        let ran = self.run_job(options);
        if let (Err(problem), Some(claimed)) = (&ran, &claimed)
            && let Err(e) = (self.give_back)(claimed)
        {
            return Err(format!(
                "{problem}; and the agent's other computers still see {} as set up here: {e}",
                self.channel.name
            ));
        }
        ran
    }

    /// Makes this computer the one that has the channel. One whose address picks the computer may
    /// be set up on several, so it is only claimed when it is brought.
    fn claimed(&self, ready: &Ready) -> Result<Option<Claimed>, String> {
        if self.channel.id == AGENTS.id || (self.channel.one_address && !self.brought) {
            return Ok(None);
        }
        let name = self.channel.name;
        let copies = (self.copies)();
        let gone: Vec<&str> = copies
            .as_array()
            .into_iter()
            .flatten()
            .filter(|copy| copy["gone"] == true)
            .filter_map(|copy| copy["machine"].as_str())
            .collect();
        match (self.claim)(self.channel.id, &gone) {
            Ok(None) => Ok(None),
            // It works here already, so a remote out of reach is no reason to leave it as it was.
            Err(e) if ready.bound => {
                self.unrecorded.replace(Some(e));
                Ok(None)
            }
            Ok(Some(ChannelClaim::Ours(claimed))) => Ok(Some(claimed)),
            Ok(Some(ChannelClaim::Theirs(machine))) => {
                let problem = format!("{machine} has just taken {name}, so it stays there");
                self.theirs.replace(Some(machine));
                Err(problem)
            }
            Err(e) => Err(format!(
                "the agent's other computers can't be told that {name} is here now: {e}"
            )),
        }
    }

    /// Writes the job that runs the sense with `options` and has launchd run it, in place of an
    /// earlier one.
    fn run_job(&self, options: &[&str]) -> Result<(), String> {
        let (token, _) =
            ensure_sense_token(self.bundle, self.channel.id).map_err(|e| e.to_string())?;
        let own = self.own();
        let (plist, source) = (self.plist(), own.join("job.json"));
        let io = |e: std::io::Error| format!("can't write {}: {e}", plist.display());
        std::fs::create_dir_all(&own).map_err(io)?;
        std::fs::create_dir_all(self.agents_dir).map_err(io)?;
        let mut command = vec![
            json!(self.bin.join(self.program())),
            json!("--sense-socket"),
            json!(self.bundle.join("state/sense.sock")),
            json!("--token-file"),
            json!(token),
        ];
        command.extend(options.iter().map(|option| json!(option)));
        let job = json!({
            "Label": self.label(),
            "ProgramArguments": command,
            "RunAtLoad": true,
            "KeepAlive": true,
            "ThrottleInterval": 5,
            "Umask": 0o077,
            // The login keychain is only open to the person's own session.
            "LimitLoadToSessionType": "Aqua",
            "StandardOutPath": own.join("log"),
            "StandardErrorPath": own.join("log"),
        });
        std::fs::write(&source, job.to_string()).map_err(io)?;
        let (to, from) = (plist.to_string_lossy(), source.to_string_lossy());
        (self.run)("plutil", &["-convert", "xml1", "-o", &to, &from])?;
        let _ = std::fs::remove_file(&source);
        Service::new(self.run, &self.label(), plist.clone())?
            .reload(self.run, Duration::from_millis(200).min(self.pause))
    }

    /// What the daemon says of this sense.
    fn sense(&self) -> Option<Value> {
        let snapshot = (self.senses)().ok()?;
        let all = snapshot["senses"].as_array()?;
        all.iter().find(|s| s["id"] == self.channel.id).cloned()
    }

    /// Waits until the sense is connected and says it works, and stays so.
    fn listens(&self) -> Result<(), Stop> {
        let give_up = Instant::now() + self.limit;
        let mut good_since = None;
        loop {
            let sense = self.sense().unwrap_or_default();
            let status = sense["health"]["status"].as_str().unwrap_or_default();
            let wrong = if sense["connected"] != true {
                Some("it has not connected to the daemon".to_string())
            } else if ["error", "needs_config"].contains(&status) {
                let detail = sense["health"]["detail"].as_str();
                Some(detail.unwrap_or("it reports an error").to_string())
            } else {
                None
            };
            let now = Instant::now();
            match wrong {
                None if now >= *good_since.get_or_insert(now) + self.holds => return Ok(()),
                None => {}
                Some(problem) if now >= give_up => return Err(self.stuck(&problem)),
                Some(_) => good_since = None,
            }
            std::thread::sleep(self.pause);
        }
    }

    fn stuck(&self, problem: &str) -> Stop {
        let what = match self.channel.id {
            "voice" => "calls",
            _ => "messages",
        };
        (
            format!("everything is set up, and {what} do not get in: {problem}"),
            format!(
                "{}, read {} for what it says, then run this again",
                self.channel.stuck,
                self.own().join("log").display()
            ),
        )
    }

    fn again(&self) -> String {
        if self.bringing.is_some() {
            return format!("run `{}` again; it goes on from here", self.bring_again());
        }
        format!(
            "run `{}{}` again; it goes on from here",
            self.command(),
            self.asked
        )
    }

    fn command(&self) -> String {
        format!(
            "ouro connect {} --agent {}",
            self.channel.id,
            agent_word(self.bundle)
        )
    }

    fn refusal(&self, (problem, fix): Stop) -> OutcomeBuilder {
        let mut out = failure("senses", "sense_connect_failed", problem, fix);
        out.postcondition.how =
            "asked launchd, the daemon and what the channel answers with".into();
        out
    }

    fn failed(&self, stop: Stop) -> ExecResult {
        reply(self.refusal(stop), String::new())
    }

    fn outcome(&self, state: OutcomeState, mut data: Value, mut text: String) -> ExecResult {
        if let Some(why) = self.unrecorded.take() {
            let warning = format!(
                "The agent's other computers couldn't be told that {} is here, so one that has it too may answer the same person: {why}. Once this computer can read and push to the bundle's git remote, run this again.",
                self.channel.name
            );
            text = format!("{text} {warning}");
            data["warning"] = json!(warning);
        }
        let mut out = OutcomeBuilder::done("senses", &text);
        out.target = Some(AxRef {
            kind: "agent".into(),
            id: self.agent.into(),
            name: None,
        });
        out.postcondition = Postcondition {
            checked: state == OutcomeState::Done,
            holds: (state == OutcomeState::Done).then_some(true),
            how: "watched the sense stay connected and say it works".into(),
        };
        out.state = state;
        out.data = Some(data);
        out.next = vec![next_step(self.command(), "see whether it works")];
        reply(out, text)
    }
}

/// The address people text, in what BlueBubbles says of its account.
fn address_of(account: &Value) -> Option<String> {
    let mut known = ["active_alias", "apple_id"].iter();
    let address = known.find_map(|key| account[key].as_str().filter(|a| !a.is_empty()));
    address.map(str::to_string)
}

/// `here` is how this Mac itself reaches `at`.
fn free_to_listen(at: SocketAddr, here: SocketAddr) -> Result<(), Stop> {
    let another_port = || "choose another port with `--port`, or stop what uses that one".into();
    let cant = |why: String| format!("this can't listen on {at}: {why}; nothing was changed");
    let in_use = || {
        Err((
            cant("another program already uses that port".into()),
            another_port(),
        ))
    };
    // macOS lets two programs share a port when one listens on every address. This looks before it
    // binds: a program started in between can hold a copy of the listener, which would answer.
    let used = listener(here);
    match std::net::TcpListener::bind(at).map_err(|e| (e.kind(), e)) {
        Err((std::io::ErrorKind::AddrNotAvailable, _)) => Err((
            format!(
                "this Mac doesn't have the address {}; nothing was changed",
                at.ip()
            ),
            "give `--host` an address of this Mac, such as 127.0.0.1".into(),
        )),
        Err((std::io::ErrorKind::AddrInUse, _)) => in_use(),
        _ if used == Listener::There => in_use(),
        Err((_, e)) => Err((cant(e.to_string()), another_port())),
        Ok(_) => match used {
            Listener::Unclear(why) => Err((
                cant(format!(
                    "another program may already use that port, and a test connection didn't settle it ({why})"
                )),
                "run this again in a minute, or choose another port with `--port`".into(),
            )),
            _ => Ok(()),
        },
    }
}

/// What a test connection says of a program listening at an address.
#[derive(Debug, PartialEq)]
enum Listener {
    There,
    Gone,
    /// A busy one can take longer to answer than the test waits, so this is not `Gone`.
    Unclear(String),
}

/// Who listens where `url`, an address of this Mac, leads. `localhost` can be two addresses.
fn listener_of(url: &str) -> Listener {
    use std::net::ToSocketAddrs;
    let found = match parts(url).1.to_socket_addrs() {
        Ok(found) => found,
        Err(e) => return Listener::Unclear(e.to_string()),
    };
    let mut said = Listener::Gone;
    for at in found {
        match listener(at) {
            Listener::There => return Listener::There,
            Listener::Gone => {}
            unclear => said = unclear,
        }
    }
    said
}

fn listener(at: SocketAddr) -> Listener {
    // 1 s: Claude 12-24, for this Mac answering itself; guess, not measured.
    let limit = Duration::from_secs(1);
    judge(at, std::net::TcpStream::connect_timeout(&at, limit))
}

/// What a test connection to `at` that ended as `tried` says.
fn judge(at: SocketAddr, tried: std::io::Result<std::net::TcpStream>) -> Listener {
    // Its own port, since asking for any port fails the same way once the Mac has none to spare. UDP,
    // since a listener here, however brief, could take what is sent to a busy one.
    let missing = || {
        let bound = std::net::UdpSocket::bind(at);
        bound.is_err_and(|e| e.kind() == std::io::ErrorKind::AddrNotAvailable)
    };
    match tried {
        Ok(_) => Listener::There,
        Err(e) if e.kind() == std::io::ErrorKind::ConnectionRefused => Listener::Gone,
        // Nothing listens on an address this Mac doesn't have.
        Err(_) if missing() => Listener::Gone,
        Err(e) => Listener::Unclear(e.to_string()),
    }
}

/// The port of this Mac that `url` leads to.
fn local_port(url: &str) -> Option<u16> {
    let port = parts(url).1.rsplit(':').next()?;
    port.parse().ok().filter(|_| on_this_mac(url))
}

/// The scheme of an address, and its host with the port.
fn parts(url: &str) -> (&str, &str) {
    let (scheme, rest) = url.split_once("://").unwrap_or(("", url));
    let host = rest.split(['/', '?', '#']).next().unwrap_or_default();
    (scheme, host)
}

/// Whether `url` leads to the machine that asks, so only to agents on this Mac.
fn on_this_mac(url: &str) -> bool {
    let host = parts(url).1;
    ["127.0.0.1", "localhost", "[::1]"].iter().any(|own| {
        let port = host.strip_prefix(own);
        let number = |port: &str| port.parse::<u16>().is_ok();
        port.is_some_and(|port| port.is_empty() || port.strip_prefix(':').is_some_and(number))
    })
}

/// Whether other agents write to `url` at all: https, or this Mac itself.
fn reachable(url: &str) -> bool {
    let (scheme, host) = parts(url);
    let named = !host.is_empty() && !host.starts_with(':') && !host.contains('@');
    named && (scheme == "https" || scheme == "http" && on_this_mac(url))
}

/// The card's address, on the same machine as `url`.
fn card_at(url: &str) -> String {
    let (scheme, host) = parts(url);
    format!("{scheme}://{host}{CARD}")
}

fn card(url: &str) -> Option<Value> {
    // 10 s: Claude 12-24, a tunnel answers in one or two; a guess.
    let request = ureq::get(&card_at(url)).timeout(Duration::from_secs(10));
    serde_json::from_str(&request.call().ok()?.into_string().ok()?).ok()
}

fn is_guid(id: &str) -> bool {
    let groups: Vec<&str> = id.split('-').collect();
    groups.iter().map(|g| g.len()).eq([8, 4, 4, 4, 12])
        && groups
            .iter()
            .all(|g| g.bytes().all(|b| b.is_ascii_hexdigit()))
}

/// Why Microsoft gave no token.
struct Refusal {
    code: Option<u64>,
    says: String,
}

/// Whether Microsoft gives this app a token at `url`.
fn token(url: &str, app: &str, secret: &str) -> Result<(), Refusal> {
    // 20 s: Claude 12-24, someone is waiting at a prompt; a guess.
    let request = ureq::post(url).timeout(Duration::from_secs(20));
    let answer = request.send_form(&[
        ("grant_type", "client_credentials"),
        ("client_id", app),
        ("client_secret", secret),
        ("scope", "https://api.botframework.com/.default"),
    ]);
    let (status, answer) = match answer {
        Ok(answer) => (answer.status(), answer),
        Err(ureq::Error::Status(status, answer)) => (status, answer),
        Err(ureq::Error::Transport(t)) => {
            return Err(Refusal {
                code: None,
                says: t.kind().to_string(),
            });
        }
    };
    let said: Value = answer
        .into_string()
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default();
    if said["access_token"].as_str().is_some_and(|t| !t.is_empty()) {
        return Ok(());
    }
    // The lines after the first are ids for Microsoft's support.
    let first = said["error_description"].as_str().unwrap_or_default();
    let first = first.lines().next().unwrap_or_default();
    Err(Refusal {
        code: said["error_codes"][0].as_u64(),
        says: match first {
            "" => format!("it answered {status} and no reason"),
            _ => first.replace(secret, "<the secret>"),
        },
    })
}

/// The BlueBubbles server that has this Mac's texts.
struct BlueBubbles<'a> {
    server: &'a str,
    password: &'a str,
}

impl BlueBubbles<'_> {
    /// What it says to `method` on `path`, or the HTTP status (0 for no answer) and what went
    /// wrong. The address holds the password, so an error never shows it.
    fn ask(&self, method: &str, path: &str, body: Option<Value>) -> Result<Value, (u16, String)> {
        let request = ureq::request(method, &format!("{}/api/v1/{path}", self.server))
            .query("password", self.password)
            // 20 s: Claude 12-24, someone is waiting at a prompt; a guess.
            .timeout(Duration::from_secs(20));
        let answer = match body {
            Some(body) => request
                .set("Content-Type", "application/json")
                .send_string(&body.to_string()),
            None => request.call(),
        };
        let answer = match answer {
            Ok(answer) => answer.into_string().unwrap_or_default(),
            Err(ureq::Error::Status(status, _)) => return Err((status, format!("HTTP {status}"))),
            Err(ureq::Error::Transport(e)) => {
                return Err((0, no_connection(&e)));
            }
        };
        let mut answer: Value = serde_json::from_str(&answer)
            .map_err(|_| (0, "what answers there is not BlueBubbles".to_string()))?;
        match answer["status"]
            .as_u64()
            .and_then(|s| u16::try_from(s).ok())
        {
            Some(status @ 400..=599) => Err((status, format!("status {status}"))),
            _ => Ok(answer["data"].take()),
        }
    }
}

/// Telegram's answer to `method`, or the HTTP status (0 for none) and what went wrong. The address
/// holds the token, so an error never shows it.
fn ask(api: &str, token: &str, method: &str) -> Result<Value, (u16, String)> {
    let request = ureq::get(&format!("{api}/bot{token}/{method}"));
    // 20 s: Claude 12-24, someone is waiting at a prompt; a guess.
    match request.timeout(Duration::from_secs(20)).call() {
        Ok(answer) => answer
            .into_string()
            .ok()
            .and_then(|text| serde_json::from_str(&text).ok())
            .ok_or_else(|| (0, "its answer can't be read".into())),
        Err(ureq::Error::Status(status, _)) => Err((status, format!("HTTP {status}"))),
        Err(ureq::Error::Transport(e)) => Err((0, no_connection(&e))),
    }
}

/// Why nothing answered. It leaves out the error's own text, which starts with the address and
/// so shows the token or password in it.
fn no_connection(e: &ureq::Transport) -> String {
    let cause = std::error::Error::source(e).map(ToString::to_string);
    let cause = cause.map(|c| format!(": {c}{}", about_certificate(&c)));
    format!("no connection ({}{})", e.kind(), cause.unwrap_or_default())
}

/// What to look at when TLS turned a certificate down, from the words rustls has for it: the
/// clock for one out of its dates, and for any other, whoever answered with it.
fn about_certificate(cause: &str) -> &'static str {
    if !cause.contains("certificate") {
        ""
    } else if cause.contains("certificate expired") || cause.contains("certificate not valid yet") {
        "; check that this computer's date and time are right"
    } else {
        "; a VPN, a security app or the network may be answering in its place"
    }
}

// Unix only: the paths and programs here are a Mac's.
#[cfg(all(test, unix))]
#[allow(clippy::unwrap_used, clippy::panic)]
mod tests {
    use super::*;
    use ouro_daemon::credentials::MemoryKeychain;
    use std::cell::Cell;
    use std::sync::{Arc, Mutex};

    mod carry;
    mod mail;
    mod voice;

    const TOKEN: &str = "123456:ABC-def_1";

    struct Http {
        server: Arc<tiny_http::Server>,
        worker: Option<std::thread::JoinHandle<()>>,
    }

    impl Http {
        fn serve(
            server: tiny_http::Server,
            listen: impl FnOnce(Arc<tiny_http::Server>) + Send + 'static,
        ) -> Self {
            let server = Arc::new(server);
            let listening = server.clone();
            let worker = std::thread::spawn(move || listen(listening));
            Self {
                server,
                worker: Some(worker),
            }
        }
    }

    impl Drop for Http {
        fn drop(&mut self) {
            self.server.unblock();
            if let Some(worker) = self.worker.take()
                && let Err(failed) = worker.join()
            {
                if std::thread::panicking() {
                    eprintln!("synthetic HTTP worker panicked while its fixture unwound");
                } else {
                    std::panic::resume_unwind(failed);
                }
            }
        }
    }

    fn closed(at: &str) {
        let address = at
            .strip_prefix("http://")
            .unwrap()
            .parse::<std::net::SocketAddr>()
            .unwrap();
        let refused = std::net::TcpStream::connect(address).unwrap_err();
        assert_eq!(refused.kind(), std::io::ErrorKind::ConnectionRefused);
    }

    #[test]
    fn a_disposable_sense_fixture_closes_its_http_listener() {
        let mac = Mac::new();
        let at = mac.api.clone();
        drop(mac);
        closed(&at);

        let texts = Texts::new(&[]);
        let at = texts.at.clone();
        drop(texts);
        closed(&at);

        let phones = voice::Phones::new(vec![]);
        let at = phones.mac.api.clone();
        drop(phones);
        closed(&at);

        let service = mail::Service::new();
        let mac = service.mac();
        let at = mac.api.clone();
        drop(mac);
        drop(service);
        closed(&at);

        let mut mac = Mac::new();
        microsoft(&mut mac, "botframework.com");
        let at = mac.api.clone();
        drop(mac);
        closed(&at);
    }

    #[test]
    fn a_sense_fixture_closes_when_its_scope_unwinds() {
        let mac = Mac::new();
        let at = mac.api.clone();
        let failed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
            let _mac = mac;
            panic!("synthetic fixture teardown");
        }))
        .unwrap_err();
        assert_eq!(
            failed.downcast_ref::<&str>(),
            Some(&"synthetic fixture teardown")
        );
        closed(&at);
    }

    #[test]
    fn a_synthetic_http_worker_failure_is_not_discarded() {
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let at = format!("http://{}", server.server_addr().to_ip().unwrap());
        let http = Http::serve(server, |_| panic!("synthetic worker failure"));
        let failed =
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || drop(http))).unwrap_err();
        assert_eq!(
            failed.downcast_ref::<&str>(),
            Some(&"synthetic worker failure")
        );
        closed(&at);
    }

    #[test]
    fn a_synthetic_worker_failure_does_not_replace_scope_unwinding() {
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let at = format!("http://{}", server.server_addr().to_ip().unwrap());
        let http = Http::serve(server, |_| panic!("synthetic worker failure"));
        let failed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
            let _http = http;
            panic!("synthetic fixture teardown");
        }))
        .unwrap_err();
        assert_eq!(
            failed.downcast_ref::<&str>(),
            Some(&"synthetic fixture teardown")
        );
        closed(&at);
    }

    /// A Mac with one agent, `ada`, Telegram, and the web.
    struct Mac {
        dir: tempfile::TempDir,
        keychain: MemoryKeychain,
        api: String,
        calls: RefCell<Vec<String>>,
        /// Whether launchd ran the daemon, and whether it was busy, at each restart.
        restarts: RefCell<Vec<(bool, bool)>>,
        turns: Cell<Option<usize>>,
        /// launchd runs the daemon.
        by_launchd: bool,
        started: Cell<u64>,
        /// What the daemon says of the sense, one answer after the other; the last stays.
        says: RefCell<Vec<Value>>,
        comes_back: bool,
        /// What the agent's copies say, and whether the daemon hears them.
        copies: Value,
        /// How many looks at them work before one that fails.
        blind_after: Cell<Option<usize>>,
        hears: bool,
        /// Where its copies' records are, when it has any.
        place: Option<Place>,
        /// The daemon that runs is its LaunchAgent's.
        is_the_job: bool,
        /// What a call that has this in it fails with.
        fails: Cell<Option<&'static str>>,
        /// The command line of the daemon that runs.
        daemon: Cell<&'static str>,
        /// Whether an address on the web leads to the agent.
        tunnel: bool,
        /// v1's tunnel job is loaded.
        v1_tunnel: bool,
        line_unwatched: bool,
        servers: Vec<Http>,
    }

    fn working() -> Value {
        json!({"id": "telegram", "connected": true, "health": null})
    }

    fn broken() -> Value {
        json!({"id": "telegram", "connected": true,
            "health": {"status": "error", "detail": "Conflict: another program"}})
    }

    impl Mac {
        fn new() -> Self {
            Self::with_telegram("")
        }

        /// Telegram knows `TOKEN` alone, and gives its messages to `webhook` when there is one.
        fn with_telegram(webhook: &'static str) -> Self {
            let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
            let api = format!("http://{}", server.server_addr().to_ip().unwrap());
            let http = Http::serve(server, move |server| {
                for request in server.incoming_requests() {
                    let method = request.url().strip_prefix(&format!("/bot{TOKEN}/"));
                    let (status, answer) = match method {
                        Some("getMe") => (200, json!({"result": {"username": "ada_bot"}})),
                        Some("getWebhookInfo") => (200, json!({"result": {"url": webhook}})),
                        _ => (401, json!({"ok": false, "description": "Unauthorized"})),
                    };
                    let answer = tiny_http::Response::from_string(answer.to_string());
                    let _ = request.respond(answer.with_status_code(status));
                }
            });
            let dir = tempfile::tempdir().unwrap();
            for folder in ["bin", "ada.ouro", "agents"] {
                std::fs::create_dir(dir.path().join(folder)).unwrap();
            }
            for program in [
                "bin/sense-telegram",
                "bin/sense-imessage",
                "bin/sense-a2a",
                "bin/sense-teams",
                "bin/sense-mail",
                "bin/sense-voice",
            ] {
                std::fs::write(dir.path().join(program), "").unwrap();
            }
            std::fs::write(
                dir.path().join("ada.ouro/agent.json"),
                "{\"name\": \"ada\"}",
            )
            .unwrap();
            Self {
                dir,
                keychain: MemoryKeychain::new(),
                api,
                calls: RefCell::default(),
                restarts: RefCell::default(),
                turns: Cell::new(Some(0)),
                by_launchd: false,
                started: Cell::new(100),
                says: RefCell::new(vec![json!({"id": "telegram"}), working()]),
                comes_back: true,
                copies: json!({"off": "sync_off"}),
                blind_after: Cell::default(),
                hears: true,
                place: None,
                is_the_job: true,
                fails: Cell::default(),
                daemon: Cell::new(" --lane outward"),
                tunnel: true,
                v1_tunnel: false,
                line_unwatched: false,
                servers: vec![http],
            }
        }

        fn run(&self, program: &str, args: &[&str]) -> Result<String, String> {
            self.calls
                .borrow_mut()
                .push(format!("{program} {}", args.join(" ")));
            if let Some(call) = self.fails.get()
                && format!("{program} {}", args.join(" ")).contains(call)
            {
                return Err("no".into());
            }
            match (program, args) {
                ("ps", ["-axww", ..]) => Ok("7 /x/ouro-v2\n".into()),
                ("ps", _) => Ok(format!(
                    "7 /x/ouro-v2 up --foreground --bundle {}{}",
                    self.bundle().display(),
                    self.daemon.get()
                )),
                ("launchctl", ["print", job]) if job.ends_with(".v2.ada") && self.is_the_job => {
                    Ok("\tpid = 7\n".into())
                }
                ("id", _) => Ok("501\n".into()),
                ("launchctl", ["list"]) if self.v1_tunnel => {
                    Ok(format!("PID\tStatus\tLabel\n9\t0\t{}\n", teams_endpoint::V1_TUNNEL))
                }
                // A plist here is the JSON it was made from.
                ("plutil", ["-convert", "xml1", "-o", to, from]) => {
                    std::fs::copy(from, to).map_err(|e| e.to_string())?;
                    Ok(String::new())
                }
                ("plutil", [.., path]) if self.by_launchd && path.ends_with(".v2.ada.plist") => {
                    Ok(json!({"ProgramArguments": ["/x/ouro-v2", "up", "--foreground", "--bundle", self.bundle()]})
                        .to_string())
                }
                ("plutil", [.., path]) => std::fs::read_to_string(path).map_err(|e| e.to_string()),
                _ => Ok(String::new()),
            }
        }

        fn bundle(&self) -> PathBuf {
            self.dir.path().join("ada.ouro")
        }

        fn plist(&self) -> PathBuf {
            self.dir
                .path()
                .join("agents/bot.ouro.v2.ada.telegram.plist")
        }

        fn connect(&self, token: &str) -> (&'static str, String) {
            let (state, said) = self.set_up(&TELEGRAM_BOT, |here| here.telegram(token));
            assert!(!said.contains("ABC-def"), "the token is in {said}");
            (state, said)
        }

        fn a2a(&self, listen: &str, public: Option<&str>) -> (&'static str, String) {
            self.set_up(&AGENTS, |here| here.a2a(listen, public))
        }

        fn imessage(&self, texts: &Texts, password: &str, listen: &str) -> (&'static str, String) {
            let (state, said) = self.set_up(&MESSAGES, |here| {
                here.imessage(password, texts.given.then_some(&*texts.at), listen)
            });
            for secret in [Some(password.to_string()), self.webhook_secret()] {
                let shown = secret.filter(|s| !s.is_empty() && said.contains(s));
                assert_eq!(shown, None, "{said}");
            }
            (state, said)
        }

        fn webhook_secret(&self) -> Option<String> {
            self.keychain.get("ouroboros-v2.ada", WEBHOOK).unwrap()
        }

        fn teams(&self, secret: &str, bot: &Bot) -> (&'static str, String) {
            let (state, said) = self.set_up(&TEAMS, |here| here.teams(secret, bot));
            assert!(secret.is_empty() || !said.contains(secret), "{said}");
            (state, said)
        }

        fn app_secret(&self) -> Option<String> {
            self.keychain.get("ouroboros-v2.ada", SECRET).unwrap()
        }

        /// The options after `sense-a2a`'s token file.
        fn a2a_job(&self) -> Vec<String> {
            self.job_of("a2a")
        }

        fn job_of(&self, sense: &str) -> Vec<String> {
            let job = format!("agents/bot.ouro.v2.ada.{sense}.plist");
            let job = self.dir.path().join(job);
            let job = std::fs::read_to_string(job).unwrap_or_default();
            let options = launchd::plist_arguments(&job).unwrap_or_default();
            options.into_iter().skip(5).collect()
        }

        fn card(&self, url: &str) -> Option<Value> {
            if !on_this_mac(url) && !self.tunnel {
                return None;
            }
            let job = self.a2a_job();
            let own = job.iter().position(|o| o == "--public-url");
            Some(json!({"did": "did:key:zAda", "url": own.map(|at| &job[at + 1])}))
        }

        fn set_up(
            &self,
            channel: &Channel,
            how: impl FnOnce(&Connect) -> Result<ExecResult, Stop>,
        ) -> (&'static str, String) {
            let here = Connect {
                channel,
                asked: String::new(),
                card: &|url| self.card(url),
                proves: &|url, health, app| {
                    let asked = format!("prove {url} {health} {app}");
                    self.calls.borrow_mut().push(asked);
                    match self.tunnel {
                        true => Ok(()),
                        false => Err(Unready::AddressUnproved),
                    }
                },
                run: &|program, args| self.run(program, args),
                line_unwatched: &|| self.line_unwatched,
                rings: &|url, _, _| {
                    self.calls.borrow_mut().push(format!("ring {url}"));
                    self.tunnel.then_some(()).ok_or("no connection".into())
                },
                keychain: &self.keychain,
                api: &self.api,
                openai: &self.api,
                agents_dir: &self.dir.path().join("agents"),
                bin: &self.dir.path().join("bin"),
                agent: "ada",
                bundle: &self.bundle(),
                turns: &|| self.turns.get(),
                started: &|| self.started.get(),
                restart: &|ready| {
                    self.restarts
                        .borrow_mut()
                        .push((ready.by_launchd, ready.busy));
                    if self.comes_back {
                        self.started.set(self.started.get() + 100);
                    }
                    Ok(())
                },
                hears: &|| self.hears,
                hears_limit: Duration::from_millis(5),
                copies: &|| {
                    let left = self.blind_after.get();
                    self.blind_after.set(left.and_then(|n| n.checked_sub(1)));
                    match left {
                        Some(0) => json!({"unread": "git: timed out"}),
                        _ => self.copies.clone(),
                    }
                },
                claim: &|sense, gone| {
                    let place = self.place.as_ref();
                    let claim = |place| copies::claim(place, sense, 1_800_000_000_000, gone);
                    place.map(claim).transpose()
                },
                give_back: &|claimed| copies::give_back(self.place.as_ref().unwrap(), claimed),
                theirs: &RefCell::default(),
                unrecorded: &RefCell::default(),
                senses: &|| {
                    let mut says = self.says.borrow_mut();
                    let mut now = if says.len() > 1 {
                        says.remove(0)
                    } else {
                        says[0].clone()
                    };
                    now["id"] = json!(channel.id);
                    Ok(json!({"senses": [now]}))
                },
                pause: Duration::from_millis(1),
                limit: Duration::from_millis(60),
                wait_for_mail_key: |limit, pause, attempt| wait(limit, pause, attempt),
                holds: Duration::from_millis(5),
                bringing: None,
                stopped_there: false,
                brought: false,
            };
            let out = how(&here).unwrap_or_else(|stop| here.failed(stop));
            let ExecResult::Outcome { outcome, .. } = out else {
                panic!("it answers an outcome")
            };
            let said = outcome.to_json().to_string();
            (outcome.state.as_str(), said)
        }

        fn saved(&self) -> Option<String> {
            self.keychain.get("ouroboros-v2.ada", ACCOUNT).unwrap()
        }

        fn untouched(&self) {
            let agent = std::fs::read_to_string(self.bundle().join("agent.json")).unwrap();
            assert_eq!(agent, "{\"name\": \"ada\"}");
            assert_eq!(self.saved(), None);
            assert_eq!(self.webhook_secret(), None);
            assert_eq!(self.app_secret(), None);
            for item in ["senses/voice-twilio", "senses/voice-openai"] {
                assert_eq!(self.kept(item), None);
            }
            assert!(self.restarts.borrow().is_empty());
            let calls = self.calls.borrow();
            assert!(!calls.iter().any(|c| c.contains("bootstrap")), "{calls:?}");
        }
    }

    /// A BlueBubbles that takes the password `right one`, and where it posts texts.
    struct Texts {
        at: String,
        hooks: Arc<Mutex<Vec<(u64, String)>>>,
        /// Whether the person says where it is.
        given: bool,
        _http: Http,
    }

    impl Texts {
        fn new(hooks: &[String]) -> Self {
            Self::that_says(hooks, json!({}), json!({"active_alias": "ada@example.com"}))
        }

        fn that_says(hooks: &[String], info: Value, account: Value) -> Self {
            let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
            let at = format!("http://{}", server.server_addr().to_ip().unwrap());
            let hooks = Arc::new(Mutex::new(
                (1..).zip(hooks.iter().cloned()).collect::<Vec<_>>(),
            ));
            let shared = hooks.clone();
            let http = Http::serve(server, move |server| {
                for mut request in server.incoming_requests() {
                    let url = request.url().to_string();
                    let mut body = String::new();
                    request.as_reader().read_to_string(&mut body).unwrap();
                    let mut hooks = shared.lock().unwrap();
                    let data = match (request.method().as_str(), url.split('?').next().unwrap()) {
                        _ if !url.ends_with("?password=right%20one")
                            && !url.ends_with("?password=right+one") =>
                        {
                            None
                        }
                        ("GET", "/api/v1/server/info") => Some(info.clone()),
                        ("GET", "/api/v1/icloud/account") => Some(account.clone()),
                        ("GET", "/api/v1/webhook") => Some(json!(
                            hooks
                                .iter()
                                .map(|(id, url)| json!({"id": id, "url": url}))
                                .collect::<Vec<_>>()
                        )),
                        ("POST", "/api/v1/webhook") => {
                            let new: Value = serde_json::from_str(&body).unwrap();
                            assert_eq!(new["events"], json!(["*"]));
                            let id = hooks.iter().map(|(id, _)| id + 1).max().unwrap_or(1);
                            hooks.push((id, new["url"].as_str().unwrap().into()));
                            Some(json!({}))
                        }
                        ("DELETE", path) => {
                            hooks.retain(|(id, _)| !path.ends_with(&format!("/{id}")));
                            Some(json!({}))
                        }
                        other => panic!("{other:?}"),
                    };
                    drop(hooks);
                    let status = if data.is_some() { 200 } else { 401 };
                    let answer = json!({"status": status, "data": data}).to_string();
                    let answer = tiny_http::Response::from_string(answer);
                    let _ = request.respond(answer.with_status_code(status));
                }
            });
            Self {
                at,
                hooks,
                given: true,
                _http: http,
            }
        }

        fn posts_to(&self) -> Vec<String> {
            let hooks = self.hooks.lock().unwrap();
            hooks.iter().map(|(_, url)| url.clone()).collect()
        }
    }

    #[test]
    fn bluebubbles_password_ends_as_a_job_that_gets_the_texts() {
        let mac = Mac::new();
        let was = r#"{"senses": {"bluebubbles": {"enabled": true, "hostUsername": "ada"}}}"#;
        std::fs::write(mac.bundle().join("agent.json"), was).unwrap();
        let (at, other) = (free(), "https://example.com/hook".to_string());
        let old = format!("http://localhost:{}/bluebubbles-webhook", &at[10..]);
        let mut texts = Texts::new(&[old, other.clone()]);
        let (state, said) = mac.imessage(&texts, "right one", &at);
        assert_eq!(state, "done", "{said}");
        assert!(said.contains("ada@example.com"), "{said}");
        assert!(said.contains("in `ouro chat ada`"), "{said}");

        let secret = mac.webhook_secret().unwrap();
        let ours = format!("http://{at}/webhook?secret={secret}");
        assert_eq!(texts.posts_to(), [other.clone(), ours.clone()]);
        let agent = std::fs::read_to_string(mac.bundle().join("agent.json")).unwrap();
        let agent: Value = serde_json::from_str(&agent).unwrap();
        assert_eq!(
            agent["senses"],
            json!({"bluebubbles": {"enabled": false, "hostUsername": "ada"},
                "imessage": {"enabled": true, "listen": at}})
        );
        let job = mac.job_of("imessage").join(" ");
        assert!(job.contains("--keychain ouroboros-v2.ada"), "{job}");
        assert!(
            !job.contains("right one") && !job.contains(&secret),
            "{job}"
        );
        assert_eq!(*mac.restarts.borrow(), [(false, false)]);

        // A new address keeps the secret, needs no restart, and leaves no second way in.
        *mac.says.borrow_mut() = vec![working()];
        let _its_own = std::net::TcpListener::bind(&at).unwrap();
        let (state, said) = mac.imessage(&texts, "right one", &at);
        assert_eq!(state, "done", "{said}");
        assert_eq!(texts.posts_to(), [other.clone(), ours]);
        let next = free();
        // Where BlueBubbles is needn't be said twice.
        texts.given = false;
        let (state, said) = mac.imessage(&texts, "right one", &next);
        assert_eq!(state, "done", "{said}");
        let ours = format!("http://{next}/webhook?secret={secret}");
        assert_eq!(texts.posts_to(), [other, ours]);
        assert_eq!(mac.restarts.borrow().len(), 1);
    }

    #[test]
    fn a_mac_where_nothing_finds_a_dead_line_to_apple_is_told_how_to_add_that() {
        let install = crate::push_line_check::INSTALL;
        // A daemon that restarts later, once its turn is over, and one that restarts now.
        for (turns, state) in [(1, "queued"), (0, "done")] {
            for line_unwatched in [false, true] {
                let mut mac = Mac::new();
                mac.turns.set(Some(turns));
                mac.line_unwatched = line_unwatched;
                let (now, said) = mac.imessage(&Texts::new(&[]), "right one", &free());
                assert_eq!(now, state, "{said}");
                let said: Value = serde_json::from_str(&said).unwrap();
                let summary = said["summary"].as_str().unwrap();
                assert_eq!(summary.contains(install), line_unwatched, "{said}");
                let next = said["next"].as_array().unwrap();
                let told = next.iter().any(|step| step["command"] == install);
                assert_eq!(told, line_unwatched, "{said}");
            }
        }
    }

    #[test]
    fn a_bluebubbles_that_would_not_work_changes_nothing() {
        let fine = json!({"active_alias": "ada@example.com"});
        let out = json!({"apple_id": null, "active_alias": null});
        for (password, info, account, why) in [
            ("", json!({}), &fine, "there is no password"),
            ("wrong", json!({}), &fine, "does not take this password"),
            (
                "right one",
                json!({"private_api": false}),
                &fine,
                "Private API is off",
            ),
            (
                "right one",
                json!({"private_api": true, "helper_connected": false}),
                &fine,
                "has not reached Messages",
            ),
            (
                "right one",
                json!({"computer_id": "bob@mini"}),
                &out,
                "signed out for bob",
            ),
        ] {
            let mac = Mac::new();
            let texts = Texts::that_says(&[], info, account.clone());
            let (state, said) = mac.imessage(&texts, password, &free());
            assert_eq!(state, "failed", "{said}");
            assert!(said.contains(why), "{said}");
            assert!(texts.posts_to().is_empty());
            mac.untouched();
        }
    }

    #[test]
    fn a_bluebubbles_or_port_out_of_reach_changes_nothing() {
        let taken = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let taken = taken.local_addr().unwrap().to_string();
        let free = free();
        for (server, listen, why) in [
            (
                Some("http://127.0.0.1:1"),
                free.as_str(),
                "does not answer at",
            ),
            (
                Some("https://bubbles.example"),
                &free,
                "not a BlueBubbles on",
            ),
            (Some("127.0.0.1:1234"), &free, "not a BlueBubbles on"),
            (
                Some("http://127.0.0.1:1@bubbles.example"),
                &free,
                "not a BlueBubbles on",
            ),
            (None, "0.0.0.0:18790", "is not a port of this Mac alone"),
            (None, "18790", "is not a port of this Mac alone"),
            (None, &taken, "can't listen on"),
        ] {
            let mac = Mac::new();
            let mut texts = Texts::new(&[]);
            if let Some(server) = server {
                texts.at = server.into();
            }
            let (state, said) = mac.imessage(&texts, "right one", listen);
            assert_eq!(state, "failed", "{said}");
            assert!(said.contains(why), "{said}");
            mac.untouched();
        }
    }

    #[test]
    fn texts_another_agent_gets_stay_with_it() {
        let its = std::net::TcpListener::bind(free()).unwrap();
        let port = its.local_addr().unwrap().port();
        let hook = format!("http://127.0.0.1:{port}/webhook?secret=its-own");
        let texts = Texts::new(std::slice::from_ref(&hook));
        let mac = Mac::new();
        let (state, said) = mac.imessage(&texts, "right one", &free());
        assert_eq!(state, "failed", "{said}");
        assert!(said.contains(&format!("on port {port}")), "{said}");
        assert!(!said.contains("its-own"), "{said}");
        mac.untouched();

        // One that is only stopped gets them again when it starts, on whichever port this one asks for.
        drop(its);
        until_gone(&format!("127.0.0.1:{port}"));
        let job = mac.dir.path().join("agents/bot.ouro.v2.bob.imessage.plist");
        let bobs = json!({"Label": "bot.ouro.v2.bob.imessage", "ProgramArguments": ["/x/sense-imessage",
            "--sense-socket", "/x/bob.ouro/state/sense.sock", "--listen", format!("127.0.0.1:{port}")]});
        std::fs::write(&job, bobs.to_string()).unwrap();
        for listen in [free(), format!("127.0.0.1:{port}")] {
            let (state, said) = mac.imessage(&texts, "right one", &listen);
            assert_eq!(state, "failed", "{said}");
            assert!(said.contains("bot.ouro.v2.bob.imessage.plist"), "{said}");
            assert_eq!(texts.posts_to(), std::slice::from_ref(&hook));
        }

        // One that is gone gets nothing, and its own address is left for it.
        std::fs::remove_file(&job).unwrap();
        let (state, said) = mac.imessage(&texts, "right one", &free());
        assert_eq!(state, "done", "{said}");
        assert_eq!(texts.posts_to().len(), 2);
        assert_eq!(texts.posts_to()[0], hook);
    }

    /// A Mac with no port to spare for the test connection says the same as for an address it lacks.
    #[test]
    fn a_listener_is_not_gone_when_the_mac_has_no_port_left_to_ask_it_from() {
        let its = std::net::TcpListener::bind(free()).unwrap();
        let no_port = std::io::ErrorKind::AddrNotAvailable.into();
        let said = judge(its.local_addr().unwrap(), Err(no_port));
        assert!(matches!(said, Listener::Unclear(_)), "{said:?}");
    }

    /// A listener that takes no connection, with its short queue full, so nobody gets an answer.
    fn busy() -> (std::net::TcpListener, Vec<std::net::TcpStream>) {
        let its = std::net::TcpListener::bind(free()).unwrap();
        let at = its.local_addr().unwrap();
        rustix::net::listen(&its, 1).unwrap();
        let mut waiting = Vec::new();
        // 3 s: Claude 2026-12-30, longer than `listener` waits, so a slow machine isn't taken for a
        // full queue; guess.
        let limit = Duration::from_secs(3);
        while let Ok(one) = std::net::TcpStream::connect_timeout(&at, limit) {
            waiting.push(one);
            assert!(waiting.len() < 50, "its queue never fills");
        }
        (its, waiting)
    }

    #[test]
    fn texts_a_busy_agent_may_get_stay_with_it() {
        let (its, _waiting) = busy();
        let at = its.local_addr().unwrap();
        let hook = format!("http://{at}/webhook?secret=its-own");
        let texts = Texts::new(std::slice::from_ref(&hook));
        let mac = Mac::new();
        let (state, said) = mac.imessage(&texts, "right one", &free());
        assert_eq!(state, "failed", "{said}");
        for word in ["may already get", &format!("port {}", at.port()), "again"] {
            assert!(said.contains(word), "{word}: {said}");
        }
        assert!(!said.contains("its-own"), "{said}");
        assert_eq!(texts.posts_to(), [hook]);
        mac.untouched();
    }

    #[test]
    fn a_port_that_gives_no_answer_is_not_called_used() {
        let (its, _waiting) = busy();
        let here = its.local_addr().unwrap();
        let at = free().parse().unwrap();
        let (said, next) = free_to_listen(at, here).unwrap_err();
        assert!(said.contains("may already use that port"), "{said}");
        assert!(next.contains("again"), "{next}");
    }

    #[test]
    fn a_webhook_is_looked_for_at_its_own_address() {
        let port = free().parse::<SocketAddr>().unwrap().port();
        // A machine without IPv6 has no such webhook.
        let Ok(_its) = std::net::TcpListener::bind(("::1", port)) else {
            return;
        };
        let hook = format!("http://[::1]:{port}/webhook?secret=its-own");
        let texts = Texts::new(std::slice::from_ref(&hook));
        let mac = Mac::new();
        let (state, said) = mac.imessage(&texts, "right one", &free());
        assert_eq!(state, "failed", "{said}");
        assert!(said.contains("already gets these texts"), "{said}");
        mac.untouched();
    }

    // Other systems have every 127 address.
    #[cfg(target_os = "macos")]
    #[test]
    fn an_address_this_mac_lacks_is_named_beside_a_webhook_left_behind() {
        let texts = Texts::new(&[format!("http://{}/webhook?secret=its-own", free())]);
        let mac = Mac::new();
        let lacks: SocketAddr = free().replace("127.0.0.1", "127.83.214.9").parse().unwrap();
        assert_eq!(listener(lacks), Listener::Gone);
        let (state, said) = mac.imessage(&texts, "right one", &lacks.to_string());
        assert_eq!(state, "failed", "{said}");
        assert!(said.contains("doesn't have the address"), "{said}");
        mac.untouched();
    }

    #[test]
    fn an_imessage_job_with_password_files_is_left_alone() {
        let mac = Mac::new();
        std::fs::write(
            mac.dir.path().join("agents/bot.ouro.v2.ada.imessage.plist"),
            json!({"Label": "bot.ouro.v2.ada.imessage", "ProgramArguments": ["/x/sense-imessage",
                "--sense-socket", mac.bundle().join("state/sense.sock"),
                "--password-file", "/x/password"]})
            .to_string(),
        )
        .unwrap();
        let (_, said) = mac.imessage(&Texts::new(&[]), "right one", &free());
        assert!(said.contains("put the new one in the file"), "{said}");
        mac.untouched();
    }

    const APP: &str = "11111111-2222-3333-4444-555555555555";
    const TENANT: &str = "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee";

    /// Microsoft, which gives `APP` a token at `directory` alone for the secret `right~one`.
    fn microsoft(mac: &mut Mac, directory: &'static str) {
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let at = format!("http://{}", server.server_addr().to_ip().unwrap());
        let http = Http::serve(server, move |server| {
            for mut request in server.incoming_requests() {
                let mut body = String::new();
                request.as_reader().read_to_string(&mut body).unwrap();
                let path = request.url().to_string();
                let refused = |code: u64, says: &str| {
                    json!({"error": "invalid_client", "error_codes": [code],
                        "error_description": format!("AADSTS{code}: {says}\r\nTrace ID: 1")})
                };
                let answer = if path != format!("/{directory}/oauth2/v2.0/token") {
                    match path.contains("0000") {
                        true => refused(90_002, "no such tenant"),
                        false => refused(NOT_THERE, "not found in the directory"),
                    }
                } else if body.contains("client_secret=s-old") {
                    refused(7_000_222, "expired")
                } else if body.contains("client_secret=s-blocked") {
                    refused(53_003, "blocked")
                } else if body.contains("client_secret=s-odd") {
                    refused(1, "s-odd is s-odd")
                } else if body.contains("client_secret=s-mute") {
                    json!({})
                } else if !body.contains("client_secret=right%7Eone")
                    && !body.contains("client_secret=right~one")
                {
                    refused(7_000_215, "wrong")
                } else {
                    assert!(body.contains(&format!("client_id={APP}")), "{body}");
                    json!({"access_token": "t"})
                };
                let status = if answer["access_token"].is_string() {
                    200
                } else {
                    401
                };
                let answer = tiny_http::Response::from_string(answer.to_string());
                let _ = request.respond(answer.with_status_code(status));
            }
        });
        mac.api = at;
        mac.servers.push(http);
    }

    fn bot(listen: &str) -> Bot<'_> {
        Bot {
            app_id: Some(APP),
            tenant: Some(TENANT),
            listen,
            public: None,
        }
    }

    #[test]
    fn a_teams_bot_ends_as_a_job_that_says_what_azure_still_needs() {
        let mut mac = Mac::new();
        microsoft(&mut mac, "botframework.com");
        // One address gets every message, so another copy that has Teams is no reason to stop.
        mac.copies = json!([{"name": "mini", "here": false, "seen_s_ago": 3, "senses": ["teams"]}]);
        let at = free();
        let (state, said) = mac.teams("right~one", &bot(&at));
        assert_eq!(state, "done", "{said}");
        let port = &at[10..];
        for left in [
            format!("users=28:{APP}"),
            format!("tunnel to port {port}>/api/messages"),
            "add Microsoft Teams".into(),
        ] {
            assert!(said.contains(&left), "{left}: {said}");
        }
        assert!(!said.contains("from v1"), "{said}");
        assert_eq!(mac.app_secret().as_deref(), Some("right~one"));
        let agent = std::fs::read_to_string(mac.bundle().join("agent.json")).unwrap();
        let agent: Value = serde_json::from_str(&agent).unwrap();
        assert_eq!(
            agent["senses"],
            json!({"teams": {"enabled": true, "listen": at}})
        );
        let staging = mac.bundle().join("state/senses/teams/staging");
        assert_eq!(
            mac.job_of("teams"),
            [
                "--app-id",
                APP,
                "--listen",
                &at,
                "--app-secret-keychain",
                "ouroboros-v2.ada",
                "--staging-dir",
                &staging.to_string_lossy(),
                "--allowed-tenant",
                TENANT
            ]
        );
    }

    #[test]
    fn a_bot_only_its_organisation_knows_signs_in_there() {
        let mut mac = Mac::new();
        microsoft(&mut mac, TENANT);
        let (state, said) = mac.teams("right~one", &bot(&free()));
        assert_eq!(state, "done", "{said}");
        let url = format!("{}/{TENANT}/oauth2/v2.0/token", mac.api);
        assert!(mac.job_of("teams").ends_with(&["--token-url".into(), url]));
    }

    #[test]
    fn a_bot_that_is_set_up_keeps_what_is_not_given_again() {
        let mut mac = Mac::new();
        microsoft(&mut mac, "botframework.com");
        let at = free();
        assert_eq!(mac.teams("right~one", &bot(&at)).0, "done");
        let job = mac.job_of("teams");
        let same = Bot {
            app_id: None,
            tenant: None,
            listen: &at,
            public: None,
        };
        let (state, said) = mac.teams("", &same);
        assert_eq!(state, "done", "{said}");
        assert_eq!(mac.job_of("teams"), job);
        assert_eq!(mac.app_secret().as_deref(), Some("right~one"));

        // A secret Microsoft refuses leaves the one that works.
        let (state, said) = mac.teams("wrong", &same);
        assert_eq!(state, "failed", "{said}");
        assert_eq!(mac.app_secret().as_deref(), Some("right~one"));
    }

    #[test]
    fn a_bot_microsoft_does_not_take_changes_nothing() {
        let mut mac = Mac::new();
        microsoft(&mut mac, "botframework.com");
        for (secret, why) in [
            ("wrong", "not its Secret ID"),
            ("s-old", "this client secret has expired"),
            ("s-blocked", "Conditional Access"),
            ("s-odd", "AADSTS1: <the secret> is <the secret>; nothing"),
            ("s-mute", "answered 401 and no reason"),
            ("", "there is no client secret"),
        ] {
            let (state, said) = mac.teams(secret, &bot(&free()));
            assert_eq!(state, "failed", "{said}");
            assert!(said.contains(why), "{why}: {said}");
        }
        microsoft(&mut mac, "nowhere");
        let (_, said) = mac.teams("right~one", &bot(&free()));
        assert!(said.contains(&format!("no app {APP}")), "{said}");
        let nobody = Bot {
            tenant: Some("00000000-0000-0000-0000-000000000000"),
            ..bot("127.0.0.1:1")
        };
        let (_, said) = mac.teams("right~one", &nobody);
        assert!(said.contains("no organisation 0000"), "{said}");
        mac.api = "http://127.0.0.1:1".into();
        let (_, said) = mac.teams("right~one", &bot(&free()));
        assert!(said.contains("could not sign the bot in"), "{said}");
        mac.untouched();
    }

    #[test]
    fn a_bot_that_is_not_all_there_changes_nothing() {
        let mut mac = Mac::new();
        microsoft(&mut mac, "botframework.com");
        let at = free();
        let given = |app_id, tenant, listen, public| Bot {
            app_id,
            tenant,
            listen,
            public,
        };
        let (app, tenant) = (Some(APP), Some(TENANT));
        for (bot, why) in [
            (given(None, tenant, &at, None), "ID is missing"),
            (given(app, None, &at, None), "`--tenant`"),
            (
                given(Some("ada-bot"), tenant, &at, None),
                "`ada-bot` is not",
            ),
            (
                given(app, Some("contoso.com"), &at, None),
                "`contoso.com` is",
            ),
            (given(app, tenant, "0.0.0.0:1", None), "`--port`"),
            (given(app, tenant, "18791", None), "`--port`"),
            (given(app, tenant, &at, Some("http://a.example")), "https"),
            (given(app, tenant, &at, Some("https://")), "https"),
        ] {
            let (state, said) = mac.teams("right~one", &bot);
            assert_eq!(state, "failed", "{said}");
            assert!(said.contains(why), "{why}: {said}");
        }
        let busy = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let taken = busy.local_addr().unwrap().to_string();
        let (state, said) = mac.teams("right~one", &bot(&taken));
        assert_eq!(state, "failed", "{said}");
        assert!(said.contains("already uses that port"), "{said}");
        mac.untouched();
    }

    #[test]
    fn the_address_teams_writes_to_is_proved() {
        let mut mac = Mac::new();
        microsoft(&mut mac, "botframework.com");
        let at = free();
        for public in ["https://a.example/", "https://a.example/api/messages"] {
            let bot = Bot {
                public: Some(public),
                ..bot(&at)
            };
            let (state, said) = mac.teams("right~one", &bot);
            assert_eq!(state, "done", "{said}");
            let endpoint = "set the messaging endpoint to https://a.example/api/messages.";
            assert!(said.contains(endpoint), "{said}");
        }
        let proved = format!("prove https://a.example/api/messages http://{at}/health {APP}");
        assert!(mac.calls.borrow().contains(&proved));

        mac.tunnel = false;
        let elsewhere = Bot {
            public: Some("https://a.example"),
            ..bot(&at)
        };
        let (state, said) = mac.teams("right~one", &elsewhere);
        assert_eq!(state, "failed", "{said}");
        assert!(
            said.contains("ready on this Mac, but https://a.example"),
            "{said}"
        );
    }

    #[test]
    fn a_tunnel_from_v1_that_points_the_bot_is_named() {
        let mut mac = Mac::new();
        microsoft(&mut mac, "botframework.com");
        mac.v1_tunnel = true;
        let (_, said) = mac.teams("right~one", &bot(&free()));
        assert!(
            said.contains("A tunnel job from v1 runs on this Mac"),
            "{said}"
        );
    }

    #[test]
    fn a_busy_agent_takes_teams_after_its_restart() {
        for public in [None, Some("https://a.example")] {
            let mut mac = Mac::new();
            microsoft(&mut mac, "botframework.com");
            mac.by_launchd = true;
            mac.turns.set(Some(1));
            let at = free();
            let given = Bot { public, ..bot(&at) };
            let (state, said) = mac.teams("right~one", &given);
            assert_eq!(state, "queued", "{said}");
            assert!(said.contains(&format!("users=28:{APP}")), "{said}");
            let unproved = said.contains(
                "https://a.example/api/messages leads here isn't checked yet: run `ouro connect",
            );
            assert_eq!(unproved, public.is_some(), "{said}");
        }
    }

    #[test]
    fn a_token_ends_as_a_job_that_listens_and_holds_no_secret() {
        let mac = Mac::new();
        let (state, said) = mac.connect(TOKEN);
        assert_eq!(state, "done", "{said}");
        assert!(
            said.contains("@ada_bot") && said.contains("ouro chat ada"),
            "{said}"
        );
        assert_eq!(mac.saved().unwrap(), TOKEN);
        let agent = std::fs::read_to_string(mac.bundle().join("agent.json")).unwrap();
        let agent: Value = serde_json::from_str(&agent).unwrap();
        assert_eq!(
            agent,
            json!({"name": "ada", "senses": {"telegram": {"enabled": true}}})
        );
        let job = std::fs::read_to_string(mac.plist()).unwrap();
        assert!(!job.contains("ABC-def"), "{job}");
        assert!(job.contains("ouroboros-v2.ada"), "{job}");
        // Another bot must not go on from this one's place.
        assert!(job.contains("senses/telegram/offset-123456"), "{job}");
        assert!(
            mac.bundle()
                .join("state/sense-tokens/telegram.token")
                .exists()
        );
        assert_eq!(*mac.restarts.borrow(), [(false, false)]);
        let calls = mac.calls.borrow();
        assert!(
            calls.iter().any(|c| c.starts_with("launchctl bootstrap")),
            "{calls:?}"
        );
    }

    #[test]
    fn a_new_token_replaces_the_old_one_without_a_restart() {
        let mac = Mac::new();
        std::fs::write(
            mac.plist(),
            json!({"Label": "bot.ouro.v2.ada.telegram", "ProgramArguments":
                [mac.dir.path().join("bin/sense-telegram"), "--sense-socket",
                 mac.bundle().join("state/sense.sock"), "--bot-token-keychain", "ouroboros-v2.ada"]})
            .to_string(),
        )
        .unwrap();
        mac.keychain
            .set("ouroboros-v2.ada", ACCOUNT, "1:old")
            .unwrap();
        *mac.says.borrow_mut() = vec![working()];
        // Nothing is cut off, so it does not matter that the agent is busy.
        mac.turns.set(Some(1));
        let (state, said) = mac.connect(TOKEN);
        assert_eq!(state, "done", "{said}");
        assert_eq!(mac.saved().unwrap(), TOKEN);
        assert!(mac.restarts.borrow().is_empty());
    }

    #[test]
    fn a_job_someone_else_set_up_is_left_alone() {
        for name in ["bot.ouro.v2.ada.telegram.plist", "mine.plist"] {
            let mac = Mac::new();
            let plist = mac.dir.path().join("agents").join(name);
            std::fs::write(
                &plist,
                json!({"Label": "mine", "ProgramArguments": ["/x/sense-telegram", "--sense-socket",
                    mac.bundle().join("state/sense.sock"), "--bot-token-file", "/x/token"]})
                .to_string(),
            )
            .unwrap();
            let (state, said) = mac.connect(TOKEN);
            assert_eq!(state, "failed");
            assert!(said.contains(name), "{said}");
            mac.untouched();
        }
    }

    #[test]
    fn a_token_that_would_not_work_changes_nothing() {
        for (token, webhook, why) in [
            ("hello", "", "looks like"),
            ("1:not/a token", "", "looks like"),
            ("999:unknown", "", "does not know this token"),
            (
                TOKEN,
                "https://me:pw@bots.example/hook/SECRET?t=1",
                "at bots.example;",
            ),
        ] {
            let mac = Mac::with_telegram(webhook);
            let (state, said) = mac.connect(token);
            assert_eq!(state, "failed");
            assert!(said.contains(why), "{said}");
            assert!(!said.contains("SECRET") && !said.contains("pw@"), "{said}");
            mac.untouched();
        }
        // Nothing there, and something there that doesn't speak TLS: it says which.
        let plain = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = plain.local_addr().unwrap();
        std::thread::spawn(move || {
            use std::io::{Read, Write};
            let (mut client, _) = plain.accept().unwrap();
            let _ = client.read(&mut [0; 16_384]).unwrap();
            client
                .write_all(b"HTTP/1.1 400 Bad Request\r\n\r\n")
                .unwrap();
        });
        for (api, why) in [
            ("http://127.0.0.1:1".into(), "refused"),
            (format!("https://{address}"), "corrupt message"),
        ] {
            let mut mac = Mac::new();
            mac.api = api;
            let (_, said) = mac.connect(TOKEN);
            assert!(said.contains("could not check"), "{said}");
            assert!(said.contains(why) && !said.contains(TOKEN), "{said}");
            mac.untouched();
        }
    }

    #[test]
    fn a_certificate_turned_down_says_what_to_look_at() {
        for (cause, look_at) in [
            ("invalid peer certificate: UnknownIssuer", "VPN"),
            ("invalid peer certificate: BadSignature", "VPN"),
            (
                "invalid peer certificate: Other(OtherError(CaUsedAsEndEntity))",
                "VPN",
            ),
            (
                "invalid peer certificate: certificate not valid for name \"api.telegram.org\"",
                "VPN",
            ),
            (
                "invalid peer certificate: certificate expired: verification time 9",
                "date and time",
            ),
            (
                "invalid peer certificate: certificate not valid yet: verification time 1",
                "date and time",
            ),
        ] {
            assert!(about_certificate(cause).contains(look_at), "{cause}");
        }
        assert_eq!(about_certificate("Connection refused (os error 61)"), "");
    }

    #[test]
    fn a_busy_agent_takes_it_after_a_restart_whoever_runs_the_daemon() {
        for (turns, by_launchd) in [
            (Some(1), false),
            (None, false),
            (Some(1), true),
            (None, true),
        ] {
            let mut mac = Mac::new();
            mac.turns.set(turns);
            mac.by_launchd = by_launchd;
            *mac.says.borrow_mut() = vec![json!({"id": "telegram"})];
            let (state, said) = mac.connect(TOKEN);
            assert_eq!(state, "queued", "{said}");
            assert!(said.contains("cuts off the turns it is running"), "{said}");
            assert_eq!(*mac.restarts.borrow(), [(by_launchd, true)]);
        }
    }

    #[test]
    fn it_says_done_only_once_messages_get_in() {
        let mac = Mac::new();
        *mac.says.borrow_mut() = vec![json!({"id": "telegram"}), working(), broken()];
        let (state, said) = mac.connect(TOKEN);
        assert_eq!(state, "failed");
        assert!(said.contains("Conflict: another program"), "{said}");

        // Telegram refuses the new program for a moment after the old one stops.
        *mac.says.borrow_mut() = vec![working(), broken(), broken(), working()];
        assert_eq!(mac.connect(TOKEN).0, "done");

        let mut mac = Mac::new();
        mac.comes_back = false;
        let (state, said) = mac.connect(TOKEN);
        assert_eq!(state, "failed");
        assert!(said.contains("has not answered"), "{said}");
    }

    #[test]
    fn a_program_someone_started_by_hand_is_left_alone() {
        let mac = Mac::new();
        *mac.says.borrow_mut() = vec![working()];
        mac.fails
            .set(Some("print gui/501/bot.ouro.v2.ada.telegram"));
        let (state, said) = mac.connect(TOKEN);
        assert_eq!(state, "failed");
        assert!(said.contains("started by hand"), "{said}");
        mac.untouched();
    }

    #[test]
    fn telegram_on_another_machine_stays_there() {
        // One on its own writes every 15 minutes, so it can look silent and still be there.
        let copy = |seen: u64| {
            json!([{"name": "new-mac", "here": false, "alive": false, "seen_s_ago": seen,
                "senses": ["telegram"]}])
        };
        let unreadable = json!([{"name": "another copy", "here": false, "unreadable": true,
            "seen_s_ago": 60}]);
        let stopped = |seen: u64| {
            json!([{"name": "new-mac", "here": false, "stopped": true, "seen_s_ago": seen,
                "senses": ["telegram"]}])
        };
        for (copies, started, hears, says) in [
            (stopped(20), 100, true, "can't hear its copies"),
            (copy(100), 100, true, "from new-mac"),
            (copy(900), 100, true, "new-mac had"),
            (copy(900), 100, false, "new-mac had"),
            // Old notes say nothing of now, so a daemon has to be up and hear the others.
            (copy(7200), 0, false, "isn't running here"),
            (copy(7200), 100, false, "can't hear its copies"),
            (unreadable, 100, true, "can't read"),
            (
                json!({"unread": "git: gone"}),
                100,
                true,
                "machines' notes (git: gone)",
            ),
        ] {
            let mut mac = Mac::new();
            (mac.copies, mac.hears) = (copies, hears);
            mac.started.set(started);
            let (state, said) = mac.connect(TOKEN);
            assert_eq!(state, "failed");
            assert!(said.contains(says), "{said}");
            mac.untouched();
        }
        // A look that fails at any point is no word that nobody has it.
        for after in 0..5 {
            let mut mac = Mac::new();
            mac.copies = copy(100);
            mac.blind_after.set(Some(after));
            let (state, said) = mac.connect(TOKEN);
            assert_eq!(state, "failed", "look {after}: {said}");
            mac.untouched();
        }
        for gone in [copy(7200), stopped(200)] {
            let mut mac = Mac::new();
            mac.copies = gone;
            assert_eq!(mac.connect(TOKEN).0, "done");
        }
    }

    #[test]
    fn a_daemon_that_would_not_come_back_is_not_stopped() {
        let own = " --lane outward --allow-env";
        for (by_launchd, daemon, fails, why) in [
            (false, own, None, "with --allow-env"),
            (false, " --lane inner", None, "with --lane"),
            (
                false,
                " --lane outward",
                Some("--check"),
                "would not start: no",
            ),
            // Its LaunchAgent is there, and someone started this one beside it.
            (true, own, None, "with --allow-env"),
            (
                true,
                " --lane outward",
                Some("--check"),
                "would not start: no",
            ),
        ] {
            let mut mac = Mac::new();
            (mac.by_launchd, mac.is_the_job) = (by_launchd, false);
            mac.daemon.set(daemon);
            mac.fails.set(fails);
            let (state, said) = mac.connect(TOKEN);
            assert_eq!(state, "failed");
            assert!(said.contains(why), "{said}");
            mac.untouched();
        }
        // The options of one launchd runs are in its plist, so they come back with it.
        let mut mac = Mac::new();
        mac.by_launchd = true;
        mac.daemon.set(own);
        assert_eq!(mac.connect(TOKEN).0, "done");
    }

    #[test]
    fn a_missing_program_is_named_first() {
        let mac = Mac::new();
        std::fs::remove_file(mac.dir.path().join("bin/sense-telegram")).unwrap();
        let (_, said) = mac.connect(TOKEN);
        assert!(said.contains("ouro update"), "{said}");
        mac.untouched();
    }

    /// An address on this Mac that nothing listens on, and that no other test here is given. It is
    /// below the ports a system picks for `:0`, where a server in another test could take it.
    fn free() -> String {
        use std::sync::atomic::{AtomicU16, Ordering};
        static NEXT: AtomicU16 = AtomicU16::new(0);
        const FIRST: u16 = 20_000;
        const COUNT: u16 = 10_000;
        // In CI each test is a process of its own, often numbered right after the last one. Starting at
        // the number itself made one test's second port the next test's first, so this spreads them.
        let start = (u64::from(std::process::id()) * 6_181 % u64::from(COUNT)) as u16;
        let at = (0..COUNT)
            .map(|_| FIRST + (start + NEXT.fetch_add(1, Ordering::Relaxed) % COUNT) % COUNT)
            .map(|port| format!("127.0.0.1:{port}"))
            .find(|at| {
                listener(at.parse().unwrap()) == Listener::Gone
                    && std::net::TcpListener::bind(at).is_ok()
            })
            .unwrap();
        until_gone(&at);
        at
    }

    /// A process another test is starting holds a copy of a listener just dropped until it runs its
    /// program, and the port answers until then.
    fn until_gone(at: &str) {
        // 10 s: Claude 2026-12-28, far longer than starting a program takes; guess.
        let deadline = Instant::now() + Duration::from_secs(10);
        while listener(at.parse().unwrap()) != Listener::Gone {
            assert!(Instant::now() < deadline, "{at} still answers");
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    #[test]
    fn other_agents_get_a_card_that_works_where_they_are() {
        let mac = Mac::new();
        let at = free();
        let (state, said) = mac.a2a(&at, None);
        assert_eq!(state, "done", "{said}");
        let card = format!("http://{at}/.well-known/agent-card.json");
        let add = "ouro a2a onboard --agent ada --card-url <the other agent's card URL>";
        for word in ["on this Mac", &card, "did:key:zAda", "--public-url", add] {
            assert!(said.contains(word), "{word}: {said}");
        }
        assert!(!said.contains("can write to"), "{said}");
        let agent = std::fs::read_to_string(mac.bundle().join("agent.json")).unwrap();
        let agent: Value = serde_json::from_str(&agent).unwrap();
        assert_eq!(
            agent["senses"]["a2a"],
            json!({"enabled": true, "listen": at})
        );
        let local = format!("http://{at}");
        let job = mac.a2a_job();
        assert!(
            job.ends_with(&["--public-url".into(), local.clone()]),
            "{job:?}"
        );
        assert_eq!(*mac.restarts.borrow(), [(false, false)]);

        // Its address from outside is kept when only the port changes, and needs no restart.
        *mac.says.borrow_mut() = vec![working()];
        let _its_own = std::net::TcpListener::bind(&at).unwrap();
        let everywhere = at.replace("127.0.0.1", "0.0.0.0");
        let (state, said) = mac.a2a(&everywhere, Some("https://ada.example/x"));
        assert_eq!(state, "done", "{said}");
        assert!(
            said.contains("https://ada.example/.well-known/agent-card.json"),
            "{said}"
        );
        assert!(said.contains(add), "{said}");
        let (_, said) = mac.a2a(&free(), None);
        assert!(!said.contains("on this Mac"), "{said}");
        let job = mac.a2a_job();
        assert!(
            job.ends_with(&["--public-url".into(), "https://ada.example/x".into()]),
            "{job:?}"
        );
        assert_eq!(mac.restarts.borrow().len(), 1);
    }

    #[test]
    fn an_address_that_leads_nowhere_is_said() {
        let mut mac = Mac::new();
        mac.tunnel = false;
        let (state, said) = mac.a2a(&free(), Some("https://ada.example"));
        assert_eq!(state, "done");
        assert!(
            said.contains("did not come back from https://ada.example"),
            "{said}"
        );
    }

    #[test]
    fn with_a_relay_it_needs_no_address() {
        let mac = Mac::new();
        let own = mac.bundle().join("state/senses/a2a");
        std::fs::create_dir_all(&own).unwrap();
        let peers = r#"{"relay": "https://relay.example", "peers": []}"#;
        std::fs::write(own.join("peers.json"), peers).unwrap();
        let (state, said) = mac.a2a(&free(), None);
        assert_eq!(state, "done", "{said}");
        assert!(
            said.contains("through the relay https://relay.example"),
            "{said}"
        );
        assert!(
            said.contains(
                "ouro a2a onboard --agent ada --did <the other agent's DID> --name <name>"
            ),
            "{said}"
        );
        assert!(!mac.a2a_job().contains(&"--public-url".to_string()));
    }

    #[test]
    fn an_address_no_agent_could_use_changes_nothing() {
        let taken = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let taken = taken.local_addr().unwrap().to_string();
        let open = std::net::TcpListener::bind("0.0.0.0:0").unwrap();
        let everywhere = format!("127.0.0.1:{}", open.local_addr().unwrap().port());
        let free = free();
        for (listen, public, why) in [
            ("my-mac:80", None, "is not an IP address"),
            (free.as_str(), Some("http://ada.example"), "only write to"),
            (&free, Some("https://"), "only write to"),
            (
                &free,
                Some("http://localhost:1@ada.example"),
                "only write to",
            ),
            ("192.0.2.1:18920", None, "can't write to"),
            (
                "192.0.2.1:18920",
                Some("https://ada.example"),
                "doesn't have the address",
            ),
            (&taken, None, "can't listen on"),
            (&everywhere, None, "can't listen on"),
        ] {
            let mac = Mac::new();
            let (state, said) = mac.a2a(listen, public);
            assert_eq!(state, "failed", "{said}");
            assert!(said.contains(why), "{said}");
            mac.untouched();
        }
    }

    #[test]
    fn an_a2a_job_with_options_of_its_own_is_left_alone() {
        let mac = Mac::new();
        std::fs::write(
            mac.dir.path().join("agents/bot.ouro.v2.ada.a2a.plist"),
            json!({"Label": "bot.ouro.v2.ada.a2a", "ProgramArguments": ["/x/sense-a2a",
                "--sense-socket", mac.bundle().join("state/sense.sock"), "--identity-id", "old"]})
            .to_string(),
        )
        .unwrap();
        let (_, said) = mac.a2a(&free(), None);
        assert!(said.contains("set up by hand"), "{said}");
        mac.untouched();
    }
}
