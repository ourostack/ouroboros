//! Priority comes from GitHub's merged PRs and closing-issue links, not release-note prose.

use super::{
    DEFAULT_REPO, HttpsReleaseTransport, MAX_API_BYTES, PAGE, ReleaseTransport, validate_release,
};
use serde_json::{Value, json};
use std::cell::RefCell;
use std::cmp::Ordering;
use std::collections::BTreeSet;
use std::process::Command;

const INCOMPLETE: &str = "GitHub priority metadata is incomplete";

fn sha(value: &Value) -> Result<&str, String> {
    value
        .as_str()
        .filter(|s| s.len() == 40 && s.bytes().all(|b| b.is_ascii_hexdigit()))
        .ok_or_else(|| INCOMPLETE.into())
}

fn nodes(value: &Value) -> Result<&Vec<Value>, String> {
    if value["pageInfo"]["hasNextPage"] != false {
        return Err(INCOMPLETE.into());
    }
    value["nodes"].as_array().ok_or_else(|| INCOMPLETE.into())
}

fn labelled(value: &Value) -> Result<bool, String> {
    Ok(nodes(value)?
        .iter()
        .any(|label| label["name"] == "priority"))
}

/// Every commit after `base` up to `tag`, oldest first. GitHub answers a page at a time.
fn added(transport: &dyn ReleaseTransport, base: &str, tag: &str) -> Result<Vec<String>, String> {
    let mut commits: Vec<String> = Vec::new();
    let mut total = None;
    for page in 1.. {
        let comparison = transport.get_json(&format!(
            "https://api.github.com/repos/{DEFAULT_REPO}/compare/{base}...{tag}{PAGE}{page}"
        ))?;
        let says = comparison["total_commits"].as_u64().ok_or(INCOMPLETE)?;
        let found = comparison["commits"].as_array().ok_or(INCOMPLETE)?;
        if comparison["status"] != "ahead"
            || comparison["merge_base_commit"]["sha"] != base
            || *total.get_or_insert(says) != says
            || found.is_empty()
        {
            return Err(INCOMPLETE.into());
        }
        for commit in found {
            commits.push(sha(&commit["sha"])?.to_owned());
        }
        match (commits.len() as u64).cmp(&says) {
            Ordering::Less => {}
            Ordering::Equal => break,
            Ordering::Greater => return Err(INCOMPLETE.into()),
        }
    }
    Ok(commits)
}

/// Only commits added after `base` can make the candidate urgent. An incomplete comparison or
/// connection is unknown, never evidence that a release may interrupt work. `ordinary` keeps the
/// commits found to be no priority fix, which aren't asked about again: a repeat costs only what
/// failed, and the next release only what it adds. A label added to one of them later is missed
/// until the job's next run.
pub(super) fn check(
    transport: &dyn ReleaseTransport,
    query: &dyn Fn(&str) -> Result<Value, String>,
    base: &str,
    tag: &str,
    ordinary: &RefCell<BTreeSet<String>>,
) -> Result<Option<String>, String> {
    sha(&json!(base))?;
    validate_release(tag)?;
    let commits = added(transport, base, tag)?;
    let candidate = commits.last().ok_or(INCOMPLETE)?.clone();
    let commits: BTreeSet<&str> = commits.iter().map(String::as_str).collect();
    let ask = |text: &str| {
        let answer = query(text)?;
        match answer.get("errors") {
            Some(errors) => Err(format!(
                "GitHub could not answer the priority query: {errors}"
            )),
            None => Ok(answer),
        }
    };
    // #4858 worker, 2026-12-29: ten commits per query keeps nested GitHub connections below
    // its node budget. Conservative fan-out estimate; a truncated connection stays unknown.
    let unread: Vec<&str> = {
        let ordinary = ordinary.borrow();
        let unread = commits.iter().filter(|c| !ordinary.contains(**c));
        unread.copied().collect()
    };
    for batch in unread.chunks(10) {
        let fields: String = batch
            .iter()
            .enumerate()
            .map(|(i, commit)| {
                format!(
                    "c{i}:object(oid:\"{commit}\"){{... on Commit{{oid \
                     associatedPullRequests(first:10){{pageInfo{{hasNextPage}} nodes{{\
                     merged baseRefName repository{{nameWithOwner}} mergeCommit{{oid}} \
                     labels(first:100){{pageInfo{{hasNextPage}} nodes{{name}}}} \
                     closingIssuesReferences(first:10){{pageInfo{{hasNextPage}} nodes{{\
                     repository{{nameWithOwner}} \
                     labels(first:100){{pageInfo{{hasNextPage}} nodes{{name}}}}}}}}}}}}}}}}"
                )
            })
            .collect();
        let text = format!("{{repository(owner:\"ourostack\",name:\"ouroboros\"){{{fields}}}}}");
        // One slow or failed answer among many would otherwise cost the whole check.
        let answer = ask(&text).or_else(|_| ask(&text))?;
        for (i, commit) in batch.iter().enumerate() {
            let object = &answer["data"]["repository"][format!("c{i}")];
            if object["oid"] != *commit {
                return Err(INCOMPLETE.into());
            }
            for pr in nodes(&object["associatedPullRequests"])? {
                if pr["merged"] != true
                    || pr["baseRefName"] != "main"
                    || pr["repository"]["nameWithOwner"] != DEFAULT_REPO
                    || !commits.contains(sha(&pr["mergeCommit"]["oid"])?)
                {
                    continue;
                }
                if labelled(&pr["labels"])? {
                    return Ok(Some(candidate));
                }
                for issue in nodes(&pr["closingIssuesReferences"])? {
                    if issue["repository"]["nameWithOwner"] == DEFAULT_REPO
                        && labelled(&issue["labels"])?
                    {
                        return Ok(Some(candidate));
                    }
                }
            }
        }
        ordinary
            .borrow_mut()
            .extend(batch.iter().map(ToString::to_string));
    }
    Ok(None)
}

/// GitHub's API with a sign-in or not at all: the labels can't be read without one, so asking
/// anonymously would only use up the 60 requests an hour that installs share.
pub(super) struct SignedIn<'a>(pub(super) &'a HttpsReleaseTransport);

impl ReleaseTransport for SignedIn<'_> {
    fn get_json(&self, url: &str) -> Result<Value, String> {
        if self.0.github_token.is_some() {
            return self.0.ask_github(url);
        }
        match self.0.gh_release(url) {
            Some(Ok(answer)) if answer["status"] == "404" => Err(super::missing(url)),
            Some(answer) => answer.map_err(unavailable),
            None => Err(INCOMPLETE.into()),
        }
    }

    fn get_bytes(&self, url: &str, max_bytes: usize) -> Result<Vec<u8>, String> {
        self.0.get_bytes(url, max_bytes)
    }
}

fn unavailable(e: super::GhFailure) -> String {
    format!(
        "GitHub priority metadata is unavailable: {}{}",
        e.why, e.advice
    )
}

/// Reuse the updater's credential custody and bounded JSON reads. A machine without GitHub
/// access still gets ordinary quiet updates and the existing daily fallback.
pub(crate) fn released(
    base: &str,
    tag: &str,
    ordinary: &RefCell<BTreeSet<String>>,
) -> Result<Option<String>, String> {
    let transport = HttpsReleaseTransport::new(crate::cli_version());
    check(
        &SignedIn(&transport),
        &|query| graphql(&transport, query),
        base,
        tag,
        ordinary,
    )
}

fn graphql(transport: &HttpsReleaseTransport, query: &str) -> Result<Value, String> {
    if let Some(token) = &transport.github_token {
        let response = transport
            .api_agent
            .post("https://api.github.com/graphql")
            .set("User-Agent", &transport.user_agent)
            .set("Authorization", &format!("Bearer {}", token.as_str()))
            .set("Content-Type", "application/json")
            .send_string(&json!({"query": query}).to_string())
            .map_err(|e| format!("GitHub priority request failed: {e}"))?;
        let bytes = HttpsReleaseTransport::read_capped(response.into_reader(), MAX_API_BYTES)?;
        return serde_json::from_slice(&bytes).map_err(|e| e.to_string());
    }
    let mut command = Command::new("gh");
    command
        .args(["api", "--hostname", "github.com", "graphql", "-f"])
        .arg(format!("query={query}"))
        .env("PATH", ouro_core::exec::tool_path())
        .env_remove("GH_HOST")
        .env_remove("GITHUB_TOKEN")
        .env_remove("GH_TOKEN")
        .env_remove("GH_DEBUG")
        .env("GH_PROMPT_DISABLED", "1")
        .env("GH_NO_UPDATE_NOTIFIER", "1");
    ouro_core::exec::find_program(&mut command);
    HttpsReleaseTransport::gh_json(command, super::GH_LIMIT).map_err(unavailable)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The check of a job that hasn't looked before.
    fn check(
        transport: &dyn ReleaseTransport,
        query: &dyn Fn(&str) -> Result<Value, String>,
        base: &str,
        tag: &str,
    ) -> Result<Option<String>, String> {
        super::check(transport, query, base, tag, &RefCell::default())
    }

    const OLD: &str = "1111111111111111111111111111111111111111";
    const NEW: &str = "2222222222222222222222222222222222222222";
    const TAG: &str = "v2-2.0.99";

    struct Metadata(Value);

    impl ReleaseTransport for Metadata {
        fn get_json(&self, url: &str) -> Result<Value, String> {
            let range =
                format!("https://api.github.com/repos/{DEFAULT_REPO}/compare/{OLD}...{TAG}");
            let page = url
                .strip_prefix(&format!("{range}?per_page=100&page="))
                .unwrap();
            let page: usize = page.parse().unwrap();
            let mut answer = self.0.clone();
            if let Some(commits) = self.0["commits"].as_array() {
                let page = commits.chunks(100).nth(page - 1).unwrap_or_default();
                answer["commits"] = json!(page);
            }
            Ok(answer)
        }

        fn get_bytes(&self, _: &str, _: usize) -> Result<Vec<u8>, String> {
            panic!("priority metadata must not download or install anything")
        }
    }

    fn connection(nodes: Vec<Value>) -> Value {
        json!({"nodes": nodes, "pageInfo": {"hasNextPage": false}})
    }

    fn comparison() -> Value {
        json!({"status": "ahead", "merge_base_commit": {"sha": OLD},
            "total_commits": 1, "commits": [{"sha": NEW}]})
    }

    fn pr(direct: bool, linked: bool) -> Value {
        let labels = |yes| {
            connection(if yes {
                vec![json!({"name": "priority"})]
            } else {
                vec![]
            })
        };
        json!({"merged": true, "baseRefName": "main",
        "repository": {"nameWithOwner": DEFAULT_REPO}, "mergeCommit": {"oid": NEW},
        "labels": labels(direct), "closingIssuesReferences": connection(vec![
            json!({"repository": {"nameWithOwner": DEFAULT_REPO}, "labels": labels(linked)})
        ])})
    }

    fn answer(pr: Value) -> Value {
        json!({"data": {"repository": {"c0": {"oid": NEW,
            "associatedPullRequests": connection(vec![pr])}}}})
    }

    #[test]
    fn priority_is_a_merged_change_or_an_issue_it_actually_closes() {
        for (direct, linked, urgent) in [
            (true, false, true),
            (false, true, true),
            (false, false, false),
        ] {
            let result = check(
                &Metadata(comparison()),
                &|query| {
                    assert!(query.contains("closingIssuesReferences"));
                    assert!(query.contains(NEW));
                    Ok(answer(pr(direct, linked)))
                },
                OLD,
                TAG,
            );
            assert_eq!(result, Ok(urgent.then(|| NEW.to_owned())));
        }
        eprintln!(
            "::notice title=Priority metadata proof::direct merged priority and qualifying same-repository issue closure accepted; ordinary control not urgent"
        );
    }

    #[test]
    fn priority_witness_names_the_release_head_not_the_earlier_fix() {
        let head = "3333333333333333333333333333333333333333";
        let mut range = comparison();
        range["total_commits"] = json!(2);
        range["commits"] = json!([{"sha": NEW}, {"sha": head}]);
        let mut metadata = answer(pr(true, false));
        metadata["data"]["repository"]["c1"] = json!({"oid": head,
            "associatedPullRequests": connection(vec![])});
        assert_eq!(
            check(&Metadata(range), &|_| Ok(metadata.clone()), OLD, TAG),
            Ok(Some(head.into()))
        );
    }

    #[test]
    fn a_priority_fix_late_in_a_long_range_is_found() {
        let mut shas: Vec<String> = (0..339).map(|n| format!("{n:040x}")).collect();
        shas[330] = NEW.into();
        let mut range = comparison();
        range["total_commits"] = json!(shas.len());
        range["commits"] = shas.iter().map(|sha| json!({"sha": sha})).collect();
        let metadata = |text: &str| {
            let asked = text.split("oid:\"").skip(1).map(|rest| &rest[..40]);
            let objects: serde_json::Map<String, Value> = asked
                .enumerate()
                .map(|(i, sha)| {
                    let prs = if sha == NEW {
                        vec![pr(true, false)]
                    } else {
                        vec![]
                    };
                    let found = json!({"oid": sha, "associatedPullRequests": connection(prs)});
                    (format!("c{i}"), found)
                })
                .collect();
            Ok(json!({"data": {"repository": objects}}))
        };
        assert_eq!(
            check(&Metadata(range), &metadata, OLD, TAG),
            Ok(Some(shas[338].clone()))
        );
    }

    #[test]
    fn a_repeated_check_asks_only_about_what_it_could_not_read() {
        let shas: Vec<String> = (0..289).map(|n| format!("{n:040x}")).collect();
        let mut range = comparison();
        range["total_commits"] = json!(shas.len());
        range["commits"] = shas.iter().map(|sha| json!({"sha": sha})).collect();
        let asked = std::cell::Cell::new(0);
        let late = &shas[285];
        let metadata = |text: &str| {
            asked.set(asked.get() + 1);
            let objects: serde_json::Map<String, Value> = text
                .split("oid:\"")
                .skip(1)
                .map(|rest| &rest[..40])
                .enumerate()
                .map(|(i, sha)| {
                    let mut prs = connection(vec![]);
                    prs["pageInfo"]["hasNextPage"] = json!(sha == late);
                    (
                        format!("c{i}"),
                        json!({"oid": sha, "associatedPullRequests": prs}),
                    )
                })
                .collect();
            Ok(json!({"data": {"repository": objects}}))
        };
        let range = Metadata(range);
        let ordinary = RefCell::default();
        let look = || super::check(&range, &metadata, OLD, TAG, &ordinary);
        assert!(look().is_err());
        assert_eq!(asked.replace(0), 29);
        for _ in 0..30 {
            assert!(look().is_err());
        }
        assert_eq!(asked.get(), 30);
    }

    #[test]
    fn one_failed_answer_is_asked_again_and_a_second_is_unknown() {
        for (failures, found) in [(1, true), (2, false)] {
            for body in [None, Some(json!({"errors": [{"message": "timeout"}]}))] {
                let asked = std::cell::Cell::new(0);
                let result = check(
                    &Metadata(comparison()),
                    &|_| {
                        asked.set(asked.get() + 1);
                        if asked.get() <= failures {
                            return body.clone().ok_or_else(|| "too slow".into());
                        }
                        Ok(answer(pr(true, false)))
                    },
                    OLD,
                    TAG,
                );
                assert_eq!(result.is_ok(), found, "{result:?}");
                assert_eq!(asked.get(), 2);
            }
        }
    }

    #[test]
    fn unrelated_unmerged_or_merely_similar_labels_do_not_interrupt_work() {
        let original = pr(true, false);
        for (key, value) in [
            ("merged", json!(false)),
            ("baseRefName", json!("feature")),
            ("repository", json!({"nameWithOwner": "other/repo"})),
            ("mergeCommit", json!({"oid": OLD})),
            (
                "labels",
                connection(vec![
                    json!({"name": "Priority"}),
                    json!({"name": "priority:high"}),
                ]),
            ),
        ] {
            let mut unrelated = original.clone();
            unrelated[key] = value;
            assert_eq!(
                check(
                    &Metadata(comparison()),
                    &|_| Ok(answer(unrelated.clone())),
                    OLD,
                    TAG
                ),
                Ok(None),
                "{key}"
            );
        }
        let mut foreign = pr(false, true);
        foreign["closingIssuesReferences"]["nodes"][0]["repository"]["nameWithOwner"] =
            json!("other/repo");
        assert_eq!(
            check(
                &Metadata(comparison()),
                &|_| Ok(answer(foreign.clone())),
                OLD,
                TAG
            ),
            Ok(None)
        );
    }

    #[test]
    fn incomplete_missing_or_unavailable_metadata_cannot_grant_priority() {
        for body in [
            Value::Null,
            json!({"errors": [{"message": "unavailable"}]}),
            json!({"data": {"repository": null}}),
        ] {
            assert!(check(&Metadata(comparison()), &|_| Ok(body.clone()), OLD, TAG).is_err());
        }
        assert!(
            check(
                &Metadata(comparison()),
                &|_| Err("offline".into()),
                OLD,
                TAG
            )
            .is_err()
        );
        for (key, value) in [
            ("status", json!("diverged")),
            ("total_commits", json!(251)),
            ("merge_base_commit", json!({"sha": NEW})),
            ("commits", json!([])),
        ] {
            let mut range = comparison();
            range[key] = value;
            assert!(
                check(
                    &Metadata(range),
                    &|_| panic!("unverified range queried"),
                    OLD,
                    TAG
                )
                .is_err(),
                "{key}"
            );
        }
        for key in ["labels", "closingIssuesReferences"] {
            let mut partial = pr(false, false);
            partial[key]["pageInfo"]["hasNextPage"] = json!(true);
            assert!(
                check(
                    &Metadata(comparison()),
                    &|_| Ok(answer(partial.clone())),
                    OLD,
                    TAG
                )
                .is_err(),
                "{key}"
            );
        }
        assert!(
            check(
                &Metadata(comparison()),
                &|_| panic!("unknown installed build queried"),
                "unknown",
                TAG
            )
            .is_err()
        );
    }
}
