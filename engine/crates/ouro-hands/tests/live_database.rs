//! The database a process has open is out of its own file tools' reach: POSIX drops a process's
//! locks on a file when it closes any handle to it, and the next process to open the database then
//! truncates the `-shm` file the first one still has mapped.

use ouro_arc::ArcStore;
use ouro_core::exec::*;
use ouro_hands::*;
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Command, Stdio};

/// What the child process that plays the daemon prints once it has written, and waits.
const READY: &str = "daemon ready";

fn run(root: &Path, name: &str, input: Value) -> ToolOutcome {
    let tools: Box<dyn ToolExecutor> = match name {
        "apply_patch" => Box::new(PatchTools::new(root)),
        "view_image" => Box::new(VisionTools::new(root)),
        _ => Box::new(FsTools::new(root)),
    };
    tools.execute(
        &ToolCall {
            id: "c1".into(),
            name: name.into(),
            input,
        },
        &ToolContext {
            bundle_id: "b".into(),
            session_id: "s".into(),
            trust: Trust::Family,
            approved: false,
            subagent_depth: 0,
            action_key: None,
            room_bytes: None,
        },
    )
}

#[test]
fn a_file_tool_pointed_at_the_open_database_is_sent_to_arc_query() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let _store = ArcStore::open_bundle(root).unwrap();
    let state = root.join("state");
    std::os::unix::fs::symlink(state.join("ouro.db"), root.join("link.md")).unwrap();
    std::fs::hard_link(state.join("ouro.db-shm"), root.join("second-name.md")).unwrap();
    let names = [
        "state/ouro.db",
        "state/ouro.db-wal",
        "state/ouro.db-shm",
        "link.md",
        "second-name.md",
    ];
    for path in names {
        let patch = format!("*** Begin Patch\n*** Delete File: {path}\n*** End Patch");
        for (tool, input) in [
            ("read_file", json!({"path": path})),
            ("grep", json!({"pattern": "x", "path": path})),
            ("write_file", json!({"path": path, "content": "x"})),
            ("edit_file", json!({"path": path, "old": "a", "new": "b"})),
            ("apply_patch", json!({"patch": patch})),
            ("view_image", json!({"path": path})),
        ] {
            let said = run(root, tool, input);
            assert!(
                said.is_error && said.content.contains("Fix: query it with `arc_query`"),
                "{tool} {path}: {}",
                said.content
            );
        }
    }

    // Another agent's database and an ordinary `.db` file are files like any other.
    std::fs::create_dir_all(root.join("other.ouro/state")).unwrap();
    std::fs::copy(state.join("ouro.db"), root.join("other.ouro/state/ouro.db")).unwrap();
    std::fs::write(root.join("notes.db"), "plain\n").unwrap();
    let other = run(
        root,
        "read_file",
        json!({"path": "other.ouro/state/ouro.db"}),
    );
    assert!(other.content.contains("binary file"), "{}", other.content);
    let notes = run(root, "read_file", json!({"path": "notes.db"}));
    assert!(notes.content.contains("plain"), "{}", notes.content);
}

#[test]
fn a_search_leaves_the_daemon_its_database_when_another_process_opens_it() {
    let dir = tempfile::tempdir().unwrap();
    let mut daemon = Command::new(std::env::current_exe().unwrap())
        .args(["--ignored", "--exact", "live_database::the_daemon"])
        .args(["--nocapture", "--test-threads=1"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = daemon.stdin.take().unwrap();
    writeln!(stdin, "{}", dir.path().display()).unwrap();
    let mut said = BufReader::new(daemon.stdout.take().unwrap()).lines();
    assert!(said.any(|line| line.unwrap().contains(READY)));

    // Opened and closed, as `ouro-v2 status` does. Were the daemon's locks gone, SQLite would take
    // this for the last user and delete the write-ahead log the daemon is still writing to.
    drop(ArcStore::open_bundle(dir.path()).unwrap());
    writeln!(stdin, "write again").unwrap();
    let wrote = said.any(|line| line.is_ok_and(|l| l.contains(READY)));
    // Read while the daemon still runs: a clean exit copies its log into the database at the end.
    let cares = ArcStore::open_bundle(dir.path()).unwrap().list("cares");
    drop(stdin);
    let ended = daemon.wait().unwrap();
    assert!(wrote && ended.success(), "the daemon died: {ended}");
    assert_eq!(cares.unwrap().len(), 2, "the daemon's later write is lost");
}

/// Plays the daemon for the test above, on the folder named on stdin. Given none, it ends at once.
#[test]
#[ignore = "child-process helper; run by the test above"]
fn the_daemon() {
    let mut stdin = std::io::stdin().lines();
    let Some(Ok(root)) = stdin
        .next()
        .filter(|l| l.as_ref().is_ok_and(|l| !l.is_empty()))
    else {
        return;
    };
    let root = Path::new(&root);
    let store = ArcStore::open_bundle(root).unwrap();
    store.put_record("cares", "before", &json!({})).unwrap();
    run(root, "grep", json!({"pattern": "nothing has this"}));
    println!("{READY}");
    stdin.next();
    store.put_record("cares", "after", &json!({})).unwrap();
    println!("{READY}");
    stdin.next();
}
