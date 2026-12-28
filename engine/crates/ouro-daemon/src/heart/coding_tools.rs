//! Coding tools that can do a handed-off job ([`crate::heart::hand_off`]): each is four commands
//! under `codingTools` in `agent.json`, so the engine knows none of them by name.
//!
//! The commands run in the job's folder as the owner's own terminal would run them, which is why
//! only a Family turn may use one. `start`, `say` and `stop` run in the tool call that wants them,
//! so whoever made it hears at once when one fails. `status` runs from the scan, on a thread of
//! its own.

use crate::Daemon;
use crate::heart::hand_off;
use crate::heart::monitors::scanning;
use ouro_core::CancelToken;
use ouro_hands::JobManager;
use ouro_mind::bundle::CodingTool;
use serde::{Deserialize, Serialize};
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
    /// What `start` printed; `None` until it has.
    pub handle: Option<String>,
    /// What `status` last printed. The job has moved when it prints something else.
    pub shown: String,
    /// How many things it has been told since it started.
    pub told: u32,
}

/// One of the four commands, with the text it gets.
#[derive(Clone, Copy)]
pub(crate) enum Do<'a> {
    Start(&'a str),
    Status,
    Say(&'a str),
    Stop,
}

/// Runs the commands of the coding tools set up in one bundle.
#[derive(Clone)]
pub(crate) struct Tools {
    pub root: PathBuf,
    pub jobs: Arc<JobManager>,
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
    ) -> Result<String, String> {
        let tool = self.find(&run.name)?;
        let (which, command, text) = match what {
            Do::Start(text) => ("start", &tool.start, Some(text)),
            Do::Status => ("status", &tool.status, None),
            Do::Say(text) => ("say", &tool.say, Some(text)),
            Do::Stop => ("stop", &tool.stop, None),
        };
        let mut env = vec![("OURO_JOB".to_string(), id.to_string())];
        env.extend(run.handle.clone().map(|h| ("OURO_HANDLE".into(), h)));
        env.extend(text.map(|t| ("OURO_TEXT".into(), t.to_string())));
        let failed = |why: String| format!("`{which}` of coding tool `{}` failed: {why}", run.name);
        let session = format!("scheduled:{id}");
        let out = self
            .jobs
            .run_as_owner(command, &run.cwd, &session, env, cancel)
            .map_err(|e| failed(e.to_string()))?;
        if out.exit_code == Some(0) && !out.timed_out && !out.cancelled {
            return Ok(out.stdout);
        }
        let how = match out.exit_code {
            _ if out.timed_out => "it ran out of time".to_string(),
            _ if out.cancelled => "it was cancelled".into(),
            Some(code) => format!("exit {code}"),
            None => "it was killed".into(),
        };
        let said = [out.stderr.trim(), out.stdout.trim()];
        let said = said.into_iter().find(|s| !s.is_empty());
        Err(failed(match said {
            Some(said) => format!("{how}: {}", tail(said)),
            None => format!("{how}, and it printed nothing"),
        }))
    }
}

/// The end of `text`, which is where a command says what went wrong.
fn tail(text: &str) -> &str {
    let from = text.char_indices().rev().nth(SAID_CHARS - 1);
    &text[from.map_or(0, |(at, _)| at)..]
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
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum State {
    Working,
    Asking,
    Stopped,
}

impl Status {
    pub(super) fn read(printed: &str) -> Result<Self, String> {
        serde_json::from_str(printed.trim()).map_err(|e| {
            format!(
                "`status` must print {{\"state\": \"working\", \"asking\" or \"stopped\", \"text\": \
                 \"...\"}} ({e}), and printed: {}",
                tail(printed.trim())
            )
        })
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

/// Runs `status` for each of `jobs` whose time it is, each on its own thread, so a slow one holds
/// nothing up.
pub(crate) fn look(
    daemon: &Daemon,
    tools: &Tools,
    jobs: Vec<(String, Run)>,
    now_ms: u64,
    quiet_after_ms: u64,
) {
    for (id, run) in jobs {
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
            let printed = tools.run(&id, &run, Do::Status, &CancelToken::new());
            let found = printed.and_then(|p| {
                let printed = redactor.redact(p.trim());
                Status::read(&printed).map(|status| (printed, status))
            });
            let found = found.map_err(|why| redactor.redact(&why));
            let goes_on = {
                let _scanning = scanning();
                let store = tools.jobs.store();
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
