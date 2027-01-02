//! `version`, `whoami` and `changelog`: which builds are here, which agent this is, and what each
//! release changed. They read only what is on this computer, and need no daemon.

use crate::ax::{AxRef, OutcomeBuilder, Postcondition, TOOL_NAME};
use crate::backup_cli::reply;
use crate::{ExecResult, Parsed, Usage, failure, flag, previous, resolve_bundle_dir, updater};
use ouro_core::build;
use ouro_daemon::ReleaseNotes;
use serde_json::{Value, json};

/// `version`, and `--version`, which scripts read and which stays one line.
pub(crate) fn version(p: &Parsed) -> ExecResult {
    let alone = p.invoked_as == "--version";
    let tool = if alone {
        TOOL_NAME
    } else {
        updater::program_name()
    };
    let mut text = build::describe(tool);
    let mut out = OutcomeBuilder::done("version", &text);
    out.postcondition = Postcondition {
        checked: true,
        holds: Some(true),
        how: "reported compiled ouro-v2 version".into(),
    };
    let mut info = ouro_daemon::installation::current();
    info["tool"] = json!(TOOL_NAME);
    if (p.json || !alone)
        && let Ok(dir) = updater::default_install_dir()
    {
        let (kept, hold) = previous::info(&dir, ouro_core::Clock::now_ms(&ouro_core::SystemClock));
        if !alone {
            text.push_str(&way_back(tool, &kept, &hold));
        }
        info["previous"] = kept;
        info["hold"] = hold;
    }
    out.data = Some(info);
    reply(out, text)
}

/// The build `rollback` returns to, and how long updates wait, as `ouro version` words them.
fn way_back(tool: &str, kept: &Value, hold: &Value) -> String {
    let commit: String = kept["commit"]
        .as_str()
        .unwrap_or_default()
        .chars()
        .take(9) // told: a commit's usual short form, and --json has it whole
        .collect();
    let earlier = match kept["version"].as_str() {
        _ if kept.is_null() => "nothing, no earlier build is kept".into(),
        Some(version) => format!("{version} ({commit})"),
        None => commit,
    };
    let mut text = format!("\n  {tool} rollback returns to: {earlier}");
    if let Some(until) = hold["until"].as_str() {
        text.push_str(&format!(
            "\n  stays on this version until {until}, then updates again; {tool} update ends the wait now"
        ));
    }
    text
}

/// `whoami`: the agent a command run here is about, and where it lives.
pub(crate) fn whoami(p: &Parsed) -> Result<ExecResult, Usage> {
    let root = match resolve_bundle_dir(p) {
        Ok(root) => root,
        Err(Ok(outcome)) => return Ok(reply(*outcome, String::new())),
        Err(Err(usage)) => return Err(usage),
    };
    if !root.join("agent.json").is_file() {
        let problem = format!("{} has no agent.json, so it isn't an agent", root.display());
        let fix = "name the agent with `--agent <name>`, or its folder with `--bundle <path/to/agent.ouro>`";
        let refused = failure("whoami", "bundle_unreadable", problem, fix.into());
        return Ok(reply(refused, String::new()));
    }
    // The folder's name is the one `--agent` takes.
    let agent = root.file_stem().unwrap_or_default().to_string_lossy();
    let (home, bones) = (root.display().to_string(), build::VERSION);
    let mut out = OutcomeBuilder::done("whoami", format!("{agent}, in {home}"));
    out.target = Some(AxRef {
        kind: "agent".into(),
        id: agent.to_string(),
        name: None,
    });
    out.data = Some(json!({"agent": agent, "home": home, "bones": bones}));
    let text = format!("agent: {agent}\nhome: {home}\nbones: {bones}");
    Ok(reply(out, text))
}

/// `changelog`: the notes of each release this build knows, newest first.
pub(crate) fn changelog(p: &Parsed) -> Result<ExecResult, Usage> {
    let from = flag(p, "from");
    if let Some(from) = from.filter(|from| updater::parse_version(from).is_none()) {
        return Err(Usage {
            thing: "--from".into(),
            problem: format!("`{from}` isn't a version"),
            fix: format!(
                "give one as `{} version` shows it, such as `--from v2-2.0.1`",
                updater::program_name()
            ),
            valid: vec!["v2-<semver>".into()],
        });
    }
    let notes = newer(ouro_daemon::release_notes(), from);
    let text = if notes.is_empty() {
        "no changelog entries found.".to_string()
    } else {
        notes.iter().map(shown).collect::<Vec<_>>().join("\n\n")
    };
    let summary = match notes.len() {
        0 => text.clone(),
        1 => "1 release has notes".into(),
        n => format!("{n} releases have notes"),
    };
    let mut out = OutcomeBuilder::done("changelog", summary);
    out.data = Some(json!({"versions": notes}));
    Ok(reply(out, text))
}

/// The releases after `from` that changed something.
fn newer(mut notes: Vec<ReleaseNotes>, from: Option<&str>) -> Vec<ReleaseNotes> {
    notes.retain(|release| {
        !release.changes.is_empty()
            && from.is_none_or(|from| {
                updater::compare_versions(&release.version, from).is_some_and(|o| o.is_gt())
            })
    });
    notes
}

fn shown(release: &ReleaseNotes) -> String {
    let changes: String = release.changes.iter().map(|c| format!("\n- {c}")).collect();
    format!("## {}{changes}", release.version)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn notes() -> Vec<ReleaseNotes> {
        [
            ("v2-2.0.10", &["Ten a.", "Ten b."][..]),
            ("v2-2.0.9", &[]),
            ("v2-2.0.8", &["Eight."]),
        ]
        .map(|(version, changes)| ReleaseNotes {
            version: version.into(),
            changes: changes.iter().map(ToString::to_string).collect(),
        })
        .into()
    }

    #[test]
    fn notes_are_those_of_releases_after_the_one_named() {
        let said = |from| {
            newer(notes(), from)
                .iter()
                .map(shown)
                .collect::<Vec<_>>()
                .join("\n\n")
        };
        let ten = "## v2-2.0.10\n- Ten a.\n- Ten b.";
        assert_eq!(said(None), format!("{ten}\n\n## v2-2.0.8\n- Eight."));
        assert_eq!(said(Some("v2-2.0.8")), ten);
        assert_eq!(said(Some("v2-2.0.10")), "");
    }

    #[test]
    fn a_way_back_names_the_kept_build_and_how_long_updates_wait() {
        let nothing = "\n  ouro rollback returns to: nothing, no earlier build is kept";
        assert_eq!(way_back("ouro", &Value::Null, &Value::Null), nothing);
        let source = json!({"commit": "0123456789abcdef", "version": null});
        assert_eq!(
            way_back("ouro", &source, &Value::Null),
            "\n  ouro rollback returns to: 012345678"
        );
        let release = json!({"commit": "0123456789abcdef", "version": "v2-2.0.3"});
        let hold = json!({"from": "v2-2.0.4", "until": "2027-01-09T00:00:00Z"});
        assert_eq!(
            way_back("ouro-v2", &release, &hold),
            "\n  ouro-v2 rollback returns to: v2-2.0.3 (012345678)\n  stays on this version until 2027-01-09T00:00:00Z, then updates again; ouro-v2 update ends the wait now"
        );
    }
}
