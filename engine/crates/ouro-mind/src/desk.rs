//! `desk/_record/` reader and append-only writer for `diary/` and `notes/`.

use crate::fsutil::{join_rel, list_files_recursive, read_text};
use std::fs::{self, OpenOptions};
use std::io::{self, Seek, Write};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeskKind {
    Diary,
    Notes,
}

impl DeskKind {
    fn dir(self) -> &'static str {
        match self {
            Self::Diary => "diary",
            Self::Notes => "notes",
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum DeskError {
    #[error("invalid desk record name `{0}`: use one plain file name without separators")]
    InvalidName(String),
    #[error("desk record io error at `{}`: {source}", path.display())]
    Io {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeskEntry {
    /// `/`-joined path relative to the kind's directory.
    pub name: String,
    pub path: PathBuf,
    pub content: String,
}

#[derive(Debug, Clone)]
pub struct DeskRecord {
    root: PathBuf,
}

impl DeskRecord {
    pub fn new(bundle_root: &Path) -> Self {
        Self {
            root: bundle_root.join("desk").join("_record"),
        }
    }

    fn kind_dir(&self, kind: DeskKind) -> PathBuf {
        self.root.join(kind.dir())
    }

    /// Entries sorted by name; a missing directory reads as empty.
    pub fn entries(&self, kind: DeskKind) -> Result<Vec<DeskEntry>, DeskError> {
        let dir = self.kind_dir(kind);
        let io_err = |path: &Path| {
            let path = path.to_path_buf();
            move |source| DeskError::Io { path, source }
        };
        list_files_recursive(&dir)
            .map_err(io_err(&dir))?
            .into_iter()
            .map(|name| {
                let path = join_rel(&dir, &name);
                let content = read_text(&path).map_err(io_err(&path))?;
                Ok(DeskEntry {
                    name,
                    path,
                    content,
                })
            })
            .collect()
    }

    /// Appends `text` (newline-terminated) to the named file, creating it if needed.
    /// A name without an extension gets `.md`. Existing content is never rewritten.
    pub fn append(&self, kind: DeskKind, name: &str, text: &str) -> Result<PathBuf, DeskError> {
        self.append_located(kind, name, text)
            .map(|(path, _, _)| path)
    }

    /// The starting byte and exact bytes written identify this append even when another
    /// writer appends the same words. The open handle's position belongs to this write.
    pub fn append_located(
        &self,
        kind: DeskKind,
        name: &str,
        text: &str,
    ) -> Result<(PathBuf, u64, String), DeskError> {
        let plain =
            !name.is_empty() && !name.starts_with('.') && !name.contains(['/', '\\', ':', '\0']);
        if !plain {
            return Err(DeskError::InvalidName(name.to_string()));
        }
        let file = if name.contains('.') {
            name.to_string()
        } else {
            format!("{name}.md")
        };
        let dir = self.kind_dir(kind);
        let path = dir.join(file);
        let io_err = |source| DeskError::Io {
            path: path.clone(),
            source,
        };
        fs::create_dir_all(&dir).map_err(io_err)?;
        let mut f = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .map_err(io_err)?;
        let mut data = text.to_string();
        if !data.ends_with('\n') {
            data.push('\n');
        }
        f.write_all(data.as_bytes()).map_err(io_err)?;
        let end = f.stream_position().map_err(io_err)?;
        f.sync_all().map_err(io_err)?;
        let start = end
            .checked_sub(data.len() as u64)
            .ok_or_else(|| io_err(io::Error::other("cannot locate the appended text")))?;
        Ok((path, start, data))
    }
}
