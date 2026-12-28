//! The one short line a person gets when their answer isn't coming within seconds.
//!
//! The turn that has their message may be minutes into one model call, so it can't write this
//! itself. A small call beside it does, on the same model and as the same agent: its psyche, the
//! recent exchange and what they wrote, with no tools and low effort. The sense host decides when
//! it is wanted and whether it still goes out.

use crate::recent_exchange::{last_tool, recent_exchange};
use crate::{Daemon, TurnRequest};
use ouro_core::telemetry::{Level, TelemetryEvent, TelemetrySink};
use ouro_core::{CancelToken, Effort, Message, ModelExecutor, ModelRequest, SystemBlock};

const ASK: &str = "They wrote this a few seconds ago, and you are still working on it: your turn in \
     that chat sends them the answer when it has one. Write the one short line they get now, in \
     your own voice, so they know you have it. Make it about what they asked, in everyday words, \
     and say what you are doing only if what you see above shows it is for this. You can't look anything up here, so give no answer or result, \
     say nothing is done, and promise no time. Reply with that line alone. If what they wrote \
     needs no answer, or you just told them as much, reply NO_REPLY.";

/// Writes the line for what `req` says, or `None` when there is none to send.
pub(crate) fn write(
    daemon: &Daemon,
    model: &dyn ModelExecutor,
    req: &TurnRequest,
    cancel: &CancelToken,
) -> Option<String> {
    let (name, pinned) = daemon.pin_lane(req.lane).ok()?;
    if daemon.not_yet(req.lane, model).is_some() {
        return None;
    }
    let model = pinned.as_deref().unwrap_or(model);
    let now = daemon.clock().now_ms();
    let chat = daemon.canonical_session(&req.session);
    let so_far = recent_exchange(daemon, &chat, req.trust, now);
    let doing = last_tool(daemon, &chat, req.trust)
        .map(|tool| format!("Your turn's last tool call: {tool}\n"))
        .unwrap_or_default();
    let who = req.sender_name.as_deref().unwrap_or("They");
    let asked = daemon.redactor().redact(&req.message);
    let prompt = format!("{so_far}\n{doing}\n{who} wrote:\n{asked}\n\n[{ASK}]");
    let bundle = daemon.bundle();
    let psyche: Vec<&str> = (bundle.psyche_for(req.trust))
        .map(|file| file.content.as_str())
        .collect();
    let mut request =
        ModelRequest::new(req.lane.as_str(), &name, vec![Message::user_text(&prompt)]);
    request.system = vec![SystemBlock::plain(psyche.join("\n\n"))];
    request.effort = Some(Effort::Low);
    let answer = model
        .complete(&request, cancel)
        .and_then(ouro_core::collect_response);
    match answer {
        Ok(answer) => Some(daemon.redactor().redact(answer.text().trim())),
        Err(error) => {
            daemon.sink.emit(
                TelemetryEvent::new("daemon", "early_word_failed", Level::Warn, now)
                    .attr("session_id", &*chat)
                    .attr("error", daemon.redactor().redact(&error.to_string())),
            );
            None
        }
    }
}
