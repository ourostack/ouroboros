//! Whether the daemon's program is still on this machine.
//!
//! The daemon, its minder and the updater all run the one `ouro-v2` file. When security software
//! removes it, none of them can start to say so, and this sense is what is left running. So while
//! its daemon doesn't answer it looks for that file beside its own, where every release puts it,
//! and for what killed the daemon in launchd's log, which any account can read.

use ouro_sense_sdk::now_ms;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};

const LAUNCHD_LOGS: &str = "/var/log/com.apple.xpc.launchd";
/// How long the logs are left alone once read, since anyone can ask for the card and
/// a scan reads some 20 MB. The agent fixing ourostack/ouroboros#5831 chose it on 2026-12-31 to
/// match how often peers ask; a guess, not measured.
const LOOK_AGAIN_MS: u64 = 60_000;

/// The daemon's program is gone from this machine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Gone {
    /// The process launchd's log says killed the daemon when it last ran.
    pub killed_by: Option<String>,
}

#[derive(Debug)]
pub struct DaemonProgram {
    /// The folder this sense was started from.
    dir: Option<PathBuf>,
    /// launchd's logs, oldest first.
    logs: Vec<PathBuf>,
    /// The daemon's launchd label.
    label: String,
    /// What the logs last said, and when. A name outlasts them, since they rotate within hours.
    looked: Mutex<Option<(u64, Option<String>)>>,
}

impl DaemonProgram {
    /// The program of `agent`'s daemon, installed with this sense.
    pub fn installed(agent: &str) -> Self {
        let me = std::env::current_exe().ok();
        let dir = me.and_then(|me| me.parent().map(Path::to_path_buf));
        Self::at(dir, Path::new(LAUNCHD_LOGS), agent)
    }

    pub fn at(dir: Option<PathBuf>, logs: &Path, agent: &str) -> Self {
        let logs = ["launchd.log.2", "launchd.log.1", "launchd.log"].map(|name| logs.join(name));
        Self {
            dir,
            logs: logs.into(),
            label: format!("bot.ouro.v2.{agent}"),
            looked: Mutex::default(),
        }
    }

    /// Whether the program is gone, asked while the daemon doesn't answer.
    pub fn gone(&self) -> Option<Gone> {
        let mut looked = self.looked.lock().unwrap_or_else(PoisonError::into_inner);
        if !self.dir.as_deref().is_some_and(missing_from) {
            *looked = None;
            return None;
        }
        let now = now_ms();
        let (at, killed_by) = match looked.take() {
            Some((at, killer)) if now.saturating_sub(at) < LOOK_AGAIN_MS => (at, killer),
            last => (now, self.killer(last.and_then(|(_, killer)| killer))),
        };
        *looked = Some((at, killed_by.clone()));
        Some(Gone { killed_by })
    }

    /// The daemon answers, so what killed it before says nothing about a later loss.
    pub fn answers(&self) {
        *self.looked.lock().unwrap_or_else(PoisonError::into_inner) = None;
    }

    /// Who killed the daemon by the logs, or `killer` when they no longer say.
    fn killer(&self, mut killer: Option<String>) -> Option<String> {
        for log in &self.logs {
            let Ok(file) = std::fs::File::open(log) else {
                continue;
            };
            for line in BufReader::new(file).split(b'\n').map_while(Result::ok) {
                read_line(&String::from_utf8_lossy(&line), &self.label, &mut killer);
            }
        }
        killer
    }
}

/// Whether `dir` holds a release without its `ouro-v2`. A sense copied somewhere on its own says
/// nothing about where the daemon's program is.
fn missing_from(dir: &Path) -> bool {
    let has = |name: &str| {
        dir.join(format!("{name}{}", std::env::consts::EXE_SUFFIX))
            .try_exists()
    };
    let another = ouro_core::build::release_binaries()
        .filter(|name| !matches!(*name, "ouro-v2" | "sense-a2a"))
        .any(|name| has(name).unwrap_or(false));
    another && matches!(has("ouro-v2"), Ok(false))
}

/// Takes from one line of launchd's log what killed `label`'s process, until it runs again:
/// `<time> (gui/501/<label> [<pid>]) <Notice>: exited due to SIGKILL | sent by <process>[<pid>], ...`.
/// launchd itself kills a job that is slow to stop, which removes nothing.
fn read_line(line: &str, label: &str, killer: &mut Option<String>) {
    let Some((service, event)) = line.split_once(") <Notice>: ") else {
        return;
    };
    let job = service.rsplit('/').next().unwrap_or_default();
    let ours = job.split(" [").next().unwrap_or_default();
    if !ours.eq_ignore_ascii_case(label) {
        return;
    }
    if event == "service state: running" {
        *killer = None;
    } else if let Some(by) = event.strip_prefix("exited due to SIGKILL | sent by ") {
        let by = by.split('[').next().unwrap_or_default();
        *killer = (by != "launchd").then(|| by.to_string());
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    const RAN: &str =
        "2026-12-31 03:00:00.1 (gui/501/bot.ouro.v2.pip [7]) <Notice>: service state: running\n";

    fn killed(label: &str, by: &str) -> String {
        format!(
            "2026-12-31 03:10:45.1 (gui/501/{label} [7]) <Notice>: exited due to SIGKILL | sent by {by}[88], ran for 5ms\n"
        )
    }

    fn release(files: &[&str]) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        for name in files {
            let name = format!("{name}{}", std::env::consts::EXE_SUFFIX);
            std::fs::write(dir.path().join(name), "").unwrap();
        }
        dir
    }

    fn watch(dir: &Path) -> DaemonProgram {
        DaemonProgram::at(Some(dir.into()), dir, "pip")
    }

    #[test]
    fn only_a_release_without_its_ouro_v2_lost_it() {
        let whole = release(&["ouro-v2", "sense-a2a", "sense-mail"]);
        assert_eq!(watch(whole.path()).gone(), None);
        let alone = release(&["sense-a2a"]);
        assert_eq!(watch(alone.path()).gone(), None);
        let lost = release(&["sense-a2a", "sense-mail"]);
        assert_eq!(watch(lost.path()).gone(), Some(Gone { killed_by: None }));
    }

    #[test]
    fn the_killer_is_who_ended_the_daemons_last_run() {
        let pip = "bot.ouro.v2.pip";
        let says = |log: String| {
            let dir = release(&["sense-mail"]);
            std::fs::write(dir.path().join("launchd.log"), log).unwrap();
            watch(dir.path()).gone().unwrap().killed_by
        };
        let defender = Some("wdavdaemon".to_string());
        assert_eq!(
            says(format!("{RAN}{}", killed(pip, "wdavdaemon"))),
            defender
        );
        // A start that fails for want of the file never runs.
        let failed = "2026-12-31 03:11:00.1 (gui/501/bot.ouro.v2.pip [9]) <Notice>: exited due to exit(78), ran for 9ms\n";
        assert_eq!(says(killed(pip, "wdavdaemon") + failed), defender);
        assert_eq!(says(killed(pip, "wdavdaemon") + RAN), None);
        assert_eq!(says(killed(pip, "launchd")), None);
        for other in ["bot.ouro.v2.pip.minder", "bot.ouro.v2.pippa"] {
            assert_eq!(says(killed(other, "wdavdaemon")), None, "{other}");
        }
    }

    #[test]
    fn a_killer_once_read_outlives_the_log_until_the_program_is_back() {
        let dir = release(&["sense-mail"]);
        let log = dir.path().join("launchd.log.1");
        std::fs::write(&log, killed("bot.ouro.v2.pip", "wdavdaemon")).unwrap();
        let program = watch(dir.path());
        let gone = program.gone();
        assert!(gone.as_ref().is_some_and(|g| g.killed_by.is_some()));
        std::fs::remove_file(log).unwrap();
        assert_eq!(program.gone(), gone);
        assert_eq!(
            program.killer(gone.unwrap().killed_by).as_deref(),
            Some("wdavdaemon")
        );
        let restarted = dir.path().join("launchd.log");
        std::fs::write(&restarted, RAN).unwrap();
        assert_eq!(program.killer(Some("wdavdaemon".into())), None);
        std::fs::remove_file(restarted).unwrap();
        let ouro = dir
            .path()
            .join(format!("ouro-v2{}", std::env::consts::EXE_SUFFIX));
        std::fs::write(&ouro, "").unwrap();
        assert_eq!(program.gone(), None);
        std::fs::remove_file(ouro).unwrap();
        assert_eq!(program.gone(), Some(Gone { killed_by: None }));
    }
}
