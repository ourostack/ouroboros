//! `ouro-v2`: a thin, agent-first CLI over the daemon core.
//!
//! Every command speaks one envelope. `--json` prints it; without it a short human rendering
//! of the same result is printed. Exit codes: 0 done, 1 refused or failed, 2 usage,
//! 3 findings (the command ran and found problems). Nothing is read from environment variables.

use ouro_core::Trust;
use ouro_core::policy::ApprovalAnswer;
use ouro_core::telemetry::NullSink;
use ouro_core::{Clock, ModelExecutor, SystemClock};
use ouro_daemon::{Daemon, DaemonError, SYNTHETIC_PROVIDER, SyntheticModel, TurnRequest};
use ouro_mind::LaneName;
use ouro_providers::{BuildContext, HttpTransport, TransportConfig, UreqTransport, build_executor};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::sync::Arc;

mod serve;

pub const EXIT_DONE: i32 = 0;
pub const EXIT_REFUSED: i32 = 1;
pub const EXIT_USAGE: i32 = 2;
pub const EXIT_FINDINGS: i32 = 3;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Output {
    pub stdout: String,
    pub stderr: String,
    pub exit: i32,
}

struct Flag {
    name: &'static str,
    takes_value: bool,
    description: &'static str,
}

struct Command {
    name: &'static str,
    summary: &'static str,
    /// `read`, `write` or `consequential`.
    effect: &'static str,
    flags: &'static [Flag],
    refusals: &'static [&'static str],
    example: &'static str,
}

const BUNDLE: Flag = Flag {
    name: "bundle",
    takes_value: true,
    description: "Path to the .ouro bundle (default: the current directory)",
};

const fn serve_command(
    name: &'static str,
    summary: &'static str,
    example: &'static str,
) -> Command {
    Command {
        name,
        summary,
        effect: "write",
        flags: SERVE_FLAGS,
        refusals: &[
            "bundle_not_ready",
            "credential_required",
            "provider_unsupported",
            "serve_failed",
        ],
        example,
    }
}

const SERVE_FLAGS: &[Flag] = &[
    BUNDLE,
    Flag {
        name: "lane",
        takes_value: true,
        description: "outward or inner (default: outward)",
    },
    Flag {
        name: "trust",
        takes_value: true,
        description: "Trust granted to the connected client: stranger, acquaintance, friend or family (default: friend)",
    },
    Flag {
        name: "synthetic",
        takes_value: false,
        description: "Use the offline synthetic model instead of the lane's provider",
    },
    Flag {
        name: "credential-file",
        takes_value: true,
        description: "File holding the provider credential (stdin carries the protocol)",
    },
];

const COMMANDS: &[Command] = &[
    Command {
        name: "status",
        summary: "Show whether the bundle is ready and what its arc store holds",
        effect: "read",
        flags: &[BUNDLE],
        refusals: &["bundle_unreadable"],
        example: "ouro-v2 status --bundle ~/AgentBundles/me.ouro --json",
    },
    Command {
        name: "doctor",
        summary: "Check the bundle and name who repairs each problem",
        effect: "read",
        flags: &[BUNDLE],
        refusals: &["bundle_unreadable"],
        example: "ouro-v2 doctor --json",
    },
    Command {
        name: "bundle inspect",
        summary: "List the lanes, senses, psyche files, habits and skills of a bundle",
        effect: "read",
        flags: &[BUNDLE],
        refusals: &["bundle_unreadable"],
        example: "ouro-v2 bundle inspect --json",
    },
    Command {
        name: "migrate-arc",
        summary: "Import a v1 arc/ directory into the v2 SQLite store (idempotent)",
        effect: "write",
        flags: &[BUNDLE],
        refusals: &["bundle_unreadable", "arc_store_error"],
        example: "ouro-v2 migrate-arc --json",
    },
    Command {
        name: "run-turn",
        summary: "Run one turn for a session and keep its history",
        effect: "write",
        flags: &[
            BUNDLE,
            Flag {
                name: "message",
                takes_value: true,
                description: "The user message for this turn (required)",
            },
            Flag {
                name: "session",
                takes_value: true,
                description: "Session id; the same id continues the same conversation (default: cli)",
            },
            Flag {
                name: "lane",
                takes_value: true,
                description: "outward or inner (default: outward)",
            },
            Flag {
                name: "trust",
                takes_value: true,
                description: "stranger, acquaintance, friend or family (default: friend)",
            },
            Flag {
                name: "inbound-key",
                takes_value: true,
                description: "Idempotency key; replaying a key never runs the model twice",
            },
            Flag {
                name: "synthetic",
                takes_value: false,
                description: "Use the offline synthetic model instead of the lane's provider",
            },
            Flag {
                name: "credential-stdin",
                takes_value: false,
                description: "Read the provider credential from stdin",
            },
        ],
        refusals: &[
            "bundle_not_ready",
            "credential_required",
            "provider_unsupported",
            "turn_failed",
        ],
        example: "ouro-v2 run-turn --synthetic --message 'hello' --json",
    },
    Command {
        name: "approve",
        summary: "Answer a pending approval from run-turn, bound to its digest",
        effect: "consequential",
        flags: &[
            BUNDLE,
            Flag {
                name: "session",
                takes_value: true,
                description: "Session id of the waiting turn (required)",
            },
            Flag {
                name: "checkpoint",
                takes_value: true,
                description: "checkpoint_id from the run-turn result (required)",
            },
            Flag {
                name: "digest",
                takes_value: true,
                description: "digest from the run-turn result (required)",
            },
            Flag {
                name: "deny",
                takes_value: false,
                description: "Deny instead of approve",
            },
            Flag {
                name: "trust",
                takes_value: true,
                description: "Your trust level: friend or family (default: friend)",
            },
            Flag {
                name: "synthetic",
                takes_value: false,
                description: "Use the offline synthetic model",
            },
            Flag {
                name: "credential-stdin",
                takes_value: false,
                description: "Read the provider credential from stdin",
            },
        ],
        refusals: &["turn_failed", "approval_not_found", "credential_required"],
        example: "ouro-v2 approve --session s --checkpoint <id> --digest <digest> --json",
    },
    serve_command(
        "mcp-serve",
        "Serve this agent as an MCP 2025-11-25 server over stdio (tools, resources, prompts, app views)",
        "ouro-v2 mcp-serve --bundle ~/AgentBundles/me.ouro --synthetic",
    ),
    serve_command(
        "acp-serve",
        "Serve this agent over the Agent Client Protocol on stdio, so IDEs and agent panes can drive it",
        "ouro-v2 acp-serve --bundle ~/AgentBundles/me.ouro --synthetic",
    ),
    Command {
        name: "help",
        summary: "Describe every command, flag and refusal",
        effect: "read",
        flags: &[],
        refusals: &[],
        example: "ouro-v2 help --json",
    },
];

fn command_json(c: &Command) -> Value {
    json!({
        "name": c.name,
        "summary": c.summary,
        "effect": c.effect,
        "flags": c.flags.iter().map(|f| json!({
            "name": format!("--{}", f.name),
            "takes_value": f.takes_value,
            "description": f.description,
        })).collect::<Vec<_>>(),
        "refusals": c.refusals,
        "example": c.example,
    })
}

pub fn help_json() -> Value {
    json!({
        "name": "ouro-v2",
        "about": "The Ouroboros v2 engine: inspect a bundle, import its arc, run turns.",
        "global_flags": [{"name": "--json", "description": "Print the result as one JSON envelope"}],
        "exit_codes": {
            "0": "done", "1": "refused or failed", "2": "usage error", "3": "findings: it ran and found problems"
        },
        "commands": COMMANDS.iter().map(command_json).collect::<Vec<_>>(),
    })
}

struct Parsed {
    json: bool,
    command: String,
    flags: BTreeMap<String, Option<String>>,
}

struct Usage {
    message: String,
    valid: Vec<String>,
}

fn lookup(words: &[&str]) -> Option<&'static Command> {
    let two = words.iter().take(2).copied().collect::<Vec<_>>().join(" ");
    COMMANDS
        .iter()
        .find(|c| c.name == two)
        .or_else(|| COMMANDS.iter().find(|c| Some(&c.name) == words.first()))
}

fn parse(args: &[String]) -> std::result::Result<Parsed, Usage> {
    let mut json = false;
    let mut words: Vec<&str> = Vec::new();
    let mut raw_flags: Vec<(&str, Option<&str>)> = Vec::new();
    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        if a == "--json" {
            json = true;
        } else if a == "--help" || a == "-h" {
            words = vec!["help"];
        } else if let Some(name) = a.strip_prefix("--") {
            let next = args.get(i + 1).map(String::as_str);
            let takes = COMMANDS
                .iter()
                .flat_map(|c| c.flags.iter())
                .any(|f| f.name == name && f.takes_value);
            if takes && next.is_some_and(|n| !n.starts_with("--")) {
                raw_flags.push((name, next));
                i += 1;
            } else {
                raw_flags.push((name, None));
            }
        } else {
            words.push(a);
        }
        i += 1;
    }
    let all_commands = || {
        COMMANDS
            .iter()
            .map(|c| c.name.to_string())
            .collect::<Vec<_>>()
    };
    if words.is_empty() {
        words = vec!["help"];
    }
    let Some(command) = lookup(&words) else {
        return Err(Usage {
            message: format!("unknown command `{}`", words.join(" ")),
            valid: all_commands(),
        });
    };
    let consumed = command.name.split(' ').count();
    if words.len() > consumed {
        return Err(Usage {
            message: format!("unexpected argument `{}`", words[consumed]),
            valid: vec![command.example.to_string()],
        });
    }
    let mut flags = BTreeMap::new();
    for (name, value) in raw_flags {
        let Some(spec) = command.flags.iter().find(|f| f.name == name) else {
            return Err(Usage {
                message: format!("`{}` does not take --{name}", command.name),
                valid: command
                    .flags
                    .iter()
                    .map(|f| format!("--{}", f.name))
                    .collect(),
            });
        };
        if spec.takes_value && value.is_none() {
            return Err(Usage {
                message: format!("--{name} needs a value"),
                valid: vec![command.example.to_string()],
            });
        }
        flags.insert(name.to_string(), value.map(str::to_string));
    }
    Ok(Parsed {
        json,
        command: command.name.to_string(),
        flags,
    })
}

fn next_step(command: &str, why: &str) -> Value {
    json!({"command": command, "why": why})
}

enum Done {
    Ok {
        data: Value,
        next: Vec<Value>,
        text: String,
    },
    Findings {
        data: Value,
        next: Vec<Value>,
        text: String,
    },
    Refused {
        code: String,
        message: String,
        actor: &'static str,
        repair: String,
        detail: Value,
    },
}

fn refuse(e: &DaemonError, next_actor: &'static str, repair: &str) -> Done {
    let detail = match e {
        DaemonError::BundleNotReady(d) => json!({"diagnostics": d}),
        _ => json!({}),
    };
    Done::Refused {
        code: e.code().into(),
        message: e.to_string(),
        actor: next_actor,
        repair: repair.into(),
        detail,
    }
}

fn flag<'a>(p: &'a Parsed, name: &str) -> Option<&'a str> {
    p.flags.get(name).and_then(|v| v.as_deref())
}

fn has(p: &Parsed, name: &str) -> bool {
    p.flags.contains_key(name)
}

fn parse_trust(p: &Parsed) -> std::result::Result<Trust, Usage> {
    match flag(p, "trust").unwrap_or("friend") {
        "stranger" => Ok(Trust::Stranger),
        "acquaintance" => Ok(Trust::Acquaintance),
        "friend" => Ok(Trust::Friend),
        "family" => Ok(Trust::Family),
        other => Err(Usage {
            message: format!("unknown trust `{other}`"),
            valid: ["stranger", "acquaintance", "friend", "family"]
                .map(String::from)
                .to_vec(),
        }),
    }
}

fn model_for(
    p: &Parsed,
    daemon: &Daemon,
    lane: LaneName,
    stdin: &mut dyn Read,
) -> std::result::Result<Box<dyn ModelExecutor>, Done> {
    let provider = daemon
        .bundle()
        .agent
        .lane(lane)
        .provider
        .clone()
        .unwrap_or_default();
    if has(p, "synthetic") || provider == SYNTHETIC_PROVIDER {
        return Ok(Box::new(SyntheticModel));
    }
    let mut credential = String::new();
    if let Some(path) = flag(p, "credential-file") {
        credential = std::fs::read_to_string(path).unwrap_or_default();
    } else if has(p, "credential-stdin") {
        let _ = stdin.read_to_string(&mut credential);
    }
    let credential = credential.trim();
    if credential.is_empty() {
        return Err(Done::Refused {
            code: "credential_required".into(),
            message: format!("lane `{}` uses provider `{provider}`, which needs a credential", lane.as_str()),
            actor: "agent-runnable",
            repair: "Pipe the credential on stdin and add --credential-stdin, or use --synthetic for an offline check. This milestone does not read the vault.".into(),
            detail: json!({"provider": provider}),
        });
    }
    let settings = ouro_daemon::provider_settings(&provider, credential).map_err(|e| {
        refuse(
            &e,
            "human-choice",
            "Pick a supported provider with `ouro use`.",
        )
    })?;
    let transport: Arc<dyn HttpTransport> =
        Arc::new(UreqTransport::new(&TransportConfig::default()));
    let clock: Arc<dyn Clock> = Arc::new(SystemClock);
    Ok(build_executor(
        settings,
        &BuildContext {
            transport,
            clock,
            sink: Arc::new(NullSink),
        },
    ))
}

fn turn_done(r: ouro_daemon::TurnReport) -> Done {
    let mut next = Vec::new();
    let text = format!("{}: {}", r.status, r.text);
    if let Some(a) = &r.approval {
        next.push(next_step(
            &format!(
                "ouro-v2 approve --session <session> --checkpoint {} --digest {}",
                a["checkpoint_id"].as_str().unwrap_or(""),
                a["digest"].as_str().unwrap_or("")
            ),
            "the turn is waiting for a person to approve exactly this call",
        ));
    } else {
        next.push(next_step(
            "ouro-v2 run-turn --message <next message> --session <same session>",
            "continue the same conversation",
        ));
    }
    Done::Ok {
        data: r.to_json(),
        next,
        text,
    }
}

pub type Stdout = Option<Box<dyn Write + Send>>;

fn execute(p: &Parsed, stdin: &mut dyn Read, stdout: Stdout) -> std::result::Result<Done, Usage> {
    if p.command == "help" {
        return Ok(Done::Ok {
            data: help_json(),
            next: vec![next_step("ouro-v2 status --json", "check a bundle")],
            text: COMMANDS
                .iter()
                .map(|c| format!("{:<16}{}", c.name, c.summary))
                .collect::<Vec<_>>()
                .join("\n"),
        });
    }
    for (command, needed) in [
        ("run-turn", &["message"][..]),
        ("approve", &["session", "checkpoint", "digest"][..]),
    ] {
        let missing: Vec<String> = needed
            .iter()
            .filter(|n| p.command == command && flag(p, n).is_none())
            .map(|n| format!("--{n}"))
            .collect();
        if !missing.is_empty() {
            return Err(Usage {
                message: format!("{command} needs {}", missing.join(", ")),
                valid: COMMANDS
                    .iter()
                    .filter(|c| c.name == command)
                    .map(|c| c.example.to_string())
                    .collect(),
            });
        }
    }
    parse_trust(p)?;
    let lane = match flag(p, "lane").unwrap_or("outward") {
        "outward" => LaneName::Outward,
        "inner" => LaneName::Inner,
        other => {
            return Err(Usage {
                message: format!("unknown lane `{other}`"),
                valid: vec!["outward".into(), "inner".into()],
            });
        }
    };
    let bundle_dir = flag(p, "bundle").unwrap_or(".");
    let daemon = match Daemon::open(bundle_dir) {
        Ok(d) => d,
        Err(e) => {
            return Ok(refuse(
                &e,
                "agent-runnable",
                "Point --bundle at a .ouro directory that contains agent.json.",
            ));
        }
    };
    Ok(match p.command.as_str() {
        "status" => match daemon.status() {
            Ok(data) => {
                let text = format!(
                    "agent {}: {}",
                    data["agent"].as_str().unwrap_or("?"),
                    if data["ready"] == json!(true) {
                        "ready"
                    } else {
                        "not ready"
                    }
                );
                let next = if data["ready"] == json!(true) {
                    vec![next_step(
                        "ouro-v2 run-turn --message <text> --json",
                        "run a turn",
                    )]
                } else {
                    vec![next_step(
                        "ouro-v2 doctor --json",
                        "see what blocks the bundle",
                    )]
                };
                Done::Ok { data, next, text }
            }
            Err(e) => refuse(
                &e,
                "agent-runnable",
                "Run `ouro-v2 migrate-arc` or repair state/ouro.db.",
            ),
        },
        "doctor" => {
            let data = daemon.doctor();
            let ok = data["ok"] == json!(true);
            let text = if ok {
                "no problems found".to_string()
            } else {
                "problems found".to_string()
            };
            let next = vec![next_step(
                "ouro-v2 bundle inspect --json",
                "see the bundle's lanes and files",
            )];
            if ok {
                Done::Ok { data, next, text }
            } else {
                Done::Findings { data, next, text }
            }
        }
        "bundle inspect" => Done::Ok {
            data: daemon.inspect(),
            next: vec![next_step(
                "ouro-v2 doctor --json",
                "check the bundle for problems",
            )],
            text: format!("bundle {}", daemon.bundle().agent.name),
        },
        "migrate-arc" => match daemon.migrate_arc() {
            Ok(receipt) => {
                let inserted: u64 = receipt.inserted.values().sum();
                Done::Ok {
                    text: format!(
                        "imported {inserted} new record(s); {} quarantined",
                        receipt.quarantined.len()
                    ),
                    data: json!({
                        "importer_version": receipt.importer_version,
                        "counts": receipt.counts,
                        "inserted": receipt.inserted,
                        "quarantined": receipt.quarantined,
                        "unknown_kinds": receipt.unknown_kinds,
                        "diagnostics": receipt.diagnostics,
                    }),
                    next: vec![next_step(
                        "ouro-v2 status --json",
                        "see the imported record counts",
                    )],
                }
            }
            Err(e) => refuse(
                &e,
                "agent-runnable",
                "Check the arc/ directory and that no v1 daemon holds its lock.",
            ),
        },
        "run-turn" => {
            let Some(message) = flag(p, "message") else {
                return Err(Usage {
                    message: "run-turn needs --message".into(),
                    valid: vec![COMMANDS[4].example.to_string()],
                });
            };
            let mut req = TurnRequest::new(flag(p, "session").unwrap_or("cli"), message);
            req.lane = lane;
            req.trust = parse_trust(p)?;
            req.inbound_key = flag(p, "inbound-key").map(str::to_string);
            let model = match model_for(p, &daemon, lane, stdin) {
                Ok(m) => m,
                Err(done) => return Ok(done),
            };
            match daemon.run_turn(&req, model.as_ref()) {
                Ok(r) => turn_done(r),
                Err(e) => refuse(
                    &e,
                    "agent-runnable",
                    "Run `ouro-v2 doctor` and fix what it names, then retry.",
                ),
            }
        }
        "approve" => {
            let (Some(session), Some(checkpoint), Some(digest)) =
                (flag(p, "session"), flag(p, "checkpoint"), flag(p, "digest"))
            else {
                return Err(Usage {
                    message: "approve needs --session, --checkpoint and --digest".into(),
                    valid: vec![COMMANDS[5].example.to_string()],
                });
            };
            let answer = ApprovalAnswer {
                checkpoint_id: checkpoint.into(),
                digest: digest.into(),
                approved: !has(p, "deny"),
                actor_trust: parse_trust(p)?,
            };
            let mut req = TurnRequest::new(session, "");
            req.lane = lane;
            let model = match model_for(p, &daemon, lane, stdin) {
                Ok(m) => m,
                Err(done) => return Ok(done),
            };
            match daemon.resume(&req, &answer, model.as_ref()) {
                Ok(r) => turn_done(r),
                Err(e) => refuse(
                    &e,
                    "human-required",
                    "Only a person can approve; re-run the turn to get a fresh approval.",
                ),
            }
        }
        "mcp-serve" | "acp-serve" => {
            let Some(writer) = stdout else {
                return Ok(Done::Refused {
                    code: "serve_failed".into(),
                    message: format!("{} needs the process's stdin and stdout", p.command),
                    actor: "agent-runnable",
                    repair: "Run it as the `ouro-v2` binary from an MCP or ACP client.".into(),
                    detail: json!({}),
                });
            };
            // The credential file keeps stdin free for the protocol.
            let model = match model_for(p, &daemon, lane, &mut std::io::empty()) {
                Ok(m) => m,
                Err(done) => return Ok(done),
            };
            let driver = serve::DaemonDriver::new(daemon, model, lane, parse_trust(p)?);
            let ended = if p.command == "mcp-serve" {
                serve::serve_mcp(driver, stdin, writer)
            } else {
                serve::serve_acp_stdio(&driver, stdin, writer)
            };
            match ended {
                Ok(()) => Done::Ok {
                    data: json!({"served": p.command, "ended": "client closed the stream"}),
                    next: Vec::new(),
                    text: String::new(),
                },
                Err(e) => Done::Refused {
                    code: "serve_failed".into(),
                    message: e.to_string(),
                    actor: "agent-runnable",
                    repair: "Check that the client speaks newline-delimited JSON-RPC on stdio."
                        .into(),
                    detail: json!({}),
                },
            }
        }
        _ => unreachable_command(&p.command),
    })
}

fn unreachable_command(name: &str) -> Done {
    Done::Refused {
        code: "unknown_command".into(),
        message: format!("`{name}` has no handler"),
        actor: "agent-runnable",
        repair: "Run `ouro-v2 help --json`.".into(),
        detail: json!({}),
    }
}

fn envelope(command: &str, done: Done, json_mode: bool) -> Output {
    let (value, exit, text) = match done {
        Done::Ok { data, next, text } => (
            json!({"ok": true, "command": command, "data": data, "next": next}),
            EXIT_DONE,
            text,
        ),
        Done::Findings { data, next, text } => (
            json!({"ok": true, "command": command, "data": data, "next": next, "findings": true}),
            EXIT_FINDINGS,
            text,
        ),
        Done::Refused {
            code,
            message,
            actor,
            repair,
            detail,
        } => (
            json!({"ok": false, "command": command, "error": {
                "code": code, "message": message, "detail": detail,
                "repair": {"actor": actor, "action": repair},
            }}),
            EXIT_REFUSED,
            format!("refused ({code}): {message}\nrepair [{actor}]: {repair}"),
        ),
    };
    render(value, exit, text, json_mode)
}

fn render(value: Value, exit: i32, text: String, json_mode: bool) -> Output {
    let body = if json_mode { value.to_string() } else { text };
    if exit == EXIT_REFUSED || exit == EXIT_USAGE {
        Output {
            stdout: String::new(),
            stderr: format!("{body}\n"),
            exit,
        }
    } else {
        Output {
            stdout: format!("{body}\n"),
            stderr: String::new(),
            exit,
        }
    }
}

/// Runs the CLI over `args` (without the program name); `stdin` is read only for
/// `--credential-stdin`.
pub fn run(args: &[String], stdin: &mut dyn Read) -> Output {
    run_with(args, stdin, None)
}

/// Like [`run`], with the writer the `mcp-serve` and `acp-serve` commands speak their protocol
/// on. A clean end of a served session prints nothing, so stdout carries only protocol bytes.
pub fn run_with(args: &[String], stdin: &mut dyn Read, stdout: Stdout) -> Output {
    let json_mode = args.iter().any(|a| a == "--json");
    let parsed = match parse(args) {
        Ok(p) => p,
        Err(u) => return usage_output(u, json_mode),
    };
    match execute(&parsed, stdin, stdout) {
        Ok(Done::Ok { text, next, .. }) if text.is_empty() && next.is_empty() => Output {
            stdout: String::new(),
            stderr: String::new(),
            exit: EXIT_DONE,
        },
        Ok(done) => envelope(&parsed.command, done, parsed.json),
        Err(u) => usage_output(u, parsed.json),
    }
}

fn usage_output(u: Usage, json_mode: bool) -> Output {
    let value = json!({"ok": false, "error": {
        "code": "usage", "message": u.message, "valid": u.valid,
        "repair": {"actor": "agent-runnable", "action": "Use one of the valid values; `ouro-v2 help --json` lists them."},
    }});
    let text = format!("usage: {}\nvalid: {}", u.message, u.valid.join(", "));
    render(value, EXIT_USAGE, text, json_mode)
}
