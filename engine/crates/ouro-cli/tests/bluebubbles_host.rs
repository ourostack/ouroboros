//! What `ouro-v2 bluebubbles host` refuses before it looks at the Mac, with the real program in a
//! throwaway home, where no Node program can be found. The job itself is tested beside its code
//! with a made-up launchd: nothing here may ask the real one.

use ouro_cli::{EXIT_DONE, EXIT_ERROR, EXIT_USAGE, Output, run};
use std::io::Cursor;
use std::process::Command;

fn call(args: &[&str]) -> Output {
    let args: Vec<String> = args.iter().map(|a| (*a).to_string()).collect();
    run(&args, &mut Cursor::new(Vec::new()))
}

#[test]
fn its_words_are_read_and_half_a_login_is_refused() {
    let help = call(&["bluebubbles", "host", "install", "--help"]);
    assert_eq!(help.exit, EXIT_DONE);
    assert!(
        help.stdout
            .contains("Usage: ouro-v2 bluebubbles host install")
    );
    let all = call(&["bluebubbles", "host", "--help"]).stdout;
    for verb in ["install", "status", "repair", "remove", "collect"] {
        assert!(all.contains(&format!("bluebubbles host {verb}")), "{all}");
    }
    for bad in [
        &["bluebubbles", "host", "status", "--username", "ada"][..],
        &["bluebubbles", "host", "status", "--uid", "0"],
        &["bluebubbles", "host", "collect"],
        &["bluebubbles", "host"],
        &["bluebubbles", "host", "instal"],
    ] {
        let out = call(bad);
        assert_eq!(out.exit, EXIT_USAGE, "{bad:?}: {out:?}");
    }
}

#[test]
fn nothing_is_installed_where_no_agent_asked_for_it() {
    let home = tempfile::tempdir().unwrap();
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_ouro-v2"));
    #[cfg(unix)]
    cmd.env("PATH", "/usr/bin:/bin");
    let out = cmd
        .args(["bluebubbles", "host", "install"])
        .env("HOME", home.path())
        .env("USERPROFILE", home.path())
        .env_remove("OURO_AGENT_HOME")
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(EXIT_ERROR));
    let said = String::from_utf8(out.stderr).unwrap();
    let why = if cfg!(target_os = "macos") {
        "no agent here says its iMessage comes from"
    } else {
        "only on a Mac"
    };
    assert!(said.contains(why), "{said}");
    assert!(!home.path().join("Library").exists());
}
