//! Skills: `<dir>/<name>/SKILL.md` files and the registry that merges them.
//!
//! A `SKILL.md` starts with a strict frontmatter block:
//!
//! ```text
//! ---
//! name: my-skill
//! description: Use when ...
//! allowed-tools: read_file, shell
//! ---
//! body...
//! ```
//!
//! Only `name`, `description` and `allowed-tools` are accepted, each at most
//! once, every value on one line. The `name` must be kebab-case and equal its
//! directory name. Symlinks inside a skills directory are rejected.
//!
//! [`SkillRegistry`] merges the embedded built-in skills, bundle-local skills and plugin skills using only the filesystem (no
//! network). A bundle skill may shadow a built-in one (recorded in
//! [`SkillRegistry::shadowed`]); every other name collision is a
//! [`SkillConflict`].

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use ouro_core::{Effect, ToolCall, ToolContext, ToolDescriptor, ToolExecutor, ToolOutcome};
use serde_json::{Value, json};

use crate::plugins::{MAX_FILE_BYTES, Plugin, PluginError, is_kebab_name, read_limited};

/// The skills every agent has, by folder name.
const BUILTIN_SKILLS: [(&str, &str); 2] = [
    (
        "set-up-an-agent",
        include_str!("../skills/set-up-an-agent/SKILL.md"),
    ),
    (
        "skill-management",
        include_str!("../skills/skill-management/SKILL.md"),
    ),
];

/// Where a skill came from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Source {
    Builtin,
    Bundle,
    Plugin(String),
}

/// How much of a description the instructions carry.
// 46 characters: skills trial 2026-12-31, the right one of 87 was loaded 46 times of 51 at this
// length, and in an earlier round 32 of 34, against 34 with whole descriptions (3,500 tokens more)
// and 28 with names alone; measured.
const MAX_PROMPT_CHARS: usize = 46;

/// Openings so common that they tell no skill from another, taken off in this order.
const PROMPT_LEADS: [&[&str]; 3] = [
    &["Use ", "Invoke "],
    &["this when ", "when ", "to ", "for "],
    &["the human asks for ", "you are ", "you're ", "asked to "],
];

/// A parsed skill.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Skill {
    pub name: String,
    pub description: String,
    pub body: String,
    pub source: Source,
    pub allowed_tools: Vec<String>,
}

impl Skill {
    /// Its name and the first words of when it is for, as an agent is told of it. `find_tools`
    /// gives the whole description.
    pub fn prompt_line(&self) -> String {
        let mut when = self.description.trim();
        for leads in PROMPT_LEADS {
            when = leads
                .iter()
                .find_map(|lead| when.strip_prefix(lead))
                .unwrap_or(when);
        }
        let mut short = truncate_cleanly(when, MAX_PROMPT_CHARS);
        if short.len() < when.len() && !short.ends_with('…') {
            short = format!("{}…", short.trim_end_matches('.'));
        }
        format!("- {}: {short}", self.name)
    }

    /// Parse a `SKILL.md` document. Errors are plain reasons.
    pub fn parse(text: &str, source: Source) -> Result<Skill, String> {
        let text = text.strip_prefix('\u{feff}').unwrap_or(text);
        let mut lines = text.split_inclusive('\n');
        let first = lines.next().unwrap_or("");
        if first.trim_end_matches(['\r', '\n']) != "---" {
            return Err("frontmatter must start with `---` on the first line".into());
        }
        let mut name = None;
        let mut description = None;
        let mut allowed: Option<Vec<String>> = None;
        let mut closed = false;
        let mut consumed = first.len();
        for line in lines {
            consumed += line.len();
            let content = line.trim_end_matches(['\r', '\n']);
            if content == "---" {
                closed = true;
                break;
            }
            if content.trim().is_empty() {
                continue;
            }
            let (key, value) = content
                .split_once(':')
                .ok_or_else(|| format!("invalid frontmatter line `{content}`"))?;
            let value = unquote(value.trim())?;
            let duplicate = |k: &str| format!("duplicate frontmatter key `{k}`");
            match key.trim() {
                "name" => {
                    if name.replace(value).is_some() {
                        return Err(duplicate("name"));
                    }
                }
                "description" => {
                    if description.replace(value).is_some() {
                        return Err(duplicate("description"));
                    }
                }
                "allowed-tools" => {
                    let list = parse_list(&value);
                    if allowed.replace(list).is_some() {
                        return Err(duplicate("allowed-tools"));
                    }
                }
                other => return Err(format!("unknown frontmatter key `{other}`")),
            }
        }
        if !closed {
            return Err("frontmatter is not closed with `---`".into());
        }
        let name = name.ok_or("missing `name`")?;
        if !is_kebab_name(&name) {
            return Err(format!("invalid skill name `{name}`"));
        }
        let description = description.ok_or("missing `description`")?;
        if description.trim().is_empty() {
            return Err("`description` must not be empty".into());
        }
        Ok(Skill {
            name,
            description,
            body: text[consumed..].to_string(),
            source,
            allowed_tools: allowed.unwrap_or_default(),
        })
    }
}

fn unquote(value: &str) -> Result<String, String> {
    let bytes = value.as_bytes();
    if let (Some(&first), Some(&last)) = (bytes.first(), bytes.last())
        && (first == b'"' || first == b'\'')
    {
        if bytes.len() < 2 || last != first {
            return Err(format!("unterminated quoted value `{value}`"));
        }
        return Ok(value[1..value.len() - 1].to_string());
    }
    Ok(value.to_string())
}

fn parse_list(value: &str) -> Vec<String> {
    let inner = value
        .strip_prefix('[')
        .and_then(|v| v.strip_suffix(']'))
        .unwrap_or(value);
    inner
        .split(',')
        .map(|item| item.trim().trim_matches(['"', '\'']).to_string())
        .filter(|item| !item.is_empty())
        .collect()
}

/// Load every `<dir>/<name>/SKILL.md`. Symlinks, missing `SKILL.md` files and
/// name/directory mismatches are errors; duplicate names cannot occur within
/// one directory.
pub fn load_skills_dir(dir: &Path, source: &Source) -> Result<Vec<Skill>, PluginError> {
    let mut entries: Vec<PathBuf> = fs::read_dir(dir)
        .map_err(|e| PluginError::io(dir, &e))?
        .map(|e| e.map(|e| e.path()).map_err(|e| PluginError::io(dir, &e)))
        .collect::<Result<_, _>>()?;
    entries.sort();
    let mut skills = Vec::new();
    for path in entries {
        let meta = fs::symlink_metadata(&path).map_err(|e| PluginError::io(&path, &e))?;
        if meta.file_type().is_symlink() {
            return Err(PluginError::Symlink { path });
        }
        if !meta.is_dir() {
            continue;
        }
        skills.push(load_skill_dir(&path, source)?);
    }
    Ok(skills)
}

fn load_skill_dir(dir: &Path, source: &Source) -> Result<Skill, PluginError> {
    let file = dir.join("SKILL.md");
    let bad = |reason: String| PluginError::InvalidSkill {
        path: file.clone(),
        reason,
    };
    let meta = fs::symlink_metadata(&file).map_err(|e| PluginError::io(&file, &e))?;
    if meta.file_type().is_symlink() {
        return Err(PluginError::Symlink { path: file });
    }
    let bytes = read_limited(&file, MAX_FILE_BYTES)?;
    let text = String::from_utf8(bytes).map_err(|_| bad("not valid UTF-8".into()))?;
    let skill = Skill::parse(&text, source.clone()).map_err(bad)?;
    let dir_name = dir.file_name().and_then(|n| n.to_str()).unwrap_or("");
    if skill.name != dir_name {
        return Err(bad(format!(
            "skill name `{}` must equal its directory name `{dir_name}`",
            skill.name
        )));
    }
    Ok(skill)
}

/// The embedded skills.
pub fn builtin_skills() -> Result<Vec<Skill>, PluginError> {
    BUILTIN_SKILLS
        .into_iter()
        .map(|(name, text)| {
            Skill::parse(text, Source::Builtin).map_err(|reason| PluginError::InvalidSkill {
                path: PathBuf::from(format!("builtin:{name}/SKILL.md")),
                reason,
            })
        })
        .collect()
}

/// Two skills claimed the same name and neither may shadow the other.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkillConflict {
    pub name: String,
    pub first: Source,
    pub second: Source,
}

#[derive(Debug, thiserror::Error)]
pub enum SkillError {
    #[error("skill `{}` is provided by both {:?} and {:?}", .0.name, .0.first, .0.second)]
    Conflict(SkillConflict),
    #[error(transparent)]
    Load(#[from] PluginError),
}

enum Input {
    Builtin,
    Bundle(PathBuf),
    Plugin(Vec<Skill>),
}

/// Collects skill sources; nothing is read until [`build`](Self::build).
#[derive(Default)]
pub struct SkillRegistryBuilder {
    inputs: Vec<Input>,
}

impl SkillRegistryBuilder {
    pub fn with_builtin(mut self) -> Self {
        self.inputs.push(Input::Builtin);
        self
    }

    /// A missing directory is an empty set of skills.
    pub fn with_bundle_dir(mut self, path: impl AsRef<Path>) -> Self {
        self.inputs.push(Input::Bundle(path.as_ref().to_path_buf()));
        self
    }

    pub fn with_plugin(mut self, plugin: &Plugin) -> Self {
        self.inputs.push(Input::Plugin(plugin.skills.clone()));
        self
    }

    pub fn build(self) -> Result<SkillRegistry, SkillError> {
        let mut builtin = Vec::new();
        let mut bundle = Vec::new();
        let mut plugin = Vec::new();
        for input in self.inputs {
            match input {
                Input::Builtin => builtin.extend(builtin_skills()?),
                Input::Bundle(dir) => {
                    if dir.is_dir() {
                        bundle.extend(load_skills_dir(&dir, &Source::Bundle)?);
                    }
                }
                Input::Plugin(skills) => plugin.extend(skills),
            }
        }
        let mut skills: BTreeMap<String, Skill> = BTreeMap::new();
        let mut shadowed = Vec::new();
        for skill in builtin.into_iter().chain(plugin).chain(bundle) {
            if let Some(existing) = skills.get(&skill.name) {
                if skill.source == Source::Bundle && existing.source == Source::Builtin {
                    shadowed.push(skill.name.clone());
                } else {
                    return Err(SkillError::Conflict(SkillConflict {
                        name: skill.name,
                        first: existing.source.clone(),
                        second: skill.source,
                    }));
                }
            }
            skills.insert(skill.name.clone(), skill);
        }
        Ok(SkillRegistry { skills, shadowed })
    }
}

/// Merged, conflict-free view of all skills.
#[derive(Debug, Clone, Default)]
pub struct SkillRegistry {
    skills: BTreeMap<String, Skill>,
    shadowed: Vec<String>,
}

impl SkillRegistry {
    pub fn builder() -> SkillRegistryBuilder {
        SkillRegistryBuilder::default()
    }

    pub fn get(&self, name: &str) -> Option<&Skill> {
        self.skills.get(name)
    }

    /// Skills sorted by name.
    pub fn list(&self) -> impl Iterator<Item = &Skill> {
        self.skills.values()
    }

    /// What a turn's instructions say of the skills: a [`Skill::prompt_line`] each. Empty without
    /// skills.
    pub fn for_prompt(&self) -> String {
        if self.skills.is_empty() {
            return String::new();
        }
        let mut text = String::from(
            "Your skills, each with a few words on when it's for; find_tools says the rest. When a task you're given, or the next step of your work, fits one, load it with load_skill, if you have that tool, and follow it before you go on. Plain chat and quick answers need none.",
        );
        for skill in self.list() {
            text.push('\n');
            text.push_str(&skill.prompt_line());
        }
        text
    }

    /// Names of built-in skills replaced by a bundle-local skill.
    pub fn shadowed(&self) -> &[String] {
        &self.shadowed
    }

    /// Merges bundle-local skills into an existing registry without failing the whole set on a
    /// single conflict. Bundle skills shadow built-in skills; conflicts with plugin or earlier
    /// bundle skills are skipped and reported as non-blocking notes.
    pub fn merge_bundle_skills(&mut self, bundle_skills: Vec<Skill>) -> Vec<String> {
        let mut notes = Vec::new();
        for skill in bundle_skills {
            if let Some(existing) = self.skills.get(&skill.name) {
                if existing.source == Source::Builtin {
                    if !self.shadowed.contains(&skill.name) {
                        self.shadowed.push(skill.name.clone());
                    }
                    self.skills.insert(skill.name.clone(), skill);
                } else {
                    notes.push(format!(
                        "bundle skill `{}` skipped: already provided by {:?}",
                        skill.name, existing.source
                    ));
                }
            } else {
                self.skills.insert(skill.name.clone(), skill);
            }
        }
        notes
    }
}

/// Result of leniently loading a bundle's `skills/` directory (supporting both strict Agent
/// Plugins 1.0 `SKILL.md` skills and legacy v1 plain-markdown skills).
#[derive(Debug, Clone, Default)]
pub struct LenientSkillsLoad {
    pub skills: Vec<Skill>,
    pub notes: Vec<String>,
}

const MAX_LEGACY_SUMMARY_CHARS: usize = 200;

fn is_horizontal_rule(line: &str) -> bool {
    let trimmed = line.trim();
    if trimmed.len() < 3 {
        return false;
    }
    let mut chars = trimmed.chars().filter(|c| !c.is_whitespace());
    let Some(first) = chars.next() else {
        return false;
    };
    matches!(first, '-' | '*' | '_') && chars.clone().count() >= 2 && chars.all(|c| c == first)
}

fn strip_list_or_quote_prefix(line: &str) -> (bool, &str) {
    let mut s = line.trim_start();
    let mut stripped = false;
    loop {
        if let Some(rest) = s.strip_prefix('>') {
            s = rest.trim_start();
            stripped = true;
            continue;
        }
        if let Some(rest) = s
            .strip_prefix("- ")
            .or_else(|| s.strip_prefix("* "))
            .or_else(|| s.strip_prefix("+ "))
        {
            s = rest.trim_start();
            if let Some(task_rest) = s
                .strip_prefix("[ ] ")
                .or_else(|| s.strip_prefix("[x] "))
                .or_else(|| s.strip_prefix("[X] "))
            {
                s = task_rest.trim_start();
            }
            stripped = true;
            continue;
        }
        let digit_len = s.bytes().take_while(|b| b.is_ascii_digit()).count();
        if digit_len > 0 {
            let after_digits = &s[digit_len..];
            if let Some(rest) = after_digits
                .strip_prefix(". ")
                .or_else(|| after_digits.strip_prefix(") "))
            {
                s = rest.trim_start();
                stripped = true;
                continue;
            }
        }
        break;
    }
    (stripped, s)
}

fn strip_markdown_inline(input: &str) -> String {
    // 1. Replace markdown links/images `[label](url)` -> `label`.
    let mut no_links = String::with_capacity(input.len());
    let chars: Vec<char> = input.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '!' && i + 1 < chars.len() && chars[i + 1] == '[' {
            i += 1; // drop leading `!` on images
        }
        if chars[i] == '['
            && let Some(close_bracket) = chars[i + 1..].iter().position(|&c| c == ']')
        {
            let close_idx = i + 1 + close_bracket;
            if close_idx + 1 < chars.len()
                && chars[close_idx + 1] == '('
                && let Some(close_paren) = chars[close_idx + 2..].iter().position(|&c| c == ')')
            {
                for &c in &chars[i + 1..close_idx] {
                    no_links.push(c);
                }
                i = close_idx + 2 + close_paren + 1;
                continue;
            }
        }
        no_links.push(chars[i]);
        i += 1;
    }

    // 2. Strip inline code ticks, bold/italic/strikethrough delimiters while preserving snake_case.
    let mut out = String::with_capacity(no_links.len());
    let c2: Vec<char> = no_links.chars().collect();
    let mut j = 0;
    while j < c2.len() {
        let ch = c2[j];
        if ch == '`' {
            j += 1;
            continue;
        }
        if ch == '~' && j + 1 < c2.len() && c2[j + 1] == '~' {
            j += 2;
            continue;
        }
        if ch == '*' {
            j += 1;
            continue;
        }
        if ch == '_' {
            let prev_word = j > 0 && c2[j - 1].is_alphanumeric();
            let next_word = j + 1 < c2.len() && c2[j + 1].is_alphanumeric();
            if prev_word && next_word {
                out.push('_');
            }
            j += 1;
            continue;
        }
        out.push(ch);
        j += 1;
    }

    // 3. Collapse internal whitespace.
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn truncate_cleanly(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    let cut_byte = text
        .char_indices()
        .nth(max_chars)
        .map(|(idx, _)| idx)
        .unwrap_or(text.len());
    let prefix = &text[..cut_byte];

    // Prefer a complete sentence boundary if a substantial sentence fits in `prefix`.
    let min_sentence_chars = (max_chars / 5).max(24);
    let mut best_sentence_end: Option<usize> = None;
    let mut iter = prefix.char_indices().peekable();
    while let Some((idx, ch)) = iter.next() {
        if matches!(ch, '.' | '!' | '?') {
            let end = idx + ch.len_utf8();
            let boundary_ok = match iter.peek() {
                None => true,
                Some(&(_, next_ch)) => next_ch.is_whitespace(),
            };
            if boundary_ok && prefix[..end].chars().count() >= min_sentence_chars {
                best_sentence_end = Some(end);
            }
        }
    }
    if let Some(end) = best_sentence_end {
        return prefix[..end].trim_end().to_string();
    }

    // Otherwise truncate on a word boundary within `max_chars - 1` (reserving room for `…`).
    let ellipsis_limit = max_chars.saturating_sub(1);
    let word_cut_byte = text
        .char_indices()
        .nth(ellipsis_limit)
        .map(|(idx, _)| idx)
        .unwrap_or(text.len());
    let word_prefix = &text[..word_cut_byte];
    let snapped = match word_prefix.rfind(char::is_whitespace) {
        Some(ws) if ws > 0 => &word_prefix[..ws],
        _ => word_prefix,
    };
    let clean = snapped.trim_end_matches(|c: char| {
        c.is_whitespace() || matches!(c, ',' | ';' | ':' | '-' | '—' | '–' | '(')
    });
    if clean.is_empty() {
        format!("{}…", word_prefix.trim_end())
    } else {
        format!("{clean}…")
    }
}

fn summarize_markdown(name: &str, body: &str) -> String {
    let mut in_code_fence = false;
    let mut first_heading: Option<String> = None;
    let mut first_list_item: Option<String> = None;
    for raw in body.lines() {
        let line = raw.trim();
        if line.starts_with("```") || line.starts_with("~~~") {
            in_code_fence = !in_code_fence;
            continue;
        }
        if in_code_fence
            || line.is_empty()
            || is_horizontal_rule(line)
            || line.starts_with("<!--")
            || line.starts_with('|')
        {
            continue;
        }
        if let Some(rest) = line.strip_prefix('#') {
            if first_heading.is_none() {
                let heading = strip_markdown_inline(rest.trim_start_matches('#').trim());
                if !heading.is_empty() {
                    first_heading = Some(heading);
                }
            }
            continue;
        }
        let (is_prefixed, stripped) = strip_list_or_quote_prefix(line);
        let cleaned = strip_markdown_inline(stripped);
        if cleaned.is_empty() {
            continue;
        }
        if is_prefixed {
            if first_list_item.is_none() {
                first_list_item = Some(cleaned);
            }
            continue;
        }
        return truncate_cleanly(&cleaned, MAX_LEGACY_SUMMARY_CHARS);
    }
    if let Some(item) = first_list_item {
        return truncate_cleanly(&item, MAX_LEGACY_SUMMARY_CHARS);
    }
    first_heading
        .map(|h| truncate_cleanly(&h, MAX_LEGACY_SUMMARY_CHARS))
        .unwrap_or_else(|| format!("Bundle skill `{name}`."))
}

/// Parses a legacy v1 plain-markdown skill (or one with non-strict frontmatter) into a [`Skill`].
pub fn parse_legacy_skill(name: &str, text: &str, source: Source) -> Skill {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mut description: Option<String> = None;
    let mut allowed_tools: Vec<String> = Vec::new();
    let mut body_start = 0usize;

    let mut lines = text.split_inclusive('\n');
    if let Some(first) = lines.next()
        && first.trim_end_matches(['\r', '\n']) == "---"
    {
        let mut consumed = first.len();
        let mut closed = false;
        let mut parsed_desc: Option<String> = None;
        let mut parsed_allowed: Vec<String> = Vec::new();
        for line in lines {
            consumed += line.len();
            let content = line.trim_end_matches(['\r', '\n']);
            if content == "---" {
                closed = true;
                break;
            }
            if let Some((k, v)) = content.split_once(':') {
                let key = k.trim();
                let val = unquote(v.trim()).unwrap_or_else(|_| v.trim().to_string());
                if key == "description" && !val.trim().is_empty() {
                    parsed_desc = Some(val);
                } else if key == "allowed-tools" {
                    parsed_allowed = parse_list(&val);
                }
            }
        }
        if closed {
            body_start = consumed;
            description = parsed_desc;
            allowed_tools = parsed_allowed;
        }
    }

    let body = text[body_start..].to_string();
    let description = description.unwrap_or_else(|| summarize_markdown(name, &body));
    Skill {
        name: name.to_string(),
        description,
        body,
        source,
        allowed_tools,
    }
}

/// Loads BOTH Agent Plugins 1.0 skills (`<dir>/<name>/SKILL.md` with YAML frontmatter) AND
/// legacy v1 plain-markdown bundle skills (`<dir>/<name>.md` or `<dir>/<name>/SKILL.md` without
/// strict frontmatter). One unreadable, symlinked, or malformed file records a note instead of
/// dropping the rest of `<bundle>/skills/`.
pub fn load_bundle_skills_lenient(dir: &Path) -> LenientSkillsLoad {
    let mut out = LenientSkillsLoad::default();
    let entries = match fs::read_dir(dir) {
        Ok(rd) => rd,
        Err(e) => {
            out.notes
                .push(format!("cannot read skills dir `{}`: {e}", dir.display()));
            return out;
        }
    };
    let mut dirs = Vec::new();
    let mut md_files = Vec::new();
    for entry in entries {
        let entry = match entry {
            Ok(e) => e,
            Err(e) => {
                out.notes.push(format!("skills dir entry error: {e}"));
                continue;
            }
        };
        let path = entry.path();
        let meta = match fs::symlink_metadata(&path) {
            Ok(m) => m,
            Err(e) => {
                out.notes
                    .push(format!("cannot stat `{}`: {e}", path.display()));
                continue;
            }
        };
        if meta.file_type().is_symlink() {
            out.notes
                .push(format!("skipped symlink `{}`", path.display()));
            continue;
        }
        let Some(fname) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if fname.starts_with('.') {
            continue;
        }
        if meta.is_dir() {
            dirs.push(path);
        } else if meta.is_file() && fname.ends_with(".md") {
            md_files.push(path);
        }
    }
    dirs.sort();
    md_files.sort();

    let mut seen = std::collections::BTreeSet::new();

    // 1. Subdirectory skills (`<dir>/<name>/SKILL.md`) take precedence over flat `<name>.md`.
    for subdir in dirs {
        let Some(dir_name) = subdir.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let file = subdir.join("SKILL.md");
        let meta = match fs::symlink_metadata(&file) {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => {
                out.notes
                    .push(format!("cannot stat `{}`: {e}", file.display()));
                continue;
            }
        };
        if meta.file_type().is_symlink() {
            out.notes
                .push(format!("skipped symlink `{}`", file.display()));
            continue;
        }
        let bytes = match read_limited(&file, MAX_FILE_BYTES) {
            Ok(b) => b,
            Err(e) => {
                out.notes.push(format!("skipped `{}`: {e}", file.display()));
                continue;
            }
        };
        let Ok(text) = String::from_utf8(bytes) else {
            out.notes
                .push(format!("skipped `{}`: not valid UTF-8", file.display()));
            continue;
        };
        let skill = match Skill::parse(&text, Source::Bundle) {
            Ok(s) if s.name == dir_name => s,
            Ok(s) => {
                out.notes.push(format!(
                    "legacy skill `{dir_name}`: frontmatter name `{}` differed from directory; loaded as `{dir_name}`",
                    s.name
                ));
                Skill {
                    name: dir_name.to_string(),
                    ..s
                }
            }
            Err(_) => {
                out.notes.push(format!(
                    "loaded legacy bundle skill `{dir_name}` without strict frontmatter"
                ));
                parse_legacy_skill(dir_name, &text, Source::Bundle)
            }
        };
        if seen.insert(skill.name.clone()) {
            out.skills.push(skill);
        } else {
            out.notes
                .push(format!("duplicate bundle skill `{}` ignored", skill.name));
        }
    }

    // 2. Flat legacy markdown skills (`<dir>/<name>.md`).
    for file in md_files {
        let Some(stem) = file
            .file_name()
            .and_then(|n| n.to_str())
            .and_then(|n| n.strip_suffix(".md"))
        else {
            continue;
        };
        if stem.is_empty() || stem.eq_ignore_ascii_case("readme") {
            continue;
        }
        let bytes = match read_limited(&file, MAX_FILE_BYTES) {
            Ok(b) => b,
            Err(e) => {
                out.notes.push(format!("skipped `{}`: {e}", file.display()));
                continue;
            }
        };
        let Ok(text) = String::from_utf8(bytes) else {
            out.notes
                .push(format!("skipped `{}`: not valid UTF-8", file.display()));
            continue;
        };
        let skill = match Skill::parse(&text, Source::Bundle) {
            Ok(s) => s,
            Err(_) => parse_legacy_skill(stem, &text, Source::Bundle),
        };
        if seen.insert(skill.name.clone()) {
            out.skills.push(skill);
        } else {
            out.notes
                .push(format!("duplicate bundle skill `{}` ignored", skill.name));
        }
    }

    out
}

fn source_label(source: &Source) -> String {
    match source {
        Source::Builtin => "builtin".into(),
        Source::Bundle => "bundle".into(),
        Source::Plugin(name) => format!("plugin:{name}"),
    }
}

/// Exposes progressive-disclosure `list_skills` and `load_skill` read-only tools over a
/// [`SkillRegistry`].
pub struct SkillTools {
    registry: Arc<SkillRegistry>,
}

impl SkillTools {
    pub fn new(registry: Arc<SkillRegistry>) -> Self {
        Self { registry }
    }

    pub(crate) fn registry(&self) -> &SkillRegistry {
        &self.registry
    }

    fn list_skills(&self, input: &Value) -> Result<String, String> {
        let filter = input
            .get("filter")
            .and_then(Value::as_str)
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty());
        let skills: Vec<Value> = self
            .registry
            .list()
            .filter(|s| match &filter {
                Some(needle) => {
                    s.name.to_ascii_lowercase().contains(needle)
                        || s.description.to_ascii_lowercase().contains(needle)
                }
                None => true,
            })
            .map(|s| {
                json!({
                    "name": s.name,
                    "description": s.description,
                    "source": source_label(&s.source),
                    "allowed_tools": s.allowed_tools,
                })
            })
            .collect();
        Ok(json!({
            "count": skills.len(),
            "skills": skills,
        })
        .to_string())
    }

    fn load_skill(&self, input: &Value) -> Result<String, String> {
        let raw_name = input
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| "`name` (non-empty string) is required".to_string())?;
        let found = self.registry.get(raw_name).or_else(|| {
            let lower = raw_name.to_ascii_lowercase();
            self.registry
                .list()
                .find(|s| s.name.to_ascii_lowercase() == lower)
        });
        let Some(skill) = found else {
            let available: Vec<&str> = self.registry.list().map(|s| s.name.as_str()).collect();
            return Err(format!(
                "unknown skill `{raw_name}`; available skills: {}",
                if available.is_empty() {
                    "(none)".to_string()
                } else {
                    available.join(", ")
                }
            ));
        };
        let allowed = if skill.allowed_tools.is_empty() {
            String::new()
        } else {
            format!("\nallowed_tools: {}", skill.allowed_tools.join(", "))
        };
        Ok(format!(
            "# Skill: {}\nsource: {}\ndescription: {}{}\n\n{}",
            skill.name,
            source_label(&skill.source),
            skill.description,
            allowed,
            skill.body.trim_start_matches(['\r', '\n'])
        ))
    }
}

impl ToolExecutor for SkillTools {
    fn descriptors(&self) -> Vec<ToolDescriptor> {
        vec![
            ToolDescriptor::new(
                "list_skills",
                "List the skills you have, with name, description, origin and allowed tools. Optional substring filter.",
                json!({
                    "type": "object",
                    "properties": {
                        "filter": {
                            "type": "string",
                            "description": "Optional case-insensitive substring to filter skill names or descriptions."
                        }
                    }
                }),
            )
            .with_effect(Effect::Read, false),
            ToolDescriptor::new(
                "load_skill",
                "Load one skill's full instructions by name, from built-in, bundle or plugin skills.",
                json!({
                    "type": "object",
                    "required": ["name"],
                    "properties": {
                        "name": {
                            "type": "string",
                            "description": "Exact skill name, from the skills in your instructions or list_skills (for example `skill-management`)."
                        }
                    }
                }),
            )
            .with_effect(Effect::Read, false),
        ]
    }

    fn execute(&self, call: &ToolCall, _ctx: &ToolContext) -> ToolOutcome {
        let result = match call.name.as_str() {
            "list_skills" => self.list_skills(&call.input),
            "load_skill" => self.load_skill(&call.input),
            other => Err(format!("unknown tool `{other}`")),
        };
        match result {
            Ok(text) => ToolOutcome::ok(text),
            Err(e) => ToolOutcome::error(e),
        }
    }
}
