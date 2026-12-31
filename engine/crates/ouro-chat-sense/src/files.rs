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

/// How far the text that goes before the files got.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Words {
    /// The parts that arrived, of how many. A long text goes as several messages.
    pub arrived: usize,
    pub of: usize,
    /// What became of the part after those, when there is one, and what it says.
    pub next: FileEnd,
    pub next_text: String,
}

impl Words {
    fn said(&self, said: &mut Vec<String>) {
        if self.arrived >= self.of {
            said.push("The text arrived.".into());
            return;
        }
        if self.arrived > 0 {
            said.push(format!(
                "Only the first {} of the text's {} parts arrived.",
                self.arrived, self.of
            ));
        }
        said.push(if self.of == 1 {
            self.next.said("The text")
        } else {
            let starts = label(Some(&self.next_text), self.arrived);
            let part = format!(
                "Part {} of the text, which starts `{starts}`,",
                self.arrived + 1
            );
            self.next.said(&part)
        });
    }
}

impl FileEnd {
    fn said(&self, what: &str) -> String {
        match self {
            FileEnd::Arrived => format!("{what} arrived."),
            FileEnd::Refused(why) => format!("{what} didn't arrive: {}.", trimmed(why)),
            FileEnd::Unanswered(why) => format!(
                "{what} didn't get an answer, so it may have arrived: {}.",
                trimmed(why)
            ),
            FileEnd::NotTried => format!("{what} wasn't tried."),
        }
    }
}

/// The agent's report on a message that didn't all arrive, so it neither thinks a file was seen
/// nor sends again what was. `words` is the text that goes before the files, when there is any.
pub fn report(words: Option<&Words>, files: &[(String, FileEnd)]) -> String {
    let mut said = Vec::new();
    if let Some(words) = words {
        words.said(&mut said);
    }
    for (name, end) in files {
        said.push(end.said(&format!("`{name}`")));
    }
    if words.is_some_and(|w| w.arrived > 0) || files.iter().any(|(_, end)| *end == FileEnd::Arrived)
    {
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
