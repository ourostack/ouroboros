//! Edits to a bundle's `agent.json` that keep every byte they don't change.

use serde_json::{Deserializer, Value};
use std::ops::Range;
use std::path::Path;

pub(crate) enum McpEdit<'a> {
    AutoUpdate(bool),
    Package(&'a str),
}

/// A held file lock, released when dropped. Closing the file isn't enough: a process being started
/// meanwhile has a copy of it, and would keep the lock until it runs its program.
struct Held<'a>(&'a std::fs::File);

impl Drop for Held<'_> {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

/// Change only the choice or the package token, preserving the rest of the launch verbatim.
pub(crate) fn edit_mcp(
    root: &Path,
    text: &str,
    server: &str,
    edit: McpEdit<'_>,
    still_running: impl Fn() -> bool,
) -> Result<(), String> {
    use std::io::Write;

    let path = root.join("agent.json");
    let entry = text
        .find('{')
        .and_then(|at| member(text, at, "mcpServers"))
        .and_then(|servers| member(text, servers.start, server))
        .filter(|entry| text[entry.start..].starts_with('{'))
        .ok_or_else(|| format!("no mcpServers.{server} in agent.json"))?;
    let edited = match edit {
        McpEdit::AutoUpdate(on) => match member(text, entry.start, "autoUpdate") {
            Some(old) => replace(text, old, &on.to_string()),
            None => insert(text, entry.start, &format!("\"autoUpdate\": {on}")),
        },
        McpEdit::Package(spec) => {
            // The caller verified args[0] is -y or --yes, so the first comma precedes args[1].
            let token = member(text, entry.start, "args")
                .and_then(|args| {
                    let end = args.end;
                    let (_, rest) = text[args].split_once(',')?;
                    let rest = rest.trim_start();
                    let mut arg = Deserializer::from_str(rest).into_iter::<String>();
                    arg.next()?.ok()?;
                    let start = end - rest.len();
                    Some(start..start + arg.byte_offset())
                })
                .ok_or("cannot locate the package in agent.json")?;
            replace(text, token, &Value::String(spec.into()).to_string())
        }
    };
    // The CLI and daemon can both have read the same file. Lock a stable file, not the
    // inode we're about to replace, through readback and any rollback.
    let state = root.join("state/mcp");
    let lock = std::fs::create_dir_all(&state)
        .and_then(|()| std::fs::File::create(state.join("updates.lock")))
        .map_err(|e| format!("cannot open the MCP update lock: {e}"))?;
    lock.try_lock()
        .map_err(|e| format!("cannot lock MCP updates: {e}"))?;
    let _held = Held(&lock);
    let read =
        || std::fs::read_to_string(&path).map_err(|e| format!("cannot read agent.json: {e}"));
    let save = |before: &str, after: &str| -> Result<(), String> {
        let write = |e| format!("cannot write agent.json: {e}");
        let _saving = ouro_arc::saving(root).map_err(write)?;
        let mut new = tempfile::NamedTempFile::new_in(root).map_err(write)?;
        new.write_all(after.as_bytes()).map_err(write)?;
        let permissions = std::fs::metadata(&path).map_err(write)?.permissions();
        new.as_file().set_permissions(permissions).map_err(write)?;
        if read()? != before {
            return Err("agent.json changed; no update written".into());
        }
        new.persist(&path).map_err(|e| write(e.error))?;
        Ok(())
    };
    if edited != text {
        save(text, &edited)?;
    }
    if read()? != edited {
        return Err("agent.json changed before the update could be verified".into());
    }
    if !still_running() {
        save(&edited, text)
            .map_err(|e| format!("new server exited; could not restore agent.json: {e}"))?;
        return Err("new server exited during the switch; restored agent.json".into());
    }
    Ok(())
}

/// Turns `sense` on in the `agent.json` of the bundle at `root`, with one text setting of its own
/// when there is one; whether that changed the file.
pub fn enable_sense(
    root: &Path,
    sense: &str,
    setting: Option<(&str, &str)>,
) -> Result<bool, String> {
    let _saving = ouro_arc::saving(root).map_err(|e| e.to_string())?;
    let path = root.join("agent.json");
    let text = std::fs::read_to_string(&path)
        .map_err(|e| format!("could not read {}: {e}", path.display()))?;
    let mut new = with_sense_on(&text, sense)?;
    if let Some((key, value)) = setting {
        new = with_setting(&new, sense, key, value);
    }
    // v1's name for iMessage. Both on would have doctor look for a sense ouro-v2 doesn't have.
    if sense == "imessage" {
        new = with_sense_off(&new, "bluebubbles");
    }
    if new == text {
        return Ok(false);
    }
    crate::models::write_atomically(&path, &new)?;
    Ok(true)
}

/// `text` (an `agent.json`) with `senses.<sense>.enabled` true and the sense's settings kept.
fn with_sense_on(text: &str, sense: &str) -> Result<String, String> {
    let body = text.strip_prefix('\u{feff}').unwrap_or(text);
    let bom = &text[..text.len() - body.len()];
    let root: Value =
        serde_json::from_str(body).map_err(|e| format!("agent.json is not valid JSON: {e}"))?;
    if !root.is_object() {
        return Err("agent.json must hold a JSON object".into());
    }
    let on = r#"{"enabled": true}"#;
    let named = Value::String(sense.into()).to_string();
    let top = body.find('{').unwrap_or_default();
    let edited = match member(body, top, "senses") {
        None => insert(body, top, &format!(r#""senses": {{{named}: {on}}}"#)),
        Some(senses) if !body[senses.clone()].starts_with('{') => {
            replace(body, senses, &format!("{{{named}: {on}}}"))
        }
        Some(senses) => match member(body, senses.start, sense) {
            None => insert(body, senses.start, &format!("{named}: {on}")),
            Some(entry) if &body[entry.clone()] == "true" => body.to_string(),
            Some(entry) if !body[entry.clone()].starts_with('{') => replace(body, entry, on),
            Some(entry) => match member(body, entry.start, "enabled") {
                Some(enabled) => replace(body, enabled, "true"),
                None => insert(body, entry.start, r#""enabled": true"#),
            },
        },
    };
    Ok(format!("{bom}{edited}"))
}

/// `text`, a valid `agent.json`, with `sense` off if it was on, and its settings kept.
fn with_sense_off(text: &str, sense: &str) -> String {
    let top = text.find('{').unwrap_or_default();
    let entry = member(text, top, "senses")
        .filter(|all| text[all.clone()].starts_with('{'))
        .and_then(|all| member(text, all.start, sense));
    match entry {
        Some(entry) if &text[entry.clone()] == "true" => replace(text, entry, "false"),
        Some(entry) if text[entry.clone()].starts_with('{') => {
            match member(text, entry.start, "enabled") {
                Some(enabled) => replace(text, enabled, "false"),
                None => insert(text, entry.start, r#""enabled": false"#),
            }
        }
        _ => text.into(),
    }
}

/// `text`, an `agent.json` where `sense` is on, with that sense's setting `key` as `value`.
fn with_setting(text: &str, sense: &str, key: &str, value: &str) -> String {
    let value = Value::String(value.into()).to_string();
    let named = format!("{}: {value}", Value::String(key.into()));
    let top = text.find('{').unwrap_or_default();
    let entry = member(text, top, "senses").and_then(|all| member(text, all.start, sense));
    match entry {
        None => text.into(),
        Some(entry) if !text[entry.clone()].starts_with('{') => {
            replace(text, entry, &format!(r#"{{"enabled": true, {named}}}"#))
        }
        Some(entry) => match member(text, entry.start, key) {
            Some(old) => replace(text, old, &value),
            None => insert(text, entry.start, &named),
        },
    }
}

fn replace(text: &str, at: Range<usize>, with: &str) -> String {
    format!("{}{with}{}", &text[..at.start], &text[at.end..])
}

/// `text` with `new` as the first member of the object that starts at `object`, on a line of its
/// own when the member after it has one.
fn insert(text: &str, object: usize, new: &str) -> String {
    let (before, after) = text.split_at(object + 1);
    let rest = after.trim_start();
    if rest.starts_with('}') {
        return format!("{before}{new}{rest}");
    }
    let space = &after[..after.len() - rest.len()];
    let gap = if space.is_empty() { " " } else { space };
    format!("{before}{space}{new},{gap}{rest}")
}

/// Where the value of `key` lies in valid JSON `text`, in the object that starts at `object`. The
/// last one counts when the key is there twice, as it does for whoever parses it.
fn member(text: &str, object: usize, key: &str) -> Option<Range<usize>> {
    let skip = |at: usize| at + (text[at..].len() - text[at..].trim_start().len());
    let value = |at: usize| {
        let mut one = Deserializer::from_str(&text[at..]).into_iter::<Value>();
        let value = one.next()?.ok()?;
        Some((value, at + one.byte_offset()))
    };
    let mut found = None;
    let mut at = skip(object + 1);
    while text[at..].starts_with('"') {
        let (name, end) = value(at)?;
        let start = skip(skip(end) + 1);
        let (_, end) = value(start)?;
        if name == key {
            found = Some(start..end);
        }
        at = skip(end);
        if text[at..].starts_with(',') {
            at = skip(at + 1);
        }
    }
    found
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn clock() -> std::sync::Arc<dyn ouro_core::Clock> {
        std::sync::Arc::new(ouro_core::ManualClock::new(1))
    }

    fn run(tools: &dyn ouro_core::ToolExecutor, name: &str, input: Value) {
        let call = ouro_core::ToolCall {
            id: "c".into(),
            name: name.into(),
            input,
        };
        let ctx = ouro_core::ToolContext {
            bundle_id: "b".into(),
            session_id: "s".into(),
            trust: ouro_core::Trust::Family,
            approved: false,
            subagent_depth: 0,
            action_key: None,
        };
        let done = tools.execute(&call, &ctx);
        assert!(!done.is_error, "{name}: {}", done.content);
    }

    /// Saves the daemon makes to synced files, held back while sync replaces files and then made on
    /// what sync put there.
    #[test]
    fn saves_wait_for_bundle_sync_and_keep_what_it_brought() {
        type Save = fn(&Path);
        let saves: [(&str, &str, &str, Save); 6] = [
            (
                "agent.json",
                r#"{"note": "ours"}"#,
                r#"{"note": "theirs"}"#,
                |root| assert!(enable_sense(root, "teams", None).unwrap()),
            ),
            (
                "agent.json",
                r#"{"mcpServers": {"x": {"args": []}}}"#,
                r#"{"note": "theirs", "mcpServers": {"x": {"args": []}}}"#,
                |root| {
                    // Its caller read the file before the merge, so it says so and writes nothing.
                    let before = r#"{"mcpServers": {"x": {"args": []}}}"#;
                    let no = edit_mcp(root, before, "x", McpEdit::AutoUpdate(true), || true);
                    assert!(no.unwrap_err().contains("agent.json changed"));
                },
            ),
            (
                "friends/_rhythms/sam.json",
                r#"{"note": "ours"}"#,
                r#"{"note": "theirs"}"#,
                |root| {
                    let zone = "Asia/Tokyo";
                    crate::local_time::set_zone(root, "sam", "Sam", zone, "person", 1).unwrap();
                },
            ),
            (
                "desk/_friction/fp-1.json",
                r#"{"fingerprint": "fp-1", "note": "ours"}"#,
                r#"{"fingerprint": "fp-1", "note": "theirs"}"#,
                |root| {
                    let report = crate::nerves::friction::Report {
                        component: "door".into(),
                        severity: "low".into(),
                        symptom: "It sticks.".into(),
                        fingerprint: Some("fp-1".into()),
                        evidence: None,
                        suggested_fix: None,
                        board: None,
                    };
                    crate::nerves::friction::record(root, report, "chat", 1).unwrap();
                },
            ),
            (
                "desk/_record/diary/1970-01-01.md",
                "ours\n",
                "theirs\n",
                |root| {
                    let tools = crate::DaemonTools::new(root.into(), clock());
                    run(
                        &tools,
                        "desk_record_write",
                        serde_json::json!({"text": "Mine."}),
                    );
                },
            ),
            (
                "habits/walk.md",
                "---\nnote: ours\ncadence: 1h\n---\nWalk.\n",
                "---\nnote: theirs\ncadence: 1h\n---\nWalk.\n",
                |root| {
                    let store = ouro_arc::ArcStore::open(&root.join("state/ouro.db")).unwrap();
                    let tools =
                        crate::heart::schedule_tools::ScheduleTools::new(store.into(), clock())
                            .with_bundle_root(root.into());
                    run(
                        &tools,
                        "tune_habit",
                        serde_json::json!({"id": "walk", "cadence": "2h"}),
                    );
                },
            ),
        ];
        for (file, before, merged, save) in saves {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join(file);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, before).unwrap();
            let sync = ouro_arc::saves_lock(dir.path()).unwrap();
            sync.lock().unwrap();
            std::thread::scope(|s| {
                let saving = s.spawn(|| save(dir.path()));
                std::thread::sleep(std::time::Duration::from_millis(300));
                assert_eq!(std::fs::read_to_string(&path).unwrap(), before, "{file}");
                std::fs::write(&path, merged).unwrap();
                sync.unlock().unwrap();
                saving.join().unwrap();
            });
            let now = std::fs::read_to_string(&path).unwrap();
            assert!(now.contains("theirs"), "{file}: {now}");
            // The MCP edit is refused.
            assert!(
                now != merged || merged.contains("mcpServers"),
                "{file}: {now}"
            );
        }
    }

    /// The daemon makes these again later, so that a merge holds up neither its start nor its stop.
    #[test]
    fn its_own_upkeep_is_put_off_while_bundle_sync_replaces_files() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let files = [
            ("bundle-meta.json", r#"{"runtimeVersion": "1"}"#),
            ("friends/_rhythms/sam.json", r#"{"quietHours": 1}"#),
            ("psyche/TACIT.md", "Stay.\nDrop me.\n"),
        ];
        for (file, text) in files {
            let path = root.join(file);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        }
        let sync = ouro_arc::saves_lock(root).unwrap();
        let upkeep = || {
            let mut errors = vec![];
            let tacit = root.join("psyche/TACIT.md");
            (
                ouro_arc::update_bundle_runtime_version(root, "2").unwrap(),
                crate::local_time::drop_quiet_hours(root, &mut errors) == 1 && errors.is_empty(),
                crate::heart::notes::drop_line(root, &tacit, "Drop me.", "it is over", 1).is_ok(),
            )
        };
        sync.lock().unwrap();
        assert_eq!(upkeep(), (false, false, false));
        for (file, text) in files {
            assert_eq!(std::fs::read_to_string(root.join(file)).unwrap(), text);
        }
        sync.unlock().unwrap();
        assert_eq!(upkeep(), (true, true, true));
    }

    #[test]
    fn an_mcp_switch_honours_a_new_pin_and_undoes_a_failed_handoff() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let path = root.join("agent.json");
        let before = "\u{feff}{\n  \"mcpServers\": {\"friends\": {\"autoUpdate\": true, \"args\": [\"-y\", \"@ouro.bot/friends@1.0.0\", \"@ouro.bot/friends@1.0.0\"]}}\n}\n";
        let after = before.replacen("@1.0.0", "@1.0.1", 1);
        let read = || std::fs::read_to_string(&path).unwrap();
        let switch = || McpEdit::Package("@ouro.bot/friends@1.0.1");
        std::fs::write(&path, before).unwrap();
        let failed = edit_mcp(root, before, "friends", switch(), || {
            assert_eq!(read(), after);
            let concurrent = edit_mcp(root, &after, "friends", McpEdit::AutoUpdate(false), || true);
            assert!(concurrent.unwrap_err().contains("cannot lock MCP updates"));
            false
        });
        assert!(failed.unwrap_err().contains("restored agent.json"));
        assert_eq!(read(), before);
        edit_mcp(root, before, "friends", McpEdit::AutoUpdate(false), || true).unwrap();
        assert!(edit_mcp(root, before, "friends", switch(), || true).is_err());
        assert_eq!(read(), before.replace("true", "false"));
    }

    #[test]
    fn a_sense_is_turned_on_and_every_other_byte_stays() {
        for (before, after) in [
            (r#"{}"#, r#"{"senses": {"telegram": {"enabled": true}}}"#),
            (
                "\u{feff}{\n  \"name\": \"a{da\",\n  \"n\": 1.50\n}\n",
                "\u{feff}{\n  \"senses\": {\"telegram\": {\"enabled\": true}},\n  \"name\": \"a{da\",\n  \"n\": 1.50\n}\n",
            ),
            (
                "{\"senses\": {\n    \"cli\": {\"enabled\": true}\n  }, \"z\": 1}",
                "{\"senses\": {\n    \"telegram\": {\"enabled\": true},\n    \"cli\": {\"enabled\": true}\n  }, \"z\": 1}",
            ),
            (
                r#"{"x":{"telegram":{"enabled":false}},"senses":{"telegram":{"a":[1,"}"],"enabled":false}}}"#,
                r#"{"x":{"telegram":{"enabled":false}},"senses":{"telegram":{"a":[1,"}"],"enabled":true}}}"#,
            ),
            (
                r#"{"senses":{"telegram":{"ceiling":"friend"}}}"#,
                r#"{"senses":{"telegram":{"enabled": true, "ceiling":"friend"}}}"#,
            ),
            (
                r#"{"senses":{"telegram":false}}"#,
                r#"{"senses":{"telegram":{"enabled": true}}}"#,
            ),
            (
                r#"{"senses":null}"#,
                r#"{"senses":{"telegram": {"enabled": true}}}"#,
            ),
            (
                r#"{"senses":{"telegram":true}}"#,
                r#"{"senses":{"telegram":true}}"#,
            ),
        ] {
            let edited = with_sense_on(before, "telegram").unwrap();
            assert_eq!(edited, after);
            assert_eq!(with_sense_on(&edited, "telegram").unwrap(), edited);
        }
        for (before, after) in [
            (
                "\u{feff}{\"senses\": {\"a2a\": true}}",
                "\u{feff}{\"senses\": {\"a2a\": {\"enabled\": true, \"listen\": \"[::1]:9\"}}}",
            ),
            (
                r#"{"senses":{"a2a":{"listen":1,"enabled":true}}}"#,
                r#"{"senses":{"a2a":{"listen":"[::1]:9","enabled":true}}}"#,
            ),
            (
                r#"{"senses":{"a2a":{"enabled":true}}}"#,
                r#"{"senses":{"a2a":{"listen": "[::1]:9", "enabled":true}}}"#,
            ),
        ] {
            assert_eq!(with_setting(before, "a2a", "listen", "[::1]:9"), after);
        }
        for (before, after) in [
            (r#"{"senses":{"old":true}}"#, r#"{"senses":{"old":false}}"#),
            (
                r#"{"senses":{"old":{"port":1,"enabled":true}}}"#,
                r#"{"senses":{"old":{"port":1,"enabled":false}}}"#,
            ),
            (
                r#"{"senses":{"old":{"port":1}}}"#,
                r#"{"senses":{"old":{"enabled": false, "port":1}}}"#,
            ),
            (r#"{"senses":{"old":false}}"#, r#"{"senses":{"old":false}}"#),
            (r#"{"senses":{"a2a":true}}"#, r#"{"senses":{"a2a":true}}"#),
            (r#"{"name":"ada"}"#, r#"{"name":"ada"}"#),
        ] {
            assert_eq!(with_sense_off(before, "old"), after);
        }
        assert!(with_sense_on("[]", "telegram").is_err());
        assert!(with_sense_on("{", "telegram").is_err());
    }
}
