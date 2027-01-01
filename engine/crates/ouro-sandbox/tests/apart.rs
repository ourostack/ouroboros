//! A command in a process of its own, as whoever waits for it sees it.

use ouro_sandbox::*;
use serde_json::json;
use std::path::Path;
use std::process::{Child, Command};
use std::time::{Duration, Instant};

/// Longer than any check here should take.
const PATIENCE: Duration = Duration::from_secs(60);

fn ask(dir: &Path, call: &str, command: &str) -> Apart {
    let asked = Asked {
        turn: "turn".into(),
        session: "s".into(),
        call: call.into(),
        spec: SandboxSpec::unsandboxed("owner"),
        command: CommandSpec::new("/bin/sh", &["-c", command], dir),
        capabilities: Capabilities {
            os: HostOs::current(),
            native: None,
            containers: Vec::new(),
        },
        overflow_dir: None,
    };
    let command = Apart::ask(&dir.join("commands").join(call), &asked).unwrap();
    assert_eq!(command.stands(), Stands::Waits);
    command
}

fn until(what: &str, done: impl Fn() -> bool) {
    let give_up = Instant::now() + PATIENCE;
    while !done() {
        assert!(Instant::now() < give_up, "{what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// Where [`process`] finds its command.
const FOLDER: &str = "OURO_TEST_COMMAND_FOLDER";

#[test]
#[ignore = "the process that `run` starts"]
fn process() {
    if let Some(folder) = std::env::var_os(FOLDER) {
        Apart::at(folder).run().unwrap();
    }
}

/// Starts a process that takes `command` up.
fn run(command: &Apart) -> Child {
    Command::new(std::env::current_exe().unwrap())
        .args(["--ignored", "--exact", "apart::process"])
        .env(FOLDER, command.folder())
        // The daemon that looks at it may have started in another.
        .env("TZ", "Asia/Kathmandu")
        .spawn()
        .unwrap()
}

#[test]
fn a_command_taken_up_twice_runs_once_and_leaves_its_end() {
    let dir = tempfile::tempdir().unwrap();
    let command = ask(dir.path(), "c", "echo ran >> ran; echo made it; exit 3");
    // Asked for again, as by a daemon that was cut off while it asked.
    assert_eq!(ask_again(dir.path()), command);
    for mut taking in [run(&command), run(&command)] {
        assert!(taking.wait().unwrap().success());
    }
    let Stands::Ended(Ok(out)) = command.stands() else {
        panic!("{:?}", command.stands())
    };
    assert_eq!((out.exit_code, &*out.stdout), (Some(3), "made it\n"));
    let ran = std::fs::read_to_string(dir.path().join("ran")).unwrap();
    assert_eq!(ran, "ran\n");
    let all = Apart::all(&dir.path().join("commands"));
    assert_eq!((all.len(), &*all[0].1.call), (1, "c"));
    command.remove().unwrap();
    assert!(Apart::all(&dir.path().join("commands")).is_empty());
}

fn ask_again(dir: &Path) -> Apart {
    ask(dir, "c", "echo another")
}

#[test]
fn a_command_stopped_before_it_was_taken_up_never_runs() {
    let dir = tempfile::tempdir().unwrap();
    let command = ask(dir.path(), "c", "touch ran");
    command.stop().unwrap();
    assert_eq!(command.stands(), Stands::Waits);
    command.run().unwrap();
    assert!(matches!(command.stands(), Stands::Ended(Err(_))));
    assert!(!dir.path().join("ran").exists());
}

#[test]
fn a_running_command_ends_when_it_is_stopped_or_nobody_waits_for_it() {
    let dir = tempfile::tempdir().unwrap();
    let started = |call: &str| {
        let command = ask(dir.path(), call, &format!("touch {call}; sleep 300"));
        let runs = run(&command);
        until("it never started", || dir.path().join(call).exists());
        assert_eq!(command.stands(), Stands::Runs);
        (command, runs)
    };
    let (stopped, mut runs) = started("stopped");
    stopped.stop().unwrap();
    until("it never stopped", || stopped.stands() != Stands::Runs);
    assert!(runs.wait().unwrap().success());
    let Stands::Ended(Ok(out)) = stopped.stands() else {
        panic!("{:?}", stopped.stands())
    };
    assert!(out.cancelled);

    let (dropped, mut runs) = started("dropped");
    dropped.discard().unwrap();
    assert!(runs.wait().unwrap().success());
    assert!(!dropped.folder().exists());
    assert_eq!(dropped.stands(), Stands::Lost, "it had begun");

    let both = [started("one"), started("another")];
    // As a later version may have asked for it.
    std::fs::write(both[1].0.folder().join("asked.json"), "{}").unwrap();
    Apart::discard_all(&dir.path().join("commands"));
    for (command, mut runs) in both {
        assert!(runs.wait().unwrap().success());
        assert!(!command.folder().exists() && !command.folder().with_extension("gone").exists());
    }
}

#[test]
fn a_command_whose_process_is_gone_is_lost_and_its_rest_is_ended() {
    let dir = tempfile::tempdir().unwrap();
    let command = ask(dir.path(), "c", "true");
    let folder = dir.path().join("commands/c");
    let mut gone = std::process::Command::new("true").spawn().unwrap();
    let gone_pid = gone.id();
    gone.wait().unwrap();
    let mut left = std::process::Command::new("sleep");
    std::os::unix::process::CommandExt::process_group(&mut left, 0);
    let mut left = left.arg("300").spawn().unwrap();
    let started = json!({"pid": gone_pid, "start": 1}).to_string();
    std::fs::write(folder.join("started.json"), started).unwrap();
    let start = inspect_process(left.id()).unwrap().unwrap().start_token;
    let noted = json!({"owner": null, "pid": left.id(), "start": start});
    std::fs::create_dir_all(folder.join("running")).unwrap();
    std::fs::write(folder.join("running/1.json"), noted.to_string()).unwrap();
    assert_eq!(command.stands(), Stands::Lost);
    std::fs::write(folder.join("started.json"), "").unwrap();
    assert_eq!(command.stands(), Stands::Lost, "it was cut off as it began");
    command.discard().unwrap();
    assert!(!left.wait().unwrap().success(), "it was ended");
    let left = std::fs::read_dir(dir.path().join("commands")).unwrap();
    assert_eq!(left.count(), 0);
}

#[test]
fn what_this_version_cannot_read_is_ended_at_the_next_start() {
    let dir = tempfile::tempdir().unwrap();
    let wanted = ask(dir.path(), "wanted", "true");
    ask(dir.path(), "newer", "true");
    let commands = dir.path().join("commands");
    let newer = json!({"turn": "turn", "spec": "one this version doesn't know"});
    std::fs::write(commands.join("newer/asked.json"), newer.to_string()).unwrap();
    std::fs::create_dir(commands.join("half.new")).unwrap();
    // It can't be looked at now, which says nothing about its command.
    let locked = ask(dir.path(), "locked", "true").folder().to_path_buf();
    std::fs::rename(locked.join("asked.json"), locked.join("aside")).unwrap();
    std::fs::create_dir(locked.join("asked.json")).unwrap();
    Apart::tidy(&commands);
    assert!(locked.exists());
    std::fs::remove_dir_all(locked).unwrap();
    assert_eq!(std::fs::read_dir(&commands).unwrap().count(), 1);
    assert_eq!(Apart::all(&commands)[0].0, wanted);
}

#[test]
fn a_command_asked_for_before_the_machine_started_may_have_run() {
    let dir = tempfile::tempdir().unwrap();
    let command = ask(dir.path(), "c", "true");
    let asked = std::fs::File::options()
        .write(true)
        .open(command.folder().join("asked.json"))
        .unwrap();
    asked.set_modified(std::time::UNIX_EPOCH).unwrap();
    assert_eq!(command.stands(), Stands::Lost);
}

#[test]
fn the_next_start_finishes_what_was_being_removed() {
    let dir = tempfile::tempdir().unwrap();
    let ended = |call: &str| {
        let command = ask(dir.path(), call, "true");
        let full = dir.path().join(format!("{call}.log"));
        std::fs::write(&full, "as it was printed").unwrap();
        let ended: Ended = Ok(RunOutput {
            exit_code: Some(0),
            stdout: String::new(),
            stderr: String::new(),
            stdout_truncated: true,
            stderr_truncated: false,
            timed_out: false,
            cancelled: false,
            backend: String::new(),
            fell_back: false,
            overflow_artifact: Some(full.clone()),
            cut_streams: vec!["stdout".into()],
        });
        let ended = serde_json::to_string(&ended).unwrap();
        std::fs::write(command.folder().join("ended.json"), ended).unwrap();
        (command.folder().to_path_buf(), full)
    };
    let (gone, nobody_reads) = ended("gone");
    std::fs::rename(&gone, gone.with_extension("gone")).unwrap();
    let (read, still_read) = ended("read");
    std::fs::rename(&read, read.with_extension("read")).unwrap();
    let commands = dir.path().join("commands");
    Apart::tidy(&commands);
    assert_eq!(std::fs::read_dir(&commands).unwrap().count(), 0);
    assert!(!nobody_reads.exists());
    assert!(still_read.exists(), "the agent was told where it is");
}
