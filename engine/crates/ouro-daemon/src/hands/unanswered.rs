//! Calls that must not happen twice (an order, a booking, a payment, a delete) and never got an
//! answer.
//!
//! Each is written down before it is sent and struck off once it is answered. So one that was cut
//! off is still there for the next try, in another turn or after a restart, with the number it
//! went out under. Its file stays locked while the call runs, and the lock ends with the process:
//! a file nobody holds is a call nobody is waiting on any more.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use std::fs::{File, OpenOptions, TryLockError};
use std::io::{Read, Seek, Write};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};

/// Arguments services take as the number of one order, compared without case or punctuation.
const NUMBER_FIELDS: [&str; 5] = [
    "idempotencykey",
    "idempotencytoken",
    "clientrequestid",
    "clienttoken",
    "clientorderid",
];

fn letters(name: &str) -> String {
    let kept = name.chars().filter(char::is_ascii_alphanumeric);
    kept.map(|c| c.to_ascii_lowercase()).collect()
}

/// The argument in `schema` that takes a number of the caller's choosing for one order.
pub(super) fn number_field(schema: &Value) -> Option<String> {
    let properties = schema["properties"].as_object()?;
    let text = |field: &Value| match &field["type"] {
        Value::Null => true,
        Value::Array(any) => any.iter().any(|t| t == "string"),
        one => one == "string",
    };
    let mut fields = properties.iter();
    fields
        .find(|(name, field)| NUMBER_FIELDS.contains(&letters(name).as_str()) && text(field))
        .map(|(name, _)| name.clone())
}

/// Whether a tool that changes something, by its name, buys, books or orders.
pub(super) fn buys(name: &str) -> bool {
    let mut words = vec![String::new()];
    let mut lower = false;
    for c in name.chars() {
        if !c.is_ascii_alphanumeric() || (c.is_ascii_uppercase() && lower) {
            words.push(String::new());
        }
        lower = c.is_ascii_lowercase();
        if c.is_ascii_alphanumeric()
            && let Some(word) = words.last_mut()
        {
            word.push(c.to_ascii_lowercase());
        }
    }
    words.retain(|w| !w.is_empty());
    let has = |any: &[&str]| words.iter().any(|w| any.contains(&w.as_str()));
    let undoes = [
        "cancel", "refund", "delete", "remove", "void", "update", "edit", "preview", "quote",
    ];
    let makes = [
        "create", "place", "submit", "make", "confirm", "new", "add", "send", "commit", "complete",
    ];
    let first = words.first().map(String::as_str);
    !has(&undoes)
        && (has(&["buy", "purchase", "pay", "checkout", "charge"])
            || matches!(first, Some("book" | "order" | "reserve" | "rent"))
            || (has(&makes) && has(&["order", "booking", "reservation", "payment"])))
}

/// Whether a service's error leaves open that it did the thing: it lost touch with whoever does.
pub(super) fn leaves_open(error: &str) -> bool {
    let error = error.to_lowercase();
    let lost = [
        "timed out",
        "timeout",
        "time-out",
        "connection reset",
        "connection closed",
        "connection was closed",
        "connection lost",
        "connection aborted",
        "closed the connection",
        "dropped the connection",
        "socket hang up",
        "econnreset",
        "broken pipe",
        "epipe",
        "bad gateway",
        "no response",
        "outcome unknown",
        "outcome is unknown",
    ];
    lost.iter().any(|words| error.contains(words))
}

/// A call sent once or more that nobody has an answer to.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(super) struct Unanswered {
    pub server: String,
    pub tool: String,
    /// Tells the same thing asked for again: a digest of the arguments without the number.
    thing: String,
    /// The arguments, with secrets left out.
    pub asked: String,
    /// The number the service was given, or the key in `_meta` when it takes none.
    pub number: String,
    /// The key sent in `_meta`.
    pub key: String,
    pub first_sent_ms: u64,
    /// The agent was shown it since it was last sent.
    #[serde(default)]
    pub shown: bool,
    #[serde(skip)]
    path: PathBuf,
}

/// The arguments without the number, so two tries of one thing are the same.
pub(super) fn thing(args: &Value, number_field: Option<&str>) -> String {
    let mut args = args.clone();
    if let (Some(map), Some(field)) = (args.as_object_mut(), number_field) {
        map.remove(field);
    }
    hex(&sorted(&args).to_string())
}

/// `value` with every object's keys in order, whatever order the model wrote them in.
fn sorted(value: &Value) -> Value {
    match value {
        Value::Object(map) => {
            let mut keys: Vec<_> = map.iter().collect();
            keys.sort_by_key(|(key, _)| *key);
            let pairs = keys.into_iter().map(|(k, v)| (k.clone(), sorted(v)));
            Value::Object(pairs.collect::<Map<_, _>>())
        }
        Value::Array(items) => items.iter().map(sorted).collect(),
        other => other.clone(),
    }
}

fn hex(text: &str) -> String {
    let digest = Sha256::digest(text.as_bytes());
    digest[..16].iter().map(|b| format!("{b:02x}")).collect()
}

/// `key` as a UUID, the form every service that takes a number accepts.
pub(super) fn number_from(key: &str) -> String {
    let h = hex(key);
    format!(
        "{}-{}-4{}-8{}-{}",
        &h[..8],
        &h[8..12],
        &h[13..16],
        &h[17..20],
        &h[20..32]
    )
}

/// A key for a call that nothing with a key of its own caused.
pub(super) fn fresh_key() -> String {
    let mut bytes = [0u8; 16];
    if getrandom::fill(&mut bytes).is_err() {
        let now = std::time::SystemTime::now();
        return hex(&format!("{now:?} {}", std::process::id()));
    }
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// A call on its way. Left alone, it stays written down as unanswered.
pub(super) struct Sent {
    path: PathBuf,
    _locked: File,
}

impl Sent {
    /// It was answered, or never went.
    pub fn settle(self) {
        // Still there, it only shows the agent one call too many.
        let _ = std::fs::remove_file(&self.path);
    }
}

/// The bundle's `state/mcp/unanswered/`, a file for each call.
pub(super) struct Book {
    dir: PathBuf,
    /// Reading a file takes its lock for a moment, which must not look like a call under way.
    reading: Mutex<()>,
}

impl Book {
    pub fn new(bundle_root: &Path) -> Self {
        Self {
            dir: bundle_root.join("state").join("mcp").join("unanswered"),
            reading: Mutex::default(),
        }
    }

    /// The unanswered calls of `tool`, oldest first: of the same `thing`, and of others.
    pub fn of(&self, server: &str, tool: &str, thing: &str) -> (Vec<Unanswered>, Vec<Unanswered>) {
        let _reading = self.reading.lock().unwrap_or_else(PoisonError::into_inner);
        let files = std::fs::read_dir(&self.dir).into_iter().flatten().flatten();
        let mut found: Vec<_> = files
            .filter(|f| f.path().extension().is_some_and(|e| e == "json"))
            .filter_map(|f| Some(open(&f.path())?.1))
            .filter(|u| u.server == server && u.tool == tool)
            .collect();
        found.sort_by_key(|u| u.first_sent_ms);
        found.into_iter().partition(|u| u.thing == thing)
    }

    /// Notes that the agent has been shown `call`. False when that couldn't be saved.
    pub fn show(&self, call: &Unanswered) -> bool {
        let _reading = self.reading.lock().unwrap_or_else(PoisonError::into_inner);
        let shown = Unanswered {
            shown: true,
            ..call.clone()
        };
        open(&call.path).is_some_and(|(mut file, _)| write(&mut file, &shown).is_ok())
    }

    /// Writes down another try of `call`, before it is sent. `None` when it can't be.
    pub fn again(&self, call: &Unanswered) -> Option<Sent> {
        let _reading = self.reading.lock().unwrap_or_else(PoisonError::into_inner);
        let (mut file, _) = open(&call.path)?;
        let sent = Unanswered {
            shown: false,
            ..call.clone()
        };
        write(&mut file, &sent).ok()?;
        Some(Sent {
            path: call.path.clone(),
            _locked: file,
        })
    }

    /// Writes down a first try, before it is sent. `None` when it can't be: the call goes anyway.
    #[allow(clippy::too_many_arguments)]
    pub fn first(
        &self,
        server: &str,
        tool: &str,
        thing: &str,
        asked: String,
        number: &str,
        key: &str,
        now_ms: u64,
    ) -> Option<Sent> {
        std::fs::create_dir_all(&self.dir).ok()?;
        let name = hex(&format!("{server}\0{tool}\0{key}"));
        let path = self.dir.join(format!("{name}.json"));
        // Locked and written under a name nobody reads, so it is never seen half made.
        let making = self.dir.join(format!("{name}.{}", fresh_key()));
        let mut options = OpenOptions::new();
        options.read(true).write(true).create_new(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let mut file = options.open(&making).ok()?;
        let call = Unanswered {
            server: server.into(),
            tool: tool.into(),
            thing: thing.into(),
            asked,
            number: number.into(),
            key: key.into(),
            first_sent_ms: now_ms,
            shown: false,
            path: path.clone(),
        };
        let made = file.try_lock().is_ok()
            && write(&mut file, &call).is_ok()
            && std::fs::rename(&making, &path).is_ok();
        if !made {
            let _ = std::fs::remove_file(&making);
            return None;
        }
        Some(Sent {
            path,
            _locked: file,
        })
    }
}

/// The call in the file at `path`, locked. `None` while it is still under way.
fn open(path: &Path) -> Option<(File, Unanswered)> {
    let mut file = OpenOptions::new().read(true).write(true).open(path).ok()?;
    match file.try_lock() {
        Ok(()) => {}
        Err(TryLockError::WouldBlock | TryLockError::Error(_)) => return None,
    }
    let mut text = String::new();
    file.read_to_string(&mut text).ok()?;
    // The first value alone: a rewrite cut off halfway can leave old bytes after it.
    let mut values = serde_json::Deserializer::from_str(&text).into_iter();
    let mut call: Unanswered = values.next()?.ok()?;
    call.path = path.into();
    Some((file, call))
}

fn write(file: &mut File, call: &Unanswered) -> std::io::Result<()> {
    let text = serde_json::to_vec(call)?;
    file.rewind()?;
    file.write_all(&text)?;
    file.set_len(text.len() as u64)?;
    // It has to outlast the machine going down, too.
    file.sync_data()
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_tool_that_buys_is_known_by_its_name() {
        for name in [
            "place_order",
            "createOrder",
            "buy",
            "book_table",
            "orderFood",
            "checkout",
            "make-reservation",
            "flight_booking_create",
            "PayInvoice",
        ] {
            assert!(buys(name), "{name}");
        }
        for name in [
            "add_recipe_to_cookbook",
            "create_book",
            "cancel_order",
            "set_sort_order",
            "poke",
            "reorder_list",
            "preview_order",
            "update_booking",
            "",
        ] {
            assert!(!buys(name), "{name}");
        }
    }

    #[test]
    fn the_same_thing_is_known_whatever_its_number_and_the_order_of_its_arguments() {
        let schema = json!({"properties": {"item": {}, "Idempotency-Key": {}}});
        let field = number_field(&schema);
        assert_eq!(field.as_deref(), Some("Idempotency-Key"));
        assert_eq!(number_field(&json!({"properties": {"item": {}}})), None);
        assert_eq!(number_field(&json!({})), None);
        let typed =
            |ty: Value| number_field(&json!({"properties": {"client_token": {"type": ty}}}));
        assert!(typed(json!("string")).is_some() && typed(json!(["string", "null"])).is_some());
        assert_eq!(typed(json!("integer")), None);
        let a = json!({"item": {"b": [1], "a": 2}, "Idempotency-Key": "1"});
        let b = json!({"item": {"a": 2, "b": [1]}, "Idempotency-Key": "2"});
        assert_eq!(thing(&a, field.as_deref()), thing(&b, field.as_deref()));
        assert_ne!(thing(&a, None), thing(&b, None));
        assert_ne!(
            thing(&json!({"n": [1, 2]}), None),
            thing(&json!({"n": [2, 1]}), None)
        );
    }

    #[test]
    fn a_number_is_a_uuid_and_a_fresh_key_is_new() {
        let number = number_from("k-1");
        assert_eq!(number, number_from("k-1"));
        assert_ne!(number, number_from("k-2"));
        let parts: Vec<_> = number.split('-').map(str::len).collect();
        assert_eq!(parts, [8, 4, 4, 4, 12]);
        assert_ne!(fresh_key(), fresh_key());
    }

    #[test]
    fn a_call_under_way_is_not_unanswered_and_one_left_is() {
        let root = tempfile::tempdir().unwrap();
        let book = Book::new(root.path());
        let first = |key| book.first("shop", "buy", "t", "{}".into(), key, key, 1);
        let unanswered = || book.of("shop", "buy", "t").0;
        let sent = first("k").unwrap();
        assert_eq!(unanswered(), []);
        drop(sent);
        let left = unanswered();
        assert_eq!((left.len(), left[0].shown), (1, false));
        assert!(book.of("shop", "sell", "t").0.is_empty());
        assert_eq!(book.of("shop", "buy", "other").1, left);

        assert!(book.show(&left[0]));
        assert!(unanswered()[0].shown);
        let again = book.again(&left[0]).unwrap();
        assert!(book.again(&left[0]).is_none() && !book.show(&left[0]));
        drop(again);
        let left = unanswered();
        assert_eq!((left[0].shown, left[0].number.as_str()), (false, "k"));
        book.again(&left[0]).unwrap().settle();
        assert_eq!(unanswered(), []);

        // One that can't be written down is still sent, and leaves nothing half made.
        let taken = root.path().join("file");
        std::fs::write(&taken, "").unwrap();
        let nowhere = Book::new(&taken);
        assert!(
            nowhere
                .first("s", "t", "t", String::new(), "k", "k", 1)
                .is_none()
        );
        std::fs::write(book.dir.join("bad.json"), "{").unwrap();
        let name = hex("shop\0buy\0blocked");
        std::fs::create_dir_all(book.dir.join(format!("{name}.json/in-the-way"))).unwrap();
        assert!(first("blocked").is_none());
        assert_eq!(unanswered(), []);
        assert_eq!(std::fs::read_dir(&book.dir).unwrap().count(), 2);
    }
}
