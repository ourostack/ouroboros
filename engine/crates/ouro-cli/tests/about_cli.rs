//! `version`, `whoami` and `changelog`, run in a made-up home with no other `ouro` on the PATH.

use crate::no_roster::{files, json_of, on_v1, on_v2, ouro_v2_with, without_v1};
use ouro_cli::{EXIT_DONE, EXIT_ERROR, EXIT_USAGE, cli_version};
use serde_json::{Value, json};

#[test]
fn version_adds_the_way_back_to_the_line_scripts_read() {
    let home = tempfile::tempdir().unwrap();
    let line = without_v1(home.path(), &["--version"]);
    let version = without_v1(home.path(), &["version"]);
    assert_eq!((version.exit, version.err.as_str()), (EXIT_DONE, ""));
    assert_eq!(
        version.out,
        format!(
            "{}  ouro-v2 rollback returns to: nothing, no earlier build is kept\n",
            line.out
        )
    );
    assert_eq!(
        json_of(&without_v1(home.path(), &["version", "--json"])),
        json_of(&without_v1(home.path(), &["--version", "--json"]))
    );
    assert_eq!(without_v1(home.path(), &["version", "v2"]).exit, EXIT_USAGE);
}

#[test]
fn whoami_names_the_agent_a_command_here_is_about() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let none = without_v1(home, &["whoami"]);
    assert_eq!(none.exit, EXIT_ERROR, "{}", none.err);

    let ada = on_v2(home, "ada");
    let before = files(home);
    let said = |name: &str, root: &std::path::Path| {
        let bones = cli_version();
        format!("agent: {name}\nhome: {}\nbones: {bones}\n", root.display())
    };
    let one = without_v1(home, &["whoami"]);
    assert_eq!((one.exit, one.out), (EXIT_DONE, said("ada", &ada)));
    let data = json_of(&without_v1(home, &["whoami", "--json"]))["data"].clone();
    assert_eq!(
        data,
        json!({"agent": "ada", "home": ada, "bones": cli_version()})
    );
    assert_eq!(files(home), before);

    // One on v1 is still an agent, when named.
    let old = on_v1(home, "old");
    let named = without_v1(home, &["whoami", "--agent", "old"]);
    assert_eq!((named.exit, named.out), (EXIT_DONE, said("old", &old)));

    let bo = on_v2(home, "bo");
    let two = without_v1(home, &["whoami", "--json"]);
    assert_eq!(two.exit, EXIT_ERROR);
    assert_eq!(json_of(&two)["error"]["code"], "which_agent");
    let inside = ouro_v2_with(
        home,
        &[("OURO_AGENT_HOME", bo.to_str().unwrap())],
        &["whoami"],
    );
    assert_eq!((inside.exit, inside.out), (EXIT_DONE, said("bo", &bo)));

    let empty = home.join("empty.ouro");
    std::fs::create_dir(&empty).unwrap();
    let by_path = ["whoami", "--bundle", empty.to_str().unwrap(), "--json"];
    let refused = without_v1(home, &by_path);
    assert_eq!(refused.exit, EXIT_ERROR);
    assert_eq!(json_of(&refused)["error"]["code"], "bundle_unreadable");
}

/// Only a release job compiles notes in, so this build has none.
#[test]
fn changelog_says_when_there_are_no_notes_and_refuses_what_is_no_version() {
    let home = tempfile::tempdir().unwrap();
    for args in [
        &["changelog"][..],
        &["changelog", "--from", "v2-2.0.1"],
        &["changelog", "--from", "0.1.0-alpha.9", "--agent", "ada"],
    ] {
        let ran = without_v1(home.path(), args);
        assert_eq!(ran.exit, EXIT_DONE, "{args:?}: {}", ran.err);
        assert_eq!(ran.out, "no changelog entries found.\n", "{args:?}");
    }
    let json = json_of(&without_v1(home.path(), &["changelog", "--json"]));
    assert_eq!(json["data"]["versions"], Value::Array(Vec::new()));
    let wrong = without_v1(home.path(), &["changelog", "--from", "yesterday"]);
    assert_eq!(wrong.exit, EXIT_USAGE);
    assert!(
        wrong.err.contains("`yesterday` isn't a version"),
        "{}",
        wrong.err
    );
}
