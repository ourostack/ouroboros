//! What the owner said yes to, shown in their own chat and to the turn that settles the next ask.

use super::{DaemonTools, blank_field, required_str};
use crate::heart::family_reviews;
use ouro_arc::{Agreed, ArcError, Yes};
use ouro_core::{Effect, ToolContext, ToolDescriptor, Trust};
use ouro_mind::prompt::neutralize_turn_context_tags;
use serde_json::{Value, json};

/// The most reasons, and yeses for each, that a turn is shown at once, the latest first. Chosen
/// 2027-01-02 for #6565, not measured.
const SHOWN: usize = 30;
const YESES_SHOWN: usize = 5;

pub(super) fn descriptor() -> ToolDescriptor {
    ToolDescriptor::new(
        "agreed_reasons",
        "What your owner agreed you may tell or give other people, and their reason for each: only in their own chat with you. {} lists it, with how often you asked them, went ahead by a reason and were put right, for the last 30 days and the 30 before. Keep a yes they give you unasked: `owner_said`, `thing`, `who_for` and the `reason`. When they say why about a yes that has no reason, give its `id` and the `reason`. When they take one back, `take_back` with its `id`, and the `yes` if they mean only one. When they say you shouldn't have gone by a reason, `put_right` with its `id`: you ask about it again. A yes to a question from `family_request` is kept there.",
        json!({
            "type": "object",
            "additionalProperties": false,
            "properties": {
                "id": {"type": "string", "description": "A reason's id, as listed."},
                "owner_said": {"type": "string", "description": "Their exact words."},
                "thing": {"type": "string", "description": "What they said yes to."},
                "who_for": {"type": "string", "description": "Who it is for, by name."},
                "reason": {"type": "string", "description": "Why they're fine with it, as they put it, so that it can be held against the next ask. Never guess it: ask them."},
                "take_back": {"type": "boolean"},
                "yes": {"type": "integer", "description": "With `take_back`: the one yes, as listed."},
                "put_right": {"type": "boolean"}
            }
        }),
    )
    .with_effect(Effect::Write, false)
    .needing(Trust::Family)
    .in_chat()
}

fn day(at_ms: u64) -> String {
    let at = jiff::Timestamp::from_millisecond(at_ms.cast_signed()).unwrap_or_default();
    at.strftime("%Y-%m-%d").to_string()
}

/// A reason with its latest yeses, which `next` says how to go by.
fn shown(agreed: &Agreed, next: &str) -> Value {
    // told: `older_not_shown` says how many.
    let yeses: Vec<_> = (agreed.yeses.iter().rev().take(YESES_SHOWN))
        .map(|y| {
            json!({
                "yes": y.at_ms, "day": day(y.at_ms), "they_said": y.words, "to": y.thing,
                "who_for": y.who_for,
            })
        })
        .collect();
    let mut row = json!({
        "id": agreed.id, "reason": agreed.reason, "agreed_times": agreed.times(),
        "next": next, "yeses": yeses,
    });
    let older = agreed.yeses.len().saturating_sub(YESES_SHOWN);
    if older > 0 {
        row["older_not_shown"] = json!(older);
    }
    if let Some(at) = agreed.put_right_at_ms {
        row["put_right_on"] = json!(day(at));
    }
    row
}

fn next(agreed: &Agreed) -> &'static str {
    if agreed.may_go_ahead() {
        "go ahead"
    } else {
        "ask"
    }
}

fn error(e: ArcError) -> String {
    format!("Could not read or save what the owner agreed to: {e}")
}

impl DaemonTools {
    /// Whether this turn answers the owner where nobody else reads it.
    pub(super) fn in_owners_chat(&self, ctx: &ToolContext) -> bool {
        self.family_board(ctx)
            && self.answers_owner(ctx)
            && self
                .store
                .as_ref()
                .is_some_and(|arc| family_reviews::is_one_to_one(arc, &ctx.session_id))
    }

    pub(super) fn answers_owner(&self, ctx: &ToolContext) -> bool {
        self.host()
            .is_some_and(|h| h.answers_owner(&ctx.session_id))
    }

    /// The kept yeses that could speak for an ask from `chat`, whose least trusted reader is
    /// `lowest`. Family needs none. For somebody the owner hardly knows, no reason carries over:
    /// only what they said yes to for that very chat counts, and it is still asked about.
    pub(super) fn agreed_for(
        &self,
        lowest: Option<Trust>,
        chat: Option<&str>,
    ) -> ouro_arc::Result<Value> {
        let Some(store) = self.store.as_ref() else {
            return Ok(Value::Null);
        };
        if lowest.is_some_and(|t| t >= Trust::Family) {
            return Ok(Value::Null);
        }
        let friends = lowest.is_some_and(|t| t >= Trust::Friend);
        let mut rows = Vec::new();
        for mut agreed in store.agreed()? {
            if friends {
                if agreed.reason.is_some() {
                    rows.push(shown(&agreed, next(&agreed)));
                }
                continue;
            }
            (agreed.yeses).retain(|y| chat.is_some() && y.chat.as_deref() == chat);
            if !agreed.yeses.is_empty() {
                rows.push(shown(&agreed, "ask"));
            }
        }
        let not_shown = rows.len().saturating_sub(SHOWN);
        // told: the last row says how many.
        rows.truncate(SHOWN);
        if not_shown > 0 {
            rows.push(json!({"older_reasons_not_shown": not_shown}));
        }
        Ok(json!(rows))
    }

    pub(super) fn agreed_reasons(
        &self,
        input: &Value,
        ctx: &ToolContext,
    ) -> Result<String, String> {
        if !self.in_owners_chat(ctx) {
            return Err("What your owner agreed to is only for their own chat with you. Don't bring it up here.".into());
        }
        let store = self.store.as_ref().ok_or("The store is unavailable.")?;
        let now = self.clock.now_ms();
        let given = |key: &str| input.get(key).is_some_and(|v| !blank_field(v));
        let clean = |key| required_str(input, key).map(|s| self.redactor.redact(s));
        let gone = || "No kept reason has that `id`. {} lists them.".to_string();
        let said = if given("take_back") || given("put_right") {
            let id = required_str(input, "id")?;
            let (take_back, put_right) = (input["take_back"] == true, input["put_right"] == true);
            if take_back == put_right {
                return Err("Give `take_back` or `put_right` as true, one of them.".into());
            }
            if put_right {
                if !store.put_right(id, now).map_err(error)? {
                    return Err(gone());
                }
                json!({"id": id, "next": "ask"})
            } else {
                let yes = match &input["yes"] {
                    v if blank_field(v) => None,
                    v => Some(v.as_u64().ok_or("Give `yes` as listed.")?),
                };
                if !store.take_back_yes(id, yes).map_err(error)? {
                    return Err("No such yes is kept. {} lists them.".into());
                }
                json!({"id": id, "taken_back": true})
            }
        } else if given("owner_said") {
            let who_for = clean("who_for")?;
            let yes = Yes {
                words: clean("owner_said")?,
                thing: clean("thing")?,
                who_for: vec![who_for],
                chat: None,
                at_ms: now,
            };
            let reason = given("reason").then(|| clean("reason")).transpose()?;
            let id = given("id").then(|| required_str(input, "id")).transpose()?;
            let kept = store.keep_yes(yes, reason.as_deref(), id).map_err(error)?;
            self.kept(&kept)
        } else if given("id") {
            let reason = clean("reason")?;
            let id = required_str(input, "id")?;
            let kept = store.give_reason(id, &reason).map_err(error)?;
            self.kept(&kept.ok_or_else(gone)?)
        } else if input
            .as_object()
            .is_none_or(|all| all.values().all(blank_field))
        {
            let all = store.agreed().map_err(error)?;
            let (month, before) = store.agreed_counts(now).map_err(error)?;
            // told: `not_shown` says how many.
            let rows: Vec<_> = (all.iter().take(SHOWN))
                .map(|a| shown(a, next(a)))
                .collect();
            json!({
                "agreed": rows, "not_shown": all.len().saturating_sub(SHOWN),
                "last_30_days": month, "the_30_before": before,
            })
        } else {
            return Err("Nothing was kept. Give `owner_said` with `thing` and `who_for` to keep a yes, or an `id` with `reason`, `take_back` or `put_right`.".into());
        };
        let said = self.redactor.redact_json(&said);
        Ok(neutralize_turn_context_tags(&said).into_owned())
    }

    /// What a turn is told of a yes it just kept.
    pub(super) fn kept(&self, agreed: &Agreed) -> Value {
        let mut kept = json!({"id": agreed.id, "reason": agreed.reason});
        if agreed.reason.is_none() {
            kept["note"] = json!(
                "They gave no reason, so this yes speaks for nothing else. Ask them why in their own chat, in one short line, and give the answer to `agreed_reasons` with this `id` and the `reason`."
            );
        }
        kept
    }
}
