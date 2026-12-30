//! GitHub issues and pull requests for `fetch_url`, read through the `gh` this computer is signed
//! in to. Their web pages tell a signed-out reader that a private one doesn't exist, and a picture
//! in one has an address only GitHub's own answer opens, for five minutes.

use crate::web::{decode_html_entities, html_to_text};
use ouro_core::exec::{find_program, tool_path};
use serde_json::Value;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};
use url::Url;

/// What reads `gh api <path>`: the program itself, or a test's stand-in.
pub(crate) type Get = dyn Fn(&str, Duration) -> Result<String, String> + Send + Sync;

/// The API path for the page `url` shows, and for what was written under it when `url` names the
/// whole page and not one comment.
pub(crate) fn asks(url: &Url) -> Option<(String, Option<String>)> {
    if url.scheme() != "https" || !matches!(url.host_str(), Some("github.com" | "www.github.com")) {
        return None;
    }
    let mut at = url.path_segments()?.filter(|part| !part.is_empty());
    let (owner, repo, kind, number) = (at.next()?, at.next()?, at.next()?, at.next()?);
    if !matches!(kind, "issues" | "pull") || number.parse::<u64>().is_err() {
        return None;
    }
    let repo = format!("repos/{owner}/{repo}");
    let id = |after: &str| {
        let id = url.fragment()?.strip_prefix(after)?;
        id.parse::<u64>().ok()
    };
    if let Some(id) = id("issuecomment-") {
        return Some((format!("{repo}/issues/comments/{id}"), None));
    }
    if let Some(id) = id("discussion_r") {
        return Some((format!("{repo}/pulls/comments/{id}"), None));
    }
    if let Some(id) = id("pullrequestreview-") {
        return Some((format!("{repo}/pulls/{number}/reviews/{id}"), None));
    }
    let whole = format!("{repo}/issues/{number}");
    let under = format!("{whole}/comments?per_page=100");
    Some((whole, Some(under)))
}

/// What the page says, and the address of each picture in it, in order.
pub(crate) fn read(url: &Url, get: &Get, limit: Duration) -> Result<(String, Vec<String>), String> {
    let (page, under) = asks(url).ok_or("not a GitHub issue or pull request")?;
    let parse = |said: String| {
        serde_json::from_str::<Value>(&said)
            .map_err(|e| format!("GitHub's answer can't be read: {e}"))
    };
    let first = parse(get(&page, limit)?)?;
    let mut pictures = Vec::new();
    let mut text = String::new();
    if let Some(title) = first["title"].as_str() {
        let state = first["state"].as_str().unwrap_or("state unknown");
        text.push_str(&format!("{title} ({state})\n"));
    }
    text.push_str(&entry(&first, &mut pictures));
    if let Some(under) = under.filter(|_| first["comments"] != 0) {
        let said = parse(get(&under, limit)?)?;
        let said = said.as_array().map_or(&[][..], Vec::as_slice);
        for comment in said {
            text.push_str("\n\n---\n");
            text.push_str(&entry(comment, &mut pictures));
        }
        let all = first["comments"].as_u64().unwrap_or_default();
        if all > said.len() as u64 {
            text.push_str(&format!("\n\n[the first {} of {all} comments]", said.len()));
        }
    }
    Ok((text, pictures))
}

/// Who wrote it, when and where, then what it says.
fn entry(of: &Value, pictures: &mut Vec<String>) -> String {
    let said = |key: &str| of[key].as_str().unwrap_or_default();
    let when = [said("created_at"), said("submitted_at")].concat();
    let who = of["user"]["login"].as_str().unwrap_or("someone");
    let body = mark_pictures(said("body_html"), pictures);
    format!(
        "{who}, {when}, {}\n\n{}",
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

    fn path(url: &str) -> Option<(String, Option<String>)> {
        asks(&Url::parse(url).unwrap())
    }

    #[test]
    fn a_link_names_a_page_or_one_comment() {
        let one = |p: &str| Some((p.to_string(), None));
        let base = "https://github.com/acme/app";
        assert_eq!(
            path(&format!("{base}/issues/7#issuecomment-42")),
            one("repos/acme/app/issues/comments/42")
        );
        assert_eq!(
            path(&format!("{base}/pull/7/files#discussion_r43")),
            one("repos/acme/app/pulls/comments/43")
        );
        assert_eq!(
            path(&format!("{base}/pull/7#pullrequestreview-44")),
            one("repos/acme/app/pulls/7/reviews/44")
        );
        for link in ["issues/7", "pull/7", "issues/7#top"] {
            let (page, under) = path(&format!("{base}/{link}")).unwrap();
            assert_eq!(page, "repos/acme/app/issues/7");
            assert_eq!(
                under.unwrap(),
                "repos/acme/app/issues/7/comments?per_page=100"
            );
        }
        for other in [
            "https://github.com/acme/app",
            "https://github.com/acme/app/issues",
            "https://github.com/acme/app/issues/new",
            "https://github.com/acme/app/blob/main/README.md",
            "https://github.com.evil.example/acme/app/issues/7",
            "http://github.com/acme/app/issues/7",
        ] {
            assert_eq!(path(other), None, "{other}");
        }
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
