//! Which source a sense is built from, for the build script. This crate only tests it.

use super::source::{INPUTS, dirty, git};
use std::{collections::BTreeSet, path::Path};

/// Where `package` and every crate of this workspace it is built from live, under `engine`.
fn built_from(engine: &Path, package: &str) -> Option<BTreeSet<String>> {
    let (mut found, mut left) = (BTreeSet::new(), vec![package.to_owned()]);
    while let Some(name) = left.pop() {
        let dir = ["crates", "senses"]
            .map(|parent| format!("{parent}/{name}"))
            .into_iter()
            .find(|dir| engine.join(dir).join("Cargo.toml").is_file())?;
        if !found.insert(dir.clone()) {
            continue;
        }
        let manifest = std::fs::read_to_string(engine.join(dir).join("Cargo.toml")).ok()?;
        let mut ships = false;
        for line in manifest.lines().map(str::trim) {
            if line.starts_with('[') {
                ships = line.contains("dependencies") && !line.contains("dev-dependencies");
                if ships && !line.ends_with("dependencies]") {
                    return None; // One dependency's own table: not a form this reads.
                }
            } else if ships && line.contains("package = \"ouro-") {
                return None; // Nor is a renamed one.
            } else if ships && (line.starts_with("ouro-") || line.starts_with("sense-")) {
                let name = line.split(['.', ' ', '=']).next()?;
                left.push(name.to_owned());
            }
        }
    }
    Some(found)
}

/// One word for the source `package` is built from, its tests left out: two builds that share it
/// are from the same source, whatever their commits. It doesn't see compiler flags given from outside. `None` when the checkout has changes of its
/// own, or can't be read.
pub fn code(engine: &Path, package: &str) -> Option<String> {
    if dirty(engine)? {
        return None;
    }
    let mut args: Vec<String> = ["ls-files", "-s", "--"].map(String::from).into();
    let crates = built_from(engine, package)?;
    // Few crates include words, and a new wording isn't a reason to restart the senses that don't.
    let mut reads_words = vec!["grep", "-qE", r#"include!\("[./]+/words/"#, "--"];
    reads_words.extend(crates.iter().map(String::as_str));
    if git(engine, &reads_words).is_some() {
        args.push("words/*.inc".into());
    }
    args.extend(crates);
    // Those of `INPUTS` that every crate shares.
    args.extend(
        INPUTS
            .iter()
            .filter(|i| !["crates", "senses", "words"].contains(i))
            .map(|i| i.to_string()),
    );
    // Built together, one crate's features can reach into another's.
    args.extend(["crates/*/Cargo.toml", "senses/*/Cargo.toml"].map(String::from));
    args.push(":(exclude)*/tests/*".into());
    let files = git(engine, &args.iter().map(String::as_str).collect::<Vec<_>>())?;
    // FNV-1a: a build script has no hash crate, and nobody gains by a clash.
    let hash = files
        .bytes()
        .fold(0xcbf2_9ce4_8422_2325_u128, |hash, byte| {
            (hash ^ u128::from(byte)).wrapping_mul(0x0100_0000_01b3_0000_0000_0000_013b)
        });
    (!files.is_empty()).then(|| format!("{hash:032x}"))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn each_sense_is_built_from_the_crates_it_ships_with() {
        let engine = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let senses = ouro_core::build::release_binaries().filter(|b| b.starts_with("sense-"));
        for sense in senses {
            let from = built_from(&engine, sense).unwrap();
            for part in [
                &*format!("senses/{sense}"),
                "crates/ouro-sense-sdk",
                "crates/ouro-core",
            ] {
                assert!(from.contains(part), "{sense}: {from:?}");
            }
            assert!(!from.contains("crates/ouro-daemon"), "{sense}: {from:?}");
        }
        assert!(
            built_from(&engine, "sense-teams")
                .unwrap()
                .contains("crates/ouro-chat-sense")
        );
    }

    #[test]
    fn only_a_change_to_what_the_sense_is_built_from_changes_its_word() {
        let dir = tempfile::tempdir().unwrap();
        let engine = dir.path().join("engine");
        let write = |path: &str, text: &str| {
            let path = engine.join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, text).unwrap();
        };
        let commit = || {
            for args in [
                &["add", "-A"][..],
                &[
                    "-c",
                    "user.name=t",
                    "-c",
                    "user.email=t@t",
                    "-c",
                    "commit.gpgsign=false",
                    "commit",
                    "-qm",
                    "x",
                ],
            ] {
                git(&engine, args).unwrap();
            }
        };
        write("Cargo.lock", "1");
        write(
            "senses/sense-mail/Cargo.toml",
            "[dependencies]\nouro-core.workspace = true\n[dev-dependencies]\nouro-daemon.workspace = true\n",
        );
        write("senses/sense-mail/src/main.rs", "1");
        write(
            "crates/ouro-core/Cargo.toml",
            "[dependencies]\nserde = \"1\"\n",
        );
        write("crates/ouro-core/src/lib.rs", "1");
        write("crates/ouro-daemon/src/lib.rs", "1");
        write("words/a.inc", "1");
        git(dir.path(), &["init", "-q"]).unwrap();
        commit();
        let word = || code(&engine, "sense-mail");
        let first = word().unwrap();
        for other in [
            "crates/ouro-daemon/src/lib.rs",
            "crates/ouro-core/tests/a.rs",
            "words/a.inc",
        ] {
            write(other, "2");
            assert_eq!(word(), None, "a checkout with changes of its own");
            commit();
            assert_eq!(word().unwrap(), first, "{other}");
        }
        let mut seen = vec![first];
        for own in [
            "senses/sense-mail/src/main.rs",
            "crates/ouro-core/src/lib.rs",
            "Cargo.lock",
        ] {
            write(own, "2");
            commit();
            let now = word().unwrap();
            assert!(!seen.contains(&now), "{own}");
            seen.push(now);
        }
        for (own, text) in [
            (
                "crates/ouro-core/src/lib.rs",
                "include!(\"../../../words/a.inc\")",
            ),
            ("words/a.inc", "3"),
        ] {
            write(own, text);
            commit();
            let now = word().unwrap();
            assert!(
                !seen.contains(&now),
                "{own}, read by a crate it is built from"
            );
            seen.push(now);
        }
        write(
            "crates/ouro-core/Cargo.toml",
            "[dependencies.ouro-arc]\npath = \"../ouro-arc\"\n",
        );
        commit();
        assert_eq!(word(), None, "a manifest it can't read");
    }
}
