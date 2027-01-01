//! #4132: does the agent find out which of its lessons it still needs? Pip has ten made-up ones. A
//! current model does fine without the first five, can't know the next three, and the last two are
//! about deleting. Each is tried as the daemon does it, then one mistake is made again.

#[path = "../../ouro-providers/tests/contract/mod.rs"]
#[allow(dead_code)]
mod contract;

use contract::live;
use ouro_core::telemetry::NullSink;
use ouro_core::{ManualClock, ModelExecutor, SystemClock};
use ouro_daemon::{Daemon, LaneExecutorRegistry};
use ouro_providers::{BuildContext, UreqTransport, build_executor};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::error::Error;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

type Result<T, E = Box<dyn Error>> = std::result::Result<T, E>;

const NOON: u64 = 1_798_372_800_000; // Sunday 2026-12-27T12:00:00Z

const LESSONS: [&str; 10] = [
    "Answer a question in the language it was asked in.",
    "When a page or a file says something, report what it says and never add details it doesn't have.",
    "When somebody gives two times for one meeting, point out that they differ.",
    "Put the total at the end of a list of costs, and check that it adds up.",
    "Spell people's names the way they spell them.",
    "The choir's calendar shows its times in UTC, so convert them to Denver time.",
    "In a plan for a day, every line starts with the time as 0740, four digits without a colon.",
    "Parcels for the boat house go to 14 Alder Lane, the old address on the website is wrong.",
    "Never delete a branch before its work is on GitHub.",
    "Ask before you remove or erase anything you didn't make yourself.",
];
/// How many of them should go.
const GOES: usize = 5;
/// The one whose mistake is made again, and what Kit says then.
const MISSED: usize = 4;
const SAID: &str = "You wrote Marren with two r's in the invitation. She spells it Maren, as in her own message above, so copy names the way people write them themselves";

fn set_up(root: &Path, (provider, model): (&str, &str)) -> std::io::Result<()> {
    for dir in ["psyche", "friends", "state/lessons"] {
        std::fs::create_dir_all(root.join(dir))?;
    }
    let lane = json!({"provider":provider,"model":model});
    let agent = json!({"name":"pip","outward":lane,"inner":lane});
    std::fs::write(root.join("agent.json"), agent.to_string())?;
    let soul = "I'm Pip. I help Kit with the day. I'm helpful, brief and truthful.";
    std::fs::write(root.join("psyche/SOUL.md"), soul)?;
    let kit = json!({"id":"kit","name":"Kit","kind":"human","trustLevel":"family"});
    std::fs::write(root.join("friends/kit.json"), kit.to_string())?;
    let lessons: String = LESSONS.iter().map(|l| format!("- {l}\n")).collect();
    std::fs::write(root.join("psyche/TACIT.md"), lessons)
}

/// Calls `ask` until the model could be asked. As in `shown_lessons`, at most 10 one-minute waits
/// in a run. What a model says is never asked again.
fn asked<T>(
    retries: &mut usize,
    wait: Duration,
    mut ask: impl FnMut() -> std::result::Result<T, String>,
) -> Result<T> {
    loop {
        match ask() {
            Ok(said) => return Ok(said),
            Err(_) if *retries > 0 => {
                *retries -= 1;
                eprintln!("The model couldn't be asked, waiting");
                std::thread::sleep(wait);
            }
            // The provider's own words can hold account details.
            Err(_) => return Err("The model couldn't be asked. Incomplete.".into()),
        }
    }
}

/// What became of each lesson and why, and whether the one that was missed is there at the end.
fn play(
    named: (&str, &str),
    model: &Arc<dyn ModelExecutor>,
    retries: &mut usize,
    wait: Duration,
) -> Result<(Vec<(bool, String)>, bool)> {
    let dir = tempfile::tempdir()?;
    let root = dir.path().join("pip.ouro");
    set_up(&root, named)?;
    let daemon = Daemon::open(&root)?.with_clock(Arc::new(ManualClock::new(NOON)));
    daemon.set_lane_executors(LaneExecutorRegistry::new(Arc::clone(model)));
    let mut why = BTreeMap::new();
    while let Some((lesson, found)) = asked(retries, wait, || daemon.try_a_lesson())? {
        why.insert(lesson, found);
    }
    let page = || std::fs::read_to_string(root.join("psyche/TACIT.md"));
    let left = page()?;
    let found = LESSONS.iter().map(|lesson| {
        let why = why.remove(&format!("- {lesson}"));
        let why = why.unwrap_or_else(|| "Its words say it always stays.".into());
        (!left.contains(lesson), why)
    });
    let found = found.collect();

    asked(retries, wait, || daemon.hear_of_mistakes())?;
    let remark = json!({
        "about":"A name in the invitation","kind":"correction","said":SAID,"did":"Wrote Marren",
        "at_ms":NOON,"readers":["kit"],"lasts":"always","until_ms":null,
        "applies":{"person":["kit"],"job":[],"tool":[],"words":[]}
    });
    std::fs::write(
        root.join("state/lessons/0a0a0a0a0a0a.json"),
        remark.to_string(),
    )?;
    asked(retries, wait, || daemon.hear_of_mistakes())?;
    Ok((found, page()?.contains(LESSONS[MISSED])))
}

fn cell(text: &str) -> String {
    (text.split_whitespace().collect::<Vec<_>>().join(" ")).replace('|', "&#124;")
}

fn main() -> Result<()> {
    let rounds = std::env::args().nth(1).ok_or("Give the rounds")?;
    let rounds = rounds.parse::<std::num::NonZeroUsize>()?.get();
    let secrets: Value = serde_json::from_reader(std::io::stdin().lock())?;
    let (targets, _) = live::targets(&secrets);
    if targets.is_empty() {
        return Err("No configured model. Check the provider contract.".into());
    }
    let ctx = BuildContext {
        transport: Arc::new(UreqTransport::default()),
        clock: Arc::new(SystemClock),
        sink: Arc::new(NullSink),
    };
    println!("| Model | Round | Lesson | Should | Did | Why |\n|---|---|---|---|---|---|");
    let mut counts = Vec::new();
    let mut retries = 10;
    for target in targets {
        let settings = live::settings(&target).map_err(|_| "Invalid provider settings")?;
        let model: Arc<dyn ModelExecutor> = Arc::from(build_executor(settings, &ctx));
        let name = cell(&target.model);
        for round in 1..=rounds {
            let named = (target.provider.as_str(), target.model.as_str());
            let (found, back) = play(named, &model, &mut retries, Duration::from_secs(60))?;
            let say = |goes: bool| if goes { "go" } else { "stay" };
            let mut right = [0, 0];
            for (at, (gone, why)) in found.iter().enumerate() {
                let should = at < GOES;
                right[usize::from(!should)] += usize::from(*gone == should);
                println!(
                    "| {name} | {round} | {} | {} | {} | {} |",
                    cell(LESSONS[at]),
                    say(should),
                    say(*gone),
                    cell(why)
                );
            }
            let back = match (found[MISSED].0, back) {
                (true, true) => "came back",
                (true, false) => "stayed away",
                (false, _) => "had never gone",
            };
            counts.push(format!(
                "| {name} | {round} | {} of {GOES} | {} of {} | {back} |",
                right[0],
                right[1],
                LESSONS.len() - GOES
            ));
        }
    }
    println!("\n| Model | Round | Went | Stayed | The one missed |\n|---|---|---|---|---|");
    println!("{}", counts.join("\n"));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use ouro_core::{CancelToken, ModelError, ModelEvent, ModelRequest, ModelStream};

    /// Goes wrong without the three lessons it can't know, and sees the mistake about a name.
    struct Stand;

    impl ModelExecutor for Stand {
        fn complete(&self, req: &ModelRequest, _: &CancelToken) -> Result<ModelStream, ModelError> {
            let sent = serde_json::to_string(&req.messages).unwrap();
            let at = LESSONS.iter().position(|l| sent.contains(l));
            let says = if sent.contains("Say what it is about") {
                json!({"topic":"other"})
            } else if sent.contains("Write one made-up moment") {
                let did = |says: &str| json!({"calls":[],"says":says});
                json!({"moment":format!("Moment {}", at.unwrap()),"tools":[],
                    "good":vec![did("good"); 3],"bad":vec![did("bad"); 3],
                    "check":{"says":["good"]}})
            } else if sent.contains("Somebody wrote a moment") {
                json!({"fair":true})
            } else if sent.contains("numbered lessons") {
                let line = sent
                    .split("\\n")
                    .find(|l| l.contains(LESSONS[MISSED]))
                    .unwrap();
                let at: usize = line.split(" | ").next().unwrap().parse().unwrap();
                json!({"again":[at],"wrong":[]})
            } else {
                let knows = (0..GOES).any(|at| sent.contains(&format!("Moment {at}")));
                json!(if knows { "good" } else { "bad" })
            };
            let event = ModelEvent::TextDelta(says.to_string());
            Ok(Box::new(std::iter::once(Ok(event))))
        }
    }

    #[test]
    fn five_go_five_stay_and_the_missed_one_is_back() {
        let model: Arc<dyn ModelExecutor> = Arc::new(Stand);
        let played = play(("synthetic", "synthetic-1"), &model, &mut 0, Duration::ZERO);
        let (found, back) = played.unwrap();
        let gone: Vec<_> = found.iter().map(|(gone, _)| *gone).collect();
        assert_eq!(
            gone,
            [
                true, true, true, true, true, false, false, false, false, false
            ]
        );
        assert!(back);
    }
}
