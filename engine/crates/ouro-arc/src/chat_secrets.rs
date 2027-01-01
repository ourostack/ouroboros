//! Vault-confirmed chat values: scrub writes, including writes by turns that still hold the value.

use crate::error::{ArcError, Result, io_err};
use crate::store::ArcStore;
use ouro_core::private_files;
use rusqlite::functions::FunctionFlags;
use rusqlite::{Connection, params};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, PoisonError, RwLock, Weak};

#[derive(Default)]
pub(crate) struct ChatSecrets {
    values: RwLock<Vec<(String, String)>>,
}

static STORES: LazyLock<Mutex<BTreeMap<PathBuf, Weak<ChatSecrets>>>> =
    LazyLock::new(Mutex::default);

pub(crate) fn shared(path: &Path) -> Arc<ChatSecrets> {
    let mut stores = STORES.lock().unwrap_or_else(PoisonError::into_inner);
    let key = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    if let Some(found) = stores.get(&key).and_then(Weak::upgrade) {
        return found;
    }
    let found = Arc::new(ChatSecrets::default());
    stores.insert(key, Arc::downgrade(&found));
    found
}

fn hide(input: &str, values: &[(String, String)]) -> String {
    if values.is_empty() {
        return input.to_owned();
    }
    fn text(input: &str, values: &[(String, String)]) -> String {
        let mut out = input.to_owned();
        for (secret, marker) in values {
            out = out.replace(secret, marker);
        }
        out
    }
    fn value(input: &Value, values: &[(String, String)]) -> Value {
        match input {
            Value::String(s) => Value::String(hide(s, values)),
            Value::Array(items) => Value::Array(items.iter().map(|v| value(v, values)).collect()),
            Value::Object(items) => Value::Object(
                items
                    .iter()
                    .map(|(k, v)| (text(k, values), value(v, values)))
                    .collect(),
            ),
            other => other.clone(),
        }
    }
    if let Ok(parsed) = serde_json::from_str::<Value>(input) {
        let hidden = value(&parsed, values);
        if hidden != parsed {
            return hidden.to_string();
        }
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
        let mut stmt = conn.prepare("SELECT name FROM pragma_table_info(?1) WHERE type='TEXT'")?;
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
    let secrets = secrets.clone();
    conn.create_scalar_function(
        "ouro_hide_chat_secret",
        1,
        FunctionFlags::SQLITE_UTF8,
        move |ctx| {
            let input = ctx.get::<Option<String>>(0)?;
            let values = secrets.values.read().unwrap_or_else(PoisonError::into_inner);
            Ok(input.map(|s| hide(&s, &values)))
        },
    )?;
    if conn.is_readonly("main")? {
        return Ok(());
    }
    conn.execute_batch("PRAGMA secure_delete=ON")?;
    for (name, columns) in tables(conn)? {
        let table = quoted(&name);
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
                "CREATE TEMP TRIGGER {trigger} AFTER {event} ON main.{table} \
                 WHEN {changed} BEGIN UPDATE {table} SET {changes} \
                 WHERE rowid=NEW.rowid; END"
            ))?;
        }
    }
    Ok(())
}

fn scrub(conn: &Connection) -> Result<()> {
    for (name, columns) in tables(conn)? {
        let changes = columns
            .iter()
            .map(|c| {
                let c = quoted(c);
                format!("{c}=ouro_hide_chat_secret({c})")
            })
            .collect::<Vec<_>>()
            .join(",");
        conn.execute(&format!("UPDATE {} SET {changes}", quoted(&name)), [])?;
    }
    conn.execute(
        "UPDATE memory_fts SET title=ouro_hide_chat_secret(title), \
         body=ouro_hide_chat_secret(body),doc_id=ouro_hide_chat_secret(doc_id)",
        [],
    )?;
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
    conn.execute_batch("VACUUM")?;
    checkpoint()
}

impl ArcStore {
    /// Call only after the vault has confirmed `value`. The reference contains no secret.
    /// Failure never removes the vault copy, and the write filter remains installed for retry.
    pub fn keep_chat_secret(&self, item: &str, value: &str) -> Result<()> {
        if value.is_empty() {
            return Err(ArcError::Invalid {
                what: "chat secret",
                detail: "the secret is empty".into(),
            });
        }
        let _backups = crate::backup::lock_backups();
        let mut conn = self.lock_conn();
        {
            let mut values = self
                .chat_secrets
                .values
                .write()
                .unwrap_or_else(PoisonError::into_inner);
            if !values.iter().any(|(v, _)| v == value) {
                values.push((value.into(), format!("[REDACTED:{item}]")));
                values.sort_by_key(|(v, _)| std::cmp::Reverse(v.len()));
            }
        }
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        tx.execute(
            "INSERT INTO runtime_blobs(key,body) VALUES(?1,?2) \
             ON CONFLICT(key) DO UPDATE SET body=excluded.body,generation=generation+1",
            params![format!("chat-secret:{item}"), json!({"item":item}).to_string()],
        )?;
        scrub(&tx)?;
        tx.commit()?;
        erase_free_pages(&conn)?;
        drop(conn);
        self.scrub_chat_files()
    }

    pub fn hide_chat_text(&self, text: &str) -> String {
        let values = self
            .chat_secrets
            .values
            .read()
            .unwrap_or_else(PoisonError::into_inner);
        hide(text, &values)
    }

    fn scrub_chat_files(&self) -> Result<()> {
        let state = self.path().parent().ok_or_else(|| ArcError::Invalid {
            what: "chat secret cleanup",
            detail: "the database has no state directory".into(),
        })?;
        self.scrub_chat_directory(state)?;
        if let Some(bundle) = state.parent() {
            let snapshots = bundle.join("arc");
            if snapshots.is_dir() {
                self.scrub_chat_directory(&snapshots)?;
            }
        }
        Ok(())
    }

    fn scrub_chat_directory(&self, dir: &Path) -> Result<()> {
        for entry in std::fs::read_dir(dir).map_err(|e| io_err(dir, e))? {
            let entry = entry.map_err(|e| io_err(dir, e))?;
            let path = entry.path();
            let kind = entry.file_type().map_err(|e| io_err(&path, e))?;
            if kind.is_dir() {
                self.scrub_chat_directory(&path)?;
            } else if kind.is_file() && path != self.path() {
                let extension = path.extension().and_then(|e| e.to_str()).unwrap_or_default();
                if extension == "db" && path.parent() == Some(self.backups_dir().as_path()) {
                    let mut conn = Connection::open(&path)?;
                    install(&conn, &self.chat_secrets)?;
                    let tx = conn.transaction()?;
                    scrub(&tx)?;
                    tx.commit()?;
                    erase_free_pages(&conn)?;
                } else if matches!(extension, "json" | "jsonl" | "txt" | "log" | "md") {
                    let text = std::fs::read_to_string(&path).map_err(|e| io_err(&path, e))?;
                    let hidden = self.hide_chat_text(&text);
                    if hidden != text {
                        private_files::write(&path, hidden).map_err(|e| io_err(&path, e))?;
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
) -> T {
    let secrets = shared(&state.join("ouro.db"));
    let values = secrets.values.read().unwrap_or_else(PoisonError::into_inner);
    write(&hide(text, &values))
}
