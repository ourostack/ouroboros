//! What loginwindow did at this boot, not the current state of the keychain.

use super::{Diagnostic, LOGIN_REPLACED, RepairActor, Severity, Value, json};
use jiff::Timestamp;

#[cfg(target_os = "macos")]
pub(super) fn probe(data: &mut Value) {
    use std::time::{Duration, Instant, UNIX_EPOCH};

    let Some(home) = crate::user_home_dir() else {
        data["login_keychain"] = json!("unknown");
        return;
    };
    if home.parent() != Some(std::path::Path::new("/Users")) {
        return;
    }
    // Doctor #3839, 2026-12-27: allow headroom over the reported 4 s read without
    // spending the fleet probe's whole budget on loginwindow. Estimate.
    let deadline = Instant::now() + Duration::from_secs(10);
    check(
        data,
        || {
            ouro_daemon::booted_at()?
                .duration_since(UNIX_EPOCH)
                .ok()
                .map(|t| t.as_secs())
        },
        crate::doctor_tell::now_ms() / 1000,
        |program, args| {
            let mut cmd = std::process::Command::new(program);
            let out = ouro_core::ouro_cli::output_by(cmd.args(args), Some(deadline)).ok()?;
            if program == "/usr/bin/defaults" && setting_absent(out.status.code(), &out.stderr) {
                return Some(Vec::new());
            }
            if program == "/usr/bin/id"
                && home.file_name()?.as_encoded_bytes() != out.stdout.trim_ascii()
            {
                return None;
            }
            out.status.success().then_some(out.stdout)
        },
    );
}

fn setting_absent(code: Option<i32>, stderr: &[u8]) -> bool {
    // macOS 27 changed the words. Any other failure leaves the setting unread.
    let said = String::from_utf8_lossy(stderr);
    code == Some(1)
        && [
            "The domain/default pair of (/Library/Preferences/com.apple.loginwindow, autoLoginUser) does not exist",
            "Could not find key 'autoLoginUser' in domain 'com.apple.loginwindow'.",
        ]
        .iter()
        .any(|absent| said.trim().ends_with(absent))
}

enum Outcome {
    Retained,
    Replaced { at: Timestamp },
}

fn check(
    data: &mut Value,
    booted: impl FnOnce() -> Option<u64>,
    now: u64,
    read: impl Fn(&str, &[&str]) -> Option<Vec<u8>>,
) {
    let Some(configured) = read(
        "/usr/bin/defaults",
        &[
            "read",
            "/Library/Preferences/com.apple.loginwindow",
            "autoLoginUser",
        ],
    ) else {
        data["login_keychain"] = json!("unknown");
        return;
    };
    let auto = configured.trim_ascii();
    if auto.is_empty() {
        return;
    }

    let evidence = || {
        if read("/usr/bin/id", &["-un"])?.trim_ascii() != auto {
            return None;
        }
        let boot = booted().filter(|&t| t > 0 && t < now)?;
        let uuid = read("/usr/sbin/sysctl", &["-n", "kern.bootsessionuuid"])?;
        let uuid = std::str::from_utf8(uuid.trim_ascii())
            .ok()
            .filter(|s| !s.is_empty())?;
        // Doctor #3839, 2026-12-30: a busy Mac logged in by itself 159 s after it
        // started. Ten minutes leaves room, and reading it took no more processor time
        // than two (5 s each). A later login is not proof about boot. Estimate.
        let end = now.min(boot.checked_add(600)?);
        let date = |t: u64| {
            let at = Timestamp::from_second(i64::try_from(t).ok()?).ok()?;
            Some(at.strftime("%Y-%m-%d %H:%M:%S%z").to_string())
        };
        let bytes = read(
            "/usr/bin/log",
            &[
                "show",
                "--style",
                "json",
                "--start",
                &date(boot)?,
                "--end",
                &date(end)?,
                "--predicate",
                r#"process == "loginwindow" AND (eventMessage CONTAINS "returnUnlockSuccess" OR eventMessage CONTAINS "_keychainMovedAside")"#,
            ],
        )?;
        // A second login could be someone else's. Neither the raw record nor
        // command errors belong in the report, even on a failed parse.
        let [event]: [LoginEvent; 1] = serde_json::from_slice(&bytes).ok()?;
        event.outcome(uuid, boot..end)
    };
    match evidence() {
        Some(Outcome::Retained) => data["login_keychain"] = json!("retained"),
        None => data["login_keychain"] = json!("unknown"),
        Some(Outcome::Replaced { at }) => {
            data["ok"] = json!(false);
            // Which restart it was, so another replacement is news of its own.
            data["login_keychain_replaced_at"] = json!(at.as_second());
            crate::doctor_fix::add_findings(
                data,
                &[Diagnostic::new(
                    Severity::Error,
                    LOGIN_REPLACED,
                    "macOS replaced the login keychain at the last restart",
                    RepairActor::AgentRunnable,
                    "check the other custody lines for affected sign-ins",
                )],
            );
        }
    }
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct LoginEvent {
    #[serde(rename = "bootUUID")]
    boot_uuid: String,
    process_image_path: String,
    timestamp: String,
    event_message: String,
}

impl LoginEvent {
    fn outcome(&self, uuid: &str, window: std::ops::Range<u64>) -> Option<Outcome> {
        let at = Timestamp::strptime("%Y-%m-%d %H:%M:%S%.f%z", &self.timestamp).ok()?;
        if !self.boot_uuid.eq_ignore_ascii_case(uuid)
            || self.process_image_path
                != "/System/Library/CoreServices/loginwindow.app/Contents/MacOS/loginwindow"
            || !window.contains(&u64::try_from(at.as_second()).ok()?)
        {
            return None;
        }
        let message = &self.event_message;
        let opened = flag(message, "returnUnlockSuccess")?;
        let reset = flag(message, "_keychainPasswordReset")?;
        if flag(message, "_keychainMovedAside")? {
            return Some(Outcome::Replaced { at });
        }
        (opened && !reset).then_some(Outcome::Retained)
    }
}

fn flag(message: &str, name: &str) -> Option<bool> {
    let (before, after) = message.split_once(name)?;
    if before.ends_with(|c: char| c.is_alphanumeric() || c == '_') || after.contains(name) {
        return None;
    }
    match after
        .trim_start()
        .strip_prefix(':')?
        .split(',')
        .next()?
        .trim()
    {
        "0" => Some(false),
        "1" => Some(true),
        _ => None,
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::doctor_report::{headline, lines, render};

    const BOOT: u64 = 1_735_689_600;
    const UUID: &str = "00000000-0000-4000-8000-00000000000A";
    const OPENED: &str = "returnUnlockSuccess:1, _keychainPasswordReset:0, _keychainMovedAside: 0";
    const REPLACED: &str =
        "returnUnlockSuccess:1, _keychainPasswordReset:0, _keychainMovedAside: 1";

    fn record(message: &str) -> Value {
        json!({
            "processImagePath": "/System/Library/CoreServices/loginwindow.app/Contents/MacOS/loginwindow",
            "bootUUID": UUID.to_ascii_lowercase(),
            "timestamp": "2024-12-31 16:00:42.123456-0800",
            "eventMessage": format!("private-marker: {message}"),
        })
    }

    fn report(records: Option<Value>) -> Value {
        let mut data = json!({"ok": true});
        check(
            &mut data,
            || Some(BOOT),
            BOOT + 3 * 86400,
            |program, args| match program {
                "/usr/bin/defaults" | "/usr/bin/id" => Some(b"demo\n".to_vec()),
                "/usr/sbin/sysctl" => {
                    assert_eq!(args, ["-n", "kern.bootsessionuuid"]);
                    Some(format!("{UUID}\n").into_bytes())
                }
                "/usr/bin/log" => {
                    assert_eq!(
                        args,
                        [
                            "show",
                            "--style",
                            "json",
                            "--start",
                            "2025-01-01 00:00:00+0000",
                            "--end",
                            "2025-01-01 00:10:00+0000",
                            "--predicate",
                            r#"process == "loginwindow" AND (eventMessage CONTAINS "returnUnlockSuccess" OR eventMessage CONTAINS "_keychainMovedAside")"#,
                        ]
                    );
                    records.as_ref().map(|v| v.to_string().into_bytes())
                }
                _ => unreachable!(),
            },
        );
        let result = data.to_string();
        for private in [
            "private-marker",
            "returnUnlockSuccess",
            UUID,
            "demo",
            "password",
        ] {
            assert!(!result.contains(private), "{result}");
        }
        data
    }

    #[test]
    fn login_custody_prints_what_this_restart_did_even_when_both_unlocks_succeeded() {
        for (records, summary, row) in [
            (
                json!([record(OPENED)]),
                "all green",
                "  custody  green  the login at the last restart opened and kept the original login keychain",
            ),
            (
                json!([record(REPLACED)]),
                "1 red",
                "  custody  red    macOS replaced the login keychain at the last restart. Fix (agent-runnable): check the other custody lines for affected sign-ins",
            ),
            (
                json!([]),
                "nothing red, 1 unproven",
                "  custody  unproven  macOS auto-login: the login keychain's status at the last restart is unknown",
            ),
        ] {
            let data = report(Some(records));
            let custody: Vec<_> = lines(&data)
                .into_iter()
                .filter(|l| l.area == "custody")
                .collect();
            let printed = render("demo", &custody);
            assert_eq!(printed, [format!("demo: {summary}"), row.to_owned()]);
            assert_eq!(data["ok"], summary != "1 red");
            assert_eq!(custody[0].to_json()["unread"], summary.contains("unproven"));
            println!("{}", printed.join("\n"));
        }
    }

    #[test]
    fn login_counts_when_a_busy_mac_takes_minutes_to_reach_it() {
        let mut slow = record(OPENED);
        slow["timestamp"] = json!("2025-01-01 00:02:39.195808+0000");
        assert_eq!(report(Some(json!([slow])))["login_keychain"], "retained");
    }

    #[test]
    fn login_needs_one_complete_result_from_this_boot_and_window() {
        let mut cases = vec![
            None,
            Some(json!([])),
            Some(json!([record(OPENED), record(REPLACED)])),
            Some(json!([record(REPLACED), record(OPENED)])),
        ];
        for message in [
            "returnUnlockSuccess:1",
            "_keychainMovedAside: 1",
            "returnUnlockSuccess:0, returnUnlockSuccess:1, _keychainPasswordReset:0, _keychainMovedAside: 1",
            "returnUnlockSuccess:1, _keychainMovedAside: 0",
            "returnUnlockSuccess:1, _keychainPasswordReset:1, _keychainMovedAside: 0",
            "returnUnlockSuccess:0, _keychainPasswordReset:0, _keychainMovedAside: 0",
            "returnUnlockSuccess:1, _keychainPasswordReset:0, _keychainMovedAside: 01",
            "returnUnlockSuccess:1, _keychainPasswordReset:0, _keychainMovedAside: <private>",
            "notreturnUnlockSuccess:1, _keychainPasswordReset:0, _keychainMovedAside: 0",
            "returnUnlockSuccess:1, _keychainPasswordReset:0, _keychainMovedAside: 0, _keychainMovedAside: 1",
        ] {
            cases.push(Some(json!([record(message)])));
        }
        for (field, value) in [
            ("bootUUID", "00000000-0000-4000-8000-000000000002"),
            ("bootUUID", ""),
            ("processImagePath", "/other"),
            ("timestamp", "2024-12-31 23:59:59.999999+0000"),
            ("timestamp", "2025-01-01 00:10:00.000000+0000"),
            ("timestamp", "unknown"),
        ] {
            for message in [OPENED, REPLACED] {
                let mut other = record(message);
                other[field] = json!(value);
                cases.push(Some(json!([other])));
            }
        }
        for records in cases {
            let data = report(records);
            assert_eq!(headline(&lines(&data)), "nothing red, 1 unproven");
        }
    }

    #[test]
    fn login_skips_unconfigured_accounts_and_never_reads_an_unbounded_window() {
        assert!(setting_absent(Some(1), b"defaults[100:2] The domain/default pair of (/Library/Preferences/com.apple.loginwindow, autoLoginUser) does not exist\n"));
        assert!(setting_absent(
            Some(1),
            b"Error: Could not find key 'autoLoginUser' in domain 'com.apple.loginwindow'.\n"
        ));
        assert!(!setting_absent(Some(1), b"read refused"));
        for (auto, user, boot, uuid) in [
            (None, None, None, None),
            (Some(""), None, None, None),
            (Some("local"), None, Some(BOOT), Some(UUID)),
            (Some("local"), Some("other"), Some(BOOT), Some(UUID)),
            (Some("local"), Some("local"), None, Some(UUID)),
            (Some("local"), Some("local"), Some(0), Some(UUID)),
            (Some("local"), Some("local"), Some(BOOT + 61), Some(UUID)),
            (Some("local"), Some("local"), Some(BOOT), None),
            (Some("local"), Some("local"), Some(BOOT), Some("")),
        ] {
            let mut data = json!({});
            check(
                &mut data,
                || boot,
                BOOT + 60,
                |program, _| {
                    match program {
                        "/usr/bin/defaults" => auto,
                        "/usr/bin/id" => user,
                        "/usr/sbin/sysctl" => uuid,
                        _ => unreachable!(),
                    }
                    .map(|s| s.as_bytes().to_vec())
                },
            );
            let login = lines(&data).into_iter().find(|l| l.area == "custody");
            if auto == Some("") {
                assert!(login.is_none());
            } else {
                let line = login.unwrap();
                assert!(line.ok && line.unread && line.fix.is_none());
            }
        }
    }

    #[test]
    fn login_stops_at_now_and_does_not_overwrite_another_custody_error() {
        let mut data = json!({"ok": false, "diagnostics": [
            {"severity": "error", "code": "custody_provider_backup_unknown", "message": "vault unavailable"}
        ]});
        check(
            &mut data,
            || Some(BOOT),
            BOOT + 25,
            |program, args| match program {
                "/usr/bin/defaults" | "/usr/bin/id" => Some(b"demo".to_vec()),
                "/usr/sbin/sysctl" => Some(UUID.as_bytes().to_vec()),
                "/usr/bin/log" => {
                    assert_eq!(args[6], "2025-01-01 00:00:25+0000");
                    Some(json!([record(OPENED)]).to_string().into_bytes())
                }
                _ => unreachable!(),
            },
        );
        let rows = lines(&data);
        assert_eq!(data["ok"], false);
        assert_eq!(headline(&rows), "1 red");
        assert!(rows.iter().any(|l| l.says == "vault unavailable" && !l.ok));
        assert!(rows.iter().any(|l| l.area == "custody" && l.ok && l.unread));
    }

    #[test]
    fn login_unknown_does_not_clear_a_replacement_or_hide_other_custody_findings() {
        use crate::doctor_fleet::Member;
        use crate::doctor_tell::news;
        let result = |records| {
            let mut data = report(records);
            data["lanes"] = json!({});
            data["vault_provider_copies"] = json!(["model"]);
            vec![(
                Member::for_self("one", Some("/unused"), None, &[]),
                lines(&data),
            )]
        };
        let replaced = result(Some(json!([record(REPLACED)])));
        let (fresh, _) = news(&replaced, &Default::default());
        assert_eq!(fresh.len(), 1);
        let key = fresh[0].0.clone();
        let told = std::collections::BTreeMap::from([
            (key.clone(), "replaced".to_string()),
            (
                "one custody: macOS auto-login is configured, but this session does not prove that its password unlocks the login keychain".into(),
                "old warning".to_string(),
            ),
            (
                "one custody: another finding".to_string(),
                "other".to_string(),
            ),
        ]);
        assert_eq!(news(&replaced, &told).1, ["one custody: another finding"]);
        let mut again = record(REPLACED);
        again["timestamp"] = json!("2024-12-31 16:00:43.000000-0800");
        let next = result(Some(json!([again])));
        let (fresh, cleared) = news(&next, &told);
        assert_eq!(fresh.len(), 1, "another restart's replacement is news");
        assert_eq!(cleared, ["one custody: another finding"]);
        let unknown = result(None);
        assert!(
            unknown[0]
                .1
                .iter()
                .any(|l| l.says == "read from the agent's vault: model")
        );
        let (fresh, cleared) = news(&unknown, &told);
        assert!(fresh.is_empty());
        assert_eq!(cleared, ["one custody: another finding"]);
        let old = json!({"lanes": {}, "diagnostics": [{
            "severity": "error", "code": "custody_login_password_unverified",
            "message": "obsolete", "repair": "obsolete advice"
        }]});
        let legacy = vec![(replaced[0].0.clone(), lines(&old))];
        assert!(!render("one", &legacy[0].1).join("\n").contains("obsolete"));
        assert_eq!(news(&legacy, &told).1, cleared);
        let absent = vec![(replaced[0].0.clone(), lines(&json!({"lanes": {}})))];
        assert_eq!(news(&absent, &told).1, cleared);
        assert_eq!(
            news(&result(Some(json!([record(OPENED)]))), &told).1.len(),
            told.len()
        );
    }
}
