//! `ouro-v2 setup` and `hook` with the real program, a made-up agent and a throwaway home, where
//! no Node program can be found. `claude` and `codex` are small stand-ins that do to their
//! settings what Claude Code 2.1.358 and Codex 0.180.0 did when this was written: each refuses or
//! replaces a server that is there already, and changes nothing else.

use ouro_cli::{EXIT_DONE, EXIT_ERROR, EXIT_USAGE};
use serde_json::{Value, json};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

/// Keeps one server on each line of `~/.claude.json`, after the line that opens `mcpServers`.
const CLAUDE: &str = r#"#!/bin/sh
echo "claude $*" >> "$HOME/asked"
file="$HOME/.claude.json"
[ -f "$file" ] || printf '{"mcpServers": {\n"none": {}}}\n' > "$file"
shift
verb=$1; shift
put() {
  grep -q "^\"$1\":" "$file" && { echo "MCP server $1 already exists in user config" >&2; exit 1; }
  { sed -n '1,/"mcpServers"/p' "$file"; echo "\"$1\": $2,"; sed '1,/"mcpServers"/d' "$file"; } > "$file.new"
  mv "$file.new" "$file"
}
case $verb in
  add)
    name=$1; shift 4; command=$1; shift; args=
    for arg; do args="$args${args:+, }\"$arg\""; done
    put "$name" "{\"type\": \"stdio\", \"command\": \"$command\", \"args\": [$args], \"env\": {}}" ;;
  add-json) put "$3" "$(cat)" ;;
  remove) grep -v "^\"$3\":" "$file" > "$file.new"; mv "$file.new" "$file" ;;
esac
"#;

/// Keeps one server on each line of `~/servers`, as `codex mcp list --json` lists them.
const CODEX: &str = r#"#!/bin/sh
echo "codex $*" >> "$HOME/asked"
touch "$HOME/servers"
case $2 in
  list) echo '['; sed '$!s/$/,/' "$HOME/servers"; echo ']' ;;
  add)
    name=$3; shift 4; command=$1; shift; args=
    for arg; do args="$args${args:+, }\"$arg\""; done
    grep -v "\"name\": \"$name\"" "$HOME/servers" > "$HOME/servers.new"
    echo "{\"name\": \"$name\", \"enabled\": true, \"transport\": {\"type\": \"stdio\", \"command\": \"$command\", \"args\": [$args], \"env\": null}}" >> "$HOME/servers.new"
    mv "$HOME/servers.new" "$HOME/servers" ;;
esac
"#;

struct Home {
    dir: tempfile::TempDir,
}

struct Ran {
    exit: i32,
    out: String,
    err: String,
}

impl Ran {
    fn json(&self) -> Value {
        serde_json::from_str(&self.out).unwrap_or_else(|e| panic!("{e}: {}{}", self.out, self.err))
    }
}

impl Home {
    /// A home with an agent called ada, and `tools` installed.
    fn new(tools: &[(&str, &str)]) -> Self {
        let home = Self {
            dir: tempfile::tempdir().unwrap(),
        };
        home.agent("ada", &json!({"engine": "rust-v2"}));
        std::fs::create_dir(home.path().join("bin")).unwrap();
        for (name, script) in tools {
            home.program(name, script);
        }
        home
    }

    fn path(&self) -> &Path {
        self.dir.path()
    }

    fn program(&self, name: &str, script: &str) -> PathBuf {
        let file = self.path().join("bin").join(name);
        std::fs::write(&file, script).unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o755)).unwrap();
        file
    }

    fn agent(&self, name: &str, meta: &Value) {
        let root = self
            .path()
            .join("AgentBundles")
            .join(format!("{name}.ouro"));
        let lane = json!({"provider": "synthetic", "model": "synthetic-1"});
        let agent = json!({"name": name, "outward": lane, "inner": lane, "desk": false});
        std::fs::create_dir_all(root.join("psyche")).unwrap();
        std::fs::write(root.join("agent.json"), agent.to_string()).unwrap();
        std::fs::write(root.join("bundle-meta.json"), meta.to_string()).unwrap();
        std::fs::write(root.join("psyche/SOUL.md"), "Keep promises.").unwrap();
    }

    fn write(&self, file: &str, text: &str) {
        let path = self.path().join(file);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    fn read(&self, file: &str) -> String {
        std::fs::read_to_string(self.path().join(file)).unwrap_or_default()
    }

    fn claude_servers(&self) -> Value {
        let text = self.read(".claude.json");
        serde_json::from_str::<Value>(&text).unwrap_or_else(|e| panic!("{e}: {text}"))["mcpServers"]
            .clone()
    }

    fn run(&self, args: &[&str]) -> Ran {
        let path = format!("{}/bin:/usr/bin:/bin", self.path().display());
        let out = Command::new(env!("CARGO_BIN_EXE_ouro-v2"))
            .args(args)
            .current_dir(self.path())
            .env("HOME", self.path())
            .env("PATH", path)
            .env_remove("OURO_AGENT_HOME")
            .env_remove("CLAUDE_CONFIG_DIR")
            .env_remove("CODEX_HOME")
            .output()
            .unwrap();
        Ran {
            exit: out.status.code().unwrap(),
            out: String::from_utf8(out.stdout).unwrap(),
            err: String::from_utf8(out.stderr).unwrap(),
        }
    }

    fn setup(&self, tool: &str) -> Ran {
        self.run(&["setup", "--tool", tool, "--agent", "ada"])
    }
}

const SETTINGS: &str = "{\n  // mine\n  \"hooks\": {\"Stop\": [{\"hooks\": [{\"type\": \"command\", \"command\": \"say done\"}]}]},\n  \"model\": \"opus\"}\n";

#[test]
fn claude_code_gets_the_agent_and_keeps_everything_it_had() {
    let home = Home::new(&[("claude", CLAUDE)]);
    let other = r#"{"type": "stdio", "command": "x", "args": ["y"], "env": {"KEY": "v"}}"#;
    home.write(
        ".claude.json",
        &format!("{{\"numStartups\": 3, \"mcpServers\": {{\n\"other\": {other}}},\n\"projects\": {{\"/x\": {{\"a\": 1}}}}}}\n"),
    );
    home.write(".claude/settings.json", SETTINGS);
    // No line end, and not all of it UTF-8.
    let mut mine = b"# Mine\nBe brief \xff".to_vec();
    std::fs::write(home.path().join(".claude/CLAUDE.md"), &mine).unwrap();

    let first = home.setup("claude-code");
    assert_eq!(first.exit, EXIT_DONE, "{}{}", first.out, first.err);
    assert!(first.out.contains("MCP server registered"), "{}", first.out);
    assert!(first.out.contains("reload required"), "{}", first.out);
    // It isn't running, and the person is told.
    assert!(first.out.contains("ouro-v2 up"), "{}", first.out);

    let all: Value = serde_json::from_str(&home.read(".claude.json")).unwrap();
    assert_eq!(all["numStartups"], 3);
    assert_eq!(all["projects"]["/x"]["a"], 1);
    let servers = home.claude_servers();
    assert_eq!(
        servers["other"],
        serde_json::from_str::<Value>(other).unwrap()
    );
    let ada = &servers["ouro-ada"];
    assert_eq!(ada["args"], json!(["mcp-serve", "--agent", "ada"]));
    // Nothing called `ouro-v2` is on PATH here, so it is named by where it is.
    assert!(
        Path::new(ada["command"].as_str().unwrap()).is_file(),
        "{ada}"
    );
    assert_eq!(home.read(".claude/settings.json"), SETTINGS);
    let notes = std::fs::read(home.path().join(".claude/CLAUDE.md")).unwrap();
    mine.push(b'\n');
    assert!(notes.starts_with(&mine));
    assert!(String::from_utf8_lossy(&notes).contains("\n## Agent conversations (ouro)\n"));

    let was = (home.read(".claude.json"), notes);
    let again = home.setup("claude-code");
    assert_eq!(again.exit, EXIT_DONE, "{}", again.err);
    assert!(
        again.out.contains("already registered as ouro-ada"),
        "{}",
        again.out
    );
    let notes = std::fs::read(home.path().join(".claude/CLAUDE.md")).unwrap();
    assert_eq!((home.read(".claude.json"), notes), was);
    assert_eq!(
        home.read("asked").lines().count(),
        1,
        "{}",
        home.read("asked")
    );
}

#[test]
fn a_server_that_reaches_the_agent_stays_and_one_whose_program_is_gone_is_mended() {
    let home = Home::new(&[("claude", CLAUDE), ("ouro", "#!/bin/sh\n")]);
    let entry = |command: &str| {
        json!({"type": "stdio", "command": command, "timeout": 9, "env": {"TOKEN": "s3cret"},
            "args": ["mcp-serve", "--agent", "ada", "--friend", "bo"]})
    };
    let settings = |command: &str| {
        format!(
            "{{\"mcpServers\": {{\n\"my-ada\": {},\n\"none\": {{}}}}}}\n",
            entry(command)
        )
    };
    home.write(".claude.json", &settings("ouro"));
    let kept = home.setup("claude-code");
    assert!(
        kept.out.contains("already registered as my-ada"),
        "{}{}",
        kept.out,
        kept.err
    );
    assert_eq!(home.read(".claude.json"), settings("ouro"));

    home.write(".claude.json", &settings("/gone/ouro"));
    let mended = home.setup("claude-code");
    assert_eq!(mended.exit, EXIT_DONE, "{}{}", mended.out, mended.err);
    assert!(mended.out.contains("my-ada mended"), "{}", mended.out);
    let servers = home.claude_servers();
    let mut want = entry("");
    want["command"] = servers["my-ada"]["command"].clone();
    assert_ne!(want["command"], "/gone/ouro");
    assert_eq!(servers["my-ada"], want);
    assert!(servers["ouro-ada"].is_null(), "{servers}");
    // A command line can be read by anyone on the machine.
    assert!(
        !home.read("asked").contains("s3cret"),
        "{}",
        home.read("asked")
    );
}

#[test]
fn nothing_is_changed_when_it_cannot_be_done_safely() {
    let home = Home::new(&[("claude", CLAUDE)]);
    let refused = |code: &str, settings: &str| {
        home.write(".claude.json", settings);
        let ran = home.run(&["setup", "--tool", "claude-code", "--agent", "ada", "--json"]);
        assert_eq!(ran.exit, EXIT_ERROR, "{}{}", ran.out, ran.err);
        assert_eq!(ran.json()["error"]["code"], code, "{}", ran.out);
        assert_eq!(home.read(".claude.json"), settings);
        assert!(!home.path().join(".claude/CLAUDE.md").exists());
    };
    refused("settings_unreadable", "{\"mcpServers\": {");
    refused(
        "name_taken",
        "{\"mcpServers\": {\n\"ouro-ada\": {\"command\": \"mine\"}}}\n",
    );
    assert_eq!(home.read("asked"), "");

    let missing = home.setup("codex");
    assert_eq!(missing.exit, EXIT_ERROR);
    assert!(
        missing.err.contains("no `codex` on PATH"),
        "{}",
        missing.err
    );
    home.agent("old", &json!({"runtimeVersion": "0.1.0"}));
    let v1 = home.run(&["setup", "--tool", "claude-code", "--agent", "old"]);
    assert!(
        v1.err
            .contains("`ouro setup --tool claude-code --agent old`"),
        "{}",
        v1.err
    );
    let vague = home.run(&["setup", "--agent", "ada"]);
    assert_eq!(vague.exit, EXIT_USAGE, "{}", vague.err);
}

#[test]
fn codex_gets_the_agent_and_keeps_an_entry_with_settings_of_its_own() {
    let home = Home::new(&[("codex", CODEX)]);
    let other = json!({"name": "other", "enabled": true,
        "transport": {"type": "stdio", "command": "x", "args": [], "env": null}});
    home.write("servers", &format!("{other}\n"));
    let first = home.setup("codex");
    // v1's exit code for an agent that doesn't answer, with the tool connected all the same.
    assert_eq!(first.exit, EXIT_ERROR, "{}{}", first.out, first.err);
    assert!(first.err.contains("Codex is connected"), "{}", first.err);
    assert!(
        first.err.contains("ouro-v2 up --agent ada"),
        "{}",
        first.err
    );
    let servers = home.read("servers");
    assert!(servers.starts_with(&other.to_string()), "{servers}");
    assert!(
        servers.contains("\"mcp-serve\", \"--agent\", \"ada\""),
        "{servers}"
    );
    home.setup("codex");
    assert_eq!(home.read("servers"), servers);

    let gone = json!({"name": "ouro-ada", "enabled": true, "startup_timeout_sec": 40.0,
        "transport": {"type": "stdio", "command": "/gone/ouro", "env": null,
            "args": ["mcp-serve", "--agent", "ada"]}});
    home.write("servers", &format!("{gone}\n"));
    let left = home.setup("codex");
    assert!(left.err.contains("[mcp_servers.ouro-ada]"), "{}", left.err);
    assert_eq!(home.read("servers"), format!("{gone}\n"));
}

#[test]
fn a_hook_written_for_v1_is_answered_even_where_nothing_else_works() {
    let home = Home::new(&[]);
    // A home that can't be written, and an agent that is gone.
    std::fs::write(home.path().join(".ouro-cli"), "in the way").unwrap();
    for line in [
        &["hook", "post-tool-use", "--agent", "gone"][..],
        &["hook", "session-start", "--agent", "ada"],
        &["hook"],
        &["hook", "--agent"],
    ] {
        let ran = home.run(line);
        assert_eq!(ran.exit, EXIT_DONE, "{line:?}: {}", ran.err);
        assert_eq!(ran.out, "{\"continue\":true}\n");
        assert_eq!(ran.err, "");
    }
    assert!(ouro_cli::hook_answer(&["hook".into(), "--help".into()]).is_none());
}
