use ouro_core::exec::*;
use ouro_hands::*;
use serde_json::{Value, json};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

fn ctx() -> ToolContext {
    ToolContext {
        bundle_id: "b".into(),
        session_id: "s".into(),
        trust: Trust::Own,
        approved: false,
        subagent_depth: 0,
        action_key: None,
        room_bytes: None,
    }
}

fn run(tools: &dyn ToolExecutor, name: &str, input: Value) -> ToolOutcome {
    tools.execute(
        &ToolCall {
            id: "c".into(),
            name: name.into(),
            input,
        },
        &ctx(),
    )
}

/// Runs the test `name` again in a process of its own with `umask` and a home folder made for it;
/// true in that process.
fn under_umask(umask: &str, name: &str) -> bool {
    const INSIDE: &str = "OURO_TEST_UMASK";
    if std::env::var(INSIDE).is_ok_and(|inside| inside == umask) {
        return true;
    }
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    std::fs::create_dir(&home).unwrap();
    let output = std::process::Command::new("/bin/sh")
        .env(INSIDE, umask)
        .env("HOME", home)
        .args(["-c", r#"umask "$1" && exec "$2" --exact "$3""#, "ouro-test"])
        .arg(umask)
        .arg(std::env::current_exe().unwrap())
        .arg(format!("tool_file_modes::{name}"))
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success() && stdout.contains("1 passed"),
        "{stdout}\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    false
}

fn mode_of(path: &Path) -> u32 {
    std::fs::metadata(path).unwrap().permissions().mode() & 0o777
}

/// #4097: only the agent's own files stay private when the daemon's umask is.
#[test]
fn new_files_in_a_checkout_get_normal_modes_and_the_agents_own_stay_private() {
    if !under_umask(
        "077",
        "new_files_in_a_checkout_get_normal_modes_and_the_agents_own_stay_private",
    ) {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let top = dir.path().canonicalize().unwrap();
    let (bundle, outside) = (top.join("me.ouro"), top.join("checkout"));
    std::fs::create_dir_all(bundle.join("state")).unwrap();
    std::fs::create_dir_all(bundle.join("work/repo/.git")).unwrap();
    std::fs::create_dir_all(bundle.join("state/tmp/repo/.git")).unwrap();
    std::fs::create_dir(&outside).unwrap();
    std::fs::write(outside.join("already"), "private").unwrap();

    let place = || Place::new(&bundle, &bundle, None);
    let (files, patches) = (FsTools::new(place()), PatchTools::new(place()));
    let family = ToolContext {
        trust: Trust::Family,
        ..ctx()
    };
    let call = |tools: &dyn ToolExecutor, name: &str, input: Value| {
        let call = ToolCall {
            id: "c".into(),
            name: name.into(),
            input,
        };
        let out = tools.execute(&call, &family);
        assert!(!out.is_error, "{name}: {}", out.content);
    };
    let write = |tool: &str, path: &Path| {
        call(&files, tool, json!({"path": path, "content": "x\n"}));
        assert_eq!(std::fs::read_to_string(path).unwrap(), "x\n");
    };
    let add = |path: &Path| {
        let path = path.display();
        let patch = format!("*** Begin Patch\n*** Add File: {path}\n+x\n*** End Patch\n");
        call(&patches, "apply_patch", json!({"patch": patch}));
    };

    for repo in [&outside, &bundle.join("work/repo")] {
        write("write_file", &repo.join("new/deep/written"));
        write("append_file", &repo.join("appended"));
        add(&repo.join("patched/file"));
        for file in ["new/deep/written", "appended", "patched/file"] {
            assert_eq!(mode_of(&repo.join(file)), 0o644, "{file}");
        }
        for made in ["new", "new/deep", "patched"] {
            assert_eq!(mode_of(&repo.join(made)), 0o755, "{made}");
        }
    }
    for own in ["note.md", "diary/today.md", "state/own", "state/tmp/repo/x"] {
        write("write_file", &bundle.join(own));
        assert_eq!(mode_of(&bundle.join(own)), 0o600, "{own}");
    }
    assert_eq!(mode_of(&bundle.join("diary")), 0o700);
    call(
        &files,
        "write_file",
        json!({"path": outside.join("already"), "content": "x"}),
    );
    assert_eq!(mode_of(&outside.join("already")), 0o600);

    // A private file a patch moves stays private, and one from a checkout becomes private among
    // the agent's own.
    let (moved, own) = (outside.join("moved"), bundle.join("diary/moved"));
    for (from, to) in [("already", &moved), ("appended", &own)] {
        let patch = format!(
            "*** Begin Patch\n*** Update File: {}\n*** Move to: {}\n@@\n-x\n+y\n*** End Patch\n",
            outside.join(from).display(),
            to.display()
        );
        call(&patches, "apply_patch", json!({"patch": patch}));
        assert_eq!(mode_of(to), 0o600, "{from}");
    }

    // One a patch deletes is put back private when the rest can't be written: `z` can't be both
    // a file and a folder.
    let patch = format!(
        "*** Begin Patch\n*** Delete File: {}\n*** Add File: {z}\n+x\n*** Add File: {z}/file\n+x\n*** End Patch\n",
        moved.display(),
        z = outside.join("z").display()
    );
    let refused = patches.apply(&patch, &family).unwrap_err();
    assert!(refused.contains("rolled back"), "{refused}");
    assert!(std::fs::read_to_string(&moved).unwrap().starts_with('y'));
    assert_eq!(mode_of(&moved), 0o600);

    // So does one the patch edits before it moves it.
    let twice = outside.join("twice");
    let patch = format!(
        "*** Begin Patch\n*** Update File: {from}\n@@\n-y\n+w\n*** Update File: {from}\n*** Move to: {}\n@@\n-w\n+y\n*** End Patch\n",
        twice.display(),
        from = moved.display()
    );
    call(&patches, "apply_patch", json!({"patch": patch}));
    assert_eq!(mode_of(&twice), 0o600);
    let moved = twice;

    // A new file takes no mode from one that was moved there and deleted earlier in the patch.
    let patch = format!(
        "*** Begin Patch\n*** Update File: {}\n*** Move to: {again}\n@@\n-y\n+z\n*** Delete File: {again}\n*** Add File: {again}\n+new\n*** End Patch\n",
        moved.display(),
        again = outside.join("again").display()
    );
    call(&patches, "apply_patch", json!({"patch": patch}));
    assert_eq!(mode_of(&outside.join("again")), 0o644);

    // A script stays runnable where it moves to, and a read-only file stays read-only.
    for (from, mode, moved) in [("script", 0o755, 0o755), ("fixed", 0o444, 0o444)] {
        let (from, to) = (outside.join(from), outside.join(format!("{from}-moved")));
        std::fs::write(&from, "x\n").unwrap();
        std::fs::set_permissions(&from, std::fs::Permissions::from_mode(mode)).unwrap();
        let patch = format!(
            "*** Begin Patch\n*** Update File: {}\n*** Move to: {}\n@@\n-x\n+y\n*** End Patch\n",
            from.display(),
            to.display()
        );
        call(&patches, "apply_patch", json!({"patch": patch}));
        assert_eq!(mode_of(&to), moved, "{}", to.display());
    }

    // The agent's own work opens files without following links, and gets the same modes.
    let repo = bundle.join("work/repo");
    let call = |tools: &dyn ToolExecutor, name: &str, input: Value| {
        let out = run(tools, name, input);
        assert!(!out.is_error, "{name}: {}", out.content);
    };
    for (tool, file) in [
        ("write_file", "own/deep/written"),
        ("append_file", "own-appended"),
    ] {
        let path = repo.join(file);
        call(&files, tool, json!({"path": path, "content": "x\n"}));
        assert_eq!(mode_of(&path), 0o644, "{file}");
    }
    for made in ["own", "own/deep"] {
        assert_eq!(mode_of(&repo.join(made)), 0o755, "{made}");
    }
    let note = bundle.join("own/note.md");
    call(
        &files,
        "write_file",
        json!({"path": note, "content": "x\n"}),
    );
    assert_eq!(
        (mode_of(&note), mode_of(&bundle.join("own"))),
        (0o600, 0o700)
    );
    let moved = repo.join("moved/note.md");
    let patch = format!(
        "*** Begin Patch\n*** Update File: {}\n*** Move to: {}\n@@\n-x\n+y\n*** End Patch\n",
        note.display(),
        moved.display()
    );
    call(&patches, "apply_patch", json!({"patch": patch}));
    assert_eq!(
        (mode_of(&moved), mode_of(&repo.join("moved"))),
        (0o600, 0o755)
    );
}

/// #4097: 644 and 755 whatever the umask, so a loose one doesn't let everyone write.
#[test]
fn new_files_in_a_checkout_are_not_writable_by_others_under_an_open_umask() {
    if !under_umask(
        "000",
        "new_files_in_a_checkout_are_not_writable_by_others_under_an_open_umask",
    ) {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let top = dir.path().canonicalize().unwrap();
    let bundle = top.join("me.ouro");
    let checkout = bundle.join("work/repo");
    std::fs::create_dir_all(checkout.join(".git")).unwrap();
    let files = FsTools::new(Place::new(&bundle, &bundle, None));
    for (trust, folder) in [(Trust::Family, "family"), (Trust::Own, "own")] {
        let made = checkout.join(folder);
        let call = ToolCall {
            id: "c".into(),
            name: "write_file".into(),
            input: json!({"path": made.join("file"), "content": "x"}),
        };
        let out = files.execute(&call, &ToolContext { trust, ..ctx() });
        assert!(!out.is_error, "{}", out.content);
        assert_eq!(mode_of(&made.join("file")), 0o644, "{trust:?}");
        assert_eq!(mode_of(&made), 0o755, "{trust:?}");
    }
}

/// #4097: a mode goes with its content, onto a file that was there too, and back after a failure.
#[test]
fn a_patch_puts_modes_where_the_content_goes() {
    let dir = tempfile::tempdir().unwrap();
    let top = dir.path().canonicalize().unwrap();
    let patches = PatchTools::new(Place::new(&top, top.join("me.ouro"), None));
    let family = ToolContext {
        trust: Trust::Family,
        ..ctx()
    };
    let put = |name: &str, mode| {
        std::fs::write(top.join(name), format!("{name}\n")).unwrap();
        let mode = std::fs::Permissions::from_mode(mode);
        std::fs::set_permissions(top.join(name), mode).unwrap();
    };
    put("private", 0o600);
    put("open", 0o644);
    let patch = "*** Begin Patch\n*** Delete File: open\n*** Update File: private\n*** Move to: open\n@@\n-private\n+secret\n*** End Patch\n";
    patches.apply(patch, &family).unwrap();
    assert_eq!(std::fs::read(top.join("open")).unwrap(), b"secret\n");
    assert_eq!(mode_of(&top.join("open")), 0o600);

    // `z` can't be both a file and a folder, so the read-only file comes back as it was.
    put("fixed", 0o444);
    let patch = "*** Begin Patch\n*** Delete File: fixed\n*** Add File: z\n+x\n*** Add File: z/file\n+x\n*** End Patch\n";
    let refused = patches.apply(patch, &family).unwrap_err();
    assert!(refused.contains("rolled back"), "{refused}");
    assert_eq!(std::fs::read(top.join("fixed")).unwrap(), b"fixed\n");
    assert_eq!(mode_of(&top.join("fixed")), 0o444);

    // So does one that a read-only file was moved over.
    put("kept", 0o644);
    let patch = "*** Begin Patch\n*** Delete File: kept\n*** Update File: fixed\n*** Move to: kept\n*** Add File: z\n+x\n*** Add File: z/file\n+x\n*** End Patch\n";
    let refused = patches.apply(patch, &family).unwrap_err();
    assert!(refused.contains("rolled back"), "{refused}");
    for (name, mode) in [("kept", 0o644), ("fixed", 0o444)] {
        assert_eq!(
            std::fs::read_to_string(top.join(name)).unwrap(),
            format!("{name}\n")
        );
        assert_eq!(mode_of(&top.join(name)), mode, "{name}");
    }
}

/// #4097: what an agent keeps outside its bundle, and another agent's files, are private too,
/// wherever this agent lives. A bundle that a project ships is the project's.
#[test]
fn an_agents_own_files_stay_private_wherever_it_lives() {
    if !under_umask("077", "an_agents_own_files_stay_private_wherever_it_lives") {
        return;
    }
    // In a home folder that is a repository, on another disk, and in a project.
    let user = std::env::home_dir().unwrap().canonicalize().unwrap();
    let top = user.parent().unwrap();
    // All the agents' folder may be a link too.
    std::fs::create_dir_all(top.join("disk/AgentBundles/.git")).unwrap();
    std::os::unix::fs::symlink(top.join("disk/AgentBundles"), user.join("AgentBundles")).unwrap();
    let homes = ["home/me.ouro", "disk/me.ouro", "home/project/me.ouro"];
    // Each makes files of its own, since one that's there keeps its mode.
    for (n, home) in homes.into_iter().enumerate() {
        let bundle = top.join(home);
        for made in [
            format!("{home}/.git").as_str(),
            format!("{home}/backup/old.ouro").as_str(),
            "home/.git",
            "home/other.ouro/state/repo/.git",
            "home/other.ouro/work/.git",
            "home/cloned.ouro/.git",
            "home/new.ouro/psyche",
            "home/AgentBundles/new.ouro/psyche",
            "home/journal",
            "home/project/.git",
            "home/project/docs",
            "home/project/guide.ouro/psyche",
            "disk/diary",
            "disk/new.ouro/psyche",
            "plain",
        ] {
            std::fs::create_dir_all(top.join(made)).unwrap();
        }
        // A project that this agent lives in isn't a checkout it links to.
        let in_project = home == "home/project/me.ouro";
        for (link, to) in [
            ("diary", "disk/diary"),
            ("journal", "home/journal"),
            ("repo", "home/project"),
            ("docs", "home/project/docs"),
        ] {
            if !in_project || link != "repo" {
                std::os::unix::fs::symlink(top.join(to), bundle.join(link)).unwrap();
            }
        }
        let files = FsTools::new(Place::new(top.join("plain"), &bundle, None));
        let family = ToolContext {
            trust: Trust::Family,
            ..ctx()
        };
        let own = |path: &str| format!("{home}/{path}");
        for (path, mode) in [
            (own("diary/linked.md"), 0o600),
            (own("journal/linked.md"), 0o600),
            (own("backup/old.ouro/note.md"), 0o600),
            (
                own("repo/linked.rs"),
                if in_project { 0o600 } else { 0o644 },
            ),
            (
                own("docs/linked.md"),
                if in_project { 0o600 } else { 0o644 },
            ),
            (format!("plain/missing{n}/../../{home}/note.md"), 0o600),
            ("home/other.ouro/note.md".into(), 0o600),
            ("home/other.ouro/state/token".into(), 0o600),
            ("home/other.ouro/state/repo/file".into(), 0o600),
            ("home/other.ouro/work/main.rs".into(), 0o644),
            ("home/cloned.ouro/note.md".into(), 0o600),
            ("home/new.ouro/psyche/SOUL.md".into(), 0o600),
            ("home/AgentBundles/new.ouro/psyche/SOUL.md".into(), 0o600),
            ("disk/new.ouro/psyche/SOUL.md".into(), 0o600),
            ("home/notes.md".into(), 0o644),
            (
                "home/project/docs/direct.md".into(),
                if in_project { 0o600 } else { 0o644 },
            ),
            ("home/project/guide.ouro/psyche/SOUL.md".into(), 0o644),
            ("disk/diary/direct.md".into(), 0o600),
            ("plain/file".into(), 0o644),
        ] {
            let path = format!("{path}.{n}");
            let call = ToolCall {
                id: "c".into(),
                name: "write_file".into(),
                input: json!({"path": top.join(&path), "content": "x"}),
            };
            let out = files.execute(&call, &family);
            assert!(!out.is_error, "{home}, {path}: {}", out.content);
            let made = top.join(&path).canonicalize().unwrap();
            assert_eq!(mode_of(&made), mode, "{home}, {path}");
        }

        // Moving in among any agent's own files closes a file; moving elsewhere doesn't.
        let patches = PatchTools::new(Place::new(top.join("plain"), &bundle, None));
        for (to, mode) in [
            (own("moved"), 0o600),
            ("home/other.ouro/moved".into(), 0o600),
            ("home/project/moved".into(), 0o644),
        ] {
            let from = top.join("plain/open");
            std::fs::write(&from, "x\n").unwrap();
            std::fs::set_permissions(&from, std::fs::Permissions::from_mode(0o644)).unwrap();
            let to = top.join(format!("{to}.{n}"));
            let patch = format!(
                "*** Begin Patch\n*** Update File: {}\n*** Move to: {}\n@@\n-x\n+y\n*** End Patch\n",
                from.display(),
                to.display()
            );
            patches.apply(&patch, &family).unwrap();
            assert_eq!(mode_of(&to), mode, "{}", to.display());
        }
    }
}
