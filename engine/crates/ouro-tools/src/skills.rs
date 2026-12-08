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
//! [`SkillRegistry`] merges the embedded built-in `skill-management` skill,
//! bundle-local skills and plugin skills using only the filesystem (no
//! network). A bundle skill may shadow a built-in one (recorded in
//! [`SkillRegistry::shadowed`]); every other name collision is a
//! [`SkillConflict`].

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use crate::plugins::{MAX_FILE_BYTES, Plugin, PluginError, is_kebab_name, read_limited};

const BUILTIN_SKILL_MANAGEMENT: &str = include_str!("../skills/skill-management/SKILL.md");

/// Where a skill came from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Source {
    Builtin,
    Bundle,
    Plugin(String),
}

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

/// The embedded `skill-management` skill.
pub fn builtin_skills() -> Result<Vec<Skill>, PluginError> {
    let skill = Skill::parse(BUILTIN_SKILL_MANAGEMENT, Source::Builtin).map_err(|reason| {
        PluginError::InvalidSkill {
            path: PathBuf::from("builtin:skill-management/SKILL.md"),
            reason,
        }
    })?;
    Ok(vec![skill])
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

    /// Names of built-in skills replaced by a bundle-local skill.
    pub fn shadowed(&self) -> &[String] {
        &self.shadowed
    }
}
