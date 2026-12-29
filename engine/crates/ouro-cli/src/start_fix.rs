//! What to do when a daemon can't start, chosen by what stopped it.

use crate::ax::TOOL_NAME;
use crate::backup_cli;
use crate::memory_cli::shell_word;
use ouro_arc::{ArcError, bundle_db_path};
use ouro_daemon::DaemonError;
use std::path::Path;

/// The fix for `error`, which stopped the daemon of the agent at `root` from starting on the
/// address somebody chose, if they chose one.
pub(crate) fn fix(root: &Path, chosen: Option<&str>, error: &DaemonError) -> String {
    let scope = format!("--bundle {}", shell_word(&root.display().to_string()));
    match (error, chosen) {
        (DaemonError::Address(_), Some(_)) => {
            "leave out `--addr` to use any free port on this computer, or pass another port as `--addr 127.0.0.1:<port>`".into()
        }
        (DaemonError::Address(_), None) => format!(
            "{TOOL_NAME} listens on 127.0.0.1, which only this computer can reach; let it, if a sandbox or security software stops it, and close programs if too many files are open. Then start the agent again"
        ),
        (DaemonError::Arc(error), _) => database(root, &scope, error),
        _ => format!("run `{TOOL_NAME} doctor {scope}` and fix what it names, then retry"),
    }
}

fn database(root: &Path, scope: &str, error: &ArcError) -> String {
    let path = bundle_db_path(root);
    let db = path.display();
    let keep = format!("keep the agent's database, `{db}`, where it is");
    if path.is_dir() {
        return replace(
            root,
            scope,
            &format!("`{db}` is a folder, and the agent's database should be a file there"),
        );
    }
    if error.is_busy() {
        return format!(
            "another process is using the agent's database, `{db}`; let it finish, then start the agent again"
        );
    }
    match error {
        ArcError::SchemaTooNew { .. } => format!(
            "{keep}. A newer {TOOL_NAME} wrote it: run `{TOOL_NAME} update`, then start the agent again"
        ),
        ArcError::Invalid {
            what: "journal mode",
            ..
        } => format!(
            "the disk that holds the agent's database, `{db}`, can't run it, as some network drives can't. Run `{TOOL_NAME} down {scope}`, move the whole folder `{}` to a disk in this computer, and start the agent with `--bundle` and its new place. If it started by itself at login, or you used its name, that still looks in the old place",
            root.display()
        ),
        _ if error.is_out_of_reach() => format!(
            "{keep}. Make sure this user can read and write it, any file beside it whose name starts with `ouro.db-`, and their folder. None of those files may be a folder, or a link to something that isn't there. Make sure the disk has room, then start the agent again"
        ),
        _ if error.is_damaged() => replace(
            root,
            scope,
            &format!("the agent's database, `{db}`, can't be read"),
        ),
        // The file may be fine: a passing fault, or one of ours, is no reason to go back to an
        // older copy.
        _ => format!(
            "{keep}, since it may be fine. Start the agent again. If it stops the same way, run `{TOOL_NAME} update` and try once more. If that doesn't help, report it at https://github.com/ourostack/ouroboros/issues, which anyone can read: say what kind of error it is, and leave out paths, names and ids"
        ),
    }
}

/// How to put a good copy where the database is wrong, and keep the old one. The agent is stopped
/// first, or launchd or systemd could start it with an empty database halfway through. The files
/// beside the old database move with it: they hold its latest changes, and SQLite would write
/// them into whatever took its place.
fn replace(root: &Path, scope: &str, what: &str) -> String {
    let db = bundle_db_path(root);
    let dir = backup_cli::backups_dir(root);
    let elsewhere = format!(
        "look for another copy, such as in Time Machine, and skip one of 0 bytes. Copy its `ouro.db`, and `ouro.db-wal` if it has one, to `{}`, then run `{TOOL_NAME} backup {scope}`, which fails if the copy is damaged. If it fails, move that copy's files out again before you try another. Once it works, start the agent again; it may be missing recent changes. With no database there, the agent starts with a new, empty one",
        root.join("state").display()
    );
    let kept = backup_cli::kept(&dir).map(|kept| {
        let dated = kept.iter().position(|b| b.dated).unwrap_or(0);
        kept.into_iter().nth(dated)
    });
    let copy = match kept {
        Ok(Some(backup)) => format!(
            "Check {} with `{TOOL_NAME} backup verify {}`; if it isn't good, `{TOOL_NAME} backup list {scope}` names the others to check. Copy the first good one to `{}` and start the agent again. Anything newer is only in what you moved. If no backup is good, {elsewhere}",
            if backup.dated {
                "the newest backup"
            } else {
                "this backup, whose name doesn't say how old it is,"
            },
            shell_word(&backup.path.display().to_string()),
            db.display()
        ),
        Ok(None) => format!("There's no backup in `{}`, so {elsewhere}", dir.display()),
        Err(e) => format!(
            "The backups in `{}` can't be read ({e}). Fix that, and `{TOOL_NAME} backup list {scope}` names them, newest first; `{TOOL_NAME} backup verify {scope} <name>` checks one. Copy the first good one to `{}` and start the agent again. If there's none, {elsewhere}",
            dir.display(),
            db.display()
        ),
    };
    format!(
        "{what}. Don't delete it: it may hold what the agent knows. Run `{TOOL_NAME} down {scope}`. Move `{}`, and every file beside it whose name starts with `ouro.db-`, together into a folder you keep. {copy}",
        db.display()
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::{Error, ErrorCode, ffi};

    fn sqlite(code: i32) -> DaemonError {
        ArcError::Sqlite(Error::SqliteFailure(ffi::Error::new(code), None)).into()
    }

    /// Each cause gets its own advice, and no other cause's.
    #[test]
    fn each_cause_gets_its_own_fix() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("two words.ouro");
        std::fs::create_dir_all(root.join("state")).unwrap();
        let newer = ArcError::SchemaTooNew {
            found: 9,
            supported: 1,
        };
        let journal = ArcError::Invalid {
            what: "journal mode",
            detail: String::new(),
        };
        let row = ArcError::CorruptRow {
            table: String::new(),
            id: String::new(),
            detail: String::new(),
        };
        let causes: [(&str, Option<&str>, DaemonError); 16] = [
            (
                "leave out `--addr`",
                Some("a"),
                DaemonError::Address("".into()),
            ),
            (
                "listens on 127.0.0.1",
                None,
                DaemonError::Address("".into()),
            ),
            ("doctor", None, DaemonError::ControlApi("".into())),
            ("is using", None, sqlite(ffi::SQLITE_BUSY)),
            ("is using", None, sqlite(ffi::SQLITE_LOCKED)),
            ("A newer ouro-v2 wrote it", None, newer.into()),
            ("can't run it", None, journal.into()),
            (
                "this user can read and write",
                None,
                sqlite(ffi::SQLITE_CANTOPEN),
            ),
            (
                "this user can read and write",
                None,
                sqlite(ffi::SQLITE_READONLY),
            ),
            (
                "this user can read and write",
                None,
                sqlite(ffi::SQLITE_FULL),
            ),
            ("can't be read.", None, sqlite(ffi::SQLITE_NOTADB)),
            ("can't be read.", None, sqlite(ffi::SQLITE_CORRUPT)),
            ("it may be fine", None, sqlite(ffi::SQLITE_ERROR)),
            ("it may be fine", None, sqlite(ffi::SQLITE_NOMEM)),
            ("it may be fine", None, sqlite(ffi::SQLITE_PROTOCOL)),
            ("it may be fine", None, row.into()),
        ];
        let marks: std::collections::BTreeSet<&str> = causes.iter().map(|c| c.0).collect();
        for (mark, chosen, error) in &causes {
            let fix = fix(&root, *chosen, error);
            for other in &marks {
                assert_eq!(
                    fix.contains(other),
                    other == mark,
                    "{error:?}, {other}: {fix}"
                );
            }
            // A report is public, and the message names a person's folders and records.
            assert_eq!(
                fix.contains("/issues"),
                fix.contains("leave out paths, names and ids"),
                "{fix}"
            );
            // Only a file SQLite can't read is swapped for an older copy.
            assert_eq!(fix.contains("Copy"), *mark == "can't be read.", "{fix}");
            if let DaemonError::Arc(_) = error {
                assert!(
                    fix.contains(bundle_db_path(&root).to_str().unwrap()),
                    "{fix}"
                );
            }
        }
        assert_eq!(
            Error::SqliteFailure(ffi::Error::new(ffi::SQLITE_NOTADB), None).sqlite_error_code(),
            Some(ErrorCode::NotADatabase)
        );
    }

    #[test]
    fn replacing_a_database_names_every_step_in_order() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("two words.ouro");
        let db = bundle_db_path(&root);
        let backups = db.with_file_name("backups");
        std::fs::create_dir_all(&backups).unwrap();
        let ordered = |steps: &[&str]| {
            let fix = fix(&root, None, &sqlite(ffi::SQLITE_NOTADB));
            let mut rest = fix.as_str();
            for step in steps {
                let Some(at) = rest.find(step) else {
                    panic!("{step} is missing or out of order: {fix}");
                };
                rest = &rest[at + step.len()..];
            }
            fix
        };
        let scope = format!("--bundle {}", shell_word(root.to_str().unwrap()));
        let down = format!("Run `ouro-v2 down {scope}`");
        let moved = format!("Move `{}`, and every file beside it", db.display());
        let first = ["Don't delete it", &down, &moved, "`ouro.db-`"];
        let check = format!("`ouro-v2 backup {scope}`, which fails if the copy is damaged");
        let elsewhere = [
            "`ouro.db-wal` if it has one",
            &check,
            "start the agent again",
            "empty",
        ];
        let none = [&first[..], &["There's no backup in"], &elsewhere].concat();
        ordered(&none);

        // `backup list` shows this one too, whatever it is called.
        std::fs::write(backups.join("before the move.db"), "x").unwrap();
        let named = shell_word(backups.join("before the move.db").to_str().unwrap());
        let verify = format!("`ouro-v2 backup verify {named}`");
        let list = format!("`ouro-v2 backup list {scope}`");
        let copy = format!("Copy the first good one to `{}`", db.display());
        let some = [
            &first[..],
            &[verify.as_str(), &list, &copy, "If no backup is good"],
            &elsewhere,
        ];
        let fix = ordered(&some.concat());
        assert!(!fix.contains("There's no backup"), "{fix}");
        assert!(!fix.contains("the newest backup"), "{fix}");

        // One whose name says when it was made goes first, though the other file changed later.
        let dated = backups.join("ouro-20200101T000000.000Z.db");
        std::fs::write(&dated, "x").unwrap();
        let dated = shell_word(dated.to_str().unwrap());
        ordered(&[&format!(
            "Check the newest backup with `ouro-v2 backup verify {dated}`"
        )]);

        std::fs::remove_dir_all(&backups).unwrap();
        ordered(&none);
        std::fs::write(&backups, "a file").unwrap();
        let fix = ordered(&[&first[..], &["can't be read (", &list, &copy], &elsewhere].concat());
        assert!(!fix.contains("There's no backup"), "{fix}");
    }
}
