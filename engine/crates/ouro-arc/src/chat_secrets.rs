//! Vault-confirmed chat values: scrub writes, including writes by turns that still hold the value.

use crate::error::{ArcError, Result, io_err};
use crate::store::ArcStore;
use rusqlite::functions::FunctionFlags;
use rusqlite::{Connection, params};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, PoisonError, RwLock, Weak};

#[derive(Default)]
pub(crate) struct ChatSecrets {
    values: RwLock<Vec<(String, String)>>,
}

/// Set in a database once its old pages are rewritten. An earlier build freed pages without
/// wiping them; every connection here wipes what it frees, so one VACUUM per file is enough.
const PAGES_CLEAN: &str = "chat-secrets-pages-clean";

static STORES: LazyLock<Mutex<BTreeMap<PathBuf, Weak<ChatSecrets>>>> =
    LazyLock::new(Mutex::default);

pub(crate) fn shared(path: &Path) -> Arc<ChatSecrets> {
    let mut stores = STORES.lock().unwrap_or_else(PoisonError::into_inner);
    let key = path
        .canonicalize()
        .unwrap_or_else(|_| std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf()));
    if let Some(found) = stores.get(&key).and_then(Weak::upgrade) {
        return found;
    }
    let found = Arc::new(ChatSecrets::default());
    stores.insert(key, Arc::downgrade(&found));
    found
}

/// Whether `input` can hold a value as it is or JSON-escaped. A whole database goes through
/// [`hide`], so most records are settled without parsing them.
fn may_hold(input: &str, values: &[(String, String)]) -> bool {
    let escaped = input.contains('\\');
    let unicode = escaped && input.contains("\\u");
    values.iter().any(|(secret, _)| {
        input.contains(secret.as_str())
            || unicode
            || escaped
                && secret
                    .chars()
                    .any(|c| matches!(c, '"' | '\\' | '/') || c.is_control())
    })
}

fn hide(input: &str, values: &[(String, String)]) -> Result<String> {
    if !may_hold(input, values) {
        return Ok(input.to_owned());
    }
    fn text(input: &str, values: &[(String, String)]) -> Result<String> {
        let mut out = input.to_owned();
        for (secret, marker) in values {
            let protected: Vec<_> = std::iter::once("[REDACTED]")
                .chain(values.iter().flat_map(|(_, marker)| {
                    let item = marker
                        .strip_prefix("[REDACTED:")
                        .and_then(|s| s.strip_suffix(']'))
                        .filter(|item| item.starts_with("chat-secrets/"));
                    std::iter::once(marker.as_str()).chain(item)
                }))
                .flat_map(|word| out.match_indices(word).map(|(at, _)| (at, at + word.len())))
                .collect();
            let mut next = String::new();
            let mut end = 0;
            for (start, _) in out.match_indices(secret) {
                let stop = start + secret.len();
                let embedded = (secret.starts_with(char::is_alphanumeric)
                    && out[..start]
                        .chars()
                        .next_back()
                        .is_some_and(char::is_alphanumeric))
                    || (secret.ends_with(char::is_alphanumeric)
                        && out[stop..]
                            .chars()
                            .next()
                            .is_some_and(char::is_alphanumeric));
                let reference = protected.iter().any(|(a, b)| start < *b && stop > *a);
                if !embedded
                    && reference
                    && !protected.iter().any(|(a, b)| *a <= start && stop <= *b)
                {
                    return Err(ArcError::Invalid {
                        what: "chat secret cleanup",
                        detail: "a complete value overlaps a protected vault reference; the vault copy is safe but this content still needs cleanup".into(),
                    });
                }
                if !embedded && !reference {
                    next.push_str(&out[end..start]);
                    next.push_str(marker);
                    end = stop;
                }
            }
            next.push_str(&out[end..]);
            out = next;
        }
        Ok(out)
    }
    fn literal(input: &str, values: &[(String, String)]) -> Result<Option<String>> {
        if !values.iter().any(|(secret, _)| input == secret) {
            return Ok(None);
        }
        let hidden = text(input, values)?;
        if hidden == input {
            return Err(ArcError::Invalid {
                what: "chat secret cleanup",
                detail: "the complete value overlaps a protected vault reference; the vault copy is safe but this content still needs cleanup".into(),
            });
        }
        Ok(Some(hidden))
    }
    if let Some(hidden) = literal(input, values)? {
        return Ok(if serde_json::from_str::<Value>(input).is_ok() {
            serde_json::to_string(&hidden)?
        } else {
            hidden
        });
    }
    fn value(input: &Value, values: &[(String, String)], identity: bool) -> Result<Value> {
        Ok(match input {
            Value::String(s) if identity => Value::String(s.clone()),
            Value::String(s) => Value::String(if let Some(hidden) = literal(s, values)? {
                hidden
            } else if s.trim_start().starts_with(['{', '[', '"']) {
                hide(s, values)?
            } else {
                text(s, values)?
            }),
            Value::Array(items) => Value::Array(
                items
                    .iter()
                    .map(|v| value(v, values, identity))
                    .collect::<Result<_>>()?,
            ),
            Value::Object(items) => {
                let mut hidden = serde_json::Map::new();
                for (key, val) in items {
                    let identity = key == "id"
                        || key.ends_with("_id")
                        || key.ends_with("_ids")
                        || key.ends_with("Id")
                        || key.ends_with("Ids")
                        || matches!(
                            key.as_str(),
                            "reply_to" | "session" | "name" | "username" | "movedTo"
                        );
                    // Schema labels are not copies of an ordinary-word password.
                    let key = if identity
                        || matches!(
                            key.as_str(),
                            "id" | "key"
                                | "item"
                                | "type"
                                | "role"
                                | "text"
                                | "content"
                                | "body"
                                | "title"
                                | "name"
                                | "status"
                                | "note"
                                | "data"
                                | "media_type"
                                | "transport"
                                | "kind"
                        ) {
                        key.clone()
                    } else {
                        text(key, values)?
                    };
                    if hidden.contains_key(&key) {
                        return Err(ArcError::Invalid {
                            what: "chat secret cleanup",
                            detail: "hiding object keys would merge separate entries; the vault copy is safe but this record still needs cleanup".into(),
                        });
                    }
                    let enum_value = matches!(key.as_str(), "status" | "role" | "type" | "lane")
                        && val.as_str().is_some_and(|s| {
                            matches!(
                                s,
                                "pending"
                                    | "running"
                                    | "completed"
                                    | "abandoned"
                                    | "exited"
                                    | "dead"
                                    | "killed"
                                    | "attempted"
                                    | "receipt"
                                    | "unknown"
                                    | "cleared"
                                    | "system"
                                    | "user"
                                    | "assistant"
                                    | "tool"
                                    | "text"
                                    | "image"
                                    | "audio"
                                    | "outward"
                                    | "inner"
                            )
                        });
                    hidden.insert(
                        key,
                        if enum_value {
                            val.clone()
                        } else {
                            value(val, values, identity)?
                        },
                    );
                }
                Value::Object(hidden)
            }
            other => other.clone(),
        })
    }
    if let Ok(parsed) = serde_json::from_str::<Value>(input) {
        if !parsed.is_string() && !parsed.is_array() && !parsed.is_object() {
            let hidden = text(input, values)?;
            return Ok(if hidden == input {
                hidden
            } else {
                serde_json::to_string(&hidden)?
            });
        }
        let hidden = value(&parsed, values, false)?;
        if hidden != parsed {
            return Ok(hidden.to_string());
        }
        return Ok(input.to_owned());
    }
    // JSONL and prose containing serialized records need decoded matching too.
    if input.contains('\n')
        && input
            .lines()
            .all(|line| line.trim().is_empty() || serde_json::from_str::<Value>(line).is_ok())
    {
        let mut hidden = String::new();
        for line in input.split_inclusive('\n') {
            if let Some(line) = line.strip_suffix('\n') {
                hidden.push_str(&hide(line, values)?);
                hidden.push('\n');
            } else {
                hidden.push_str(&hide(line, values)?);
            }
        }
        return Ok(hidden);
    }
    text(input, values)
}

fn quoted(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

fn tables(conn: &Connection) -> Result<Vec<(String, Vec<String>)>> {
    let mut stmt = conn.prepare(
        "SELECT name FROM pragma_table_list WHERE schema='main' AND type='table' \
         AND name NOT LIKE 'sqlite_%'",
    )?;
    let names = stmt
        .query_map([], |row| row.get::<_, String>(0))?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    let mut found = Vec::new();
    for name in names {
        let mut stmt = conn.prepare(
            "SELECT name FROM pragma_table_info(?1) WHERE type='TEXT' \
             AND name IN ('body','payload','receipt','last_error','command','preparation','doc_id')",
        )?;
        let columns = stmt
            .query_map([&name], |row| row.get::<_, String>(0))?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        if !columns.is_empty() {
            found.push((name, columns));
        }
    }
    Ok(found)
}

pub(crate) fn install(conn: &Connection, secrets: &Arc<ChatSecrets>) -> Result<()> {
    let present = secrets.clone();
    conn.create_scalar_function(
        "ouro_chat_secrets_present",
        0,
        FunctionFlags::SQLITE_UTF8,
        move |_| {
            Ok(!present
                .values
                .read()
                .unwrap_or_else(PoisonError::into_inner)
                .is_empty())
        },
    )?;
    let secrets = secrets.clone();
    conn.create_scalar_function(
        "ouro_hide_chat_secret",
        1,
        FunctionFlags::SQLITE_UTF8,
        move |ctx| {
            let input = ctx.get::<Option<String>>(0)?;
            let values = secrets
                .values
                .read()
                .unwrap_or_else(PoisonError::into_inner);
            input
                .map(|s| hide(&s, &values))
                .transpose()
                .map_err(|e| rusqlite::Error::UserFunctionError(Box::new(e)))
        },
    )?;
    if conn.is_readonly("main")? {
        return Ok(());
    }
    // The AFTER filters must finish before dirty pages can reach the WAL.
    conn.execute_batch("PRAGMA secure_delete=ON; PRAGMA cache_spill=OFF")?;
    for (name, columns) in tables(conn)? {
        let table = quoted(&name);
        let scope = if name == "runtime_blobs" {
            " AND NOT (NEW.key >= 'chat-secret:' AND NEW.key < 'chat-secret;')"
        } else {
            ""
        };
        let changes = columns
            .iter()
            .map(|c| {
                let col = quoted(c);
                format!("{col}=ouro_hide_chat_secret(NEW.{col})")
            })
            .collect::<Vec<_>>()
            .join(",");
        let changed = columns
            .iter()
            .map(|c| {
                let col = quoted(c);
                format!("NEW.{col} IS NOT ouro_hide_chat_secret(NEW.{col})")
            })
            .collect::<Vec<_>>()
            .join(" OR ");
        for (suffix, event) in [("insert", "INSERT"), ("update", "UPDATE")] {
            let trigger = quoted(&format!("ouro_hide_{name}_{suffix}"));
            conn.execute_batch(&format!(
                "CREATE TEMP TRIGGER IF NOT EXISTS {trigger} AFTER {event} ON main.{table} \
                 WHEN ouro_chat_secrets_present(){scope} AND ({changed}) BEGIN UPDATE {table} SET {changes} \
                 WHERE rowid=NEW.rowid; END"
            ))?;
        }
    }
    Ok(())
}

/// Which rows of a table still hold a value, and what hides it.
fn dirty(name: &str, columns: &[String]) -> (String, String) {
    let scope = if name == "runtime_blobs" {
        " AND NOT (key >= 'chat-secret:' AND key < 'chat-secret;')"
    } else {
        ""
    };
    let (mut changes, mut changed) = (Vec::new(), Vec::new());
    for c in columns {
        let c = quoted(c);
        changes.push(format!("{c}=ouro_hide_chat_secret({c})"));
        changed.push(format!("{c} IS NOT ouro_hide_chat_secret({c})"));
    }
    (
        changes.join(","),
        format!("({}){scope}", changed.join(" OR ")),
    )
}

fn stored(conn: &Connection) -> Result<Vec<(String, Vec<String>)>> {
    let mut found = tables(conn)?;
    if has_fts(conn)? {
        let columns = ["title", "body", "doc_id"].map(str::to_owned).to_vec();
        found.push(("memory_fts".into(), columns));
    }
    Ok(found)
}

fn scrub(conn: &Connection) -> Result<()> {
    let rewrite_index = !pages_clean(conn)?;
    for (name, columns) in stored(conn)? {
        let (changes, mut wanted) = dirty(&name, &columns);
        if name == "memory_fts" && rewrite_index {
            wanted = "1".into();
        }
        conn.execute(
            &format!("UPDATE {} SET {changes} WHERE {wanted}", quoted(&name)),
            [],
        )?;
    }
    Ok(())
}

fn holds_any(conn: &Connection) -> Result<bool> {
    for (name, columns) in stored(conn)? {
        let (_, wanted) = dirty(&name, &columns);
        let found: bool = conn.query_row(
            &format!(
                "SELECT EXISTS(SELECT 1 FROM {} WHERE {wanted})",
                quoted(&name)
            ),
            [],
            |row| row.get(0),
        )?;
        if found {
            return Ok(true);
        }
    }
    Ok(false)
}

fn has_blobs(conn: &Connection) -> Result<bool> {
    Ok(conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='runtime_blobs')",
        [],
        |row| row.get(0),
    )?)
}

fn pages_clean(conn: &Connection) -> Result<bool> {
    Ok(has_blobs(conn)?
        && conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM runtime_blobs WHERE key=?1)",
            [PAGES_CLEAN],
            |row| row.get(0),
        )?)
}

fn has_fts(conn: &Connection) -> Result<bool> {
    Ok(conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE name='memory_fts')",
        [],
        |row| row.get(0),
    )?)
}

fn secure_index(conn: &Connection) -> Result<()> {
    if has_fts(conn)? {
        conn.execute(
            "INSERT INTO memory_fts(memory_fts,rank) VALUES('secure-delete',1)",
            [],
        )?;
    }
    Ok(())
}

fn erase_free_pages(conn: &Connection) -> Result<()> {
    let checkpoint = || -> Result<()> {
        let busy: i64 = conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |r| r.get(0))?;
        if busy != 0 {
            return Err(ArcError::Invalid {
                what: "chat secret cleanup",
                detail: "a reader still holds old database pages; retry saving the secret".into(),
            });
        }
        Ok(())
    };
    checkpoint()?;
    if pages_clean(conn)? {
        return Ok(());
    }
    conn.execute_batch("VACUUM")?;
    if has_blobs(conn)? {
        conn.execute(
            "INSERT OR IGNORE INTO runtime_blobs(key,body) VALUES(?1,'{}')",
            [PAGES_CLEAN],
        )?;
    }
    checkpoint()
}

impl ArcStore {
    /// Registers a value only after the caller has confirmed its vault custody.
    pub fn register_chat_secret(&self, item: &str, value: &str) -> Result<()> {
        if value.is_empty() || !item.starts_with("chat-secrets/") {
            return Err(ArcError::Invalid {
                what: "chat secret",
                detail: "a nonempty value and a chat-secrets/ item are required".into(),
            });
        }
        let mut values = self
            .chat_secrets
            .values
            .write()
            .unwrap_or_else(PoisonError::into_inner);
        let marker = format!("[REDACTED:{item}]");
        if !values.iter().any(|(v, m)| v == value && m == &marker) {
            values.push((value.into(), marker));
            values.sort_by_key(|(v, _)| std::cmp::Reverse(v.len()));
        }
        Ok(())
    }

    /// Call only after the vault has confirmed `value`. The reference contains no secret.
    /// Failure never removes the vault copy, and the write filter remains installed for retry.
    pub fn keep_chat_secret(&self, item: &str, value: &str) -> Result<()> {
        let _backups = crate::backup::lock_backups();
        let mut conn = self.lock_conn();
        self.register_chat_secret(item, value)?;
        // `cleaned` is added only once every copy is gone, so a restart knows to finish the rest.
        conn.execute(
            "INSERT INTO runtime_blobs(key,body) VALUES(?1,?2) \
             ON CONFLICT(key) DO UPDATE SET body=excluded.body,generation=generation+1",
            params![
                format!("chat-secret:{item}"),
                json!({"item":item}).to_string()
            ],
        )?;
        self.clean(&mut conn)
    }

    /// After values are loaded again: hides what was stored while they weren't, and finishes a
    /// cleanup that stopped part way. Reads first, on its own connection, so a large clean
    /// store keeps working meanwhile.
    pub fn recheck_chat_secrets(&self) -> Result<()> {
        let reader = Connection::open(self.path())?;
        reader.busy_timeout(crate::store::SQLITE_BUSY_TIMEOUT)?;
        install(&reader, &self.chat_secrets)?;
        let mut unfinished = false;
        for item in self.loaded_items() {
            unfinished |= reader.query_row(
                "SELECT EXISTS(SELECT 1 FROM runtime_blobs WHERE key=?1 \
                 AND json_extract(body,'$.cleaned') IS NULL)",
                [format!("chat-secret:{item}")],
                |row| row.get::<_, bool>(0),
            )?;
        }
        let wanted = unfinished || holds_any(&reader)?;
        drop(reader);
        if !wanted {
            return Ok(());
        }
        let _backups = crate::backup::lock_backups();
        self.clean(&mut self.lock_conn())
    }

    fn loaded_items(&self) -> Vec<String> {
        self.chat_secrets
            .values
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .filter_map(|(_, marker)| marker.strip_prefix("[REDACTED:")?.strip_suffix(']'))
            .map(str::to_owned)
            .collect()
    }

    fn clean(&self, conn: &mut Connection) -> Result<()> {
        secure_index(conn)?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        scrub(&tx)?;
        tx.commit()?;
        erase_free_pages(conn)?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        self.scrub_chat_files()?;
        for item in self.loaded_items() {
            tx.execute(
                "UPDATE runtime_blobs SET body=json_set(body,'$.cleaned',1) WHERE key=?1",
                [format!("chat-secret:{item}")],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    pub fn hide_chat_text(&self, text: &str) -> Result<String> {
        let values = self
            .chat_secrets
            .values
            .read()
            .unwrap_or_else(PoisonError::into_inner);
        hide(text, &values)
    }

    /// Hide known shapes in derived text without claiming custody or changing the original.
    pub fn hide_chat_projection(
        &self,
        text: &str,
        redactor: &ouro_core::redact::SecretRedactor,
    ) -> Result<String> {
        let registered = self
            .chat_secrets
            .values
            .read()
            .unwrap_or_else(PoisonError::into_inner);
        let mut values = registered.clone();
        for secret in redactor.shaped_secrets(text) {
            if !values.iter().any(|(value, _)| value == &secret) {
                values.push((secret, "[REDACTED]".into()));
            }
        }
        values.sort_by_key(|(value, _)| std::cmp::Reverse(value.len()));
        hide(text, &values)
    }

    pub fn chat_secret_items(&self) -> Result<Vec<String>> {
        let conn = self.lock_conn();
        let mut stmt = conn.prepare(
            "SELECT json_extract(body,'$.item') FROM runtime_blobs \
             WHERE key >= 'chat-secret:' AND key < 'chat-secret;' ORDER BY key",
        )?;
        Ok(stmt
            .query_map([], |r| r.get(0))?
            .collect::<std::result::Result<_, _>>()?)
    }

    fn scrub_chat_files(&self) -> Result<()> {
        let state = self.path().parent().ok_or_else(|| ArcError::Invalid {
            what: "chat secret cleanup",
            detail: "the database has no state directory".into(),
        })?;
        self.scrub_chat_directory(state, None)?;
        if let Some(bundle) = state.parent() {
            for relative in ["arc", "desk", "friends", "_impressions"] {
                let copies = bundle.join(relative);
                match std::fs::symlink_metadata(&copies) {
                    Ok(m) if m.is_dir() => self.scrub_chat_directory(&copies, None)?,
                    Ok(_) => {}
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(e) => return Err(io_err(&copies, e)),
                }
            }
            self.scrub_chat_directory(bundle, Some("cares.md"))?;
        }
        Ok(())
    }

    fn scrub_chat_directory(&self, dir: &Path, only: Option<&str>) -> Result<()> {
        let mut wal = self.path().as_os_str().to_owned();
        wal.push("-wal");
        let mut shm = self.path().as_os_str().to_owned();
        shm.push("-shm");
        for entry in std::fs::read_dir(dir).map_err(|e| io_err(dir, e))? {
            let entry = entry.map_err(|e| io_err(dir, e))?;
            if only.is_some_and(|name| entry.file_name() != name) {
                continue;
            }
            let path = entry.path();
            if path == self.path()
                || path.as_os_str() == wal.as_os_str()
                || path.as_os_str() == shm.as_os_str()
            {
                continue;
            }
            if entry.file_name() == ".git" {
                continue;
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            if self.hide_chat_text(&name)? != name {
                return Err(ArcError::Invalid {
                    what: "chat secret cleanup",
                    detail: "a stored filename contains the secret; the vault copy is safe, but rename the file before retrying cleanup".into(),
                });
            }
            let kind = entry.file_type().map_err(|e| io_err(&path, e))?;
            if kind.is_dir() {
                self.scrub_chat_directory(&path, None)?;
            } else if kind.is_file() && path != self.path() {
                let extension = path
                    .extension()
                    .and_then(|e| e.to_str())
                    .unwrap_or_default();
                if extension == "db" && path.parent() == Some(self.backups_dir().as_path()) {
                    let mut conn = Connection::open(&path)?;
                    install(&conn, &self.chat_secrets)?;
                    secure_index(&conn)?;
                    let tx = conn.transaction()?;
                    scrub(&tx)?;
                    tx.commit()?;
                    erase_free_pages(&conn)?;
                } else {
                    let values = self
                        .chat_secrets
                        .values
                        .read()
                        .unwrap_or_else(PoisonError::into_inner);
                    let bytes = std::fs::read(&path).map_err(|e| io_err(&path, e))?;
                    let utf16 = bytes.starts_with(&[255, 254]) || bytes.starts_with(&[254, 255]);
                    let little = bytes.starts_with(&[255, 254]);
                    if !utf16
                        && values.iter().any(|(secret, _)| {
                            [true, false].iter().any(|little| {
                                let encoded: Vec<u8> = secret
                                    .encode_utf16()
                                    .flat_map(|unit| {
                                        if *little {
                                            unit.to_le_bytes()
                                        } else {
                                            unit.to_be_bytes()
                                        }
                                    })
                                    .collect();
                                bytes.windows(encoded.len()).any(|part| part == encoded)
                            })
                        })
                    {
                        return Err(ArcError::Invalid {
                            what: "chat secret cleanup",
                            detail: "an encoded stored copy has no text encoding marker; the vault copy is safe but this file still needs cleanup".into(),
                        });
                    }
                    if !utf16
                        && bytes
                            .iter()
                            .any(|b| b.is_ascii_control() && !matches!(b, b'\t' | b'\n' | b'\r'))
                    {
                        if values.iter().any(|(secret, _)| {
                            bytes
                                .windows(secret.len())
                                .any(|part| part == secret.as_bytes())
                        }) {
                            return Err(ArcError::Invalid {
                                what: "chat secret cleanup",
                                detail: "a binary stored copy contains the secret; the vault copy is safe but the binary still needs cleanup".into(),
                            });
                        }
                        continue;
                    }
                    let text = if utf16 {
                        if bytes.len() % 2 != 0 {
                            return Err(ArcError::Invalid {
                                what: "chat secret cleanup",
                                detail: "an owned UTF-16 file is malformed; cleanup is incomplete"
                                    .into(),
                            });
                        }
                        let units: Vec<_> = bytes[2..]
                            .as_chunks::<2>()
                            .0
                            .iter()
                            .map(|p| {
                                if little {
                                    u16::from_le_bytes([p[0], p[1]])
                                } else {
                                    u16::from_be_bytes([p[0], p[1]])
                                }
                            })
                            .collect();
                        String::from_utf16(&units).map_err(|_| ArcError::Invalid {
                            what: "chat secret cleanup",
                            detail: "an owned UTF-16 file is malformed; cleanup is incomplete"
                                .into(),
                        })?
                    } else {
                        match String::from_utf8(bytes) {
                            Ok(text) => text,
                            Err(error) => {
                                if values.iter().any(|(secret, _)| {
                                    error
                                        .as_bytes()
                                        .windows(secret.len())
                                        .any(|part| part == secret.as_bytes())
                                }) {
                                    return Err(ArcError::Invalid {
                                    what: "chat secret cleanup",
                                    detail: "a binary stored copy contains the secret; the vault copy is safe but the binary still needs cleanup".into(),
                                });
                                }
                                continue;
                            }
                        }
                    };
                    // A file BOM is encoding, unless a confirmed value begins here.
                    let hidden = if !utf16
                        && let Some(content) = text.strip_prefix('\u{feff}')
                        && !values.iter().any(|(secret, _)| text.starts_with(secret))
                    {
                        format!("\u{feff}{}", hide(content, &values)?)
                    } else {
                        hide(&text, &values)?
                    };
                    if hidden != text {
                        let mut tmp =
                            tempfile::NamedTempFile::new_in(dir).map_err(|e| io_err(dir, e))?;
                        let encoded = if utf16 {
                            let mut bytes = if little {
                                vec![255, 254]
                            } else {
                                vec![254, 255]
                            };
                            for unit in hidden.encode_utf16() {
                                bytes.extend(if little {
                                    unit.to_le_bytes()
                                } else {
                                    unit.to_be_bytes()
                                });
                            }
                            bytes
                        } else {
                            hidden.into_bytes()
                        };
                        tmp.write_all(&encoded).map_err(|e| io_err(&path, e))?;
                        tmp.as_file().sync_all().map_err(|e| io_err(&path, e))?;
                        tmp.persist(&path).map_err(|e| io_err(&path, e.error))?;
                    }
                }
            }
        }
        Ok(())
    }
}

/// The history mirror and its temporary file hold the read fence until publication, so capture
/// cannot scan them and then have an earlier turn put the original text back.
pub fn with_hidden_history<T>(
    state: &Path,
    text: &str,
    write: impl FnOnce(&str) -> T,
) -> Result<T> {
    let _backups = crate::backup::lock_backups();
    let secrets = shared(&state.join("ouro.db"));
    if !state.join("ouro.db").is_file() {
        let values = secrets
            .values
            .read()
            .unwrap_or_else(PoisonError::into_inner);
        if !values.is_empty() {
            return Err(ArcError::Invalid {
                what: "chat secret protection",
                detail: "the protected store is unavailable; do not publish its original text"
                    .into(),
            });
        }
        return Ok(write(text));
    }
    let mut conn = Connection::open(state.join("ouro.db"))?;
    conn.busy_timeout(crate::store::SQLITE_BUSY_TIMEOUT)?;
    let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let values = secrets
        .values
        .read()
        .unwrap_or_else(PoisonError::into_inner);
    let result = write(&hide(text, &values)?);
    tx.commit()?;
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn projection_hides_shapes_without_registering_or_losing_the_original() {
        let dir = tempfile::tempdir().unwrap();
        let store = ArcStore::open_bundle(dir.path()).unwrap();
        let redactor = ouro_core::redact::SecretRedactor::new();
        let secret = format!("ghp_{}", ouro_core::random_hex(&ouro_core::OsRng, 24));
        let ordinary = ouro_core::random_hex(&ouro_core::OsRng, 24);
        let raw = format!("Use {secret}; order {ordinary}");
        store
            .put_record("notes", "synthetic", &json!({"text":raw}))
            .unwrap();
        let projected = store.hide_chat_projection(&raw, &redactor).unwrap();
        assert!(
            !projected.contains(&secret),
            "the projection retained a known shape"
        );
        assert!(
            projected.contains(&ordinary),
            "the projection hid an ordinary identifier"
        );
        assert!(
            store.hide_chat_text(&raw).unwrap() == raw,
            "projection claimed custody"
        );
        assert!(
            store
                .get_record("notes", "synthetic")
                .unwrap()
                .unwrap()
                .body["text"]
                == raw,
            "projection discarded the original before custody"
        );
        store
            .keep_chat_secret("chat-secrets/synthetic", &secret)
            .unwrap();
        assert!(
            store
                .hide_chat_projection(&raw, &redactor)
                .unwrap()
                .contains("[REDACTED:chat-secrets/synthetic]"),
            "confirmed custody lost its usable reference"
        );
    }

    #[test]
    fn projection_does_not_rewrite_reference_ids_or_its_generic_marker() {
        let dir = tempfile::tempdir().unwrap();
        let store = ArcStore::open_bundle(dir.path()).unwrap();
        let redactor = ouro_core::redact::SecretRedactor::new();
        let id = ouro_core::random_hex(&ouro_core::OsRng, 16);
        let item = format!("chat-secrets/{id}");
        store.keep_chat_secret(&item, "chat-secrets").unwrap();
        let marker = format!("[REDACTED:{item}]");
        let raw = format!("Use {marker}; Bearer {id}");
        let hidden = store.hide_chat_projection(&raw, &redactor).unwrap();
        assert!(
            hidden.contains(&marker),
            "projection corrupted the reference"
        );
        assert!(
            !hidden.contains(&format!("Bearer {id}")),
            "projection retained a bearer value"
        );
        store
            .keep_chat_secret("chat-secrets/second", "REDACTED")
            .unwrap();
        assert!(
            store.hide_chat_projection(&hidden, &redactor).unwrap() == hidden,
            "projection rewrote its existing generic marker"
        );
    }

    #[test]
    fn a_literal_password_cannot_destroy_an_existing_vault_reference() {
        let item = "chat-secrets/synthetic";
        let secret = json!({
            "token":ouro_core::random_hex(&ouro_core::OsRng, 24),
            "item":item,
        })
        .to_string();
        let values = [
            (secret.clone(), "[REDACTED:chat-secrets/new]".into()),
            ("other".into(), format!("[REDACTED:{item}]")),
        ];
        for content in [
            secret.clone(),
            json!({"text":secret}).to_string(),
            format!("Use {secret} for this task"),
        ] {
            assert!(
                hide(&content, &values).is_err(),
                "an ambiguous complete copy must not destroy an existing vault reference"
            );
        }
    }

    #[test]
    fn a_writer_without_the_vault_still_writes_and_its_copy_is_hidden_later() {
        let dir = tempfile::tempdir().unwrap();
        let store = ArcStore::open_bundle(dir.path()).unwrap();
        let secret = format!("fixture-{}", ouro_core::random_hex(&ouro_core::OsRng, 24));
        store
            .keep_chat_secret("chat-secrets/synthetic", &secret)
            .unwrap();
        // An earlier build, or a command that never loads the vault.
        let plain = Connection::open(store.path()).unwrap();
        let body = json!({"text":secret}).to_string();
        plain
            .execute(
                "INSERT INTO runtime_blobs(key,body) VALUES('late',?1)",
                [&body],
            )
            .unwrap();
        let unloaded = Arc::new(ChatSecrets::default());
        install(&plain, &unloaded).unwrap();
        plain
            .execute(
                "INSERT INTO runtime_blobs(key,body) VALUES('later',?1)",
                [&body],
            )
            .unwrap();
        drop(plain);
        store.recheck_chat_secrets().unwrap();
        for file in ["ouro.db", "ouro.db-wal"] {
            let bytes = std::fs::read(dir.path().join("state").join(file)).unwrap();
            assert!(
                !bytes.windows(secret.len()).any(|v| v == secret.as_bytes()),
                "{file} still holds the original"
            );
        }
    }

    #[test]
    fn a_large_late_write_never_reaches_the_wal_unhidden() {
        let dir = tempfile::tempdir().unwrap();
        let store = ArcStore::open_bundle(dir.path()).unwrap();
        let secret = format!("fixture-{}", ouro_core::random_hex(&ouro_core::OsRng, 24));
        store
            .keep_chat_secret("chat-secrets/synthetic", &secret)
            .unwrap();
        store
            .lock_conn()
            .execute_batch("PRAGMA cache_size=1")
            .unwrap();
        let late = json!({"text":secret,"padding":" ".repeat(80_000)});
        store.put_record("notes", "late", &late).unwrap();
        let wal = std::fs::read(format!("{}-wal", store.path().display())).unwrap();
        assert!(
            !wal.windows(secret.len()).any(|v| v == secret.as_bytes()),
            "the late write spilled its original into the WAL"
        );
    }

    #[test]
    fn a_cleanup_that_stopped_part_way_is_finished_by_the_next_check() {
        let dir = tempfile::tempdir().unwrap();
        let store = ArcStore::open_bundle(dir.path()).unwrap();
        let secret = format!("fixture-{}", ouro_core::random_hex(&ouro_core::OsRng, 24));
        let blocked = dir.path().join("state").join("copy.bin");
        std::fs::write(&blocked, format!("\0{secret}")).unwrap();
        let note = dir.path().join("cares.md");
        std::fs::write(&note, &secret).unwrap();
        assert!(
            store
                .keep_chat_secret("chat-secrets/synthetic", &secret)
                .is_err()
        );
        std::fs::remove_file(&blocked).unwrap();
        store.recheck_chat_secrets().unwrap();
        assert!(!std::fs::read_to_string(&note).unwrap().contains(&secret));
    }

    #[test]
    fn late_index_document_ids_match_their_metadata_without_the_original() {
        let dir = tempfile::tempdir().unwrap();
        let store = ArcStore::open_bundle(dir.path()).unwrap();
        let secret = format!("fixture-{}", ouro_core::random_hex(&ouro_core::OsRng, 24));
        store
            .keep_chat_secret("chat-secrets/synthetic", &secret)
            .unwrap();
        let notes = dir.path().join("desk").join("_record").join("notes");
        std::fs::create_dir_all(&notes).unwrap();
        std::fs::write(notes.join(format!("{secret}.md")), "a safe note").unwrap();
        store.sync_memory_index(Some(dir.path()), 100).unwrap();
        store.sync_memory_index(Some(dir.path()), 200).unwrap();
        let clean: bool = store
            .lock_conn()
            .query_row(
                "SELECT COUNT(*)=1 AND MIN(f.doc_id=m.doc_id AND instr(f.doc_id,?1)=0) \
             FROM memory_fts f JOIN memory_fts_meta m ON f.rowid=m.fts_rowid",
                [&secret],
                |r| r.get(0),
            )
            .unwrap();
        assert!(clean, "index identities disagree or retain the original");
        assert!(
            store
                .keep_chat_secret("chat-secrets/synthetic", &secret)
                .unwrap_err()
                .to_string()
                .contains("filename")
        );
    }
}
