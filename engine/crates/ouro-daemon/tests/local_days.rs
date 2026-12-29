//! Memory's days are the owner's days: what is written on Tuesday evening in Los Angeles is filed,
//! shown and found under Tuesday, though it is Wednesday in UTC.

use ouro_core::{
    CancelToken, Clock, ManualClock, ModelError, ModelExecutor, ModelRequest, ModelStream, Trust,
};
use ouro_daemon::{Daemon, SyntheticModel, TurnRequest};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, UNIX_EPOCH};

const HOUR: u64 = 3_600_000;
/// Wednesday 10 June 2026, 01:00 in UTC: Tuesday 6pm in Los Angeles, Wednesday 10am in Tokyo.
const TUESDAY_EVENING: u64 = 1_781_053_200_000;

struct Home {
    root: PathBuf,
    clock: Arc<ManualClock>,
    daemon: Daemon,
    _dir: tempfile::TempDir,
}

fn write(root: &Path, rel: &str, text: &str) {
    let path = root.join(rel);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

impl Home {
    /// An agent whose owner is in `zone`, at `now_ms`.
    fn new(zone: &str, now_ms: u64) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("days-agent.ouro");
        let agent = json!({
            "name": "days-agent",
            "outward": {"provider": "synthetic", "model": "synthetic-1"},
            "inner": {"provider": "synthetic", "model": "synthetic-1"},
        });
        write(&root, "agent.json", &agent.to_string());
        write(&root, "psyche/SOUL.md", "Remember.");
        let owner = json!({"id": "friend-robin", "name": "Robin", "kind": "human", "trustLevel": "family", "externalIds": [{"provider": "local", "externalId": "robin"}]});
        write(&root, "friends/friend-robin.json", &owner.to_string());
        let clock = Arc::new(ManualClock::new(now_ms));
        let daemon = Daemon::open(&root)
            .unwrap()
            .with_clock(Arc::clone(&clock) as Arc<dyn Clock>);
        let home = Self {
            root,
            clock,
            daemon,
            _dir: dir,
        };
        home.moves_to(zone);
        home
    }

    fn moves_to(&self, zone: &str) {
        let rhythm = json!({"schemaVersion": 1, "friendId": "friend-robin", "timeZone": zone});
        let file = "friends/_rhythms/friend-robin.json";
        write(&self.root, file, &rhythm.to_string());
    }

    fn tool(&self, name: &str, input: &Value) -> Value {
        self.tool_with_trust(name, input, Trust::Own)
    }

    fn tool_with_trust(&self, name: &str, input: &Value, trust: Trust) -> Value {
        self.clock.advance(1_000);
        let mut turn = TurnRequest::new("cli:owner", &format!("/tool {name} {input}"));
        turn.trust = trust;
        self.daemon.run_turn(&turn, &SyntheticModel).unwrap();
        let saved = self
            .daemon
            .arc_store()
            .unwrap()
            .session_history_blob("cli:owner")
            .unwrap()
            .unwrap();
        let messages: Vec<Value> = serde_json::from_str(&saved).unwrap();
        let blocks = messages.iter().flat_map(|m| m["content"].as_array());
        let result = blocks.flatten().rfind(|b| b["type"] == "tool_result");
        let result = result.unwrap();
        assert_ne!(result["is_error"], true, "{result}");
        let text = result["content"].as_str().unwrap();
        serde_json::from_str(text).unwrap_or_else(|_| json!(text))
    }

    fn diary(&self, day: &str) -> Option<String> {
        let file = format!("desk/_record/diary/{day}.md");
        std::fs::read_to_string(self.root.join(file)).ok()
    }

    /// Writes a line in the diary, and dates the file by this home's clock, as a real one is.
    fn notes(&self, day: &str, line: &str) {
        self.tool("desk_record_write", &json!({"text": line}));
        let text = self.diary(day);
        assert!(text.is_some_and(|t| t.contains(line)), "{line}: {day}");
        self.saved_now(&format!("desk/_record/diary/{day}.md"));
    }

    /// Dates a file by this home's clock.
    fn saved_now(&self, rel: &str) {
        let now = UNIX_EPOCH + Duration::from_millis(self.clock.now_ms());
        let file = std::fs::File::options()
            .append(true)
            .open(self.root.join(rel));
        file.unwrap().set_modified(now).unwrap();
    }

    /// The day and text of what a search finds, in its order.
    fn finds(&self, search: &Value) -> Vec<(String, String)> {
        let found = self.tool("recall_memory", search);
        let hits = found["hits"].as_array().unwrap().iter();
        let hits = hits.filter(|hit| hit["kind"] == "diary" || hit["kind"] == "notes");
        hits.map(|hit| {
            let said = |key: &str| hit[key].as_str().unwrap_or_default().to_string();
            assert!(said("cite").contains(&said("when")), "{hit}");
            (said("when"), said("snippet"))
        })
        .collect()
    }

    fn context(&self, friend_id: Option<&str>) -> String {
        self.context_with_trust(friend_id, Trust::Family)
    }

    fn context_with_trust(&self, friend_id: Option<&str>, trust: Trust) -> String {
        struct Recording(Mutex<Vec<ModelRequest>>);
        impl ModelExecutor for Recording {
            fn complete(
                &self,
                req: &ModelRequest,
                cancel: &CancelToken,
            ) -> Result<ModelStream, ModelError> {
                self.0.lock().unwrap().push(req.clone());
                SyntheticModel.complete(req, cancel)
            }
        }
        let model = Recording(Mutex::new(Vec::new()));
        self.clock.advance(1);
        let mut turn = TurnRequest::new("cli:context", "What time is it?");
        turn.trust = trust;
        turn.friend_id = friend_id.map(str::to_string);
        let report = self.daemon.run_turn(&turn, &model).unwrap();
        assert_eq!(report.status, "completed", "{report:?}");
        let requests = model.0.lock().unwrap();
        let seen = requests.last().unwrap();
        let context = seen
            .messages
            .iter()
            .rev()
            .find_map(ouro_mind::prompt::turn_context_of)
            .unwrap()
            .to_string();
        for line in context.lines().filter(|line| {
            line.contains("local_time:")
                || line.contains("memory_calendar:")
                || line.contains("Robin:")
        }) {
            println!("{line}");
        }
        context
    }

    fn owner_on_board(&self) {
        use ouro_arc::{InboundEvent, SideEffectAttempt};
        let arc = self.daemon.arc_store().unwrap();
        let now = self.clock.now_ms();
        let payload = json!({"params": {"conversation_id": "robin-chat",
            "sender_external_id": "robin", "transport_meta": {"is_group": false},
            "content_blocks": [{"kind": "text", "text": "Good evening."}]}});
        arc.record_inbound(
            &InboundEvent {
                transport: "imessage",
                idempotency_key: "zone-proof-inbound",
                payload: &payload,
            },
            now,
        )
        .unwrap();
        arc.begin_side_effect_with_payload(
            &SideEffectAttempt {
                idempotency_key: "zone-proof-outbound",
                action: "sense.outbound",
                digest: "zone-proof",
                supports_idempotency: true,
                can_reconcile: false,
            },
            &json!({"transport": "imessage", "conversation_id": "robin-chat",
                "text": "Evening!", "kind": "message"}),
            None,
            now,
        )
        .unwrap();
        arc.record_receipt(
            "zone-proof-outbound",
            &json!({"delivered_at": now, "external_message_id": "zone-proof"}),
            now,
        )
        .unwrap();
    }
}

#[test]
fn zone_provenance_runs_on_utc_and_on_the_owners_laptop() {
    for (test, zone) in [
        ("zone_provenance_on_utc", "UTC"),
        ("zone_provenance_on_laptop", "America/Los_Angeles"),
    ] {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                &format!("local_days::{test}"),
                "--ignored",
                "--nocapture",
            ])
            .env("TZ", zone)
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        println!("{zone}:\n{stdout}\n{stderr}");
        assert!(output.status.success(), "{zone}:\n{stdout}\n{stderr}");
    }
}

fn zone_home() -> Home {
    let at = ouro_arc::parse_iso8601_utc_ms("2026-12-20T03:30:00Z").unwrap();
    let home = Home::new("America/Los_Angeles", at);
    write(&home.root, "friends/_rhythms/friend-robin.json", "{}");
    home
}

fn person(home: &Home, id: &str, name: &str, local: bool) -> String {
    let mut ids = vec![json!({"provider": "imessage", "externalId": id})];
    if local {
        ids.push(json!({"provider": "local", "externalId": id}));
    }
    let record = json!({"id": format!("friend-{id}"), "name": name, "kind": "human",
        "trustLevel": "family", "externalIds": ids})
    .to_string();
    write(&home.root, &format!("friends/friend-{id}.json"), &record);
    record
}

fn file_evening(home: &Home, day: &str, line: &str) {
    home.notes(day, line);
    home.tool(
        "friend_note_write",
        &json!({"friend": "robin", "text": line}),
    );
    let notes =
        std::fs::read_to_string(home.root.join("desk/_record/notes/friend-robin.md")).unwrap();
    assert!(notes.contains(&format!("- {day}: {line}")), "{notes}");
    let hits = home.finds(&json!({"query": line, "kinds": ["diary", "notes"]}));
    for text in [line.to_string(), format!("- {day}: {line}")] {
        assert!(hits.contains(&day_and(day, &text)), "{hits:?}");
    }
    println!("Filed and reread diary and friend note on {day}: {line}");
}

#[test]
#[ignore = "run in a child with its own UTC machine zone"]
fn zone_provenance_on_utc() {
    assert_eq!(
        jiff::tz::TimeZone::system()
            .to_zoned_datetime("2026-12-20T03:30:00".parse().unwrap())
            .unwrap()
            .offset()
            .seconds(),
        0
    );
    for ownership in ["unique", "unlinked", "ambiguous"] {
        let home = zone_home();
        let robin = person(&home, "robin", "Robin", ownership != "unlinked");
        let other = person(&home, "other", "Other", ownership == "ambiguous");
        write(
            &home.root,
            "friends/_rhythms/friend-other.json",
            r#"{"timeZone":"Asia/Tokyo"}"#,
        );
        let before = home.context(None);
        if ownership == "unique" {
            assert!(before.contains("Sun 20 Dec 3:30am, night (UTC, Robin's time; assumed from this machine; set_time_zone"), "{before}");
        } else {
            assert!(before.contains("this machine's time"), "{before}");
            assert!(before.contains("no single recognised owner"), "{before}");
            assert!(
                !before.contains("Robin's time") && !before.contains("Other's time"),
                "{before}"
            );
        }
        file_evening(&home, "2026-12-20", "Before setting the zone.");
        if ownership == "unique" {
            home.owner_on_board();
            let restricted = home.context_with_trust(Some("friend-other"), Trust::Friend);
            assert!(!restricted.contains("Robin:"), "{restricted}");
            let board = home.context(Some("friend-other"));
            assert!(
                board.contains(
                    "local_time: Sun 20 Dec 12:30pm, afternoon (Asia/Tokyo, Other's time)"
                ),
                "{board}"
            );
            assert!(board.contains(
                "Robin: Sun 20 Dec 3:30am, night (UTC, Robin's time; assumed from this machine; set_time_zone"
            ), "{board}");
            write(&home.root, "friends/_rhythms/friend-other.json", "{}");
            let unknown = home.context(Some("friend-other"));
            assert!(
                unknown.contains("Other's time zone isn't known yet"),
                "{unknown}"
            );
            assert!(
                unknown.contains(
                    "; it's Sun 20 Dec 3:30am, night (UTC, Robin's time; assumed from this machine"
                ),
                "{unknown}"
            );
        }

        let out = home.tool_with_trust(
            "set_time_zone",
            &json!({
                "friend_id": "friend-robin", "time_zone": "America/Los_Angeles", "source": "person"
            }),
            Trust::Family,
        );
        assert!(
            out["their_time_now"]
                .as_str()
                .unwrap()
                .contains("Sat 19 Dec 7:30pm, evening (America/Los_Angeles, Robin's time)"),
            "{out}"
        );
        let named = home.context(Some("friend-robin"));
        assert!(
            named.contains(
                "local_time: Sat 19 Dec 7:30pm, evening (America/Los_Angeles, Robin's time)"
            ),
            "{named}"
        );
        let senderless = home.context(None);
        let day = if ownership == "unique" {
            assert!(
                senderless.contains(
                    "local_time: Sat 19 Dec 7:30pm, evening (America/Los_Angeles, Robin's time)"
                ),
                "{senderless}"
            );
            assert_eq!(out["memory_calendar"], "Robin's days (America/Los_Angeles)");
            "2026-12-19"
        } else {
            for seen in [&named, &senderless] {
                assert!(seen.contains("no single recognised owner"), "{seen}");
                assert!(seen.contains("does not choose an owner"), "{seen}");
            }
            assert!(senderless.contains("Sun 20 Dec 3:30am"), "{senderless}");
            assert!(
                !senderless.contains("Robin's time") && !senderless.contains("Other's time"),
                "{senderless}"
            );
            assert!(
                out["memory_calendar"]
                    .as_str()
                    .unwrap()
                    .contains("no single recognised owner"),
                "{out}"
            );
            "2026-12-20"
        };
        file_evening(&home, day, "After setting the zone.");
        assert!(
            home.diary("2026-12-20")
                .unwrap()
                .contains("Before setting the zone.")
        );
        for (id, original) in [("robin", robin), ("other", other)] {
            assert_eq!(
                std::fs::read_to_string(home.root.join(format!("friends/friend-{id}.json")))
                    .unwrap(),
                original
            );
        }

        // A sender whose zone is unknown sees the actual owner clock, never a borrowed zone.
        write(&home.root, "friends/_rhythms/friend-other.json", "{}");
        let unknown = home.context(Some("friend-other"));
        assert!(
            unknown.contains("Other's time zone isn't known yet"),
            "{unknown}"
        );
        if ownership == "unique" {
            assert!(
                unknown.contains(
                    "; it's Sat 19 Dec 7:30pm, evening (America/Los_Angeles, Robin's time)"
                ),
                "{unknown}"
            );
            let board = home.context(Some("friend-other"));
            assert!(
                board.contains(
                    "Robin: Sat 19 Dec 7:30pm, evening (America/Los_Angeles, Robin's time)"
                ),
                "{board}"
            );
        } else {
            assert!(unknown.contains("this machine's time"), "{unknown}");
        }
    }
    let known = Home::new(
        "America/Los_Angeles",
        ouro_arc::parse_iso8601_utc_ms("2026-12-20T03:30:00Z").unwrap(),
    );
    let context = known.context(None);
    assert!(
        context
            .contains("local_time: Sat 19 Dec 7:30pm, evening (America/Los_Angeles, Robin's time)"),
        "{context}"
    );
    assert!(!context.contains("assumed from this machine"), "{context}");
    file_evening(&known, "2026-12-19", "Known zone control.");
}

#[test]
#[ignore = "run in a child with its own laptop zone"]
fn zone_provenance_on_laptop() {
    let home = zone_home();
    let before = home.context(None);
    assert!(before.contains(
        "Sat 19 Dec 7:30pm, evening (America/Los_Angeles, Robin's time; assumed from this machine"
    ), "{before}");
    file_evening(&home, "2026-12-19", "Laptop evening control.");
    home.tool_with_trust(
        "set_time_zone",
        &json!({
            "friend_id": "friend-robin", "time_zone": "America/Los_Angeles", "source": "person"
        }),
        Trust::Family,
    );
    let after = home.context(None);
    assert!(
        after.contains("Sat 19 Dec 7:30pm, evening (America/Los_Angeles, Robin's time)"),
        "{after}"
    );
    assert!(!after.contains("assumed from this machine"), "{after}");
    file_evening(&home, "2026-12-19", "Laptop recorded zone control.");
}

fn day_and(day: &str, line: &str) -> (String, String) {
    (day.into(), line.into())
}

#[test]
fn an_evening_line_belongs_to_that_evening() {
    let home = Home::new("America/Los_Angeles", TUESDAY_EVENING);
    write(
        &home.root,
        "desk/_record/diary/2026-05-01.md",
        "The dentist is on 10 June.\n",
    );
    let line = "Pip's exam is tomorrow.";
    home.notes("2026-06-09", line);
    assert_eq!(home.diary("2026-06-10"), None);

    // "Tomorrow" in it is Wednesday, and so is the "tomorrow" somebody asks about that evening.
    let on = |query: &str| home.finds(&json!({"query": query, "also": ["x"]}));
    assert!(on("10 June").contains(&day_and("2026-06-09", line)));
    let asked = on("what is on tomorrow");
    let dentist = day_and("2026-05-01", "The dentist is on 10 June.");
    assert!(asked.contains(&dentist), "{asked:?}");

    // Days in filters are the same days, and so is the day the other search shows.
    let between = |since: &str, until: &str| {
        home.finds(&json!({"query": "exam", "since": since, "until": until}))
    };
    assert_eq!(between("2026-06-09", "2026-06-09").len(), 1);
    assert!(between("2026-06-10", "2026-06-10").is_empty());
    let found = home.tool("desk_search", &json!({"query": "exam"}));
    assert_eq!(found["matches"][0]["date"], "2026-06-09", "{found}");
}

#[test]
fn a_note_carries_the_day_it_was_written() {
    let home = Home::new("America/Los_Angeles", TUESDAY_EVENING);
    let note = json!({"friend": "robin", "text": "Robin plays the oboe."});
    home.tool("friend_note_write", &note);
    let line = day_and("2026-06-09", "- 2026-06-09: Robin plays the oboe.");
    let oboe = json!({"query": "oboe"});
    assert!(home.finds(&oboe).contains(&line), "{:?}", home.finds(&oboe));
    // A day written in the note is that day, wherever its owner is now.
    home.moves_to("Pacific/Auckland");
    assert!(home.finds(&oboe).contains(&line), "{:?}", home.finds(&oboe));
}

/// In Tokyo a note says Wednesday; so does one from when a note was dated by the UTC day. Both were
/// written while Los Angeles had Tuesday.
#[test]
fn a_note_keeps_its_day_when_its_owner_flies_west() {
    let file = "desk/_record/notes/friend-robin.md";
    let line = "- 2026-06-10: Robin's oboe exam is tomorrow.";
    for old in [false, true] {
        let home = Home::new("Asia/Tokyo", TUESDAY_EVENING);
        if old {
            write(&home.root, file, &format!("{line}\n"));
        } else {
            let note = json!({"friend": "robin", "text": "Robin's oboe exam is tomorrow."});
            home.tool("friend_note_write", &note);
        }
        home.saved_now(file);
        home.moves_to("America/Los_Angeles");
        for later in [false, true] {
            if later {
                home.clock.advance(48 * HOUR);
                let note = json!({"friend": "robin", "text": "Robin likes figs."});
                home.tool("friend_note_write", &note);
                home.saved_now(file);
            }
            let on = |day: &str| {
                let within =
                    json!({"query": "oboe", "kinds": ["notes"], "since": day, "until": day});
                home.finds(&within).contains(&day_and("2026-06-10", line))
            };
            assert!(!on("2026-06-09") && on("2026-06-10"), "{old} {later}");
            let exam = home.finds(&json!({"query": "11 June", "also": ["x"], "kinds": ["notes"]}));
            assert!(exam.contains(&day_and("2026-06-10", line)), "{exam:?}");
            let found = home.tool("desk_search", &json!({"query": "oboe"}));
            assert_eq!(found["matches"][0]["date"], "2026-06-10", "{found}");
        }
    }
}

/// A record that has only a day, and an impression confirmed at a time, are the owner's days too.
#[test]
fn what_is_kept_about_somebody_goes_by_the_owners_days() {
    for (zone, confirmed) in [
        ("America/Los_Angeles", "2026-06-09"),
        ("Asia/Tokyo", "2026-06-10"),
        ("Pacific/Auckland", "2026-06-10"),
        ("Pacific/Kiritimati", "2026-06-10"),
    ] {
        let home = Home::new(zone, TUESDAY_EVENING);
        let odile = json!({"id": "friend-odile", "name": "Odile", "updatedAt": "2026-06-03"});
        write(&home.root, "friends/friend-odile.json", &odile.to_string());
        let mut name = sha256("person:friend-odile");
        name.truncate(32);
        let at = "2026-06-10T01:00:00Z";
        let kept = json!([{"kind": "works_on", "text": "a harp", "lastConfirmedAt": at}]);
        let file = format!("friends/_impressions/{name}.json");
        write(&home.root, &file, &kept.to_string());
        let day = "2026-06-03";
        let within = json!({"query": "harp", "since": day, "until": day});
        let found = home.tool("recall_memory", &within);
        let hit = &found["hits"][0];
        assert_eq!(hit["when"], day, "{zone}: {found}");
        let snippet = hit["snippet"].as_str().unwrap();
        assert!(
            snippet.contains(&format!("as of {confirmed}")),
            "{zone}: {snippet}"
        );
    }
}

/// Written an hour apart, first in Tokyo on Wednesday and then in Los Angeles on Tuesday.
#[test]
fn the_last_thing_written_comes_first_in_both_searches() {
    let home = Home::new("Asia/Tokyo", TUESDAY_EVENING);
    for (id, name) in [("sam", "Sam"), ("odile", "Odile")] {
        let friend = json!({"id": format!("friend-{id}"), "name": name}).to_string();
        write(&home.root, &format!("friends/friend-{id}.json"), &friend);
    }
    let notes = |id: &str, text: &str| {
        home.tool("friend_note_write", &json!({"friend": id, "text": text}));
        home.saved_now(&format!("desk/_record/notes/friend-{id}.md"));
    };
    notes("odile", "Odile plays the lute.");
    home.clock.advance(HOUR);
    home.moves_to("America/Los_Angeles");
    notes("sam", "Sam mends a lute.");
    let sam = "- 2026-06-09: Sam mends a lute.";
    let odile = "- 2026-06-10: Odile plays the lute.";
    let found = home.tool(
        "recall_memory",
        &json!({"query": "lute", "kinds": ["notes"]}),
    );
    let hits = found["hits"].as_array().unwrap();
    let shown: Vec<_> = hits.iter().map(|hit| &hit["snippet"]).collect();
    assert_eq!(shown, [sam, odile], "{found}");
    assert!(
        hits.iter().all(|hit| hit["newer_entry"].is_null()),
        "{found}"
    );
    let found = home.tool("desk_search", &json!({"query": "lute"}));
    let shown = [0, 1].map(|at| found["matches"][at]["snippet"].as_str().unwrap());
    assert_eq!(shown, [sam, odile], "{found}");
}

/// A note about tomorrow was still written today.
#[test]
fn a_note_that_starts_with_tomorrows_date_is_todays() {
    let home = Home::new("America/Los_Angeles", TUESDAY_EVENING + 21 * HOUR);
    let note = json!({"friend": "robin", "text": "2026-06-11: Robin's recital"});
    home.tool("friend_note_write", &note);
    home.saved_now("desk/_record/notes/friend-robin.md");
    let search = json!({"query": "recital", "kinds": ["notes"], "until": "2026-06-10"});
    let line = "- 2026-06-10: 2026-06-11: Robin's recital";
    assert_eq!(home.finds(&search), [day_and("2026-06-10", line)]);
}

/// Yesterday's diary, brought in by a sync at 4am, isn't news.
#[test]
fn a_day_that_is_synced_later_is_still_older() {
    let home = Home::new("America/Los_Angeles", TUESDAY_EVENING + 9 * HOUR);
    home.notes("2026-06-10", "The boiler hums again.");
    home.clock.advance(HOUR);
    let yesterday = "desk/_record/diary/2026-06-09.md";
    write(&home.root, yesterday, "The boiler is silent.\n");
    home.saved_now(yesterday);
    let found = home.tool(
        "recall_memory",
        &json!({"query": "boiler", "kinds": ["diary"]}),
    );
    let hits = &found["hits"];
    assert_eq!(hits[0]["when"], "2026-06-10", "{found}");
    assert_eq!(hits[1]["newer_entry"], "2026-06-10", "{found}");
}

fn sha256(text: &str) -> String {
    use sha2::{Digest, Sha256};
    let hash = Sha256::digest(text.as_bytes());
    hash.iter().map(|b| format!("{b:02x}")).collect()
}

#[test]
fn an_early_line_east_of_utc_belongs_to_that_morning() {
    // Wednesday 7am in Tokyo and 10am in Auckland, where UTC still has Tuesday.
    for zone in ["Asia/Tokyo", "Pacific/Auckland"] {
        let home = Home::new(zone, TUESDAY_EVENING - 3 * HOUR);
        home.notes("2026-06-10", "Fed the hens.");
        assert_eq!(home.diary("2026-06-09"), None);
        let found = home.finds(&json!({"query": "hens"}));
        assert_eq!(found, [day_and("2026-06-10", "Fed the hens.")]);
        // Copied to another machine, a file is dated by its name.
        let copied = "desk/_record/diary/2026-06-03.md";
        write(&home.root, copied, "Counted the hens.\n");
        let found = home.finds(&json!({"query": "counted hens"}));
        assert_eq!(found[0], day_and("2026-06-03", "Counted the hens."));
    }
}

#[test]
fn what_was_filed_under_the_utc_day_stays_there_and_is_found() {
    let home = Home::new("America/Los_Angeles", TUESDAY_EVENING);
    let old = "- Lent Odile the ladder.\n";
    let file = "desk/_record/diary/2026-06-10.md";
    write(&home.root, file, old);
    home.saved_now(file);
    home.clock.advance(HOUR);
    home.notes("2026-06-09", "Odile rang.");
    assert_eq!(home.diary("2026-06-10").as_deref(), Some(old));
    // The last thing written comes first, though its day is the earlier one.
    let lent = day_and("2026-06-10", "- Lent Odile the ladder.");
    let rang = day_and("2026-06-09", "Odile rang.");
    let found = home.finds(&json!({"query": "Odile", "kinds": ["diary"]}));
    assert_eq!(found, [rang.clone(), lent]);
    let first = home.finds(&json!({"query": "Odile", "kinds": ["diary"], "limit": 1}));
    assert_eq!(first, [rang]);
    // Wednesday's own lines go after it, in the same file.
    home.clock.advance(12 * HOUR);
    home.notes("2026-06-10", "Odile brought it back.");
    assert!(home.diary("2026-06-10").unwrap().starts_with(old));
}

#[test]
fn an_owner_who_travels_leaves_every_day_where_it_was() {
    // Wednesday morning in Tokyo, Tuesday evening in Los Angeles, then Wednesday there.
    let home = Home::new("Asia/Tokyo", TUESDAY_EVENING);
    home.notes("2026-06-10", "Packed the kite in Tokyo.");
    home.clock.advance(HOUR);
    home.moves_to("America/Los_Angeles");
    home.notes("2026-06-09", "Landed with the kite.");
    let landed = home.tool(
        "recall_memory",
        &json!({"query": "kite", "kinds": ["diary"]}),
    );
    let hits = landed["hits"].as_array().unwrap();
    assert_eq!(hits[0]["snippet"], "Landed with the kite.", "{landed}");
    assert!(
        hits.iter().all(|hit| hit["newer_entry"].is_null()),
        "{landed}"
    );
    home.clock.advance(14 * HOUR);
    home.notes("2026-06-10", "Flew the kite.");
    let wednesday = home.diary("2026-06-10").unwrap();
    let at = |line: &str| wednesday.find(line).unwrap();
    assert!(at("Packed the kite in Tokyo.") < at("Flew the kite."));

    let days = |home: &Home| {
        let found = home.finds(&json!({"query": "kite"}));
        let mut days: Vec<_> = found
            .into_iter()
            .filter(|(_, s)| s.contains("kite"))
            .collect();
        days.sort();
        days
    };
    let there = days(&home);
    assert_eq!(there.len(), 3, "{there:?}");
    assert_eq!(there[0], day_and("2026-06-09", "Landed with the kite."));
    assert!(there[1..].iter().all(|(day, _)| day == "2026-06-10"));
    for zone in ["Pacific/Auckland", "Europe/London", "Asia/Tokyo"] {
        home.moves_to(zone);
        assert_eq!(days(&home), there, "{zone}");
    }
}
