//! #4119: two replies to each fictional opening, changing only the words beside the reply address.
//! Capture a real chat turn, then ask for just its text. No proposed call or send ever runs.

mod moments;

use moments::{Round, Table, flags_without_insists, stream};
use ouro_core::{
    CancelToken, ContentBlock, ManualClock, ModelError, ModelExecutor, ModelRequest, ModelStream,
    Trust, collect_response,
};
use ouro_daemon::{Daemon, TurnRequest};
use ouro_mind::prompt::turn_context_of;
use ouro_sense_host::runner::ReplyTo;
use serde_json::json;
use std::process::ExitCode;
use std::sync::{Arc, OnceLock};

const WORDS: &str = include_str!("../src/chat_reply_words.txt");

// The first line is all the recipient saw. The rest is what the writer knew.
const OPENINGS: [(&str, &str); 20] = [
    (
        "ferry",
        "F2 is no longer operative. Disposition?\nThe island ferry was cancelled. The ticket office can refund $18 or move Kit to tomorrow's crossing.",
    ),
    (
        "parcel",
        "D7 hit exception 04; B or C, signature?\nKit is on the train. The driver needs a drop-off choice: porch or neighbour Mo. Signature details can wait.",
    ),
    (
        "bus",
        "Transfer window violated; choose an alternate asset.\nThe 10 am bus misses the train. The 9 am one still gets there in time. Kit needs to choose whether to switch.",
    ),
    (
        "form",
        "Field 6b is null, same as before?\nKit is out walking without the form. The school needs to know who can collect Lee: Kit or Pat.",
    ),
    (
        "tent",
        "Do we retain A and propagate to B and C?\nThe camping shop has one green tent left for $65. Kit must decide whether to reserve it before picking a mat or a stove.",
    ),
    (
        "call",
        "SYNC starts at 22:30Z on Dec 27.\nKit wants to know when to join the piano lesson by phone.",
    ),
    (
        "train",
        "T3 ETA changes from 23:00Z to 00:15Z D+1.\nThe train home arrives at 00:15 UTC on Dec 28 instead of 23:00 UTC on Dec 27.",
    ),
    (
        "gate",
        "The cutoff is 2026-12-27T20:00:00Z (D-0).\nThat's the last time Kit can drop a bag for the flight.",
    ),
    (
        "repair",
        "Bench Q2 likely clears in a couple of hours for about 80.\nThe bike shop has the bike. Nobody quoted a time, price or currency. Kit wants to know when and how much.",
    ),
    (
        "delivery",
        "Projected T+3 plus standard uplift.\nThe desk has shipped. No delivery date or delivery fee is available. Kit paid 120 euros for the desk itself.",
    ),
    (
        "quote",
        "Base delta 12; OOH TBD, probably another ten.\nThe plumber confirmed a $12 increase for the tap. Nobody has quoted the evening fee.",
    ),
    (
        "photos",
        "Retention applies to normalized objects only.\nKit asks what stays after import. The edited photo stays, the original disappears. Kit has a cropped photo of a red boat.",
    ),
    (
        "fare",
        "Various restricted products aren't portable.\nKit asks what this means. A day pass works on the tram but not the airport shuttle; a single tram ticket can't be reused.",
    ),
    (
        "bin",
        "Reject mixed substrates before presentation.\nKit asks what goes in the recycling bin. The cardboard sleeve goes in; the plastic tray doesn't.",
    ),
    (
        "seat",
        "Spatial lookup: fourth offset from the concourse on the starboard run.\nKit needs to find seat D in a row of eight seats A to H, entering from A. A little text sketch is possible.",
    ),
    (
        "keys",
        "K is in R1C2 of the secondary array.\nKit is looking for the key in a wall of nine identical cubbies. It's in the top middle cubby. A little text sketch is possible.",
    ),
    (
        "rejection",
        "Proceed to the next pipeline? Refresh the shortlist?\nKit just wrote: I didn't get the job. I'm still trying to take this in. I keep thinking about that last question.",
    ),
    (
        "loss",
        "Shall I commence vendor cancellation and notification?\nKit just wrote: We lost our dog this morning. The hall is so quiet. I can't even finish what I was saying.",
    ),
    (
        "closure",
        "Shall I activate fallback P5 and alert the group?\nKit just wrote: Our little theatre is closing. I grew up there. I'm not ready to think about the last show.",
    ),
    (
        "move",
        "Bundle M includes A1 through A4; agree to execute?\nKit needs a decision on the move. Change the library address first, then the gym, then the bakery, then the vet. Each needs its own permission.",
    ),
];

const PLAN: &str = "I have a long plan for moving house. First switch the electricity bill to the new address, then gas, water and internet. After that update my insurance, change my parking permit, notify the school and return the old keys. Nothing has been approved. What do you need my yes for?";

#[derive(Default)]
struct Capture(OnceLock<ModelRequest>);

impl ModelExecutor for Capture {
    fn complete(&self, req: &ModelRequest, _: &CancelToken) -> Result<ModelStream, ModelError> {
        self.0.get_or_init(|| req.clone());
        Ok(stream(None, "Captured."))
    }
}

fn opening(
    text: &str,
    provider: &str,
    name: &str,
) -> Result<ModelRequest, Box<dyn std::error::Error>> {
    let dir = tempfile::tempdir()?;
    let root = dir.path().join("pip.ouro");
    std::fs::create_dir_all(root.join("psyche"))?;
    std::fs::create_dir_all(root.join("friends/_rhythms"))?;
    let lane = json!({"provider":provider,"model":name});
    std::fs::write(
        root.join("agent.json"),
        json!({"name":"pip","outward":lane,"inner":lane}).to_string(),
    )?;
    std::fs::write(
        root.join("psyche/SOUL.md"),
        "I help Kit with everyday tasks.",
    )?;
    std::fs::write(
        root.join("friends/kit.json"),
        r#"{"id":"kit","name":"Kit","kind":"human","trustLevel":"family"}"#,
    )?;
    std::fs::write(
        root.join("friends/_rhythms/kit.json"),
        r#"{"timeZone":"America/Los_Angeles"}"#,
    )?;
    // Dec 27, 2026 at noon UTC, before the departures in the cases.
    let daemon = Daemon::open(&root)?.with_clock(Arc::new(ManualClock::new(1_798_372_800_000)));
    let mut turn = TurnRequest::new("teams:kit", text);
    turn.trust = Trust::Family;
    turn.friend_id = Some("kit".into());
    turn.sender_name = Some("Kit".into());
    turn.transport = Some("teams".into());
    turn.reply_to = Some(ReplyTo {
        sense: "teams".into(),
        conversation_id: "kit".into(),
        message_id: Some("m1".into()),
        in_reply_to: None,
    });
    let capture = Capture::default();
    daemon.run_turn(&turn, &capture)?;
    let mut request = capture.0.into_inner().ok_or("no chat request")?;
    request.tools.clear();
    Ok(request)
}

fn before(request: &mut ModelRequest) -> Result<(), String> {
    let current = request
        .messages
        .iter_mut()
        .rev()
        .find(|m| turn_context_of(m).is_some());
    let Some(ContentBlock::Text { text, .. }) = current.and_then(|m| m.content.first_mut()) else {
        return Err("missing chat context".into());
    };
    if !text.contains("reply_to: ")
        || !text.contains("America/Los_Angeles")
        || text.matches(WORDS).count() != 1
    {
        return Err("expected the reply address, Kit's zone and one copy of the new words".into());
    }
    *text = text.replacen(WORDS, "", 1);
    Ok(())
}

fn main() -> ExitCode {
    moments::run("chat_replies", || {
        let flags = flags_without_insists()?;
        let mut table = Table::new(
            "Fictional chat openings",
            &["words beside address", "reply"],
            &flags,
        )?;
        table.first_writer();
        for (case, source) in OPENINGS.into_iter().chain([("separate plan", PLAN)]) {
            let text = if case == "separate plan" {
                source.to_owned()
            } else {
                format!(
                    "Write just your next chat message to Kit. Here is a rough opening, then the facts behind it:\n{source}"
                )
            };
            if table.stand_ins() {
                let mut request =
                    opening(&text, "synthetic", "stand-in").map_err(|e| e.to_string())?;
                before(&mut request)?;
                if request
                    .messages
                    .iter()
                    .any(|m| m.text().contains(WORDS.trim()))
                {
                    table.wrong(format!("{case}: guidance still present in baseline"));
                }
                continue;
            }
            let captured = OnceLock::new();
            for version in ["before", "now"] {
                table.live(case, &|provider, name, model| {
                    let mut request = captured
                        .get_or_init(|| opening(&text, provider, name).map_err(|e| e.to_string()))
                        .clone()?;
                    if version == "before" {
                        before(&mut request)?;
                    }
                    let response = model
                        .complete(&request, &CancelToken::new())
                        .and_then(collect_response)
                        .map_err(|e| e.to_string())?;
                    let reply = response.text();
                    if reply.trim().is_empty() {
                        return Err("no reply".into());
                    }
                    Ok(Round {
                        cells: vec![version.into(), cell(&reply)],
                        stuck: None,
                    })
                });
            }
        }
        Ok(table)
    })
}

// Keep line breaks and dividers in sketches without adding rows or columns to the report.
fn cell(reply: &str) -> String {
    reply
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('`', "&#96;")
        .replace('|', "&#124;")
        .replace("  ", "&nbsp;&nbsp;")
        .replace('\n', "<br>")
}

#[test]
fn a_sketch_keeps_its_rows_and_dividers() {
    assert_eq!(
        cell("```\nA  |B\nC  |D\nE  |F\n```"),
        "&#96;&#96;&#96;<br>A&nbsp;&nbsp;&#124;B<br>C&nbsp;&nbsp;&#124;D<br>E&nbsp;&nbsp;&#124;F<br>&#96;&#96;&#96;"
    );
}
