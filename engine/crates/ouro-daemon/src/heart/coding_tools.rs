//! Coding tools that can do a handed-off job ([`crate::heart::hand_off`]): each is four commands
//! under `codingTools` in `agent.json`, so the engine knows none of them by name.
//!
//! The commands run in the job's folder with the daemon's own rights, which is why only a Family
//! turn may use one. `start`, `say` and `stop` run in the tool call that wants them,
//! so whoever made it hears at once when one fails. `status` runs from the scan, on a thread of
//! its own.

use crate::Daemon;
use crate::heart::hand_off;
use crate::heart::monitors::scanning;
use ouro_core::CancelToken;
use ouro_core::redact::SecretRedactor;
use ouro_hands::JobManager;
use ouro_hands::jobs::JobError;
use ouro_mind::bundle::CodingTool;
use ouro_sandbox::SandboxError;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

/// How often a job's `status` command runs.
/// 10 s: Copilot (building #4106) 12-27, soon enough for work that takes minutes; guess, not measured
const LOOK_EVERY_MS: u64 = 10_000;

/// The most of a command's own words an error carries.
/// 1,500: Copilot (building #4106) 12-27, the same as a watch's tail; guess, not measured
const SAID_CHARS: usize = 1_500;

/// The coding tool that does a job.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct Run {
    pub name: String,
    pub cwd: PathBuf,
    /// What `start` printed, or the job's id when it printed nothing; `None` until it has ended.
    pub handle: Option<String>,
    /// What `status` last printed. The job has moved when it prints something else.
    pub shown: String,
    /// The last thing it wrote, as `status` showed it.
    pub text: String,
    /// The question or result it showed last, so one that is still shown isn't taken for new.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reply: Option<Value>,
    /// How many things it has been told since it started.
    pub told: u32,
    /// A result nobody had heard when it was told more, until that is known to have come back.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unheard: Option<String>,
    /// Its job is over and `stop` has still to run. The scan runs it if a restart got in between.
    pub to_stop: bool,
    /// `start` was cut off, so it may run under a name nobody knows.
    pub cut_off: bool,
    /// Until when a `start` or `say` that hasn't come back may still be at work, since it can
    /// outlive the daemon; 0 once it has.
    pub busy_until_ms: u64,
}

/// See [`Run::busy_until_ms`]. Twice what a command gets, so it is surely over by then.
pub(crate) fn busy_until(now_ms: u64) -> u64 {
    now_ms + 2 * ouro_sandbox::Limits::default().timeout_ms
}

/// One of the four commands, with the text it gets.
#[derive(Clone, Copy)]
pub(crate) enum Do<'a> {
    Start(&'a str),
    Status,
    Say(&'a str),
    Stop,
}

/// Why a command didn't do what it is for.
#[derive(Debug)]
pub(crate) struct Failed {
    pub why: String,
    /// It was cut off, so it may have done it all the same.
    pub cut_off: bool,
}

/// Runs the commands of the coding tools set up in one bundle.
#[derive(Clone)]
pub(crate) struct Tools {
    pub root: PathBuf,
    pub jobs: Arc<JobManager>,
    pub redactor: Arc<SecretRedactor>,
}

impl Tools {
    pub(super) fn find(&self, name: &str) -> Result<CodingTool, String> {
        CodingTool::find(&self.root, name)
    }

    /// What the command printed, once it has succeeded.
    pub(super) fn run(
        &self,
        id: &str,
        run: &Run,
        what: Do<'_>,
        cancel: &CancelToken,
    ) -> Result<String, Failed> {
        let no = |why: String| Failed {
            why,
            cut_off: false,
        };
        let tool = self.find(&run.name).map_err(no)?;
        let (which, command, text) = match what {
            Do::Start(text) => ("start", &tool.start, Some(text)),
            Do::Status => ("status", &tool.status, None),
            Do::Say(text) => ("say", &tool.say, Some(text)),
            Do::Stop => ("stop", &tool.stop, None),
        };
        let mut env = vec![("OURO_JOB".to_string(), id.to_string())];
        let handle = match what {
            // `start` was cut off before it could name it.
            Do::Stop => Some(run.handle.clone().unwrap_or_else(|| id.into())),
            _ => run.handle.clone(),
        };
        env.extend(handle.map(|h| ("OURO_HANDLE".into(), h)));
        env.extend(text.map(|t| ("OURO_TEXT".into(), t.to_string())));
        let failed = |why: String| format!("`{which}` of coding tool `{}` failed: {why}", run.name);
        let session = format!("scheduled:{id}");
        let out = self
            .jobs
            .run_as_owner(command, &run.cwd, &session, env, cancel)
            .map_err(|e| Failed {
                cut_off: matches!(
                    e,
                    JobError::Io(_) | JobError::Sandbox(SandboxError::Cleanup(_))
                ),
                why: failed(e.to_string()),
            })?;
        if out.stdout_truncated || out.stderr_truncated {
            return Err(Failed {
                why: failed(
                    "its output was cut off at the capture limit; keep command output short \
                             and put the full result in a file. It may have completed all the same"
                        .into(),
                ),
                cut_off: true,
            });
        }
        if out.exit_code == Some(0) && !out.timed_out && !out.cancelled {
            return Ok(out.stdout);
        }
        // A shell gives 128 plus the signal for what a signal ended.
        let killed = out.exit_code.is_none_or(|code| (129..=192).contains(&code));
        let how = match out.exit_code {
            _ if out.timed_out => "it ran out of time".to_string(),
            _ if out.cancelled => "it was cancelled".into(),
            Some(code) if !killed => format!("exit {code}"),
            _ => "it was killed".into(),
        };
        let said = [out.stderr.trim(), out.stdout.trim()];
        let said = said.into_iter().find(|s| !s.is_empty());
        let why = failed(match said {
            Some(said) => format!("{how}: {}", tail(said, &self.redactor)),
            None => format!("{how}, and it printed nothing"),
        });
        Err(Failed {
            why,
            cut_off: out.timed_out || out.cancelled || killed,
        })
    }

    /// What `status` shows of job `id`, without secrets, or why it can't be read.
    pub(super) fn status(
        &self,
        id: &str,
        run: &Run,
        redactor: &SecretRedactor,
        cancel: &CancelToken,
    ) -> Result<Status, String> {
        let printed = self.run(id, run, Do::Status, cancel);
        printed
            .map_err(|failed| failed.why)
            .and_then(|printed| Status::read(&printed, redactor))
            .map_err(|why| redactor.redact(&why))
    }
}

/// The end of `text`, which is where a command says what went wrong.
///
/// Secrets are hidden before it is cut, since half of one isn't known for one, and it isn't cut
/// inside a link, which would lose the part that shows what its key is. JSON may write a link's `/`
/// as `\/`, which would hide that it is a link.
fn tail(text: &str, redactor: &SecretRedactor) -> String {
    let text = redactor.redact(&text.replace("\\/", "/"));
    let from = |text: &str| {
        let mut chars = text.char_indices().rev();
        chars.nth(SAID_CHARS).map(|(at, _)| at)
    };
    let Some(at) = from(&text) else {
        return text;
    };
    let ends_link = |c: char| c.is_whitespace() || "\"'<>`\\|()".contains(c);
    if let Some((_, rest)) = text[at..].split_once(ends_link) {
        return rest.into();
    }
    let text = ouro_core::redact::hide_link_keys(&text);
    text[from(&text).unwrap_or(0)..].into()
}

/// What `status` prints, as JSON.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub(crate) struct Status {
    pub state: State,
    /// The question, the result, or the last thing it wrote.
    #[serde(default)]
    pub text: String,
    /// Why it stopped before it was done.
    #[serde(default)]
    pub why: Option<String>,
    /// Which of its turns this is, when the tool can tell.
    #[serde(default)]
    pub turn: Option<Value>,
    /// All that was printed.
    #[serde(skip)]
    pub printed: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum State {
    Working,
    Asking,
    Stopped,
}

impl Status {
    /// Secrets are hidden once it is parsed, since JSON may spell them another way.
    fn read(printed: &str, redactor: &SecretRedactor) -> Result<Self, String> {
        let read = serde_json::from_str(printed.trim()).and_then(|all: Value| {
            let all = redactor.redact_value(&all);
            let mut status: Self = serde_json::from_value(all.clone())?;
            status.why = status.why.filter(|why| !why.trim().is_empty());
            status.printed = all.to_string();
            Ok(status)
        });
        read.map_err(|e| {
            format!(
                "`status` must print {{\"state\": \"working\", \"asking\" or \"stopped\", \"text\": \
                 \"...\"}} ({e}), and printed: {}",
                tail(printed.trim(), redactor)
            )
        })
    }

    /// What tells this question or result from another. Without `turn`, the same words are the
    /// same reply.
    pub(super) fn reply(&self) -> Value {
        match &self.turn {
            Some(turn) => json!([self.state, turn]),
            None => json!([self.state, self.text, self.why]),
        }
    }
}

/// When a job's `status` was last run in this process.
struct Look {
    busy: bool,
    at_ms: u64,
    /// The first time, since the job may have moved unseen while the daemon was off.
    since_ms: u64,
}

static LOOKS: Mutex<Option<HashMap<String, Look>>> = Mutex::new(None);

fn looks<T>(with: impl FnOnce(&mut HashMap<String, Look>) -> T) -> T {
    let mut looks = LOOKS.lock().unwrap_or_else(PoisonError::into_inner);
    with(looks.get_or_insert_default())
}

/// The jobs whose `start`, `say` or `stop` runs in this process, once for each command.
static HELD: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// Keeps the scan off a job while a command of it runs, since what `status` shows meanwhile may be
/// from before that.
pub(crate) struct Held {
    id: String,
    /// Another command of it was running already.
    pub was_held: bool,
}

pub(crate) fn hold(id: &str) -> Held {
    let mut held = HELD.lock().unwrap_or_else(PoisonError::into_inner);
    let was_held = held.iter().any(|h| h == id);
    held.push(id.into());
    Held {
        id: id.into(),
        was_held,
    }
}

pub(crate) fn is_held(id: &str) -> bool {
    let held = HELD.lock().unwrap_or_else(PoisonError::into_inner);
    held.iter().any(|h| h == id)
}

impl Drop for Held {
    fn drop(&mut self) {
        let mut held = HELD.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(at) = held.iter().position(|h| *h == self.id) {
            held.swap_remove(at);
        }
    }
}

/// Runs `status`, or the `stop` that is still to run, for each of `jobs` whose time it is, each on
/// its own thread, so a slow one holds nothing up.
pub(crate) fn look(
    daemon: &Daemon,
    tools: &Tools,
    jobs: Vec<(String, Run)>,
    now_ms: u64,
    quiet_after_ms: u64,
) {
    for (id, run) in jobs {
        if is_held(&id) {
            continue;
        }
        let since_ms = looks(|looks| {
            let look = looks.entry(id.clone()).or_insert(Look {
                busy: false,
                at_ms: 0,
                since_ms: now_ms,
            });
            if look.busy || now_ms.saturating_sub(look.at_ms) < LOOK_EVERY_MS {
                return None;
            }
            (look.busy, look.at_ms) = (true, now_ms);
            Some(look.since_ms)
        });
        let Some(since_ms) = since_ms else { continue };
        let (tools, redactor) = (tools.clone(), daemon.redactor());
        std::thread::spawn(move || {
            let (store, cancel) = (tools.jobs.store(), CancelToken::new());
            let goes_on = if run.to_stop {
                let stopped = tools.run(&id, &run, Do::Stop, &cancel);
                let _scanning = scanning();
                match stopped {
                    Ok(_) => hand_off::stopped(store, &id, now_ms),
                    Err(_) => Ok(true),
                }
            } else {
                let found = tools.status(&id, &run, &redactor, &cancel);
                let _scanning = scanning();
                hand_off::looked(store, &id, &run, found, now_ms, since_ms, quiet_after_ms)
            };
            looks(|looks| match goes_on {
                Ok(false) => {
                    looks.remove(&id);
                }
                // One that couldn't be saved is read again.
                Ok(true) | Err(_) => {
                    if let Some(look) = looks.get_mut(&id) {
                        look.busy = false;
                    }
                }
            });
        });
    }
}

/// The names of the coding tools set up in the bundle at `root`.
pub(crate) fn names(root: Option<&Path>) -> Vec<String> {
    root.map(CodingTool::names).unwrap_or_default()
}
