use super::*;
use crate::heart::obligations::ask::{Ask, Decision, Need, Source, State};
use crate::proprioception::{now_board::session_of, peer_board::is_agent};
use ouro_core::Trust;

fn flag(input: &Value, key: &str) -> Result<bool, String> {
    match input[key] {
        Value::Null => Ok(false),
        Value::Bool(b) => Ok(b),
        _ => Err(format!("`{key}` must be true or false")),
    }
}

fn names(input: &Value, key: &str) -> Result<Vec<String>, String> {
    if input[key].is_null() {
        return Ok(Vec::new());
    }
    let names: Vec<String> = serde_json::from_value(input[key].clone())
        .map_err(|_| format!("`{key}` is a list of names"))?;
    Ok(names.into_iter().filter(|s| !s.trim().is_empty()).collect())
}

fn needs(input: &Value) -> Result<Vec<Need>, String> {
    if input["needs"].is_null() {
        return Ok(vec![]);
    }
    let needs: Vec<Need> = serde_json::from_value(input["needs"].clone())
        .map_err(|e| format!("give each question's `of`, `by` and `if_no_answer`: {e}"))?;
    for n in &needs {
        if [&n.question, &n.of, &n.by, &n.if_no_answer]
            .iter()
            .any(|s| s.trim().is_empty())
        {
            return Err("fill in `question`, `of`, `by` and `if_no_answer` for each need".into());
        }
    }
    Ok(needs)
}

fn said(payload: &Value) -> String {
    match payload["params"]["content_blocks"].as_array() {
        Some(blocks) => blocks
            .iter()
            .filter(|b| b["kind"] == "text")
            .filter_map(|b| b["text"].as_str())
            .collect::<Vec<_>>()
            .join("\n"),
        None => payload["message"].as_str().unwrap_or_default().to_string(),
    }
}

impl MemoryTools {
    pub(super) fn has_quote(&self, who: &str, words: &str) -> Result<bool, String> {
        let friends = BundleFriends::new(&self.bundle_root).records();
        let person = friends.iter().find(|p| p.id == who);
        self.store
            .find_message(
                who,
                None,
                |transport, sender, tenant| {
                    person.is_some_and(|p| {
                        p.external_ids
                            .iter()
                            .any(|e| e.matches(transport, sender, tenant))
                    })
                },
                |_, payload| (said(payload).trim() == words).then_some(()),
            )
            .map(|m| m.is_some())
            .map_err(|e| e.to_string())
    }

    /// A reference selects a candidate, never a decision. Match the whole message:
    /// "do it" is a substring of "don't do it". Without an id only the person's
    /// latest message here is a candidate, never a yes in some other conversation.
    fn source(
        &self,
        who: &str,
        words: &str,
        message: Option<&str>,
        ctx: &ToolContext,
    ) -> Result<Option<Source>, String> {
        let friends = BundleFriends::new(&self.bundle_root).records();
        let person = friends
            .iter()
            .find(|p| p.id == who)
            .ok_or_else(|| format!("no readable friend record for `{who}`"))?;
        if is_agent(person) {
            return Err(format!(
                "{} is an agent; use `promise` alone for my own commitment",
                person.name
            ));
        }
        if person.trust_level == Trust::Stranger || person.revoked() {
            return Err(format!(
                "{} cannot start a turn; no decision recorded",
                person.name
            ));
        }
        let key = match message {
            Some(id) => {
                let rows = self
                    .store
                    .moments_named(id, None)
                    .map_err(|e| e.to_string())?;
                let mut received = rows.into_iter().filter(|m| m.kind == MomentKind::Received);
                let Some(m) = received.next() else {
                    return Ok(None);
                };
                if received.next().is_some() {
                    return Err(format!(
                        "`{id}` names several messages; give the unique journal key"
                    ));
                }
                Some(m.key)
            }
            None => None,
        };
        self.store
            .find_message_with_key(
                who,
                None,
                |transport, sender, tenant| {
                    let mut people = friends.iter().filter(|p| {
                        p.external_ids
                            .iter()
                            .any(|e| e.matches(transport, sender, tenant))
                    });
                    people.next().is_some_and(|p| p.id == who) && people.next().is_none()
                },
                |id, transport, at_ms, payload| {
                    let session = session_of(transport, payload)?;
                    if key
                        .as_deref()
                        .map_or(session != ctx.session_id, |k| id != k)
                    {
                        return None;
                    }
                    let params = &payload["params"];
                    if matches!(
                        transport,
                        "mcp" | "a2a" | "scheduler" | "habit" | "subagent"
                    ) || !params["transport_meta"]["relay"].is_null()
                        || payload["refused"] == true
                    {
                        return Some(None);
                    }
                    Some((said(payload) == words).then(|| Source {
                        who: who.into(),
                        message: id.into(),
                        session,
                        at_ms,
                    }))
                },
            )
            .map(Option::flatten)
            .map_err(|e| e.to_string())
    }

    pub(super) fn new_ask(
        &self,
        input: &Value,
        ctx: &ToolContext,
        friend: &str,
        steps: &[Value],
    ) -> Result<Ask, String> {
        let mut ask = Ask {
            owners: vec![],
            reversible: flag(input, "reversible")?,
            needs: needs(input)?,
            why: optional_str(input, "why")?.map(bounded_text),
            ready_since_ms: None,
            decisions: Vec::new(),
        };
        self.record_decision(&mut ask, input, ctx, friend, steps)?;
        ask.update_readiness(steps, self.clock.now_ms());
        Ok(ask)
    }

    fn record_decision(
        &self,
        ask: &mut Ask,
        input: &Value,
        ctx: &ToolContext,
        friend: &str,
        plan: &[Value],
    ) -> Result<(), String> {
        let opening = ask.decisions.is_empty();
        let owners = names(input, "owners")?;
        if !owners.is_empty() {
            if !ask.owners.is_empty() {
                return Err("a decision can't replace the owners of this ask".into());
            }
            let roster = FriendRoster::load(&self.bundle_root);
            for name in owners {
                let id = roster.resolve_reference(&name)?.id;
                if !ask.owners.contains(&id) {
                    ask.owners.push(id);
                }
            }
        }
        let who = match optional_str(input, "who")? {
            Some(who) => {
                FriendRoster::load(&self.bundle_root)
                    .resolve_reference(who)?
                    .id
            }
            None => friend.to_string(),
        };
        if ask.request().is_none() && who != friend {
            return Err(
                "open with the requester's words, then `decide` with the other person's".into(),
            );
        }
        let mut state = match optional_str(input, "state")? {
            Some(state) => serde_json::from_value::<State>(json!(state))
                .map_err(|_| "use `talking`, `go`, `later` or `stopped` for `state`")?,
            None if opening => State::Talking,
            None => return Err("give the person's new `state` and `words`".into()),
        };
        let words = input["words"]
            .as_str()
            .filter(|s| !s.trim().is_empty())
            .ok_or("give `words`: the person's whole message, including any limits")?;
        let message = optional_str(input, "message")?;
        let standing = flag(input, "standing")?;
        if !opening && ask.request().is_none() && standing {
            return Err("give the requester's own message before citing a standing go".into());
        }
        let mut covers = names(input, "covers")?;
        if standing && (state != State::Go || message.is_none()) {
            return Err("a standing go needs the original `message`, `words` and `covers`".into());
        }
        if !opening && who != friend && !ask.owners.contains(&who) {
            return Err(format!("`{who}` isn't an owner of this work or its money"));
        }
        let source = self.source(&who, words, message, ctx)?;
        if source.is_none() || !words.chars().any(char::is_alphanumeric) {
            if !opening
                && ask
                    .decisions
                    .last()
                    .is_some_and(|d| d.state != State::Talking)
            {
                return Err("no matching words from that person; give the complete message and its id. The saved decision hasn't changed".into());
            }
            state = State::Talking;
            covers.clear();
        }
        if state == State::Go {
            if !ask.owners.contains(&who) {
                return Err(format!(
                    "`{who}` isn't a recorded owner; name whose thing or money this is when opening the ask"
                ));
            }
            let mut seen = std::collections::HashSet::new();
            if covers.is_empty()
                || covers.iter().any(|name| {
                    !seen.insert(name)
                        || plan
                            .iter()
                            .filter(|s| {
                                s["step"].as_str() == Some(name.as_str()) && s["done"].is_null()
                            })
                            .count()
                            != 1
                })
            {
                return Err(
                    "`covers` must name the exact unfinished steps agreed to, once each".into(),
                );
            }
        } else if !covers.is_empty() {
            return Err("only a `go` covers steps; leave `covers` out".into());
        }
        if let Some(s) = &source {
            if ask
                .decisions
                .iter()
                .filter_map(|d| d.source.as_ref())
                .any(|old| old.message == s.message)
            {
                return Err(
                    "this message already has a decision; a reference can't change its scope"
                        .into(),
                );
            }
            let initial_standing =
                standing && matches!(&ask.decisions[..], [d] if d.state == State::Talking);
            let newest = ask
                .decisions
                .iter()
                .filter_map(|d| d.source.as_ref())
                .max_by_key(|s| s.at_ms);
            if let Some(previous) = newest
                && !initial_standing
                && (s.at_ms < previous.at_ms
                    || (s.at_ms == previous.at_ms
                        && self
                            .store
                            .inbound_sequence(&s.message)
                            .map_err(|e| e.to_string())?
                            <= self
                                .store
                                .inbound_sequence(&previous.message)
                                .map_err(|e| e.to_string())?))
            {
                return Err(
                    "that message predates the saved decision; give the newer message".into(),
                );
            }
        }
        ask.decisions.push(Decision {
            state,
            words: words.to_string(),
            source,
            covers,
            standing: standing && state == State::Go,
        });
        Ok(())
    }

    pub(super) fn decide(&self, input: &Value, ctx: &ToolContext) -> Result<String, String> {
        let (kind, record) = self.find_promise(input)?;
        let mut body = record.body;
        if body["status"] != ASKED {
            return Err("`decide` needs an open ask; use `open` with the person's words".into());
        }
        if !input["reversible"].is_null() {
            return Err("set `reversible` on `open`, before anyone agrees".into());
        }
        let mut ask = Ask::read(&body)?
            .ok_or("this older ask has no recorded owners; open a sourced ask first")?;
        let before = ask::agreed(&body);
        if !input["needs"].is_null() {
            ask.needs = needs(input)?;
        }
        if optional_str(input, "state")?.is_some() || input["needs"].is_null() {
            let steps = steps(input)?;
            if !steps.is_empty() {
                if !body["steps"].as_array().is_some_and(Vec::is_empty) {
                    return Err(
                        "a decision can't rewrite the plan; name its agreed steps in `covers`"
                            .into(),
                    );
                }
                body["steps"] = json!(steps);
            }
            let friend = body["origin"]["friendId"]
                .as_str()
                .ok_or("missing requester")?;
            self.record_decision(
                &mut ask,
                input,
                ctx,
                friend,
                body["steps"].as_array().ok_or("missing plan")?,
            )?;
            if body["words"].is_null()
                && let Some(request) = ask.request()
                && let Some(source) = &request.source
            {
                body["words"] = json!(request.words);
                body["origin"]["key"] = json!(source.session);
                body["origin"]["channel"] = json!(
                    source
                        .session
                        .split_once(':')
                        .map_or("session", |(channel, _)| channel)
                );
            }
        }
        let now_ms = self.clock.now_ms();
        ask.update_readiness(body["steps"].as_array().ok_or("missing plan")?, now_ms);
        body["ask"] = json!(ask);
        body["updatedAt"] = json!(format_iso8601_utc(now_ms));
        // A step can be agreed long after its ask came to a card, so this is when it gets its row.
        let mut named = self.name_parts(&record.id, &mut body, &|step| !before(step))?;
        named.notes.extend(rows::Cards::default().changed(
            &self.bundle_root,
            &body,
            &before,
            &self.others_rows(&record.id, true)?,
        ));
        self.store
            .cas_update(kind, &record.id, record.generation, &body)
            .map_err(|e| e.to_string())?;
        self.after_write();
        let mut reply = ask.view(&body, true);
        reply["id"] = json!(record.id);
        self.card_updates(&mut reply, &body, &named);
        Ok(self.redacted_json(&reply))
    }

    pub(super) fn ask(&self, input: &Value, ctx: &ToolContext) -> Result<String, String> {
        let (kind, record) = self.find_promise(input)?;
        let query = optional_str(input, "query")?
            .or_else(|| title(&record.body))
            .ok_or("give `query` to look up what was tried before asking")?;
        let matches = self.recall_memory(&json!({"query":query}), ctx, Some((kind, &record.id)))?;
        let mut reply = ask::view(&record.body, true);
        reply["id"] = json!(record.id);
        reply["needs"] = record.body["ask"]["needs"].clone();
        reply["steps"] = record.body["steps"].clone();
        reply["related"] = matches["hits"].clone();
        reply["next"] = if reply["state"] == "closed" {
            json!(
                "Closed ask: these steps and questions are historical, not work to resume. Check related references for context. Nothing was sent."
            )
        } else {
            json!(
                "Check these references and what's already been tried before asking. Nothing was sent."
            )
        };
        Ok(self.redacted_json(&reply))
    }
}
