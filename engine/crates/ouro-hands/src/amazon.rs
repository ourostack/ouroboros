//! Reads Amazon's own search and product pages for `web_search` and `fetch_url`.
//!
//! Amazon's Conditions of Use ask an agent to name itself (`Agent/<name>`, see
//! [`crate::web::agent_user_agent`]), not to solve CAPTCHAs and to stop when refused, so nothing
//! here retries, disguises itself or looks for another way in.

use crate::search::{SearchHit, clean_text};
use crate::web::{after_element, html_to_text, strip_html_comments, strip_tag_blocks};
use serde_json::Value;

pub(crate) const CAPTCHA_REFUSAL: &str = "Amazon refused this agent with a CAPTCHA, which agents don't solve; a person can open the link";

/// Whether the page is Amazon's CAPTCHA form, not a page that writes about it.
pub(crate) fn is_captcha(html: &str) -> bool {
    html.contains("action=\"/errors/validateCaptcha\"")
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
    let hits: Vec<SearchHit> = products
        .filter(|card| !card.contains("puis-sponsored-label-text"))
        .filter_map(|card| {
            let asin = card.split('"').next()?;
            // Some cards give the brand a heading of its own, ahead of the product's name.
            let headings: Vec<&str> = card
                .split("<h2")
                .skip(1)
                .filter_map(|rest| between(rest, ">", "</h2>"))
                .collect();
            let title = clean_text(&headings.join(" "), 200);
            let price = card
                .match_indices("<span class=\"a-price\"")
                .find(|(at, _)| {
                    card[..*at]
                        .rfind("<a ")
                        .is_some_and(|link| card[link..*at].contains(&format!("/dp/{asin}")))
                })
                .and_then(|(at, tag)| {
                    let offer = card[at + tag.len()..].split(tag).next()?;
                    let price = between(offer, "a-offscreen\">", "<")?;
                    // "$0.00" can need a membership; Amazon says so, and the price to buy, below it.
                    let terms = [">Free with ", ">Or $"].iter().filter_map(|start| {
                        let (at, _) = offer.match_indices(start).next()?;
                        offer[at + 1..].split('<').next()
                    });
                    Some(
                        std::iter::once(price)
                            .chain(terms.map(str::trim))
                            .collect::<Vec<_>>()
                            .join(", "),
                    )
                });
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
                Some(price.as_deref().unwrap_or("no price shown")),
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
        .collect();
    if truncated && hits.is_empty() {
        return Err("the part of the page that was read held only ads".into());
    }
    Ok(hits)
}

fn between<'a>(text: &'a str, start: &str, end: &str) -> Option<&'a str> {
    text.split_once(start)?
        .1
        .split_once(end)
        .map(|(inner, _)| inner)
}

/// The text of the first element whose tag carries `marker`.
fn element_text(html: &str, marker: &str) -> Option<String> {
    let (_, rest) = html.split_once(marker)?;
    Some(clean_text(between(rest, ">", "<")?, 400)).filter(|text| !text.is_empty())
}

/// The JSON value that follows `key` in a page's inline script.
fn json_after(html: &str, key: &str) -> Option<Value> {
    // An attribute can end in the same words, so only a key with a colon after it counts.
    let rest = html
        .split(key)
        .skip(1)
        .find_map(|rest| rest.trim_start().strip_prefix(':'))?;
    serde_json::Deserializer::from_str(rest)
        .into_iter()
        .next()?
        .ok()
}

/// The size, colour or format this page's price is for, then the ASIN of each one that differs
/// from it in a single option.
fn options(html: &str, market: &str, asin: &str) -> Option<String> {
    let variants = json_after(html, "\"dimensionValuesDisplayData\"")?;
    let labels = json_after(html, "\"variationDisplayLabels\"")?;
    let dimensions = json_after(html, "\"dimensions\"")?;
    let names: Vec<&str> = dimensions
        .as_array()?
        .iter()
        .map(|key| labels.get(key.as_str()?)?.as_str())
        .collect::<Option<_>>()?;
    let values = |variant: &Value| -> Option<Vec<String>> {
        let values = variant.as_array()?.iter();
        values.map(|v| Some(clean_text(v.as_str()?, 200))).collect()
    };
    let chosen = values(variants.get(asin)?)?;
    let picked: Vec<String> = names
        .iter()
        .zip(&chosen)
        .map(|(name, value)| format!("{name} {value}"))
        .collect();
    let mut out = format!(
        "Options: {}. The price, stock and delivery here are for this choice only.",
        picked.join(", ")
    );
    let mut others: Vec<(usize, f64, String, &String)> = variants
        .as_object()?
        .iter()
        .filter_map(|(other, variant)| {
            let theirs = values(variant)?;
            let mut differing = (0..names.len()).filter(|&i| theirs.get(i) != chosen.get(i));
            let (at, None) = (differing.next()?, differing.next()) else {
                return None;
            };
            let value = theirs.get(at)?.clone();
            // Sizes read in order (9, 9.5, 10), and values without a number come last.
            let number = value.split(' ').next()?.parse().unwrap_or(f64::INFINITY);
            Some((at, number, value, other))
        })
        .collect();
    others.sort_by(|a, b| (a.0, &a.2).cmp(&(b.0, &b.2)));
    others.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.total_cmp(&b.1)));
    if !others.is_empty() {
        out.push_str(&format!(
            " Fetch https://www.amazon.{market}/dp/<code> for another's:"
        ));
    }
    for (at, name) in names.iter().enumerate() {
        let list: Vec<String> = others
            .iter()
            .filter(|other| other.0 == at)
            .map(|(_, _, value, code)| format!("{value} ({code})"))
            .collect();
        if !list.is_empty() {
            out.push_str(&format!("\n  Other {name}: {}", list.join("; ")));
        }
    }
    Some(out)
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
    // Kindle and grocery pages have no offer list, only the price a screen reader is given.
    let prices: Vec<String> = json_after(html, "_buybox_group_1\"")
        .and_then(|offers| Some(offers.as_array()?.iter().filter_map(offer_price).collect()))
        .filter(|prices: &Vec<String>| !prices.is_empty())
        .or_else(|| {
            Some(vec![element_text(
                html,
                "apex-pricetopay-accessibility-label",
            )?])
        })
        .unwrap_or_default();
    out.push(if prices.is_empty() {
        "Price: not shown; Amazon may want an option picked or a sign-in".into()
    } else {
        format!("Price: {}", prices.join(", "))
    });
    out.extend(options(html, market, asin));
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
        ("Stock", element_text(html, "primary-availability-message")),
        ("Delivery", delivery),
        ("Sold by", seller),
        ("Rating", rating),
    ] {
        if let Some(value) = value {
            out.push(format!("{name}: {value}"));
        }
    }
    // Data and unfilled templates that Amazon's scripts would have replaced.
    let text = html_to_text(&shown(body));
    let page: Vec<&str> = text
        .lines()
        .filter(|line| !line.starts_with("{\"") && !line.contains("${"))
        .collect();
    Some(format!(
        "{}\n\nFrom the page:\n{}",
        out.join("\n"),
        page.join("\n")
    ))
}

/// The page without its unfilled templates (`aok-hidden`) or the price blocks of each offer
/// that isn't picked. Other hidden parts stay: the specification table is one until it is opened.
fn shown(html: &str) -> String {
    // Scripts hold markup of their own, which would throw off where an element ends.
    let html = strip_tag_blocks(&strip_html_comments(html), "script");
    let mut out = String::with_capacity(html.len());
    let mut rest = html.as_str();
    while let Some((before, tag)) = rest.split_once('<') {
        out.push_str(before);
        let (attributes, after) = tag.split_once('>').unwrap_or((tag, ""));
        let hidden = attributes.contains("aok-hidden")
            || attributes.contains("_desktop_") && attributes.contains("display:none");
        let name = attributes.split_whitespace().next().unwrap_or_default();
        rest = match hidden.then(|| after_element(after, name)).flatten() {
            Some(after) => after,
            None => {
                out.push('<');
                tag
            }
        };
    }
    out + rest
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
<div data-csa-c-content-id="desktop_buybox_group_1"> </div><div>{"desktop_buybox_group_1":[{"displayPrice":"$109.99","buyingOptionType":"PRIME_SAVINGS_UPSELL"},{"displayPrice":"$119.99","buyingOptionType":"NEW"}]}</div>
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
    fn a_page_without_an_offer_list_still_gives_its_price() {
        let label = r#"<span data-l="{priceToPay}" class="aok-offscreen apex-pricetopay-accessibility-label"> $14.99 with 32 percent savings </span><b id="productTitle""#;
        let page = PAGE
            .replace("_buybox_group_1", "")
            .replace("availability-message", "availability-message a-text-bold")
            .replace("<span id=\"productTitle\"", label);
        let text = product_text(&page).unwrap();
        assert!(
            text.contains("Price: $14.99 with 32 percent savings\nStock: In Stock"),
            "{text}"
        );
        // One offer in an unknown shape doesn't hide the others.
        let page = PAGE.replace("\"$109.99\"", "null");
        let text = product_text(&page).unwrap();
        assert!(text.contains("Price: $119.99 (new)\n"), "{text}");
    }

    #[test]
    fn a_product_with_options_says_which_one_the_price_is_for() {
        let data = r#"<script>"dimensions" : ["color_name","size_name"], "dimensionValuesDisplayData" : {"B0B41YH9B6":["Black","10"],"B000000095":["Black","9.5"],"B000000011":["Black","11"],"B0000WHITE":["White","10"],"B00WHITE11":["White","11"]}, "variationDisplayLabels" : {"size_name":"Size","color_name":"Color"}</script><p>${cardName} unavailable</p><p>{"raw":1}</p>"#;
        let text = product_text(&format!("{PAGE}{data}")).unwrap();
        assert!(
            text.contains("\nOptions: Color Black, Size 10. The price, stock and delivery here are for this choice only. Fetch https://www.amazon.com/dp/<code> for another's:\n  Other Color: White (B0000WHITE)\n  Other Size: 9.5 (B000000095); 11 (B000000011)\nStock:"),
            "{text}"
        );
        assert!(
            !text.contains("cardName") && !text.contains("raw"),
            "{text}"
        );
    }

    #[test]
    fn a_price_that_needs_a_membership_says_so() {
        let card = |asin: &str, terms: &str| {
            format!(
                r#"<div data-asin="{asin}" data-component-type="s-search-result"><h2>Book</h2><a href="/dp/{asin}/"><span class="a-price"><span class="a-offscreen">$0.00</span></span></a>{terms}<a href="/dp/AUDIO/"><span class="a-price"><span class="a-offscreen">$0.00</span></span></a><span>Free with Audible trial</span></div>"#
            )
        };
        let html = card(
            "B07VDJBKNJ",
            "<span>Free with Kindle+ membership </span><span>Or $1.99 to buy</span>",
        ) + &card("B01MYGHQC1", "");
        let hits = parse_amazon_results(&html, false, 5).unwrap();
        assert_eq!(
            hits[0].snippet,
            "$0.00, Free with Kindle+ membership, Or $1.99 to buy"
        );
        assert_eq!(hits[1].snippet, "$0.00");
    }

    #[test]
    fn only_the_captcha_form_itself_is_a_refusal() {
        assert!(is_captcha(
            "<form method=\"get\" action=\"/errors/validateCaptcha\" name=\"\">"
        ));
        assert!(!is_captcha(
            "<code>action=&quot;/errors/validateCaptcha&quot;</code> {\"t\":\"action=\\\"/errors/validateCaptcha\\\"\"}"
        ));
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
    /// Markup from https://www.amazon.com/dp/B08BFMV68M and B08PP48979 on 2026-12-22, and
    /// B07ZPKN6YR on 2026-12-23.
    #[test]
    fn page_text_leaves_out_unfilled_countdowns_and_the_price_of_an_offer_not_picked() {
        let page = r#"<link rel="canonical" href="https://www.amazon.com/x/dp/B08BFMV68M"/>
            <div data-csa-c-asin="B08BFMV68M"></div><span id="productTitle"> Kettle </span>
            <span id="deals_countdown_timer_from_hours_screen_reader_label" class="aok-hidden">Limited time deal NO_OF_HOURS hours NO_OF_MINUTES minutes</span>
            <span>Limited time deal</span>
            <div id="apex_desktop_newAccordionRow"
                 style=""><div><span>$53.99</span></div><div>FREE Returns</div></div>
            <div id="apex_desktop_usedAccordionRow"
                 style="display:none;"><script>x = "<div>";</script><div><span>$51.29</span></div><div>FREE Returns</div></div>
            <div id="reinvent_price_desktop_newAccordionRow"
                 style="display:none;">Pay $85.65 $145.65 upon approval for Amazon Visa.</div>
            <div style="display:none;">Wattage 1500 watts</div>"#;
        let text = product_text(page).unwrap();
        let (_, body) = text.split_once("From the page:\n").unwrap();
        let lines: Vec<&str> = body.lines().filter(|line| !line.is_empty()).collect();
        assert_eq!(
            lines,
            [
                "Kettle",
                "Limited time deal",
                "$53.99",
                "FREE Returns",
                "Wattage 1500 watts"
            ]
        );
    }
}
