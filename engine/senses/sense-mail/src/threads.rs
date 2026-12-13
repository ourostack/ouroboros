//! Reply context per mail thread, so a reply carries the real subject and RFC 5322 threading
//! headers (`In-Reply-To`, `References`) of the message it answers, instead of a subject made
//! up from a thread id.
//!
//! A thread is named by its root message id: the first `References` entry, else the message
//! it answers, else its own `Message-ID`. That name stays the same for every message in the
//! thread, so the host keeps one session per mail thread.

use crate::contract::{MailConfigError, PrivateMailEnvelope};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, VecDeque};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};

/// Threads remembered; the one heard from least recently is forgotten past this.
pub const MAX_THREADS: usize = 4096;
/// Longest `References` chain a reply carries: the thread root plus the newest ids.
pub const MAX_REFERENCES: usize = 20;
/// Longest subject kept for a reply, in characters.
pub const MAX_SUBJECT_CHARS: usize = 500;
/// Subject of a message that starts a thread (the host gives mail no subject of its own).
pub const NEW_THREAD_SUBJECT: &str = "Message from agent";
/// Subject of a reply in a thread this sense no longer remembers.
pub const UNKNOWN_THREAD_SUBJECT: &str = "Re: your message";

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// One RFC 5322 message id as `<left@right>`. `None` for anything else, such as an adapter's
/// own id or a value that could break a header line.
pub fn message_id(raw: &str) -> Option<String> {
    let bare = raw.trim().trim_start_matches('<').trim_end_matches('>');
    let shaped = bare
        .split_once('@')
        .is_some_and(|(left, right)| !left.is_empty() && !right.is_empty());
    let clean = !bare
        .chars()
        .any(|c| c.is_whitespace() || c.is_control() || matches!(c, '<' | '>' | ','));
    (shaped && clean).then(|| format!("<{bare}>"))
}

/// The message ids in a header value, in order (`<a@b> <c@d>` or `<a@b><c@d>`).
pub fn message_ids(raw: &str) -> Vec<String> {
    raw.replace("><", "> <")
        .split_whitespace()
        .filter_map(message_id)
        .collect()
}

fn references_of(envelope: &PrivateMailEnvelope) -> Vec<String> {
    envelope
        .references
        .iter()
        .flatten()
        .flat_map(|r| message_ids(r))
        .collect()
}

/// The thread a message belongs to: the root of its `References`, else the message it
/// answers, else its own `Message-ID` (it starts the thread), else `fallback_id`.
pub fn thread_root(envelope: &PrivateMailEnvelope, fallback_id: &str) -> String {
    references_of(envelope)
        .into_iter()
        .next()
        .or_else(|| envelope.in_reply_to.as_deref().and_then(message_id))
        .or_else(|| envelope.message_id.as_deref().and_then(message_id))
        .unwrap_or_else(|| fallback_id.to_string())
}

/// `Re: <subject>` on one line, without stacking prefixes.
pub fn reply_subject(subject: &str) -> String {
    let spaced: String = subject
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let line = spaced.split_whitespace().collect::<Vec<_>>().join(" ");
    if line.is_empty() {
        return "Re: (no subject)".into();
    }
    if line.get(..3).is_some_and(|p| p.eq_ignore_ascii_case("re:")) {
        line
    } else {
        format!("Re: {line}")
    }
}

/// Duplicates dropped, and a long chain cut to its root plus the newest ids (RFC 5322 3.6.4).
fn trim_chain(ids: impl IntoIterator<Item = String>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for id in ids {
        if !out.contains(&id) {
            out.push(id);
        }
    }
    if out.len() > MAX_REFERENCES {
        let newest = out.split_off(out.len() - (MAX_REFERENCES - 1));
        out.truncate(1);
        out.extend(newest);
    }
    out
}

/// The newest message heard in one thread of one conversation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReplyContext {
    pub conversation_id: String,
    pub thread_id: String,
    /// Its RFC 5322 `Message-ID`, when it had one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message_id: Option<String>,
    /// The ids it referred to, oldest first: its `References`, else the one it answered.
    #[serde(default)]
    pub references: Vec<String>,
    pub subject: String,
    /// When it arrived, so mail polled out of order never replaces a newer message.
    #[serde(default)]
    pub received_at_ms: u64,
}

impl ReplyContext {
    pub fn from_envelope(
        conversation_id: &str,
        thread_id: &str,
        envelope: &PrivateMailEnvelope,
        received_at_ms: u64,
    ) -> Self {
        let mut references = references_of(envelope);
        if references.is_empty() {
            let answered = envelope
                .in_reply_to
                .as_deref()
                .map(message_ids)
                .unwrap_or_default();
            if answered.len() == 1 {
                references = answered;
            }
        }
        Self {
            conversation_id: conversation_id.into(),
            thread_id: thread_id.into(),
            message_id: envelope.message_id.as_deref().and_then(message_id),
            references: trim_chain(references),
            subject: envelope.subject.chars().take(MAX_SUBJECT_CHARS).collect(),
            received_at_ms,
        }
    }
}

/// The headers an outbound message carries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReplyHeaders {
    pub subject: String,
    pub in_reply_to: Option<String>,
    pub references: Vec<String>,
    /// False for a reply in a thread this sense no longer remembers.
    pub thread_known: bool,
}

#[derive(Default)]
struct Book {
    order: VecDeque<(String, String)>,
    items: HashMap<(String, String), ReplyContext>,
}

impl Book {
    fn put(&mut self, ctx: ReplyContext) {
        let key = (ctx.conversation_id.clone(), ctx.thread_id.clone());
        if self.items.insert(key.clone(), ctx).is_some() {
            self.order.retain(|k| *k != key);
        }
        self.order.push_back(key);
        while self.order.len() > MAX_THREADS {
            if let Some(old) = self.order.pop_front() {
                self.items.remove(&old);
            }
        }
    }

    fn snapshot(&self) -> Vec<&ReplyContext> {
        self.order
            .iter()
            .filter_map(|k| self.items.get(k))
            .collect()
    }
}

/// Reply contexts by `(conversation, thread)`, optionally kept in a file so replies still
/// thread correctly after a restart.
pub struct ThreadBook {
    file: Option<PathBuf>,
    book: Mutex<Book>,
}

impl ThreadBook {
    /// Contexts kept in memory only: a restart forgets them.
    pub fn in_memory() -> Self {
        Self {
            file: None,
            book: Mutex::new(Book::default()),
        }
    }

    /// Contexts kept in `path` (written on the first message), loading any already there. A
    /// file that cannot be read fails here, rather than silently dropping every thread.
    pub fn open(path: PathBuf) -> Result<Self, MailConfigError> {
        let mut book = Book::default();
        if path.is_file() {
            let text = std::fs::read_to_string(&path).map_err(|e| {
                MailConfigError::Invalid(format!(
                    "cannot read mail threads file `{}`: {}",
                    path.display(),
                    e.kind()
                ))
            })?;
            if !text.trim().is_empty() {
                let saved: Vec<ReplyContext> = serde_json::from_str(&text).map_err(|e| {
                    MailConfigError::Invalid(format!(
                        "mail threads file `{}` is not valid ({e}); move it aside to start fresh",
                        path.display()
                    ))
                })?;
                for ctx in saved {
                    book.put(ctx);
                }
            }
        }
        Ok(Self {
            file: Some(path),
            book: Mutex::new(book),
        })
    }

    pub fn file(&self) -> Option<&Path> {
        self.file.as_deref()
    }

    pub fn len(&self) -> usize {
        lock(&self.book).items.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Records the newest message of a thread, and saves the book when it has a file. An
    /// older message than the one remembered changes nothing. The context is remembered in
    /// memory even when saving fails.
    pub fn remember(&self, ctx: ReplyContext) -> std::io::Result<()> {
        let mut book = lock(&self.book);
        let key = (ctx.conversation_id.clone(), ctx.thread_id.clone());
        if let Some(known) = book.items.get(&key)
            && (*known == ctx || known.received_at_ms > ctx.received_at_ms)
        {
            return Ok(());
        }
        book.put(ctx);
        let Some(path) = &self.file else {
            return Ok(());
        };
        let body = serde_json::to_vec_pretty(&book.snapshot())
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        write_atomic(path, &body)
    }

    /// Headers for a message into `conversation_id`. A reply in `thread_id` answers the
    /// newest message heard there, with its subject and threading headers.
    pub fn reply_headers(&self, conversation_id: &str, thread_id: Option<&str>) -> ReplyHeaders {
        let Some(thread) = thread_id else {
            return ReplyHeaders {
                subject: NEW_THREAD_SUBJECT.into(),
                in_reply_to: None,
                references: vec![],
                thread_known: true,
            };
        };
        let found = lock(&self.book)
            .items
            .get(&(conversation_id.to_string(), thread.to_string()))
            .cloned();
        match found {
            Some(ctx) => ReplyHeaders {
                subject: reply_subject(&ctx.subject),
                references: trim_chain(ctx.references.into_iter().chain(ctx.message_id.clone())),
                in_reply_to: ctx.message_id,
                thread_known: true,
            },
            None => {
                // A thread is named by its root's message id when it has one, which still
                // threads the reply in most mail clients.
                let root = message_id(thread);
                ReplyHeaders {
                    subject: UNKNOWN_THREAD_SUBJECT.into(),
                    references: root.iter().cloned().collect(),
                    in_reply_to: root,
                    thread_known: false,
                }
            }
        }
    }
}

/// Where the reply contexts live in a bundle's state directory.
pub fn threads_file_in(state_dir: &Path) -> PathBuf {
    state_dir.join("senses").join("mail").join("threads.json")
}

/// The bundle state directory, worked out from the daemon's own layout: the token at
/// `<bundle>/state/sense-tokens/<sense>.token`, or the socket at `<bundle>/state/sense.sock`.
pub fn bundle_state_dir(token_file: Option<&Path>, socket: Option<&Path>) -> Option<PathBuf> {
    let named = |p: &Path, name: &str| p.file_name().is_some_and(|n| n == name);
    let state = |p: &Path| named(p, "state").then(|| p.to_path_buf());
    let from_token = token_file
        .and_then(Path::parent)
        .filter(|dir| named(dir, "sense-tokens"))
        .and_then(Path::parent)
        .and_then(state);
    from_token.or_else(|| {
        socket
            .filter(|s| named(s, "sense.sock"))
            .and_then(Path::parent)
            .and_then(state)
    })
}

/// The threads file: under `--state-dir` when given, else under the bundle state directory
/// the token file or socket sits in. `None` keeps reply contexts in memory only.
pub fn resolve_threads_file(
    state_dir: Option<&Path>,
    token_file: Option<&Path>,
    socket: Option<&Path>,
) -> Option<PathBuf> {
    state_dir
        .map(Path::to_path_buf)
        .or_else(|| bundle_state_dir(token_file, socket))
        .map(|dir| threads_file_in(&dir))
}

fn write_atomic(path: &Path, body: &[u8]) -> std::io::Result<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }
    let name = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("threads.json");
    let tmp = path.with_file_name(format!(".{name}.tmp.{}", std::process::id()));
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = opts.open(&tmp)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    }
    file.write_all(body)?;
    file.write_all(b"\n")?;
    file.sync_all()?;
    drop(file);
    std::fs::rename(&tmp, path)
}
