//! Doctor's `opening` line: the tokens loaded before a person's first word, by part.

use crate::doctor_report::Line;
use ouro_daemon::nerves::imessage_health::age_text;
use ouro_daemon::nerves::opening::{Kind, OPENING_TOKENS_LIMIT, Opening};
use serde_json::{Value, json};

/// The latest count for `data`. `None` until a chat turn has been counted.
pub(crate) fn report(bundle_root: &std::path::Path, now_ms: u64) -> Option<Value> {
    let opening = Opening::read(bundle_root)?;
    let mut data = json!(opening);
    data["total"] = json!(opening.total());
    data["age_ms"] = json!(now_ms.saturating_sub(opening.at_ms));
    Some(data)
}

/// The line for [`report`]'s `data`.
pub(crate) fn line(data: &Value) -> Option<Line> {
    let opening: Opening = serde_json::from_value(data.clone()).ok()?;
    let total = opening.total();
    let age = age_text(data["age_ms"].as_u64().unwrap_or(0));
    let (model, parts) = (&opening.model, by_part(&opening));
    let on = match opening.engine.as_str() {
        engine if engine == ouro_core::build::identity() => String::new(),
        "" => " by an older release".into(),
        engine => format!(" by {engine}, which isn't this build"),
    };
    let how = match opening.scale {
        // Those kept a backup's count as the usual model's.
        Some(_) if opening.engine.is_empty() => {
            format!("counted {age} ago{on}, maybe as a backup model counts them")
        }
        Some(_) => format!("as {model} counts them, {age} ago{on}"),
        None => format!("estimated {age} ago{on}, as {model} has counted no short chat yet"),
    };
    let says = format!(
        "{} tokens load before a person's first word, {how}: {parts}",
        grouped(total)
    );
    let over = total.saturating_sub(OPENING_TOKENS_LIMIT);
    if over == 0 {
        return Some(Line::green("opening", says));
    }
    Some(Line {
        area: "opening".into(),
        ok: false,
        says: format!(
            "{} over {}. {says}",
            grouped(over),
            grouped(OPENING_TOKENS_LIMIT)
        ),
        fix: Some(fix(&opening, over)),
        actor: Some("agent-runnable".into()),
        problem: Some("opening_over_limit".into()),
        ..Line::default()
    })
}

/// Each kind's tokens, largest first, with its three largest parts.
fn by_part(opening: &Opening) -> String {
    let kinds = [
        (Kind::Engine, "engine text"),
        (Kind::Own, "your own files"),
        (Kind::Skills, "skills"),
        (Kind::Tools, "tools"),
        (Kind::Board, "now board"),
        (Kind::Turn, "the turn's own context"),
    ];
    let mut groups: Vec<(u64, String)> = Vec::new();
    for (kind, name) in kinds {
        let mut parts: Vec<_> = opening.parts.iter().filter(|p| p.kind == kind).collect();
        parts.sort_by_key(|p| std::cmp::Reverse(p.tokens));
        let sum = parts.iter().map(|p| p.tokens).sum();
        let mut says = format!("{name} {}", grouped(sum));
        if matches!(kind, Kind::Own | Kind::Tools) && !parts.is_empty() {
            let most = parts.iter().take(3);
            let most: Vec<_> = most
                .map(|p| format!("{} {}", p.name, grouped(p.tokens)))
                .collect();
            says.push_str(&format!(" ({})", most.join(", ")));
        }
        groups.push((sum, says));
    }
    groups.sort_by_key(|(sum, _)| std::cmp::Reverse(*sum));
    let says: Vec<_> = groups.into_iter().map(|(_, says)| says).collect();
    says.join("; ")
}

/// What would move out, from the largest part the agent decides on, until it makes up `over`.
fn fix(opening: &Opening, over: u64) -> String {
    let movable = |p: &&ouro_daemon::nerves::opening::Part| match p.kind {
        Kind::Own | Kind::Skills | Kind::Board => p.tokens > 0,
        Kind::Tools => opening.own_front && !matches!(p.name.as_str(), "rest" | "find_tools"),
        Kind::Engine | Kind::Turn => false,
    };
    let mut parts: Vec<_> = opening.parts.iter().filter(movable).collect();
    parts.sort_by_key(|p| std::cmp::Reverse(p.tokens));
    let mut left = over;
    let mut moves = Vec::new();
    for p in parts {
        if left == 0 {
            break;
        }
        left = left.saturating_sub(p.tokens);
        let (name, tokens) = (&p.name, grouped(p.tokens));
        moves.push(match p.kind {
            Kind::Skills => format!("remove skills you don't use ({tokens})"),
            Kind::Board => format!("lower `context.nowBoardHours` in agent.json ({tokens})"),
            Kind::Tools => format!(
                "take {name} out of `frontTools` in agent.json, where find_tools still finds it ({tokens})"
            ),
            _ => format!("move what only some chats need from {name} into a skill ({tokens})"),
        });
    }
    if left > 0 {
        moves.push(format!(
            "tell ourostack/ouroboros that {} of this is the engine's own",
            grouped(left)
        ));
    }
    let context =
        |p: &&ouro_daemon::nerves::opening::Part| matches!(p.kind, Kind::Board | Kind::Turn);
    let context = opening.parts.iter().filter(context).map(|p| p.tokens).sum();
    // An older release may have left nothing out.
    let why = match opening.engine.is_empty() {
        true => String::new(),
        false => format!(
            "What can wait is left out where there is no room: the {} that every turn carries \
             leave too little for the {} of this one's own. ",
            grouped(opening.total() - context),
            grouped(context)
        ),
    };
    format!(
        "{why}To bring it down: {}. The next chat's count shows the change",
        moves.join("; ")
    )
}

/// `n` with a comma between thousands.
fn grouped(n: u64) -> String {
    match n / 1_000 {
        0 => n.to_string(),
        thousands => format!("{},{:03}", grouped(thousands), n % 1_000),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ouro_daemon::nerves::opening::Part;

    fn data(soul: u64, own_front: bool) -> Value {
        let part = |kind, name: &str, tokens| Part {
            kind,
            name: name.into(),
            tokens,
        };
        let opening = Opening {
            at_ms: 0,
            model: "synthetic-1".into(),
            own_front,
            engine: ouro_core::build::identity(),
            scale: Some(1.0),
            parts: vec![
                part(Kind::Own, "psyche/SOUL.md", soul),
                part(Kind::Own, "psyche/LORE.md", 1_000),
                part(Kind::Skills, "skills", 2_000),
                part(Kind::Engine, "engine text", 1_600),
                part(Kind::Tools, "shell", 4_400),
                part(Kind::Tools, "find_tools", 1_500),
                part(Kind::Board, "now board", 1_200),
                part(Kind::Turn, "turn context", 300),
            ],
        };
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("state")).unwrap();
        std::fs::write(
            dir.path().join("state/opening.json"),
            json!(opening).to_string(),
        )
        .unwrap();
        report(dir.path(), 7_200_000).unwrap()
    }

    #[test]
    fn an_opening_at_the_limit_is_green_and_said_by_part() {
        let line = line(&data(8_000, false)).unwrap();
        assert!(line.ok);
        assert_eq!(
            line.says,
            "20,000 tokens load before a person's first word, as synthetic-1 counts them, 2 h ago: \
             your own files 9,000 (psyche/SOUL.md 8,000, psyche/LORE.md 1,000); \
             tools 5,900 (shell 4,400, find_tools 1,500); skills 2,000; engine text 1,600; \
             now board 1,200; the turn's own context 300"
        );
    }

    #[test]
    fn doctor_says_which_model_counted() {
        use ouro_core::{
            CancelToken, ModelError, ModelEvent, ModelExecutor, ModelRequest, ModelStream,
            StopReason, Trust, Usage,
        };
        use ouro_providers::{FailoverChain, FailoverEntry};
        use std::sync::Arc;
        /// Counts each request as so many tokens, or is out.
        struct Counts(Option<u64>);
        impl ModelExecutor for Counts {
            fn complete(
                &self,
                _: &ModelRequest,
                _: &CancelToken,
            ) -> Result<ModelStream, ModelError> {
                let out = || ModelError::Unavailable("made-up outage".into());
                let usage = Usage {
                    input_tokens: self.0.ok_or_else(out)?,
                    ..Usage::default()
                };
                let said = [
                    ModelEvent::TextDelta("Fine.".into()),
                    ModelEvent::Usage(usage),
                    ModelEvent::Stop(StopReason::EndTurn),
                ];
                Ok(Box::new(said.into_iter().map(Ok)))
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("kit.ouro");
        std::fs::create_dir_all(root.join("psyche")).unwrap();
        let lane = json!({"provider": "synthetic", "model": "synthetic-1"});
        let agent = json!({"name": "kit", "outward": lane, "inner": lane});
        std::fs::write(root.join("agent.json"), agent.to_string()).unwrap();
        std::fs::write(root.join("psyche/SOUL.md"), "Kind.").unwrap();
        let daemon = ouro_daemon::Daemon::open(&root).unwrap();
        let says = |session: &str, usual: Option<u64>| {
            let entry = |provider: &str, model: &str, counts| {
                FailoverEntry::new("outward", provider, model, Arc::new(Counts(counts)))
            };
            let entries = vec![
                entry("synthetic", "synthetic-1", usual),
                entry("other", "stand-in-1", Some(12_000)),
            ];
            let sink = Arc::new(ouro_core::telemetry::NullSink);
            let chain = FailoverChain::new("outward", entries, sink, daemon.clock()).unwrap();
            let mut request = ouro_daemon::TurnRequest::new(session, "Hi");
            request.trust = Trust::Family;
            daemon.run_turn(&request, &chain).unwrap();
            Some(line(&report(&root, daemon.clock().now_ms())?).unwrap())
        };
        assert!(
            says("cli:a", None).is_none(),
            "a stand-in's count is no news of the usual model"
        );
        for (session, usual) in [("cli:b", Some(22_000)), ("cli:c", None)] {
            let line = says(session, usual).unwrap();
            assert!(!line.ok, "{}", line.says);
            assert!(
                line.says.contains("as synthetic-1 counts them"),
                "{}",
                line.says
            );
        }
    }

    #[test]
    fn an_opening_nobody_counted_is_called_an_estimate() {
        let mut data = data(8_000, false);
        data["scale"] = Value::Null;
        let says = line(&data).unwrap().says;
        assert!(
            says.contains("estimated 2 h ago, as synthetic-1 has counted no short chat yet"),
            "{says}"
        );
        assert!(!says.contains("counts them"), "{says}");
    }

    #[test]
    fn an_opening_over_the_limit_is_red_and_says_what_would_move_out() {
        let line = line(&data(8_001, false)).unwrap();
        assert!(!line.ok);
        assert!(line.says.starts_with("1 over 20,000. "), "{}", line.says);
        assert_eq!(line.actor.as_deref(), Some("agent-runnable"));
        let fix = line.fix.unwrap();
        assert!(fix.contains("from psyche/SOUL.md into a skill (8,001)"));
        assert!(!fix.contains("skills you don't use"), "{fix}");
    }

    #[test]
    fn only_tools_the_agent_put_in_front_would_move_out() {
        // Over by 24,000 less than its files, skills and board hold, so everything is named.
        let fix = |own_front| {
            let mut data = data(10_000, own_front);
            data["parts"][3]["tokens"] = json!(25_000);
            line(&data).unwrap().fix.unwrap()
        };
        let (default, chosen) = (fix(false), fix(true));
        for fix in [&default, &chosen] {
            assert!(fix.contains("nowBoardHours"), "{fix}");
            assert!(fix.contains("the engine's own"), "{fix}");
        }
        assert!(!default.contains("frontTools"), "{default}");
        assert!(chosen.contains("take shell out of `frontTools`"));
        assert!(!chosen.contains("take find_tools"), "{chosen}");
    }

    #[test]
    fn doctor_says_when_its_number_is_from_an_older_release() {
        let mut data = data(8_000, false);
        let older = |data: &Value| line(data).unwrap().says;
        assert!(!older(&data).contains("older"), "{}", older(&data));
        data["engine"] = json!("2.0.7");
        assert!(
            older(&data).contains("2 h ago by 2.0.7, which isn't this build: "),
            "{}",
            older(&data)
        );
        // One from before the release was kept with it.
        data.as_object_mut().unwrap().remove("engine");
        assert!(
            older(&data)
                .contains("2 h ago by an older release, maybe as a backup model counts them: "),
            "{}",
            older(&data)
        );
    }

    #[test]
    fn doctor_says_when_the_fixed_part_alone_keeps_it_over() {
        let fix = line(&data(8_600, false)).unwrap().fix.unwrap();
        assert!(
            fix.starts_with(
                "What can wait is left out where there is no room: the 19,100 that every turn \
                 carries leave too little for the 1,500 of this one's own. To bring it down: "
            ),
            "{fix}"
        );
    }

    #[test]
    fn nothing_is_said_before_a_chat_was_counted() {
        assert_eq!(report(tempfile::tempdir().unwrap().path(), 1), None);
    }
}
