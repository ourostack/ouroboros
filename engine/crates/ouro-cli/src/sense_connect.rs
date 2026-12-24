//! `ouro-v2 senses --connect telegram`: gives an agent a Telegram bot of its own, with the job
//! that listens for it. Running it again with a new token replaces the old one.

use crate::ax::{AxRef, OutcomeBuilder, OutcomeState, Postcondition};
use crate::backup_cli::reply;
use crate::restart_cli::{self, COMES_BACK, answering_since, turns_running, wait};
use crate::{ExecResult, failure, live_client_for, next_step};
use ouro_core::ouro_cli::agent_word;
use ouro_daemon::Daemon;
use ouro_daemon::control_api::read_descriptor;
use ouro_daemon::credentials::{KeychainBackend, OsKeychain};
use ouro_daemon::heart::copies;
use ouro_daemon::heart::launchd::{self, Runner, Service};
use ouro_daemon::nerves::sense_checks::copy_with;
use ouro_daemon::sense_bridge::ensure_sense_token;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const TELEGRAM: &str = "https://api.telegram.org";
/// Where the bot's token is in the keychain; `sense-telegram` looks there.
const ACCOUNT: &str = "senses/telegram";
/// 3 s: Claude 12-24, a second program on the same bot shows within about one; a guess.
const HOLDS: Duration = Duration::from_secs(3);
/// 4 min: Claude 12-24, a daemon's 2 minutes for its vault, 90 s to settle and some for git; a sum.
const HEARS: Duration = Duration::from_secs(240);
/// 20 min: Claude 12-24, a copy on its own writes a note every 15 minutes; a guess.
const LATELY_S: u64 = 20 * 60;

/// What stopped it, and what to do.
type Stop = (String, String);

pub(crate) fn telegram(daemon: &Daemon, token: Result<impl AsRef<str>, String>) -> ExecResult {
    let bundle = daemon.bundle().root();
    let agent = daemon.bundle().agent.name.as_str();
    let bin = crate::updater::default_install_dir().unwrap_or_default();
    let here = Connect {
        run: &launchd::system,
        keychain: &OsKeychain,
        api: TELEGRAM,
        agents_dir: &launchd::agents_dir(),
        bin: &bin,
        agent,
        bundle,
        turns: &|| turns_running(bundle),
        started: &|| answering_since(bundle),
        restart: &|by_launchd| match by_launchd {
            true => restart_cli::submit(agent, bundle),
            false => restart_cli::start_again(bundle),
        },
        copies: &|| copies::report(bundle, daemon.clock().now_ms()),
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
        hears_limit: HEARS,
        holds: HOLDS,
    };
    if !cfg!(target_os = "macos") {
        return here.failed((
            "this sets up a launchd job, so it only works on a Mac".into(),
            "run `sense-telegram` under this system's own service manager; \
             docs/migrations/v1-to-v2-cutover.md in ourostack/ouroboros has its options"
                .into(),
        ));
    }
    match token {
        Ok(token) => here.telegram(token.as_ref().trim()),
        Err(problem) => here.failed((problem, here.again())),
    }
}

struct Connect<'a> {
    run: Runner<'a>,
    keychain: &'a dyn KeychainBackend,
    api: &'a str,
    agents_dir: &'a Path,
    /// The folder the programs are installed in.
    bin: &'a Path,
    agent: &'a str,
    bundle: &'a Path,
    turns: &'a dyn Fn() -> Option<usize>,
    started: &'a dyn Fn() -> u64,
    /// Restarts the daemon, through launchd when that runs it.
    restart: &'a dyn Fn(bool) -> Result<(), String>,
    /// What the agent's copies on other machines last said, as [`copies::report`] gives it.
    copies: &'a dyn Fn() -> Value,
    senses: &'a dyn Fn() -> Result<Value, String>,
    pause: Duration,
    /// Whether the daemon has read lately what its copies on other machines are doing.
    hears: &'a dyn Fn() -> bool,
    limit: Duration,
    hears_limit: Duration,
    holds: Duration,
}

impl Connect<'_> {
    fn telegram(&self, token: &str) -> ExecResult {
        match self.connect(token) {
            Ok(out) => out,
            Err(stop) => self.failed(stop),
        }
    }

    fn connect(&self, token: &str) -> Result<ExecResult, Stop> {
        let program = self.bin.join("sense-telegram");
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
                    "Telegram already runs for `{}`, started by hand; nothing was changed",
                    self.agent
                ),
                "to have it set up here, stop that `sense-telegram`, then run this again".into(),
            ));
        }
        if !bound {
            self.no_other_machine()?;
        }
        let by_launchd = launchd::runs_daemon(self.run, self.agents_dir, self.agent, self.bundle)
            .map_err(|e| (e, self.again()))?;
        let busy = (self.turns)() != Some(0);
        if busy && !bound && !by_launchd {
            return Err((
                format!(
                    "`{}` is working on something, and this has to restart it; nothing was changed",
                    self.agent
                ),
                "run this again from a terminal once it is idle".into(),
            ));
        }
        if !bound {
            self.would_come_back(by_launchd)?;
        }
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
        ouro_daemon::agent_json::enable_sense(self.bundle, "telegram").map_err(half)?;
        // Each bot numbers its own messages, so another bot's place would skip some of this one's.
        let id = token.split(':').next().unwrap_or_default();
        self.start_job(&program, &service, &format!("offset-{id}"))
            .map_err(half)?;
        if !bound {
            let old = (self.started)();
            (self.restart)(by_launchd).map_err(|e| {
                half(format!(
                    "`{}` has to restart to take it, and did not: {e}",
                    self.agent
                ))
            })?;
            if busy {
                let text = format!(
                    "@{bot} is set up. `{}` is restarting to take it, which cuts off the turns it is running, yours too if this is one; it goes on with each from its last saved step.",
                    self.agent
                );
                return Ok(self.outcome(OutcomeState::Queued, &bot, text));
            }
            if !wait(self.limit, self.pause, || (self.started)() > old) {
                return Err(half(format!(
                    "`{}` was restarted and has not answered in {} seconds",
                    self.agent,
                    self.limit.as_secs()
                )));
            }
        }
        self.listens()?;
        let agent = agent_word(self.bundle);
        let text = format!(
            "`{}` is on Telegram as @{bot}. It holds messages from people it doesn't know: send it one, then tell it in `ouro chat {agent}` that it was you.",
            self.agent
        );
        Ok(self.outcome(OutcomeState::Done, &bot, text))
    }

    /// Two copies could answer the same person, so another machine that has it keeps it.
    fn no_other_machine(&self) -> Result<(), Stop> {
        if !(self.copies)().is_array() {
            return Ok(());
        }
        let word = agent_word(self.bundle);
        let unknown = |why: &str, fix: String| {
            Err((
                format!(
                    "`{}` {why}, so another machine may have it on Telegram; nothing was changed",
                    self.agent
                ),
                fix,
            ))
        };
        if (self.started)() == 0 {
            return unknown(
                "isn't running here",
                format!("run `ouro up --agent {word}`, then this again"),
            );
        }
        let lately = || -> Vec<Value> {
            let mut all = (self.copies)().as_array().cloned().unwrap_or_default();
            all.retain(|c| c["seen_s_ago"].as_u64().is_some_and(|s| s < LATELY_S));
            all
        };
        let other = || copy_with(&json!(lately()), "telegram").map(|(machine, _)| machine);
        // One that stopped just now may only be restarting, and then has it again.
        let may_return = || {
            lately().iter().any(|c| {
                c["here"] != true
                    && c["stopped"] == true
                    && c["seen_s_ago"].as_u64() < Some(copies::SILENT / 1000)
            })
        };
        let hears = || (self.hears)() && !may_return();
        let mut heard = hears();
        if !heard && other().is_none() {
            eprintln!(
                "Checking whether another machine has `{}` on Telegram; this can take a few minutes.",
                self.agent
            );
            wait(self.hears_limit, self.pause, || {
                hears() || other().is_some()
            });
            heard = hears();
        }
        if let Some(machine) = other() {
            return Err((
                format!(
                    "`{}` is on Telegram from {machine}; nothing was changed",
                    self.agent
                ),
                format!("leave it off here, or run this on {machine} to change its bot"),
            ));
        }
        let doctor = format!(
            "run `ouro doctor --agent {word}`, fix what it says about its copies, then run this again"
        );
        if !heard {
            return unknown("can't hear its copies on other machines", doctor);
        }
        if lately().iter().any(|c| c["unreadable"] == true) {
            return unknown("can't read what another copy of it says", doctor);
        }
        Ok(())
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
        format!("{}.telegram", launchd::label_for(self.agent))
    }

    /// Telegram gives a bot's messages to one program, so a job someone else set up stays as it is.
    fn nothing_else_listens(&self) -> Result<(), Stop> {
        let mine = self.plist();
        let ours = |plist: &Path| {
            let args = ["-convert", "json", "-o", "-", &plist.to_string_lossy()];
            let args = (self.run)("plutil", &args).ok();
            let args = args.and_then(|text| launchd::plist_arguments(&text));
            args.is_some_and(|args| args.iter().any(|a| a == "--bot-token-keychain"))
        };
        let jobs = launchd::defined_senses(self.run, self.agents_dir, self.bundle);
        let mut found = jobs
            .into_iter()
            .filter(|(id, _)| id == "telegram")
            .map(|(_, service)| service.plist)
            .chain(mine.exists().then(|| mine.clone()));
        match found.find(|plist| *plist != mine || !ours(plist)) {
            None => Ok(()),
            Some(plist) => Err((
                format!(
                    "{} already runs Telegram for `{}`, set up by hand; nothing was changed",
                    plist.display(),
                    self.agent
                ),
                "to change its bot, put the new token in the file that job names; to have it set up here, unload that job and move its file away, then run this again".into(),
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

    /// Writes the job that listens for the bot and has launchd run it, in place of an earlier one.
    fn start_job(&self, program: &Path, service: &str, offset: &str) -> Result<(), String> {
        let (token, _) = ensure_sense_token(self.bundle, "telegram").map_err(|e| e.to_string())?;
        let state = self.bundle.join("state");
        let own = state.join("senses/telegram");
        let (plist, source) = (self.plist(), own.join("job.json"));
        let io = |e: std::io::Error| format!("can't write {}: {e}", plist.display());
        std::fs::create_dir_all(&own).map_err(io)?;
        std::fs::create_dir_all(self.agents_dir).map_err(io)?;
        let job = json!({
            "Label": self.label(),
            "ProgramArguments": [
                program,
                "--sense-socket", state.join("sense.sock"),
                "--token-file", token,
                "--bot-token-keychain", service,
                "--offset-file", own.join(offset),
            ],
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

    /// What the daemon says of its Telegram sense.
    fn sense(&self) -> Option<Value> {
        let snapshot = (self.senses)().ok()?;
        let all = snapshot["senses"].as_array()?;
        all.iter().find(|s| s["id"] == "telegram").cloned()
    }

    /// Waits until the sense is connected and Telegram hands it messages, and stays so.
    fn listens(&self) -> Result<(), Stop> {
        let give_up = Instant::now() + self.limit;
        let mut good_since = None;
        loop {
            let sense = self.sense().unwrap_or_default();
            let wrong = if sense["connected"] != true {
                Some("it has not connected to the daemon".to_string())
            } else if sense["health"]["status"] == "error" {
                let detail = sense["health"]["detail"].as_str();
                Some(detail.unwrap_or("it reports an error").to_string())
            } else {
                None
            };
            let now = Instant::now();
            match wrong {
                None if now >= *good_since.get_or_insert(now) + self.holds => return Ok(()),
                None => {}
                Some(problem) if now >= give_up => {
                    let log = self.bundle.join("state/senses/telegram/log");
                    return Err((
                        format!("everything is set up, and messages do not get in: {problem}"),
                        format!(
                            "stop any other program that uses this bot, read {} for what it says, then run this again",
                            log.display()
                        ),
                    ));
                }
                Some(_) => good_since = None,
            }
            std::thread::sleep(self.pause);
        }
    }

    fn again(&self) -> String {
        format!(
            "run `ouro connect telegram --agent {}` again; it goes on from here",
            agent_word(self.bundle)
        )
    }

    fn failed(&self, (problem, fix): Stop) -> ExecResult {
        let mut out = failure("senses", "sense_connect_failed", problem, fix);
        out.postcondition.how = "asked Telegram, launchd and the daemon".into();
        reply(out, String::new())
    }

    fn outcome(&self, state: OutcomeState, bot: &str, text: String) -> ExecResult {
        let mut out = OutcomeBuilder::done("senses", &text);
        out.target = Some(AxRef {
            kind: "agent".into(),
            id: self.agent.into(),
            name: None,
        });
        out.postcondition = Postcondition {
            checked: state == OutcomeState::Done,
            holds: (state == OutcomeState::Done).then_some(true),
            how: "watched the sense stay connected with Telegram handing it messages".into(),
        };
        out.state = state;
        out.data = Some(json!({
            "sense": "telegram",
            "bot": format!("@{bot}"),
            "url": format!("https://t.me/{bot}"),
        }));
        let check = format!("ouro connect telegram --agent {}", agent_word(self.bundle));
        out.next = vec![next_step(check, "see whether it works")];
        reply(out, text)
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
        Err(ureq::Error::Transport(e)) => Err((0, format!("no connection ({})", e.kind()))),
    }
}

// Unix only: the paths and programs here are a Mac's.
#[cfg(all(test, unix))]
#[allow(clippy::unwrap_used, clippy::panic)]
mod tests {
    use super::*;
    use ouro_daemon::credentials::MemoryKeychain;
    use std::cell::{Cell, RefCell};

    const TOKEN: &str = "123456:ABC-def_1";

    /// A Mac with one agent, `ada`, and Telegram.
    struct Mac {
        dir: tempfile::TempDir,
        keychain: MemoryKeychain,
        api: String,
        calls: RefCell<Vec<String>>,
        restarts: RefCell<Vec<bool>>,
        turns: Cell<Option<usize>>,
        /// launchd runs the daemon.
        by_launchd: bool,
        started: Cell<u64>,
        /// What the daemon says of the sense, one answer after the other; the last stays.
        says: RefCell<Vec<Value>>,
        comes_back: bool,
        /// What the agent's copies say, and whether the daemon hears them.
        copies: Value,
        hears: bool,
        /// The daemon that runs is its LaunchAgent's.
        is_the_job: bool,
        /// What a call that has this in it fails with.
        fails: Cell<Option<&'static str>>,
        /// The command line of the daemon that runs.
        daemon: Cell<&'static str>,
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
            std::thread::spawn(move || {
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
            std::fs::write(dir.path().join("bin/sense-telegram"), "").unwrap();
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
                hears: true,
                is_the_job: true,
                fails: Cell::default(),
                daemon: Cell::new(" --lane outward"),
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
                    "/x/ouro-v2 up --foreground --bundle {}{}",
                    self.bundle().display(),
                    self.daemon.get()
                )),
                ("launchctl", ["print", job]) if job.ends_with(".v2.ada") && self.is_the_job => {
                    Ok("\tpid = 7\n".into())
                }
                ("id", _) => Ok("501\n".into()),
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
            let out = Connect {
                run: &|program, args| self.run(program, args),
                keychain: &self.keychain,
                api: &self.api,
                agents_dir: &self.dir.path().join("agents"),
                bin: &self.dir.path().join("bin"),
                agent: "ada",
                bundle: &self.bundle(),
                turns: &|| self.turns.get(),
                started: &|| self.started.get(),
                restart: &|by_launchd| {
                    self.restarts.borrow_mut().push(by_launchd);
                    if self.comes_back {
                        self.started.set(self.started.get() + 100);
                    }
                    Ok(())
                },
                hears: &|| self.hears,
                hears_limit: Duration::from_millis(5),
                copies: &|| self.copies.clone(),
                senses: &|| {
                    let mut says = self.says.borrow_mut();
                    let now = if says.len() > 1 {
                        says.remove(0)
                    } else {
                        says[0].clone()
                    };
                    Ok(json!({"senses": [now]}))
                },
                pause: Duration::from_millis(1),
                limit: Duration::from_millis(60),
                holds: Duration::from_millis(5),
            }
            .telegram(token);
            let ExecResult::Outcome { outcome, .. } = out else {
                panic!("it answers an outcome")
            };
            let said = outcome.to_json().to_string();
            assert!(!said.contains("ABC-def"), "the token is in {said}");
            (outcome.state.as_str(), said)
        }

        fn saved(&self) -> Option<String> {
            self.keychain.get("ouroboros-v2.ada", ACCOUNT).unwrap()
        }

        fn untouched(&self) {
            let agent = std::fs::read_to_string(self.bundle().join("agent.json")).unwrap();
            assert_eq!(agent, "{\"name\": \"ada\"}");
            assert_eq!(self.saved(), None);
            assert!(self.restarts.borrow().is_empty());
            let calls = self.calls.borrow();
            assert!(!calls.iter().any(|c| c.contains("bootstrap")), "{calls:?}");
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
        assert_eq!(*mac.restarts.borrow(), [false]);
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
        let mut mac = Mac::new();
        mac.api = "http://127.0.0.1:1".into();
        let (_, said) = mac.connect(TOKEN);
        assert!(said.contains("could not check"), "{said}");
        mac.untouched();
    }

    #[test]
    fn a_busy_agent_is_cut_off_only_when_launchd_brings_it_back() {
        for turns in [Some(1), None] {
            let mut mac = Mac::new();
            mac.turns.set(turns);
            let (state, said) = mac.connect(TOKEN);
            assert_eq!(state, "failed");
            assert!(said.contains("once it is idle"), "{said}");
            mac.untouched();

            mac.by_launchd = true;
            *mac.says.borrow_mut() = vec![json!({"id": "telegram"})];
            let (state, said) = mac.connect(TOKEN);
            assert_eq!(state, "queued", "{said}");
            assert_eq!(*mac.restarts.borrow(), [true]);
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
            (copy(900), 100, true, "from new-mac"),
            (copy(900), 100, false, "from new-mac"),
            // Old notes say nothing of now, so a daemon has to be up and hear the others.
            (copy(7200), 0, false, "isn't running here"),
            (copy(7200), 100, false, "can't hear its copies"),
            (unreadable, 100, true, "can't read"),
        ] {
            let mut mac = Mac::new();
            (mac.copies, mac.hears) = (copies, hears);
            mac.started.set(started);
            let (state, said) = mac.connect(TOKEN);
            assert_eq!(state, "failed");
            assert!(said.contains(says), "{said}");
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
}
