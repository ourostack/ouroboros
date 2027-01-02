//! `ouro-v2 friend …`: the people and agents this agent knows, as `@ouro.bot/friends` keeps them in
//! the bundle's `friends/`.
//!
//! The daemon keeps no copy of these records: it reads the files for each message, so a change here
//! holds from the next one, and the bundle's sync takes the file to the agent's other computers.
//! The `friends` server writes them too. It refuses to write over a record whose
//! `recordGeneration` moved since it read it, and then reads again, so every change here moves it,
//! and is made again when the file changed meanwhile.

use crate::ax::{AxRef, OutcomeBuilder, Postcondition, TOOL_NAME, next_step};
use crate::{ExecResult, Parsed, arg, backup_cli, failure, flag};
use ouro_core::friend_files::{changed_friend, read_friend, read_friends};
use ouro_core::{OsRng, Trust, random_hex};
use ouro_daemon::Daemon;
use ouro_sense_host::friends::{ExternalId, FriendRecord, shared_senders};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::io::Write;
use std::path::{Path, PathBuf};

pub(crate) const TRUST: &[&str] = &["stranger", "acquaintance", "friend", "family"];
pub(crate) const ADMISSION: &[&str] = &["unverified", "active", "revoked"];
pub(crate) const INITIATIVE: &[&str] = &[
    "none",
    "reactive_only",
    "request_follow_up_only",
    "proactive",
];
/// The kinds of address `@ouro.bot/friends` links.
pub(crate) const PROVIDERS: &[&str] = &[
    "aad",
    "local",
    "teams-conversation",
    "imessage-handle",
    "email-address",
    "telegram-user",
    "a2a-agent",
    "github",
];

type Refused<T> = Result<T, Box<OutcomeBuilder>>;

/// A friend's file and the one record in it.
struct Known {
    path: PathBuf,
    record: Value,
}

impl Known {
    fn id(&self) -> &str {
        text(&self.record, "id")
    }

    fn name(&self) -> &str {
        text(&self.record, "name")
    }
}

struct People<'a> {
    /// The command, as its answer names it.
    action: &'a str,
    dir: PathBuf,
    known: Vec<Known>,
    /// Each file that can't be used, and why.
    unread: Vec<(String, String)>,
}

fn text<'a>(record: &'a Value, key: &str) -> &'a str {
    record[key].as_str().unwrap_or_default()
}

/// The trust a record says, or that it says none: then the agent takes them for a stranger.
fn trust(record: &Value) -> &str {
    record["trustLevel"].as_str().unwrap_or("unknown")
}

/// Now, as `@ouro.bot/friends` writes a time.
fn now() -> String {
    let now = jiff::Timestamp::now();
    now.strftime("%Y-%m-%dT%H:%M:%S%.3fZ").to_string()
}

fn uuid() -> String {
    let hex = random_hex(&OsRng, 16);
    format!(
        "{}-{}-4{}-a{}-{}",
        &hex[..8],
        &hex[8..12],
        &hex[13..16],
        &hex[17..20],
        &hex[20..]
    )
}

/// The file in which friends noted that an address is somebody's, while it linked it. It goes by
/// that note when the record lacks the address, so unlinking has to take the note away too.
fn claim_file(dir: &Path, id: &Value) -> PathBuf {
    let key = json!([id["provider"], id["externalId"], id["tenantId"]]).to_string();
    let digest: String = (Sha256::digest(key).iter())
        .map(|b| format!("{b:02x}"))
        .collect();
    dir.join("_external-id-claims")
        .join(format!("{digest}.json"))
}

/// Every address friends noted as somebody's, with whose.
fn claims(dir: &Path) -> Vec<Value> {
    let files = std::fs::read_dir(dir.join("_external-id-claims"));
    (files.into_iter().flatten().flatten())
        .filter_map(|file| serde_json::from_slice(&std::fs::read(file.path()).ok()?).ok())
        .collect()
}

fn same_id(a: &Value, provider: &str, external: &str) -> bool {
    a["provider"] == provider && a["externalId"] == external
}

/// Adds `id` to the addresses of `record`, unless it has it.
fn add_id(record: &mut Value, id: &Value) {
    if !record["externalIds"].is_array() {
        record["externalIds"] = json!([]);
    }
    let same = |a: &Value| {
        ["provider", "externalId", "tenantId"]
            .iter()
            .all(|key| a[*key] == id[*key])
    };
    if let Some(ids) = record["externalIds"].as_array_mut()
        && !ids.iter().any(same)
    {
        ids.push(id.clone());
    }
}

impl<'a> People<'a> {
    fn read(daemon: &Daemon, action: &'a str) -> Self {
        let dir = daemon.bundle().root().join("friends");
        let claims = claims(&dir);
        let mut people = Self {
            action,
            dir: dir.clone(),
            known: Vec::new(),
            unread: Vec::new(),
        };
        for (path, record) in read_friends(&dir) {
            let file = path.file_name().unwrap_or_default().to_string_lossy();
            match record {
                Ok(mut record) => {
                    if text(&record, "id").trim().is_empty() {
                        let stem = path.file_stem().unwrap_or_default().to_string_lossy();
                        record["id"] = stem.into_owned().into();
                    }
                    for claim in &claims {
                        if claim["friendId"] == record["id"]
                            && claim["recordIncarnation"].is_string()
                            && claim["recordIncarnation"] == record["recordIncarnation"]
                        {
                            add_id(&mut record, &claim["externalId"]);
                        }
                    }
                    people.known.push(Known { path, record });
                }
                Err(why) => people.unread.push((file.into_owned(), why)),
            }
        }
        people
    }

    fn failed(&self, code: &str, problem: String, fix: String) -> Box<OutcomeBuilder> {
        Box::new(failure(self.action, code, problem, fix))
    }

    /// The friend with the id `named`, or else the only one with that name.
    fn find(&self, named: &str) -> Refused<&Known> {
        let mut found: Vec<_> = self.known.iter().filter(|k| k.id() == named).collect();
        if found.is_empty() {
            let name = named.to_lowercase();
            found = (self.known.iter())
                .filter(|k| k.name().to_lowercase() == name)
                .collect();
        }
        if let [only] = found.as_slice() {
            return Ok(only);
        }
        if let Some((file, why)) = (self.unread.iter())
            .find(|(file, _)| file.strip_suffix(".json") == Some(named))
            .filter(|_| found.is_empty())
        {
            return Err(self.failed(
                "friend_unreadable",
                format!("friends/{file} can't be used: {why}"),
                format!("run `{TOOL_NAME} doctor`, which says how to mend it"),
            ));
        }
        if found.is_empty() {
            return Err(self.failed(
                "friend_not_found",
                format!("friend not found: {named}"),
                format!("pass an id from `{TOOL_NAME} friend list`"),
            ));
        }
        let files: Vec<_> = (found.iter())
            .map(|k| {
                let file = k.path.file_name().unwrap_or_default().to_string_lossy();
                format!("{} in friends/{file}", k.id())
            })
            .collect();
        Err(self.failed(
            "friend_ambiguous",
            format!(
                "`{named}` is more than one friend here: {}",
                files.join(", ")
            ),
            "pass the id of the one you mean; when two files have one id, take the wrong file out of friends/".into(),
        ))
    }

    /// Whoever besides `id` a message from this address could count as.
    fn holder(&self, id: &str, provider: &str, external: &str) -> Option<&Known> {
        let record = |id: &str, ids: Vec<ExternalId>| FriendRecord {
            id: id.into(),
            name: String::new(),
            trust_level: Trust::Stranger,
            external_ids: ids,
            kind: None,
            admission_state: None,
        };
        let linked = ExternalId {
            provider: provider.into(),
            external_id: external.into(),
            tenant_id: None,
        };
        let linked = record(id, vec![linked]);
        self.known.iter().filter(|k| k.id() != id).find(|k| {
            let ids = k.record["externalIds"].as_array().into_iter().flatten();
            let mut alike = false;
            let theirs: Vec<ExternalId> = ids
                .inspect(|e| alike |= same_id(e, provider, external))
                .filter_map(|e| serde_json::from_value(e.clone()).ok())
                // A number or address written another way is the same one in any tenant.
                .map(|e: ExternalId| ExternalId {
                    tenant_id: None,
                    ..e
                })
                .collect();
            alike || !shared_senders(&linked, &record(k.id(), theirs)).is_empty()
        })
    }

    /// Makes `edit` to the friend in `known`, and checks that it `holds` when read back.
    fn change(
        &self,
        known: &Known,
        edit: impl Fn(&mut Value),
        holds: impl Fn(&Value) -> bool,
    ) -> Refused<()> {
        let file = known.path.file_name().unwrap_or_default().to_string_lossy();
        edit_file(&known.path, &|record| {
            edit(record);
            record["updatedAt"] = now().into();
        })
        .and_then(|record| match holds(&record) {
            true => Ok(()),
            false => Err("it says something else when read back".into()),
        })
        .map_err(|why| {
            self.failed(
                "friend_unwritable",
                format!("couldn't change friends/{file}: {why}"),
                format!(
                    "see what it says with `{TOOL_NAME} friend show {}`, then run this again",
                    known.id()
                ),
            )
        })
    }

    fn done(&self, id: &str, name: &str, text: String, data: Value) -> ExecResult {
        let mut out = OutcomeBuilder::done(self.action, &text);
        out.target = Some(AxRef {
            kind: "friend".into(),
            id: id.into(),
            name: (!name.is_empty()).then(|| name.into()),
        });
        out.postcondition = Postcondition {
            checked: true,
            holds: Some(true),
            how: "read the friend's file in the bundle".into(),
        };
        out.data = Some(data);
        backup_cli::reply(out, text)
    }
}

/// One `ouro-v2 friend` command at a time on a bundle.
fn lock(root: &Path) -> std::io::Result<std::fs::File> {
    std::fs::create_dir_all(root.join("state"))?;
    let mut open = std::fs::OpenOptions::new();
    let file = (open.read(true).write(true).create(true).truncate(false))
        .open(root.join("state/friends.lock"))?;
    file.lock()?;
    Ok(file)
}

/// Puts `text` at `path` in one step, readable only by the owner, as friends keeps its files.
fn put(path: &Path, text: &str) -> std::io::Result<()> {
    let folder = path.parent().unwrap_or(Path::new("."));
    std::fs::create_dir_all(folder)?;
    let mut file = tempfile::NamedTempFile::new_in(folder)?;
    file.write_all(text.as_bytes())?;
    file.as_file().sync_all()?;
    file.persist(path).map_err(|e| e.error)?;
    Ok(())
}

/// Makes `edit` to the record in `path` and returns it as it then is. A file in which git left two
/// copies' records has the same change made to each, so they still join.
fn edit_file(path: &Path, edit: &dyn Fn(&mut Value)) -> Result<Value, String> {
    let said = |e: std::io::Error| e.to_string();
    let id = path.file_stem().unwrap_or_default().to_string_lossy();
    loop {
        let before = std::fs::read_to_string(path).map_err(said)?;
        read_friend(&before, &id)?;
        let rows: Vec<Value> = match serde_json::from_str(&before) {
            Ok(row) => vec![row],
            Err(_) => (before.trim().lines())
                .map(|line| serde_json::from_str(line).map_err(|e| e.to_string()))
                .collect::<Result<_, _>>()?,
        };
        let copy = random_hex(&OsRng, 16);
        let after: String = (rows.iter())
            .map(|was| {
                let mut row = was.clone();
                edit(&mut row);
                if was.get("_sync").is_none() {
                    let generation = was["recordGeneration"].as_u64().unwrap_or(0);
                    row["recordGeneration"] = (generation + 1).into();
                    if text(was, "recordIncarnation").is_empty() {
                        row["recordIncarnation"] = uuid().into();
                    }
                }
                changed_friend(was, row, &copy)
            })
            .collect();
        // Somebody else wrote it meanwhile: this is made to what they wrote.
        if std::fs::read_to_string(path).map_err(said)? != before {
            continue;
        }
        put(path, &after).map_err(said)?;
        let now = std::fs::read_to_string(path).map_err(said)?;
        return read_friend(&now, &id);
    }
}

pub(crate) fn run(p: &Parsed, daemon: &Daemon) -> ExecResult {
    let done = match p.command.as_str() {
        "friend list" => Ok(list(daemon)),
        "friend show" => show(p, daemon),
        name => match lock(daemon.bundle().root()) {
            Err(e) => Err(Box::new(failure(
                name,
                "friend_unwritable",
                format!("couldn't write in the agent's folder: {e}"),
                "make sure you can write to its state/ and friends/, then run this again".into(),
            ))),
            Ok(_lock) => match name {
                "friend create" => create(p, daemon),
                "friend update" => update(p, daemon),
                "friend link" => link(p, daemon),
                _ => unlink(p, daemon),
            },
        },
    };
    done.unwrap_or_else(|refusal| backup_cli::reply(*refusal, String::new()))
}

fn list(daemon: &Daemon) -> ExecResult {
    let people = People::read(daemon, "friend list");
    let mut lines: Vec<String> = (people.known.iter())
        .map(|k| format!("{}  {}  {}", k.id(), k.name(), trust(&k.record)))
        .collect();
    let friends: Vec<Value> = (people.known.iter())
        .map(|k| {
            let r = &k.record;
            json!({"id": r["id"], "name": r["name"], "kind": r["kind"],
                "trustLevel": r["trustLevel"], "admissionState": r["admissionState"],
                "externalIds": r["externalIds"]})
        })
        .collect();
    if people.known.is_empty() && people.unread.is_empty() {
        lines.push("no friends found".into());
    }
    let unread: Vec<Value> = (people.unread.iter())
        .map(|(file, why)| {
            lines.push(format!("not listed: friends/{file} can't be used: {why}"));
            json!({"file": format!("friends/{file}"), "why": why})
        })
        .collect();
    let said = daemon.redactor().redact(&lines.join("\n"));
    let data = json!({"friends": friends, "unreadable": unread});
    let mut out = OutcomeBuilder::done("friend list", &said);
    out.postcondition = Postcondition {
        checked: true,
        holds: Some(true),
        how: "read every file in the bundle's friends/".into(),
    };
    out.data = Some(daemon.redactor().redact_value(&data));
    if !people.unread.is_empty() {
        out.next = vec![next_step(
            format!("{TOOL_NAME} doctor"),
            "it says how to mend each file that can't be used",
        )];
    }
    backup_cli::reply(out, said)
}

fn show(p: &Parsed, daemon: &Daemon) -> Refused<ExecResult> {
    let people = People::read(daemon, "friend show");
    let known = people.find(arg(p, "friend-id").unwrap_or_default())?;
    let record = daemon.redactor().redact_value(&known.record);
    let text = format!("{record:#}");
    let mut shown = people.done(known.id(), known.name(), text, record);
    if let ExecResult::Outcome { outcome, .. } = &mut shown {
        outcome.summary = format!("{} ({})", known.name(), trust(&known.record));
    }
    Ok(shown)
}

fn create(p: &Parsed, daemon: &Daemon) -> Refused<ExecResult> {
    let people = People::read(daemon, "friend create");
    let name = flag(p, "name").unwrap_or_default().trim();
    if name.is_empty() {
        return Err(people.failed(
            "friend_unnamed",
            "the name is empty".into(),
            "pass the person's name with --name".into(),
        ));
    }
    let level = flag(p, "trust").unwrap_or("acquaintance");
    let (id, now) = (uuid(), now());
    let record = json!({
        "id": id, "recordIncarnation": uuid(), "recordGeneration": 0, "name": name,
        "role": "friend", "trustLevel": level, "admissionState": "unverified",
        "initiativePolicy": "none",
        "relationshipPolicy": {"schemaVersion": 1, "version": 0, "preferences": {}},
        "connections": [], "externalIds": [], "tenantMemberships": [], "toolPreferences": {},
        "notes": {}, "trustSource": {"level": level, "how": "direct", "at": now},
        "totalTokens": 0, "createdAt": now, "updatedAt": now, "schemaVersion": 1, "kind": "human",
    });
    let path = people.dir.join(format!("{id}.json"));
    put(&path, &format!("{record:#}\n")).map_err(|e| {
        people.failed(
            "friend_unwritable",
            format!("couldn't write friends/{id}.json: {e}"),
            "make sure you can write to the agent's friends/, then run this again".into(),
        )
    })?;
    let text = format!("created: {id} ({name}, {level})");
    Ok(people.done(&id, name, text, json!({"id": id, "trustLevel": level})))
}

fn rank(level: &str) -> usize {
    TRUST.iter().position(|l| *l == level).unwrap_or(0)
}

/// Sets how far `record` is trusted, with what goes with it, as friends does.
fn set_trust(record: &mut Value, level: &str) {
    let raised = rank(level) > rank(text(record, "trustLevel"));
    let source = &record["trustSource"];
    let kept = record["trustLevel"] == level
        && source["level"] == level
        && matches!(source["how"].as_str(), Some("owner" | "direct"));
    if !kept {
        record["trustSource"] = json!({"level": level, "how": "direct", "at": now()});
    }
    record["trustLevel"] = level.into();
    record["role"] = level.into();
    if let Some(record) = record.as_object_mut() {
        // What family alone could be given must not come back with a later raise.
        if level != "family" {
            record.remove("delegationGrant");
        }
        if raised {
            record.remove("trustReset");
        }
    }
}

fn update(p: &Parsed, daemon: &Daemon) -> Refused<ExecResult> {
    let people = People::read(daemon, "friend update");
    let level = flag(p, "trust");
    let fields: Vec<(&str, &str, &str)> = [
        ("admission", "admissionState"),
        ("initiative", "initiativePolicy"),
        ("profile", "capabilityProfileId"),
    ]
    .into_iter()
    .filter_map(|(name, key)| Some((name, key, flag(p, name)?)))
    .collect();
    if level.is_none() && fields.is_empty() {
        return Err(people.failed(
            "nothing_to_change",
            "nothing to change was given".into(),
            "pass --trust, --admission, --initiative or --profile".into(),
        ));
    }
    let known = people.find(arg(p, "friend-id").unwrap_or_default())?;
    // The key they sign with changed, and nobody has said since that it is still them.
    let reset = known.record["trustReset"].is_object()
        && level.is_none_or(|level| rank(level) <= rank(text(&known.record, "trustLevel")));
    let gives = |(name, _, value): &(&str, &str, &str)| match *name {
        "admission" => *value == "active",
        "initiative" => *value != "none",
        _ => true,
    };
    if reset && fields.iter().any(gives) {
        return Err(people.failed(
            "friend_was_reset",
            format!(
                "{} signs with a new key, so their trust was taken back",
                known.name()
            ),
            format!(
                "once you know it is them, raise it: `{TOOL_NAME} friend update {} --trust <level>`, then this",
                known.id()
            ),
        ));
    }
    people.change(
        known,
        |record| {
            if let Some(level) = level {
                set_trust(record, level);
            }
            for (_, key, value) in &fields {
                record[*key] = (*value).into();
            }
        },
        |record| {
            // A record joined from two copies has only what the engine reads.
            level.is_none_or(|level| record["trustLevel"] == level)
                && (fields.iter())
                    .all(|(_, key, value)| record[*key] == *value || record.get(*key).is_none())
        },
    )?;
    let changed: Vec<String> = (level.iter())
        .map(|level| format!("trust={level}"))
        .chain((fields.iter()).map(|(name, _, value)| format!("{name}={value}")))
        .collect();
    let (id, name) = (known.id(), known.name());
    let text = format!("updated: {id} → {}", changed.join(", "));
    Ok(people.done(id, name, text, json!({"id": id, "changed": changed})))
}

/// The address the command names, as its kind and itself.
fn address(p: &Parsed) -> (&str, &str) {
    let external = flag(p, "external-id").unwrap_or_default().trim();
    (flag(p, "provider").unwrap_or_default(), external)
}

fn linked(record: &Value, provider: &str, external: &str) -> bool {
    let ids = record["externalIds"].as_array();
    ids.is_some_and(|ids| ids.iter().any(|id| same_id(id, provider, external)))
}

fn link(p: &Parsed, daemon: &Daemon) -> Refused<ExecResult> {
    let people = People::read(daemon, "friend link");
    let known = people.find(flag(p, "friend").unwrap_or_default())?;
    let (provider, external) = address(p);
    if external.is_empty() {
        return Err(people.failed(
            "no_address",
            "the address is empty".into(),
            "pass their number, address or id on that channel with --external-id".into(),
        ));
    }
    let (id, name) = (known.id(), known.name());
    let data = json!({"id": id, "provider": provider, "externalId": external});
    // Linked to both, whoever writes from it would count as the one trusted less.
    if let Some(holder) = people.holder(id, provider, external) {
        let (other, theirs) = (holder.id(), holder.name());
        return Err(people.failed(
            "linked_to_another",
            format!("not linked: {provider}:{external} is {theirs}'s ({other}), and one address can't be two friends"),
            format!("if it is {name}'s, take it from {theirs} first: `{TOOL_NAME} friend show {other}` says how it is written there, for `{TOOL_NAME} friend unlink --friend {other} --provider <provider> --external-id <id>`"),
        ));
    }
    if linked(&known.record, provider, external) {
        let text = format!("identity already linked: {provider}:{external}");
        return Ok(people.done(id, name, text, data));
    }
    let address = json!({"provider": provider, "externalId": external, "linkedAt": now()});
    people.change(
        known,
        |record| add_id(record, &address),
        |record| linked(record, provider, external),
    )?;
    let text = format!("linked {provider}:{external} to {id}");
    Ok(people.done(id, name, text, data))
}

fn unlink(p: &Parsed, daemon: &Daemon) -> Refused<ExecResult> {
    let people = People::read(daemon, "friend unlink");
    let known = people.find(flag(p, "friend").unwrap_or_default())?;
    let (provider, external) = address(p);
    let (id, name) = (known.id(), known.name());
    let data = json!({"id": id, "provider": provider, "externalId": external});
    if !linked(&known.record, provider, external) {
        let text = format!("identity not linked: {provider}:{external}");
        return Ok(people.done(id, name, text, data));
    }
    // friends' note first: stopped in between, the address is still on the record and this can be
    // run again. The other way round, the note would bring it back.
    for address in known.record["externalIds"].as_array().into_iter().flatten() {
        let note = claim_file(&people.dir, address);
        let claim = std::fs::read(&note).ok();
        let claim: Option<Value> = claim.and_then(|c| serde_json::from_slice(&c).ok());
        if same_id(address, provider, external)
            && claim.is_some_and(|claim| claim["friendId"] == id)
        {
            std::fs::remove_file(&note).map_err(|e| {
                people.failed(
                    "friend_unwritable",
                    format!("couldn't remove {}: {e}", note.display()),
                    "make sure you can write to the agent's friends/, then run this again".into(),
                )
            })?;
        }
    }
    people.change(
        known,
        |record| {
            if let Some(ids) = record["externalIds"].as_array_mut() {
                ids.retain(|a| !same_id(a, provider, external));
            }
        },
        |record| !linked(record, provider, external),
    )?;
    let text = format!("unlinked {provider}:{external} from {id}");
    Ok(people.done(id, name, text, data))
}
