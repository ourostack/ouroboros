//! The fleet's `infra` lines: the services the agents depend on, from `fleet.json`'s `infra`
//! list, checked in the same run as the agents (`ouro-v2 doctor --all`) so they share one page
//! and `--tell` covers them too. Each entry is one of three kinds, named by its key:
//!
//! ```json
//! {"infra": [
//!   {"name": "vault", "url": "https://vault.example/alive", "fix": "..."},
//!   {"name": "mail-mx", "github_run": "owner/repo/probe.yml", "max_hours": 3, "fix": "..."},
//!   {"name": "vault-backup", "dir": "~/backups", "newest": "vault-pg-*.dump", "max_hours": 26}
//! ]}
//! ```
//!
//! `url` must answer 200 (three tries, 5 s apart); `github_run` is the newest completed run of
//! that workflow on `main`, read with `gh`, which must have succeeded; `dir` holds a non-empty file
//! matching `newest` (one `*`). That run or file must be under `max_hours` old (default 26). `fix` is
//! what the red line tells the reader to do; `actor` defaults to `agent-runnable`. When GitHub can't
//! be asked about a run, the line says that instead, since it knows nothing of the service. A run
//! already told as failed or too old stays red then.

use crate::doctor_build::{Github, NoAnswer};
use crate::doctor_report::Line;
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::Path;
use std::time::{Duration, SystemTime};

/// Between what a red line said and why it couldn't be checked again.
const SINCE: &str = "; since then ";

/// One `infra` entry's line. `told` is [`crate::doctor_tell::infra_told`].
pub(crate) fn check(
    entry: &Value,
    home: Option<&Path>,
    github: Github,
    told: &BTreeMap<String, String>,
) -> Line {
    let name = entry["name"].as_str().unwrap_or("infra");
    let max_hours = entry["max_hours"].as_f64().unwrap_or(26.0);
    let (mut as_of_ms, mut problem_before) = (None, None);
    let verdict = if let Some(url) = entry["url"].as_str() {
        url_answers(url, 3, Duration::from_secs(5))
    } else if let Some(run) = entry["github_run"].as_str() {
        match newest_run(run, github) {
            Ok(run) => {
                as_of_ms = run.ended_ms;
                run.verdict(max_hours, SystemTime::now())
            }
            Err(no) => {
                let line = unasked(name, run, &no);
                let workflow = run.rsplit('/').next().unwrap_or(run);
                let failed = format!("{name}: the newest {workflow} run ");
                let mut before = told.iter().filter(|(k, _)| k.starts_with(&failed));
                let Some((problem, says)) = before.next().filter(|_| line.ok) else {
                    return line;
                };
                let bare = |s: &str| s.replacen(&format!("{name}: "), "", 1);
                problem_before = Some(bare(problem));
                let says = bare(says.split(SINCE).next().unwrap_or(says));
                Err(format!("{says}{SINCE}{}", line.says))
            }
        }
    } else if let Some(dir) = entry["dir"].as_str() {
        let dir = ouro_mind::expand_tilde(dir, home).unwrap_or_else(|| dir.into());
        newest_file(
            &dir,
            entry["newest"].as_str().unwrap_or("*"),
            max_hours,
            SystemTime::now(),
        )
    } else {
        Err("this entry has no `url`, `github_run` or `dir` to check".into())
    };
    match verdict {
        Ok(says) => Line {
            area: name.into(),
            ok: true,
            says,
            as_of_ms,
            ..Line::default()
        },
        Err(says) => Line {
            area: name.into(),
            ok: false,
            says,
            fix: Some(
                entry["fix"]
                    .as_str()
                    .unwrap_or("find why and fix it; the fleet.json entry names what is checked")
                    .into(),
            ),
            actor: Some(entry["actor"].as_str().unwrap_or("agent-runnable").into()),
            problem: problem_before,
            ..Line::default()
        },
    }
}

/// `url` answers 200 within `tries`, `gap` apart.
fn url_answers(url: &str, tries: u32, gap: Duration) -> Result<String, String> {
    let agent = ureq::AgentBuilder::new()
        .timeout(Duration::from_secs(15))
        .build();
    let mut last = String::new();
    for i in 0..tries {
        if i > 0 {
            std::thread::sleep(gap);
        }
        match agent.get(url).call() {
            Ok(r) if r.status() == 200 => return Ok(format!("{url} answers 200")),
            Ok(r) => last = r.status().to_string(),
            Err(ureq::Error::Status(s, _)) => last = s.to_string(),
            Err(_) => last = "nothing".into(),
        }
    }
    Err(format!("{url} answered {last}, {tries} tries"))
}

/// What an entry's line says when its workflow run couldn't be read, which blames no service. Only
/// what won't clear by itself is red, with its own fix.
fn unasked(name: &str, spec: &str, no: &NoAnswer) -> Line {
    let later = matches!(no, NoAnswer::NotNow(_));
    let next = if later {
        "; the next run asks again"
    } else {
        ""
    };
    Line {
        area: name.into(),
        ok: later,
        unread: true,
        says: format!("couldn't check: GitHub gave no run of {spec} ({}){next}", no.why()),
        fix: (!later).then(|| {
            format!("make `gh api` able to read {spec} on this machine, or correct `github_run` in ~/.ouro-cli/fleet.json")
        }),
        actor: (!later).then(|| "agent-runnable".into()),
        ..Line::default()
    }
}

/// A completed workflow run.
#[derive(Debug)]
struct Run {
    workflow: String,
    conclusion: String,
    at: String,
    at_ms: u64,
    ended_ms: Option<u64>,
    url: String,
}

/// The newest completed run of `owner/repo/workflow.yml` on `main`.
fn newest_run(spec: &str, github: Github) -> Result<Run, NoAnswer> {
    let missing = |why: &str| NoAnswer::Missing(why.into());
    let (repo, workflow) = spec
        .rsplit_once('/')
        .ok_or_else(|| missing("it isn't owner/repo/workflow.yml"))?;
    let said = github(
        &format!(
            "repos/{repo}/actions/workflows/{workflow}/runs?branch=main&status=completed&per_page=1"
        ),
        ".workflow_runs[0] // {}",
    )?;
    let run: Value = serde_json::from_str(&said)
        .map_err(|_| NoAnswer::NotNow("its answer wasn't a workflow run".into()))?;
    let text = |key: &str| run[key].as_str().unwrap_or_default().to_string();
    let ms = |key: &str| ouro_arc::parse_iso8601_utc_ms(&text(key)).ok();
    Ok(Run {
        workflow: workflow.into(),
        conclusion: text("conclusion"),
        at: text("created_at"),
        at_ms: ms("created_at").ok_or_else(|| missing("no completed run on main"))?,
        ended_ms: ms("updated_at"),
        url: text("html_url"),
    })
}

impl Run {
    /// It succeeded, and lately.
    fn verdict(&self, max_hours: f64, now: SystemTime) -> Result<String, String> {
        // These words are the red line's identity to `--tell`, so changing them tells it again.
        let says = format!("the newest {} run ({})", self.workflow, self.at);
        if self.conclusion != "success" {
            return Err(format!("{says} {}: {}", self.conclusion, self.url));
        }
        let age_ms = crate::doctor_tell::ms(now).saturating_sub(self.at_ms);
        let hours = Duration::from_millis(age_ms).as_secs_f64() / 3600.0;
        if hours < max_hours {
            Ok(format!("{says} succeeded"))
        } else {
            Err(format!(
                "{says} succeeded, but is {hours:.1} h old; it should be under {max_hours} h old"
            ))
        }
    }
}

/// The newest file in `dir` matching `pattern` (one `*`) is non-empty and under `max_hours` old.
fn newest_file(
    dir: &Path,
    pattern: &str,
    max_hours: f64,
    now: SystemTime,
) -> Result<String, String> {
    let (pre, post) = pattern.split_once('*').unwrap_or((pattern, ""));
    let newest = std::fs::read_dir(dir)
        .map_err(|e| format!("can't read {}: {e}", dir.display()))?
        .filter_map(Result::ok)
        .filter(|e| {
            let n = e.file_name().to_string_lossy().into_owned();
            n.len() >= pre.len() + post.len() && n.starts_with(pre) && n.ends_with(post)
        })
        .filter_map(|e| Some((e.file_name(), e.metadata().ok()?)))
        .filter_map(|(n, m)| Some((n, m.len(), m.modified().ok()?)))
        .max_by_key(|(_, _, at)| *at)
        .ok_or_else(|| format!("no {pattern} in {}", dir.display()))?;
    let (name, size, at) = newest;
    let hours = now.duration_since(at).unwrap_or_default().as_secs_f64() / 3600.0;
    let says = format!(
        "the newest, {}, is {size} bytes and {hours:.1} h old",
        name.to_string_lossy()
    );
    if size > 0 && hours < max_hours {
        Ok(says)
    } else {
        Err(format!(
            "{says}; it should be non-empty and under {max_hours} h old"
        ))
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn the_newest_matching_file_must_be_fresh_and_non_empty() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        assert_eq!(
            newest_file(d, "vault-pg-*.dump", 26.0, SystemTime::now()),
            Err(format!("no vault-pg-*.dump in {}", d.display()))
        );
        std::fs::write(d.join("vault-pg-1.dump"), "x").unwrap();
        std::fs::write(d.join("other.txt"), "").unwrap();
        let now = SystemTime::now() + Duration::from_secs(3600);
        assert!(
            newest_file(d, "vault-pg-*.dump", 26.0, now)
                .unwrap()
                .starts_with("the newest, vault-pg-1.dump, is 1 bytes and 1.0 h old")
        );
        let late = SystemTime::now() + Duration::from_secs(30 * 3600);
        assert!(
            newest_file(d, "vault-pg-*.dump", 26.0, late)
                .unwrap_err()
                .ends_with("it should be non-empty and under 26 h old")
        );
    }

    /// The `mail-mx` line when GitHub answers `said`.
    fn mail(said: Result<Value, &str>) -> Line {
        mail_after(said, &BTreeMap::new())
    }

    fn mail_after(said: Result<Value, &str>, told: &BTreeMap<String, String>) -> Line {
        let entry = json!({"name": "mail-mx", "github_run": "o/r/mx-probe.yml", "max_hours": 3,
            "fix": "mail is probably down"});
        check(
            &entry,
            None,
            &|path, _| {
                assert_eq!(
                    path,
                    "repos/o/r/actions/workflows/mx-probe.yml/runs?branch=main&status=completed&per_page=1"
                );
                said.clone().map(|v| v.to_string()).map_err(NoAnswer::read)
            },
            told,
        )
    }

    fn run(conclusion: &str, hours_ago: u64) -> Value {
        let at = crate::doctor_tell::now_ms() - hours_ago * 3_600_000;
        let at = ouro_arc::format_iso8601_utc(at);
        json!({"conclusion": conclusion, "created_at": at, "updated_at": at, "html_url": "https://run"})
    }

    #[test]
    fn mail_is_blamed_only_for_a_probe_that_failed_or_is_too_old() {
        let passed = mail(Ok(run("success", 1)));
        assert!(passed.ok && !passed.unread, "{passed:?}");
        assert!(passed.says.ends_with("succeeded"), "{passed:?}");
        for (said, ends) in [
            (run("failure", 1), "failure: https://run"),
            // One that failed says so however old it is.
            (run("failure", 9), "failure: https://run"),
            (run("success", 9), "h old; it should be under 3 h old"),
        ] {
            let red = mail(Ok(said));
            assert!(!red.ok && red.says.ends_with(ends), "{red:?}");
            assert_eq!(red.fix.as_deref(), Some("mail is probably down"));
            assert_eq!(red.actor.as_deref(), Some("agent-runnable"));
        }
    }

    #[test]
    fn github_that_cannot_be_asked_says_so_and_needs_nobody() {
        for refused in [
            "gh: API rate limit exceeded for user ID 1. If you reach out to support (HTTP 403)",
            "gh: HTTP 503",
            "error connecting to api.github.com",
        ] {
            let line = mail(Err(refused));
            assert!(line.ok && line.unread, "{line:?}");
            assert!(line.fix.is_none() && line.actor.is_none(), "{line:?}");
            assert!(
                line.says
                    .starts_with("couldn't check: GitHub gave no run of o/r/mx-probe.yml (")
            );
            assert!(line.says.ends_with("; the next run asks again"), "{line:?}");
        }
    }

    #[test]
    fn a_failed_probe_stays_the_same_red_while_github_cannot_be_asked() {
        let failure = mail(Ok(run("failure", 1)));
        let key =
            |l: &Line| ouro_daemon::senses::peers::problem(&l.area, l.problem.as_deref(), &l.says);
        let told = |l: &Line| BTreeMap::from([(key(l), format!("mail-mx: {}", l.says))]);
        let mut red = failure.clone();
        // Told again later, it doesn't pile up.
        for _ in 0..2 {
            red = mail_after(Err("gh: HTTP 503"), &told(&red));
            assert!(!red.ok, "{red:?}");
            assert_eq!(key(&red), key(&failure));
            assert_eq!(red.fix, failure.fix);
            assert_eq!(
                red.says,
                format!(
                    "{}; since then couldn't check: GitHub gave no run of o/r/mx-probe.yml (HTTP 503); the next run asks again",
                    failure.says
                )
            );
        }
        assert!(mail_after(Ok(run("success", 0)), &told(&failure)).ok);
        // What an older version told when it couldn't ask was never a failed probe.
        let false_alarm = "mail-mx: `gh run list` for o/r/mx-probe.yml failed: HTTP 403";
        let told = BTreeMap::from([(false_alarm.into(), false_alarm.into())]);
        assert!(mail_after(Err("gh: HTTP 503"), &told).ok);
    }

    #[test]
    fn a_probe_that_cannot_be_read_until_someone_acts_is_red_without_blaming_mail() {
        for said in [
            Err("gh: Not Found (HTTP 404)"),
            Err("gh: Bad credentials (HTTP 401)"),
            Ok(json!({})),
        ] {
            let line = mail(said);
            assert!(!line.ok && line.unread, "{line:?}");
            assert!(
                line.fix
                    .as_ref()
                    .unwrap()
                    .starts_with("make `gh api` able to read")
            );
        }
        let odd = json!({"name": "odd", "fix": "say what to check"});
        let l = check(&odd, None, &|_, _| unreachable!(), &BTreeMap::new());
        assert!(!l.ok);
        assert_eq!(l.fix.as_deref(), Some("say what to check"));
        assert_eq!(l.actor.as_deref(), Some("agent-runnable"));
    }

    #[test]
    fn a_url_that_never_answers_is_red_and_says_so() {
        let l = url_answers("http://127.0.0.1:9/alive", 2, Duration::ZERO);
        assert_eq!(
            l,
            Err("http://127.0.0.1:9/alive answered nothing, 2 tries".into())
        );
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let url = format!("http://{}/alive", server.server_addr().to_ip().unwrap());
        std::thread::spawn(move || {
            for r in server.incoming_requests() {
                let _ = r.respond(tiny_http::Response::from_string("ok"));
            }
        });
        assert_eq!(
            url_answers(&url, 1, Duration::ZERO),
            Ok(format!("{url} answers 200"))
        );
    }
}
