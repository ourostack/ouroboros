//! What `sense_status` says of the agent itself: who can start a turn, what a turn at each trust
//! may do, and where what is said to it goes. Each fact is read when asked, from the settings or
//! the rule that decides it. What this machine can't see is listed as not known, so nobody has to
//! guess it.

use crate::providers::{LiveLanes, parse_lane_fallbacks};
use ouro_arc::format_iso8601_utc;
use ouro_core::policy::{PolicyDecision, PolicyEngine};
use ouro_core::{Effect, ToolCall, ToolContext, ToolDescriptor, Trust};
use ouro_mind::LaneName;
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::UNIX_EPOCH;

/// The lanes a turn starts on now, shared with the daemon that changes them.
#[derive(Clone)]
pub(crate) struct LanesNow(pub(crate) Arc<Mutex<Arc<LiveLanes>>>);

impl std::fmt::Debug for LanesNow {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("LanesNow")
    }
}

const LANES: [LaneName; 2] = [LaneName::Outward, LaneName::Inner];

impl LanesNow {
    fn read(&self) -> Arc<LiveLanes> {
        Arc::clone(&self.0.lock().unwrap_or_else(PoisonError::into_inner))
    }

    /// Each lane's provider and model, and the ones it turns to when that provider fails.
    pub(crate) fn report(&self) -> Value {
        let live = self.read();
        let lanes = LANES.into_iter().map(|name| {
            let lane = live.agent.lane(name);
            let fallbacks = parse_lane_fallbacks(&live.agent, name);
            let fallbacks = fallbacks
                .iter()
                .map(|f| json!({"provider": f.provider, "model": f.model}));
            let entry = json!({
                "provider": lane.provider,
                "model": lane.model,
                "complete": lane.is_complete(),
                "fallbacks": fallbacks.collect::<Vec<_>>(),
            });
            (name.as_str().to_string(), entry)
        });
        Value::Object(lanes.collect())
    }

    fn providers(&self) -> BTreeSet<String> {
        let live = self.read();
        LANES
            .into_iter()
            .flat_map(|name| {
                let own = live.agent.lane(name).provider.clone();
                let others = parse_lane_fallbacks(&live.agent, name);
                own.into_iter()
                    .chain(others.into_iter().map(|f| f.provider))
            })
            .collect()
    }
}

/// Who carries a sense's messages, besides this machine. `None` for a sense not built in.
pub(crate) fn carried_by(sense: &str, bundle: &Path) -> Option<Vec<&'static str>> {
    Some(match sense {
        "imessage" => vec!["Apple", "the owner's own BlueBubbles server"],
        "teams" => vec!["Microsoft"],
        "telegram" => vec!["Telegram"],
        "voice" => vec!["Twilio (the phone line)", "OpenAI (the voice)"],
        "mail" => vec!["the agent's mail service"],
        "a2a" if json_file(&bundle.join("state/senses/a2a/peers.json"))["relay"].is_string() => {
            vec!["a relay between agents, which sees only sealed messages"]
        }
        "a2a" | "ahp" | "cli" | "mcp" => Vec::new(),
        _ => return None,
    })
}

/// Who can start a turn and what one at each trust may do, asked of the checks themselves.
pub(crate) fn who_can_reach(policy: &PolicyEngine) -> Value {
    let can_do = [Trust::Family, Trust::Friend, Trust::Acquaintance].map(|trust| {
        let ctx = ToolContext {
            bundle_id: String::new(),
            session_id: String::new(),
            trust,
            approved: false,
            subagent_depth: 0,
            action_key: None,
        };
        let allows = |effect, confirm| {
            let tool = ToolDescriptor::new("any", "", json!({})).with_effect(effect, confirm);
            let call = ToolCall {
                id: String::new(),
                name: "any".into(),
                input: json!({}),
            };
            policy.evaluate(Some(&tool), &call, trust, 0)
        };
        let changes = allows(Effect::Write, false) == PolicyDecision::Allow;
        let entry = json!({
            "use_tools_that_change_or_send_things": changes,
            "read_private_notes_and_other_chats": ctx.needs_own("any").is_ok(),
            "run_commands": match trust {
                Trust::Family => "yes, on the whole machine, like its owner",
                _ if changes => "yes, in a sandbox: the workspace and files sent in that chat, no network and no keychain",
                _ => "no",
            },
            "tools_marked_for_approval": match allows(Effect::Consequential, true) {
                PolicyDecision::Deny(_) => "no",
                _ => "only once someone of at least that trust approves the exact call",
            },
        });
        (trust.as_str().to_string(), entry)
    });
    json!({
        "a_stranger": "Anyone may find an address and write to it, but a stranger's message starts no turn: the harness stops it before any model runs. It is kept, and the owner can be told of it.",
        "each_way_in": "`let_in` and `most_trust` on each of `senses.entries`",
        "can_do": serde_json::Map::from_iter(can_do),
        "still_a_risk": "Text from outside can reach a turn someone else started: quotes and forwards, attachments, web pages, tool servers' answers, mail and other agents. It can try to give orders, and no check catches every such try; what a turn can then do is held to `can_do` for whoever started it.",
        "not_known": [
            "whether someone has taken over a known person's account or phone, or this machine",
            "faults in the software that nobody has found yet",
        ],
    })
}

/// Where what is said to the agent goes, and which copies of it exist.
pub(crate) fn where_it_goes(
    bundle: &Path,
    lanes: Option<&LanesNow>,
    now_ms: u64,
    guest: bool,
) -> Value {
    json!({
        "model_providers": {
            "names": lanes.map(LanesNow::providers),
            "get": "the chat, the agent's instructions and what its tools return, on every turn; which provider and model each lane uses, and what it falls back to, is in `lanes`",
        },
        "messaging": "`carried_by` on the entry in `senses.entries` for the sense this chat came in on; null means not known",
        "also": [
            "a web search or a fetched page tells that search service or site what was asked for",
            "a tool server in `mcp_servers` gets what the agent sends it",
            "voice notes are turned into text on this machine",
        ],
        "kept_here": "chats are kept in the agent's database on this machine",
        "backups": backups(bundle),
        "sync": sync(bundle, guest),
        "other_machines": other_machines(bundle, now_ms),
        "not_known": [
            "what each provider and messaging service keeps, for how long, and which other companies they use",
            "what the other people in a chat keep or pass on",
            "who can open the git repository that sync uses",
            "copies made outside the engine, such as Time Machine or a cloud drive",
        ],
    })
}

fn json_file(path: &Path) -> Value {
    std::fs::read(path)
        .ok()
        .and_then(|text| serde_json::from_slice(&text).ok())
        .unwrap_or_default()
}

fn when(ms: &Value) -> Option<String> {
    ms.as_u64().map(format_iso8601_utc)
}

/// Copies of the database beside it, and the copy setup makes of a new agent's first files.
fn backups(bundle: &Path) -> Value {
    let dir = std::fs::read_dir(bundle.join("state").join(ouro_arc::BACKUPS_DIR));
    let made: Vec<u64> = dir
        .into_iter()
        .flatten()
        .flatten()
        .filter(|f| {
            let name = f.file_name();
            let name = name.to_string_lossy();
            name.starts_with("ouro-") && name.ends_with(".db")
        })
        .filter_map(|f| f.metadata().ok()?.modified().ok())
        .filter_map(|at| at.duration_since(UNIX_EPOCH).ok())
        .map(|at| at.as_millis() as u64)
        .collect();
    let first = json_file(&bundle.join("state/first-backup.json"));
    json!({
        "of_chats_on_this_machine": {
            "count": made.len(),
            "newest": made.iter().max().copied().map(format_iso8601_utc),
            "note": "made by `ouro-v2 backup`, only when someone runs or schedules it; on the same disk unless moved",
        },
        "first_files_on_github": {
            "made": first["confirmed"] == true,
            "note": "one copy of a new agent's first files, from before its first chat; it holds no chats",
        },
    })
}

/// What sync pushes, to which kind of host, and how its last try went. The repository's name can
/// name people, so it is never said.
fn sync(bundle: &Path, guest: bool) -> Value {
    let settings = json_file(&bundle.join("agent.json"))["sync"].take();
    if settings["enabled"] != true {
        return json!({"on": false, "note": "sync copies nothing off this machine"});
    }
    let remote = settings["remote"].as_str().unwrap_or("origin");
    let config = std::fs::read_to_string(bundle.join(".git/config")).unwrap_or_default();
    let url = if remote.contains(['/', ':']) {
        Some(remote)
    } else {
        push_url(&config, remote)
    };
    let last = json_file(&bundle.join("state/bundle-sync.json"));
    let problem = last["problem"].as_str().map(|why| match guest {
        true => "the last try failed",
        false => why,
    });
    json!({
        "on": true,
        "to": url.map_or("nowhere: its git remote isn't set up", git_host),
        "copies": "the agent's files: its notes, friend records and `arc/` snapshots. Notes can hold what was said in a chat. The chat database itself is not pushed. When the agent runs on more machines, sealed messages between them pass through the same repository. Who can open that repository isn't known here, so don't call it private",
        "last_tried": when(&last["at_ms"]),
        "last_pushed": when(&last["pushed"]["at_ms"]),
        "problem": problem,
    })
}

/// Where git pushes to for `remote`: its `pushurl`, else its `url`.
fn push_url<'c>(config: &'c str, remote: &str) -> Option<&'c str> {
    let header = format!("[remote \"{remote}\"]");
    let section = config
        .lines()
        .map(str::trim)
        .skip_while(|line| *line != header)
        .skip(1)
        .take_while(|line| !line.starts_with('['));
    let pairs: Vec<_> = section.filter_map(|line| line.split_once('=')).collect();
    ["pushurl", "url"].iter().find_map(|key| {
        let found = pairs.iter().find(|(k, _)| k.trim() == *key);
        found.map(|(_, url)| url.trim())
    })
}

/// The kind of place a git address is, saying no more than a public host's name.
fn git_host(url: &str) -> &'static str {
    let (scheme, rest) = url.split_once("://").unwrap_or(("", url));
    if scheme == "file" || (scheme.is_empty() && !rest.contains(':')) {
        return "a folder on this machine or a drive it has mounted";
    }
    let authority = rest.split('/').next().unwrap_or_default();
    let host = authority.rsplit('@').next().unwrap_or_default();
    match host.split(':').next().unwrap_or_default() {
        "github.com" | "ssh.github.com" => "GitHub",
        "gitlab.com" => "GitLab",
        "bitbucket.org" => "Bitbucket",
        _ => "a git server",
    }
}

/// How many other machines run this agent, and when the last of them was heard from.
fn other_machines(bundle: &Path, now_ms: u64) -> Value {
    let report = crate::heart::copies::report(bundle, now_ms);
    let Some(copies) = report.as_array() else {
        return json!({"count": null, "note": "not known: machines hear of each other only through sync"});
    };
    let others: Vec<_> = copies.iter().filter(|c| c["here"] != true).collect();
    let heard = others.iter().filter_map(|c| c["seen_s_ago"].as_u64()).min();
    json!({
        "count": others.len(),
        "last_heard": heard.map(|s| format_iso8601_utc(now_ms.saturating_sub(s * 1000))),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_git_address_tells_only_the_kind_of_host() {
        for (url, says) in [
            ("git@github.com:someone/secret.git", "GitHub"),
            ("https://token@github.com/someone/secret", "GitHub"),
            ("ssh://git@gitlab.com:22/someone/secret", "GitLab"),
            ("https://github.com.example.org/secret", "a git server"),
            ("git@home.example.org:github.com/secret", "a git server"),
            (
                "/srv/secret.git",
                "a folder on this machine or a drive it has mounted",
            ),
            (
                "file:///srv/secret.git",
                "a folder on this machine or a drive it has mounted",
            ),
        ] {
            assert_eq!(git_host(url), says, "{url}");
        }
    }

    #[test]
    fn the_push_address_wins_and_other_remotes_are_not_read() {
        let config = "[remote \"other\"]\n\turl = /other\n[remote \"origin\"]\n\turl = /fetch\n\tpushurl = /push\n[branch \"main\"]\n\turl = /no\n";
        assert_eq!(push_url(config, "origin"), Some("/push"));
        assert_eq!(push_url(config, "other"), Some("/other"));
        assert_eq!(push_url(config, "gone"), None);
    }
}
