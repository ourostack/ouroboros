//! Reads Amazon's own search and product pages for `web_search` and `fetch_url`.
//!
//! Amazon's Conditions of Use ask an agent to name itself (`Agent/<name>`, see
//! [`crate::web::agent_user_agent`]), not to solve CAPTCHAs and to stop when refused, so nothing
//! here retries, disguises itself or looks for another way in.

use crate::search::{SearchHit, clean_text};
use crate::web::html_to_text;
use serde_json::Value;

pub(crate) const CAPTCHA_REFUSAL: &str = "Amazon refused this agent with a CAPTCHA, which agents don't solve; a person can open the link";

pub(crate) fn is_captcha(html: &str) -> bool {
    html.contains("/errors/validateCaptcha")
}

/// The words to search Amazon for, when `site` or an inline `site:` asks for amazon.com.
pub(crate) fn search_terms(query: &str, site: Option<&str>) -> Option<String> {
    let is_amazon = |site: &str| {
        let host = site.split('/').next().unwrap_or(site).to_ascii_lowercase();
        host == "amazon.com" || host == "www.amazon.com"
    };
    let inline = |word: &str| word.strip_prefix("site:").is_some_and(is_amazon);
    if !site.map_or_else(|| query.split_whitespace().any(inline), is_amazon) {
        return None;
    }
    let terms: Vec<&str> = query.split_whitespace().filter(|w| !inline(w)).collect();
    (!terms.is_empty()).then(|| terms.join(" "))
}

/// Reads the products out of an Amazon results page, leaving out ads. A price counts only when
/// it links to the product itself: a card can also show another format's or product's price.
pub(crate) fn parse_amazon_results(
    html: &str,
    truncated: bool,
    max_results: usize,
) -> Result<Vec<SearchHit>, String> {
    // Every item in the results grid, product or widget, carries `data-asin` then `data-index`.
    let mut cards: Vec<&str> = html.split("data-asin=\"").skip(1).collect();
    if truncated {
        cards.pop();
    }
    let mut products = cards
        .into_iter()
        .filter(|card| {
            card.split('>')
                .next()
                .is_some_and(|tag| tag.contains("data-component-type=\"s-search-result\""))
        })
        .peekable();
    if products.peek().is_none() {
        return Err(if is_captcha(html) {
            CAPTCHA_REFUSAL.into()
        } else {
            "the page held no product list".into()
        });
    }
    Ok(products
        .filter(|card| !card.contains("puis-sponsored-label-text"))
        .filter_map(|card| {
            let asin = card.split('"').next()?;
            let heading = between(card, "<h2", "</h2>")?;
            let title = clean_text(heading.split_once('>')?.1, 200);
            let price = card
                .match_indices("<span class=\"a-price\"")
                .find(|(at, _)| {
                    card[..*at]
                        .rfind("<a ")
                        .is_some_and(|link| card[link..*at].contains(&format!("/dp/{asin}")))
                })
                .and_then(|(at, _)| between(&card[at..], "a-offscreen\">", "<"));
            let labels = |suffix: &str| {
                card.split("aria-label=\"")
                    .skip(1)
                    .filter_map(|rest| rest.split('"').next())
                    .find_map(|label| {
                        label
                            .split(", rating details")
                            .next()
                            .filter(|l| l.ends_with(suffix))
                    })
            };
            let facts = [
                Some(price.unwrap_or("no price shown")),
                labels("out of 5 stars"),
                labels(" ratings").or_else(|| labels(" rating")),
            ];
            Some(SearchHit {
                title,
                url: format!("https://www.amazon.com/dp/{asin}"),
                snippet: clean_text(
                    &facts.into_iter().flatten().collect::<Vec<_>>().join(" · "),
                    400,
                ),
            })
        })
        .take(max_results)
        .collect())
}

fn between<'a>(text: &'a str, start: &str, end: &str) -> Option<&'a str> {
    text.split_once(start)?
        .1
        .split_once(end)
        .map(|(inner, _)| inner)
}

/// An Amazon product page as text: what a shopper decides on first, then the rest of the page
/// from the title down. `None` for any other page.
pub(crate) fn product_text(html: &str) -> Option<String> {
    let (_, canonical) = html.split_once("rel=\"canonical\" href=\"https://www.amazon.")?;
    let market = canonical.split('/').next()?;
    let asin = html
        .split("data-csa-c-asin=\"")
        .skip(1)
        .find_map(|rest| rest.split('"').next().filter(|asin| !asin.is_empty()))?;
    let title_at = html.find("id=\"productTitle\"")?;
    let body = &html[title_at..].split_once('>')?.1;
    let field = |start: &str, end: &str| {
        between(html, start, end)
            .map(|raw| clean_text(raw, 400))
            .filter(|text| !text.is_empty())
    };

    let mut out = vec![
        clean_text(body.split("</span>").next()?, 400),
        format!("https://www.amazon.{market}/dp/{asin}"),
    ];
    let prices: Vec<String> = html
        .split_once("_buybox_group_1\":")
        .and_then(|(_, json)| {
            serde_json::Deserializer::from_str(json)
                .into_iter::<Value>()
                .next()?
                .ok()
        })
        .and_then(|offers| {
            offers
                .as_array()?
                .iter()
                .map(offer_price)
                .collect::<Option<_>>()
        })
        .unwrap_or_default();
    out.push(if prices.is_empty() {
        "Price: not shown; Amazon may want an option picked or a sign-in".into()
    } else {
        format!("Price: {}", prices.join(", "))
    });
    let delivery = html
        .split_once("data-csa-c-delivery-price=\"")
        .and_then(|(_, rest)| {
            let cost = rest.split('"').next()?;
            let time = between(rest.split('>').next()?, "data-csa-c-delivery-time=\"", "\"")?;
            Some(format!(
                "{cost}, {time} (signed out, to the area Amazon guessed)"
            ))
        });
    let seller = html
        .split_once("id=\"merchantInfoFeature_feature_div\"")
        .and_then(|(_, rest)| between(rest, "offer-display-feature-text-message\">", "<"))
        .map(|name| clean_text(name, 400));
    let rating = field(
        "id=\"acrPopover\" class=\"reviewCountTextLinkedHistogram noUnderline\" title=\"",
        "\"",
    );
    let reviews = field("id=\"acrCustomerReviewText\" aria-label=\"", "\"");
    let rating = match (rating, reviews) {
        (Some(stars), Some(count)) => Some(format!("{stars}, {}", count.to_ascii_lowercase())),
        (stars, count) => stars.or(count),
    };
    for (name, value) in [
        ("Stock", field("primary-availability-message\">", "<")),
        ("Delivery", delivery),
        ("Sold by", seller),
        ("Rating", rating),
    ] {
        if let Some(value) = value {
            out.push(format!("{name}: {value}"));
        }
    }
    Some(format!(
        "{}\n\nFrom the page:\n{}",
        out.join("\n"),
        html_to_text(body)
    ))
}

/// One buy-box offer, such as `$119.99 (new)`. Some prices are only for Prime members.
fn offer_price(offer: &Value) -> Option<String> {
    let price = offer.get("displayPrice")?.as_str()?;
    let kind = match offer.get("buyingOptionType")?.as_str()? {
        "PRIME_SAVINGS_UPSELL" => "with Prime".into(),
        other => other.to_ascii_lowercase().replace('_', " "),
    };
    Some(format!("{price} ({kind})"))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    const PAGE: &str = r#"<head><title>Amazon.com</title><link rel="canonical" href="https://www.amazon.com/clp/B0B41YH9B6"/></head>
<div data-csa-c-asin=""></div><div>All Departments</div><div data-csa-c-asin="B0B41YH9B6"></div>
<div>{"desktop_buybox_group_1":[{"displayPrice":"$109.99","buyingOptionType":"PRIME_SAVINGS_UPSELL"},{"displayPrice":"$119.99","buyingOptionType":"NEW"}]}</div>
<span class="a-size-medium primary-availability-message"> In Stock </span>
<span data-csa-c-delivery-price="FREE" data-csa-c-delivery-time="Sunday, December 27">FREE</span>
<div id="merchantInfoFeature_feature_div"><span class="offer-display-feature-text-message">Bestqi</span></div>
<span id="productTitle" class="t"> ErGear &amp; Desk </span>
<span id="acrPopover" class="reviewCountTextLinkedHistogram noUnderline" title="4.5 out of 5 stars"></span>
<span id="acrCustomerReviewText" aria-label="11,966 Reviews">(11,966)</span><p>About this item</p>"#;

    #[test]
    fn product_page_leads_with_what_a_shopper_decides_on() {
        assert_eq!(
            product_text(PAGE).unwrap(),
            "ErGear & Desk\nhttps://www.amazon.com/dp/B0B41YH9B6\nPrice: $109.99 (with Prime), $119.99 (new)\nStock: In Stock\nDelivery: FREE, Sunday, December 27 (signed out, to the area Amazon guessed)\nSold by: Bestqi\nRating: 4.5 out of 5 stars, 11,966 reviews\n\nFrom the page:\nErGear & Desk\n\n(11,966)\nAbout this item"
        );
    }

    #[test]
    fn a_missing_price_is_said_and_other_pages_are_left_alone() {
        let page = PAGE
            .replace("_buybox_group_1", "")
            .replace("primary-availability", "x");
        let text = product_text(&page).unwrap();
        assert!(text.contains("Price: not shown"), "{text}");
        assert!(!text.contains("Stock:"), "{text}");
        assert_eq!(product_text(&PAGE.replace("productTitle", "x")), None);
        assert_eq!(product_text("<p>Hello</p>"), None);
    }
}
