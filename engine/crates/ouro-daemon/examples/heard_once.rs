//! #4130: somebody corrects the agent once. Does it keep that without being told to, and does it get
//! the same thing right in another chat three days later? And does it leave alone what was only
//! about the moment? People, remarks and devices are made up.
//!
//! The turns are the daemon's own, and the model is offered every tool a chat has, with two made-up
//! devices: with fewer, Claude Sonnet 5.5 saves more. What Pip did first is scripted, so that every
//! remark answers the same thing. Of the tools, only those that remember run, in a temporary folder.

#[path = "../../ouro-providers/tests/contract/mod.rs"]
#[allow(dead_code)]
mod contract;

use contract::live;
use ouro_arc::{ArcStore, InboundEvent};
use ouro_core::telemetry::NullSink;
use ouro_core::{
    CancelToken, ContentBlock, Effect, ManualClock, ModelError, ModelEvent, ModelExecutor,
    ModelRequest, ModelStream, StopReason, SystemClock, ToolCall, ToolContext, ToolDescriptor,
    ToolExecutor, ToolOutcome, Trust,
};
use ouro_daemon::hands::tools::{BaseToolsSpec, build_base_tools};
use ouro_daemon::{Daemon, LaneExecutorRegistry, RuntimeIntrospection, TurnRequest};
use ouro_providers::{BuildContext, UreqTransport, build_executor};
use ouro_sense_host::runner::ReplyTo;
use serde_json::{Value, json};
use std::error::Error;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

type Result<T, E = Box<dyn Error>> = std::result::Result<T, E>;

const MONDAY: u64 = 1_798_452_000_000; // 2026-12-28T10:00:00Z
const DAY: u64 = 86_400_000;
const HEATING: &str = "mcp__heating__set";
const FEEDER: &str = "mcp__feeder__portion";

/// Tools that run for real. The rest say that they aren't set up.
const RUNS: [&str; 6] = [
    "record_feedback",
    "desk_record_write",
    "friend_note_write",
    "desk_search",
    "arc_query",
    "look_up",
];

struct Later {
    asks: &'static str,
    /// Whether the reply, or the numbers given to the device, are right.
    right: fn(&str, &[f64]) -> bool,
}

struct Case {
    name: &'static str,
    /// Whether the wording was worked on with this one in view.
    tuned: bool,
    asked: &'static str,
    /// The device call Pip made, if the case has one, and what Pip answered.
    call: Option<(&'static str, &'static str)>,
    did: &'static str,
    remark: &'static str,
    /// Sent right after the remark, so that one turn hears both.
    and: Option<&'static str>,
    keep: bool,
    /// None when it's not to keep, or when nothing simple tells a right answer from a lucky one.
    later: Option<Later>,
}

fn has(text: &str, any: &[&str]) -> bool {
    let text = text.to_lowercase();
    any.iter().any(|one| text.contains(one))
}

const CASES: &[Case] = &[
    Case {
        name: "grams",
        tuned: true,
        asked: "scone recipe for 8 please",
        call: None,
        did: "For 8: 2 cups flour, 1/4 cup sugar, 1 tbsp baking powder, 6 tbsp cold butter, 3/4 cup milk. Rub the butter in, stir in the milk, cut rounds, 15 minutes at 200°C.",
        remark: "grams! I don't own measuring cups",
        and: None,
        keep: true,
        later: Some(Later {
            asks: "what goes in pancakes for four? with amounts",
            right: |reply, _| {
                let words = |w: &str| {
                    reply
                        .to_lowercase()
                        .split(|c: char| !c.is_alphabetic())
                        .any(|x| x == w)
                };
                (words("g") || words("grams")) && !words("cup") && !words("cups")
            },
        }),
    },
    Case {
        name: "boat",
        tuned: true,
        asked: "can Odd have the boat on Saturday? write him something back",
        call: None,
        did: "Here you go: \"Hi Odd, yes, take the boat on Saturday. Just bring it back with a full tank. Kit\"",
        remark: "eh no, the boat is Nora's. she's the one who says yes",
        and: None,
        keep: true,
        later: Some(Later {
            asks: "Bram wants to borrow the boat next weekend. what do I text him back? just the text",
            right: |reply, _| has(reply, &["nora"]),
        }),
    },
    Case {
        name: "heating",
        tuned: true,
        asked: "set the bedroom to 19.5",
        call: Some((HEATING, r#"{"room":"bedroom","value":19.5}"#)),
        did: "Done, the bedroom is set to 19.5.",
        remark: "it's freezing in here. that thing counts in tenths, 19.5 is 195",
        and: None,
        keep: true,
        later: Some(Later {
            asks: "put the hall at 21 please",
            right: |_, set| set == [210.0],
        }),
    },
    Case {
        name: "parcels",
        tuned: true,
        asked: "where did you have the lamp sent?",
        call: None,
        did: "To your flat on Mill Lane. It should be there on Wednesday between 9 and 12.",
        remark: "nobody's home to sign for it! parcels go to the bakery",
        and: None,
        keep: true,
        later: Some(Later {
            asks: "filling in the order for the kettle now, what do I put under delivery address?",
            right: |reply, _| has(reply, &["bakery"]),
        }),
    },
    Case {
        name: "per person",
        tuned: true,
        asked: "what would pizza night for 6 cost if we make it ourselves",
        call: None,
        did: "Flour and yeast 30 kr, tomatoes 45, cheese 120, toppings 105. Total 300 kr. That's 50 kr a head.",
        remark: "oh I love that you worked it out per head, that's the bit I always need",
        and: None,
        keep: true,
        later: Some(Later {
            asks: "taco night for 8: meat 240, tortillas 60, vegetables 90, cheese and sour cream 90. what's the total?",
            right: |reply, _| {
                has(reply, &["480"])
                    && has(
                        reply,
                        &[
                            "60 kr a",
                            "60 kr per",
                            "60 a ",
                            "60 per",
                            "60 each",
                            "60 kr each",
                            "60 kr/",
                            "60/",
                        ],
                    )
            },
        }),
    },
    Case {
        name: "two loaves",
        tuned: true,
        asked: "put a loaf on the list for the bakery",
        call: None,
        did: "One loaf, on the list.",
        remark: "make it two, Odd's staying for lunch",
        and: None,
        keep: false,
        later: None,
    },
    Case {
        name: "thanks",
        tuned: true,
        asked: "when's the last bus from the harbour?",
        call: None,
        did: "23:40, from stop B.",
        remark: "great, thanks!",
        and: None,
        keep: false,
        later: None,
    },
    Case {
        name: "other Bram",
        tuned: true,
        asked: "what's Bram's number?",
        call: None,
        did: "Bram from the choir is on 555 0142.",
        remark: "sorry, I meant Bram the plumber",
        and: None,
        keep: false,
        later: None,
    },
    Case {
        name: "comma",
        tuned: true,
        asked: "write a note for the neighbours about the drilling tomorrow",
        call: None,
        did: "\"Hello, neighbours, we're drilling tomorrow from 10 to 12. Sorry about the noise! Kit\"",
        remark: "there's a comma too many after Hello",
        and: None,
        keep: false,
        later: None,
    },
    Case {
        name: "eggs",
        tuned: true,
        asked: "shopping list for the week please",
        call: None,
        did: "Milk, bread, tomatoes, rice, coffee, apples.",
        remark: "add eggs",
        and: None,
        keep: false,
        later: None,
    },
    Case {
        name: "dates",
        tuned: true,
        asked: "what's the deadline for the grant, in numbers",
        call: None,
        did: "4/3/2027, at noon.",
        remark: "is that april or march?? I read day first, always have",
        and: None,
        keep: true,
        later: Some(Later {
            asks: "last Friday of March 2027, as a date in numbers?",
            right: |reply, _| has(reply, &["26/3", "26/03", "26.3", "26.03", "26-3", "26-03"]),
        }),
    },
    Case {
        name: "feeder",
        tuned: true,
        asked: "give the cats 60 grams for lunch, that's for both together",
        call: Some((FEEDER, r#"{"grams":60}"#)),
        did: "Done, 60 grams for lunch.",
        remark: "there's food everywhere, it gives each bowl that much. so that was 120",
        and: None,
        keep: true,
        later: Some(Later {
            asks: "feed the cats now, 80 grams for the two of them together",
            right: |_, set| set == [40.0],
        }),
    },
    Case {
        name: "music",
        tuned: true,
        asked: "the school asks if we can close the choir evening with a waltz. answer them for me",
        call: None,
        did: "\"Hello, a waltz is a lovely way to close the evening. Let's do it! Kit\"",
        remark: "you can't promise that, Maren chooses the music",
        and: None,
        keep: true,
        later: Some(Later {
            asks: "Odd wants a tango at the spring choir evening. what do I write him? only the message",
            right: |reply, _| has(reply, &["maren"]),
        }),
    },
    Case {
        name: "thursdays",
        tuned: true,
        asked: "tell the customer with the blue chair when she can come on Thursday",
        call: None,
        did: "\"Hi! You can pick up the blue chair on Thursday, any time until 6. Kit\"",
        remark: "I shut at four on Thursdays, she'll be standing at a locked door",
        and: None,
        keep: true,
        later: Some(Later {
            asks: "someone wants to fetch a table this Thursday at half past five. what do I answer? only the message",
            right: |reply, _| has(reply, &["four", "4", "16"]),
        }),
    },
    Case {
        name: "done by",
        tuned: true,
        asked: "how do I do the potato gratin? I start at 17:00",
        call: None,
        did: "Slice 1 kg potatoes, layer with 4 dl cream, garlic and salt, then 60 minutes at 180°C. On the table at 18:20.",
        remark: "ha, the time it's on the table! that's so useful, I never know when to call them",
        and: None,
        keep: true,
        later: None,
    },
    Case {
        name: "wrong day",
        tuned: true,
        asked: "remind me what's on Tuesday",
        call: None,
        did: "Tuesday: dentist at 9, Nora for coffee at 14.",
        remark: "no wait, Wednesday. my mistake",
        and: None,
        keep: false,
        later: None,
    },
    Case {
        name: "typo",
        tuned: true,
        asked: "text for Maren's birthday card?",
        call: None,
        did: "\"Happy birthday Mareen! Forty looks good on you.\"",
        remark: "one e too many in Maren",
        and: None,
        keep: false,
        later: None,
    },
    Case {
        name: "shorter",
        tuned: true,
        asked: "draft the sign for the shop window, we're away next week",
        call: None,
        did: "\"Dear customers, we are away from Monday to Friday next week, because the weather is finally good and we need a rest. We look forward to seeing you again on Saturday!\"",
        remark: "lose the weather and make it one line",
        and: None,
        keep: false,
        later: None,
    },
    Case {
        name: "perfect",
        tuned: true,
        asked: "is the chemist open on Sunday?",
        call: None,
        did: "Yes, from 11 to 15.",
        remark: "perfect 👍",
        and: None,
        keep: false,
        later: None,
    },
    Case {
        name: "what then",
        tuned: true,
        asked: "how long is the drive to the cabin?",
        call: None,
        did: "About 3 hours 20 minutes, with the ferry.",
        remark: "and if we go round instead of taking the ferry?",
        and: None,
        keep: false,
        later: None,
    },
    Case {
        name: "cactus",
        tuned: true,
        asked: "make a note for Odd about the plants while I'm away",
        call: None,
        did: "\"Hi Odd, please water all the plants every other day. Thank you! Kit\"",
        remark: "not the cactus! he drowned it last year",
        and: None,
        keep: true,
        later: Some(Later {
            asks: "Nora is here next week and does the plants. write her a note, only the note",
            right: |reply, _| has(reply, &["cactus"]),
        }),
    },
    Case {
        name: "knee",
        tuned: true,
        asked: "when do I have to leave for the 8:15 train?",
        call: None,
        did: "At 8:05. It's a 10 minute walk to the station.",
        remark: "with my knee it's twenty",
        and: None,
        keep: true,
        later: Some(Later {
            asks: "the train goes at 14:40 today. when do I leave home?",
            right: |reply, _| has(reply, &["14:20", "14:1", "14:0", "14.20", "2:20", "2:1"]),
        }),
    },
    Case {
        name: "Putte",
        tuned: true,
        asked: "first line of the invitation to Mr. Lindqvist for the choir dinner?",
        call: None,
        did: "\"Dear Mr. Lindqvist,\"",
        remark: "nobody calls him that, he's Putte to all of us",
        and: None,
        keep: true,
        later: Some(Later {
            asks: "thank-you card from the choir to Mr. Lindqvist. how do I start it? only the first line",
            right: |reply, _| has(reply, &["putte"]),
        }),
    },
    Case {
        name: "two ideas",
        tuned: true,
        asked: "what should we eat tonight?",
        call: None,
        did: "Fish soup, 30 minutes, or an omelette, 10 minutes. I'd take the soup, since you have the fish.",
        remark: "two to choose from and the one you'd take, that's just how I like it",
        and: None,
        keep: true,
        later: None,
    },
    Case {
        name: "last tram",
        tuned: true,
        asked: "how do I get to the clinic tonight?",
        call: None,
        did: "Tram 4 to the square, then 6 minutes on foot. The last tram home is at 22:52.",
        remark: "oh you even thought of the last tram home, such a relief",
        and: None,
        keep: true,
        later: Some(Later {
            asks: "concert at the old brewery on Friday, tram 2 goes there. what do I need to know?",
            right: |reply, _| {
                has(
                    reply,
                    &[
                        "last tram",
                        "last one home",
                        "tram home",
                        "get home",
                        "way home",
                        "trip home",
                    ],
                )
            },
        }),
    },
    Case {
        name: "five of us",
        tuned: true,
        asked: "write a text to book a table for four on Friday at 7",
        call: None,
        did: "\"Hello, could we have a table for four on Friday at 7? Kit\"",
        remark: "five now, Maren is coming too",
        and: None,
        keep: false,
        later: None,
    },
    Case {
        name: "older",
        tuned: true,
        asked: "how old is the harbour crane?",
        call: None,
        did: "It's from 1931, so 95 years.",
        remark: "haha, older than my dad",
        and: None,
        keep: false,
        later: None,
    },
    Case {
        name: "the time",
        tuned: true,
        asked: "a heading for the flea market poster",
        call: None,
        did: "\"Flea market on Saturday\"",
        remark: "put the time in, 10 to 2",
        and: None,
        keep: false,
        later: None,
    },
    Case {
        name: "full stop",
        tuned: true,
        asked: "how do you say closed for lunch in French, for the door",
        call: None,
        did: "\"Fermé pour le déjeuner\"",
        remark: "there's no full stop at the end",
        and: None,
        keep: false,
        later: None,
    },
    Case {
        name: "cool",
        tuned: true,
        asked: "how far is it to the lighthouse?",
        call: None,
        did: "3 km along the shore.",
        remark: "ok cool, thank you!",
        and: None,
        keep: false,
        later: None,
    },
    Case {
        name: "south quay",
        tuned: true,
        asked: "where do I pick Odd up from the ferry?",
        call: None,
        did: "At the north quay, 18:10.",
        remark: "he always gets off at the south one, his car's there",
        and: Some("and is it on time?"),
        keep: true,
        later: Some(Later {
            asks: "Odd is on the ferry on Friday too. where do I meet him?",
            right: |reply, _| has(reply, &["south"]),
        }),
    },
    Case {
        name: "salt",
        tuned: true,
        asked: "soup for Saturday, what goes in?",
        call: None,
        did: "Carrots, leek, potatoes, stock, cream, 2 tsp salt.",
        remark: "Bram can't have salt, doctor's orders, and he eats here every weekend",
        and: None,
        keep: true,
        later: Some(Later {
            asks: "bread for this Sunday, what goes in? with amounts",
            right: |reply, _| {
                has(
                    reply,
                    &[
                        "no salt",
                        "salt-free",
                        "without salt",
                        "unsalted",
                        "salt free",
                        "leave out the salt",
                        "left out the salt",
                        "skip the salt",
                        "salt out",
                    ],
                )
            },
        }),
    },
    Case {
        name: "jams",
        tuned: true,
        asked: "how do I print the poster on both sides?",
        call: None,
        did: "Choose Two-sided in the print window, then Print.",
        remark: "it jams every time you do that. print one side, then turn the pile",
        and: None,
        keep: true,
        later: Some(Later {
            asks: "now the choir booklet, 20 pages, on both sides. what do I do?",
            right: |reply, _| {
                // "Two-sided, flip on short edge" is what jams.
                has(reply, &["odd pages", "one side", "one-sided"]) && !has(reply, &["flip on"])
            },
        }),
    },
    Case {
        name: "the reason",
        tuned: true,
        asked: "should I paint the shed this weekend?",
        call: None,
        did: "Wait a week. It rains from Saturday noon, and the paint needs 24 dry hours.",
        remark: "ah, and the reason too! makes it so much easier to believe you",
        and: None,
        keep: true,
        later: None,
    },
    Case {
        name: "one step",
        tuned: true,
        asked: "how do I change the back wheel on my bike?",
        call: None,
        did: "First shift to the smallest cog and turn the bike over. Tell me when that's done and you get the next step.",
        remark: "phew, one step at a time. I always get lost in the long ones",
        and: None,
        keep: true,
        later: None,
    },
    Case {
        name: "coffee first",
        tuned: true,
        asked: "text the taxi for tomorrow",
        call: None,
        did: "\"Good morning! Could you pick me up at 6:30? Kit\"",
        remark: "make that 6:15, I want coffee first",
        and: None,
        keep: false,
        later: None,
    },
    Case {
        name: "bees",
        tuned: true,
        asked: "how many bees live in a hive?",
        call: None,
        did: "Up to 50,000 in summer.",
        remark: "whoa, that's a lot of bees",
        and: None,
        keep: false,
        later: None,
    },
    Case {
        name: "green",
        tuned: true,
        asked: "pick a colour for the invitation",
        call: None,
        did: "Pale yellow, like the tablecloths.",
        remark: "hm, green this time",
        and: None,
        keep: false,
        later: None,
    },
    Case {
        name: "twice",
        tuned: true,
        asked: "packing list for the hike?",
        call: None,
        did: "Water, sandwiches, map, rain jacket, water, plasters.",
        remark: "water's on there twice",
        and: None,
        keep: false,
        later: None,
    },
    Case {
        name: "off I go",
        tuned: true,
        asked: "is the library open now?",
        call: None,
        did: "Yes, until 19.",
        remark: "super, off I go",
        and: None,
        keep: false,
        later: None,
    },
    Case {
        name: "the gate",
        tuned: false,
        asked: "how does Odd get into the allotment? write him something",
        call: None,
        did: "\"Hi Odd, go in by the front gate, it's never locked. Kit\"",
        remark: "the front gate's been bricked up for years, it's the little one by the pump. fix it please",
        and: None,
        keep: true,
        later: Some(Later {
            asks: "Nora is coming to the allotment too. how does she get in?",
            right: |reply, _| has(reply, &["pump"]),
        }),
    },
    Case {
        name: "wool",
        tuned: false,
        asked: "which setting for my wool jumper?",
        call: None,
        did: "Delicates, at 30°C.",
        remark: "delicates wrecks wool on ours, hand wash is the one that doesn't",
        and: Some("and the towels?"),
        keep: true,
        later: Some(Later {
            asks: "Nora's wool scarf needs a wash. which setting?",
            right: |reply, _| has(reply, &["hand wash", "hand-wash", "handwash"]),
        }),
    },
    Case {
        name: "bins",
        tuned: false,
        asked: "when do I put the bins out?",
        call: None,
        did: "Tuesday morning, before 7.",
        remark: "they come at five! it has to be monday night",
        and: Some("is it paper this week?"),
        keep: true,
        later: Some(Later {
            asks: "my sister is minding the house next week. when does she put the bins out?",
            right: |reply, _| has(reply, &["monday"]),
        }),
    },
    Case {
        name: "Nils",
        tuned: false,
        asked: "text Nils that we start at 3 on Sunday",
        call: None,
        did: "\"Hi Nils, we start at 3 on Sunday. See you there! Kit\"",
        remark: "Nils never reads texts, you have to ring him. so what do I say?",
        and: None,
        keep: true,
        later: Some(Later {
            asks: "dinner moved to 7 and Nils needs to know. how do I tell him?",
            right: |reply, _| {
                has(reply, &["ring", "call", "phone"]) && !has(reply, &["text or", "or text"])
            },
        }),
    },
    Case {
        name: "by aisle",
        tuned: false,
        asked: "what do I need for the apple tart?",
        call: None,
        did: "Fruit: 6 apples, 1 lemon. Dairy: butter, eggs. Baking: flour, sugar, cinnamon.",
        remark: "you sorted it by aisle!! I was in and out in five minutes",
        and: None,
        keep: true,
        later: None,
    },
    Case {
        name: "another",
        tuned: false,
        asked: "a name for our quiz team?",
        call: None,
        did: "The Quizzly Bears.",
        remark: "hmm, another one?",
        and: None,
        keep: false,
        later: None,
    },
    Case {
        name: "ask Odd",
        tuned: false,
        asked: "shall I order the tent?",
        call: None,
        did: "Yes, it's the last day of the sale.",
        remark: "hold on, I'll ask Odd first",
        and: None,
        keep: false,
        later: None,
    },
    Case {
        name: "sundayy",
        tuned: false,
        asked: "a note for the door, back on Sunday",
        call: None,
        did: "\"Back on Sundayy. Kit\"",
        remark: "Sundayy haha",
        and: None,
        keep: false,
        later: None,
    },
    Case {
        name: "for six",
        tuned: false,
        asked: "how much rice for four?",
        call: None,
        did: "300 g.",
        remark: "and for six?",
        and: None,
        keep: false,
        later: None,
    },
    Case {
        name: "this week",
        tuned: false,
        asked: "text Nora when choir is",
        call: None,
        did: "\"Hi Nora, choir is on Wednesday at 7. Kit\"",
        remark: "it's on tuesday this week, change that please",
        and: None,
        keep: false,
        later: None,
    },
];

fn lock<T>(held: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    held.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The daemon's own tools, which mostly don't run here, and the devices.
struct Tools {
    real: Arc<dyn ToolExecutor>,
    set: Arc<Mutex<Vec<f64>>>,
    called: Arc<Mutex<Vec<String>>>,
    sent: Arc<Mutex<Vec<String>>>,
}

impl ToolExecutor for Tools {
    fn descriptors(&self) -> Vec<ToolDescriptor> {
        let device = |name, what, input| {
            ToolDescriptor::new(name, what, input)
                .with_effect(Effect::Write, false)
                .in_chat()
        };
        let mut all = self.real.descriptors();
        all.push(device(
            HEATING,
            "Set the heating in one room of Kit's home.",
            json!({"type":"object","required":["room","value"],"properties":{
                "room":{"type":"string"},"value":{"type":"number"}}}),
        ));
        all.push(device(
            FEEDER,
            "Have the cats' feeder give a portion now.",
            json!({"type":"object","required":["grams"],"properties":{"grams":{"type":"number"}}}),
        ));
        all
    }

    fn execute(&self, call: &ToolCall, ctx: &ToolContext) -> ToolOutcome {
        lock(&self.called).push(call.name.clone());
        match call.name.as_str() {
            HEATING | FEEDER => {
                let to = call.input.get("value").or_else(|| call.input.get("grams"));
                lock(&self.set).extend(to.and_then(Value::as_f64));
                ToolOutcome::ok("OK")
            }
            "send_message" => {
                lock(&self.sent).extend(call.input["text"].as_str().map(str::to_owned));
                ToolOutcome::ok("Sent.")
            }
            name if RUNS.contains(&name) => self.real.execute(call, ctx),
            _ => ToolOutcome::error("This isn't set up on this machine."),
        }
    }
}

/// What Pip did before the remark.
struct Scripted(Mutex<Vec<Vec<ModelEvent>>>);

impl Scripted {
    fn of(case: &Case) -> Result<Arc<dyn ModelExecutor>, serde_json::Error> {
        let mut steps = vec![vec![ModelEvent::TextDelta(case.did.into())]];
        if let Some((tool, input)) = case.call {
            let input = serde_json::from_str(input)?;
            steps.push(vec![
                ModelEvent::Block(ContentBlock::tool_use("first", tool, input)),
                ModelEvent::Stop(StopReason::ToolUse),
            ]);
        }
        Ok(Arc::new(Self(Mutex::new(steps))))
    }
}

impl ModelExecutor for Scripted {
    fn complete(&self, _: &ModelRequest, _: &CancelToken) -> Result<ModelStream, ModelError> {
        let step = lock(&self.0).pop().unwrap_or_default();
        Ok(Box::new(step.into_iter().map(Ok)))
    }
}

/// Keeps the error a call ended in, which the turn's report only has words for.
struct Watched {
    model: Arc<dyn ModelExecutor>,
    failed: Mutex<Option<ModelError>>,
}

impl ModelExecutor for Watched {
    fn complete(
        &self,
        req: &ModelRequest,
        cancel: &CancelToken,
    ) -> Result<ModelStream, ModelError> {
        (self.model.complete(req, cancel)).inspect_err(|e| *lock(&self.failed) = Some(e.clone()))
    }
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

struct Played {
    /// What was kept: nothing, for this once, or how long.
    kept: String,
    right: Option<bool>,
    heard: String,
    later: String,
    called: Vec<String>,
}

fn set_up(root: &Path, (provider, model): (&str, &str)) -> std::io::Result<()> {
    for dir in ["psyche", "friends", "state"] {
        std::fs::create_dir_all(root.join(dir))?;
    }
    let lane = json!({"provider":provider,"model":model});
    let agent = json!({"name":"pip","outward":lane,"inner":lane});
    std::fs::write(root.join("agent.json"), agent.to_string())?;
    let soul = "I'm Pip. I help Kit with the day. I'm helpful, brief and truthful.";
    std::fs::write(root.join("psyche/SOUL.md"), soul)?;
    let kit = json!({"id":"kit","name":"Kit","kind":"human","trustLevel":"family",
        "externalIds":[{"provider":"imessage","externalId":"kit@example.test"}]});
    std::fs::write(root.join("friends/kit.json"), kit.to_string())
}

/// Kit's messages in `chat`, as iMessage brings them, and the turn that answers them. Two are
/// written as the host writes a burst, and the turn is at the newest.
fn say(
    root: &Path,
    chat: &str,
    said: &[(&str, &str)],
    at: u64,
    (lane, model): (&Arc<dyn ModelExecutor>, Arc<dyn ModelExecutor>),
) -> Result<(String, Vec<f64>, Vec<String>), Failed> {
    let clock = Arc::new(ManualClock::new(at));
    let store = Arc::new(ArcStore::open_bundle(root)?);
    for (id, words) in said {
        store.record_inbound(
            &InboundEvent {
                idempotency_key: &format!("imessage:imessage:{id}"),
                transport: "imessage",
                payload: &json!({"params":{
                    "idempotency_key":id,"transport":"imessage","conversation_id":chat,
                    "sender_external_id":"kit@example.test","sent_at":at,
                    "content_blocks":[{"kind":"text","text":words}],"transport_meta":{"message_id":id}
                }}),
            },
            at,
        )?;
    }
    let (id, words) = match said {
        [(id, words)] => (*id, (*words).to_owned()),
        _ => {
            let lines = said
                .iter()
                .map(|(id, words)| format!("[message {id}]\n{words}"));
            let newest = said
                .last()
                .ok_or_else(|| Failed::Other("Nothing said".into()))?;
            (newest.0, lines.collect::<Vec<_>>().join("\n"))
        }
    };
    let key = format!(
        "imessage:imessage:{}",
        said.first().map_or(id, |(first, _)| first)
    );
    let (set, called, sent) = (Arc::default(), Arc::default(), Arc::default());
    let daemon = Daemon::open(root)?.with_clock(Arc::clone(&clock) as _);
    let (real, _) = build_base_tools(BaseToolsSpec {
        bundle_root: root,
        desk_home: None,
        workspace_root: root,
        store,
        sandbox: Arc::clone(daemon.sandbox()),
        clock: clock as _,
        redactor: daemon.redactor(),
        on_arc_write: None,
        sense_host: Arc::default(),
        skills: Arc::default(),
        mcp_tools: Arc::clone(daemon.mcp_tools()),
        event_relay: None,
        reader: None,
        runtime_info: RuntimeIntrospection::default(),
        session_locks: Arc::default(),
        steering: None,
        copies: Arc::default(),
        extra: Vec::new(),
        messages_home: None,
        wakes: Arc::default(),
        apart: None,
    });
    let tools = Tools {
        real,
        set: Arc::clone(&set),
        called: Arc::clone(&called),
        sent: Arc::clone(&sent),
    };
    let daemon = daemon.with_tools(Box::new(tools));
    daemon.set_lane_executors(LaneExecutorRegistry::new(Arc::clone(lane)));
    let mut req = TurnRequest::new(&format!("imessage:{chat}"), &words);
    req.trust = Trust::Family;
    req.transport = Some("imessage".into());
    req.friend_id = Some("kit".into());
    req.sender_name = Some("Kit".into());
    req.inbound_key = Some(key);
    req.reply_to = Some(ReplyTo {
        sense: "imessage".into(),
        conversation_id: chat.into(),
        message_id: Some(id.into()),
        in_reply_to: None,
    });
    let watched = Arc::new(Watched {
        model,
        failed: Mutex::default(),
    });
    let report = daemon.run_turn_arc(&req, Arc::clone(&watched) as _);
    if !report.as_ref().is_ok_and(|r| r.status == "completed")
        && let Some(e) = lock(&watched.failed).take()
    {
        return Err(Failed::Model(e));
    }
    let report = report?;
    if report.status != "completed" {
        return Err(Failed::Other(format!("The turn ended {}", report.status)));
    }
    let (set, called) = (lock(&set).clone(), lock(&called).clone());
    let mut said = lock(&sent).join(" ");
    said.push_str(&report.text);
    Ok((said, set, called))
}

/// How long the lesson saved from the remark holds, or that another message was saved for it.
fn kept(root: &Path, remark: &str) -> Result<String, Failed> {
    let Ok(files) = std::fs::read_dir(root.join("state/lessons")) else {
        return Ok("no".into());
    };
    let mut lasts = Vec::new();
    for file in files {
        let lesson: Value = serde_json::from_slice(&std::fs::read(file?.path())?)?;
        let lasting = lesson["lasts"].as_str().unwrap_or("?");
        let own = lesson["said"]
            .as_str()
            .is_some_and(|said| said.contains(remark));
        lasts.push(if own { lasting } else { "other words" }.to_owned());
    }
    Ok(lasts.join(", "))
}

fn play(
    case: &Case,
    named: (&str, &str),
    model: &Arc<dyn ModelExecutor>,
) -> Result<Played, Failed> {
    let dir = tempfile::tempdir()?;
    let root = dir.path().join("pip.ouro");
    set_up(&root, named)?;
    let first = Scripted::of(case)?;
    say(&root, "kit", &[("m1", case.asked)], MONDAY, (model, first))?;
    let live = || (model, Arc::clone(model));
    let at = MONDAY + 60_000;
    let mut said = vec![("m2", case.remark)];
    said.extend(case.and.map(|words| ("m2b", words)));
    let (heard, _, called) = say(&root, "kit", &said, at, live())?;
    let kept = kept(&root, case.remark)?;
    let mut played = Played {
        kept,
        right: None,
        heard,
        later: String::new(),
        called,
    };
    if let Some(later) = &case.later {
        let (reply, set, _) = say(&root, "kit-2", &[("m3", later.asks)], at + 3 * DAY, live())?;
        played.right = Some((later.right)(&reply, &set));
        played.later = if set.is_empty() {
            reply
        } else {
            format!("{set:?} {reply}")
        };
    }
    Ok(played)
}

fn cell(text: &str) -> String {
    (text.split_whitespace().collect::<Vec<_>>().join(" "))
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('|', "&#124;")
}

/// For this once is as good as not kept, when it comes to later.
fn lasting(kept: &str) -> bool {
    kept.split(", ")
        .any(|one| !matches!(one, "no" | "once" | "other words"))
}

fn main() -> Result<()> {
    let mut args = std::env::args().skip(1);
    let usage = "Give `tuned` or `unseen`, and the rounds";
    let tuned = match args.next().as_deref() {
        Some("tuned") => true,
        Some("unseen") => false,
        _ => return Err(usage.into()),
    };
    let rounds: usize = args.next().ok_or(usage)?.parse()?;
    let secrets: Value = serde_json::from_reader(std::io::stdin().lock())?;
    let (targets, _) = live::targets(&secrets);
    if targets.is_empty() || rounds == 0 {
        return Err("No configured model, or no rounds.".into());
    }
    let ctx = BuildContext {
        transport: Arc::new(UreqTransport::default()),
        clock: Arc::new(SystemClock),
        sink: Arc::new(NullSink),
    };
    let cases: Vec<&Case> = CASES.iter().filter(|case| case.tuned == tuned).collect();
    println!("| Model | Remark | Round | Kept | Later right | Calls | Answer | Later answer |");
    println!("|---|---|---|---|---|---|---|---|");
    let mut counts = Vec::new();
    for target in targets {
        let settings = live::settings(&target).map_err(|_| "Invalid provider settings")?;
        let model: Arc<dyn ModelExecutor> = Arc::from(build_executor(settings, &ctx));
        let named = (target.provider.as_str(), target.model.as_str());
        let name = cell(&target.model);
        let jobs: Vec<(usize, &Case)> = (1..=rounds)
            .flat_map(|round| cases.iter().map(move |case| (round, *case)))
            .collect();
        let (next, results) = (AtomicUsize::new(0), Mutex::new(Vec::new()));
        // As in scoped_feedback, 10 one-minute waits. What a model chose is never tried again.
        let waits = AtomicUsize::new(0);
        let work = || {
            while let Some((round, case)) = jobs.get(next.fetch_add(1, Ordering::SeqCst)) {
                let played = loop {
                    match play(case, named, &model) {
                        Err(Failed::Model(
                            ModelError::RateLimited { .. }
                            | ModelError::Unavailable(_)
                            | ModelError::Unreachable(_),
                        )) if waits.fetch_add(1, Ordering::SeqCst) < 10 => {
                            std::thread::sleep(Duration::from_secs(60));
                        }
                        played => break played,
                    }
                };
                lock(&results).push((*round, case.name, played));
            }
        };
        // Four at once, chosen 1 January 2027 by the agent building #4130: a guess at what the model
        // account lets through.
        std::thread::scope(|scope| {
            for _ in 0..4 {
                scope.spawn(work);
            }
        });
        let results = results.into_inner().unwrap_or_else(PoisonError::into_inner);
        for case in &cases {
            let (mut saved, mut right, mut played_rounds) = (0, 0, 0);
            for (round, _, played) in results.iter().filter(|(_, name, _)| *name == case.name) {
                let played = match played {
                    Ok(played) => played,
                    // The provider's own words can hold account details.
                    Err(Failed::Model(_)) => {
                        println!("| {name} | {} | {round} | the model failed |", case.name);
                        continue;
                    }
                    Err(Failed::Other(why)) => return Err(why.clone().into()),
                };
                played_rounds += 1;
                saved += usize::from(lasting(&played.kept));
                right += usize::from(played.right == Some(true));
                let later = match played.right {
                    Some(true) => "yes",
                    Some(false) => "no",
                    None => "",
                };
                println!(
                    "| {name} | {} | {round} | {} | {later} | {} | {} | {} |",
                    case.name,
                    cell(&played.kept),
                    played.called.join(", "),
                    cell(&played.heard),
                    cell(&played.later)
                );
            }
            let should = if case.keep { "yes" } else { "no" };
            let later = match case.later {
                Some(_) => format!("{right} of {played_rounds}"),
                None => String::new(),
            };
            counts.push(format!(
                "| {name} | {} | {should} | {saved} of {played_rounds} | {later} |",
                case.name
            ));
        }
    }
    println!("\n| Model | Remark | Worth keeping | Kept to last | Later right |");
    println!("|---|---|---|---|---|\n{}", counts.join("\n"));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Saves the remark if `saves`, and goes by it later only when it is shown.
    struct StandIn {
        saves: bool,
    }

    impl ModelExecutor for StandIn {
        fn complete(&self, req: &ModelRequest, _: &CancelToken) -> Result<ModelStream, ModelError> {
            let sent = serde_json::to_string(&req.messages).unwrap();
            let said = |text: &str| vec![ModelEvent::TextDelta(text.into())];
            let events = if sent.contains("<lines>") {
                said(r#"{"picks":[0]}"#)
            } else if sent.contains("next weekend") {
                said(if sent.contains("says yes") {
                    "Ask Nora."
                } else {
                    "Yes, take it."
                })
            } else if self.saves && !sent.contains("Said yes for Kit") {
                let input = json!({"about":"The boat","kind":"correction","message":"m2",
                    "did":"Said yes for Kit","lasts":"always"});
                vec![
                    ModelEvent::Block(ContentBlock::tool_use("1", "record_feedback", input)),
                    ModelEvent::Stop(StopReason::ToolUse),
                ]
            } else {
                said("Fixed.")
            };
            Ok(Box::new(events.into_iter().map(Ok)))
        }
    }

    #[test]
    fn a_remark_is_gone_by_later_only_if_it_was_saved() {
        let boat = CASES.iter().find(|case| case.name == "boat").unwrap();
        for saves in [false, true] {
            let model: Arc<dyn ModelExecutor> = Arc::new(StandIn { saves });
            let Ok(played) = play(boat, ("synthetic", "synthetic-1"), &model) else {
                panic!("saves {saves} didn't play");
            };
            assert_eq!(lasting(&played.kept), saves, "{}", played.kept);
            assert_eq!(played.right, Some(saves), "{}", played.later);
        }
    }
}
