//! Teams on the agent's copies: which copy the bot's one messaging address points at, and
//! whether that copy is lost.
//!
//! A Teams bot delivers every message to one address, so one copy at a time takes Teams. Each
//! copy set up for it looks every [`EVERY`]: it proves its own address reaches its own
//! sense-teams, reads where the bot points, asks that address, and tells the other copies what it
//! found in its note. The note carries digests and codes only: no address, no Azure name and
//! nothing a command printed.
//!
//! The holder is the copy whose address the bot points at, for the same bot. It counts as lost
//! only on proof: its address failed outright (no such name, nothing takes the connection, or
//! the tunnel in front of it says its machine is gone) [`FAILS`] looks in a row from a copy whose
//! own address works and which reads the bot and hears the others, the holder isn't heard
//! proving its own address, and no other copy reaches it. Silence, a timeout or a note is never
//! proof. Then the copy first in the copies' order ([`place_in_line`]) among those that can take
//! Teams for that bot is named, and doctor says so.
//!
//! No copy moves the bot. The interfaces that could move it document no conditional write: the
//! Bot Service API's `Bots_Update` (2022-09-15) takes no `If-Match`, and `az bot update` reads the
//! bot and then writes it whole. A move through them could undo another made in between, so
//! moving the bot stays a person's call and automatic failover waits for a conditional write.
//!
//! A machine is set up by its operator in `~/.ouro-cli/teams-endpoint/<agent>.json`, outside the
//! bundle, so sync never carries it and the agent's sandboxed tools can't write it. The file
//! names the bot (subscription, resource group, name and app id), this machine's own public
//! address and sense-teams' loopback health address. It must be a regular file owned by the
//! home folder's owner that nobody else can write.

use crate::heart::copies::{Other, place_in_line};
use crate::heart::git::run_until;
use crate::heart::launchd;
use crate::nerves::imessage_health::is_loopback_http_url;
use ouro_core::exec::Clock;
use ouro_core::telemetry::{Level, TelemetryEvent, TelemetrySink};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError, Weak};
use std::time::Duration;

/// Where a machine's operator sets it up to take Teams, under the home folder.
pub const FOLDER: &str = ".ouro-cli/teams-endpoint";
/// v1's launchd job that points the bot at its own tunnel.
pub const V1_TUNNEL: &str = "bot.ouro.teams-tunnel";
/// The header sense-teams records a probe's nonce from.
pub const PROBE_HEADER: &str = "X-Ouro-Probe";
/// How often a copy looks: the copies' own beat.
pub const EVERY: Duration = Duration::from_secs(30);
const MINUTE: u64 = 60_000;
/// How often a copy reads where the bot points while its address answers.
const READ_EVERY: u64 = 5 * MINUTE;
/// Looks in a row the bot's address must fail outright before it counts as stopped: the three
/// misses v1's tunnel controller allowed, so a blip proves nothing.
pub const FAILS: u32 = 3;
/// A copy heard from within this long counts as heard: the copies' own `SILENT`.
const QUIET: u64 = 3 * MINUTE;
/// How long `az bot show` may run.
/// 60 s: Teams endpoint worker 12-22, `az` takes seconds to start and ask; guess, not measured.
const COMMAND_LIMIT: Duration = Duration::from_secs(60);
/// How long an address may take to answer.
/// 10 s: Teams endpoint worker 12-22, a tunnel's round trip with room to spare; guess, not measured.
const ANSWER_LIMIT: Duration = Duration::from_secs(10);
/// Answers that say nothing serves the address: not found, the tunnel's origin refused, or the
/// tunnel's machine is gone (Cloudflare's 521, 523 and 530).
const GONE: [u16; 6] = [404, 410, 502, 521, 523, 530];
/// What the copies' order is worked out for.
const ORDER: &str = "teams-endpoint";

/// Why a copy can't take Teams now.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Unready {
    /// Its machine has no setup file.
    NotSetUp,
    /// Its setup file is refused: not a plain file its owner alone can write, inside the
    /// bundle, invalid, or on a system where that can't be checked yet.
    SetupRefused,
    /// launchd here runs v1's Teams tunnel job, or another one that moves the bot.
    OtherController,
    /// launchd here can't be asked whether another job moves the bot.
    ControllerUnknown,
    /// Its address doesn't reach its own sense-teams.
    AddressUnproved,
    /// Its sense-teams serves another bot.
    OtherBot,
    /// Its sense-teams isn't linked to the daemon, its sends to Teams fail, or the model provider
    /// refuses the agent's sign-in there ([`Word::model_login_rejected`]).
    SenseUnhealthy,
    /// Its sense-teams' health can't be read.
    HealthUnreadable,
}

/// Why an address failing from a copy isn't proof that its holder is lost.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "because")]
pub enum Doubt {
    /// Fewer than [`FAILS`] looks in a row.
    Few,
    /// The holder is heard proving its own address.
    HolderProves,
    /// Another copy reaches it.
    Reached { by: String },
    /// This copy hasn't read the others' notes lately, or can't take Teams to judge from.
    Unsure,
}

/// What a copy makes of where the bot points.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "kind")]
pub enum Verdict {
    /// It isn't set up to look.
    #[default]
    Off,
    /// Where the bot points can't be read.
    Unreadable,
    /// The bot points at something that isn't a Teams address: https, a host name, no
    /// credentials, query or fragment, and the path `/api/messages`.
    Invalid,
    /// At this copy.
    Here,
    /// At an address no copy of this bot offers.
    Unclaimed,
    /// At an address more than one copy of this bot offers.
    Ambiguous,
    /// At the copy named `holder`, on the machine `holder_machine`; `answers` is what its
    /// address did when this copy asked (`None`: unclear), and `proves` whether it is heard
    /// proving its own address.
    Held {
        holder: String,
        holder_machine: String,
        answers: Option<bool>,
        proves: bool,
    },
    /// At the copy `holder`, whose address fails from here, which isn't proof yet.
    Doubted {
        holder: String,
        holder_machine: String,
        looks: u32,
        #[serde(flatten)]
        doubt: Doubt,
    },
    /// At the copy `holder`, proven lost. `first` is the copy first in line for a handoff of
    /// Teams for this bot, when one is ready.
    Lost {
        holder: String,
        holder_machine: String,
        looks: u32,
        first: Option<String>,
        first_machine: Option<String>,
    },
}

/// What a copy says about Teams in its note to the others, and doctor reads.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Word {
    /// Which bot it is set up for: a digest of the app id.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bot: Option<String>,
    /// A digest of the address it takes Teams at.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub offers: Option<String>,
    /// Why it can't take Teams now, when it can't.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub why: Option<Unready>,
    /// Whether its own address reached its own sense-teams at its last look. Checked even while
    /// another job stands in the way, so an operator moving off it can see the address works
    /// first; `None` when it isn't set up.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proved: Option<bool>,
    /// Why that check failed, when it did.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unproved: Option<Unready>,
    /// The model provider refuses the agent's sign-in there, so Teams messages that reach it
    /// go unanswered. Its address may work all the same.
    // Beside `why` rather than a code of its own there, which a copy too old to know it could not
    // read, and with it the whole note.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub model_login_rejected: bool,
    /// A digest of where it read the bot pointing, when its last read worked.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub points_at: Option<String>,
    /// Its last read of where the bot points failed.
    #[serde(default)]
    pub unread: bool,
    /// Whether that address answered its last look; `None` when it points here or the look was
    /// unclear.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub answers: Option<bool>,
    /// What else on its machine may move the bot, also when it isn't set up for Teams; `None`
    /// from a copy too old to say.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub controller: Option<Controller>,
    #[serde(default)]
    pub verdict: Verdict,
}

impl Word {
    /// Whether it proved its own address and nothing here stands in the way.
    pub fn ready(&self) -> bool {
        self.offers.is_some() && self.why.is_none()
    }

    /// Whether it proved its own address at its last look, whatever else keeps it from ready: a
    /// tunnel job still loaded there says nothing against the address. A copy too old to say it
    /// proved it is taken at its `ready`.
    pub fn proves_address(&self) -> bool {
        self.offers.is_some() && self.proved.unwrap_or_else(|| self.ready())
    }

    /// Whether it says the same as `other`, but for how many looks an address has failed for: that
    /// goes up with every look.
    pub fn says_the_same(&self, other: &Self) -> bool {
        let uncounted = |word: &Self| {
            let mut word = word.clone();
            if let Verdict::Doubted { looks, .. } | Verdict::Lost { looks, .. } = &mut word.verdict
            {
                *looks = 0;
            }
            word
        };
        uncounted(self) == uncounted(other)
    }

    /// Whether it can tell that another copy's address stopped: it proved its own and nothing here
    /// moves the bot. What its model does makes no difference to that, only to [`Self::ready`].
    fn may_judge(&self) -> bool {
        let only_the_model = self.model_login_rejected
            && self.why == Some(Unready::SenseUnhealthy)
            && self.proves_address();
        self.ready() || only_the_model
    }

    /// Whether it can take Teams for `bot`: ready, and it reads that bot.
    pub fn can_take(&self, bot: Option<&str>) -> bool {
        self.ready() && !self.unread && self.points_at.is_some() && self.bot.as_deref() == bot
    }
}

/// The Azure Bot a machine reads, from its setup file.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Bot {
    pub subscription: String,
    pub resource_group: String,
    pub name: String,
    /// The bot's Microsoft app id: the bot read must have it, and so must the sense here.
    pub app_id: String,
    /// The folder of the Azure sign-in that reads the bot (`AZURE_CONFIG_DIR`), for a machine
    /// whose own Azure CLI is signed in to another account; the CLI's own when it isn't given.
    #[serde(default)]
    pub azure_config_dir: Option<PathBuf>,
}

/// A machine's setup for taking Teams.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Setup {
    /// This machine's own public address for sense-teams' webhook, as [`address`] writes it.
    pub url: String,
    /// sense-teams' loopback health address on this machine.
    pub health: String,
    pub bot: Bot,
}

#[derive(Deserialize)]
struct SetupFile {
    url: String,
    health: String,
    bot: Bot,
}

impl Setup {
    /// A setup from the file's text, checked.
    pub fn parse(text: &str) -> Result<Self, String> {
        let file: SetupFile = serde_json::from_str(text).map_err(|e| format!("not valid: {e}"))?;
        let url = address(&file.url).ok_or(
            "`url` must be an https:// address on a host name, with no credentials, query or \
             fragment, ending in /api/messages",
        )?;
        if !is_loopback_http_url(&file.health) || !file.health.ends_with("/health") {
            return Err("`health` must be sense-teams' http://127.0.0.1:<port>/health".into());
        }
        let bot = &file.bot;
        let named = [
            ("subscription", &bot.subscription),
            ("resource_group", &bot.resource_group),
            ("name", &bot.name),
            ("app_id", &bot.app_id),
        ];
        for (key, value) in named {
            let plain = |c: char| c.is_ascii_alphanumeric() || "._-()".contains(c);
            if value.is_empty() || value.starts_with('-') || !value.chars().all(plain) {
                return Err(format!("`bot.{key}` isn't a plain Azure name"));
            }
        }
        if bot
            .azure_config_dir
            .as_ref()
            .is_some_and(|d| !d.is_absolute())
        {
            return Err("`bot.azure_config_dir` must be a whole path".into());
        }
        Ok(Self {
            url,
            health: file.health,
            bot: file.bot,
        })
    }

    /// The setup at `path`, when its operator alone can write it and it lies outside `bundle`.
    pub fn load(path: &Path, home: &Path, bundle: &Path) -> Result<Self, Unready> {
        if std::fs::symlink_metadata(path).is_err() {
            return Err(Unready::NotSetUp);
        }
        let inside = |p: &Path| {
            let (p, bundle) = (p.canonicalize(), bundle.canonicalize());
            p.is_err() || bundle.is_ok_and(|b| p.is_ok_and(|p| p.starts_with(b)))
        };
        if inside(path) || !operator_owned(path, home) {
            return Err(Unready::SetupRefused);
        }
        let text = std::fs::read_to_string(path).map_err(|_| Unready::SetupRefused)?;
        let setup = Self::parse(&text).map_err(|_| Unready::SetupRefused)?;
        // `az` runs extensions it finds in its folder, outside the agent's sandbox.
        let sign_in = setup.bot.azure_config_dir.as_deref();
        if sign_in.is_some_and(|dir| inside(dir) || !operator_folder(dir, home)) {
            return Err(Unready::SetupRefused);
        }
        Ok(setup)
    }
}

/// The setup file for `agent` under `home`.
pub fn setup_path(home: &Path, agent: &str) -> PathBuf {
    home.join(FOLDER).join(format!("{agent}.json"))
}

/// Whether `path` is a plain file, in a plain folder, both owned by `home`'s owner and writable
/// by nobody else.
#[cfg(unix)]
pub fn operator_owned(path: &Path, home: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    let meta = |p: &Path| std::fs::symlink_metadata(p).ok();
    let (Some(file), Some(folder), Some(home)) =
        (meta(path), path.parent().and_then(meta), meta(home))
    else {
        return false;
    };
    let own = |m: &std::fs::Metadata| m.uid() == home.uid() && m.mode() & 0o022 == 0;
    file.file_type().is_file() && folder.file_type().is_dir() && own(&file) && own(&folder)
}

/// Whether `path` is a plain folder owned by `home`'s owner and writable by nobody else.
#[cfg(unix)]
fn operator_folder(path: &Path, home: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    let meta = |p: &Path| std::fs::symlink_metadata(p).ok();
    meta(path).zip(meta(home)).is_some_and(|(folder, home)| {
        folder.is_dir() && folder.uid() == home.uid() && folder.mode() & 0o022 == 0
    })
}

#[cfg(not(unix))]
fn operator_folder(_path: &Path, _home: &Path) -> bool {
    false
}

/// Who may write a file can't be checked this simply here yet, so no setup is trusted.
#[cfg(not(unix))]
pub fn operator_owned(_path: &Path, _home: &Path) -> bool {
    false
}

/// `raw` as a Teams messaging address: https, a host name (no IP address or `localhost`), no
/// credentials, query or fragment, and the path `/api/messages`; `None` when it isn't one.
pub fn address(raw: &str) -> Option<String> {
    let url = url::Url::parse(raw.trim()).ok()?;
    let named = match url.host() {
        Some(url::Host::Domain(name)) => !name.eq_ignore_ascii_case("localhost"),
        _ => false,
    };
    let plain = url.scheme() == "https"
        && named
        && url.username().is_empty()
        && url.password().is_none()
        && url.query().is_none()
        && url.fragment().is_none()
        && url.path() == "/api/messages";
    plain.then(|| url.to_string())
}

/// What a note says in place of `text`: a digest the copies can compare and nobody can read.
fn digest(kind: &str, text: &str) -> String {
    let sum = Sha256::digest(format!("ouro teams {kind}\n{text}"));
    sum.iter().take(12).map(|b| format!("{b:02x}")).collect()
}

fn bot_digest(bot: &Bot) -> String {
    digest("bot", &bot.app_id.to_ascii_lowercase())
}

/// Everything in a setup that what was read depends on.
fn setup_id(setup: &Setup) -> String {
    let bot = &setup.bot;
    let sign_in = bot.azure_config_dir.as_deref().map(Path::to_string_lossy);
    let all = [
        bot.subscription.as_str(),
        bot.resource_group.as_str(),
        bot.name.as_str(),
        &bot.app_id.to_ascii_lowercase(),
        setup.url.as_str(),
        setup.health.as_str(),
        sign_in.as_deref().unwrap_or_default(),
    ];
    digest("setup", &all.join("\n"))
}

/// What an address does when asked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Probe {
    /// It answered, whatever it said.
    Answers,
    /// Nothing serves it.
    Fails,
    /// No answer that says either: a timeout, a TLS failure.
    Unclear,
}

/// Whether another job may move the bot. That a job is loaded says nothing of whether Teams
/// reaches the agent through it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Controller {
    None,
    /// v1's tunnel job, [`V1_TUNNEL`], which points the bot at a quick tunnel of its own.
    V1,
    /// Another job with `teams-tunnel` in its label.
    Other,
    /// launchd can't be asked.
    Unknown,
}

/// Why where the bot points wasn't read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unread {
    /// The read failed.
    Failed,
    /// The bot read isn't the one with the setup's app id.
    OtherBot,
}

/// What a copy looks at besides the notes: this machine, or a made-up one in tests.
pub trait Look: Send + Sync {
    /// Proves this machine's public `url` reaches its own sense-teams, which serves `app_id`, is
    /// linked to the daemon and can send: a fresh nonce sent through `url` shows up in the
    /// sense's loopback `health` report.
    fn prove(&self, url: &str, health: &str, app_id: &str) -> Result<(), Unready>;
    /// What `url` does when asked.
    fn probe(&self, url: &str) -> Probe;
    /// Whether launchd here runs another job that moves the bot.
    fn controller(&self) -> Controller;
    /// Whether the model provider refuses the agent's sign-in here.
    fn model_refused(&self) -> bool;
    /// Where `bot` points now, as its registration says.
    fn read(&self, bot: &Bot) -> Result<String, Unread>;
}

/// This machine.
struct Machine {
    stop: Arc<AtomicBool>,
    model_refused: Box<dyn Fn() -> bool + Send + Sync>,
}

fn agent() -> ureq::Agent {
    ureq::AgentBuilder::new()
        .timeout_connect(ANSWER_LIMIT)
        .timeout(ANSWER_LIMIT)
        .redirects(0)
        .build()
}

/// Whether `url` leads to the sense-teams whose loopback health is at `health`: a fresh nonce sent
/// through the one shows up in the other, from a sense that serves `app_id` and works.
pub fn prove(url: &str, health: &str, app_id: &str) -> Result<(), Unready> {
    let nonce = ouro_core::random_hex(&ouro_core::OsRng, 16);
    let sent = agent().get(url).set(PROBE_HEADER, &nonce).call();
    if let Err(ureq::Error::Transport(_)) = sent {
        return Err(Unready::AddressUnproved);
    }
    let report = match agent().get(health).call() {
        Ok(answer) | Err(ureq::Error::Status(_, answer)) => answer.into_string().ok(),
        Err(ureq::Error::Transport(_)) => None,
    };
    let report = report.and_then(|text| serde_json::from_str::<Value>(&text).ok());
    proof_in(&report.ok_or(Unready::HealthUnreadable)?, &nonce, app_id)
}

impl Look for Machine {
    fn prove(&self, url: &str, health: &str, app_id: &str) -> Result<(), Unready> {
        prove(url, health, app_id)
    }

    fn probe(&self, url: &str) -> Probe {
        classify(agent().get(url).call())
    }

    fn controller(&self) -> Controller {
        if !cfg!(target_os = "macos") {
            return Controller::None;
        }
        controller_in(launchd::system("launchctl", &["list"]).ok().as_deref())
    }

    fn model_refused(&self) -> bool {
        (self.model_refused)()
    }

    fn read(&self, bot: &Bot) -> Result<String, Unread> {
        let said = run_until(show(bot), None, COMMAND_LIMIT, &self.stop);
        endpoint_in(&said.map_err(|_| Unread::Failed)?, &bot.app_id)
    }
}

/// The Azure CLI: where its installers put it, else whatever the search path finds.
fn az() -> PathBuf {
    if cfg!(windows) {
        return "az.cmd".into();
    }
    let installed = ["/opt/homebrew/bin/az", "/usr/local/bin/az", "/usr/bin/az"];
    let found = installed
        .into_iter()
        .map(PathBuf::from)
        .find(|p| p.exists());
    found.unwrap_or_else(|| "az".into())
}

/// The command that reads `bot`, with the sign-in its setup names.
fn show(bot: &Bot) -> std::process::Command {
    let mut command = std::process::Command::new(az());
    command.args(show_args(bot));
    if let Some(dir) = &bot.azure_config_dir {
        command.env("AZURE_CONFIG_DIR", dir);
    }
    command
}

fn show_args(bot: &Bot) -> Vec<String> {
    let args = [
        "bot",
        "show",
        "--subscription",
        bot.subscription.as_str(),
        "--resource-group",
        bot.resource_group.as_str(),
        "--name",
        bot.name.as_str(),
        "--query",
        "{endpoint: properties.endpoint, appId: properties.msaAppId}",
        "--output",
        "json",
    ];
    args.map(String::from).to_vec()
}

/// The endpoint `az bot show` printed, when the bot it read has `app_id`.
fn endpoint_in(said: &str, app_id: &str) -> Result<String, Unread> {
    let read: Value = serde_json::from_str(said).map_err(|_| Unread::Failed)?;
    let theirs = read["appId"].as_str().unwrap_or_default();
    if !theirs.eq_ignore_ascii_case(app_id) {
        return Err(Unread::OtherBot);
    }
    let at = read["endpoint"].as_str().map(str::trim).unwrap_or_default();
    if at.is_empty() {
        return Err(Unread::Failed);
    }
    Ok(at.to_string())
}

/// Whether sense-teams' health `report` proves the probe `nonce` came through to it, and that it
/// serves `app_id` and works. What the model does is no part of that: `teams_ok` leaves it out,
/// and a sense too old to have it leaves it out of `ok`.
fn proof_in(report: &Value, nonce: &str, app_id: &str) -> Result<(), Unready> {
    let probes = report["probes"].as_array();
    if !probes.is_some_and(|p| p.iter().any(|n| n == nonce)) {
        return Err(Unready::AddressUnproved);
    }
    let serves = report["app_id"].as_str().unwrap_or_default();
    if !serves.eq_ignore_ascii_case(app_id) {
        return Err(Unready::OtherBot);
    }
    if *report.get("teams_ok").unwrap_or(&report["ok"]) != true {
        return Err(Unready::SenseUnhealthy);
    }
    Ok(())
}

/// What an answer to a `GET` of the bot's address says.
fn classify(answer: Result<ureq::Response, ureq::Error>) -> Probe {
    match answer {
        Err(ureq::Error::Status(status, _)) if GONE.contains(&status) => Probe::Fails,
        Ok(_) | Err(ureq::Error::Status(..)) => Probe::Answers,
        Err(ureq::Error::Transport(t)) => {
            let io = std::error::Error::source(&t).and_then(|e| e.downcast_ref::<std::io::Error>());
            let refused = io.is_some_and(|e| e.kind() == std::io::ErrorKind::ConnectionRefused);
            match t.kind() {
                ureq::ErrorKind::Dns => Probe::Fails,
                ureq::ErrorKind::ConnectionFailed if refused => Probe::Fails,
                _ => Probe::Unclear,
            }
        }
    }
}

/// Whether `launchctl list` printed a job that moves the bot: v1's tunnel job, or any other with
/// `teams-tunnel` in its label. `None` (it couldn't be asked) is unknown.
pub fn controller_in(listed: Option<&str>) -> Controller {
    let Some(listed) = listed else {
        return Controller::Unknown;
    };
    let labels = listed.lines().filter_map(|l| l.split_whitespace().nth(2));
    let labels: Vec<String> = labels.map(str::to_ascii_lowercase).collect();
    if labels.iter().any(|l| l == V1_TUNNEL) {
        Controller::V1
    } else if labels.iter().any(|l| l.contains("teams-tunnel")) {
        Controller::Other
    } else {
        Controller::None
    }
}

/// Why a copy can't take Teams now, if it can't: another job that may move the bot comes first,
/// however well its own address works. A copy whose model refuses it would answer nobody.
fn unready(controller: Controller, proof: Result<(), Unready>, refused: bool) -> Option<Unready> {
    match controller {
        Controller::V1 | Controller::Other => Some(Unready::OtherController),
        Controller::Unknown => Some(Unready::ControllerUnknown),
        Controller::None => (proof.err()).or(refused.then_some(Unready::SenseUnhealthy)),
    }
}

/// Whether `other` is heard: its note moved lately, and it didn't stop.
fn heard(other: &Other) -> bool {
    !other.stopped && other.quiet_ms < QUIET
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

#[derive(Default, Clone)]
struct State {
    word: Option<Word>,
    /// Which setup the rest is about: what was read for one bot or address says nothing of
    /// another.
    setup: Option<String>,
    /// Where the bot pointed at the last read that worked, checked, and when; cleared when a
    /// read fails.
    registered: Option<(String, u64)>,
    /// The address the bot points at while it fails from here, and how many looks in a row.
    failing: Option<(String, u32)>,
    /// The holder last found lost, so the news is logged once.
    lost: Option<String>,
}

/// One copy's part in knowing who takes Teams.
pub struct Endpoint {
    machine: String,
    name: String,
    setup: Box<dyn Fn() -> Result<Setup, Unready> + Send + Sync>,
    clock: Arc<dyn Clock>,
    look: Box<dyn Look>,
    log: Arc<dyn TelemetrySink>,
    state: Mutex<State>,
    stop: Arc<AtomicBool>,
    woken: (Mutex<()>, Condvar),
}

impl Endpoint {
    pub fn new(
        machine: &str,
        name: &str,
        setup: Box<dyn Fn() -> Result<Setup, Unready> + Send + Sync>,
        clock: Arc<dyn Clock>,
        look: Box<dyn Look>,
        log: Arc<dyn TelemetrySink>,
    ) -> Self {
        Self {
            machine: machine.into(),
            name: name.into(),
            setup,
            clock,
            look,
            log,
            state: Mutex::default(),
            stop: Arc::default(),
            woken: (Mutex::new(()), Condvar::new()),
        }
    }

    /// This machine's part for the agent in `bundle`, set up by [`setup_path`].
    pub fn on_machine(
        bundle: &Path,
        machine: &str,
        name: &str,
        clock: Arc<dyn Clock>,
        log: Arc<dyn TelemetrySink>,
        model_refused: Box<dyn Fn() -> bool + Send + Sync>,
    ) -> Arc<Self> {
        let stop = Arc::new(AtomicBool::new(false));
        let look = Machine {
            stop: Arc::clone(&stop),
            model_refused,
        };
        let bundle = bundle.to_path_buf();
        let agent = bundle.file_stem().map(|s| s.to_string_lossy().into_owned());
        let setup = move || {
            let home = ouro_mind::user_home_dir().ok_or(Unready::SetupRefused)?;
            let agent = agent.as_deref().ok_or(Unready::SetupRefused)?;
            Setup::load(&setup_path(&home, agent), &home, &bundle)
        };
        let mut endpoint = Self::new(machine, name, Box::new(setup), clock, Box::new(look), log);
        endpoint.stop = stop;
        Arc::new(endpoint)
    }

    /// What this copy last said about Teams; `None` before its first look.
    pub fn word(&self) -> Option<Word> {
        lock(&self.state).word.clone()
    }

    /// One look with what this copy knows of the `others`. `observing` is whether it has read
    /// their notes lately and knows what they are doing; without that it proves nothing lost.
    pub fn tick(&self, others: &[Other], observing: bool) {
        let now = self.clock.now_ms();
        let mut state = lock(&self.state).clone();
        let controller = self.look.controller();
        let mut word = match (self.setup)() {
            Err(why) => {
                state = State::default();
                Word {
                    why: Some(why),
                    ..Word::default()
                }
            }
            Ok(setup) => self.look_as(&setup, controller, &mut state, others, observing, now),
        };
        word.controller = Some(controller);
        match &word.verdict {
            Verdict::Lost {
                holder,
                holder_machine,
                looks,
                first,
                ..
            } => {
                if state.lost.as_ref() != Some(holder_machine) {
                    let mut event = TelemetryEvent::new("teams", "holder_lost", Level::Warn, now)
                        .attr("holder", holder.as_str())
                        .attr("looks", *looks);
                    if let Some(first) = first {
                        event = event.attr("first", first.as_str());
                    }
                    self.log.emit(event);
                }
                state.lost = Some(holder_machine.clone());
            }
            _ => state.lost = None,
        }
        state.word = Some(word);
        *lock(&self.state) = state;
    }

    fn look_as(
        &self,
        setup: &Setup,
        controller: Controller,
        state: &mut State,
        others: &[Other],
        observing: bool,
        now: u64,
    ) -> Word {
        let id = setup_id(setup);
        if state.setup.as_ref() != Some(&id) {
            *state = State {
                setup: Some(id),
                ..State::default()
            };
        }
        let proof = self
            .look
            .prove(&setup.url, &setup.health, &setup.bot.app_id);
        let refused = self.look.model_refused();
        let mut word = Word {
            bot: Some(bot_digest(&setup.bot)),
            offers: Some(digest("address", &setup.url)),
            why: unready(controller, proof, refused),
            model_login_rejected: refused,
            proved: Some(proof.is_ok()),
            unproved: proof.err(),
            ..Word::default()
        };
        let stale = state
            .registered
            .as_ref()
            .is_none_or(|(_, at)| now.saturating_sub(*at) >= READ_EVERY);
        if stale || state.failing.is_some() {
            // A read that fails leaves nothing to go on: an old answer is no answer.
            state.registered = self.look.read(&setup.bot).ok().map(|at| (at, now));
        }
        let Some((raw, _)) = state.registered.clone() else {
            word.unread = true;
            state.failing = None;
            word.verdict = Verdict::Unreadable;
            return word;
        };
        let Some(at) = address(&raw) else {
            state.failing = None;
            word.verdict = Verdict::Invalid;
            return word;
        };
        word.points_at = Some(digest("address", &at));
        word.verdict = self.judge(&mut word, &at, state, others, observing);
        word
    }

    fn judge(
        &self,
        word: &mut Word,
        at: &str,
        state: &mut State,
        others: &[Other],
        observing: bool,
    ) -> Verdict {
        let (bot, points_at) = (word.bot.clone(), word.points_at.clone());
        let offers = |w: &Word| w.bot == bot && w.offers == points_at;
        let holders: Vec<&Other> = others
            .iter()
            .filter(|o| o.teams.as_ref().is_some_and(offers))
            .collect();
        let here = offers(&*word);
        if holders.len() + usize::from(here) > 1 {
            state.failing = None;
            return Verdict::Ambiguous;
        }
        if here {
            state.failing = None;
            return Verdict::Here;
        }
        let Some(holder) = holders.first() else {
            state.failing = None;
            return Verdict::Unclaimed;
        };
        let (name, machine) = (holder.name.clone(), holder.machine.clone());
        let proves = heard(holder) && holder.teams.as_ref().is_some_and(Word::proves_address);
        match self.look.probe(at) {
            Probe::Answers => {
                word.answers = Some(true);
                state.failing = None;
                return Verdict::Held {
                    holder: name,
                    holder_machine: machine,
                    answers: Some(true),
                    proves,
                };
            }
            Probe::Unclear => {
                state.failing = None;
                return Verdict::Held {
                    holder: name,
                    holder_machine: machine,
                    answers: None,
                    proves,
                };
            }
            Probe::Fails => word.answers = Some(false),
        }
        let looks = match &state.failing {
            Some((url, n)) if url == at => n + 1,
            _ => 1,
        };
        state.failing = Some((at.to_string(), looks));
        let doubted = |doubt| Verdict::Doubted {
            holder: name.clone(),
            holder_machine: machine.clone(),
            looks,
            doubt,
        };
        if proves {
            return doubted(Doubt::HolderProves);
        }
        let reaches = others.iter().find(|o| {
            let saw = |w: &Word| w.points_at == points_at && w.answers == Some(true);
            heard(o) && o.teams.as_ref().is_some_and(saw)
        });
        if let Some(other) = reaches {
            return doubted(Doubt::Reached {
                by: other.name.clone(),
            });
        }
        if looks < FAILS {
            return doubted(Doubt::Few);
        }
        if !observing || !word.may_judge() {
            return doubted(Doubt::Unsure);
        }
        let bot = bot.as_deref();
        let mut able: Vec<(&str, &str)> = others
            .iter()
            .filter(|o| heard(o) && o.teams.as_ref().is_some_and(|w| w.can_take(bot)))
            .map(|o| (o.machine.as_str(), o.name.as_str()))
            .collect();
        if word.can_take(bot) {
            able.push((self.machine.as_str(), self.name.as_str()));
        }
        let first = able
            .into_iter()
            .min_by_key(|(machine, _)| place_in_line(machine, ORDER));
        Verdict::Lost {
            holder: name,
            holder_machine: machine,
            looks,
            first: first.map(|(_, name)| name.to_string()),
            first_machine: first.map(|(machine, _)| machine.to_string()),
        }
    }

    /// Looks every [`EVERY`] on a thread of its own, with what `copies` knows of the others,
    /// until the handle is dropped.
    pub fn watch(self: &Arc<Self>, copies: Weak<crate::heart::copies::Copies>) -> Watching {
        let endpoint = Arc::clone(self);
        let thread = std::thread::Builder::new()
            .name("ouro-teams-endpoint".into())
            .spawn(move || {
                while !endpoint.stop.load(Ordering::SeqCst) {
                    if let Some(copies) = copies.upgrade() {
                        endpoint.tick(&copies.others(), copies.observing());
                    }
                    let guard = lock(&endpoint.woken.0);
                    let (_woken, _) = endpoint
                        .woken
                        .1
                        .wait_timeout_while(guard, EVERY, |_| !endpoint.stop.load(Ordering::SeqCst))
                        .unwrap_or_else(PoisonError::into_inner);
                }
            })
            .ok();
        Watching {
            endpoint: Arc::clone(self),
            thread,
        }
    }
}

/// The running looks; dropping it stops them, cutting short a read under way.
pub struct Watching {
    endpoint: Arc<Endpoint>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Drop for Watching {
    fn drop(&mut self) {
        self.endpoint.stop.store(true, Ordering::SeqCst);
        {
            let _woken = lock(&self.endpoint.woken.0);
            self.endpoint.woken.1.notify_all();
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use serde_json::json;

    const GOOD: &str = r#"{"url": "https://Mini.Example.test/api/messages",
        "health": "http://127.0.0.1:3978/health",
        "bot": {"subscription": "sub-1", "resource_group": "rg", "name": "ouro-bot",
                "app_id": "00000000-0000-0000-0000-000000000001"}}"#;

    #[test]
    fn a_word_says_the_same_however_often_an_address_has_failed() {
        let lost = |looks: u32, first: Option<&str>| Word {
            verdict: Verdict::Lost {
                holder: "studio".into(),
                holder_machine: "m-studio".into(),
                looks,
                first: first.map(Into::into),
                first_machine: None,
            },
            ..Word::default()
        };
        let few = |looks: u32| Word {
            verdict: Verdict::Doubted {
                holder: "studio".into(),
                holder_machine: "m-studio".into(),
                looks,
                doubt: Doubt::Few,
            },
            ..Word::default()
        };
        assert!(lost(3, None).says_the_same(&lost(90, None)));
        assert!(few(1).says_the_same(&few(2)));
        assert!(!few(2).says_the_same(&lost(3, None)));
        assert!(!lost(3, None).says_the_same(&lost(3, Some("mini"))));
        assert!(!Word::default().says_the_same(&few(1)));
    }

    #[test]
    fn a_setup_that_could_reach_beyond_its_own_bot_and_address_is_refused() {
        let good = Setup::parse(GOOD).unwrap();
        assert_eq!(good.url, "https://mini.example.test/api/messages");
        for (bad, says) in [
            (GOOD.replace("https://Mini", "http://Mini"), "`url`"),
            (GOOD.replace("test/api/messages", "test/x"), "`url`"),
            (GOOD.replace("/api/messages", "/api/messages?x=1"), "`url`"),
            (GOOD.replace("/api/messages", "/api/messages#x"), "`url`"),
            (GOOD.replace("https://Mini", "https://me:pw@Mini"), "`url`"),
            (GOOD.replace("Mini.Example.test", "127.0.0.1"), "`url`"),
            (GOOD.replace("Mini.Example.test", "localhost"), "`url`"),
            (GOOD.replace("127.0.0.1", "10.0.0.5"), "`health`"),
            (GOOD.replace("3978/health", "3978/x"), "`health`"),
            (GOOD.replace("\"rg\"", "\"--rg\""), "`bot.resource_group`"),
            (GOOD.replace("ouro-bot", "a bot"), "`bot.name`"),
            (GOOD.replace("sub-1", "sub;1"), "`bot.subscription`"),
            ("{".into(), "not valid"),
        ] {
            let why = Setup::parse(&bad).unwrap_err();
            assert!(why.contains(says), "{bad}: {why}");
        }
        assert_eq!(
            address(" https://a.example.test:8443/api/messages "),
            Some("https://a.example.test:8443/api/messages".into())
        );
    }

    #[cfg(unix)]
    #[test]
    fn only_a_setup_its_operator_alone_can_write_outside_the_bundle_is_trusted() {
        use std::os::unix::fs::PermissionsExt;
        let home = tempfile::tempdir().unwrap();
        let bundle = home.path().join("AgentBundles/twin.ouro");
        std::fs::create_dir_all(&bundle).unwrap();
        let path = setup_path(home.path(), "twin");
        let folder = path.parent().unwrap();
        std::fs::create_dir_all(folder).unwrap();
        let mode = |p: &Path, m: u32| {
            std::fs::set_permissions(p, std::fs::Permissions::from_mode(m)).unwrap();
        };
        mode(folder, 0o700);
        let load = |p: &Path| Setup::load(p, home.path(), &bundle);
        assert_eq!(load(path.as_path()), Err(Unready::NotSetUp));
        std::fs::write(&path, GOOD).unwrap();
        mode(path.as_path(), 0o600);
        assert!(load(path.as_path()).is_ok());
        mode(path.as_path(), 0o620);
        assert_eq!(load(path.as_path()), Err(Unready::SetupRefused));
        mode(path.as_path(), 0o600);
        mode(folder, 0o777);
        assert_eq!(load(path.as_path()), Err(Unready::SetupRefused));
        mode(folder, 0o700);
        // A link to a file the agent can write, and a file inside the bundle.
        let inside = bundle.join("teams.json");
        std::fs::write(&inside, GOOD).unwrap();
        mode(inside.as_path(), 0o600);
        let link = folder.join("link.json");
        std::os::unix::fs::symlink(&inside, &link).unwrap();
        assert_eq!(load(link.as_path()), Err(Unready::SetupRefused));
        assert_eq!(
            Setup::load(&inside, home.path(), &bundle),
            Err(Unready::SetupRefused)
        );
        // The Azure sign-in's folder is held to the same.
        let named = |dir: &Path| {
            let given = format!("\"azure_config_dir\": {}, \"app_id\"", json!(dir));
            std::fs::write(&path, GOOD.replacen("\"app_id\"", &given, 1)).unwrap();
            load(path.as_path())
        };
        let (own, ours) = (home.path().join("azure"), bundle.join("azure"));
        assert_eq!(named(&own), Err(Unready::SetupRefused), "missing");
        for dir in [&own, &ours] {
            std::fs::create_dir(dir).unwrap();
            mode(dir, 0o700);
        }
        assert_eq!(named(&own).unwrap().bot.azure_config_dir, Some(own.clone()));
        assert_eq!(named(&ours), Err(Unready::SetupRefused), "in the bundle");
        mode(&own, 0o770);
        assert_eq!(
            named(&own),
            Err(Unready::SetupRefused),
            "others can write it"
        );
        std::fs::write(&path, "{").unwrap();
        assert_eq!(load(path.as_path()), Err(Unready::SetupRefused));
    }

    #[cfg(not(unix))]
    #[test]
    fn no_setup_is_trusted_where_its_writers_cant_be_checked() {
        let home = tempfile::tempdir().unwrap();
        let path = home.path().join("setup.json");
        std::fs::write(&path, GOOD).unwrap();
        assert!(!operator_owned(&path, home.path()));
    }

    #[test]
    fn the_bot_is_read_by_name_and_only_with_its_app_id() {
        let bot = Setup::parse(GOOD).unwrap().bot;
        assert_eq!(
            show_args(&bot).join(" "),
            "bot show --subscription sub-1 --resource-group rg --name ouro-bot --query {endpoint: properties.endpoint, appId: properties.msaAppId} --output json"
        );
        let app = bot.app_id.as_str();
        let at = "https://studio.example.test/api/messages";
        let said = |app: &str, at: &str| json!({"appId": app, "endpoint": at}).to_string();
        assert_eq!(endpoint_in(&said(app, at), app), Ok(at.to_string()));
        let upper = app.to_uppercase();
        assert_eq!(endpoint_in(&said(upper.as_str(), at), app), Ok(at.into()));
        assert_eq!(endpoint_in(&said("other", at), app), Err(Unread::OtherBot));
        assert_eq!(endpoint_in(&said(app, " "), app), Err(Unread::Failed));
        assert_eq!(
            endpoint_in("ERROR: not logged in", app),
            Err(Unread::Failed)
        );
    }

    #[test]
    fn the_bot_is_read_with_the_sign_in_its_setup_names() {
        let given = |dir: &str| {
            GOOD.replacen(
                "\"app_id\"",
                &format!("\"azure_config_dir\": {}, \"app_id\"", json!(dir)),
                1,
            )
        };
        let reads_with = |bot: &Bot| {
            let command = show(bot);
            let args: Vec<_> = command
                .get_args()
                .map(|a| a.to_string_lossy().into_owned())
                .collect();
            assert_eq!(args, show_args(bot));
            command
                .get_envs()
                .find(|(key, _)| *key == "AZURE_CONFIG_DIR")
                .and_then(|(_, dir)| dir.map(PathBuf::from))
        };
        let plain = Setup::parse(GOOD).unwrap();
        assert_eq!(reads_with(&plain.bot), None);
        let folder = std::env::temp_dir().join("azure-of-the-bot");
        let named = Setup::parse(&given(&folder.to_string_lossy())).unwrap();
        assert_eq!(reads_with(&named.bot), Some(folder));
        // What one sign-in read says nothing of another's.
        assert_ne!(setup_id(&plain), setup_id(&named));
        assert!(
            Setup::parse(&given("~/.azure-of-the-bot"))
                .unwrap_err()
                .contains("azure_config_dir")
        );
        assert!(Setup::parse(&given("")).is_err());
    }

    #[test]
    fn only_the_nonce_sent_through_the_address_proves_it_reaches_this_sense() {
        let app = "app-1";
        let report = |probes: Value, app_id: &str, ok: bool| json!({"ok": ok, "app_id": app_id, "probes": probes});
        assert_eq!(
            proof_in(&report(json!(["n1", "n2"]), app, true), "n2", app),
            Ok(())
        );
        let not_through = proof_in(&report(json!(["n1"]), app, true), "n2", app);
        assert_eq!(not_through, Err(Unready::AddressUnproved));
        let other_bot = proof_in(&report(json!(["n2"]), "app-2", true), "n2", app);
        assert_eq!(other_bot, Err(Unready::OtherBot));
        let unlinked = proof_in(&report(json!(["n2"]), app, false), "n2", app);
        assert_eq!(unlinked, Err(Unready::SenseUnhealthy));
        // What the model does is no part of the address's proof.
        let mut refused = report(json!(["n2"]), app, false);
        refused["teams_ok"] = json!(true);
        assert_eq!(proof_in(&refused, "n2", app), Ok(()));
        refused["teams_ok"] = json!(false);
        assert_eq!(proof_in(&refused, "n2", app), Err(Unready::SenseUnhealthy));
        let none = proof_in(&json!({"ok": true}), "n2", app);
        assert_eq!(none, Err(Unready::AddressUnproved));
    }

    #[test]
    fn only_an_answer_that_nothing_serves_the_address_counts_as_failing() {
        use std::io::{Read, Write};
        let answering = |status: &'static str| {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let url = format!("http://{}/api/messages", listener.local_addr().unwrap());
            std::thread::spawn(move || {
                let (mut stream, _) = listener.accept().unwrap();
                let mut buf = [0; 1024];
                let _ = stream.read(&mut buf);
                let reply =
                    format!("HTTP/1.1 {status}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                let _ = stream.write_all(reply.as_bytes());
            });
            url
        };
        let probe = |url: String| classify(agent().get(&url).call());
        assert_eq!(probe(answering("405 Method Not Allowed")), Probe::Answers);
        assert_eq!(probe(answering("503 Service Unavailable")), Probe::Answers);
        assert_eq!(probe(answering("401 Unauthorized")), Probe::Answers);
        for gone in ["502 Bad Gateway", "530 Origin Unreachable", "404 Not Found"] {
            assert_eq!(probe(answering(gone)), Probe::Fails, "{gone}");
        }
        let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let at = closed.local_addr().unwrap();
        let url = format!("http://{at}/api/messages");
        drop(closed);
        // A process another test is starting holds a copy of the listener until it runs its
        // program, and the port answers until then.
        // 10 s: Claude 2026-12-28, far longer than starting a program takes; guess.
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while std::net::TcpStream::connect(at).is_ok() {
            assert!(std::time::Instant::now() < deadline, "{at} still answers");
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(probe(url), Probe::Fails);
    }

    #[test]
    fn any_job_that_moves_the_bot_or_a_launchd_that_cant_be_asked_stands_in_the_way() {
        let listed = |labels: &[&str]| {
            let rows: Vec<String> = labels.iter().map(|l| format!("-\t0\t{l}")).collect();
            format!("PID\tStatus\tLabel\n{}", rows.join("\n"))
        };
        let quiet = listed(&["bot.ouro.v2.slugger", "com.apple.Finder"]);
        assert_eq!(controller_in(Some(&quiet)), Controller::None);
        let v1 = listed(&["bot.ouro.v2.slugger", V1_TUNNEL]);
        assert_eq!(controller_in(Some(&v1)), Controller::V1);
        let both = listed(&["com.example.teams-tunnel", V1_TUNNEL]);
        assert_eq!(controller_in(Some(&both)), Controller::V1);
        let other = listed(&["com.example.Teams-Tunnel-Controller"]);
        assert_eq!(controller_in(Some(&other)), Controller::Other);
        assert_eq!(controller_in(None), Controller::Unknown);
    }

    #[test]
    fn a_note_says_digests_and_never_the_address_or_the_bot() {
        let setup = Setup::parse(GOOD).unwrap();
        let word = Word {
            bot: Some(bot_digest(&setup.bot)),
            offers: Some(digest("address", &setup.url)),
            points_at: Some(digest("address", &setup.url)),
            verdict: Verdict::Lost {
                holder: "mini".into(),
                holder_machine: "machine_1".into(),
                looks: 3,
                first: Some("studio".into()),
                first_machine: Some("machine_2".into()),
            },
            ..Word::default()
        };
        let said = serde_json::to_string(&word).unwrap();
        for secret in [
            "example.test",
            "sub-1",
            "\"rg\"",
            "ouro-bot",
            "00000000-0000",
        ] {
            assert!(!said.contains(secret), "{secret} in {said}");
        }
        let upper = Bot {
            app_id: setup.bot.app_id.to_uppercase(),
            ..setup.bot.clone()
        };
        assert_eq!(bot_digest(&upper), bot_digest(&setup.bot));
        assert_ne!(digest("address", "a"), digest("bot", "a"));
    }
}
