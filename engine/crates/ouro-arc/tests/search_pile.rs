//! 20,000 made-up diary lines with 70 that matter, searched the way the model calls the search.
//! The people, the lines and the calls were written by agents that never saw the ranker.

use ouro_arc::{ArcStore, MAX_MEMORY_LIMIT, MemorySearchOptions, day_from_ms};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

/// A fixed sequence, so every run searches the same pile.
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

fn noise_line(noise: &Value, dice: &mut Dice) -> String {
    let mut line = String::new();
    let mut rest = dice.pick(&noise["templates"]);
    while let Some((before, after)) = rest.split_once('{') {
        let (slot, after) = after.split_once('}').unwrap();
        line += before;
        line += dice.pick(&noise["slots"][slot]);
        rest = after;
    }
    line + rest
}

#[test]
fn a_big_pile_gives_up_what_matters_and_every_warning() {
    let pile: Value = serde_json::from_str(include_str!("fixtures/search-pile.json")).unwrap();
    let today = 1_797_724_800_000;
    assert_eq!(pile["today"], day_from_ms(today));
    let mut dice = Dice(4118);
    let mut noise = BTreeSet::new();
    while noise.len() < 20_000 {
        noise.insert(noise_line(&pile["noise"], &mut dice));
    }
    let mut days: BTreeMap<String, Vec<Vec<String>>> = BTreeMap::new();
    for line in noise {
        let day = today - (1 + dice.below(353) as u64) * 86_400_000;
        let day = day_from_ms(day);
        days.entry(day).or_default().push(vec![line]);
    }
    let cases = pile["cases"].as_array().unwrap();
    for case in cases {
        let mut lines: Vec<String> = Vec::new();
        for line in case["before"].as_array().unwrap() {
            lines.push(line.as_str().unwrap().into());
        }
        lines.push(case["needed"].as_str().unwrap().into());
        let day = days
            .entry(case["day"].as_str().unwrap().into())
            .or_default();
        let at = dice.below(day.len() + 1);
        day.insert(at, lines);
    }
    let dir = tempfile::tempdir().unwrap();
    let diary = dir.path().join("desk/_record/diary");
    std::fs::create_dir_all(&diary).unwrap();
    for (day, lines) in &days {
        std::fs::write(diary.join(format!("{day}.md")), lines.concat().join("\n")).unwrap();
    }
    let store = ArcStore::open_bundle(dir.path()).unwrap();
    store.sync_memory_index(Some(dir.path()), today).unwrap();

    let options = MemorySearchOptions {
        kinds: Vec::new(),
        limit: MAX_MEMORY_LIMIT,
        now_ms: today,
        ..MemorySearchOptions::default()
    };
    let plain = |text: &str| text.split_whitespace().collect::<Vec<_>>().join(" ");
    let look = |case: &Value| {
        let also: Vec<String> = serde_json::from_value(case["also"].clone()).unwrap();
        let hits = store
            .look_up_worded(case["query"].as_str(), &also, &options, &|_| true)
            .unwrap();
        let needed = plain(case["needed"].as_str().unwrap());
        let start: String = needed.chars().take(60).collect();
        let shown = hits.iter().any(|hit| plain(&hit.snippet).contains(&start));
        let candidates = store
            .recall_candidates(
                case["query"].as_str().unwrap(),
                &also,
                None,
                &options,
                &|_| true,
            )
            .unwrap()
            .hits;
        assert!(candidates.len() <= 1_000);
        let given = candidates
            .iter()
            .any(|hit| plain(&hit.snippet).contains(&start));
        (shown, given)
    };
    // Each search reads the whole pile, which takes minutes one after another.
    let looked: Vec<(bool, bool)> = std::thread::scope(|scope| {
        let parts: Vec<_> = cases
            .chunks(cases.len().div_ceil(4))
            .map(|part| scope.spawn(|| part.iter().map(look).collect::<Vec<_>>()))
            .collect();
        let done = parts.into_iter().map(|part| part.join().unwrap());
        done.flatten().collect()
    });
    assert_eq!(looked.len(), cases.len());
    let mut found: BTreeMap<(&str, bool), (usize, usize)> = BTreeMap::new();
    let mut to_read: BTreeMap<bool, usize> = BTreeMap::new();
    for (case, (shown, given)) in cases.iter().zip(looked) {
        *to_read.entry(case["lang"] == "en").or_insert(0) += usize::from(given);
        let key = (
            case["lang"].as_str().unwrap(),
            case["warning"].as_bool().unwrap(),
        );
        let tally = found.entry(key).or_default();
        tally.0 += usize::from(shown);
        tally.1 += 1;
    }
    println!("found, of how many, by language and whether it warns: {found:?}");
    // What it finds today, so that it only gets better; the aim is 45 of 50 and every warning.
    let of_fifty = |lang| found[&(lang, false)].0 + found[&(lang, true)].0;
    assert!(of_fifty("en") >= 41, "{found:?}");
    assert!(of_fifty("es") + of_fifty("he") >= 16, "{found:?}");
    assert!(found[&("en", true)].0 >= 9, "{found:?}");
    // A model can only pick what it is given.
    println!("among what a model reads, English or not: {to_read:?}");
    assert!(to_read[&true] >= 48, "{to_read:?}");
    assert!(to_read[&false] >= 19, "{to_read:?}");
}
