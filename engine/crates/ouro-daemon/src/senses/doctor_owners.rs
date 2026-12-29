//! Who has a red doctor line in hand, and until when: `doctor_owners` in this machine's
//! `~/.ouro-cli/fleet.json`. The fleet's doctor and the peer watch both read it, so a line that is
//! in hand stays red and is not said again until its time passes. Only this machine's file counts,
//! never what a peer says of itself.

use super::peers::machine_name;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

/// Where the fleet list lives.
pub fn fleet_path(home: &Path) -> PathBuf {
    home.join(".ouro-cli").join("fleet.json")
}

/// Whether `text` is a `track/task` or an `org/repo#123`. Only those go into a message, never
/// arbitrary fleet text.
pub fn is_reference(text: &str) -> bool {
    let plain = |s: &str| {
        s.starts_with(|c: char| c.is_ascii_alphanumeric())
            && s.chars()
                .all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c))
    };
    let Some((org, item)) = text.split_once('/') else {
        return false;
    };
    plain(org)
        && match item.split_once('#') {
            Some((repo, number)) => {
                plain(repo)
                    && number.bytes().all(|b| b.is_ascii_digit())
                    && number.parse::<u64>().is_ok_and(|n| n > 0)
            }
            None => plain(item),
        }
}

/// The local fleet maintainer's confirmation, never a claim about a live tracker.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct Owner {
    #[serde(rename = "ref", skip_serializing_if = "String::is_empty")]
    reference: String,
    status: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    until: Option<String>,
}

impl Owner {
    fn unclear() -> Self {
        Self {
            reference: String::new(),
            status: "invalid",
            until: None,
        }
    }

    /// It says somebody has this, until a time that has not passed.
    pub fn open(&self) -> bool {
        self.status == "open"
    }

    /// What a line that has this owner says after its fix.
    pub fn note(&self) -> String {
        if self.reference.is_empty() {
            return ". Owner unclear: check doctor_owners in fleet.json".into();
        }
        let until = self
            .until
            .as_ref()
            .map_or_else(String::new, |at| format!(" until {at}"));
        format!(
            ". Owner: {} (fleet: {}{until})",
            self.reference, self.status
        )
    }

    fn read(entry: &Value, now: u64) -> Self {
        let reference = entry["ref"].as_str().filter(|r| is_reference(r));
        let Some(reference) = reference else {
            return Self::unclear();
        };
        let until = entry["until"]
            .as_str()
            .filter(|s| s.is_ascii())
            .and_then(|s| ouro_arc::parse_iso8601_utc_ms(s).ok());
        let status = match (entry["status"].as_str(), until) {
            (Some("closed"), _) => "closed",
            (Some("open"), Some(_)) if now == 0 => "unconfirmed",
            (Some("open"), Some(end)) if end > now => "open",
            (Some("open"), Some(_)) => "expired",
            _ => "unconfirmed",
        };
        Self {
            reference: reference.into(),
            status,
            until: until
                .filter(|_| status == "open")
                .map(ouro_arc::format_iso8601_utc),
        }
    }
}

/// A notice key drops whole words containing digits. Ownership needs a closer match: keep
/// hosts, model names and error codes, masking only the ages and counts doctor prints.
pub fn owner_words(text: &str) -> Vec<&str> {
    let mut words: Vec<_> = text.split_whitespace().collect();
    for i in 0..words.len().saturating_sub(1) {
        if words[i].is_empty() || !words[i].bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let previous = i.checked_sub(1).map(|j| words[j]);
        let next = words[i + 1].trim_end_matches([',', ';', '.', ':']);
        let ago = words
            .get(i + 2)
            .is_some_and(|word| word.trim_end_matches([',', ';', '.', ':', ')']) == "ago");
        if matches!(next, "s" | "min" | "h" | "d")
            && (ago || matches!(previous, Some("for" | "run")))
        {
            words[i] = "";
            words[i + 1] = "";
        } else if previous.is_none_or(|word| {
            word.ends_with([',', ';', ':']) || matches!(word, "with" | "and" | "after")
        }) && matches!(
            next,
            "turn(s)" | "turns" | "attempt(s)" | "failures" | "errors" | "messages" | "replies"
        ) {
            words[i] = "";
        }
    }
    words
}

/// What tells one red line from another: its area, and which problem it is or what it says.
#[derive(Debug, Clone, Copy)]
pub struct Red<'a> {
    pub area: &'a str,
    pub problem: Option<&'a str>,
    pub says: &'a str,
}

impl Red<'_> {
    /// Whether a declaration for `area` and `problem` is about this line.
    pub fn is(&self, area: &str, problem: &str) -> bool {
        self.area == area
            && match self.problem {
                Some(id) => !id.trim().is_empty() && id == problem,
                None => {
                    let words = owner_words(problem);
                    words.iter().any(|word| !word.is_empty()) && words == owner_words(self.says)
                }
            }
    }
}

/// Who `entries` says has each of these red lines. A declaration must name just one red line, and
/// that line must have just one declaration.
pub fn owners_of(lines: &[Red<'_>], entries: &Value, now: u64) -> Vec<Option<Owner>> {
    let mut owners: Vec<Option<Owner>> = vec![None; lines.len()];
    for entry in entries.as_array().into_iter().flatten() {
        let (Some(area), Some(problem)) = (entry["area"].as_str(), entry["problem"].as_str())
        else {
            continue;
        };
        let matches: Vec<_> = (0..lines.len())
            .filter(|&i| lines[i].is(area, problem))
            .collect();
        let unique = matches.len() == 1;
        for i in matches {
            owners[i] = Some(if unique && owners[i].is_none() {
                Owner::read(entry, now)
            } else {
                Owner::unclear()
            });
        }
    }
    owners
}

/// The place in the fleet's `agents` of `agent` on `host`: its only entry, whatever name ssh
/// reaches it by, or of several the one on that machine.
fn place(fleet: &Value, agent: &str, host: Option<&str>) -> Option<usize> {
    let agents = fleet["agents"].as_array()?;
    let mut named: Vec<usize> = (0..agents.len())
        .filter(|&i| {
            agents[i]["agent"]
                .as_str()
                .is_some_and(|a| a.eq_ignore_ascii_case(agent))
        })
        .collect();
    if named.len() > 1 {
        let host = host.and_then(machine_name)?;
        named.retain(|&i| {
            let ssh = agents[i]["ssh"].as_str().unwrap_or_default();
            machine_name(ssh.rsplit('@').next().unwrap_or(ssh)).as_ref() == Some(&host)
        });
    }
    match named[..] {
        [only] => Some(only),
        _ => None,
    }
}

/// What the fleet file at `path` declares about `agent` on `host`; null when it says nothing or
/// can't be read, so a broken file silences no reminder.
pub fn declared(path: &Path, agent: &str, host: &str) -> Value {
    let text = std::fs::read_to_string(path).unwrap_or_default();
    let fleet: Value = serde_json::from_str(&text).unwrap_or_default();
    place(&fleet, agent, Some(host))
        .map_or(Value::Null, |i| fleet["agents"][i]["doctor_owners"].clone())
}

/// The fleet in the file at `path` with a place for `agent`, that place, and whether it was just
/// made: one that isn't listed is listed where it lives, on `host`. Writes nothing.
pub fn listed_in(
    path: &Path,
    agent: &str,
    host: Option<&str>,
) -> Result<(Value, usize, bool), String> {
    let mut fleet = match std::fs::read_to_string(path) {
        Ok(text) => serde_json::from_str(&text)
            .map_err(|e| format!("{} isn't JSON: {e}", path.display()))?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => json!({"agents": []}),
        Err(e) => return Err(format!("can't read {}: {e}", path.display())),
    };
    if let Some(at) = place(&fleet, agent, host) {
        return Ok((fleet, at, false));
    }
    let Some(host) = host else {
        return Err(format!(
            "{} doesn't say which machine {agent} is on",
            path.display()
        ));
    };
    let Some(agents) = fleet["agents"].as_array_mut() else {
        return Err(format!("{} has no `agents` list", path.display()));
    };
    agents.push(json!({"agent": agent, "ssh": host}));
    let at = agents.len() - 1;
    Ok((fleet, at, true))
}

/// Writes in the fleet file at `path` that `reference` has this red line of the agent at `at` in
/// `fleet` ([`listed_in`]) until `until_ms`, in place of what it said about the same problem.
pub fn take(
    path: &Path,
    mut fleet: Value,
    at: usize,
    line: Red<'_>,
    reference: &str,
    until_ms: u64,
) -> Result<(), String> {
    let member = &mut fleet["agents"][at];
    if member["doctor_owners"].is_null() {
        member["doctor_owners"] = json!([]);
    }
    let Some(owners) = member["doctor_owners"].as_array_mut() else {
        return Err(format!(
            "`doctor_owners` in {} isn't a list",
            path.display()
        ));
    };
    owners.retain(|o| {
        !line.is(
            o["area"].as_str().unwrap_or_default(),
            o["problem"].as_str().unwrap_or_default(),
        )
    });
    owners.push(json!({
        "area": line.area, "problem": line.problem.unwrap_or(line.says), "ref": reference,
        "status": "open", "until": ouro_arc::format_iso8601_utc(until_ms),
    }));
    let text = serde_json::to_string_pretty(&fleet).map_err(|e| e.to_string())?;
    // A link to the file stays a link.
    let file = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    if let Some(dir) = file.parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("can't make {}: {e}", dir.display()))?;
    }
    crate::models::write_atomically(&file, &(text + "\n"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_peer_the_fleet_does_not_list_is_listed_and_the_rest_of_the_file_kept() -> Result<(), String>
    {
        let dir = tempfile::tempdir().map_err(|e| e.to_string())?;
        let path = fleet_path(dir.path());
        let copies = |problem| Red {
            area: "copies",
            problem: Some(problem),
            says: "one copy",
        };
        assert!(listed_in(&path, "pip", None).is_err());
        let (fleet, at, new) = listed_in(&path, "pip", Some("box"))?;
        assert!(new && !path.exists());
        take(&path, fleet, at, copies("few"), "ops/one", 1_000)?;

        let mut kept: Value =
            serde_json::from_str(&std::fs::read_to_string(&path).map_err(|e| e.to_string())?)
                .map_err(|e| e.to_string())?;
        kept["infra"] = json!([{"name": "site"}]);
        std::fs::write(&path, kept.to_string()).map_err(|e| e.to_string())?;
        let again = |problem, by, until| {
            let (fleet, at, new) = listed_in(&path, "Pip", Some("box"))?;
            assert!(!new);
            take(&path, fleet, at, copies(problem), by, until)
        };
        again("few", "ops/two", 2_000)?;
        again("one_machine", "ops/three", 3_000)?;
        let said = declared(&path, "pip", "box");
        let refs: Vec<_> = said
            .as_array()
            .into_iter()
            .flatten()
            .map(|o| &o["ref"])
            .collect();
        assert_eq!(refs, ["ops/two", "ops/three"]);
        let text = std::fs::read_to_string(&path).map_err(|e| e.to_string())?;
        assert!(text.contains("site"), "{text}");
        assert!(declared(&path, "someone-else", "box").is_null());
        Ok(())
    }

    #[test]
    fn of_an_agents_two_machines_only_the_one_asked_about_counts() {
        let fleet = json!({"agents": [
            {"agent": "pip", "ssh": "me@box.example"}, {"agent": "pip", "ssh": "shed"}]});
        assert_eq!(place(&fleet, "pip", Some("shed")), Some(1));
        assert_eq!(place(&fleet, "pip", Some("Box")), Some(0));
        assert_eq!(place(&fleet, "pip", Some("attic")), None);
        assert_eq!(place(&fleet, "pip", None), None);
        let alias = json!({"agents": [{"agent": "pip", "ssh": "short-name"}]});
        assert_eq!(place(&alias, "pip", Some("box")), Some(0));
    }
}
