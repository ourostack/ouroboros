//! `ouro`, the name people type for this program.
//!
//! The program's file stays `ouro-v2`, and `ouro` is a small script that starts it. It can't be a
//! link, or the file itself: every Node `ouro` already installed writes its own script over
//! `~/.local/bin/ouro`, through a link too, and every `npx ouro.bot` deletes it. One old command
//! would take the program away from each running agent. Of a script only the name is lost, and
//! [`settle`] puts it back.
//!
//! Node's script in `~/.ouro-cli/bin` comes first on PATH, so the name is taken there as well, and
//! Node's own is kept beside it as `ouro-v1`. An agent still on v1 needs the Node program, so while
//! one is here Node has the name.

use crate::{ouro_update, previous, updater};
use ouro_core::{OsRng, random_hex};
use ouro_daemon::installation::Record;
use std::io::IsTerminal;
use std::path::{Path, PathBuf};

/// In every script that starts this program as `ouro`. Node's installers look for it too:
/// `NATIVE_OURO_MARK` in src/heart/versioning/ouro-path-installer.ts and packages/ouro.bot/index.js.
const MARK: &str = "bot.ouro.name";
/// In every build that is called `ouro`. Going back to one without it gives Node its name back.
static TAKES: &[u8] = b"\x1eouro-v2-takes-the-name\x1e";
/// What the script sets, so that the program knows it was called `ouro`.
const CALLED_AS: &str = "OURO_CALLED_AS";
const NAME: &str = if cfg!(windows) { "ouro.cmd" } else { "ouro" };
const SAID: &str = ".ouro-cli/said-the-new-name";

/// The commands that see to the name first. They change what is installed or runs here anyway.
const SETTLES: [&str; 5] = ["update", "up", "restart", "hatch", "clone"];

fn script(program: &Path) -> String {
    if cfg!(windows) {
        // Leaving the batch file before the program runs spares a person Command Prompt's
        // "Terminate batch job?" after Ctrl-C.
        return format!(
            "@rem Starts the Ouroboros program beside it. ouro-v2 writes this file ({MARK}).\r\n\
             @set \"{CALLED_AS}=ouro\"\r\n\
             @goto #_undefined_# 2>NUL || \"%~dp0ouro-v2.exe\" %*\r\n"
        );
    }
    let program = ouro_core::ouro_cli::posix_word(&program.to_string_lossy());
    format!(
        "#!/bin/sh\n\
         # Starts the Ouroboros program. ouro-v2 writes this file ({MARK}).\n\
         program={program}\n\
         if [ ! -x \"$program\" ]; then\n  \
           echo \"ouro: $program is missing. To install it again: https://github.com/ourostack/ouroboros/blob/main/engine/README.md#install-a-release\" >&2\n  \
           exit 127\n\
         fi\n\
         {CALLED_AS}=ouro\n\
         export {CALLED_AS}\n\
         exec \"$program\" \"$@\"\n"
    )
}

/// Whose `ouro` is at a path.
#[derive(Debug, PartialEq)]
enum Whose {
    Nobody,
    /// The script here, with what it says.
    Ours(String),
    Node,
    /// A Rust program installed under that name, which [`updater`] keeps.
    Program,
    Other,
}

fn whose(path: &Path) -> Whose {
    let Ok(meta) = path.symlink_metadata() else {
        return Whose::Nobody;
    };
    if let Ok(to) = std::fs::read_link(path)
        && !path.exists()
    {
        // A link whose end is gone starts nothing.
        let to = to.to_string_lossy().into_owned();
        return if to.contains(".ouro-cli") || to.contains("ouro.bot") {
            Whose::Node
        } else {
            Whose::Other
        };
    }
    let real = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    // No script is this long, and the program is 38 MB.
    let small = std::fs::metadata(&real).is_ok_and(|m| m.is_file() && m.len() < 64 * 1024);
    if !small {
        return match Record::read(&real) {
            Some(_) => Whose::Program,
            None => Whose::Other,
        };
    }
    let text = std::fs::read(&real).unwrap_or_default();
    let text = String::from_utf8_lossy(&text).into_owned();
    let node = ["@ouro.bot/cli", "ouro-launcher.js", "ouro.bot@", "--yes ouro.bot"];
    if text.contains(MARK) {
        // Through a link it still starts this program, but the link isn't ours to count on.
        return Whose::Ours(if meta.is_symlink() { String::new() } else { text });
    }
    if text.contains("\u{1e}ouro-v2-build:") {
        return Whose::Program;
    }
    if node.iter().any(|sign| text.contains(sign))
        || real.to_string_lossy().contains("/@ouro.bot/cli/")
    {
        return Whose::Node;
    }
    Whose::Other
}

/// Whether the file at `path` starts this program as `ouro`.
pub(crate) fn starts_this(path: &Path) -> bool {
    matches!(whose(path), Whose::Ours(_))
}

/// Puts a file at `path` in one step, in place of a file or a link and never through the link.
fn put(path: &Path, make: impl FnOnce(&Path) -> std::io::Result<()>) -> Result<(), String> {
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let next = path.with_file_name(format!(".{name}.{}.new", random_hex(&OsRng, 8)));
    make(&next)
        .and_then(|()| std::fs::rename(&next, path))
        .map_err(|e| {
            let _ = std::fs::remove_file(&next);
            format!("{}: {e}", path.display())
        })
}

fn put_script(path: &Path, program: &Path) -> Result<(), String> {
    put(path, |next| {
        std::fs::write(next, script(program))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(next, std::fs::Permissions::from_mode(0o755))?;
        }
        Ok(())
    })
}

/// Copies Node's `from` to `to`, as the link it is when it is one: its end finds its own files.
fn copy_node(from: &Path, to: &Path) -> Result<(), String> {
    put(to, |next| match std::fs::read_link(from) {
        #[cfg(unix)]
        Ok(end) => std::os::unix::fs::symlink(end, next),
        _ => std::fs::copy(from, next).map(drop),
    })
}

/// The places of one install.
struct Places {
    program: PathBuf,
    beside: PathBuf,
    /// Node's script and its kept copy, for the install in `~/.local/bin`, where Node's `ouro`
    /// looks for this program.
    node: Option<(PathBuf, PathBuf)>,
}

impl Places {
    fn of(home: Option<&Path>, dir: &Path) -> Self {
        let real = |path: &Path| path.canonicalize().ok();
        let node = home.filter(|home| {
            cfg!(unix) && real(dir).is_some_and(|dir| Some(dir) == real(&home.join(".local/bin")))
        });
        Self {
            program: dir.join(format!("ouro-v2{}", std::env::consts::EXE_SUFFIX)),
            beside: dir.join(NAME),
            node: node.map(|home| {
                let bin = home.join(".ouro-cli/bin");
                (bin.join("ouro"), bin.join("ouro-v1"))
            }),
        }
    }

    /// Takes the name. Returns what changed, for a log.
    fn take(&self) -> Result<Option<String>, String> {
        let wanted = script(&self.program);
        let mut changed = false;
        match whose(&self.beside) {
            Whose::Nobody | Whose::Node => changed = true,
            Whose::Ours(text) => changed = text != wanted,
            Whose::Program | Whose::Other => {}
        }
        if changed {
            put_script(&self.beside, &self.program)?;
        }
        if let Some((node, kept)) = &self.node {
            let taken = match whose(node) {
                Whose::Nobody | Whose::Program => false,
                Whose::Ours(text) => text != wanted,
                // Whatever is here, Node's installer put it: this is its folder.
                Whose::Node | Whose::Other => {
                    copy_node(node, kept)?;
                    true
                }
            };
            if taken {
                put_script(node, &self.program)?;
                changed = true;
            }
        }
        Ok(changed.then(|| format!("`ouro` starts {} now", self.program.display())))
    }

    /// Whether the Node program is here to have the name.
    fn has_node(&self) -> bool {
        let Some((node, kept)) = &self.node else {
            return false;
        };
        kept.exists() || matches!(whose(node), Whose::Node | Whose::Other)
    }

    /// Gives Node its name back.
    fn give_back(&self) -> Result<Option<String>, String> {
        let Some((node, kept)) = &self.node else {
            return Ok(None);
        };
        let mut changed = false;
        if starts_this(node) && kept.symlink_metadata().is_ok() {
            copy_node(kept, node)?;
            std::fs::remove_file(kept).map_err(|e| format!("{}: {e}", kept.display()))?;
            changed = true;
        }
        // Somebody's PATH may have only this folder, so `ouro` stays there too.
        #[cfg(unix)]
        if starts_this(&self.beside) && whose(node) == Whose::Node {
            put(&self.beside, |next| std::os::unix::fs::symlink(node, next))?;
            changed = true;
        }
        Ok(changed.then(|| "`ouro` is the Node program again".into()))
    }
}

fn settle_in(
    home: Option<&Path>,
    dir: &Path,
    agents: &[PathBuf],
) -> Result<Option<String>, String> {
    let places = Places::of(home, dir);
    if places.has_node() && agents.iter().any(|folder| ouro_update::any_on_v1(folder)) {
        return places.give_back();
    }
    places.take()
}

fn agents(home: Option<&Path>) -> Vec<PathBuf> {
    let mut folders = crate::agent_folders(crate::env_agent_home().as_deref(), home);
    folders.extend(home.map(|home| home.join("AgentBundles")));
    folders
}

/// Sees to it that `ouro` is the right program here, for the install in `~/.local/bin`: a copy a
/// developer or a test runs takes no name. While the update job tries a build out nothing changes,
/// so a build that is put back leaves nothing behind.
pub(crate) fn settle() -> Option<String> {
    let home = crate::user_home_dir()?;
    let dir = updater::default_install_dir().ok()?;
    let main = updater::current_main_binary().ok()?;
    if Places::of(Some(&home), &dir).node.is_none() && !windows_install(&home, &dir)
        || main != format!("ouro-v2{}", std::env::consts::EXE_SUFFIX)
        || crate::auto_update::restarting_now(Some(&home)).is_some()
    {
        return None;
    }
    said(settle_in(Some(&home), &dir, &agents(Some(&home))))
}

fn windows_install(home: &Path, dir: &Path) -> bool {
    let real = |path: &Path| path.canonicalize().ok();
    cfg!(windows) && real(dir).is_some_and(|dir| Some(dir) == real(&home.join(".local/bin")))
}

/// [`settle`] before `command`, when it is one that changes what is installed or runs here.
pub(crate) fn settle_before(command: &str, only_looks: bool) {
    if SETTLES.contains(&command) && !only_looks {
        settle();
    }
}

/// After `main` was installed in `dir`, by an update or on the way back to an older build.
pub(crate) fn installed(dir: &Path, main: &str) {
    if main != format!("ouro-v2{}", std::env::consts::EXE_SUFFIX) {
        return;
    }
    let home = crate::user_home_dir();
    // Without the black box the compiler may leave the mark out of the program.
    said(if previous::installed_has(dir, std::hint::black_box(TAKES), main) {
        settle_in(home.as_deref(), dir, &agents(home.as_deref()))
    } else {
        Places::of(home.as_deref(), dir).give_back()
    });
}

/// The name is no reason to fail a command: `ouro-v2` works either way.
fn said(changed: Result<Option<String>, String>) -> Option<String> {
    changed.unwrap_or_else(|why| {
        crate::printing::say_err!("`ouro` couldn't be set up here, and `ouro-v2` works as before: {why}");
        None
    })
}

/// What to tell a person who typed `ouro-v2`, once. Only in a terminal of their own, and never
/// where something else reads what is printed.
pub fn new_name(args: &[String]) -> Option<&'static str> {
    let terminal = std::io::stdin().is_terminal()
        && std::io::stdout().is_terminal()
        && std::io::stderr().is_terminal();
    if !terminal {
        return None;
    }
    let home = crate::user_home_dir()?;
    let dir = updater::default_install_dir().ok()?;
    let called_ouro = std::env::var_os(CALLED_AS).is_some();
    new_name_in(&home, &dir, args, called_ouro)
}

fn new_name_in(home: &Path, dir: &Path, args: &[String], called_ouro: bool) -> Option<&'static str> {
    let read_by_a_program = args.iter().any(|a| {
        a.starts_with("--json") || a == "mcp-serve" || a == "acp-serve" || a == "--foreground"
    });
    let said = home.join(SAID);
    if called_ouro || read_by_a_program || said.exists() {
        return None;
    }
    let places = Places::of(Some(home), dir);
    let first = places.node.map(|(node, _)| node).filter(|n| n.exists());
    if !starts_this(&first.unwrap_or(places.beside)) {
        return None;
    }
    // Where it can't be remembered it would be said every time, so it isn't said.
    std::fs::create_dir_all(said.parent()?).ok()?;
    std::fs::write(&said, "").ok()?;
    Some("This command is called `ouro` now. `ouro-v2` keeps working.")
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use serde_json::json;

    /// Node's script as `npx ouro.bot` writes it.
    const NODE: &str = "#!/bin/sh\nexec node \"$HOME/.ouro-cli/bin/ouro-launcher.js\" \"$@\"\n";

    struct Home(tempfile::TempDir);

    impl Home {
        fn new() -> Self {
            let home = Self(tempfile::tempdir().unwrap());
            std::fs::create_dir_all(home.at(".local/bin")).unwrap();
            std::fs::create_dir_all(home.at("AgentBundles")).unwrap();
            home.write(&Self::program(), "the program");
            home
        }
        fn program() -> String {
            format!(".local/bin/ouro-v2{}", std::env::consts::EXE_SUFFIX)
        }
        fn at(&self, path: &str) -> PathBuf {
            self.0.path().join(path)
        }
        fn write(&self, path: &str, text: &str) {
            std::fs::create_dir_all(self.at(path).parent().unwrap()).unwrap();
            std::fs::write(self.at(path), text).unwrap();
        }
        fn read(&self, path: &str) -> String {
            std::fs::read_to_string(self.at(path)).unwrap_or_default()
        }
        fn agent(&self, name: &str, v2: bool) {
            let agent = json!({"enabled": true, "sync": {"enabled": true}});
            self.write(&format!("AgentBundles/{name}.ouro/agent.json"), &agent.to_string());
            let engine = if v2 { "rust-v2" } else { "node" };
            let meta = json!({"engine": engine});
            self.write(&format!("AgentBundles/{name}.ouro/bundle-meta.json"), &meta.to_string());
        }
        fn settle(&self) -> Option<String> {
            let agents = [self.at("AgentBundles")];
            settle_in(Some(self.0.path()), &self.at(".local/bin"), &agents).unwrap()
        }
        fn beside(&self) -> String {
            format!(".local/bin/{NAME}")
        }
        fn ours(&self, path: &str) -> bool {
            self.read(path).contains(MARK)
        }
        /// What an update or `rollback` to `build` does once its files are in place.
        fn install(&self, build: &[u8]) {
            std::fs::write(self.at(&Self::program()), build).unwrap();
            let main = format!("ouro-v2{}", std::env::consts::EXE_SUFFIX);
            let dir = self.at(".local/bin");
            let result = if previous::installed_has(&dir, TAKES, &main) {
                settle_in(Some(self.0.path()), &dir, &[self.at("AgentBundles")])
            } else {
                Places::of(Some(self.0.path()), &dir).give_back()
            };
            result.unwrap();
        }
    }

    #[test]
    fn a_computer_without_node_gets_ouro_beside_the_program_and_nothing_else() {
        let home = Home::new();
        assert!(home.settle().is_some());
        assert!(home.ours(&home.beside()));
        assert!(!home.at(".ouro-cli").exists());
        assert_eq!(home.settle(), None, "a second look changes nothing");
        // With a v1 agent and no Node program, `ouro` is still better than no such command.
        home.agent("old", false);
        assert_eq!(home.settle(), None);
        assert!(home.ours(&home.beside()));
    }

    #[test]
    fn someone_elses_ouro_stays() {
        let home = Home::new();
        home.write(&home.beside(), "#!/bin/sh\necho a snake game\n");
        assert_eq!(home.settle(), None);
        assert!(home.read(&home.beside()).contains("a snake game"));
    }

    #[cfg(unix)]
    #[test]
    fn with_every_agent_on_v2_node_is_kept_as_ouro_v1() {
        let home = Home::new();
        home.agent("Ada", true);
        home.write(".ouro-cli/bin/ouro", NODE);
        // As on a Mac set up before `~/.ouro-cli/bin` was on PATH.
        std::os::unix::fs::symlink(home.at(".ouro-cli/bin/ouro"), home.at(".local/bin/ouro"))
            .unwrap();
        assert!(home.settle().is_some());
        assert!(home.ours(".ouro-cli/bin/ouro") && home.ours(".local/bin/ouro"));
        assert!(!home.at(".local/bin/ouro").is_symlink());
        assert_eq!(home.read(".ouro-cli/bin/ouro-v1"), NODE);
        assert_eq!(home.settle(), None);
        // An old `npx ouro.bot` deletes one and writes over the other.
        std::fs::remove_file(home.at(".local/bin/ouro")).unwrap();
        home.write(".ouro-cli/bin/ouro", NODE);
        assert!(home.settle().is_some());
        assert!(home.ours(".ouro-cli/bin/ouro") && home.ours(".local/bin/ouro"));
        assert_eq!(home.read(&Home::program()), "the program");
    }

    #[cfg(unix)]
    #[test]
    fn while_an_agent_is_on_v1_node_has_the_name() {
        let home = Home::new();
        home.agent("Ada", true);
        home.agent("old", false);
        home.write(".ouro-cli/bin/ouro", NODE);
        assert_eq!(home.settle(), None);
        assert_eq!(home.read(".ouro-cli/bin/ouro"), NODE);
        assert!(!home.at(".local/bin/ouro").exists());
        // It moves to v2, and the name goes over.
        home.agent("old", true);
        assert!(home.settle().is_some());
        assert!(home.ours(".ouro-cli/bin/ouro"));
        // Another one on v1 is restored here.
        home.agent("older", false);
        assert!(home.settle().is_some());
        assert_eq!(home.read(".ouro-cli/bin/ouro"), NODE);
        assert_eq!(home.read(".local/bin/ouro"), NODE);
        assert!(!home.at(".ouro-cli/bin/ouro-v1").exists());
        assert_eq!(home.settle(), None);
    }

    #[cfg(unix)]
    #[test]
    fn going_back_to_a_build_from_before_gives_node_its_name_back() {
        let home = Home::new();
        home.agent("Ada", true);
        home.write(".ouro-cli/bin/ouro", NODE);
        home.install(TAKES);
        assert!(home.ours(".ouro-cli/bin/ouro"));
        home.install(b"an older build");
        assert_eq!(home.read(".ouro-cli/bin/ouro"), NODE);
        assert_eq!(home.read(".local/bin/ouro"), NODE);
        home.install(TAKES);
        assert!(home.ours(".ouro-cli/bin/ouro") && home.ours(".local/bin/ouro"));
        // With no Node program to give it to, `ouro` stays and starts the older build.
        let home = Home::new();
        home.install(TAKES);
        home.install(b"an older build");
        assert!(home.ours(".local/bin/ouro"));
    }

    #[cfg(unix)]
    #[test]
    fn another_install_leaves_nodes_script_alone() {
        let home = Home::new();
        home.agent("Ada", true);
        home.write(".ouro-cli/bin/ouro", NODE);
        home.write("elsewhere/ouro-v2", "another copy");
        settle_in(Some(home.0.path()), &home.at("elsewhere"), &[home.at("AgentBundles")]).unwrap();
        assert!(home.ours("elsewhere/ouro"));
        assert_eq!(home.read(".ouro-cli/bin/ouro"), NODE);
    }

    #[test]
    fn the_new_name_is_said_once_and_to_nobody_who_typed_it() {
        let home = Home::new();
        let dir = home.at(".local/bin");
        let says = |args: &[&str], called_ouro| {
            let args: Vec<String> = args.iter().map(ToString::to_string).collect();
            new_name_in(home.0.path(), &dir, &args, called_ouro)
        };
        assert_eq!(says(&["status"], false), None, "there is no `ouro` yet");
        home.settle();
        assert_eq!(says(&["status"], true), None);
        assert_eq!(says(&["status", "--json"], false), None);
        assert_eq!(says(&["mcp-serve"], false), None);
        assert!(says(&["status"], false).is_some());
        assert_eq!(says(&["status"], false), None);
    }

    /// The script passes on arguments, input and the exit code, and says which name was typed.
    #[cfg(unix)]
    #[test]
    fn the_script_becomes_the_program() {
        use std::io::Write;
        use std::os::unix::fs::PermissionsExt;
        let home = Home(tempfile::Builder::new().prefix("it's here ").tempdir().unwrap());
        std::fs::create_dir_all(home.at(".local/bin")).unwrap();
        std::fs::create_dir_all(home.at("AgentBundles")).unwrap();
        // A child writes it, or a parallel test's fork could hold it open as it starts (ETXTBSY).
        let wrote = std::process::Command::new("/bin/sh")
            .args(["-c", r#"printf '%s' "$1" > "$2"; chmod 755 "$2""#, "sh"])
            .arg("#!/bin/sh\nprintf '[%s]' \"$OURO_CALLED_AS\" \"$@\"\ncat\nexit 3\n")
            .arg(home.at(&Home::program()))
            .status()
            .unwrap();
        assert!(wrote.success());
        home.settle();
        let ouro = home.at(".local/bin/ouro");
        assert_eq!(ouro.metadata().unwrap().permissions().mode() & 0o777, 0o755);
        let mut ran = std::process::Command::new("/bin/sh")
            .arg(&ouro)
            .args(["msg", "two words", "$HOME `x` \"q\"", ""])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        ran.stdin.take().unwrap().write_all(b"<in>").unwrap();
        let out = ran.wait_with_output().unwrap();
        assert_eq!(out.status.code(), Some(3));
        assert_eq!(
            String::from_utf8_lossy(&out.stdout),
            "[ouro][msg][two words][$HOME `x` \"q\"][]<in>"
        );
        std::fs::remove_file(home.at(&Home::program())).unwrap();
        let out = std::process::Command::new("/bin/sh").arg(&ouro).output().unwrap();
        assert_eq!(out.status.code(), Some(127));
        assert!(String::from_utf8_lossy(&out.stderr).contains("is missing"));
    }
}
