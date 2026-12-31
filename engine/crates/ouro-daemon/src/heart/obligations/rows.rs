//! Desk owns the work. Read its rows afresh and leave any card edits to `task_update`.

use super::ask::agreed;
use super::{card_field, read_card};
use ouro_mind::now::{CardRow, RowState, Step};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::path::Path;

// 40 characters: Desk 12-30, the longest row id its steps.js takes; documented there as ID_LIMIT
const ID_LIMIT: usize = 40;

fn finished(state: &str) -> bool {
    matches!(state, "delivered" | "dropped")
}

/// What [`Cards::name_parts`] did, and what the agent should know before it uses the rows.
#[derive(Debug, Default)]
pub(crate) struct Named {
    /// The parts that got a row, by number.
    pub rows: Vec<(usize, String)>,
    /// While a part's row still has to be added: the card's rows that no open ask has, with their
    /// states. One of them may already be that part.
    pub others: Vec<(String, String)>,
    /// Rows whose state may not be about this ask's part, and links that stayed on another card.
    pub notes: Vec<String>,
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

/// The longest name a new row starts from: what Desk takes, less room for `-999`.
const LONGEST: usize = ID_LIMIT - 4;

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

/// Whether the row `id` got its name from `name`, which was made from the words of part `number`.
fn named_after(id: &str, name: &str, number: usize) -> bool {
    let again = id.strip_prefix(cut(name)).and_then(|n| n.strip_prefix('-'));
    let again = again.is_some_and(|n| n.bytes().all(|b| b.is_ascii_digit()));
    name != format!("part-{number}") && (id == name || again)
}

/// The row on `card` of each unfinished step that is agreed, by its id there.
fn own_rows<'a>(card: &str, steps: &'a [Value], agreed: &dyn Fn(&str) -> bool) -> Vec<&'a str> {
    let left = steps
        .iter()
        .filter(|s| s["done"].is_null() && s["step"].as_str().is_some_and(agreed));
    left.filter_map(|step| match step["keptBy"].as_str() {
        Some(by) => by.strip_prefix(card)?.strip_prefix('#'),
        None => step["step"].as_str(),
    })
    .collect()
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
            gone: false,
            paused: false,
            evidence: None,
            needs_notice: false,
            wait: None,
        };
        let page = self.page(root, card);
        let Some(page) = page.filter(|page| page.status != "cancelled") else {
            result.gone = true;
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

    /// Whether the steps of `row`'s card, already looked up here, could be read.
    pub(crate) fn could_read(&self, row: &CardRow) -> bool {
        let card = row.id.split_once('#').map(|(card, _)| card);
        let page = card.and_then(|card| self.0.get(card)?.as_ref());
        page.is_some_and(|page| page.rows.is_some() && page.status != "cancelled")
    }

    pub(crate) fn steps(&mut self, root: &Path, body: &Value) -> Vec<Step> {
        let steps = body["steps"].as_array().map_or(&[][..], Vec::as_slice);
        let decided = !body["ask"].is_null();
        steps
            .iter()
            .enumerate()
            .filter_map(|(i, step)| {
                if !step["done"].is_null() {
                    return None;
                }
                let text = step["step"].as_str()?;
                // A short row id is relative to the ask's card. Never guess one from prose. One word
                // may be prose, so where a decision is kept it has a row only once `name_parts`
                // links it.
                let link = match step["keptBy"].as_str() {
                    Some(link) => link.split_once('#'),
                    None => body["keptBy"].as_str().and_then(|card| {
                        (card.contains('/')
                            && (text.contains('-') || !decided)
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
    /// `taken` are the rows other open asks have, and `new` says whether a part comes to a card for
    /// the first time. A part nobody has agreed to yet gets nothing: it is still an idea.
    ///
    /// A new name is never one that is on the card, whatever its state: a card often has a delivered
    /// `tell-sam` from an ask that is over. The agent is shown those rows instead, to link one if it
    /// is the part. A part that has a row on this card already keeps it, whatever happens to the row.
    ///
    /// The cards the ask has left are in its `movedFrom`. On the first card after them that can hold
    /// rows, the parts whose rows are gone from there get one here.
    pub(crate) fn name_parts(
        &mut self,
        root: &Path,
        body: &mut Value,
        taken: &HashSet<String>,
        new: &dyn Fn(&str) -> bool,
    ) -> Named {
        let mut found = Named::default();
        let Some(card) = body["keptBy"].as_str().filter(|by| by.contains('/')) else {
            return found;
        };
        let card = card.to_string();
        let agreed = agreed(body);
        let decided = !body["ask"].is_null();
        let mut left = self.steps(root, body);
        for step in &mut left {
            let linked = !body["steps"][step.number - 1]["keptBy"].is_null();
            if decided && !linked && step.row.is_none() && row_id(&step.text) {
                step.row = Some(self.row(root, &card, &step.text));
            }
        }
        let Some(page) = self.page(root, &card).filter(|page| page.open()) else {
            return found;
        };
        let Some(table) = &page.rows else {
            return found;
        };
        let was_on = body.as_object_mut().and_then(|ask| ask.remove("movedFrom"));
        let was_on: Vec<&str> = match &was_on {
            Some(Value::Array(cards)) => cards.iter().filter_map(Value::as_str).collect(),
            _ => Vec::new(),
        };
        let moved = !(was_on.is_empty() || was_on.contains(&card.as_str()));
        let steps = body["steps"].as_array_mut().map_or(&mut [][..], |s| s);
        let mut own = HashSet::new();
        let mut unnamed = Vec::new();
        for step in left {
            let number = step.number;
            let linked = !steps[number - 1]["keptBy"].is_null();
            let ready = agreed(&step.text);
            if !ready && !linked {
                own.extend(step.row.filter(|_| step.text.contains('-')).map(|r| r.id));
                continue;
            }
            let first = moved || new(&step.text);
            let Some(row) = step.row else {
                // A link that isn't to a row stays.
                if !linked {
                    unnamed.push((number, name_from(&step.text, number)));
                }
                continue;
            };
            let theirs = taken.contains(&row.id);
            let over = matches!(&row.state, RowState::Recorded(state) if finished(state));
            let missing = row.state == RowState::Missing;
            if linked {
                let (on, name) = row.id.split_once('#').unwrap_or_default();
                if on != card && was_on.contains(&on) {
                    if missing {
                        // From the words again, so it doesn't end up as `tell-sam-2-2`.
                        let base = name_from(&step.text, number);
                        let again = named_after(name, &base, number);
                        unnamed.push((number, if again { base } else { name.to_string() }));
                        continue;
                    }
                    let unread = if row.state == RowState::Unreadable {
                        ", though that card's Steps table can't be read to check the row is there"
                    } else {
                        ""
                    };
                    found.notes.push(format!(
                        "Step {number} stays on {}{unread}; `link` it if it moved too",
                        row.id
                    ));
                }
            } else if step.text.len() > ID_LIMIT && missing {
                unnamed.push((number, name_from(&step.text, number)));
                continue;
            } else if !step.text.contains('-') {
                // One short word may only look like a row's id.
                if missing || ((first || decided) && (over || theirs)) {
                    unnamed.push((number, step.text));
                    continue;
                }
                steps[number - 1]["keptBy"] = json!(row.id);
            } else if first && over {
                found.notes.push(format!(
                    "{} is finished already. If that was for something else, `link` step {number} to \
                     a new row",
                    row.id
                ));
            }
            if theirs && ready {
                found.notes.push(format!(
                    "Another open ask has {} too. If step {number} is separate work, `link` it to a \
                     new row",
                    row.id
                ));
            }
            own.insert(row.id);
        }
        for (number, name) in unnamed {
            let free = |row: &str| {
                let id = format!("{card}#{row}");
                row.len() <= ID_LIMIT
                    && !table.contains_key(row)
                    && !taken.contains(&id)
                    && !own.contains(&id)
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
            if steps[number - 1]["step"].as_str().is_some_and(&agreed) {
                found.rows.push((number, id));
            }
        }
        let mut rows = own_rows(&card, steps, &agreed).into_iter();
        if rows.any(|id| !table.contains_key(id)) {
            found.others = table
                .iter()
                .map(|(row, (state, _))| (format!("{card}#{row}"), state.clone()))
                .filter(|(id, _)| !own.contains(id) && !taken.contains(id))
                .collect();
            found.others.sort();
        }
        found
    }

    /// Stores the rows that parts of `body` have by their text alone. Without this they would be lost
    /// when the ask leaves its card, since the same text then means a row on the next one.
    pub(crate) fn keep_links(&mut self, root: &Path, body: &mut Value) {
        for step in self.steps(root, body) {
            let part = &mut body["steps"][step.number - 1];
            if let Some(row) = step.row.filter(|row| row.state != RowState::Missing)
                && part["keptBy"].is_null()
            {
                part["keptBy"] = json!(row.id);
            }
        }
    }

    /// Whether [`Cards::updates`] would add a row, to any card, named after the words of its part.
    /// A part written with a hyphen is a row's id already, not words.
    pub(crate) fn says_words(&mut self, root: &Path, body: &Value) -> bool {
        let agreed = agreed(body);
        self.steps(root, body).into_iter().any(|step| {
            if !agreed(&step.text) {
                return false;
            }
            let Some(row) = step.row.filter(|row| row.state == RowState::Missing) else {
                return false;
            };
            let (card, id) = row.id.split_once('#').unwrap_or_default();
            let words = if step.text == id {
                !id.contains('-')
            } else {
                named_after(id, &name_from(&step.text, step.number), step.number)
            };
            words && self.page(root, card).is_some_and(Card::open)
        })
    }

    /// Whether Desk would refuse to add the row `id`, which isn't on `card` yet.
    pub(crate) fn refuses(&mut self, root: &Path, card: &str, id: &str) -> bool {
        id.len() > ID_LIMIT && self.row(root, card, id).state == RowState::Missing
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

    /// What to correct on the cards after a decision, when their notice says a person asked for a part
    /// that has no go now, or has one again. Whoever works from the card doesn't see the decision.
    /// `before` says which parts could be worked on until now, and `going` has the rows that another
    /// open ask has a go for.
    pub(crate) fn changed(
        &mut self,
        root: &Path,
        body: &Value,
        before: &dyn Fn(&str) -> bool,
        going: &HashSet<String>,
    ) -> Vec<String> {
        let agreed = agreed(body);
        let steps = self.steps(root, body);
        let mut seen = HashSet::new();
        let mut notes = Vec::new();
        // Several parts can share a row, so each row gets one answer for all of them.
        for row in steps.iter().filter_map(|step| step.row.as_ref()) {
            if !seen.insert(&row.id) {
                continue;
            }
            let parts = steps
                .iter()
                .filter(|step| step.row.as_ref().is_some_and(|r| r.id == row.id));
            let (go, held): (Vec<_>, Vec<_>) = parts.partition(|step| agreed(&step.text));
            let changed = go.iter().any(|step| !before(&step.text))
                || held.iter().any(|step| {
                    before(&step.text) || !body["steps"][step.number - 1]["keptBy"].is_null()
                });
            let Some((card, id)) = row.id.split_once('#').filter(|_| changed) else {
                continue;
            };
            let line = notice(id);
            let noticed = self
                .page(root, card)
                .is_some_and(|p| p.open() && p.text.lines().any(|s| s.trim() == line));
            if !noticed || matches!(&row.state, RowState::Recorded(state) if finished(state)) {
                continue;
            }
            let numbers = |steps: &[&Step]| {
                let numbers: Vec<_> = steps.iter().map(|step| step.number.to_string()).collect();
                numbers.join(", ")
            };
            notes.push(if held.is_empty() {
                format!(
                    "{} has a go. If its card says otherwise, correct that through Desk",
                    row.id
                )
            } else if !go.is_empty() {
                format!(
                    "{} has a go for step_number {}, and none for step_number {}. Say on its card, \
                     through Desk, which part of it to leave for now",
                    row.id,
                    numbers(&go),
                    numbers(&held)
                )
            } else if going.contains(&row.id) {
                format!(
                    "This ask has no go for {} now, but another open ask has a go for that \
                     row. Say on its card, through Desk, which of them it is for",
                    row.id
                )
            } else {
                format!(
                    "The card still says a person asked for {}, and there is no go for it now. Say \
                     on the card, through Desk, that it is on hold, so nobody working from it goes on",
                    row.id
                )
            });
        }
        notes
    }

    /// Suggest only the missing parts, and only agreed ones: a row and its notice say a person asked
    /// for that work. Never overwrite a row's evidence, or copy what the person
    /// said: a new row's name comes from the agent's own words for that part.
    pub(crate) fn updates(&mut self, root: &Path, body: &Value) -> Vec<Value> {
        let agreed = agreed(body);
        self.steps(root, body)
            .into_iter()
            .filter(|step| agreed(&step.text))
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
