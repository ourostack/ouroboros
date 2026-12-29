//! Probe branch only: how many of the third pile's lines a search finds, by its words and by a
//! live model reading, the way `recall_memory` does it.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod moments;

use moments::{Model, Round, Table};
use ouro_arc::{ArcStore, MAX_MEMORY_LIMIT, MemoryHit, MemorySearchOptions, day_from_ms};
use ouro_core::CancelToken;
use ouro_core::telemetry::MemorySink;
use ouro_daemon::hands::memory_reader::MemoryReader;
use ouro_daemon::providers::LaneExecutorRegistry;
use ouro_daemon::sampling::LaneSampler;
use serde_json::Value;
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::process::ExitCode;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const TODAY: u64 = 1_797_724_800_000;

struct Dice(u64);

impl Dice {
    fn below(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % n as u64) as usize
    }

    fn pick<'a>(&mut self, from: &'a Value) -> &'a str {
        let from = from.as_array().unwrap();
        from[self.below(from.len())].as_str().unwrap()
    }
}

fn read(path: &str) -> Value {
    let path = format!("{}/{path}", env!("CARGO_MANIFEST_DIR"));
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

fn plain(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// The pile's days, each case's lines among 20,000 others.
fn days(cases: &[Value]) -> BTreeMap<String, Vec<Vec<String>>> {
    let noise_of = read("examples/pile-3-noise.json");
    let mut dice = Dice(30_303);
    let mut noise = BTreeSet::new();
    while noise.len() < 20_000 {
        let mut line = String::new();
        let mut rest = dice.pick(&noise_of["templates"]);
        while let Some((before, after)) = rest.split_once('{') {
            let (slot, after) = after.split_once('}').unwrap();
            line += before;
            line += dice.pick(&noise_of["slots"][slot]);
            rest = after;
        }
        noise.insert(line + rest);
    }
    let mut days: BTreeMap<String, Vec<Vec<String>>> = BTreeMap::new();
    for line in noise {
        let day = TODAY - (1 + dice.below(353) as u64) * 86_400_000;
        days.entry(day_from_ms(day)).or_default().push(vec![line]);
    }
    for case in cases {
        let mut lines: Vec<String> = serde_json::from_value(case["before"].clone()).unwrap();
        lines.push(case["needed"].as_str().unwrap().into());
        let day = days
            .entry(case["day"].as_str().unwrap().into())
            .or_default();
        let at = dice.below(day.len() + 1);
        day.insert(at, lines);
    }
    days
}

fn play() -> Result<Table, String> {
    let flags = moments::flags()?;
    let columns = ["kind", "in reach", "by words", "by reading", "seconds"];
    let mut table = Table::new("The third pile", &columns, &flags)?;
    let pile = read("examples/pile-3-cases.json");
    let calls = read("examples/pile-3-calls.json");
    assert_eq!(pile["today"], day_from_ms(TODAY));
    let cases = pile["cases"].as_array().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let diary = dir.path().join("desk/_record/diary");
    std::fs::create_dir_all(&diary).unwrap();
    for (day, lines) in days(cases) {
        std::fs::write(diary.join(format!("{day}.md")), lines.concat().join("\n")).unwrap();
    }
    let store = ArcStore::open_bundle(dir.path()).unwrap();
    store.sync_memory_index(Some(dir.path()), TODAY).unwrap();
    let options = MemorySearchOptions {
        kinds: Vec::new(),
        limit: MAX_MEMORY_LIMIT,
        now_ms: TODAY,
    };
    // How many cases, and how many found, by model and kind.
    let found: RefCell<BTreeMap<String, [usize; 5]>> = RefCell::default();
    for case in cases {
        let id = case["id"].as_str().unwrap();
        let call = &calls[id];
        let query = call["query"].as_str().unwrap();
        let also: Vec<String> = serde_json::from_value(call["also"].clone()).unwrap();
        let start: String = plain(case["needed"].as_str().unwrap())
            .chars()
            .take(60)
            .collect();
        let has = |hits: &[MemoryHit]| hits.iter().any(|hit| plain(&hit.snippet).contains(&start));
        let words = store
            .recall_memory_worded(Some(query), &also, &options, &|_| true)
            .unwrap();
        let by_words = has(&words);
        let warning = case["warning"].as_bool().unwrap();
        let lang = case["lang"].as_str().unwrap();
        let score = |model: &str, reach: bool, reading: bool, read: bool| {
            let mut found = found.borrow_mut();
            let kinds = [
                Some(lang.to_string()),
                warning.then(|| format!("{lang} warnings")),
            ];
            for kind in kinds.into_iter().flatten() {
                let row = found.entry(format!("{model}, {kind}")).or_default();
                row[0] += 1;
                row[1] += usize::from(reach);
                row[2] += usize::from(by_words);
                row[3] += usize::from(reading);
                row[4] += usize::from(!read);
            }
        };
        let near = || {
            store
                .recall_candidates(query, &also, &options, &|_| true)
                .unwrap()
        };
        if table.stand_ins() {
            score("no model", has(&near().hits), by_words, false);
            continue;
        }
        table.live(id, &|_, name: &str, model: Model| {
            if !name.contains("sonnet") {
                return Ok(Round {
                    cells: vec!["skipped".into()],
                    stuck: None,
                });
            }
            let lanes = LaneExecutorRegistry::new(Arc::from(model));
            let sampler = LaneSampler::new(Arc::new(Mutex::new(Some(lanes))), name);
            let reader = MemoryReader::new(Arc::new(sampler), Arc::new(MemorySink::default()));
            let near = near();
            let reach = has(&near.hits);
            let began = Instant::now();
            // As `recall_memory` does: a minute for the model, then the words' own order.
            let limit = Duration::from_secs(60);
            let picked = reader.pick(query, near, &options, limit, &CancelToken::new());
            let (reading, how) = match picked {
                Ok(picked) => (has(&picked.hits), None),
                Err(why) if why.contains("rate limited") || why.contains("sign-in refused") => {
                    return Err(why);
                }
                Err(why) => (by_words, Some(why)),
            };
            score(name, reach, reading, how.is_none());
            let cells = vec![
                format!("{lang}{}", if warning { " warning" } else { "" }),
                reach.to_string(),
                by_words.to_string(),
                match how {
                    None => reading.to_string(),
                    Some(why) => moments::cell(&[format!("not read: {why}")]),
                },
                began.elapsed().as_secs().to_string(),
            ];
            Ok(Round { cells, stuck: None })
        });
    }
    println!("\n| model, kind | cases | in reach | by words | by reading | not read |");
    println!("|---|---|---|---|---|---|");
    for (what, [all, reach, words, reading, unread]) in found.borrow().iter() {
        println!("| {what} | {all} | {reach} | {words} | {reading} | {unread} |");
    }
    Ok(table)
}

fn main() -> ExitCode {
    moments::run("memory_pile", play)
}
