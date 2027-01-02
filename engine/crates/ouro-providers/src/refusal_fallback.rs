//! Which model may take over a request that a model's safety checks blocked.
//!
//! The checks can stop harmless work, and the provider's answer to that is to send the same request
//! to another model. Which of its own it permits, and for which categories, is in its docs:
//! <https://platform.claude.com/docs/en/build-with-claude/refusals-and-fallback>. Most of
//! those come first, then the strongest GPT Astra and Sol, then a few more of its own, then the
//! strongest model of each other maker. Only what the same sign-in offers is asked. Whoever the turn is for, the rule is the same: a category says why a model stopped, and
//! nothing about the work. Each is asked once and decides for itself. The request is never reworded
//! or cut to get past one, and a category that the docs keep back ends it, whoever gives it. What
//! the usual model's provider said decides whether other makers are asked at all, so one of those
//! that gives no category doesn't end it.

use ouro_core::exec::{
    CancelToken, ModelError, ModelFallback, ModelRequest, ModelStream, TriedModel,
};

/// A model the sign-in lists, with what choosing between makers needs.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Offered {
    pub id: String,
    /// `None` when the listing doesn't say, or the model is an experiment.
    pub maker: Option<String>,
    /// Higher is stronger; 0 is one nobody would pick for a chat with tools.
    pub strength: u8,
}

/// Whether another model may be asked. The docs answer `reasoning_extraction` with another prompt,
/// and never pass on `general_harms`. One nobody can read may be either.
fn may_go_on(category: &str) -> bool {
    matches!(
        category,
        "cyber" | "bio" | "frontier_llm" | "cryptanalysis" | ModelError::NO_CATEGORY
    )
}

/// Whether `outcome` is only the code a refusal arrived with. OpenAI's have nothing else to give.
fn names_no_category(outcome: &str) -> bool {
    ModelError::refusal(outcome).is_some()
}

/// The maker's own models asked first for a refusal of `model` with `category`, best first and with
/// `-` for `.`. For every Opus the newest ones come first because the owner of this harness chose so on
/// 2027-01-01, from what had answered him. The docs permit an older model in place of a newer one, not
/// the other way round, and send `cyber` to Opus 4.8, which is in [`further`]:
/// <https://support.claude.com/en/articles/16049681-why-claude-switched-models-in-your-conversation-with-opus-models>.
fn permitted(model: &str, category: &str) -> &'static [&'static str] {
    match (model, category) {
        ("claude-fable-5-2" | "claude-fable-5-1" | "claude-fable-5", _) => &["claude-opus-5"],
        ("claude-sonnet-5-6", "bio" | "cryptanalysis") => &["claude-sonnet-5-5", "claude-sonnet-5"],
        ("claude-sonnet-5-6", _) => &["claude-sonnet-5", "claude-sonnet-5-5"],
        ("claude-sonnet-5-5", _) => &["claude-sonnet-5"],
        _ if model.starts_with("claude-opus-") => &["claude-opus-5-5", "claude-opus-5"],
        _ => &[],
    }
}

/// The families asked after those, each by its strongest model, in the order the same owner chose.
const NEXT_FAMILIES: [&str; 2] = ["gpt-astra", "gpt-sol"];

/// More of the maker's own, asked after those. Opus 4.8 is on the docs' permitted list for a newer
/// Opus, the others aren't. That list binds only the docs' own fallback and credit tokens: "A retry
/// with no token can go to any model", and ours carry none. The docs send a Sonnet's `cyber` to
/// Sonnet 5.
fn further(model: &str, category: &str) -> &'static [&'static str] {
    let has_4_8 = model.starts_with("claude-opus-") || model.starts_with("claude-fable-5");
    match category {
        _ if !model.starts_with("claude-") => &[],
        "cyber" if has_4_8 => &[OPUS_4_8, "claude-opus-4-6", "claude-sonnet-5"],
        "cyber" => &["claude-opus-4-6", "claude-sonnet-5"],
        _ if has_4_8 => &[OPUS_4_8, "claude-opus-4-6"],
        _ => &["claude-opus-4-6"],
    }
}

const OPUS_4_8: &str = "claude-opus-4-8";

/// A model's id as [`permitted`] spells it.
fn plain(id: &str) -> String {
    let id = id.to_ascii_lowercase().replace('.', "-");
    id.rsplit('/').next().unwrap_or_default().into()
}

/// The numbers in a model's id, which tell a newer release from an older one.
fn version(id: &str) -> Vec<u32> {
    let parts = id.split(|c: char| !c.is_ascii_digit());
    parts.filter_map(|part| part.parse().ok()).collect()
}

/// The strongest and newest model of each of [`NEXT_FAMILIES`], then of every maker but `model`'s own,
/// strongest first, without those that are `barred`.
fn other_makers<'o>(
    model: &str,
    offered: &'o [Offered],
    barred: impl Fn(&str) -> bool,
) -> (Vec<&'o str>, Vec<&'o str>) {
    let maker_of = |id: &str| {
        let known = offered.iter().find(|o| plain(&o.id) == plain(id));
        known.and_then(|o| o.maker.as_deref())
    };
    let Some(own) = maker_of(model) else {
        return (Vec::new(), Vec::new());
    };
    let mut ranked: Vec<_> = (offered.iter())
        .filter(|o| {
            o.strength > 0 && !barred(&o.id) && o.maker.as_deref().is_some_and(|m| m != own)
        })
        .collect();
    ranked.sort_by_key(|o| std::cmp::Reverse((o.strength, version(&o.id), o.id.clone())));
    let of_family = |family: &&str| ranked.iter().find(|o| is_of_family(&o.id, family));
    let families = (NEXT_FAMILIES.iter().filter_map(of_family)).map(|o| o.id.as_str());
    let families = families.collect();
    let mut makers = std::collections::HashSet::new();
    ranked.retain(|o| makers.insert(o.maker.as_deref()));
    let makers = ranked.into_iter().map(|o| o.id.as_str()).collect();
    (families, makers)
}

/// `gpt-6.3-astra` is of `gpt-astra`: the same words, whatever the version.
fn is_of_family(id: &str, family: &str) -> bool {
    let id = plain(id);
    let words = id.split('-').filter(|w| w.parse::<u32>().is_err());
    words.eq(family.split('-'))
}

/// The refusal that stands, with the words that came with it.
fn with_its_words(category: String, by: Option<&TriedModel>) -> ModelError {
    let why = ouro_core::Refusal::from(category);
    ModelError::Refused(match by.and_then(|t| t.said.clone()) {
        Some(said) => why.with(said),
        None => why,
    })
}

/// `answer` to `request`, whose refusal names the next model that may take it over. `offered` is
/// what the provider lists, or `None` when that isn't known.
pub(crate) fn naming_fallback(
    answer: Result<ModelStream, ModelError>,
    request: &ModelRequest,
    offered: Option<Vec<Offered>>,
    cancel: &CancelToken,
) -> Result<ModelStream, ModelError> {
    let cancel = cancel.clone();
    let from = request.model.clone();
    let handed_over = request.is_handed_over();
    let beside = request.beside_usual;
    let before = request.fallback.clone();
    let never: Vec<_> = request.never_stand_in.iter().map(|m| plain(m)).collect();
    let named = move |error| {
        let mut tried = before.as_ref().map_or_else(Vec::new, |f| f.tried.clone());
        let first = tried.first().map(|t| t.outcome.clone());
        let (outcome, said) = match (&error, &first) {
            (ModelError::Refused(why), _) => (why.to_string(), why.said().cloned()),
            (
                ModelError::UnsupportedModel(_)
                | ModelError::InvalidRequest(_)
                | ModelError::ContextOverflow(_),
                _,
            ) if handed_over => (TriedModel::NOT_ASKED.to_string(), None),
            _ => return error,
        };
        let refused = outcome != TriedModel::NOT_ASKED;
        // What the usual model's provider said decides who is asked, and stands when nobody answers.
        // Nobody has asked that one yet for a model beside it: `cyber` has the longest list.
        let category = match beside {
            true => "cyber".to_string(),
            false => first.unwrap_or_else(|| outcome.clone()),
        };
        let asked = before.as_ref().map_or(&from, |f| &f.to).clone();
        let model = plain(&from);
        let documented = permitted(&model, &category);
        let further = further(&model, &category);
        let is_own = |id: &str| documented.contains(&id) || further.contains(&id);
        let others_turn = before.is_some() && !is_own(&plain(&asked));
        tried.push(TriedModel {
            model: asked,
            outcome: outcome.clone(),
            said,
        });
        // The turn has its own list, of the model this was asked beside.
        if !beside {
            cancel.set_models_tried(tried.clone());
        }
        if refused && !may_go_on(&outcome) && !(others_turn && names_no_category(&outcome)) {
            return with_its_words(outcome, tried.last());
        }
        if beside {
            // The usual model's own block says who is next, if there is one.
            return ModelError::RefusedForNow {
                category: outcome,
                fallback: Box::new(ModelFallback {
                    from: from.clone(),
                    tried,
                    ..ModelFallback::default()
                }),
            };
        }
        let is_new = |id: &str| !tried.iter().any(|t| plain(&t.model) == plain(id));
        let barred = |id: &str| never.contains(&plain(id));
        let listed = |to: &&'static str| match &offered {
            None => (documented.contains(to) || *to == OPUS_4_8).then(|| (*to).to_string()),
            Some(all) => (all.iter().find(|o| plain(&o.id) == *to)).map(|o| o.id.clone()),
        };
        let all = offered.as_deref().unwrap_or_default();
        let (families, makers) = other_makers(&from, all, barred);
        let mut then: Vec<String> = (documented.iter().filter_map(listed))
            .chain(families.into_iter().map(str::to_string))
            .chain(further.iter().filter_map(listed))
            .chain(makers.into_iter().map(str::to_string))
            .filter(|id| is_new(id) && !barred(id))
            .collect();
        // A family's strongest can also be its maker's.
        let mut seen = std::collections::HashSet::new();
        then.retain(|id| seen.insert(plain(id)));
        if before.is_none() && offered.is_some() {
            let is_listed = |name: &str| {
                let mut ids = all.iter().map(|o| o.id.as_str());
                ids.any(|id| plain(id) == name || is_of_family(id, name))
            };
            let families = NEXT_FAMILIES.iter().filter(|_| !model.starts_with("gpt-"));
            let named = documented.iter().chain(families).chain(further);
            let missing: Vec<_> = (named.filter(|name| !is_listed(name) && !barred(name)))
                .map(|name| TriedModel {
                    model: (*name).into(),
                    outcome: TriedModel::NOT_LISTED.into(),
                    said: None,
                })
                .collect();
            tried.extend(missing);
            cancel.set_models_tried(tried.clone());
        }
        match then.is_empty() {
            false => ModelError::RefusedForNow {
                category,
                fallback: Box::new(ModelFallback {
                    from: from.clone(),
                    to: then.remove(0),
                    answered: false,
                    tried,
                    then,
                }),
            },
            true => with_its_words(category, tried.first()),
        }
    };
    match answer {
        Ok(stream) => Ok(Box::new(stream.map(move |event| event.map_err(&named)))),
        Err(error) => Err(named(error)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn listed(models: &[(&str, &str, u8)]) -> Vec<Offered> {
        let offer = |(id, maker, strength): &(&str, &str, u8)| Offered {
            id: (*id).into(),
            maker: Some((*maker).into()),
            strength: *strength,
        };
        models.iter().map(offer).collect()
    }

    fn all() -> Vec<Offered> {
        listed(&[
            ("claude-opus-5.6", "Anthropic", 2),
            ("claude-opus-5.5", "Anthropic", 2),
            ("claude-opus-5", "Anthropic", 0),
            ("claude-haiku-5.5", "Anthropic", 0),
            ("gpt-6.1-sol", "OpenAI", 2),
            ("gpt-6.3-astra", "OpenAI", 2),
            ("gpt-6.1-terra", "OpenAI", 1),
            ("grok-4.7", "xAI", 1),
        ])
    }

    /// Everyone asked for a request to `model` whose every answer is `errors`' next, and how it ends.
    fn asked(
        model: &str,
        errors: &[ModelError],
        offered: Option<Vec<Offered>>,
    ) -> (Vec<String>, ModelError) {
        asked_but(&[], model, errors, offered)
    }

    /// The same for an agent that never has `never` stand in.
    fn asked_but(
        never: &[&str],
        model: &str,
        errors: &[ModelError],
        offered: Option<Vec<Offered>>,
    ) -> (Vec<String>, ModelError) {
        let mut request = ModelRequest::new("outward", model, Vec::new());
        request.never_stand_in = never.iter().map(|m| (*m).to_string()).collect();
        let mut asked = vec![model.to_string()];
        let cancel = CancelToken::new();
        for n in 0.. {
            let error = errors[n.min(errors.len() - 1)].clone();
            match naming_fallback(Err(error), &request, offered.clone(), &cancel).err() {
                Some(ModelError::RefusedForNow { fallback, .. }) => {
                    let asked_by_now = fallback.tried.iter().filter(|t| t.was_listed());
                    assert_eq!(asked_by_now.count(), n + 1);
                    asked.push(fallback.to.clone());
                    request.fallback = Some(*fallback);
                }
                end => {
                    let tried = cancel.models_tried();
                    let tried = tried.iter().filter(|t| t.was_listed());
                    let tried: Vec<_> = tried.map(|t| &t.model).collect();
                    // An error that is no block tells of nobody.
                    assert!(tried.is_empty() || tried == asked.iter().collect::<Vec<_>>());
                    return (asked, end.unwrap());
                }
            }
        }
        unreachable!()
    }

    fn cyber() -> ModelError {
        ModelError::Refused("cyber".into())
    }

    #[test]
    fn a_block_goes_to_the_newer_opus_models_then_astra_sol_and_each_other_makers_best_once() {
        let (order, end) = asked("claude-opus-5.6", &[cyber()], Some(all()));
        let expect = [
            "claude-opus-5.6",
            "claude-opus-5.5",
            "claude-opus-5",
            "gpt-6.3-astra",
            "gpt-6.1-sol",
            "grok-4.7",
        ];
        assert_eq!(order, expect);
        assert_eq!(end, cyber(), "what the usual model's provider said stands");

        let (order, _) = asked(
            "claude-opus-5.6",
            &[ModelError::Refused("cryptanalysis".into())],
            Some(all()),
        );
        assert_eq!(order[1], "claude-opus-5.5");
        // With no listing only the documented ones are known.
        let (order, _) = asked("claude-opus-5-6", &[cyber()], None);
        assert_eq!(
            order,
            [
                "claude-opus-5-6",
                "claude-opus-5-5",
                "claude-opus-5",
                "claude-opus-4-8"
            ]
        );
        // One that can't take it is passed over, and what it said isn't told as a block.
        let gone = ModelError::UnsupportedModel("gone".into());
        let (order, end) = asked("claude-opus-5.6", &[cyber(), gone], Some(all()));
        assert_eq!((order.len(), end), (6, cyber()));
    }

    #[test]
    fn one_asked_beside_the_usual_model_names_nobody_and_goes_no_further_than_it_would() {
        let ends = |to: &str, error: ModelError| {
            let mut request = ModelRequest::new("outward", "claude-opus-5.6", Vec::new());
            request.fallback = Some(ModelFallback::beside("claude-opus-5.6", to));
            request.beside_usual = true;
            let cancel = CancelToken::new();
            let error = naming_fallback(Err(error), &request, Some(all()), &cancel).err();
            assert!(
                cancel.models_tried().is_empty(),
                "the turn has its own list"
            );
            error.unwrap()
        };
        let gone = ModelError::UnsupportedModel("gone".into());
        for (error, outcome) in [(cyber(), "cyber"), (gone, TriedModel::NOT_ASKED)] {
            let ModelError::RefusedForNow { fallback, .. } = ends("claude-opus-5.5", error) else {
                panic!("the turn was ended");
            };
            assert_eq!((fallback.to.as_str(), fallback.then.len()), ("", 0));
            let [tried] = &fallback.tried[..] else {
                panic!("{fallback:?}");
            };
            let tried = (tried.model.as_str(), tried.outcome.as_str());
            assert_eq!(tried, ("claude-opus-5.5", outcome));
        }
        let kept_back = ModelError::Refused("general_harms".into());
        assert_eq!(ends("claude-opus-5.5", kept_back.clone()), kept_back);
    }

    #[test]
    fn the_older_claude_models_come_after_astra_and_sol() {
        let mut offered = all();
        offered.extend(listed(&[
            ("claude-opus-4.6", "Anthropic", 0),
            ("claude-opus-4.8", "Anthropic", 0),
            ("claude-sonnet-5", "Anthropic", 0),
        ]));
        for (category, older) in [
            (
                "cyber",
                &["claude-opus-4.8", "claude-opus-4.6", "claude-sonnet-5"][..],
            ),
            ("bio", &["claude-opus-4.8", "claude-opus-4.6"]),
        ] {
            for (model, newer) in [
                ("claude-opus-5.6", &["claude-opus-5.5", "claude-opus-5"][..]),
                ("claude-opus-5.5", &["claude-opus-5"]),
                ("claude-opus-5", &["claude-opus-5.5"]),
            ] {
                let blocked = ModelError::Refused(category.into());
                let (order, _) = asked(model, &[blocked], Some(offered.clone()));
                let gpts: &[&str] = &["gpt-6.3-astra", "gpt-6.1-sol"];
                let expect = [newer, gpts, older, &["grok-4.7"]].concat();
                assert_eq!(order[1..], expect, "{model} {category}");
            }
        }
        let (order, _) = asked("claude-opus-4.6", &[cyber()], Some(offered));
        let expect = [
            "claude-opus-5.5",
            "claude-opus-5",
            "gpt-6.3-astra",
            "gpt-6.1-sol",
            "claude-opus-4.8",
            "claude-sonnet-5",
            "grok-4.7",
        ];
        assert_eq!(order[1..], expect);
        let sonnets = listed(&[
            ("claude-sonnet-5.6", "Anthropic", 2),
            ("claude-sonnet-5", "Anthropic", 0),
        ]);
        let (order, _) = asked("claude-sonnet-5.6", &[cyber()], Some(sonnets));
        assert_eq!(order, ["claude-sonnet-5.6", "claude-sonnet-5"], "once");
    }

    #[test]
    fn a_model_the_sign_in_does_not_list_is_recorded_as_skipped() {
        let offered = listed(&[
            ("claude-opus-5.6", "Anthropic", 2),
            ("claude-opus-5.5", "Anthropic", 2),
            ("gpt-6.1-sol", "OpenAI", 2),
        ]);
        let request = ModelRequest::new("outward", "claude-opus-5.6", Vec::new());
        let cancel = CancelToken::new();
        let refused = naming_fallback(Err(cyber()), &request, Some(offered), &cancel);
        let Some(ModelError::RefusedForNow { fallback, .. }) = refused.err() else {
            panic!("nobody was asked");
        };
        assert_eq!(fallback.to, "claude-opus-5.5");
        assert_eq!(fallback.then, ["gpt-6.1-sol"]);
        let skipped = fallback.tried.iter().filter(|t| !t.was_listed());
        let skipped: Vec<_> = skipped.map(|t| t.model.as_str()).collect();
        let expect = [
            "claude-opus-5",
            "gpt-astra",
            OPUS_4_8,
            "claude-opus-4-6",
            "claude-sonnet-5",
        ];
        assert_eq!(skipped, expect);
        let note = fallback.note("");
        assert!(!note.contains("Opus 4.8"), "{note}");
    }

    #[test]
    fn a_model_the_agent_never_has_stand_in_isnt_asked_and_its_makers_next_best_is() {
        let never = ["gpt-6.3-astra", "claude-opus-5-5"];
        let (order, _) = asked_but(&never, "claude-opus-5.6", &[cyber()], Some(all()));
        let expect = [
            "claude-opus-5.6",
            "claude-opus-5",
            "gpt-6.1-sol",
            "grok-4.7",
        ];
        assert_eq!(order, expect);
        let (order, _) = asked_but(&["claude-opus-4.8"], "claude-opus-5-5", &[cyber()], None);
        assert_eq!(order, ["claude-opus-5-5", "claude-opus-5"]);
    }

    /// OpenAI's refusals come with no category, which says nothing about what xAI would do.
    #[test]
    fn another_maker_that_gives_no_category_does_not_end_it() {
        for code in ["refusal", "content_filter", "content_policy_violation"] {
            let none = ModelError::Refused(code.into());
            let errors = [cyber(), cyber(), cyber(), none];
            let (order, end) = asked("claude-opus-5.6", &errors, Some(all()));
            assert_eq!(
                order[3..],
                ["gpt-6.3-astra", "gpt-6.1-sol", "grok-4.7"],
                "{code}"
            );
            assert_eq!(end, cyber(), "what the usual model's provider said stands");
        }
        for kept in ["general_harms", "reasoning_extraction", "unlisted_category"] {
            let kept = ModelError::Refused(kept.into());
            let errors = [cyber(), cyber(), cyber(), kept.clone()];
            let (order, end) = asked("claude-opus-5.6", &errors, Some(all()));
            assert_eq!((order.len(), end), (4, kept), "a kept back one still does");
        }
    }

    /// The last two are only a code. From the usual model's own maker that may hide one of the
    /// others.
    #[test]
    fn a_category_kept_back_ends_it_whoever_gives_it() {
        for kept in [
            "general_harms",
            "reasoning_extraction",
            "unlisted_category",
            "refusal",
            "content_filter",
        ] {
            let kept = ModelError::Refused(kept.into());
            assert_eq!(
                asked("claude-opus-5.6", std::slice::from_ref(&kept), Some(all()))
                    .0
                    .len(),
                1
            );
            let (order, end) = asked("claude-opus-5.6", &[cyber(), kept.clone()], Some(all()));
            assert_eq!((order.len(), end), (2, kept));
        }
    }

    #[test]
    fn an_error_that_is_no_block_is_left_as_it_is() {
        let down = ModelError::Unavailable("down".into());
        assert_eq!(
            asked("claude-opus-5.6", std::slice::from_ref(&down), Some(all())),
            (vec!["claude-opus-5.6".into()], down)
        );
    }
}
