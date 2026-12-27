//! The decision lives with the ask. Its lifecycle (`asked`, `kept`, ...) is separate:
//! a person can put work off or stop it without a result closing it as kept.

use super::steps_left;
use ouro_arc::format_iso8601_utc;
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
    /// The first entry is the request, even when the same message also said go.
    pub decisions: Vec<Decision>,
}

impl Ask {
    pub fn read(body: &Value) -> Result<Option<Self>, String> {
        let Some(value) = body.get("ask") else {
            return Ok(None);
        };
        Self::deserialize(value).map(Some).map_err(|e| {
            format!("I can't read this ask's decision: {e}. Inspect it with arc_query")
        })
    }

    pub fn request(&self) -> Option<&Source> {
        self.decisions.first()?.source.as_ref()
    }

    pub fn told_in(&self, session: &str, at: u64) -> bool {
        self.request().is_some_and(|s| s.session == session)
            && self
                .decisions
                .iter()
                .filter_map(|d| d.source.as_ref())
                .all(|s| at > s.at_ms)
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
        let covers: Vec<_> = body["steps"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|s| s["step"].as_str())
            .filter(|s| self.covers(s))
            .collect();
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
                "still talking: wait before doing more".to_string()
            }
            State::Talking => "still talking: nothing's been started".to_string(),
            State::Later => "later: wait for a new go".to_string(),
            State::Stopped => "stopped: don't resume on a result".to_string(),
            State::Go if covers.is_empty() => {
                state = State::Talking;
                "still talking: waiting for the other owners".to_string()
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
            if let Some(s) = self.request() {
                line.push_str(&format!("; report to {} in {}", s.who, s.session));
            }
        }
        if !covers.is_empty() {
            line.push_str(&format!("; covers: {}", covers.join("; ")));
        }
        if !self.needs.is_empty() {
            line.push_str("; wait for answers before starting");
            if whole {
                for n in &self.needs {
                    line.push_str(&format!(
                        "; {} by {}: {} (without an answer: {})",
                        n.of, n.by, n.question, n.if_no_answer
                    ));
                }
            }
        }
        json!({"state":state,"covers":covers,"decision":line})
    }
}

pub(crate) fn view(body: &Value, whole: bool) -> Value {
    match Ask::read(body) {
        Ok(Some(ask)) => ask.view(body, whole),
        Ok(None) => json!({}),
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
            let left = steps_left(body);
            ask.needs.is_empty()
                && ask.decisions.last().is_some_and(|d| d.state == State::Go)
                && left.iter().all(|s| ask.covers(s))
        }
        Ok(None) => true,
        Err(_) => false,
    }
}

/// A result sent while the ask was parked, or to a different chat, doesn't tell
/// the requester what happened after they said go.
pub(crate) fn task_told(arc: &ouro_arc::ArcStore, body: &Value, by: &str) -> bool {
    if !can_keep(body) {
        return false;
    }
    let Ok(Some(ask)) = Ask::read(body) else {
        return true;
    };
    let Ok(Some(task)) = arc.get_scheduled_task(by) else {
        return false;
    };
    let t = task.body;
    let (Some(sense), Some(chat), Some(at)) =
        (t.target_sense, t.target_conversation_id, t.last_run_ms)
    else {
        return false;
    };
    ask.told_in(&format!("{sense}:{chat}"), at)
}
