//! The fleet's `infra` lines: the services the agents depend on, from `fleet.json`'s `infra`
//! list, checked in the same run as the agents (`ouro-v2 doctor --all`) so they share one page
//! and `--tell` covers them too. Each entry is one of three kinds, named by its key:
//!
//! ```json
//! {"infra": [
//!   {"name": "vault", "url": "https://vault.example/alive", "fix": "..."},
//!   {"name": "mail-mx", "github_run": "owner/repo/probe.yml", "fix": "..."},
//!   {"name": "vault-backup", "dir": "~/backups", "newest": "vault-pg-*.dump", "max_hours": 26}
//! ]}
//! ```
//!
//! `url` must answer 200 (three tries, 5 s apart); `github_run` is the newest completed run of
//! that workflow on `main`, read with `gh`, and must have succeeded; `dir` holds a file matching
//! `newest` (one `*`) that is non-empty and under `max_hours` old (default 26). `fix` is what the
//! red line tells the reader to do; `actor` defaults to `agent-runnable`.

use crate::doctor_report::Line;
use serde_json::Value;
use std::path::Path;
use std::process::Command;
use std::time::{Duration, SystemTime};

/// One `infra` entry's line.
pub(crate) fn check(entry: &Value, home: Option<&Path>) -> Line {
    let name = entry["name"].as_str().unwrap_or("infra");
    let verdict = if let Some(url) = entry["url"].as_str() {
        url_answers(url, 3, Duration::from_secs(5))
    } else if let Some(run) = entry["github_run"].as_str() {
        newest_run(run)
    } else if let Some(dir) = entry["dir"].as_str() {
        let dir = ouro_mind::expand_tilde(dir, home).unwrap_or_else(|| dir.into());
        newest_file(
            &dir,
            entry["newest"].as_str().unwrap_or("*"),
            entry["max_hours"].as_f64().unwrap_or(26.0),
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

/// The newest completed run of `owner/repo/workflow.yml` on `main`, which must have succeeded.
fn newest_run(spec: &str) -> Result<String, String> {
    let (repo, workflow) = spec
        .rsplit_once('/')
        .ok_or_else(|| format!("`{spec}` isn't owner/repo/workflow.yml"))?;
    let mut gh = Command::new("gh");
    gh.env("PATH", ouro_core::exec::tool_path())
        .args(["run", "list", "--repo", repo, "--workflow", workflow])
        .args(["--branch", "main", "--status", "completed", "--limit", "1"])
        .args(["--json", "conclusion,createdAt,url"]);
    ouro_core::exec::find_program(&mut gh);
    let out = gh
        .output()
        .map_err(|e| format!("couldn't run `gh` to read {spec}: {e}"))?;
    let runs: Value = serde_json::from_slice(&out.stdout).map_err(|_| {
        format!(
            "`gh run list` for {spec} failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        )
    })?;
    run_verdict(workflow, &runs[0])
}

fn run_verdict(workflow: &str, run: &Value) -> Result<String, String> {
    let (Some(conclusion), Some(at)) = (run["conclusion"].as_str(), run["createdAt"].as_str())
    else {
        return Err(format!("{workflow} has no completed run on main"));
    };
    let says = format!("the newest {workflow} run ({at}) {conclusion}");
    if conclusion == "success" {
        Ok(says.replace(" success", " succeeded"))
    } else {
        Err(format!("{says}: {}", run["url"].as_str().unwrap_or("")))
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

    #[test]
    fn a_run_must_have_succeeded_and_an_entry_with_nothing_to_check_is_red() {
        let ok = json!({"conclusion": "success", "createdAt": "2026-12-20T14:00:00Z"});
        assert_eq!(
            run_verdict("mx-probe.yml", &ok),
            Ok("the newest mx-probe.yml run (2026-12-20T14:00:00Z) succeeded".into())
        );
        let bad = json!({"conclusion": "failure", "createdAt": "t", "url": "https://run"});
        assert_eq!(
            run_verdict("mx-probe.yml", &bad),
            Err("the newest mx-probe.yml run (t) failure: https://run".into())
        );
        assert!(run_verdict("x.yml", &Value::Null).is_err());

        let l = check(&json!({"name": "odd", "fix": "say what to check"}), None);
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
