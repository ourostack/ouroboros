//! `ouro-v2 memory search`, `obligations` and `sessions`, end to end over synthetic
//! bundles: what each prints as text and as `outcome/1` JSON, how each refuses, and that a secret
//! in a memory, a promise, a conversation or a typed word never reaches the output.

use ouro_arc::{ArcStore, InboundEvent, MEMORY_KINDS, SideEffectAttempt, bundle_db_path};
use ouro_cli::ax::validate_outcome;
use ouro_cli::{EXIT_DONE, EXIT_ERROR, EXIT_USAGE, Output, run};
use ouro_core::{ContentBlock, Message};
use ouro_mind::prompt::attach_turn_context;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, SystemTime};

/// Fake credentials shaped like real ones, planted in memories, promises and conversations.
const ANTHROPIC_KEY: &str = "sk-ant-abcdefghijklmnop1234";
const GITHUB_TOKEN: &str = "ghp_abcdefghijklmnopqrstuvwxyz0123456789";

/// 2026-01-01T00:00:00Z and 2026-06-01T00:00:00Z, in seconds.
const JAN_2026: u64 = 1_767_225_600;
const JUN_2026: u64 = 1_780_272_000;

fn write(root: &Path, rel: &str, text: &str) {
    let path = root.join(rel);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

/// A bundle on the offline synthetic model with two friends and no memory store yet.
fn bundle(dir: &Path) -> PathBuf {
    let root = dir.join("mem-agent.ouro");
    write(&root, ".gitignore", "state/\n");
    write(
        &root,
        "agent.json",
        &json!({
            "name": "mem-agent",
            "outward": {"provider": "synthetic", "model": "synthetic-1"},
            "inner": {"provider": "synthetic", "model": "synthetic-1"},
            "senses": {"cli": {"enabled": true}},
        })
        .to_string(),
    );
    write(&root, "psyche/SOUL.md", "Keep promises.");
    write(
        &root,
        "friends/jordan.json",
        &json!({"id": "jordan", "name": "Jordan"}).to_string(),
    );
    write(
        &root,
        "friends/sam.json",
        &json!({"id": "sam", "name": "Sam"}).to_string(),
    );
    root
}

/// `state/ouro.db` with an episode, two outward promises (one kept), an inner one, and a diary
/// page; a secret sits in the episode, the open promise and the diary.
fn seed_memory(root: &Path) {
    let store = ArcStore::open_bundle(root).unwrap();
    store
        .put_record(
            "episodes",
            "ep-coffee",
            &json!({
                "id": "ep-coffee",
                "timestamp": "2026-12-01T10:00:00Z",
                "kind": "turning_point",
                "summary": format!("Jordan settled the coffee order; the vendor key {ANTHROPIC_KEY} was pasted by mistake"),
                "whyItMattered": "the offsite needs coffee",
                "friendIds": ["jordan"],
            }),
        )
        .unwrap();
    store
        .put_record(
            "obligations",
            "obl-coffee",
            &json!({
                "id": "obl-coffee",
                "origin": {"friendId": "jordan", "channel": "cli", "key": "cli"},
                "content": "Send Jordan the coffee order summary",
                "note": format!("sign in with {GITHUB_TOKEN}"),
                "status": "pending",
                "createdAt": "2026-12-02T09:00:00Z",
                "updatedAt": "2026-12-02T09:00:00Z",
                "dueAt": "2026-12-05T17:00:00Z",
            }),
        )
        .unwrap();
    store
        .put_record(
            "obligations",
            "obl-book",
            &json!({
                "id": "obl-book",
                "origin": {"friendId": "sam", "channel": "cli", "key": "cli"},
                "content": "Return Sam's book about coffee",
                "status": "fulfilled",
                "createdAt": "2026-11-20T09:00:00Z",
                "updatedAt": "2026-11-25T09:00:00Z",
            }),
        )
        .unwrap();
    store
        .put_record(
            "obligations/inner",
            "obl-tidy",
            &json!({
                "id": "obl-tidy",
                "content": "Tidy the coffee notes",
                "status": "pending",
                "createdAt": "2026-12-03T09:00:00Z",
                "updatedAt": "2026-12-03T09:00:00Z",
            }),
        )
        .unwrap();
    write(
        root,
        "desk/_record/diary/2026-12-03.md",
        &format!(
            "# 2026-12-03\n\nPlanned the coffee tasting and kept {ANTHROPIC_KEY} out of it.\n"
        ),
    );
}

/// Saves `messages` as session `id`'s history, last changed `secs` after the Unix epoch.
/// Saved as the daemon does it: an id that isn't a plain file name gets a stand-in and a record.
fn save_session(root: &Path, id: &str, messages: &[Message], secs: u64) {
    let mut name = id.replace(':', "_");
    if name != id {
        let hash = format!("{:x}", Sha256::digest(id.as_bytes()));
        name = format!("{name}-{}", &hash[..8]);
        let record = json!({"session_id": id}).to_string();
        write(root, &format!("state/session-ids/{name}.json"), &record);
    }
    let rel = format!("state/sessions/{name}.history.json");
    write(root, &rel, &serde_json::to_string(messages).unwrap());
    let file = std::fs::File::options()
        .write(true)
        .open(root.join(&rel))
        .unwrap();
    file.set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(secs))
        .unwrap();
}

/// A conversation in which the user pastes a key and the agent makes a promise.
fn coffee_chat() -> Vec<Message> {
    vec![
        Message::user_text(format!(
            "Can you send me the coffee order summary? The vendor key is {ANTHROPIC_KEY}"
        )),
        Message::assistant_text("I'll send you the coffee order summary by Friday."),
    ]
}

fn isolated(exe: impl AsRef<std::ffi::OsStr>, home: &Path) -> Command {
    let mut cmd = Command::new(exe);
    cmd.env_clear()
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env("TMPDIR", home)
        .env("TEMP", home)
        .env("TMP", home)
        .current_dir(home)
        .stdin(Stdio::null());
    cmd
}

fn call(args: &[&str]) -> Output {
    let out = if args.first() == Some(&"sessions")
        && let Some(bundle) = args.windows(2).find(|pair| pair[0] == "--bundle")
    {
        // A descriptor would let even the CLI usage counter contact a running daemon.
        let root = Path::new(bundle[1]);
        assert!(root.is_absolute() && !root.join("state/daemon.json").exists());
        let home = tempfile::tempdir().unwrap();
        let output = isolated(env!("CARGO_BIN_EXE_ouro-v2"), home.path())
            .args(args)
            .output()
            .unwrap();
        assert!(!home.path().join(".ouro-cli/machine.json").exists());
        Output {
            exit: output.status.code().unwrap(),
            stdout: String::from_utf8(output.stdout).unwrap(),
            stderr: String::from_utf8(output.stderr).unwrap(),
        }
    } else {
        let owned: Vec<String> = args.iter().map(|s| (*s).to_string()).collect();
        run(&owned, &mut Cursor::new(Vec::new()))
    };
    assert_no_secret(&out.stdout);
    assert_no_secret(&out.stderr);
    out
}

/// Runs `args` with `--json`: one line on stdout, nothing on stderr, a valid `outcome/1`.
fn call_json(args: &[&str]) -> (Output, Value) {
    let mut args = args.to_vec();
    args.push("--json");
    let out = call(&args);
    assert!(out.stderr.is_empty(), "{out:?}");
    assert_eq!(out.stdout.lines().count(), 1, "{out:?}");
    let v: Value = serde_json::from_str(&out.stdout).unwrap();
    let problems = validate_outcome(&v);
    assert!(problems.is_empty(), "{problems:?} in {v}");
    (out, v)
}

fn assert_no_secret(text: &str) {
    for secret in [ANTHROPIC_KEY, GITHUB_TOKEN, "sk-ant-", "ghp_"] {
        assert!(!text.contains(secret), "`{secret}` leaked into: {text}");
    }
}

/// A text-mode refusal: one line on stderr, `ouro-v2: <thing>: <problem>. Fix: <fix>.`
fn assert_one_line_refusal(out: &Output, exit: i32) {
    assert_eq!(out.exit, exit, "{out:?}");
    assert!(out.stdout.is_empty(), "{out:?}");
    assert_eq!(out.stderr.lines().count(), 1, "{out:?}");
    assert!(
        out.stderr.starts_with("ouro-v2: ") && out.stderr.contains(". Fix: "),
        "{}",
        out.stderr
    );
}

fn ids(list: &Value) -> Vec<&str> {
    list.as_array()
        .unwrap()
        .iter()
        .map(|item| item["id"].as_str().unwrap())
        .collect()
}

#[test]
fn help_lists_the_three_commands_with_their_words_flags_and_ranges() {
    let catalog: Value = serde_json::from_str(&call(&["help", "--json"]).stdout).unwrap();
    let command = |name: &str| {
        catalog["commands"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["name"] == name)
            .cloned()
            .unwrap_or_else(|| panic!("help --json has no `{name}`"))
    };

    let search = command("memory search");
    assert_eq!(
        search["usage"],
        format!(
            "ouro-v2 memory search <query...> [--bundle <bundle>] [--agent <agent>] [--kind {}] [--limit <N>]",
            MEMORY_KINDS.join("|")
        )
    );
    assert_eq!(search["readOnly"], true);
    assert_eq!(search["effect"], "private");
    assert_eq!(search["args"][0]["name"], "query");
    assert_eq!(search["args"][0]["required"], true);
    assert_eq!(search["args"][0]["rest"], true);
    let schema = &search["inputSchema"];
    assert_eq!(schema["required"], json!(["query"]));
    assert_eq!(schema["properties"]["query"]["type"], "string");
    assert_eq!(schema["properties"]["kind"]["enum"], json!(MEMORY_KINDS));
    assert_eq!(schema["properties"]["limit"]["type"], "number");
    assert_eq!(schema["properties"]["limit"]["minimum"], 1);
    assert_eq!(schema["properties"]["limit"]["maximum"], 30);
    let limit_flag = search["flags"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["name"] == "--limit")
        .unwrap();
    assert_eq!(limit_flag["type"], "number");
    assert_eq!(limit_flag["maximum"], 30);

    let obligations = command("obligations");
    assert_eq!(
        obligations["usage"],
        "ouro-v2 obligations [--bundle <bundle>] [--agent <agent>] [--show <promise-id>] [--status pending|closed|all] [--friend <friend>] [--to <friend>] [--all] [--limit <N>]"
    );
    assert_eq!(obligations["aliases"], json!(["promises"]));
    assert_eq!(obligations["readOnly"], true);
    assert_eq!(obligations["args"], json!([]));
    for code in [
        "friend_not_found",
        "friend_ambiguous",
        "obligation_not_found",
        "arc_store_error",
    ] {
        assert!(
            obligations["refusals"]
                .as_array()
                .unwrap()
                .contains(&json!(code)),
            "{code}"
        );
    }

    let sessions = command("sessions");
    assert_eq!(
        sessions["usage"],
        "ouro-v2 sessions [<session-id>] [--bundle <bundle>] [--agent <agent>] [--show <session-id>] [--session <session-id>] [--message <message-id>] [--limit <N>]"
    );
    assert_eq!(sessions["readOnly"], true);
    assert_eq!(
        sessions["inputSchema"]["properties"]["limit"]["maximum"],
        200
    );

    assert!(
        catalog["commands"]
            .as_array()
            .unwrap()
            .iter()
            .all(|c| c["name"] != "reflect"),
        "no command reflects on a session for the agent"
    );

    // Every example parses: run against a bundle that is not there, each fails on the bundle.
    let dir = tempfile::tempdir().unwrap();
    let missing = dir.path().join("missing.ouro");
    for name in ["memory search", "obligations", "sessions"] {
        let example = command(name)["example"].as_str().unwrap().to_string();
        let mut args: Vec<&str> = example.split_whitespace().skip(1).collect();
        args.extend(["--bundle", missing.to_str().unwrap()]);
        let out = call(&args);
        assert_eq!(out.exit, EXIT_ERROR, "{example}: {out:?}");
        assert!(
            out.stdout.contains("bundle_unreadable"),
            "{example}: {out:?}"
        );
    }

    let text = call(&["help"]).stdout;
    for name in ["memory search", "obligations", "sessions"] {
        assert!(
            text.lines()
                .any(|line| line.starts_with(&format!("{name} "))),
            "{text}"
        );
    }
}

#[test]
fn first_guess_session_and_obligation_selectors_work_and_reject_conflicts() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    seed_memory(&root);
    save_session(&root, "texts-sam", &coffee_chat(), JUN_2026);
    let b = root.to_str().unwrap();
    let (_, expected) = call_json(&["sessions", "--show", "texts-sam", "--bundle", b]);
    for selector in [&["texts-sam"][..], &["--session", "texts-sam"]] {
        let mut args = vec!["sessions"];
        args.extend_from_slice(selector);
        args.extend_from_slice(&["--bundle", b]);
        let (out, result) = call_json(&args);
        assert_eq!(out.exit, EXIT_DONE);
        assert_eq!(result["data"], expected["data"]);
    }
    let (out, result) = call_json(&["obligations", "--all", "--to", "Sam", "--bundle", b]);
    assert_eq!(out.exit, EXIT_DONE);
    assert_eq!(ids(&result["data"]["obligations"]), ["obl-book"]);
    for args in [
        &["sessions", "texts-sam", "--show", "other"][..],
        &["sessions", "--session", "texts-sam", "--show", "other"],
        &["obligations", "--all", "--status", "pending"],
        &["obligations", "--all=false"],
        &["obligations", "--all=garbage"],
        &["obligations", "--to", "Sam", "--friend", "jordan"],
    ] {
        assert_eq!(call(args).exit, EXIT_USAGE, "{args:?}");
    }
}

#[test]
fn memory_search_ranks_cites_and_redacts_as_look_up_does() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    seed_memory(&root);
    let b = root.to_str().unwrap();

    let (out, v) = call_json(&["memory", "search", "coffee", "order", "--bundle", b]);
    assert_eq!(out.exit, EXIT_DONE);
    assert_eq!(v["action"], "memory search");
    assert_eq!(v["state"], "done");
    assert_eq!(v["target"], json!({"kind": "agent", "id": "mem-agent"}));
    let data = &v["data"];
    assert_eq!(data["query"], "coffee order");
    assert_eq!(
        data["order"],
        "newest first where every word matches, then warnings and close ones"
    );
    assert_eq!(data["db_present"], true);
    assert_eq!(data["limit"], 10);
    let hits = data["hits"].as_array().unwrap();
    assert_eq!(data["hit_count"], json!(hits.len()));
    let cites: Vec<&str> = hits.iter().map(|h| h["cite"].as_str().unwrap()).collect();
    assert!(
        cites.contains(&"[episode:ep-coffee 2026-12-01]"),
        "{cites:?}"
    );
    assert!(
        cites
            .iter()
            .any(|c| c.starts_with("[obligation:obl-coffee status=pending")),
        "{cites:?}"
    );
    let episode = hits.iter().find(|h| h["id"] == "ep-coffee").unwrap();
    assert_eq!(
        episode["title"],
        "Jordan settled the coffee order; the vendor key [REDACTED:anthropic] was pasted by mistake"
    );
    assert_eq!(
        v["summary"],
        format!("{} memories match `coffee order`", hits.len())
    );

    let text = call(&["memory", "search", "coffee", "order", "--bundle", b]);
    assert_eq!(text.exit, EXIT_DONE);
    assert!(text.stderr.is_empty());
    let lines: Vec<&str> = text.stdout.lines().collect();
    assert_eq!(
        lines[0],
        format!(
            "{} memories match `coffee order`, newest first where every word matches, then warnings and close ones:",
            hits.len()
        )
    );
    assert!(
        lines.contains(&"  [episode:ep-coffee 2026-12-01] Jordan settled the coffee order; the vendor key [REDACTED:anthropic] was pasted by mistake (newer entry: 2026-12-02)"),
        "{}",
        text.stdout
    );

    // --kind keeps to one kind of memory, the closed promise included.
    let (_, v) = call_json(&[
        "memory",
        "search",
        "coffee",
        "--kind",
        "obligations",
        "--bundle",
        b,
    ]);
    let hits = v["data"]["hits"].as_array().unwrap();
    assert_eq!(v["data"]["kind"], "obligations");
    let mut found = ids(&v["data"]["hits"]);
    found.sort_unstable();
    assert_eq!(found, ["obl-book", "obl-coffee"]);
    assert!(hits.iter().all(|h| h["kind"] == "obligations"), "{hits:?}");
    assert_eq!(v["summary"], "2 memories in obligations match `coffee`");

    // The diary is memory too, its secret redacted.
    let (_, v) = call_json(&[
        "memory", "search", "tasting", "--kind", "diary", "--bundle", b,
    ]);
    let hits = v["data"]["hits"].as_array().unwrap();
    assert_eq!(hits.len(), 1, "{v}");
    assert_eq!(hits[0]["kind"], "diary");

    // --limit caps the hits.
    let (_, v) = call_json(&["memory", "search", "coffee", "--limit", "1", "--bundle", b]);
    assert_eq!(v["data"]["hits"].as_array().unwrap().len(), 1);
    assert_eq!(v["data"]["limit"], 1);
    assert_eq!(v["summary"], "1 memory matches `coffee`");

    // Nothing found under --kind suggests searching every kind.
    let (_, v) = call_json(&[
        "memory", "search", "kayak", "--kind", "cares", "--bundle", b,
    ]);
    assert_eq!(v["data"]["hit_count"], 0);
    assert_eq!(v["summary"], "nothing in cares matches `kayak`");
    let next = v["next"][0]["command"].as_str().unwrap();
    assert!(
        next.starts_with("ouro-v2 memory search kayak --bundle ") && next.ends_with(" --json"),
        "{next}"
    );
    let text = call(&[
        "memory", "search", "kayak", "--kind", "cares", "--bundle", b,
    ]);
    assert_eq!(
        text.stdout,
        "nothing in cares matches `kayak`; try other words, or drop --kind\n"
    );
}

/// Sam's text about the hens arrives over A2A, as in the job where agents searched for `hens` and
/// were told nothing matched.
#[test]
fn memory_search_finds_words_anywhere_in_a_message_and_says_how_to_read_it_whole() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    write(
        &root,
        "friends/sam.json",
        &json!({
            "id": "sam",
            "name": "Sam",
            "trustLevel": "friend",
            "externalIds": [{"provider": "a2a", "externalId": "sam-phone", "linkedAt": "2026-01-01T00:00:00Z"}],
        })
        .to_string(),
    );
    let b = root.to_str().unwrap();
    let store = ArcStore::open_bundle(&root).unwrap();
    let deliver = |id: &str, chat: &str, sender: &str, text: &str, secs: u64| {
        let key = format!("a2a:{chat}:{id}");
        let payload = json!({"session": chat, "params": {
            "transport": "a2a",
            "conversation_id": chat,
            "sender_external_id": sender,
            "content_blocks": [{"kind": "text", "text": text}],
            "transport_meta": {"message_id": id},
        }});
        let event = InboundEvent {
            idempotency_key: &key,
            transport: "a2a",
            payload: &payload,
        };
        store.record_inbound(&event, secs * 1000).unwrap();
    };
    let long = format!(
        "Notes for the week.\n\n{}Please shut the Hens in before dark.\n",
        "Water the tomatoes, then sweep the porch.\n".repeat(200)
    );
    deliver("m1", "sam-chat", "sam-phone", &long, JAN_2026);

    let (out, v) = call_json(&["memory", "search", "hens", "--bundle", b]);
    assert_eq!(out.exit, EXIT_DONE);
    assert_eq!(v["summary"], "1 message matches `hens`");
    let data = &v["data"];
    assert_eq!(data["hit_count"], 0);
    assert_eq!(data["message_count"], 1);
    assert_eq!(data["more_messages"], false);
    let message = &data["messages"][0];
    assert_eq!(message["session"], "sam-chat");
    assert_eq!(message["from"], "Sam");
    assert_eq!(message["at"], "2026-01-01T00:00:00Z");
    let excerpt = message["excerpt"].as_str().unwrap();
    assert!(
        excerpt.starts_with("...") && excerpt.ends_with("Please shut the Hens in before dark."),
        "{excerpt}"
    );
    let whole = message["whole"].as_str().unwrap();
    // A Windows path is quoted for the shell.
    let words: Vec<&str> = whole
        .split(' ')
        .skip(1)
        .map(|word| word.trim_matches(['\'', '"']))
        .collect();
    assert_eq!(call(&words).stdout, long);
    let text = call(&["memory", "search", "hens", "--bundle", b]).stdout;
    assert!(
        text.starts_with("1 message matches `hens`, newest first:\n  [message 2026-01-01] from Sam in session `sam-chat`\n"),
        "{text}"
    );
    assert!(text.contains(excerpt), "{text}");
    assert!(text.contains(&format!("      whole: {whole}\n")), "{text}");

    // What the agent sent counts, and a sender no friend has goes by their id.
    store
        .begin_side_effect_with_payload(
            &SideEffectAttempt {
                idempotency_key: "out:reply",
                action: "sense.outbound",
                digest: "d",
                supports_idempotency: true,
                can_reconcile: false,
            },
            &json!({"transport": "a2a", "conversation_id": "sam-chat", "text": "The hens are in.", "kind": "message"}),
            None,
            JAN_2026 * 1000 + 1,
        )
        .unwrap();
    let receipt = json!({"delivered_at": JAN_2026 * 1000 + 1, "external_message_id": "r1"});
    store
        .record_receipt("out:reply", &receipt, JAN_2026 * 1000 + 1)
        .unwrap();
    deliver(
        "m2",
        "pat-chat",
        "pat-phone",
        &format!("The hens' door code is {GITHUB_TOKEN}"),
        JUN_2026,
    );
    let (_, v) = call_json(&["memory", "search", "HENS", "--bundle", b]);
    let messages = v["data"]["messages"].as_array().unwrap();
    let from: Vec<&str> = messages
        .iter()
        .map(|m| m["from"].as_str().unwrap())
        .collect();
    assert_eq!(from, ["pat-phone", "mem-agent", "Sam"]);
    assert_eq!(
        messages[0]["excerpt"],
        "The hens' door code is [REDACTED:github]"
    );
    assert_no_secret(&v.to_string());
    let (_, v) = call_json(&["memory", "search", "abcdefghijkl", "--bundle", b]);
    assert_no_secret(&v.to_string());

    // --limit caps messages too, and the reply says there are more.
    let (_, v) = call_json(&["memory", "search", "hens", "--limit", "1", "--bundle", b]);
    assert_eq!(v["data"]["messages"].as_array().unwrap().len(), 1);
    assert_eq!(v["data"]["more_messages"], true);
    let text = call(&["memory", "search", "hens", "--limit", "1", "--bundle", b]).stdout;
    assert!(
        text.contains("  … and more messages; `--limit 30` shows up to 30\n"),
        "{text}"
    );
    for i in 0..30 {
        deliver(
            &format!("n{i}"),
            "pat-chat",
            "pat-phone",
            "hens again",
            JUN_2026 + i,
        );
    }
    let text = call(&["memory", "search", "hens", "--limit", "30", "--bundle", b]).stdout;
    assert!(
        text.contains("  … and more messages; add a word to narrow them\n"),
        "{text}"
    );

    // Every word has to be there, and only where a word starts.
    let text = call(&["memory", "search", "hens", "kayak", "--bundle", b]).stdout;
    assert_eq!(
        text,
        "nothing matches `hens kayak`; try other words, or fewer, since a message is found only when it has them all\n"
    );
    let text = call(&["memory", "search", "ens", "--bundle", b]).stdout;
    assert_eq!(text, "nothing matches `ens`; try other words\n");

    let link = "https://plans.example/s/q7Zt0VbX3nLrK9dYwP2mHs5GfTcJ8uEaR4iNoB1xQ";
    deliver(
        "private-plan",
        "sam-chat",
        "sam-phone",
        &format!("The private plan is at {link}"),
        JUN_2026,
    );
    let (_, seen) = call_json(&["memory", "search", "private", "plan", "--bundle", b]);
    assert_eq!(seen["data"]["message_count"], 1, "{seen}");
    assert!(
        seen["data"]["messages"][0]["excerpt"]
            .as_str()
            .unwrap()
            .contains("/s/[REDACTED:link-key]"),
        "{seen}"
    );
    assert!(!seen.to_string().contains("q7Zt0VbX3nLr"), "{seen}");
    assert!(
        seen["data"]["hidden"]
            .as_str()
            .unwrap()
            .contains("sessions --message"),
        "{seen}"
    );
    let whole = seen["data"]["messages"][0]["whole"].as_str().unwrap();
    let words: Vec<&str> = whole
        .split(' ')
        .skip(1)
        .map(|word| word.trim_matches(['\'', '"']))
        .collect();
    assert!(call(&words).stdout.contains(link));

    // A coding tool's message has no sender's id, but its session says whose it is.
    let payload = json!({"session": "mcp:sam:tool", "message": "Is the canoe dry?"});
    let event = InboundEvent {
        idempotency_key: "cli:canoe",
        transport: "cli",
        payload: &payload,
    };
    store.record_inbound(&event, JUN_2026 * 1000).unwrap();
    let (_, v) = call_json(&["memory", "search", "canoe", "--bundle", b]);
    assert_eq!(v["data"]["messages"][0]["from"], "Sam", "{v}");

    // A memory and a message answer together; --kind keeps to that memory.
    drop(store);
    seed_memory(&root);
    let store = ArcStore::open_bundle(&root).unwrap();
    let payload = json!({"session": "sam-chat", "message": "Where is the tasting?"});
    let event = InboundEvent {
        idempotency_key: "cli:sam-chat:t1",
        transport: "cli",
        payload: &payload,
    };
    store.record_inbound(&event, JUN_2026 * 1000).unwrap();
    drop(store);
    let (_, v) = call_json(&["memory", "search", "tasting", "--bundle", b]);
    assert_eq!(v["summary"], "1 memory and 1 message match `tasting`");
    assert_eq!(v["data"]["messages"][0]["from"], Value::Null);
    let text = call(&["memory", "search", "tasting", "--bundle", b]).stdout;
    assert!(
        text.contains(
            "  [message 2026-06-01] in session `sam-chat`\n      Where is the tasting?\n"
        ),
        "{text}"
    );
    let (_, v) = call_json(&[
        "memory", "search", "tasting", "--kind", "diary", "--bundle", b,
    ]);
    assert_eq!(v["summary"], "1 memory in diary matches `tasting`");
    assert_eq!(v["data"]["messages"], json!([]));
}

#[test]
fn memory_search_and_obligations_without_a_store_say_so_and_create_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    let b = root.to_str().unwrap();

    let (out, v) = call_json(&["memory", "search", "coffee", "--bundle", b]);
    assert_eq!(out.exit, EXIT_DONE);
    assert_eq!(v["state"], "done");
    assert_eq!(v["data"]["db_present"], false);
    assert_eq!(v["data"]["hits"], json!([]));
    assert_eq!(v["postcondition"]["holds"], true);
    let next = v["next"][0]["command"].as_str().unwrap();
    assert!(next.starts_with("ouro-v2 migrate-arc --bundle "), "{next}");

    let (_, v) = call_json(&["obligations", "--bundle", b]);
    assert_eq!(v["data"]["db_present"], false);
    assert_eq!(v["data"]["obligations"], json!([]));
    assert_eq!(v["data"]["count"], 0);

    let text = call(&["obligations", "--bundle", b]);
    assert_eq!(
        text.stdout,
        "no open promises: mem-agent has no memory store yet (no state/ouro.db)\n"
    );
    assert!(!bundle_db_path(&root).exists());
}

#[test]
fn memory_search_refuses_missing_words_and_bad_limits_as_usage() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    seed_memory(&root);
    let b = root.to_str().unwrap();

    let refusals: [&[&str]; 6] = [
        &["memory", "search", "--bundle", b],
        &["memory", "search", "   ", "--bundle", b],
        &["memory", "search", "coffee", "--limit", "0", "--bundle", b],
        &["memory", "search", "coffee", "--limit", "31", "--bundle", b],
        &[
            "memory", "search", "coffee", "--limit", "many", "--bundle", b,
        ],
        &[
            "memory", "search", "coffee", "--kind", "dreams", "--bundle", b,
        ],
    ];
    for args in refusals {
        let (out, v) = call_json(args);
        assert_eq!(out.exit, EXIT_USAGE, "{args:?}");
        assert_eq!(v["state"], "refused", "{args:?}");
        assert_eq!(v["error"]["code"], "usage", "{args:?}");
        assert_one_line_refusal(&call(args), EXIT_USAGE);
    }

    let (_, v) = call_json(&["memory", "search", "--bundle", b]);
    assert_eq!(v["error"]["thing"], "memory search");
    assert_eq!(v["error"]["problem"], "needs <query>");
    assert!(
        v["error"]["fix"]
            .as_str()
            .unwrap()
            .starts_with("put the query after `memory search`, e.g. `ouro-v2 memory search "),
        "{v}"
    );

    let (_, v) = call_json(&["memory", "search", "coffee", "--limit", "31", "--bundle", b]);
    assert_eq!(v["error"]["thing"], "--limit");
    assert_eq!(
        v["error"]["problem"],
        "`31` is not a whole number from 1 to 30"
    );
    assert_eq!(
        v["error"]["fix"],
        "pass a whole number from 1 to 30, e.g. `--limit 30`; see `ouro-v2 memory search --help` for usage"
    );
    let (_, v) = call_json(&["memory", "search", "coffee", "--limit", "0", "--bundle", b]);
    assert_eq!(
        v["error"]["fix"],
        "pass a whole number from 1 to 30, e.g. `--limit 1`; see `ouro-v2 memory search --help` for usage"
    );

    // The query is words, not a flag.
    let (_, v) = call_json(&["memory", "search", "--query", "coffee", "--bundle", b]);
    assert_eq!(v["error"]["code"], "usage");
    assert!(
        v["error"]["fix"]
            .as_str()
            .unwrap()
            .starts_with("drop `--query`: `memory search` takes the query as a word"),
        "{v}"
    );

    // `memory <words>` points at `memory search`.
    let out = call(&["memory", "coffee"]);
    assert_one_line_refusal(&out, EXIT_USAGE);
    assert!(
        out.stderr.contains("`ouro-v2 memory search`"),
        "{}",
        out.stderr
    );

    // A secret typed where a number goes is repeated only redacted.
    let (_, v) = call_json(&[
        "memory",
        "search",
        "coffee",
        "--limit",
        ANTHROPIC_KEY,
        "--bundle",
        b,
    ]);
    assert_eq!(
        v["error"]["problem"],
        "`[REDACTED:anthropic]` is not a whole number from 1 to 30"
    );
    assert_one_line_refusal(
        &call(&["memory", "search", "coffee", "--limit", ANTHROPIC_KEY]),
        EXIT_USAGE,
    );
}

#[test]
fn obligations_lists_open_promises_by_default_and_filters_by_status_and_friend() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    seed_memory(&root);
    let b = root.to_str().unwrap();

    let (out, v) = call_json(&["obligations", "--bundle", b]);
    assert_eq!(out.exit, EXIT_DONE);
    assert_eq!(v["action"], "obligations");
    assert_eq!(v["summary"], "2 open promises");
    let data = &v["data"];
    assert_eq!(data["status"], "pending");
    assert_eq!(data["order"], "newest first");
    assert_eq!(data["count"], 2);
    assert_eq!(data["more"], false);
    assert_eq!(data["db_present"], true);
    assert_eq!(ids(&data["obligations"]), ["obl-tidy", "obl-coffee"]);
    let tidy = &data["obligations"][0];
    assert_eq!(tidy["lane"], "inner");
    assert_eq!(tidy["kind"], "obligations/inner");
    let coffee = &data["obligations"][1];
    assert_eq!(coffee["lane"], "outward");
    assert_eq!(coffee["open"], true);
    assert_eq!(coffee["friend_ids"], json!(["jordan"]));
    assert_eq!(coffee["cite"], "[obligation:obl-coffee status=pending]");

    let text = call(&["obligations", "--bundle", b]);
    let lines: Vec<&str> = text.stdout.lines().collect();
    assert_eq!(lines[0], "2 open promises, newest first:");
    assert_eq!(
        lines[2],
        format!(
            "  [obligation:obl-coffee status=pending] Send Jordan the coffee order summary, due {}, to jordan",
            coffee["due"].as_str().unwrap()
        )
    );

    let (_, v) = call_json(&["obligations", "--status", "closed", "--bundle", b]);
    assert_eq!(ids(&v["data"]["obligations"]), ["obl-book"]);
    assert_eq!(v["summary"], "1 closed promise");

    let (_, v) = call_json(&["obligations", "--status", "all", "--bundle", b]);
    assert_eq!(
        ids(&v["data"]["obligations"]),
        ["obl-tidy", "obl-coffee", "obl-book"]
    );
    assert_eq!(v["summary"], "3 promises");

    // --friend takes an id, or a name only one friend has.
    let (_, v) = call_json(&["obligations", "--friend", "jordan", "--bundle", b]);
    assert_eq!(ids(&v["data"]["obligations"]), ["obl-coffee"]);
    assert_eq!(v["data"]["friend"]["id"], "jordan");
    assert_eq!(v["summary"], "1 open promise to Jordan");
    let (_, v) = call_json(&[
        "obligations",
        "--friend",
        "Sam",
        "--status",
        "all",
        "--bundle",
        b,
    ]);
    assert_eq!(ids(&v["data"]["obligations"]), ["obl-book"]);

    let (out, v) = call_json(&["obligations", "--friend", "nobody", "--bundle", b]);
    assert_eq!(out.exit, EXIT_ERROR);
    assert_eq!(v["state"], "failed");
    assert_eq!(v["error"]["code"], "friend_not_found");
    assert_eq!(v["error"]["thing"], "--friend nobody");
    assert_eq!(v["error"]["problem"], "no friend matches `nobody`");
    let fix = v["error"]["fix"].as_str().unwrap();
    assert!(
        fix.contains("`jordan` (Jordan)") && fix.contains("`sam` (Sam)"),
        "{fix}"
    );
    assert_one_line_refusal(
        &call(&["obligations", "--friend", "nobody", "--bundle", b]),
        EXIT_ERROR,
    );

    // A name two friends share asks for the id.
    write(
        &root,
        "friends/alex-a.json",
        &json!({"id": "alex-a", "name": "Alex"}).to_string(),
    );
    write(
        &root,
        "friends/alex-b.json",
        &json!({"id": "alex-b", "name": "Alex"}).to_string(),
    );
    let (out, v) = call_json(&["obligations", "--friend", "Alex", "--bundle", b]);
    assert_eq!(out.exit, EXIT_ERROR);
    assert_eq!(v["error"]["code"], "friend_ambiguous");
    let problem = v["error"]["problem"].as_str().unwrap();
    assert!(
        problem.contains("could mean more than one friend")
            && problem.contains("alex-a")
            && problem.contains("alex-b"),
        "{problem}"
    );
    assert_eq!(v["error"]["fix"], "pass the friend id");

    // `promises` is the same command.
    let (_, v) = call_json(&["promises", "--bundle", b]);
    assert_eq!(v["action"], "obligations");
    assert_eq!(ids(&v["data"]["obligations"]), ["obl-tidy", "obl-coffee"]);

    // A cut list says there is more and how to see it.
    let (_, v) = call_json(&[
        "obligations",
        "--status",
        "all",
        "--limit",
        "1",
        "--bundle",
        b,
    ]);
    assert_eq!(v["data"]["count"], 1);
    assert_eq!(v["data"]["more"], true);
    let next = v["next"][0]["command"].as_str().unwrap();
    assert!(
        next.starts_with("ouro-v2 obligations --status all --limit 200 --bundle "),
        "{next}"
    );
}

#[test]
fn obligations_large_limits_return_requested_filtered_promises_and_report_more() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    let store = ArcStore::open_bundle(&root).unwrap();
    for i in 0..200 {
        store
            .put_record(
                "obligations",
                &format!("promise-{i:03}"),
                &json!({
                    "id": format!("promise-{i:03}"),
                    "origin": {"friendId": "sam"},
                    "content": format!("Promise {i}"),
                    "status": "pending",
                    "createdAt": "2026-12-01T10:00:00Z",
                }),
            )
            .unwrap();
    }
    drop(store);
    let b = root.to_str().unwrap();
    for n in [100, 200] {
        let value = n.to_string();
        let args = [
            "obligations",
            "--friend",
            "Sam",
            "--status",
            "all",
            "--limit",
            &value,
            "--bundle",
            b,
        ];
        let (out, v) = call_json(&args);
        assert_eq!(out.exit, EXIT_DONE, "{v}");
        assert_eq!(v["data"]["limit"], n);
        assert_eq!(v["data"]["count"], n);
        assert_eq!(v["data"]["more"], n < 200);
        assert_eq!(v["data"]["obligations"].as_array().unwrap().len(), n);
        assert_eq!(call(&args).stdout.contains("and more"), n < 200);
        assert!(!v["next"].as_array().unwrap().is_empty());
    }
    let store = ArcStore::open_bundle(&root).unwrap();
    store
        .put_record(
            "obligations",
            "promise-200",
            &json!({
                "id": "promise-200",
                "origin": {"friendId": "sam"},
                "content": "One more promise",
                "status": "pending",
                "createdAt": "2026-12-01T10:00:00Z",
            }),
        )
        .unwrap();
    drop(store);
    let (_, v) = call_json(&[
        "obligations",
        "--friend",
        "Sam",
        "--status",
        "all",
        "--limit",
        "200",
        "--bundle",
        b,
    ]);
    assert_eq!(v["data"]["count"], 200);
    assert_eq!(v["data"]["more"], true);
    for value in ["0", "-1", "many", "201"] {
        assert_eq!(
            call(&["obligations", "--limit", value, "--bundle", b]).exit,
            EXIT_USAGE
        );
    }
}

#[test]
fn obligations_show_gives_one_promise_whole() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    let b = root.to_str().unwrap();
    let show = |id: &str| call_json(&["obligations", "--show", id, "--bundle", b]);

    let (out, v) = show("obl-coffee");
    assert_eq!(out.exit, EXIT_ERROR);
    assert_eq!(v["error"]["code"], "obligation_not_found");
    let fix = v["error"]["fix"].as_str().unwrap();
    assert!(fix.contains("ouro-v2 migrate-arc"), "{fix}");

    seed_memory(&root);
    save_session(&root, "cli", &coffee_chat(), JUN_2026);
    let put = |kind: &str, body: Value| {
        let store = ArcStore::open_bundle(&root).unwrap();
        store
            .put_record(kind, body["id"].as_str().unwrap(), &body)
            .unwrap();
    };

    // Made up: it opens nothing. A list hides its key, and `--show` with the id reads it whole.
    let link = "https://plans.example/s/q7Zt0VbX3nLrK9dYwP2mHs5GfTcJ8uEaR4iNoB1xQ";
    put(
        "obligations",
        json!({"id": "plan-link", "content": format!("Update {link}"), "status": "pending",
               "createdAt": "2026-12-02T09:00:00Z"}),
    );
    let (out, v) = show("plan-link");
    assert_eq!(out.exit, EXIT_DONE);
    assert_eq!(v["data"]["promise"], format!("Update {link}"));
    let text = call(&["obligations", "--show", "plan-link", "--bundle", b]).stdout;
    assert!(text.contains(link), "{text}");
    for args in [
        &["obligations", "--bundle", b][..],
        &["obligations", "--status", "all", "--bundle", b],
        &["memory", "search", "update", "--bundle", b],
    ] {
        let (_, v) = call_json(args);
        let how = v["data"]["hidden"].as_str().unwrap_or_default();
        assert!(how.contains("ouro-v2 obligations --show"), "{args:?}: {v}");
        for text in [v.to_string(), call(args).stdout] {
            assert!(text.contains("/s/[REDACTED:link-key]"), "{args:?}: {text}");
            assert!(text.contains(how), "{args:?}: {text}");
            assert!(!text.contains("q7Zt0VbX3nLr"), "{args:?}: {text}");
        }
    }

    // The list leads to it, and it leads to the conversation it was made in.
    let (_, v) = call_json(&["obligations", "--friend", "jordan", "--bundle", b]);
    let next = v["next"][0]["command"].as_str().unwrap();
    assert!(
        next.starts_with("ouro-v2 obligations --show obl-coffee --bundle "),
        "{next}"
    );
    let text = call(&["obligations", "--show", "obl-coffee", "--bundle", b]);
    assert_eq!(
        text.stdout,
        "[obligation:obl-coffee status=pending]:\n  Promise: Send Jordan the coffee order summary\n  To: Jordan\n  Made: 2026-12-02T09:00:00Z\n  In conversation: cli\n  Due: 2026-12-05T17:00:00Z\n  Latest note: sign in with [REDACTED:github]\n"
    );
    for id in [
        "obl-coffee",
        "obligation:obl-coffee",
        "[obligation:obl-coffee status=pending]",
    ] {
        let (out, v) = show(id);
        assert_eq!(out.exit, EXIT_DONE);
        assert_eq!(v["summary"], "promise `obl-coffee`, open");
        assert_eq!(v["target"]["id"], "obl-coffee");
        assert_eq!(v["data"]["open"], true);
        assert_eq!(v["data"]["friend"]["name"], "Jordan");
        assert_eq!(v["data"]["record"]["dueAt"], "2026-12-05T17:00:00Z");
        let next = v["next"][0]["command"].as_str().unwrap();
        assert!(
            next.starts_with("ouro-v2 sessions --show cli --bundle "),
            "{next}"
        );
    }

    // What a person asked for: their words, what is left, and what was to keep it.
    put(
        "obligations",
        json!({
            "id": "obl-asked",
            "origin": {"friendId": "sam", "channel": "session", "key": "gone-chat"},
            "content": "Order coffee",
            "words": "can you order the coffee\nand cups?",
            "steps": [{"step": "coffee", "done": "order 12"}, {"step": "cups", "done": null}],
            "status": "asked",
            "createdAt": "2026-12-03T09:00:00Z",
            "keptBy": "coffee/order",
        }),
    );
    assert_eq!(
        call(&["obligations", "--show", "obl-asked", "--bundle", b]).stdout,
        "[obligation:obl-asked status=asked]:\n  Promise: Order coffee\n  Asked for, in their words: can you order the coffee\n    and cups?\n  To: Sam\n  Step done: coffee (order 12)\n  Step left: cups\n  Made: 2026-12-03T09:00:00Z\n  In conversation: gone-chat\n  Kept by: coffee/order\n"
    );
    let (_, v) = show("obl-asked");
    assert_eq!(v["next"], json!([]), "its conversation is not here");

    // A record brought over from v1 says where the answer went and what proves it.
    put(
        "obligations/inner",
        json!({
            "id": "1764-old",
            "origin": {"friendId": "jordan", "channel": "teams", "key": "chat-9"},
            "delegatedContent": "Compare two roasters",
            "status": "returned",
            "createdAt": 1_767_225_600_000_u64,
            "returnedAt": 1_767_225_660_000_u64,
            "returnTarget": "direct-originator",
            "returnEvidenceRef": "message 7",
        }),
    );
    let old = call(&["obligations", "--show", "1764-old", "--bundle", b]);
    assert_eq!(
        old.stdout,
        "[inner-obligation:1764-old status=returned]:\n  Promise: Compare two roasters\n  To: Jordan\n  Made: 2026-01-01T00:00:00Z\n  In conversation: chat-9, on teams\n  Answer goes to: direct originator\n  Return recorded: 2026-01-01T00:01:00Z\n  Evidence: message 7\n"
    );
    assert_eq!(show("1764-old").1["data"]["open"], false);
    put(
        "obligations/inner",
        json!({
            "id": "1765-later",
            "origin": {"friendId": "jordan", "channel": "teams", "key": "chat-9"},
            "delegatedContent": format!("{}:{GITHUB_TOKEN}", "a".repeat(70)),
            "status": "deferred",
            "createdAt": 1_767_225_600_000_u64,
            "returnedAt": 1_767_225_660_000_u64,
            "returnTarget": "deferred",
        }),
    );
    let later = call(&["obligations", "--show", "1765-later", "--bundle", b]);
    assert!(
        later
            .stdout
            .contains("Answer goes to: no one yet: v1 put off returning it\n"),
        "{later:?}"
    );
    // The name is cut inside the token, which `call` checks is not in the reply.
    let (_, v) = show("1765-later");
    assert_eq!(v["target"]["name"], format!("{}:…", "a".repeat(70)));

    // One that isn't there names the closest, and another kind of record is not a promise.
    let (out, v) = show("obl-cofee");
    assert_eq!(out.exit, EXIT_ERROR);
    assert_eq!(v["error"]["code"], "obligation_not_found");
    assert_eq!(v["error"]["thing"], "--show obl-cofee");
    let fix = v["error"]["fix"].as_str().unwrap();
    assert!(fix.contains("--show obl-coffee --bundle "), "{fix}");
    let (_, v) = show("nothing-like-it");
    let valid = v["error"]["valid"].as_array().unwrap();
    assert_eq!(valid.len(), 7, "{valid:?}");
    let (_, v) = show("[episode:ep-coffee 2026-12-01]");
    let problem = v["error"]["problem"].as_str().unwrap();
    assert!(problem.contains("record, not a promise"), "{problem}");
    assert_one_line_refusal(
        &call(&["obligations", "--show", "obl-cofee", "--bundle", b]),
        EXIT_ERROR,
    );

    for narrows in [["--status", "all"], ["--friend", "sam"], ["--limit", "2"]] {
        let mut args = vec!["obligations", "--show", "obl-coffee", "--bundle", b];
        args.extend(narrows);
        assert_one_line_refusal(&call(&args), EXIT_USAGE);
    }
}

#[test]
fn sessions_restore_lists_the_same_conversations_from_an_online_backup_alone() {
    let dir = tempfile::tempdir().unwrap();
    let original = bundle(&dir.path().join("original"));
    let restored = bundle(&dir.path().join("restored"));
    let store = ArcStore::open_bundle(&original).unwrap();
    let chat = "teams:room:42";
    // Copying the mirrors put them in the opposite order from the conversations.
    for (id, when, modified) in [("alpha", JAN_2026, JUN_2026), (chat, JUN_2026, JAN_2026)] {
        let history = [
            Message::user_text(format!("hello {id}")),
            Message::assistant_text(format!("reply to {id}: {GITHUB_TOKEN}")),
        ];
        let mut payload = json!({"session": id, "message": format!("hello {id}")});
        if id == chat {
            payload["params"] = json!({
                "conversation_id": "room:42",
                "transport_meta": {"chat_name": "Book club", "conversation_type": "groupChat"}
            });
        }
        let event = InboundEvent {
            idempotency_key: id,
            transport: if id == chat { "teams" } else { "cli" },
            payload: &payload,
        };
        store.record_inbound(&event, when * 1000).unwrap();
        store
            .put_session_history_blob_cas(id, &serde_json::to_string(&history).unwrap(), 0)
            .unwrap()
            .unwrap();
        save_session(&original, id, &history, modified);
    }
    store
        .record_steer("s1", "journal-only", "wait", JUN_2026 * 1000)
        .unwrap();
    let list = |root: &Path| {
        let args = ["sessions", "--bundle", root.to_str().unwrap()];
        let (out, v) = call_json(&args);
        assert_eq!(out.exit, EXIT_DONE, "{out:?}");
        (v["data"].clone(), call(&args).stdout)
    };
    let before = list(&original);
    let backup = store.online_backup_at(1, JUN_2026 * 1000).unwrap();
    std::fs::create_dir_all(restored.join("state")).unwrap();
    let db = bundle_db_path(&restored);
    std::fs::copy(backup.backup.path, &db).unwrap();
    assert!(!restored.join("state/sessions").exists());
    let observer =
        rusqlite::Connection::open_with_flags(&db, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .unwrap();
    let state = || {
        let version: i64 = observer
            .pragma_query_value(None, "data_version", |r| r.get(0))
            .unwrap();
        let mode: String = observer
            .pragma_query_value(None, "journal_mode", |r| r.get(0))
            .unwrap();
        (version, mode)
    };
    let initial = state();
    let after = list(&restored);
    assert_eq!(after, before);
    let sessions = &after.0["sessions"];
    assert_eq!(ids(sessions), [chat, "alpha"]);
    assert_eq!(sessions[0]["with"]["name"], "Book club");
    assert_eq!(sessions[0]["updated_at_ms"], JUN_2026 * 1000);
    assert_eq!(sessions[1]["updated_at_ms"], JAN_2026 * 1000);
    assert_eq!(sessions[0]["message_count"], 2);
    assert_eq!(
        sessions[0]["last_message"],
        "reply to teams:room:42: [REDACTED:github]"
    );
    assert_eq!(
        state(),
        initial,
        "listing or enrichment wrote to the restored database"
    );
    assert!(!restored.join("state/sessions").exists());
    assert!(!restored.join("state/session-ids").exists());

    let (out, shown) = call_json(&[
        "sessions",
        "--show",
        chat,
        "--bundle",
        restored.to_str().unwrap(),
    ]);
    assert_eq!(out.exit, EXIT_DONE, "{out:?}");
    assert_eq!(shown["data"]["session"], chat);
    assert_eq!(shown["data"]["message_count"], 2);
    assert_eq!(
        shown["data"]["messages"][1]["text"],
        sessions[0]["last_message"]
    );
    assert_eq!(state(), initial, "--show wrote to the restored database");
    assert!(!restored.join("state/sessions").exists());
    assert!(!restored.join("state/session-ids").exists());
}

#[test]
fn sessions_restore_keeps_undated_histories_after_dated_ones_without_inventing_a_time() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    let store = ArcStore::open_bundle(&root).unwrap();
    let history = serde_json::to_string(&coffee_chat()).unwrap();
    for (id, body) in [("zeta", "[]"), ("alpha", history.as_str())] {
        store
            .put_session_history_blob_cas(id, body, 0)
            .unwrap()
            .unwrap();
    }
    save_session(&root, "middle", &coffee_chat(), JAN_2026);
    let (out, v) = call_json(&["sessions", "--bundle", root.to_str().unwrap()]);
    assert_eq!(out.exit, EXIT_DONE, "{out:?}");
    let rows = &v["data"]["sessions"];
    assert_eq!(ids(rows), ["middle", "alpha", "zeta"]);
    assert_eq!(rows[0]["updated_at_ms"], JAN_2026 * 1000);
    for i in [1_usize, 2] {
        assert_eq!(rows[i]["updated_at_ms"], 0);
        assert_eq!(rows[i]["updated_at"], Value::Null);
    }
    assert_eq!(rows[1]["message_count"], 2);
    assert_eq!(rows[2]["message_count"], 0);
    assert_eq!(rows[2]["last_role"], Value::Null);
    assert_eq!(rows[2]["last_message"], "");
    let how = v["postcondition"]["how"].as_str().unwrap();
    assert!(
        how.contains("ouro.db") && how.contains("state/sessions"),
        "{how}"
    );
}

#[test]
fn sessions_restore_merges_store_and_disk_once_even_without_the_id_record() {
    isolated_reader("memory_cli::mixed_history_reader");
}

fn isolated_reader(test: &str) {
    // The daemon library also resolves the home directory when opening a bundle.
    let home = tempfile::tempdir().unwrap();
    let out = isolated(std::env::current_exe().unwrap(), home.path())
        .args(["--ignored", "--exact", test])
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success() && stdout.contains("1 passed"),
        "{stdout}\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(!home.path().join(".ouro-cli/machine.json").exists());
}

#[test]
fn sessions_restore_projects_refusals_on_the_first_read_without_repair() {
    isolated_reader("memory_cli::refused_history_reader");
}

#[test]
#[ignore = "child-process helper for the refusal projection"]
fn refused_history_reader() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    let b = root.to_str().unwrap();
    let store = ArcStore::open_bundle(&root).unwrap();
    let event = InboundEvent {
        idempotency_key: "refused",
        transport: "cli",
        payload: &json!({"session":"chat", "message":"PRIVATE_REQUEST"}),
    };
    store.record_inbound(&event, 1).unwrap();
    store.begin_turn("refused", 3, 2).unwrap();
    let hidden = Message::user_text("PRIVATE_REQUEST").with_id("turn:refused");
    let mut marked = Message::assistant_text("PRIVATE_MARKED");
    marked.removed = Some("model refused the turn".into());
    let history = [
        hidden.clone(),
        Message::assistant_text("PRIVATE_PARTIAL"),
        Message::user_text("kept").with_id("turn:other"),
        hidden.clone(),
        Message::assistant_text("independent").with_proactive_outbound(),
        Message::assistant_text("PRIVATE_TAIL"),
    ];
    for (id, messages) in [
        ("chat", history.as_slice()),
        ("only", std::slice::from_ref(&hidden)),
        ("marked", std::slice::from_ref(&marked)),
    ] {
        store
            .put_session_history_blob_cas(id, &serde_json::to_string(messages).unwrap(), 0)
            .unwrap()
            .unwrap();
    }
    let note = Message::user_text("PRIVATE_NOTE").with_id("note:one");
    store
        .put_session_history_blob_cas("notes", &serde_json::to_string(&[note]).unwrap(), 0)
        .unwrap()
        .unwrap();
    let notes = ouro_core::SteerNotes {
        read: Vec::new(),
        unread: vec!["note:one".into()],
    };
    store
        .refuse_turn("refused", "refusal", None, &[], &notes, 3)
        .unwrap();
    drop(store);

    // The checkpoint predates the refusal. Reopen with only the journal as evidence.
    let daemon = ouro_daemon::Daemon::open(&root)
        .unwrap()
        .with_machine("synthetic");
    let list = ["sessions", "--bundle", b];
    let show = ["sessions", "--show", "chat", "--bundle", b];
    let (_, listed) = call_json(&list);
    let (_, shown) = call_json(&show);
    for args in [list.as_slice(), show.as_slice()] {
        let out = call(args);
        assert_eq!(out.exit, EXIT_DONE, "{out:?}");
        assert!(out.stdout.contains("independent"));
        assert!(!out.stdout.contains("PRIVATE_"));
    }
    let control = daemon.list_conversations().unwrap();
    let direct = daemon.read_conversation("chat").unwrap();
    for result in [&listed, &shown, &control, &direct] {
        assert!(!result.to_string().contains("PRIVATE_"), "{result}");
    }
    let rows = &listed["data"]["sessions"];
    assert_eq!(ids(rows), ["chat", "marked", "notes", "only"]);
    assert_eq!(rows[0]["message_count"], 2);
    assert_eq!(rows[0]["last_message"], "independent");
    assert_eq!(rows[0]["last_role"], "assistant");
    assert_eq!(control["conversations"][0]["preview"], "independent");
    assert_eq!(control["conversations"][0]["message_count"], 2);
    for (i, row) in rows.as_array().unwrap().iter().enumerate().skip(1) {
        assert_eq!(row["message_count"], 0);
        assert_eq!(row["last_message"], "");
        assert_eq!(control["conversations"][i]["messages"], json!([]));
    }
    for result in [&shown["data"], &direct] {
        assert_eq!(result["message_count"], 2);
        assert_eq!(result["messages"][0]["text"], "kept");
        assert_eq!(result["messages"][1]["text"], "independent");
    }
    assert!(!root.join("state/sessions").exists());
    let reopened = ArcStore::open_for_status(&bundle_db_path(&root))
        .unwrap()
        .unwrap();
    assert_eq!(reopened.machine(), None);
    assert_eq!(
        reopened.session_history_blob("chat").unwrap().unwrap(),
        serde_json::to_string(&history).unwrap()
    );
    drop(reopened);

    // A missing decision table must not turn a read error into permission to quote the tail.
    let conn = rusqlite::Connection::open(bundle_db_path(&root)).unwrap();
    conn.execute_batch("ALTER TABLE turn_attempts RENAME TO unavailable")
        .unwrap();
    drop(conn);
    assert!(daemon.read_conversation("chat").is_err());
    assert!(daemon.list_conversations().is_err());
    for args in [list.as_slice(), show.as_slice()] {
        let (out, v) = call_json(args);
        assert_eq!(out.exit, EXIT_ERROR, "{v}");
        assert!(!out.stdout.contains("PRIVATE_"));
    }
}

#[test]
#[ignore = "child-process helper for the mixed history reader"]
fn mixed_history_reader() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    let daemon = ouro_daemon::Daemon::open(&root)
        .unwrap()
        .with_machine("synthetic");
    save_session(&root, "legacy:room", &coffee_chat(), JAN_2026);
    let disk = daemon.list_conversations().unwrap();
    assert_eq!(ids(&disk["conversations"]), ["legacy:room"]);
    assert!(!bundle_db_path(&root).exists());

    let store = ArcStore::open_bundle(&root).unwrap();
    let id = "teams:conv/1#thread:one";
    let mirror = "state/sessions/teams_conv_1_thread_one-489d66db.history.json";
    let stale = serde_json::to_string(&[Message::user_text("stale")]).unwrap();
    write(&root, mirror, &stale);
    for session in [id, "teamsZ"] {
        let history = [
            Message::user_text("question"),
            Message::assistant_text(session),
        ];
        store
            .put_session_history_blob_cas(session, &serde_json::to_string(&history).unwrap(), 0)
            .unwrap()
            .unwrap();
    }
    let listed = daemon.list_conversations().unwrap();
    let rows = &listed["conversations"];
    // The daemon orders by file name, even for the history that has no mirror.
    assert_eq!(ids(rows), ["legacy:room", "teamsZ", id]);
    assert_eq!(rows[0], disk["conversations"][0]);
    assert_eq!(rows[2]["messages"][1]["id"], format!("{id}-m-1"));
    assert_eq!(rows[2]["last_role"], "assistant");
    assert_eq!(rows[2]["last_preview"], id);
    assert_eq!(std::fs::read_to_string(root.join(mirror)).unwrap(), stale);
    for row in rows.as_array().unwrap() {
        let read = daemon
            .read_conversation(row["id"].as_str().unwrap())
            .unwrap();
        assert_eq!(row["id"], read["id"]);
        assert_eq!(row["message_count"], read["message_count"]);
        for (i, message) in read["messages"].as_array().unwrap().iter().enumerate() {
            assert_eq!(row["messages"][i]["role"], message["role"]);
            assert_eq!(row["messages"][i]["text"], message["text"]);
        }
    }
    assert_eq!(store.machine(), None, "the reader adopted the store");
}

#[test]
fn sessions_restore_keeps_a_legacy_filename_but_lists_its_canonical_id_only_once() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    let b = root.to_str().unwrap();
    let id = "foo.bar";
    save_session(&root, id, &[Message::user_text("old file")], JAN_2026);
    let check = |expected: &str| {
        let (out, listed) = call_json(&["sessions", "--bundle", b]);
        assert_eq!(out.exit, EXIT_DONE, "{out:?}");
        assert_eq!(ids(&listed["data"]["sessions"]), [id]);
        assert_eq!(listed["data"]["sessions"][0]["last_message"], expected);
        let (out, shown) = call_json(&["sessions", "--show", id, "--bundle", b]);
        assert_eq!(out.exit, EXIT_DONE, "{out:?}");
        assert_eq!(shown["data"]["messages"][0]["text"], expected);
    };
    check("old file");
    let store = ArcStore::open_bundle(&root).unwrap();
    check("old file");

    save_session(
        &root,
        "foo_bar-2595d08a",
        &[Message::user_text("other file")],
        JUN_2026,
    );
    write(
        &root,
        "state/session-ids/foo_bar-2595d08a.json",
        r#"{"session_id":"foo.bar"}"#,
    );
    let (out, v) = call_json(&["sessions", "--show", id, "--bundle", b]);
    assert_eq!(out.exit, EXIT_ERROR, "{v}");
    assert_eq!(v["error"]["code"], "history_unreadable");
    let (out, v) = call_json(&["sessions", "--bundle", b]);
    assert_eq!(out.exit, EXIT_ERROR, "{v}");
    assert_eq!(v["error"]["code"], "history_unreadable");

    let body = serde_json::to_string(&[Message::assistant_text("stored")]).unwrap();
    store
        .put_session_history_blob_cas(id, &body, 0)
        .unwrap()
        .unwrap();
    check("stored");
    write(&root, "state/outside.history.json", &body);
    let (_, v) = call_json(&["sessions", "--show", "../outside", "--bundle", b]);
    assert_eq!(v["error"]["code"], "session_not_found");
}

#[test]
fn sessions_restore_checks_membership_without_reading_an_unrelated_broken_history() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    let store = ArcStore::open_bundle(&root).unwrap();
    for (id, body) in [("empty", "[]"), ("broken", "[{}]")] {
        store
            .put_session_history_blob_cas(id, body, 0)
            .unwrap()
            .unwrap();
    }
    let show =
        |id: &str| call_json(&["sessions", "--show", id, "--bundle", root.to_str().unwrap()]);
    let (out, v) = show("empty");
    assert_eq!(out.exit, EXIT_DONE, "{v}");
    assert_eq!(v["data"]["message_count"], 0);
    let (out, v) = show("empti");
    assert_eq!(out.exit, EXIT_ERROR, "{v}");
    assert_eq!(v["error"]["code"], "session_not_found");
    assert!(v["error"]["fix"].as_str().unwrap().contains("--show empty"));
    assert_eq!(show("broken").0.exit, EXIT_ERROR);
}

#[test]
fn sessions_restore_checks_legacy_prefixes_without_promoting_or_rewriting_them() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    let store = ArcStore::open_bundle(&root).unwrap();
    let conn = rusqlite::Connection::open(store.path()).unwrap();
    let history = coffee_chat();
    conn.execute(
        "INSERT INTO runtime_blobs (key, body, authoritative) VALUES ('session_history:old', ?1, 0)",
        [serde_json::to_string(&history[..1]).unwrap()],
    )
    .unwrap();
    let saved = || {
        store
            .session_history_blob_with_generation("old")
            .unwrap()
            .unwrap()
    };
    let initial = saved();
    let args = ["sessions", "--bundle", root.to_str().unwrap()];
    save_session(&root, "old", &history, JAN_2026);
    let (_, v) = call_json(&args);
    assert_eq!(v["data"]["sessions"][0]["message_count"], 2);
    assert_eq!(saved(), initial);
    let (_, shown) = call_json(&[
        "sessions",
        "--show",
        "old",
        "--bundle",
        root.to_str().unwrap(),
    ]);
    assert_eq!(shown["data"]["message_count"], 2);
    assert_eq!(saved(), initial, "--show promoted the legacy history");

    save_session(&root, "old", &[Message::user_text("different")], JUN_2026);
    let (out, v) = call_json(&args);
    assert_eq!(out.exit, EXIT_ERROR, "{v}");
    assert_eq!(saved(), initial);
}

#[test]
fn sessions_restore_compares_an_unreconciled_row_with_the_actual_dotted_file() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    let b = root.to_str().unwrap();
    let store = ArcStore::open_bundle(&root).unwrap();
    let conn = rusqlite::Connection::open(store.path()).unwrap();
    let history = coffee_chat();
    conn.execute(
        "INSERT INTO runtime_blobs (key, body, authoritative) VALUES ('session_history:foo.bar', ?1, 0)",
        [serde_json::to_string(&history[..1]).unwrap()],
    )
    .unwrap();
    let saved = || {
        store
            .session_history_blob_with_generation("foo.bar")
            .unwrap()
            .unwrap()
    };
    let initial = saved();
    let list = ["sessions", "--bundle", b];
    let show = ["sessions", "--show", "foo.bar", "--bundle", b];
    save_session(&root, "foo.bar", &history, JAN_2026);
    let (_, listed) = call_json(&list);
    assert_eq!(ids(&listed["data"]["sessions"]), ["foo.bar"]);
    assert_eq!(listed["data"]["sessions"][0]["message_count"], 2);
    let (_, shown) = call_json(&show);
    assert_eq!(shown["data"]["message_count"], 2);
    assert_eq!(
        shown["data"]["messages"][1]["text"],
        listed["data"]["sessions"][0]["last_message"]
    );
    assert_eq!(saved(), initial);

    save_session(
        &root,
        "foo.bar",
        &[Message::user_text("divergent")],
        JUN_2026,
    );
    for args in [list.as_slice(), show.as_slice()] {
        let (out, v) = call_json(args);
        assert_eq!(out.exit, EXIT_ERROR, "{v}");
        assert_eq!(v["error"]["code"], "history_unreadable");
        assert!(
            v["error"]["problem"]
                .as_str()
                .unwrap()
                .contains("divergent legacy")
        );
    }
    assert_eq!(saved(), initial);
    assert!(
        !root
            .join("state/sessions/foo_bar-2595d08a.history.json")
            .exists()
    );
}

#[test]
fn sessions_restore_reports_an_unreadable_store_instead_of_an_empty_list() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    write(&root, "state/ouro.db", "not a database");
    let (out, v) = call_json(&["sessions", "--bundle", root.to_str().unwrap()]);
    assert_eq!(out.exit, EXIT_ERROR, "{v}");
    assert_eq!(v["error"]["code"], "arc_store_error");
    let fix = v["error"]["fix"].as_str().unwrap();
    assert!(
        fix.contains("ouro.db") && !fix.contains("move aside"),
        "{fix}"
    );
    save_session(
        &root,
        "mirror",
        &[Message::user_text("PRIVATE_MIRROR").with_id("turn:x")],
        JAN_2026,
    );
    let (out, v) = call_json(&["sessions", "--bundle", root.to_str().unwrap()]);
    assert_eq!(out.exit, EXIT_ERROR, "{v}");
    assert!(!out.stdout.contains("PRIVATE_MIRROR"));
}

#[test]
#[ignore = "measures a large synthetic store separately from the fast regression tests"]
fn sessions_restore_measures_a_limited_list_at_the_reported_size() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    let store = ArcStore::open_bundle(&root).unwrap();
    // #3605 had 750 histories and showed 96 messages in one. Size the text for
    // roughly the 160 MB of stored history reported in #3604.
    let mut history = vec![Message::user_text("x".repeat(2048)); 96];
    let mut bytes = 0;
    for i in 0..750 {
        let id = format!("chat-{i:03}");
        history[95] = Message::assistant_text(format!("latest in {id}"));
        let body = serde_json::to_string(&history).unwrap();
        bytes += body.len();
        store
            .put_session_history_blob_cas(&id, &body, 0)
            .unwrap()
            .unwrap();
    }
    let event = InboundEvent {
        idempotency_key: "newest",
        transport: "cli",
        payload: &json!({"session": "chat-523", "message": "hello"}),
    };
    store.record_inbound(&event, JUN_2026 * 1000).unwrap();
    let start = std::time::Instant::now();
    let (out, v) = call_json(&[
        "sessions",
        "--limit",
        "1",
        "--bundle",
        root.to_str().unwrap(),
    ]);
    eprintln!("{bytes} history bytes, listing took {:?}", start.elapsed());
    assert_eq!(out.exit, EXIT_DONE, "{out:?}");
    assert_eq!(v["data"]["session_count"], 750);
    assert_eq!(v["data"]["more"], true);
    assert_eq!(ids(&v["data"]["sessions"]), ["chat-523"]);
    assert_eq!(v["data"]["sessions"][0]["message_count"], 96);
    assert_eq!(
        v["data"]["sessions"][0]["last_message"],
        "latest in chat-523"
    );
    assert!(!root.join("state/sessions").exists());
}

#[test]
fn sessions_lists_canonical_ids_newest_first_and_shows_redacted_turns() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    let b = root.to_str().unwrap();

    let (_, v) = call_json(&["sessions", "--bundle", b]);
    assert_eq!(v["summary"], "no saved sessions yet");
    assert_eq!(v["data"]["sessions"], json!([]));
    assert!(
        v["next"][0]["command"]
            .as_str()
            .unwrap()
            .starts_with("ouro-v2 run-turn --message <text> --bundle "),
        "{v}"
    );

    save_session(&root, "cli", &coffee_chat(), JUN_2026);
    save_session(
        &root,
        "older",
        &[
            Message::user_text("hello"),
            Message::assistant_text(format!("the token is {GITHUB_TOKEN}")),
            Message::user_text("thanks"),
        ],
        JAN_2026,
    );

    let (out, v) = call_json(&["sessions", "--bundle", b]);
    assert_eq!(out.exit, EXIT_DONE);
    assert_eq!(v["action"], "sessions");
    assert_eq!(v["summary"], "2 saved sessions");
    let data = &v["data"];
    assert_eq!(data["session_count"], 2);
    assert_eq!(data["shown"], 2);
    assert_eq!(data["more"], false);
    assert_eq!(ids(&data["sessions"]), ["cli", "older"]);
    let cli = &data["sessions"][0];
    assert_eq!(cli["message_count"], 2);
    assert_eq!(cli["updated_at"], "2026-06-01T00:00:00Z");
    assert_eq!(cli["last_role"], "assistant");
    assert_eq!(
        cli["last_message"],
        "I'll send you the coffee order summary by Friday."
    );
    assert!(
        v["next"][0]["command"]
            .as_str()
            .unwrap()
            .starts_with("ouro-v2 sessions --show cli --bundle ")
    );

    let text = call(&["sessions", "--bundle", b]);
    assert_eq!(
        text.stdout,
        "2 saved sessions, most recent first:\n\
         \x20 cli    2 messages, last changed 2026-06-01T00:00:00Z; assistant: I'll send you the coffee order summary by Friday.\n\
         \x20 older  3 messages, last changed 2026-01-01T00:00:00Z; user: thanks\n"
    );

    let (_, v) = call_json(&["sessions", "--limit", "1", "--bundle", b]);
    assert_eq!(ids(&v["data"]["sessions"]), ["cli"]);
    assert_eq!(v["data"]["more"], true);
    let text = call(&["sessions", "--limit", "1", "--bundle", b]);
    assert!(
        text.stdout
            .ends_with("  … 1 more; `--limit 2` lists them\n"),
        "{}",
        text.stdout
    );

    // --show gives a session's turns, redacted.
    let (_, v) = call_json(&["sessions", "--show", "older", "--bundle", b]);
    assert_eq!(v["target"], json!({"kind": "conversation", "id": "older"}));
    assert_eq!(v["summary"], "session `older`: 3 messages");
    let data = &v["data"];
    assert_eq!(data["session"], "older");
    assert_eq!(data["message_count"], 3);
    assert_eq!(data["shown"], 3);
    assert_eq!(data["first_index"], 0);
    assert_eq!(
        data["messages"][1],
        json!({"index": 1, "role": "assistant", "text": "the token is [REDACTED:github]", "clipped": false, "blocks": 1})
    );
    let text = call(&["sessions", "--show", "older", "--bundle", b]);
    assert_eq!(
        text.stdout,
        "session `older`: 3 messages:\n  #0 user: hello\n  #1 assistant: the token is [REDACTED:github]\n  #2 user: thanks\n"
    );

    let (_, v) = call_json(&["sessions", "--show", "older", "--limit", "1", "--bundle", b]);
    assert_eq!(v["data"]["shown"], 1);
    assert_eq!(v["data"]["first_index"], 2);
    assert_eq!(v["data"]["messages"][0]["index"], 2);
    assert!(
        v["next"].as_array().unwrap().iter().any(|n| n["command"]
            .as_str()
            .unwrap()
            .starts_with("ouro-v2 sessions --show older --limit 3 --bundle ")),
        "{v}"
    );
    let text = call(&["sessions", "--show", "older", "--limit", "1", "--bundle", b]);
    assert_eq!(
        text.stdout,
        "session `older`: 3 messages, the last one (#2):\n  #2 user: thanks\n"
    );

    // A long message is cut, and says so.
    save_session(
        &root,
        "long",
        &[Message::user_text("x".repeat(5_000))],
        JAN_2026,
    );
    let (_, v) = call_json(&["sessions", "--show", "long", "--bundle", b]);
    let message = &v["data"]["messages"][0];
    assert_eq!(message["clipped"], true);
    let shown = message["text"].as_str().unwrap();
    assert_eq!(shown.chars().count(), 2_000);
    assert!(shown.ends_with('…'));

    // An id no session has names the closest one.
    let (out, v) = call_json(&["sessions", "--show", "clj", "--bundle", b]);
    assert_eq!(out.exit, EXIT_ERROR);
    assert_eq!(v["error"]["code"], "session_not_found");
    assert_eq!(v["error"]["problem"], "no saved session is called `clj`");
    assert!(
        v["error"]["fix"]
            .as_str()
            .unwrap()
            .starts_with("run `ouro-v2 sessions --show cli --bundle "),
        "{v}"
    );
    let valid = v["error"]["valid"].as_array().unwrap();
    assert!(valid.contains(&json!("cli")) && valid.contains(&json!("older")));
    assert_one_line_refusal(
        &call(&["sessions", "--show", "clj", "--bundle", b]),
        EXIT_ERROR,
    );

    // --limit is held to its range.
    assert_one_line_refusal(
        &call(&["sessions", "--limit", "201", "--bundle", b]),
        EXIT_USAGE,
    );

    // A session whose id is shaped like a secret is listed and shown, and never
    // spelled out (`call` checks every reply for it).
    save_session(&root, ANTHROPIC_KEY, &[Message::user_text("hi")], JAN_2026);
    let (_, v) = call_json(&["sessions", "--bundle", b]);
    assert!(
        ids(&v["data"]["sessions"]).contains(&"[REDACTED:anthropic]"),
        "{v}"
    );
    let (_, v) = call_json(&["sessions", "--show", ANTHROPIC_KEY, "--bundle", b]);
    assert_eq!(v["data"]["session"], "[REDACTED:anthropic]");
    assert_eq!(v["target"]["id"], "[REDACTED:anthropic]");
    call(&["sessions", "--show", ANTHROPIC_KEY, "--bundle", b]);
}

#[test]
fn sessions_says_who_each_conversation_is_with() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    let b = root.to_str().unwrap();
    write(
        &root,
        "friends/pat.json",
        &json!({"id": "pat", "name": "Pat", "trustLevel": "friend",
            "externalIds": [{"provider": "imessage-handle", "externalId": "+15550100"},
                {"provider": "aad", "externalId": "aad-pat", "tenantId": "contoso"}]})
        .to_string(),
    );
    let ids = [
        "imessage:pat-chat",
        "imessage:book-club",
        "imessage:stranger",
        "teams:pat-dm",
        "teams:team-chat",
        "telegram:club",
        "mcp:pat:claude",
        "mcp:local:doctor",
        "cli",
    ];
    for (n, id) in ids.iter().enumerate() {
        let reply = [Message::assistant_text("ok")];
        save_session(&root, id, &reply, JUN_2026 - n as u64);
    }
    let store = ArcStore::open_bundle(&root).unwrap();
    for (sense, chat, sender, meta) in [
        ("imessage", "pat-chat", "+15550100", json!({})),
        (
            "imessage",
            "book-club",
            "+15550100",
            json!({"is_group": true, "chat_name": "Book club"}),
        ),
        ("imessage", "stranger", "+15550199", json!({})),
        (
            "teams",
            "pat-dm",
            "aad-pat",
            json!({"tenant_id": "contoso", "conversation_type": "personal"}),
        ),
        (
            "teams",
            "team-chat",
            "aad-pat",
            json!({"tenant_id": "contoso", "conversation_type": "groupChat"}),
        ),
        ("telegram", "club", "77", json!({"chat_type": "supergroup"})),
    ] {
        let payload = json!({"params": {"transport": sense, "conversation_id": chat,
            "sender_external_id": sender, "transport_meta": meta}});
        let event = InboundEvent {
            idempotency_key: chat,
            transport: sense,
            payload: &payload,
        };
        store.record_inbound(&event, JAN_2026 * 1000).unwrap();
    }
    drop(store);

    let (_, v) = call_json(&["sessions", "--bundle", b]);
    let listed = v["data"]["sessions"].as_array().unwrap();
    let who: Vec<Value> = listed
        .iter()
        .map(|s| json!([s["id"], s["channel"], s["with"]]))
        .collect();
    let pat = json!({"name": "Pat", "friend_id": "pat", "group": false});
    assert_eq!(
        who,
        [
            json!([ids[0], "imessage", pat]),
            json!([ids[1], "imessage", {"name": "Book club", "friend_id": null, "group": true}]),
            json!([ids[2], "imessage", {"name": "+15550199", "friend_id": null, "group": false}]),
            json!([ids[3], "teams", pat]),
            json!([ids[4], "teams", null]),
            json!([ids[5], "telegram", null]),
            json!([ids[6], "mcp", pat]),
            json!([ids[7], "mcp", null]),
            json!([ids[8], null, null]),
        ]
    );
    let text = call(&["sessions", "--bundle", b]).stdout;
    for line in [
        "  imessage:pat-chat   with Pat, 1 message, last changed 2026-06-01T00:00:00Z; assistant: ok\n",
        "  imessage:book-club  group \"Book club\", 1 message, ",
        "  imessage:stranger   with +15550199, 1 message, ",
        "  mcp:local:doctor    1 message, ",
    ] {
        assert!(text.contains(line), "{line}: {text}");
    }

    // A store that can't be read costs the names, and the reply says so.
    std::fs::write(root.join("state/ouro.db"), "not a database").unwrap();
    for wal in ["state/ouro.db-wal", "state/ouro.db-shm"] {
        let _ = std::fs::remove_file(root.join(wal));
    }
    let (out, v) = call_json(&["sessions", "--bundle", b]);
    assert_eq!(out.exit, EXIT_DONE);
    assert_eq!(v["data"]["session_count"], 9);
    assert_eq!(v["data"]["sessions"][0]["with"], Value::Null);
    assert!(v["data"]["with_error"].is_string(), "{v}");
    let text = call(&["sessions", "--bundle", b]).stdout;
    assert!(
        text.contains("who each one is with couldn't be read: "),
        "{text}"
    );
}

#[test]
fn a_link_the_agent_sent_is_listed_without_its_key_and_read_whole_by_its_command() {
    // Made up: it opens nothing.
    let link = "Here: https://plans.example/s/q7Zt0VbX3nLrK9dYwP2mHs5GfTcJ8uEaR4iNoB1xQ";
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    let b = root.to_str().unwrap();
    let store = ArcStore::open_bundle(&root).unwrap();
    let now = JAN_2026 * 1000;
    let send = |key: &str, text: &str| {
        let attempt = ouro_arc::SideEffectAttempt {
            idempotency_key: key,
            action: "sense.outbound",
            digest: "d",
            supports_idempotency: true,
            can_reconcile: false,
        };
        let sent = json!({"transport": "a2a", "conversation_id": "sam-chat", "text": text,
                          "kind": "message"});
        (store.begin_side_effect_with_payload(&attempt, &sent, None, now)).unwrap();
    };
    let unsure = format!("Again. {link}");
    let refused = format!("Once more. {link}");
    send("send-1", link);
    send("send-2", &unsure);
    send("send-3", &refused);
    for key in ["send-2", "send-3"] {
        (store.unconfirmed_send(key, "No answer came.", false, now)).unwrap();
    }
    store.refuse_unconfirmed("send-3", now).unwrap();
    let receipt = json!({"delivered_at": now, "external_message_id": "x1"});
    store.record_receipt("send-1", &receipt, now).unwrap();
    drop(store);
    let mut turns = vec![Message::user_text("Where?")];
    turns.extend([link, &unsure, &refused].map(Message::assistant_text));
    save_session(&root, "a2a:sam-chat", &turns, JAN_2026);

    let (_, v) = call_json(&["sessions", "--show", "a2a:sam-chat", "--bundle", b]);
    let said = &v["data"]["messages"][1];
    assert_eq!(
        said["text"],
        "Here: https://plans.example/s/[REDACTED:link-key]"
    );
    for (turn, key) in [(1, "send-1"), (2, "send-2"), (3, "send-3")] {
        let whole = &v["data"]["messages"][turn]["whole"];
        let command = format!("sessions --message {key}");
        assert!(whole.to_string().contains(&command), "{key}: {v}");
    }
    let out = call(&["sessions", "--message", "send-1", "--bundle", b]);
    assert_eq!(out.stdout, link);
}

/// Sam's long message arrives over A2A while its opening is quoted in the turn context, as a
/// message in flight is on the now board.
#[test]
fn a_long_message_is_passed_on_exactly_as_it_was_sent() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    let b = root.to_str().unwrap();
    let opening = "Jordan, the picnic plan has changed.";
    let sent = format!(
        "  {opening}\n\n{}\nA literal <turn_context> tag, café, 🧺.\n\n",
        "Bring a blanket.\n".repeat(200)
    );
    let deliver = |id: &str, chat: &str, blocks: Value| {
        let key = format!("a2a:{chat}:{id}");
        let payload = json!({"session": chat, "params": {
            "transport": "a2a",
            "conversation_id": chat,
            "sender_external_id": "sam",
            "content_blocks": blocks,
            "transport_meta": {"message_id": id},
        }});
        let event = InboundEvent {
            idempotency_key: &key,
            transport: "a2a",
            payload: &payload,
        };
        let store = ArcStore::open_bundle(&root).unwrap();
        store.record_inbound(&event, JAN_2026 * 1000).unwrap();
    };
    let text = |text: &str| json!({"kind": "text", "text": text});
    deliver("m1", "sam-chat", json!([text(&sent)]));
    deliver("m2", "sam-chat", json!([text(opening)]));
    deliver("m3", "sam-chat", json!([text("hi")]));
    let context = format!("now:\n- in flight: \"{opening}\"\nnote: Pat is planning a surprise");
    let mut turn = attach_turn_context(&Message::user_text(&sent), &context);
    // A second message steered the turn.
    turn.content.push(ContentBlock::text(opening));
    let reply = Message::assistant_text("This is long. ".repeat(200));
    save_session(&root, "sam-chat", &[turn, reply], JAN_2026);

    // The cut turn carries a command for each message in it, which prints that message's bytes.
    let (_, v) = call_json(&["sessions", "--show", "sam-chat", "--bundle", b]);
    let messages = &v["data"]["messages"];
    assert_eq!(messages[0]["clipped"], true);
    let whole = messages[0]["whole"].as_array().unwrap();
    let listed = call(&["sessions", "--show", "sam-chat", "--bundle", b]);
    for (command, sent) in whole.iter().zip([sent.as_str(), opening]) {
        let command = command.as_str().unwrap();
        // A Windows path is quoted for the shell.
        let words = command.split(' ').skip(1);
        let args: Vec<&str> = words.map(|word| word.trim_matches(['\'', '"'])).collect();
        let out = call(&args);
        assert_eq!((out.exit, out.stderr.as_str()), (EXIT_DONE, ""));
        assert_eq!(out.stdout, sent);
        assert!(listed.stdout.contains(command), "{}", listed.stdout);
    }
    assert_eq!(whole.len(), 2);
    assert_eq!(messages[1]["clipped"], true);
    assert_eq!(messages[1]["whole"], Value::Null);

    // The id the turn context gives works too, and the reply says whose it is.
    let (_, v) = call_json(&["sessions", "--message", "m1", "--bundle", b]);
    assert_eq!(v["data"]["text"], sent);
    assert_eq!(v["data"]["session"], "sam-chat");
    let (_, shown) = call_json(&[
        "sessions",
        "--show",
        "other",
        "--message",
        "m1",
        "--bundle",
        b,
    ]);
    assert_eq!(shown["data"], v["data"]);

    // Two messages can share an id: the refusal gives the exact ones.
    deliver("m1", "pat-chat", json!([text("Hi"), text("there\n")]));
    let (out, v) = call_json(&["sessions", "--message", "m1", "--bundle", b]);
    assert_eq!(out.exit, EXIT_ERROR);
    assert_eq!(v["error"]["code"], "message_ambiguous");
    let valid = v["error"]["valid"].as_array().unwrap();
    assert_eq!(valid, &["a2a:sam-chat:m1", "a2a:pat-chat:m1"]);
    let pat = ["sessions", "--message", "a2a:pat-chat:m1", "--bundle", b];
    assert_eq!(call(&pat).stdout, "Hi\nthere\n");
    // One that a model refused is never called exact, and the answer says what opens it.
    let store = ArcStore::open_bundle(&root).unwrap();
    store.begin_turn("a2a:pat-chat:m1", 1, JAN_2026).unwrap();
    store
        .refuse_turn(
            "a2a:pat-chat:m1",
            "refusal",
            None,
            &[],
            &Default::default(),
            JAN_2026,
        )
        .unwrap();
    drop(store);
    let (out, v) = call_json(&pat);
    assert_eq!(v["data"]["refused"], true, "{out:?}");
    assert_ne!(v["postcondition"]["holds"], true, "{out:?}");
    assert!(out.stdout.contains("peek_session") && !out.stdout.contains("there"));
    let (_, v) = call_json(&["sessions", "--message", "m9", "--bundle", b]);
    assert_eq!(v["error"]["code"], "message_not_found");

    // A secret stays out, and the copy says it isn't exact.
    deliver(
        "m4",
        "sam-chat",
        json!([text(&format!("key {GITHUB_TOKEN}"))]),
    );
    let out = call(&["sessions", "--message", "m4", "--bundle", b]);
    assert_eq!(out.stdout, "key [REDACTED:github]");
    assert!(out.stderr.contains("not an exact copy"), "{}", out.stderr);
}

#[test]
fn sessions_take_a_hashed_stand_in_under_its_canonical_id() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    let b = root.to_str().unwrap();
    let (out, _) = call_json(&[
        "run-turn",
        "--bundle",
        b,
        "--session",
        "teams:x",
        "--message",
        "hello there",
        "--synthetic",
        "--local",
    ]);
    assert_eq!(out.exit, EXIT_DONE, "{out:?}");
    let stand_in = std::fs::read_dir(root.join("state").join("sessions"))
        .unwrap()
        .filter_map(|e| {
            e.unwrap()
                .file_name()
                .to_str()?
                .strip_suffix(".history.json")
                .map(str::to_string)
        })
        .next()
        .unwrap();
    assert_ne!(stand_in, "teams:x");

    let (_, v) = call_json(&["sessions", "--bundle", b]);
    assert_eq!(ids(&v["data"]["sessions"]), ["teams:x"]);
    let (_, v) = call_json(&["sessions", "--show", &stand_in, "--bundle", b]);
    assert_eq!(v["data"]["session"], "teams:x");
    assert_eq!(v["target"]["id"], "teams:x");
}

/// A bundle's path as a suggested command shows it: Windows paths need quotes.
fn shown(bundle: &Path) -> String {
    ouro_core::ouro_cli::path_word(bundle)
}

#[test]
fn a_command_missing_its_word_says_how_to_give_it() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    let b = root.to_str().unwrap();
    let (out, v) = call_json(&["backup", "verify", "--bundle", b]);
    assert_eq!(out.exit, EXIT_USAGE);
    assert_eq!(v["error"]["problem"], "needs <path>");
    assert_eq!(
        v["error"]["fix"],
        format!(
            "run `ouro-v2 backup list --bundle {0}` to list them, then `ouro-v2 backup verify --bundle {0} <path>`; see `ouro-v2 backup verify --help` for usage",
            shown(&root)
        )
    );
    let (_, v) = call_json(&["memory", "search", "--query=coffee", "--bundle", b]);
    let fix = v["error"]["fix"].as_str().unwrap();
    assert!(
        fix.starts_with(
            "give it as a word, not as --query: `ouro-v2 memory search coffee --bundle "
        ) && fix.ends_with(" --json`; see `ouro-v2 memory search --help` for usage"),
        "{fix}"
    );
    let (_, v) = call_json(&["backup", "verify", "x.db", "extra", "--bundle", b]);
    assert_eq!(
        v["error"]["problem"],
        "`extra` is one word too many: it takes <path>"
    );
}

#[test]
fn the_memory_commands_read_the_bundle_while_a_daemon_runs() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    save_session(&root, "cli", &coffee_chat(), JUN_2026);
    let b = root.to_str().unwrap();
    let exe = env!("CARGO_BIN_EXE_ouro-v2");
    struct DownGuard {
        exe: &'static str,
        bundle: String,
    }
    impl Drop for DownGuard {
        fn drop(&mut self) {
            let _ = Command::new(self.exe)
                .args(["down", "--bundle", &self.bundle, "--json"])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
    }
    let _guard = DownGuard {
        exe,
        bundle: b.to_string(),
    };
    let run_bin = |args: &[&str]| -> Value {
        let out = Command::new(exe)
            .args(args)
            .stdin(Stdio::null())
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout).to_string();
        assert!(
            out.status.success(),
            "{args:?}: stdout={stdout} stderr={}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_no_secret(&stdout);
        let v: Value = serde_json::from_str(&stdout).unwrap();
        assert!(validate_outcome(&v).is_empty(), "{v}");
        v
    };

    let up = run_bin(&["up", "--bundle", b, "--synthetic", "--json"]);
    assert_eq!(up["data"]["already_running"], false);

    let v = run_bin(&["obligations", "--bundle", b, "--json"]);
    assert_eq!(v["data"]["count"], 0, "{v}");
    let v = run_bin(&["sessions", "--bundle", b, "--json"]);
    assert!(ids(&v["data"]["sessions"]).contains(&"cli"), "{v}");
}

#[test]
fn friction_add_writes_report_friction_records_counts_repeats_and_reopens_closed_ones() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    let b = root.to_str().unwrap();
    let record = root.join("desk/_friction/desk-disk-floor-stale-lock.json");
    let add = |severity: &str, symptom: &str| {
        call_json(&[
            "friction",
            "add",
            "--bundle",
            b,
            "--component",
            "desk:disk-floor",
            "--severity",
            severity,
            "--fingerprint",
            "desk-disk-floor-stale-lock",
            "--evidence",
            "/var/log/disk-floor.log",
            "--suggested-fix",
            "bound the hung call",
            symptom,
        ])
        .1
    };

    let first = add("high", &format!("lock held 5 h, token {GITHUB_TOKEN}"));
    assert_eq!(first["state"], "done", "{first}");
    assert_eq!(
        first["summary"],
        "recorded new friction `desk-disk-floor-stale-lock` (high, seen 1 time). Recorded locally. Nobody has accepted it yet. No trusted board is available here."
    );
    assert_eq!(first["target"]["kind"], "friction");
    assert_eq!(first["postcondition"]["holds"], true, "{first}");
    assert!(first["data"]["next"].is_null(), "{first}");
    let on_disk: Value = serde_json::from_str(&std::fs::read_to_string(&record).unwrap()).unwrap();
    assert_eq!(on_disk["schema"], "friction/1");
    assert_eq!(on_disk["status"], "open");
    assert_eq!(on_disk["evidence"], json!(["/var/log/disk-floor.log"]));
    assert_eq!(on_disk["suggested_fix"], "bound the hung call");
    assert_no_secret(&on_disk.to_string());

    let again = add("low", "lock held 5 h");
    assert_eq!(
        again["summary"],
        "counted again: friction `desk-disk-floor-stale-lock` (high, seen 2 times). Recorded locally. Nobody has accepted it yet. No trusted board is available here."
    );

    let mut closed = on_disk.clone();
    closed["status"] = json!("resolved");
    closed["resolution"] = json!("fixed in #1");
    std::fs::write(&record, closed.to_string()).unwrap();
    let reopened = add("high", "lock held 5 h");
    assert_eq!(reopened["data"]["reopened"], true, "{reopened}");
    assert!(
        reopened["summary"]
            .as_str()
            .unwrap()
            .starts_with("reopened friction")
    );
    let on_disk: Value = serde_json::from_str(&std::fs::read_to_string(&record).unwrap()).unwrap();
    assert_eq!(on_disk["status"], "open");
    assert_eq!(on_disk["previous_resolution"]["resolution"], "fixed in #1");

    // Text mode: the summary alone.
    let text = call(&[
        "friction",
        "add",
        "--bundle",
        b,
        "--component",
        "mcp:browser",
        "--severity",
        "low",
        "browser",
        "timed",
        "out",
    ]);
    assert_eq!(text.exit, EXIT_DONE, "{text:?}");
    assert!(
        text.stdout.starts_with("recorded new friction `fp-"),
        "{text:?}"
    );
    assert_eq!(text.stdout.trim_end().lines().count(), 1, "{text:?}");
    assert!(
        text.stdout.contains("Nobody has accepted it yet."),
        "{text:?}"
    );
}

#[test]
fn friction_add_refuses_a_missing_or_unknown_severity_and_says_when_it_cannot_write() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    let b = root.to_str().unwrap();
    for severity in [&[][..], &["--severity", "urgent"][..]] {
        let mut args = vec!["friction", "add", "--bundle", b, "--component", "x"];
        args.extend_from_slice(severity);
        args.push("it broke");
        assert_one_line_refusal(&call(&args), EXIT_USAGE);
    }
    assert!(!root.join("desk/_friction").exists());

    write(&root, "desk/_friction", "a file where the folder should be");
    let (out, v) = call_json(&[
        "friction",
        "add",
        "--bundle",
        b,
        "--component",
        "x",
        "--severity",
        "low",
        "it broke",
    ]);
    assert_eq!(out.exit, EXIT_ERROR, "{out:?}");
    assert_eq!(v["error"]["code"], "friction_write_failed", "{v}");
    assert!(
        v["error"]["fix"].as_str().unwrap().contains("_friction"),
        "{v}"
    );
}

#[test]
fn peer_board_says_what_each_agent_gets_and_what_stays_off() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    let args = ["peer-board", "--bundle", root.to_str().unwrap()];
    let shown = || {
        let out = call(&args);
        assert_eq!(out.exit, EXIT_DONE, "{out:?}");
        out.stdout
    };
    assert!(shown().contains("no agent in Family gets a board"));
    assert!(!bundle_db_path(&root).exists());

    let peer = json!({"id": "biscuit", "name": "Biscuit", "kind": "agent", "trustLevel": "family",
        "externalIds": [{"provider": "a2a", "externalId": "did:key:z6MkPeer"}]});
    write(&root, "friends/biscuit.json", &peer.to_string());
    for id in ["home/boat", "job/offer"] {
        let card = "---\ntitle: Card\nstatus: processing\n---\n\nSoon.\n";
        write(&root, &format!("desk/{id}/task.md"), card);
    }
    let lesson = "- At Blue Harbor, ask before any deploy goes out.\n";
    write(&root, "psyche/TACIT.md", lesson);
    assert!(shown().contains("nothing is kept off; list a track"));

    let agent = std::fs::read_to_string(root.join("agent.json")).unwrap();
    let keep_off = |what: Value| {
        let mut agent: Value = serde_json::from_str(&agent).unwrap();
        agent["senses"]["a2a"] = json!({"keepOffBoard": what});
        write(&root, "agent.json", &agent.to_string());
    };
    keep_off(json!(["job/", "Blue Harbor", "Quill"]));
    assert_eq!(
        shown(),
        "Biscuit gets 1 card (home/boat), 0 lessons, 0 limits with each message\n\
         kept off by `senses.a2a.keepOffBoard` (job/, Blue Harbor, Quill): 1 card (job/offer), \
         1 lesson, 0 limits; nothing says Quill now\n"
    );
    let data = &call_json(&args).1["data"];
    assert_eq!(
        data["boards"]["did:key:z6MkPeer"]["cards"][0]["id"],
        "home/boat"
    );
    keep_off(json!("job/"));
    assert!(shown().contains("everything is kept off"));
}

#[test]
fn peer_board_leaves_job_recovery_to_live_startup() {
    use ouro_arc::{JobStatus, NewJob};

    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    let store = ArcStore::open_bundle(&root).unwrap();
    let id = "job-offline";
    store
        .register_job(&NewJob {
            job_id: id.into(),
            pid: u32::MAX,
            pgid: None,
            start_time_ns: 1,
            start_unix_us: None,
            command: "exit 7".into(),
            sandbox_profile: "test".into(),
            log_path: "out.log".into(),
            source: ouro_arc::Source::default(),
        })
        .unwrap();
    write(&root, "state/jobs/job-offline/exit", "7");
    let before = store.get_job(id).unwrap().unwrap();

    let (out, _) = call_json(&["peer-board", "--bundle", root.to_str().unwrap()]);
    assert_eq!(out.exit, EXIT_DONE);
    assert_eq!(store.get_job(id).unwrap().unwrap(), before);

    let live = ouro_daemon::Daemon::open(&root)
        .unwrap()
        .with_machine("here");
    let job = live.arc_store().unwrap().get_job(id).unwrap().unwrap();
    assert_eq!((job.status, job.exit_code), (JobStatus::Exited, Some(7)));
}
