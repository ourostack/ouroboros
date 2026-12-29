//! Priority comes from GitHub's merged PRs and closing-issue links, not release-note prose.

use super::{DEFAULT_REPO, HttpsReleaseTransport, MAX_API_BYTES, ReleaseTransport, validate_tag};
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::process::Command;
use std::time::Duration;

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

/// Only commits actually added to this install can make the candidate urgent. An incomplete
/// comparison or connection is unknown, never evidence that a release may interrupt work.
pub(super) fn check(
    transport: &dyn ReleaseTransport,
    query: &dyn Fn(&str) -> Result<Value, String>,
    installed: &str,
    tag: &str,
) -> Result<Option<String>, String> {
    sha(&json!(installed))?;
    validate_tag(tag)?;
    let comparison = transport.get_json(&format!(
        "https://api.github.com/repos/{DEFAULT_REPO}/compare/{installed}...{tag}"
    ))?;
    let commits = comparison["commits"].as_array().ok_or(INCOMPLETE)?;
    if comparison["status"] != "ahead"
        || comparison["merge_base_commit"]["sha"] != installed
        || comparison["total_commits"].as_u64() != Some(commits.len() as u64)
        || commits.is_empty()
    {
        return Err(INCOMPLETE.into());
    }
    let candidate = sha(&commits.last().ok_or(INCOMPLETE)?["sha"])?.to_owned();
    let commits: BTreeSet<&str> = commits
        .iter()
        .map(|commit| sha(&commit["sha"]))
        .collect::<Result<_, _>>()?;
    // #4858 worker, 2026-12-29: ten commits per query keeps nested GitHub connections below
    // its node budget. Conservative fan-out estimate; a truncated connection stays unknown.
    let commits: Vec<&str> = commits.into_iter().collect();
    for batch in commits.chunks(10) {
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
        let answer = query(&format!(
            "{{repository(owner:\"ourostack\",name:\"ouroboros\"){{{fields}}}}}"
        ))?;
        if answer.get("errors").is_some() {
            return Err(format!(
                "GitHub could not answer the priority query: {}",
                answer["errors"]
            ));
        }
        for (i, commit) in batch.iter().enumerate() {
            let object = &answer["data"]["repository"][format!("c{i}")];
            if object["oid"] != *commit {
                return Err(INCOMPLETE.into());
            }
            for pr in nodes(&object["associatedPullRequests"])? {
                if pr["merged"] != true
                    || pr["baseRefName"] != "main"
                    || pr["repository"]["nameWithOwner"] != DEFAULT_REPO
                    || !commits.contains(&sha(&pr["mergeCommit"]["oid"])?)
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
    }
    Ok(None)
}

/// Reuse the updater's credential custody and bounded JSON reads. A machine without GitHub
/// access still gets ordinary quiet updates and the existing daily fallback.
pub(crate) fn released(installed: &str, tag: &str) -> Result<Option<String>, String> {
    let transport = HttpsReleaseTransport::new(crate::cli_version());
    check(
        &transport,
        &|query| graphql(&transport, query),
        installed,
        tag,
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
        .env("GH_PROMPT_DISABLED", "1")
        .env("GH_NO_UPDATE_NOTIFIER", "1");
    ouro_core::exec::find_program(&mut command);
    HttpsReleaseTransport::gh_json(command, Duration::from_secs(10))
        .ok_or_else(|| "GitHub priority metadata is unavailable; check `gh auth status`".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    const OLD: &str = "1111111111111111111111111111111111111111";
    const NEW: &str = "2222222222222222222222222222222222222222";
    const TAG: &str = "v2-2.0.99";

    struct Metadata(Value);

    impl ReleaseTransport for Metadata {
        fn get_json(&self, url: &str) -> Result<Value, String> {
            assert_eq!(
                url,
                format!("https://api.github.com/repos/{DEFAULT_REPO}/compare/{OLD}...{TAG}")
            );
            Ok(self.0.clone())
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
