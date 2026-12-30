//! Desk owns the work. Read its rows afresh and leave any card edits to `task_update`.

use super::{card_field, read_card};
use ouro_mind::now::{CardRow, RowState, Step};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::path::Path;

/// The longest row id Desk takes (`ID_LIMIT` in its `steps.js`, read on 2026-12-30 and sure).
const ID_LIMIT: usize = 40;

fn finished(state: &str) -> bool {
    matches!(state, "delivered" | "dropped")
}

/// What [`Cards::name_parts`] did.
#[derive(Debug, Default)]
pub(crate) struct Named {
    /// The parts that got a row, by number.
    pub rows: Vec<(usize, String)>,
    /// While a part's row still has to be added: the card's rows that no open ask has, with their
    /// states. One of them may already be that part.
    pub others: Vec<(String, String)>,
}

pub(crate) fn row_id(id: &str) -> bool {
    id.split('-').all(|word| {
        !word.is_empty()
            && word
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
    })
}

fn cells(line: &str) -> Vec<&str> {
    let line = line.strip_prefix('|').unwrap_or(line);
    let line = line.strip_suffix('|').unwrap_or(line);
    let mut start = 0;
    let mut cells = Vec::new();
    for (at, _) in line.match_indices('|') {
        if !line[..at].ends_with('\\') {
            cells.push(line[start..at].trim());
            start = at + 1;
        }
    }
    cells.push(line[start..].trim());
    cells
}

type Table = HashMap<String, (String, Option<String>)>;

/// A malformed table is unknown, not an invitation to add a duplicate row.
fn table(card: &str) -> Option<Table> {
    let mut rows = Table::new();
    let mut dependencies = Vec::new();
    let mut steps = false;
    let mut found = false;
    let mut fence = None;
    let mut lines = card.lines().map(str::trim).peekable();
    while let Some(line) = lines.next() {
        if let Some(mark) = fence {
            if line.starts_with(mark) {
                fence = None;
            }
            continue;
        }
        fence = ["```", "~~~"]
            .into_iter()
            .find(|&mark| line.starts_with(mark));
        if line.starts_with("## ") || line.starts_with("# ") {
            steps = line.eq_ignore_ascii_case("## Steps");
        }
        if !steps || !line.contains('|') {
            continue;
        }
        // A table without its opening pipes, or a partial row after the table,
        // might describe the same work. Don't suggest adding any rows to it.
        if found || !line.starts_with('|') {
            return None;
        }
        found = true;
        let header = cells(line);
        let column = |name: &str| {
            let mut matches = header
                .iter()
                .enumerate()
                .filter(|(_, c)| c.eq_ignore_ascii_case(name));
            let (i, _) = matches.next()?;
            matches.next().is_none().then_some(i)
        };
        let (id, state, evidence) = (column("Step")?, column("State")?, column("Evidence")?);
        let depends = column("Depends on")?;
        column("Repo")?;
        let rule = cells(lines.next()?);
        if rule.len() != header.len()
            || !rule.iter().all(|c| {
                let dashes = c.trim_matches(':');
                !dashes.is_empty() && dashes.bytes().all(|b| b == b'-')
            })
        {
            return None;
        }
        while let Some(line) = lines.next_if(|l| l.starts_with('|')) {
            let fields = cells(line);
            if fields.len() != header.len() || !row_id(fields[id]) {
                return None;
            }
            let needs: Vec<_> = fields[depends]
                .split(',')
                .map(str::trim)
                .filter(|s| !matches!(*s, "" | "-" | "—"))
                .collect();
            dependencies.push((fields[id], needs));
            let state = fields[state].to_ascii_lowercase();
            if !matches!(
                state.as_str(),
                "pending"
                    | "in progress"
                    | "blocked"
                    | "in review"
                    | "merged"
                    | "delivered"
                    | "dropped"
            ) {
                return None;
            }
            let proof = fields[evidence];
            let proof = (!matches!(proof, "" | "-" | "—")).then(|| proof.replace("\\|", "|"));
            if rows.insert(fields[id].into(), (state, proof)).is_some() {
                return None;
            }
        }
    }
    // Desk can't update a table with a missing dependency or a cycle.
    let mut resolved = HashSet::new();
    while !dependencies.is_empty() {
        let before = dependencies.len();
        dependencies.retain(|(id, needs)| {
            if needs.iter().all(|dep| resolved.contains(*dep)) {
                resolved.insert(*id);
                return false;
            }
            true
        });
        if dependencies.len() == before {
            return None;
        }
    }
    Some(rows)
}

/// The longest name a new row starts from. Desk's own limit is 40 (`ID_LIMIT` in its `steps.js`, read
/// on 2026-12-30 and sure); the other 4 leave room for `-999`.
const LONGEST: usize = 36;

fn cut(name: &str) -> &str {
    let end = name.len().min(LONGEST);
    name.get(..end).unwrap_or(name).trim_end_matches('-')
}

/// A name for a new row, made from a part's words. A word that isn't plain ASCII is left out whole,
/// since half of one can't be read.
fn name_from(words: &str, number: usize) -> String {
    let plain = words.to_lowercase().replace(['\'', '’'], "");
    let mut name = String::new();
    for word in plain.split(|c: char| !c.is_alphanumeric()) {
        if word.is_empty() || !word.is_ascii() {
            continue;
        }
        if name.is_empty() {
            name = cut(word).to_string();
        } else if name.len() + 1 + word.len() <= LONGEST {
            name = format!("{name}-{word}");
        } else {
            break;
        }
    }
    if name.is_empty() {
        name = format!("part-{number}");
    }
    name
}

fn notice(row: &str) -> String {
    format!("A person asked for `{row}`. Check the result and tell them when it is ready.")
}

struct Card {
    desk: Option<String>,
    text: String,
    status: String,
    rows: Option<Table>,
}

impl Card {
    fn read(root: &Path, id: &str) -> Option<Self> {
        let (desk, text) = read_card(root, id).ok()?;
        let status = card_field(&text, "status");
        let rows = table(&text);
        Some(Self {
            desk,
            text,
            status,
            rows,
        })
    }

    fn open(&self) -> bool {
        !matches!(self.status.as_str(), "done" | "cancelled")
    }
}

/// One snapshot per card for this board or tool reply, including failed reads.
#[derive(Default)]
pub(crate) struct Cards(HashMap<String, Option<Card>>);

impl Cards {
    fn page(&mut self, root: &Path, card: &str) -> Option<&Card> {
        let page = self.0.entry(card.into());
        page.or_insert_with(|| Card::read(root, card)).as_ref()
    }

    fn row(&mut self, root: &Path, card: &str, row: &str) -> CardRow {
        let mut result = CardRow {
            id: format!("{card}#{row}"),
            state: RowState::Missing,
            paused: false,
            evidence: None,
            needs_notice: false,
            wait: None,
        };
        let page = self.page(root, card);
        let Some(page) = page.filter(|page| page.status != "cancelled") else {
            return result;
        };
        result.paused = page.status == "paused";
        let Some(table) = &page.rows else {
            result.state = RowState::Unreadable;
            return result;
        };
        let line = notice(row);
        result.needs_notice = page.open() && !page.text.lines().any(|s| s.trim() == line);
        if let Some((state, proof)) = table.get(row) {
            result.state = RowState::Recorded(state.clone());
            result.evidence.clone_from(proof);
        }
        result
    }

    pub(crate) fn steps(&mut self, root: &Path, body: &Value) -> Vec<Step> {
        let steps = body["steps"].as_array().map_or(&[][..], Vec::as_slice);
        steps
            .iter()
            .enumerate()
            .filter_map(|(i, step)| {
                if !step["done"].is_null() {
                    return None;
                }
                let text = step["step"].as_str()?;
                // A short row id is relative to the ask's card. Never guess one from prose.
                let link = match step["keptBy"].as_str() {
                    Some(link) => link.split_once('#'),
                    None => body["keptBy"].as_str().and_then(|card| {
                        (card.contains('/')
                            && steps.iter().filter(|s| s["step"] == text).count() == 1)
                            .then_some((card, text))
                    }),
                };
                let row = link
                    .filter(|(_, row)| row_id(row))
                    .map(|(card, row)| self.row(root, card, row));
                Some(Step {
                    number: i + 1,
                    text: text.to_string(),
                    by: Vec::new(),
                    row,
                })
            })
            .collect()
    }

    /// Gives each unfinished part of `body` that is only in words a row of its own on the ask's card.
    /// `taken` are the rows other open asks have. When the ask has just moved here from the card
    /// `from`, the parts whose rows were never added there come along; any other link stays.
    ///
    /// A new name is never one that is on the card, whatever its state: a card often has a delivered
    /// `tell-sam` from an ask that is over. The agent is shown those rows instead, to link one if it
    /// is the part.
    pub(crate) fn name_parts(
        &mut self,
        root: &Path,
        body: &mut Value,
        taken: &HashSet<String>,
        from: Option<&str>,
    ) -> Named {
        let mut found = Named::default();
        let Some(card) = body["keptBy"].as_str().filter(|by| by.contains('/')) else {
            return found;
        };
        let card = card.to_string();
        let moved = from
            .filter(|from| *from != card)
            .filter(|from| {
                let page = self.page(root, from);
                page.is_some_and(|page| page.status != "cancelled" && page.rows.is_some())
            })
            .map(|from| format!("{from}#"));
        let left = self.steps(root, body);
        let Some(page) = self.page(root, &card).filter(|page| page.open()) else {
            return found;
        };
        let Some(table) = &page.rows else {
            return found;
        };
        let steps = body["steps"].as_array_mut().map_or(&mut [][..], |s| s);
        let mut own = HashSet::new();
        let mut unnamed = Vec::new();
        for step in left {
            let linked = !steps[step.number - 1]["keptBy"].is_null();
            let name = match &step.row {
                Some(row) if linked => moved
                    .as_ref()
                    .filter(|_| row.state == RowState::Missing)
                    .and_then(|from| row.id.strip_prefix(from.as_str()))
                    .map(str::to_string),
                None if linked => None,
                // Its words are a row's id. One short word may only look like one, so it needs a row
                // here that is unfinished and nobody else's.
                Some(row) => {
                    let theirs = taken.contains(&row.id);
                    let live = matches!(&row.state, RowState::Recorded(state) if !finished(state));
                    let meant = step.text.contains('-') || (live && !theirs);
                    (!meant || step.text.len() > ID_LIMIT)
                        .then(|| name_from(&step.text, step.number))
                }
                None => Some(name_from(&step.text, step.number)),
            };
            match (name, step.row) {
                (Some(name), _) => unnamed.push((step.number, name)),
                (None, Some(row)) => {
                    own.insert(row.id);
                }
                (None, None) => {}
            }
        }
        for (number, name) in unnamed {
            let free = |row: &str| {
                let id = format!("{card}#{row}");
                !table.contains_key(row) && !taken.contains(&id) && !own.contains(&id)
            };
            let mut row = name.clone();
            let mut n = 1;
            while !free(&row) {
                n += 1;
                row = format!("{}-{n}", cut(&name));
            }
            let id = format!("{card}#{row}");
            steps[number - 1]["keptBy"] = json!(id);
            own.insert(id.clone());
            found.rows.push((number, id));
        }
        let adding = own.iter().any(|id| {
            let row = id.strip_prefix(&card).and_then(|id| id.strip_prefix('#'));
            row.is_some_and(|row| !table.contains_key(row))
        });
        if adding {
            found.others = table
                .iter()
                .map(|(row, (state, _))| (format!("{card}#{row}"), state.clone()))
                .filter(|(id, _)| !own.contains(id) && !taken.contains(id))
                .collect();
            found.others.sort();
        }
        found
    }

    /// The row of the part `number` and its state, if the card still shows that part as unfinished.
    pub(crate) fn unfinished(
        &mut self,
        root: &Path,
        body: &Value,
        number: usize,
    ) -> Option<(String, String)> {
        let mut steps = self.steps(root, body).into_iter();
        let row = steps.find(|step| step.number == number)?.row?;
        let (card, _) = row.id.split_once('#')?;
        let open = self.page(root, card)?.open();
        match row.state {
            RowState::Recorded(state) if open && !finished(&state) => Some((row.id, state)),
            _ => None,
        }
    }

    /// Suggest only the missing parts. Never overwrite a row's evidence, or copy what the person
    /// said: a new row's name comes from the agent's own words for that part.
    pub(crate) fn updates(&mut self, root: &Path, body: &Value) -> Vec<Value> {
        self.steps(root, body)
            .into_iter()
            .filter_map(|step| {
                let row = step.row?;
                let (card, id) = row.id.split_once('#')?;
                let (track, slug) = card.split_once('/')?;
                let page = self.0.get(card)?.as_ref()?;
                let add = row.state == RowState::Missing;
                if (!row.needs_notice && !add) || !page.open() {
                    return None;
                }
                let server = page
                    .desk
                    .as_ref()
                    .map_or_else(|| "desk".to_string(), |d| format!("desk-{d}"));
                let tool = crate::hands::mcp_client::exposed_name(&server, "task_update");
                let mut input = json!({"track":track, "slug":slug});
                if add {
                    input["step"] = json!({"id": id});
                }
                if row.needs_notice {
                    input["body_append"] = json!(notice(id));
                }
                Some(json!({"tool":tool, "input":input}))
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explicit_links_use_the_live_desks_named_columns_and_never_guess_from_words() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(
            root.join("agent.json"),
            json!({"desks":{"team":root.join("team")}}).to_string(),
        )
        .unwrap();
        let write = |folder: &str, state: &str| {
            let folder = root.join(folder);
            std::fs::create_dir_all(&folder).unwrap();
            std::fs::write(folder.join("task.md"), format!(
                "---\nstatus: processing\n---\n```\n## Steps\n| ignore me |\n```\n\
                 ## Steps\n\n| State | Step | Evidence | Repo | Depends on |\n|---|---|---|---|---|\n\
                 | {state} | send-note | first \\| second | - | - |\n"
            )).unwrap();
        };
        write("desk/site/_archive/art", "delivered");
        write("team/site/art", "In Review");
        let ask = json!({"keptBy":"site/art", "steps":[
            {"step":"old","done":"checked"}, {"step":"send note"},
            {"step":"send note", "keptBy":"site/art#send-note"}]});
        let mut cards = Cards::default();
        let left = cards.steps(root, &ask);
        assert!(left[0].row.is_none());
        let row = left[1].row.as_ref().unwrap();
        assert_eq!(row.state, RowState::Recorded("in review".into()));
        assert_eq!(row.evidence.as_deref(), Some("first | second"));
        let actions = cards.updates(root, &ask);
        assert_eq!(actions.len(), 1);
        assert_eq!(actions[0]["tool"], "mcp__desk-team__task_update");
    }

    #[test]
    fn invalid_tables_never_report_delivery_or_suggest_a_duplicate() {
        let dir = tempfile::tempdir().unwrap();
        let card = dir.path().join("desk/site/art");
        std::fs::create_dir_all(&card).unwrap();
        let ask = json!({"keptBy":"site/art", "steps":[{"step":"art"}]});
        let header = "| Step | Depends on | Repo | State | Evidence |\n|---|---|---|---|---|";
        for table in [
            "| Step | State | Evidence |\n|---|---|---|\n| art | delivered | receipt |".into(),
            format!(
                "{header}\n| art | - | - | delivered | receipt |\n| art | - | - | pending | - |"
            ),
            format!(
                "{header}\n| art | - | - | delivered | receipt |\nart | - | - | pending | - |"
            ),
            "Step | Depends on | Repo | State | Evidence\n---|---|---|---|---\nart | - | - | pending | -".into(),
            format!("{header}\n| art | other | - | delivered | receipt |"),
            format!(
                "{header}\n| art | other | - | delivered | receipt |\n| other | art | - | pending | - |"
            ),
        ] {
            std::fs::write(
                card.join("task.md"),
                format!("---\nstatus: processing\n---\n## Steps\n{table}\n"),
            )
            .unwrap();
            let mut cards = Cards::default();
            let steps = cards.steps(dir.path(), &ask);
            assert_eq!(
                steps[0].row.as_ref().unwrap().state,
                RowState::Unreadable,
                "{table}"
            );
            assert!(cards.updates(dir.path(), &ask).is_empty());
        }
    }
}
