//! `ouro-v2 doctor --moved`: after a move, what the agent can do on this machine, what it can't and
//! how to bring it, and what couldn't be tried.
//!
//! What it should be able to do is what `agent.json` sets up and what its other machines' notes
//! say worked there ([`copies::had_elsewhere`]). What it can do here is the live probe's word, and
//! a thing nothing tried is never said to work.

use crate::doctor_report::{Line, is_desk_server, lines};
use ouro_daemon::Daemon;
use ouro_daemon::heart::copies::{self, Elsewhere, For, Had, Kind};
use ouro_daemon::nerves::imessage_health::age_text;
use serde_json::{Value, json};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    Works,
    /// It doesn't work on this machine, though another may still do it.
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
}

/// What the list needs beside doctor's report.
struct Facts {
    elsewhere: Elsewhere,
    /// The tool servers `agent.json` and the plugins set up.
    servers: Vec<String>,
    readers: Vec<Reader>,
    mac: bool,
}

/// Red lines of doctor's that are about being on this machine, beside those each ability has.
const OF_THE_MACHINE: [&str; 4] = ["database", "custody", "macos", "tools"];

pub(crate) fn run(daemon: &Daemon, agent: &str) -> (Value, String) {
    let root = daemon.bundle().root();
    if let Some((_, client)) = crate::live_client_for(root) {
        // One that doesn't start is on the list as such.
        let _ = client.start_mcp_servers();
    }
    let data = crate::doctor_report::report(daemon, agent, true);
    let status = crate::live_status_for(root);
    let facts = Facts {
        elsewhere: copies::had_elsewhere(root, daemon.clock().now_ms()),
        servers: daemon.mcp_entries().0.into_iter().map(|s| s.name).collect(),
        // Without the other machines, since what one of them does is what a move loses.
        readers: crate::doctor_tools::one_mac(daemon, status.as_ref(), &json!([]), true)
            .into_iter()
            .map(|tool| Reader {
                lacking: tool.lacking,
                line: tool.line,
            })
            .collect(),
        mac: cfg!(target_os = "macos"),
    };
    let all = abilities(&data, &facts);
    let compared = compared(&facts.elsewhere);
    (
        to_json(&all, &facts.elsewhere),
        render(agent, &all, &compared),
    )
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
        self.state != State::Works && self.actor.as_deref() == Some("human-required")
    }
}

fn abilities(data: &Value, facts: &Facts) -> Vec<Ability> {
    let lines = lines(data);
    let empty = Vec::new();
    let mut all: Vec<Ability> = Vec::new();

    let senses = data["senses"].as_array().unwrap_or(&empty);
    for sense in senses {
        all.push(of_sense(sense, &lines, &facts.elsewhere));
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
    let of_the_machine = |l: &&Line| !l.ok && OF_THE_MACHINE.contains(&l.area.as_str());
    let of_the_machine = lines.iter().filter(of_the_machine);
    all.extend(of_the_machine.map(|l| Ability::of(&l.area, State::Not, l)));

    // Tools of the machine it came from that nothing here knows of. An older machine's may have
    // been taken away since.
    for had in facts.elsewhere.had.iter().filter(|h| h.latest) {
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
    if let Some(had) = had.filter(|_| ability.state != State::Works) {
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

fn of_sense(sense: &Value, lines: &[Line], elsewhere: &Elsewhere) -> Ability {
    let name = text(&sense["sense"]);
    if let Some(on) = sense["runs_on"].as_str() {
        let fix = sense["fix"].as_str().map_or_else(
            || {
                format!(
                    "to bring it here, stop sense-{name} on {on} first and then start it here: with both on, two copies could answer the same person"
                )
            },
            str::to_string,
        );
        return Ability::new(name, State::Not, text(&sense["says"])).fix(fix);
    }
    let mut own = lines.iter().filter(|l| l.area == name);
    let red = own.clone().find(|l| !l.ok);
    let had = elsewhere.find(Kind::Sense, &name);
    if let Some(red) = red {
        // With no daemon to ask, nothing is known of the sense itself.
        let state = if sense["code"] == "daemon_not_running" {
            State::Untried
        } else {
            State::Not
        };
        return with_had(Ability::of(name, state, red), had);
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
    untried.says += "; it gave no answer to a live test";
    let fix = format!("send the agent something through {name} and see that it answers");
    with_had(untried.fix(fix), had)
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
    let says = if said[name]["authenticated"] == true {
        format!("running here with {tools} tools, and signed in")
    } else {
        format!("running here with {tools} tools; it has no way to say whether it is signed in")
    };
    Ability::new(here, State::Works, says)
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
        let left = if !facts.mac {
            let what = match tool {
                For::Whereabouts => "Find My",
                _ => "Messages",
            };
            let fix = format!(
                "it can't be brought here. Keep a copy of the agent running on a Mac that has it, which then answers `{name}` for this machine too"
            );
            Ability::new(name, State::Not, format!("needs {what}, which only a Mac has")).fix(fix)
        } else if tool == For::Whereabouts {
            Ability::new(name, State::Not, "this Mac's iMessage sense doesn't look in Find My")
                .fix("connect the iMessage sense here (its own line says how), then run this again: it says what Find My access is missing")
        } else {
            Ability::new(name, State::Not, "this Mac has no reader for your person's own chats")
                .fix("run `ouro-v2 connect-messages` here, if your person, not you, is signed in to Messages on this Mac; otherwise on the Mac where they are, with a copy of the agent running there")
        };
        Some(with_had(left, Some(had)))
    });
    all.into_iter().flatten().collect()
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
    let mut says = if elsewhere.machines.is_empty() {
        "Compared with agent.json only: no other machine's record of what worked there is here yet. The running daemon fetches it within a minute or so of its start.".to_string()
    } else {
        format!(
            "Compared with agent.json and what last worked on {}.",
            elsewhere.machines.join(", ")
        )
    };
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
        State::Not => "not_here",
        State::Untried => "untried",
    };
    let count = |s: State| all.iter().filter(|a| a.state == s).count();
    json!({
        "ok": count(State::Not) == 0,
        "works": count(State::Works),
        "not_here": count(State::Not),
        "untried": count(State::Untried),
        "abilities": all.iter().map(|a| json!({
            "name": a.name, "state": state(a.state), "says": a.says, "fix": a.fix, "actor": a.actor,
        })).collect::<Vec<_>>(),
        "for_a_person": all.iter().filter(|a| a.needs_person()).map(|a| json!({
            "name": a.name, "ask": a.fix,
        })).collect::<Vec<_>>(),
        "compared_with": {"machines": elsewhere.machines, "unreadable": elsewhere.unreadable, "off": elsewhere.off},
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
    parts.push(match of("works") {
        1 => "1 works".into(),
        n => format!("{n} work"),
    });
    parts.join(", ")
}

fn render(agent: &str, all: &[Ability], compared: &str) -> String {
    let mut out = vec![compared.to_string()];
    for (state, title) in [
        (State::Not, "Doesn't work here:"),
        (State::Untried, "Couldn't be tried:"),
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
    format!(
        "{agent}: {}\n{}",
        headline(&to_json(all, &Elsewhere::default())),
        out.join("\n")
    )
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
            latest: true,
        }
    }

    /// An agent with mail, a tool server and a reader, all working on the Mac it came from.
    fn before(alive: bool) -> Elsewhere {
        Elsewhere {
            had: vec![
                had(Kind::Sense, "mail", alive),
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
        }];
        Facts {
            elsewhere: before(alive),
            servers: vec!["notes".into()],
            readers,
            mac,
        }
    }

    /// The report here, with mail and the tool server answering.
    fn report() -> Value {
        json!({
            "senses": [{"sense": "mail", "ok": true, "says": "connected; its inbox answers", "tried": true}],
            "mcp": {"servers": [{"name": "notes", "status": "connected", "connected": true, "tools_count": 2}],
                "sign_ins": {}},
        })
    }

    fn one<'a>(all: &'a [Ability], name: &str) -> &'a Ability {
        let found: Vec<_> = all.iter().filter(|a| a.name == name).collect();
        assert_eq!(found.len(), 1, "{name} in {all:?}");
        found[0]
    }

    #[test]
    fn what_worked_before_is_tried_on_the_new_machine() {
        let all = abilities(&report(), &facts(false, true));
        assert_eq!(one(&all, "mail").state, State::Works);
        assert_eq!(one(&all, "notes tools").state, State::Works);

        // Each fails here, though it worked there.
        let mut data = report();
        data["senses"][0] = json!({"sense": "mail", "ok": false, "code": "sense_disconnected",
            "says": "sense-mail isn't connected", "fix": "start it", "actor": "agent-runnable"});
        data["mcp"]["sign_ins"] = json!({"notes": {"authenticated": false}});
        let all = abilities(&data, &facts(false, true));
        let mail = one(&all, "mail");
        assert_eq!(
            (mail.state, mail.says.as_str(), mail.fix.as_deref()),
            (
                State::Not,
                "sense-mail isn't connected; old-mac had it 3 h ago",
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
        let all = abilities(&report(), &facts);
        assert_eq!(one(&all, "bank tools").state, State::Not);
        assert!(all.iter().all(|a| a.name != "voice"), "{all:?}");
    }

    #[test]
    fn a_reader_left_behind_is_named() {
        for alive in [false, true] {
            let facts = facts(alive, true);
            let all = abilities(&report(), &facts);
            let reader = one(&all, "read_chat");
            assert_eq!(reader.state, State::Not, "the old Mac may go: {reader:?}");
            assert!(reader.says.contains("old-mac"), "{reader:?}");
            let text = render("twin", &all, &compared(&facts.elsewhere));
            assert!(text.contains("1 doesn't work here"), "{text}");
            assert!(text.contains("connect-messages"), "{text}");
        }

        // From a Mac to Linux it can't come along at all.
        let all = abilities(&report(), &facts(false, false));
        let reader = one(&all, "read_chat");
        assert_eq!(reader.state, State::Not);
        assert!(reader.says.contains("only a Mac has"), "{reader:?}");
        assert!(reader.fix.as_ref().unwrap().contains("Keep a copy"));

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
        for name in ["mail", "notes tools", "models"] {
            assert_eq!(one(&all, name).state, State::Untried, "{name}");
        }

        // The server runs, but nobody could say whether it is signed in.
        let mut data = report();
        data["mcp"]["sign_ins"] = Value::Null;
        let all = abilities(&data, &facts(false, true));
        assert_eq!(one(&all, "notes tools").state, State::Untried);

        // No daemon answers.
        let data = json!({"senses": [{"sense": "mail", "ok": false, "code": "daemon_not_running",
            "says": "the daemon isn't running", "fix": "start it", "actor": "agent-runnable"}]});
        let all = abilities(&data, &facts(false, true));
        assert_eq!(one(&all, "mail").state, State::Untried);
        assert_eq!(one(&all, "notes tools").state, State::Untried);

        let unread = Elsewhere {
            unreadable: 1,
            ..Elsewhere::default()
        };
        let says = compared(&unread);
        assert!(says.contains("agent.json only"), "{says}");
        assert!(says.contains("can't be read"), "{says}");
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
            })
            .into();
        let mut data = report();
        let texts = json!({"sense": "imessage", "ok": true, "says": "connected", "tried": true});
        data["senses"].as_array_mut().unwrap().push(texts);
        let all = abilities(&data, &facts);
        let text = render("twin", &all, "");
        let (_, asks) = text.split_once("all at once:").unwrap();
        assert!(asks.contains("1. whereabouts: give access for whereabouts"));
        assert!(asks.contains("2. read_chat: give access for read_chat"));
        assert_eq!(text.matches("give access for").count(), 2, "{text}");
        let listed = to_json(&all, &facts.elsewhere);
        assert_eq!(listed["for_a_person"].as_array().unwrap().len(), 2);
    }
}
