//! What `sense_status` says of the agent itself: who can start a turn, what a turn at each trust
//! may do, and where what is said to it goes. Each fact is read when asked, from the settings or
//! the rule that decides it. What this machine can't see is listed as not known, so nobody has to
//! guess it.

use crate::credentials::is_copilot;
use crate::heart::git::{SYNC_STALE_MS, git_in, run_until, tidying};
use crate::heart::sync_now;
use crate::providers::{LiveLanes, parse_lane_fallbacks};
use ouro_arc::format_iso8601_utc;
use ouro_core::policy::{PolicyDecision, PolicyEngine};
use ouro_core::{Effect, ToolCall, ToolContext, ToolDescriptor, Trust};
use ouro_mind::LaneName;
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, UNIX_EPOCH};

/// Chosen 2026-12-27 by slugger-mini-ouroboros-4254, a guess: git only reads its settings here, so
/// a longer wait means it hangs, and the answer says the address isn't known.
const GIT_ANSWERS_IN: Duration = Duration::from_secs(5);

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
                    .map(company)
            })
            .collect()
    }
}

/// The company behind a provider, one name for every id a lane may give it.
fn company(provider: String) -> String {
    match provider.as_str() {
        id if is_copilot(id) => "GitHub (Copilot)".into(),
        "openai" | "openai-compat" | "openai-codex" => "OpenAI".into(),
        _ => provider,
    }
}

/// Who carries a sense's messages, besides this machine. `None` for a sense not built in.
pub(crate) fn carried_by(sense: &str, bundle: &Path) -> Option<Vec<&'static str>> {
    Some(match sense {
        "imessage" => vec![
            "Apple, or a phone company for a chat that goes as SMS",
            "the owner's own BlueBubbles server",
        ],
        "teams" => vec!["Microsoft"],
        "telegram" => vec!["Telegram"],
        "voice" => vec!["Twilio (the phone line)", "OpenAI (the voice)"],
        "mail" => vec!["the agent's mail service, which keeps the mailbox"],
        "a2a" if json_file(&bundle.join("state/senses/a2a/peers.json"))["relay"].is_string() => {
            vec!["a relay between agents, which sees only sealed messages"]
        }
        "events" => {
            vec![
                "the relay, if the agent's settings name one, which hears of outside events and of no chat",
            ]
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
            room_bytes: None,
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
                _ if changes => "yes, in a sandbox with no network and no keychain; of the agent's own folder it reads only `skills`, files sent in that chat and folders opened to it (`open_folder` lists them)",
                _ => "no",
            },
            "tools_marked_for_approval": match allows(Effect::Consequential, true) {
                PolicyDecision::Deny(_) => "no",
                _ => "only once someone with at least that trust, and as much as the call needs, approves the exact call",
            },
        });
        (trust.as_str().to_string(), entry)
    });
    json!({
        "a_stranger": "Anyone may find an address and write to it, but a stranger's message starts no turn: the harness stops it before any model runs. It is kept, and the owner can be told of it. Someone typing to the agent for the first time gets one fixed line back, once, saying it only talks with people it knows.",
        "without_anyone": "The agent's own schedules and watches also start turns: one can wake it at a time, when a command ends, or when an outside event it asked for arrives, such as activity on GitHub. The harness wakes it too, when something it runs on needs looking at.",
        "whose_trust": "each person has their own trust, so others in this chat may have more or less than whoever this turn is for",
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
        "counting_companies": "count each company once, even when it plays two parts, such as GitHub for the model and for sync; a server or relay the owner runs is not a company",
        "model_providers": {
            "names": lanes.map(LanesNow::providers),
            "get": "the chat, the agent's instructions and what its tools return, on every turn; which provider and model each lane uses, and what it falls back to, is in `lanes`. Once a day, outside any turn, the inner lane's provider (the outward lane's when no inner lane is set up) also gets the last day of each chat in which someone the agent knows wrote, with what others and the agent said there, and its notes, diary and kept lines about that person, to keep what was missed",
        },
        "messaging": "`carried_by` on the entry in `senses.entries` for the sense this chat came in on; null means not known. Whether they keep copies isn't known unless the entry says so",
        "also": [
            "a web search or a fetched page tells that search service or site what was asked for",
            "a tool server in `mcp_servers` gets what the agent sends it",
            "voice notes are turned into text on this machine",
        ],
        "kept_here": "the agent's own record of its chats is a database on this machine. Once a day it also keeps lines of what people wrote, word for word with who and when, in that database and in `arc/`; that doesn't keep a chat from the companies here",
        "backups": backups(bundle),
        "sync": sync(bundle, now_ms, guest),
        "other_machines": other_machines(&crate::heart::copies::report(bundle, now_ms), now_ms),
        "not_known": [
            "what each provider and messaging service keeps beyond what is said here, for how long, and which other companies they use",
            "what the other people in a chat keep or pass on",
            "who can open the git repository that sync uses",
            "copies kept elsewhere: a backup saved with `--out`, Time Machine or a cloud drive",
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
            "note": "made by `ouro-v2 backup`, only when someone runs or schedules it, and kept on the same disk. One saved elsewhere with `--out` isn't counted, so none here doesn't mean none exists",
        },
        "first_files_on_github": {
            "made": first["confirmed"] == true,
            "note": "one copy of a new agent's first files, from before its first chat; it holds no chats",
        },
    })
}

/// What sync pushes, to which kind of host, and how its last try went. The repository's name can
/// name people, so it is never said.
fn sync(bundle: &Path, now_ms: u64, guest: bool) -> Value {
    let settings = json_file(&bundle.join("agent.json"))["sync"].take();
    if settings["enabled"] != true {
        return json!({"on": false, "note": "sync copies nothing off this machine"});
    }
    let remote = settings["remote"].as_str().unwrap_or("origin");
    let last = json_file(&bundle.join("state/bundle-sync.json"));
    let age = last["at_ms"].as_u64().map(|at| now_ms.saturating_sub(at));
    let now = sync_now::says(bundle);
    let tidying = tidying(bundle, &last);
    let problem = match age {
        _ if tidying => None,
        None if now.is_some() => Some("its first sync hasn't finished yet".to_string()),
        None => Some("it hasn't run yet".to_string()),
        Some(age) if age > SYNC_STALE_MS => Some(format!(
            "{} {} h ago",
            match now {
                Some(_) => "no sync has finished since",
                None => "it stopped: it last ran",
            },
            age / 3_600_000
        )),
        Some(_) => last["problem"].as_str().map(|why| match guest {
            true => "the last try failed".into(),
            false => why.into(),
        }),
    };
    let mut said = json!({
        "on": true,
        "to": push_url(bundle, remote).map_or("not known: git names no address for it", |url| git_host(&url)),
        "copies": "the agent's files: its notes, friend records and `arc/` snapshots. Notes can hold what was said in a chat, and `arc/` holds the lines kept once a day of what people wrote, word for word with who and when. The chat database itself is not pushed. When the agent runs on more machines, sealed messages between them pass through the same repository. Who can open that repository isn't known here, so don't call it private",
        "last_tried": when(&last["at_ms"]),
        "last_pushed": when(&last["pushed"]["at_ms"]),
        "problem": problem,
        "now": now,
    });
    if tidying {
        said["now"] =
            "tidying the repository; changes made since `last_tried` are pushed after that".into();
    }
    said
}

/// Where git pushes to for `remote`, a name or an address, with git's own rewriting applied.
fn push_url(bundle: &Path, remote: &str) -> Option<String> {
    let mut git = git_in(bundle);
    match remote.contains(['/', ':']) {
        // Despite its name it asks no other machine.
        true => git.args(["ls-remote", "--get-url", remote]),
        false => git.args(["remote", "get-url", "--push", remote]),
    };
    let url = run_until(git, None, GIT_ANSWERS_IN, &AtomicBool::new(false)).ok()?;
    Some(url.trim().to_string()).filter(|url| !url.is_empty())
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

/// How many other machines keep notes of running this agent, and when the last of them was heard from.
fn other_machines(report: &Value, now_ms: u64) -> Value {
    if report["unread"].is_string() {
        return json!({"count": null, "note": "not known: the notes its machines leave each other can't be read here now"});
    }
    let Some(copies) = report.as_array() else {
        return json!({"count": null, "note": "not known: machines hear of each other only through sync"});
    };
    if !copies.iter().any(|c| c["here"] == true) {
        return json!({"count": null, "note": "not known: this machine has no readable notes of the others"});
    }
    let others = copies
        .iter()
        .filter(|c| c["here"] != true && c["stopped"] != true);
    let others: Vec<_> = others.collect();
    let heard = others.iter().filter_map(|c| c["seen_s_ago"].as_u64()).min();
    json!({
        "count": others.len(),
        "note": "machines that share its notes and haven't said they stopped; one silent for long is dropped",
        "last_heard": heard.map(|s| format_iso8601_utc(now_ms.saturating_sub(s * 1000))),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn notes_that_cannot_be_read_are_not_taken_for_sync_that_is_off() {
        let unread = other_machines(&json!({"unread": "git: gone"}), 0);
        let off = other_machines(&json!({"off": "sync is off"}), 0);
        assert!(unread["count"].is_null() && off["count"].is_null());
        assert!(unread["note"].as_str().unwrap().contains("can't be read"));
        assert!(off["note"].as_str().unwrap().contains("only through sync"));
    }

    #[test]
    fn every_id_of_one_company_counts_once() {
        let ids = [
            "github-copilot",
            "copilot",
            "openai",
            "openai-codex",
            "minimax",
        ];
        let names: BTreeSet<String> = ids.map(|id| company(id.into())).into();
        let names: Vec<&str> = names.iter().map(String::as_str).collect();
        assert_eq!(names, ["GitHub (Copilot)", "OpenAI", "minimax"]);
    }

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
}
