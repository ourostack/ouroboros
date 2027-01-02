//! `ouro-v2 msg` and `ouro-v2 event submit`, which scripts and other programs have called as `ouro`
//! since before the Rust program had them. They read their line themselves instead of through
//! [`crate::parse`], because those callers rely on what the Node program did
//! (src/heart/daemon/cli-gate.ts and cli-parse.ts): a message's words may stand anywhere on the
//! line, every failure exits 1, and its last line on stderr is `code: <code>`. What they print is
//! what the Node program printed, so it names `ouro` commands. New here are `--json`, `--bundle`,
//! `--flag=value` and, for `msg`, `--`, after which every word is the message.

use crate::ax::{Audience, AxEffect, AxErrorShape, EXIT_ERROR, OutcomeBuilder, did_you_mean};
use crate::{
    Output, Parsed, absolute, agent_folders, env_agent_home, find_bundle_dir, ouro_update,
    user_home_dir,
};
use ouro_core::ouro_cli::shell_word;
use ouro_core::private_files;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::Duration;

const MSG: &str = "msg";
const EVENT: &str = "event submit";
pub(crate) const MSG_SUMMARY: &str =
    "Send one message to an agent and print the reply on ouro-v2. --from is a label only.";
pub(crate) const EVENT_SUMMARY: &str =
    "Submit an event that can wake the agent and reach other people.";
const MSG_USAGE: &str = "ouro msg --to <agent> --why <reason> [--from <name>] [--session <id>] [--task <ref>] <message>";
const EVENT_USAGE: &str = "ouro event submit [--agent <agent>] --source <source> --type <event-type> --id <provider-id> --why <reason> [--summary <text>] [--evidence <path>] [--payload <path>] [--priority <high|normal|low>]";
const ADD_AGENT: &str =
    "Run `ouro` to hatch one or `ouro clone <remote>` to add an existing agent.";

/// How long `msg` waits for the reply. 45 s: the agent session building #3238 chose it on
/// 2026-12-24 for the Node program, because Housesitter, the script that calls `msg` most, stops it
/// after 60. The turn goes on after the wait, so a wrong guess costs a second command and never an
/// answer.
const REPLY_WAIT: Duration = Duration::from_secs(45);

/// Flags whose next word is their value wherever they stand, also before the command's name.
const ANYWHERE: [&str; 4] = ["--why", "--why-file", "--agent", "--bundle"];

/// Flags of the Node program's other commands. It took one of these on a `msg` line as a word of
/// the message, and refused any other, so a message that got through still does.
const WORDS_OF_A_MESSAGE: &[&str] = &[
    "account",
    "account-sid",
    "action",
    "admission",
    "agent",
    "alert-file",
    "all",
    "allow-send",
    "answers",
    "api-key",
    "api-key-file",
    "app-id",
    "apply",
    "args",
    "await",
    "backup",
    "base-url",
    "binding",
    "cadence",
    "cancelled",
    "card-url",
    "category",
    "change-key",
    "channel",
    "clone",
    "clone-path",
    "commit",
    "component",
    "context",
    "cooldown-minutes",
    "copy-for-v2",
    "copy-key-to",
    "credential-item",
    "delegated",
    "deployment",
    "desk",
    "did",
    "email",
    "endpoint",
    "event",
    "event-type",
    "evidence",
    "exit-code",
    "expires",
    "external-id",
    "facing",
    "fix",
    "fixture",
    "follow",
    "force",
    "foreground",
    "format",
    "friend",
    "friend-id",
    "from-escrow",
    "full",
    "gateway",
    "generate-unlock-secret",
    "github-token",
    "habit",
    "home",
    "host",
    "host-stall-observed",
    "human",
    "id",
    "identity-file",
    "identity-id",
    "idle-silence-ms",
    "ids",
    "init",
    "initiative",
    "input-file",
    "into",
    "item",
    "keep-off-keychain",
    "keep-versions",
    "key",
    "keychain-service",
    "keys-dir",
    "lane",
    "last",
    "latest",
    "legacy",
    "legacy-root",
    "level",
    "limit",
    "live",
    "manifest",
    "max-duration-ms",
    "max-old-space-size",
    "may-write",
    "message-guid",
    "migration-path",
    "min-mem-available-mb",
    "mode",
    "model",
    "move-key-file",
    "name",
    "native",
    "new",
    "no-chat",
    "no-repair",
    "no-send",
    "no-wake",
    "note",
    "notify-session",
    "number",
    "oauth-token",
    "observe-only",
    "occasion",
    "oom-score-adj",
    "operation-id",
    "out",
    "output",
    "output-file",
    "owner-alone",
    "owner-name",
    "participants",
    "path",
    "payload",
    "persist",
    "plaintext-key-dir",
    "port",
    "pr",
    "prefix",
    "print",
    "priority",
    "process",
    "profile",
    "provider",
    "public-field",
    "public-url",
    "question",
    "realtime-model",
    "reason",
    "replace-lost-key",
    "replay-output",
    "repo-path",
    "report",
    "report-title",
    "request-id",
    "require-sense",
    "reserve-mb",
    "role",
    "root",
    "rotate-missing-mail-keys",
    "run-id",
    "save-from",
    "scope",
    "secret-field",
    "secret-file",
    "secret-stdin",
    "server",
    "server-url",
    "setup-token",
    "silent-consent",
    "since",
    "socket",
    "source",
    "speech-model",
    "state",
    "status",
    "stopped-there",
    "store",
    "strict",
    "summary",
    "surface",
    "switch",
    "template",
    "tenant",
    "test",
    "text",
    "title",
    "tool",
    "topic",
    "track",
    "trigger",
    "trust",
    "trust-gateway",
    "ttl-minutes",
    "type",
    "uid",
    "unattended",
    "upstream",
    "use",
    "username",
    "v1",
    "value",
    "value-file",
    "verify",
    "version",
    "voice",
    "web",
    "website",
    "which",
    "workbench-mcp",
    "worker-idle-minutes",
    "yes",
];

/// Why nothing was done, as the Node program said it: its words, and the code after them.
#[derive(Debug, PartialEq)]
struct Failed {
    code: &'static str,
    text: String,
}

fn fail<T>(code: &'static str, text: impl Into<String>) -> Result<T, Failed> {
    let text = text.into();
    Err(Failed { code, text })
}

/// What was done: what to print, and the same as data.
#[derive(Debug)]
struct Done {
    text: String,
    data: Value,
}

/// The answer to a `msg` or `event submit` line, and what the usage ledger counts it as; `None` for
/// any other command, and for `--help`, which every command answers alike.
pub(crate) fn answer(args: &[String]) -> Option<(Parsed, Output)> {
    let (command, line) = read(args)?;
    let used = Parsed {
        bundle: std::cell::OnceCell::new(),
        status_daemon: std::cell::OnceCell::new(),
        json: line.json,
        command: command.into(),
        invoked_as: command.into(),
        args: BTreeMap::new(),
        flags: BTreeMap::new(),
    };
    let done = match command {
        MSG => msg(&line, &used),
        _ => event(&line, &used),
    };
    let out = render(command, line.json, done);
    Some((used, out))
}

/// A line without its command's name.
struct Line {
    /// The words before `--`.
    words: Vec<String>,
    /// The words after `--`.
    message: Vec<String>,
    json: bool,
}

fn read(args: &[String]) -> Option<(&'static str, Line)> {
    let end = args.iter().position(|a| a == "--").unwrap_or(args.len());
    let mut words = args[..end].to_vec();
    let mut names = Vec::new();
    let mut i = 0;
    while i < words.len() {
        if ANYWHERE.contains(&words[i].as_str()) {
            i += 1;
        } else if !words[i].starts_with('-') {
            names.push(i);
        }
        i += 1;
    }
    let named = |at: usize, name: &str| names.get(at).is_some_and(|&i| words[i] == name);
    let (command, length) = if named(0, "msg") {
        (MSG, 1)
    } else if named(0, "event") && named(1, "submit") {
        (EVENT, 2)
    } else {
        return None;
    };
    if words.iter().any(|w| w == "--help") {
        return None;
    }
    for &at in names[..length].iter().rev() {
        words.remove(at);
    }
    let before = words.len();
    words.retain(|w| w != "--json" && w != "--json=true");
    let line = Line {
        json: words.len() < before,
        words,
        message: args.get(end + 1..).unwrap_or_default().to_vec(),
    };
    Some((command, line))
}

fn render(command: &str, json: bool, done: Result<Done, Failed>) -> Output {
    let mut out = match &done {
        Ok(Done { text, data }) => {
            if json && data["dryRun"] == true {
                return Output {
                    stdout: format!("{data}\n"),
                    stderr: String::new(),
                    exit: 0,
                };
            }
            let mut out = OutcomeBuilder::done(command, text);
            out.data = Some(data.clone());
            out
        }
        Err(Failed { code, text }) => OutcomeBuilder::failed(
            command,
            AxErrorShape {
                code: (*code).into(),
                exit: EXIT_ERROR,
                thing: command.into(),
                problem: text.clone(),
                fix: None,
                actor: Some("agent-runnable".into()),
                valid: None,
                detail: None,
            },
        ),
    };
    out.effect = AxEffect::Others;
    out.audience = Audience {
        only: false,
        who: "whoever the agent goes on to tell".into(),
    };
    let exit = out.exit_code();
    let (stdout, stderr) = match done {
        _ if json => (format!("{}\n", out.to_json()), String::new()),
        Ok(Done { text, .. }) => (format!("{text}\n"), String::new()),
        Err(Failed { code, text }) => (String::new(), format!("{text}\ncode: {code}\n")),
    };
    Output {
        stdout,
        stderr,
        exit,
    }
}

/// `--flag=value` as its two parts.
fn split(token: &str) -> (&str, Option<&str>) {
    match token.split_once('=') {
        Some((flag, value)) if flag.starts_with("--") => (flag, Some(value)),
        _ => (token, None),
    }
}

fn unknown_flag(command: &str, token: &str, own: &[&str]) -> Failed {
    // The value may be a secret typed after a misspelt flag, so it is left out.
    let (flag, value) = split(token);
    let shown = value.map_or_else(|| flag.to_string(), |_| format!("{flag}=…"));
    let names: Vec<&str> = own.iter().map(|f| f.trim_start_matches('-')).collect();
    let fix = match did_you_mean(flag.trim_start_matches('-'), &names) {
        Some(near) => format!("use --{near}"),
        None => format!("drop {shown}; `ouro {command} --help` lists its flags"),
    };
    Failed {
        code: "unknown-flag",
        text: format!("Unknown flag {shown} for \"ouro {command}\". Fix: {fix}."),
    }
}

/// Takes the reasons off `words`: each `--why`'s words, or why there is no usable one. A flag that
/// comes right after `--why` is the command's own.
fn reasons(command: &str, words: &[String]) -> Result<(Vec<String>, Vec<String>), Failed> {
    let (mut rest, mut why, mut given) = (Vec::new(), Vec::new(), Vec::new());
    let mut i = 0;
    while i < words.len() {
        let (flag, value) = split(&words[i]);
        i += 1;
        if !matches!(flag, "--why" | "--why-file") {
            rest.push(words[i - 1].clone());
            continue;
        }
        let next = words.get(i).filter(|next| {
            let mut letters = next.chars();
            letters.next() != Some('-') || letters.next().is_none_or(char::is_whitespace)
        });
        let value = match (value, next) {
            (None, Some(next)) => {
                i += 1;
                next.clone()
            }
            (value, _) => value.unwrap_or_default().to_string(),
        };
        given.push(!value.trim().is_empty());
        if flag == "--why" {
            why.push(value);
        }
    }
    if given.is_empty() || given.contains(&false) {
        return fail(
            "needs-why",
            format!(
                "ouro {command} needs --why: other people will see this, so say who asked you and what they said. Fix: add --why \"<who asked you, and what they said>\" to the command."
            ),
        );
    }
    Ok((rest, why))
}

fn preview(command: &str, summary: &str) -> Done {
    let would = summary.strip_suffix('.').unwrap_or(summary).to_lowercase();
    Done {
        text: format!(
            "Would {would}. Other people will see this when it runs; nothing was sent or changed. Run it again without --dry-run to do it."
        ),
        data: json!({"state": "preview", "command": command, "effect": "others", "dryRun": true, "summary": summary}),
    }
}

/// An agent kept on this machine, by its folder's name.
struct Agent {
    name: String,
    root: PathBuf,
}

impl Agent {
    fn at(root: &Path) -> Self {
        let root = absolute(root);
        let name = root.file_stem().unwrap_or_default().to_string_lossy();
        Self {
            name: name.into_owned(),
            root,
        }
    }

    /// Whether it has run on this machine, or launchd is meant to run it here. A bundle that was
    /// only cloned may belong to an agent running on another machine.
    fn here(&self) -> bool {
        let plist = format!("Library/LaunchAgents/bot.ouro.v2.{}.plist", self.name);
        self.root.join("state/ouro.db").exists()
            || self.root.join("state/daemon.json").exists()
            || user_home_dir().is_some_and(|home| home.join(plist).exists())
    }
}

fn agents() -> Vec<Agent> {
    let home = env_agent_home();
    let folders = agent_folders(home.as_deref(), user_home_dir().as_deref());
    let inside = folders
        .iter()
        .filter_map(|folder| std::fs::read_dir(folder).ok())
        .flat_map(|entries| entries.flatten().map(|entry| entry.path()))
        .filter(|path| path.extension().is_some_and(|e| e == "ouro"));
    let mut found: Vec<Agent> = home
        .into_iter()
        .chain(inside)
        .filter(|root| root.join("agent.json").is_file())
        .filter(|root| {
            ouro_update::object(&root.join("agent.json")).is_none_or(|a| a["kind"] != "library")
        })
        .map(|root| Agent::at(&root))
        .collect();
    found.sort_by(|a, b| a.name.cmp(&b.name));
    found
}

fn no_agent(name: &str, agents: &[Agent]) -> Failed {
    let here = if agents.is_empty() {
        ADD_AGENT.to_string()
    } else {
        let names: Vec<_> = agents.iter().map(|a| a.name.as_str()).collect();
        format!("Agents here: {}.", names.join(", "))
    };
    Failed {
        code: "no-agent",
        text: format!("There is no agent named {name} here. {here}"),
    }
}

/// The agent at `bundle`, or else the one called `name`, in whatever case it was typed.
fn find(bundle: Option<&str>, name: &str, used: &Parsed) -> Result<Agent, Failed> {
    let agents = agents();
    let agent = match bundle {
        Some(bundle) => Some(Agent::at(Path::new(bundle))).filter(|a| a.root.is_dir()),
        None => {
            let named = agents.iter().find(|a| a.name == name).or_else(|| {
                let lower = name.to_lowercase();
                agents.iter().find(|a| {
                    a.name.to_lowercase() == lower && ouro_update::runs_on_ouro_v2(&a.root)
                })
            });
            named.map(|a| Agent::at(&a.root))
        }
    };
    let Some(agent) = agent else {
        return Err(no_agent(bundle.unwrap_or(name), &agents));
    };
    let _ = used.bundle.set(agent.root.clone());
    if !ouro_update::runs_on_ouro_v2(&agent.root) {
        return fail(
            "no-agent",
            format!(
                "{} isn't on ouro-v2, so nothing was sent. Move it there first: ouro migrate-arc --agent {}",
                agent.name,
                shell_word(&agent.name)
            ),
        );
    }
    Ok(agent)
}

#[derive(Default)]
struct Message {
    session: Option<String>,
    from: Option<String>,
    why: Vec<String>,
    text: String,
}

fn msg(line: &Line, used: &Parsed) -> Result<Done, Failed> {
    const OWN: [&str; 9] = [
        "--to",
        "--from",
        "--why",
        "--why-file",
        "--session",
        "--task",
        "--bundle",
        "--dry-run",
        "--json",
    ];
    let is_word = |flag: &str| {
        flag.strip_prefix("--")
            .is_some_and(|f| WORDS_OF_A_MESSAGE.contains(&f))
    };
    for token in line.words.iter().filter(|w| w.starts_with("--")) {
        if !OWN.contains(&split(token).0) && !is_word(token) {
            return Err(unknown_flag(MSG, token, &OWN));
        }
    }
    let (words, why) = reasons(MSG, &line.words)?;
    let mut sent = Message {
        why,
        ..Message::default()
    };
    let (mut to, mut task, mut bundle) = (None, None, None);
    let (mut text, mut dry_run) = (Vec::new(), false);
    let mut words = words.into_iter();
    while let Some(word) = words.next() {
        let (flag, value) = split(&word);
        let value = value.map(str::to_string);
        match flag {
            "--to" => to = value.or_else(|| words.next()),
            "--session" => sent.session = value.or_else(|| words.next()),
            "--task" => task = value.or_else(|| words.next()),
            "--bundle" => bundle = value.or_else(|| words.next()),
            "--from" => {
                let name = value.or_else(|| words.next()).unwrap_or_default();
                if name.trim().is_empty() || name.starts_with("--") || sent.from.is_some() {
                    return fail(
                        "usage",
                        "Usage: ouro msg takes one --from <name>. Give the sender's name or omit --from.",
                    );
                }
                sent.from = Some(name);
            }
            "--dry-run" if value.is_none() => dry_run = true,
            _ => text.push(word),
        }
    }
    if dry_run {
        return Ok(preview(MSG, MSG_SUMMARY));
    }
    text.extend(line.message.iter().cloned());
    sent.text = text.join(" ");
    let to = to.filter(|to| !to.is_empty());
    if (to.is_none() && bundle.is_none()) || sent.text.trim().is_empty() {
        return fail("usage", format!("Usage\n  {MSG_USAGE}"));
    }
    if let Some(task) = task.filter(|task| !task.is_empty()) {
        sent.text.push_str(&format!("\n\nTask: {task}"));
    }
    let agent = find(bundle.as_deref(), &to.unwrap_or_default(), used)?;
    if !agent.here() {
        // A turn here would start a second copy of an agent that may be running on another machine.
        return fail(
            "no-agent",
            format!(
                "{} hasn't run on this machine, so nothing was sent. If this is where it should run, start it, then send this again: ouro up --agent {}",
                agent.name,
                shell_word(&agent.name)
            ),
        );
    }
    let program = std::env::current_exe().or_else(|e| cannot_start(&agent, &e))?;
    send(&program, &agent, &sent, REPLY_WAIT)
}

fn cannot_start<T>(agent: &Agent, error: &std::io::Error) -> Result<T, Failed> {
    fail(
        "turn-failed",
        format!(
            "No answer from {}.\nThe turn couldn't start: {error}",
            agent.name
        ),
    )
}

/// Runs the turn with `program run-turn`, and says what came back within `wait`. A process of its
/// own, so that a turn which outlasts the wait goes on once this one, its terminal or its launchd
/// job has ended; it writes to files, because nobody would be reading a pipe by then.
fn send(program: &Path, agent: &Agent, sent: &Message, wait: Duration) -> Result<Done, Failed> {
    let session = sent.session.as_deref().unwrap_or("cli");
    let mut run = Command::new(program);
    run.args(["run-turn", "--bundle"])
        .arg(&agent.root)
        .args(["--session", session])
        // Joined, because a value that starts with `--` would be read as a flag.
        .arg(format!("--message={}", sent.text));
    if let Some(from) = &sent.from {
        run.arg(format!("--from={from}"));
    }
    if !sent.why.is_empty() {
        run.arg(format!("--why={}", sent.why.join("\n")));
    }
    ouro_core::hooks::own_process_group(&mut run);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // CREATE_NO_WINDOW and CREATE_NEW_PROCESS_GROUP: it outlives this console.
        run.creation_flags(0x0800_0000 | 0x0000_0200);
    }
    let started = tempfile::Builder::new()
        .prefix("ouro-v2-answer-")
        .tempdir()
        .and_then(|dir| {
            let file = |name: &str| {
                private_files::options()
                    .write(true)
                    .create_new(true)
                    .open(dir.path().join(name))
            };
            run.stdin(Stdio::null())
                .stdout(file("out")?)
                .stderr(file("err")?);
            Ok((run.spawn()?, dir))
        });
    let (mut child, dir) = started.or_else(|e| cannot_start(agent, &e))?;
    let (tell, ended) = mpsc::channel();
    std::thread::spawn(move || tell.send(child.wait()));
    let name = shell_word(&agent.name);
    let done = |text: String| Done {
        data: json!({"agent": agent.name, "session": session, "says": text}),
        text,
    };
    let status = match ended.recv_timeout(wait) {
        Ok(status) => status.or_else(|e| cannot_start(agent, &e))?,
        Err(_) => {
            let answer = shell_word(&dir.keep().display().to_string());
            // A stop for approval prints no words, so it is named here: whoever reads it later must
            // not leave it waiting.
            return Ok(done(format!(
                "Sent. {} is still working on it, so don't send it again. This prints how it ended: cat {answer}/*\nIf it says awaiting_approval, a person has to decide first: ouro approvals --agent {name}",
                agent.name
            )));
        }
    };
    let said = |file: &str| {
        let text = std::fs::read(dir.path().join(file)).unwrap_or_default();
        String::from_utf8_lossy(&text).into_owned()
    };
    let (printed, problem) = (said("out"), said("err"));
    if status.success() {
        return Ok(done(reply(&agent.name, session, printed.trim_end())));
    }
    let why: Vec<&str> = [printed.trim(), problem.trim()]
        .into_iter()
        .filter(|part| !part.is_empty())
        .collect();
    let why = if why.is_empty() {
        let code = exit_code(status);
        format!("ouro-v2 stopped with exit code {code} and said nothing.")
    } else {
        // `msg` takes neither.
        let neither = ", pass `--credential-stdin`, or use `--synthetic`";
        why.join("\n").replace(neither, "")
    };
    fail(
        "turn-failed",
        format!("No answer from {}.\n{why}", agent.name),
    )
}

/// As a shell gives it: 128 and the signal for a process a signal ended.
fn exit_code(status: std::process::ExitStatus) -> i32 {
    #[cfg(unix)]
    if let Some(signal) = std::os::unix::process::ExitStatusExt::signal(&status) {
        return 128 + signal;
    }
    status.code().unwrap_or(EXIT_ERROR)
}

/// What `run-turn`'s `<status>: <reply>` means for the sender.
fn reply(agent: &str, session: &str, printed: &str) -> String {
    let is_status =
        |s: &str| !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
    let (status, reply) = match printed.split_once(':') {
        Some((status, reply)) if is_status(status) => {
            (status, reply.strip_prefix(' ').unwrap_or(reply))
        }
        _ => ("completed", printed),
    };
    let name = shell_word(agent);
    match (status, reply) {
        ("completed", "") => format!("{agent} finished and had nothing to say."),
        ("completed", reply) => reply.to_string(),
        ("awaiting_approval", _) => format!(
            "{agent} stopped to ask its person before it goes on. See what it wants to do, and how to decide: ouro approvals --agent {name}"
        ),
        ("in_progress", _) => format!(
            "{agent} has the message and will still answer it, so don't send it again. Read the conversation later: ouro sessions --agent {name} --show {}",
            shell_word(session)
        ),
        (status, "") => format!("{agent}'s turn ended early ({status})."),
        (status, reply) => format!("{agent}'s turn ended early ({status}).\n{reply}"),
    }
}

fn event(line: &Line, used: &Parsed) -> Result<Done, Failed> {
    // Each takes a value. `--session` and `--task` were for v1's agents; adapters may still pass them.
    const VALUED: [&str; 11] = [
        "--agent",
        "--bundle",
        "--source",
        "--type",
        "--id",
        "--summary",
        "--evidence",
        "--payload",
        "--priority",
        "--session",
        "--task",
    ];
    const OWN: [&str; 16] = {
        let mut own = ["--why"; 16];
        let mut i = 0;
        while i < VALUED.len() {
            own[i] = VALUED[i];
            i += 1;
        }
        own[11] = "--why-file";
        own[12] = "--no-wake";
        own[13] = "--dry-run";
        own[14] = "--json";
        own
    };
    let usage = || fail("usage", format!("Usage\n  {EVENT_USAGE}"));
    for token in line.words.iter().filter(|w| w.starts_with("--")) {
        if !OWN.contains(&split(token).0) {
            return Err(unknown_flag(EVENT, token, &OWN));
        }
    }
    let mut given: BTreeMap<String, String> = BTreeMap::new();
    let (mut evidence, mut extra, mut odd) = (Vec::new(), !line.message.is_empty(), false);
    let (mut wake, mut dry_run) = (true, false);
    // Extra words are looked for first, so a reason's own words are skipped here.
    let why = reasons(EVENT, &line.words);
    let words = match &why {
        Ok((rest, _)) => rest.clone(),
        Err(_) => line
            .words
            .iter()
            .filter(|w| !matches!(split(w).0, "--why" | "--why-file"))
            .cloned()
            .collect(),
    };
    let mut words = words.into_iter();
    while let Some(word) = words.next() {
        let (flag, value) = split(&word);
        if VALUED.contains(&flag) {
            match value.map(str::to_string).or_else(|| words.next()) {
                Some(value) if value.is_empty() => odd = true,
                Some(value) if flag == "--evidence" => evidence.push(value),
                Some(value) => drop(given.insert(flag.to_string(), value)),
                None => odd = true,
            }
        } else if word == "--no-wake" {
            wake = false;
        } else if word == "--dry-run" {
            dry_run = true;
        } else if word.starts_with('-') {
            odd = true;
        } else {
            extra = true;
        }
    }
    if extra {
        return fail(
            "extra-words",
            "\"ouro event submit\" takes no words after its command. Fix: run `ouro event submit --help` and drop the extra words.",
        );
    }
    why?;
    if dry_run {
        return Ok(preview(EVENT, EVENT_SUMMARY));
    }
    let get = |flag: &str| given.get(flag).map(String::as_str);
    let (Some(source), Some(kind), Some(id), false) =
        (get("--source"), get("--type"), get("--id"), odd)
    else {
        return usage();
    };
    let priority = get("--priority");
    if priority.is_some_and(|p| !["high", "normal", "low"].contains(&p)) {
        return fail("usage", "--priority must be high, normal, or low");
    }
    let agent = match (get("--bundle"), get("--agent").map(str::trim)) {
        (bundle @ Some(_), _) => find(bundle, "", used)?,
        (None, Some(name)) if !name.is_empty() => find(None, name, used)?,
        _ => only(used)?,
    };
    let name = &agent.name;
    if !wake {
        return fail(
            "v1-only-flag",
            format!(
                "{name} runs on ouro-v2, where its own watches decide which events wake it, so --no-wake can't be promised. Nothing was submitted. Run this again without --no-wake."
            ),
        );
    }
    let mut parts = vec![source.to_string(), kind.to_string()];
    parts.extend(get("--summary").map(str::to_string));
    parts.extend(priority.map(|p| format!("priority {p}")));
    parts.extend(get("--payload").map(|p| format!("payload {}", whole(p))));
    parts.extend(evidence.iter().map(|e| format!("evidence {}", whole(e))));
    parts.push(format!("(id {id})"));
    let event = ouro_daemon::senses::events::submitted(&parts.join(" "));
    let added = ouro_daemon::senses::events::add_once(&agent.root, &event).or_else(|e| {
        fail(
            "not-added",
            format!("The event couldn't be added to {name}'s events: {e}"),
        )
    })?;
    let text = if added {
        let to = shell_word(name);
        format!(
            "Added to {name}'s events: {event}\nIt wakes {name} if a watch {name} set matches it. To be sure {name} hears of it, run: ouro msg --to {to} \"<message>\" --why \"<who asked you, and what they said>\""
        )
    } else {
        format!("{name} already has this event, so nothing was added: {event}")
    };
    Ok(Done {
        data: json!({"agent": name, "event": event, "added": added}),
        text,
    })
}

/// The agent an event that names none is for, as every other command picks it.
fn only(used: &Parsed) -> Result<Agent, Failed> {
    match find_bundle_dir(used) {
        Ok(root) => find(Some(&root.to_string_lossy()), "", used),
        Err(Ok(why)) => {
            let names = why.error.and_then(|e| e.valid).unwrap_or_default();
            if names.is_empty() {
                return fail("no-agent", format!("no agents found. {ADD_AGENT}"));
            }
            fail(
                "which-agent",
                format!(
                    "multiple agents found: {}\nRe-run with --agent <name>.",
                    names.join(", ")
                ),
            )
        }
        Err(Err(usage)) => fail("usage", usage.problem),
    }
}

/// `path` from the root, without `.` and `..`, as Node's `path.resolve` gives it: a retry through
/// either program has to make the same line.
fn whole(path: &str) -> String {
    let full = std::path::absolute(path).unwrap_or_else(|_| PathBuf::from(path));
    let mut plain = PathBuf::new();
    for part in full.components() {
        match part {
            Component::CurDir => {}
            Component::ParentDir => drop(plain.pop()),
            part => plain.push(part),
        }
    }
    plain.display().to_string()
}

#[cfg(all(test, unix))]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;
    use crate::patience::eventually;

    /// Longer than any stand-in here takes, so a wait that ends early is a fault.
    const PATIENCE: Duration = Duration::from_secs(120);

    fn stand_in(dir: &Path, script: &str) -> PathBuf {
        let program = dir.join("ouro-v2");
        std::fs::write(&program, format!("#!/bin/sh\n{script}\n")).unwrap();
        std::fs::set_permissions(
            &program,
            std::os::unix::fs::PermissionsExt::from_mode(0o755),
        )
        .unwrap();
        program
    }

    fn says(script: &str) -> Result<String, Failed> {
        let dir = tempfile::tempdir().unwrap();
        let program = stand_in(dir.path(), script);
        let agent = Agent::at(&dir.path().join("ada.ouro"));
        let sent = Message {
            text: "hi".into(),
            ..Message::default()
        };
        send(&program, &agent, &sent, PATIENCE).map(|done| done.text)
    }

    /// Each expected text is what `ouro msg` of the Node program printed for the same turn.
    #[test]
    fn each_way_a_turn_ends_is_said_as_the_node_program_said_it() {
        let ok = |script: &str| says(script).unwrap();
        assert_eq!(ok("echo 'completed: all quiet'"), "all quiet");
        assert_eq!(
            ok("printf 'completed: one\\ntwo: three\\n'; echo kept >&2"),
            "one\ntwo: three"
        );
        assert_eq!(ok("echo 'no status at all'"), "no status at all");
        assert_eq!(
            ok("echo 'completed: '"),
            "ada finished and had nothing to say."
        );
        assert_eq!(
            ok("echo 'awaiting_approval: '"),
            "ada stopped to ask its person before it goes on. See what it wants to do, and how to decide: ouro approvals --agent ada"
        );
        assert_eq!(
            ok("echo 'in_progress: '"),
            "ada has the message and will still answer it, so don't send it again. Read the conversation later: ouro sessions --agent ada --show cli"
        );
        assert_eq!(
            ok("echo 'duplicate: x'"),
            "ada's turn ended early (duplicate).\nx"
        );
        assert_eq!(
            ok("echo 'timed_out: '"),
            "ada's turn ended early (timed_out)."
        );
        let failed = |script: &str| says(script).unwrap_err();
        let because = |text: &str| Failed {
            code: "turn-failed",
            text: format!("No answer from ada.\n{text}"),
        };
        assert_eq!(
            failed("echo half; echo 'it broke' >&2; exit 1"),
            because("half\nit broke")
        );
        assert_eq!(
            failed("exit 3"),
            because("ouro-v2 stopped with exit code 3 and said nothing.")
        );
        assert_eq!(
            failed("kill -9 $$"),
            because("ouro-v2 stopped with exit code 137 and said nothing.")
        );
    }

    #[test]
    fn the_turn_gets_the_message_as_it_was_typed() {
        let dir = tempfile::tempdir().unwrap();
        let program = stand_in(dir.path(), "printf '%s|' \"$@\"");
        let agent = Agent::at(&dir.path().join("ada.ouro"));
        let sent = Message {
            session: Some("trip".into()),
            from: Some("Relay".into()),
            why: vec!["--trust=family".into(), "blue".into()],
            text: "--force\n\nTask: t-1".into(),
        };
        let done = send(&program, &agent, &sent, PATIENCE).unwrap();
        assert_eq!(
            done.text,
            format!(
                "run-turn|--bundle|{}|--session|trip|--message=--force\n\nTask: t-1|--from=Relay|--why=--trust=family\nblue|",
                agent.root.display()
            )
        );
    }

    #[test]
    fn a_turn_that_outlasts_the_wait_goes_on_and_leaves_its_answer_where_it_says() {
        let dir = tempfile::tempdir().unwrap();
        let go = dir.path().join("go");
        let script = format!(
            "while [ ! -e '{}' ]; do sleep 0.05; done; echo 'completed: late'",
            go.display()
        );
        let program = stand_in(dir.path(), &script);
        let agent = Agent::at(&dir.path().join("ada.ouro"));
        let sent = Message {
            text: "hi".into(),
            ..Message::default()
        };
        // The stand-in can't end before `go` is there, so this wait is meant to run out.
        let done = send(&program, &agent, &sent, Duration::from_millis(50)).unwrap();
        let text = done.text;
        let folder = text
            .strip_prefix("Sent. ada is still working on it, so don't send it again. This prints how it ended: cat ")
            .and_then(|rest| {
                rest.strip_suffix("/*\nIf it says awaiting_approval, a person has to decide first: ouro approvals --agent ada")
            })
            .unwrap_or_else(|| panic!("{text}"));
        std::fs::write(go, "").unwrap();
        let out = Path::new(folder).join("out");
        let there = eventually(|| {
            std::fs::read_to_string(&out).is_ok_and(|said| said == "completed: late\n")
        });
        assert!(there);
        std::fs::remove_dir_all(folder).unwrap();
    }
}
