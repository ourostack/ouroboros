//! What a sense tells the agent when a message's files didn't all arrive, file by file.

/// Most characters of a file's name a report shows.
const LABEL_CHARS: usize = 80;

/// What became of one file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FileEnd {
    Arrived,
    /// It isn't there, and why.
    Refused(String),
    /// It may be there: the answer never came.
    Unanswered(String),
    NotTried,
}

/// The agent's report on a message whose files didn't all arrive, so it neither thinks a file
/// was seen nor sends again what was. `words` is whether the text went before them.
pub fn report(words: bool, files: &[(String, FileEnd)]) -> String {
    let mut said = Vec::new();
    if words {
        said.push("The text arrived.".to_string());
    }
    for (name, end) in files {
        said.push(match end {
            FileEnd::Arrived => format!("`{name}` arrived."),
            FileEnd::Refused(why) => format!("`{name}` didn't arrive: {}.", trimmed(why)),
            FileEnd::Unanswered(why) => format!(
                "`{name}` didn't get an answer, so it may have arrived: {}.",
                trimmed(why)
            ),
            FileEnd::NotTried => format!("`{name}` wasn't tried."),
        });
    }
    if words || files.iter().any(|(_, end)| *end == FileEnd::Arrived) {
        said.push("Don't send again what arrived.".into());
    }
    said.join(" ")
}

fn trimmed(why: &str) -> &str {
    why.trim().trim_end_matches('.')
}

/// The name a report gives the file at `index`: its own on one line, or its place in the list.
pub fn label(name: Option<&str>, index: usize) -> String {
    let spaced: String = name
        .unwrap_or_default()
        .chars()
        .map(|c| if c.is_control() || c == '`' { ' ' } else { c })
        .collect();
    let line = spaced.split_whitespace().collect::<Vec<_>>().join(" ");
    if line.is_empty() {
        return format!("attachment {}", index + 1);
    }
    if line.chars().count() <= LABEL_CHARS {
        return line;
    }
    let mut cut: String = line.chars().take(LABEL_CHARS - 1).collect();
    cut.push('\u{2026}');
    cut
}
