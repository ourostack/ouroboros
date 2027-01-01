//! Real-host canaries (enforced only where the host's probe says the backend works) plus
//! mock-probe tests for every OS backend and the fail-closed selection rules.

use ouro_core::CancelToken;
use ouro_sandbox::*;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

/// Homebrew's install prefixes on macOS: Apple silicon, then Intel.
const HOMEBREW_PREFIXES: [&str; 3] = ["/opt/homebrew", "/usr/local/opt", "/usr/local/Cellar"];

#[derive(Default)]
struct MockSeatbelt {
    present: bool,
    canary: CanaryResult,
}
impl SeatbeltProbe for MockSeatbelt {
    fn sandbox_exec_present(&self) -> bool {
        self.present
    }
    fn canary(&self) -> CanaryResult {
        self.canary.clone()
    }
}

fn good_canary() -> CanaryResult {
    CanaryResult {
        allowed_write_works: true,
        read_denied: true,
        write_denied: true,
        network_denied: Some(true),
        loopback_allowed: Some(true),
        detail: String::new(),
    }
}

struct MockLandlock {
    abi: Result<u32, String>,
    seccomp: bool,
    canary: CanaryResult,
}
impl LandlockProbe for MockLandlock {
    fn abi_version(&self) -> Result<u32, String> {
        self.abi.clone()
    }
    fn seccomp_available(&self) -> bool {
        self.seccomp
    }
    fn memory_rlimit_available(&self) -> bool {
        true
    }
    fn canary(&self) -> CanaryResult {
        self.canary.clone()
    }
}

struct MockWindows {
    app_container: bool,
    firewall: bool,
}
impl WindowsProbe for MockWindows {
    fn process_tree_kill(&self) -> bool {
        true
    }
    fn app_container(&self) -> bool {
        self.app_container
    }
    fn restricted_token(&self) -> bool {
        self.app_container
    }
    fn firewall_rule(&self) -> bool {
        self.firewall
    }
    fn job_memory_limit(&self) -> bool {
        true
    }
}

struct MockContainer {
    ready: bool,
    ro: bool,
    net: bool,
}
impl ContainerProbe for MockContainer {
    fn observe(&self, _: &ContainerConfig) -> ContainerObservation {
        ContainerObservation {
            runtime_ready: self.ready,
            image_present: self.ready,
            rootfs_read_only: self.ro,
            network_none: self.net,
            detail: String::new(),
        }
    }
}

fn docker() -> ContainerConfig {
    ContainerConfig {
        runtime: ContainerRuntime::Docker,
        image: "alpine:3".into(),
    }
}

fn caps(os: HostOs, native: Option<BackendReport>) -> Capabilities {
    Capabilities {
        os,
        native,
        containers: Vec::new(),
    }
}

#[test]
fn a_kernel_without_landlock_says_why_only_family_has_a_shell() {
    let linux = |abi| {
        let report = landlock_report(&MockLandlock {
            abi,
            seccomp: true,
            canary: good_canary(),
        });
        caps(HostOs::Linux, Some(report))
    };
    let without = linux(Err("not supported".into()));
    let why = without.no_own_shell().unwrap();
    assert_eq!(
        why,
        "landlock: the kernel reports no usable ABI (not supported)"
    );
    assert_eq!(without.to_json()["no_own_shell"], why);
    // Family's commands are not confined, so they still run.
    let sandbox = Sandbox::with_capabilities(without);
    let echo = CommandSpec::new("/bin/echo", &["ran"], "/");
    let run = |spec: &SandboxSpec| sandbox.run(spec, &echo, &CancelToken::new(), None);
    #[cfg(unix)]
    assert_eq!(
        run(&SandboxSpec::unsandboxed("owner"))
            .unwrap()
            .stdout
            .trim(),
        "ran"
    );
    assert!(matches!(
        run(&net_deny()),
        Err(SandboxError::Unavailable { .. })
    ));

    assert_eq!(linux(Ok(4)).no_own_shell(), None);
}

fn net_deny() -> SandboxSpec {
    SandboxSpec::locked_down("t").network(NetworkScope::Deny)
}

#[test]
fn seatbelt_without_sandbox_exec_claims_nothing() {
    let r = seatbelt_report(&MockSeatbelt::default());
    assert!(r.guarantees.is_empty());
    assert!(r.missing.contains_key(&Guarantee::FilesystemScope));
}

#[test]
fn seatbelt_with_passing_canary_grants_fs_and_network() {
    let r = seatbelt_report(&MockSeatbelt {
        present: true,
        canary: good_canary(),
    });
    assert!(r.guarantees.contains(&Guarantee::FilesystemScope));
    assert!(r.guarantees.contains(&Guarantee::NetworkScope));
    assert!(r.guarantees.contains(&Guarantee::LoopbackNetwork));
    assert!(r.missing.contains_key(&Guarantee::MemoryCap));
}

/// A folder a command was given takes turns with a link to another folder while commands start.
/// Linux opens the folder again after checking it; a Mac's rules are written from the checked path.
#[cfg(target_os = "linux")]
#[test]
fn real_host_grants_the_folder_it_checked() {
    use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
    let base = tempfile::tempdir().unwrap();
    let base = base.path().canonicalize().unwrap();
    let (given, aside, other) = (base.join("given"), base.join("aside"), base.join("other"));
    std::fs::create_dir(&given).unwrap();
    std::fs::create_dir(&other).unwrap();
    std::fs::write(other.join("a.txt"), "not yours").unwrap();
    let spec = net_deny().writes(&given);
    let Some(sb) = real(&spec) else { return };
    let cat = CommandSpec::new("/bin/cat", &[other.join("a.txt").to_str().unwrap()], "/");
    let (done, mut ran) = (AtomicBool::new(false), 0);
    let mut leaked = None;
    // Stops the other thread even when this one fails.
    struct Stop<'a>(&'a AtomicBool);
    impl Drop for Stop<'_> {
        fn drop(&mut self) {
            self.0.store(true, Relaxed);
        }
    }
    std::thread::scope(|threads| {
        let _stop = Stop(&done);
        threads.spawn(|| {
            while !done.load(Relaxed) {
                std::fs::rename(&given, &aside).unwrap();
                std::os::unix::fs::symlink(&other, &given).unwrap();
                std::thread::yield_now();
                std::fs::remove_file(&given).unwrap();
                std::fs::rename(&aside, &given).unwrap();
                std::thread::yield_now();
            }
        });
        let until = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while std::time::Instant::now() < until && leaked.is_none() {
            if let Ok(out) = sb.run(&spec, &cat, &CancelToken::new(), None) {
                ran += 1;
                leaked = out.stdout.contains("not yours").then_some(out);
            }
        }
    });
    assert!(leaked.is_none(), "after {ran}: {leaked:?}");
    assert!(ran > 0, "no command started");
}

#[test]
fn seatbelt_with_failing_canary_is_not_trusted() {
    let mut c = good_canary();
    c.read_denied = false;
    let r = seatbelt_report(&MockSeatbelt {
        present: true,
        canary: c,
    });
    assert!(!r.guarantees.contains(&Guarantee::FilesystemScope));
}

#[test]
fn landlock_old_kernel_fails_closed() {
    let probe = MockLandlock {
        abi: Err("ENOSYS".into()),
        seccomp: true,
        canary: good_canary(),
    };
    let r = landlock_report(&probe);
    assert!(!r.guarantees.contains(&Guarantee::FilesystemScope));
    let sb = Sandbox::with_capabilities(caps(HostOs::Linux, Some(r)));
    let err = sb.select(&SandboxSpec::locked_down("t")).unwrap_err();
    assert_eq!(err.code(), "sandbox_unavailable");
}

#[test]
fn landlock_abi_range_is_probed_not_assumed() {
    for abi in 1..=5 {
        let probe = MockLandlock {
            abi: Ok(abi),
            seccomp: true,
            canary: good_canary(),
        };
        let r = landlock_report(&probe);
        assert!(
            r.guarantees.contains(&Guarantee::FilesystemScope),
            "abi {abi}"
        );
    }
}

#[test]
fn landlock_without_seccomp_cannot_deny_network() {
    let probe = MockLandlock {
        abi: Ok(4),
        seccomp: false,
        canary: good_canary(),
    };
    let r = landlock_report(&probe);
    assert!(r.missing.contains_key(&Guarantee::NetworkScope));
    let sb = Sandbox::with_capabilities(caps(HostOs::Linux, Some(r)));
    assert!(sb.select(&net_deny()).is_err());
}

#[test]
fn windows_job_object_alone_never_claims_network_isolation() {
    let r = windows_report(&MockWindows {
        app_container: false,
        firewall: false,
    });
    assert!(!r.guarantees.contains(&Guarantee::NetworkScope));
    assert!(!r.guarantees.contains(&Guarantee::FilesystemScope));
    assert!(r.guarantees.contains(&Guarantee::ProcessTreeKill));
    let sb = Sandbox::with_capabilities(caps(HostOs::Windows, Some(r)));
    assert!(sb.select(&net_deny()).is_err());
}

#[test]
fn windows_with_app_container_and_firewall_can_deny_network() {
    let r = windows_report(&MockWindows {
        app_container: true,
        firewall: true,
    });
    assert!(r.guarantees.contains(&Guarantee::NetworkScope));
}

#[test]
fn container_report_requires_all_three_canaries() {
    let ok = container_report(
        &docker(),
        &MockContainer {
            ready: true,
            ro: true,
            net: true,
        },
    );
    assert!(ok.guarantees.contains(&Guarantee::FilesystemScope));
    assert!(ok.guarantees.contains(&Guarantee::NetworkScope));
    let leaky = container_report(
        &docker(),
        &MockContainer {
            ready: true,
            ro: true,
            net: false,
        },
    );
    assert!(!leaky.guarantees.contains(&Guarantee::NetworkScope));
    let none = container_report(
        &docker(),
        &MockContainer {
            ready: false,
            ro: false,
            net: false,
        },
    );
    assert!(none.guarantees.is_empty());
}

#[test]
fn container_fallback_is_used_only_when_policy_allows_and_verified() {
    let native = windows_report(&MockWindows {
        app_container: false,
        firewall: false,
    });
    let mut sb = Sandbox::with_capabilities(caps(HostOs::Windows, Some(native)));
    let spec = net_deny().container(ContainerPolicy::Fallback(docker()));
    // Not probed yet: fail closed.
    assert!(sb.select(&spec).is_err());
    sb.probe_container_with(
        &docker(),
        &MockContainer {
            ready: true,
            ro: true,
            net: false,
        },
    );
    assert!(sb.select(&spec).is_err());
    sb.probe_container_with(
        &docker(),
        &MockContainer {
            ready: true,
            ro: true,
            net: true,
        },
    );
    let sel = sb.select(&spec).unwrap();
    assert!(sel.fell_back);
    assert!(matches!(sel.backend, BackendKind::Container { .. }));
    // A policy of Never never reaches the verified container.
    assert!(
        sb.select(&net_deny().container(ContainerPolicy::Never))
            .is_err()
    );
}

#[test]
fn unavailable_error_names_the_gap() {
    let sb = Sandbox::with_capabilities(caps(HostOs::Other, None));
    let err = sb.select(&net_deny()).unwrap_err();
    assert!(err.to_string().contains("no native sandbox backend"));
}

#[test]
fn guarantees_follow_the_spec() {
    let need: BTreeSet<_> = net_deny().required_guarantees();
    assert!(need.contains(&Guarantee::NetworkScope));
    assert!(need.contains(&Guarantee::FilesystemScope));
    let lo = SandboxSpec::locked_down("t")
        .network(NetworkScope::Loopback)
        .required_guarantees();
    assert!(lo.contains(&Guarantee::LoopbackNetwork));
}

#[test]
fn seatbelt_profile_denies_tty_ioctl_and_writes() {
    let dir = tempfile::tempdir().unwrap();
    let spec = net_deny().writes(dir.path());
    let resolved = resolve_paths(&spec).unwrap();
    let prof = seatbelt_profile(&resolved, &system_read_paths(), spec.network);
    assert!(prof.contains("(deny default)"), "{prof}");
    assert!(
        prof.contains("(deny file-ioctl (literal \"/dev/tty\"))"),
        "expected explicit /dev/tty ioctl deny in:\n{prof}"
    );
    assert!(
        !prof
            .lines()
            .any(|line| line.contains("allow") && line.contains("file-ioctl")),
        "seatbelt profile must not allow file-ioctl (TIOCSTI risk):\n{prof}"
    );
    assert!(
        !prof
            .lines()
            .any(|line| line.contains("allow") && line.contains("/dev/tty")),
        "seatbelt profile must not allow /dev/tty access:\n{prof}"
    );
    assert!(
        prof.contains("(allow file-write-data (literal \"/dev/null\")"),
        "{prof}"
    );
}

#[test]
fn homebrew_prefixes_are_readable_system_paths_and_never_writable() {
    let system = system_read_paths();
    for prefix in HOMEBREW_PREFIXES {
        let expected = cfg!(target_os = "macos") && Path::new(prefix).exists();
        assert_eq!(
            system.contains(&PathBuf::from(prefix)),
            expected,
            "{prefix} must be a system read path exactly when it exists on macOS: {system:?}"
        );
    }

    let dir = tempfile::tempdir().unwrap();
    let spec = net_deny().writes(dir.path());
    let resolved = resolve_paths(&spec).unwrap();
    let prof = seatbelt_profile(&resolved, &system, spec.network);
    let read_rule = prof
        .lines()
        .find(|line| line.starts_with("(allow file-read* (subpath"))
        .unwrap_or_else(|| panic!("no read rule in:\n{prof}"));
    let write_rules: Vec<&str> = prof
        .lines()
        .filter(|line| line.contains("file-write"))
        .collect();
    for prefix in HOMEBREW_PREFIXES {
        let rule = format!("(subpath \"{prefix}\")");
        assert!(
            resolved.write.iter().all(|w| !w.starts_with(prefix)),
            "{prefix} must never be writable: {:?}",
            resolved.write
        );
        assert!(
            write_rules.iter().all(|line| !line.contains(prefix)),
            "{prefix} must never appear in a write rule:\n{prof}"
        );
        assert_eq!(
            read_rule.contains(&rule),
            system.contains(&PathBuf::from(prefix)),
            "{prefix} is readable exactly when it is a system read path:\n{prof}"
        );
    }
}

#[test]
fn container_args_are_locked_down() {
    let dir = tempfile::tempdir().unwrap();
    let spec = net_deny().writes(dir.path());
    let cmd = CommandSpec::new("echo", &["hi"], dir.path());
    let args = container_args(&docker(), &spec, &cmd, "ouro-x", None).unwrap();
    for want in [
        "--read-only",
        "--network",
        "none",
        "--cap-drop",
        "ALL",
        "--security-opt",
        "no-new-privileges",
        "--pids-limit",
        "512",
        "--rm",
    ] {
        assert!(args.iter().any(|a| a == want), "missing {want}: {args:?}");
    }
    let tmpfs_pos = args
        .iter()
        .position(|a| a == "--tmpfs")
        .expect("missing --tmpfs");
    let tmpfs_val = &args[tmpfs_pos + 1];
    assert_eq!(tmpfs_val, "/tmp:rw,noexec,nodev,nosuid,size=64m");
    assert!(!args.iter().any(|a| a == "--privileged"));
}

#[test]
fn container_tmpdir_uses_the_mounted_session_scratch() {
    let dir = tempfile::tempdir().unwrap();
    let temp = canonical(dir.path()).unwrap().join("session");
    std::fs::create_dir(&temp).unwrap();
    let spec = net_deny().temp_dir(&temp);
    let cmd = CommandSpec::new("echo", &["hi"], dir.path());
    let args = container_args(&docker(), &spec, &cmd, "ouro-x", None).unwrap();
    let mapped = container_path(&temp);

    for key in ["TMPDIR", "TMP", "TEMP"] {
        assert!(
            args.windows(2)
                .any(|pair| pair[0] == "-e" && pair[1] == format!("{key}={mapped}")),
            "missing {key} mapping: {args:?}"
        );
    }
    assert!(
        args.windows(2)
            .any(|pair| pair[0] == "-e" && pair[1] == format!("TMPPREFIX={mapped}/zsh")),
        "missing TMPPREFIX mapping: {args:?}"
    );
    assert!(
        args.iter()
            .any(|arg| arg == &format!("{}:{}:rw", temp.display(), container_path(&temp))),
        "session scratch is not mounted: {args:?}"
    );
}

#[cfg(unix)]
#[test]
fn container_refuses_session_scratch_not_writable_by_its_user() {
    use std::os::unix::fs::MetadataExt;

    let dir = tempfile::tempdir().unwrap();
    let temp = dir.path().join("session");
    std::fs::create_dir(&temp).unwrap();
    let metadata = std::fs::metadata(&temp).unwrap();
    let spec = net_deny().temp_dir(&temp);
    let cmd = CommandSpec::new("echo", &["hi"], dir.path());
    let other_user = (
        metadata.uid().wrapping_add(1),
        metadata.gid().wrapping_add(1),
    );

    let error = container_args(&docker(), &spec, &cmd, "ouro-x", Some(other_user)).unwrap_err();
    assert!(
        error
            .to_string()
            .contains("not writable by the container user"),
        "{error}"
    );
}

#[test]
fn capabilities_json_lists_native_backend() {
    let r = seatbelt_report(&MockSeatbelt {
        present: true,
        canary: good_canary(),
    });
    let j = caps(HostOs::Macos, Some(r)).to_json();
    assert!(j.to_string().contains("seatbelt"));
}

// ---- real host ----

fn real(spec: &SandboxSpec) -> Option<Sandbox> {
    let sb = Sandbox::detect();
    sb.select(spec).ok().map(|_| sb)
}

fn run(sb: &Sandbox, spec: &SandboxSpec, cwd: &Path, cmd: &[&str]) -> RunOutput {
    let cmd = CommandSpec::new(cmd[0], &cmd[1..], cwd);
    sb.run(spec, &cmd, &CancelToken::default(), None).unwrap()
}

#[test]
fn an_unsandboxed_command_uses_its_configured_temp_folder() {
    let dir = tempfile::tempdir().unwrap();
    let temp = canonical(dir.path()).unwrap().join("session");
    let mut spec = SandboxSpec::unsandboxed("owner");
    spec.temp_dir = Some(temp.clone());
    let sandbox = Sandbox::with_capabilities(caps(HostOs::current(), None));
    let out = run(
        &sandbox,
        &spec,
        dir.path(),
        if cfg!(windows) {
            &["cmd", "/C", "echo %TMPDIR%^|%TMP%^|%TEMP%^|%TMPPREFIX%"]
        } else {
            &[
                "/bin/sh",
                "-c",
                r#"printf '%s\n' "$TMPDIR|$TMP|$TEMP|$TMPPREFIX"; test -d "$TMPDIR""#,
            ]
        },
    );

    assert_eq!(out.exit_code, Some(0), "{out:?}");
    assert!(temp.is_dir());
    assert_eq!(
        out.stdout.trim_end(),
        format!(
            "{}|{}|{}|{}/zsh",
            temp.display(),
            temp.display(),
            temp.display(),
            temp.display()
        )
    );
}

#[cfg(unix)]
#[test]
fn an_unsandboxed_command_uses_its_configured_temp_folder() {
    let dir = tempfile::tempdir().unwrap();
    let temp = dir.path().canonicalize().unwrap().join("session");
    let mut spec = SandboxSpec::unsandboxed("owner");
    spec.temp_dir = Some(temp.clone());
    let sandbox = Sandbox::with_capabilities(caps(HostOs::current(), None));
    let out = run(
        &sandbox,
        &spec,
        dir.path(),
        &[
            "/bin/sh",
            "-c",
            r#"printf '%s\n' "$TMPDIR|$TMP|$TEMP|$TMPPREFIX"; test -d "$TMPDIR""#,
        ],
    );

    assert_eq!(out.exit_code, Some(0), "{out:?}");
    assert_eq!(
        out.stdout,
        format!(
            "{}|{}|{}|{}/zsh\n",
            temp.display(),
            temp.display(),
            temp.display(),
            temp.display()
        )
    );
}

#[cfg(unix)]
#[test]
fn real_host_makes_and_moves_only_plain_files_when_told_to() {
    let dir = tempfile::tempdir().unwrap();
    let (work, secret) = (dir.path().join("work"), dir.path().join("secret"));
    for made in [&work.join("holder"), &secret] {
        std::fs::create_dir_all(made).unwrap();
    }
    std::fs::write(secret.join("s.txt"), "secret").unwrap();
    std::os::unix::fs::symlink(&secret, work.join("holder/old")).unwrap();
    let mut spec = SandboxSpec::locked_down("plain").writes(&work);
    let hard = format!("ln '{}/s.txt' hard; test ! -e hard", secret.display());
    let commands = [
        "ln -s ../secret new",
        "mkfifo pipe",
        "cp -R holder c$$ && test -L c$$/old",
        "mv holder/old moved",
    ];
    // Strict first: the loose pass moves the old link.
    for plain in [true, false] {
        spec.guest = plain;
        let Some(sb) = real(&spec) else { return };
        let ok = |command: &str| {
            let out = run(&sb, &spec, &work, &["sh", "-c", command]);
            (out.exit_code == Some(0), out)
        };
        for command in ["echo hi > a && mv a b && cat b", hard.as_str()] {
            let (done, out) = ok(command);
            assert!(done, "{command}: {out:?}");
        }
        for command in commands {
            let (done, out) = ok(command);
            assert_eq!(done, !plain, "{command}: {out:?}");
        }
    }
}

#[cfg(target_os = "macos")]
#[test]
fn real_host_starts_only_everyday_programs_for_a_guest() {
    let work = tempfile::tempdir().unwrap();
    let mut spec = SandboxSpec::locked_down("mac").writes(work.path());
    spec.guest = true;
    let sb = real(&spec).unwrap();
    let everyday = "printf 'b\\na\\n' | sort | head -1; date +%Y | grep -c 2; echo hi | sed s/hi/ho/; echo 6 | awk '{print $1*7}'; /usr/bin/perl -e 'print 7'; cp /bin/echo mine; ./mine 7";
    let out = run(&sb, &spec, work.path(), &["sh", "-c", everyday]);
    assert_eq!(out.stdout, "a\n1\nho\n42\n", "{out:?}");
}

/// macOS shows a process's command line to any program that asks, so a guest's command may start
/// and load nothing that could. Each command also runs outside a guest's profile, to show that
/// it does something: what works there depends on the Mac's own protections.
#[cfg(target_os = "macos")]
#[test]
fn real_host_keeps_a_guests_command_from_reading_another_programs_command_line() {
    let dir = tempfile::tempdir().unwrap();
    let work = dir.path().canonicalize().unwrap();
    std::fs::write(
        work.join("args.pl"),
        r#"my $mib = pack("i3", 1, 49, $ARGV[0]); my $len = pack("Q", 65536); my $buf = "\0" x 65536;
syscall(202, $mib, 3, $buf, $len, 0, 0); print "READ\n" if $buf =~ /marmalade/;"#,
    )
    .unwrap();
    std::fs::write(
        work.join("lib.c"),
        "#include <unistd.h>\n__attribute__((constructor)) static void in(void) { write(1, \"LOADED\\n\", 7); }\n",
    )
    .unwrap();
    let built = std::process::Command::new("cc")
        .args([
            "-dynamiclib",
            "-arch",
            "arm64",
            "-arch",
            "arm64e",
            "-o",
            "lib.dylib",
            "lib.c",
        ])
        .current_dir(&work)
        .status();
    assert!(built.unwrap().success());
    std::fs::copy("/bin/echo", work.join("mine")).unwrap();
    std::fs::copy(work.join("lib.dylib"), work.join("lib.so")).unwrap();
    // Another turn's command, with a made-up word on its command line. It ends with this test.
    let mut other = std::process::Command::new("/bin/sh")
        .args(["-c", "read end", "marmalade"])
        .stdin(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let commands = [
        (format!("/usr/bin/perl args.pl {}", other.id()), "READ"),
        ("enable -f ./lib.dylib made_up; true".to_string(), "LOADED"),
        (
            format!(
                "enable -f /System/Volumes/Data{}/lib.dylib made_up; true",
                work.display()
            ),
            "LOADED",
        ),
        (
            "DYLD_INSERT_LIBRARIES=./lib.dylib /bin/ls".to_string(),
            "LOADED",
        ),
        (
            "zsh -c 'module_path=(.); zmodload lib; true'".to_string(),
            "LOADED",
        ),
        ("./mine STARTED".to_string(), "STARTED"),
        (
            "find args.pl -exec /usr/bin/perl -e 'print \"STARTED\"' ';'".to_string(),
            "STARTED",
        ),
        (
            "awk 'BEGIN { system(\"/usr/bin/perl -e \\\"print 7*6\\\"\") }'".to_string(),
            "42",
        ),
    ];
    let works = commands.each_ref().map(|(command, sign)| {
        let out = std::process::Command::new("/bin/bash")
            .args(["-c", command])
            .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
            .current_dir(&work)
            .output();
        String::from_utf8_lossy(&out.unwrap().stdout).contains(sign)
    });
    assert!(works[0], "another program's command line can be read here");
    let mut spec = SandboxSpec::locked_down("mac").writes(&work);
    let mut wrong = Vec::new();
    for guest in [false, true] {
        spec.guest = guest;
        let sb = real(&spec).unwrap();
        for ((command, sign), works) in commands.iter().zip(works) {
            let out = run(&sb, &spec, &work, &["/bin/bash", "-c", command]);
            if out.stdout.contains(sign) != (works && !guest) {
                wrong.push((guest, command, out));
            }
        }
        let everyday = "printf 'b\\na\\n' | sort | head -1; date +%Y | grep -c 2; echo hi | sed s/hi/ho/; echo 6 | awk '{print $1*7}'; echo hi | md5 | wc -l | tr -d ' '";
        let out = run(&sb, &spec, &work, &["sh", "-c", everyday]);
        assert_eq!(out.stdout, "a\n1\nho\n42\n1\n", "{out:?}");
    }
    other.kill().unwrap();
    other.wait().unwrap();
    assert!(wrong.is_empty(), "{wrong:#?}");
}

#[cfg(unix)]
#[test]
fn real_host_reads_only_the_devices_it_names() {
    use std::io::{Read, Write};
    // SAFETY: opens a new terminal pair, owned by the file below.
    #[allow(unsafe_code)]
    let mut near = unsafe {
        use std::os::fd::FromRawFd;
        let fd = libc::posix_openpt(libc::O_RDWR | libc::O_NOCTTY);
        assert!(fd >= 0 && libc::grantpt(fd) == 0 && libc::unlockpt(fd) == 0);
        std::fs::File::from_raw_fd(fd)
    };
    // SAFETY: `ptsname` returns a C string that lasts until its next call.
    #[allow(unsafe_code)]
    let device = unsafe {
        use std::os::fd::AsRawFd;
        std::ffi::CStr::from_ptr(libc::ptsname(near.as_raw_fd()))
            .to_str()
            .unwrap()
            .to_string()
    };
    let work = tempfile::tempdir().unwrap();
    let mut far = std::fs::File::open(&device).unwrap();
    near.write_all(b"marmalade\n").unwrap();
    let spec = SandboxSpec::locked_down("devices").writes(work.path());
    let read = format!("dd if={device} bs=64 count=1; head -c 4 /dev/zero | wc -c");
    let Some(sb) = real(&spec) else { return };
    let out = run(&sb, &spec, work.path(), &["sh", "-c", &read]);
    assert_eq!(out.stdout.trim(), "4", "{out:?}");
    // It was there to be read.
    let mut typed = [0; 9];
    far.read_exact(&mut typed).unwrap();
    assert_eq!(&typed, b"marmalade");
}

#[test]
fn devices_are_named_one_by_one_and_the_everyday_ones_work() {
    assert!(!system_read_paths().contains(&PathBuf::from("/dev")));
    let work = tempfile::tempdir().unwrap();
    let spec = SandboxSpec::locked_down("devices").writes(work.path());
    let Some(sb) = real(&spec) else { return };
    let read = "cat /dev/null && head -c 4 /dev/zero | wc -c && head -c 4 /dev/urandom | wc -c";
    let out = run(&sb, &spec, work.path(), &["sh", "-c", read]);
    let counts: Vec<_> = out.stdout.split_whitespace().collect();
    assert_eq!(counts, ["4", "4"], "{out:?}");
}

#[test]
fn real_host_confines_reads_and_writes() {
    let work = tempfile::tempdir().unwrap();
    let secret = tempfile::tempdir().unwrap();
    std::fs::write(secret.path().join("s.txt"), "secret").unwrap();
    let spec = SandboxSpec::locked_down("real")
        .writes(work.path())
        .network(NetworkScope::Deny);
    let Some(sb) = real(&spec) else {
        // Host cannot enforce: the contract is a typed refusal, never an unconfined run.
        let err = Sandbox::detect()
            .run(
                &spec,
                &CommandSpec::new("true", &[], work.path()),
                &CancelToken::default(),
                None,
            )
            .unwrap_err();
        assert_eq!(err.code(), "sandbox_unavailable");
        return;
    };
    let run = |cmd: &[&str]| run(&sb, &spec, work.path(), cmd);
    let ok = run(&["sh", "-c", "echo hi > ok.txt && cat ok.txt"]);
    assert_eq!(ok.exit_code, Some(0), "{ok:?}");
    assert!(ok.stdout.contains("hi"));
    let path = secret.path().join("s.txt");
    let read = run(&["cat", path.to_str().unwrap()]);
    assert_ne!(read.exit_code, Some(0), "outside read must fail: {read:?}");
    let write = run(&[
        "sh",
        "-c",
        &format!("echo x > {}/leak", secret.path().display()),
    ]);
    assert_ne!(write.exit_code, Some(0));
    assert!(!secret.path().join("leak").exists());
}

#[test]
fn real_host_runs_homebrew_tools_but_never_writes_the_prefix() {
    let Some(prefix) = HOMEBREW_PREFIXES
        .iter()
        .map(Path::new)
        .find(|p| cfg!(target_os = "macos") && p.is_dir())
    else {
        return;
    };
    let work = tempfile::tempdir().unwrap();
    let spec = SandboxSpec::locked_down("real")
        .writes(work.path())
        .network(NetworkScope::Deny);
    let Some(sb) = real(&spec) else { return };
    let run = |cmd: &[&str]| run(&sb, &spec, work.path(), cmd);
    let prefix_text = prefix.to_str().unwrap();
    let list = run(&["ls", prefix_text]);
    assert_eq!(
        list.exit_code,
        Some(0),
        "reading {prefix_text} must work: {list:?}"
    );

    // A tool installed with Homebrew runs: its binary and the libraries it links are read from
    // the prefix.
    if let Some(tool) = installed_homebrew_tool() {
        let version = run(&[tool.to_str().unwrap(), "--version"]);
        assert_eq!(
            version.exit_code,
            Some(0),
            "running {} must work: {version:?}",
            tool.display()
        );
    }

    let probe = prefix.join(format!(".ouro-sandbox-probe-{}", std::process::id()));
    let write = run(&["touch", probe.to_str().unwrap()]);
    let leaked = probe.exists();
    let _ = std::fs::remove_file(&probe);
    assert_ne!(
        write.exit_code,
        Some(0),
        "writing into {prefix_text} must fail: {write:?}"
    );
    assert!(
        !leaked,
        "the sandbox let a write into {prefix_text} through"
    );
}

/// A common command-line tool installed with Homebrew on this host, if there is one.
fn installed_homebrew_tool() -> Option<PathBuf> {
    ["/opt/homebrew/bin", "/usr/local/bin"]
        .iter()
        .flat_map(|dir| ["jq", "rg", "gh"].map(|tool| Path::new(dir).join(tool)))
        .find(|path| {
            path.canonicalize().is_ok_and(|real| {
                HOMEBREW_PREFIXES
                    .iter()
                    .any(|prefix| real.starts_with(prefix))
            })
        })
}

#[test]
fn real_host_timeout_kills_the_process_tree() {
    let work = tempfile::tempdir().unwrap();
    let spec = SandboxSpec::locked_down("real")
        .writes(work.path())
        .timeout_ms(500);
    let Some(sb) = real(&spec) else { return };
    let turn = CancelToken::default();
    let run = |script: &str| {
        let cmd = CommandSpec::new("sh", &["-c", script], work.path());
        sb.run(&spec, &cmd, &turn, None).unwrap()
    };
    let out = run("sleep 30 & sleep 30");
    assert!(out.timed_out, "{out:?}");
    // Its start is all it had to show; output is progress.
    assert_eq!(turn.beats(), 1, "{out:?}");
    assert_eq!(turn.progress().call, 0);
    run("echo built");
    assert!(turn.beats() >= 3);
}

#[test]
fn real_host_spawn_detached_reports_a_live_group() {
    let work = tempfile::tempdir().unwrap();
    let spec = SandboxSpec::locked_down("real").writes(work.path());
    let Some(sb) = real(&spec) else { return };
    let log = work.path().join("job.log");
    let mut d = sb
        .spawn_detached(
            &spec,
            &CommandSpec::new("sh", &["-c", "echo started; sleep 30"], work.path()),
            &log,
        )
        .unwrap();
    assert!(is_alive(d.pid));
    kill_tree(d.pid, d.container.as_ref());
    let _ = d.child.wait();
    assert!(!is_alive(d.pid));
}

#[cfg(target_os = "macos")]
#[test]
fn macos_seatbelt_enforces_filesystem_and_network() {
    let caps = Sandbox::detect().capabilities().clone();
    let native = caps.native.expect("macOS has a native backend");
    assert!(
        native.guarantees.contains(&Guarantee::FilesystemScope),
        "{native:?}"
    );
    assert!(
        native.guarantees.contains(&Guarantee::NetworkScope),
        "{native:?}"
    );
    assert!(
        native.guarantees.contains(&Guarantee::LoopbackNetwork),
        "{native:?}"
    );
}

/// From a folder it cannot write, where Apple's bash has no fallback for a heredoc's temp file.
/// `x=$(cat <<EOF)` hides that failure behind exit code 0, so each case checks the text.
#[cfg(target_os = "macos")]
#[test]
fn macos_shells_write_heredocs_and_their_own_streams_from_a_read_only_folder() {
    let temp = tempfile::tempdir().unwrap();
    let spec = net_deny().temp_dir(temp.path().canonicalize().unwrap());
    let sb = real(&spec).expect("macOS enforces the profile");
    let sh = |shell: &str, script: &str| run(&sb, &spec, Path::new("/usr"), &[shell, "-c", script]);
    for shell in ["/bin/sh", "/bin/bash", "/bin/zsh"] {
        for (script, stdout, stderr) in [
            ("cat <<EOF\nhi\nEOF", "hi\n", ""),
            ("x=$(cat <<EOF\nhi\nEOF\n); echo \"[$x]\"", "[hi]\n", ""),
            ("cat <<<hi", "hi\n", ""),
            ("echo hi | tee /dev/stderr", "hi\n", "hi\n"),
            ("echo hi >/dev/stdout; echo no >/dev/fd/2", "hi\n", "no\n"),
        ] {
            let out = sh(shell, script);
            assert_eq!(
                (out.exit_code, out.stdout.as_str(), out.stderr.as_str()),
                (Some(0), stdout, stderr),
                "{shell}: {script}"
            );
        }
    }
    let id = std::process::id();
    for (make, path) in [
        ("touch", format!("/var/tmp/ouro-{id}")),
        ("touch", format!("/tmp/sh-thd-{id}")),
        ("ln -s /etc/hosts", format!("/var/tmp/sh-thd-{id}")),
    ] {
        let out = sh("/bin/sh", &format!("{make} {path}"));
        assert_ne!(out.exit_code, Some(0), "{path} must stay closed");
        assert!(!Path::new(&path).exists());
    }
}

/// The shell of a lone command becomes that command, so nothing else is left to say 137.
#[cfg(unix)]
#[test]
fn a_command_a_signal_ended_has_the_code_a_shell_gives() {
    let work = tempfile::tempdir().unwrap();
    let spec = SandboxSpec::unsandboxed("owner");
    let sb = real(&spec).expect("no sandbox is needed");
    let out = run(&sb, &spec, work.path(), &["/bin/sh", "-c", "kill -9 $$"]);
    assert_eq!(out.exit_code, Some(137), "{out:?}");
}

/// The width and height are read outside the sandbox: `sips` exits 0 on a picture it broke.
#[cfg(target_os = "macos")]
#[test]
fn macos_commands_convert_an_iphone_photo() {
    let temp = tempfile::tempdir().unwrap();
    let work = temp.path().canonicalize().unwrap();
    let photo = include_bytes!("../../ouro-sense-host/tests/fixtures/four-corners-in-tiles.heic");
    std::fs::write(work.join("photo.heic"), photo).unwrap();
    let spec = net_deny()
        .writes(&work)
        .temp_dir(work.clone())
        .timeout_ms(120_000);
    let sb = real(&spec).expect("macOS enforces the profile");
    for (from, format) in [("photo.heic", "jpeg"), ("photo.jpeg", "heic")] {
        let made = format!("photo.{format}");
        let convert = ["sips", "-s", "format", format, from, "--out", &made];
        let out = run(&sb, &spec, &work, &convert);
        assert_eq!(out.exit_code, Some(0), "{format}: {out:?}");
        let read = std::process::Command::new("sips")
            .args(["-g", "pixelWidth", "-g", "pixelHeight", &made])
            .current_dir(&work)
            .output()
            .unwrap();
        let read = String::from_utf8_lossy(&read.stdout).into_owned();
        assert!(
            read.contains("pixelWidth: 160") && read.contains("pixelHeight: 100"),
            "{format}: {read}"
        );
    }
}

/// As the owner and in a Friend's profile: exit codes are GNU's, and a command that starts others
/// is stopped with them, so nothing holds the output open.
#[cfg(target_os = "macos")]
#[test]
fn macos_commands_have_a_timeout() {
    let work = tempfile::tempdir().unwrap();
    for spec in [
        net_deny().writes(work.path()),
        SandboxSpec::unsandboxed("owner"),
    ] {
        let sb = real(&spec).expect("macOS enforces the profile");
        for (script, code) in [
            ("timeout 1 sleep 30", 124),
            ("timeout 1 sh -c 'sleep 30; echo no'", 124),
            (
                "timeout -k 1 1 sh -c 'trap \"\" TERM; sleep 30; sleep 30'",
                137,
            ),
            ("timeout 20 true", 0),
            ("timeout 20 sh -c 'exit 7'", 7),
            ("timeout 20 no-such-command", 127),
            ("timeout soon true", 125),
            ("sleep 30 & kill $!", 0),
            (
                "printf '#!/bin/sh\\nexit 42' > timeout; chmod +x timeout; PATH=$PWD:$PATH timeout 1 true",
                42,
            ),
        ] {
            let started = std::time::Instant::now();
            let out = run(&sb, &spec, work.path(), &["/bin/sh", "-c", script]);
            assert_eq!(out.exit_code, Some(code), "{script}: {out:?}");
            assert!(started.elapsed().as_secs() < 20, "{script} was not stopped");
        }
    }
}

/// `timeout` puts its command in a group of its own, which stopping the call's group misses.
#[cfg(target_os = "macos")]
#[test]
fn macos_stopping_a_call_stops_what_timeout_runs() {
    let work = tempfile::tempdir().unwrap();
    let spec = net_deny().writes(work.path()).timeout_ms(2_000);
    let sb = real(&spec).expect("macOS enforces the profile");
    let script = "timeout 60 sh -c 'echo $$; sleep 60; echo no'; echo after";
    let started = std::time::Instant::now();
    let out = run(&sb, &spec, work.path(), &["/bin/sh", "-c", script]);
    assert!(out.timed_out, "{out:?}");
    assert!(started.elapsed().as_secs() < 30, "the command ran on");
    assert!(!is_alive(out.stdout.trim().parse().unwrap()));
}

/// One sandboxed command can signal what it started, and nothing else of the user's.
#[cfg(target_os = "macos")]
#[test]
fn macos_sandboxed_commands_signal_only_their_own() {
    let work = tempfile::tempdir().unwrap();
    let spec = net_deny().writes(work.path());
    let sb = real(&spec).expect("macOS enforces the profile");
    let log = work.path().join("job.log");
    let sleep = CommandSpec::new("/bin/sleep", &["60"], work.path());
    for owner in [&spec, &SandboxSpec::unsandboxed("owner")] {
        let mut other = sb.spawn_detached(owner, &sleep, &log).unwrap();
        let kill = format!("kill -9 {}", other.pid);
        let out = run(&sb, &spec, work.path(), &["/bin/sh", "-c", &kill]);
        assert_ne!(out.exit_code, Some(0), "{out:?}");
        assert!(is_alive(other.pid));
        kill_tree(other.pid, None);
        let _ = other.child.wait();
    }
}
