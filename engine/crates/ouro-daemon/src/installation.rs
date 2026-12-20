//! An update changes the file at the daemon's launch path, not the running image. Read its
//! build record as data; never execute a replacement to learn what it contains.
use ouro_core::build;
use serde_json::{Value, json};
use std::fs::File;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

static RUNNING: OnceLock<Record> = OnceLock::new();

#[derive(Default)]
pub struct Record {
    pub commit: String,
    pub main: Option<String>,
    pub on_main: Option<bool>,
    pub dirty: Option<bool>,
    pub tag: Option<String>,
    base: Option<String>,
    history: Vec<String>,
    missing: Vec<String>,
}

impl Record {
    fn parse(record: &[u8]) -> Option<Self> {
        let body = record
            .strip_prefix(b"\x1eouro-v2-build:")?
            .strip_suffix(b"\x1e")?;
        let [commit, main, on_main, dirty, tag, base, history, missing]: [&str; 8] =
            std::str::from_utf8(body)
                .ok()?
                .split('|')
                .collect::<Vec<_>>()
                .try_into()
                .ok()?;
        if !commit.is_empty()
            && !(matches!(commit.len(), 40 | 64) && commit.bytes().all(|b| b.is_ascii_hexdigit()))
        {
            return None;
        }
        let optional = |s: &str| (!s.is_empty()).then(|| s.to_owned());
        let commits = |s: &str| s.split(',').filter_map(optional).collect::<Vec<_>>();
        Some(Self {
            commit: commit.into(),
            main: optional(main),
            on_main: on_main.parse().ok(),
            dirty: dirty.parse().ok(),
            tag: optional(tag),
            base: optional(base),
            history: commits(history),
            missing: commits(missing),
        })
    }

    pub fn read(path: &Path) -> Option<Self> {
        let file = File::open(path).ok()?;
        if !file.metadata().ok()?.is_file() {
            return None;
        }
        let mut reader = BufReader::new(file.take(128 * 1024 * 1024));
        let mut record = vec![0x1e];
        while reader.read_until(0x1e, &mut record).ok()? > 0 {
            if let Some(build) = Self::parse(&record) {
                return Some(build);
            }
            record.truncate(1);
        }
        None
    }

    pub fn info(&self) -> Value {
        json!({"commit": self.commit, "main": self.main, "on_main": self.on_main,
               "dirty": self.dirty, "version": self.tag})
    }
}

pub fn record(stamp: &'static str) {
    RUNNING.get_or_init(|| Record::parse(stamp.as_bytes()).unwrap_or_default());
}

pub fn current() -> Value {
    let mut info = RUNNING.get().map(Record::info).unwrap_or_else(|| json!({}));
    info["name"] = json!(crate::ENGINE_NAME);
    info["commit"] = json!(build::commit());
    info["version"] = json!(build::VERSION);
    info
}

pub(crate) struct Installation {
    path: PathBuf,
    #[cfg(unix)]
    started: std::fs::Metadata,
}

impl Installation {
    pub(crate) fn capture() -> Option<Self> {
        let path = std::env::current_exe().ok()?;
        Some(Self {
            #[cfg(unix)]
            started: path.metadata().ok()?,
            path,
        })
    }

    pub(crate) fn add_status(&self, data: &mut Value) {
        let Some(running) = RUNNING.get() else { return };
        self.observe(running, data);
    }

    fn observe(&self, running: &Record, data: &mut Value) {
        data["missing_commits"] = json!(running.missing);
        let Ok(now) = self.path.symlink_metadata() else {
            data["installed_build_unknown"] = json!(true);
            return;
        };
        if !now.is_file() {
            data["installed_build_unknown"] = json!(true);
            return;
        }
        // ZIPs preserve fixed timestamps. Only skip reading the record when we can
        // compare file identity too; matching length and mtime alone proves nothing.
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            if self.started.ino() == now.ino()
                && self.started.dev() == now.dev()
                && self.started.len() == now.len()
                && self.started.modified().ok() == now.modified().ok()
            {
                data["installed_engine"] = data["engine"].clone();
                return;
            }
        }
        if let Some(installed) = Record::read(&self.path) {
            data["installed_engine"] = installed.info();
            if running.history.contains(&installed.commit) {
                data["installed_commit_in_daemon"] = json!(true);
            }
            let anchor = if running.on_main == Some(false)
                && installed.on_main == Some(true)
                && !installed.history.contains(&running.commit)
                && running
                    .main
                    .as_ref()
                    .is_some_and(|m| installed.history.contains(m))
            {
                running.base.as_deref()
            } else {
                Some(running.commit.as_str())
            };
            if let Some(n) = installed
                .history
                .iter()
                .position(|sha| Some(sha.as_str()) == anchor)
                && n != 0
            {
                data["missing_commits"] = json!(&installed.history[..n]);
            }
        } else {
            data["installed_build_unknown"] = json!(true);
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn equal_size_and_timestamp_do_not_hide_a_replacement_or_missing_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("engine");
        let stage = dir.path().join("replacement");
        let stamp = |sha: &str| {
            format!("\x1eouro-v2-build:{sha}|{sha}|true|false|v2-alpha.20|{sha}|{sha}|\x1e")
        };
        let old = stamp(&"a".repeat(40));
        let new = stamp(&"b".repeat(40));
        fs::write(&path, &old).unwrap();
        let modified = path.metadata().unwrap().modified().unwrap();
        let launch = Installation {
            path: path.clone(),
            #[cfg(unix)]
            started: path.metadata().unwrap(),
        };
        fs::write(&stage, &new).unwrap();
        File::options()
            .write(true)
            .open(&stage)
            .unwrap()
            .set_modified(modified)
            .unwrap();
        fs::remove_file(&path).unwrap();
        fs::rename(&stage, &path).unwrap();
        let running = Record::parse(old.as_bytes()).unwrap();
        let mut status = json!({"engine": running.info()});
        launch.observe(&running, &mut status);
        assert_eq!(status["installed_engine"]["commit"], "b".repeat(40));
        fs::remove_file(&path).unwrap();
        let mut status = json!({"engine": running.info()});
        launch.observe(&running, &mut status);
        assert_eq!(status["installed_build_unknown"], true);
        assert!(status["installed_engine"].is_null());
    }
}
