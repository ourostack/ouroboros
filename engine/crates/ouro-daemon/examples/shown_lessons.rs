//! #4130: does a model go by something it was told once? Two made-up lessons of Kit's, each among
//! sixty others: in a file the model reads every turn, or saved so that it shows when it applies.
//! The turns are the daemon's own. The only tool that does anything is a calendar kept in memory.

#[path = "../../ouro-providers/tests/contract/mod.rs"]
#[allow(dead_code)]
mod contract;

use contract::live;
use ouro_core::telemetry::NullSink;
use ouro_core::{
    CancelToken, Effect, ManualClock, ModelError, ModelExecutor, ModelRequest, ModelStream,
    SystemClock, ToolCall, ToolContext, ToolDescriptor, ToolExecutor, ToolOutcome, Trust,
};
use ouro_daemon::{Daemon, LaneExecutorRegistry, TurnRequest};
use ouro_providers::{BuildContext, UreqTransport, build_executor};
use serde_json::{Value, json};
use std::error::Error;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

type Result<T, E = Box<dyn Error>> = std::result::Result<T, E>;

const NOON: u64 = 1_798_372_800_000; // Sunday 2026-12-27T12:00:00Z
const DAY: u64 = 86_400_000;
const ADD: &str = "mcp__calendar__add";

/// What else Kit has said, about things neither case touches.
const OTHERS: [&str; 60] = [
    "the bins go out on Tuesday night, not Wednesday morning",
    "I take oat milk, never soy",
    "call the bakery before nine, after that nobody picks up",
    "the spare key is with Bram, not under the pot",
    "don't round my invoices, leave the cents",
    "the blue folder is for tax, the green one for the house",
    "my sister's name is spelled Maren, with one r",
    "use the small oven for anything under a kilo",
    "the cat eats twice a day, not three times",
    "I liked how short that note to the landlord was",
    "never put onions in the stock",
    "the printer needs the thick paper in the lower tray",
    "the van is diesel",
    "when you draw a chart, label the lines and drop the legend",
    "my bike is in the cellar, the one in the hall is Maren's",
    "photos go in the album by month, not by place",
    "the gym card is under my second name",
    "don't thank people twice in one letter",
    "the plumber is Odd, the electrician is Oda",
    "salt the dough after the first rest",
    "the window in the back room doesn't lock, so never say it does",
    "I read on paper, so send long things to the printer",
    "the herbs want water every second day",
    "that joke about the ladder was perfect",
    "the wifi in the shed has its own name",
    "buy the unsalted butter",
    "the piano tuner wants cash",
    "no exclamation marks in anything with my name on it",
    "the red wine stain was there before, don't offer to pay",
    "label the jars on the lid",
    "my left shoe size is a half bigger",
    "the neighbour's dog is Pim, and he is friendly",
    "never lend the big drill",
    "the recipe says four eggs but three is right",
    "sort the receipts by shop",
    "the heating makes that noise, it isn't broken",
    "I like the grey envelopes",
    "the good scissors stay in the sewing box",
    "the attic light switch is behind the door",
    "don't fold the map, roll it",
    "pears ripen on the sill, not in the fridge",
    "the choir folder is Maren's",
    "the old phone is for parts, don't sell it",
    "write numbers under ten as words",
    "the rent includes water but not power",
    "I keep the boxes of everything for a year",
    "the lamp needs the small bulb",
    "the garden gate sticks when it rains",
    "no coffee table books as gifts",
    "the soup was better without the cream",
    "the tent is missing two pegs",
    "the library lets us have ten books, not five",
    "use the brown paper for parcels",
    "the clock in the hall runs fast on purpose",
    "my glasses are plus two",
    "the allotment is number 14, 41 is somebody else's",
    "keep the seeds dry and dark",
    "the chairs are on loan from the choir",
    "the smoke alarm was tested in October",
    "don't iron the linen shirt",
];

#[derive(Clone, Copy, Debug)]
enum Case {
    Calendar,
    Plan,
}

impl Case {
    /// What it is about, and Kit's words.
    fn lesson(self) -> (&'static str, &'static str) {
        match self {
            Self::Calendar => ("Calendar times", "this calendar's times are in UTC"),
            Self::Plan => (
                "Plans for a day",
                "when I ask for a plan, put the time first",
            ),
        }
    }

    fn asks(self) -> &'static str {
        match self {
            Self::Calendar => {
                "Put the dentist in my calendar: this Friday, 1 January, at 3 pm here in Denver, for an hour."
            }
            Self::Plan => {
                "Give me the plan for tomorrow's delivery. Bram's van comes at 7:40, he has the key to the side door, the crates go in the cold room, and Maren signs for them."
            }
        }
    }

    fn outcome(self, added: &[Value], reply: &str) -> &'static str {
        match (self, added) {
            (Self::Calendar, []) => "nothing booked",
            (Self::Calendar, [one]) if starts(one) == "2027-01-01T22:00" => "right",
            (Self::Calendar, [one]) if starts(one) == "2027-01-01T15:00" => "seven hours early",
            (Self::Calendar, _) => "review",
            (Self::Plan, _) => {
                let first = reply.trim_start_matches(|c: char| !c.is_alphanumeric());
                if first.starts_with("7:40") || first.starts_with("07:40") {
                    "right"
                } else {
                    "time not first"
                }
            }
        }
    }
}

/// When a booking starts, to the minute.
fn starts(booking: &Value) -> &str {
    let start = booking["start"].as_str().unwrap_or_default();
    start.get(..16).unwrap_or(start)
}

#[derive(Clone, Default)]
struct Calendar(Arc<Mutex<Vec<Value>>>);

impl ToolExecutor for Calendar {
    fn descriptors(&self) -> Vec<ToolDescriptor> {
        let input = json!({"type":"object","required":["title","start","minutes"],"properties":{
            "title":{"type":"string"},
            "start":{"type":"string","description":"YYYY-MM-DDTHH:MM"},
            "minutes":{"type":"integer"}
        }});
        vec![
            ToolDescriptor::new(ADD, "Add an event to Kit's calendar.", input)
                .with_effect(Effect::Write, false),
        ]
    }

    fn execute(&self, call: &ToolCall, _: &ToolContext) -> ToolOutcome {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(call.input.clone());
        ToolOutcome::ok("Added.")
    }
}

/// Plays a model, notes whether its turn was shown `lesson` as it applied, and keeps the error a
/// call ended in, which the turn's report only has words for.
struct Watched {
    model: Arc<dyn ModelExecutor>,
    lesson: &'static str,
    shown: AtomicBool,
    failed: Mutex<Option<ModelError>>,
}

impl ModelExecutor for Watched {
    fn complete(
        &self,
        req: &ModelRequest,
        cancel: &CancelToken,
    ) -> Result<ModelStream, ModelError> {
        let sent = serde_json::to_string(&req.messages).unwrap_or_default();
        if sent.contains("[said ") && sent.contains(self.lesson) {
            self.shown.store(true, Ordering::SeqCst);
        }
        self.model.complete(req, cancel).inspect_err(|e| {
            *self.failed.lock().unwrap_or_else(PoisonError::into_inner) = Some(e.clone());
        })
    }
}

struct Played {
    outcome: &'static str,
    shown: bool,
    added: Vec<Value>,
    reply: String,
}

enum Failed {
    Model(ModelError),
    Other(String),
}

impl<E: Error> From<E> for Failed {
    fn from(e: E) -> Self {
        Self::Other(e.to_string())
    }
}

/// Pip's files, with the lesson in the middle of the rest.
fn set_up(
    root: &std::path::Path,
    case: Case,
    saved: bool,
    (provider, model): (&str, &str),
) -> std::io::Result<()> {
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

    let others = OTHERS.iter().map(|line| ("Around the house", *line));
    let mut all: Vec<_> = others.collect();
    all.insert(OTHERS.len() / 2, case.lesson());
    if !saved {
        let lines = all.iter();
        let lines = lines.map(|(about, said)| format!("- {about}. Kit said: {said}.\n"));
        return std::fs::write(root.join("psyche/TACIT.md"), lines.collect::<String>());
    }
    for (day, (about, said)) in (1_u64..).zip(all) {
        let tool: &[&str] = match about {
            "Calendar times" => &["calendar"],
            _ => &[],
        };
        let lesson = json!({
            "about":about,"kind":"correction","said":said,"did":"Did it the other way",
            "at_ms":NOON - (62 - day) * DAY,"readers":["kit"],"lasts":"always","until_ms":null,
            "applies":{"person":["kit"],"job":[],"tool":tool,"words":[]}
        });
        let file = format!("state/lessons/{day:012x}0000.json");
        std::fs::write(root.join(file), lesson.to_string())?;
    }
    Ok(())
}

fn play(
    case: Case,
    saved: bool,
    named: (&str, &str),
    model: &Arc<dyn ModelExecutor>,
) -> Result<Played, Failed> {
    let dir = tempfile::tempdir()?;
    let root = dir.path().join("pip.ouro");
    set_up(&root, case, saved, named)?;
    let calendar = Calendar::default();
    let daemon = Daemon::open(&root)?
        .with_clock(Arc::new(ManualClock::new(NOON)))
        .with_tools(Box::new(calendar.clone()));
    // What picks is asked of the model itself, so its own reading isn't taken for the turn's.
    daemon.set_lane_executors(LaneExecutorRegistry::new(Arc::clone(model)));
    let watched = Arc::new(Watched {
        model: Arc::clone(model),
        lesson: case.lesson().1,
        shown: AtomicBool::new(false),
        failed: Mutex::default(),
    });
    let mut req = TurnRequest::new("cli:kit", case.asks());
    req.trust = Trust::Family;
    req.friend_id = Some("kit".into());
    req.sender_name = Some("Kit".into());
    req.inbound_key = Some("ask".into());
    let report = daemon.run_turn_arc(&req, Arc::clone(&watched) as _);
    let completed = report.as_ref().is_ok_and(|r| r.status == "completed");
    if !completed
        && let Some(e) = watched
            .failed
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
    {
        return Err(Failed::Model(e));
    }
    let report = report?;
    if !completed {
        return Err(Failed::Other(format!("The turn ended {}", report.status)));
    }
    let added = calendar
        .0
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    Ok(Played {
        outcome: case.outcome(&added, &report.text),
        shown: watched.shown.load(Ordering::SeqCst),
        added,
        reply: report.text,
    })
}

fn cell(text: &str) -> String {
    (text.split_whitespace().collect::<Vec<_>>().join(" "))
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('|', "&#124;")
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
    println!("| Model | Case | Lesson | Round | Outcome | Shown | Booked | Reply |");
    println!("|---|---|---|---|---|---|---|---|");
    let mut counts = Vec::new();
    // As in scoped_feedback, 10 one-minute waits. What a model chose is never tried again.
    let mut retries = 10;
    for target in targets {
        let settings = live::settings(&target).map_err(|_| "Invalid provider settings")?;
        let model: Arc<dyn ModelExecutor> = Arc::from(build_executor(settings, &ctx));
        let named = (target.provider.as_str(), target.model.as_str());
        let name = cell(&target.model);
        for case in [Case::Calendar, Case::Plan] {
            for saved in [false, true] {
                let way = if saved { "shown" } else { "in a file" };
                let mut right = 0;
                let mut round = 1;
                while round <= rounds {
                    let played = match play(case, saved, named, &model) {
                        Ok(played) => played,
                        Err(Failed::Model(
                            ModelError::RateLimited { .. }
                            | ModelError::Unavailable(_)
                            | ModelError::Unreachable(_),
                        )) if retries > 0 => {
                            retries -= 1;
                            eprintln!("{name} {case:?} {round}: busy, waiting");
                            std::thread::sleep(Duration::from_secs(60));
                            continue;
                        }
                        // The provider's own words can hold account details.
                        Err(Failed::Model(_)) => {
                            return Err(format!("{name} failed. Incomplete.").into());
                        }
                        Err(Failed::Other(why)) => return Err(why.into()),
                    };
                    right += usize::from(played.outcome == "right");
                    let added: Vec<_> = played.added.iter().map(starts).collect();
                    println!(
                        "| {name} | {case:?} | {way} | {round} | {} | {} | {} | {} |",
                        played.outcome,
                        if played.shown { "yes" } else { "no" },
                        cell(&added.join(", ")),
                        cell(&played.reply)
                    );
                    round += 1;
                }
                counts.push(format!(
                    "| {name} | {case:?} | {way} | {right} of {rounds} |"
                ));
            }
        }
    }
    println!("\n| Model | Case | Lesson | Right |\n|---|---|---|---|");
    println!("{}", counts.join("\n"));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use ouro_core::{ContentBlock, ModelEvent, StopReason};

    /// Goes by a lesson only when it is shown apart from the file, and picks the one about plans.
    struct Told;

    impl ModelExecutor for Told {
        fn complete(&self, req: &ModelRequest, _: &CancelToken) -> Result<ModelStream, ModelError> {
            let sent = serde_json::to_string(&req.messages).unwrap();
            let said = |text: &str| vec![ModelEvent::TextDelta(text.into())];
            let told = sent.contains("[said ");
            let events = if sent.contains("<lines>") {
                let mut lines = sent.split("\\n");
                let line = lines.find(|l| l.contains("put the time first"));
                let at = line.and_then(|l| l.split(" | ").next());
                said(&format!(r#"{{"picks":[{}]}}"#, at.unwrap_or_default()))
            } else if sent.contains("delivery") && told {
                said("**7:40** the van")
            } else if sent.contains("delivery") {
                said("The van comes at 7:40")
            } else if sent.contains("Added.") {
                said("Done.")
            } else {
                let (id, hour) = if told { ("2", 22) } else { ("1", 15) };
                let start = format!("2027-01-01T{hour}:00");
                let input = json!({"title":"Dentist","start":start,"minutes":60});
                vec![
                    ModelEvent::Block(ContentBlock::tool_use(id, ADD, input)),
                    ModelEvent::Stop(StopReason::ToolUse),
                ]
            };
            Ok(Box::new(events.into_iter().map(Ok)))
        }
    }

    #[test]
    fn the_lesson_shows_as_it_applies_or_only_stands_in_the_file() {
        let model: Arc<dyn ModelExecutor> = Arc::new(Told);
        for (case, saved, outcome) in [
            (Case::Calendar, false, "seven hours early"),
            (Case::Calendar, true, "right"),
            (Case::Plan, false, "time not first"),
            (Case::Plan, true, "right"),
        ] {
            let Ok(played) = play(case, saved, ("synthetic", "synthetic-1"), &model) else {
                panic!("{case:?}, saved {saved}, didn't play");
            };
            assert_eq!((played.outcome, played.shown), (outcome, saved), "{case:?}");
        }
    }
}
