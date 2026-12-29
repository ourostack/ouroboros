//! `ouro-v2 doctor --fix` through the real entry point: the safe, repeatable repairs it makes
//! (private `state/media` and `state/senses` folders, private sense tokens, minimal paused
//! frontmatter on habit files that have none), the plan `--dry-run` shows without touching disk,
//! a second run that writes nothing, and the findings it leaves alone and names in
//! `skipped_manual`: human-only ones, and files it cannot edit without guessing.

use ouro_cli::ax::validate_outcome;
use ouro_cli::{EXIT_DONE, EXIT_FINDINGS, EXIT_USAGE, Output, run};
use ouro_mind::Bundle;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::io::Cursor;
use std::path::{Path, PathBuf};

/// A habit with no frontmatter whose first level-1 heading sits after a code block that holds a
/// `#` comment: the title comes from the heading, never from the comment.
const DAILY: &str = "Check the inbox before anything else.\n\n```sh\n# not the title\nmail --count\n```\n\n# Morning inbox sweep ##\n\nReply to family first.\n";
const DAILY_FRONTMATTER: &str = "---\ntitle: 'Morning inbox sweep'\nstatus: paused\n---\n";
const README: &str = "# Habits\n\nEach file here is one habit.\n";
const WEEKLY: &str =
    "---\ntitle: Weekly review\ncadence: 0 9 * * 1\nstatus: active\n---\nLook back at the week.\n";
const TOKEN: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef\n";
const REPAIRED: [&str; 4] = [
    "state_permissions_loose",
    "state_dir_missing",
    "state_dir_permissions_loose",
    "sense_token_permissions_loose",
];

fn write(root: &Path, rel: &str, text: &str) {
    write_bytes(root, rel, text.as_bytes());
}

fn write_bytes(root: &Path, rel: &str, bytes: &[u8]) {
    let path = root.join(rel);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, bytes).unwrap();
}

#[cfg(unix)]
fn set_mode(path: &Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
}

#[cfg(unix)]
fn mode(path: &Path) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    std::fs::symlink_metadata(path)
        .unwrap()
        .permissions()
        .mode()
        & 0o7777
}

fn agent_json(name: &str) -> String {
    json!({
        "name": name,
        "outward": {"provider": "synthetic", "model": "m1"},
        "inner": {"provider": "synthetic", "model": "m1"},
        "senses": {"cli": {"enabled": true}},
    })
    .to_string()
}

/// A bundle that needs every repair `doctor --fix` makes: no `state/media` or `state/senses`,
/// a sense-token folder and token other users can open (on Unix), a habit with no frontmatter,
/// a README in `habits/` (never a habit) and a habit that is already fine.
fn untidy_bundle(dir: &Path) -> PathBuf {
    let root = dir.join("untidy.ouro");
    write(&root, "agent.json", &agent_json("untidy"));
    write(&root, "psyche/SOUL.md", "I keep promises.");
    write(&root, "habits/daily-inbox.md", DAILY);
    write(&root, "habits/README.md", README);
    write(&root, "habits/weekly.md", WEEKLY);
    write(&root, "state/sense-tokens/teams.token", TOKEN);
    #[cfg(unix)]
    {
        set_mode(&root.join("state"), 0o755);
        set_mode(&root.join("state/sense-tokens"), 0o755);
        set_mode(&root.join("state/sense-tokens/teams.token"), 0o644);
    }
    root
}

fn call(args: &[&str]) -> Output {
    let args: Vec<String> = args.iter().map(|s| (*s).to_string()).collect();
    run(&args, &mut Cursor::new(Vec::new()))
}

/// Runs `args` with `--json` and checks the reply is one valid `outcome/1` line on stdout.
fn call_json(args: &[&str]) -> (i32, Value) {
    let mut all = args.to_vec();
    all.push("--json");
    let out = call(&all);
    assert!(out.stderr.is_empty(), "stderr: {}", out.stderr);
    let line = out.stdout.trim_end_matches('\n');
    assert!(!line.contains('\n'), "--json must be one line: {line}");
    let v: Value = serde_json::from_str(line).unwrap();
    let errors = validate_outcome(&v);
    assert!(errors.is_empty(), "outcome/1 invalid: {errors:?}\n{v}");
    (out.exit, v)
}

fn doctor(root: &Path) -> (i32, Value) {
    call_json(&["doctor", "--bundle", root.to_str().unwrap()])
}

fn fix(root: &Path) -> (i32, Value) {
    call_json(&["doctor", "--fix", "--bundle", root.to_str().unwrap()])
}

fn dry_run(root: &Path) -> (i32, Value) {
    call_json(&[
        "doctor",
        "--fix",
        "--dry-run",
        "--bundle",
        root.to_str().unwrap(),
    ])
}

/// What doctor says of these bundles, each an agent on one machine, whatever else it says: one
/// finding, its copies, because `sync` is off, and nothing else red or in error, but for
/// conversations other accounts may be able to read.
fn one_machine(exit: i32, v: &Value) {
    assert_eq!(exit, EXIT_FINDINGS, "{v}");
    assert_eq!(v["data"]["copies"], json!({"off": "sync_off"}), "{v}");
    let diagnostics = v["data"]["diagnostics"].as_array().unwrap();
    assert!(diagnostics.iter().all(|d| d["severity"] != "error"), "{v}");
    if let Some(lines) = v["data"]["lines"].as_array() {
        let red: Vec<&Value> = lines
            .iter()
            .filter(|l| l["ok"] == false)
            .map(|l| &l["area"])
            .collect();
        let mut want = vec![];
        if diagnostics
            .iter()
            .any(|d| d["code"] == "state_permissions_loose")
        {
            want.push("privacy");
        }
        // The reminder about copies comes after what needs fixing.
        want.push("copies");
        assert_eq!(red, want, "{v}");
    }
}

fn diagnostics<'a>(report: &'a Value, code: &str) -> Vec<&'a Value> {
    report["data"]["diagnostics"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|d| d["code"] == code)
        .collect()
}

fn mentions(d: &Value, path: &str) -> bool {
    d["message"]
        .as_str()
        .is_some_and(|m| m.starts_with(&format!("{path} ")))
}

fn entries<'a>(report: &'a Value, list: &str) -> &'a Vec<Value> {
    report["data"]["fix"][list]
        .as_array()
        .unwrap_or_else(|| panic!("data.fix.{list} is not a list: {report}"))
}

fn entry<'a>(report: &'a Value, list: &str, path: &str) -> &'a Value {
    entries(report, list)
        .iter()
        .find(|e| e["path"] == path)
        .unwrap_or_else(|| panic!("no `{path}` in data.fix.{list}: {}", report["data"]["fix"]))
}

fn paths(report: &Value, list: &str) -> Vec<String> {
    let mut out: Vec<String> = entries(report, list)
        .iter()
        .filter_map(|e| e["path"].as_str().map(str::to_string))
        .collect();
    out.sort();
    out
}

/// The repairs `--fix` makes on [`untidy_bundle`], sorted by path: modes exist only on Unix.
fn expected_repairs() -> Vec<String> {
    let mut want = vec!["habits/daily-inbox.md", "state/media", "state/senses"];
    if cfg!(unix) {
        want.extend([
            "state",
            "state/sense-tokens",
            "state/sense-tokens/teams.token",
        ]);
    }
    want.sort_unstable();
    want.into_iter().map(str::to_string).collect()
}

#[derive(Debug, PartialEq, Eq)]
enum Node {
    Dir(u32),
    File(u32, Vec<u8>),
    Link(PathBuf),
}

fn node_mode(meta: &std::fs::Metadata) -> u32 {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o7777
    }
    #[cfg(not(unix))]
    {
        u32::from(meta.permissions().readonly())
    }
}

/// Every path under `root` with its kind, mode and content, without following links.
fn snapshot(root: &Path) -> BTreeMap<String, Node> {
    let mut out = BTreeMap::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            let rel = path
                .strip_prefix(root)
                .unwrap()
                .to_string_lossy()
                .replace('\\', "/");
            let meta = std::fs::symlink_metadata(&path).unwrap();
            let node = if meta.file_type().is_symlink() {
                Node::Link(std::fs::read_link(&path).unwrap())
            } else if meta.is_dir() {
                stack.push(path.clone());
                Node::Dir(node_mode(&meta))
            } else {
                Node::File(node_mode(&meta), std::fs::read(&path).unwrap())
            };
            out.insert(rel, node);
        }
    }
    out
}

/// A bundle's path as a suggested command shows it: Windows paths need quotes.
fn shown(bundle: &Path) -> String {
    let path = bundle.display();
    if cfg!(windows) {
        format!("'{path}'")
    } else {
        path.to_string()
    }
}

#[test]
fn doctor_reports_what_fix_repairs_and_dry_run_plans_it_without_touching_disk() {
    let dir = tempfile::tempdir().unwrap();
    let root = untidy_bundle(dir.path());

    // Plain doctor names every problem `--fix` repairs, with an agent-runnable repair.
    let (exit, report) = doctor(&root);
    one_machine(exit, &report);
    let missing = diagnostics(&report, "state_dir_missing");
    for path in ["state/media", "state/senses"] {
        let d = missing.iter().find(|d| mentions(d, path)).unwrap();
        assert_eq!(d["severity"], "info", "{d}");
        assert_eq!(d["actor"], "agent-runnable", "{d}");
        assert!(d["repair"].as_str().unwrap().contains(" --fix`"), "{d}");
    }
    if cfg!(unix) {
        let state = diagnostics(&report, "state_permissions_loose");
        assert_eq!(state.len(), 1, "{report}");
        assert_eq!(state[0]["severity"], "warning");
        let message = state[0]["message"].as_str().unwrap();
        assert!(message.starts_with("state has mode 0755,"), "{report}");
        let loose = diagnostics(&report, "sense_token_permissions_loose");
        assert_eq!(loose.len(), 2, "{report}");
        let token = loose
            .iter()
            .find(|d| mentions(d, "state/sense-tokens/teams.token"))
            .unwrap();
        assert_eq!(token["severity"], "warning");
        assert!(
            token["message"].as_str().unwrap().contains("0644"),
            "{token}"
        );
        assert!(
            token["repair"].as_str().unwrap().contains("0600"),
            "{token}"
        );
        assert!(loose.iter().any(|d| mentions(d, "state/sense-tokens")));
    } else {
        assert!(diagnostics(&report, "sense_token_permissions_loose").is_empty());
    }
    let habits = diagnostics(&report, "habit_frontmatter_missing");
    assert!(habits.iter().any(|d| mentions(d, "habits/daily-inbox.md")));
    let summary = &report["data"]["summary"];
    let counted: usize = ["error", "warning", "info"]
        .iter()
        .map(|k| usize::try_from(summary[*k].as_u64().unwrap()).unwrap())
        .sum();
    assert_eq!(
        counted,
        report["data"]["diagnostics"].as_array().unwrap().len(),
        "the summary counts the added findings: {summary}"
    );

    // The dry run plans each repair, writes nothing, and says how to apply them.
    let before = snapshot(&root);
    let (exit, plan) = dry_run(&root);
    one_machine(exit, &plan);
    assert_eq!(snapshot(&root), before, "--dry-run must not touch the disk");
    assert_eq!(plan["state"], "planned");
    assert_eq!(plan["action"], "doctor");
    let fixes = &plan["data"]["fix"];
    assert_eq!(fixes["dry_run"], true);
    assert_eq!(fixes["writes"], 0);
    assert!(entries(&plan, "applied").is_empty());
    assert!(entries(&plan, "failed").is_empty());
    assert_eq!(paths(&plan, "planned"), expected_repairs());
    let habit = entry(&plan, "planned", "habits/daily-inbox.md");
    assert_eq!(habit["code"], "habit_frontmatter_missing");
    assert_eq!(habit["action"], "add_frontmatter");
    assert_eq!(habit["title"], "Morning inbox sweep");
    assert_eq!(habit["status"], "paused");
    let media = entry(&plan, "planned", "state/media");
    assert_eq!(media["action"], "create_dir");
    assert_eq!(media["code"], "state_dir_missing");
    if cfg!(unix) {
        assert_eq!(media["mode"], "0700");
        let token = entry(&plan, "planned", "state/sense-tokens/teams.token");
        assert_eq!(token["action"], "chmod");
        assert_eq!(token["from"], "0644");
        assert_eq!(token["to"], "0600");
        let folder = entry(&plan, "planned", "state/sense-tokens");
        assert_eq!(
            (folder["from"].as_str(), folder["to"].as_str()),
            (Some("0755"), Some("0700"))
        );
    }
    // The README is not a habit: the plan leaves it and says why.
    let readme = entry(&plan, "skipped_manual", "habits/README.md");
    assert_eq!(readme["code"], "habit_frontmatter_missing");
    assert!(
        readme["why"].as_str().unwrap().contains("never runs"),
        "{readme}"
    );
    // Plain doctor's next step is the dry run.
    assert_eq!(
        report["next"][0]["command"],
        format!(
            "ouro-v2 doctor --bundle {} --fix --dry-run --json",
            shown(&root)
        ),
        "{report}"
    );
    // The planned findings are still in the report a dry run returns.
    assert!(!diagnostics(&plan, "state_dir_missing").is_empty());
    assert!(
        plan["next"]
            .as_array()
            .unwrap()
            .iter()
            .any(|n| n["command"].as_str().unwrap().contains(" --fix")),
        "{plan}"
    );
    assert!(
        plan["summary"].as_str().unwrap().contains("dry run"),
        "{plan}"
    );
}

#[test]
fn fix_makes_each_repair_and_doctor_then_reports_none_of_those_findings() {
    let dir = tempfile::tempdir().unwrap();
    let root = untidy_bundle(dir.path());
    // A real arc store other users can read: `--fix` closes it without opening it.
    let db = ouro_arc::bundle_db_path(&root);
    drop(ouro_arc::ArcStore::open(&db).unwrap());
    #[cfg(unix)]
    set_mode(&db, 0o644);
    let db_before = std::fs::read(&db).unwrap();

    let (exit, done) = fix(&root);
    one_machine(exit, &done);
    assert_eq!(done["state"], "done");
    assert_eq!(done["postcondition"]["holds"], true, "{done}");
    let fixes = &done["data"]["fix"];
    assert_eq!(fixes["dry_run"], false);
    let mut repairs = expected_repairs();
    if cfg!(unix) {
        repairs.push("state/ouro.db".into());
        repairs.sort_unstable();
    }
    assert_eq!(paths(&done, "applied"), repairs);
    assert_eq!(fixes["writes"], json!(repairs.len()));
    assert!(entries(&done, "planned").is_empty());
    assert!(entries(&done, "failed").is_empty());
    assert_eq!(paths(&done, "skipped_manual"), ["habits/README.md"]);

    // On disk: private folders, private token with the same token in it, a paused habit
    // whose every original byte follows the new frontmatter, and the rest untouched.
    for folder in ["state/media", "state/senses"] {
        assert!(root.join(folder).is_dir(), "{folder}");
    }
    #[cfg(unix)]
    {
        assert_eq!(mode(&root.join("state/media")), 0o700);
        assert_eq!(mode(&root.join("state/senses")), 0o700);
        assert_eq!(mode(&root.join("state/sense-tokens")), 0o700);
        assert_eq!(mode(&root.join("state/sense-tokens/teams.token")), 0o600);
        assert_eq!(mode(&root.join("state")), 0o700);
        assert_eq!(mode(&db), 0o600);
    }
    assert_eq!(
        std::fs::read_to_string(root.join("state/sense-tokens/teams.token")).unwrap(),
        TOKEN
    );
    assert_eq!(
        std::fs::read(&db).unwrap(),
        db_before,
        "ouro.db is never written"
    );
    let habit = std::fs::read_to_string(root.join("habits/daily-inbox.md")).unwrap();
    assert_eq!(habit, format!("{DAILY_FRONTMATTER}{DAILY}"));
    assert_eq!(
        std::fs::read_to_string(root.join("habits/README.md")).unwrap(),
        README
    );
    assert_eq!(
        std::fs::read_to_string(root.join("habits/weekly.md")).unwrap(),
        WEEKLY
    );

    // The v2 loader reads the habit as paused, titled, with its body exactly as it was.
    let bundle = Bundle::load(&root).unwrap();
    let loaded = bundle
        .habits
        .iter()
        .find(|h| h.file == "daily-inbox.md")
        .unwrap();
    assert_eq!(loaded.status.as_deref(), Some("paused"));
    assert_eq!(loaded.title, "Morning inbox sweep");
    assert_eq!(loaded.body, DAILY);

    // The outcome's own report, and a fresh doctor run, show none of the repaired findings.
    for report in [&done, &doctor(&root).1] {
        for code in REPAIRED {
            assert!(
                diagnostics(report, code).is_empty(),
                "{code} left: {report}"
            );
        }
        let habits = diagnostics(report, "habit_frontmatter_missing");
        assert_eq!(habits.len(), 1, "{report}");
        assert!(mentions(habits[0], "habits/README.md"), "{report}");
    }
    let (exit, after) = doctor(&root);
    one_machine(exit, &after);
    assert_eq!(
        after["data"]["summary"]["warning"], 1,
        "only the README warning is left"
    );
}

#[test]
fn a_second_fix_writes_nothing_and_exits_zero() {
    let dir = tempfile::tempdir().unwrap();
    let root = untidy_bundle(dir.path());
    let (exit, first) = fix(&root);
    one_machine(exit, &first);
    assert!(first["data"]["fix"]["writes"].as_u64().unwrap() > 0);

    let settled = snapshot(&root);
    let (exit, second) = fix(&root);
    one_machine(exit, &second);
    assert_eq!(
        snapshot(&root),
        settled,
        "the second run must not change the disk"
    );
    assert_eq!(second["state"], "done");
    assert_eq!(second["data"]["fix"]["writes"], 0);
    assert!(entries(&second, "applied").is_empty());
    assert!(entries(&second, "failed").is_empty());
    assert_eq!(paths(&second, "skipped_manual"), ["habits/README.md"]);
    assert!(
        second["summary"]
            .as_str()
            .unwrap()
            .contains("nothing to fix"),
        "{second}"
    );

    // A dry run on the repaired bundle plans nothing either.
    let (exit, plan) = dry_run(&root);
    one_machine(exit, &plan);
    assert!(entries(&plan, "planned").is_empty(), "{plan}");
    assert_eq!(snapshot(&root), settled);
}

#[test]
fn added_frontmatter_keeps_every_original_byte_and_reads_back_as_a_paused_habit() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("bytes.ouro");
    write(&root, "agent.json", &agent_json("bytes"));
    write(&root, "psyche/SOUL.md", "I keep promises.");
    // (file, original bytes, title the frontmatter gets, how it is quoted)
    let cases: [(&str, &[u8], &str, &str); 7] = [
        (
            "crlf.md",
            b"# Line endings\r\nKeep CRLF.\r\n",
            "Line endings",
            "'Line endings'",
        ),
        (
            "bom.md",
            "\u{feff}# Byte order mark\nKeep the BOM first.\n".as_bytes(),
            "Byte order mark",
            "'Byte order mark'",
        ),
        ("empty.md", b"", "empty", "'empty'"),
        (
            "no-heading.md",
            b"## Only a second-level heading\nBody.",
            "no-heading",
            "'no-heading'",
        ),
        (
            "apostrophe.md",
            b"# Sam's \"weekly\" call\nCall.\n",
            "apostrophe",
            "'apostrophe'",
        ),
        (
            "its.md",
            b"# It's time: stretch\n",
            "It's time: stretch",
            "\"It's time: stretch\"",
        ),
        (
            "tab.md",
            b"#\tTabbed\theading   #\n",
            "Tabbed heading",
            "'Tabbed heading'",
        ),
    ];
    for (file, bytes, _, _) in &cases {
        write_bytes(&root, &format!("habits/{file}"), bytes);
    }

    let (exit, done) = fix(&root);
    one_machine(exit, &done);
    let bundle = Bundle::load(&root).unwrap();
    for (file, bytes, title, quoted) in cases {
        let path = format!("habits/{file}");
        let applied = entry(&done, "applied", &path);
        assert_eq!(applied["title"], title, "{path}");
        let crlf = file == "crlf.md";
        let nl = if crlf { "\r\n" } else { "\n" };
        let block = format!("---{nl}title: {quoted}{nl}status: paused{nl}---{nl}");
        let (bom, rest): (&[u8], &[u8]) = match bytes.strip_prefix("\u{feff}".as_bytes()) {
            Some(rest) => (&bytes[..3], rest),
            None => (&[], bytes),
        };
        let want = [bom, block.as_bytes(), rest].concat();
        assert_eq!(std::fs::read(root.join(&path)).unwrap(), want, "{path}");
        let habit = bundle.habits.iter().find(|h| h.file == file).unwrap();
        assert_eq!(habit.status.as_deref(), Some("paused"), "{path}");
        assert_eq!(habit.title, title, "{path}");
        assert_eq!(
            habit.body.as_bytes(),
            rest,
            "{path}: the body is the original text"
        );
    }
    let report = doctor(&root).1;
    assert!(
        diagnostics(&report, "habit_frontmatter_missing").is_empty(),
        "{report}"
    );
}

#[test]
fn habit_files_fix_cannot_edit_without_guessing_are_left_byte_for_byte_and_named() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("careful.ouro");
    write(&root, "agent.json", &agent_json("careful"));
    write(&root, "psyche/SOUL.md", "I keep promises.");
    let unterminated: &[u8] = b"---\ncadence: daily\nstatus: active\nNo closing line.\n";
    let late: &[u8] = b"\n---\ntitle: Late\n---\nBody.\n";
    let latin1: &[u8] = b"# Caf\xe9\nNot UTF-8.\n";
    let read_only: &[u8] = b"# Protected\nKeep out.\n";
    let ledger: &[u8] = b"2026-12-01 ran\n";
    for (file, bytes) in [
        ("unterminated.md", unterminated),
        ("late.md", late),
        ("latin1.md", latin1),
        ("read-only.md", read_only),
        ("daily-ledger.md", ledger),
        ("heartbeat.md", b"What I look at each round.\n"),
    ] {
        write_bytes(&root, &format!("habits/{file}"), bytes);
    }
    let protected = root.join("habits/read-only.md");
    let mut perms = std::fs::metadata(&protected).unwrap().permissions();
    perms.set_readonly(true);
    std::fs::set_permissions(&protected, perms).unwrap();
    write(
        &root,
        "elsewhere/target.md",
        "# Outside the habits folder\n",
    );
    #[cfg(unix)]
    std::os::unix::fs::symlink(
        root.join("elsewhere/target.md"),
        root.join("habits/linked.md"),
    )
    .unwrap();
    let habits_before = snapshot(&root.join("habits"));
    let target_before = snapshot(&root.join("elsewhere"));

    let (exit, done) = fix(&root);
    one_machine(exit, &done);
    assert_eq!(snapshot(&root.join("habits")), habits_before);
    assert_eq!(snapshot(&root.join("elsewhere")), target_before);
    assert!(
        entries(&done, "applied")
            .iter()
            .all(|e| e["code"] != "habit_frontmatter_missing")
    );
    let why = |path: &str| {
        let e = entry(&done, "skipped_manual", path);
        assert_eq!(e["code"], "habit_frontmatter_missing", "{e}");
        assert_eq!(e["actor"], "agent-runnable", "{e}");
        assert!(!e["repair"].as_str().unwrap().is_empty(), "{e}");
        e["why"].as_str().unwrap().to_string()
    };
    assert!(why("habits/unterminated.md").contains("`---`"));
    assert!(why("habits/late.md").contains("`---`"));
    assert!(why("habits/latin1.md").contains("UTF-8"));
    assert!(why("habits/read-only.md").contains("read-only"));
    assert!(why("habits/daily-ledger.md").contains("never runs"));
    assert!(why("habits/heartbeat.md").contains("built-in heartbeat"));
    if cfg!(unix) {
        assert!(why("habits/linked.md").contains("link"));
    }
    // Every one of them is still a finding doctor reports.
    let report = doctor(&root).1;
    let left = diagnostics(&report, "habit_frontmatter_missing");
    assert_eq!(left.len(), if cfg!(unix) { 7 } else { 6 }, "{report}");

    let mut perms = std::fs::metadata(&protected).unwrap().permissions();
    #[allow(clippy::permissions_set_readonly_false)]
    perms.set_readonly(false);
    std::fs::set_permissions(&protected, perms).unwrap();
}

#[test]
fn human_only_findings_are_skipped_with_their_actor_and_doctor_still_exits_with_findings() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("half.ouro");
    write(
        &root,
        "agent.json",
        &json!({
            "name": "half",
            "outward": {"provider": "synthetic", "model": "m1"},
            "senses": {"cli": {"enabled": true}},
        })
        .to_string(),
    );
    write(&root, "psyche/SOUL.md", "I keep promises.");
    write(&root, "habits/stretch.md", "# Stretch\n");

    let (exit, plain) = doctor(&root);
    assert_eq!(exit, EXIT_FINDINGS, "{plain}");

    let (exit, done) = fix(&root);
    assert_eq!(
        exit, EXIT_FINDINGS,
        "the missing lane still blocks the bundle: {done}"
    );
    assert_eq!(done["state"], "done", "the safe repairs worked: {done}");
    assert_eq!(done["findings"], true);
    assert!(
        entries(&done, "applied")
            .iter()
            .any(|e| e["path"] == "habits/stretch.md")
    );
    let lane = entries(&done, "skipped_manual")
        .iter()
        .find(|e| e["code"] == "lane_missing")
        .unwrap_or_else(|| panic!("lane_missing is not in skipped_manual: {done}"));
    assert_eq!(lane["actor"], "human-choice");
    assert_eq!(lane["severity"], "error");
    assert!(
        !entries(&done, "skipped_manual")
            .iter()
            .any(|e| e["code"] == "bundle"),
        "the lane is listed once: {done}"
    );
    assert!(
        lane["repair"].as_str().unwrap().contains("ouro use"),
        "{lane}"
    );
    assert!(
        lane["why"].as_str().unwrap().contains("human-choice"),
        "{lane}"
    );
    assert!(done["summary"].as_str().unwrap().contains("left"), "{done}");
    // agent.json is not something `--fix` edits.
    assert!(
        !std::fs::read_to_string(root.join("agent.json"))
            .unwrap()
            .contains("inner")
    );
}

#[cfg(unix)]
#[test]
fn loose_state_folders_are_made_private_and_a_file_in_their_place_is_left_alone() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("folders.ouro");
    write(&root, "agent.json", &agent_json("folders"));
    write(&root, "psyche/SOUL.md", "I keep promises.");
    write(&root, "state/media/photo.jpg", "jpeg");
    set_mode(&root.join("state/media"), 0o755);
    write(&root, "state/senses", "not a folder");

    let report = doctor(&root).1;
    let loose = diagnostics(&report, "state_dir_permissions_loose");
    assert_eq!(loose.len(), 1, "{report}");
    assert_eq!(loose[0]["severity"], "info");
    assert!(mentions(loose[0], "state/media"));
    let blocked = diagnostics(&report, "state_dir_not_a_directory");
    assert_eq!(blocked.len(), 1, "{report}");
    assert_eq!(blocked[0]["severity"], "warning");

    let (exit, done) = fix(&root);
    one_machine(exit, &done);
    let media = entry(&done, "applied", "state/media");
    assert_eq!(media["action"], "chmod");
    assert_eq!(
        (media["from"].as_str(), media["to"].as_str()),
        (Some("0755"), Some("0700"))
    );
    assert_eq!(mode(&root.join("state/media")), 0o700);
    assert_eq!(
        std::fs::read_to_string(root.join("state/media/photo.jpg")).unwrap(),
        "jpeg"
    );
    let skipped = entry(&done, "skipped_manual", "state/senses");
    assert_eq!(skipped["code"], "state_dir_not_a_directory");
    assert_eq!(
        std::fs::read_to_string(root.join("state/senses")).unwrap(),
        "not a folder"
    );
}

#[cfg(unix)]
#[test]
fn a_state_folder_linked_from_elsewhere_is_never_followed() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("linked.ouro");
    write(&root, "agent.json", &agent_json("linked"));
    write(&root, "psyche/SOUL.md", "I keep promises.");
    let elsewhere = dir.path().join("external-media");
    std::fs::create_dir_all(&elsewhere).unwrap();
    set_mode(&elsewhere, 0o755);
    std::fs::create_dir_all(root.join("state")).unwrap();
    set_mode(&root.join("state"), 0o700);
    std::os::unix::fs::symlink(&elsewhere, root.join("state/media")).unwrap();
    std::os::unix::fs::symlink(dir.path().join("gone"), root.join("state/senses")).unwrap();

    // A link to a folder is the owner's choice; a link to nothing is not a folder.
    let report = doctor(&root).1;
    for code in REPAIRED {
        assert!(
            diagnostics(&report, code)
                .iter()
                .all(|d| !mentions(d, "state/media")),
            "{report}"
        );
    }
    let broken = diagnostics(&report, "state_dir_not_a_directory");
    assert_eq!(broken.len(), 1, "{report}");
    assert!(mentions(broken[0], "state/senses"));

    let (exit, done) = fix(&root);
    one_machine(exit, &done);
    assert!(entries(&done, "applied").is_empty(), "{done}");
    assert_eq!(paths(&done, "skipped_manual"), ["state/senses"]);
    assert_eq!(
        mode(&elsewhere),
        0o755,
        "--fix never changes a folder outside the bundle"
    );
    assert!(
        std::fs::symlink_metadata(root.join("state/senses"))
            .unwrap()
            .file_type()
            .is_symlink()
    );
}

/// An older daemon that still runs has the files beside its database open to others too.
#[cfg(unix)]
#[test]
fn one_fix_closes_a_database_in_use_and_the_files_beside_it() {
    let dir = tempfile::tempdir().unwrap();
    let root = untidy_bundle(dir.path());
    let in_use = ouro_arc::ArcStore::open(&ouro_arc::bundle_db_path(&root)).unwrap();
    let files = ["state/ouro.db", "state/ouro.db-shm", "state/ouro.db-wal"];
    for file in files {
        set_mode(&root.join(file), 0o644);
    }

    let (_, done) = fix(&root);
    let applied = paths(&done, "applied");
    for file in files {
        assert!(applied.iter().any(|a| a == file), "{file}: {applied:?}");
        assert_eq!(mode(&root.join(file)), 0o600, "{file}");
    }
    drop(in_use);
}

#[cfg(unix)]
#[test]
fn an_open_state_folder_on_another_disk_is_named_and_left() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("moved.ouro");
    write(&root, "agent.json", &agent_json("moved"));
    write(&root, "psyche/SOUL.md", "I keep promises.");
    let disk = dir.path().join("disk");
    std::fs::create_dir(&disk).unwrap();
    std::fs::create_dir(disk.join("sessions")).unwrap();
    set_mode(&disk.join("sessions"), 0o755);
    set_mode(&disk, 0o755);
    std::os::unix::fs::symlink(&disk, root.join("state")).unwrap();

    let (_, done) = fix(&root);
    let skipped = entry(&done, "skipped_manual", "state");
    assert_eq!(skipped["code"], "state_permissions_loose");
    assert_eq!(mode(&disk), 0o755, "--fix follows no link");
    assert_eq!(
        mode(&disk.join("sessions")),
        0o755,
        "nor what is behind one"
    );
}

#[cfg(unix)]
#[test]
fn an_open_folder_a_private_one_links_to_is_named_and_left() {
    let dir = tempfile::tempdir().unwrap();
    let root = untidy_bundle(dir.path());
    let disk = dir.path().join("disk");
    std::fs::create_dir(&disk).unwrap();
    set_mode(&disk, 0o755);
    std::os::unix::fs::symlink(&disk, root.join("state/backups")).unwrap();
    set_mode(&root.join("state"), 0o700);

    let (_, done) = fix(&root);
    let skipped = entry(&done, "skipped_manual", "state/backups");
    assert_eq!(skipped["code"], "state_permissions_loose");
    assert_eq!(mode(&disk), 0o755);

    set_mode(&disk, 0o700);
    let (_, report) = doctor(&root);
    assert!(diagnostics(&report, "state_permissions_loose").is_empty());
}

#[cfg(unix)]
#[test]
fn a_file_behind_a_closed_state_folder_is_not_called_open() {
    let dir = tempfile::tempdir().unwrap();
    let root = untidy_bundle(dir.path());
    drop(ouro_arc::ArcStore::open(&ouro_arc::bundle_db_path(&root)).unwrap());
    set_mode(&root.join("state/ouro.db"), 0o644);
    set_mode(&root.join("state"), 0o700);

    let (_, report) = doctor(&root);
    assert!(diagnostics(&report, "state_permissions_loose").is_empty());
}

#[cfg(unix)]
#[test]
fn a_repair_that_cannot_be_written_fails_and_names_it_while_the_others_are_made() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("locked.ouro");
    write(&root, "agent.json", &agent_json("locked"));
    write(&root, "psyche/SOUL.md", "I keep promises.");
    write(&root, "habits/stretch.md", "# Stretch\n");
    let state = root.join("state");
    std::fs::create_dir_all(&state).unwrap();
    set_mode(&state, 0o500);
    // A user who can write anywhere (root) creates the folders anyway: nothing to prove then.
    if std::fs::create_dir(state.join("probe")).is_ok() {
        set_mode(&state, 0o700);
        return;
    }

    let (exit, failed) = fix(&root);
    set_mode(&state, 0o700);
    assert_eq!(exit, ouro_cli::EXIT_ERROR, "{failed}");
    assert_eq!(failed["state"], "failed");
    assert_eq!(failed["error"]["code"], "fix_failed");
    assert_eq!(failed["postcondition"]["holds"], false);
    assert_eq!(paths(&failed, "failed"), ["state/media", "state/senses"]);
    for entry in entries(&failed, "failed") {
        assert!(!entry["error"].as_str().unwrap().is_empty(), "{entry}");
    }
    // The repair that could be made was made, and the receipt says so.
    assert_eq!(paths(&failed, "applied"), ["habits/stretch.md"]);
    assert_eq!(failed["data"]["fix"]["writes"], 1);
    assert!(!root.join("state/media").exists());
    let text = call(&["doctor", "--fix", "--bundle", root.to_str().unwrap()]);
    assert!(text.stdout.starts_with("made 2 repairs"), "{text:?}");
}

#[test]
fn dry_run_alone_is_a_usage_error_that_names_the_command_to_run() {
    let dir = tempfile::tempdir().unwrap();
    let root = untidy_bundle(dir.path());
    let before = snapshot(&root);
    let out = call(&[
        "doctor",
        "--dry-run",
        "--bundle",
        root.to_str().unwrap(),
        "--json",
    ]);
    assert_eq!(out.exit, EXIT_USAGE);
    let v: Value = serde_json::from_str(out.stdout.trim()).unwrap();
    assert_eq!(v["error"]["code"], "usage");
    assert!(
        v["error"]["fix"]
            .as_str()
            .unwrap()
            .contains(&format!("doctor --bundle {} --fix --dry-run", shown(&root))),
        "{v}"
    );
    assert_eq!(snapshot(&root), before);
}

#[test]
fn help_json_describes_fix_and_dry_run_on_doctor() {
    let (exit, help) = {
        let out = call(&["help", "--json"]);
        (
            out.exit,
            serde_json::from_str::<Value>(out.stdout.trim()).unwrap(),
        )
    };
    assert_eq!(exit, EXIT_DONE);
    let doctor = help["commands"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["name"] == "doctor")
        .unwrap();
    assert_eq!(doctor["readOnly"], false, "--fix writes");
    assert!(
        doctor["refusals"]
            .as_array()
            .unwrap()
            .contains(&json!("fix_failed")),
        "{doctor}"
    );
    assert_eq!(doctor["dryRun"], true, "--dry-run previews --fix");
    for name in ["fix", "dry-run"] {
        let schema = &doctor["inputSchema"]["properties"][name];
        assert_eq!(schema["type"], "boolean", "{name}: {doctor}");
        assert!(!schema["description"].as_str().unwrap().is_empty());
    }
    let status = help["commands"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["name"] == "status")
        .unwrap();
    assert_eq!(
        status["dryRun"], false,
        "only commands with --dry-run say so"
    );
}

#[test]
fn text_output_names_each_repair_and_what_is_left() {
    let dir = tempfile::tempdir().unwrap();
    let root = untidy_bundle(dir.path());
    let b = root.to_str().unwrap();
    let repairs = expected_repairs().len();

    // Plain doctor points at `--fix` while there are repairs to make, and only then.
    let plain = call(&["doctor", "--bundle", b]);
    assert_eq!(plain.exit, EXIT_FINDINGS, "{}", plain.stderr);
    let red = if cfg!(unix) { 2 } else { 1 };
    assert!(
        plain.stdout.starts_with(&format!("untidy: {red} red\n"))
            && plain.stdout.contains("red    `sync` is off"),
        "the findings are the copies and, on Unix, the open state/: {}",
        plain.stdout
    );
    assert!(
        plain.stdout.contains(&format!(
            "{repairs} safe repairs ready: `ouro-v2 doctor --bundle {} --fix --dry-run` lists them",
            shown(&root)
        )),
        "{}",
        plain.stdout
    );

    if cfg!(unix) {
        assert!(
            plain.stdout.contains("state has mode 0755"),
            "{}",
            plain.stdout
        );
    }

    let plan = call(&["doctor", "--fix", "--dry-run", "--bundle", b]);
    assert_eq!(plan.exit, EXIT_FINDINGS, "{}", plan.stderr);
    assert!(plan.stderr.is_empty());
    let lines: Vec<&str> = plan.stdout.lines().collect();
    assert!(lines[0].starts_with("would make "), "{}", plan.stdout);
    assert!(
        plan.stdout
            .contains("add frontmatter to habits/daily-inbox.md"),
        "{}",
        plan.stdout
    );
    assert!(plan.stdout.contains("habits/README.md"), "{}", plan.stdout);

    let done = call(&["doctor", "--fix", "--bundle", b]);
    assert_eq!(done.exit, EXIT_FINDINGS, "{}", done.stderr);
    assert!(done.stdout.starts_with("made "), "{}", done.stdout);
    assert!(
        done.stdout
            .contains("added frontmatter to habits/daily-inbox.md"),
        "{}",
        done.stdout
    );
    assert!(
        done.stdout.contains("created state/media"),
        "{}",
        done.stdout
    );
    assert!(!done.stdout.contains('\u{1b}'), "no ANSI escapes");

    let again = call(&["doctor", "--fix", "--bundle", b]);
    assert!(
        again.stdout.starts_with("nothing to fix"),
        "{}",
        again.stdout
    );
    let plain = call(&["doctor", "--bundle", b]);
    assert!(!plain.stdout.contains("safe repair"), "{}", plain.stdout);
}
