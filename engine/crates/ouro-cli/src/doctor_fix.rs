//! `ouro-v2 doctor --fix`: the bundle-hygiene repairs that are safe to make without asking, and a
//! receipt of each one.
//!
//! Each repair is small, repeatable and keeps every byte that was there:
//! - create a missing `state/media` or `state/senses` folder, private to this user;
//! - on Unix, take group and other access off those folders, `state/` itself, its database and the
//!   folders with conversations and job output, the `state/sense-tokens` folder and each token in
//!   it (0700 folders, 0600 files), without reading any of them;
//! - put a minimal frontmatter block (`title`, `status: paused`) in front of a habit file that has
//!   none, so the loader reads it as a habit that does not run until someone turns it on;
//! - when a Copilot sign-in ends within [`ouro_daemon::providers::SIGN_IN_ENDS_SOON_MS`] and the
//!   agent's vault holds one that lasts longer, take that one, once GitHub answers it;
//! - when GitHub refuses the vault's copy of a Copilot sign-in and answers the one here, save this
//!   one over it. Nothing else in the vault is written.
//!
//! Everything else doctor finds stays as it is and is listed in `skipped_manual`, with who repairs
//! it and why `--fix` did not: findings that are a person's to repair, and files this module
//! cannot edit without guessing (links, notes that are not habits, text that is not UTF-8,
//! read-only files, a `---` block the loader cannot read), and anything else a red line of plain
//! doctor says, such as a sense that doesn't answer. Other credentials, sense tokens' contents and
//! `state/ouro.db` are never read or written. The same scan adds its findings to plain
//! `ouro-v2 doctor`, so the report names each problem `--fix` repairs.

use crate::ExecResult;
use crate::ax::{
    AxErrorShape, AxRef, EXIT_ERROR, NextStep, OutcomeBuilder, OutcomeState, Postcondition,
    TOOL_NAME, next_step,
};
use crate::doctor_report::Line;
use ouro_arc::is_operational_habit_file;
#[cfg(unix)]
use ouro_core::private_files::{OTHERS, open_to_others};
use ouro_daemon::Daemon;
use ouro_mind::diagnostics::codes::HABIT_FRONTMATTER_MISSING;
use ouro_mind::{Diagnostic, RepairActor, Severity};
use serde_json::{Value, json};
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

const STATE_DIR_MISSING: &str = "state_dir_missing";
const STATE_DIR_PERMISSIONS_LOOSE: &str = "state_dir_permissions_loose";
pub(crate) const STATE_PERMISSIONS_LOOSE: &str = "state_permissions_loose";
const STATE_DIR_NOT_A_DIRECTORY: &str = "state_dir_not_a_directory";
const STATE_DIR_UNREADABLE: &str = "state_dir_unreadable";
const SENSE_TOKEN_PERMISSIONS_LOOSE: &str = "sense_token_permissions_loose";

/// The codes this module repairs or explains path by path; `skipped_manual` lists every other
/// finding as it is.
const HANDLED: [&str; 7] = [
    HABIT_FRONTMATTER_MISSING,
    STATE_DIR_MISSING,
    STATE_DIR_PERMISSIONS_LOOSE,
    STATE_DIR_NOT_A_DIRECTORY,
    STATE_DIR_UNREADABLE,
    SENSE_TOKEN_PERMISSIONS_LOOSE,
    STATE_PERMISSIONS_LOOSE,
];

/// The folders under `state/` that senses save the owner's media and staged files into.
const PRIVATE_DIRS: [&str; 2] = ["state/media", "state/senses"];
/// Where the daemon keeps each sense's bearer token.
#[cfg(unix)]
const TOKENS_DIR: &str = "state/sense-tokens";
#[cfg(unix)]
const DIR_MODE: u32 = 0o700;
#[cfg(unix)]
const TOKEN_MODE: u32 = 0o600;
/// How a folder `--fix` creates is made private, in words.
const CREATED_MODE: &str = if cfg!(unix) { " with mode 0700" } else { "" };

/// What one repair does to the disk.
enum Action {
    /// Create a missing folder, private to this user.
    CreateDir,
    /// Replace a mode that lets other users in with a private one.
    #[cfg(unix)]
    Chmod { from: u32, to: u32 },
    /// Write `bytes`, a frontmatter block and then every one of the `original` bytes, over a
    /// habit file that still holds `original`.
    AddFrontmatter {
        file: String,
        title: String,
        original: Vec<u8>,
        bytes: Vec<u8>,
    },
}

/// A repair `--fix` makes, for the finding `code` at `path` (bundle-relative, `/`-joined).
struct Repair {
    code: &'static str,
    path: String,
    action: Action,
}

impl Repair {
    fn to_json(&self) -> Value {
        let mut entry = json!({"code": self.code, "path": self.path});
        match &self.action {
            Action::CreateDir => {
                entry["action"] = json!("create_dir");
                if cfg!(unix) {
                    entry["mode"] = json!("0700");
                }
            }
            #[cfg(unix)]
            Action::Chmod { from, to } => {
                entry["action"] = json!("chmod");
                entry["from"] = json!(octal(*from));
                entry["to"] = json!(octal(*to));
            }
            Action::AddFrontmatter {
                title, original, ..
            } => {
                entry["action"] = json!("add_frontmatter");
                entry["title"] = json!(title);
                entry["status"] = json!("paused");
                entry["bytes_kept"] = json!(original.len());
            }
        }
        entry
    }

    /// One line saying what this repair will do, or did.
    fn describe(&self, done: bool) -> String {
        let path = &self.path;
        match &self.action {
            Action::CreateDir if done => format!("created {path}{CREATED_MODE}"),
            Action::CreateDir => format!("create {path}{CREATED_MODE}"),
            #[cfg(unix)]
            Action::Chmod { from, to } => {
                let was = if done { "was" } else { "now" };
                format!("set {path} to {} ({was} {})", octal(*to), octal(*from))
            }
            Action::AddFrontmatter { title, .. } => {
                let verb = if done { "added" } else { "add" };
                format!("{verb} frontmatter to {path} (title {title:?}, status: paused)")
            }
        }
    }
}

/// A finding at `path` that `--fix` leaves for an agent or a person, and why.
struct Skipped {
    path: String,
    finding: Diagnostic,
    why: &'static str,
}

/// What one look at the bundle found.
#[derive(Default)]
pub(crate) struct Scan {
    /// Findings the bundle loader does not report itself, for doctor's `diagnostics`.
    pub(crate) diagnostics: Vec<Diagnostic>,
    repairs: Vec<Repair>,
    skipped: Vec<Skipped>,
}

impl Scan {
    pub(crate) fn of(root: &Path) -> Self {
        let mut scan = Self::default();
        for rel in PRIVATE_DIRS {
            scan.private_dir(root, rel);
        }
        #[cfg(unix)]
        {
            scan.private_state(root);
            scan.sense_tokens(root);
        }
        scan.habits(root);
        scan
    }

    fn finding(&mut self, severity: Severity, code: &'static str, message: String, repair: String) {
        let finding = Diagnostic::new(severity, code, message, RepairActor::AgentRunnable, repair);
        self.diagnostics.push(finding);
    }

    fn private_dir(&mut self, root: &Path, rel: &'static str) {
        let path = under(root, rel);
        let meta = match fs::symlink_metadata(&path) {
            Ok(meta) => meta,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                self.finding(
                    Severity::Info,
                    STATE_DIR_MISSING,
                    format!(
                        "{rel} does not exist yet, so the first sense to save a file there creates it with default permissions"
                    ),
                    format!("Run `{TOOL_NAME} doctor --fix` to create it now{CREATED_MODE}."),
                );
                self.repairs.push(Repair {
                    code: STATE_DIR_MISSING,
                    path: rel.to_string(),
                    action: Action::CreateDir,
                });
                return;
            }
            Err(e) => {
                let finding = Diagnostic::new(
                    Severity::Warning,
                    STATE_DIR_UNREADABLE,
                    format!("{rel} cannot be checked: {e}"),
                    RepairActor::AgentRunnable,
                    format!(
                        "Check who owns state/ and its permissions, then run `{TOOL_NAME} doctor` again."
                    ),
                );
                self.diagnostics.push(finding.clone());
                self.skipped.push(Skipped {
                    path: rel.to_string(),
                    finding,
                    why: "`--fix` cannot see what is there, so it changes nothing",
                });
                return;
            }
        };
        if meta.is_dir() {
            #[cfg(unix)]
            if let Some(from) = loose(&meta) {
                self.finding(
                    Severity::Info,
                    STATE_DIR_PERMISSIONS_LOOSE,
                    format!(
                        "{rel} has mode {}, so other users on this machine can open the files senses save there",
                        octal(from)
                    ),
                    format!("Run `{TOOL_NAME} doctor --fix` to set it to 0700."),
                );
                self.repairs.push(Repair {
                    code: STATE_DIR_PERMISSIONS_LOOSE,
                    path: rel.to_string(),
                    action: Action::Chmod { from, to: DIR_MODE },
                });
            }
            return;
        }
        if meta.file_type().is_symlink() && path.is_dir() {
            // A link to a folder kept elsewhere is the owner's choice; `--fix` never follows it.
            return;
        }
        let finding = Diagnostic::new(
            Severity::Warning,
            STATE_DIR_NOT_A_DIRECTORY,
            format!("{rel} is not a folder, so senses cannot save files there"),
            RepairActor::AgentRunnable,
            format!(
                "Look at what {rel} holds and move it aside, then run `{TOOL_NAME} doctor --fix` to create the folder."
            ),
        );
        self.diagnostics.push(finding.clone());
        self.skipped.push(Skipped {
            path: rel.to_string(),
            finding,
            why: "something else is in the folder's place, and moving it could lose what it holds",
        });
    }

    /// The daemon closes these when it starts, so one that is open is an agent that hasn't started
    /// since, or a file this user can't change.
    #[cfg(unix)]
    fn private_state(&mut self, root: &Path) {
        let state = under(root, "state");
        for rel in ouro_arc::PRIVATE_STATE {
            let path = under(root, rel);
            if path.is_symlink() {
                self.linked_state(rel, &path);
                continue;
            }
            // Nobody else gets past a closed `state/`, and what is behind a linked one is left.
            if rel != "state" && open_to_others(&state).is_none() {
                continue;
            }
            let Some(from) = open_to_others(&path) else {
                continue;
            };
            let to = from & !OTHERS;
            self.finding(
                Severity::Warning,
                STATE_PERMISSIONS_LOOSE,
                format!(
                    "{rel} has mode {}, so other accounts on this machine may be able to read this agent's conversations or job output",
                    octal(from)
                ),
                format!("Run `{TOOL_NAME} doctor --fix` to set it to {}.", octal(to)),
            );
            self.repairs.push(Repair {
                code: STATE_PERMISSIONS_LOOSE,
                path: rel.to_string(),
                action: Action::Chmod { from, to },
            });
        }
    }

    /// Any of these may be a link to another disk. The daemon closes the folder `state/` leads to;
    /// one another entry leads to may be shared, so closing it is the owner's to do.
    #[cfg(unix)]
    fn linked_state(&mut self, rel: &str, path: &Path) {
        let Ok(target) = path.canonicalize() else {
            return;
        };
        let Some(from) = open_to_others(&target) else {
            return;
        };
        let to = octal(from & !OTHERS);
        let finding = Diagnostic::new(
            Severity::Warning,
            STATE_PERMISSIONS_LOOSE,
            format!(
                "{rel} links to {}, which has mode {}, so other accounts on this machine may be able to read this agent's conversations or job output",
                target.display(),
                octal(from)
            ),
            RepairActor::AgentRunnable,
            if rel == "state" {
                format!(
                    "Set the folder it links to, to mode {to}, or restart the daemon, which does."
                )
            } else {
                format!(
                    "Set what it links to, to mode {to}. If others need that place, link to one only this account can open."
                )
            },
        );
        self.diagnostics.push(finding.clone());
        self.skipped.push(Skipped {
            path: rel.into(),
            finding,
            why: "it is a link, and `--fix` leaves what it leads to as it is",
        });
    }

    #[cfg(unix)]
    fn sense_tokens(&mut self, root: &Path) {
        let dir = under(root, TOKENS_DIR);
        // No folder means no tokens yet; a link or a file there is not a folder to tighten.
        let Ok(meta) = fs::symlink_metadata(&dir) else {
            return;
        };
        if !meta.is_dir() {
            return;
        }
        if let Some(from) = loose(&meta) {
            self.finding(
                Severity::Warning,
                SENSE_TOKEN_PERMISSIONS_LOOSE,
                format!(
                    "{TOKENS_DIR} has mode {}, so other users on this machine can list the sense tokens in it",
                    octal(from)
                ),
                format!("Run `{TOOL_NAME} doctor --fix` to set it to 0700."),
            );
            self.repairs.push(Repair {
                code: SENSE_TOKEN_PERMISSIONS_LOOSE,
                path: TOKENS_DIR.to_string(),
                action: Action::Chmod { from, to: DIR_MODE },
            });
        }
        let Ok(entries) = fs::read_dir(&dir) else {
            return;
        };
        let mut tokens: Vec<(String, u32)> = entries
            .filter_map(Result::ok)
            .filter_map(|entry| {
                let name = entry.file_name().into_string().ok()?;
                // Only plain files are tokens: a mode change through a link would land elsewhere.
                let meta = fs::symlink_metadata(entry.path()).ok()?;
                let from = loose(&meta).filter(|_| meta.is_file())?;
                Some((name, from))
            })
            .collect();
        tokens.sort();
        for (name, from) in tokens {
            let rel = format!("{TOKENS_DIR}/{name}");
            self.finding(
                Severity::Warning,
                SENSE_TOKEN_PERMISSIONS_LOOSE,
                format!(
                    "{rel} has mode {}, so other users on this machine can read this sense token and act as the sense",
                    octal(from)
                ),
                format!("Run `{TOOL_NAME} doctor --fix` to set it to 0600."),
            );
            self.repairs.push(Repair {
                code: SENSE_TOKEN_PERMISSIONS_LOOSE,
                path: rel,
                action: Action::Chmod {
                    from,
                    to: TOKEN_MODE,
                },
            });
        }
    }

    /// The `habits/*.md` files the loader reads without frontmatter: the ones doctor reports as
    /// `habit_frontmatter_missing`, which the loader adds itself.
    fn habits(&mut self, root: &Path) {
        let Ok(entries) = fs::read_dir(root.join("habits")) else {
            return;
        };
        let mut files: Vec<(String, PathBuf, fs::FileType)> = entries
            .filter_map(Result::ok)
            .filter_map(|e| {
                Some((
                    e.file_name().into_string().ok()?,
                    e.path(),
                    e.file_type().ok()?,
                ))
            })
            .filter(|(name, _, kind)| !kind.is_dir() && name.ends_with(".md"))
            .collect();
        files.sort_by(|a, b| a.0.cmp(&b.0));
        for (name, path, kind) in files {
            self.habit(&name, &path, kind);
        }
    }

    fn habit(&mut self, name: &str, path: &Path, kind: fs::FileType) {
        // A file the loader cannot read stops the bundle from loading, and doctor says so.
        let Ok(original) = fs::read(path) else {
            return;
        };
        if loader_reads_frontmatter(&String::from_utf8_lossy(&original)) {
            return;
        }
        let rel = format!("habits/{name}");
        if kind.is_symlink() {
            return self.skip_habit(
                rel,
                "it is a link, and `--fix` edits only plain files inside habits/",
                format!(
                    "Add frontmatter to the file habits/{name} links to, or replace the link with that file."
                ),
            );
        }
        if is_operational_habit_file(name) {
            return self.skip_habit(
                rel,
                "it is notes, not a habit (the scheduler never runs it), so it needs no frontmatter",
                "Leave it as it is, or move it out of habits/ to clear this warning.".to_string(),
            );
        }
        // Pausing it would leave the agent with no heartbeat at all.
        if name == "heartbeat.md" {
            return self.skip_habit(
                rel,
                "the built-in heartbeat runs in its place",
                "To make it the agent's own, start habits/heartbeat.md with frontmatter that has title, cadence and status.".to_string(),
            );
        }
        let Ok(text) = std::str::from_utf8(&original) else {
            return self.skip_habit(
                rel,
                "it is not UTF-8 text, and UTF-8 frontmatter in front of it could garble it",
                format!("Save habits/{name} as UTF-8, then run `{TOOL_NAME} doctor --fix`."),
            );
        };
        let body = text.strip_prefix('\u{feff}').unwrap_or(text);
        let first = body.lines().find(|line| !line.trim().is_empty());
        if first.is_some_and(|line| line.trim() == "---") {
            return self.skip_habit(
                rel,
                "it starts with a `---` block the loader cannot read, and frontmatter in front of it would hide what that block meant",
                format!(
                    "Close or remove the `---` block at the top of habits/{name}, so the file starts with its frontmatter."
                ),
            );
        }
        if fs::symlink_metadata(path).is_ok_and(|meta| meta.permissions().readonly()) {
            return self.skip_habit(
                rel,
                "it is read-only, and `--fix` does not override that",
                format!(
                    "Make habits/{name} writable if it is meant to run, then run `{TOOL_NAME} doctor --fix`."
                ),
            );
        }
        let stem = name.strip_suffix(".md").unwrap_or(name);
        let (title, quoted) = first_heading(body)
            .and_then(|heading| quote(&heading).map(|q| (heading, Some(q))))
            .unwrap_or_else(|| (stem.to_string(), quote(stem)));
        let newline = match text.find('\n') {
            Some(end) if text[..end].ends_with('\r') => "\r\n",
            _ => "\n",
        };
        // The loader takes the title from the file name when there is no `title` line.
        let title_line = quoted
            .map(|q| format!("title: {q}{newline}"))
            .unwrap_or_default();
        let block = format!("---{newline}{title_line}status: paused{newline}---{newline}");
        let bom = text.len() - body.len();
        let bytes = [&original[..bom], block.as_bytes(), &original[bom..]].concat();
        self.repairs.push(Repair {
            code: HABIT_FRONTMATTER_MISSING,
            path: rel,
            action: Action::AddFrontmatter {
                file: name.to_string(),
                title,
                original,
                bytes,
            },
        });
    }

    fn skip_habit(&mut self, path: String, why: &'static str, repair: String) {
        let finding = Diagnostic::new(
            Severity::Warning,
            HABIT_FRONTMATTER_MISSING,
            format!("{path} has no frontmatter the bundle loader can read"),
            RepairActor::AgentRunnable,
            repair,
        );
        self.skipped.push(Skipped { path, finding, why });
    }

    fn still_needs(&self, path: &str) -> bool {
        self.repairs.iter().any(|r| r.path == path)
    }
}

/// Whether the bundle loader finds frontmatter in `text`: the rule of `split_frontmatter` in
/// `ouro-mind`'s `bundle.rs`, whose failures doctor reports as `habit_frontmatter_missing`.
fn loader_reads_frontmatter(text: &str) -> bool {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mut lines = text.split_inclusive('\n');
    lines.next().is_some_and(|first| first.trim_end() == "---")
        && lines.any(|line| line.trim_end() == "---")
}

/// The text of the first level-1 `#` heading outside fenced and indented code, with its spaces
/// collapsed and any closing `#`s dropped; `None` when there is none.
fn first_heading(markdown: &str) -> Option<String> {
    let mut fence: Option<(char, usize)> = None;
    for line in markdown.lines() {
        let text = line.trim_start_matches(' ');
        let indented = line.len() - text.len() > 3;
        let run = |mark: char| text.chars().take_while(|c| *c == mark).count();
        if let Some((mark, len)) = fence {
            if !indented && run(mark) >= len && text.trim_start_matches(mark).trim().is_empty() {
                fence = None;
            }
            continue;
        }
        if indented {
            continue;
        }
        if let Some(mark) = ['`', '~'].into_iter().find(|m| run(*m) >= 3) {
            fence = Some((mark, run(mark)));
            continue;
        }
        let Some(rest) = text.strip_prefix('#') else {
            continue;
        };
        if !rest.is_empty() && !rest.starts_with([' ', '\t']) {
            continue;
        }
        let mut words: Vec<&str> = rest.split_whitespace().collect();
        if words.last().is_some_and(|w| w.chars().all(|c| c == '#')) {
            words.pop();
        }
        if !words.is_empty() {
            return Some(words.join(" "));
        }
    }
    None
}

/// `title` as a quoted YAML scalar that the v1 and v2 frontmatter readers, which strip one pair
/// of quotes and read no escapes, return unchanged; `None` when no quoting does that.
fn quote(title: &str) -> Option<String> {
    if title.chars().any(char::is_control) {
        None
    } else if !title.contains('\'') {
        Some(format!("'{title}'"))
    } else if !title.contains(['"', '\\']) {
        Some(format!("\"{title}\""))
    } else {
        None
    }
}

/// The mode of `meta` when group or other users have any access to it.
#[cfg(unix)]
fn loose(meta: &fs::Metadata) -> Option<u32> {
    use std::os::unix::fs::PermissionsExt;
    let mode = meta.permissions().mode() & 0o7777;
    (mode & 0o077 != 0).then_some(mode)
}

#[cfg(unix)]
fn octal(mode: u32) -> String {
    format!("{mode:04o}")
}

fn under(root: &Path, rel: &str) -> PathBuf {
    rel.split('/')
        .fold(root.to_path_buf(), |path, part| path.join(part))
}

fn apply(root: &Path, repair: &Repair) -> io::Result<()> {
    let path = under(root, &repair.path);
    match &repair.action {
        Action::CreateDir => create_private_dir(&path),
        #[cfg(unix)]
        Action::Chmod { to, .. } => match set_mode(&path, *to) {
            // The files beside a database go when its last connection closes.
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            set => set,
        },
        Action::AddFrontmatter {
            original, bytes, ..
        } => replace_file(&path, original, bytes),
    }
}

fn create_private_dir(path: &Path) -> io::Result<()> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, DIR_MODE);
    builder.create(path)?;
    // The umask can take bits off the mode `create` asked for: setting it again makes it exact.
    #[cfg(unix)]
    set_mode(path, DIR_MODE)?;
    Ok(())
}

#[cfg(unix)]
fn set_mode(path: &Path, mode: u32) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    if fs::symlink_metadata(path)?.file_type().is_symlink() {
        return Err(io::Error::other(
            "it is now a link, and `--fix` does not follow links",
        ));
    }
    fs::set_permissions(path, fs::Permissions::from_mode(mode))
}

/// Writes `bytes` over the file at `path` if it still holds `original`, through a temporary file
/// beside it and a rename, so the file is never half-written, and with the original's permissions.
fn replace_file(path: &Path, original: &[u8], bytes: &[u8]) -> io::Result<()> {
    let meta = fs::symlink_metadata(path)?;
    if !meta.is_file() || fs::read(path)? != original {
        return Err(io::Error::other(
            "it changed while `--fix` ran, so nothing was written",
        ));
    }
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let temp = path.with_file_name(format!(".{name}.doctor-fix.tmp"));
    let written = write_then_rename(&temp, path, bytes, meta.permissions());
    if written.is_err() {
        // Best effort: the temporary file is ours, and the original is untouched either way.
        let _ = fs::remove_file(&temp);
    }
    written
}

fn write_then_rename(
    temp: &Path,
    path: &Path,
    bytes: &[u8],
    permissions: fs::Permissions,
) -> io::Result<()> {
    let mut file = fs::File::create(temp)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    drop(file);
    fs::set_permissions(temp, permissions)?;
    fs::rename(temp, path)
}

/// Adds the hygiene findings of `scan`, which the bundle loader does not report, and recounts
/// the report's summary. Returns how many repairs `--fix` would make.
pub(crate) fn extend_doctor(scan: &Scan, report: &mut Value) -> usize {
    add_findings(report, &scan.diagnostics);
    scan.repairs.len()
}

pub(crate) fn add_findings(report: &mut Value, findings: &[Diagnostic]) {
    let Some(obj) = report.as_object_mut() else {
        return;
    };
    let list = obj.entry("diagnostics").or_insert_with(|| json!([]));
    let Some(list) = list.as_array_mut() else {
        return;
    };
    list.extend(findings.iter().map(|d| json!(d)));
    let count = |severity: &str| list.iter().filter(|d| d["severity"] == severity).count();
    let counts = [
        ("error", count("error")),
        ("warning", count("warning")),
        ("info", count("info")),
    ];
    if let Some(summary) = obj
        .entry("summary")
        .or_insert_with(|| json!({}))
        .as_object_mut()
    {
        for (severity, n) in counts {
            summary.insert(severity.to_string(), json!(n));
        }
    }
}

fn why_left(actor: &str) -> &'static str {
    match actor {
        "human-required" => "human-required: only a person can make this repair",
        "human-choice" => "human-choice: this repair is a person's decision",
        _ => "this needs its own fix",
    }
}

/// Every warning and error in `report` that `--fix` leaves: the scan's own, path by path, each
/// other finding as doctor reported it, then each red line no finding said, with why `--fix` did
/// not repair it.
fn skipped_manual(scan: &Scan, report: &Value, lines: &[Line]) -> Vec<Value> {
    let mut out: Vec<Value> = scan
        .skipped
        .iter()
        .map(|s| {
            json!({
                "path": s.path,
                "code": s.finding.code,
                "severity": s.finding.severity,
                "actor": s.finding.actor,
                "message": s.finding.message,
                "repair": s.finding.repair,
                "why": s.why,
            })
        })
        .collect();
    let findings = report["diagnostics"]
        .as_array()
        .map_or(&[][..], Vec::as_slice);
    let sends_on_a_sense = findings
        .iter()
        .any(|d| d["code"] == "sense_sends_unconfirmed");
    for d in findings {
        // The per-plugin lines below say it, each with its own fix.
        if ouro_daemon::nerves::plugin_health::plugin_error(d)
            || (sends_on_a_sense && d["code"] == "outbound_send_unresolved")
        {
            continue;
        }
        let severity = d["severity"].as_str().unwrap_or_default();
        let code = d["code"].as_str().unwrap_or_default();
        if !matches!(severity, "warning" | "error") || HANDLED.contains(&code) {
            continue;
        }
        let actor = d["actor"].as_str().unwrap_or("agent-runnable");
        out.push(json!({
            "code": code,
            "severity": severity,
            "actor": actor,
            "message": d["message"],
            "repair": d["repair"],
            "why": why_left(actor),
        }));
    }
    // A sense's finding opens with the sense's name; its line has that as the area.
    let found = |l: &Line| {
        findings.iter().any(|d| {
            let message = d["message"].as_str().unwrap_or_default();
            message == l.says || message.strip_prefix(&format!("{}: ", l.area)) == Some(&l.says)
        })
    };
    for l in lines
        .iter()
        .filter(|l| !l.ok && (l.plugin_fault() || !found(l)))
    {
        let actor = l.actor.as_deref().unwrap_or("agent-runnable");
        out.push(json!({
            "code": if l.plugin_fault() { "plugin_not_loaded" } else { &l.area },
            "severity": "error",
            "actor": actor,
            "message": l.says,
            "repair": l.fix,
            "why": why_left(actor),
        }));
    }
    out
}

/// What to do after `doctor --fix`, from a fix that says to run it first: it just ran.
fn past_this_command(fix: &str) -> Option<&str> {
    fix.strip_prefix("run `ouro-v2 doctor --fix`, which ")?
        .split_once("; if it stays red, ")
        .map(|(_, rest)| rest)
}

/// The report's lines, kept in it as plain doctor does, with `ok` the same: no line is red.
fn judge(data: &mut Value) -> Vec<Line> {
    let lines = crate::doctor_report::lines(data);
    data["ok"] = json!(lines.iter().all(|l| l.ok));
    data["lines"] = Value::Array(lines.iter().map(Line::to_json).collect());
    lines
}

fn skipped_lines(skipped: &[Value]) -> Vec<String> {
    if skipped.is_empty() {
        return Vec::new();
    }
    let mut lines = vec![format!("left as it is ({}):", skipped.len())];
    for s in skipped {
        let why = s["why"].as_str().unwrap_or_default();
        let line = match s["path"].as_str() {
            Some(path) => format!("  {path}: {why}."),
            None => {
                let code = s["code"].as_str().unwrap_or_default();
                let message = s["message"].as_str().unwrap_or_default();
                format!("  {code}: {message} ({why}).")
            }
        };
        match s["repair"].as_str().filter(|r| !r.is_empty()) {
            Some(repair) => lines.push(format!("{line} Fix: {repair}")),
            None => lines.push(line),
        }
    }
    lines
}

fn text_of(v: &Value) -> &str {
    v.as_str().unwrap_or_default()
}

fn repairs_count(n: usize) -> String {
    if n == 1 {
        "1 repair".to_string()
    } else {
        format!("{n} repairs")
    }
}

/// `n` safe repairs, in words, for plain doctor's pointer to `--fix`.
pub(crate) fn safe_repairs(n: usize) -> String {
    if n == 1 {
        "1 safe repair".to_string()
    } else {
        format!("{n} safe repairs")
    }
}

fn left_note(skipped: &[Value]) -> String {
    match skipped.len() {
        0 => String::new(),
        1 => "; 1 finding left for you or a person".to_string(),
        n => format!("; {n} findings left for you or a person"),
    }
}

fn doctor_report(daemon: &Daemon, scan: &Scan, agent: &str, probe: bool) -> Value {
    crate::doctor_progress::scanned(&scan.diagnostics);
    let mut data = crate::doctor_report::report(daemon, agent, probe);
    add_findings(&mut data, &scan.diagnostics);
    data
}

fn outcome_for(agent: String, mut out: OutcomeBuilder, text: Vec<String>) -> ExecResult {
    out.target = Some(AxRef {
        kind: "bundle".into(),
        id: agent,
        name: None,
    });
    ExecResult::Outcome {
        outcome: Box::new(out),
        text: text.join("\n"),
    }
}

/// `ouro-v2 doctor --fix`, or with `dry_run` the plan for it, which writes nothing.
/// How long a restarted sense has to connect to the daemon again.
const RECONNECT: std::time::Duration = std::time::Duration::from_secs(20);

/// The repairs each sense gets, on this machine's running daemon ([`repairs`]).
fn repair_senses(daemon: &Daemon) -> Vec<Value> {
    let root = daemon.bundle().root();
    // Judging the senses opens the database.
    if let Some((_, false)) = crate::doctor_report::database_lock(root) {
        return Vec::new();
    }
    let Some((_, client)) = crate::live_client_for(root) else {
        return Vec::new();
    };
    let live = client.status().ok();
    repairs(
        &ouro_daemon::nerves::sense_checks::check_senses(daemon, live.as_ref()),
        |id, mended| {
            crate::doctor_progress::repaired(&receipts(mended, sense_receipt));
            let step = format!("what it can repair in its {id} sense");
            crate::doctor_progress::checking(&step, &Value::Null);
        },
        |id| client.ask_sense(id, "repair"),
        |id| ouro_daemon::heart::launchd::restart_sense(root, id),
        || crate::restart_cli::restart_and_wait(root),
        |id| wait_connected(root, id),
    )
}

/// One that has dropped off the daemon has its launchd job restarted (`restart`) and is given
/// time to reconnect (`back`). When it is the daemon that has no socket for them, the daemon is
/// restarted once for them all (`anew`), since restarting a sense changes nothing then. Each connected one is asked to put right its own wiring (`ask`,
/// `sense.repair`: a BlueBubbles webhook for iMessage). One that runs on another machine, or may,
/// is left alone. One receipt per sense that said or did something. `next` hears each sense before its
/// repair, with the receipts so far, because one slow sense can use up the doctor's time.
fn repairs(
    verdicts: &[ouro_daemon::nerves::sense_checks::SenseVerdict],
    next: impl Fn(&str, &[Value]),
    ask: impl Fn(&str) -> Result<Value, String>,
    restart: impl Fn(&str) -> Result<String, String>,
    anew: impl Fn() -> Result<String, String>,
    back: impl Fn(&str) -> bool,
) -> Vec<Value> {
    use ouro_daemon::nerves::sense_checks::codes;
    let receipt =
        |sense: &str, ok: bool, did: String| json!({"sense": sense, "ok": ok, "did": did});
    let mut out = Vec::new();
    let anew = std::cell::LazyCell::new(anew);
    for v in verdicts
        .iter()
        .filter(|v| v.runs_on.is_none() && !v.may_run_elsewhere)
    {
        next(&v.sense, &out);
        let code = v.problem.as_ref().map(|p| p.code);
        let restarted = match code {
            Some(codes::SENSE_DISCONNECTED) => Some(restart(&v.sense)),
            Some(codes::DAEMON_HAS_NO_SENSE_SOCKET) => Some(anew.clone()),
            _ => None,
        };
        if let Some(restarted) = restarted {
            out.push(match restarted {
                Ok(did) if back(&v.sense) => {
                    receipt(&v.sense, true, format!("{did}; it reconnected"))
                }
                Ok(did) => receipt(&v.sense, false, format!("{did}; it hasn't reconnected yet")),
                Err(why) => receipt(&v.sense, false, why),
            });
        } else if !matches!(code, Some(codes::SENSE_PAUSED | codes::DAEMON_NOT_RUNNING)) {
            match ask(&v.sense) {
                Ok(a) if a["ok"] == json!(true) => {
                    if let Some(did) = a["says"].as_str() {
                        out.push(receipt(&v.sense, true, did.into()));
                    }
                }
                Ok(a) => out.push(receipt(
                    &v.sense,
                    false,
                    format!(
                        "repair failed: {}",
                        a["error"].as_str().unwrap_or("no reason")
                    ),
                )),
                // A daemon older than `sense.repair`.
                Err(_) => {}
            }
        }
    }
    out
}

/// Whether `id` connects to the daemon within [`RECONNECT`].
fn wait_connected(root: &Path, id: &str) -> bool {
    let until = std::time::Instant::now() + RECONNECT;
    while std::time::Instant::now() < until {
        std::thread::sleep(std::time::Duration::from_millis(500));
        let Some((_, client)) = crate::live_client_for(root) else {
            continue;
        };
        let live = client.senses().unwrap_or_default();
        let up = live["senses"]
            .as_array()
            .into_iter()
            .flatten()
            .any(|s| s["id"].as_str() == Some(id) && s["connected"] == json!(true));
        if up {
            return true;
        }
    }
    false
}

pub(crate) fn run(daemon: &Daemon, agent: String, dry_run: bool, probe: bool) -> ExecResult {
    let root = daemon.bundle().root().to_path_buf();
    let scan = Scan::of(&root);
    if dry_run {
        return plan(daemon, agent, &scan);
    }
    crate::doctor_progress::scanned(&scan.diagnostics);
    crate::doctor_progress::checking("what it can repair in its senses", &Value::Null);
    let senses = repair_senses(daemon);
    // Said as soon as each is done: what comes next can run out of time.
    let mut mended = receipts(&senses, sense_receipt);
    crate::doctor_progress::repaired(&mended);
    crate::doctor_progress::checking("whether its sign-ins can be renewed", &Value::Null);
    let mut sign_ins = daemon.renew_sign_ins(true);
    mended.extend(receipts(&sign_ins, sign_in_receipt));
    crate::doctor_progress::repaired(&mended);
    crate::doctor_progress::checking("what else it can repair", &Value::Null);
    for renewed in sign_ins.iter_mut().filter(|s| s["ok"] == true) {
        let told = crate::ToldDaemon::tell(&root, text_of(&renewed["credential"]));
        if told.state == "needs-restart" {
            renewed["did"] = json!(format!("{}.{}", text_of(&renewed["did"]), told.said));
        }
    }
    // After the renewals, which may have just taken a good copy from the vault.
    sign_ins.extend(daemon.mend_vault_copies(true));
    let renewed = sign_ins.iter().filter(|s| s["ok"] == true).count();

    let mut applied: Vec<&Repair> = Vec::new();
    let mut failed: Vec<Value> = Vec::new();
    for repair in &scan.repairs {
        match apply(&root, repair) {
            Ok(()) => {
                applied.push(repair);
                mended.push(repair.describe(true));
                crate::doctor_progress::repaired(&mended);
                crate::doctor_progress::checking("what else it can repair", &Value::Null);
            }
            Err(e) => failed.push(failure(repair, &e.to_string())),
        }
    }
    let writes = applied.len() + renewed;

    // Check each repair against the disk and the loader, not against what was meant to happen.
    let after = Scan::of(&root);
    let reloaded = match Daemon::open(&root) {
        Ok(daemon) => daemon.with_desk(crate::user_home_dir()),
        Err(e) => {
            let out = crate::daemon_error_outcome(
                "doctor",
                &e,
                "agent-runnable",
                &format!("run `{TOOL_NAME} doctor --json` to see what stops the bundle loading"),
            );
            let text = format!("{TOOL_NAME}: the bundle no longer loads: {e}");
            return outcome_for(agent, out, vec![text]);
        }
    };
    let loads_paused = |file: &str| {
        reloaded.bundle().habits.iter().any(|h| {
            h.file == file && h.status.as_deref() == Some("paused") && !h.frontmatter.is_empty()
        })
    };
    applied.retain(|repair| {
        let held = match &repair.action {
            Action::AddFrontmatter { file, .. } => loads_paused(file),
            _ => !after.still_needs(&repair.path),
        };
        if !held {
            failed.push(failure(repair, "written, but doctor still finds it"));
        }
        held
    });

    let did: Vec<String> = applied
        .iter()
        .map(|r| r.describe(true))
        .chain(receipts(&senses, sense_receipt))
        .chain(receipts(&sign_ins, sign_in_receipt))
        .collect();
    crate::doctor_progress::repaired(&did);

    let mut data = doctor_report(&reloaded, &after, &agent, probe);
    let lines = judge(&mut data);
    let mut skipped = skipped_manual(&after, &data, &lines);
    for left in &mut skipped {
        if let Some(rest) = left["repair"].as_str().and_then(past_this_command) {
            left["repair"] = json!(rest);
        }
    }
    let ok = data["ok"] == json!(true);
    data["fix"] = json!({
        "dry_run": false,
        "did": did,
        "writes": writes,
        "applied": applied.iter().map(|r| r.to_json()).collect::<Vec<_>>(),
        "planned": [],
        "failed": failed,
        "skipped_manual": skipped,
        "senses": senses,
        "sign_ins": sign_ins,
    });

    let mut text = Vec::new();
    let mut out = if let Some(first) = failed.first() {
        let path = first["path"].as_str().unwrap_or_default().to_string();
        let mut out = OutcomeBuilder::failed(
            "doctor",
            AxErrorShape {
                code: "fix_failed".into(),
                exit: EXIT_ERROR,
                thing: path.clone(),
                problem: format!(
                    "{} of {} repairs did not take: {}",
                    failed.len(),
                    scan.repairs.len(),
                    first["error"].as_str().unwrap_or_default()
                ),
                fix: Some(format!(
                    "check who owns {path} and whether it can be written, then run `{TOOL_NAME} doctor --fix` again"
                )),
                actor: Some("agent-runnable".into()),
                valid: None,
                detail: Some(json!({"failed": failed})),
            },
        );
        out.postcondition = Postcondition {
            checked: true,
            holds: Some(false),
            how: "re-scanned each repaired path after writing it: these repairs did not take"
                .into(),
        };
        text.push(out.summary.clone());
        out
    } else {
        let made = applied.len() + renewed;
        let summary = if made == 0 {
            format!("nothing to fix{}", left_note(&skipped))
        } else {
            format!("made {}{}", repairs_count(made), left_note(&skipped))
        };
        let mut out = OutcomeBuilder::done("doctor", &summary);
        out.findings = !ok;
        out.postcondition = Postcondition {
            checked: true,
            holds: Some(true),
            how: if applied.is_empty() && renewed > 0 {
                "GitHub answered each renewed sign-in before it was kept".into()
            } else if applied.is_empty() {
                "scanned state/media, state/senses, state/sense-tokens and habits/: nothing needed a repair".into()
            } else {
                "re-scanned each repaired path after writing it and reloaded the bundle: none still needs its repair, and the loader reads each repaired habit as paused".into()
            },
        };
        text.push(summary);
        out
    };
    text.extend(applied.iter().map(|r| format!("  {}", r.describe(true))));
    text.extend(senses.iter().map(|s| {
        format!(
            "  sense {}: {}",
            s["sense"].as_str().unwrap_or_default(),
            s["did"].as_str().unwrap_or_default()
        )
    }));
    text.extend(sign_ins.iter().map(|s| format!("  {}", sign_in_receipt(s))));
    text.extend(skipped_lines(&skipped));
    out.next = if skipped.is_empty() {
        vec![next_step(
            format!("{TOOL_NAME} bundle inspect --json"),
            "inspect the bundle's lanes and files",
        )]
    } else {
        vec![next_step(
            format!("{TOOL_NAME} doctor --json"),
            "see each finding left, with who repairs it",
        )]
    };
    out.data = Some(data);
    outcome_for(agent, out, text)
}

/// The repairs among `made` that took, each as a line.
fn receipts(made: &[Value], line: fn(&Value) -> String) -> Vec<String> {
    let took = made.iter().filter(|m| m["ok"] == true);
    took.map(line).collect()
}

/// One of [`repair_senses`]'s receipts, as a line.
fn sense_receipt(mended: &Value) -> String {
    format!(
        "sense {}: {}",
        text_of(&mended["sense"]),
        text_of(&mended["did"])
    )
}

/// A receipt of [`Daemon::renew_sign_ins`] or [`Daemon::mend_vault_copies`], as a line.
fn sign_in_receipt(renewed: &Value) -> String {
    let name = text_of(&renewed["credential"]);
    format!("sign-in {name}: {}", text_of(&renewed["did"]))
}

fn failure(repair: &Repair, error: &str) -> Value {
    let mut entry = repair.to_json();
    entry["error"] = json!(error);
    entry
}

fn plan(daemon: &Daemon, agent: String, scan: &Scan) -> ExecResult {
    let mut data = doctor_report(daemon, scan, &agent, false);
    let lines = judge(&mut data);
    let skipped = skipped_manual(scan, &data, &lines);
    let ok = data["ok"] == json!(true);
    let planned: Vec<Value> = scan.repairs.iter().map(Repair::to_json).collect();
    let mut sign_ins = daemon.renew_sign_ins(false);
    sign_ins.extend(daemon.mend_vault_copies(false));
    data["fix"] = json!({
        "dry_run": true,
        "writes": 0,
        "applied": [],
        "planned": planned,
        "failed": [],
        "skipped_manual": skipped,
        "sign_ins": sign_ins,
    });
    let n = scan.repairs.len() + sign_ins.iter().filter(|s| s["ok"] == true).count();
    let left = left_note(&skipped);
    let (summary, head) = if n == 0 {
        (
            format!("dry run: nothing to fix{left}"),
            format!("nothing to fix (dry run){left}"),
        )
    } else {
        (
            format!("dry run: would make {}{left}", repairs_count(n)),
            format!(
                "would make {} (dry run: nothing was written){left}",
                repairs_count(n)
            ),
        )
    };
    let mut out = OutcomeBuilder::done("doctor", &summary);
    out.state = OutcomeState::Planned;
    out.findings = !ok;
    out.postcondition = Postcondition {
        checked: true,
        holds: Some(true),
        how: "dry run: planned each repair from a scan of state/ and habits/ and wrote nothing"
            .into(),
    };
    out.next = if n == 0 {
        vec![next_step(
            format!("{TOOL_NAME} doctor --json"),
            "see each finding, with who repairs it",
        )]
    } else {
        vec![NextStep {
            command: format!("{TOOL_NAME} doctor --fix --json"),
            why: format!(
                "make the {} listed in data.fix.planned and data.fix.sign_ins",
                repairs_count(n)
            ),
        }]
    };
    out.data = Some(data);
    let mut text = vec![head];
    text.extend(
        scan.repairs
            .iter()
            .map(|r| format!("  {}", r.describe(false))),
    );
    text.extend(sign_ins.iter().map(|s| format!("  {}", sign_in_receipt(s))));
    text.extend(skipped_lines(&skipped));
    outcome_for(agent, out, text)
}

#[cfg(test)]
mod tests {
    use super::{
        Scan, first_heading, loader_reads_frontmatter, past_this_command, quote, skipped_manual,
    };

    /// Plain doctor is red for a failed MCP server and for a sense's failed round trip, which no
    /// finding names; a sense's own finding is said once.
    #[test]
    fn a_red_line_that_no_finding_said_is_left_with_its_fix() {
        use serde_json::json;
        let ask_first = "run `ouro-v2 doctor --fix`, which asks the sense to repair its own wiring; if it stays red, check its service";
        let mut data = json!({
            "diagnostics": [{"code": "sense_paused", "severity": "warning", "actor": "human-choice",
                "message": "sms: paused, so what it starts itself waits", "repair": "resume it"},
                {"code": "sense_sends_unconfirmed", "severity": "warning", "message": "teams: one send has no receipt"},
                {"code": "outbound_send_unresolved", "severity": "warning", "message": "a send has no receipt"}],
            "senses": [
                {"sense": "sms", "ok": false, "says": "paused, so what it starts itself waits",
                    "code": "sense_paused", "fix": "resume it", "actor": "human-choice"},
                {"sense": "mail", "ok": false, "says": "its live round trip failed: refused",
                    "code": "sense_probe_failed", "fix": ask_first, "actor": "agent-runnable"},
            ],
            "mcp": {"servers": [{"name": "gh", "status": "failed", "error": "x"}]},
        });
        let lines = super::judge(&mut data);
        assert_eq!(data["ok"], false);
        let left = skipped_manual(&Scan::default(), &data, &lines);
        let codes: Vec<_> = left.iter().map(|l| l["code"].as_str().unwrap()).collect();
        assert_eq!(
            codes,
            ["sense_paused", "sense_sends_unconfirmed", "mail", "mcp"]
        );
        assert!(
            left[3]["repair"]
                .as_str()
                .unwrap()
                .contains("ouro-v2 restart")
        );
        assert_eq!(past_this_command(ask_first), Some("check its service"));
        assert_eq!(past_this_command("sign in"), None);
    }

    #[test]
    fn a_plugin_left_for_the_agent_has_one_explanation_and_repair() {
        let mut data = serde_json::json!({
            "checks": [{"check": "plugins_and_skills_valid", "ok": false}],
            "plugin_diagnostics": ["plugin `test`: invalid skill /x/SKILL.md: missing `name`"],
            "diagnostics": [{"severity": "error", "code": "plugin_not_loaded",
                "message": "plugin `test`: invalid skill /x/SKILL.md: missing `name`", "repair": "GENERIC"}],
        });
        let lines = super::judge(&mut data);
        let left = skipped_manual(&Scan::default(), &data, &lines);
        assert_eq!(left.len(), 1);
        assert_eq!(left[0]["code"], "plugin_not_loaded");
        let printed = super::skipped_lines(&left).join("\n");
        assert!(
            printed.contains("plugin `test` has an invalid skill: /x/SKILL.md: missing `name`")
                && printed.contains("restore its pinned copy"),
            "{printed}"
        );
        assert!(!printed.contains("GENERIC"));
    }

    /// A sense off the daemon is restarted; a connected one is asked to repair itself, and
    /// says what it did, says nothing, or fails; a paused one, one that moved to another machine, and an
    /// older daemon, are left be.
    #[test]
    fn each_sense_gets_its_repair_and_a_receipt() {
        use ouro_daemon::nerves::sense_checks::{Problem, SenseVerdict, codes};
        use serde_json::json;
        let v = |sense: &str, code: Option<&'static str>| SenseVerdict {
            sense: sense.into(),
            says: String::new(),
            problem: code.map(|code| Problem {
                code,
                fix: String::new(),
                actor: ouro_mind::RepairActor::AgentRunnable,
            }),
            activity: Default::default(),
            runs_on: None,
            may_run_elsewhere: false,
            unknown: false,
            pause_unread: false,
        };
        let moved = SenseVerdict {
            runs_on: Some("new-mac".into()),
            ..v("moved", Some(codes::SENSE_DISCONNECTED))
        };
        let verdicts = [
            v("imessage", None),
            v("teams", Some(codes::SENSE_DISCONNECTED)),
            v("voice", Some(codes::SENSE_DISCONNECTED)),
            v("a2a", Some(codes::SENSE_DISCONNECTED)),
            v("mail", Some(codes::SENSE_MESSAGE_UNANSWERED)),
            v("cli", None),
            v("old", None),
            v("quiet", Some(codes::SENSE_PAUSED)),
            moved,
            SenseVerdict {
                may_run_elsewhere: true,
                ..v("unsure", Some(codes::SENSE_DISCONNECTED))
            },
        ];
        let said = std::cell::RefCell::new(Vec::new());
        let got = super::repairs(
            &verdicts,
            |id, mended| said.borrow_mut().push((id.to_string(), mended.len())),
            |id| match id {
                "imessage" => Ok(json!({"ok": true, "says": "webhook registered again"})),
                "mail" => Ok(json!({"ok": false, "error": "401"})),
                "cli" => Ok(json!({"ok": true, "says": null})),
                "old" => Err("404".into()),
                other => panic!("{other} isn't asked"),
            },
            |id| match id {
                "a2a" => Err("no launchd job runs sense-a2a for this bundle".into()),
                _ => Ok(format!("restarted bot.ouro.sense-{id}")),
            },
            || panic!("the daemon has its socket"),
            |id| id == "teams",
        );
        assert_eq!(
            got,
            vec![
                json!({"sense": "imessage", "ok": true, "did": "webhook registered again"}),
                json!({"sense": "teams", "ok": true, "did": "restarted bot.ouro.sense-teams; it reconnected"}),
                json!({"sense": "voice", "ok": false, "did": "restarted bot.ouro.sense-voice; it hasn't reconnected yet"}),
                json!({"sense": "a2a", "ok": false, "did": "no launchd job runs sense-a2a for this bundle"}),
                json!({"sense": "mail", "ok": false, "did": "repair failed: 401"}),
            ]
        );
        // Before each one on this machine, with what the ones before it did.
        let said = said.into_inner();
        let said: Vec<_> = said.iter().map(|(id, n)| (id.as_str(), *n)).collect();
        assert_eq!(
            said,
            [
                ("imessage", 0),
                ("teams", 1),
                ("voice", 2),
                ("a2a", 3),
                ("mail", 4),
                ("cli", 5),
                ("old", 5),
                ("quiet", 5),
            ]
        );
    }

    #[test]
    fn a_daemon_with_no_sense_socket_is_restarted_once_for_all_its_senses() {
        use ouro_daemon::nerves::sense_checks::{Problem, SenseVerdict, codes};
        use serde_json::json;
        let verdicts = ["teams", "voice"].map(|sense| SenseVerdict {
            sense: sense.into(),
            says: String::new(),
            problem: Some(Problem {
                code: codes::DAEMON_HAS_NO_SENSE_SOCKET,
                fix: String::new(),
                actor: ouro_mind::RepairActor::AgentRunnable,
            }),
            activity: Default::default(),
            runs_on: None,
            may_run_elsewhere: false,
            unknown: false,
            pause_unread: false,
        });
        let restarts = std::cell::Cell::new(0);
        let fix = |result: Result<&str, &str>| {
            restarts.set(0);
            let got = super::repairs(
                &verdicts,
                |_, _| (),
                |id| panic!("{id} isn't asked"),
                |id| panic!("restarting sense-{id} can't help"),
                || {
                    restarts.set(restarts.get() + 1);
                    result.map(String::from).map_err(String::from)
                },
                |id| id == "teams",
            );
            assert_eq!(restarts.get(), 1);
            got
        };
        assert_eq!(
            fix(Ok("restarted the daemon")),
            vec![
                json!({"sense": "teams", "ok": true, "did": "restarted the daemon; it reconnected"}),
                json!({"sense": "voice", "ok": false, "did": "restarted the daemon; it hasn't reconnected yet"}),
            ]
        );
        assert!(
            fix(Err("no"))
                .iter()
                .all(|r| r["ok"] == false && r["did"] == "no")
        );
    }

    #[test]
    fn the_title_is_the_first_level_one_heading_outside_code() {
        let cases = [
            ("# Plain\n", Some("Plain")),
            ("#tag line\n## Second\n# Real one\n", Some("Real one")),
            ("~~~\n# in a tilde fence\n~~~\n# After\n", Some("After")),
            ("````\n```\n# still fenced\n````\n# Out\n", Some("Out")),
            (
                "    # indented code\n   # three spaces is a heading\n",
                Some("three spaces is a heading"),
            ),
            ("# #\n#\n# C# notes #\n", Some("C# notes")),
            ("```\n# never closed\n", None),
            ("No heading at all.\n", None),
        ];
        for (markdown, want) in cases {
            assert_eq!(first_heading(markdown).as_deref(), want, "{markdown:?}");
        }
    }

    #[test]
    fn titles_are_quoted_so_both_readers_return_them_unchanged() {
        assert_eq!(quote("Plain: yes").as_deref(), Some("'Plain: yes'"));
        assert_eq!(quote("It's").as_deref(), Some("\"It's\""));
        assert_eq!(quote("It's \"both\""), None);
        assert_eq!(quote("It's a back\\slash"), None);
        assert_eq!(quote("bell\u{7}"), None);
    }

    #[test]
    fn frontmatter_is_found_by_the_loader_rule() {
        assert!(loader_reads_frontmatter("---\n---\n"));
        assert!(loader_reads_frontmatter(
            "\u{feff}---\r\ntitle: x\r\n---\r\nbody"
        ));
        assert!(loader_reads_frontmatter("--- \ntitle: x\n---"));
        assert!(!loader_reads_frontmatter("---\ntitle: x\n"));
        assert!(!loader_reads_frontmatter("\n---\ntitle: x\n---\n"));
        assert!(!loader_reads_frontmatter(""));
    }
}
