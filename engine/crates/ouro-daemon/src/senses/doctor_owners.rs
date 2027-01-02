//! Who has a red doctor line in hand, and until when: `doctor_owners` in this machine's
//! `~/.ouro-cli/fleet.json`. The fleet's doctor and the peer watch both read it, so a line that is
//! in hand stays red and is not said again until its time passes. Only this machine's file counts,
//! never what a peer says of itself.

use super::peers::machine_name;
use ouro_core::exec::OutputOnceEnded;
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

/// The machine ssh reaches by the name `ssh`, when that name is an alias in its own config.
fn behind_alias(ssh: &str) -> Option<String> {
    if ssh.is_empty() || ssh.starts_with('-') {
        return None;
    }
    let out = std::process::Command::new("ssh")
        .args(["-G", ssh])
        .stdin(std::process::Stdio::null())
        .output_once_ended()
        .ok()?;
    let text = String::from_utf8_lossy(&out.stdout);
    let name = text.lines().find_map(|l| l.strip_prefix("hostname "))?;
    machine_name(name.trim())
}

/// The place in the fleet's `agents` of `agent` on `host`: the entry that names that machine, or
/// one whose ssh name is an alias for it (`behind`). An entry without `ssh` is this machine's own.
/// Without a `host`, its only entry, or of several the one here.
fn place(
    fleet: &Value,
    agent: &str,
    host: Option<&str>,
    behind: &dyn Fn(&str) -> Option<String>,
) -> Option<usize> {
    let agents = fleet["agents"].as_array()?;
    let named = (0..agents.len()).filter(|&i| {
        agents[i]["agent"]
            .as_str()
            .is_some_and(|a| a.eq_ignore_ascii_case(agent))
    });
    let Some(host) = host else {
        let all: Vec<usize> = named.collect();
        let here: Vec<usize> = (all.iter().copied())
            .filter(|&i| agents[i]["ssh"].is_null())
            .collect();
        return match (&all[..], &here[..]) {
            ([only], _) | (_, [only]) => Some(*only),
            _ => None,
        };
    };
    let host = machine_name(host)?;
    let away: Vec<(usize, &str)> = named
        .filter_map(|i| Some((i, agents[i]["ssh"].as_str()?)))
        .collect();
    let is =
        |ssh: &str| machine_name(ssh.rsplit('@').next().unwrap_or(ssh)).as_ref() == Some(&host);
    let found = (away.iter().find(|(_, ssh)| is(ssh))).or_else(|| {
        away.iter()
            .find(|(_, ssh)| behind(ssh).as_ref() == Some(&host))
    });
    found.map(|(i, _)| *i)
}

/// What the fleet file at `path` declares about `agent` on `host`; null when it says nothing or
/// can't be read, so a broken file silences no reminder.
pub fn declared(path: &Path, agent: &str, host: &str) -> Value {
    let text = std::fs::read_to_string(path).unwrap_or_default();
    let fleet: Value = serde_json::from_str(&text).unwrap_or_default();
    place(&fleet, agent, Some(host), &behind_alias)
        .map_or(Value::Null, |i| fleet["agents"][i]["doctor_owners"].clone())
}

/// Why the fleet file can't say where an agent is, and what mends that.
#[derive(Debug)]
pub struct Unlisted {
    pub why: String,
    pub fix: String,
}

/// The fleet in the file at `path` with a place for `agent`, that place, and whether it was just
/// made: one that isn't listed is listed where it lives, on `host`. Writes nothing.
pub fn listed_in(
    path: &Path,
    agent: &str,
    host: Option<&str>,
) -> Result<(Value, usize, bool), Unlisted> {
    let broken = |why: String| Unlisted {
        why,
        fix: format!("repair {}, then run this again", path.display()),
    };
    let mut fleet = match std::fs::read_to_string(path) {
        Ok(text) => serde_json::from_str(&text)
            .map_err(|e| broken(format!("{} isn't JSON: {e}", path.display())))?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => json!({"agents": []}),
        Err(e) => return Err(broken(format!("can't read {}: {e}", path.display()))),
    };
    if let Some(at) = place(&fleet, agent, host, &behind_alias) {
        return Ok((fleet, at, false));
    }
    let Some(host) = host else {
        return Err(Unlisted {
            why: format!("{} doesn't say which machine {agent} is on", path.display()),
            fix: "run this again with `--on <machine>`, as ssh names it".into(),
        });
    };
    let Some(agents) = fleet["agents"].as_array_mut() else {
        return Err(broken(format!("{} has no `agents` list", path.display())));
    };
    // `doctor --agent` follows this list to another machine, so a copy here that was never listed
    // is listed first and stays the one that name means.
    let unheard = !agents.iter().any(|m| m["agent"] == agent);
    let here = path.parent().and_then(Path::parent);
    let bundle = format!("AgentBundles/{agent}.ouro");
    if unheard && here.is_some_and(|home| home.join(bundle).is_dir()) {
        agents.push(json!({"agent": agent}));
    }
    agents.push(json!({"agent": agent, "ssh": host}));
    let at = agents.len() - 1;
    Ok((fleet, at, true))
}

/// The file `path` leads to, there yet or not. Each link is read for the name it holds. Windows
/// answers `canonicalize` on a file that is being replaced with its place among deleted files.
fn behind_links(path: &Path) -> PathBuf {
    let mut file = path.to_path_buf();
    // 64: Claude 2027-01-01, one more than Windows follows, and Linux and macOS follow fewer; documented. So
    // whatever is still a link after these can't be read either, and `take` stops there.
    for _ in 0..64 {
        let Ok(to) = std::fs::read_link(&file) else {
            break;
        };
        // What a link says starts from the folder it is really in. Nothing replaces that folder.
        let dir = file.parent().unwrap_or(Path::new(""));
        file = dir.canonicalize().unwrap_or(dir.into()).join(to);
    }
    file
}

/// Writes in the fleet file at `path` that `reference` has this red line of `agent` on `host`
/// until `until_ms`, in place of what it said about the same problem. Gives whether the agent was
/// listed for it. The file is read again under a lock, so of two at once neither is lost.
pub fn take(
    path: &Path,
    agent: &str,
    host: Option<&str>,
    line: Red<'_>,
    reference: &str,
    until_ms: u64,
) -> Result<bool, String> {
    // A link to the file stays a link.
    let file = behind_links(path);
    if let Some(dir) = file.parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("can't make {}: {e}", dir.display()))?;
    }
    let beside = file.with_extension("json.lock");
    let lock = std::fs::File::create(&beside)
        .and_then(|lock| lock.lock().map(|()| lock))
        .map_err(|e| format!("can't lock {}: {e}", beside.display()))?;
    let (mut fleet, at, new) = listed_in(path, agent, host).map_err(|e| e.why)?;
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
    crate::models::write_atomically(&file, &(text + "\n"))?;
    drop(lock);
    Ok(new)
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
        assert!(take(
            &path,
            "pip",
            Some("box"),
            copies("few"),
            "ops/one",
            1_000
        )?);

        let mut kept: Value =
            serde_json::from_str(&std::fs::read_to_string(&path).map_err(|e| e.to_string())?)
                .map_err(|e| e.to_string())?;
        kept["infra"] = json!([{"name": "site"}]);
        std::fs::write(&path, kept.to_string()).map_err(|e| e.to_string())?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))
                .map_err(|e| e.to_string())?;
        }
        let again = |problem, by| take(&path, "Pip", Some("box"), copies(problem), by, 2_000);
        assert!(!again("few", "ops/two")?);
        // Two at once, as an agent with two lines in one wake runs them.
        let both = std::thread::scope(|s| {
            let one = s.spawn(|| again("one_machine", "ops/three"));
            let other = s.spawn(|| again("too_old", "ops/four"));
            [one.join(), other.join()]
        });
        assert!(both.iter().all(|b| matches!(b, Ok(Ok(false)))), "{both:?}");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).map_err(|e| e.to_string())?;
            assert_eq!(mode.permissions().mode() & 0o777, 0o600);
        }
        let said = declared(&path, "pip", "box");
        let mut refs: Vec<_> = said
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|o| o["ref"].as_str())
            .collect();
        refs.sort_unstable();
        assert_eq!(refs, ["ops/four", "ops/three", "ops/two"]);
        let text = std::fs::read_to_string(&path).map_err(|e| e.to_string())?;
        assert!(text.contains("site"), "{text}");
        assert!(declared(&path, "someone-else", "box").is_null());
        Ok(())
    }

    /// A fleet file kept in another folder, and the link to it where the fleet is looked for.
    fn linked(home: &Path) -> std::io::Result<(PathBuf, PathBuf)> {
        let real = home.join("kept/fleet.json");
        let link = fleet_path(home);
        for folder in [real.parent(), link.parent()].into_iter().flatten() {
            std::fs::create_dir_all(folder)?;
        }
        let to = Path::new("..").join("kept").join("fleet.json");
        #[cfg(unix)]
        std::os::unix::fs::symlink(&to, &link)?;
        #[cfg(windows)]
        std::os::windows::fs::symlink_file(&to, &link)?;
        Ok((real, link))
    }

    fn take_one(path: &Path, problem: &str) -> Result<bool, String> {
        let line = Red {
            area: "copies",
            problem: Some(problem),
            says: "one copy",
        };
        take(path, "pip", Some("box"), line, problem, 1_000)
    }

    /// Each side takes line after line, so that one is often finding the file as the other replaces it.
    #[test]
    fn two_takes_at_once_both_get_in_by_a_link_and_by_the_file() -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        let (real, link) = linked(dir.path())?;
        std::fs::write(&real, r#"{"agents": []}"#)?;
        let side = |path: &Path, name: &str| -> Vec<String> {
            (0..100)
                .filter_map(|n| take_one(path, &format!("{name}-{n}")).err())
                .collect()
        };
        let lost = std::thread::scope(|s| {
            let one = s.spawn(|| side(&link, "link"));
            let other = s.spawn(|| side(&real, "file"));
            [one.join(), other.join()]
        });
        assert!(
            lost.iter().all(|l| l.as_ref().is_ok_and(Vec::is_empty)),
            "{lost:?}"
        );
        let said = declared(&real, "pip", "box");
        assert_eq!(said.as_array().map(Vec::len), Some(200));
        assert!(std::fs::symlink_metadata(&link)?.is_symlink());
        Ok(())
    }

    #[test]
    fn a_link_to_a_file_not_there_yet_makes_the_file_and_stays_a_link() -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        let (real, link) = linked(dir.path())?;
        assert_eq!(take_one(&link, "few"), Ok(true));
        assert!(std::fs::symlink_metadata(&link)?.is_symlink());
        assert_eq!(declared(&real, "pip", "box")[0]["ref"], "few");
        Ok(())
    }

    #[test]
    fn of_an_agents_two_machines_only_the_one_asked_about_counts() {
        let behind = |ssh: &str| (ssh == "short-name").then(|| "box".to_string());
        let at = |fleet: &Value, host: Option<&str>| place(fleet, "pip", host, &behind);
        let fleet = json!({"agents": [
            {"agent": "pip", "ssh": "me@box.example"}, {"agent": "pip", "ssh": "shed"}]});
        assert_eq!(at(&fleet, Some("shed")), Some(1));
        assert_eq!(at(&fleet, Some("Box")), Some(0));
        assert_eq!(at(&fleet, Some("attic")), None);
        assert_eq!(at(&fleet, None), None);
        let alias = json!({"agents": [{"agent": "pip", "ssh": "short-name"}]});
        assert_eq!(at(&alias, Some("box")), Some(0));
        assert_eq!(at(&alias, Some("shed")), None);
        // This machine's own copy is never the one on another machine.
        let here = json!({"agents": [{"agent": "pip"}]});
        assert_eq!(at(&here, Some("box")), None);
        assert_eq!(at(&here, None), Some(0));
        let both = json!({"agents": [{"agent": "pip"}, {"agent": "pip", "ssh": "box"}]});
        assert_eq!(at(&both, Some("box")), Some(1));
        assert_eq!(at(&both, None), Some(0));
    }
    #[test]
    fn listing_a_peer_lists_the_copy_here_that_its_name_meant() -> Result<(), Unlisted> {
        let agents = |bundle: bool| {
            let dir = tempfile::tempdir().map_err(|e| Unlisted {
                why: e.to_string(),
                fix: String::new(),
            })?;
            if bundle {
                let _ = std::fs::create_dir_all(dir.path().join("AgentBundles/pip.ouro"));
            }
            listed_in(&fleet_path(dir.path()), "pip", Some("box")).map(|(f, at, _)| (f, at))
        };
        let (fleet, at) = agents(true)?;
        assert_eq!(
            fleet["agents"],
            json!([{"agent": "pip"}, {"agent": "pip", "ssh": "box"}])
        );
        assert_eq!(at, 1);
        let (fleet, _) = agents(false)?;
        assert_eq!(fleet["agents"], json!([{"agent": "pip", "ssh": "box"}]));
        Ok(())
    }
}
