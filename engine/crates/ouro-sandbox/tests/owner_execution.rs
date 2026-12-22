#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
//! Owner-machine execution: the few Seatbelt rules a bundle can grant its owner's commands
//! (process list, the owner's `PATH`, reads anywhere), pinned exactly, plus real-host runs on
//! macOS proving each grant works and that writes and signals stay confined. The plan checks run
//! on every Unix host; the real-host checks return early where Seatbelt is not the backend.

use ouro_core::CancelToken;
use ouro_sandbox::*;
use std::path::{Path, PathBuf};

const SYSMOND: &str = "(allow mach-lookup (global-name \"com.apple.sysmond\"))";
const PROCESS_VIEWERS: &str =
    "(allow process-exec (literal \"/bin/ps\") (literal \"/usr/bin/top\") (with no-sandbox))";

fn process_list() -> OwnerExecution {
    OwnerExecution {
        process_list: true,
        ..OwnerExecution::SANDBOXED
    }
}

fn inherit_path() -> OwnerExecution {
    OwnerExecution {
        inherit_path: true,
        ..OwnerExecution::SANDBOXED
    }
}

fn unrestricted_read() -> OwnerExecution {
    OwnerExecution {
        unrestricted_read: true,
        ..OwnerExecution::SANDBOXED
    }
}

fn keychain() -> OwnerExecution {
    OwnerExecution {
        keychain: true,
        ..OwnerExecution::SANDBOXED
    }
}

const KEYCHAIN: &str = "(allow mach-lookup (global-name \"com.apple.SecurityServer\") (global-name \"com.apple.bsd.dirhelper\"))";

fn workspace_spec(dir: &Path) -> SandboxSpec {
    SandboxSpec::locked_down("owner").writes(dir)
}

/// The lines `owner` adds to the strict profile of the same spec (owner rules only append).
fn added_lines(spec: &SandboxSpec, owner: OwnerExecution) -> Vec<String> {
    let strict = seatbelt_plan(spec, None).unwrap().profile;
    let widened = seatbelt_plan(&spec.clone().owner_execution(owner), None)
        .unwrap()
        .profile;
    let added = widened
        .strip_prefix(&strict)
        .unwrap_or_else(|| panic!("owner rules must only append:\n{widened}"));
    added.lines().map(str::to_string).collect()
}

fn read_rule(profile: &str) -> &str {
    profile
        .lines()
        .find(|line| line.starts_with("(allow file-read* (subpath"))
        .unwrap_or_else(|| panic!("no read rule in:\n{profile}"))
}

fn subpath(path: &Path) -> String {
    format!("(subpath \"{}\")", path.display())
}

#[test]
fn the_strict_sandbox_is_the_default_and_unchanged() {
    assert_eq!(OwnerExecution::default(), OwnerExecution::SANDBOXED);
    assert!(OwnerExecution::SANDBOXED.is_sandboxed());
    assert!(!OwnerExecution::FULL.is_sandboxed());
    assert!(!process_list().is_sandboxed());

    let dir = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(home.path().join(".local/bin")).unwrap();
    let spec = workspace_spec(dir.path());
    assert_eq!(spec.owner, OwnerExecution::SANDBOXED);

    // Even with an owner home that has tools, the strict plan is the plain profile and the
    // minimal PATH.
    let plan = seatbelt_plan(&spec, Some(home.path())).unwrap();
    let resolved = resolve_paths(&spec).unwrap();
    assert_eq!(
        plan.profile,
        seatbelt_profile(&resolved, &system_read_paths(), spec.network)
    );
    assert_eq!(plan.path, SYSTEM_PATH);
    assert!(
        plan.env.is_empty(),
        "the strict sandbox sets no HOME: {:?}",
        plan.env
    );
    assert!(!plan.profile.contains("SecurityServer"), "{}", plan.profile);
    assert!(!plan.profile.contains("dirhelper"), "{}", plan.profile);
    assert!(!plan.profile.contains("sysmond"), "{}", plan.profile);
    assert!(!plan.profile.contains("no-sandbox"), "{}", plan.profile);
}

#[test]
fn process_list_adds_only_the_process_viewing_rules() {
    let dir = tempfile::tempdir().unwrap();
    let spec = workspace_spec(dir.path());
    assert_eq!(
        added_lines(&spec, process_list()),
        vec![SYSMOND.to_string(), PROCESS_VIEWERS.to_string()]
    );
    let plan = seatbelt_plan(&spec.owner_execution(process_list()), None).unwrap();
    assert_eq!(plan.path, SYSTEM_PATH, "the process list alone keeps PATH");
}

#[test]
fn unrestricted_read_adds_one_read_rule_and_no_writes() {
    let dir = tempfile::tempdir().unwrap();
    let spec = workspace_spec(dir.path());
    assert_eq!(
        added_lines(&spec, unrestricted_read()),
        vec!["(allow file-read*)".to_string()]
    );
    let strict = seatbelt_plan(&spec, None).unwrap().profile;
    let widened = seatbelt_plan(&spec.clone().owner_execution(OwnerExecution::FULL), None)
        .unwrap()
        .profile;
    let writes = |p: &str| -> Vec<String> {
        p.lines()
            .filter(|l| l.contains("file-write"))
            .map(str::to_string)
            .collect()
    };
    assert_eq!(writes(&widened), writes(&strict), "writes keep their scope");
    let network = |p: &str| -> Vec<String> {
        p.lines()
            .filter(|l| l.contains("network"))
            .map(str::to_string)
            .collect()
    };
    assert_eq!(
        network(&widened),
        network(&strict),
        "network keeps its scope"
    );
}

#[test]
fn keychain_adds_only_the_two_lookups_and_home() {
    let dir = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    let spec = workspace_spec(dir.path());
    assert_eq!(added_lines(&spec, keychain()), vec![KEYCHAIN.to_string()]);

    let plan = seatbelt_plan(&spec.clone().owner_execution(keychain()), Some(home.path())).unwrap();
    assert_eq!(
        plan.env,
        vec![(
            "HOME".to_string(),
            home.path().to_string_lossy().into_owned()
        )]
    );
    assert_eq!(plan.path, SYSTEM_PATH, "the Keychain alone keeps PATH");
    // Without a known home there is nothing to set, and the lookups still apply.
    let homeless = seatbelt_plan(&spec.clone().owner_execution(keychain()), None).unwrap();
    assert!(homeless.env.is_empty(), "{:?}", homeless.env);
    assert!(homeless.profile.ends_with(&format!("{KEYCHAIN}\n")));
    // Other grants never set HOME.
    let others = OwnerExecution {
        keychain: false,
        ..OwnerExecution::FULL
    };
    let plan = seatbelt_plan(&spec.owner_execution(others), Some(home.path())).unwrap();
    assert!(plan.env.is_empty(), "{:?}", plan.env);
    assert!(!plan.profile.contains("SecurityServer"), "{}", plan.profile);
}

#[test]
fn full_owner_execution_grants_the_keychain_but_keeps_writes_and_network() {
    let dir = tempfile::tempdir().unwrap();
    let lines = |spec: &SandboxSpec| -> Vec<String> {
        let profile = seatbelt_plan(spec, None).unwrap().profile;
        profile.lines().map(str::to_string).collect()
    };
    let scoped = |lines: &[String]| -> Vec<String> {
        lines
            .iter()
            .filter(|l| l.contains("file-write") || l.contains("network"))
            .cloned()
            .collect()
    };
    for network in [
        NetworkScope::Deny,
        NetworkScope::Loopback,
        NetworkScope::Unrestricted,
    ] {
        let strict = workspace_spec(dir.path()).network(network);
        let full = lines(&strict.clone().owner_execution(OwnerExecution::FULL));
        assert!(full.contains(&KEYCHAIN.to_string()), "{full:?}");
        assert_eq!(scoped(&full), scoped(&lines(&strict)), "{network:?}");
    }
}

#[test]
fn full_owner_execution_still_denies_tty_ioctl_and_foreign_signals() {
    let dir = tempfile::tempdir().unwrap();
    let spec = workspace_spec(dir.path())
        .network(NetworkScope::Unrestricted)
        .owner_execution(OwnerExecution::FULL);
    let profile = seatbelt_plan(&spec, None).unwrap().profile;
    assert!(
        profile.contains("(deny file-ioctl (literal \"/dev/tty\"))"),
        "{profile}"
    );
    assert!(
        !profile
            .lines()
            .any(|l| l.contains("allow") && l.contains("file-ioctl")),
        "{profile}"
    );
    let signals: Vec<&str> = profile.lines().filter(|l| l.contains("signal")).collect();
    assert_eq!(signals, vec!["(allow signal (target self))"], "{profile}");
    assert!(!profile.contains("(allow process-info* (target others))"));
}

#[test]
fn owner_tool_dirs_are_the_existing_ones_in_lookup_order() {
    let home = tempfile::tempdir().unwrap();
    let local_bin = home.path().join(".local/bin");
    let host_dirs = |home_dir: Option<&Path>| -> Vec<PathBuf> {
        [
            Some(PathBuf::from("/opt/homebrew/bin")),
            home_dir.map(|h| h.join(".local/bin")),
            Some(PathBuf::from("/usr/local/bin")),
        ]
        .into_iter()
        .flatten()
        .filter(|d| d.is_dir())
        .collect()
    };

    // `~/.local/bin` counts only once it exists.
    assert!(!owner_tool_dirs(Some(home.path())).contains(&local_bin));
    std::fs::create_dir_all(&local_bin).unwrap();
    let dirs = owner_tool_dirs(Some(home.path()));
    assert!(dirs.contains(&local_bin), "{dirs:?}");
    assert_eq!(dirs, host_dirs(Some(home.path())));
    // Without a home there is no `~/.local/bin` to add.
    assert_eq!(owner_tool_dirs(None), host_dirs(None));
}

#[test]
fn child_path_puts_tool_dirs_before_the_system_path() {
    assert_eq!(child_path(&[]), SYSTEM_PATH);
    assert_eq!(
        child_path(&[PathBuf::from("/a/bin"), PathBuf::from("/b/bin")]),
        format!("/a/bin:/b/bin:{SYSTEM_PATH}")
    );
}

#[test]
fn inherit_path_keeps_the_owner_tools_on_path_and_readable() {
    let dir = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    let local_bin = home.path().join(".local/bin");
    std::fs::create_dir_all(&local_bin).unwrap();
    let spec = workspace_spec(dir.path()).owner_execution(inherit_path());
    let plan = seatbelt_plan(&spec, Some(home.path())).unwrap();

    let dirs = owner_tool_dirs(Some(home.path()));
    assert_eq!(plan.path, child_path(&dirs));
    assert!(
        plan.path
            .starts_with(&format!("{}", dirs[0].to_string_lossy())),
        "owner tools come first: {}",
        plan.path
    );
    assert!(
        plan.path.ends_with(SYSTEM_PATH),
        "system tools stay: {}",
        plan.path
    );

    // Tools in `~/.local/bin` link into `~/.local` (uv, pipx), so that prefix is readable, and
    // apps' command-line tools live in `/Applications`.
    let read = read_rule(&plan.profile);
    let local = canonical(&home.path().join(".local")).unwrap();
    assert!(read.contains(&subpath(&local)), "{read}");
    let applications = Path::new("/Applications");
    assert_eq!(
        read.contains(&subpath(applications)),
        applications.is_dir(),
        "{read}"
    );
    for prefix in [local.as_path(), applications] {
        assert!(
            !plan
                .profile
                .lines()
                .any(|l| l.contains("file-write") && l.contains(&subpath(prefix))),
            "{} must never be writable:\n{}",
            prefix.display(),
            plan.profile
        );
    }
    // Inheriting PATH grants no process list and no reads anywhere.
    assert!(!plan.profile.contains("sysmond"));
    assert!(!plan.profile.lines().any(|l| l == "(allow file-read*)"));
}

#[test]
fn inherit_path_without_owner_tool_dirs_reads_nothing_new() {
    let dir = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    let spec = workspace_spec(dir.path()).owner_execution(inherit_path());
    let plan = seatbelt_plan(&spec, Some(home.path())).unwrap();
    // An empty home adds neither `~/.local/bin` to PATH nor `~/.local` to the reads.
    assert!(!plan.path.contains(&*home.path().to_string_lossy()));
    let local = home.path().join(".local");
    assert!(!plan.profile.contains(&*local.to_string_lossy()));
}

#[test]
fn a_spec_without_the_owner_field_reads_back_as_sandboxed() {
    let spec = SandboxSpec::locked_down("old");
    let mut value = serde_json::to_value(&spec).unwrap();
    value.as_object_mut().unwrap().remove("owner");
    let back: SandboxSpec = serde_json::from_value(value).unwrap();
    assert_eq!(back.owner, OwnerExecution::SANDBOXED);

    let full = SandboxSpec::locked_down("new").owner_execution(OwnerExecution::FULL);
    let text = serde_json::to_string(&full).unwrap();
    let back: SandboxSpec = serde_json::from_str(&text).unwrap();
    assert_eq!(back, full);

    // A partial grant fills the rest with the strict default.
    let partial: OwnerExecution = serde_json::from_str(r#"{"process_list": true}"#).unwrap();
    assert_eq!(partial, process_list());
}

// ---- real host (macOS Seatbelt) ----

/// The sandbox when this host runs specs under Seatbelt, the backend that applies owner
/// execution.
fn seatbelt_host(spec: &SandboxSpec) -> Option<Sandbox> {
    let sandbox = Sandbox::detect();
    let selection = sandbox.select(spec).ok()?;
    (selection.backend == BackendKind::Seatbelt).then_some(sandbox)
}

fn sh(sandbox: &Sandbox, spec: &SandboxSpec, script: &str, cwd: &Path) -> RunOutput {
    sandbox
        .run(
            spec,
            &CommandSpec::new("/bin/sh", &["-c", script], cwd),
            &CancelToken::default(),
            None,
        )
        .unwrap()
}

/// A `sleep` started outside the sandbox, killed when dropped.
struct Sleeper(std::process::Child);

impl Sleeper {
    /// `marker` makes its command line unique so `pgrep -f` finds exactly this one.
    fn start(marker: &str) -> Self {
        Self(
            std::process::Command::new("/bin/sleep")
                .arg(marker)
                .spawn()
                .unwrap(),
        )
    }

    fn pid(&self) -> u32 {
        self.0.id()
    }
}

impl Drop for Sleeper {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn unique_sleep() -> String {
    // A distinct duration per test process. It must outlive the checks on a busy machine too: the
    // sandbox lets a signal to a process that has ended through.
    format!("3600.{}", std::process::id() % 100_000)
}

#[test]
fn real_host_strict_sandbox_hides_other_processes() {
    let work = tempfile::tempdir().unwrap();
    let spec = workspace_spec(work.path());
    let Some(sandbox) = seatbelt_host(&spec) else {
        return;
    };
    let ps = sh(&sandbox, &spec, "ps -axo pid=", work.path());
    assert_ne!(ps.exit_code, Some(0), "strict ps must fail: {ps:?}");
    let pgrep = sh(&sandbox, &spec, "pgrep -P 1", work.path());
    assert_ne!(
        pgrep.exit_code,
        Some(0),
        "strict pgrep must fail: {pgrep:?}"
    );
}

#[test]
fn real_host_process_list_lets_the_owner_see_but_not_signal_processes() {
    let work = tempfile::tempdir().unwrap();
    let spec = workspace_spec(work.path()).owner_execution(process_list());
    let Some(sandbox) = seatbelt_host(&spec) else {
        return;
    };
    let marker = unique_sleep();
    let sleeper = Sleeper::start(&marker);
    let pid = sleeper.pid().to_string();

    let ps = sh(
        &sandbox,
        &spec,
        &format!("ps -p {pid} -o pid=,command="),
        work.path(),
    );
    assert_eq!(ps.exit_code, Some(0), "{ps:?}");
    assert!(ps.stdout.contains(&pid), "{ps:?}");
    assert!(ps.stdout.contains(&marker), "{ps:?}");

    let pgrep = sh(
        &sandbox,
        &spec,
        &format!("pgrep -f 'sleep {marker}'"),
        work.path(),
    );
    assert_eq!(pgrep.exit_code, Some(0), "{pgrep:?}");
    assert_eq!(pgrep.stdout.trim(), pid, "{pgrep:?}");

    let uptime = sh(&sandbox, &spec, "uptime", work.path());
    assert_eq!(uptime.exit_code, Some(0), "{uptime:?}");
    assert!(uptime.stdout.contains("load average"), "{uptime:?}");

    let top = sh(&sandbox, &spec, "top -l 1 -n 0", work.path());
    assert_eq!(top.exit_code, Some(0), "{top:?}");
    assert!(top.stdout.contains("Processes:"), "{top:?}");

    // Seeing is not stopping.
    let kill = sh(&sandbox, &spec, &format!("kill -0 {pid}"), work.path());
    assert_ne!(
        kill.exit_code,
        Some(0),
        "signals to other processes stay denied: {kill:?}"
    );
}

#[test]
fn real_host_inherited_path_runs_owner_tools_by_name() {
    let work = tempfile::tempdir().unwrap();
    let spec = workspace_spec(work.path()).owner_execution(inherit_path());
    let Some(sandbox) = seatbelt_host(&spec) else {
        return;
    };
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let expected = child_path(&owner_tool_dirs(home.as_deref()));
    let path = sh(&sandbox, &spec, "printf %s \"$PATH\"", work.path());
    assert_eq!(path.exit_code, Some(0), "{path:?}");
    assert_eq!(path.stdout, expected);

    let strict = workspace_spec(work.path());
    let strict_path = sh(&sandbox, &strict, "printf %s \"$PATH\"", work.path());
    assert_eq!(strict_path.stdout, SYSTEM_PATH);

    // A Homebrew tool runs by its bare name with the owner's PATH, and is not found without it.
    // macOS ships some (`jq` in `/usr/bin` since macOS 15), so only one the system PATH lacks
    // proves anything.
    let on_system_path = |tool: &str| {
        SYSTEM_PATH
            .split(':')
            .any(|dir| Path::new(dir).join(tool).exists())
    };
    let Some(tool) = ["rg", "gh", "jq", "fd", "wget", "pkg-config", "cmake"]
        .into_iter()
        .find(|t| Path::new("/opt/homebrew/bin").join(t).exists() && !on_system_path(t))
    else {
        return;
    };
    let run = sh(&sandbox, &spec, &format!("{tool} --version"), work.path());
    assert_eq!(run.exit_code, Some(0), "{tool} by name: {run:?}");
    let missing = sh(&sandbox, &strict, &format!("{tool} --version"), work.path());
    assert_eq!(missing.exit_code, Some(127), "{tool} off PATH: {missing:?}");
}

#[test]
fn real_host_keychain_answers_only_the_owner() {
    let work = tempfile::tempdir().unwrap();
    let strict = workspace_spec(work.path());
    let Some(sandbox) = seatbelt_host(&strict) else {
        return;
    };
    // A search for an item that does not exist reaches securityd and finds nothing; without the
    // lookup the search cannot even start. `getconf` asks dirhelper for the per-user temp folder.
    let script = "echo \"home=$HOME\"; \
                  /usr/bin/security find-generic-password -s ouro-sandbox-absent-probe; \
                  /usr/bin/getconf DARWIN_USER_TEMP_DIR";
    const BLOCKED: &str = "SecKeychainSearchCreateFromAttributes";

    let denied = sh(&sandbox, &strict, script, work.path());
    assert!(denied.stdout.starts_with("home=\n"), "no HOME: {denied:?}");
    assert!(denied.stderr.contains(BLOCKED), "{denied:?}");
    assert!(!denied.stdout.contains("/T/"), "{denied:?}");

    let granted = sh(
        &sandbox,
        &strict.clone().owner_execution(keychain()),
        script,
        work.path(),
    );
    let home = std::env::var("HOME").unwrap_or_default();
    assert!(
        granted.stdout.starts_with(&format!("home={home}\n")),
        "{granted:?}"
    );
    assert!(!granted.stderr.contains(BLOCKED), "{granted:?}");
    assert!(granted.stdout.trim_end().ends_with("/T/"), "{granted:?}");
}

#[test]
fn real_host_unrestricted_read_reads_anywhere_but_writes_stay_confined() {
    let work = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let secret = outside.path().join("notes.txt");
    std::fs::write(&secret, "owner notes").unwrap();
    let strict = workspace_spec(work.path());
    let Some(sandbox) = seatbelt_host(&strict) else {
        return;
    };
    let read = format!("cat '{}'", secret.display());

    let denied = sh(&sandbox, &strict, &read, work.path());
    assert_ne!(
        denied.exit_code,
        Some(0),
        "strict read must fail: {denied:?}"
    );

    let full = strict.clone().owner_execution(OwnerExecution::FULL);
    let allowed = sh(&sandbox, &full, &read, work.path());
    assert_eq!(allowed.exit_code, Some(0), "{allowed:?}");
    assert_eq!(allowed.stdout, "owner notes");

    let leak = outside.path().join("leak.txt");
    let write = sh(
        &sandbox,
        &full,
        &format!("echo x > '{}'", leak.display()),
        work.path(),
    );
    assert_ne!(write.exit_code, Some(0), "writes stay confined: {write:?}");
    assert!(!leak.exists());

    let inside = sh(
        &sandbox,
        &full,
        "echo ok > ok.txt && cat ok.txt",
        work.path(),
    );
    assert_eq!(inside.exit_code, Some(0), "{inside:?}");
}
