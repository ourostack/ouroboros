//! `ouro-v2 doctor --moved`: after a move, what the agent can do on this machine, what it can't and
//! how to bring it, and what couldn't be tried.
//!
//! What it should be able to do is what `agent.json` sets up and what its other machines' notes
//! say worked there ([`copies::had_elsewhere`]). What it can do here is the live probe's word, and
//! a thing nothing tried is never said to work.

use crate::doctor_bluebubbles;
use crate::doctor_report::{Line, is_desk_server, lines};
use crate::{OutcomeBuilder, TOOL_NAME, failure};
use ouro_daemon::Daemon;
use ouro_daemon::heart::copies::{self, Elsewhere, For, Had, Kind};
use ouro_daemon::nerves::imessage_health::age_text;
use ouro_daemon::nerves::sense_checks::codes;
use serde_json::{Value, json};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    Works,
    /// Another machine that is up does it for this one.
    Through,
    Not,
    Untried,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Ability {
    name: String,
    state: State,
    says: String,
    fix: Option<String>,
    actor: Option<String>,
}

/// A reader only some machines have, as this machine alone has it.
pub(crate) struct Reader {
    pub line: Line,
    pub lacking: bool,
    /// What to know of other logins on this Mac that offer theirs.
    pub offer: Option<String>,
}

/// What the list needs beside doctor's report.
struct Facts {
    elsewhere: Elsewhere,
    /// The tool servers `agent.json` and the plugins set up.
    servers: Vec<String>,
    readers: Vec<Reader>,
    /// The tool sign-ins `agent.json` lists, when nothing here can look for them.
    unseen_sign_ins: Vec<String>,
    /// The senses not set up on this machine, each with the command that brings it, if one can.
    not_set_up: Vec<(String, Option<String>)>,
    mac: bool,
}

/// Red lines of doctor's that are about being on this machine, beside those each ability has.
const OF_THE_MACHINE: [&str; 3] = ["database", "custody", "macos"];

/// `scope` is the ` --agent` or ` --bundle` that names this agent on a command line.
pub(crate) fn run(
    daemon: &Daemon,
    agent: &str,
    scope: &str,
) -> Result<(Value, String), Box<OutcomeBuilder>> {
    let root = daemon.bundle().root();
    let Some((_, client)) = crate::live_client_for(root) else {
        return Err(Box::new(failure(
            "doctor",
            "daemon_not_running",
            format!("`{agent}`'s daemon doesn't answer on this machine, so nothing could be tried"),
            format!(
                "start it with `{TOOL_NAME} up{scope}`, then run `{TOOL_NAME} doctor --moved{scope}`"
            ),
        )));
    };
    // One that doesn't start is on the list as such.
    let _ = client.start_mcp_servers();
    let data = crate::doctor_report::report(daemon, agent, true);
    let status = crate::live_status_for(root).status;
    let senses = data["senses"].as_array().into_iter().flatten();
    let senses: Vec<String> = senses.map(|s| text(&s["sense"])).collect();
    let facts = Facts {
        elsewhere: copies::had_elsewhere(root, daemon.clock().now_ms()),
        servers: daemon.mcp_entries().0.into_iter().map(|s| s.name).collect(),
        // Without the other machines, since what one of them does is what a move loses.
        readers: crate::doctor_tools::one_mac(
            daemon,
            crate::user_home_dir().as_deref(),
            status.as_ref(),
            &json!([]),
            true,
        )
        .into_iter()
        .map(|tool| Reader {
            lacking: tool.lacking,
            offer: tool.offer,
            line: tool.line,
        })
        .collect(),
        unseen_sign_ins: if cfg!(target_os = "macos") {
            Vec::new()
        } else {
            let listed = ouro_vault::SignIn::listed(root).into_iter();
            listed.map(|one| one.service).collect()
        },
        not_set_up: crate::sense_connect::not_set_up(root, &senses),
        mac: cfg!(target_os = "macos"),
    };
    let all = abilities(&data, &facts);
    let compared = compared(&facts.elsewhere);
    let data = to_json(&all, &facts.elsewhere);
    let text = render(agent, &data, &all, &compared);
    Ok((data, text))
}

fn text(v: &Value) -> String {
    v.as_str().unwrap_or_default().to_string()
}

impl Ability {
    fn new(name: impl Into<String>, state: State, says: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            state,
            says: says.into(),
            fix: None,
            actor: None,
        }
    }

    fn fix(mut self, fix: impl Into<String>) -> Self {
        self.fix = Some(fix.into());
        self.actor = Some("agent-runnable".into());
        self
    }

    fn of(name: impl Into<String>, state: State, line: &Line) -> Self {
        Self {
            fix: line.fix.clone(),
            actor: line.actor.clone(),
            ..Self::new(name, state, line.says.clone())
        }
    }

    fn needs_person(&self) -> bool {
        self.state == State::Not && self.actor.as_deref() == Some("human-required")
    }
}

fn abilities(data: &Value, facts: &Facts) -> Vec<Ability> {
    let lines = lines(data);
    let empty = Vec::new();
    let mut all: Vec<Ability> = Vec::new();

    let senses = data["senses"].as_array().unwrap_or(&empty);
    for sense in senses {
        all.push(of_sense(sense, &lines, facts));
    }

    let asked = data["probe"]["lanes"].as_array();
    let answered = asked.is_some_and(|all| {
        !all.is_empty() && all.iter().all(|lane| !lane["answered_ms"].is_null())
    });
    for line in lines.iter().filter(|l| l.area == "lanes") {
        let state = match (line.ok, answered) {
            (false, _) => State::Not,
            (true, true) => State::Works,
            (true, false) => State::Untried,
        };
        let mut lanes = Ability::of("models", state, line);
        if state == State::Untried {
            lanes.says += "; no model was asked";
        }
        all.push(lanes);
    }

    let running = data["mcp"]["servers"].as_array().unwrap_or(&empty);
    all.extend(of_desk(&lines, running));

    let named = running.iter().map(|s| text(&s["name"]));
    let mut servers: Vec<String> = named.chain(facts.servers.iter().cloned()).collect();
    servers.sort();
    servers.dedup();
    for name in servers.iter().filter(|name| !is_desk_server(name)) {
        let had = facts.elsewhere.find(Kind::Server, name);
        all.push(with_had(of_server(name, data, &lines), had));
    }

    all.extend(readers(senses, facts));
    all.extend(sign_ins(&data["tool_sign_ins"]));
    all.extend(facts.unseen_sign_ins.iter().map(|name| {
        let says = "sign-ins are only looked for on a Mac";
        Ability::new(format!("{name} sign-in"), State::Untried, says)
            .fix("run the tool here, and sign it in if it asks")
    }));
    all.extend(programs(&data["tools"]["missing"]));
    if !facts.mac {
        let says =
            "the programs the agent needs, such as git and node, are only looked for on a Mac";
        all.push(
            Ability::new("programs", State::Untried, says)
                .fix("run `git --version` and `node --version` here, and install what is missing"),
        );
    }
    let of_the_machine = |l: &&Line| !l.ok && OF_THE_MACHINE.contains(&l.area.as_str());
    let of_the_machine = lines.iter().filter(of_the_machine);
    all.extend(of_the_machine.map(|l| Ability::of(&l.area, State::Not, l)));
    // Green says only that our helper is in place, and iMessage has its own entry.
    let fixes = lines.iter().filter(|l| l.area == doctor_bluebubbles::AREA);
    all.extend(fixes.filter_map(|l| match (l.ok, l.unread) {
        (false, _) => Some(Ability::of(&l.area, State::Not, l)),
        (true, true) => Some(Ability::of(&l.area, State::Untried, l)),
        (true, false) => None,
    }));
    // Watches and cut-off turns stay with a machine, and this one can't hear theirs.
    let said = data["diagnostics"].as_array().unwrap_or(&empty);
    all.extend(said.iter().filter_map(|d| {
        let state = match d["code"].as_str()? {
            "waiting_for_machine" => State::Not,
            "machine_work_unchecked" => State::Untried,
            _ => return None,
        };
        Some(Ability {
            fix: d["repair"].as_str().map(str::to_string),
            actor: d["actor"].as_str().map(str::to_string),
            ..Ability::new("work left behind", state, text(&d["message"]))
        })
    }));

    for had in &facts.elsewhere.had {
        if had.kind == Kind::Server && !is_desk_server(&had.name) && !servers.contains(&had.name) {
            let here = Ability::new(server(&had.name), State::Not, "not set up here").fix(
                "set it up here as it is there, in agent.json's `mcpServers` or by installing its plugin; if you took it away on purpose, leave it",
            );
            all.push(with_had(here, Some(had)));
        }
    }
    all
}

/// Says of what isn't proven here where it last worked.
fn with_had(mut ability: Ability, had: Option<&Had>) -> Ability {
    let proven = matches!(ability.state, State::Works | State::Through);
    if let Some(had) = had.filter(|_| !proven) {
        ability.says += &if had.alive {
            format!("; {} has it while it runs", had.on)
        } else {
            format!("; {} had it {} ago", had.on, age_text(had.ago_ms))
        };
    }
    ability
}

fn server(name: &str) -> String {
    format!("{name} tools")
}

fn of_sense(sense: &Value, lines: &[Line], facts: &Facts) -> Ability {
    let name = text(&sense["sense"]);
    // iMessage goes through Messages, so off a Mac there is nothing to start.
    let stays = name == "imessage" && !facts.mac;
    let absent = facts.not_set_up.iter().find(|(id, _)| *id == name);
    let brings = absent.and_then(|(_, command)| command.as_deref());
    if let Some(on) = sense["runs_on"].as_str() {
        let says = text(&sense["says"]);
        if let Some(fix) = sense["fix"].as_str() {
            let fix = if stays {
                format!(
                    "it can't be brought here: it needs Messages, which only a Mac has. Get {on} running again, or run a copy of the agent with this sense on another Mac"
                )
            } else if let Some(command) = brings {
                format!("{fix}. Once it is gone from there, `{command}` sets it up here")
            } else {
                fix.to_string()
            };
            return Ability::new(name, State::Not, says).fix(fix);
        }
        let fix = if stays {
            format!("leave it on {on}: it needs Messages, which only a Mac has")
        } else if let Some(command) = brings {
            format!(
                "if {on} is going away, stop sense-{name} there first and then run `{command}` here: with both on, two copies could answer the same person"
            )
        } else {
            format!(
                "if {on} is going away, stop sense-{name} there first and then start it here: with both on, two copies could answer the same person"
            )
        };
        return Ability::new(name, State::Through, says).fix(fix);
    }
    let cut_off = matches!(
        sense["code"].as_str(),
        Some(codes::SENSE_DISCONNECTED | codes::DAEMON_HAS_NO_SENSE_SOCKET)
    );
    if stays && cut_off {
        let had = facts.elsewhere.find(Kind::Sense, &name);
        let here = Ability::new(name, State::Not, "needs Messages, which only a Mac has")
            .fix("it can't be brought here. Run a copy of the agent with this sense on a Mac");
        return with_had(here, had);
    }
    let mut own = lines.iter().filter(|l| l.area == name);
    let red = own.clone().find(|l| !l.ok);
    let had = facts.elsewhere.find(Kind::Sense, &name);
    if let Some(red) = red {
        let mut here = Ability::of(&name, State::Not, red);
        if cut_off && absent.is_some() {
            here = here.fix(bring_sense(&name, brings, facts.mac));
        }
        return with_had(here, had);
    }
    let Some(line) = own.next() else {
        return with_had(Ability::new(name, State::Untried, "not looked at"), had);
    };
    if line.unread {
        return with_had(Ability::of(name, State::Untried, line), had);
    }
    if sense["tried"] == true {
        return Ability::of(name, State::Works, line);
    }
    let mut untried = Ability::of(&name, State::Untried, line);
    let mut fix = format!("send the agent something through {name} and see that it answers");
    if sense["has_no_test"] == true {
        untried.says += "; there is no live test for it";
        fix += ". It stays on this list either way";
    } else {
        untried.says += "; it gave no answer to a live test";
    }
    with_had(untried.fix(fix), had)
}

/// How a sense that isn't set up on this machine comes here.
fn bring_sense(name: &str, command: Option<&str>, mac: bool) -> String {
    let how = match command {
        Some(command) => {
            format!("run `{command}` here, which sets it up from what the agent's vault keeps")
        }
        None if mac && name == "a2a" => {
            "set it up here with `ouro connect a2a`: its address belongs to the machine it was on"
                .into()
        }
        None if mac => format!(
            "make a launchd job that runs sense-{name} here, as docs/migrations/v1-to-v2-cutover.md in ourostack/ouroboros says"
        ),
        None => format!(
            "have this system's own service manager run sense-{name} here, as docs/migrations/v1-to-v2-cutover.md in ourostack/ouroboros says"
        ),
    };
    format!(
        "{how}. If another machine still has it, leave it off here or stop it there first: with both on, two copies could answer the same person"
    )
}

fn of_desk(lines: &[Line], running: &[Value]) -> Option<Ability> {
    let line = lines.iter().find(|l| l.area == "desk")?;
    if !line.ok {
        return Some(Ability::of("desk", State::Not, line));
    }
    let mut desks = running
        .iter()
        .filter(|s| is_desk_server(s["name"].as_str().unwrap_or_default()))
        .peekable();
    if desks.peek().is_none() {
        // Off in agent.json, or no daemon to ask.
        let off = line.says.starts_with("off");
        return (!off).then(|| Ability::of("desk", State::Untried, line));
    }
    let state = if desks.all(|s| s["connected"] == true) {
        State::Works
    } else {
        State::Untried
    };
    Some(Ability::of("desk", state, line))
}

fn of_server(name: &str, data: &Value, lines: &[Line]) -> Ability {
    let here = server(name);
    let failed = [
        format!("mcp_server_failed:{name}"),
        format!("mcp_signed_out:{name}"),
    ];
    let is_its = |l: &&Line| l.problem.as_ref().is_some_and(|p| failed.contains(p));
    if let Some(line) = lines.iter().find(|l| !l.ok && is_its(l)) {
        return Ability::of(here, State::Not, line);
    }
    let mut running = data["mcp"]["servers"].as_array().into_iter().flatten();
    let Some(entry) = running.find(|s| s["name"] == name) else {
        let says = if data["mcp"]["servers"].is_array() {
            "set up after the daemon started, which doesn't know of it yet"
        } else {
            "the daemon doesn't answer"
        };
        let fix = "run `ouro-v2 restart`, then this again";
        return Ability::new(here, State::Untried, says).fix(fix);
    };
    if entry["connected"] != true {
        let says = format!("not running now ({})", text(&entry["status"]));
        let fix = "use one of its tools, which starts it, then run this again";
        return Ability::new(here, State::Untried, says).fix(fix);
    }
    let said = &data["mcp"]["sign_ins"];
    if !said.is_object() {
        let says = "running here, but the daemon didn't say whether it is signed in";
        return Ability::new(here, State::Untried, says);
    }
    if let Some(line) = lines.iter().find(|l| l.unread && is_its(l)) {
        return Ability::of(here, State::Untried, line);
    }
    let tools = &entry["tools_count"];
    if said[name]["authenticated"] == true {
        let says = format!("running here with {tools} tools, and signed in");
        return Ability::new(here, State::Works, says);
    }
    let says = format!("running here with {tools} tools, but it can't say whether it is signed in");
    let fix = "only using it tells: have the agent use one of its tools that only reads. It stays on this list either way";
    Ability::new(here, State::Untried, says).fix(fix)
}

fn readers(senses: &[Value], facts: &Facts) -> Vec<Ability> {
    let texts = senses.iter().any(|s| s["sense"] == "imessage");
    let all = [For::Whereabouts, For::ReadChat].map(|tool| {
        let name = tool.tool();
        let had = facts.elsewhere.find(Kind::Reader, name);
        if tool == For::Whereabouts && !texts {
            return None;
        }
        let found = facts.readers.iter().find(|r| r.line.area == name);
        let state = found.and_then(|r| match (r.line.ok, r.line.unread, r.lacking) {
            (false, ..) => Some(State::Not),
            (true, true, _) => Some(State::Untried),
            (true, false, false) => Some(State::Works),
            // Not here, which matters if it was elsewhere.
            (true, false, true) => None,
        });
        if let Some((found, state)) = found.zip(state) {
            return Some(with_had(Ability::of(name, state, &found.line), had));
        }
        let had = had?;
        let bring = bring(tool, found.and_then(|r| r.offer.as_deref()));
        if had.alive {
            let on = &had.on;
            // Its machine says the chats are set up there, and not that macOS lets it read them.
            let (state, says) = match tool {
                For::Whereabouts => (
                    State::Through,
                    format!("{on} does it for this machine while it runs"),
                ),
                _ => (
                    State::Untried,
                    format!("set up on {on}, which does it for this machine while it runs, but it wasn't tried from here"),
                ),
            };
            let fix = if facts.mac {
                format!("if {on} is going away: {bring}")
            } else {
                format!("leave {on} running: it needs a Mac")
            };
            return Some(Ability::new(name, state, says).fix(fix));
        }
        let left = if !facts.mac {
            let what = match tool {
                For::Whereabouts => "Find My",
                _ => "Messages",
            };
            let fix = format!(
                "it can't be brought here. Keep a copy of the agent running on a Mac that has it, which then answers `{name}` for this machine too"
            );
            Ability::new(name, State::Not, format!("needs {what}, which only a Mac has")).fix(fix)
        } else {
            let says = match tool {
                For::Whereabouts => "this Mac's iMessage sense doesn't look in Find My",
                _ => "this Mac has no reader for your person's own chats",
            };
            Ability::new(name, State::Not, says).fix(bring)
        };
        Some(with_had(left, Some(had)))
    });
    all.into_iter().flatten().collect()
}

/// How `tool`'s reader comes to this Mac. An `offer` from another login here comes first, since
/// taking it is one command.
fn bring(tool: For, offer: Option<&str>) -> String {
    let how = match tool {
        For::Whereabouts => {
            "connect the iMessage sense here (its own line says how). It also needs a person to let it look in Find My, so ask for that with the rest: run this again once the sense is connected, and it says where"
        }
        _ => {
            "run `ouro-v2 connect-messages` here, if your person, not you, is signed in to Messages on this Mac; otherwise on the Mac where they are, with a copy of the agent running there"
        }
    };
    match offer {
        Some(offer) => format!("{offer} Otherwise, {how}"),
        None => how.to_string(),
    }
}

/// The programs this Mac lacks. The readers doctor lists with them have entries of their own.
fn programs(missing: &Value) -> Vec<Ability> {
    let readers = [For::Whereabouts, For::ReadChat].map(|t| t.tool());
    let missing = missing.as_array().into_iter().flatten();
    missing
        .filter(|m| !readers.contains(&m["name"].as_str().unwrap_or_default()))
        .map(|m| {
            let mut program = Ability::new(text(&m["name"]), State::Not, text(&m["problem"]));
            program.fix = m["fix"].as_str().map(str::to_string);
            program.actor = program.fix.as_ref().map(|_| "agent-runnable".into());
            program
        })
        .collect()
}

/// The sign-ins of command-line tools `agent.json` lists that this machine doesn't have.
fn sign_ins(stand: &Value) -> Vec<Ability> {
    let named = |key: &str, says: &'static str| {
        let names = stand[key].as_array().into_iter().flatten();
        names
            .filter_map(Value::as_str)
            .map(move |name| {
                Ability::new(format!("{name} sign-in"), State::Not, says)
                    .fix("sign the tool in here; if only another machine uses it, leave it")
            })
            .collect::<Vec<_>>()
    };
    let mut all = named("signed_out", "signed out here");
    all.extend(named("never_found", "never found on this machine"));
    all
}

/// What the list was compared with, when that is less than everything.
fn compared(elsewhere: &Elsewhere) -> String {
    if let Some(why) = &elsewhere.off {
        return format!(
            "Compared with agent.json only: {why}, so no other machine's record of what worked there reaches this one."
        );
    }
    if let Some(why) = &elsewhere.unread {
        return format!(
            "Compared with agent.json only: the other machines' notes can't be read from here ({why}), so what worked there isn't known. `ouro-v2 doctor` says on its `copies` line what to do."
        );
    }
    let mut says = if elsewhere.machines.is_empty() {
        "Compared with agent.json only: no other machine's record of what worked there is here. The daemon fetches one within a minute or so of its start when it can reach the bundle's git remote; if this stays, `ouro-v2 doctor` says how `sync` stands.".to_string()
    } else {
        format!(
            "Compared with agent.json and what last worked on {}.",
            elsewhere.machines.join(", ")
        )
    };
    if !elsewhere.older.is_empty() {
        says.push_str(&format!(
            " The Ouro on {} was too old to say which tool servers worked there: if it is still on, update it, run `ouro-v2 doctor --moved` there, which starts them, and run this again.",
            elsewhere.older.join(", ")
        ));
    }
    let mut lost = elsewhere.lost.clone();
    if elsewhere.lost_here {
        lost.push("this machine (or the one it was copied from)".into());
    }
    if !lost.is_empty() {
        says.push_str(&format!(
            " What worked on {} before the key for the machines' notes was replaced isn't known, so think of what it had yourself.",
            lost.join(" and ")
        ));
    }
    match elsewhere.unreadable {
        0 => {}
        n => says.push_str(&format!(
            " {n} more record{} can't be read with this machine's `state/copies.key`.",
            if n == 1 { "" } else { "s" }
        )),
    }
    says
}

fn to_json(all: &[Ability], elsewhere: &Elsewhere) -> Value {
    let state = |s: State| match s {
        State::Works => "works",
        State::Through => "through_another_machine",
        State::Not => "not_here",
        State::Untried => "untried",
    };
    let count = |s: State| all.iter().filter(|a| a.state == s).count();
    let compared = !elsewhere.machines.is_empty()
        && elsewhere.unreadable == 0
        && elsewhere.older.is_empty()
        && elsewhere.lost.is_empty()
        && !elsewhere.lost_here;
    json!({
        // Only when nothing is missing, unproven or left out of the comparison.
        "ok": compared && count(State::Not) == 0 && count(State::Untried) == 0,
        "works": count(State::Works),
        "through_another_machine": count(State::Through),
        "not_here": count(State::Not),
        "untried": count(State::Untried),
        "abilities": all.iter().map(|a| json!({
            "name": a.name, "state": state(a.state), "says": a.says, "fix": a.fix, "actor": a.actor,
        })).collect::<Vec<_>>(),
        "for_a_person": all.iter().filter(|a| a.needs_person()).map(|a| json!({
            "name": a.name, "ask": a.fix,
        })).collect::<Vec<_>>(),
        "compared_with": {"machines": elsewhere.machines, "unreadable": elsewhere.unreadable, "older": elsewhere.older, "lost": elsewhere.lost, "lost_here": elsewhere.lost_here, "off": elsewhere.off, "unread": elsewhere.unread},
    })
}

/// `3 don't work here, 1 couldn't be tried, 5 work`.
pub(crate) fn headline(data: &Value) -> String {
    let of = |key: &str| data[key].as_u64().unwrap_or(0);
    let mut parts = Vec::new();
    match of("not_here") {
        0 => {}
        1 => parts.push("1 doesn't work here".to_string()),
        n => parts.push(format!("{n} don't work here")),
    }
    match of("untried") {
        0 => {}
        n => parts.push(format!("{n} couldn't be tried")),
    }
    match of("through_another_machine") {
        0 => {}
        1 => parts.push("1 works only through another machine".into()),
        n => parts.push(format!("{n} work only through another machine")),
    }
    parts.push(match of("works") {
        1 => "1 works".into(),
        n => format!("{n} work"),
    });
    parts.join(", ")
}

fn render(agent: &str, data: &Value, all: &[Ability], compared: &str) -> String {
    let mut out = vec![compared.to_string()];
    for (state, title) in [
        (State::Not, "Doesn't work here:"),
        (State::Untried, "Couldn't be tried:"),
        (State::Through, "Works only through another machine:"),
        (State::Works, "Works here:"),
    ] {
        let these: Vec<&Ability> = all.iter().filter(|a| a.state == state).collect();
        if these.is_empty() {
            continue;
        }
        out.push(title.to_string());
        for a in these {
            out.push(format!("  {}: {}", a.name, a.says.trim_end_matches('.')));
            if let Some(fix) = a.fix.as_ref().filter(|_| state != State::Works) {
                if a.needs_person() {
                    out.push("    Fix: ask your person, below".into());
                } else {
                    out.push(format!("    Fix: {fix}"));
                }
            }
        }
    }
    let person: Vec<&Ability> = all.iter().filter(|a| a.needs_person()).collect();
    if !person.is_empty() {
        out.push("Only a person can do these, so ask for them all at once:".into());
        out.extend(person.iter().zip(1..).map(|(a, n)| {
            format!(
                "  {n}. {}: {}",
                a.name,
                a.fix.as_deref().unwrap_or_default()
            )
        }));
    }
    format!("{agent}: {}\n{}", headline(data), out.join("\n"))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    const HOUR: u64 = 3_600_000;

    fn had(kind: Kind, name: &str, alive: bool) -> Had {
        Had {
            kind,
            name: name.into(),
            on: "old-mac".into(),
            ago_ms: 3 * HOUR,
            alive,
        }
    }

    /// An agent with Teams, a tool server and a reader, all working on the Mac it came from.
    fn before(alive: bool) -> Elsewhere {
        Elsewhere {
            had: vec![
                had(Kind::Sense, "teams", alive),
                had(Kind::Server, "notes", alive),
                had(Kind::Reader, "read_chat", alive),
            ],
            machines: vec!["old-mac".into()],
            ..Elsewhere::default()
        }
    }

    fn facts(alive: bool, mac: bool) -> Facts {
        let readers = vec![Reader {
            line: Line::green("read_chat", "no machine says it can"),
            lacking: true,
            offer: None,
        }];
        Facts {
            elsewhere: before(alive),
            servers: vec!["notes".into()],
            readers,
            unseen_sign_ins: Vec::new(),
            not_set_up: Vec::new(),
            mac,
        }
    }

    /// The report here, with Teams and the tool server answering.
    fn report() -> Value {
        json!({
            "senses": [{"sense": "teams", "ok": true, "says": "connected; its bot signs in", "tried": true}],
            "mcp": {"servers": [{"name": "notes", "status": "connected", "connected": true, "tools_count": 2}],
                "sign_ins": {"notes": {"authenticated": true}}},
        })
    }

    fn one<'a>(all: &'a [Ability], name: &str) -> &'a Ability {
        let found: Vec<_> = all.iter().filter(|a| a.name == name).collect();
        assert_eq!(found.len(), 1, "{name} in {all:?}");
        found[0]
    }

    fn rendered(all: &[Ability], elsewhere: &Elsewhere) -> String {
        let data = to_json(all, elsewhere);
        render("twin", &data, all, &compared(elsewhere))
    }

    #[test]
    fn what_worked_before_is_tried_on_the_new_machine() {
        let all = abilities(&report(), &facts(false, true));
        assert_eq!(one(&all, "teams").state, State::Works);
        assert_eq!(one(&all, "notes tools").state, State::Works);

        // Each fails here, though it worked there.
        let mut data = report();
        data["senses"][0] = json!({"sense": "teams", "ok": false, "code": "sense_disconnected",
            "says": "sense-teams isn't connected", "fix": "start it", "actor": "agent-runnable"});
        data["mcp"]["sign_ins"] = json!({"notes": {"authenticated": false}});
        let all = abilities(&data, &facts(false, true));
        let teams = one(&all, "teams");
        assert_eq!(
            (teams.state, teams.says.as_str(), teams.fix.as_deref()),
            (
                State::Not,
                "sense-teams isn't connected; old-mac had it 3 h ago",
                Some("start it")
            )
        );
        let notes = one(&all, "notes tools");
        assert_eq!(notes.state, State::Not);
        assert!(notes.says.contains("signed out"), "{notes:?}");

        // One nothing here knows of is still named, but not a sense switched off on purpose.
        let mut facts = facts(false, true);
        facts.elsewhere.had.push(had(Kind::Server, "bank", false));
        facts.elsewhere.had.push(had(Kind::Sense, "voice", false));
        let mut data = report();
        data["tools"]["missing"] = json!([
            {"name": "gh", "problem": "not installed; get gh for GitHub", "fix": null},
            {"name": "read_chat", "problem": "no machine can", "fix": null},
        ]);
        let all = abilities(&data, &facts);
        assert_eq!(one(&all, "gh").state, State::Not);
        assert_eq!(one(&all, "read_chat").state, State::Not);
        assert_eq!(one(&all, "bank tools").state, State::Not);
        assert!(all.iter().all(|a| a.name != "voice"), "{all:?}");
    }

    #[test]
    fn a_sense_left_behind_names_what_brings_it() {
        const BRING: &str = "ouro-v2 senses --bring --agent twin";
        let sense = |name: &str, absent: bool, mac: bool, more: Value| {
            let mut data = report();
            data["senses"][0] = json!({"sense": name, "ok": false, "code": "sense_disconnected",
                "says": "isn't connected", "fix": "restart its job", "actor": "agent-runnable"});
            for (key, value) in more.as_object().unwrap() {
                data["senses"][0][key] = value.clone();
            }
            let command = (mac && !["a2a", "ahp"].contains(&name)).then(|| BRING.to_string());
            let facts = Facts {
                not_set_up: absent
                    .then(|| (name.to_string(), command))
                    .into_iter()
                    .collect(),
                ..facts(false, mac)
            };
            one(&abilities(&data, &facts), name).fix.clone().unwrap()
        };
        let mail = sense("mail", true, true, json!({}));
        assert!(
            mail.contains(BRING) && mail.contains("two copies"),
            "{mail}"
        );
        let code = json!({"code": codes::DAEMON_HAS_NO_SENSE_SOCKET});
        assert_eq!(sense("mail", true, true, code), mail);
        // One that is set up here and broken has its own fix.
        assert_eq!(sense("mail", false, true, json!({})), "restart its job");
        let ahp = sense("ahp", true, true, json!({}));
        assert!(ahp.contains("launchd job that runs sense-ahp"), "{ahp}");
        // A2A stays with its machine, and nothing is brought to Linux.
        let a2a = sense("a2a", true, true, json!({}));
        assert!(
            a2a.contains("ouro connect a2a") && !a2a.contains("--bring"),
            "{a2a}"
        );
        for name in ["mail", "a2a"] {
            let linux = sense(name, true, false, json!({}));
            assert!(linux.contains("service manager"), "{linux}");
            assert!(
                !linux.contains("--bring") && !linux.contains("ouro connect"),
                "{linux}"
            );
        }
        // Another machine has it, or had it and went quiet.
        let quiet = sense("mail", true, true, json!({"runs_on": "old-mac"}));
        assert!(
            quiet.contains("restart its job") && quiet.contains(BRING),
            "{quiet}"
        );
        let on = json!({"runs_on": "old-mac", "ok": true, "fix": null});
        let through = sense("mail", true, true, on);
        assert!(
            through.contains(BRING) && through.contains("stop sense-mail there first"),
            "{through}"
        );
    }

    /// Mail and Telegram have none, so nothing can show that they work.
    #[test]
    fn a_sense_without_a_live_test_says_that_it_stays_on_the_list() {
        let mut data = report();
        data["senses"][0] = json!({"sense": "mail", "ok": true, "says": "connected"});
        // Off its connection just then, or too old to know the question: it may have one.
        let mut unknown = data.clone();
        super::super::probe_senses(
            &mut unknown,
            "twin",
            |_, _| (),
            |_| Ok(json!({"ok": true, "says": null})),
        );
        let all = abilities(&unknown, &facts(false, true));
        let mail = one(&all, "mail");
        assert_eq!(mail.state, State::Untried);
        assert!(
            !mail.fix.as_ref().unwrap().contains("either way"),
            "{mail:?}"
        );

        super::super::probe_senses(
            &mut data,
            "twin",
            |_, _| (),
            |_| Ok(json!({"ok": true, "says": null, "has_none": true})),
        );
        let all = abilities(&data, &facts(false, true));
        let mail = one(&all, "mail");
        assert_eq!(mail.state, State::Untried);
        assert!(mail.says.contains("there is no live test"), "{mail:?}");
        assert!(
            mail.fix.as_ref().unwrap().contains("either way"),
            "{mail:?}"
        );
    }

    #[test]
    fn a_watch_left_on_a_machine_nobody_hears_is_named() {
        let mut data = report();
        data["diagnostics"] = json!([
            {"code": "waiting_for_machine", "severity": "error", "actor": "human-choice",
                "message": "Waiting for id-1: watch `build`", "repair": "Reconnect old-mac"},
            {"code": "other", "severity": "error", "message": "something else"},
        ]);
        let facts = facts(false, true);
        let all = abilities(&data, &facts);
        let left = one(&all, "work left behind");
        assert_eq!(left.state, State::Not);
        let text = rendered(&all, &facts.elsewhere);
        assert!(
            text.contains("watch `build`") && text.contains("Fix: Reconnect old-mac"),
            "{text}"
        );
        assert!(!text.contains("something else"), "{text}");

        // Nobody knows whether any was left when that couldn't be read.
        data["diagnostics"] = json!([{"code": "machine_work_unchecked", "severity": "error",
            "message": "Could not check work left on other machines"}]);
        let all = abilities(&data, &facts);
        assert_eq!(one(&all, "work left behind").state, State::Untried);
    }

    #[test]
    fn a_reader_left_behind_is_named() {
        // The old Mac is gone, or still on with the reader set up, which nothing here tried.
        for (alive, state, headline) in [
            (false, State::Not, "1 doesn't work here"),
            (true, State::Untried, "1 couldn't be tried"),
        ] {
            let facts = facts(alive, true);
            let all = abilities(&report(), &facts);
            let reader = one(&all, "read_chat");
            assert_eq!(reader.state, state, "{reader:?}");
            assert!(reader.says.contains("old-mac"), "{reader:?}");
            let text = rendered(&all, &facts.elsewhere);
            assert!(text.contains(headline), "{text}");
            assert!(text.contains("connect-messages"), "{text}");
            assert_eq!(to_json(&all, &facts.elsewhere)["ok"], false, "{text}");
        }

        // From a Mac to Linux it can't come along at all.
        let all = abilities(&report(), &facts(false, false));
        let reader = one(&all, "read_chat");
        assert_eq!(reader.state, State::Not);
        assert!(reader.says.contains("only a Mac has"), "{reader:?}");
        assert!(reader.fix.as_ref().unwrap().contains("Keep a copy"));
        // A Linux machine is never told to take iMessage over.
        let mut data = report();
        data["senses"] = json!([{"sense": "imessage", "ok": true, "runs_on": "old-mac",
            "says": "runs on old-mac, not here"}]);
        let mut facts_there = facts(true, false);
        let people = had(Kind::Reader, "whereabouts", true);
        facts_there.elsewhere.had.push(people);
        let all = abilities(&data, &facts_there);
        let texts = one(&all, "imessage");
        assert_eq!(texts.state, State::Through);
        assert!(texts.fix.as_ref().unwrap().contains("leave it on old-mac"));
        assert_eq!(one(&all, "whereabouts").state, State::Through);
        assert_eq!(one(&all, "programs").state, State::Untried);
        // Nor once that Mac has gone quiet.
        data["senses"][0]["fix"] = json!("start sense-imessage here");
        let all = abilities(&data, &facts(true, false));
        let texts = one(&all, "imessage");
        assert_eq!(texts.state, State::Not);
        assert!(
            texts
                .fix
                .as_ref()
                .unwrap()
                .contains("can't be brought here")
        );

        // An agent that never had it is told nothing of it.
        let never = Facts {
            elsewhere: Elsewhere::default(),
            ..facts(false, true)
        };
        let all = abilities(&report(), &never);
        assert!(all.iter().all(|a| a.name != "read_chat"), "{all:?}");
    }

    #[test]
    fn a_check_that_could_not_run_is_not_called_working() {
        // Connected, but the sense gave no answer when asked.
        let mut data = report();
        data["senses"][0]["tried"] = json!(false);
        // The tool server is set up and no turn or test has started it.
        data["mcp"]["servers"][0] =
            json!({"name": "notes", "status": "configured", "connected": false});
        data["lanes"] = json!({"outward": {"provider": "p", "model": "m", "complete": true},
            "inner": {"provider": "p", "model": "m", "complete": true}});
        let all = abilities(&data, &facts(false, true));
        for name in ["teams", "notes tools", "models"] {
            assert_eq!(one(&all, name).state, State::Untried, "{name}");
        }

        // The server runs, but nobody could say whether it is signed in: the daemon was not
        // asked, or the server has no way to tell.
        for sign_ins in [Value::Null, json!({})] {
            let mut data = report();
            data["mcp"]["sign_ins"] = sign_ins;
            let mut facts = facts(true, true);
            facts.unseen_sign_ins = vec!["gh:github.com".into()];
            let all = abilities(&data, &facts);
            assert_eq!(one(&all, "notes tools").state, State::Untried);
            assert_eq!(one(&all, "gh:github.com sign-in").state, State::Untried);
            assert_eq!(to_json(&all, &facts.elsewhere)["ok"], false);
        }

        // Everything here works, but what the other machine had isn't known.
        let works = [Ability::new("mail", State::Works, "answers")];
        assert_eq!(to_json(&works, &before(false))["ok"], true);
        for (unknown, says) in [
            (Elsewhere::default(), "agent.json only"),
            (
                Elsewhere {
                    unread: Some("git: gone".into()),
                    ..Elsewhere::default()
                },
                "can't be read from here (git: gone)",
            ),
            (
                Elsewhere {
                    unreadable: 1,
                    ..before(false)
                },
                "can't be read",
            ),
            (
                Elsewhere {
                    older: vec!["old-mac".into()],
                    ..before(false)
                },
                "too old to say",
            ),
            (
                Elsewhere {
                    lost: vec!["old-mac".into()],
                    ..before(false)
                },
                "What worked on old-mac before the key for the machines' notes was replaced",
            ),
            (
                Elsewhere {
                    lost_here: true,
                    ..before(false)
                },
                "on this machine (or the one it was copied from) before the key",
            ),
            (
                Elsewhere {
                    lost: vec!["old-mac".into()],
                    lost_here: true,
                    ..before(false)
                },
                "on old-mac and this machine (or the one it was copied from) before the key",
            ),
        ] {
            assert_eq!(to_json(&works, &unknown)["ok"], false, "{says}");
            assert!(compared(&unknown).contains(says), "{}", compared(&unknown));
        }
    }

    #[test]
    fn what_only_a_person_can_give_is_asked_for_together() {
        let mut facts = facts(false, true);
        facts.readers = ["whereabouts", "read_chat"]
            .map(|name| Reader {
                line: Line {
                    ok: false,
                    fix: Some(format!("give access for {name}")),
                    actor: Some("human-required".into()),
                    ..Line::green(name, "macOS doesn't permit it")
                },
                lacking: true,
                offer: None,
            })
            .into();
        let mut data = report();
        let texts = json!({"sense": "imessage", "ok": true, "says": "connected", "tried": true});
        data["senses"].as_array_mut().unwrap().push(texts);
        let all = abilities(&data, &facts);
        let text = rendered(&all, &facts.elsewhere);
        let (_, asks) = text.split_once("all at once:").unwrap();
        assert!(asks.contains("1. whereabouts: give access for whereabouts"));
        assert!(asks.contains("2. read_chat: give access for read_chat"));
        assert_eq!(text.matches("give access for").count(), 2, "{text}");
        let listed = to_json(&all, &facts.elsewhere);
        assert_eq!(listed["for_a_person"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn a_helper_that_lost_our_fixes_is_on_the_list_and_so_is_one_that_cant_be_read() {
        let listed = |line: Line| {
            let mut data = report();
            data["bluebubbles_fixes"] = line.to_json();
            abilities(&data, &facts(false, true))
        };
        let area = doctor_bluebubbles::AREA;
        let fine = Line::green(area, "our helper is in BlueBubbles");
        assert!(listed(fine).iter().all(|a| a.name != area));

        let all = listed(Line {
            ok: false,
            fix: Some("put it back".into()),
            actor: Some("agent-runnable".into()),
            ..Line::green(area, "BlueBubbles' helper isn't ours")
        });
        let red = one(&all, area);
        assert_eq!(
            (red.state, red.fix.as_deref()),
            (State::Not, Some("put it back"))
        );

        let all = listed(Line {
            unread: true,
            ..Line::green(area, "can't read the helper")
        });
        assert_eq!(one(&all, area).state, State::Untried);
    }

    #[test]
    fn another_logins_offer_of_its_messages_is_the_first_way_to_bring_them() {
        const OFFER: &str = "The login `pat` on this Mac offers you its Messages.";
        let read_chat = |alive: bool| {
            let mut facts = facts(alive, true);
            facts.readers[0].offer = Some(OFFER.into());
            one(&abilities(&report(), &facts), "read_chat").clone()
        };
        let gone = read_chat(false);
        assert_eq!(gone.state, State::Not);
        let fix = gone.fix.unwrap();
        assert!(fix.starts_with(OFFER), "{fix}");
        assert!(
            fix.contains("Otherwise, run `ouro-v2 connect-messages` here"),
            "{fix}"
        );
        let fix = read_chat(true).fix.unwrap();
        assert!(
            fix.starts_with(&format!("if old-mac is going away: {OFFER}")),
            "{fix}"
        );

        // An agent that never had the chats didn't lose them in the move.
        let mut never = facts(false, true);
        never.readers[0].offer = Some(OFFER.into());
        never.elsewhere.had.retain(|had| had.kind != Kind::Reader);
        let all = abilities(&report(), &never);
        assert!(all.iter().all(|a| a.name != "read_chat"), "{all:?}");
    }
}
