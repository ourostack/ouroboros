#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::fs;
use std::path::Path;
use std::process::Command;

use ouro_tools::hackamore::{self, HackamoreStatus};
use ouro_tools::plugins::{
    Lockfile, PinEntry, PluginError, PluginStore, fetch_pinned_git, load_pinned, load_plugin,
    tree_digest, verify_pin,
};
use ouro_tools::skills::{Skill, SkillError, SkillRegistry, Source, builtin_skills};

const SHA: &str = "0123456789abcdef0123456789abcdef01234567";

fn write(root: &Path, rel: &str, text: &str) {
    let path = root.join(rel);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

fn skill_md(name: &str) -> String {
    format!("---\nname: {name}\ndescription: Use when testing {name}.\n---\nBody of {name}\n")
}

fn manifest(name: &str) -> String {
    format!(r#"{{"name":"{name}","version":"1.0.0","description":"d"}}"#)
}

fn plugin_dir(name: &str) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    write(dir.path(), "plugin.json", &manifest(name));
    write(dir.path(), "skills/alpha/SKILL.md", &skill_md("alpha"));
    dir
}

fn entry_for(dir: &Path) -> PinEntry {
    PinEntry {
        source: "local".into(),
        commit: SHA.into(),
        sha256: tree_digest(dir).unwrap(),
    }
}

fn manifest_with(extra: &str) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    write(
        dir.path(),
        "plugin.json",
        &format!(r#"{{"name":"p","version":"1","description":"d",{extra}}}"#),
    );
    dir
}

#[test]
fn loads_manifest_skills_and_mcp() {
    let dir = plugin_dir("my-plugin");
    write(
        dir.path(),
        "mcp.json",
        r#"{"mcpServers":{"a":{"command":"run","args":["x"],"env":{"K":"V"}},"b":{"url":"https://e.x","headers":{"H":"1"},"type":"http"}}}"#,
    );
    let plugin = load_plugin(dir.path()).unwrap();
    assert_eq!(plugin.name, "my-plugin");
    assert_eq!(plugin.skills.len(), 1);
    assert_eq!(plugin.skills[0].source, Source::Plugin("my-plugin".into()));
    assert_eq!(plugin.mcp_servers.len(), 2);
    assert_eq!(plugin.mcp_servers[0].args, vec!["x"]);
    assert_eq!(plugin.mcp_servers[1].kind.as_deref(), Some("http"));
}

#[test]
fn claude_plugin_location_and_ambiguity() {
    let dir = tempfile::tempdir().unwrap();
    write(dir.path(), ".claude-plugin/plugin.json", &manifest("cp"));
    assert_eq!(load_plugin(dir.path()).unwrap().name, "cp");
    write(dir.path(), "plugin.json", &manifest("cp"));
    assert!(load_plugin(dir.path()).is_ok());
    write(dir.path(), "plugin.json", &manifest("other"));
    assert!(matches!(
        load_plugin(dir.path()),
        Err(PluginError::AmbiguousManifest { .. })
    ));
    assert!(matches!(
        load_plugin(tempfile::tempdir().unwrap().path()),
        Err(PluginError::ManifestNotFound { .. })
    ));
}

#[test]
fn inline_and_path_mcp_servers_and_hooks_and_contract() {
    let dir = manifest_with(
        r#""mcpServers":"conf/servers.json","hooks":"hooks.json","ouro":{"contract":"computer-use/1"}"#,
    );
    write(dir.path(), "conf/servers.json", r#"{"s":{"command":"c"}}"#);
    write(dir.path(), "hooks.json", "{}");
    let plugin = load_plugin(dir.path()).unwrap();
    assert_eq!(plugin.mcp_servers[0].name, "s");
    assert!(plugin.hooks.is_some());
    assert_eq!(plugin.contract.as_deref(), Some("computer-use/1"));

    let dup = manifest_with(r#""mcpServers":{"s":{"command":"c"}}"#);
    write(
        dup.path(),
        ".mcp.json",
        r#"{"mcpServers":{"s":{"command":"d"}}}"#,
    );
    assert!(matches!(
        load_plugin(dup.path()),
        Err(PluginError::DuplicateMcpServer { .. })
    ));

    let both = manifest_with(r#""mcpServers":{"s":{"command":"c","url":"u"}}"#);
    assert!(matches!(
        load_plugin(both.path()),
        Err(PluginError::InvalidManifest { .. })
    ));
}

#[test]
fn rejects_unsafe_manifest_paths() {
    for bad in [
        "../x",
        "/abs",
        "C:\\\\x",
        "a/../../x",
        "\\\\\\\\host\\\\share",
        "a\\\\b",
    ] {
        let dir = manifest_with(&format!(r#""skills":"{bad}""#));
        assert!(
            matches!(
                load_plugin(dir.path()),
                Err(PluginError::PathRejected { .. })
            ),
            "{bad}"
        );
    }
    let dir = manifest_with(r#""hooks":"../h""#);
    assert!(matches!(
        load_plugin(dir.path()),
        Err(PluginError::PathRejected { .. })
    ));
    let dir = manifest_with(r#""mcpServers":"../m.json""#);
    assert!(matches!(
        load_plugin(dir.path()),
        Err(PluginError::PathRejected { .. })
    ));
    let dir = manifest_with(r#""mcpServers":{"s":{"command":"c","cwd":"../x"}}"#);
    assert!(matches!(
        load_plugin(dir.path()),
        Err(PluginError::PathRejected { .. })
    ));
    let dir = manifest_with(r#""skills":"a\u0000b""#);
    assert!(matches!(
        load_plugin(dir.path()),
        Err(PluginError::PathRejected { .. })
    ));
}

#[cfg(unix)]
#[test]
fn rejects_symlink_escape() {
    use std::os::unix::fs::symlink;
    let outside = tempfile::tempdir().unwrap();
    write(outside.path(), "evil/SKILL.md", &skill_md("evil"));
    let dir = manifest_with(r#""skills":"link""#);
    symlink(outside.path(), dir.path().join("link")).unwrap();
    assert!(matches!(
        load_plugin(dir.path()),
        Err(PluginError::PathEscape { .. })
    ));

    let dir = plugin_dir("p");
    symlink(outside.path().join("evil"), dir.path().join("skills/evil")).unwrap();
    assert!(matches!(
        load_plugin(dir.path()),
        Err(PluginError::Symlink { .. })
    ));

    let dir = manifest_with(r#""hooks":"h.json""#);
    write(outside.path(), "h.json", "{}");
    symlink(outside.path().join("h.json"), dir.path().join("h.json")).unwrap();
    assert!(matches!(
        load_plugin(dir.path()),
        Err(PluginError::PathEscape { .. })
    ));
}

#[test]
fn rejects_oversized_manifest_and_bad_names() {
    let dir = tempfile::tempdir().unwrap();
    let pad = "x".repeat(1024 * 1024 + 1);
    write(
        dir.path(),
        "plugin.json",
        &format!(r#"{{"name":"p","version":"1","description":"{pad}"}}"#),
    );
    assert!(matches!(
        load_plugin(dir.path()),
        Err(PluginError::ManifestTooLarge { .. })
    ));
    for bad in ["Bad", "a_b", "-a", "a-", "a--b", "", "a b"] {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "plugin.json", &manifest(bad));
        assert!(
            matches!(
                load_plugin(dir.path()),
                Err(PluginError::InvalidName { .. })
            ),
            "{bad}"
        );
    }
}

#[test]
fn skill_rules() {
    let dir = plugin_dir("p");
    write(dir.path(), "skills/beta/SKILL.md", &skill_md("alpha"));
    assert!(matches!(
        load_plugin(dir.path()),
        Err(PluginError::InvalidSkill { .. })
    ));

    let dir = manifest_with(r#""skills":["one","two"]"#);
    write(dir.path(), "one/alpha/SKILL.md", &skill_md("alpha"));
    write(dir.path(), "two/alpha/SKILL.md", &skill_md("alpha"));
    assert!(matches!(
        load_plugin(dir.path()),
        Err(PluginError::DuplicateSkill { .. })
    ));

    for bad in [
        "no frontmatter",
        "---\nname: a\n---\n",
        "---\nname: a\ndescription: d\nextra: 1\n---\n",
        "---\nname: a\nname: a\ndescription: d\n---\n",
        "---\nname: A_b\ndescription: d\n---\n",
        "---\nname: a\ndescription: d\n",
        "---\nname: a\ndescription: \"d\n---\n",
    ] {
        assert!(Skill::parse(bad, Source::Bundle).is_err(), "{bad}");
    }
    let ok = Skill::parse(
        "---\r\nname: a\r\ndescription: 'x: y'\r\nallowed-tools: [r, \"s\"]\r\n---\r\nbody",
        Source::Bundle,
    )
    .unwrap();
    assert_eq!(ok.description, "x: y");
    assert_eq!(ok.allowed_tools, vec!["r", "s"]);
    assert_eq!(ok.body, "body");
}

#[test]
fn tree_digest_fixed_vector_and_properties() {
    let dir = tempfile::tempdir().unwrap();
    write(dir.path(), "a.txt", "hello");
    write(dir.path(), "sub/b.txt", "world");
    let expected = "00de97fa0a6f795bc2037555dcca487b9fd38afee51cb090e7e33192892b74c4";
    assert_eq!(tree_digest(dir.path()).unwrap(), expected);
    write(dir.path(), ".git/HEAD", "ignored");
    fs::create_dir_all(dir.path().join("empty")).unwrap();
    assert_eq!(tree_digest(dir.path()).unwrap(), expected);
    write(dir.path(), "a.txt", "hellO");
    assert_ne!(tree_digest(dir.path()).unwrap(), expected);
}

#[test]
fn tree_limits() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("big"), vec![0u8; 4 * 1024 * 1024 + 1]).unwrap();
    assert!(matches!(
        tree_digest(dir.path()),
        Err(PluginError::FileTooLarge { .. })
    ));
    let dir = tempfile::tempdir().unwrap();
    for i in 0..2001 {
        fs::write(dir.path().join(format!("f{i}")), "x").unwrap();
    }
    assert!(matches!(
        tree_digest(dir.path()),
        Err(PluginError::TooManyFiles { .. })
    ));
}

#[test]
fn lockfile_round_trip_and_unpinned_refs() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("plugins.lock.json");
    let mut lock = Lockfile::default();
    let good = PinEntry {
        source: "https://example.com/p.git".into(),
        commit: SHA.into(),
        sha256: "a".repeat(64),
    };
    lock.pin("p", good.clone()).unwrap();
    lock.save(&path).unwrap();
    assert_eq!(Lockfile::load(&path).unwrap(), lock);

    for bad in [
        "main",
        "HEAD",
        "v1.0.0",
        "0123456",
        &SHA.to_uppercase(),
        &format!("{SHA}0"),
    ] {
        let entry = PinEntry {
            commit: bad.to_string(),
            ..good.clone()
        };
        assert!(
            matches!(lock.pin("q", entry), Err(PluginError::UnpinnedRef { .. })),
            "{bad}"
        );
    }
    fs::write(
        &path,
        r#"{"version":1,"plugins":{"p":{"source":"s","commit":"main","sha256":"x"}}}"#,
    )
    .unwrap();
    assert!(matches!(
        Lockfile::load(&path),
        Err(PluginError::UnpinnedRef { .. })
    ));
}

#[test]
fn install_verifies_and_is_atomic() {
    let src = plugin_dir("p");
    write(src.path(), ".git/config", "x");
    let entry = entry_for(src.path());
    let store_dir = tempfile::tempdir().unwrap();
    let store = PluginStore::new(store_dir.path().join("plugins"));

    let bad = PinEntry {
        sha256: "b".repeat(64),
        ..entry.clone()
    };
    match store.install("p", src.path(), &bad, false) {
        Err(PluginError::DigestMismatch { expected, actual }) => {
            assert_eq!(expected, bad.sha256);
            assert_eq!(actual, entry.sha256);
        }
        other => panic!("{other:?}"),
    }
    assert!(!store.path_for("p").exists());

    let installed = store.install("p", src.path(), &entry, false).unwrap();
    assert!(!installed.join(".git").exists());
    verify_pin(&installed, &entry).unwrap();
    assert!(store.install("p", src.path(), &entry, false).is_ok());

    let other = plugin_dir("p");
    write(other.path(), "extra.txt", "new");
    let other_entry = entry_for(other.path());
    assert!(matches!(
        store.install("p", other.path(), &other_entry, false),
        Err(PluginError::AlreadyInstalled { .. })
    ));
    store
        .install("p", other.path(), &other_entry, true)
        .unwrap();
    assert!(store.path_for("p").join("extra.txt").exists());
    let leftovers: Vec<_> = fs::read_dir(store_dir.path().join("plugins"))
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    assert_eq!(leftovers, vec!["p"]);
}

#[test]
fn load_pinned_requires_pin_and_detects_tampering() {
    let src = plugin_dir("p");
    let entry = entry_for(src.path());
    let store_dir = tempfile::tempdir().unwrap();
    let store = PluginStore::new(store_dir.path());
    store.install("p", src.path(), &entry, false).unwrap();

    let mut lock = Lockfile::default();
    assert!(matches!(
        load_pinned(&store, &lock, "p"),
        Err(PluginError::UnpinnedRef { .. })
    ));
    lock.pin("p", entry).unwrap();
    assert_eq!(load_pinned(&store, &lock, "p").unwrap().name, "p");

    write(
        &store.path_for("p"),
        "skills/alpha/SKILL.md",
        &skill_md("alpha").replace("Body", "Evil"),
    );
    assert!(matches!(
        load_pinned(&store, &lock, "p"),
        Err(PluginError::DigestMismatch { .. })
    ));
}

#[test]
fn load_pinned_rejects_name_mismatch() {
    let src = plugin_dir("real-name");
    let entry = entry_for(src.path());
    let store_dir = tempfile::tempdir().unwrap();
    let store = PluginStore::new(store_dir.path());
    store.install("claimed", src.path(), &entry, false).unwrap();
    let mut lock = Lockfile::default();
    lock.pin("claimed", entry).unwrap();
    assert!(matches!(
        load_pinned(&store, &lock, "claimed"),
        Err(PluginError::NameMismatch { .. })
    ));
}

fn git_available() -> bool {
    Command::new("git")
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success())
}

fn git_in(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args([
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@e.x",
            "-c",
            "commit.gpgsign=false",
        ])
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

#[test]
fn fetch_pinned_git_from_local_repo() {
    if !git_available() {
        eprintln!("git missing; skipping");
        return;
    }
    let repo = plugin_dir("gitp");
    git_in(repo.path(), &["init", "-q"]);
    git_in(repo.path(), &["add", "-A"]);
    git_in(repo.path(), &["commit", "-q", "-m", "one"]);
    let commit = git_in(repo.path(), &["rev-parse", "HEAD"]);
    write(repo.path(), "later.txt", "later");
    git_in(repo.path(), &["add", "-A"]);
    git_in(repo.path(), &["commit", "-q", "-m", "two"]);

    let url = repo.path().to_str().unwrap();
    let work = tempfile::tempdir().unwrap();
    let dest = work.path().join("checkout");
    fetch_pinned_git(url, &commit, &dest).unwrap();
    assert!(!dest.join("later.txt").exists());
    assert_eq!(git_in(&dest, &["rev-parse", "HEAD"]), commit);

    let entry = PinEntry {
        source: url.into(),
        commit: commit.clone(),
        sha256: tree_digest(&dest).unwrap(),
    };
    let store = PluginStore::new(work.path().join("store"));
    store.install("gitp", &dest, &entry, false).unwrap();
    let mut lock = Lockfile::default();
    lock.pin("gitp", entry).unwrap();
    assert_eq!(load_pinned(&store, &lock, "gitp").unwrap().name, "gitp");

    assert!(matches!(
        fetch_pinned_git(url, "main", &work.path().join("x")),
        Err(PluginError::UnpinnedRef { .. })
    ));
    let missing = "f".repeat(40);
    assert!(fetch_pinned_git(url, &missing, &work.path().join("y")).is_err());
    assert!(!work.path().join("y").exists());
}

#[test]
fn builtin_skill_is_embedded_and_parses() {
    let text = include_str!("../skills/skill-management/SKILL.md");
    let skills = builtin_skills().unwrap();
    assert_eq!(skills.len(), 1);
    let skill = &skills[0];
    assert_eq!(skill.name, "skill-management");
    assert_eq!(skill.source, Source::Builtin);
    assert_eq!(Skill::parse(text, Source::Builtin).unwrap(), *skill);
    assert!(skill.body.contains("plugins.lock.json"));
}

#[test]
fn registry_precedence_and_conflicts() {
    let bundle = tempfile::tempdir().unwrap();
    write(bundle.path(), "mine/SKILL.md", &skill_md("mine"));
    let registry = SkillRegistry::builder()
        .with_builtin()
        .with_bundle_dir(bundle.path())
        .with_bundle_dir(bundle.path().join("absent"))
        .build()
        .unwrap();
    assert_eq!(
        registry.list().map(|s| s.name.as_str()).collect::<Vec<_>>(),
        vec!["mine", "skill-management"]
    );
    assert!(registry.shadowed().is_empty());

    write(
        bundle.path(),
        "skill-management/SKILL.md",
        &skill_md("skill-management"),
    );
    let registry = SkillRegistry::builder()
        .with_builtin()
        .with_bundle_dir(bundle.path())
        .build()
        .unwrap();
    assert_eq!(registry.shadowed(), ["skill-management"]);
    assert_eq!(
        registry.get("skill-management").unwrap().source,
        Source::Bundle
    );

    let a = load_plugin(plugin_dir("pa").path()).unwrap();
    let b = load_plugin(plugin_dir("pb").path()).unwrap();
    assert!(SkillRegistry::builder().with_plugin(&a).build().is_ok());
    assert!(matches!(
        SkillRegistry::builder()
            .with_plugin(&a)
            .with_plugin(&b)
            .build(),
        Err(SkillError::Conflict(_))
    ));
    write(bundle.path(), "alpha/SKILL.md", &skill_md("alpha"));
    assert!(matches!(
        SkillRegistry::builder()
            .with_plugin(&a)
            .with_bundle_dir(bundle.path())
            .build(),
        Err(SkillError::Conflict(_))
    ));
    write(bundle.path(), "bad/SKILL.md", &skill_md("other"));
    assert!(matches!(
        SkillRegistry::builder()
            .with_bundle_dir(bundle.path())
            .build(),
        Err(SkillError::Load(_))
    ));
}

fn hackamore_plugin(name: &str, extra: &str) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    write(
        dir.path(),
        "plugin.json",
        &format!(r#"{{"name":"{name}","version":"2.1.0","description":"d",{extra}}}"#),
    );
    dir
}

#[test]
fn hackamore_resolution() {
    assert_eq!(hackamore::resolve(&[]), HackamoreStatus::Absent);
    let other = load_plugin(plugin_dir("other").path()).unwrap();
    assert_eq!(hackamore::resolve(&[other]), HackamoreStatus::Absent);

    let good = hackamore_plugin(
        "hackamore",
        r#""ouro":{"contract":"computer-use/1"},"mcpServers":{"hack":{"command":"hackamore-mcp"}}"#,
    );
    let plugin = load_plugin(good.path()).unwrap();
    let status = hackamore::resolve(std::slice::from_ref(&plugin));
    let HackamoreStatus::Available {
        server,
        plugin_version,
    } = &status
    else {
        panic!("{status:?}");
    };
    assert_eq!(server.name, "hack");
    assert_eq!(plugin_version, "2.1.0");
    assert!(status.requires_confirmation("hack"));
    assert!(!status.requires_confirmation("other"));
    let descriptor = status.descriptor_json().unwrap();
    assert_eq!(descriptor["plugin"], "hackamore");
    assert_eq!(descriptor["contract"], "computer-use/1");
    assert_eq!(descriptor["optional"], true);
    assert_eq!(descriptor["server"]["command"], "hackamore-mcp");
    assert!(
        hackamore::resolve(&[plugin.clone(), plugin])
            .descriptor_json()
            .is_none()
    );

    for extra in [
        r#""mcpServers":{"hack":{"command":"c"}}"#,
        r#""ouro":{"contract":"computer-use/2"},"mcpServers":{"hack":{"command":"c"}}"#,
        r#""ouro":{"contract":"computer-use/1"}"#,
        r#""ouro":{"contract":"computer-use/1"},"mcpServers":{"a":{"command":"c"},"b":{"command":"c"}}"#,
    ] {
        let dir = hackamore_plugin("hackamore", extra);
        let status = hackamore::resolve(&[load_plugin(dir.path()).unwrap()]);
        assert!(matches!(status, HackamoreStatus::Invalid { .. }), "{extra}");
        assert!(!status.requires_confirmation("hack"));
    }
}

#[test]
fn contract_prefers_extensions_bot_ouro_plugin_with_legacy_ouro_fallback() {
    // Strict Agent Plugins 1.0.0 extensions["bot.ouro.plugin"].contract
    let ext_only = manifest_with(
        r#""extensions":{"bot.ouro.plugin":{"schemaVersion":1,"contract":"computer-use/1"}}"#,
    );
    assert_eq!(
        load_plugin(ext_only.path()).unwrap().contract.as_deref(),
        Some("computer-use/1")
    );

    // Preferred over legacy top-level ouro.contract when both are present
    let both = manifest_with(
        r#""extensions":{"bot.ouro.plugin":{"contract":"trips/2"}},"ouro":{"contract":"trips/1"}"#,
    );
    assert_eq!(
        load_plugin(both.path()).unwrap().contract.as_deref(),
        Some("trips/2")
    );

    // Falls back to legacy ouro.contract when extensions["bot.ouro.plugin"] omits contract
    let fallback = manifest_with(
        r#""extensions":{"bot.ouro.plugin":{"schemaVersion":1}},"ouro":{"contract":"rsvp/1"}"#,
    );
    assert_eq!(
        load_plugin(fallback.path()).unwrap().contract.as_deref(),
        Some("rsvp/1")
    );

    // Unrelated extension namespaces do not interfere
    let other_ns = manifest_with(r#""extensions":{"com.example.other":{"enabled":true}}"#);
    assert_eq!(load_plugin(other_ns.path()).unwrap().contract, None);

    // Malformed extensions / bot.ouro.plugin / contract are rejected
    for bad in [
        r#""extensions":"not-an-object""#,
        r#""extensions":{"bot.ouro.plugin":"not-an-object"}"#,
        r#""extensions":{"bot.ouro.plugin":{"contract":"bad"}}"#,
        r#""extensions":{"bot.ouro.plugin":{"contract":"Not-Kebab/1"}}"#,
        r#""extensions":{"bot.ouro.plugin":{"contract":123}}"#,
    ] {
        let dir = manifest_with(bad);
        assert!(
            matches!(
                load_plugin(dir.path()),
                Err(PluginError::InvalidManifest { .. })
            ),
            "{bad}"
        );
    }
}

#[test]
fn loads_all_repo_v2_plugins_contracts_and_marketplace_sha256_tree_digests() {
    let plugins_root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../../plugins")
        .canonicalize()
        .expect("repo plugins/ directory must exist");

    let marketplace_text = fs::read_to_string(plugins_root.join("marketplace.json"))
        .expect("plugins/marketplace.json must be readable");
    let marketplace: serde_json::Value =
        serde_json::from_str(&marketplace_text).expect("marketplace.json must parse");
    let catalog = marketplace["plugins"]
        .as_array()
        .expect("marketplace.json plugins array");

    let expected = [
        ("ouroboros-agent", "ouroboros-agent", "ouroboros-agent/1"),
        ("sanctuary-butler", "sanctuary-butler", "sanctuary-butler/1"),
        ("rsvp", "rsvp", "rsvp/1"),
        ("trips", "trips", "trips/1"),
        ("commerce", "commerce", "commerce/1"),
        ("hackamore-bridge", "hackamore", "computer-use/1"),
    ];
    assert_eq!(catalog.len(), expected.len());

    let mut loaded_plugins = Vec::with_capacity(expected.len());
    for (dir_name, expected_name, expected_contract) in expected {
        let dir = plugins_root.join(dir_name);
        let plugin =
            load_plugin(&dir).unwrap_or_else(|e| panic!("failed to load plugin `{dir_name}`: {e}"));
        assert_eq!(plugin.name, expected_name, "{dir_name}");
        assert_eq!(
            plugin.contract.as_deref(),
            Some(expected_contract),
            "{dir_name}"
        );
        assert!(
            !plugin.skills.is_empty(),
            "{dir_name} should expose at least one skill"
        );
        assert!(
            !plugin.mcp_servers.is_empty(),
            "{dir_name} should expose at least one MCP server"
        );

        let digest = tree_digest(&dir)
            .unwrap_or_else(|e| panic!("tree_digest failed for `{dir_name}`: {e}"));
        let entry = catalog
            .iter()
            .find(|e| e["name"].as_str() == Some(expected_name))
            .unwrap_or_else(|| panic!("marketplace.json missing `{expected_name}`"));
        assert_eq!(
            entry["version"].as_str(),
            Some(plugin.version.as_str()),
            "{dir_name} version"
        );
        assert_eq!(
            entry["contract"].as_str(),
            Some(expected_contract),
            "{dir_name} contract"
        );
        assert_eq!(
            entry["integrity"]["sha256"].as_str(),
            Some(digest.as_str()),
            "{dir_name} SHA-256 tree hash"
        );

        loaded_plugins.push(plugin);
    }

    // Strict Agent Plugins 1.0.0 hackamore-bridge manifest activates HackamoreStatus::Available.
    let status = hackamore::resolve(&loaded_plugins);
    let HackamoreStatus::Available { server, .. } = &status else {
        panic!("expected HackamoreStatus::Available for repo hackamore-bridge, got {status:?}");
    };
    assert_eq!(server.name, "hackamore");
    assert!(status.requires_confirmation("hackamore"));
}
