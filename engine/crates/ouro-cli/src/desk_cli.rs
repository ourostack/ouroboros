//! `ouro-v2 desk …`: an agent's tasks, tracks, notes and search, from a shell. Each command is one
//! tool of the agent's Desk server, run as `mcp call` would run it ([`crate::mcp_cli::run`]), and
//! prints what Desk answers. Desk checks what it is given, and its refusals say what to fix.
//!
//! `--desk <name>` asks another desk the agent's agent.json names, whose server is `desk-<name>`.
//! `desk friction add` writes a note in Desk's own log. `friction add` is another list: the faults
//! an agent's turns count, close and are reminded of.
//!
//! Hosted Desk's `invite`, `access` and `delete-account` are in [`crate::desk_admin`].

use crate::ax::AxEffect;
use crate::mcp_cli::{Ask, run};
use crate::{ExecResult, Parsed, Usage, arg, flag, has};
use ouro_daemon::Daemon;
use serde_json::{Value, json};

fn usage(p: &Parsed, problem: &str, fix: &str) -> Usage {
    Usage {
        thing: p.command.clone(),
        problem: problem.into(),
        fix: fix.into(),
        valid: Vec::new(),
    }
}

/// `<track>/<slug>` as its two parts.
fn track_and_slug(word: &str) -> Option<(&str, &str)> {
    let (track, slug) = word.split_once('/')?;
    let whole =
        |part: &str| !part.is_empty() && !part.contains('/') && !part.contains(char::is_whitespace);
    (whole(track) && whole(slug)).then_some((track, slug))
}

fn task(p: &Parsed) -> Result<(&str, &str), Usage> {
    track_and_slug(arg(p, "task").unwrap_or_default()).ok_or_else(|| {
        usage(
            p,
            "it needs one task as <track>/<slug>",
            "run `ouro-v2 desk task list` to see them",
        )
    })
}

/// A new task's track and slug: `<track>/<slug>`, or `<slug>` with `--track`.
fn new_task(p: &Parsed) -> Result<(&str, &str), Usage> {
    let word = arg(p, "task").unwrap_or_default();
    match (track_and_slug(word), flag(p, "track")) {
        (Some(both), None) => Ok(both),
        (None, Some(track)) if !word.contains('/') => Ok((track, word)),
        (Some(_), Some(_)) => Err(usage(
            p,
            "the track is given twice",
            "pass <track>/<slug>, or <slug> with --track",
        )),
        _ => Err(usage(
            p,
            "it needs the new task's track as well as its slug",
            "pass <track>/<slug>, or <slug> with --track; `ouro-v2 desk task list` shows each task's track",
        )),
    }
}

/// The Desk tool a command is, and what it is given.
fn request(p: &Parsed) -> Result<(&'static str, Value), Usage> {
    let word = |name: &str| arg(p, name).unwrap_or_default().trim();
    Ok(match p.command.as_str() {
        "desk task list" => {
            let mut filters = json!({"kind": "task"});
            for name in ["track", "status"] {
                if let Some(value) = flag(p, name) {
                    filters[name] = json!(value);
                }
            }
            ("desk_search", json!({"filters": filters}))
        }
        "desk task new" => {
            let (track, slug) = new_task(p)?;
            let title = flag(p, "title").unwrap_or(slug);
            (
                "task_create",
                json!({"track": track, "slug": slug, "title": title}),
            )
        }
        "desk task done" => {
            let (track, slug) = task(p)?;
            let evidence = match (flag(p, "pr"), flag(p, "commit")) {
                (Some(url), None) => json!({"kind": "pr", "ref": url}),
                (None, Some(sha)) => json!({"kind": "commit", "ref": sha}),
                _ => {
                    return Err(usage(
                        p,
                        "it needs one piece of evidence that the work was delivered",
                        "pass --pr <url> for the pull request, or --commit <sha> for the pushed commit",
                    ));
                }
            };
            (
                "task_update",
                json!({"track": track, "slug": slug, "status": "done", "evidence": evidence}),
            )
        }
        "desk task archive" => {
            let (track, slug) = task(p)?;
            let mut input = json!({"track": track, "slug": slug});
            if has(p, "cancelled") {
                input["outcome"] = json!("cancelled");
            }
            ("task_archive", input)
        }
        "desk task show" => {
            let (track, slug) = task(p)?;
            ("desk_context", json!({"track": track, "slug": slug}))
        }
        "desk track new" => (
            "track_create",
            json!({"slug": word("slug"), "title": flag(p, "title"), "scope": flag(p, "scope")}),
        ),
        // Desk doesn't index a track's own card, so a track is seen through its tasks.
        "desk track show" => (
            "desk_search",
            json!({"filters": {"kind": "task", "track": word("slug")}}),
        ),
        "desk friction add" => ("friction_add", json!({"body": word("note")})),
        "desk lesson add" => (
            "lesson_add",
            json!({"scope": flag(p, "scope"), "topic": flag(p, "topic"), "body": word("lesson")}),
        ),
        "desk search" => ("desk_search", json!({"query": word("query")})),
        "desk recall" => ("desk_recall", json!({"topic": word("topic")})),
        "desk doctor" => ("desk_doctor", json!({})),
        "desk reindex" => ("desk_doctor", json!({"reindex": true})),
        _ => ("desk_status", json!({})),
    })
}

fn is_desk_name(name: &str) -> bool {
    let edge = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit();
    name.len() <= 32
        && name.starts_with(edge)
        && name.ends_with(edge)
        && name.chars().all(|c| edge(c) || c == '-')
}

pub(crate) fn desk(p: &Parsed, daemon: &Daemon) -> Result<ExecResult, Usage> {
    let (tool, input) = request(p)?;
    let server = match flag(p, "desk") {
        None => "desk".to_string(),
        Some(name) if is_desk_name(name) => format!("desk-{name}"),
        Some(name) => {
            return Err(usage(
                p,
                &format!("`{name}` isn't a desk's name"),
                "use the lowercase name from `desks` in the agent's agent.json",
            ));
        }
    };
    let ask = Ask {
        action: &p.command,
        effect: AxEffect::Private,
        server: &server,
        tool,
        input,
    };
    Ok(run(ask, daemon))
}
