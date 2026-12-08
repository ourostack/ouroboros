//! Atomic durable Telegram `update_id` offset persistence. Fails loud on corrupt state
//! rather than silently resetting to 0 and replaying old updates.

use serde::{Deserialize, Serialize};
use std::io;
use std::path::PathBuf;

pub trait OffsetStore: Send + Sync {
    fn load(&self) -> io::Result<u64>;
    fn save(&self, next_update_id: u64) -> io::Result<()>;
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct OffsetFile {
    next_update_id: u64,
}

pub struct FileOffsetStore {
    path: PathBuf,
}

impl FileOffsetStore {
    pub fn new(path: PathBuf) -> Self {
        Self { path }
    }
}

impl OffsetStore for FileOffsetStore {
    fn load(&self) -> io::Result<u64> {
        let raw = match std::fs::read_to_string(&self.path) {
            Ok(s) => s,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(0),
            Err(e) => return Err(e),
        };
        let parsed: OffsetFile = serde_json::from_str(&raw).map_err(|e| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("corrupt telegram offset file: {e}"),
            )
        })?;
        Ok(parsed.next_update_id)
    }

    fn save(&self, next_update_id: u64) -> io::Result<()> {
        if let Some(parent) = self.path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)?;
        }
        let body =
            serde_json::to_string(&OffsetFile { next_update_id }).map_err(io::Error::other)?;
        let tmp = self.path.with_extension("tmp");
        std::fs::write(&tmp, format!("{body}\n"))?;
        std::fs::rename(&tmp, &self.path)?;
        Ok(())
    }
}
