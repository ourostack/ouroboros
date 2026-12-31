//! What ouro-v2 answers to v1's `move` and `presence` commands. The copies of an agent on ouro-v2
//! need no roster, home or handoff, so ouro-v2 has neither command. It answers them in the words
//! v1 uses for its agents on ouro-v2 (`NO_ROSTER` in src/heart/daemon/cli-exec.ts), so the answer
//! stays once v1 is gone. It answers only a line its own parser refused whose words are one of v1's
//! forms of these commands, with only the flags v1 takes there ([`read`]): nothing runs, nothing is
//! written, and no use is counted.

use crate::ax::{
    AxErrorShape, EXIT_ERROR, EXIT_USAGE, NextStep, OutcomeBuilder, TOOL_NAME, next_step,
};
use crate::{
    Output, Parsed, Usage, absolute, doctor_fleet, find_bundle_dir, lookup, ouro_update,
    render_outcome, shortest_name, user_home_dir,
};
use ouro_core::ouro_cli::{agent_word, shell_word};
use std::collections::BTreeMap;
use std::path::Path;

const NO_ROSTER: &str = "whose copies on several machines need no roster, home or handoff";
const DOCTOR_SAYS: &str = "lists the copies and how each is";

/// Which of v1's commands a line is.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Form {
    Move,
    Join,
    Handoff,
    Status,
    Take,
    Release,
    Location,
}

impl Form {
    fn name(self) -> &'static str {
        match self {
            Self::Move => "move",
            Self::Join => "presence join",
            Self::Handoff => "presence handoff",
            Self::Status => "presence status",
            Self::Take => "presence failover take",
            Self::Release => "presence failover release",
            Self::Location => "presence location",
        }
    }
}

/// A line in one of v1's forms: its words and flags, and whether the answer is JSON.
struct Typed<'a> {
    form: Form,
    words: Vec<&'a str>,
    flags: BTreeMap<&'a str, &'a str>,
    json: bool,
}

/// `args` read as one of v1's forms of `move` and `presence`: its words, and only the flags v1
/// takes in that form, plus `--json`, and ouro-v2's `--bundle` wherever `--agent` is taken. Flags
/// may come anywhere and as `--flag value` or `--flag=value`, as ouro-v2 takes them; a v1 line it
/// suggests is written in v1's own spelling. `None` for any other line, which ouro-v2 refuses as it
/// refuses any line it doesn't know: an answer to a guess could suggest what wasn't asked, such as
/// a move without the `--dry-run` that v1 doesn't take here either.
fn read(args: &[String]) -> Option<Typed<'_>> {
    let (mut words, mut flags, mut json) = (Vec::new(), BTreeMap::new(), false);
    let mut i = 0;
    while i < args.len() {
        let arg = args[i].as_str();
        i += 1;
        if arg == "--json" || arg == "--json=true" {
            json = true;
            continue;
        }
        let Some(flag) = arg.strip_prefix("--") else {
            words.push(arg);
            continue;
        };
        let (name, value) = match flag.split_once('=') {
            Some(pair) => pair,
            None => {
                let value = args.get(i).filter(|v| !v.starts_with("--"))?;
                i += 1;
                (flag, value.as_str())
            }
        };
        if value.is_empty() || flags.insert(name, value).is_some() {
            return None;
        }
    }
    let (form, takes): (Form, &[&str]) = match words.as_slice() {
        ["move", _, "here"] => (Form::Move, &[]),
        ["presence", "join"] => (Form::Join, &["agent", "bundle", "role", "name"]),
        ["presence", "handoff", _, _] => (Form::Handoff, &["agent", "bundle"]),
        ["presence", "status"] => (Form::Status, &["agent", "bundle"]),
        ["presence", "failover", "take", _] => (Form::Take, &["agent", "bundle", "reason"]),
        ["presence", "failover", "release", _] => (Form::Release, &["agent", "bundle"]),
        ["presence", "location", place] if !place.starts_with('-') => (Form::Location, &["agent"]),
        _ => return None,
    };
    if flags.keys().any(|flag| !takes.contains(flag)) {
        return None;
    }
    Some(Typed {
        form,
        words,
        flags,
        json,
    })
}

/// The answer to `args`, a line ouro-v2's parser refused, when it is one of v1's `move` or
/// `presence` commands; `None` leaves the parser's own refusal.
pub(crate) fn answer(args: &[String]) -> Option<Output> {
    let typed = read(args)?;
    if lookup(&typed.words).is_some() {
        return None;
    }
    Some(match typed.form {
        Form::Location => location(&typed),
        _ => roster(&typed),
    })
}

fn location(typed: &Typed) -> Output {
    let place = typed
        .words
        .get(2)
        .map_or_else(String::new, |p| shell_word(p));
    refuse(
        typed,
        Refusal {
            code: "usage",
            exit: EXIT_USAGE,
            problem: "agents on ouro-v2 read no location for this machine, so nothing was saved"
                .into(),
            fix: format!(
                "none is needed for them; for agents on v1, `ouro presence location {place}` saves it"
            ),
            next: None,
        },
    )
}

/// Finds the agent as doctor would, and sends one on ouro-v2 to doctor and one on v1 back to v1.
/// An agent that can't be found gets doctor's own answer, with the agents there are.
fn roster(typed: &Typed) -> Output {
    let by_path = typed.flags.get("bundle").copied();
    let named = if typed.form == Form::Move {
        typed.words.get(1).copied()
    } else {
        typed.flags.get("agent").copied()
    };
    let mut flags = BTreeMap::new();
    if let Some(bundle) = by_path {
        flags.insert("bundle".to_string(), Some(bundle.to_string()));
    }
    if let Some(agent) = named {
        flags.insert("agent".to_string(), Some(agent.to_string()));
    }
    let doctor = Parsed {
        json: typed.json,
        command: "doctor".into(),
        invoked_as: "doctor".into(),
        args: BTreeMap::new(),
        flags,
        bundle: std::cell::OnceCell::new(),
        status_daemon: std::cell::OnceCell::new(),
    };
    let bundle = match find_bundle_dir(&doctor) {
        Ok(bundle) => bundle,
        Err(found) => return not_found(typed, named, by_path.is_some(), found),
    };
    let name = bundle
        .file_stem()
        .map(|stem| stem.to_string_lossy().into_owned())
        .unwrap_or_default();
    if ouro_update::runs_on_ouro_v2(&bundle) {
        let doctor = format!(
            "{TOOL_NAME} doctor {}",
            doctor_names(&bundle, by_path.is_some())
        );
        return refuse(
            typed,
            Refusal {
                code: "usage",
                exit: EXIT_USAGE,
                problem: format!("{name} runs on ouro-v2, {NO_ROSTER}"),
                fix: format!("run `{doctor}`, which {DOCTOR_SAYS}"),
                next: Some(next_step(doctor, DOCTOR_SAYS)),
            },
        );
    }
    if !bundle.join("agent.json").is_file() {
        return refuse(
            typed,
            Refusal {
                code: "bundle_unreadable",
                exit: EXIT_ERROR,
                problem: format!("{} has no agent.json, so it isn't an agent", bundle.display()),
                fix: "name the agent with `--agent <name>`, or its folder with `--bundle <path/to/agent.ouro>`".into(),
                next: None,
            },
        );
    }
    let problem = format!("{name} runs on v1, and ouro-v2 keeps no roster, home or handoff for it");
    let Some(v1) = v1_line(typed, &bundle) else {
        let fix = format!(
            "v1's `ouro` finds an agent only by its folder's name in ~/AgentBundles, and {} isn't there",
            bundle.display()
        );
        return refuse(
            typed,
            Refusal {
                code: "usage",
                exit: EXIT_USAGE,
                problem,
                fix,
                next: None,
            },
        );
    };
    refuse(
        typed,
        Refusal {
            code: "usage",
            exit: EXIT_USAGE,
            problem,
            fix: format!("run it with v1's `ouro`: `{v1}`"),
            next: Some(next_step(v1, "v1 keeps this agent's roster and home")),
        },
    )
}

/// The answer when no bundle here is the agent meant. A name that `~/.ouro-cli/fleet.json` places
/// on ouro-v2 on another machine still gets doctor's line, which reaches it there. Otherwise it is
/// doctor's own refusal, with the agents there are; `move` names its agent as a word, so its
/// refusal says that word and how `move` takes one, never a flag `move` doesn't take.
fn not_found(
    typed: &Typed,
    named: Option<&str>,
    by_path: bool,
    found: Result<Box<OutcomeBuilder>, Usage>,
) -> Output {
    if let Some(name) = named.filter(|_| !by_path)
        && let Some(host) = on_v2_elsewhere(name)
    {
        let doctor = format!("{TOOL_NAME} doctor --agent {}", shell_word(name));
        return refuse(
            typed,
            Refusal {
                code: "usage",
                exit: EXIT_USAGE,
                problem: format!(
                    "{name} runs on ouro-v2, {NO_ROSTER}; fleet.json places it on {host}"
                ),
                fix: format!("run `{doctor}`, which {DOCTOR_SAYS}"),
                next: Some(next_step(doctor, DOCTOR_SAYS)),
            },
        );
    }
    if typed.form != Form::Move {
        // Doctor's own answer, redacted like every answer here: it repeats the name given.
        return match found {
            Ok(outcome) => match outcome.error.clone() {
                Some(shape) => answer_with(typed, shape, outcome.next.clone()),
                None => {
                    let mut outcome = outcome;
                    outcome.action = typed.form.name().to_string();
                    render_outcome(&outcome, String::new(), typed.json)
                }
            },
            Err(usage) => crate::usage_output(usage, typed.json),
        };
    }
    let (code, exit, problem, names, detail) = match found {
        Ok(outcome) => {
            let Some(shape) = outcome.error.clone() else {
                return render_outcome(&outcome, String::new(), typed.json);
            };
            (
                shape.code,
                shape.exit,
                shape.problem,
                shape.valid.unwrap_or_default(),
                shape.detail,
            )
        }
        Err(usage) => (
            "usage".to_string(),
            EXIT_USAGE,
            usage.problem,
            Vec::new(),
            None,
        ),
    };
    let usage = format!("{TOOL_NAME} move <name> here");
    let fix = if names.is_empty() {
        format!("run `{usage}` with the name of an agent's folder here")
    } else {
        format!(
            "run `{usage}` with one of the agents here: {}",
            names.join(", ")
        )
    };
    let shape = AxErrorShape {
        code,
        exit,
        thing: format!("move {} here", shell_word(named.unwrap_or_default())),
        problem,
        fix: Some(fix),
        actor: Some("agent-runnable".into()),
        valid: Some(if names.is_empty() { vec![usage] } else { names }),
        detail,
    };
    answer_with(typed, shape, Vec::new())
}

/// The machine `~/.ouro-cli/fleet.json` runs `name` on, when that is ouro-v2 on another machine.
/// It takes the entry `ouro-v2 doctor --agent <name>` would (`doctor_for_fleet`), so the answer
/// names the same machine the doctor line reaches.
fn on_v2_elsewhere(name: &str) -> Option<String> {
    let home = user_home_dir()?;
    let fleet = doctor_fleet::read_fleet(&doctor_fleet::fleet_path(&home)).ok()?;
    fleet
        .into_iter()
        .find(|m| m.agent == name && (m.ssh.is_some() || m.v1))
        .filter(|m| !m.v1)
        .and_then(|m| m.ssh)
}

/// How the doctor line names the agent at `bundle`. A path the person gave stays that path. A
/// name stays a name only where doctor would take it to this very bundle: one that
/// `~/.ouro-cli/fleet.json` places on another machine or on v1 sends doctor there instead.
fn doctor_names(bundle: &Path, by_path: bool) -> String {
    let path = format!("--bundle {}", shell_word(&bundle.display().to_string()));
    let named = shortest_name(bundle);
    let Some(name) = bundle.file_stem().and_then(|stem| stem.to_str()) else {
        return path;
    };
    let elsewhere = user_home_dir().is_some_and(|home| {
        doctor_fleet::read_fleet(&doctor_fleet::fleet_path(&home)).is_ok_and(|fleet| {
            fleet
                .iter()
                .any(|m| m.agent == name && (m.ssh.is_some() || m.v1))
        })
    });
    if by_path || elsewhere || !named.starts_with("--agent ") {
        path
    } else {
        named
    }
}

/// The command as v1's `ouro` takes it, when v1 reaches this very bundle: v1 takes no
/// `--bundle`, and finds an agent only by its folder's name in `~/AgentBundles`. `None` when a
/// line by name would reach another bundle, or none.
fn v1_line(typed: &Typed, bundle: &Path) -> Option<String> {
    let stem = bundle.file_stem()?.to_str()?;
    let at = user_home_dir()?
        .join("AgentBundles")
        .join(format!("{stem}.ouro"));
    // The same folder by another path, such as through a link, is still the one v1 reaches.
    let same = match (at.canonicalize(), bundle.canonicalize()) {
        (Ok(at), Ok(bundle)) => at == bundle,
        _ => absolute(&at) == bundle,
    };
    if !same {
        return None;
    }
    let agent = agent_word(bundle);
    if typed.form == Form::Move {
        return Some(format!("ouro move {agent} here"));
    }
    let mut line: Vec<String> = typed.words.iter().map(|word| shell_word(word)).collect();
    for (flag, value) in &typed.flags {
        if !matches!(*flag, "agent" | "bundle") {
            line.push(format!("--{flag} {}", shell_word(value)));
        }
    }
    // Of these, only v1's `presence status` takes --json, and only in that spelling.
    if typed.json && typed.form == Form::Status {
        line.push("--json".into());
    }
    line.push(format!("--agent {agent}"));
    Some(format!("ouro {}", line.join(" ")))
}

struct Refusal {
    code: &'static str,
    exit: i32,
    problem: String,
    fix: String,
    next: Option<NextStep>,
}

fn refuse(typed: &Typed, refusal: Refusal) -> Output {
    let next: Vec<NextStep> = refusal.next.into_iter().collect();
    let shape = AxErrorShape {
        code: refusal.code.into(),
        exit: refusal.exit,
        thing: typed.form.name().into(),
        problem: refusal.problem,
        fix: Some(refusal.fix),
        actor: Some("agent-runnable".into()),
        valid: (!next.is_empty()).then(|| next.iter().map(|step| step.command.clone()).collect()),
        detail: None,
    };
    answer_with(typed, shape, next)
}

fn answer_with(typed: &Typed, mut shape: AxErrorShape, next: Vec<NextStep>) -> Output {
    // The answer repeats what was typed, so a secret typed in the wrong place is redacted.
    let redactor = ouro_core::redact::SecretRedactor::new();
    shape.thing = redactor.redact(&shape.thing);
    shape.problem = redactor.redact(&shape.problem);
    shape.fix = shape.fix.map(|fix| redactor.redact(&fix));
    shape.valid = shape
        .valid
        .map(|valid| valid.iter().map(|v| redactor.redact(v)).collect());
    shape.detail = shape.detail.map(|detail| redactor.redact_value(&detail));
    let next: Vec<NextStep> = next
        .into_iter()
        .map(|step| next_step(redactor.redact(&step.command), step.why))
        .collect();
    let mut outcome = OutcomeBuilder::failed(typed.form.name(), shape);
    outcome.next = next;
    render_outcome(&outcome, String::new(), typed.json)
}
