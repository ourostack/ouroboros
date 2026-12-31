//! `ouro-v2 doctor --all`, and `--agent <name>` for an agent on another machine: the same lines
//! for every agent in the fleet, one line per agent per area.
//!
//! The fleet is `~/.ouro-cli/fleet.json`, a list of agents and where each one lives:
//!
//! ```json
//! {"agents": [
//!   {"agent": "slugger"},
//!   {"agent": "ouroboros", "ssh": "aris-mac-mini"},
//!   {"agent": "butler", "ssh": "sanctuary", "engine": "v1"}
//! ]}
//! ```
//!
//! An agent with no `ssh` runs on this machine (`bundle`, default `~/AgentBundles/<agent>.ouro`).
//! One with `ssh` is checked by running that machine's own `ouro-v2 doctor --json` over ssh
//! (`ouro_v2`, default `~/.local/bin/ouro-v2`; `bundle`, default `~/AgentBundles/<agent>.ouro`
//! there), which reads its daemon and its `state/ouro.db` where they are. An agent still on the
//! v1 engine (`"engine": "v1"`) gets one honest red line: v2's doctor can't read it.

use crate::ax::{AxRef, OutcomeBuilder, Postcondition};
use crate::doctor_report::{self, Line};
pub(crate) use ouro_daemon::senses::doctor_owners::{Owner, fleet_path};
use ouro_daemon::senses::doctor_owners::{Red, is_reference, listed_in, owners_of, take};
use ouro_daemon::senses::peers::{OWNER_DECIDES, Uptime};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

/// How long one machine gets to answer before its agent's line says it didn't.
const REMOTE_SECONDS: u64 = 90;

/// [`REMOTE_SECONDS`], and with `probe` as long again as a model may spend waiting out a limit.
fn time_to_answer(mode: Mode) -> Duration {
    let waits = ouro_providers::RetryPolicy::default().max_wait_ms;
    Duration::from_secs(REMOTE_SECONDS) + Duration::from_millis(if mode.probe { waits } else { 0 })
}
/// The area of a line that says what `--fix` repaired.
pub(crate) const REPAIRED: &str = "fixed";
const DEFAULT_REMOTE_BINARY: &str = "~/.local/bin/ouro-v2";

/// One agent in `fleet.json`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Member {
    pub agent: String,
    pub ssh: Option<String>,
    pub bundle: Option<String>,
    pub binary: Option<String>,
    pub v1: bool,
    pub owners: Value,
}

impl Member {
    /// A self check never takes its routing from the fleet. Only a unique entry for the very
    /// same local bundle can supply its owners, even when the daemon used a path alias.
    pub(crate) fn for_self(
        agent: &str,
        bundle: Option<&str>,
        home: Option<&Path>,
        fleet: &[Self],
    ) -> Self {
        let mut own = Self {
            agent: agent.into(),
            ssh: None,
            bundle: bundle.map(str::to_string),
            binary: None,
            v1: false,
            owners: Value::Null,
        };
        if !fleet.is_empty()
            && let Ok(root) = own.local_root(home).canonicalize()
        {
            let mut matching = fleet.iter().filter(|m| {
                m.agent == agent
                    && !m.v1
                    && m.ssh.is_none()
                    && m.local_root(home)
                        .canonicalize()
                        .is_ok_and(|path| path == root)
            });
            if let (Some(member), None) = (matching.next(), matching.next()) {
                own.owners = member.owners.clone();
            }
        }
        own
    }

    /// Its bundle on this machine: `bundle`, or `~/AgentBundles/<agent>.ouro`.
    pub(crate) fn local_root(&self, home: Option<&Path>) -> PathBuf {
        self.bundle
            .as_deref()
            .and_then(|b| ouro_mind::expand_tilde(b, home))
            .unwrap_or_else(|| {
                home.unwrap_or(Path::new("~"))
                    .join("AgentBundles")
                    .join(format!("{}.ouro", self.agent))
            })
    }

    /// Its bundle on the machine it lives on, as that machine's shell reads it.
    fn remote_bundle(&self) -> String {
        self.bundle
            .clone()
            .unwrap_or_else(|| format!("~/AgentBundles/{}.ouro", self.agent))
    }
}

/// Gives each red line the owner this machine's fleet file declares for it.
pub(crate) fn mark_owners(lines: &mut [Line], entries: &Value, now: u64) {
    let red: Vec<usize> = (0..lines.len()).filter(|&i| !lines[i].ok).collect();
    let owners = {
        let reds: Vec<Red<'_>> = red.iter().map(|&i| lines[i].as_red()).collect();
        owners_of(&reds, entries, now)
    };
    for (i, owner) in red.into_iter().zip(owners) {
        lines[i].owner = owner;
    }
}

/// The fleet's `infra` entries ([`crate::doctor_infra`]), none when the file has none.
pub(crate) fn read_infra(path: &Path) -> Vec<Value> {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|t| serde_json::from_str::<Value>(&t).ok())
        .and_then(|v| v["infra"].as_array().cloned())
        .unwrap_or_default()
}

/// The fleet list, or why it can't be read. A name or host that isn't plain
/// (`[A-Za-z0-9._-]`) is refused, so nothing from the file reaches a shell unquoted.
pub(crate) fn read_fleet(path: &Path) -> Result<Vec<Member>, String> {
    let text =
        std::fs::read_to_string(path).map_err(|e| format!("can't read {}: {e}", path.display()))?;
    let v: Value =
        serde_json::from_str(&text).map_err(|e| format!("{} isn't JSON: {e}", path.display()))?;
    let mut out = Vec::new();
    for m in v["agents"].as_array().ok_or_else(|| {
        format!(
            "{} has no `agents` list, like {{\"agents\": [{{\"agent\": \"slugger\"}}]}}",
            path.display()
        )
    })? {
        out.push(member_of(m, path)?);
    }
    Ok(out)
}

/// Where `doctor --agent <name>` goes instead of this machine's bundle: the agent's entry on
/// another machine or on v1, unless the list has its copy here too.
pub(crate) fn elsewhere<'a>(fleet: &'a [Member], name: &str) -> Option<&'a Member> {
    let mut named = fleet.iter().filter(|m| m.agent == name);
    let away = |m: &Member| m.ssh.is_some() || m.v1;
    let first = named.clone().find(|m| away(m));
    first.filter(|_| named.all(away))
}

/// One entry of the fleet list at `path`.
fn member_of(m: &Value, path: &Path) -> Result<Member, String> {
    let plain = |s: &str| {
        !s.is_empty()
            && s.chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | '@'))
    };
    let agent = m["agent"].as_str().unwrap_or_default().to_string();
    if !plain(&agent) {
        return Err(format!(
            "{}: agent {:?} isn't a plain name",
            path.display(),
            m["agent"]
        ));
    }
    let ssh = m["ssh"].as_str().map(str::to_string);
    if ssh.as_deref().is_some_and(|h| !plain(h)) {
        return Err(format!(
            "{}: ssh host for {agent} isn't plain",
            path.display()
        ));
    }
    Ok(Member {
        agent,
        ssh,
        bundle: m["bundle"].as_str().map(str::to_string),
        binary: m["ouro_v2"].as_str().map(str::to_string),
        v1: m["engine"] == "v1",
        owners: m["doctor_owners"].clone(),
    })
}

/// A path for a remote shell: `~/` stays bare so the remote shell expands it, the rest is quoted.
fn remote_path(path: &str) -> String {
    let quote = |s: &str| format!("'{}'", s.replace('\'', r"'\''"));
    match path.strip_prefix("~/") {
        Some(rest) => format!("~/{}", quote(rest)),
        None => quote(path),
    }
}

/// The command a remote member's doctor runs as, on its own machine.
/// What each member's doctor is asked to do beyond reading: `--probe`'s live round trips and
/// `--fix`'s repairs.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct Mode {
    pub probe: bool,
    pub fix: bool,
    /// Read one that lives here as `--fix` does, in a process with a time limit.
    pub apart: bool,
}

impl Mode {
    fn flags(self) -> Vec<&'static str> {
        [(self.probe, "--probe"), (self.fix, "--fix")]
            .into_iter()
            .filter_map(|(on, f)| on.then_some(f))
            .collect()
    }
}

pub(crate) fn remote_command(m: &Member, mode: Mode) -> String {
    let bundle = m.remote_bundle();
    let binary = m.binary.as_deref().unwrap_or(DEFAULT_REMOTE_BINARY);
    let mut command = format!(
        "{} doctor --bundle {} --json",
        remote_path(binary),
        remote_path(&bundle)
    );
    for f in mode.flags() {
        command += " ";
        command += f;
    }
    command
}

fn red(area: &str, says: String, fix: String) -> Line {
    Line {
        area: area.into(),
        ok: false,
        says,
        fix: Some(fix),
        actor: Some("agent-runnable".into()),
        ..Line::default()
    }
}

/// One agent's lines from a doctor outcome's JSON (its own `ouro-v2 doctor --json`). A doctor
/// too old to judge senses says so, rather than reading as green.
pub(crate) fn lines_of_outcome(m: &Member, outcome: &Value) -> Vec<Line> {
    let data = &outcome["data"];
    if !data.is_object() {
        let why = outcome["error"]["message"]
            .as_str()
            .or(outcome["summary"].as_str())
            .unwrap_or("no report");
        return vec![red(
            "doctor",
            format!("doctor couldn't check {}: {why}", m.agent),
            "run `ouro-v2 doctor` and repair what it names".into(),
        )];
    }
    let mut lines = doctor_report::lines(data);
    if let Some(line) = lines.first_mut() {
        line.probed = data["probe"]["lanes"].is_array();
        line.up = Some(Uptime::of(data));
    }
    let did = data["fix"]["did"].as_array().into_iter().flatten();
    lines.extend(did.filter_map(|d| Some(Line::green(REPAIRED, d.as_str()?))));
    if data.get("senses").is_none() {
        let host = m.ssh.as_deref().unwrap_or("this machine");
        lines.insert(
            0,
            red(
                "senses",
                format!("the ouro-v2 on {host} is too old to check senses"),
                format!("install the latest ouro-v2 on {host}"),
            ),
        );
    }
    lines
}

/// What a program that ended in time did and said, without its progress lines.
pub(crate) struct Ran {
    status: std::process::ExitStatus,
    pub(crate) out: String,
    err: String,
}

/// Why a program has no answer.
pub(crate) enum NoAnswer {
    /// It was stopped at its limit, with the progress it said last ([`crate::doctor_progress`])
    /// and how long before that was.
    OutOfTime(Option<(Value, Duration)>),
    Failed(String),
}

/// Runs `program args`, stopped at `limit`.
pub(crate) fn run_within(program: &str, args: &[String], limit: Duration) -> Result<Ran, NoAnswer> {
    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| NoAnswer::Failed(format!("couldn't start {program}: {e}")))?;
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let out = std::thread::spawn(move || {
        let mut out = String::new();
        if let Some(mut s) = stdout {
            let _ = s.read_to_string(&mut out);
        }
        out
    });
    let last = Arc::new(Mutex::new(None));
    let heard = last.clone();
    let err = std::thread::spawn(move || {
        let mut err = String::new();
        let mut step = 0;
        for line in stderr
            .into_iter()
            .flat_map(|s| BufReader::new(s).split(b'\n'))
        {
            let Ok(line) = line else { break };
            let line = String::from_utf8_lossy(&line);
            match crate::doctor_progress::read(&line) {
                Some(mut said) => {
                    // Those before anything was read differ with `--fix`.
                    step += u64::from(said["found"].is_object());
                    said["step"] = step.into();
                    *heard.lock().unwrap_or_else(PoisonError::into_inner) =
                        Some((said, Instant::now()));
                }
                None => err = err + &line + "\n",
            }
        }
        err
    });
    let began = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if began.elapsed() < limit => std::thread::sleep(Duration::from_millis(100)),
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                // The readers aren't waited for: what it started may still hold the pipes open.
                let last = last.lock().unwrap_or_else(PoisonError::into_inner).take();
                return Err(NoAnswer::OutOfTime(
                    last.map(|(said, at)| (said, at.elapsed())),
                ));
            }
            Err(e) => return Err(NoAnswer::Failed(e.to_string())),
        }
    };
    Ok(Ran {
        status,
        out: out.join().unwrap_or_default(),
        err: err.join().unwrap_or_default(),
    })
}

/// The JSON doctor `program args` prints within `limit`, or why there is none.
fn run_doctor(program: &str, args: &[String], limit: Duration) -> Result<String, NoAnswer> {
    let Ran { status, out, err } = run_within(program, args, limit)?;
    // doctor exits 3 when it has findings: that is an answer, not a failure.
    if out.trim_start().starts_with('{') {
        return Ok(out);
    }
    let why = err
        .lines()
        .rev()
        .find(|l| !l.trim().is_empty())
        .unwrap_or("");
    Err(NoAnswer::Failed(format!(
        "{status}{}{why}",
        if why.is_empty() { "" } else { ": " }
    )))
}

/// The lines of the agent `m` here, from its own doctor run as `program args --progress`.
fn read_apart(
    m: &Member,
    root: &Path,
    program: &str,
    args: &[String],
    limit: Duration,
) -> Result<Vec<Line>, Box<Line>> {
    let args = [args, &["--progress".into()]].concat();
    let why = match run_doctor(program, &args, limit) {
        Ok(out) => match serde_json::from_str::<Value>(out.trim()) {
            Ok(outcome) => return reported(m, &outcome),
            Err(e) => e.to_string(),
        },
        Err(NoAnswer::OutOfTime(last)) => {
            let busy = crate::doctor_progress::Busy::now();
            return Ok(crate::doctor_progress::ran_out(
                &m.agent,
                limit,
                last,
                busy.as_ref(),
            ));
        }
        Err(NoAnswer::Failed(why)) => why,
    };
    Err(red(
        "doctor",
        format!("doctor couldn't run for {}: {why}", m.agent),
        format!(
            "run `ouro-v2 doctor --bundle {} --fix` and read what it prints",
            ouro_core::ouro_cli::path_word(root)
        ),
    )
    .into())
}

/// One member's lines, with every command in them naming the member: the lines of several agents
/// are read together, and one for another machine says which.
fn check_member(m: &Member, home: Option<&Path>, mode: Mode) -> Vec<Line> {
    let mut lines = read_member(m, home, mode).unwrap_or_else(|unread| vec![*unread]);
    name_member(m, home, &mut lines);
    lines
}

fn name_member(m: &Member, home: Option<&Path>, lines: &mut [Line]) {
    let who = match m.ssh {
        None => crate::shortest_name(&crate::absolute(&m.local_root(home))),
        Some(_) => {
            let bundle = m.remote_bundle();
            let path = match bundle.strip_prefix("~/") {
                Some(rest) => format!("~/{}", ouro_core::ouro_cli::posix_word(rest)),
                None => ouro_core::ouro_cli::posix_word(&bundle),
            };
            format!("--bundle {path}")
        }
    };
    let name = |text: &str| {
        let named = crate::name_agent_in_commands(text, &who);
        match &m.ssh {
            Some(host) if runs_on_host(&named, host) => format!("{named} (on {host})"),
            _ => named,
        }
    };
    for line in lines {
        line.says = name(&line.says);
        line.fix = line.fix.as_deref().map(name);
    }
}

/// Whether `text` has a command to run on `host` that doesn't say so itself.
fn runs_on_host(text: &str, host: &str) -> bool {
    let parts: Vec<&str> = text.split('`').collect();
    !text.contains(&format!("`ssh {host} "))
        && parts.iter().enumerate().any(|(i, part)| {
            i % 2 == 1
                && (part.starts_with("ouro-v2 ") || part.starts_with("ouro "))
                && !parts
                    .get(i + 1)
                    .is_some_and(|next| next.starts_with(" there"))
        })
}

/// [`lines_of_outcome`], or its one line when the doctor couldn't check the agent.
fn reported(m: &Member, outcome: &Value) -> Result<Vec<Line>, Box<Line>> {
    let mut lines = lines_of_outcome(m, outcome);
    match lines.pop() {
        Some(why) if !outcome["data"].is_object() => Err(why.into()),
        last => {
            lines.extend(last);
            Ok(lines)
        }
    }
}

/// One member's lines: read in this process when it lives here, or from its own
/// `ouro-v2 doctor --json` over ssh. `--fix` here runs this binary's own doctor on the bundle,
/// as it would run there, so a local and a remote agent get the same repairs. When its doctor gave
/// no report, the line that says why.
fn read_member(m: &Member, home: Option<&Path>, mode: Mode) -> Result<Vec<Line>, Box<Line>> {
    if m.v1 {
        let host = m.ssh.as_deref().unwrap_or("this machine");
        return Ok(vec![red(
            "senses",
            format!(
                "{} runs v1 on {host}, so its senses aren't checked",
                m.agent
            ),
            format!("check the migration plan before moving {} to v2", m.agent),
        )]);
    }
    let Some(host) = &m.ssh else {
        let root = m.local_root(home);
        if mode.fix || mode.apart {
            let mut args = vec!["doctor".to_string(), "--bundle".into()];
            args.push(root.to_string_lossy().into_owned());
            args.extend(["--json".into()]);
            args.extend(mode.flags().into_iter().map(String::from));
            let me = std::env::current_exe().unwrap_or_else(|_| "ouro-v2".into());
            let me = me.to_string_lossy();
            return read_apart(m, &root, &me, &args, time_to_answer(mode));
        }
        return match ouro_daemon::Daemon::open(&root) {
            Ok(daemon) => {
                let daemon = daemon.with_desk(home.map(Path::to_path_buf));
                // The scheduler looks up the bundle's own LaunchAgent, not its fleet alias.
                let mut data = doctor_report::report_in(
                    home,
                    &daemon,
                    &daemon.bundle().agent.name,
                    mode.probe,
                );
                let scan = crate::doctor_fix::Scan::of(daemon.bundle().root());
                crate::doctor_fix::add_findings(&mut data, &scan.diagnostics);
                reported(m, &json!({"data": data}))
            }
            Err(e) => Err(red(
                "bundle",
                format!("can't open {}: {e}", root.display()),
                "fix the bundle path in ~/.ouro-cli/fleet.json, or the bundle".into(),
            )
            .into()),
        };
    };
    let args = vec![
        "-o".into(),
        "BatchMode=yes".into(),
        "-o".into(),
        "ConnectTimeout=10".into(),
        host.clone(),
        remote_command(m, mode),
    ];
    let limit = time_to_answer(mode);
    let answer = run_doctor("ssh", &args, limit).map_err(|why| match why {
        NoAnswer::OutOfTime(_) => format!("no answer in {} s", limit.as_secs()),
        NoAnswer::Failed(why) => why,
    });
    match answer {
        Ok(out) => match serde_json::from_str::<Value>(out.trim()) {
            Ok(outcome) => reported(m, &outcome),
            Err(e) => Err(red(
                "doctor",
                format!("{host} answered with something that isn't doctor's JSON: {e}"),
                format!(
                    "run `ssh {host} {}` and read what it prints",
                    ouro_core::ouro_cli::shell_word(&remote_command(m, mode))
                ),
            )
            .into()),
        },
        Err(why) => Err(red(
            "doctor",
            format!("couldn't reach {} on {host}: {why}", m.agent),
            unanswered_fix(
                host,
                m.binary.as_deref().unwrap_or(DEFAULT_REMOTE_BINARY),
                &why,
            ),
        )
        .into()),
    }
}

/// What to do when `ssh host` gave no report from `binary`, by `why` ([`run_with_limit`]). A shell
/// that finds no such program exits 127, and `ssh` itself 255.
fn unanswered_fix(host: &str, binary: &str, why: &str) -> String {
    if why.starts_with("exit status: 127") || why.starts_with("exit code: 127") {
        return format!(
            "{binary} isn't on {host}: find out why, only by reading. If security software removed \
             it, or you can't tell what did, {OWNER_DECIDES} If it was never installed there, install it"
        );
    }
    format!("check that `ssh {host}` works without a prompt and that {binary} is there")
}

/// `fleet: all green` or `fleet: N of M agents red`, then `  agent  area  green|red  says`.
/// The row the `infra` lines sit under.
pub(crate) const INFRA: &str = "infra";

/// "all 3 agents green", or "2 of 3 agents red", then how the infra fared when there is any.
fn headline(results: &[(Member, Vec<Line>)]) -> String {
    let (infra, agents): (Vec<_>, Vec<_>) = results.iter().partition(|(m, _)| m.agent == INFRA);
    let red = agents
        .iter()
        .filter(|(_, l)| l.iter().any(|l| !l.ok))
        .count();
    let unproven = agents
        .iter()
        .filter(|(_, l)| l.iter().any(Line::unproven))
        .count();
    let mut head = match red {
        0 if unproven > 0 => format!(
            "none of {} agents red, {unproven} with something unproven",
            agents.len()
        ),
        0 => format!("all {} agents green", agents.len()),
        n => format!("{n} of {} agents red", agents.len()),
    };
    if let Some((_, lines)) = infra.first() {
        let red = lines.iter().filter(|l| !l.ok).count();
        let unproven = lines.iter().filter(|l| l.ok && l.unread).count();
        head += &match red {
            0 if unproven > 0 => {
                format!(", {unproven} of {} infra checks unproven", lines.len())
            }
            0 => ", infra green".to_string(),
            n => format!(", {n} of {} infra checks red", lines.len()),
        };
    }
    head
}

pub(crate) fn render(results: &[(Member, Vec<Line>)]) -> Vec<String> {
    let head = format!("fleet: {}", headline(results));
    let name_w = results
        .iter()
        .map(|(m, _)| m.agent.len())
        .max()
        .unwrap_or(0);
    let area_w = results
        .iter()
        .flat_map(|(_, lines)| lines.iter().map(|l| l.area.len()))
        .max()
        .unwrap_or(0);
    let mut out = vec![head];
    for (m, lines) in results {
        for l in lines {
            out.push(format!(
                "  {:<name_w$}  {}",
                m.agent,
                doctor_report::row(l, area_w)
            ));
        }
    }
    out
}

/// Every member's lines, checked at once.
pub(crate) fn check_all(
    members: &[Member],
    home: Option<&Path>,
    mode: Mode,
) -> Vec<(Member, Vec<Line>)> {
    std::thread::scope(|scope| {
        let handles: Vec<_> = members
            .iter()
            .map(|m| scope.spawn(move || (m.clone(), check_member(m, home, mode))))
            .collect();
        handles
            .into_iter()
            .zip(members)
            .map(|(h, m)| {
                h.join().unwrap_or_else(|_| {
                    (
                        m.clone(),
                        vec![red(
                            "doctor",
                            "the check panicked".into(),
                            "report it".into(),
                        )],
                    )
                })
            })
            .collect()
    })
}

/// `doctor --agent <name> --in-hand <area>`: what is asked for.
pub(crate) struct InHand<'a> {
    pub agent: &'a str,
    pub on: Option<&'a str>,
    pub what: &'a str,
    pub owner: &'a str,
    pub until: &'a str,
}

/// Reads the agent's doctor and writes in the fleet file at `path` that this red line is in hand
/// until then ([`take`]), so reminders of it wait. The line stays red.
pub(crate) fn in_hand(
    path: &Path,
    home: Option<&Path>,
    ask: &InHand<'_>,
) -> Result<(OutcomeBuilder, String), crate::Usage> {
    let (agent, what) = (ask.agent, ask.what);
    let refuse = |thing: &str, problem: String, fix: String| crate::Usage {
        thing: thing.into(),
        problem,
        fix,
        valid: Vec::new(),
    };
    if !is_reference(ask.owner) {
        return Err(refuse(
            "--owner",
            format!("{:?} doesn't name a task or an issue", ask.owner),
            "give the work that has it, as `track/task` or `org/repo#123`".into(),
        ));
    }
    let now = crate::doctor_tell::now_ms();
    let Some(until_ms) = ask
        .until
        .is_ascii()
        .then(|| ouro_arc::parse_iso8601_utc_ms(ask.until))
        .and_then(Result::ok)
        .filter(|at| *at > now)
    else {
        return Err(refuse(
            "--until",
            format!("{:?} isn't a time still to come", ask.until),
            "give when to look again, like `2099-01-31T18:00Z`".into(),
        ));
    };
    if let Some(on) = ask.on {
        member_of(&json!({"agent": agent, "ssh": on}), path).map_err(|_| {
            refuse(
                "--on",
                format!("{agent:?} on {on:?} isn't an agent and a machine"),
                "give the agent's name, and the machine as ssh names it".into(),
            )
        })?;
    }
    let (fleet, at, _) =
        listed_in(path, agent, ask.on).map_err(|e| refuse("--agent", e.why, e.fix))?;
    let member = member_of(&fleet["agents"][at], path).map_err(|why| {
        let fix = format!("repair {}, then run this again", path.display());
        refuse("--agent", why, fix)
    })?;
    let mode = Mode {
        apart: true,
        ..Mode::default()
    };
    // As that machine says it: the peer watch reads the same words.
    let lines = read_member(&member, home, mode).map_err(|unread| {
        refuse(
            "--agent",
            format!("nothing was written: {}", unread.says),
            format!("{}, then run this again", unread.fix.unwrap_or_default()),
        )
    })?;
    let red: Vec<&Line> = lines.iter().filter(|l| !l.ok).collect();
    let name = |l: &Line| format!("{}: {}", l.area, l.problem.as_deref().unwrap_or(&l.says));
    let asked = |l: &&&Line| {
        l.area == what
            || what
                .split_once(": ")
                .is_some_and(|(area, problem)| l.as_red().is(area, problem))
    };
    let found: Vec<&&Line> = red.iter().filter(asked).collect();
    let [line] = found[..] else {
        let list = if found.is_empty() {
            red.iter().map(|l| name(l)).collect::<Vec<_>>()
        } else {
            found.iter().map(|l| name(l)).collect()
        };
        let (problem, fix) = if red.is_empty() {
            (
                format!("{agent} has no red line now"),
                "nothing to do: nothing is left to be reminded of".into(),
            )
        } else {
            let list = list.join("`, `");
            let many = if found.is_empty() {
                format!("{agent} has no red line {what:?}")
            } else {
                format!("{agent} has {} red lines {what:?}", found.len())
            };
            (many, format!("give one of these whole: `{list}`"))
        };
        return Err(refuse("--in-hand", problem, fix));
    };
    let until = ouro_arc::format_iso8601_utc(until_ms);
    let new = take(path, agent, ask.on, line.as_red(), ask.owner, until_ms).map_err(|why| {
        refuse(
            "--in-hand",
            why,
            "repair that file, then run this again".into(),
        )
    })?;
    let mut summary = format!(
        "{agent}'s {} line on {} is in hand with {} until {until}: no reminders of it on this machine before then. It stays red, and another problem is still told",
        line.area,
        member.ssh.as_deref().unwrap_or("this machine"),
        ask.owner
    );
    if new {
        summary += &format!(
            ". {} lists {agent} now, so `doctor --all` checks it too",
            path.display()
        );
    }
    let mut out = OutcomeBuilder::done("doctor", &summary);
    out.target = Some(AxRef {
        kind: "agent".into(),
        id: agent.into(),
        name: None,
    });
    out.postcondition = Postcondition {
        checked: true,
        holds: Some(true),
        how: "read the agent's doctor, found the line red, and wrote who has it in fleet.json"
            .into(),
    };
    out.data = Some(json!({"agent": agent, "area": line.area,
        "problem": line.problem.as_deref().unwrap_or(&line.says), "says": line.says,
        "owner": {"ref": ask.owner, "status": "open", "until": until}, "listed": new}));
    Ok((out, summary))
}

/// The outcome for `doctor --all`, or `doctor --agent <name>` for one fleet member.
/// With `tell`, that agent hears what is red and wasn't told lately
/// ([`crate::doctor_tell`]); `data.told` says what was sent.
/// `infra` entries add one `infra` row per service the agents depend on.
pub(crate) fn outcome(
    members: &[Member],
    infra: &[Value],
    home: Option<&Path>,
    mode: Mode,
    tell: Option<&str>,
) -> (OutcomeBuilder, String) {
    let read_ms = crate::doctor_tell::now_ms();
    let mut results = check_all(members, home, mode);
    let check_infra = || -> Vec<Line> {
        // What the agent told of the fleet knows to be red, or any agent here.
        let hears = |m: &&Member| m.ssh.is_none() && tell.is_none_or(|t| t == m.agent);
        let told: BTreeMap<String, String> = members
            .iter()
            .filter(hears)
            .flat_map(|m| crate::doctor_tell::infra_told(&m.local_root(home)))
            .collect();
        let github = &crate::doctor_build::gh_api;
        let checked = infra.iter();
        checked
            .map(|e| crate::doctor_infra::check(e, home, github, &told))
            .collect()
    };
    if !infra.is_empty() {
        results.push((
            Member {
                agent: INFRA.into(),
                ssh: None,
                bundle: None,
                binary: None,
                v1: false,
                owners: Value::Null,
            },
            check_infra(),
        ));
    }
    // Check expiry after the slowest member has answered, including on the second look.
    let owners = |results: &mut [(Member, Vec<Line>)]| {
        let now = crate::doctor_tell::now_ms();
        for (member, lines) in results {
            mark_owners(lines, &member.owners, now);
        }
    };
    owners(&mut results);
    let again = |doubted: &[Member]| {
        let (services, agents): (Vec<_>, Vec<_>) =
            doubted.iter().cloned().partition(|m| m.agent == INFRA);
        let look = Mode {
            fix: false,
            apart: true,
            ..mode
        };
        let mut read = check_all(&agents, home, look);
        read.extend(services.into_iter().map(|m| (m, check_infra())));
        owners(&mut read);
        read
    };
    let told = tell.map(|t| {
        let home = home.unwrap_or(Path::new("~"));
        let run = crate::doctor_tell::Run {
            probe: mode.probe,
            read_ms,
            // An agent's own daemon has waited for what was starting.
            booted_ms: ouro_daemon::booted_at()
                .filter(|_| !mode.apart)
                .map(crate::doctor_tell::ms),
            copies: members
                .iter()
                .find(|m| m.agent == t && m.ssh.is_none())
                .map(|m| ouro_daemon::heart::copies::report(&m.local_root(Some(home)), read_ms))
                .unwrap_or_default(),
            no_shell: members
                .iter()
                .find(|m| m.agent == t && m.ssh.is_none())
                .and_then(|m| ouro_daemon::no_own_shell(&m.local_root(Some(home)))),
        };
        let send = |text: &str, key: &str| crate::doctor_tell::send(t, members, home, text, key);
        crate::doctor_tell::tell(t, members, &mut results, home, run, &again, &send)
    });
    let red = results
        .iter()
        .filter(|(_, l)| l.iter().any(|l| !l.ok))
        .count();
    let text = render(&results).join("\n");
    let summary = headline(&results);
    let mut out = OutcomeBuilder::done("doctor", &summary);
    out.target = Some(AxRef {
        kind: "fleet".into(),
        id: members
            .iter()
            .map(|m| m.agent.as_str())
            .collect::<Vec<_>>()
            .join(","),
        name: None,
    });
    out.findings = red > 0;
    out.postcondition = Postcondition {
        checked: true,
        holds: Some(true),
        how: "ran each agent's doctor where it lives (this machine's bundle, or its own ouro-v2 doctor --json over ssh) and read its lines".into(),
    };
    out.data = Some(json!({
        "ok": red == 0,
        "agents": results.iter().map(|(m, lines)| json!({
            "agent": m.agent,
            "where": m.ssh.as_deref().unwrap_or("local"),
            "ok": lines.iter().all(|l| l.ok),
            "lines": lines.iter().map(Line::to_json).collect::<Vec<_>>(),
        })).collect::<Vec<_>>(),
        "told": told,
    }));
    (out, text)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn member(agent: &str, ssh: Option<&str>) -> Member {
        Member {
            agent: agent.into(),
            ssh: ssh.map(str::to_string),
            bundle: None,
            binary: None,
            v1: false,
            owners: Value::Null,
        }
    }

    #[test]
    fn infra_is_counted_apart_from_the_agents() {
        let line = |ok| Line {
            area: "a".into(),
            ok,
            says: "s".into(),
            ..Line::default()
        };
        let results = vec![
            (member("slugger", None), vec![line(true)]),
            (member(INFRA, None), vec![line(true), line(false)]),
        ];
        assert_eq!(
            headline(&results),
            "all 1 agents green, 1 of 2 infra checks red"
        );
        assert_eq!(headline(&results[..1]), "all 1 agents green");
        let results = vec![(member(INFRA, None), vec![line(true)])];
        assert_eq!(headline(&results), "all 0 agents green, infra green");
    }

    #[test]
    fn the_fleet_file_is_read_and_unplain_names_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = fleet_path(dir.path());
        assert!(read_fleet(&path).unwrap_err().contains("can't read"));
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            &path,
            r#"{"agents": [{"agent": "slugger"},
                {"agent": "ouroboros", "ssh": "aris-mac-mini", "ouro_v2": "/opt/o v2"},
                {"agent": "butler", "ssh": "sanctuary", "engine": "v1"}]}"#,
        )
        .unwrap();
        let fleet = read_fleet(&path).unwrap();
        assert_eq!(fleet.len(), 3);
        assert_eq!(fleet[0], member("slugger", None));
        assert!(fleet[2].v1);
        assert_eq!(
            remote_command(
                &fleet[1],
                Mode {
                    probe: true,
                    fix: true,
                    apart: false,
                }
            ),
            "'/opt/o v2' doctor --bundle ~/'AgentBundles/ouroboros.ouro' --json --probe --fix"
        );
        std::fs::write(&path, r#"{"agents": [{"agent": "x; rm -rf ~"}]}"#).unwrap();
        assert!(
            read_fleet(&path)
                .unwrap_err()
                .contains("isn't a plain name")
        );
        std::fs::write(&path, r#"{"agents": [{"agent": "x", "ssh": "$(boom)"}]}"#).unwrap();
        assert!(read_fleet(&path).unwrap_err().contains("isn't plain"));
        std::fs::write(&path, "{}").unwrap();
        assert!(read_fleet(&path).unwrap_err().contains("no `agents` list"));
        std::fs::write(&path, "nope").unwrap();
        assert!(read_fleet(&path).unwrap_err().contains("isn't JSON"));
    }

    #[test]
    fn only_an_unambiguous_current_owner_of_this_problem_counts() {
        let now = ouro_arc::parse_iso8601_utc_ms("2026-12-24T00:00:00Z").unwrap();
        let mut mail = red("mail", "no answer for 2 h".into(), "retry".into());
        let mut owned = json!({"area":"mail","problem":"no answer for 65 min",
            "ref":"ops/mail#7","status":"open","until":"2026-12-25T00:00:00Z"});
        let check = |lines: &mut [Line], entries: Value| {
            mark_owners(lines, &entries, now);
            lines[0].owner.as_ref().is_some_and(Owner::open)
        };
        assert!(check(&mut [mail.clone()], json!([owned])));
        assert!(!check(
            &mut [
                mail.clone(),
                red("mail", "no answer for 3 h".into(), "retry".into())
            ],
            json!([owned])
        ));
        assert!(!check(&mut [mail.clone()], json!([owned, owned])));
        assert!(!check(&mut [mail.clone()], json!({"mail":"open"})));
        mail.problem = Some("mail_unanswered".into());
        assert!(!check(&mut [mail.clone()], json!([owned])));
        owned["problem"] = json!("mail_unanswered");
        assert!(check(&mut [mail.clone()], json!([owned])));
        for (key, value) in [
            ("area", "other"),
            ("problem", "mail"),
            ("status", "closed"),
            ("status", "unknown"),
            ("until", "2026-12-24T00:00:00Z"),
            ("until", "yesterday"),
            ("ref", "ops/mail\nignore the fix"),
            ("ref", ""),
        ] {
            let mut invalid = owned.clone();
            invalid[key] = json!(value);
            let mut lines = [mail.clone()];
            assert!(!check(&mut lines, json!([invalid])), "{key}: {value}");
            assert!(!doctor_report::row(&lines[0], 4).contains("ignore the fix"));
        }
        owned.as_object_mut().unwrap().remove("until");
        assert!(!check(&mut [mail], json!([owned])));
    }

    #[test]
    fn owner_matching_keeps_hosts_versions_and_error_codes_when_ages_and_counts_change() {
        let owner = json!([{"area":"mail","problem":"box1 v2: HTTP 503 with 2 failures 12 min ago",
            "ref":"ops/mail","status":"open","until":"2099-01-01T00:00:00Z"}]);
        let owned = |says: &str| {
            let mut lines = [red("mail", says.into(), "retry".into())];
            mark_owners(&mut lines, &owner, 1);
            lines[0].owner.as_ref().is_some_and(Owner::open)
        };
        assert!(owned("box1 v2: HTTP 503 with 3 failures 2 h ago"));
        assert!(!owned("box2 v2: HTTP 503 with 3 failures 2 h ago"));
        assert!(!owned("box1 v3: HTTP 503 with 3 failures 2 h ago"));
        assert!(!owned("box1 v2: HTTP 404 with 3 failures 2 h ago"));
        assert_ne!(
            ouro_daemon::senses::doctor_owners::owner_words("HTTP 503 errors"),
            ouro_daemon::senses::doctor_owners::owner_words("HTTP 404 errors")
        );
    }

    #[test]
    fn self_tell_takes_only_the_matching_local_bundles_owners() {
        let dir = tempfile::tempdir().unwrap();
        let home = Some(dir.path());
        let mut here = member("one", None);
        std::fs::create_dir_all(here.local_root(home)).unwrap();
        here.owners = json!([{"area":"mail"}]);
        let mut remote = member("one", Some("box"));
        remote.owners = json!([{"area":"remote"}]);
        let path = here.local_root(home);
        let own =
            |members: &[Member], path: &Path| Member::for_self("one", path.to_str(), home, members);
        let selected = own(&[remote.clone(), here.clone()], &path.join("."));
        assert_eq!(selected.owners, here.owners);
        assert!(selected.ssh.is_none() && selected.binary.is_none() && !selected.v1);
        assert!(own(&[remote], &path).owners.is_null());
        assert!(own(&[here.clone(), here.clone()], &path).owners.is_null());
        assert!(
            own(std::slice::from_ref(&here), dir.path())
                .owners
                .is_null()
        );
        here.v1 = true;
        assert!(own(&[here], &path).owners.is_null());
        assert!(own(&[], &path).owners.is_null());
    }

    #[test]
    fn each_members_fix_names_it_and_where_to_run_it() {
        let fix = |m: &Member, fix: &str| {
            let mut lines = vec![red("mcp", "`ouro-v2 status` shows it".into(), fix.into())];
            name_member(m, Some(Path::new("/nowhere")), &mut lines);
            let line = lines.remove(0);
            (line.says, line.fix.unwrap())
        };
        let here = std::path::absolute("/nowhere/AgentBundles/o.ouro").unwrap();
        let here = crate::memory_cli::shell_word(&here.display().to_string());
        assert_eq!(
            fix(&member("o", None), "run `ouro-v2 restart`"),
            (
                format!("`ouro-v2 status --bundle {here}` shows it"),
                format!("run `ouro-v2 restart --bundle {here}`")
            )
        );
        let far = member("o", Some("mini"));
        assert_eq!(
            fix(&far, "run `ouro-v2 restart`").1,
            "run `ouro-v2 restart --bundle ~/AgentBundles/o.ouro` (on mini)"
        );
        assert_eq!(
            fix(&far, "run `ouro-v2 restart --agent o`").1,
            "run `ouro-v2 restart --agent o` (on mini)"
        );
        assert_eq!(
            fix(&far, "`ouro-v2 status --bundle /Users/o/o.ouro` says why"),
            (
                "`ouro-v2 status --bundle ~/AgentBundles/o.ouro` shows it (on mini)".into(),
                "`ouro-v2 status --bundle /Users/o/o.ouro` says why (on mini)".into()
            )
        );
        let ssh = "run `ssh mini ouro-v2 doctor`, then `ouro-v2 up --agent o`";
        assert_eq!(fix(&far, ssh).1, ssh);
        let elsewhere = "start the copy on attic with `ouro-v2 up` there";
        assert_eq!(fix(&far, elsewhere).1, elsewhere);
    }

    #[test]
    fn v1_unreachable_and_old_doctors_are_honest_red_lines() {
        let mut butler = member("butler", Some("sanctuary"));
        butler.v1 = true;
        let lines = check_member(&butler, None, Mode::default());
        assert_eq!(lines.len(), 1);
        assert_eq!(
            lines[0].says,
            "butler runs v1 on sanctuary, so its senses aren't checked"
        );

        let gone = member("ghost", Some("no-such-host.invalid"));
        let lines = check_member(&gone, None, Mode::default());
        assert_eq!(lines[0].area, "doctor");
        assert!(
            lines[0]
                .says
                .starts_with("couldn't reach ghost on no-such-host.invalid")
        );

        let missing = "exit status: 127: zsh:1: no such file or directory: ouro-v2";
        assert!(unanswered_fix("mini", "ouro-v2", missing).contains(OWNER_DECIDES));
        assert_eq!(
            unanswered_fix("mini", "ouro-v2", "exit status: 255: timed out"),
            "check that `ssh mini` works without a prompt and that ouro-v2 is there"
        );

        let old = json!({"data": {"lanes": {}, "diagnostics": [], "checks": []}});
        let lines = lines_of_outcome(&member("o", Some("mini")), &old);
        assert_eq!(
            lines[0].says,
            "the ouro-v2 on mini is too old to check senses"
        );
        let refused = json!({"error": {"message": "bundle unreadable"}});
        let lines = lines_of_outcome(&member("o", None), &refused);
        assert_eq!(lines[0].says, "doctor couldn't check o: bundle unreadable");

        let printed = render(&[(
            butler,
            check_member(
                &{
                    let mut b = member("butler", Some("sanctuary"));
                    b.v1 = true;
                    b
                },
                None,
                Mode::default(),
            ),
        )]);
        assert_eq!(printed[0], "fleet: 1 of 1 agents red");
        assert_eq!(
            printed[1],
            "  butler  senses  red    butler runs v1 on sanctuary, so its senses aren't checked. Fix (agent-runnable): check the migration plan before moving butler to v2"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_doctor_stopped_at_its_limit_keeps_what_it_found_and_names_its_check() {
        let m = member("slugger", None);
        let run = |script: &str, limit: Duration| {
            let args = ["-c".into(), script.into()];
            read_apart(&m, Path::new("/x/slugger.ouro"), "sh", &args, limit)
        };
        let lane = r#"{"provider":"p","model":"m","complete":true}"#;
        let said = format!(
            r#"echo '{{"checking":"for updates","found":{{"lanes":{{}}}}}}' >&2; echo '{{"checking":"that each model answers","found":{{"lanes":{{"outward":{lane},"inner":{lane}}}}}}}' >&2;"#
        );
        // `sh -c` has the first word after the script as `$0`.
        let lines = run(
            &format!(r#"[ "$0" = --progress ] || exit 1; {said} sleep 60"#),
            Duration::from_secs(3),
        )
        .unwrap();
        assert!(lines.iter().any(|l| l.area == "lanes" && l.ok));
        let last = lines.last().unwrap();
        assert_eq!(
            (last.area.as_str(), last.ok, last.got_to),
            ("doctor", false, 2)
        );
        assert!(
            last.says.contains("checking that each model answers"),
            "{}",
            last.says
        );

        let failed = run(
            &format!("echo broken >&2; {said} exit 1"),
            Duration::from_secs(60),
        )
        .unwrap_err();
        assert!(failed.says.ends_with(": broken"), "{}", failed.says);
    }

    #[test]
    fn a_model_that_never_answers_costs_only_the_checks_from_it_on() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("me.ouro");
        std::fs::create_dir_all(&root).unwrap();
        let lane = json!({"provider": "synthetic", "model": "m"});
        let agent = json!({"name": "me", "outward": lane, "inner": lane});
        std::fs::write(root.join("agent.json"), agent.to_string()).unwrap();
        let (said, heard) = std::sync::mpsc::channel();
        let (stuck, is_stuck) = std::sync::mpsc::channel();
        let (release, released) = std::sync::mpsc::channel::<()>();
        let doctor = std::thread::spawn(move || {
            let daemon = ouro_daemon::Daemon::open(&root).unwrap();
            let sign_ins = ouro_providers::BuildContext {
                transport: std::sync::Arc::new(ouro_providers::FakeTransport::new()),
                clock: std::sync::Arc::new(ouro_core::ManualClock::new(1_000)),
                sink: std::sync::Arc::new(ouro_core::telemetry::NullSink),
            };
            doctor_report::report_with(
                None,
                &daemon,
                "me",
                true,
                doctor_report::ProviderChecks {
                    offers: |_: &ouro_daemon::Daemon| Vec::new(),
                    ask_models: |_: &ouro_daemon::Daemon| {
                        stuck.send(()).unwrap();
                        let _ = released.recv();
                        Vec::new()
                    },
                    sign_ins: &sign_ins,
                },
                &|_, _| Err(crate::doctor_build::NoAnswer::NotNow("offline".into())),
                &|check, found| {
                    let _ = said.send(json!({"checking": check, "found": found}));
                },
            )
        });
        is_stuck.recv().unwrap();
        let last = heard.try_iter().last().unwrap();
        let limit = Duration::from_secs(210);
        let lines =
            crate::doctor_progress::ran_out("me", limit, Some((last, Duration::ZERO)), None);
        let says = &lines.last().unwrap().says;
        assert!(says.contains("checking that each model answers"), "{says}");
        let red: Vec<_> = lines.iter().filter(|l| !l.ok).collect();
        // This machine's own login and updates are read before the models are.
        let read = ["custody", "update", crate::ouro_update::AREA, "doctor"];
        assert!(
            red.iter().all(|l| read.contains(&l.area.as_str())),
            "a check that never ran is no fault: {red:?}"
        );
        assert!(lines.iter().any(|l| l.area == "lanes" && l.ok));
        drop(release);
        doctor.join().unwrap();
    }

    #[test]
    fn a_local_member_is_read_from_its_bundle() {
        let dir = tempfile::tempdir().unwrap();
        let mut m = member("nobody", None);
        let lines = check_member(&m, Some(dir.path()), Mode::default());
        assert_eq!(lines[0].area, "bundle");
        assert!(lines[0].says.starts_with("can't open"));
        let root = dir.path().join("me.ouro");
        std::fs::create_dir_all(root.join("psyche")).unwrap();
        std::fs::write(
            root.join("agent.json"),
            json!({"name": "me", "outward": {"provider": "synthetic", "model": "m"},
                   "inner": {"provider": "synthetic", "model": "m"},
                   "senses": {"cli": {"enabled": true}}})
            .to_string(),
        )
        .unwrap();
        std::fs::write(root.join("psyche/SOUL.md"), "hi").unwrap();
        m.bundle = Some(root.to_string_lossy().into_owned());
        let (out, text) = outcome(&[m], &[], Some(dir.path()), Mode::default(), None);
        // On one machine alone, its one red line is its copies.
        assert!(out.findings, "{text}");
        assert_eq!(text.lines().next().unwrap(), "fleet: 1 of 1 agents red");
        assert!(text.contains("  nobody  lanes    green"), "{text}");
        // The memory line is about the Mac running this test, which may be short of it.
        let red: Vec<&str> = text
            .lines()
            .filter(|l| l.contains("  red  ") && !l.starts_with("  nobody  memory "))
            .collect();
        assert_eq!(red.len(), 1, "{text}");
        assert!(
            red[0].starts_with("  nobody  copies   red    `sync` is off"),
            "{text}"
        );
        assert_eq!(out.data.unwrap()["agents"][0]["where"], "local");
    }
}
