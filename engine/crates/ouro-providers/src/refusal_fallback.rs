//! Which model may take over a request that a model's safety checks blocked.
//!
//! The checks can stop harmless work, and the provider's answer to that is to send the same request
//! to another model. Which of its own it permits, and for which categories, is in its docs:
//! <https://platform.claude.com/docs/en/build-with-claude/refusals-and-fallback>. Those come first,
//! then the strongest model of each other maker that the same sign-in offers. Each is asked once and
//! decides for itself. The request is never reworded or cut to get past one, and a category that the
//! docs keep back ends it, whoever gives it. What the usual model's provider said decides whether
//! other makers are asked at all, so one of those that gives no category doesn't end it.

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

/// The maker's own models for a refusal of `model` with `category`, best first and with `-` for `.`.
/// Of those the docs permit, the one with the fewest checks comes first, except where the docs
/// route a category themselves.
fn permitted(model: &str, category: &str) -> &'static [&'static str] {
    match (model, category) {
        ("claude-opus-5-6", "cryptanalysis") => &["claude-opus-5-5", "claude-opus-5"],
        ("claude-opus-5-6", _) => &["claude-opus-5", "claude-opus-5-5"],
        ("claude-opus-5-5" | "claude-fable-5-2" | "claude-fable-5-1" | "claude-fable-5", _) => {
            &["claude-opus-5"]
        }
        ("claude-sonnet-5-6", "bio" | "cryptanalysis") => &["claude-sonnet-5-5", "claude-sonnet-5"],
        ("claude-sonnet-5-6", _) => &["claude-sonnet-5", "claude-sonnet-5-5"],
        ("claude-sonnet-5-5", _) => &["claude-sonnet-5"],
        _ => &[],
    }
}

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

/// The strongest and newest model of every maker but `model`'s own, strongest first.
fn other_makers<'o>(model: &str, offered: &'o [Offered]) -> Vec<&'o str> {
    let maker_of = |id: &str| {
        let known = offered.iter().find(|o| plain(&o.id) == plain(id));
        known.and_then(|o| o.maker.as_deref())
    };
    let Some(own) = maker_of(model) else {
        return Vec::new();
    };
    let mut ranked: Vec<_> = (offered.iter())
        .filter(|o| o.strength > 0 && o.maker.as_deref().is_some_and(|m| m != own))
        .collect();
    ranked.sort_by_key(|o| std::cmp::Reverse((o.strength, version(&o.id), o.id.clone())));
    let mut makers = std::collections::HashSet::new();
    ranked.retain(|o| makers.insert(o.maker.as_deref()));
    ranked.into_iter().map(|o| o.id.as_str()).collect()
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
    let before = request.fallback.clone();
    let named = move |error| {
        let mut tried = before.as_ref().map_or_else(Vec::new, |f| f.tried.clone());
        let first = tried.first().map(|t| t.outcome.clone());
        let outcome = match (&error, &first) {
            (ModelError::Refused(category), _) => category.clone(),
            (
                ModelError::UnsupportedModel(_)
                | ModelError::InvalidRequest(_)
                | ModelError::ContextOverflow(_),
                Some(_),
            ) if handed_over => TriedModel::NOT_ASKED.into(),
            _ => return error,
        };
        let refused = outcome != TriedModel::NOT_ASKED;
        // What the usual model's provider said decides who is asked, and stands when nobody answers.
        let category = first.unwrap_or_else(|| outcome.clone());
        let asked = before.as_ref().map_or(&from, |f| &f.to).clone();
        let others_turn =
            before.is_some() && !permitted(&plain(&from), &category).contains(&&*plain(&asked));
        tried.push(TriedModel {
            model: asked,
            outcome: outcome.clone(),
        });
        cancel.set_models_tried(tried.clone());
        if refused && !may_go_on(&outcome) && !(others_turn && names_no_category(&outcome)) {
            return ModelError::Refused(outcome);
        }
        let is_new = |id: &str| !tried.iter().any(|t| plain(&t.model) == plain(id));
        let own = permitted(&plain(&from), &category)
            .iter()
            .filter_map(|to| match &offered {
                None => Some((*to).to_string()),
                Some(all) => (all.iter().find(|o| plain(&o.id) == *to)).map(|o| o.id.clone()),
            });
        let others = other_makers(&from, offered.as_deref().unwrap_or_default());
        let mut then: Vec<String> = own
            .chain(others.into_iter().map(str::to_string))
            .filter(|id| is_new(id))
            .collect();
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
            true => ModelError::Refused(category),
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
        let mut request = ModelRequest::new("outward", model, Vec::new());
        let mut asked = vec![model.to_string()];
        let cancel = CancelToken::new();
        for n in 0.. {
            let error = errors[n.min(errors.len() - 1)].clone();
            match naming_fallback(Err(error), &request, offered.clone(), &cancel).err() {
                Some(ModelError::RefusedForNow { fallback, .. }) => {
                    assert_eq!(fallback.tried.len(), n + 1);
                    asked.push(fallback.to.clone());
                    request.fallback = Some(*fallback);
                }
                end => {
                    let tried = cancel.models_tried();
                    let tried: Vec<_> = tried.iter().map(|t| &t.model).collect();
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
    fn a_block_goes_to_the_permitted_models_then_to_each_other_makers_best_once() {
        let (order, end) = asked("claude-opus-5.6", &[cyber()], Some(all()));
        let expect = [
            "claude-opus-5.6",
            "claude-opus-5",
            "claude-opus-5.5",
            "gpt-6.3-astra",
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
            ["claude-opus-5-6", "claude-opus-5", "claude-opus-5-5"]
        );
        // One that can't take it is passed over, and what it said isn't told as a block.
        let gone = ModelError::UnsupportedModel("gone".into());
        let (order, end) = asked("claude-opus-5.6", &[cyber(), gone], Some(all()));
        assert_eq!((order.len(), end), (5, cyber()));
    }

    /// OpenAI's refusals come with no category, which says nothing about what xAI would do.
    #[test]
    fn another_maker_that_gives_no_category_does_not_end_it() {
        for code in ["refusal", "content_filter", "content_policy_violation"] {
            let none = ModelError::Refused(code.into());
            let errors = [cyber(), cyber(), cyber(), none];
            let (order, end) = asked("claude-opus-5.6", &errors, Some(all()));
            assert_eq!(order[3..], ["gpt-6.3-astra", "grok-4.7"], "{code}");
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
