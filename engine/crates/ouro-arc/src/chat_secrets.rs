//! Vault-confirmed chat values: scrub writes, including writes by turns that still hold the value.

use crate::error::{ArcError, Result, io_err};
use crate::store::ArcStore;
use rusqlite::functions::FunctionFlags;
use rusqlite::{Connection, params};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::fs::{File, TryLockError};
use std::io::{Read, Seek, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, PoisonError, RwLock, Weak};
use std::time::{Duration, Instant};

#[derive(Default)]
pub(crate) struct ChatSecrets {
    values: RwLock<Vec<(String, String)>>,
}

/// Set in a database once VACUUM has rewritten it. An earlier build freed pages without wiping
/// them; every connection here wipes what it frees, so once per file is enough.
const PAGES_CLEAN: &str = "chat-secrets-pages-clean";
/// Set once the full-text index is rewritten, for the same reason.
const INDEX_CLEAN: &str = "chat-secrets-index-clean";

/// One cleanup at a time; nothing else ever waits for it.
static CLEANING: Mutex<()> = Mutex::new(());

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
    values
        .iter()
        .any(|(secret, _)| input.contains(secret.as_str()) || unicode || escaped && escapes(secret))
}

/// Whether JSON may write `secret` in another way than it is, apart from `\u`.
fn escapes(secret: &str) -> bool {
    secret
        .chars()
        .any(|c| matches!(c, '"' | '\\' | '/') || c.is_control())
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

const FTS_COLUMNS: [&str; 3] = ["title", "body", "doc_id"];

fn stored(conn: &Connection) -> Result<Vec<(String, Vec<String>)>> {
    let mut found = tables(conn)?;
    if has_fts(conn)? {
        found.push(("memory_fts".into(), FTS_COLUMNS.map(str::to_owned).to_vec()));
    }
    Ok(found)
}

/// Looks before it takes the write lock, and holds that only to change the rows it found.
fn scrub(conn: &mut Connection) -> Result<()> {
    if has_fts(conn)? && !marked(conn, INDEX_CLEAN)? {
        let (changes, _) = dirty("memory_fts", &FTS_COLUMNS.map(str::to_owned));
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        tx.execute(&format!("UPDATE memory_fts SET {changes}"), [])?;
        mark(&tx, INDEX_CLEAN)?;
        tx.commit()?;
    }
    for (name, columns) in stored(conn)? {
        let (changes, wanted) = dirty(&name, &columns);
        let table = quoted(&name);
        let rows = conn
            .prepare(&format!("SELECT rowid FROM {table} WHERE {wanted}"))?
            .query_map([], |row| row.get::<_, i64>(0))?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        if rows.is_empty() {
            continue;
        }
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        {
            let mut hide = tx.prepare(&format!(
                "UPDATE {table} SET {changes} WHERE rowid=?1 AND {wanted}"
            ))?;
            for row in rows {
                hide.execute([row])?;
            }
        }
        tx.commit()?;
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

fn marked(conn: &Connection, key: &str) -> Result<bool> {
    Ok(has_blobs(conn)?
        && conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM runtime_blobs WHERE key=?1)",
            [key],
            |row| row.get(0),
        )?)
}

fn mark(conn: &Connection, key: &str) -> Result<()> {
    if has_blobs(conn)? {
        conn.execute(
            "INSERT OR IGNORE INTO runtime_blobs(key,body) VALUES(?1,'{}')",
            [key],
        )?;
    }
    Ok(())
}

/// A value as a file can hold it: as it is, and escaped in JSON once or twice, or by a writer that
/// also escapes `/` or what isn't ASCII.
fn spellings(secret: &str) -> Vec<String> {
    let escaped = |text: &str| {
        let quoted = Value::String(text.to_owned()).to_string();
        quoted[1..quoted.len() - 1].to_owned()
    };
    let ascii = |text: &str| {
        let mut out = String::new();
        for c in text.chars() {
            if c.is_ascii() {
                out.push(c);
            } else {
                for unit in c.encode_utf16(&mut [0; 2]) {
                    out.push_str(&format!("\\u{unit:04x}"));
                }
            }
        }
        out
    };
    let once = escaped(secret);
    let mut all = vec![
        secret.to_owned(),
        escaped(&once),
        ascii(&once),
        once.replace('/', "\\/"),
        once,
    ];
    all.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
    all.dedup();
    all
}

fn utf16(secret: &str, unit: fn(u16) -> [u8; 2]) -> Vec<u8> {
    secret.encode_utf16().flat_map(unit).collect()
}

/// The live database, opened to read its bytes. On Unix it is never closed: closing any handle to it
/// drops the locks SQLite holds on it for this process; see [`crate::store::not_live_db`].
#[cfg(unix)]
fn live_file(path: &Path) -> Result<Arc<std::fs::File>> {
    use std::os::unix::fs::MetadataExt;
    static OPEN: Mutex<BTreeMap<(u64, u64), Arc<std::fs::File>>> = Mutex::new(BTreeMap::new());
    let mut open = OPEN.lock().unwrap_or_else(PoisonError::into_inner);
    let now = std::fs::metadata(path).map_err(|e| io_err(path, e))?;
    if let Some(file) = open.get(&(now.dev(), now.ino())) {
        return Ok(file.clone());
    }
    let file = Arc::new(std::fs::File::open(path).map_err(|e| io_err(path, e))?);
    // Kept first, so nothing below can close it.
    open.insert((now.dev(), now.ino()), file.clone());
    Ok(file)
}

#[cfg(not(unix))]
fn live_file(path: &Path) -> Result<Arc<std::fs::File>> {
    let file = std::fs::File::open(path).map_err(|e| io_err(path, e))?;
    Ok(Arc::new(file))
}

fn read_at(file: &std::fs::File, buffer: &mut [u8], at: u64) -> std::io::Result<usize> {
    #[cfg(unix)]
    return std::os::unix::fs::FileExt::read_at(file, buffer, at);
    #[cfg(windows)]
    return std::os::windows::fs::FileExt::seek_read(file, buffer, at);
}

/// Whether the bytes of a database file hold any value, in a live row or a page no longer used.
fn bytes_hold(path: &Path, file: &std::fs::File, values: &[(String, String)]) -> Result<bool> {
    let mut looked_for = Vec::new();
    for (secret, _) in values {
        for text in spellings(secret) {
            let bytes = text.into_bytes();
            // A page can end inside a value, and then one half of it is whole.
            // 8: halves of 4 bytes still seldom match by chance, which costs one rewrite.
            if bytes.len() >= 8 {
                let (first, second) = bytes.split_at(bytes.len() / 2);
                looked_for.extend([first.to_vec(), second.to_vec()]);
            } else {
                looked_for.push(bytes);
            }
        }
    }
    file_has(path, file, &looked_for)
}

/// Whether reading a whole file could find a value; most, a speech model say, are only streamed.
/// Looks for the same as [`may_hold`], and for UTF-16.
fn file_may_hold(path: &Path, values: &[(String, String)]) -> Result<bool> {
    let file = &std::fs::File::open(path).map_err(|e| io_err(path, e))?;
    let mut start = [0; 2];
    read_at(file, &mut start, 0).map_err(|e| io_err(path, e))?;
    if start == [255, 254] || start == [254, 255] {
        return Ok(true);
    }
    let mut looked_for = vec![b"\\u".to_vec()];
    for (secret, _) in values {
        looked_for.extend([
            secret.clone().into_bytes(),
            utf16(secret, u16::to_le_bytes),
            utf16(secret, u16::to_be_bytes),
        ]);
        if escapes(secret) {
            looked_for.push(b"\\".to_vec());
        }
    }
    file_has(path, file, &looked_for)
}

fn file_has(path: &Path, file: &std::fs::File, looked_for: &[Vec<u8>]) -> Result<bool> {
    let longest = looked_for.iter().map(Vec::len).max().unwrap_or(0);
    let finders: Vec<_> = looked_for.iter().map(memchr::memmem::Finder::new).collect();
    let mut buffer = vec![0; longest + (1 << 20)];
    let (mut kept, mut at) = (0, 0);
    loop {
        let read = read_at(file, &mut buffer[kept..], at).map_err(|e| io_err(path, e))?;
        if read == 0 {
            return Ok(false);
        }
        at += read as u64;
        let held = kept + read;
        if finders.iter().any(|f| f.find(&buffer[..held]).is_some()) {
            return Ok(true);
        }
        kept = held.min(longest.saturating_sub(1));
        buffer.copy_within(held - kept..held, 0);
    }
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

fn checkpoint(conn: &Connection) -> Result<()> {
    let busy: i64 = conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |r| r.get(0))?;
    if busy != 0 {
        return Err(ArcError::Invalid {
            what: "chat secret cleanup",
            detail: "a reader still holds old database pages; it is tried again later".into(),
        });
    }
    Ok(())
}

/// Rewrites the file only when its bytes still hold a value after the rows are clean.
fn erase_free_pages(
    conn: &Connection,
    path: &Path,
    file: &std::fs::File,
    values: &[(String, String)],
) -> Result<()> {
    checkpoint(conn)?;
    if marked(conn, PAGES_CLEAN)? || !bytes_hold(path, file, values)? {
        return Ok(());
    }
    // No row holds a value any more, so pages may leave memory before the end.
    conn.execute_batch("PRAGMA cache_spill=ON")?;
    let rewritten = conn.execute_batch("VACUUM");
    conn.execute_batch("PRAGMA cache_spill=OFF")?;
    rewritten?;
    mark(conn, PAGES_CLEAN)?;
    checkpoint(conn)
}

/// Blanks values in a log without changing its length or replacing the file, since a running job
/// may still be writing to it. Leaves what it isn't sure of.
fn blank_in_place(path: &Path, values: &[(String, String)]) -> Result<()> {
    let failed = |e| io_err(path, e);
    let mut file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
        .map_err(failed)?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes).map_err(failed)?;
    // Blanking inside a marker would break a vault reference.
    let markers: Vec<_> = values
        .iter()
        .flat_map(|(_, marker)| std::iter::once(marker.as_str()).chain(item_of(marker)))
        .chain(["[REDACTED]"])
        .flat_map(|m| memchr::memmem::find_iter(&bytes, m).map(move |at| (at, at + m.len())))
        .collect();
    let mut changed = false;
    for (secret, _) in values {
        for text in spellings(secret) {
            for at in memchr::memmem::find_iter(&bytes, &text) {
                let end = at + text.len();
                // The characters beside it; each takes four bytes at most.
                let before = String::from_utf8_lossy(&bytes[at.saturating_sub(4)..at]);
                let after = String::from_utf8_lossy(&bytes[end..bytes.len().min(end + 4)]);
                // In JSON the `n` of `\n` is a line's end, and a `\` belongs to what follows it.
                let joined = match bytes[..at] {
                    [.., b'\\', b'n' | b'r' | b't'] => false,
                    [.., b'\\'] => true,
                    _ => {
                        before.ends_with(char::is_alphanumeric)
                            && text.starts_with(char::is_alphanumeric)
                    }
                } || after.starts_with(char::is_alphanumeric)
                    && text.ends_with(char::is_alphanumeric);
                if joined || markers.iter().any(|(a, b)| at < *b && end > *a) {
                    continue;
                }
                let filler = if text.len() >= "[REDACTED]".len() {
                    format!("{:*<1$}", "[REDACTED]", text.len())
                } else {
                    "*".repeat(text.len())
                };
                // Emptied or rotated since it was read: the next look finds what is there then.
                let mut there = vec![0; text.len()];
                let start = std::io::SeekFrom::Start(at as u64);
                let same = file
                    .seek(start)
                    .and_then(|_| file.read_exact(&mut there))
                    .is_ok();
                if same && there == text.as_bytes() {
                    file.seek(start)
                        .and_then(|_| file.write_all(filler.as_bytes()))
                        .map_err(failed)?;
                    changed = true;
                }
            }
        }
    }
    if changed {
        file.sync_all().map_err(failed)?;
    }
    Ok(())
}

fn item_of(marker: &str) -> Option<&str> {
    marker.strip_prefix("[REDACTED:")?.strip_suffix(']')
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

    /// Call only after the vault has confirmed `value`. From here on new text is stored without it;
    /// [`Self::recheck_chat_secrets`] hides what is stored already. The reference holds no secret.
    pub fn refer_to_chat_secret(&self, item: &str, value: &str) -> Result<()> {
        self.register_chat_secret(item, value)?;
        // `cleaned` is added only once every copy is gone, so a restart knows to finish the rest.
        self.lock_conn().execute(
            "INSERT INTO runtime_blobs(key,body) VALUES(?1,?2) \
             ON CONFLICT(key) DO UPDATE SET body=excluded.body,generation=generation+1",
            params![
                format!("chat-secret:{item}"),
                json!({"item":item}).to_string()
            ],
        )?;
        Ok(())
    }

    /// Both steps. Failure never removes the vault copy, and new text stays hidden.
    pub fn keep_chat_secret(&self, item: &str, value: &str) -> Result<()> {
        self.refer_to_chat_secret(item, value)?;
        self.clean()
    }

    /// The reference under which `value` is already loaded.
    pub fn chat_secret_item(&self, value: &str) -> Option<String> {
        let values = self
            .chat_secrets
            .values
            .read()
            .unwrap_or_else(PoisonError::into_inner);
        let (_, marker) = values.iter().find(|(known, _)| known == value)?;
        item_of(marker).map(str::to_owned)
    }

    /// Whether a loaded secret's stored copies aren't all hidden yet.
    pub fn chat_cleanup_unfinished(&self) -> Result<bool> {
        let conn = self.lock_conn();
        for item in self.loaded_chat_items() {
            if conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM runtime_blobs WHERE key=?1 \
                 AND json_extract(body,'$.cleaned') IS NULL)",
                [format!("chat-secret:{item}")],
                |row| row.get(0),
            )? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Hides what was stored before a value was loaded, and finishes a cleanup that stopped part
    /// way. Nothing waits for it: it reads on its own connection and locks only to change a row
    /// or swap a file.
    pub fn recheck_chat_secrets(&self) -> Result<()> {
        if self.chat_cleanup_unfinished()? || holds_any(&self.cleaner()?)? {
            self.clean()
        } else {
            Ok(())
        }
    }

    pub fn loaded_chat_items(&self) -> Vec<String> {
        self.chat_secrets
            .values
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .filter_map(|(_, marker)| item_of(marker).map(str::to_owned))
            .collect()
    }

    fn cleaner(&self) -> Result<Connection> {
        let conn = Connection::open(self.path())?;
        conn.busy_timeout(crate::store::SQLITE_BUSY_TIMEOUT)?;
        install(&conn, &self.chat_secrets)?;
        Ok(conn)
    }

    fn clean(&self) -> Result<()> {
        let _one = CLEANING.lock().unwrap_or_else(PoisonError::into_inner);
        // One that comes in from here on isn't marked below, so it gets a cleanup of its own.
        let items = self.loaded_chat_items();
        let values = self
            .chat_secrets
            .values
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let mut conn = self.cleaner()?;
        // Done before or not, it isn't again until this has got through everything.
        for item in &items {
            conn.execute(
                "UPDATE runtime_blobs SET body=json_remove(body,'$.cleaned') \
                 WHERE key=?1 AND json_extract(body,'$.cleaned') IS NOT NULL",
                [format!("chat-secret:{item}")],
            )?;
        }
        secure_index(&conn)?;
        scrub(&mut conn)?;
        // Another process may be writing a file with the original in it. Nobody is once this is had,
        // and the files are looked through after it.
        drop(lock_files(self.path())?);
        // A backup that began before this has an old copy. It is in the folder once this is free.
        drop(crate::backup::lock_backups());
        {
            // Only a rewrite keeps the store this long, and callers then wait instead of failing.
            let file = &live_file(self.path())?;
            let rewrites = !marked(&conn, PAGES_CLEAN)? && {
                checkpoint(&conn)?;
                bytes_hold(self.path(), file, &values)?
            };
            let _store = rewrites.then(|| self.lock_conn());
            erase_free_pages(&conn, self.path(), file, &values)?;
        }
        self.scrub_chat_files(&mut conn)?;
        for item in items {
            conn.execute(
                "UPDATE runtime_blobs SET body=json_set(body,'$.cleaned',1) WHERE key=?1",
                [format!("chat-secret:{item}")],
            )?;
        }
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

    fn scrub_chat_files(&self, conn: &mut Connection) -> Result<()> {
        let state = self.path().parent().ok_or_else(|| ArcError::Invalid {
            what: "chat secret cleanup",
            detail: "the database has no state directory".into(),
        })?;
        // One file that can't be cleaned doesn't keep the others from it.
        let mut first = self.scrub_chat_directory(conn, state, None);
        if let Some(bundle) = state.parent() {
            for relative in ["arc", "desk", "friends", "_impressions", "psyche", "habits"] {
                let copies = bundle.join(relative);
                match std::fs::symlink_metadata(&copies) {
                    Ok(m) if m.is_dir() => {
                        first = first.and(self.scrub_chat_directory(conn, &copies, None));
                    }
                    Ok(_) => {}
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(e) => return Err(io_err(&copies, e)),
                }
            }
            first = first.and(self.scrub_chat_directory(conn, bundle, Some("cares.md")));
        }
        first
    }

    fn scrub_chat_directory(
        &self,
        conn: &mut Connection,
        dir: &Path,
        only: Option<&str>,
    ) -> Result<()> {
        let beside = |end: &str| {
            let mut name = self.path().as_os_str().to_owned();
            name.push(end);
            PathBuf::from(name)
        };
        let live = [
            self.path().to_path_buf(),
            beside("-wal"),
            beside("-shm"),
            files_lock(self.path()),
        ];
        let mut first = Ok(());
        // The agent goes on working, so a folder or file can be gone by the time it is read.
        let gone = |e: &std::io::Error| e.kind() == std::io::ErrorKind::NotFound;
        let entries = match std::fs::read_dir(dir) {
            Err(e) if gone(&e) => return Ok(()),
            entries => entries.map_err(|e| io_err(dir, e))?,
        };
        for entry in entries {
            let entry = entry.map_err(|e| io_err(dir, e))?;
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().into_owned();
            // Git's own files are compressed, so nothing could be found in them.
            if only.is_some_and(|only| name != only)
                || live.contains(&path)
                || name.ends_with(".git")
            {
                continue;
            }
            let kind = match entry.file_type() {
                Err(e) if gone(&e) => continue,
                kind => kind.map_err(|e| io_err(&path, e))?,
            };
            let named = if self.hide_chat_text(&name)? == name {
                Ok(())
            } else {
                Err(ArcError::Invalid {
                    what: "chat secret cleanup",
                    detail: "a stored filename contains the secret; the vault copy is safe, but rename the file before retrying cleanup".into(),
                })
            };
            let cleaned = if kind.is_dir() {
                self.scrub_chat_directory(conn, &path, None)
            } else if !kind.is_file() || crate::store::not_live_db(&path).is_err() {
                Ok(())
            } else if path.extension().is_some_and(|e| e == "db")
                && path.parent() == Some(self.backups_dir().as_path())
            {
                self.scrub_chat_backup(&path)
            } else {
                self.scrub_chat_file(conn, &path)
            };
            let cleaned = if path.symlink_metadata().is_err_and(|e| gone(&e)) {
                Ok(())
            } else {
                cleaned
            };
            first = first.and(named).and(cleaned);
        }
        first
    }

    fn scrub_chat_backup(&self, path: &Path) -> Result<()> {
        let values = self
            .chat_secrets
            .values
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        // Closed after the connection, whose locks that drops.
        let file = std::fs::File::open(path).map_err(|e| io_err(path, e))?;
        // Never made again when it has been pruned meanwhile.
        let existing = rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE;
        let _backups = crate::backup::lock_backups();
        let mut conn = Connection::open_with_flags(path, existing)?;
        install(&conn, &self.chat_secrets)?;
        secure_index(&conn)?;
        scrub(&mut conn)?;
        erase_free_pages(&conn, path, &file, &values)
    }

    /// Reads without a lock. Only a file that changes is read again and swapped while nobody is in
    /// [`with_hidden_history`], so neither puts the other's text back. An earlier build still
    /// running takes the database's write lock there, so this takes both.
    fn scrub_chat_file(&self, conn: &mut Connection, path: &Path) -> Result<()> {
        let values = self
            .chat_secrets
            .values
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        if !file_may_hold(path, &values)? {
            return Ok(());
        }
        if path.extension().is_some_and(|e| e == "log") {
            blank_in_place(path, &values)?;
            let bytes = std::fs::read(path).map_err(|e| io_err(path, e))?;
            return match hidden_file(bytes, &values)? {
                None => Ok(()),
                Some(_) => Err(ArcError::Invalid {
                    what: "chat secret cleanup",
                    detail: "a log still holds a copy that can't be blanked in place".into(),
                }),
            };
        }
        let bytes = std::fs::read(path).map_err(|e| io_err(path, e))?;
        if hidden_file(bytes, &values)?.is_none() {
            return Ok(());
        }
        let dir = path.parent().unwrap_or(path);
        let _alone = lock_files(self.path())?;
        let fence = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let bytes = std::fs::read(path).map_err(|e| io_err(path, e))?;
        if let Some(hidden) = hidden_file(bytes.clone(), &values)? {
            let mut new = tempfile::NamedTempFile::new_in(dir).map_err(|e| io_err(dir, e))?;
            new.write_all(&hidden).map_err(|e| io_err(path, e))?;
            std::fs::metadata(path)
                .and_then(|old| new.as_file().set_permissions(old.permissions()))
                .map_err(|e| io_err(path, e))?;
            new.as_file().sync_all().map_err(|e| io_err(path, e))?;
            // An editor doesn't take the lock.
            if std::fs::read(path).map_err(|e| io_err(path, e))? != bytes {
                return Err(ArcError::Invalid {
                    what: "chat secret cleanup",
                    detail: "a file changed while it was being cleaned; it is tried again later"
                        .into(),
                });
            }
            new.persist(path).map_err(|e| io_err(path, e.error))?;
        }
        fence.commit()?;
        Ok(())
    }
}

/// What a file becomes with every value hidden, or `None` when it has none.
fn hidden_file(bytes: Vec<u8>, values: &[(String, String)]) -> Result<Option<Vec<u8>>> {
    let unclean = |detail: &str| ArcError::Invalid {
        what: "chat secret cleanup",
        detail: detail.into(),
    };
    const BINARY: &str = "a binary stored copy contains the secret; the vault copy is safe but the binary still needs cleanup";
    const MALFORMED: &str = "an owned UTF-16 file is malformed; cleanup is incomplete";
    let has = |bytes: &[u8], part: &[u8]| memchr::memmem::find(bytes, part).is_some();
    let little = bytes.starts_with(&[255, 254]);
    let wide = little || bytes.starts_with(&[254, 255]);
    if !wide
        && values.iter().any(|(secret, _)| {
            has(&bytes, &utf16(secret, u16::to_le_bytes))
                || has(&bytes, &utf16(secret, u16::to_be_bytes))
        })
    {
        return Err(unclean(
            "an encoded stored copy has no text encoding marker; the vault copy is safe but this file still needs cleanup",
        ));
    }
    let binary = |bytes: &[u8]| {
        if values
            .iter()
            .any(|(secret, _)| has(bytes, secret.as_bytes()))
        {
            return Err(unclean(BINARY));
        }
        Ok(None)
    };
    if !wide
        && bytes
            .iter()
            .any(|b| b.is_ascii_control() && !matches!(b, b'\t' | b'\n' | b'\r'))
    {
        return binary(&bytes);
    }
    let text = if wide {
        if !bytes.len().is_multiple_of(2) {
            return Err(unclean(MALFORMED));
        }
        let units: Vec<_> = bytes[2..]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|p| {
                if little {
                    u16::from_le_bytes(*p)
                } else {
                    u16::from_be_bytes(*p)
                }
            })
            .collect();
        String::from_utf16(&units).map_err(|_| unclean(MALFORMED))?
    } else {
        match String::from_utf8(bytes) {
            Ok(text) => text,
            Err(error) => return binary(error.as_bytes()),
        }
    };
    // A file BOM is encoding, unless a confirmed value begins here.
    let hidden = if !wide
        && let Some(content) = text.strip_prefix('\u{feff}')
        && !values.iter().any(|(secret, _)| text.starts_with(secret))
    {
        format!("\u{feff}{}", hide(content, values)?)
    } else {
        hide(&text, values)?
    };
    if hidden != text {
        return Ok(Some(if wide {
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
        }));
    }
    Ok(None)
}

fn files_lock(database: &Path) -> PathBuf {
    database.with_file_name("published-files.lock")
}

/// The lock on the files [`with_hidden_history`] writes, had by one writer or cleanup at a time in
/// any process: a file's temporary name is the same for each of its writers. It is a file of its
/// own, so a slow disk never holds up a write to the database. It is waited for as long as the
/// database is.
fn lock_files(database: &Path) -> Result<crate::retention::HistoryLock> {
    let path = files_lock(database);
    let failed = |e| io_err(&path, e);
    ouro_core::private_files::create_file(&path).map_err(failed)?;
    let file = File::open(&path).map_err(failed)?;
    let asked = Instant::now();
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(crate::retention::HistoryLock(file)),
            Err(TryLockError::Error(e)) => return Err(failed(e)),
            Err(TryLockError::WouldBlock) => {}
        }
        if asked.elapsed() >= crate::store::SQLITE_BUSY_TIMEOUT {
            return Err(ArcError::Invalid {
                what: "chat secret protection",
                detail: "the agent's files are being written elsewhere; try again later".into(),
            });
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// Runs `write` on `text` with every known value hidden. A value registered meanwhile waits for it
/// to end, so the cleanup that follows finds what it wrote, and nothing written later holds the
/// value. Snapshots come through here by the thousand, so it leaves the database alone.
pub fn with_hidden_history<T>(
    state: &Path,
    text: &str,
    write: impl FnOnce(&str) -> T,
) -> Result<T> {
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
    let _writing = lock_files(&state.join("ouro.db"))?;
    let values = secrets
        .values
        .read()
        .unwrap_or_else(PoisonError::into_inner);
    Ok(write(&hide(text, &values)?))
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

    #[test]
    fn a_running_job_keeps_writing_to_its_log_after_the_cleanup() {
        let dir = tempfile::tempdir().unwrap();
        let store = ArcStore::open_bundle(dir.path()).unwrap();
        let secret = format!("fixture\"{}", ouro_core::random_hex(&ouro_core::OsRng, 24));
        let job = dir.path().join("state").join("jobs").join("1");
        std::fs::create_dir_all(&job).unwrap();
        let log = job.join("out.log");
        let mut running = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&log)
            .unwrap();
        writeln!(running, "{}", json!({"text":format!("a\n{secret}")})).unwrap();
        writeln!(running, "plain \u{201c}{secret}\u{201d}").unwrap();
        store
            .keep_chat_secret("chat-secrets/synthetic", &secret)
            .unwrap();
        writeln!(running, "still here").unwrap();
        let text = std::fs::read_to_string(&log).unwrap();
        assert!(!text.contains(&secret[8..]), "the log kept the original");
        assert!(text.contains("plain \u{201c}[REDACTED]") && text.ends_with("still here\n"));
    }

    #[test]
    fn writing_a_file_never_waits_for_the_database_or_holds_it_up() {
        let dir = tempfile::tempdir().unwrap();
        let store = ArcStore::open_bundle(dir.path()).unwrap();
        let state = dir.path().join("state");
        let other = Connection::open(store.path()).unwrap();
        other.busy_timeout(Duration::ZERO).unwrap();
        // Another connection writes while the file is being written.
        with_hidden_history(&state, "text", |_| {
            other.execute(
                "INSERT INTO runtime_blobs(key,body) VALUES('beside','{}')",
                [],
            )
        })
        .unwrap()
        .expect("a file being written held the database's write lock");
        // And the file is written while another connection holds the write lock.
        other.execute_batch("BEGIN IMMEDIATE").unwrap();
        let written = with_hidden_history(&state, "text", str::to_owned);
        assert_eq!(written.expect("the file waited for the database"), "text");
    }

    /// The lock held here by hand is what a writer in another process has: this one's known values
    /// don't reach it.
    #[test]
    fn a_cleanup_waits_for_a_writer_in_another_process_before_it_looks() {
        let dir = tempfile::tempdir().unwrap();
        let store = ArcStore::open_bundle(dir.path()).unwrap();
        let secret = format!("fixture-{}", ouro_core::random_hex(&ouro_core::OsRng, 24));
        let file = dir.path().join("state").join("page.md");
        let keep = || store.keep_chat_secret("chat-secrets/synthetic", &secret);
        let elsewhere = lock_files(store.path()).unwrap();
        std::thread::scope(|scope| {
            let clean = scope.spawn(keep);
            while !store.chat_cleanup_unfinished().unwrap() {
                assert!(!clean.is_finished(), "{:?}", clean.join());
                std::thread::yield_now();
            }
            // Long enough for a cleanup that doesn't wait to look and be done.
            std::thread::sleep(Duration::from_millis(300));
            std::fs::write(&file, &secret).unwrap();
            drop(elsewhere);
            clean.join().unwrap().unwrap();
        });
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            "[REDACTED:chat-secrets/synthetic]"
        );
        // One that never ends: the cleanup says it isn't done, and the next one finishes it.
        std::fs::write(&file, &secret).unwrap();
        let elsewhere = lock_files(store.path()).unwrap();
        keep().unwrap_err();
        assert!(store.chat_cleanup_unfinished().unwrap());
        drop(elsewhere);
        store.recheck_chat_secrets().unwrap();
        assert!(!std::fs::read_to_string(&file).unwrap().contains(&secret));
    }

    #[test]
    fn two_writers_of_one_file_both_finish_and_leave_it_whole() {
        let dir = tempfile::tempdir().unwrap();
        let _store = ArcStore::open_bundle(dir.path()).unwrap();
        let (state, file) = (dir.path().join("state"), dir.path().join("arc/r.json"));
        let texts = ["short".to_owned(), "long".repeat(20_000)];
        std::thread::scope(|scope| {
            for text in &texts {
                let (state, file) = (&state, &file);
                scope.spawn(move || {
                    for _ in 0..50 {
                        with_hidden_history(state, text, |text| {
                            crate::util::write_atomic(file, text.as_bytes())
                        })
                        .unwrap()
                        .expect("another writer took the file away");
                        let found = std::fs::read_to_string(file).unwrap();
                        assert!(found == "short" || found.len() == 80_000, "a torn file");
                    }
                });
            }
        });
    }

    #[test]
    fn a_cleanup_never_swaps_a_file_that_is_being_written() {
        let dir = tempfile::tempdir().unwrap();
        let store = ArcStore::open_bundle(dir.path()).unwrap();
        let state = dir.path().join("state");
        let secret = format!("fixture-{}", ouro_core::random_hex(&ouro_core::OsRng, 24));
        store
            .register_chat_secret("chat-secrets/synthetic", &secret)
            .unwrap();
        let file = state.join("page.md");
        std::fs::write(&file, &secret).unwrap();
        with_hidden_history(&state, "newer", |_| {
            let mut conn = store.cleaner().unwrap();
            store.scrub_chat_file(&mut conn, &file).unwrap_err();
        })
        .unwrap();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), secret);
    }

    #[test]
    fn the_store_takes_writes_while_files_are_being_cleaned() {
        let dir = tempfile::tempdir().unwrap();
        let store = ArcStore::open_bundle(dir.path()).unwrap();
        let secret = format!("fixture-{}", ouro_core::random_hex(&ouro_core::OsRng, 24));
        store
            .put_record("notes", "early", &json!({"text":secret}))
            .unwrap();
        // A backup under way holds the cleanup up.
        let backup = crate::backup::lock_backups();
        std::thread::scope(|scope| {
            let clean = scope.spawn(|| store.keep_chat_secret("chat-secrets/synthetic", &secret));
            while store.loaded_chat_items().is_empty() {
                std::thread::yield_now();
            }
            store
                .put_record("notes", "late", &json!({"text":secret}))
                .unwrap();
            assert!(store.chat_cleanup_unfinished().unwrap());
            drop(backup);
            clean.join().unwrap().unwrap();
        });
        assert!(!store.chat_cleanup_unfinished().unwrap());
        for id in ["early", "late"] {
            let note = store.get_record("notes", id).unwrap().unwrap();
            assert_eq!(note.body["text"], "[REDACTED:chat-secrets/synthetic]");
        }
    }
}
