//! `ouro-v2 setup`: connects Claude Code or Codex to an agent by adding the agent's MCP server to
//! that tool's settings. And `hook`, which settings written while the agent was on v1 still call.
//!
//! The settings are the person's own. The tool's own command makes every change to them, a server
//! that already reaches the agent is left as it is, and one that has to be mended keeps its other
//! settings, or is left for the person when that can't be done.

use crate::ax::{OutcomeBuilder, TOOL_NAME, one_line};
use crate::mcp_doctor::{refuse_v1, try_bridge};
use crate::memory_cli::{agent_ref, finish};
use crate::{ExecResult, Parsed, env_agent_home, failure, flag, shortest_name, user_home_dir};
use ouro_core::Clock;
use ouro_core::exec::OutputOnceEnded;
use ouro_core::ouro_cli::agent_word;
use ouro_core::redact::SecretRedactor;
use serde_json::{Value, json};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

const SETUP: &str = "setup";
pub(crate) const TOOLS: &[&str] = &["claude-code", "codex"];
/// The title of the instructions setup adds to CLAUDE.md, by which it knows they are there.
const TITLE: &str = "Agent conversations (ouro)";
const INSTRUCTIONS: &str = "\n## Agent conversations (ouro)\nWhen using MCP `send_message`, `ask`, or another conversation tool to talk to an ouro agent, format the exchange clearly:\n- Before the tool call, briefly say what you're asking/telling the agent\n- After the response, quote the agent's reply in a blockquote, then add your reaction\n- Example: **Me → Agent:** \"question\" / > **Agent:** \"response\" / Your synthesis here\n";

/// What a coding tool's hook is told: go on. `None` when `args` is another command, or asks what
/// this one is. Claude Code runs it after every tool call in every session and shows the person an
/// error when it fails, so it answers any line at once and looks nothing up.
pub fn hook_answer(args: &[String]) -> Option<&'static str> {
    let asks = |arg: &String| arg == "--help" || arg == "-h";
    (args.first().is_some_and(|first| first == "hook") && !args.iter().any(asks))
        .then_some("{\"continue\":true}")
}

#[derive(Clone, Copy, PartialEq)]
enum Tool {
    Claude,
    Codex,
}

/// The tool's own program, and what belongs to it.
struct Host {
    tool: Tool,
    program: PathBuf,
    /// Claude Code's own file of settings, which has its MCP servers.
    settings: PathBuf,
    /// The folder with the person's CLAUDE.md.
    folder: PathBuf,
    /// A Windows program that is asked from Linux on the same computer: it reaches the agent
    /// through `wsl`.
    across: bool,
}

/// A stdio MCP server in the tool's settings.
struct Server {
    name: String,
    command: String,
    args: Vec<String>,
    on: bool,
    /// The entry as the tool has it.
    all: Value,
}

struct Problem(&'static str, String, String);

/// Where `name` is on `PATH`. npm puts a tool on Windows as `<name>.cmd`.
fn on_path(name: &str) -> Option<PathBuf> {
    let endings: &[&str] = if cfg!(windows) {
        &[".exe", ".cmd"]
    } else {
        &[""]
    };
    std::env::split_paths(&std::env::var_os("PATH")?)
        .flat_map(|dir| {
            endings
                .iter()
                .map(move |end| dir.join(format!("{name}{end}")))
        })
        .find(|file| file.is_absolute() && file.is_file())
}

/// Whether this is Linux inside Windows.
fn in_windows() -> bool {
    cfg!(target_os = "linux")
        && std::fs::read_to_string("/proc/version")
            .is_ok_and(|v| v.to_ascii_lowercase().contains("microsoft"))
}

/// The person's Windows home as a Linux path.
fn windows_home() -> Option<PathBuf> {
    let said = |program: &str, args: &[&str]| {
        let out = Command::new(program).args(args).output_once_ended().ok()?;
        let said = String::from_utf8_lossy(&out.stdout).trim().to_string();
        (out.status.success() && !said.is_empty()).then_some(said)
    };
    let home = said("cmd.exe", &["/C", "echo", "%USERPROFILE%"])?;
    said("wslpath", &["-u", &home]).map(PathBuf::from)
}

impl Host {
    fn find(tool: Tool) -> Result<Self, Problem> {
        let name = if tool == Tool::Claude {
            "claude"
        } else {
            "codex"
        };
        let windows = in_windows();
        let found = windows
            .then(|| on_path(&format!("{name}.exe")))
            .flatten()
            .or_else(|| on_path(name));
        let Some(program) = found else {
            return Err(Problem(
                "tool_missing",
                format!(
                    "{} isn't here: no `{name}` on PATH, so nothing was changed",
                    tool.says()
                ),
                format!(
                    "install {}, open a new terminal and run this again",
                    tool.says()
                ),
            ));
        };
        let across = windows && program.starts_with("/mnt");
        let home = if across {
            windows_home()
        } else {
            user_home_dir()
        };
        let Some(home) = home else {
            return Err(Problem(
                "no_home",
                "your home folder can't be found, so nothing was changed".into(),
                "set HOME and run this again".into(),
            ));
        };
        let own = std::env::var_os("CLAUDE_CONFIG_DIR").filter(|dir| !dir.is_empty() && !across);
        let (settings, folder) = match own.map(PathBuf::from) {
            Some(dir) => (dir.join(".claude.json"), dir),
            None => (home.join(".claude.json"), home.join(".claude")),
        };
        Ok(Self {
            tool,
            program,
            settings,
            folder,
            across,
        })
    }

    /// Runs the tool's own command, giving it `stdin`.
    fn ask(&self, args: &[&str], stdin: Option<&str>) -> Result<String, Problem> {
        let ran = (|| {
            let mut cmd = Command::new(&self.program);
            cmd.args(args);
            let Some(text) = stdin else {
                return cmd.output_once_ended();
            };
            let mut child = cmd
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()?;
            if let Some(mut to) = child.stdin.take() {
                to.write_all(text.as_bytes())?;
            }
            child.wait_with_output()
        })();
        // The words after `mcp <verb>` can hold what a server is started with.
        let asked = args.iter().take(2).copied().collect::<Vec<_>>().join(" ");
        let why = match ran {
            Ok(out) if out.status.success() => {
                return Ok(String::from_utf8_lossy(&out.stdout).into_owned());
            }
            Ok(out) => one_line(&format!(
                "{} {}",
                String::from_utf8_lossy(&out.stderr),
                String::from_utf8_lossy(&out.stdout)
            )),
            Err(e) => e.to_string(),
        };
        Err(Problem(
            "tool_refused",
            format!("`{} {asked}` failed: {why}", self.program.display()),
            format!("clear what {} says, then run this again", self.tool.says()),
        ))
    }

    /// The MCP servers in the person's own settings.
    fn servers(&self) -> Result<Vec<Server>, Problem> {
        let unreadable = |what: String, why: String| {
            Problem(
                "settings_unreadable",
                format!("{what} can't be read, so nothing was changed: {why}"),
                format!(
                    "open {} and mend its settings, then run this again",
                    self.tool.says()
                ),
            )
        };
        let list = |name: &str, entry: &Value, all: &Value| {
            let args = entry["args"].as_array().into_iter().flatten();
            Server {
                name: name.to_string(),
                command: entry["command"].as_str().unwrap_or_default().to_string(),
                args: args.filter_map(Value::as_str).map(str::to_string).collect(),
                on: all["enabled"] != false,
                all: all.clone(),
            }
        };
        if self.tool == Tool::Codex {
            let said = self.ask(&["mcp", "list", "--json"], None)?;
            let all: Vec<Value> = serde_json::from_str(&said)
                .map_err(|e| unreadable("Codex's list of MCP servers".into(), e.to_string()))?;
            let servers = all
                .iter()
                .map(|s| list(s["name"].as_str().unwrap_or_default(), &s["transport"], s));
            return Ok(servers.collect());
        }
        let file = self.settings.display().to_string();
        let text = match std::fs::read_to_string(&self.settings) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(unreadable(file, e.to_string())),
        };
        let all: Value =
            serde_json::from_str(&text).map_err(|e| unreadable(file, e.to_string()))?;
        let servers = all["mcpServers"].as_object().into_iter().flatten();
        Ok(servers.map(|(name, s)| list(name, s, s)).collect())
    }

    /// Whether the program `server` starts can be found. `wsl` looks for its own.
    fn can_start(&self, server: &Server) -> bool {
        let program = Path::new(&server.command);
        self.across
            || if program.components().count() > 1 {
                program.is_file()
            } else {
                on_path(&server.command).is_some()
            }
    }

    fn add(&self, name: &str, command: &[String]) -> Result<(), Problem> {
        let mut args = vec!["mcp", "add", name];
        if self.tool == Tool::Claude {
            args.extend(["-s", "user"]);
        }
        args.push("--");
        args.extend(command.iter().map(String::as_str));
        self.ask(&args, None).map(drop)
    }

    /// Has `server` start `program` in place of one that is gone, with everything else it has.
    fn mend(&self, server: &Server, program: &str) -> Result<(), Problem> {
        if self.tool == Tool::Codex {
            // `codex mcp add` writes the whole entry anew, and takes only a command.
            let more = has_more(&server.all);
            if more || server.name.is_empty() {
                return Err(Problem(
                    "other_settings",
                    format!(
                        "Codex's MCP server `{}` starts `{}`, which isn't here any more, and has settings of its own that `codex mcp add` would drop, so it was left as it is",
                        server.name, server.command
                    ),
                    format!(
                        "in Codex's config.toml, set `command = {}` under `[mcp_servers.{}]`",
                        Value::from(program),
                        server.name
                    ),
                ));
            }
            let mut command = vec![program.to_string()];
            command.extend(server.args.iter().cloned());
            return self.add(&server.name, &command);
        }
        let mut new = server.all.clone();
        new["command"] = program.into();
        let put = |entry: &Value| {
            // On its input, so what the entry holds isn't on a command line others can read.
            let args = ["mcp", "add-json", "-s", "user", &server.name, "-"];
            self.ask(&args, Some(&entry.to_string()))
        };
        self.ask(&["mcp", "remove", "-s", "user", &server.name], None)?;
        put(&new).map(drop).map_err(|why| match put(&server.all) {
            Ok(_) => why,
            Err(_) => Problem(
                why.0,
                format!(
                    "{}. The server `{}` is now missing from Claude Code's settings",
                    why.1, server.name
                ),
                "run this again to add it".into(),
            ),
        })
    }
}

/// Whether Codex's entry has anything besides its command, such as variables or a time limit.
fn has_more(entry: &Value) -> bool {
    let set = |value: &Value| match value {
        Value::Null => false,
        Value::Array(all) => !all.is_empty(),
        Value::Object(all) => !all.is_empty(),
        _ => true,
    };
    let own = ["name", "enabled", "transport", "auth_status"];
    let start = ["type", "command", "args"];
    let extra = |of: &Value, known: &[&str]| {
        of.as_object()
            .into_iter()
            .flatten()
            .any(|(key, value)| !known.contains(&key.as_str()) && set(value))
    };
    entry["enabled"] == false || extra(entry, &own) || extra(&entry["transport"], &start)
}

impl Tool {
    fn says(self) -> &'static str {
        match self {
            Self::Claude => "Claude Code",
            Self::Codex => "Codex",
        }
    }
}

impl Server {
    /// Whether it is the MCP server of the agent at `root`, under whatever name.
    fn serves(&self, root: &Path) -> bool {
        let stem = root.file_stem().unwrap_or_default();
        let value = |flag: &str| {
            self.args.iter().enumerate().find_map(|(i, arg)| {
                let rest = arg.strip_prefix(flag)?;
                match rest.strip_prefix('=') {
                    Some(value) => Some(value),
                    None if rest.is_empty() => self.args.get(i + 1).map(String::as_str),
                    None => None,
                }
            })
        };
        self.args.iter().any(|arg| arg == "mcp-serve")
            && match value("--bundle") {
                Some(bundle) => Path::new(bundle).file_stem() == Some(stem),
                None => value("--agent").is_some_and(|name| *name == *stem),
            }
    }
}

/// The name both tools take for the agent's server: they allow letters, digits, `-` and `_`.
fn server_name(root: &Path) -> String {
    let stem = root.file_stem().unwrap_or_default().to_string_lossy();
    let word = |c: char| c.is_ascii_alphanumeric() || matches!(c, '-' | '_');
    let name: String = stem
        .chars()
        .map(|c| if word(c) { c } else { '-' })
        .collect();
    format!("ouro-{name}")
}

/// What the tool starts to reach the agent: this program, and its words.
fn serve_command(root: &Path, across: bool) -> (String, Vec<String>) {
    let exe = std::env::current_exe().unwrap_or_else(|_| TOOL_NAME.into());
    // By name where that finds it, which stays right when the program moves.
    let named = !across && crate::runnable(&exe, std::env::var_os("PATH")) == TOOL_NAME;
    let program = if named {
        TOOL_NAME.to_string()
    } else {
        exe.display().to_string()
    };
    // The tool may not have this terminal's variables.
    let by_name = env_agent_home().is_none() && shortest_name(root).starts_with("--agent ");
    let whose = if by_name {
        let stem = root.file_stem().unwrap_or_default();
        ["--agent".to_string(), stem.to_string_lossy().into_owned()]
    } else {
        ["--bundle".to_string(), root.display().to_string()]
    };
    let args = std::iter::once("mcp-serve".to_string()).chain(whose);
    if across {
        let args = std::iter::once(program).chain(args).collect();
        return ("wsl".into(), args);
    }
    (program, args.collect())
}

/// Adds the instructions to the person's CLAUDE.md unless they are there; whether it did. What is
/// in the file stays byte for byte.
fn instruct(folder: &Path) -> std::io::Result<bool> {
    let file = folder.join("CLAUDE.md");
    let now = match std::fs::read(&file) {
        Ok(now) => now,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(e) => return Err(e),
    };
    if String::from_utf8_lossy(&now).contains(TITLE) {
        return Ok(false);
    }
    std::fs::create_dir_all(folder)?;
    let mut to = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&file)?;
    let gap = if now.is_empty() || now.ends_with(b"\n") {
        ""
    } else {
        "\n"
    };
    to.write_all(format!("{gap}{INSTRUCTIONS}").as_bytes())?;
    Ok(true)
}

/// Gets the agent's server into the tool's settings, and says how it stands there.
fn register(host: &Host, root: &Path) -> Result<(String, &'static str, String), Problem> {
    let servers = host.servers()?;
    let name = server_name(root);
    let mut serving: Vec<&Server> = servers.iter().filter(|s| s.serves(root)).collect();
    // The one setup made itself comes first.
    serving.sort_by_key(|s| s.name != name);
    if let Some(there) = serving.iter().find(|s| host.can_start(s)) {
        let off = if there.on {
            ""
        } else {
            ", and turned off there"
        };
        return Ok((
            there.name.clone(),
            "kept",
            format!("already registered as {}{off}, left as it is", there.name),
        ));
    }
    let (program, args) = serve_command(root, host.across);
    let (name, how, says) = if let Some(gone) = serving.first() {
        host.mend(gone, &program)?;
        let says = format!(
            "{} mended: it started `{}`, which isn't here any more",
            gone.name, gone.command
        );
        (gone.name.clone(), "mended", says)
    } else if servers.iter().any(|s| s.name == name) {
        return Err(Problem(
            "name_taken",
            format!(
                "{} already has an MCP server called `{name}` that isn't this agent's, so nothing was changed",
                host.tool.says()
            ),
            "remove or rename that server there, then run this again".into(),
        ));
    } else {
        let command: Vec<String> = std::iter::once(program).chain(args).collect();
        host.add(&name, &command)?;
        (name, "added", "registered".to_string())
    };
    let there = host.servers()?;
    if !there.iter().any(|s| s.name == name && s.serves(root)) {
        return Err(Problem(
            "not_registered",
            format!(
                "{} said it added `{name}`, and it isn't in its settings",
                host.tool.says()
            ),
            format!(
                "run `{} mcp list` and see what it says",
                host.program.display()
            ),
        ));
    }
    Ok((name, how, says))
}

pub(crate) fn run(p: &Parsed, root: &Path) -> ExecResult {
    let redactor = SecretRedactor::new();
    let agent = agent_word(root);
    let refuse = |Problem(code, problem, fix): Problem| {
        finish(failure(SETUP, code, problem, fix), "", &redactor)
    };
    if !root.join("agent.json").is_file() {
        return refuse(Problem(
            "bundle_unreadable",
            format!("{} has no agent.json, so it isn't an agent", root.display()),
            "name the agent with `--agent <name>`".into(),
        ));
    }
    let asked = flag(p, "tool").unwrap_or_default();
    if let Some(refusal) = refuse_v1(SETUP, &format!("{SETUP} --tool {asked}"), root) {
        return finish(refusal, "", &redactor);
    }
    let tool = if asked == "codex" {
        Tool::Codex
    } else {
        Tool::Claude
    };
    let done = Host::find(tool).and_then(|host| Ok((register(&host, root)?, host)));
    let ((name, how, says), host) = match done {
        Ok(done) => done,
        Err(problem) => return refuse(problem),
    };
    let mut lines = vec![
        format!("setup complete: {asked} + {agent}"),
        format!("  MCP server {says}"),
    ];
    if tool == Tool::Claude {
        lines.push(format!(
            "  no hooks added: {agent} runs on ouro-v2, which doesn't use them"
        ));
        lines.push(match instruct(&host.folder) {
            Ok(true) => "  conversation formatting instructions added".into(),
            Ok(false) => "  conversation formatting instructions already there".into(),
            Err(e) => format!(
                "  conversation formatting instructions not added to {}: {e}",
                host.folder.join("CLAUDE.md").display()
            ),
        });
    }
    let fault = try_bridge(root, ouro_core::SystemClock.now_ms()).fault();
    lines.push(match &fault {
        None => format!("  {agent} answers coding tools"),
        Some(fault) => format!("  but {}. Fix: {}", fault.problem, fault.fix),
    });
    lines.push(format!(
        "  reload required: open a fresh {} session so it starts the agent's MCP server; one that is open keeps what it started with",
        tool.says()
    ));
    let data = json!({
        "tool": asked,
        "server": name,
        "registration": how,
        "answers": fault.is_none(),
    });
    // v1's setup exits 1 for Codex when the agent doesn't answer, and 0 for Claude Code, where it
    // doesn't look. Scripts that set up a machine before they start the agent rely on the latter.
    let mut out = match fault.filter(|_| tool == Tool::Codex) {
        Some(fault) => failure(
            SETUP,
            fault.code,
            format!("Codex is connected ({says}), but {}", fault.problem),
            fault.fix,
        ),
        None => OutcomeBuilder::done(SETUP, lines.join("; ")),
    };
    out.postcondition.how = format!("read the server back from {}'s settings", tool.says());
    out.target = Some(agent_ref(&agent));
    out.data = Some(data);
    finish(out, &lines.join("\n"), &redactor)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn server(args: &[&str]) -> Server {
        Server {
            name: "x".into(),
            command: "ouro".into(),
            args: args.iter().map(|a| (*a).into()).collect(),
            on: true,
            all: Value::Null,
        }
    }

    #[test]
    fn a_server_is_known_by_the_agent_it_serves() {
        let root = Path::new("/home/me/AgentBundles/ada.ouro");
        for args in [
            &["mcp-serve", "--agent", "ada"][..],
            &["mcp-serve", "--agent=ada", "--friend", "bo"],
            &["entry.js", "mcp-serve", "--agent", "ada"],
            &["mcp-serve", "--bundle", "/elsewhere/ada.ouro"],
        ] {
            assert!(server(args).serves(root), "{args:?}");
        }
        for args in [
            &["mcp-serve", "--agent", "adam"][..],
            &["acp-serve", "--agent", "ada"],
            &["mcp-serve", "--agent"],
            &["mcp-serve", "--agent", "ada", "--bundle", "/x/bo.ouro"],
        ] {
            assert!(!server(args).serves(root), "{args:?}");
        }
    }

    #[test]
    fn a_hook_line_is_answered_whatever_it_says() {
        let line = |words: &str| -> Vec<String> { words.split(' ').map(str::to_string).collect() };
        for words in [
            "hook stop --agent gone",
            "hook",
            "hook new-event --x --agent",
        ] {
            assert_eq!(hook_answer(&line(words)), Some("{\"continue\":true}"));
        }
        assert!(hook_answer(&line("hook --help")).is_none());
        assert!(hook_answer(&line("status hook")).is_none());
    }

    #[test]
    fn codex_settings_that_adding_again_would_drop_are_seen() {
        let plain = json!({"name": "ouro-ada", "enabled": true, "disabled_reason": null,
            "transport": {"type": "stdio", "command": "ouro", "args": ["mcp-serve"], "env": null,
                "env_vars": [], "cwd": null},
            "startup_timeout_sec": null, "auth_status": "unsupported"});
        assert!(!has_more(&plain));
        let with = |at: &str, value: Value| {
            let mut entry = plain.clone();
            *entry.pointer_mut(at).unwrap() = value;
            has_more(&entry)
        };
        assert!(with("/startup_timeout_sec", json!(40.0)));
        assert!(with("/transport/env", json!({"K": "v"})));
        assert!(with("/transport/cwd", json!("/x")));
        assert!(with("/enabled", json!(false)));
    }
}
