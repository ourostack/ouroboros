#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
//! `ouro-v2 backup`, `backup list` and `backup verify`, end to end over synthetic bundles: a
//! backup made in this process and one made by a live daemon over HTTP, what each command prints
//! as text and as `outcome/1` JSON, how each refuses, and that `verify` tells an intact backup
//! from a damaged or foreign file without writing anything beside it.

use ouro_arc::{
    ArcStore, KIND_CARES, KIND_EPISODES, KIND_HABITS, KIND_INTENTIONS, KIND_OBLIGATIONS,
    KIND_OBLIGATIONS_INNER, SCHEMA_VERSION, bundle_db_path, utc_from_ms,
};
use ouro_cli::ax::validate_outcome;
use ouro_cli::{EXIT_DONE, EXIT_ERROR, EXIT_FINDINGS, EXIT_USAGE, Output, run};
use ouro_core::{Clock, ManualClock};
use ouro_daemon::{ControlConfig, ControlServer, Daemon, SyntheticModel, read_descriptor};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::fs;
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

/// 2026-12-14T10:30:00.123Z, and the names the backups a day apart from it get.
const T0: u64 = 1_797_244_200_123;
const HOUR: u64 = 3_600_000;
const DAY: u64 = 24 * HOUR;
const FIRST: &str = "ouro-20261214T103000.123Z.db";
const SECOND: &str = "ouro-20261215T103000.123Z.db";

fn write(root: &Path, rel: &str, text: &str) {
    let path = root.join(rel);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

/// A bundle on the offline synthetic model, with no database yet.
fn bundle(dir: &Path) -> PathBuf {
    let root = dir.join("keeper.ouro");
    write(&root, ".gitignore", "state/\n");
    write(
        &root,
        "agent.json",
        &json!({
            "name": "keeper",
            "outward": {"provider": "synthetic", "model": "synthetic-1"},
            "inner": {"provider": "synthetic", "model": "synthetic-1"},
            "senses": {"cli": {"enabled": true}},
        })
        .to_string(),
    );
    write(&root, "psyche/SOUL.md", "Keep promises.");
    root
}

/// `state/ouro.db` with three episodes, two promises (one outward, one inner), a care, an
/// intention and a habit. The store stays open, its write-ahead log beside it, until dropped.
fn seed(root: &Path) -> ArcStore {
    let store = ArcStore::open_bundle(root).unwrap();
    for i in 0..3 {
        let id = format!("ep-{i}");
        store
            .put_record(
                KIND_EPISODES,
                &id,
                &json!({"id": id, "summary": format!("episode {i}")}),
            )
            .unwrap();
    }
    store
        .put_record(
            KIND_OBLIGATIONS,
            "obl-out",
            &json!({"id": "obl-out", "content": "Send the summary", "status": "pending"}),
        )
        .unwrap();
    store
        .put_record(
            KIND_OBLIGATIONS_INNER,
            "obl-in",
            &json!({"id": "obl-in", "content": "Tidy the notes", "status": "pending"}),
        )
        .unwrap();
    store
        .put_record(
            KIND_CARES,
            "care-1",
            &json!({"title": "Keep Tuesdays free"}),
        )
        .unwrap();
    store
        .put_record(
            KIND_INTENTIONS,
            "int-1",
            &json!({"content": "Learn the coffee order"}),
        )
        .unwrap();
    store
        .put_record(KIND_HABITS, "hab-1", &json!({"name": "morning check-in"}))
        .unwrap();
    store
}

/// What [`seed`] puts in each of the agent's core tables.
fn seeded_counts() -> Value {
    json!({"episodes": 3, "obligations": 2, "cares": 1, "intentions": 1, "habits": 1})
}

const SEEDED_RECORDS: &str = "3 episodes, 2 obligations, 1 care, 1 intention, 1 habit";

/// A daemon on `root` at [`T0`], serving the Control API and writing `state/daemon.json` as
/// `ouro-v2 up` does.
fn serve(root: &Path) -> (Arc<ManualClock>, ControlServer) {
    let clock = Arc::new(ManualClock::new(T0));
    let daemon = Arc::new(
        Daemon::open(root)
            .unwrap()
            .with_clock(Arc::clone(&clock) as Arc<dyn Clock>),
    );
    let server = ControlServer::start(
        daemon,
        Arc::new(SyntheticModel),
        None,
        ControlConfig {
            write_descriptor: true,
            ..ControlConfig::default()
        },
    )
    .unwrap();
    (clock, server)
}

fn call(args: &[&str]) -> Output {
    let owned: Vec<String> = args.iter().map(|s| (*s).to_string()).collect();
    run(&owned, &mut Cursor::new(Vec::new()))
}

/// Runs `args` with `--json`: one line on stdout, nothing on stderr, a valid `outcome/1`.
fn call_json(args: &[&str]) -> (Output, Value) {
    let mut args = args.to_vec();
    args.push("--json");
    let out = call(&args);
    assert!(out.stderr.is_empty(), "{out:?}");
    assert_eq!(out.stdout.lines().count(), 1, "{out:?}");
    let v: Value = serde_json::from_str(&out.stdout).unwrap();
    let problems = validate_outcome(&v);
    assert!(problems.is_empty(), "{problems:?} in {v}");
    (out, v)
}

/// A text-mode refusal: one line on stderr, `ouro-v2: <thing>: <problem>. Fix: <fix>.`
fn assert_one_line_refusal(out: &Output, exit: i32) {
    assert_eq!(out.exit, exit, "{out:?}");
    assert!(out.stdout.is_empty(), "{out:?}");
    assert_eq!(out.stderr.lines().count(), 1, "{out:?}");
    assert!(
        out.stderr.starts_with("ouro-v2: ") && out.stderr.contains(". Fix: "),
        "{}",
        out.stderr
    );
}

fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn file_sha256(path: &Path) -> String {
    sha256_hex(&fs::read(path).unwrap())
}

/// The file names in `dir`, sorted.
fn names(dir: &Path) -> Vec<String> {
    let mut out: Vec<String> = fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    out.sort();
    out
}

fn backups(root: &Path) -> PathBuf {
    root.join("state").join("backups")
}

/// `state/backups/`, and a backup in it, as a reply shows them.
fn kept_dir() -> String {
    Path::new("state").join("backups").display().to_string()
}

fn kept(name: &str) -> String {
    Path::new("state")
        .join("backups")
        .join(name)
        .display()
        .to_string()
}

fn absolute(path: &Path) -> String {
    std::path::absolute(path).unwrap().display().to_string()
}

/// The name `state/backups/` gives a backup taken at `ms`.
fn backup_name(ms: u64) -> String {
    let t = utc_from_ms(ms);
    format!(
        "ouro-{:04}{:02}{:02}T{:02}{:02}{:02}.{:03}Z.db",
        t.year,
        t.month,
        t.day,
        t.hour,
        t.minute,
        t.second,
        ms % 1000
    )
}

fn command(catalog: &Value, name: &str) -> Value {
    catalog["commands"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["name"] == name)
        .cloned()
        .unwrap_or_else(|| panic!("help --json has no `{name}`"))
}

#[test]
fn help_lists_backup_list_and_verify_with_their_words_flags_and_ranges() {
    assert_eq!(backup_name(T0), FIRST);
    assert_eq!(backup_name(T0 + DAY), SECOND);
    let catalog: Value = serde_json::from_str(&call(&["help", "--json"]).stdout).unwrap();
    assert!(
        catalog["about"][0]
            .as_str()
            .unwrap()
            .contains("back up its database"),
        "{}",
        catalog["about"]
    );

    let backup = command(&catalog, "backup");
    assert_eq!(
        backup["usage"],
        "ouro-v2 backup [--bundle <bundle>] [--agent <agent>] [--out <path>] [--keep <N>]"
    );
    assert_eq!(backup["readOnly"], false);
    assert_eq!(backup["args"], json!([]));
    let schema = &backup["inputSchema"];
    assert_eq!(schema["required"], json!([]));
    assert_eq!(schema["properties"]["out"]["type"], "string");
    assert_eq!(schema["properties"]["keep"]["type"], "number");
    assert_eq!(schema["properties"]["keep"]["minimum"], 1);
    assert_eq!(schema["properties"]["keep"]["maximum"], 100);
    for code in [
        "bundle_unreadable",
        "arc_store_error",
        "backup_failed",
        "control_api_error",
    ] {
        assert!(
            backup["refusals"]
                .as_array()
                .unwrap()
                .contains(&json!(code)),
            "{code}"
        );
    }

    let list = command(&catalog, "backup list");
    assert_eq!(
        list["usage"],
        "ouro-v2 backup list [--bundle <bundle>] [--agent <agent>]"
    );
    assert_eq!(list["readOnly"], true);
    assert!(
        list["refusals"]
            .as_array()
            .unwrap()
            .contains(&json!("backups_unreadable"))
    );

    let verify = command(&catalog, "backup verify");
    assert_eq!(
        verify["usage"],
        "ouro-v2 backup verify <path> [--bundle <bundle>] [--agent <agent>]"
    );
    assert_eq!(verify["readOnly"], true);
    assert_eq!(verify["inputSchema"]["required"], json!(["path"]));
    assert_eq!(verify["args"][0]["rest"], false);
    for code in [
        "backup_not_found",
        "backup_unreadable",
        "live_database",
        "agent_not_found",
    ] {
        assert!(
            verify["refusals"]
                .as_array()
                .unwrap()
                .contains(&json!(code)),
            "{code}"
        );
    }

    // Every example parses. Against a bundle that is not there, `backup` and `backup list` fail
    // on the bundle; `backup verify`, which needs none, on the backup it cannot find.
    let dir = tempfile::tempdir().unwrap();
    let missing = dir.path().join("missing.ouro");
    for (name, code) in [
        ("backup", "bundle_unreadable"),
        ("backup list", "bundle_unreadable"),
        ("backup verify", "backup_not_found"),
    ] {
        let example = command(&catalog, name)["example"]
            .as_str()
            .unwrap()
            .to_string();
        let mut args: Vec<&str> = example.split_whitespace().skip(1).collect();
        args.extend(["--bundle", missing.to_str().unwrap()]);
        let out = call(&args);
        assert_eq!(out.exit, EXIT_ERROR, "{example}: {out:?}");
        let v: Value = serde_json::from_str(&out.stdout).unwrap();
        assert_eq!(v["error"]["code"], code, "{example}: {v}");
    }

    let text = call(&["help"]).stdout;
    for name in ["backup", "backup list", "backup verify"] {
        assert!(
            text.lines()
                .any(|line| line.starts_with(&format!("{name} "))),
            "{text}"
        );
    }
}

#[test]
fn backup_without_a_daemon_copies_the_database_into_state_backups_checked_and_hashed() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    drop(seed(&root));
    let b = root.to_str().unwrap();

    let (out, v) = call_json(&["backup", "--bundle", b]);
    assert_eq!(out.exit, EXIT_DONE);
    assert_eq!(v["state"], "done");
    let data = &v["data"];
    let created_at_ms = data["created_at_ms"].as_u64().unwrap();
    let name = backup_name(created_at_ms);
    assert_eq!(names(&backups(&root)), [name.as_str()]);
    let file = backups(&root).join(&name);
    assert_eq!(data["path"], absolute(&file));
    assert_eq!(data["bytes"], fs::metadata(&file).unwrap().len());
    assert_eq!(data["sha256"], file_sha256(&file));
    assert_eq!(data["integrity_ok"], true);
    assert_eq!(data["keep"], 7);
    assert_eq!(data["pruned"], json!([]));
    assert_eq!(data["db_present"], true);
    assert_eq!(data["via"], "local");
    assert!(data.get("daemon_addr").is_none(), "{data}");
    assert!(data.get("prune_errors").is_none(), "{data}");
    assert_eq!(
        data["created_at"],
        ouro_arc::format_iso8601_utc(created_at_ms)
    );
    let summary = v["summary"].as_str().unwrap();
    assert!(
        summary.starts_with(&format!("backed up keeper to {}: ", kept(&name)))
            && summary.ends_with(" KB, integrity check ok"),
        "{summary}"
    );
    assert_eq!(v["target"], json!({"kind": "backup", "id": kept(&name)}));
    assert_eq!(v["postcondition"]["holds"], true);
    assert!(
        v["postcondition"]["how"]
            .as_str()
            .unwrap()
            .starts_with("no daemon was running, so this process copied state/ouro.db with VACUUM INTO, checked the copy with PRAGMA integrity_check"),
        "{v}"
    );
    assert_eq!(v["next"], json!([]));

    // As text: where, how big, intact, its hash, and what was kept.
    let out = call(&["backup", "--bundle", b]);
    assert_eq!(out.exit, EXIT_DONE, "{out:?}");
    assert!(out.stderr.is_empty(), "{out:?}");
    let files = names(&backups(&root));
    assert_eq!(files.len(), 2, "{files:?}");
    let newest = backups(&root).join(&files[1]);
    let lines: Vec<&str> = out.stdout.lines().collect();
    assert_eq!(lines.len(), 3, "{}", out.stdout);
    assert!(
        lines[0].starts_with(&format!("backed up keeper to {}: ", kept(&files[1]))),
        "{}",
        lines[0]
    );
    assert_eq!(lines[1], format!("  sha256 {}", file_sha256(&newest)));
    assert_eq!(lines[2], "  keeps the newest 7 backups; none removed");

    // The copy holds what the database did.
    let (_, v) = call_json(&["backup", "verify", &name, "--bundle", b]);
    assert_eq!(v["data"]["ok"], true, "{v}");
    assert_eq!(v["data"]["counts"], seeded_counts());
}

#[test]
fn backup_keeps_the_newest_keep_backups_and_removes_older_ones() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    drop(seed(&root));
    let b = root.to_str().unwrap();

    let mut made = Vec::new();
    for _ in 0..3 {
        let (_, v) = call_json(&["backup", "--bundle", b, "--keep", "2"]);
        assert_eq!(v["data"]["keep"], 2);
        made.push(v);
    }
    assert_eq!(made[0]["data"]["pruned"], json!([]));
    assert_eq!(made[1]["data"]["pruned"], json!([]));
    assert_eq!(made[2]["data"]["pruned"], json!([made[0]["data"]["path"]]));
    let path_name = |v: &Value| {
        Path::new(v["data"]["path"].as_str().unwrap())
            .file_name()
            .unwrap()
            .to_string_lossy()
            .into_owned()
    };
    assert_eq!(
        names(&backups(&root)),
        [path_name(&made[1]), path_name(&made[2])]
    );

    let out = call(&["backup", "--bundle", b, "--keep", "1"]);
    assert_eq!(out.exit, EXIT_DONE, "{out:?}");
    assert_eq!(
        out.stdout.lines().nth(2),
        Some("  keeps only the newest backup; removed 2 older ones")
    );
    assert_eq!(names(&backups(&root)).len(), 1);

    // --keep stays in its range.
    for bad in ["0", "101", "seven"] {
        let out = call(&["backup", "--bundle", b, "--keep", bad]);
        assert_one_line_refusal(&out, EXIT_USAGE);
        assert!(
            out.stderr.contains("a whole number from 1 to 100"),
            "{}",
            out.stderr
        );
    }
    assert_eq!(names(&backups(&root)).len(), 1);
}

#[test]
fn backup_out_writes_one_backup_where_asked_and_removes_none() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    drop(seed(&root));
    let b = root.to_str().unwrap();
    let elsewhere = dir.path().join("elsewhere");

    // A file: its folder is made, and state/backups/ is left alone.
    let file = elsewhere.join("before-upgrade.db");
    let (out, v) = call_json(&["backup", "--bundle", b, "--out", file.to_str().unwrap()]);
    assert_eq!(out.exit, EXIT_DONE);
    let data = &v["data"];
    assert_eq!(data["path"], absolute(&file));
    assert_eq!(data["sha256"], file_sha256(&file));
    assert_eq!(data["keep"], Value::Null);
    assert_eq!(data["pruned"], json!([]));
    assert_eq!(data["via"], "local");
    assert!(!backups(&root).exists());
    assert!(
        v["summary"]
            .as_str()
            .unwrap()
            .starts_with(&format!("backed up keeper to {}: ", absolute(&file))),
        "{v}"
    );
    assert!(
        v["postcondition"]["how"]
            .as_str()
            .unwrap()
            .ends_with("at the path --out names; no backup was removed"),
        "{v}"
    );
    let original = file_sha256(&file);

    // A folder: the backup goes in it under the name state/backups/ would give it.
    let out = call(&[
        "backup",
        "--bundle",
        b,
        "--out",
        elsewhere.to_str().unwrap(),
    ]);
    assert_eq!(out.exit, EXIT_DONE, "{out:?}");
    assert_eq!(out.stdout.lines().count(), 2, "{}", out.stdout);
    let written: Vec<String> = names(&elsewhere)
        .into_iter()
        .filter(|name| name.starts_with("ouro-"))
        .collect();
    assert_eq!(written.len(), 1, "{written:?}");
    let (_, v) = call_json(&["backup", "list", "--bundle", b]);
    assert_eq!(
        v["data"]["count"], 0,
        "a backup written to --out is not kept"
    );

    // A `..` is resolved against the folder it names.
    fs::create_dir(elsewhere.join("sub")).unwrap();
    let climbing = elsewhere.join("sub").join("..").join("climbed.db");
    let (_, v) = call_json(&["backup", "--bundle", b, "--out", climbing.to_str().unwrap()]);
    let path = v["data"]["path"].as_str().unwrap();
    assert!(!path.contains(".."), "{path}");
    assert!(path.ends_with("climbed.db"), "{path}");
    assert!(elsewhere.join("climbed.db").is_file());
    assert_eq!(
        v["data"]["sha256"],
        file_sha256(&elsewhere.join("climbed.db"))
    );

    // A backup never replaces a file.
    let out = call(&["backup", "--bundle", b, "--out", file.to_str().unwrap()]);
    assert_one_line_refusal(&out, EXIT_ERROR);
    assert!(out.stderr.contains("already exists"), "{}", out.stderr);
    assert!(
        out.stderr
            .contains("Fix: pass --out a path that does not exist yet"),
        "{}",
        out.stderr
    );
    let (_, v) = call_json(&["backup", "--bundle", b, "--out", file.to_str().unwrap()]);
    assert_eq!(v["error"]["code"], "backup_failed");
    assert_eq!(file_sha256(&file), original);

    // --keep is for state/backups/; with --out it is a usage error, and nothing is written.
    let other = elsewhere.join("other.db");
    let out = call(&[
        "backup",
        "--bundle",
        b,
        "--out",
        other.to_str().unwrap(),
        "--keep",
        "3",
    ]);
    assert_one_line_refusal(&out, EXIT_USAGE);
    assert!(out.stderr.contains("drop --keep"), "{}", out.stderr);
    assert!(!other.exists());
}

#[test]
fn backup_says_there_is_nothing_to_back_up_before_the_agent_has_a_database() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    let b = root.to_str().unwrap();
    let out_file = dir.path().join("copy.db");
    let summary = "nothing to back up: keeper has no database yet (no state/ouro.db)";

    for args in [
        vec!["backup", "--bundle", b],
        vec!["backup", "--bundle", b, "--out", out_file.to_str().unwrap()],
    ] {
        let (out, v) = call_json(&args);
        assert_eq!(out.exit, EXIT_DONE);
        assert_eq!(v["summary"], summary);
        assert_eq!(v["data"], json!({"db_present": false, "path": null}));
        assert_eq!(v["target"], json!({"kind": "agent", "id": "keeper"}));
        let out = call(&args);
        assert_eq!(out.exit, EXIT_DONE);
        assert_eq!(out.stdout, format!("{summary}\n"));
    }
    assert!(!bundle_db_path(&root).exists());
    assert!(!backups(&root).exists());
    assert!(!out_file.exists());
}

#[test]
fn backup_goes_through_the_live_daemon_when_one_is_up() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    drop(seed(&root));
    let b = root.to_str().unwrap();
    let (clock, mut server) = serve(&root);
    let addr = read_descriptor(&root).unwrap().addr;

    let (out, v) = call_json(&["backup", "--bundle", b]);
    assert_eq!(out.exit, EXIT_DONE);
    let data = &v["data"];
    let first = backups(&root).join(FIRST);
    assert_eq!(data["via"], "daemon");
    assert_eq!(data["daemon_addr"], addr);
    assert_eq!(data["path"], absolute(&first));
    assert_eq!(data["created_at_ms"], T0);
    assert_eq!(data["created_at"], "2026-12-14T10:30:00Z");
    assert_eq!(data["bytes"], fs::metadata(&first).unwrap().len());
    assert_eq!(data["sha256"], file_sha256(&first));
    assert_eq!(data["integrity_ok"], true);
    assert_eq!(data["keep"], 7);
    assert_eq!(data["pruned"], json!([]));
    // The daemon's own `ok` and `summary` stay out: the CLI says it in its own words.
    assert!(
        data.get("ok").is_none() && data.get("summary").is_none(),
        "{data}"
    );
    assert!(
        v["summary"]
            .as_str()
            .unwrap()
            .starts_with(&format!("backed up keeper to {}: ", kept(FIRST))),
        "{v}"
    );
    assert!(
        v["postcondition"]["how"]
            .as_str()
            .unwrap()
            .starts_with(&format!(
                "the live daemon at {addr} copied state/ouro.db with VACUUM INTO"
            )),
        "{v}"
    );

    // A day later, keeping one: the daemon removes the first.
    clock.advance(DAY);
    let out = call(&["backup", "--bundle", b, "--keep", "1"]);
    assert_eq!(out.exit, EXIT_DONE, "{out:?}");
    let second = backups(&root).join(SECOND);
    let lines: Vec<&str> = out.stdout.lines().collect();
    assert!(
        lines[0].starts_with(&format!("backed up keeper to {}: ", kept(SECOND))),
        "{}",
        out.stdout
    );
    assert_eq!(lines[1], format!("  sha256 {}", file_sha256(&second)));
    assert_eq!(
        lines[2],
        "  keeps only the newest backup; removed 1 older one"
    );
    assert_eq!(names(&backups(&root)), [SECOND]);

    // The daemon's backup is intact, read here while the daemon runs.
    let (out, v) = call_json(&["backup", "verify", SECOND, "--bundle", b]);
    assert_eq!(out.exit, EXIT_DONE, "{v}");
    assert_eq!(v["data"]["sha256"], file_sha256(&second));

    // Once the daemon stops, backups are made here again.
    server.shutdown();
    assert!(read_descriptor(&root).is_none());
    let (_, v) = call_json(&["backup", "--bundle", b]);
    assert_eq!(v["data"]["via"], "local");
    assert!(v["data"].get("daemon_addr").is_none(), "{v}");
}

#[test]
fn a_daemon_that_cannot_back_up_is_a_control_api_error_that_says_why() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    drop(seed(&root));
    let b = root.to_str().unwrap();
    // A file where the backups folder goes.
    fs::write(backups(&root), "in the way").unwrap();
    let (_clock, mut server) = serve(&root);

    let out = call(&["backup", "--bundle", b]);
    assert_one_line_refusal(&out, EXIT_ERROR);
    assert!(out.stderr.contains("HTTP 500"), "{}", out.stderr);
    assert!(
        out.stderr.contains("run `ouro-v2 status --bundle "),
        "{}",
        out.stderr
    );
    let (out, v) = call_json(&["backup", "--bundle", b]);
    assert_eq!(out.exit, EXIT_ERROR);
    assert_eq!(v["state"], "failed");
    assert_eq!(v["error"]["code"], "control_api_error");
    assert_eq!(v["error"]["repair"]["actor"], "agent-runnable");
    assert_eq!(v["error"]["repair"]["action"], v["error"]["fix"]);
    assert_eq!(fs::read_to_string(backups(&root)).unwrap(), "in the way");
    server.shutdown();
}

#[test]
fn backup_list_shows_the_backups_newest_first_with_when_and_how_big() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    let b = root.to_str().unwrap();

    // None yet: the reply says so and offers the first.
    let (out, v) = call_json(&["backup", "list", "--bundle", b]);
    assert_eq!(out.exit, EXIT_DONE);
    assert_eq!(
        v["summary"],
        format!("no backups of keeper yet in {}", kept_dir())
    );
    assert_eq!(v["data"]["count"], 0);
    assert_eq!(v["data"]["backups"], json!([]));
    let next = v["next"][0]["command"].as_str().unwrap();
    assert!(
        next.starts_with("ouro-v2 backup --bundle ") && next.ends_with(" --json"),
        "{next}"
    );

    let dir_path = backups(&root);
    fs::create_dir_all(&dir_path).unwrap();
    fs::write(dir_path.join(FIRST), vec![0u8; 4096]).unwrap();
    fs::write(dir_path.join(SECOND), vec![0u8; 8192]).unwrap();
    // A backup named by hand: when it last changed says when it was taken.
    let by_hand = dir_path.join("before-upgrade.db");
    fs::write(&by_hand, vec![0u8; 1500]).unwrap();
    fs::File::options()
        .write(true)
        .open(&by_hand)
        .unwrap()
        .set_modified(SystemTime::UNIX_EPOCH + Duration::from_millis(T0 + 2 * HOUR))
        .unwrap();
    // Not backups: an interrupted backup's temporary file, a log, a folder and a note.
    fs::write(
        dir_path.join(".ouro-20261216T103000.123Z.db.tmp-0123abcd"),
        "x",
    )
    .unwrap();
    fs::write(dir_path.join(format!("{SECOND}-wal")), "x").unwrap();
    fs::create_dir(dir_path.join("old.db")).unwrap();
    fs::write(dir_path.join("notes.txt"), "x").unwrap();

    let (_, v) = call_json(&["backup", "list", "--bundle", b]);
    assert_eq!(
        v["summary"],
        format!("3 backups of keeper in {}, newest first", kept_dir())
    );
    assert_eq!(v["data"]["dir"], absolute(&dir_path));
    assert_eq!(v["data"]["count"], 3);
    assert_eq!(
        v["data"]["backups"],
        json!([
            {
                "name": SECOND,
                "path": absolute(&dir_path.join(SECOND)),
                "bytes": 8192,
                "created_at_ms": T0 + DAY,
                "created_at": "2026-12-15T10:30:00Z",
            },
            {
                "name": "before-upgrade.db",
                "path": absolute(&by_hand),
                "bytes": 1500,
                "created_at_ms": T0 + 2 * HOUR,
                "created_at": "2026-12-14T12:30:00Z",
            },
            {
                "name": FIRST,
                "path": absolute(&dir_path.join(FIRST)),
                "bytes": 4096,
                "created_at_ms": T0,
                "created_at": "2026-12-14T10:30:00Z",
            },
        ])
    );
    let next = v["next"][0]["command"].as_str().unwrap();
    assert!(
        next.starts_with(&format!("ouro-v2 backup verify {SECOND} --bundle "))
            && next.ends_with(" --json"),
        "{next}"
    );
    assert_eq!(v["target"], json!({"kind": "agent", "id": "keeper"}));

    let out = call(&["backup", "list", "--bundle", b]);
    assert_eq!(out.exit, EXIT_DONE);
    assert_eq!(
        out.stdout,
        format!(
            "3 backups of keeper in {}, newest first\n  {SECOND}  2026-12-15T10:30:00Z  8.2 KB\n  before-upgrade.db             2026-12-14T12:30:00Z  1.5 KB\n  {FIRST}  2026-12-14T10:30:00Z  4.1 KB\n",
            kept_dir()
        )
    );

    // A file where the folder goes cannot be listed.
    let other = bundle(&dir.path().join("other"));
    fs::create_dir_all(other.join("state")).unwrap();
    fs::write(backups(&other), "in the way").unwrap();
    let out = call(&["backup", "list", "--bundle", other.to_str().unwrap()]);
    assert_one_line_refusal(&out, EXIT_ERROR);
    let (_, v) = call_json(&["backup", "list", "--bundle", other.to_str().unwrap()]);
    assert_eq!(v["error"]["code"], "backups_unreadable");
    assert_eq!(
        v["error"]["problem"],
        format!("{} is a file, not a folder", backups(&other).display())
    );
}

#[test]
fn backup_verify_reports_an_intact_backup_with_its_hash_and_records_and_writes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    drop(seed(&root));
    let b = root.to_str().unwrap();
    let (_, made) = call_json(&["backup", "--bundle", b]);
    let name = backup_name(made["data"]["created_at_ms"].as_u64().unwrap());
    let file = backups(&root).join(&name);

    // By name, from the bundle's state/backups/.
    let (out, v) = call_json(&["backup", "verify", &name, "--bundle", b]);
    assert_eq!(out.exit, EXIT_DONE);
    assert_eq!(v["state"], "done");
    assert_eq!(
        v["summary"],
        format!(
            "verified {}: integrity check ok, {SEEDED_RECORDS}",
            kept(&name)
        )
    );
    assert_eq!(v["target"], json!({"kind": "backup", "id": kept(&name)}));
    let data = &v["data"];
    assert_eq!(data["path"], absolute(&file));
    assert_eq!(data["ok"], true);
    assert_eq!(data["integrity_ok"], true);
    assert_eq!(data["problems"], json!([]));
    assert_eq!(data["sha256"], made["data"]["sha256"]);
    assert_eq!(data["bytes"], made["data"]["bytes"]);
    assert_eq!(data["schema_version"], SCHEMA_VERSION);
    assert_eq!(data["counts"], seeded_counts());
    assert_eq!(data["wal_mode"], false);
    assert_eq!(v["next"], json!([]));
    assert!(
        v["postcondition"]["how"]
            .as_str()
            .unwrap()
            .contains("without changing it or writing beside it"),
        "{v}"
    );

    // By path, with no bundle at all: a copy is checked wherever it is.
    let copy = dir.path().join("copy.db");
    fs::copy(&file, &copy).unwrap();
    let shown = copy.to_str().unwrap();
    let out = call(&["backup", "verify", shown]);
    assert_eq!(out.exit, EXIT_DONE, "{out:?}");
    assert!(out.stderr.is_empty(), "{out:?}");
    let lines: Vec<&str> = out.stdout.lines().collect();
    assert_eq!(lines.len(), 2, "{}", out.stdout);
    assert_eq!(
        lines[0],
        format!("verified {shown}: integrity check ok, {SEEDED_RECORDS}")
    );
    assert!(
        lines[1].starts_with("  ")
            && lines[1].ends_with(&format!(
                " KB, sha256 {}, schema version {SCHEMA_VERSION}",
                file_sha256(&copy)
            )),
        "{}",
        lines[1]
    );

    // Neither check wrote anything beside the file it read.
    assert_eq!(names(&backups(&root)), [name]);
    assert_eq!(names(dir.path()), ["copy.db", "keeper.ouro"]);
}

#[test]
fn backup_verify_finds_a_damaged_truncated_foreign_or_empty_file_and_exits_3() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    drop(seed(&root));
    let b = root.to_str().unwrap();
    let (_, made) = call_json(&["backup", "--bundle", b]);
    let good = fs::read(made["data"]["path"].as_str().unwrap()).unwrap();

    let mut page_one = good.clone();
    page_one[100..600].fill(0x5A);
    let cases: [(&str, Vec<u8>, &str); 4] = [
        ("page-one.db", page_one, "database disk image is malformed"),
        (
            "truncated.db",
            good[..good.len() / 2].to_vec(),
            "database disk image is malformed",
        ),
        (
            "notes.db",
            "this is not a database, just notes\n"
                .repeat(100)
                .into_bytes(),
            "it is not a SQLite database",
        ),
        ("empty.db", Vec::new(), "the file is empty"),
    ];
    let bad = dir.path().join("bad");
    fs::create_dir(&bad).unwrap();
    for (name, bytes, problem) in cases {
        let path = bad.join(name);
        fs::write(&path, &bytes).unwrap();
        let shown = path.to_str().unwrap();
        let summary = format!("{shown} is not a usable backup: {problem}");

        let (out, v) = call_json(&["backup", "verify", shown]);
        assert_eq!(out.exit, EXIT_FINDINGS, "{name}: {v}");
        assert_eq!(v["state"], "done", "{name}");
        assert_eq!(v["summary"], summary, "{name}");
        let data = &v["data"];
        assert_eq!(data["ok"], false, "{name}");
        assert_eq!(data["integrity_ok"], false, "{name}");
        assert_eq!(data["problems"][0], problem, "{name}: {data}");
        assert_eq!(data["bytes"], bytes.len(), "{name}");
        assert_eq!(data["sha256"], sha256_hex(&bytes), "{name}");
        assert_eq!(
            v["next"],
            json!([{
                "command": "ouro-v2 backup --json",
                "why": "make a fresh backup to keep instead of this one",
            }]),
            "{name}"
        );

        // As text, the finding goes to stdout and the exit says a check found a problem.
        let out = call(&["backup", "verify", shown]);
        assert_eq!(out.exit, EXIT_FINDINGS, "{name}: {out:?}");
        assert!(out.stderr.is_empty(), "{name}: {out:?}");
        assert_eq!(out.stdout.lines().next(), Some(summary.as_str()), "{name}");
    }
    // A damaged header page still says which schema it was written with.
    let (_, v) = call_json(&[
        "backup",
        "verify",
        bad.join("page-one.db").to_str().unwrap(),
    ]);
    assert_eq!(v["data"]["schema_version"], SCHEMA_VERSION);
    assert_eq!(
        names(&bad),
        ["empty.db", "notes.db", "page-one.db", "truncated.db"]
    );
}

#[test]
fn backup_verify_reads_a_plain_copy_of_a_live_database_file_privately() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    let store = seed(&root);
    let plain = dir.path().join("plain");
    fs::create_dir(&plain).unwrap();
    // Copied while the database is open: its changes are still in its log, not in the file.
    // Read and written rather than `fs::copy`, which Windows can refuse while SQLite holds it.
    let mid_write = plain.join("mid-write.db");
    fs::write(&mid_write, fs::read(bundle_db_path(&root)).unwrap()).unwrap();
    // Closing it moves the log into the file; a copy made now is complete, though the file
    // still says it keeps a write-ahead log.
    drop(store);
    let settled = plain.join("settled.db");
    fs::copy(bundle_db_path(&root), &settled).unwrap();
    assert_eq!(fs::read(&settled).unwrap()[18..20], [2, 2]);

    let (out, v) = call_json(&["backup", "verify", settled.to_str().unwrap()]);
    assert_eq!(out.exit, EXIT_DONE, "{v}");
    assert_eq!(v["data"]["ok"], true);
    assert_eq!(v["data"]["wal_mode"], true);
    assert_eq!(v["data"]["counts"], seeded_counts());
    assert_eq!(v["data"]["sha256"], file_sha256(&settled));
    assert!(
        v["postcondition"]["how"]
            .as_str()
            .unwrap()
            .contains("on a private copy"),
        "{v}"
    );
    let out = call(&["backup", "verify", settled.to_str().unwrap()]);
    assert!(
        out.stdout.lines().last().unwrap().starts_with(
            "  saved in write-ahead-log mode, as a live database file is: a copy made while it was in use can miss its latest changes"
        ),
        "{}",
        out.stdout
    );

    let (out, v) = call_json(&["backup", "verify", mid_write.to_str().unwrap()]);
    assert_eq!(out.exit, EXIT_FINDINGS, "{v}");
    assert_eq!(v["data"]["wal_mode"], true);
    assert_eq!(
        v["data"]["problems"][0],
        "it has none of the agent's tables (episodes, obligations, cares, intentions, habits), so it is not an ouro database"
    );

    // Neither check left a log or shared-memory file beside the copies.
    assert_eq!(names(&plain), ["mid-write.db", "settled.db"]);
}

#[test]
fn backup_verify_refuses_a_missing_file_a_folder_and_a_live_database() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    let store = seed(&root);
    let b = root.to_str().unwrap();

    // A name that is neither here nor in state/backups/.
    let (out, v) = call_json(&["backup", "verify", FIRST, "--bundle", b]);
    assert_eq!(out.exit, EXIT_ERROR);
    assert_eq!(v["error"]["code"], "backup_not_found");
    assert_eq!(
        v["error"]["problem"],
        format!("`{FIRST}` is not here or in {}", kept_dir())
    );
    assert!(
        v["error"]["fix"]
            .as_str()
            .unwrap()
            .starts_with("run `ouro-v2 backup list --bundle "),
        "{v}"
    );

    // A path that does not exist.
    let missing = dir.path().join("nowhere").join("copy.db");
    let out = call(&["backup", "verify", missing.to_str().unwrap()]);
    assert_one_line_refusal(&out, EXIT_ERROR);
    assert!(out.stderr.contains("does not exist"), "{}", out.stderr);
    assert!(
        out.stderr.contains("Fix: run `ouro-v2 backup list`"),
        "{}",
        out.stderr
    );

    // A folder.
    let (_, v) = call_json(&["backup", "verify", dir.path().to_str().unwrap()]);
    assert_eq!(v["error"]["code"], "backup_unreadable");
    assert!(
        v["error"]["problem"]
            .as_str()
            .unwrap()
            .ends_with("is a folder, not a backup file"),
        "{v}"
    );

    // The live database, its write-ahead log beside it: back it up, then verify that.
    store
        .put_record(KIND_CARES, "care-2", &json!({"title": "Water the plants"}))
        .unwrap();
    let live = bundle_db_path(&root);
    let (_, v) = call_json(&["backup", "verify", live.to_str().unwrap(), "--bundle", b]);
    assert_eq!(v["error"]["code"], "live_database", "{v}");
    assert!(
        v["error"]["fix"]
            .as_str()
            .unwrap()
            .starts_with("back it up with `ouro-v2 backup --bundle "),
        "{v}"
    );
    drop(store);

    // Without a path, verify says where to find one.
    let out = call(&["backup", "verify"]);
    assert_one_line_refusal(&out, EXIT_USAGE);
    assert!(out.stderr.contains("needs <path>"), "{}", out.stderr);
    assert!(
        out.stderr
            .contains("run `ouro-v2 backup list` to list them"),
        "{}",
        out.stderr
    );

    // A misspelt subcommand is named.
    for (typed, meant) in [
        (vec!["backup", "lst"], "backup list"),
        (vec!["backup", "verfy", "copy.db"], "backup verify"),
    ] {
        let out = call(&typed);
        assert_one_line_refusal(&out, EXIT_USAGE);
        assert!(
            out.stderr.contains(&format!("run `ouro-v2 {meant}`")),
            "{}",
            out.stderr
        );
    }
}
