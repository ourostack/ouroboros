//! One compatibility gate for downloaded engines and the kept build.

use ouro_arc::compatibility::{Guard, Installation, supported_schema};
use ouro_daemon::installation::Record;
use std::path::Path;

const WHY: &str = "database compatibility";
pub(crate) const REPAIR: &str = "keep both builds and data. Install a fixed release supporting the required schema: `ouro update --version <compatible-tag>`. If none exists, report this error and wait; do not retry the downgrade";

/// Whether `why` is a database in use for longer than a replacement waits. It passes by itself.
pub(crate) fn busy(why: &str) -> bool {
    why.contains(&ouro_arc::ArcError::CompatibilityBusy.to_string())
}

pub(crate) fn refused(why: &str) -> bool {
    why.contains(WHY)
}

fn installation(program: &Path) -> Result<Installation, String> {
    #[cfg(test)]
    let state = fixture::state(program);
    #[cfg(not(test))]
    let state = crate::user_home_dir()
        .ok_or("cannot find this user's home for database compatibility tracking")?
        .join(".ouro-cli")
        .join("database-compatibility");
    Installation::new(program, &state).map_err(|e| format!("{WHY}: {e}"))
}

pub(crate) fn track() -> Result<(), String> {
    let program = std::env::current_exe().map_err(|e| format!("{WHY}: {e}"))?;
    ouro_arc::compatibility::track_installation(installation(&program)?)
        .map_err(|e| format!("{WHY}: {e}"))
}

fn support(program: &Path) -> Result<Option<u32>, String> {
    let schema = supported_schema(program).map_err(|e| format!("{WHY}: {e}"))?;
    if schema.is_some() {
        return Ok(schema);
    }
    // #5030, 2026-12-31: every v2-2.0.N before this stamp opens schema 7, however many ship first.
    // A later one that lost its stamp never gets out: the release job checks for it.
    let tag = Record::read(program).and_then(|r| r.tag);
    Ok(tag.and_then(|tag| {
        let patch = tag.strip_prefix("v2-2.0.")?.parse::<u32>().ok()?;
        (tag == format!("v2-2.0.{patch}")).then_some(7)
    }))
}

pub(crate) fn check(installed: &Path, candidate: &Path) -> Result<Option<Guard>, String> {
    if std::fs::symlink_metadata(installed).is_ok_and(|m| m.file_type().is_symlink()) {
        return Err(format!(
            "{WHY}: {} is an engine alias, not a regular installation. Update its real installation instead; no installed or kept binary was changed",
            installed.display()
        ));
    }
    let supported = support(candidate)?.ok_or_else(|| format!(
        "{WHY}: the selected engine's schema support is unknown; no installed or kept binary was changed. {REPAIR}"
    ))?;
    installation(installed)?
        .replacing(supported)
        .map(Some)
        .map_err(|e| match e {
            // Passes by itself, so it isn't told as a build that can't open the data.
            ouro_arc::ArcError::CompatibilityBusy => e.to_string(),
            e => format!("{WHY}: {e}"),
        })
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
pub(crate) mod fixture {
    use super::*;
    use ouro_arc::{ArcStore, SCHEMA_VERSION};
    use serde_json::json;
    use std::cell::RefCell;
    use std::path::PathBuf;

    thread_local! {
        static BINARIES: RefCell<Option<(PathBuf, PathBuf)>> = const { RefCell::new(None) };
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn real_binaries(older: PathBuf, current: PathBuf) {
        BINARIES.with(|b| *b.borrow_mut() = Some((older, current)));
    }

    pub(crate) fn state(program: &Path) -> PathBuf {
        let parent = program.parent().unwrap();
        BINARIES.with(|b| {
            if b.borrow().is_some() {
                parent
                    .join("consumer-home")
                    .join(".ouro-cli")
                    .join("database-compatibility")
            } else {
                parent.join(".test-database-compatibility")
            }
        })
    }

    pub(crate) const OLD: &str = "v2-alpha.47";
    pub(crate) const NEW: &str = "v2-alpha.48";

    pub(crate) fn main(dir: &Path) -> PathBuf {
        dir.join(format!("ouro-v2{}", std::env::consts::EXE_SUFFIX))
    }

    pub(crate) fn install(dir: &Path, tag: &str, schema: u32) -> Result<(), String> {
        let stage = tempfile::tempdir_in(dir).unwrap();
        let name = main(dir)
            .file_name()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let path = stage.path().join(&name);
        let actual = BINARIES.with(|b| {
            b.borrow().as_ref().map(|(old, new)| {
                if schema < SCHEMA_VERSION {
                    old.clone()
                } else {
                    new.clone()
                }
            })
        });
        if let Some(actual) = actual {
            assert_eq!(supported_schema(&actual).unwrap(), Some(schema));
            std::fs::copy(actual, &path).unwrap();
        } else {
            let mut build = crate::previous::fixture::build(tag);
            build.truncate(build.len() - ouro_arc::compatibility::stamp().len());
            build.extend(format!("\x1eouro-v2-schema:{schema:010}\x1e").as_bytes());
            std::fs::write(&path, build).unwrap();
        }
        crate::updater::install_binaries_atomically(dir, &[(name, path)], true).map(drop)
    }

    pub(crate) fn prepare(dir: &Path, migrate: bool) -> PathBuf {
        install(dir, OLD, SCHEMA_VERSION - 1).unwrap();
        let db = dir
            .join("custom-location.ouro")
            .join("state")
            .join("ouro.db");
        std::fs::create_dir_all(db.parent().unwrap()).unwrap();
        let bundle = db.parent().unwrap().parent().unwrap();
        std::fs::write(
            bundle.join("agent.json"),
            json!({
                "name": "synthetic",
                "outward": {"provider": "synthetic", "model": "synthetic-1"},
                "inner": {"provider": "synthetic", "model": "synthetic-1"},
                "senses": {"cli": {"enabled": true}}
            })
            .to_string(),
        )
        .unwrap();
        {
            let store = ArcStore::open(&db).unwrap();
            store
                .put_record("cares", "synthetic", &json!({"text": "saved work"}))
                .unwrap();
        }
        // A disposable schema-6 fixture, before any simulated update or rollback.
        // Migration 7 adds this column; no fixture record is stored in this table.
        let conn = rusqlite::Connection::open(&db).unwrap();
        conn.execute_batch(
            "ALTER TABLE runtime_blobs DROP COLUMN authoritative; PRAGMA user_version=6",
        )
        .unwrap();
        drop(conn);
        let state = state(&main(dir));
        let path = std::fs::read_dir(state)
            .unwrap()
            .map(|e| e.unwrap().path())
            .find(|p| p.extension().is_some_and(|e| e == "json"))
            .unwrap();
        let mut registry: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        registry["databases"] = json!([db]);
        std::fs::write(path, serde_json::to_vec(&registry).unwrap()).unwrap();
        install(dir, NEW, SCHEMA_VERSION).unwrap();
        if migrate {
            migrate_database(dir, &db);
        }
        db
    }

    pub(crate) fn migrate_database(dir: &Path, db: &Path) {
        {
            let _guard = installation(&main(dir)).unwrap().opening(db).unwrap();
            let store = ArcStore::open(db).unwrap();
            assert!(store.get_record("cares", "synthetic").unwrap().is_some());
        }
        assert_readable(db, SCHEMA_VERSION);
    }

    pub(crate) fn assert_readable(db: &Path, version: u32) {
        if version == SCHEMA_VERSION {
            let store = ArcStore::open(db).unwrap();
            assert_eq!(
                store
                    .get_record("cares", "synthetic")
                    .unwrap()
                    .unwrap()
                    .body,
                json!({"text": "saved work"})
            );
        }
        let conn =
            rusqlite::Connection::open_with_flags(db, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
                .unwrap();
        let actual: u32 = conn
            .pragma_query_value(None, "user_version", |r| r.get(0))
            .unwrap();
        assert_eq!(actual, version);
        let body: String = conn
            .query_row("SELECT body FROM cares WHERE id='synthetic'", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&body).unwrap(),
            json!({"text": "saved work"})
        );
        BINARIES.with(|b| {
            if let Some((old, _)) = b.borrow().as_ref() {
                let dir = db.parent().unwrap().parent().unwrap().parent().unwrap();
                let home = dir.join("consumer-home");
                std::fs::create_dir_all(&home).unwrap();
                let bundle = db.parent().unwrap().parent().unwrap();
                let backup = tempfile::tempdir_in(dir).unwrap();
                let output = std::process::Command::new(main(dir))
                    .args(["backup", "--bundle"]).arg(bundle)
                    .arg("--out").arg(backup.path().join("verified.db")).arg("--json")
                    .env("HOME", &home).env("USERPROFILE", &home)
                    .env("OURO_AGENT_HOME", dir.join("empty-agent-home"))
                    .output().unwrap();
                assert!(output.status.success(), "actual consumer failed: {output:?}");
                let copied = rusqlite::Connection::open(backup.path().join("verified.db")).unwrap();
                let body: String = copied.query_row("SELECT body FROM cares WHERE id='synthetic'", [], |r| r.get(0)).unwrap();
                assert!(body.contains("saved work"), "{body}");
                if version == SCHEMA_VERSION {
                    let output = std::process::Command::new(old)
                        .args(["backup", "--bundle"]).arg(bundle)
                        .arg("--out").arg(backup.path().join("must-not-exist.db")).arg("--json")
                        .env("HOME", &home).env("USERPROFILE", &home)
                        .env("OURO_AGENT_HOME", dir.join("empty-agent-home"))
                        .output().unwrap();
                    assert!(!output.status.success(), "the actual lower-schema build unexpectedly opened the newer data");
                    assert!(String::from_utf8_lossy(&output.stdout).contains("newer than supported"), "{output:?}");
                    assert!(!backup.path().join("must-not-exist.db").exists());
                }
                println!("actual executable consumer opened schema {version} and verified the saved-work sentinel");
            }
        });
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::fixture::*;
    use super::*;
    use ouro_arc::SCHEMA_VERSION;

    #[test]
    pub(crate) fn rollback_compatibility_preserves_the_actual_build_and_saved_work_after_migration()
    {
        for migrated in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let db = prepare(dir.path(), migrated);
            let binary = main(dir.path());
            let before = std::fs::read(&binary).unwrap();
            let previous = crate::previous::folder(dir.path()).join(binary.file_name().unwrap());
            let kept = std::fs::read(&previous).unwrap();
            let (out, text) = crate::previous::go_back(dir.path(), 1, None);
            if migrated {
                assert!(out.error.is_some(), "{text}");
                assert!(refused(&text), "{text}");
                assert!(text.contains("compatible-tag"), "{text}");
                assert_eq!(std::fs::read(&binary).unwrap(), before);
                assert_eq!(std::fs::read(&previous).unwrap(), kept);
                assert_eq!(Record::read(&binary).unwrap().tag.as_deref(), Some(NEW));
                assert_readable(&db, SCHEMA_VERSION);
            } else {
                assert!(out.error.is_none(), "{text}");
                assert_eq!(Record::read(&binary).unwrap().tag.as_deref(), Some(OLD));
                assert_eq!(supported_schema(&binary).unwrap(), Some(SCHEMA_VERSION - 1));
                assert_readable(&db, SCHEMA_VERSION - 1);
            }
        }
    }

    #[test]
    fn explicit_older_update_uses_the_same_compatibility_gate_before_touching_kept_files() {
        let dir = tempfile::tempdir().unwrap();
        let db = prepare(dir.path(), true);
        let binary = main(dir.path());
        let before = std::fs::read(&binary).unwrap();
        let kept = crate::previous::kept(dir.path()).unwrap().commit;
        let why = install(dir.path(), OLD, SCHEMA_VERSION - 1).unwrap_err();
        assert!(refused(&why), "{why}");
        assert_eq!(std::fs::read(binary).unwrap(), before);
        assert_eq!(crate::previous::kept(dir.path()).unwrap().commit, kept);
        assert_readable(&db, SCHEMA_VERSION);
    }

    #[test]
    fn a_recent_legacy_release_can_roll_back_and_keep_saved_work_and_the_hold() {
        let dir = tempfile::tempdir().unwrap();
        let db = prepare(dir.path(), true);
        let current_tag = "v2-2.0.52";
        install(dir.path(), current_tag, SCHEMA_VERSION).unwrap();
        let binary = main(dir.path());
        let current = std::fs::read(&binary).unwrap();
        assert_eq!(
            Record::read(&binary).unwrap().tag.as_deref(),
            Some(current_tag)
        );
        assert_readable(&db, SCHEMA_VERSION);
        let previous = crate::previous::folder(dir.path()).join(binary.file_name().unwrap());
        let mut legacy = crate::previous::fixture::build("v2-2.0.51");
        legacy.truncate(legacy.len() - ouro_arc::compatibility::stamp().len());
        std::fs::write(&previous, &legacy).unwrap();

        let (out, text) = crate::previous::go_back(dir.path(), 1, None);
        assert!(out.error.is_none(), "{text}");
        assert_eq!(std::fs::read(&binary).unwrap(), legacy);
        assert_eq!(
            Record::read(&binary).unwrap().tag.as_deref(),
            Some("v2-2.0.51")
        );
        assert_eq!(
            crate::previous::hold(dir.path(), 1).unwrap().from,
            current_tag
        );
        assert_readable(&db, SCHEMA_VERSION);

        let (out, text) = crate::previous::go_back(dir.path(), 2, None);
        assert!(out.error.is_none(), "{text}");
        assert_eq!(std::fs::read(&binary).unwrap(), current);
        assert_eq!(
            Record::read(&binary).unwrap().tag.as_deref(),
            Some(current_tag)
        );
        assert!(crate::previous::hold(dir.path(), 2).is_none());
        assert_readable(&db, SCHEMA_VERSION);
    }

    #[test]
    fn only_numbered_releases_have_an_unstamped_schema_allowance() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("engine");
        for (tag, expected) in [
            ("v2-2.0.0", Some(7)),
            ("v2-2.0.47", Some(7)),
            ("v2-2.0.70", Some(7)),
            ("v2-2.0.1000", Some(7)),
            ("v2-2.0.047", None),
            ("v2-alpha.47", None),
            ("v2-2.0.47-extra", None),
            ("", None),
        ] {
            let mut build = crate::previous::fixture::build(tag);
            build.truncate(build.len() - ouro_arc::compatibility::stamp().len());
            std::fs::write(&path, build).unwrap();
            assert_eq!(support(&path).unwrap(), expected, "{tag}");
        }
    }

    #[test]
    fn a_missing_installed_binary_does_not_make_saved_work_an_unguarded_first_install() {
        let dir = tempfile::tempdir().unwrap();
        let db = prepare(dir.path(), true);
        let main = main(dir.path());
        let saved = dir.path().join("saved-current-engine");
        std::fs::rename(&main, &saved).unwrap();
        let candidate = dir.path().join("unstamped-candidate");
        let mut bytes = crate::previous::fixture::build(OLD);
        bytes.truncate(bytes.len() - ouro_arc::compatibility::stamp().len());
        std::fs::write(&candidate, bytes).unwrap();
        let kept = crate::previous::folder(dir.path()).join(main.file_name().unwrap());
        let before = [
            std::fs::read(&saved).unwrap(),
            std::fs::read(&kept).unwrap(),
        ];
        let why = crate::updater::install_binaries_atomically(
            dir.path(),
            &[(
                main.file_name().unwrap().to_string_lossy().into(),
                candidate,
            )],
            true,
        )
        .unwrap_err();
        assert!(why.contains("schema support is unknown"), "{why}");
        assert!(!main.exists());
        assert_eq!(
            [std::fs::read(saved).unwrap(), std::fs::read(kept).unwrap()],
            before
        );
        assert_readable(&db, SCHEMA_VERSION);
    }

    #[cfg(unix)]
    #[test]
    fn replacing_an_engine_alias_cannot_escape_the_original_installations_census() {
        let dir = tempfile::tempdir().unwrap();
        let db = prepare(dir.path(), true);
        let alias = dir.path().join("alias");
        std::fs::create_dir(&alias).unwrap();
        std::os::unix::fs::symlink(main(dir.path()), main(&alias)).unwrap();
        let before = std::fs::read(main(dir.path())).unwrap();
        let why = install(&alias, OLD, SCHEMA_VERSION - 1).unwrap_err();
        assert!(why.contains("engine alias"), "{why}");
        assert!(
            std::fs::symlink_metadata(main(&alias))
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(std::fs::read(main(dir.path())).unwrap(), before);
        assert_readable(&db, SCHEMA_VERSION);
    }

    #[cfg(unix)]
    #[test]
    fn superseded_cleanup_failure_still_finishes_the_compatible_rollback_and_hold() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let db = prepare(dir.path(), false);
        std::fs::set_permissions(
            crate::previous::folder(dir.path()),
            std::fs::Permissions::from_mode(0o300),
        )
        .unwrap();
        let (out, text) = crate::previous::go_back(dir.path(), 1, None);
        let aside = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().path())
            .find(|p| {
                p.file_name()
                    .unwrap()
                    .to_string_lossy()
                    .starts_with(".ouro-v2-previous.")
            })
            .expect("the unlistable superseded backup was retained");
        std::fs::set_permissions(&aside, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert!(out.error.is_none(), "{text}");
        assert!(crate::previous::hold(dir.path(), 1).is_some(), "{text}");
        assert_eq!(
            Record::read(&main(dir.path())).unwrap().tag.as_deref(),
            Some(OLD)
        );
        assert_eq!(
            crate::previous::kept(dir.path()).unwrap().tag.as_deref(),
            Some(NEW)
        );
        assert_readable(&db, SCHEMA_VERSION - 1);
    }

    #[cfg(unix)]
    #[test]
    fn a_failed_preparation_commit_preserves_the_installed_kept_and_hold_files() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let db = prepare(dir.path(), true);
        let main = main(dir.path());
        let kept = crate::previous::folder(dir.path()).join(main.file_name().unwrap());
        let hold = crate::previous::folder(dir.path()).join("hold.json");
        std::fs::write(
            &hold,
            r#"{"from":"synthetic","until_ms":18446744073709551615}"#,
        )
        .unwrap();
        let before = [
            std::fs::read(&main).unwrap(),
            std::fs::read(&kept).unwrap(),
            std::fs::read(&hold).unwrap(),
        ];
        let state = dir.path().join(".test-database-compatibility");
        std::fs::set_permissions(&state, std::fs::Permissions::from_mode(0o555)).unwrap();
        let result = install(dir.path(), "v2-alpha.49", SCHEMA_VERSION);
        std::fs::set_permissions(&state, std::fs::Permissions::from_mode(0o700)).unwrap();
        let why = result.unwrap_err();
        assert!(
            why.contains("could not commit the guarded installation"),
            "{why}"
        );
        assert_eq!(
            [
                std::fs::read(main).unwrap(),
                std::fs::read(kept).unwrap(),
                std::fs::read(hold).unwrap()
            ],
            before
        );
        assert_readable(&db, SCHEMA_VERSION);
    }

    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "builds disposable schema-6 and schema-7 engines on the hosted Linux runner"]
    fn actual_binary_schema_skew_compatibility() {
        use std::process::{Command, Stdio};
        let repo = Path::new(env!("CARGO_MANIFEST_DIR"))
            .ancestors()
            .nth(3)
            .unwrap();
        let proof = tempfile::tempdir_in(repo.join("engine").join("target")).unwrap();
        let source = proof.path().join("source");
        std::fs::create_dir(&source).unwrap();
        let archive = proof.path().join("source.tar");
        assert!(
            Command::new("git")
                .args(["archive", "--format=tar", "HEAD"])
                .current_dir(repo)
                .stdout(Stdio::from(std::fs::File::create(&archive).unwrap()))
                .status()
                .unwrap()
                .success()
        );
        assert!(
            Command::new("tar")
                .arg("-xf")
                .arg(&archive)
                .arg("-C")
                .arg(&source)
                .status()
                .unwrap()
                .success()
        );
        assert!(
            Command::new("git")
                .args(["init", "--quiet"])
                .arg(&source)
                .status()
                .unwrap()
                .success()
        );
        let engine = source.join("engine");
        let compatibility = engine
            .join("crates")
            .join("ouro-arc")
            .join("src")
            .join("compatibility.rs");
        let history = std::fs::read_to_string(&compatibility).unwrap();
        assert!(history.contains("const LEGACY_SCHEMA: u32 = 7;"));
        std::fs::write(
            &compatibility,
            history.replace(
                "const LEGACY_SCHEMA: u32 = 7;",
                "const LEGACY_SCHEMA: u32 = 6;",
            ),
        )
        .unwrap();
        let target = proof.path().join("build");
        std::fs::create_dir(&target).unwrap();
        let cached = repo.join("engine").join("target").join("debug");
        if cached.exists() {
            assert!(
                Command::new("cp")
                    .arg("-a")
                    .arg(cached)
                    .arg(target.join("debug"))
                    .status()
                    .unwrap()
                    .success()
            );
        }
        let current = proof.path().join("current-ouro-v2");
        let older = proof.path().join("older-ouro-v2");
        let schema = engine
            .join("crates")
            .join("ouro-arc")
            .join("src")
            .join("schema.rs");
        let original = std::fs::read_to_string(&schema).unwrap();
        assert!(original.contains("pub const SCHEMA_VERSION: u32 = 7;"));
        for (tag, commit, to, lowered) in [
            (NEW, crate::previous::fixture::commit(NEW), &current, false),
            (OLD, crate::previous::fixture::commit(OLD), &older, true),
        ] {
            if lowered {
                let lower = original
                    .replace(
                        "pub const SCHEMA_VERSION: u32 = 7;",
                        "pub const SCHEMA_VERSION: u32 = 6;",
                    )
                    .replace("        migration_7(),", "");
                std::fs::write(&schema, lower).unwrap();
            }
            assert!(
                Command::new("cargo")
                    .args(["build", "--locked", "--bin", "ouro-v2", "--target-dir"])
                    .arg(&target)
                    .current_dir(&engine)
                    .env("OURO_V2_VERSION", tag)
                    .env("OURO_BUILD_COMMIT", commit)
                    .status()
                    .unwrap()
                    .success()
            );
            std::fs::copy(target.join("debug").join("ouro-v2"), to).unwrap();
        }
        assert_eq!(supported_schema(&older).unwrap(), Some(6));
        assert_eq!(supported_schema(&current).unwrap(), Some(7));
        fixture::real_binaries(older, current.clone());
        let legacy = tempfile::tempdir().unwrap();
        let db = fixture::prepare(legacy.path(), false);
        let (out, text) = crate::previous::go_back(legacy.path(), 1, None);
        assert!(out.error.is_none(), "{text}");
        fixture::assert_readable(&db, 6);
        std::fs::copy(&current, fixture::main(legacy.path())).unwrap();
        let home = legacy.path().join("consumer-home");
        let backup = legacy.path().join("must-not-migrate.db");
        let consume = || {
            Command::new(fixture::main(legacy.path()))
                .args(["backup", "--bundle"])
                .arg(db.parent().unwrap().parent().unwrap())
                .arg("--out")
                .arg(&backup)
                .arg("--json")
                .env("HOME", &home)
                .env("USERPROFILE", &home)
                .env("OURO_AGENT_HOME", legacy.path().join("empty-agent-home"))
                .output()
                .unwrap()
        };
        let output = consume();
        assert!(
            !output.status.success(),
            "unguarded legacy update unexpectedly migrated: {output:?}"
        );
        assert!(
            String::from_utf8_lossy(&output.stdout).contains("has not prepared"),
            "{output:?}"
        );
        assert!(!backup.exists());
        let conn = rusqlite::Connection::open(&db).unwrap();
        let found: u32 = conn
            .pragma_query_value(None, "user_version", |r| r.get(0))
            .unwrap();
        assert_eq!(found, 6);
        drop(conn);
        fixture::install(legacy.path(), NEW, 7).unwrap();
        let output = consume();
        assert!(
            output.status.success(),
            "guarded actual migration failed: {output:?}"
        );
        fixture::assert_readable(&db, 7);
        println!(
            "actual legacy-updater refusal preserved schema 6; guarded preparation then let the installed build migrate and read the saved work"
        );
        rollback_compatibility_preserves_the_actual_build_and_saved_work_after_migration();
        crate::auto_update::tests::recovery_compatibility_checks_real_installed_files_and_saved_data();
        crate::minder::tests::minder_compatibility_keeps_the_build_that_can_read_saved_work();
        crate::auto_update::tests::marked_bad_compatibility_preserves_the_build_data_hold_and_mark_after_migration();
    }
}
