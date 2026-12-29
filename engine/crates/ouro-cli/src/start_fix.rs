//! What to do when a daemon can't start, chosen by what stopped it.

use crate::ax::TOOL_NAME;
use crate::backup_cli;
use crate::memory_cli::shell_word;
use ouro_arc::{ArcError, bundle_db_path};
use ouro_daemon::DaemonError;
use std::path::Path;

/// The fix for `error`, which stopped the daemon of the agent at `root` from starting.
pub(crate) fn fix(root: &Path, error: &DaemonError) -> String {
    let scope = format!("--bundle {}", shell_word(&root.display().to_string()));
    match error {
        DaemonError::Address(_) => "pass a valid loopback `--addr 127.0.0.1:<port>`".into(),
        DaemonError::Arc(error) => database(root, &scope, error),
        _ => format!("run `{TOOL_NAME} doctor {scope}` and fix what it names, then retry"),
    }
}

fn database(root: &Path, scope: &str, error: &ArcError) -> String {
    let path = bundle_db_path(root);
    let db = path.display();
    if path.is_dir() {
        return replace(
            root,
            scope,
            &format!("`{db}` is a folder, and the agent's database should be a file there"),
            "that folder",
        );
    }
    if error.is_damaged() {
        return replace(
            root,
            scope,
            &format!("the agent's database, `{db}`, can't be read"),
            "`ouro.db`, with `ouro.db-wal` and `ouro.db-shm` if they're there,",
        );
    }
    if error.is_busy() {
        return format!(
            "another process is using the agent's database, `{db}`; let it finish, then run `{TOOL_NAME} up {scope}` again"
        );
    }
    if let ArcError::SchemaTooNew { .. } = error {
        return format!(
            "a newer {TOOL_NAME} wrote the agent's database, `{db}`; run `{TOOL_NAME} update`, then `{TOOL_NAME} up {scope}`"
        );
    }
    let keep = format!("keep the agent's database, `{db}`, where it is");
    if error.is_out_of_reach() {
        return format!(
            "{keep}; make sure this user can read and write it and its folder, and that the disk has room, then run `{TOOL_NAME} up {scope}`"
        );
    }
    format!("{keep}, and run `{TOOL_NAME} doctor {scope}`")
}

/// How to put a backup where `what` is wrong, keeping `old`. The agent is stopped first, or
/// launchd or systemd could start it with an empty database halfway through.
fn replace(root: &Path, scope: &str, what: &str, old: &str) -> String {
    let db = bundle_db_path(root);
    let db = db.display();
    let start = format!(
        "{what}. Don't delete it: it may hold what the agent knows. Run `{TOOL_NAME} down {scope}`"
    );
    match backup_cli::newest(root) {
        Some(backup) => format!(
            "{start}, then `{TOOL_NAME} backup verify {}`. If that backup is good, move {old} to a folder you keep, copy the backup to `{db}` and run `{TOOL_NAME} up {scope}`. Anything newer than the backup is only in what you moved",
            shell_word(&backup.display().to_string())
        ),
        None => format!(
            "{start} and move {old} to a folder you keep. There's no backup in `{}`, so look for a copy of the database elsewhere, such as Time Machine, and put it at `{db}`. Then run `{TOOL_NAME} up {scope}`. With nothing there, the agent starts with a new, empty database",
            backup_cli::backups_dir(root).display()
        ),
    }
}
