//! What a note needs in the notes' repository, written there without starting git. On a busy machine
//! every start of a program can take many seconds (#6436), and a note needs up to five such objects.
//!
//! Each is a file as git itself writes one: named by the hash of what it is, and never changed.

use sha1::{Digest as _, Sha1};
use sha2::Sha256;
use std::io::Write as _;
use std::path::{Path, PathBuf};

pub(super) struct Objects {
    dir: PathBuf,
    sha256: bool,
}

impl Objects {
    /// Those of the bare repository `repo`.
    pub(super) fn of(repo: &Path) -> Result<Self, String> {
        let config = std::fs::read_to_string(repo.join("config"))
            .map_err(|e| format!("the notes' repository: {e}"))?;
        let sha256 = config.lines().any(|line| {
            line.split_once('=').is_some_and(|(name, value)| {
                name.trim().eq_ignore_ascii_case("objectformat")
                    && value.trim().eq_ignore_ascii_case("sha256")
            })
        });
        Ok(Self {
            dir: repo.join("objects"),
            sha256,
        })
    }

    pub(super) fn blob(&self, text: &str) -> Result<String, String> {
        self.put("blob", text.as_bytes())
    }

    /// A folder with at most one file, by its name and id.
    pub(super) fn tree(&self, file: Option<(&str, &str)>) -> Result<String, String> {
        let mut tree = Vec::new();
        if let Some((name, id)) = file {
            tree.extend_from_slice(format!("100644 {name}\0").as_bytes());
            for at in (0..id.len()).step_by(2) {
                let byte = id.get(at..at + 2);
                let byte = byte.and_then(|hex| u8::from_str_radix(hex, 16).ok());
                tree.push(byte.ok_or("not an object's id")?);
            }
        }
        self.put("tree", &tree)
    }

    /// A commit of `tree` without a parent, made at `at_s` seconds since 1970.
    pub(super) fn commit(
        &self,
        tree: &str,
        email: &str,
        at_s: u64,
        message: &str,
    ) -> Result<String, String> {
        let plain = |c: &char| !matches!(c, '<' | '>') && !c.is_control();
        let email: String = email.chars().filter(plain).collect();
        let by = format!("ouro <{}> {at_s} +0000", email.trim());
        let commit = format!("tree {tree}\nauthor {by}\ncommitter {by}\n\n{message}\n");
        self.put("commit", commit.as_bytes())
    }

    fn put(&self, kind: &str, body: &[u8]) -> Result<String, String> {
        let mut whole = format!("{kind} {}\0", body.len()).into_bytes();
        whole.extend_from_slice(body);
        let id = if self.sha256 {
            format!("{:x}", Sha256::digest(&whole))
        } else {
            format!("{:x}", Sha1::digest(&whole))
        };
        self.keep(&id, &whole)
            .map_err(|e| format!("a note's object: {e}"))?;
        Ok(id)
    }

    fn keep(&self, id: &str, whole: &[u8]) -> std::io::Result<()> {
        let (folder, name) = id.split_at(2);
        let folder = self.dir.join(folder);
        let file = folder.join(name);
        if date_as_new(&file).is_ok() {
            return Ok(());
        }
        match std::fs::create_dir(&folder) {
            Err(e) if e.kind() != std::io::ErrorKind::AlreadyExists => return Err(e),
            _ => {}
        }
        // Git takes away a file with such a name that was left behind.
        let mut new = tempfile::Builder::new()
            .prefix("tmp_obj_")
            .tempfile_in(&self.dir)?;
        new.write_all(&miniz_oxide::deflate::compress_to_vec_zlib(whole, 1))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let read_only = std::fs::Permissions::from_mode(0o444);
            new.as_file().set_permissions(read_only)?;
        }
        // Else a power cut can leave an empty file by this name, which would stay.
        new.as_file().sync_all()?;
        match new.persist(&file) {
            // Another wrote the same, and Windows doesn't replace a file that is open.
            Err(_) if file.is_file() => Ok(()),
            kept => kept.map(|_| ()).map_err(|e| e.error),
        }
    }
}

/// Dates `file` as just written, as git does, so that no tidy-up takes it for an old one. An error
/// when it isn't there.
fn date_as_new(file: &Path) -> std::io::Result<()> {
    let mut options = std::fs::OpenOptions::new();
    #[cfg(not(windows))]
    options.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        // No more than its date asks for, which neither its being read-only, as git leaves those it
        // brings, nor another that has it open stands in the way of.
        const FILE_WRITE_ATTRIBUTES: u32 = 0x100;
        options.access_mode(FILE_WRITE_ATTRIBUTES);
    }
    let file = options.open(file)?;
    file.set_modified(std::time::SystemTime::now())
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use std::process::{Command, Stdio};

    /// What git says to `args` in `repo`, given `input`.
    fn said(repo: &Path, args: &[&str], input: &str) -> String {
        let mut git = Command::new("git")
            .arg("--git-dir")
            .arg(repo)
            .args(["-c", "user.name=ouro", "-c", "user.email=twin@work"])
            .args(args)
            .env("GIT_AUTHOR_DATE", "1700000000 +0000")
            .env("GIT_COMMITTER_DATE", "1700000000 +0000")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut stdin = git.stdin.take().unwrap();
        stdin.write_all(input.as_bytes()).unwrap();
        drop(stdin);
        let out = git.wait_with_output().unwrap();
        assert!(out.status.success(), "{args:?}");
        String::from_utf8(out.stdout).unwrap().trim().to_string()
    }

    #[test]
    fn they_are_the_ones_git_would_have_written() {
        for format in ["sha1", "sha256"] {
            let dir = tempfile::tempdir().unwrap();
            let repo = dir.path().join("notes.git");
            let init = format!("--object-format={format}");
            said(&repo, &["init", "-q", "--bare", &init], "");
            let objects = Objects::of(&repo).unwrap();
            let text = "said in a chat, é".repeat(5_000);
            let blob = objects.blob(&text).unwrap();
            let tree = objects.tree(Some(("words", &blob))).unwrap();
            let commit = objects
                .commit(&tree, "<twin@work>\n", 1_700_000_000, "words")
                .unwrap();
            let empty = objects.tree(None).unwrap();
            said(&repo, &["fsck", "--strict", "--no-dangling"], "");
            assert_eq!(said(&repo, &["cat-file", "blob", &blob], ""), text);
            // Git's own, where it can't find these.
            let other = dir.path().join("other.git");
            said(&other, &["init", "-q", "--bare", &init], "");
            let wrote = |args: &[&str], input: &str| said(&other, args, input);
            assert_eq!(wrote(&["hash-object", "-w", "--stdin"], &text), blob);
            let entry = format!("100644 blob {blob}\twords\n");
            assert_eq!(wrote(&["mktree"], &entry), tree);
            assert_eq!(wrote(&["mktree"], ""), empty);
            assert_eq!(wrote(&["commit-tree", &tree, "-m", "words"], ""), commit);

            // One that git has packed away is written again, and once more it is there already.
            said(&repo, &["update-ref", "refs/ouro/x", &commit], "");
            said(&repo, &["gc", "-q", "--prune=now"], "");
            for _ in 0..2 {
                assert_eq!(objects.blob(&text).unwrap(), blob);
            }
            said(&repo, &["fsck", "--strict", "--no-dangling"], "");
        }
    }

    #[test]
    fn none_is_written_where_there_is_no_repository() {
        let dir = tempfile::tempdir().unwrap();
        assert!(Objects::of(&dir.path().join("gone.git")).is_err());
        std::fs::write(dir.path().join("config"), "").unwrap();
        assert!(Objects::of(dir.path()).unwrap().tree(None).is_err());
    }
}
