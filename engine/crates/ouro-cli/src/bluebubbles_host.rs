//! `ouro-v2 bluebubbles host install`, `status`, `repair`, `remove` and `collect`: the launchd job
//! that keeps the BlueBubbles app running on this Mac, which the iMessage sense talks to.
//!
//! The job is the one BlueBubbles makes for itself, word for word, so either can look after it.
//!
//! BlueBubbles sends as the Apple ID of the login it runs in, often a login kept for the agent.
//! Only somebody signed in there can start its job, so for another login these commands leave a
//! request in `/Users/Shared/Ouro` and a copy of this program to carry it out. The person runs one
//! line in that login, and `collect` reads what came of it. Each request names its login, its
//! number and a secret, and lasts five minutes.

// Most of it has nothing to do where there is no Mac.
#![cfg_attr(not(target_os = "macos"), allow(dead_code))]

use crate::ax::{OutcomeBuilder, OutcomeHuman, OutcomeState, TOOL_NAME, next_step};
use crate::memory_cli::finish;
use crate::{ExecResult, Parsed, Usage, failure, flag};
use ouro_core::redact::SecretRedactor;
use serde_json::Value;

pub(crate) const INSTALL: &str = "bluebubbles host install";
pub(crate) const STATUS: &str = "bluebubbles host status";
pub(crate) const REPAIR: &str = "bluebubbles host repair";
pub(crate) const REMOVE: &str = "bluebubbles host remove";
pub(crate) const COLLECT: &str = "bluebubbles host collect";
/// What the copy in `/Users/Shared/Ouro` is run as. A person types it once, as they are told.
pub const HELPER: &str = "bluebubbles-host-request";

struct Problem(&'static str, String, String);

type Done<T> = Result<T, Problem>;

/// What a command says when it worked: its text, its data, and for a request what to do next.
struct Said {
    text: String,
    data: Value,
    asks: Option<(String, String)>,
}

fn word(action: &str) -> &str {
    action.rsplit(' ').next().unwrap_or_default()
}

pub(crate) fn run(p: &Parsed) -> Result<ExecResult, Usage> {
    let action = p.command.as_str();
    let other = ["username", "uid", "home"].map(|name| flag(p, name));
    let given = other.iter().flatten().count();
    if given != 0 && given != 3 {
        return Err(Usage {
            thing: action.into(),
            problem: "another login is named by --username, --uid and --home together".into(),
            fix: "give all three, or none for this login".into(),
            valid: vec![format!(
                "{TOOL_NAME} {action} --username <name> --uid <N> --home <folder>"
            )],
        });
    }
    #[cfg(target_os = "macos")]
    let done = unix::on_this_mac(p, action, other);
    #[cfg(not(target_os = "macos"))]
    let done: Done<Said> = Err(Problem(
        "needs_mac",
        "BlueBubbles runs only on a Mac, and this isn't one".into(),
        "run this on the Mac that has the agent's Messages".into(),
    ));
    let redactor = SecretRedactor::new();
    let said = match done {
        Ok(said) => said,
        Err(Problem(code, problem, fix)) => {
            return Ok(finish(failure(action, code, problem, fix), "", &redactor));
        }
    };
    let mut out = OutcomeBuilder::done(action, said.text.replace('\n', "; "));
    out.postcondition.how = "asked launchd for the job, and read its file".into();
    if let Some((reason, collect)) = said.asks {
        out.state = OutcomeState::NeedsHuman;
        out.postcondition.checked = false;
        out.postcondition.holds = None;
        out.postcondition.how = "nothing is known until the person has run the line".into();
        let step = next_step(collect, "read what came of it");
        out.human = Some(OutcomeHuman {
            reason,
            resume: step.clone(),
        });
        out.next = vec![step];
    }
    out.data = Some(said.data);
    Ok(finish(out, &said.text, &redactor))
}

#[cfg(target_os = "macos")]
pub use unix::helper;

// Its tests make up the Mac, so they run on Linux too.
#[cfg(any(target_os = "macos", all(test, unix)))]
mod unix {
    use super::*;
    use crate::{env_agent_home, user_home_dir};
    use ouro_arc::{format_iso8601_utc, parse_iso8601_utc_ms};
    use ouro_core::{Clock, OsRng, random_hex};
    use ouro_daemon::heart::launchd::{self, Runner};
    use serde_json::json;
    use std::fs;
    use std::io::Write;
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
    use std::path::{Path, PathBuf};
    use std::time::Duration;

    const LABEL: &str = "com.bluebubbles.server";
    const APP: &str = "/Applications/BlueBubbles.app";
    const SHARED: &str = "/Users/Shared/Ouro";
    /// Five minutes: v1 chose it, so a request nobody carried out can't be used later. Carried
    /// over by Ouroboros 1-2; enough to change logins and paste a line, not measured.
    const LASTS_MS: u64 = 300_000;
    /// 30 s: v1 chose it for an app that is busy starting; carried over by Ouroboros 1-2.
    const APP_ANSWERS_WITHIN: Duration = Duration::from_secs(30);

    /// A Mac as one of its logins sees it. Tests make up every part.
    pub(super) struct Mac<'a> {
        pub(super) home: PathBuf,
        pub(super) uid: u32,
        pub(super) app: PathBuf,
        pub(super) shared: PathBuf,
        pub(super) program: PathBuf,
        pub(super) now_ms: u64,
        pub(super) run: Runner<'a>,
        /// What the app's own server says, or why it doesn't.
        pub(super) http: &'a dyn Fn() -> Result<String, String>,
    }

    pub(super) fn plist(app: &Path) -> String {
        format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n<plist version=\"1.0\">\n    <dict>\n        <key>AssociatedBundleIdentifiers</key>\n        <array>\n            <string>com.BlueBubbles.BlueBubbles-Server</string>\n        </array>\n        <key>Label</key>\n        <string>{LABEL}</string>\n        <key>Program</key>\n        <string>{}/Contents/MacOS/BlueBubbles</string>\n        <key>RunAtLoad</key>\n        <true/>\n        <key>KeepAlive</key>\n        <dict>\n\t        <key>SuccessfulExit</key>\n\t        <false/>\n            <key>Crashed</key>\n            <true/>\n\t    </dict>\n    </dict>\n</plist>",
            app.display()
        )
    }

    #[derive(Debug, PartialEq)]
    pub(super) struct State {
        /// `current`, `missing` or `drifted`.
        pub(super) plist: &'static str,
        /// What launchd says of the job when it isn't loaded.
        pub(super) not_loaded: Option<String>,
    }

    impl State {
        pub(super) fn good(&self) -> bool {
            self.plist == "current" && self.not_loaded.is_none()
        }
    }

    fn failed(why: String) -> Problem {
        Problem(
            "bluebubbles_host_failed",
            why,
            format!("clear what it says, then run `{TOOL_NAME} {REPAIR}`"),
        )
    }

    fn io(path: &Path, why: &std::io::Error) -> Problem {
        failed(format!("{}: {why}", path.display()))
    }

    impl Mac<'_> {
        pub(super) fn file(&self) -> PathBuf {
            job_file(&self.home)
        }

        fn domain(&self) -> String {
            format!("gui/{}", self.uid)
        }

        fn target(&self) -> String {
            format!("gui/{}/{LABEL}", self.uid)
        }

        fn launchctl(&self, args: &[&str]) -> Done<()> {
            (self.run)("launchctl", args).map(drop).map_err(failed)
        }

        pub(super) fn state(&self) -> State {
            let plist = match fs::read_to_string(self.file()) {
                Ok(text) if text == plist(&self.app) => "current",
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => "missing",
                _ => "drifted",
            };
            State {
                plist,
                not_loaded: (self.run)("launchctl", &["print", &self.target()]).err(),
            }
        }

        /// Puts the job in and starts it, unless it is as it should be; whether it changed
        /// anything.
        pub(super) fn install(&self) -> Done<bool> {
            if !self.app.is_dir() {
                return Err(Problem(
                    "bluebubbles_missing",
                    format!("the BlueBubbles app isn't at {}", self.app.display()),
                    "install it from https://bluebubbles.app, then run this again".into(),
                ));
            }
            let before = self.state();
            if before.good() {
                return Ok(false);
            }
            let file = self.file();
            if before.plist != "current" {
                let folder = file.parent().unwrap_or(&self.home);
                fs::create_dir_all(folder).map_err(|e| io(folder, &e))?;
                replace(&file, plist(&self.app).as_bytes(), 0o644)?;
            }
            if before.not_loaded.is_none() {
                self.launchctl(&["bootout", &self.target()])?;
            }
            // Off and on again clears a job that launchd remembers as turned off.
            self.launchctl(&["disable", &self.target()])?;
            self.launchctl(&["enable", &self.target()])?;
            self.launchctl(&["bootstrap", &self.domain(), &file.display().to_string()])?;
            let after = self.state();
            if after.good() {
                return Ok(true);
            }
            Err(failed(format!(
                "the job isn't right after all: its file is {}, and launchd {}",
                after.plist,
                after.not_loaded.as_deref().unwrap_or("has it")
            )))
        }

        pub(super) fn remove(&self) -> Done<bool> {
            let before = self.state();
            if before.not_loaded.is_none() {
                self.launchctl(&["disable", &self.target()])?;
                self.launchctl(&["bootout", &self.target()])?;
            }
            if before.plist != "missing" {
                fs::remove_file(self.file()).map_err(|e| io(&self.file(), &e))?;
            }
            Ok(before.not_loaded.is_none() || before.plist != "missing")
        }

        /// Does `action` in this login, and says how the app is afterwards.
        pub(super) fn act(&self, action: &str) -> Done<Said> {
            let changed = match action {
                INSTALL | REPAIR => self.install()?,
                REMOVE => self.remove()?,
                _ => false,
            };
            let state = self.state();
            let program = self.app.join("Contents/MacOS/BlueBubbles");
            let here = self.app.is_dir();
            let running = (self.run)("pgrep", &["-f", &program.display().to_string()]).is_ok();
            let http = (self.http)();
            let (app, process) = (
                if here { "present" } else { "missing" },
                if running { "running" } else { "not-running" },
            );
            let service = if state.not_loaded.is_none() {
                "loaded"
            } else {
                "not-loaded"
            };
            let (well, detail) = match &http {
                Ok(said) => ("healthy", said),
                Err(why) => ("unhealthy", why),
            };
            let mut lines = vec![
                format!("BlueBubbles host {}", word(action)),
                format!("app: {app}"),
                format!("plist: {} ({})", state.plist, self.file().display()),
                format!("service: {service}"),
                format!("process: {process}"),
                format!("HTTP: {well} ({detail})"),
            ];
            if action != REMOVE && !(here && state.good() && running && http.is_ok()) {
                let fix = if !here {
                    "install BlueBubbles from https://bluebubbles.app".to_string()
                } else if state.good() {
                    "the job is right, so give the app a minute, or open it and see what it says"
                        .into()
                } else {
                    format!("run `{TOOL_NAME} {REPAIR}`")
                };
                lines.push(format!("to fix it: {fix}"));
            }
            Ok(Said {
                text: lines.join("\n"),
                data: json!({
                    "action": word(action),
                    "changed": changed,
                    "state": {
                        "app": app,
                        "plist": state.plist,
                        "service": service,
                        "serviceDetail": state.not_loaded,
                        "process": process,
                        "http": {"ok": http.is_ok(), "detail": detail},
                        "plistPath": self.file(),
                        "launchdDomain": self.domain(),
                        "launchAgentLabel": LABEL,
                    },
                }),
                asks: None,
            })
        }

        fn requests(&self) -> PathBuf {
            self.shared.join("bluebubbles-host-requests")
        }

        fn receipts(&self) -> PathBuf {
            self.shared.join("bluebubbles-host-receipts")
        }

        fn attempt(&self, id: &str) -> PathBuf {
            let attempts = self.home.join(".ouro-cli/bluebubbles-host/attempts");
            attempts.join(format!("{id}.json"))
        }

        /// Leaves a request for `login` to do `action`, and says what the person runs there.
        pub(super) fn ask(&self, action: &str, login: &Login) -> Done<Said> {
            let ordinary = |c: char| c.is_ascii_alphanumeric() || "._-".contains(c);
            let first = |c: char| c.is_ascii_alphabetic() || c == '_';
            if !login.name.starts_with(first) || !login.name.chars().all(ordinary) {
                return Err(Problem(
                    "login_invalid",
                    format!("`{}` can't be a login's short name", login.name),
                    "give the name that `id -un` prints in that login".into(),
                ));
            }
            owned(&login.home, login.uid, Kind::Folder).map_err(|why| {
                Problem(
                    "login_invalid",
                    why,
                    "give the number `id -u` prints and the folder `echo ~` prints in that login"
                        .into(),
                )
            })?;
            own_folder(&self.shared, self.uid, 0o755)?;
            own_folder(&self.requests(), self.uid, 0o755)?;
            // Every login may leave its answer here, and only take away its own.
            own_folder(&self.receipts(), self.uid, 0o1777)?;
            let helper = self.shared.join("ouro-bluebubbles-host");
            let program = fs::read(&self.program).map_err(|e| io(&self.program, &e))?;
            if fs::symlink_metadata(&helper).is_ok() {
                owned(&helper, self.uid, Kind::File).map_err(failed)?;
            }
            if fs::read(&helper).ok().as_ref() != Some(&program) {
                replace(&helper, &program, 0o755)?;
            }
            let secret = random_hex(&OsRng, 32);
            let id = format!("{}-{secret}", login.uid);
            let request = json!({
                "schemaVersion": 1,
                "helperVersion": 2,
                "requestId": id,
                "nonce": secret,
                "action": word(action),
                "username": login.name,
                "uid": login.uid,
                "requestedAt": format_iso8601_utc(self.now_ms),
                "expiresAt": format_iso8601_utc(self.now_ms + LASTS_MS),
            });
            let attempt = self.attempt(&id);
            let folder = attempt.parent().unwrap_or(&self.home);
            fs::create_dir_all(folder)
                .and_then(|()| fs::set_permissions(folder, fs::Permissions::from_mode(0o700)))
                .map_err(|e| io(folder, &e))?;
            let kept = json!({"request": request, "targetHomeDir": login.home});
            publish(&attempt, &kept, 0o600).map_err(failed)?;
            let asked = self.requests().join(format!("{id}.json"));
            publish(&asked, &request, 0o444).map_err(|why| {
                let _ = fs::remove_file(&attempt);
                failed(why)
            })?;
            let line = format!(
                "{} {HELPER} {}",
                ouro_core::ouro_cli::program_word(&helper),
                ouro_core::ouro_cli::shell_word(&asked.display().to_string())
            );
            let collect = format!("{TOOL_NAME} {COLLECT} --request-id {id}");
            let reason = format!(
                "only somebody signed in as {} can do this. In Terminal there, within 5 minutes, run: {line}",
                login.name
            );
            Ok(Said {
                text: format!("{reason}\nThen here: {collect}"),
                data: json!({
                    "classification": "human-required",
                    "requestId": id,
                    "requestPath": asked,
                    "helperCommand": line,
                    "collectCommand": collect,
                }),
                asks: Some((reason, collect)),
            })
        }

        /// Carries out the request in `file`, which must be for this login, and leaves the answer.
        pub(super) fn carry_out(&self, file: &Path, user: &str) -> Result<String, String> {
            if file.parent() != Some(&self.requests()) {
                return Err(format!("{} isn't a request", file.display()));
            }
            let request = read_json(file)?;
            let (from, until) = valid(&request)?;
            if request["username"] != user || request["uid"] != self.uid {
                return Err(format!(
                    "this is for the login {}, and you are {user}",
                    request["username"].as_str().unwrap_or_default()
                ));
            }
            if self.now_ms < from || self.now_ms > until {
                return Err("this request has run out, so ask for a new one".into());
            }
            (self.run)("launchctl", &["print", &self.domain()])
                .map_err(|_| format!("{user} has no desktop here: sign in on the Mac's screen"))?;
            let asked = request["action"].as_str().unwrap_or_default();
            let did = match asked {
                "install" | "repair" => self.install().map(drop),
                "remove" => self.remove().map(drop),
                _ => match self.state() {
                    state if state.good() => Ok(()),
                    state => Err(failed(format!(
                        "the job isn't running as it should: its file is {}, and launchd {}",
                        state.plist,
                        state.not_loaded.as_deref().unwrap_or("has it")
                    ))),
                },
            };
            let (result, detail) = match &did {
                Ok(()) => ("verified", format!("{asked} verified")),
                Err(Problem(_, why, _)) => ("failed", why.clone()),
            };
            let mut receipt = request.clone();
            receipt["plistPath"] = json!(self.file());
            receipt["launchAgentLabel"] = LABEL.into();
            receipt["launchdDomain"] = self.domain().into();
            receipt["result"] = result.into();
            receipt["detail"] = detail.clone().into();
            receipt["verifiedAt"] = format_iso8601_utc(self.now_ms).into();
            let id = request["requestId"].as_str().unwrap_or_default();
            let place = self.receipts().join(format!("{id}.json"));
            publish(&place, &receipt, 0o444)?;
            did.map(|()| detail).map_err(|Problem(_, why, _)| why)
        }

        /// What came of the request `id`.
        pub(super) fn collect(&self, id: &str) -> Done<Said> {
            let no = |why: String| {
                Problem(
                    "request_unusable",
                    why,
                    format!(
                        "ask again with `{TOOL_NAME} {STATUS}` and the login's --username, --uid and --home"
                    ),
                )
            };
            let secret = id
                .split_once('-')
                .filter(|(uid, secret)| uid.parse::<u32>().is_ok() && is_secret(secret));
            if secret.is_none() {
                return Err(no(format!("`{id}` can't be a request's id")));
            }
            let attempt = self.attempt(id);
            if !attempt.is_file() {
                return Err(no("no request with that id was made in this login".into()));
            }
            let kept = read_json(&attempt).map_err(no)?;
            let request = &kept["request"];
            let (from, until) = valid(request).map_err(no)?;
            let uid = request["uid"]
                .as_u64()
                .and_then(|uid| u32::try_from(uid).ok());
            let uid = uid.ok_or_else(|| no("the request names no login".into()))?;
            owned(&self.shared, self.uid, Kind::Folder).map_err(no)?;
            owned(&self.receipts(), self.uid, Kind::Folder).map_err(no)?;
            let place = self.receipts().join(format!("{id}.json"));
            if fs::symlink_metadata(&place).is_err() {
                return Err(Problem(
                    "request_not_done",
                    "nobody has run the line in the other login yet".into(),
                    "run it there, then this again, or ask for a new one after 5 minutes".into(),
                ));
            }
            // Any login can write beside it, so only the one that was asked is believed.
            owned(&place, uid, Kind::File).map_err(no)?;
            let receipt = read_json(&place).map_err(no)?;
            let same = request.as_object().is_some_and(|asked| {
                !asked.is_empty() && asked.iter().all(|(key, value)| receipt[key] == *value)
            });
            let home = PathBuf::from(kept["targetHomeDir"].as_str().unwrap_or_default());
            let at = time(&receipt, "verifiedAt").map_err(no)?;
            let result = receipt["result"].as_str().unwrap_or_default();
            if !same
                || receipt["plistPath"] != json!(job_file(&home))
                || receipt["launchdDomain"] != format!("gui/{uid}")
                || !(from..=until).contains(&at)
                || !matches!(result, "verified" | "failed")
            {
                return Err(no("the answer there doesn't belong to this request".into()));
            }
            let when = receipt["verifiedAt"].as_str().unwrap_or_default();
            let now = "How it is now takes a new request.";
            let text = if result == "verified" {
                format!("launchd had it right at {when}. {now}")
            } else {
                let why = receipt["detail"].as_str().unwrap_or_default();
                format!("it failed in the other login at {when}: {why}. {now}")
            };
            Ok(Said {
                text: text.clone(),
                data: json!({"requestId": id, "status": "collected", "detail": text, "receipt": receipt}),
                asks: None,
            })
        }
    }

    fn job_file(home: &Path) -> PathBuf {
        home.join(format!("Library/LaunchAgents/{LABEL}.plist"))
    }

    /// A login on this Mac other than the one these commands run in.
    pub(super) struct Login {
        pub(super) name: String,
        pub(super) uid: u32,
        pub(super) home: PathBuf,
    }

    fn is_secret(text: &str) -> bool {
        text.len() == 64 && text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    }

    fn time(of: &Value, key: &str) -> Result<u64, String> {
        let text = of[key].as_str().unwrap_or_default();
        parse_iso8601_utc_ms(text).map_err(|_| format!("the request's `{key}` isn't a time"))
    }

    /// Checks what every request must be, and says from when until when it can be used.
    fn valid(request: &Value) -> Result<(u64, u64), String> {
        let text = |key: &str| request[key].as_str().unwrap_or_default();
        let known = ["install", "status", "repair", "remove"].contains(&text("action"));
        // Logins of people start at 500 on a Mac. The ones below are the system's.
        let person = request["uid"].as_u64().is_some_and(|uid| uid >= 500);
        let named = format!("{}-{}", request["uid"], text("nonce")) == text("requestId");
        if request["schemaVersion"] != 1
            || request["helperVersion"] != 2
            || !known
            || !person
            || !named
            || !is_secret(text("nonce"))
        {
            return Err(format!(
                "this isn't a request this {TOOL_NAME} knows, so ask for a new one"
            ));
        }
        let (from, until) = (time(request, "requestedAt")?, time(request, "expiresAt")?);
        if until < from || until - from > LASTS_MS {
            return Err("the request lasts longer than one may".into());
        }
        Ok((from, until))
    }

    fn read_json(file: &Path) -> Result<Value, String> {
        let text = fs::read(file).map_err(|e| format!("{}: {e}", file.display()))?;
        serde_json::from_slice(&text).map_err(|e| format!("{} isn't valid: {e}", file.display()))
    }

    #[derive(Clone, Copy, PartialEq)]
    enum Kind {
        Folder,
        File,
    }

    /// Whether `path` is what it should be, in the place itself and not through a link, and
    /// belongs to login `uid`.
    fn owned(path: &Path, uid: u32, kind: Kind) -> Result<(), String> {
        let at = path.display();
        let is = fs::symlink_metadata(path).map_err(|e| format!("{at}: {e}"))?;
        let right = match kind {
            Kind::Folder => is.is_dir(),
            Kind::File => is.is_file(),
        };
        if !right {
            let what = if kind == Kind::Folder {
                "folder"
            } else {
                "file"
            };
            return Err(format!("{at} isn't an ordinary {what}"));
        }
        if is.uid() != uid {
            return Err(format!("{at} belongs to login {}, not {uid}", is.uid()));
        }
        Ok(())
    }

    fn own_folder(path: &Path, uid: u32, mode: u32) -> Done<()> {
        if fs::symlink_metadata(path).is_err() {
            fs::create_dir_all(path).map_err(|e| io(path, &e))?;
        }
        owned(path, uid, Kind::Folder).map_err(failed)?;
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).map_err(|e| io(path, &e))
    }

    fn replace(path: &Path, text: &[u8], mode: u32) -> Done<()> {
        let folder = path.parent().unwrap_or(Path::new("."));
        let write = || -> std::io::Result<()> {
            let mut new = tempfile::NamedTempFile::new_in(folder)?;
            new.write_all(text)?;
            new.as_file()
                .set_permissions(fs::Permissions::from_mode(mode))?;
            new.persist(path).map_err(|e| e.error)?;
            Ok(())
        };
        write().map_err(|e| io(path, &e))
    }

    /// Writes `value` to a file that isn't there yet, whole or not at all.
    fn publish(path: &Path, value: &Value, mode: u32) -> Result<(), String> {
        let new = path.with_extension(format!("{}.tmp", random_hex(&OsRng, 8)));
        let write = || -> std::io::Result<()> {
            let mut file = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(mode)
                .open(&new)?;
            file.write_all(format!("{value:#}\n").as_bytes())?;
            file.set_permissions(fs::Permissions::from_mode(mode))?;
            fs::hard_link(&new, path)
        };
        let wrote = write();
        let _ = fs::remove_file(&new);
        wrote.map_err(|e| format!("{}: {e}", path.display()))
    }

    /// Refuses a login that no agent here says its iMessage comes from: BlueBubbles sends as
    /// whoever is signed in to Messages there.
    pub(super) fn declared(bundles: &[PathBuf], user: &str) -> Done<()> {
        let mut hosts = Vec::new();
        for bundle in bundles {
            let agent = fs::read_to_string(bundle.join("agent.json")).unwrap_or_default();
            let agent: Value = serde_json::from_str(&agent).unwrap_or_default();
            // `bluebubbles` is v1's name for the sense, and keeps its settings on ouro-v2.
            let senses = ["imessage", "bluebubbles"].map(|name| &agent["senses"][name]);
            if !senses.iter().any(|s| s["enabled"] == true || **s == true) {
                continue;
            }
            let host = senses.iter().find_map(|s| s["hostUsername"].as_str());
            let name = ouro_core::ouro_cli::agent_word(bundle);
            hosts.extend(host.map(|host| (name, host.trim().to_string())));
        }
        if hosts.iter().any(|(_, host)| host == user) {
            return Ok(());
        }
        let says: Vec<String> = hosts.iter().map(|(a, h)| format!("{a} says {h}")).collect();
        let says = if says.is_empty() {
            "none names one".into()
        } else {
            says.join(", ")
        };
        Err(Problem(
            "not_imessage_host",
            format!(
                "no agent here says its iMessage comes from the login {user} ({says}), so nothing was changed"
            ),
            format!(
                "a person decides this, because it chooses whose Apple ID the agent writes as: when it is {user}, they set `hostUsername` to \"{user}\" under `senses.imessage` in agent.json"
            ),
        ))
    }

    fn bundles() -> Vec<PathBuf> {
        let folders = crate::agent_folders(env_agent_home().as_deref(), user_home_dir().as_deref());
        let all = folders
            .iter()
            .filter_map(|folder| fs::read_dir(folder).ok());
        all.flatten()
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| path.extension().is_some_and(|e| e == "ouro"))
            .collect()
    }

    fn app_answers() -> Result<String, String> {
        let agent = ureq::AgentBuilder::new()
            .timeout(APP_ANSWERS_WITHIN)
            .build();
        match agent.get("http://127.0.0.1:1234/").call() {
            // Any answer shows the app is up. Without its password it may well be a refusal.
            Ok(said) => Ok(format!("answered with {}", said.status())),
            Err(ureq::Error::Status(code, _)) => Ok(format!("answered with {code}")),
            Err(e) => Err(e.to_string()),
        }
    }

    /// This Mac, and the login's short name.
    fn this() -> Done<(Mac<'static>, String)> {
        let id = |what: &str| {
            launchd::system("id", &[what])
                .map(|said| said.trim().to_string())
                .map_err(failed)
        };
        let uid = id("-u")?
            .parse()
            .map_err(|_| failed("`id -u` gave no number".into()))?;
        let home = user_home_dir().ok_or_else(|| {
            Problem(
                "no_home",
                "this login's home folder can't be found".into(),
                "set HOME and run this again".into(),
            )
        })?;
        let mac = Mac {
            home,
            uid,
            app: APP.into(),
            shared: SHARED.into(),
            program: std::env::current_exe().map_err(|e| failed(e.to_string()))?,
            now_ms: ouro_core::SystemClock.now_ms(),
            run: &launchd::system,
            http: &app_answers,
        };
        Ok((mac, id("-un")?))
    }

    pub(super) fn on_this_mac(p: &Parsed, action: &str, other: [Option<&str>; 3]) -> Done<Said> {
        let (mac, user) = this()?;
        if action == COLLECT {
            return mac.collect(flag(p, "request-id").unwrap_or_default());
        }
        let login = match other {
            [Some(name), Some(uid), Some(home)] => Some(Login {
                name: name.into(),
                // The parser held it to a range.
                uid: uid.parse().unwrap_or_default(),
                home: home.into(),
            }),
            _ => None,
        };
        if matches!(action, INSTALL | REPAIR) {
            declared(&bundles(), login.as_ref().map_or(&user, |l| &l.name))?;
        }
        match login {
            Some(login) => mac.ask(action, &login),
            None => mac.act(action),
        }
    }

    /// Carries out one request in the login it is for; how the process ends.
    pub fn helper(args: &[String]) -> i32 {
        let did = match args {
            [file] => this()
                .map_err(|Problem(_, why, _)| why)
                .and_then(|(mac, user)| mac.carry_out(Path::new(file), &user)),
            _ => Err(format!(
                "`{TOOL_NAME} {STATUS}` for another login says how to run this"
            )),
        };
        match did {
            Ok(detail) => {
                crate::printing::print(std::io::stdout(), &format!("Done: {detail}.\n"));
                0
            }
            Err(why) => {
                crate::printing::say_err!("{why}");
                1
            }
        }
    }
}

#[cfg(all(test, unix))]
#[path = "bluebubbles_host_tests.rs"]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests;
