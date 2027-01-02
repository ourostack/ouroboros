//! No text sends an agent to a person for something the agent can do itself.

use std::path::Path;

/// Words that hand the next step to a person.
const HANDS_OVER: [&str; 13] = [
    "person at this mac",
    "person must",
    "person needs",
    "ask the person",
    "ask a person",
    "ask your human",
    "ask your owner",
    "ask the owner",
    "human must",
    "owner must",
    "owner gives",
    "someone at",
    "the person enters",
];

/// What makes that right: the thing is the person's to give, or no KVM reaches the machine.
/// Whether somebody else may have what is the owner's is the owner's to say.
const ONLY_A_PERSON: [&str; 11] = [
    "password",
    "2fa",
    "recovery code",
    "credential",
    "sign in",
    "must approve",
    "no kvm",
    "don't ask the person",
    "a yes from the owner",
    "the owner said yes to this very thing",
    "the owner would be fine with them having",
];

/// The texts in `source` that hand something over without saying why it has to be a person.
fn wrongly_handed_over(source: &str) -> Vec<String> {
    let shipped = source.split("\nmod tests {").next().unwrap_or_default();
    let code: String = shipped
        .lines()
        .filter(|line| !line.trim_start().starts_with("//"))
        // A `\` at the end carries a text on to the next line.
        .map(|line| match line.strip_suffix('\\') {
            Some(start) => format!("{} ", start.trim()),
            None => format!("{}\n", line.trim()),
        })
        .collect();
    let has = |line: &str, words: &[&str]| words.iter().any(|w| line.contains(w));
    code.lines()
        .filter(|line| {
            let line = line.to_lowercase();
            line.contains('"') && has(&line, &HANDS_OVER) && !has(&line, &ONLY_A_PERSON)
        })
        .map(String::from)
        .collect()
}

fn check(folder: &Path, found: &mut Vec<String>) -> usize {
    let mut read = 0;
    for entry in std::fs::read_dir(folder).unwrap().flatten() {
        let path = entry.path();
        if path.is_dir() {
            if !["tests", "target"].contains(&entry.file_name().to_str().unwrap()) {
                read += check(&path, found);
            }
        } else if path.extension().is_some_and(|e| e == "rs") {
            read += 1;
            let source = std::fs::read_to_string(&path).unwrap();
            let wrong = wrongly_handed_over(&source);
            found.extend(wrong.iter().map(|w| format!("{}: {w}", path.display())));
        }
    }
    read
}

#[test]
fn no_error_asks_a_person_for_what_an_agent_can_do() {
    let engine = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let mut found = Vec::new();
    let read =
        check(&engine.join("crates"), &mut found) + check(&engine.join("senses"), &mut found);
    assert!(read > 100, "read only {read} files");
    assert!(
        found.is_empty(),
        "say how the agent does it itself, or why only a person can:\n{}",
        found.join("\n")
    );
}

#[test]
fn the_check_catches_the_texts_that_sent_agents_to_ari() {
    for wrong in [
        r#""macOS hasn't given it yet. The person at this Mac gives it once: System Settings""#,
        r#"true => "`imsg` is installed; ask the person at this Mac to give it the access".into(),"#,
        "\"grant it: ask \\\n     the person to open System Settings\"",
    ] {
        assert_eq!(wrongly_handed_over(wrong).len(), 1, "{wrong}");
    }
    for right in [
        r#""only if it has none the person enters the password""#,
        "// ask the person",
        r#""give nothing unless the owner said yes to this very thing; without it, ask the owner""#,
    ] {
        assert!(wrongly_handed_over(right).is_empty(), "{right}");
    }
}
