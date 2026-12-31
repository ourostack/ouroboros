//! Which older model may take over a request that a model's safety checks blocked.
//!
//! The checks can stop harmless work, and the provider's answer to that is to send the same request
//! to another model. Which ones it permits, and for which categories, is in its docs:
//! <https://platform.claude.com/docs/en/build-with-claude/refusals-and-fallback>. A turn does it once
//! and says so (`ouro_core::turn`). Nothing is reworded or left out, and no third model is asked.

use ouro_core::exec::{ModelError, ModelFallback, ModelStream};

/// The models to try for a refusal of `model` with `category`, best first and with `-` for `.`.
/// Of those the docs permit, the one with the fewest checks comes first, except where the docs
/// route a category themselves. Categories they say to answer with another prompt have none.
fn permitted(model: &str, category: &str) -> &'static [&'static str] {
    if !matches!(
        category,
        "cyber" | "bio" | "frontier_llm" | "cryptanalysis" | ModelError::NO_CATEGORY
    ) {
        return &[];
    }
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

/// `answer` to a request for `model`, whose refusal names the model that may take it over.
/// `offered` is what the provider lists, or `None` when that isn't known.
pub(crate) fn naming_fallback(
    answer: Result<ModelStream, ModelError>,
    model: &str,
    offered: Option<Vec<String>>,
) -> Result<ModelStream, ModelError> {
    let from = model.to_string();
    let named = move |error| {
        let ModelError::Refused(category) = error else {
            return error;
        };
        let to = permitted(&plain(&from), &category)
            .iter()
            .find_map(|to| match &offered {
                None => Some((*to).to_string()),
                Some(ids) => ids.iter().find(|id| plain(id) == *to).cloned(),
            });
        match to {
            Some(to) => ModelError::RefusedForNow {
                category,
                fallback: ModelFallback {
                    from: from.clone(),
                    to,
                    answered: false,
                    backup_outage: None,
                },
            },
            None => ModelError::Refused(category),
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

    fn fallback(model: &str, category: &str, offered: Option<&[&str]>) -> Option<String> {
        let offered = offered.map(|ids| ids.iter().map(ToString::to_string).collect());
        let refused = Err(ModelError::Refused(category.into()));
        match naming_fallback(refused, model, offered).err() {
            Some(ModelError::RefusedForNow { fallback, .. }) => Some(fallback.to),
            _ => None,
        }
    }

    #[test]
    fn a_block_names_the_first_permitted_model_the_provider_offers() {
        let both: &[&str] = &[
            "claude-opus-5.6",
            "claude-opus-5.5",
            "claude-opus-5",
            "gpt-6-sol",
        ];
        let newer: &[&str] = &["claude-opus-5.6", "claude-opus-5.5"];
        for (model, category, offered, expect) in [
            (
                "claude-opus-5.6",
                "cyber",
                Some(both),
                Some("claude-opus-5"),
            ),
            (
                "claude-opus-5.6",
                "cyber",
                Some(newer),
                Some("claude-opus-5.5"),
            ),
            (
                "claude-opus-5.6",
                "cryptanalysis",
                Some(both),
                Some("claude-opus-5.5"),
            ),
            (
                "claude-opus-5.6",
                "no_category",
                Some(both),
                Some("claude-opus-5"),
            ),
            ("claude-opus-5-6", "bio", None, Some("claude-opus-5")),
            ("claude-opus-5.6", "cyber", Some(&[]), None),
            // Their answer is another prompt, or nobody can tell what they were.
            ("claude-opus-5.6", "reasoning_extraction", Some(both), None),
            ("claude-opus-5.6", "general_harms", Some(both), None),
            ("claude-opus-5.6", "unlisted_category", Some(both), None),
            ("claude-opus-5.6", "refusal", Some(both), None),
            ("claude-opus-5", "cyber", Some(both), None),
            ("gpt-6-sol", "cyber", Some(both), None),
        ] {
            let got = fallback(model, category, offered);
            assert_eq!(got.as_deref(), expect, "{model} {category}");
        }
    }
}
