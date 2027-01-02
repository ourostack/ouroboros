//! What providers ask for their models, in US dollars for a million tokens.
//!
//! Copied by Copilot agent, 2027-01-01, from each seller's own page:
//! - Anthropic: <https://platform.claude.com/docs/en/about-claude/pricing>
//! - OpenAI: <https://developers.openai.com/api/docs/pricing>, standard speed
//! - GitHub Copilot: <https://docs.github.com/en/copilot/reference/copilot-billing/models-and-pricing>
//! - MiniMax: <https://platform.minimax.io/docs/guides/pricing-paygo>, standard tier, from
//!   `api.minimax.io`, the only address asked here. Its US address and priority tier cost more.
//!
//! Two sellers can ask different prices for one model, so each has its own list. A model that
//! isn't on its seller's list has no known price, which is never the same as costing nothing.

use ouro_core::Usage;

/// The day the lists below were read.
pub const PRICES_READ_ON: &str = "2027-01-01";

#[derive(Clone, Copy)]
struct Price {
    input: f64,
    cached: f64,
    cache_write: f64,
    output: f64,
    /// The prompt size a dearer price starts above, and how many times dearer a prompt and an
    /// answer are then.
    long: Option<(u64, f64, f64)>,
}

const fn price(input: f64, cached: f64, cache_write: f64, output: f64) -> Price {
    Price {
        input,
        cached,
        cache_write,
        output,
        long: None,
    }
}

const fn over(tokens: u64, price: Price, output: f64) -> Price {
    Price {
        long: Some((tokens, 2.0, output)),
        ..price
    }
}

fn claude(model: &str) -> Option<Price> {
    Some(match model {
        "claude-fable-5-2" => price(8.0, 0.20, 10.0, 40.0),
        "claude-fable-5-1" => price(10.0, 0.25, 12.5, 50.0),
        "claude-opus-5-6" | "claude-opus-5-5" => price(4.0, 0.20, 5.0, 20.0),
        "claude-opus-5" | "claude-opus-4-8" | "claude-opus-4-7" | "claude-opus-4-6"
        | "claude-opus-4-5" => price(5.0, 0.50, 6.25, 25.0),
        "claude-sonnet-5-6" | "claude-sonnet-5-5" => price(2.0, 0.10, 2.5, 10.0),
        "claude-sonnet-5" => price(2.0, 0.20, 2.5, 10.0),
        "claude-sonnet-4-6" | "claude-sonnet-4-5" => price(3.0, 0.30, 3.75, 15.0),
        "claude-haiku-5-5" => Price {
            long: Some((100_000, 5.0, 5.0)),
            ..price(0.10, 0.01, 0.125, 0.50)
        },
        "claude-haiku-4-5" => price(1.0, 0.10, 1.25, 5.0),
        _ => return None,
    })
}

/// What OpenAI and GitHub ask alike.
fn gpt(model: &str) -> Option<Price> {
    let short = match model {
        "gpt-5-4-nano" => return Some(price(0.20, 0.02, 0.20, 1.25)),
        "gpt-6-3-astra" | "gpt-6-2-astra" => price(8.0, 0.40, 10.0, 40.0),
        "gpt-6-astra" => price(10.0, 1.0, 12.5, 50.0),
        "gpt-6-2-sol" | "gpt-6-1-sol" => price(2.0, 0.10, 2.5, 10.0),
        "gpt-6-sol" => price(2.0, 0.20, 2.5, 10.0),
        "gpt-6-1-terra" => price(1.0, 0.05, 1.25, 5.0),
        "gpt-6-luna" => price(0.10, 0.01, 0.125, 0.50),
        _ => return None,
    };
    Some(over(272_000, short, 1.5))
}

fn openai(model: &str) -> Option<Price> {
    Some(match model {
        "gpt-5-6-sol" => over(272_000, price(5.0, 0.50, 6.25, 30.0), 1.5),
        "gpt-5-6-terra" => over(272_000, price(2.0, 0.20, 2.5, 12.0), 1.5),
        "gpt-5-6-luna" => over(272_000, price(0.20, 0.02, 0.25, 1.20), 1.5),
        "gpt-5-5" => over(272_000, price(5.0, 0.50, 5.0, 30.0), 1.5),
        "gpt-5-4" => over(272_000, price(2.5, 0.25, 2.5, 15.0), 1.5),
        "gpt-5-4-mini" => price(0.75, 0.075, 0.75, 4.5),
        "gpt-5-2" => price(1.75, 0.175, 1.75, 14.0),
        "gpt-5-1" => price(1.25, 0.125, 1.25, 10.0),
        "gpt-4-1" => price(2.0, 0.50, 2.0, 8.0),
        "gpt-4-1-mini" => price(0.40, 0.10, 0.40, 1.60),
        "gpt-4o" => price(2.5, 1.25, 2.5, 10.0),
        "gpt-4o-mini" => price(0.15, 0.075, 0.15, 0.60),
        _ => return gpt(model),
    })
}

fn copilot(model: &str) -> Option<Price> {
    // These have no price of their own for writing to the cache, so that is input like any other.
    let plain = |input, cached, output| price(input, cached, input, output);
    Some(match model {
        "gemini-4-carbon" => plain(4.0, 0.20, 20.0),
        "gemini-4-neon" => plain(3.0, 0.15, 15.0),
        "gemini-4-hydrogen" | "gemini-helium" => plain(1.5, 0.075, 7.5),
        // GitHub says both double on 2027-05-17.
        "mai-code-2" => plain(0.50, 0.025, 2.5),
        "mai-code-2-flash" => plain(0.05, 0.005, 0.25),
        "kimi-k3-1-pro" => plain(2.0, 0.20, 10.0),
        "gpt-5-6-sol" => over(272_000, price(4.0, 0.40, 5.0, 20.0), 1.5),
        "gpt-5-6-luna" => over(200_000, price(0.20, 0.02, 0.25, 1.20), 1.5),
        "gpt-5-3-codex" => price(1.75, 0.175, 1.75, 14.0),
        "grok-4-7" | "grok-4-5" => over(200_000, price(2.0, 0.50, 2.0, 6.0), 2.0),
        _ => return claude(model).or_else(|| gpt(model)),
    })
}

/// MiniMax names no price for writing to its cache, so that is input like any other.
fn minimax(model: &str) -> Option<Price> {
    let price = |input, cached, output| price(input, cached, input, output);
    Some(match model {
        "minimax-m4" => price(0.80, 0.05, 3.10),
        "minimax-m4-highspeed" => price(1.60, 0.10, 6.20),
        "minimax-m3-1-flash" => price(0.15, 0.015, 0.60),
        "minimax-m3" => over(512_000, price(0.30, 0.06, 1.20), 2.0),
        _ => return None,
    })
}

/// `model` without the date of its release, its version written with dashes: one model goes by
/// `claude-opus-5-6` at Anthropic and `claude-opus-5.6` at GitHub.
fn plain(model: &str) -> String {
    let name = model.to_ascii_lowercase().replace('.', "-");
    let digits = |s: &str, n: usize| s.len() == n && s.bytes().all(|b| b.is_ascii_digit());
    let parts: Vec<&str> = name.split('-').collect();
    let dated = match parts.as_slice() {
        [.., y, m, d] if digits(y, 4) && digits(m, 2) && digits(d, 2) => 3,
        [.., day] if digits(day, 8) => 1,
        _ => 0,
    };
    parts[..parts.len() - dated].join("-")
}

/// What `usage` of `model` costs at the list price of the provider behind `account`, in US
/// dollars. `None` when that isn't known.
pub fn list_price(account: &str, model: &str, usage: &Usage) -> Option<f64> {
    let model = plain(model);
    let price = match account {
        "anthropic" => claude(&model),
        "openai" | "openai-codex" => openai(&model),
        "copilot" | "github-copilot" | "github-copilot-second" => copilot(&model),
        "minimax" => minimax(&model),
        _ => None,
    }?;
    let prompt = usage.input_tokens + usage.cache_read_tokens + usage.cache_write_tokens;
    let (asked, answered) = match price.long {
        Some((above, asked, answered)) if prompt > above => (asked, answered),
        _ => (1.0, 1.0),
    };
    let of = |tokens: u64, price: f64| tokens as f64 * price / 1e6;
    Some(
        asked
            * (of(usage.input_tokens, price.input)
                + of(usage.cache_read_tokens, price.cached)
                + of(usage.cache_write_tokens, price.cache_write))
            + answered * of(usage.output_tokens, price.output),
    )
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    const MILLION: u64 = 1_000_000;

    fn asks(account: &str, model: &str, input: u64, cached: u64, output: u64) -> Option<f64> {
        let usage = Usage {
            input_tokens: input,
            cache_read_tokens: cached,
            output_tokens: output,
            ..Usage::default()
        };
        list_price(account, model, &usage).map(|usd| (usd * 1e6).round() / 1e6)
    }

    #[test]
    fn a_price_is_its_sellers_own() {
        assert_eq!(
            asks("anthropic", "claude-opus-5-6-20261101", 0, 0, MILLION),
            Some(20.0)
        );
        assert_eq!(
            asks("github-copilot-second", "claude-opus-5.6", 0, 0, MILLION),
            Some(20.0)
        );
        assert_eq!(
            asks("openai-codex", "gpt-5.6-sol", 0, 0, MILLION),
            Some(30.0)
        );
        assert_eq!(
            asks("github-copilot", "gpt-5.6-sol", 0, 0, MILLION),
            Some(20.0)
        );
        assert_eq!(
            asks("github-copilot", "kimi-k3.1-pro", MILLION, MILLION, MILLION),
            Some(12.2)
        );
        // Another seller, or a faster way to ask, has a price nobody here knows.
        assert_eq!(asks("minimax", "MiniMax-M2.5", MILLION, 0, MILLION), None);
        assert_eq!(asks("openai-compat", "MiniMax-M3", MILLION, 0, 0), None);
        assert_eq!(
            asks("github-copilot", "gpt-5.6-sol-fast", MILLION, 0, 0),
            None
        );
        assert_eq!(asks("openai-compat", "gpt-6.2-sol", MILLION, 0, 0), None);
    }

    #[test]
    fn a_long_prompt_costs_more_from_its_first_token() {
        let sol = |cached| asks("openai", "gpt-6.2-sol-2026-11-20", 2_000, cached, 1_000);
        assert_eq!(sol(270_000), Some(0.041));
        assert_eq!(sol(280_000), Some(0.079));
        let m3 = |cached| asks("minimax", "MiniMax-M3", 12_000, cached, 10_000);
        assert_eq!(m3(500_000), Some(0.0456));
        assert_eq!(m3(500_001), Some(0.0912));
    }
}
