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
        Self::parse_named(record, b"\x1eouro-v2-build:")
    }

    fn parse_named(record: &[u8], prefix: &[u8]) -> Option<Self> {
        let body = record.strip_prefix(prefix)?.strip_suffix(b"\x1e")?;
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
        Self::read_binary(path, "ouro-v2")
    }

    pub fn read_binary(path: &Path, name: &str) -> Option<Self> {
        let prefix = if name == "ouro-v2" {
            "\x1eouro-v2-build:".to_owned()
        } else {
            format!("\x1eouro-v2-build:{name}:")
        };
        find_in(path, |record| Self::parse_named(record, prefix.as_bytes()))
    }

    pub fn info(&self) -> Value {
        json!({"commit": self.commit, "main": self.main, "on_main": self.on_main,
               "dirty": self.dirty, "version": self.tag})
    }
}

/// The first record in the binary at `path` that `read` knows.
fn find_in<T>(path: &Path, read: impl Fn(&[u8]) -> Option<T>) -> Option<T> {
    let file = File::open(path).ok()?;
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    // unseen: a program's own bytes, searched for the source it was built from
    let mut reader = BufReader::new(file.take(128 * 1024 * 1024));
    let mut record = vec![0x1e];
    while reader.read_until(0x1e, &mut record).ok()? > 0 {
        if let Some(found) = read(&record) {
            return Some(found);
        }
        // unseen: empties the buffer for the next record
        record.truncate(1);
    }
    None
}

/// Which source the sense binary `name` at `path` was built from (`ouro_core::build::code`), read
/// without running it. `None` when it doesn't say.
pub fn sense_code(path: &Path, name: &str) -> Option<String> {
    let prefix = format!("\x1eouro-v2-code:{name}:");
    let code = |record: &[u8]| {
        let code = record
            .strip_prefix(prefix.as_bytes())?
            .strip_suffix(b"\x1e")?;
        let known = !code.is_empty() && code.iter().all(u8::is_ascii_hexdigit);
        known.then(|| String::from_utf8_lossy(code).into_owned())
    };
    find_in(path, code)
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

/// Whether this daemon, and so the shell it runs, can read what Full Disk Access guards.
/// `lost` when it once could and no longer can; `None` when it never could. macOS asks nobody
/// about this permission, so trying it is silent.
pub(crate) fn full_disk_access(home: &Path, bundle: &Path) -> Option<&'static str> {
    let had = bundle.join("state/full-disk-access");
    match File::open(home.join("Library/Messages/chat.db")) {
        Ok(_) => {
            if !had.exists() {
                let _ = std::fs::write(&had, "");
            }
            Some("granted")
        }
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied && had.exists() => Some("lost"),
        Err(_) => None,
    }
}

/// In every text about an access that can't be given from here.
pub const NO_KVM: &str = "No KVM for this Mac is set up here";

/// How the agent reading this gives a program an access macOS keeps a `list` for: `change` is
/// what to do in it, `kvm` the name Housesitter keeps a KVM for this Mac under.
pub fn give_access(list: &str, change: &str, kvm: Option<&str>) -> String {
    let list = format!("System Settings > Privacy & Security > {list}");
    match kvm {
        Some(mac) => format!(
            "Give it yourself through this Mac's KVM: `housesitter want-desktop {mac} --minutes 10 --why \"<who asked, and for what>\"` unlocks the screen, and `housesitter screenshot`, `click`, `type` and `key` work it. In {list}, {change}. If macOS asks for the Mac's password, the sitter types its own sealed copy (`sitter_type_secret`, name `mac`); only if it has none does the person enter the password."
        ),
        None => format!(
            "It is given in {list}: {change}. {NO_KVM}, so Housesitter can't do that; if you have another tool that controls this Mac's screen, do it with that."
        ),
    }
}

pub(crate) struct Installation {
    path: PathBuf,
    #[cfg(unix)]
    started: std::fs::Metadata,
    #[cfg(unix)]
    senses: std::sync::Mutex<std::collections::BTreeMap<&'static str, (std::fs::Metadata, Value)>>,
}

// Archives preserve fixed timestamps. Matching length and mtime alone proves nothing.
#[cfg(unix)]
fn unchanged(a: &std::fs::Metadata, b: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    a.ino() == b.ino()
        && a.dev() == b.dev()
        && a.len() == b.len()
        && a.ctime() == b.ctime()
        && a.ctime_nsec() == b.ctime_nsec()
        && a.modified().ok() == b.modified().ok()
}

impl Installation {
    pub(crate) fn capture() -> Option<Self> {
        let path = std::env::current_exe().ok()?;
        Some(Self {
            #[cfg(unix)]
            started: path.metadata().ok()?,
            #[cfg(unix)]
            senses: Default::default(),
            path,
        })
    }

    pub(crate) fn add_status(&self, data: &mut Value) {
        let Some(running) = RUNNING.get() else { return };
        self.observe(running, data);
    }

    fn observe_senses(&self, running: &Record, data: &mut Value) {
        let mut installed = json!({});
        for name in build::release_binaries().filter(|b| b.starts_with("sense-")) {
            let path = self
                .path
                .with_file_name(format!("{name}{}", std::env::consts::EXE_SUFFIX));
            let meta = match path.symlink_metadata() {
                Ok(meta) if meta.is_file() => meta,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    if data["senses"]["senses"].as_array().is_some_and(|senses| {
                        senses.iter().any(|s| {
                            s["enabled"] == true && s["id"].as_str() == name.strip_prefix("sense-")
                        })
                    }) {
                        installed[name] = json!({"problem": "missing"});
                    }
                    continue;
                }
                _ => {
                    installed[name] = json!({"problem": "unverified"});
                    continue;
                }
            };
            // Status is polled frequently. Don't rescan unchanged executables on every request.
            #[cfg(unix)]
            let mut cache = self.senses.lock().unwrap_or_else(|e| e.into_inner());
            #[cfg(unix)]
            if let Some((prior, info)) = cache.get(name)
                && unchanged(prior, &meta)
            {
                installed[name] = info.clone();
                continue;
            }
            #[cfg(not(unix))]
            let _ = meta;
            let info = match Record::read_binary(&path, name) {
                Some(record) if !record.commit.is_empty() => json!({
                    "commit": record.commit,
                    "version": record.tag,
                    "code": sense_code(&path, name),
                    "older": record.commit != running.commit && running.history.contains(&record.commit),
                }),
                _ => json!({"problem": "unverified"}),
            };
            #[cfg(unix)]
            cache.insert(name, (meta, info.clone()));
            installed[name] = info;
        }
        data["installed_senses"] = installed;
    }

    fn observe(&self, running: &Record, data: &mut Value) {
        self.observe_senses(running, data);
        data["missing_commits"] = json!(running.missing);
        let Ok(now) = self.path.symlink_metadata() else {
            data["installed_build_unknown"] = json!(true);
            return;
        };
        if !now.is_file() {
            data["installed_build_unknown"] = json!(true);
            return;
        }
        #[cfg(unix)]
        if unchanged(&self.started, &now) {
            data["installed_engine"] = data["engine"].clone();
            return;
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

    #[cfg(unix)]
    #[test]
    fn full_disk_access_is_lost_only_after_this_daemon_had_it() {
        use std::os::unix::fs::PermissionsExt;
        let (home, bundle) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        fs::create_dir(bundle.path().join("state")).unwrap();
        let access = || full_disk_access(home.path(), bundle.path());
        assert_eq!(access(), None, "no Messages here");
        let db = home.path().join("Library/Messages/chat.db");
        fs::create_dir_all(db.parent().unwrap()).unwrap();
        fs::write(&db, "").unwrap();
        let allow = |mode| fs::set_permissions(&db, fs::Permissions::from_mode(mode)).unwrap();
        allow(0o000);
        assert_eq!(access(), None, "never granted");
        allow(0o600);
        assert_eq!(access(), Some("granted"));
        allow(0o000);
        assert_eq!(access(), Some("lost"));
        allow(0o600);
        assert_eq!(access(), Some("granted"), "granted again");
    }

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
            #[cfg(unix)]
            senses: Default::default(),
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
