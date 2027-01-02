//! `ouro-v2 habit list` and `habit create`: the jobs an agent runs on a rhythm, from a shell.
//!
//! A habit is a file, `habits/<name>.md`. A running daemon looks at those files before each of the
//! scheduler's rounds, so creating one is writing its file, and the daemon needs no message. `list`
//! shows what the scheduler goes by ([`Daemon::habits`]), so it has the built-in habits too, and a
//! file that defines no habit says so.
//!
//! What both print as text is what the Node `ouro` prints, which scripts read.

use crate::ax::{AxRef, OutcomeBuilder, Postcondition, TOOL_NAME};
use crate::memory_cli::{agent_ref, count, finish};
use crate::{ExecResult, Parsed, Usage, arg, failure, flag};
use ouro_arc::{
    ArcStore, Record, ScheduleExpr, bundle_db_path, extract_habit_last_run_ms,
    extract_habit_schedule_str, extract_habit_status, format_iso8601_utc,
    is_operational_habit_file,
};
use ouro_daemon::Daemon;
use serde_json::{Value, json};
use std::io::Write;
use std::path::Path;

const LIST: &str = "habit list";
const CREATE: &str = "habit create";

/// The habits the scheduler goes by, and the store that knows when they ran; `None` before the
/// agent's first start makes it.
fn habits(
    daemon: &Daemon,
    action: &str,
) -> Result<(Vec<Record>, Option<ArcStore>), Box<OutcomeBuilder>> {
    let path = bundle_db_path(daemon.bundle().root());
    let read = ArcStore::open_for_status(&path)
        .and_then(|store| Ok((daemon.habits(store.as_ref())?, store)));
    read.map_err(|e| {
        Box::new(failure(
            action,
            "arc_store_error",
            format!("the agent's database can't be read: {e}"),
            format!("run `{TOOL_NAME} doctor`, which checks the bundle, then retry"),
        ))
    })
}

/// A habit as `list` shows it. `degraded` is the Node program's word for one that can't run.
fn shown(daemon: &Daemon, store: Option<&ArcStore>, habit: &Record, now_ms: u64) -> Value {
    let due = store.map(|store| store.habit_due(habit, now_ms));
    let cadence = extract_habit_schedule_str(&habit.body);
    let unreadable = cadence
        .as_deref()
        .is_some_and(|cadence| ScheduleExpr::parse(cadence).is_err());
    // A built-in habit's record starts with the time it was stored, which isn't a run.
    let built_in = habit.body["file"]
        .as_str()
        .is_some_and(|file| daemon.bundle().habits.iter().all(|h| h.file != file));
    let ran = store
        .and_then(|store| store.list_habit_receipts(Some(&habit.id)).ok())
        .and_then(|receipts| receipts.into_iter().find(|r| r.kind == "habit"))
        .map(|r| r.ran_at_ms);
    let written = extract_habit_last_run_ms(&habit.body).filter(|_| !built_in);
    let status = match unreadable {
        true => "degraded",
        false => extract_habit_status(&habit.body),
    };
    json!({
        "name": habit.id,
        "title": habit.body["title"],
        "cadence": cadence,
        "status": status,
        "degraded_reason": unreadable.then_some("invalid_cadence"),
        "last_run": ran.max(written).map(format_iso8601_utc),
        "next_run": due.and_then(|due| due.next_ms).map(format_iso8601_utc),
        "built_in": built_in,
    })
}

pub(crate) fn list(daemon: &Daemon, agent: &str) -> ExecResult {
    let redactor = daemon.redactor();
    let (records, store) = match habits(daemon, LIST) {
        Ok(read) => read,
        Err(failed) => return finish(*failed, "", &redactor),
    };
    let now_ms = daemon.clock().now_ms();
    let mut all: Vec<Value> = records
        .iter()
        .map(|habit| shown(daemon, store.as_ref(), habit, now_ms))
        .collect();
    for habit in &daemon.bundle().habits {
        let name = habit.file.strip_suffix(".md").unwrap_or(&habit.file);
        if is_operational_habit_file(&habit.file) || records.iter().any(|r| r.id == name) {
            continue;
        }
        all.push(json!({
            "name": name,
            "title": habit.title,
            "cadence": null,
            "status": "degraded",
            "degraded_reason": if habit.frontmatter.is_empty() { "no_frontmatter" } else { "invalid_name" },
            "last_run": null,
            "next_run": null,
            "built_in": false,
        }));
    }
    all.sort_by(|a, b| a["name"].as_str().cmp(&b["name"].as_str()));
    let lines: Vec<String> = all
        .iter()
        .map(|habit| {
            let text = |key: &str, none: &'static str| {
                crate::ax::one_line(habit[key].as_str().unwrap_or(none))
            };
            let why = habit["degraded_reason"]
                .as_str()
                .map(|why| format!("  degradedReason={why}"))
                .unwrap_or_default();
            format!(
                "{}  cadence={}  status={}{why}  lastRun={}",
                text("name", ""),
                text("cadence", "none"),
                text("status", "active"),
                text("last_run", "never"),
            )
        })
        .collect();
    let mut out = OutcomeBuilder::done(
        LIST,
        format!("{agent} has {}", count(all.len(), "habit", "habits")),
    );
    out.target = Some(agent_ref(agent));
    out.postcondition = Postcondition {
        checked: true,
        holds: Some(true),
        how: "read habits/, the built-in habits and what the agent's database says of their runs"
            .into(),
    };
    out.data = Some(json!({"habits": all}));
    let text = match lines.is_empty() {
        true => "no habits found".to_string(),
        false => lines.join("\n"),
    };
    finish(out, &text, &redactor)
}

fn usage(thing: &str, problem: String, fix: &str) -> Usage {
    Usage {
        thing: thing.into(),
        problem,
        fix: fix.into(),
        valid: Vec::new(),
    }
}

/// The Node program's rule for a habit's name.
fn is_name(name: &str) -> bool {
    name.starts_with(|c: char| c.is_ascii_alphanumeric())
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

/// Puts `text` at `path`, whole or not at all; `false` when something is there already.
fn write_new(path: &Path, text: &str) -> std::io::Result<bool> {
    let dir = path.parent().unwrap_or(path);
    std::fs::create_dir_all(dir)?;
    let mut file = tempfile::NamedTempFile::new_in(dir)?;
    file.write_all(text.as_bytes())?;
    file.as_file().sync_all()?;
    match file.persist_noclobber(path) {
        Ok(_) => Ok(true),
        Err(e) if e.error.kind() == std::io::ErrorKind::AlreadyExists => Ok(false),
        Err(e) => Err(e.error),
    }
}

pub(crate) fn create(p: &Parsed, daemon: &Daemon) -> Result<ExecResult, Usage> {
    let redactor = daemon.redactor();
    let name = arg(p, "name").unwrap_or_default();
    if !is_name(name) {
        return Err(usage(
            "name",
            format!("`{name}` can't name a habit's file"),
            "use letters, digits, `-`, `_` and `.`, starting with a letter or digit, such as `daily-reflection`",
        ));
    }
    let file = format!("{name}.md");
    if is_operational_habit_file(&file) {
        return Err(usage(
            "name",
            format!("habits/{file} would be read as notes, so it would never run"),
            "choose a name that isn't `readme`, `index` or `changelog` and doesn't end in `log`, `ledger` or `receipts`",
        ));
    }
    let cadence = flag(p, "cadence").map(str::trim);
    if let Some(cadence) = cadence
        && (cadence.contains(char::is_control) || ScheduleExpr::parse(cadence).is_err())
    {
        return Err(usage(
            "--cadence",
            format!("`{}` isn't a rhythm", crate::ax::one_line(cadence)),
            "use an interval like `30m` or `1d`, or a cron in UTC like `0 4 * * *`",
        ));
    }
    let path = daemon.bundle().root().join("habits").join(&file);
    let (known, _) = match habits(daemon, CREATE) {
        Ok(read) => read,
        Err(failed) => return Ok(finish(*failed, "", &redactor)),
    };
    // A file named like a built-in habit would take its place, and its instructions with it.
    let taken = known.iter().any(|h| h.id.eq_ignore_ascii_case(name));
    let made = format_iso8601_utc(daemon.clock().now_ms());
    let rhythm = cadence
        .map(|c| format!("cadence: {c}\n"))
        .unwrap_or_default();
    let text = format!(
        "---\ntitle: {name}\n{rhythm}status: active\ncreated: {made}\n---\n\nHabit: {name}\n"
    );
    let written = match taken {
        true => Ok(false),
        false => write_new(&path, &text),
    };
    let created = match written {
        Ok(created) => created,
        Err(e) => {
            let out = failure(
                CREATE,
                "habit_write_failed",
                format!("`{}` can't be written: {e}", path.display()),
                "make the agent's habits folder writable, then retry".into(),
            );
            return Ok(finish(out, "", &redactor));
        }
    };
    let (summary, text, how) = if created {
        (
            format!(
                "created habits/{file}. Write what it should do under its header; a running agent reads it within half a minute"
            ),
            format!("created: {}", path.display()),
            "wrote the new file whole, where none was",
        )
    } else {
        (
            format!("the agent already has a habit `{name}`, so nothing was changed"),
            // The Node program says this and exits with 0, and scripts make sure of a habit so.
            format!("error: habit '{name}' already exists"),
            "found a habit by that name and wrote nothing",
        )
    };
    let mut out = OutcomeBuilder::done(CREATE, summary);
    out.target = Some(AxRef {
        kind: "habit".into(),
        id: name.to_string(),
        name: None,
    });
    out.postcondition = Postcondition {
        checked: true,
        holds: Some(true),
        how: how.into(),
    };
    out.data = Some(json!({
        "name": name,
        "created": created,
        "path": created.then(|| path.display().to_string()),
        "cadence": cadence.filter(|_| created),
    }));
    Ok(finish(out, &text, &redactor))
}
