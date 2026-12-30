//! GitHub issues and pull requests for `fetch_url`, read through the `gh` this computer is signed
//! in to. Their web pages tell a signed-out reader that a private one doesn't exist, and a picture
//! in one has an address only GitHub's own answer opens, for five minutes.

use crate::web::{decode_html_entities, html_to_text};
use ouro_core::exec::{find_program, tool_path};
use serde_json::Value;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};
use url::Url;

/// The most GitHub lists at a time.
const PAGE: u64 = 100;

/// What reads `gh api <path>`: the program itself, or a test's stand-in.
pub(crate) type Get = dyn Fn(&str, Duration) -> Result<String, String> + Send + Sync;

/// What to ask the API for.
#[derive(Debug, PartialEq)]
pub(crate) enum Ask {
    /// One comment or review, by its path.
    One(String),
    /// Everything written on an issue, or on a pull request, by repository and number.
    Whole {
        repo: String,
        number: u64,
        pull: bool,
    },
}

/// What the page `url` shows, or `None` for one that `gh` can't stand in for, such as a pull
/// request's changed files.
pub(crate) fn asks(url: &Url) -> Option<Ask> {
    if url.scheme() != "https" || !matches!(url.host_str(), Some("github.com" | "www.github.com")) {
        return None;
    }
    let mut at = url.path_segments()?.filter(|part| !part.is_empty());
    let (owner, repo, kind) = (at.next()?, at.next()?, at.next()?);
    let number = at.next()?.parse::<u64>().ok()?;
    let pull = match kind {
        "issues" => false,
        "pull" => true,
        _ => return None,
    };
    let repo = format!("repos/{owner}/{repo}");
    let id = |after: &str| url.fragment()?.strip_prefix(after)?.parse::<u64>().ok();
    if let Some(id) = id("issuecomment-") {
        return Some(Ask::One(format!("{repo}/issues/comments/{id}")));
    }
    if let Some(id) = id("discussion_r") {
        return Some(Ask::One(format!("{repo}/pulls/comments/{id}")));
    }
    if let Some(id) = id("pullrequestreview-") {
        return Some(Ask::One(format!("{repo}/pulls/{number}/reviews/{id}")));
    }
    at.next()
        .is_none()
        .then_some(Ask::Whole { repo, number, pull })
}

/// What the page says, and the address of each picture in it, in order.
pub(crate) fn read(ask: &Ask, get: &Get, limit: Duration) -> Result<(String, Vec<String>), String> {
    let until = Instant::now() + limit;
    let get = |path: &str| {
        let left = until.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err("GitHub took too long".to_string());
        }
        serde_json::from_str::<Value>(&get(path, left)?)
            .map_err(|e| format!("GitHub's answer can't be read: {e}"))
    };
    let mut pictures = Vec::new();
    let (repo, number, pull) = match ask {
        Ask::One(path) => return Ok((entry(&get(path)?, &mut pictures), pictures)),
        Ask::Whole { repo, number, pull } => (repo, number, *pull),
    };
    let first = get(&format!("{repo}/issues/{number}"))?;
    let state = match first["state"].as_str() {
        _ if first["pull_request"]["merged_at"].is_string() => "merged",
        said => said.unwrap_or("state unknown"),
    };
    let title = first["title"].as_str().unwrap_or("(no title)");
    let mut text = format!("{title} ({state})\n{}", entry(&first, &mut pictures));
    // The oldest and the newest: what a very long talk says in between is counted, not read.
    let all = first["comments"].as_u64().unwrap_or_default();
    let mut lists = Vec::new();
    if all > 0 {
        lists.push(format!("{repo}/issues/{number}/comments?per_page={PAGE}"));
    }
    if all > PAGE {
        let last = all.div_ceil(PAGE);
        let newest = format!("{repo}/issues/{number}/comments?per_page={PAGE}&page={last}");
        lists.push(newest);
    }
    if pull {
        lists.push(format!("{repo}/pulls/{number}/reviews?per_page={PAGE}"));
        lists.push(format!("{repo}/pulls/{number}/comments?per_page={PAGE}"));
    }
    let (mut under, mut missing) = (Vec::new(), Vec::new());
    // Together: each takes `gh` a second or more, and a busy computer several.
    let answers: Vec<_> = std::thread::scope(|scope| {
        let asked: Vec<_> = lists.iter().map(|l| scope.spawn(|| get(l))).collect();
        asked.into_iter().map(|a| a.join()).collect()
    });
    for answer in answers {
        match answer {
            Ok(Ok(Value::Array(said))) => under.extend(said),
            Ok(Err(why)) => missing.push(why),
            _ => missing.push("GitHub's answer can't be read".to_string()),
        }
    }
    // A review with no words of its own only holds the comments beside it.
    under.retain(|one| {
        one["body_html"]
            .as_str()
            .is_some_and(|b| !b.trim().is_empty())
    });
    under.sort_by_key(when);
    for one in &under {
        text.push_str("\n\n---\n");
        text.push_str(&entry(one, &mut pictures));
    }
    if all > PAGE * 2 {
        text.push_str(&format!(
            "\n\n[{all} comments in all; only the oldest and the newest are here]"
        ));
    }
    for why in missing {
        text.push_str(&format!("\n\n[some comments couldn't be read: {why}]"));
    }
    Ok((text, pictures))
}

fn when(of: &Value) -> String {
    let said = |key: &str| of[key].as_str().unwrap_or_default();
    [said("created_at"), said("submitted_at")].concat()
}

/// Who wrote it, when and where, then what it says.
fn entry(of: &Value, pictures: &mut Vec<String>) -> String {
    let said = |key: &str| of[key].as_str().unwrap_or_default();
    let who = of["user"]["login"].as_str().unwrap_or("someone");
    let body = mark_pictures(said("body_html"), pictures);
    format!(
        "{who}, {}, {}\n\n{}",
        when(of),
        said("html_url"),
        html_to_text(&body)
    )
}

/// `html` with each `<img>` as `[picture N: what it shows]`, its address added to `pictures`.
fn mark_pictures(html: &str, pictures: &mut Vec<String>) -> String {
    let mut out = String::new();
    let mut rest = html;
    while let Some(at) = rest.find("<img ") {
        let (before, tag) = rest.split_at(at);
        out.push_str(before);
        let Some(end) = tag.find('>') else {
            break;
        };
        let attr = |name: &str| {
            let value = tag[..end].split_once(&format!(" {name}=\""))?.1;
            Some(decode_html_entities(value.split('"').next()?))
        };
        if let Some(src) = attr("src") {
            pictures.push(src);
            let alt = attr("alt").filter(|alt| !alt.trim().is_empty());
            let alt = alt.map(|alt| format!(": {}", alt.replace('<', "&lt;")));
            out.push_str(&format!(
                "[picture {}{}]",
                pictures.len(),
                alt.unwrap_or_default()
            ));
        }
        rest = &tag[end + 1..];
    }
    out.push_str(rest);
    out
}

/// `gh api <path>`, with what people wrote as HTML, whose pictures open.
pub(crate) fn gh(path: &str, limit: Duration) -> Result<String, String> {
    let mut gh = Command::new("gh");
    gh.args([
        "api",
        "-H",
        "Accept: application/vnd.github.full+json",
        path,
    ])
    .env("PATH", tool_path())
    .env("GH_PROMPT_DISABLED", "1")
    .env("GH_NO_UPDATE_NOTIFIER", "1");
    find_program(&mut gh);
    let scratch = tempfile::tempdir().map_err(|e| format!("no scratch folder: {e}"))?;
    let (out, err) = (scratch.path().join("out"), scratch.path().join("err"));
    let file = |at| std::fs::File::create(at).map_err(|e| format!("no scratch file: {e}"));
    let mut child = gh
        .stdin(Stdio::null())
        .stdout(file(&out)?)
        .stderr(file(&err)?)
        .spawn()
        .map_err(|e| format!("`gh` could not start: {e}"))?;
    let started = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if started.elapsed() < limit => std::thread::sleep(Duration::from_millis(20)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("`gh` gave no answer in {} s", limit.as_secs()));
            }
        }
    };
    let read = |at| std::fs::read(at).map(|b| String::from_utf8_lossy(&b).into_owned());
    if status.success() {
        return read(&out).map_err(|e| format!("`gh`'s answer can't be read: {e}"));
    }
    let why = read(&err).unwrap_or_default();
    let why = why.lines().rfind(|l| !l.trim().is_empty());
    Err(why
        .unwrap_or("`gh` failed and didn't say why")
        .trim()
        .to_string())
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_link_names_a_page_or_one_comment() {
        let ask = |link: &str| asks(&Url::parse(link).unwrap());
        let base = "https://github.com/acme/app";
        for (link, path) in [
            ("issues/7#issuecomment-42", "issues/comments/42"),
            ("pull/7/files#discussion_r43", "pulls/comments/43"),
            ("pull/7#pullrequestreview-44", "pulls/7/reviews/44"),
        ] {
            let path = format!("repos/acme/app/{path}");
            assert_eq!(ask(&format!("{base}/{link}")), Some(Ask::One(path)));
        }
        for (link, pull) in [
            ("issues/7", false),
            ("pull/7/", true),
            ("issues/7#top", false),
        ] {
            let whole = Ask::Whole {
                repo: "repos/acme/app".into(),
                number: 7,
                pull,
            };
            assert_eq!(ask(&format!("{base}/{link}")), Some(whole));
        }
        for other in [
            "https://github.com/acme/app",
            "https://github.com/acme/app/issues/new",
            "https://github.com/acme/app/pull/7/files",
            "https://github.com/acme/app/blob/main/README.md",
            "https://github.com.evil.example/acme/app/issues/7",
            "http://github.com/acme/app/issues/7",
        ] {
            assert_eq!(ask(other), None, "{other}");
        }
    }

    #[test]
    fn a_merged_pull_request_has_its_reviews_and_what_failed_is_said() {
        let said = |who: &str, at: &str, body: &str| json!({"user": {"login": who}, "created_at": at, "html_url": "u", "body_html": body});
        let get = move |path: &str, _: Duration| {
            let answer = match path {
                "repos/acme/app/issues/7" => json!({
                    "title": "Oil the door", "state": "closed", "comments": 230,
                    "pull_request": {"merged_at": "2026-12-30T12:00:00Z"},
                    "user": {"login": "sam"}, "created_at": "1", "html_url": "u",
                    "body_html": "<p>First</p>",
                }),
                "repos/acme/app/issues/7/comments?per_page=100" => {
                    json!([said("ana", "2", "<p>Oldest</p>")])
                }
                "repos/acme/app/issues/7/comments?per_page=100&page=3" => {
                    json!([said("ana", "5", "<p>Newest</p>")])
                }
                "repos/acme/app/pulls/7/reviews?per_page=100" => {
                    json!([said("bo", "3", ""), said("bo", "4", "<p>Looks right</p>")])
                }
                other => return Err(format!("no answer for {other}")),
            };
            Ok(answer.to_string())
        };
        let ask = Ask::Whole {
            repo: "repos/acme/app".into(),
            number: 7,
            pull: true,
        };
        let (text, _) = read(&ask, &get, Duration::from_secs(9)).unwrap();
        assert_eq!(
            text,
            "Oil the door (merged)\nsam, 1, u\n\nFirst\n\n---\nana, 2, u\n\nOldest\n\n---\n\
             bo, 4, u\n\nLooks right\n\n---\nana, 5, u\n\nNewest\n\n[230 comments in all; only the \
             oldest and the newest are here]\n\n[some comments couldn't be read: no answer for \
             repos/acme/app/pulls/7/comments?per_page=100]"
        );
        assert_eq!(
            read(&ask, &get, Duration::ZERO).unwrap_err(),
            "GitHub took too long"
        );
    }

    #[test]
    fn pictures_are_numbered_where_they_stand_and_keep_their_whole_address() {
        let mut pictures = Vec::new();
        let html = "<p>Before <a href=\"x\"><img src=\"https://img.example/a.png?jwt=1&amp;b=2\" \
                    alt=\"The &lt;new&gt; button\" width=\"3\"></a></p><p><img alt=\"\" \
                    src=\"https://img.example/b.png\"> after</p>";
        let text = html_to_text(&mark_pictures(html, &mut pictures));
        assert_eq!(
            text,
            "Before [picture 1: The <new> button]\n\n[picture 2] after"
        );
        assert_eq!(
            pictures,
            [
                "https://img.example/a.png?jwt=1&b=2",
                "https://img.example/b.png"
            ]
        );
    }
}
