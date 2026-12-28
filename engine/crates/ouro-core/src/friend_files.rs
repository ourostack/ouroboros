//! The friend records in a bundle's `friends/` folder, as `@ouro.bot/friends` writes them.
//!
//! A file holds one record. After git merges two copies of one agent that both changed a friend,
//! it holds each copy's whole record, one a line, and the two are joined here before anyone sees
//! them. The rules are friends' own (`src/friend-join.ts`), so both read the same person: `_sync`
//! says which copy made which change, a later change wins over the one it had seen, and where
//! neither had seen the other the lower access counts.

use serde::de::{Deserialize, Deserializer, Error, MapAccess, SeqAccess, Visitor};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

const TRUST: [&str; 4] = ["stranger", "acquaintance", "friend", "family"];
const ADMISSION: [&str; 3] = ["revoked", "unverified", "active"];

/// Every friend file in the folder `friends`, in file-name order, with its record or why it can't
/// be used. A file that can't be used vouches for nobody.
pub fn read_friends(friends: &Path) -> Vec<(PathBuf, Result<Value, String>)> {
    let mut paths: Vec<_> = std::fs::read_dir(friends)
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            path.extension()
                .is_some_and(|e| e.eq_ignore_ascii_case("json"))
                && path.is_file()
        })
        .collect();
    paths.sort();
    let read = |path: PathBuf| {
        let id = path.file_stem().unwrap_or_default().to_string_lossy();
        let record = std::fs::read_to_string(&path)
            .map_err(|e| e.to_string())
            .and_then(|text| read_friend(&text, &id));
        (path, record)
    };
    paths.into_iter().map(read).collect()
}

/// The one record in `text`, the contents of `<id>.json`. A record joined from several has only
/// the fields the engine reads, so nothing is taken from one copy without its rule.
pub fn read_friend(text: &str, id: &str) -> Result<Value, String> {
    let whole = match serde_json::from_str::<Unique>(text) {
        Ok(Unique(Value::Object(record))) => record,
        Ok(_) => return Err("it isn't a friend record".into()),
        Err(_) if text.lines().any(|line| line.starts_with("<<<<<<<")) => {
            return Err("it has a git conflict in it".into());
        }
        Err(_) if text.trim().lines().count() > 1 && text.contains("\"_sync\"") => {
            return join(text, id);
        }
        Err(e) => return Err(e.to_string()),
    };
    if whole.contains_key("_sync") {
        let mut record = Snapshot::new(whole, id)?.record;
        record.remove("_sync");
        return Ok(record.into());
    }
    Ok(whole.into())
}

/// The file text for `after`, a friend's one record as `before` but changed here. When its other
/// copies follow each other's changes, this one is noted as the copy `copy`'s, a hex name nobody
/// has used, or their next merge would undo it.
pub fn changed_friend(before: &Value, mut after: Value, copy: &str) -> String {
    let Some(sync) = before.get("_sync") else {
        return format!("{after:#}\n");
    };
    let mut sync = sync.clone();
    let (was, now) = (fields(before), fields(&after));
    let changed = was.keys().chain(now.keys());
    let mut changed: BTreeSet<&String> = changed.filter(|k| was.get(*k) != now.get(*k)).collect();
    // Access was given to the person as they were, so it is decided again with a new handle.
    let access = field("access", "");
    changed.insert(&access);
    for key in changed {
        sync["versions"][key][copy] = 1.into();
    }
    sync["copies"][copy] = json!({"writes": 1, "tokens": 0, "familiarity": 0});
    after["_sync"] = sync;
    after["recordGeneration"] = (after["recordGeneration"].as_u64().unwrap_or(0) + 1).into();
    format!("{after}\n")
}

/// What a peer's new key can change in a record, by the name its clock has.
fn fields(record: &Value) -> BTreeMap<String, Value> {
    let ids = record["externalIds"].as_array().into_iter().flatten();
    let mut fields: BTreeMap<String, Value> = (ids)
        .map(|id| (field("externalIds", &handle(id)), id.clone()))
        .collect();
    let meta = &record["agentMeta"];
    let mut route = meta["a2a"].clone();
    let own = |key| (meta["a2a"][key]).clone();
    let binding = json!([meta["identity"], own("did"), own("agentId")]);
    if let Some(route) = route.as_object_mut() {
        route.retain(|key, _| key != "did" && key != "agentId");
    }
    fields.insert(field("binding", ""), binding);
    fields.insert(field("route", ""), route);
    fields.insert(field("mailbox", ""), meta["mailbox"].clone());
    fields
}

/// The key a linked identity is kept under.
fn handle(id: &Value) -> String {
    json!([id["provider"], id["externalId"], id["tenantId"]]).to_string()
}

/// JSON in which no object names a key twice. Git can join two copies of an indented record into
/// one that parses, with both copies' `trustLevel` in it.
struct Unique(Value);

impl<'de> Deserialize<'de> for Unique {
    fn deserialize<D: Deserializer<'de>>(from: D) -> Result<Self, D::Error> {
        struct Parts;
        impl<'de> Visitor<'de> for Parts {
            type Value = Value;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("JSON")
            }
            fn visit_unit<E: Error>(self) -> Result<Value, E> {
                Ok(Value::Null)
            }
            fn visit_bool<E: Error>(self, v: bool) -> Result<Value, E> {
                Ok(v.into())
            }
            fn visit_i64<E: Error>(self, v: i64) -> Result<Value, E> {
                Ok(v.into())
            }
            fn visit_u64<E: Error>(self, v: u64) -> Result<Value, E> {
                Ok(v.into())
            }
            fn visit_f64<E: Error>(self, v: f64) -> Result<Value, E> {
                Ok(v.into())
            }
            fn visit_str<E: Error>(self, v: &str) -> Result<Value, E> {
                Ok(v.into())
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Value, A::Error> {
                let mut items = Vec::new();
                while let Some(Unique(item)) = seq.next_element()? {
                    items.push(item);
                }
                Ok(items.into())
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Value, A::Error> {
                let mut fields = Map::new();
                while let Some((key, Unique(value))) = map.next_entry::<String, Unique>()? {
                    if fields.contains_key(&key) {
                        return Err(A::Error::custom(format!("it names `{key}` twice")));
                    }
                    fields.insert(key, value);
                }
                Ok(fields.into())
            }
        }
        from.deserialize_any(Parts).map(Unique)
    }
}

/// How many of each copy's writes a record had seen.
type Clock = BTreeMap<String, u64>;

#[derive(serde::Deserialize)]
struct Counts {
    writes: u64,
    tokens: f64,
    familiarity: f64,
}

#[derive(serde::Deserialize)]
struct Sync {
    v: u64,
    copies: BTreeMap<String, Counts>,
    versions: BTreeMap<String, Clock>,
    uses: BTreeMap<String, f64>,
    #[serde(default)]
    unlinked: Vec<String>,
}

/// One copy's whole record, with what it had seen of the others.
struct Snapshot {
    record: Map<String, Value>,
    sync: Sync,
}

fn hash(text: &str, len: usize) -> String {
    let mut hex: String = (Sha256::digest(text).iter().map(|b| format!("{b:02x}"))).collect();
    hex.truncate(len);
    hex
}

/// The name `_sync.versions` keeps a field's clock under.
fn field(section: &str, key: &str) -> String {
    hash(&json!([section, key]).to_string(), 32)
}

fn is_digest(key: &str) -> bool {
    key.len() == 32 && key.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

impl Snapshot {
    fn new(record: Map<String, Value>, id: &str) -> Result<Self, String> {
        let unknown = |what: &str| format!("its {what} isn't one this release can read");
        let sync: Sync = serde_json::from_value(record["_sync"].clone())
            .map_err(|e| unknown(&format!("change history ({e})")))?;
        let text = |key: &str| record.get(key).and_then(Value::as_str).unwrap_or_default();
        if sync.v != 1 || !sync.copies.contains_key("base") {
            return Err(unknown("change history"));
        }
        if text("recordIncarnation").is_empty() || !text("id").eq_ignore_ascii_case(id) {
            return Err("it isn't the record its file is named for".into());
        }
        if !TRUST.contains(&text("trustLevel")) {
            return Err(unknown("trust level"));
        }
        let writes = |copy: &String| sync.copies.get(copy).map_or(0, |c| c.writes);
        let total = (sync.copies.values()).try_fold(0, |n: u64, c| n.checked_add(c.writes));
        let sound = sync.copies.keys().all(|copy| {
            copy == "base"
                || !copy.is_empty() && copy.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        }) && total.is_some()
            && record.get("recordGeneration").and_then(Value::as_u64) == total
            && sync.versions.iter().all(|(key, clock)| {
                is_digest(key) && clock.iter().all(|(copy, n)| *n > 0 && *n <= writes(copy))
            })
            && (sync.uses.keys().chain(&sync.unlinked)).all(|key| is_digest(key));
        if !sound {
            return Err("its change history doesn't add up".into());
        }
        Ok(Self { record, sync })
    }

    fn text(&self, key: &str, unset: &str) -> String {
        let said = self.record.get(key).and_then(Value::as_str);
        said.unwrap_or(unset).to_string()
    }

    fn clock(&self) -> BTreeMap<&String, u64> {
        (self.sync.copies.iter())
            .map(|(copy, c)| (copy, c.writes))
            .collect()
    }

    /// The parts of its record a new key or handle would change, which only a person can settle.
    fn binding(&self) -> Value {
        let agent = self.text("kind", "human") == "agent";
        let meta = self.record.get("agentMeta").filter(|_| agent);
        let meta = &meta.cloned().unwrap_or_default();
        let mut identity = meta["identity"].clone();
        if let Some(identity) = identity.as_object_mut() {
            identity.remove("pinnedAt");
        }
        json!([identity, meta["a2a"]["did"], meta["a2a"]["agentId"]])
    }
}

/// Whether `a` had seen every change `b` had, and one more.
fn later(a: &Clock, b: &Clock) -> bool {
    let seen = |clock: &Clock, copy: &String| clock.get(copy).copied().unwrap_or(0);
    b.iter().all(|(copy, n)| seen(a, copy) >= *n) && a.iter().any(|(copy, n)| *n > seen(b, copy))
}

/// Each key of `section` still in use, with what every copy whose change nobody had seen says it
/// is. A key such a copy doesn't have was removed.
fn current(
    rows: &[Snapshot],
    section: &str,
    select: impl Fn(&Snapshot) -> BTreeMap<String, Value>,
) -> BTreeMap<String, Vec<Value>> {
    let tables: Vec<_> = rows.iter().map(select).collect();
    let keys: BTreeSet<&String> = tables.iter().flat_map(BTreeMap::keys).collect();
    let none = Clock::new();
    let choices = |key: &String| {
        let name = field(section, key);
        let clocks: Vec<&Clock> = (rows.iter())
            .map(|row| row.sync.versions.get(&name).unwrap_or(&none))
            .collect();
        let newest = (tables.iter().zip(&clocks))
            .filter(|(_, own)| !clocks.iter().any(|other| later(other, own)))
            .map(|(table, _)| table.get(key).cloned());
        let mut values: Vec<Value> = newest.collect::<Option<_>>()?;
        values.sort_by_cached_key(Value::to_string);
        Some((key.clone(), values))
    };
    keys.into_iter().filter_map(choices).collect()
}

/// [`current`] for a section that is one value.
fn one(rows: &[Snapshot], section: &str, value: impl Fn(&Snapshot) -> Value) -> Vec<Value> {
    let table = |row: &Snapshot| BTreeMap::from([(String::new(), value(row))]);
    current(rows, section, table).remove("").unwrap_or_default()
}

fn join(text: &str, id: &str) -> Result<Value, String> {
    let mut rows: Vec<Snapshot> = Vec::new();
    for line in text.trim().lines() {
        let Unique(line) = serde_json::from_str(line).map_err(|e| e.to_string())?;
        let row = match line {
            Value::Object(record) if record.contains_key("_sync") => Snapshot::new(record, id)?,
            _ => return Err("a line in it isn't one copy's whole record".into()),
        };
        match rows.iter().find(|r| r.clock() == row.clock()) {
            Some(same) if same.record == row.record => continue,
            Some(_) => return Err("two different records in it claim the same change".into()),
            None => rows.push(row),
        }
    }
    let same = |key: &str| {
        rows.iter()
            .all(|r| r.record.get(key) == rows[0].record.get(key))
    };
    if !same("id") || !same("recordIncarnation") {
        return Err("the records in it are of two different people".into());
    }
    let mut counts: BTreeMap<(&String, u64), (f64, f64)> = BTreeMap::new();
    for (copy, c) in rows.iter().flat_map(|r| &r.sync.copies) {
        let said = (c.tokens, c.familiarity);
        if *counts.entry((copy, c.writes)).or_insert(said) != said {
            return Err("two different counts in it claim the same change".into());
        }
    }
    let bindings = one(&rows, "binding", Snapshot::binding);
    if bindings.windows(2).any(|pair| pair[0] != pair[1]) {
        return Err("the two copies disagree about which key this agent signs with".into());
    }

    let index = |names: &[&str], said: &str| names.iter().position(|n| *n == said);
    let access = one(&rows, "access", |row| {
        let trust = index(&TRUST, &row.text("trustLevel", "")).unwrap_or(0);
        let admission = index(&ADMISSION, &row.text("admissionState", "unverified")).unwrap_or(1);
        json!([trust, row.text("role", "friend"), admission])
    });
    let level = |choice: &Value, at: usize| choice[at].as_u64().unwrap_or(0) as usize;
    let lowest = |at: usize| access.iter().map(|c| level(c, at)).min().unwrap_or(0);
    // They are sorted, so the first of the lowest trust is the one friends picks too.
    let trust = lowest(0);
    let role = access.iter().find(|c| level(c, 0) == trust);

    let name = one(&rows, "name", |row| row.text("name", "").into());
    let kind = one(&rows, "peer", |row| row.text("kind", "human").into());
    let handles = current(&rows, "externalIds", |row| {
        let ids = row.record.get("externalIds").and_then(Value::as_array);
        (ids.into_iter().flatten().map(|id| (handle(id), id.clone()))).collect()
    });
    let notes = current(&rows, "notes", |row| {
        let notes = row.record.get("notes").and_then(Value::as_object);
        (notes
            .into_iter()
            .flatten()
            .map(|(k, v)| (k.clone(), v.clone())))
        .collect()
    });
    // A key change either copy followed stays followed, or the peer's older messages lose their owner.
    let mut retired = Map::new();
    let changes = (rows.iter()).filter_map(|row| row.record.get("retiredDids")?.as_object());
    for (old, new) in changes.flatten() {
        if retired.entry(old).or_insert_with(|| new.clone()) != new {
            return Err("the two copies disagree about which key replaced an old one".into());
        }
    }
    // What has no rule comes from the record written last.
    let latest = rows.iter().max_by_key(|r| r.text("updatedAt", ""));
    let last = |key: &str| latest.and_then(|r| r.record.get(key));
    Ok(json!({
        "id": rows[0].record["id"],
        "name": name.first(),
        "kind": kind.first(),
        "role": role.map(|c| &c[1]),
        "trustLevel": TRUST[trust],
        "admissionState": ADMISSION[lowest(2)],
        "externalIds": handles.into_values().filter_map(|c| c.into_iter().next()).collect::<Vec<_>>(),
        "notes": both_notes(notes),
        "retiredDids": retired,
        "createdAt": last("createdAt"),
        "updatedAt": last("updatedAt"),
    }))
}

/// Two copies' different notes under one key are both kept, the second under a name of its own.
fn both_notes(notes: BTreeMap<String, Vec<Value>>) -> Map<String, Value> {
    let mut kept = Map::new();
    for (key, choices) in &notes {
        let mut said: Vec<Value> = Vec::new();
        for note in choices {
            let same = said.iter_mut().find(|n| {
                n["value"] == note["value"] && n.get("provenance") == note.get("provenance")
            });
            let Some(same) = same.and_then(Value::as_object_mut) else {
                said.push(note.clone());
                continue;
            };
            // The same fact saved twice is one fact, shared only if both copies share it.
            if note["savedAt"].as_str() > same.get("savedAt").and_then(Value::as_str) {
                same.insert("savedAt".into(), note["savedAt"].clone());
            }
            if note["shareable"] != true {
                same.remove("shareable");
            }
        }
        for (i, note) in said.into_iter().enumerate() {
            let mut name = key.clone();
            if i > 0 {
                name = format!("{key} ({})", hash(&note.to_string(), 10));
                while notes.contains_key(&name) || kept.contains_key(&name) {
                    name.push('+');
                }
            }
            kept.insert(name, note);
        }
    }
    kept
}
