use ouro_core::{Alive, CancelToken};
use ouro_sandbox::{Capabilities, CommandSpec, HostOs, Sandbox, SandboxSpec, is_alive};
use std::io::Write;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

fn stopped(script: &str, cancel: bool) {
    let mut control = Command::new("/usr/bin/perl")
        .args(["-e", "alarm 15; <STDIN>"])
        .stdin(Stdio::piped())
        .process_group(0)
        .spawn()
        .unwrap();
    let group = control.id().to_string();
    let cmd = CommandSpec::new("/bin/sh", &["-c", script, "fixture", &group], "/");
    let sandbox = Sandbox::with_capabilities(Capabilities {
        os: HostOs::current(),
        native: None,
        containers: Vec::new(),
    });
    let turn = CancelToken::new();
    let trigger = turn.clone();
    let spec = SandboxSpec::unsandboxed("fixture").timeout_ms(if cancel { 10_000 } else { 2_000 });
    let mut start = Instant::now();
    let call = std::thread::spawn(move || sandbox.run(&spec, &cmd, &turn, None));
    let mut active = None;
    if cancel {
        // One beat starts the call; the worker prints its pid after changing group.
        while trigger.beats() < 2 && !call.is_finished() && start.elapsed() < Duration::from_secs(5)
        {
            std::thread::sleep(Duration::from_millis(5));
        }
        active = Some(trigger.alive_inside());
        start = Instant::now();
        trigger.cancel();
    }
    let result = call.join().unwrap();
    let elapsed = start.elapsed();
    let unrelated_alive = control.try_wait().unwrap().is_none();
    if unrelated_alive {
        control.stdin.take().unwrap().write_all(b"\n").unwrap();
    }
    let status = control.wait().unwrap();
    let out = result.unwrap();
    let pids: Vec<u32> = out
        .stdout
        .split_whitespace()
        .map(|p| p.parse().unwrap())
        .collect();
    let until = Instant::now() + Duration::from_secs(1);
    while pids.iter().copied().any(is_alive) && Instant::now() < until {
        std::thread::sleep(Duration::from_millis(10));
    }
    let survivors: Vec<_> = pids.iter().copied().filter(|pid| is_alive(*pid)).collect();
    eprintln!(
        "{script}: {elapsed:?}, pids={pids:?}, survivors={survivors:?}, unrelated_alive={unrelated_alive}"
    );
    assert!(unrelated_alive && status.success());
    if cancel {
        assert_eq!(active, Some(Alive::Command));
    }
    assert_eq!(trigger.alive_inside(), Alive::Nothing);
    assert_eq!((out.timed_out, out.cancelled), (!cancel, cancel), "{out:?}");
    assert!(!pids.is_empty() && survivors.is_empty(), "{out:?}");
    // Shorter than either worker's own seven-second deadline, even on a busy runner.
    assert!(elapsed < Duration::from_secs(5), "{elapsed:?}, {out:?}");
}

#[test]
fn deadline_and_cancel_stop_a_nested_timeout_and_its_worker() {
    let timeout = [
        "/usr/bin/timeout",
        "/opt/homebrew/bin/gtimeout",
        "/usr/local/bin/gtimeout",
    ]
    .into_iter()
    .find(|path| Path::new(path).is_file());
    let script = match timeout {
        Some(path) => format!(r#"{path} 7 /bin/sh -c 'echo "$PPID $$"; exec /bin/sleep 8'; :"#),
        // Without a system timeout, make the same separate process group.
        None => {
            r#"/usr/bin/perl -e 'setpgrp(0, 0) or die $!; $|=1; print "$$\n"; sleep 7'; :"#.into()
        }
    };
    stopped(&script, false);
    stopped(&script, true);
}

#[test]
fn cancellation_stops_a_worker_in_its_own_session() {
    stopped(
        r#"/usr/bin/perl -MPOSIX -e 'POSIX::setsid() > 0 or die $!; $SIG{TERM} = "IGNORE"; $|=1; print "$$\n"; sleep 7' & wait"#,
        true,
    );
}

#[test]
fn cancellation_does_not_signal_an_unrelated_group_a_worker_joined() {
    stopped(
        r#"/usr/bin/perl -e 'setpgrp(0, $ARGV[0]) or die $!; $|=1; print "$$\n"; sleep 7' "$1" & wait"#,
        true,
    );
}
