use std::path::{Path, PathBuf};

pub fn command() -> String {
    let timeout = [
        PathBuf::from("/usr/bin/timeout"),
        PathBuf::from("/opt/homebrew/bin/gtimeout"),
        PathBuf::from("/usr/local/bin/gtimeout"),
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("..")
            .join("target")
            .join("fixture-timeout"),
    ]
    .into_iter()
    .find(|path| path.is_file());
    if let Some(timeout) = timeout {
        eprintln!("timeout fixture: GNU timeout at {}", timeout.display());
        return format!(
            r#"{} 60 /bin/sh -c 'echo "$PPID $$" > workers; exec /bin/sleep 60'; :"#,
            timeout.display(),
        );
    }
    // The ordinary macOS suite need not download GNU tools. The hosted acceptance proof does.
    eprintln!("timeout fixture: separate-group stand-in");
    r#"/usr/bin/perl -e 'alarm 60; setpgrp(0, 0) or die $!; my $pid = fork(); defined($pid) or die $!; if (!$pid) { open my $f, ">", "workers" or die $!; print $f "$PPID $$\n"; close $f; exec "/bin/sleep", "60"; die $!; } waitpid($pid, 0);'; :"#.into()
}
