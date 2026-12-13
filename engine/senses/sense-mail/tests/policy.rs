#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
//! Sender and autonomy policy files load in both shapes, refuse policies that could never
//! apply, and reach the binary through its flags.

use sense_mail::contract::{MailConfigError, MailSenderPolicyAction};
use sense_mail::{load_autonomy_policy, load_sender_policies};
use serde_json::{Value, json};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::Duration;

fn sender_policy(id: &str, agent: &str, scope: &str, kind: &str, value: &str) -> Value {
    json!({
        "schemaVersion": 1,
        "policyId": id,
        "agentId": agent,
        "scope": scope,
        "match": {"kind": kind, "value": value},
        "action": "allow",
        "reason": "known",
        "createdAt": "2026-12-08T00:00:00Z",
    })
}

fn autonomy(agent: &str, mailbox: &str, recipients: &[&str]) -> Value {
    json!({
        "schemaVersion": 1,
        "policyId": "auto",
        "agentId": agent,
        "mailboxAddress": mailbox,
        "enabled": true,
        "killSwitch": false,
        "allowedRecipients": recipients,
        "allowedDomains": ["example.com"],
        "maxRecipientsPerMessage": 1,
        "rateLimit": {"maxSends": 5, "windowMs": 60000},
    })
}

fn write(dir: &Path, name: &str, body: &str) -> PathBuf {
    let path = dir.join(name);
    std::fs::write(&path, body).unwrap();
    path
}

fn refused(result: Result<impl std::fmt::Debug, MailConfigError>, says: &str) {
    match result {
        Err(MailConfigError::Invalid(detail)) => {
            assert!(detail.contains(says), "expected `{says}` in: {detail}")
        }
        other => panic!("expected a refusal saying `{says}`, got {other:?}"),
    }
}

#[test]
fn sender_policies_load_as_a_list_or_wrapped_and_refuse_ones_that_never_apply() {
    let dir = tempfile::tempdir().unwrap();
    let ok = sender_policy(
        "p1",
        "assistant",
        "native",
        "email",
        "Friend <F@Example.com>",
    );
    let domain = sender_policy("p2", "assistant", "source:hey", "domain", "@example.org");

    let list = write(dir.path(), "list.json", &json!([ok, domain]).to_string());
    let loaded = load_sender_policies(&list, "assistant").unwrap();
    assert_eq!(loaded.len(), 2);
    assert_eq!(loaded[0].action, MailSenderPolicyAction::Allow);
    let wrapped = write(
        dir.path(),
        "wrapped.json",
        &json!({"policies": [ok]}).to_string(),
    );
    assert_eq!(
        load_sender_policies(&wrapped, "assistant").unwrap().len(),
        1
    );

    let cases = [
        (
            json!([sender_policy(
                "p",
                "someone-else",
                "native",
                "email",
                "f@example.com"
            )]),
            "is for agent `someone-else`",
        ),
        (
            json!([sender_policy(
                "p",
                "assistant",
                "everyone",
                "email",
                "f@example.com"
            )]),
            "has scope `everyone`",
        ),
        (
            json!([sender_policy(
                "p",
                "assistant",
                "native",
                "email",
                "not an address"
            )]),
            "can never match",
        ),
        (
            json!([sender_policy(
                "p",
                "assistant",
                "native",
                "domain",
                "localhost"
            )]),
            "can never match",
        ),
        (
            json!([sender_policy(
                "p",
                "assistant",
                "native",
                "thread",
                "<t@example.com>"
            )]),
            "can never match",
        ),
        (json!([ok, ok]), "appears twice"),
        (json!({"rules": []}), "expected a list"),
        (json!([{"policyId": "p"}]), "sender policy:"),
    ];
    for (i, (body, says)) in cases.into_iter().enumerate() {
        let path = write(dir.path(), &format!("bad-{i}.json"), &body.to_string());
        refused(load_sender_policies(&path, "assistant"), says);
    }
    let junk = write(dir.path(), "junk.json", "{not json");
    refused(load_sender_policies(&junk, "assistant"), "not valid JSON");
    refused(
        load_sender_policies(&dir.path().join("missing.json"), "assistant"),
        "cannot read",
    );
}

#[test]
fn the_autonomy_policy_must_be_for_this_agent_and_mailbox() {
    let dir = tempfile::tempdir().unwrap();
    let mailbox = "assistant@ouro.bot";
    let good = write(
        dir.path(),
        "good.json",
        &autonomy(
            "assistant",
            "Assistant <ASSISTANT@ouro.bot>",
            &["f@example.com"],
        )
        .to_string(),
    );
    let policy = load_autonomy_policy(&good, "assistant", mailbox).unwrap();
    assert_eq!(policy.allowed_recipients, vec!["f@example.com".to_string()]);

    let cases = [
        (
            autonomy("someone-else", mailbox, &[]),
            "is for agent `someone-else`",
        ),
        (
            autonomy("assistant", "other@ouro.bot", &[]),
            "is for mailbox `other@ouro.bot`",
        ),
        (
            autonomy("assistant", mailbox, &["nobody"]),
            "allows `nobody`",
        ),
        (json!({"policyId": "auto"}), "autonomy policy:"),
    ];
    for (i, (body, says)) in cases.into_iter().enumerate() {
        let path = write(dir.path(), &format!("bad-{i}.json"), &body.to_string());
        refused(load_autonomy_policy(&path, "assistant", mailbox), says);
    }
}

fn sense_mail(args: &[&str]) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_sense-mail"));
    cmd.args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    cmd
}

fn base_args(token: &Path) -> Vec<String> {
    [
        "--stdio",
        "--token-file",
        &token.display().to_string(),
        "--agent-id",
        "assistant",
        "--mailbox",
        "assistant@ouro.bot",
        "--hey-bin",
        "hey-not-installed",
        "--poll-secs",
        "3600",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect()
}

#[test]
fn the_binary_refuses_policy_files_for_another_agent_or_mailbox() {
    let dir = tempfile::tempdir().unwrap();
    let token = write(dir.path(), "mail.token", "tok");
    let senders = write(
        dir.path(),
        "senders.json",
        &json!([sender_policy(
            "p",
            "someone-else",
            "native",
            "email",
            "f@example.com"
        )])
        .to_string(),
    );
    let auto = write(
        dir.path(),
        "auto.json",
        &autonomy("assistant", "other@ouro.bot", &[]).to_string(),
    );
    for (flag, file, says) in [
        ("--sender-policies-file", &senders, "is for agent"),
        ("--autonomy-policy-file", &auto, "is for mailbox"),
    ] {
        let mut args = base_args(&token);
        args.extend([flag.to_string(), file.display().to_string()]);
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let out = sense_mail(&args).output().unwrap();
        assert_eq!(out.status.code(), Some(2));
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.contains(says), "{flag}: {stderr}");
    }
}

/// Starts the binary and returns the first telemetry event it prints with one of `names`.
fn first_event(args: &[&str], names: &[&str]) -> Value {
    let mut child = sense_mail(args).spawn().unwrap();
    let stderr = child.stderr.take().unwrap();
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(stderr).lines().map_while(Result::ok) {
            if tx.send(line).is_err() {
                return;
            }
        }
    });
    let found = loop {
        let Ok(line) = rx.recv_timeout(Duration::from_secs(20)) else {
            break None;
        };
        if let Ok(event) = serde_json::from_str::<Value>(&line)
            && names.iter().any(|n| event["name"] == *n)
        {
            break Some(event);
        }
    };
    let _ = child.kill();
    let _ = child.wait();
    found.expect("the binary printed none of the expected events")
}

#[test]
fn the_binary_keeps_reply_threads_under_the_bundle_state_dir_by_default() {
    let bundle = tempfile::tempdir().unwrap();
    let tokens = bundle.path().join("state").join("sense-tokens");
    std::fs::create_dir_all(&tokens).unwrap();
    let token = write(&tokens, "mail.token", "tok");
    let args = base_args(&token);
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let names = ["threads_loaded", "threads_not_persisted"];
    assert_eq!(first_event(&args, &names)["name"], "threads_loaded");

    let loose = tempfile::tempdir().unwrap();
    let token = write(loose.path(), "mail.token", "tok");
    let args = base_args(&token);
    let mut args: Vec<&str> = args.iter().map(String::as_str).collect();
    assert_eq!(first_event(&args, &names)["name"], "threads_not_persisted");
    let state = loose.path().display().to_string();
    args.extend(["--state-dir", &state]);
    assert_eq!(first_event(&args, &names)["name"], "threads_loaded");
}
