//! Filesystem tools confined to one workspace root: `read_file`, `write_file`, `edit_file`,
//! `glob` and `grep`. A path that resolves (through `..` or a symlink) outside the root is
//! refused before anything is touched.

use ouro_core::{Effect, ToolCall, ToolContext, ToolDescriptor, ToolExecutor, ToolOutcome};
use regex::Regex;
use serde_json::{Value, json};
use std::path::{Component, Path, PathBuf};

const MAX_READ_BYTES: u64 = 1 << 20;
const MAX_RESULTS: usize = 500;

pub struct FsTools {
    root: PathBuf,
}

/// Resolves `requested` against `root` and proves the result stays inside it,
/// rejecting traversal, escaping symlinks, and dangling symlinks fail-closed.
pub fn contain(root: &Path, requested: &str) -> Result<PathBuf, String> {
    if requested.contains('\0') {
        return Err("path contains NUL byte".into());
    }
    let root = root
        .canonicalize()
        .map_err(|e| format!("workspace root is unavailable: {e}"))?;
    let joined = root.join(requested);
    let mut lexical = PathBuf::new();
    for part in joined.components() {
        match part {
            Component::ParentDir => {
                lexical.pop();
            }
            Component::CurDir => {}
            other => lexical.push(other.as_os_str()),
        }
    }
    let rel = lexical
        .strip_prefix(&root)
        .map_err(|_| format!("`{requested}` is outside the workspace"))?;
    let mut cur = root.clone();
    let mut components = rel.components();
    while let Some(comp) = components.next() {
        cur.push(comp.as_os_str());
        match std::fs::symlink_metadata(&cur) {
            Ok(meta) if meta.file_type().is_symlink() => {
                let real = cur.canonicalize().map_err(|_| {
                    format!("`{requested}` traverses a dangling or unreadable symlink")
                })?;
                if !real.starts_with(&root) {
                    return Err(format!("`{requested}` is outside the workspace"));
                }
                cur = real;
            }
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                for rest in components {
                    cur.push(rest.as_os_str());
                }
                break;
            }
            Err(e) => return Err(format!("cannot resolve `{requested}`: {e}")),
        }
    }
    if cur.starts_with(&root) {
        Ok(cur)
    } else {
        Err(format!("`{requested}` is outside the workspace"))
    }
}

/// `*` and `?` stay inside one path segment; `**` crosses segments.
fn glob_regex(pattern: &str) -> Result<Regex, String> {
    let mut out = String::from("^");
    let chars: Vec<char> = pattern.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        match chars[i] {
            '*' if chars.get(i + 1) == Some(&'*') => {
                i += 1;
                if chars.get(i + 1) == Some(&'/') {
                    i += 1;
                    out.push_str("(?:.*/)?");
                } else {
                    out.push_str(".*");
                }
            }
            '*' => out.push_str("[^/]*"),
            '?' => out.push_str("[^/]"),
            c => out.push_str(&regex::escape(&c.to_string())),
        }
        i += 1;
    }
    out.push('$');
    Regex::new(&out).map_err(|e| format!("bad glob: {e}"))
}

fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut entries: Vec<_> = entries.flatten().collect();
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        let path = entry.path();
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        if kind.is_dir() {
            if entry.file_name() != ".git" {
                walk(&path, out);
            }
        } else if kind.is_file() {
            out.push(path);
        }
        if out.len() > 50_000 {
            return;
        }
    }
}

fn rel(root: &Path, p: &Path) -> String {
    p.strip_prefix(root)
        .unwrap_or(p)
        .to_string_lossy()
        .replace('\\', "/")
}

fn text_of(path: &Path) -> Result<String, String> {
    let meta = std::fs::metadata(path).map_err(|e| e.to_string())?;
    if meta.len() > MAX_READ_BYTES {
        return Err(format!(
            "file is {} bytes; the limit is {MAX_READ_BYTES}",
            meta.len()
        ));
    }
    let bytes = std::fs::read(path).map_err(|e| e.to_string())?;
    String::from_utf8(bytes).map_err(|_| "file is not UTF-8 text".to_string())
}

fn str_arg<'a>(input: &'a Value, key: &str) -> Result<&'a str, String> {
    input
        .get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| format!("`{key}` (string) is required"))
}

impl FsTools {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    fn root(&self) -> Result<PathBuf, String> {
        self.root.canonicalize().map_err(|e| e.to_string())
    }

    fn read_file(&self, a: &Value) -> Result<String, String> {
        let path = contain(&self.root, str_arg(a, "path")?)?;
        let text = text_of(&path)?;
        let offset = a.get("offset").and_then(Value::as_u64).unwrap_or(1).max(1) as usize;
        let limit = a.get("limit").and_then(Value::as_u64).unwrap_or(2000) as usize;
        let lines: Vec<&str> = text.lines().collect();
        let total = lines.len();
        let shown: Vec<String> = lines
            .iter()
            .enumerate()
            .skip(offset - 1)
            .take(limit)
            .map(|(i, l)| format!("{:>6}\t{l}", i + 1))
            .collect();
        let end = (offset - 1 + shown.len()).min(total);
        Ok(format!(
            "{}\n[lines {}-{} of {total}]",
            shown.join("\n"),
            if shown.is_empty() { 0 } else { offset },
            end
        ))
    }

    fn write_file(&self, a: &Value) -> Result<String, String> {
        let path = contain(&self.root, str_arg(a, "path")?)?;
        let content = str_arg(a, "content")?;
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        std::fs::write(&path, content).map_err(|e| e.to_string())?;
        Ok(format!(
            "wrote {} bytes to {}",
            content.len(),
            rel(&self.root()?, &path)
        ))
    }

    fn edit_file(&self, a: &Value) -> Result<String, String> {
        let path = contain(&self.root, str_arg(a, "path")?)?;
        let old = str_arg(a, "old")?;
        let new = str_arg(a, "new")?;
        let all = a
            .get("replace_all")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if old.is_empty() {
            return Err("`old` must not be empty".into());
        }
        let text = text_of(&path)?;
        let count = text.matches(old).count();
        match (count, all) {
            (0, _) => Err("`old` was not found; nothing changed".into()),
            (n, false) if n > 1 => Err(format!(
                "`old` matches {n} places; add context to make it unique or set replace_all"
            )),
            _ => {
                let updated = if all {
                    text.replace(old, new)
                } else {
                    text.replacen(old, new, 1)
                };
                std::fs::write(&path, updated).map_err(|e| e.to_string())?;
                Ok(format!(
                    "replaced {count} occurrence(s) in {}",
                    rel(&self.root()?, &path)
                ))
            }
        }
    }

    fn files_under(&self, base: &Path) -> Vec<PathBuf> {
        let mut files = Vec::new();
        walk(base, &mut files);
        files
    }

    fn glob(&self, a: &Value) -> Result<String, String> {
        let re = glob_regex(str_arg(a, "pattern")?)?;
        let root = self.root()?;
        let found: Vec<String> = self
            .files_under(&root)
            .iter()
            .map(|p| rel(&root, p))
            .filter(|r| re.is_match(r))
            .take(MAX_RESULTS + 1)
            .collect();
        Ok(render_list(found))
    }

    fn grep(&self, a: &Value) -> Result<String, String> {
        let re = Regex::new(str_arg(a, "pattern")?).map_err(|e| format!("bad pattern: {e}"))?;
        let root = self.root()?;
        let base = match a.get("path").and_then(Value::as_str) {
            Some(p) => contain(&self.root, p)?,
            None => root.clone(),
        };
        let only = match a.get("glob").and_then(Value::as_str) {
            Some(g) => Some(glob_regex(g)?),
            None => None,
        };
        let candidates = if base.is_file() {
            vec![base]
        } else {
            self.files_under(&base)
        };
        let mut hits = Vec::new();
        'files: for file in candidates {
            let name = rel(&root, &file);
            if only.as_ref().is_some_and(|g| !g.is_match(&name)) {
                continue;
            }
            let Ok(text) = text_of(&file) else { continue };
            for (i, line) in text.lines().enumerate() {
                if re.is_match(line) {
                    hits.push(format!("{name}:{}:{line}", i + 1));
                    if hits.len() > MAX_RESULTS {
                        break 'files;
                    }
                }
            }
        }
        Ok(render_list(hits))
    }
}

fn render_list(mut items: Vec<String>) -> String {
    let truncated = items.len() > MAX_RESULTS;
    items.truncate(MAX_RESULTS);
    if items.is_empty() {
        return "no matches".into();
    }
    let mut out = items.join("\n");
    if truncated {
        out.push_str(&format!(
            "\n[truncated at {MAX_RESULTS} results; narrow the search]"
        ));
    }
    out
}

fn schema(required: &[&str], props: Value) -> Value {
    json!({"type": "object", "required": required, "properties": props})
}

impl ToolExecutor for FsTools {
    fn descriptors(&self) -> Vec<ToolDescriptor> {
        let s = json!({"type": "string"});
        vec![
            ToolDescriptor::new(
                "read_file",
                "Read a text file in the workspace with line numbers (optional offset and limit).",
                schema(&["path"], json!({"path": s, "offset": {"type": "integer"}, "limit": {"type": "integer"}})),
            ),
            ToolDescriptor::new(
                "write_file",
                "Create or overwrite a text file in the workspace.",
                schema(&["path", "content"], json!({"path": s, "content": s})),
            )
            .with_effect(Effect::Write, false),
            ToolDescriptor::new(
                "edit_file",
                "Replace one exact string in a workspace file; refuses ambiguous matches unless replace_all is set.",
                schema(
                    &["path", "old", "new"],
                    json!({"path": s, "old": s, "new": s, "replace_all": {"type": "boolean"}}),
                ),
            )
            .with_effect(Effect::Write, false),
            ToolDescriptor::new(
                "glob",
                "List workspace files matching a glob such as `src/**/*.rs`.",
                schema(&["pattern"], json!({"pattern": s})),
            ),
            ToolDescriptor::new(
                "grep",
                "Search workspace files with a regular expression; optional path and glob filter.",
                schema(&["pattern"], json!({"pattern": s, "path": s, "glob": s})),
            ),
        ]
    }

    fn execute(&self, call: &ToolCall, _ctx: &ToolContext) -> ToolOutcome {
        let result = match call.name.as_str() {
            "read_file" => self.read_file(&call.input),
            "write_file" => self.write_file(&call.input),
            "edit_file" => self.edit_file(&call.input),
            "glob" => self.glob(&call.input),
            "grep" => self.grep(&call.input),
            other => Err(format!("unknown tool `{other}`")),
        };
        match result {
            Ok(text) => ToolOutcome::ok(text),
            Err(e) => ToolOutcome::error(e),
        }
    }
}
