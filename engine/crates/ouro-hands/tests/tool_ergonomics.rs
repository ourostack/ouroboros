//! The file tools as an agent pages, searches and edits with them: line ranges in `read_file`
//! (including a shell call's saved full output), ripgrep's output modes, context lines and globs
//! in `grep`, and `edit_file` and `apply_patch` failures that say why the text did not fit and
//! where the closest lines are.

use ouro_core::{ToolCall, ToolContext, ToolExecutor, ToolOutcome, Trust};
use ouro_hands::{FsTools, PatchTools};
use serde_json::{Value, json};

fn ctx(trust: Trust) -> ToolContext {
    ToolContext {
        bundle_id: "b".into(),
        session_id: "s".into(),
        trust,
        approved: false,
        subagent_depth: 0,
        action_key: None,
        room_bytes: None,
    }
}

/// A call in one of the owner's turns.
fn call(tools: &dyn ToolExecutor, name: &str, input: Value) -> ToolOutcome {
    call_at(Trust::Family, tools, name, input)
}

fn call_at(trust: Trust, tools: &dyn ToolExecutor, name: &str, input: Value) -> ToolOutcome {
    tools.execute(
        &ToolCall {
            id: "c".into(),
            name: name.into(),
            input,
        },
        &ctx(trust),
    )
}

/// The text of a call that has to succeed.
fn ok(tools: &dyn ToolExecutor, name: &str, input: Value) -> String {
    let out = call(tools, name, input.clone());
    assert!(!out.is_error, "{name} {input} failed: {}", out.content);
    out.content
}

/// The message of a call that has to fail, in a turn that stays inside the workspace.
fn err(tools: &dyn ToolExecutor, name: &str, input: Value) -> String {
    let out = call_at(Trust::Own, tools, name, input.clone());
    assert!(out.is_error, "{name} {input} succeeded: {}", out.content);
    out.content
}

/// A workspace holding `files`, each a path and its text.
fn workspace(files: &[(&str, &str)]) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    for (path, text) in files {
        let full = dir.path().join(path);
        std::fs::create_dir_all(full.parent().unwrap()).unwrap();
        std::fs::write(full, text).unwrap();
    }
    dir
}

/// `line 1` to `line n`, one per line.
fn numbered(n: usize) -> String {
    (1..=n).map(|i| format!("line {i}\n")).collect()
}

fn read(dir: &tempfile::TempDir, path: &str) -> String {
    std::fs::read_to_string(dir.path().join(path)).unwrap()
}

// ---- read_file ----

#[test]
fn read_file_shows_an_inclusive_range_and_says_how_to_continue() {
    let dir = workspace(&[("notes.txt", &numbered(10))]);
    let fs = FsTools::new(dir.path());
    assert_eq!(
        ok(
            &fs,
            "read_file",
            json!({"path": "notes.txt", "start_line": 3, "end_line": 5})
        ),
        "     3\tline 3\n     4\tline 4\n     5\tline 5\n[lines 3-5 of 10; continue with start_line 6]"
    );
    // The whole file reads as it always did.
    assert!(
        ok(&fs, "read_file", json!({"path": "notes.txt"}))
            .ends_with("    10\tline 10\n[lines 1-10 of 10]")
    );
    // The older offset and limit still work and agree with start_line.
    assert_eq!(
        ok(
            &fs,
            "read_file",
            json!({"path": "notes.txt", "offset": 4, "limit": 2})
        ),
        "     4\tline 4\n     5\tline 5\n[lines 4-5 of 10; continue with start_line 6]"
    );
    // Negative numbers count back from the last line.
    assert_eq!(
        ok(
            &fs,
            "read_file",
            json!({"path": "notes.txt", "start_line": -2})
        ),
        "     9\tline 9\n    10\tline 10\n[lines 9-10 of 10]"
    );
    assert!(
        ok(
            &fs,
            "read_file",
            json!({"path": "notes.txt", "start_line": 2, "end_line": -8})
        )
        .ends_with("[lines 2-3 of 10; continue with start_line 4]")
    );
    // A number sent as a string counts, and an end past the last line stops there.
    assert!(
        ok(
            &fs,
            "read_file",
            json!({"path": "notes.txt", "start_line": "9", "end_line": 400})
        )
        .ends_with("[lines 9-10 of 10]")
    );
}

#[test]
fn read_file_explains_ranges_it_cannot_show() {
    let dir = workspace(&[("notes.txt", &numbered(10)), ("empty.txt", "")]);
    let fs = FsTools::new(dir.path());
    let backwards = err(
        &fs,
        "read_file",
        json!({"path": "notes.txt", "start_line": 6, "end_line": 4}),
    );
    assert_eq!(
        backwards,
        "`end_line` 4 comes before the first line asked for (6); the file has 10 lines"
    );
    assert_eq!(
        ok(
            &fs,
            "read_file",
            json!({"path": "notes.txt", "start_line": 12})
        ),
        "[no lines shown: line 12 is past the last line, 10]"
    );
    assert_eq!(
        ok(
            &fs,
            "read_file",
            json!({"path": "empty.txt", "end_line": -1})
        ),
        "[the file is empty: 0 lines]"
    );
    assert!(
        err(&fs, "read_file", json!({"path": "notes.txt", "limit": -1}))
            .contains("`limit` is 1 or more")
    );
    assert!(
        err(
            &fs,
            "read_file",
            json!({"path": "notes.txt", "start_line": "three"})
        )
        .contains("`start_line` is a whole number")
    );
}

#[test]
fn read_file_cuts_long_lines_and_pages_at_the_output_limit() {
    let long = format!("{}\nshort\n", "x".repeat(5_000));
    let wide: String = (1..=2_000)
        .map(|i| format!("{i:04} {}\n", "y".repeat(95)))
        .collect();
    let dir = workspace(&[("long.txt", &long), ("wide.txt", &wide)]);
    let fs = FsTools::new(dir.path());

    let out = ok(&fs, "read_file", json!({"path": "long.txt"}));
    assert_eq!(
        out,
        format!(
            "     1\t{} […3000 more characters]\n     2\tshort\n[lines 1-2 of 2; 1 long line cut to 2000 characters]",
            "x".repeat(2_000)
        )
    );

    let page = ok(&fs, "read_file", json!({"path": "wide.txt"}));
    let (body, footer) = page.rsplit_once('\n').unwrap();
    assert!(body.len() <= 64 * 1024, "{} bytes", body.len());
    let last: usize = body
        .lines()
        .last()
        .unwrap()
        .trim_start()
        .split('\t')
        .next()
        .unwrap()
        .parse()
        .unwrap();
    assert!((500..2_000).contains(&last), "{last}");
    assert_eq!(
        footer,
        format!(
            "[lines 1-{last} of 2000; stopped at the 64 KiB output limit; continue with start_line {}]",
            last + 1
        )
    );
    // The next page starts where this one stopped.
    let next = ok(
        &fs,
        "read_file",
        json!({"path": "wide.txt", "start_line": last + 1, "end_line": last + 1}),
    );
    assert!(
        next.starts_with(&format!("{:>6}\t{:04} ", last + 1, last + 1)),
        "{next}"
    );
}

/// A read in a chat with `room` bytes left.
fn read_with_room(fs: &FsTools, room: usize, input: Value) -> String {
    let out = fs.execute(
        &ToolCall {
            id: "c".into(),
            name: "read_file".into(),
            input,
        },
        &ToolContext {
            room_bytes: Some(room),
            ..ctx(Trust::Family)
        },
    );
    assert!(!out.is_error, "{}", out.content);
    out.content
}

/// 3,000 lines of 100 bytes, about 320 KB as `read_file` numbers them.
fn long_report() -> tempfile::TempDir {
    let text: String = (1..=3_000)
        .map(|i| format!("{i:04} {}\n", "x".repeat(94)))
        .collect();
    workspace(&[("report.txt", &text)])
}

#[test]
fn a_range_that_was_asked_for_comes_back_whole_when_it_fits() {
    let dir = long_report();
    let fs = FsTools::new(dir.path());
    for (range, footer) in [
        (json!({"end_line": -1}), "\n[lines 1-3000 of 3000]"),
        (json!({"limit": 3_000}), "\n[lines 1-3000 of 3000]"),
        (
            json!({"start_line": 501, "end_line": 2_500}),
            "\n[lines 501-2500 of 3000; continue with start_line 2501]",
        ),
    ] {
        let mut input = range.clone();
        input["path"] = json!("report.txt");
        let out = read_with_room(&fs, 400_000, input);
        assert!(
            out.ends_with(footer),
            "{range}: {}",
            &out[out.len() - 200..]
        );
    }
    // A read that names no end still gets the small page.
    for range in [
        json!({}),
        json!({"start_line": 2}),
        json!({"end_line": 0}),
        json!({"limit": 0}),
    ] {
        let mut input = range.clone();
        input["path"] = json!("report.txt");
        let out = read_with_room(&fs, 400_000, input);
        assert!(out.len() < 66_000, "{range}: {} bytes", out.len());
        assert!(!out.contains("room"), "{range}");
    }
}

#[test]
fn a_range_too_big_for_the_room_left_says_how_much_fits() {
    let dir = long_report();
    let fs = FsTools::new(dir.path());
    let whole = json!({"path": "report.txt", "end_line": -1});
    let out = read_with_room(&fs, 200 * 1024, whole.clone());
    assert!(out.len() < 66_000, "{} bytes", out.len());
    let footer = out.lines().last().unwrap();
    let fits: usize = footer
        .split_once(
            "lines 1-3000 don't fit this chat, which has room for about 200 KiB, up to end_line ",
        )
        .and_then(|(_, rest)| rest.split_once(';'))
        .unwrap_or_else(|| panic!("{footer}"))
        .0
        .parse()
        .unwrap();
    // What it says fits does come back whole, and one line more doesn't.
    let input = |end: usize| json!({"path": "report.txt", "end_line": end});
    let fitting = read_with_room(&fs, 200 * 1024, input(fits));
    assert!(fitting.contains(&format!("\n[lines 1-{fits} of 3000; continue")));
    assert!(read_with_room(&fs, 200 * 1024, input(fits + 1)).contains("don't fit"));

    // The page's footer speaks of the page alone, whatever the lines past it hold.
    let mut text = std::fs::read(dir.path().join("report.txt")).unwrap();
    text[150_000] = 0xff;
    std::fs::write(dir.path().join("report.txt"), text).unwrap();
    let page = read_with_room(&fs, 200 * 1024, whole.clone());
    assert!(!page.contains("UTF-8"), "{}", page.lines().last().unwrap());

    // With less room than the usual page, the page still comes.
    let out = read_with_room(&fs, 10 * 1024, whole);
    assert!(out.len() > 60_000, "{} bytes", out.len());
    assert!(
        out.contains("has room for about 10 KiB; continue with start_line"),
        "{}",
        out.lines().last().unwrap()
    );
}

#[test]
fn read_file_pages_a_file_too_big_to_load_whole() {
    // 40,000 lines of 40 bytes: 1.6 MB, past the 1 MiB a file used to be read whole.
    let big: String = (1..=40_000)
        .map(|i| format!("{i:>8} {}\n", "z".repeat(30)))
        .collect();
    let dir = workspace(&[("big.log", &big)]);
    let fs = FsTools::new(dir.path());
    assert_eq!(
        ok(
            &fs,
            "read_file",
            json!({"path": "big.log", "start_line": -2})
        ),
        format!(
            " 39999\t   39999 {z}\n 40000\t   40000 {z}\n[lines 39999-40000 of 40000]",
            z = "z".repeat(30)
        )
    );
}

#[test]
fn read_file_refuses_what_it_cannot_show_and_says_what_to_use() {
    let dir = workspace(&[
        ("image.bin", "PNG\0\0data"),
        ("src/deep/config.toml", "a = 1\n"),
    ]);
    let fs = FsTools::new(dir.path());
    let binary = err(&fs, "read_file", json!({"path": "image.bin"}));
    assert!(
        binary.contains("binary file") && binary.contains("view_image"),
        "{binary}"
    );
    let folder = err(&fs, "read_file", json!({"path": "src"}));
    assert_eq!(
        folder,
        "`src` is a directory; list what is in it with glob (pattern `src/*`)"
    );
    assert_eq!(
        err(&fs, "read_file", json!({"path": "config.toml"})),
        "`config.toml` does not exist. Files with that name: `src/deep/config.toml`."
    );
    assert_eq!(
        err(&fs, "read_file", json!({"path": "src/nothing.md"})),
        "`src/nothing.md` does not exist; no file in the workspace is named `nothing.md` (glob finds files by pattern)."
    );
}

#[test]
fn read_file_takes_absolute_paths_inside_the_workspace_only() {
    let dir = workspace(&[("a.txt", "inside\n")]);
    let outside = workspace(&[("b.txt", "outside\n")]);
    let fs = FsTools::new(dir.path());
    let as_given = dir.path().join("a.txt");
    let canonical = dir.path().canonicalize().unwrap().join("a.txt");
    for path in [as_given, canonical] {
        assert!(
            ok(&fs, "read_file", json!({"path": path.to_string_lossy()})).contains("inside"),
            "{}",
            path.display()
        );
    }
    let escapes = [
        outside.path().join("b.txt"),
        dir.path()
            .join("..")
            .join(outside.path().file_name().unwrap())
            .join("b.txt"),
    ];
    for path in escapes {
        let refused = err(&fs, "read_file", json!({"path": path.to_string_lossy()}));
        assert!(refused.contains("outside the workspace"), "{refused}");
    }
}

#[cfg(unix)]
#[test]
fn a_workspace_reached_through_a_symlink_takes_either_spelling() {
    let real = workspace(&[("a.txt", "inside\n")]);
    let links = tempfile::tempdir().unwrap();
    let alias = links.path().join("ws");
    std::os::unix::fs::symlink(real.path(), &alias).unwrap();
    let fs = FsTools::new(&alias);
    for path in [
        alias.join("a.txt"),
        real.path().canonicalize().unwrap().join("a.txt"),
    ] {
        assert!(
            ok(&fs, "read_file", json!({"path": path.to_string_lossy()})).contains("inside"),
            "{}",
            path.display()
        );
    }
    let refused = err(
        &fs,
        "read_file",
        json!({"path": alias.join("../elsewhere.txt").to_string_lossy()}),
    );
    assert!(refused.contains("outside the workspace"), "{refused}");
}

// ---- a shell call's saved full output ----

/// A full output saved the way the sandbox writes it: stdout, then stderr, each under a header.
fn saved_output(stdout: &str, stderr: &str) -> String {
    format!("--- stdout ---\n{stdout}\n--- stderr ---\n{stderr}\n")
}

#[test]
fn a_saved_full_output_is_paged_and_searched_by_its_absolute_path() {
    let stdout: String = (1..=5_000).map(|i| format!("row {i}\n")).collect();
    let log = saved_output(stdout.trim_end(), "warning: disk almost full");
    let dir = workspace(&[("state/overflow/run-1-1.log", &log)]);
    let fs = FsTools::new(dir.path());
    let full_output = dir
        .path()
        .join("state")
        .join("overflow")
        .join("run-1-1.log");
    let path = full_output.to_string_lossy();
    assert_eq!(
        ok(&fs, "read_file", json!({"path": path, "start_line": -3})),
        "  5001\trow 5000\n  5002\t--- stderr ---\n  5003\twarning: disk almost full\n[lines 5001-5003 of 5003]"
    );
    assert_eq!(
        ok(&fs, "grep", json!({"pattern": "^row 4999$", "path": path})),
        "state/overflow/run-1-1.log:5000:row 4999"
    );
    assert_eq!(
        ok(
            &fs,
            "grep",
            json!({"pattern": "warning", "path": "state/overflow", "before_lines": 1})
        ),
        "state/overflow/run-1-1.log-5002---- stderr ---\nstate/overflow/run-1-1.log:5003:warning: disk almost full"
    );
}

#[cfg(unix)]
mod shell_overflow {
    use super::*;
    use ouro_arc::ArcStore;
    use ouro_core::redact::SecretRedactor;
    use ouro_hands::{JobManager, ShellTools};
    use ouro_sandbox::{NetworkScope, Sandbox, SandboxSpec};
    use std::sync::Arc;

    #[test]
    fn a_cut_shell_output_is_saved_scrubbed_and_read_back_by_range() {
        let work = tempfile::tempdir().unwrap();
        let state = tempfile::tempdir().unwrap();
        let sandbox = Arc::new(Sandbox::detect());
        let spec = SandboxSpec::locked_down("workspace").network(NetworkScope::Deny);
        if sandbox
            .select(&spec.clone().reads(work.path()).writes(work.path()))
            .is_err()
        {
            // This host cannot enforce the sandbox profile.
            return;
        }
        let store = Arc::new(ArcStore::open(&state.path().join("state/ouro.db")).unwrap());
        let jobs = Arc::new(JobManager::new(
            store,
            sandbox.clone(),
            state.path().join("jobs"),
        ));
        let secret = "overflow-vault-secret-7Q2";
        let redactor = Arc::new(SecretRedactor::new());
        redactor.add_vault_value(secret);
        let shell = ShellTools::new(work.path(), spec, sandbox, jobs)
            .with_redactor(redactor)
            .with_overflow_dir(work.path().join("state").join("overflow"));

        // 20,000 numbers are about 109 KB: far past the 32,000 characters returned inline.
        let out = ok(
            &shell,
            "shell",
            json!({"command": format!("seq 1 20000; echo {secret}")}),
        );
        let body: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(body["output_truncated"], true, "{body}");
        let full_output = body["full_output"].as_str().unwrap();
        let note = body["full_output_note"].as_str().unwrap();
        assert!(
            note.starts_with("All 20005 lines of output are saved in `state/overflow/run-"),
            "{note}"
        );
        assert!(
            note.contains("stdout from line 2 and stderr from line 20005."),
            "{note}"
        );
        assert!(
            note.contains("read_file") && note.contains("grep"),
            "{note}"
        );

        // The secret is scrubbed on disk as it is inline.
        let saved = std::fs::read_to_string(full_output).unwrap();
        assert!(!saved.contains(secret), "the saved output kept the secret");

        let fs = FsTools::new(work.path());
        assert_eq!(
            ok(
                &fs,
                "read_file",
                json!({"path": full_output, "start_line": 20001, "end_line": 20002})
            ),
            " 20001\t20000\n 20002\t[REDACTED:vault]\n[lines 20001-20002 of 20005; continue with start_line 20003]"
        );
        // The workspace-relative path the note gives works too.
        let rel = note.split('`').nth(1).unwrap();
        assert_eq!(
            ok(&fs, "grep", json!({"pattern": "^19999$", "path": rel})),
            format!("{rel}:20000:19999")
        );
    }
}

// ---- grep ----

#[test]
fn grep_keeps_its_default_output_and_adds_context_like_ripgrep() {
    let text = "alpha\nbeta\ngamma\ndelta\nepsilon\nzeta\neta\ntheta\n";
    let dir = workspace(&[("src/a.txt", text)]);
    let fs = FsTools::new(dir.path());
    assert_eq!(
        ok(&fs, "grep", json!({"pattern": "^gamma$"})),
        "src/a.txt:3:gamma"
    );
    assert_eq!(
        ok(
            &fs,
            "grep",
            json!({"pattern": "gamma|theta", "context_lines": 1})
        ),
        "src/a.txt-2-beta\nsrc/a.txt:3:gamma\nsrc/a.txt-4-delta\n--\nsrc/a.txt-7-eta\nsrc/a.txt:8:theta"
    );
    // Groups that touch run together, with no separator.
    assert_eq!(
        ok(
            &fs,
            "grep",
            json!({"pattern": "gamma|epsilon", "context_lines": 1})
        ),
        "src/a.txt-2-beta\nsrc/a.txt:3:gamma\nsrc/a.txt-4-delta\nsrc/a.txt:5:epsilon\nsrc/a.txt-6-zeta"
    );
    assert_eq!(
        ok(&fs, "grep", json!({"pattern": "delta", "before_lines": 2})),
        "src/a.txt-2-beta\nsrc/a.txt-3-gamma\nsrc/a.txt:4:delta"
    );
    // before_lines and after_lines each override context_lines on their side.
    assert_eq!(
        ok(
            &fs,
            "grep",
            json!({"pattern": "delta", "context_lines": 3, "after_lines": 1})
        ),
        "src/a.txt-1-alpha\nsrc/a.txt-2-beta\nsrc/a.txt-3-gamma\nsrc/a.txt:4:delta\nsrc/a.txt-5-epsilon"
    );
}

#[test]
fn grep_lists_files_or_counts_matches_on_request() {
    let dir = workspace(&[
        ("a.rs", "todo\nfine\ntodo\n"),
        ("b.rs", "todo\n"),
        ("c.rs", "fine\n"),
    ]);
    let fs = FsTools::new(dir.path());
    assert_eq!(
        ok(
            &fs,
            "grep",
            json!({"pattern": "todo", "output_mode": "files_with_matches"})
        ),
        "a.rs\nb.rs"
    );
    assert_eq!(
        ok(
            &fs,
            "grep",
            json!({"pattern": "todo", "output_mode": "count"})
        ),
        "a.rs:2\nb.rs:1\n[total: 3 matching lines in 2 files]"
    );
    assert_eq!(
        ok(&fs, "grep", json!({"pattern": "todo", "output_mode": ""})),
        ok(&fs, "grep", json!({"pattern": "todo"}))
    );
    let bad = err(
        &fs,
        "grep",
        json!({"pattern": "todo", "output_mode": "lines"}),
    );
    assert_eq!(
        bad,
        "`output_mode` is `content` (matching lines, the default), `files_with_matches` or `count`, not `lines`"
    );
}

#[test]
fn grep_globs_name_files_at_any_depth_and_take_alternatives() {
    let dir = workspace(&[
        ("top.rs", "hit\n"),
        ("src/lib.rs", "hit\n"),
        ("src/view.ts", "hit\n"),
        ("src/ui/app.tsx", "hit\n"),
        ("docs/hit.md", "hit\n"),
    ]);
    let fs = FsTools::new(dir.path());
    let files = |glob: &str| {
        ok(
            &fs,
            "grep",
            json!({"pattern": "hit", "glob": glob, "output_mode": "files_with_matches"}),
        )
    };
    assert_eq!(files("*.rs"), "src/lib.rs\ntop.rs");
    assert_eq!(files("*.{ts,tsx}"), "src/ui/app.tsx\nsrc/view.ts");
    assert_eq!(files("src/*.rs"), "src/lib.rs");
    assert_eq!(files("./src/**/*.tsx"), "src/ui/app.tsx");
    assert_eq!(
        ok(&fs, "grep", json!({"pattern": "hit", "glob": "*.py"})),
        "no matches: no file in the workspace matches glob `*.py`"
    );
}

#[test]
fn grep_ignores_case_on_request_and_says_when_case_hid_a_match() {
    let dir = workspace(&[("a.txt", "Hello World\n"), ("b.txt", "nothing\n")]);
    let fs = FsTools::new(dir.path());
    assert_eq!(
        ok(
            &fs,
            "grep",
            json!({"pattern": "hello", "case_insensitive": true})
        ),
        "a.txt:1:Hello World"
    );
    assert_eq!(
        ok(&fs, "grep", json!({"pattern": "hello"})),
        "no matches in 2 files; with case_insensitive: true, 1 line would match"
    );
}

#[test]
fn grep_errors_say_what_to_fix() {
    let dir = workspace(&[("a.txt", "call(x)\n")]);
    let fs = FsTools::new(dir.path());
    let bad = err(&fs, "grep", json!({"pattern": "call("}));
    assert!(
        bad.starts_with("bad pattern: ") && bad.contains("put a backslash before"),
        "{bad}"
    );
    assert_eq!(
        ok(&fs, "grep", json!({"pattern": r"call\("})),
        "a.txt:1:call(x)"
    );
    assert_eq!(
        err(&fs, "grep", json!({"pattern": "x", "path": "lib"})),
        "`lib` does not exist; no file in the workspace is named `lib` (glob finds files by pattern)."
    );
    assert_eq!(
        ok(
            &fs,
            "grep",
            json!({"pattern": "x", "path": "a.txt", "context_lines": "1"})
        ),
        "a.txt:1:call(x)"
    );
    assert!(
        err(&fs, "grep", json!({"pattern": "x", "context_lines": -1}))
            .contains("`context_lines` is 0 or more")
    );
}

#[test]
fn grep_names_files_too_big_to_walk_and_searches_them_when_named() {
    let dir = workspace(&[("small.log", "needle\n")]);
    // 17 MiB of 1 KiB lines, then the match.
    let mut big = format!("{}\n", "x".repeat(1_023)).repeat(17 * 1_024);
    big.push_str("needle at the end\n");
    std::fs::write(dir.path().join("big.log"), &big).unwrap();
    let fs = FsTools::new(dir.path());
    assert_eq!(
        ok(&fs, "grep", json!({"pattern": "needle"})),
        "small.log:1:needle\n[not searched, over 16 MiB: `big.log`; pass one as path to search it]"
    );
    assert_eq!(
        ok(&fs, "grep", json!({"pattern": "needle", "path": "big.log"})),
        format!("big.log:{}:needle at the end", 17 * 1_024 + 1)
    );
}

#[test]
fn grep_says_when_a_named_file_is_binary() {
    let dir = workspace(&[("blob.bin", "needle\0\0")]);
    let fs = FsTools::new(dir.path());
    assert_eq!(
        ok(
            &fs,
            "grep",
            json!({"pattern": "needle", "path": "blob.bin"})
        ),
        "no matches: `blob.bin` is a binary file (it contains NUL bytes), and grep searches text"
    );
}

// ---- edit_file ----

#[test]
fn habit_file_tools_keep_the_first_request_and_leave_other_markdown_alone() {
    let dir = workspace(&[("habits/old.md", "---\ntitle: Legacy\n---\nLook.\n")]);
    let root = dir.path();
    let place = ouro_hands::Place::new(root, root, None).with_habit_origin(Some(
        ouro_arc::HabitOrigin::Requested {
            by: "fixture-first".into(),
            chat: "teams:fixture-room".into(),
            at_ms: 123,
        },
    ));
    let fs = FsTools::new(place.clone());
    let text = "\u{feff}---\r\ntitle: Check\r\n---\r\nLook.\r\nhabit_origin: ordinary text\r\n";
    let read = |path: &str| std::fs::read_to_string(root.join(path)).unwrap();
    for path in [
        "habits/old.md",
        "habits/check-ledger.md",
        "docs/habits/check.md",
    ] {
        ok(&fs, "write_file", json!({"path":path, "content":text}));
        assert_eq!(read(path), text);
    }
    let path = "habits/check.md";
    let (start, rest) = text.split_once("Check").unwrap();
    ok(
        &fs,
        "write_file",
        json!({"path":path, "content":format!("{start}Check\r\n")}),
    );
    ok(
        &fs,
        "append_file",
        json!({"path":path, "content":rest.trim_start()}),
    );
    let made = read(path);
    assert!(made.contains("fixture-first") && made.ends_with("habit_origin: ordinary text\r\n"));
    let other = place.with_habit_origin(Some(ouro_arc::HabitOrigin::SelfMade));
    let fs = FsTools::new(other.clone());
    let refused = call(
        &fs,
        "edit_file",
        json!({"path":path,"old":"fixture-first","new":"fixture-second"}),
    );
    assert!(refused.is_error && refused.content.contains("original habit attribution"));
    assert_eq!(read(path), made);
    let patch_tools = PatchTools::new(other);
    let patch = "*** Begin Patch\n*** Update File: habits/check.md\n*** Move to: habits/renamed.md\n@@\n-Look.\n+Look again.\n*** End Patch";
    ok(&patch_tools, "apply_patch", json!({"patch":patch}));
    assert_eq!(
        read("habits/renamed.md"),
        made.replace("Look.", "Look again.")
    );
    let patch = "*** Begin Patch\n*** Delete File: habits/renamed.md\n*** Add File: habits/renamed.md\n+---\n+title: New wording\n+---\n+Look again.\n*** End Patch";
    ok(&patch_tools, "apply_patch", json!({"patch":patch}));
    assert!(read("habits/renamed.md").contains("fixture-first"));

    // Replacing it in parts can't lose whose it was, and a file that isn't UTF-8 can be repaired.
    let kept = read("habits/renamed.md");
    let refused = call(
        &fs,
        "write_file",
        json!({"path":"habits/renamed.md","content":"---\ntitle: Part one\n"}),
    );
    assert!(refused.is_error && refused.content.contains("closing `---`"));
    let input = json!({"path":"habits/renamed.md","old":"---\nLook again.","new":"Look again."});
    let refused = call(&fs, "edit_file", input);
    assert!(refused.is_error && refused.content.contains("closing `---`"));
    let patch = "*** Begin Patch\n*** Update File: habits/renamed.md\n@@\n----\n-Look again.\n+Look again.\n*** End Patch";
    let refused = call(&patch_tools, "apply_patch", json!({"patch":patch}));
    assert!(refused.is_error && refused.content.contains("closing `---`"));
    assert_eq!(read("habits/renamed.md"), kept);
    std::fs::write(
        root.join("habits/bad.md"),
        b"---\ntitle: \xff\n---\nLook.\n",
    )
    .unwrap();
    let whole = "---\ntitle: Good\n---\nLook.\n";
    ok(
        &fs,
        "write_file",
        json!({"path":"habits/bad.md","content":whole}),
    );
    assert_eq!(read("habits/bad.md"), whole);

    // A draft moved in is a new habit: this turn's, not whoever its text names.
    let draft = kept.replace("title: New wording", "title: Draft");
    std::fs::create_dir(root.join("drafts")).unwrap();
    std::fs::write(root.join("drafts/new.md"), draft).unwrap();
    let patch = "*** Begin Patch\n*** Update File: drafts/new.md\n*** Move to: habits/new.md\n@@\n-title: Draft\n+title: Moved\n*** End Patch";
    ok(&patch_tools, "apply_patch", json!({"patch":patch}));
    let moved = read("habits/new.md");
    assert!(moved.contains(r#""kind":"self""#) && !moved.contains("fixture-first"));

    // Made again under the old name, it is another habit, though the same turn made both.
    ok(
        &fs,
        "write_file",
        json!({"path":"habits/new.md","content":moved}),
    );
    assert_eq!(read("habits/new.md"), moved);
    std::fs::remove_file(root.join("habits/new.md")).unwrap();
    ok(
        &fs,
        "write_file",
        json!({"path":"habits/new.md","content":moved}),
    );
    assert_ne!(read("habits/new.md"), moved);

    // Another spelling of the folder, where the disk takes it for the same one.
    if root.join("Habits").exists() {
        ok(
            &fs,
            "write_file",
            json!({"path":"Habits/renamed.md","content":whole}),
        );
        assert!(read("habits/renamed.md").contains("fixture-first"));
    }
}

#[test]
fn the_first_habit_keeps_who_asked_however_its_new_folder_is_spelled() {
    let text = "---\ntitle: Check\n---\nLook.\n";
    let patch = "*** Begin Patch\n*** Add File: Habits/check.md\n+---\n+title: Check\n+---\n+Look.\n*** End Patch";
    for patched in [false, true] {
        let dir = workspace(&[]);
        let root = dir.path();
        let place = ouro_hands::Place::new(root, root, None)
            .with_habit_origin(Some(ouro_arc::HabitOrigin::SelfMade));
        if patched {
            ok(
                &PatchTools::new(place),
                "apply_patch",
                json!({"patch":patch}),
            );
        } else {
            let input = json!({"path":"Habits/check.md", "content":text});
            ok(&FsTools::new(place), "write_file", input);
        }
        // It is a habit only where the disk takes both spellings for the same folder.
        let is_habit = root.join("habits/check.md").exists();
        let made = std::fs::read_to_string(root.join("Habits/check.md")).unwrap();
        assert_eq!(
            made.contains("habit_origin"),
            is_habit,
            "patched: {patched}"
        );
    }
}

#[test]
fn edit_file_and_apply_patch_change_a_file_of_any_size() {
    let mut text = ("x".repeat(1_023) + "\n").repeat(1_100);
    text.push_str("first\nlast\n");
    let dir = workspace(&[("big.txt", &text)]);
    let fs = FsTools::new(dir.path());
    ok(
        &fs,
        "edit_file",
        json!({"path": "big.txt", "old": "first", "new": "second"}),
    );
    let patch = "--- a/big.txt\n+++ b/big.txt\n@@ -1101,2 +1101,2 @@\n second\n-last\n+end\n";
    ok(
        &PatchTools::new(dir.path()),
        "apply_patch",
        json!({"patch": patch}),
    );
    assert!(read(&dir, "big.txt").ends_with("x\nsecond\nend\n"));
}

#[test]
fn edit_file_names_the_whitespace_that_differs() {
    let dir = workspace(&[(
        "main.rs",
        "fn main() {\n\tlet x = 1;\n\tprintln!(\"{x}\");\n}\n",
    )]);
    let fs = FsTools::new(dir.path());
    let miss = err(
        &fs,
        "edit_file",
        json!({
            "path": "main.rs",
            "old": "    let x = 1;\n    println!(\"{x}\");",
            "new": "    let x = 2;\n    println!(\"{x}\");"
        }),
    );
    assert_eq!(
        miss,
        "`old` was not found in main.rs; nothing changed. `old` matches lines 2-3 except for whitespace: line 2 starts with 1 tab in the file but 4 spaces in `old`. Copy the exact whitespace from the file:\n<outside from=\"the file\">\n     1\tfn main() {\n     2\t\tlet x = 1;\n     3\t\tprintln!(\"{x}\");\n     4\t}\n</outside>\nread_file with start_line 1 and end_line 4 shows the current text."
    );
    assert_eq!(
        read(&dir, "main.rs"),
        "fn main() {\n\tlet x = 1;\n\tprintln!(\"{x}\");\n}\n"
    );
}

#[test]
fn edit_file_shows_the_closest_lines_and_the_first_difference() {
    let dir = workspace(&[(
        "config.py",
        "DEBUG = False\nPORT = 8080\nHOST = \"0.0.0.0\"\nWORKERS = 4\n",
    )]);
    let fs = FsTools::new(dir.path());
    let miss = err(
        &fs,
        "edit_file",
        json!({
            "path": "config.py",
            "old": "PORT = 8080\nHOST = \"localhost\"\nWORKERS = 4\n",
            "new": "PORT = 9090\n"
        }),
    );
    assert_eq!(
        miss,
        "`old` was not found in config.py; nothing changed. The closest text is lines 2-4, where 2 of 3 lines match exactly. The first difference is line 3:\n  old:  `HOST = \"localhost\"`\n<outside from=\"the file\">\n  file: `HOST = \"0.0.0.0\"`\n     1\tDEBUG = False\n     2\tPORT = 8080\n     3\tHOST = \"0.0.0.0\"\n     4\tWORKERS = 4\n</outside>\nread_file with start_line 1 and end_line 4 shows the current text."
    );
}

#[test]
fn edit_file_notices_an_edit_that_is_already_in_place() {
    let dir = workspace(&[("a.txt", "one\ntwo\nthree\n")]);
    let fs = FsTools::new(dir.path());
    let edit = json!({"path": "a.txt", "old": "two", "new": "TWO"});
    assert_eq!(
        ok(&fs, "edit_file", edit.clone()),
        "replaced 1 occurrence(s) in a.txt at line 2"
    );
    assert_eq!(
        err(&fs, "edit_file", edit),
        "`old` was not found in a.txt; nothing changed. `new` already appears at line 2, so this edit may already be in place:\n<outside from=\"the file\">\n     1\tone\n     2\tTWO\n     3\tthree\n</outside>\nread_file with start_line 1 and end_line 3 shows the current text."
    );
}

#[test]
fn edit_file_spots_line_breaks_sent_as_backslash_sequences() {
    let dir = workspace(&[("a.txt", "first\nsecond\n")]);
    let fs = FsTools::new(dir.path());
    assert_eq!(
        err(
            &fs,
            "edit_file",
            json!({"path": "a.txt", "old": "first\\nsecond", "new": "first\\nthird"})
        ),
        "`old` was not found in a.txt; nothing changed. `old` holds backslash sequences such as `\\n`, `\\t` or `\\\"` where the file has real line breaks, tabs or quotes; written out, it matches at line 1. Send `old` and `new` with the real characters."
    );
}

#[test]
fn edit_file_says_when_nothing_resembles_old() {
    let dir = workspace(&[("a.txt", "alpha\nbeta\n")]);
    let fs = FsTools::new(dir.path());
    assert_eq!(
        err(
            &fs,
            "edit_file",
            json!({"path": "a.txt", "old": "completely different words", "new": "x"})
        ),
        "`old` was not found in a.txt; nothing changed. Nothing in a.txt resembles it: check the path, or search for a distinctive word with grep."
    );
}

#[test]
fn edit_file_lists_the_lines_an_ambiguous_old_matches() {
    let dir = workspace(&[("a.txt", "x = 1\ny = 2\nx = 1\n")]);
    let fs = FsTools::new(dir.path());
    assert_eq!(
        err(
            &fs,
            "edit_file",
            json!({"path": "a.txt", "old": "x = 1", "new": "x = 3"})
        ),
        "`old` matches 2 places in a.txt, at lines 1 and 3; add surrounding lines to make it unique, or set replace_all to change them all"
    );
}

#[test]
fn edit_file_matches_plain_newlines_in_a_crlf_file_and_keeps_crlf() {
    let dir = workspace(&[("win.txt", "one\r\ntwo\r\nthree\r\n")]);
    let fs = FsTools::new(dir.path());
    assert_eq!(
        ok(
            &fs,
            "edit_file",
            json!({"path": "win.txt", "old": "one\ntwo", "new": "uno\ndos"})
        ),
        "replaced 1 occurrence(s) in win.txt at line 1 (matched with the file's CRLF line endings)"
    );
    assert_eq!(read(&dir, "win.txt"), "uno\r\ndos\r\nthree\r\n");
}

#[test]
fn edit_file_reports_where_each_replacement_lands() {
    let dir = workspace(&[("a.txt", "a\nX\nb\nX\n")]);
    let fs = FsTools::new(dir.path());
    assert_eq!(
        ok(
            &fs,
            "edit_file",
            json!({"path": "a.txt", "old": "X", "new": "Y1\nY2", "replace_all": true})
        ),
        "replaced 2 occurrence(s) in a.txt at lines 2 and 5"
    );
    assert_eq!(read(&dir, "a.txt"), "a\nY1\nY2\nb\nY1\nY2\n");
}

#[test]
fn edit_file_on_a_missing_path_names_files_with_that_name() {
    let dir = workspace(&[("src/lib.rs", "pub fn f() {}\n")]);
    let fs = FsTools::new(dir.path());
    assert_eq!(
        err(
            &fs,
            "edit_file",
            json!({"path": "lib.rs", "old": "f", "new": "g"})
        ),
        "`lib.rs` does not exist. Files with that name: `src/lib.rs`."
    );
}

// ---- apply_patch ----

fn patch(dir: &tempfile::TempDir, text: &str) -> ToolOutcome {
    call(
        &PatchTools::new(dir.path()),
        "apply_patch",
        json!({ "patch": text }),
    )
}

fn patch_err(dir: &tempfile::TempDir, text: &str) -> String {
    let out = patch(dir, text);
    assert!(out.is_error, "patch applied: {}", out.content);
    out.content
}

#[test]
fn apply_patch_shows_the_closest_lines_for_a_stale_hunk() {
    let app = "import os\nimport sys\n\ndef main():\n    print(\"hello\")\n    return 0\n";
    let dir = workspace(&[("app.py", app)]);
    let miss = patch_err(
        &dir,
        "--- a/app.py\n+++ b/app.py\n@@ -4,3 +4,3 @@\n def main():\n-    print(\"hello world\")\n+    print(\"goodbye\")\n     return 0\n",
    );
    assert_eq!(
        miss,
        "patch failed at `app.py` hunk #1: expected context did not match file contents\nThe closest text is lines 4-6, where 2 of 3 lines match exactly. The first difference is line 5:\n  hunk: `    print(\"hello world\")`\n<outside from=\"the file\">\n  file: `    print(\"hello\")`\n     3\t\n     4\tdef main():\n     5\t    print(\"hello\")\n     6\t    return 0\n</outside>\nread_file with start_line 2 and end_line 6 shows the current text."
    );
    assert_eq!(read(&dir, "app.py"), app);
}

#[test]
fn apply_patch_names_the_whitespace_that_differs() {
    let dir = workspace(&[("main.go", "func main() {\n\tfmt.Println(\"hi\")\n}\n")]);
    let miss = patch_err(
        &dir,
        "*** Begin Patch\n*** Update File: main.go\n@@\n func main() {\n-    fmt.Println(\"hi\")\n+    fmt.Println(\"bye\")\n }\n*** End Patch\n",
    );
    assert_eq!(
        miss,
        "patch failed at `main.go` hunk #1: expected context did not match file contents\nThe hunk matches lines 1-3 except for whitespace: line 2 starts with 1 tab in the file but 4 spaces in the hunk. Copy the exact whitespace from the file:\n<outside from=\"the file\">\n     1\tfunc main() {\n     2\t\tfmt.Println(\"hi\")\n     3\t}\n</outside>\nread_file with start_line 1 and end_line 3 shows the current text."
    );
}

#[test]
fn apply_patch_notices_a_patch_that_is_already_applied() {
    let dir = workspace(&[("a.txt", "alpha\nbeta\ngamma\n")]);
    let change = "*** Begin Patch\n*** Update File: a.txt\n@@\n alpha\n-beta\n+BETA\n gamma\n*** End Patch\n";
    assert!(!patch(&dir, change).is_error);
    assert_eq!(
        patch_err(&dir, change),
        "patch failed at `a.txt` hunk #1: expected context did not match file contents\nThe hunk's result is already at lines 1-3, so the patch may already be applied:\n<outside from=\"the file\">\n     1\talpha\n     2\tBETA\n     3\tgamma\n</outside>"
    );
}

#[test]
fn apply_patch_lists_where_an_ambiguous_hunk_fits() {
    let dir = workspace(&[
        (
            "twice.txt",
            "start\nvalue = 1\nend\nstart\nvalue = 1\nend\n",
        ),
        ("pair.txt", "x\nA\ny\nA\nz\n"),
    ]);
    assert_eq!(
        patch_err(
            &dir,
            "*** Begin Patch\n*** Update File: twice.txt\n@@\n-value = 1\n+value = 2\n*** End Patch\n"
        ),
        "patch failed at `twice.txt` hunk #1: hunk context is ambiguous (2 matches); it starts at lines 2 and 5, so include more surrounding context or an `@@` line naming text above the change"
    );
    // A header line number halfway between two matches picks neither.
    assert_eq!(
        patch_err(
            &dir,
            "--- a/pair.txt\n+++ b/pair.txt\n@@ -3,1 +3,1 @@\n-A\n+B\n"
        ),
        "patch failed at `pair.txt` hunk #1: hunk context matched 2 locations and expected line 3 did not match; it starts at lines 2 and 4, so include more surrounding context or correct the `@@` line numbers"
    );
}

#[test]
fn apply_patch_explains_hunks_against_the_file_on_disk() {
    let dir = workspace(&[("n.txt", &numbered(10)), ("f.txt", "a\nb\nc\nd\n")]);
    // The first hunk adds two lines; the second is stale. Its line numbers are the ones a
    // fresh read of the unchanged file shows.
    let miss = patch_err(
        &dir,
        "--- a/n.txt\n+++ b/n.txt\n@@ -1,2 +1,4 @@\n line 1\n+new a\n+new b\n line 2\n@@ -8,3 +10,3 @@\n line 8\n-line 9 changed\n+line 9 again\n line 10\n",
    );
    assert_eq!(
        miss,
        "patch failed at `n.txt` hunk #2: expected context did not match file contents\nThe closest text is lines 8-10, where 2 of 3 lines match exactly. The first difference is line 9:\n  hunk: `line 9 changed`\n<outside from=\"the file\">\n  file: `line 9`\n     7\tline 7\n     8\tline 8\n     9\tline 9\n    10\tline 10\n</outside>\nread_file with start_line 6 and end_line 10 shows the current text."
    );
    // A hunk whose lines an earlier hunk of the same patch already changed.
    assert_eq!(
        patch_err(
            &dir,
            "*** Begin Patch\n*** Update File: f.txt\n@@\n-b\n+B\n@@\n b\n-c\n+C\n*** End Patch\n"
        ),
        "patch failed at `f.txt` hunk #2: expected context did not match file contents\nThe hunk's lines are at lines 2-3 of the file, but an earlier hunk in this patch changes them; merge the two hunks into one."
    );
    // An end-of-file mark on lines that are not at the end.
    assert_eq!(
        patch_err(
            &dir,
            "*** Begin Patch\n*** Update File: f.txt\n@@\n-a\n+A\n*** End of File\n*** End Patch\n"
        ),
        "patch failed at `f.txt` hunk #1: expected end-of-file context did not match\nThe hunk's lines are at line 1, but `*** End of File` says they end the file, which has 4 lines; drop that marker to patch them where they are."
    );
    assert_eq!(read(&dir, "n.txt"), numbered(10));
    assert_eq!(read(&dir, "f.txt"), "a\nb\nc\nd\n");
}

#[test]
fn apply_patch_on_a_missing_or_existing_file_says_what_to_do() {
    let dir = workspace(&[("src/lib.rs", "pub fn f() {}\n")]);
    assert_eq!(
        patch_err(
            &dir,
            "*** Begin Patch\n*** Update File: lib.rs\n@@\n-a\n+b\n*** End Patch\n"
        ),
        "patch failed at `lib.rs`: target file does not exist. Files with that name: `src/lib.rs`."
    );
    assert_eq!(
        patch_err(
            &dir,
            "*** Begin Patch\n*** Delete File: src/lib.rs\n*** Update File: src/lib.rs\n@@\n-pub fn f() {}\n+pub fn g() {}\n*** End Patch\n"
        ),
        "patch failed at `src/lib.rs`: target file does not exist (an earlier operation in this patch deletes or moves it)"
    );
    assert_eq!(
        patch_err(
            &dir,
            "*** Begin Patch\n*** Add File: src/lib.rs\n+pub fn h() {}\n*** End Patch\n"
        ),
        "patch failed at `src/lib.rs`: cannot add file that already exists; change it with hunks against its current text, or replace it whole with write_file"
    );
}

// ---- descriptors ----

#[test]
fn descriptors_offer_the_new_options_and_keep_the_old_ones() {
    let fs = FsTools::new(".");
    let descriptors = fs.descriptors();
    let schema = |name: &str| {
        descriptors
            .iter()
            .find(|d| d.name == name)
            .unwrap()
            .input_schema
            .clone()
    };
    let read = schema("read_file");
    assert_eq!(read["required"], json!(["path"]));
    for key in ["path", "start_line", "end_line", "limit"] {
        assert!(
            read["properties"].get(key).is_some(),
            "read_file lacks {key}"
        );
    }
    let grep = schema("grep");
    assert_eq!(grep["required"], json!(["pattern"]));
    for key in [
        "pattern",
        "path",
        "glob",
        "case_insensitive",
        "output_mode",
        "context_lines",
        "before_lines",
        "after_lines",
    ] {
        assert!(grep["properties"].get(key).is_some(), "grep lacks {key}");
    }
    assert_eq!(
        grep["properties"]["output_mode"]["enum"],
        json!(["content", "files_with_matches", "count"])
    );
    let edit = schema("edit_file");
    assert_eq!(edit["required"], json!(["path", "old", "new"]));
}

// ---- a lesson in psyche/TACIT.md ----

/// What `out` said, once it has written `text` to `path`.
fn wrote(dir: &tempfile::TempDir, out: ToolOutcome, path: &str, text: &str) -> String {
    assert!(!out.is_error, "{path}: {}", out.content);
    assert_eq!(read(dir, path), text);
    out.content
}

#[test]
fn each_write_to_tacit_asks_whether_every_agent_needs_it_and_no_other_file_does() {
    for (path, asks) in [
        ("psyche/TACIT.md", true),
        ("agents/me.ouro/psyche/TACIT.md", true),
        ("psyche/SOUL.md", false),
        ("diary/2026-12-22.md", false),
        ("docs/TACIT.md", false),
    ] {
        let dir = workspace(&[]);
        let fs = FsTools::new(dir.path());
        let write = call(&fs, "write_file", json!({"path": path, "content": "one\n"}));
        let edit = json!({"path": path, "old": "one", "new": "two"});
        let said = [
            wrote(&dir, write, path, "one\n"),
            wrote(&dir, call(&fs, "edit_file", edit), path, "two\n"),
            wrote(
                &dir,
                patch(
                    &dir,
                    &format!("--- a/{path}\n+++ b/{path}\n@@ -1 +1 @@\n-two\n+three\n"),
                ),
                path,
                "three\n",
            ),
        ];
        for said in said {
            for ask in ["does it apply to every agent?", "say until when"] {
                assert_eq!(said.contains(ask), asks, "{said}");
            }
        }
    }
}

#[test]
fn a_patch_asks_about_a_lesson_moved_into_tacit_and_not_about_one_deleted() {
    let dir = workspace(&[("notes.md", "one\n")]);
    let moved = patch(
        &dir,
        "*** Begin Patch\n*** Update File: notes.md\n*** Move to: psyche/TACIT.md\n@@\n-one\n+two\n*** End Patch",
    );
    let said = wrote(&dir, moved, "psyche/TACIT.md", "two\n");
    assert!(said.contains("does it apply to every agent?"), "{said}");
    let gone = patch(
        &dir,
        "*** Begin Patch\n*** Delete File: psyche/TACIT.md\n*** End Patch",
    );
    assert!(!gone.is_error, "{}", gone.content);
    assert!(!gone.content.contains("every agent"), "{}", gone.content);
}
