//! A sense's place in its service's message stream, kept across restarts: written atomically,
//! and a corrupt file is an error, never a silent start from zero.

use serde::{Serialize, de::DeserializeOwned};
use std::io;
use std::marker::PhantomData;
use std::path::PathBuf;

pub struct OffsetFile<T> {
    path: PathBuf,
    place: PhantomData<T>,
}

impl<T: Serialize + DeserializeOwned> OffsetFile<T> {
    pub fn new(path: PathBuf) -> Self {
        Self {
            path,
            place: PhantomData,
        }
    }

    /// `None` before anything was saved.
    pub fn load(&self) -> io::Result<Option<T>> {
        let raw = match std::fs::read_to_string(&self.path) {
            Ok(s) => s,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
        };
        serde_json::from_str(&raw).map(Some).map_err(|e| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("corrupt offset file: {e}"),
            )
        })
    }

    pub fn save(&self, place: &T) -> io::Result<()> {
        if let Some(parent) = self.path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let body = serde_json::to_string(place).map_err(io::Error::other)?;
        let tmp = self.path.with_extension("tmp");
        std::fs::write(&tmp, format!("{body}\n"))?;
        std::fs::rename(&tmp, &self.path)
    }
}
