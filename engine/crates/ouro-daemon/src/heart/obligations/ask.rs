//! The decision lives with the ask. Its lifecycle (`asked`, `kept`, ...) is separate:
//! a person can put work off or stop it without a result closing it as kept.

use super::steps_left;
use crate::proprioception::now_board::sender_of;
use ouro_arc::{ArcStore, Moment, MomentKind, Span, format_iso8601_utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub(crate) enum State {
    Talking,
    Go,
    Later,
    Stopped,
}

#[derive(Deserialize, Serialize)]
pub(crate) struct Source {
    pub who: String,
    pub message: String,
    pub session: String,
    pub at_ms: u64,
}

#[derive(Deserialize, Serialize)]
pub(crate) struct Decision {
    pub state: State,
    pub words: String,
    pub source: Option<Source>,
    pub covers: Vec<String>,
    pub standing: bool,
}

#[derive(Deserialize, Serialize)]
pub(crate) struct Need {
    pub question: String,
    pub of: String,
    pub if_no_answer: String,
    pub by: String,
}

#[derive(Deserialize, Serialize)]
pub(crate) struct Ask {
    pub owners: Vec<String>,
    pub reversible: bool,
    pub why: Option<String>,
    pub needs: Vec<Need>,
    /// When the whole remaining plan became actionable, not the time of a standing yes.
    pub ready_since_ms: Option<u64>,
    /// An initial reading can precede the requester's first verified message.
    pub decisions: Vec<Decision>,
}

impl Ask {
    pub fn read(body: &Value) -> Result<Option<Self>, String> {
        let Some(value) = body.get("ask").filter(|v| !v.is_null()) else {
            return Ok(None);
        };
        Self::deserialize(value).map(Some).map_err(|e| {
            format!("I can't read this ask's decision: {e}. Inspect it with arc_query")
        })
    }

    pub fn request(&self) -> Option<&Decision> {
        self.decisions.iter().find(|d| d.source.is_some())
    }

    pub fn update_readiness(&mut self, plan: &[Value], now_ms: u64) {
        let ready = self.needs.is_empty()
            && self.decisions.last().is_some_and(|d| d.state == State::Go)
            && plan
                .iter()
                .filter(|s| s["done"].is_null())
                .all(|s| s["step"].as_str().is_some_and(|name| self.covers(name)));
        self.ready_since_ms = ready.then_some(self.ready_since_ms.unwrap_or(now_ms));
    }

    /// A restarted task can claim a new run or recover an old receipt today. Only
    /// the receipt's own delivery time tells us when the person heard it.
    pub fn told_by(&self, arc: &ArcStore, message: &Moment) -> bool {
        let Some(at) = self.delivered_at(arc, message) else {
            return false;
        };
        self.ready_since_ms.is_some_and(|since| at > since)
            && self
                .decisions
                .iter()
                .filter_map(|d| d.source.as_ref())
                .all(|s| at > s.at_ms)
    }

    /// Actual delivery in the original return chat since the request, independent of work authority.
    pub fn delivered_at(&self, arc: &ArcStore, message: &Moment) -> Option<u64> {
        let request = self.request()?.source.as_ref()?;
        if message.kind != MomentKind::Sent || request.session != message.session {
            return None;
        }
        let send = arc.get_side_effect(&message.key).ok()??;
        let at = send.receipt?["delivered_at"].as_u64()?;
        (at > request.at_ms).then_some(at)
    }

    /// The latest word of each owner since discussion, deferral or stop resumed.
    fn current(&self) -> Vec<&Decision> {
        let mut seen = std::collections::HashSet::new();
        self.decisions
            .iter()
            .rev()
            .take_while(|d| d.state == State::Go && d.source.is_some())
            .filter(|&d| {
                d.source
                    .as_ref()
                    .is_some_and(|s| self.owners.contains(&s.who) && seen.insert(s.who.as_str()))
            })
            .collect()
    }

    pub fn covers(&self, step: &str) -> bool {
        let yes = self
            .current()
            .into_iter()
            .filter(|d| d.covers.iter().any(|s| s == step))
            .count();
        yes > 0 && (self.reversible || yes == self.owners.len())
    }

    pub fn ready(&self, step: &str) -> bool {
        self.needs.is_empty() && self.covers(step)
    }

    /// A private handoff includes the evidence. A requester's own limited view must
    /// never bring along another person's words, message ids or private questions.
    pub fn view(&self, body: &Value, whole: bool) -> Value {
        let open = ouro_arc::lifecycle_open(ouro_arc::KIND_OBLIGATIONS, body) == Some(true);
        let mut covers = Vec::new();
        let mut finished = Vec::new();
        for step in body["steps"].as_array().into_iter().flatten() {
            if let Some(name) = step["step"].as_str().filter(|name| self.covers(name)) {
                if step["done"].is_null() {
                    covers.push(name);
                } else {
                    finished.push(name);
                }
            }
        }
        let mut state = self.decisions.last().map_or(State::Talking, |d| d.state);
        let mut line = match state {
            State::Talking
                if self.decisions.iter().any(|d| d.state == State::Go)
                    || body["steps"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .any(|s| !s["done"].is_null()) =>
            {
                "still talking: no current go for more work".to_string()
            }
            State::Talking => "still talking: proposal only; no go to start work".to_string(),
            State::Later => "later: wait for a new go".to_string(),
            State::Stopped => "stopped: don't resume on a result".to_string(),
            State::Go if covers.is_empty() && !finished.is_empty() => {
                let mut line = format!("agreed work done: {}", finished.join("; "));
                if !steps_left(body).is_empty() {
                    line.push_str("; no go for the remaining steps");
                }
                line
            }
            State::Go if covers.is_empty() => {
                state = State::Talking;
                "still talking: no complete go; waiting for the other owners".to_string()
            }
            State::Go => "go".to_string(),
        };
        if whole {
            let current = if self.decisions.last().is_some_and(|d| d.state == State::Go) {
                self.current()
            } else {
                self.decisions.last().into_iter().collect()
            };
            let separate = current.len() > 1;
            for d in current {
                match &d.source {
                    Some(s) => {
                        let kind = if d.standing { "standing " } else { "" };
                        line.push_str(&format!(
                            "; {kind}{} at {} [{} in {}]",
                            s.who,
                            format_iso8601_utc(s.at_ms),
                            s.message,
                            s.session
                        ));
                        if self.decisions.len() > 1 || d.state == State::Go {
                            line.push_str(&format!(": \"{}\"", d.words));
                        }
                        if separate {
                            line.push_str(&format!(" (agreed to: {})", d.covers.join("; ")));
                        }
                    }
                    None => line.push_str(&format!(
                        "; my reading: \"{}\" (no matching message)",
                        d.words
                    )),
                }
            }
            if let Some(why) = &self.why {
                line.push_str(&format!("; why: {why}"));
            }
            if let Some(s) = self.request().and_then(|d| d.source.as_ref()) {
                line.push_str(&format!("; report to {} in {}", s.who, s.session));
            }
        }
        if !covers.is_empty() {
            let scope = if open { "covers" } else { "historical covers" };
            line.push_str(&format!("; {scope}: {}", covers.join("; ")));
            if !finished.is_empty() {
                line.push_str(&format!("; agreed work done: {}", finished.join("; ")));
            }
        }
        if !self.needs.is_empty() {
            line.push_str(if open {
                "; wait for answers before starting"
            } else {
                "; unanswered questions at closure"
            });
            if whole {
                for n in &self.needs {
                    line.push_str(&format!(
                        "; {} by {}: {} (without an answer: {})",
                        n.of, n.by, n.question, n.if_no_answer
                    ));
                }
            }
        }
        if !open {
            let outcome = body["status"].as_str().unwrap_or("closed");
            let at = body["closedAt"]
                .as_str()
                .map_or(String::new(), |at| format!(" at {at}"));
            return json!({
                "state":"closed", "covers":[],
                "decision":format!("closed as {outcome}{at}; historical decision: {line}; no current scope")
            });
        }
        if self.request().is_some()
            && self
                .decisions
                .last()
                .is_some_and(|d| d.state == State::Talking)
        {
            line = format!(
                "Discussion scope: answering questions and explaining the proposal are permitted without a go. \
                 An explanation says what people would do and what would happen, not just the parts, \
                 build status, or a request for a go. \
                 A go is needed to do the proposed work. {line}"
            );
        }
        json!({"state":state,"covers":covers,"decision":line})
    }
}

pub(crate) fn view(body: &Value, whole: bool) -> Value {
    match Ask::read(body) {
        Ok(Some(ask)) => ask.view(body, whole),
        Ok(None) => json!({}),
        Err(_) if ouro_arc::lifecycle_open(ouro_arc::KIND_OBLIGATIONS, body) == Some(false) => {
            json!({
                "state":"closed", "covers":[],
                "decision":"closed ask with unreadable historical decision: no current scope; inspect the promise with arc_query"
            })
        }
        Err(_) => {
            json!({"decision":"unreadable decision: no go; inspect the promise with arc_query"})
        }
    }
}

pub(crate) fn annotate(reply: &mut Value, body: &Value) {
    if let (Some(fields), Value::Object(decision)) = (reply.as_object_mut(), view(body, true)) {
        fields.extend(decision);
    }
}

/// Which steps of `body` can be worked on now. An older ask has no decision, so all of its can.
pub(crate) fn agreed(body: &Value) -> impl Fn(&str) -> bool + use<> {
    let ask = Ask::read(body);
    move |step| match &ask {
        Ok(Some(ask)) => ask.ready(step),
        Ok(None) => true,
        Err(_) => false,
    }
}

pub(crate) fn has_work(body: &Value) -> bool {
    match Ask::read(body) {
        Ok(Some(ask)) => steps_left(body).iter().any(|s| ask.ready(s)),
        Ok(None) => true,
        Err(_) => false,
    }
}

/// Finishing a task is not evidence for an uncovered part of a person's request.
pub(crate) fn can_keep(body: &Value) -> bool {
    match Ask::read(body) {
        Ok(Some(ask)) => {
            ask.ready_since_ms.is_some() && steps_left(body).iter().all(|s| ask.ready(s))
        }
        Ok(None) => true,
        Err(_) => false,
    }
}

/// A result sent while the ask was parked, or to a different chat, doesn't tell
/// the requester what happened after they said go.
pub(crate) fn task_told(arc: &ArcStore, body: &Value, by: &str) -> bool {
    if !can_keep(body) {
        return false;
    }
    let Ok(Some(ask)) = Ask::read(body) else {
        return true;
    };
    let Ok(Some(task)) = arc.get_scheduled_task(by) else {
        return false;
    };
    let Some((sense, chat)) = crate::heart::scheduler::reminder_target(&task.body) else {
        return false;
    };
    let target = format!("{sense}:{chat}");
    let from = format!("scheduled:{by}");
    let span = Span {
        session: Some(&target),
        own: true,
        ..Span::default()
    };
    arc.timeline(&span).is_ok_and(|messages| {
        messages.iter().any(|m| {
            m.key.starts_with("tool:send_message:")
                && sender_of(&m.key) == Some(from.as_str())
                && ask.told_by(arc, m)
        })
    })
}
