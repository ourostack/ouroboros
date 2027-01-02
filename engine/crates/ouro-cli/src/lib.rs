//! `ouro-v2`: Ouro AX-conformant CLI for the Ouroboros v2 engine.
//!
//! Matches `ourostack/ouro-ui-core/rust/ouro-ax` conventions:
//! - `--json` prints one single-line JSON document on stdout (`ax: "outcome/1"` for commands,
//!   Ouro AX catalog manifest for `help --json`), with zero ANSI escape sequences.
//! - Text errors print one single line on stderr naming the concrete fix:
//!   `ouro-v2: <thing>: <problem>. Fix: <fix>.`
//! - Deterministic exit codes: `0` ok, `1` error, `2` usage, `3` findings.
//! - Talks to a live `ouro-daemon` over its bearer-authenticated loopback Control API when
//!   running, or operates directly on the local `.ouro` bundle otherwise.

#![cfg_attr(not(test), deny(clippy::print_stdout, clippy::print_stderr))]

mod acp;
mod auto_update;
pub mod ax;
mod backup_cli;
pub mod bad_release;
mod can_answer;
mod cancel_cli;
pub mod chat;
mod clone_cli;
mod copilot_sign_in;
mod doctor_bluebubbles;
mod doctor_build;
mod doctor_custody;
mod doctor_fix;
mod doctor_fleet;
mod doctor_infra;
mod doctor_opening;
mod doctor_progress;
mod doctor_report;
mod doctor_tell;
mod doctor_tools;
mod early_end;
mod first_backup;
mod flight_cli;
mod hatch;
mod launchd_check;
mod mcp_cli;
mod memory;
mod memory_cli;
#[cfg(unix)]
mod messages_door;
mod minder;
mod models_cli;
mod no_roster;
mod ouro_update;
mod passing_reds;
#[cfg(test)]
#[path = "../../../test-support/patience.rs"]
mod patience;
mod peer_board_cli;
mod previous;
pub mod printing;
mod push_line_check;
mod restart_cli;
mod schema_compatibility;
mod sense_connect;
mod serve;
mod serve_v1;
mod start_fix;
mod startup;
mod sync;
mod time_turns;
mod tryout;
mod undo;
pub mod updater;
#[cfg(unix)]
pub use messages_door::messages_door;

use ax::{
    Audience, AxEffect, AxErrorShape, AxRef, NextStep, OutcomeBuilder, OutcomeHuman, OutcomeState,
    Postcondition, Receipt, TOOL_NAME, did_you_mean, error_line, exit_codes_manifest, next_step,
};
use ouro_arc::{ArcStore, ExportOptions, bundle_db_path};
use ouro_core::policy::ApprovalAnswer;
use ouro_core::{ModelExecutor, OsRng, Trust, random_hex};
use ouro_daemon::control_api::{DaemonPhase, Startup, TurnStream, refused_while_stopping};
use ouro_daemon::credentials::{
    CredentialError, CredentialLookup, CredentialManager, CredentialSource, SECOND_COPILOT,
};
use ouro_daemon::heart::launchd;
use ouro_daemon::nerves::surface_usage::{
    Surface, dropped_usage, ledger_since, step_times, step_times_since, usage_from_counters,
    usage_report,
};
use ouro_daemon::{
    ControlClient, ControlConfig, ControlServer, Daemon, DaemonError, SYNTHETIC_PROVIDER,
    SenseSocketServer, SyntheticModel, TrustSource, TurnRequest, build_sense_host_once_free,
    default_sense_socket_path, nerves::imessage_health, read_descriptor,
};
use ouro_mind::LaneName;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::io::{IsTerminal, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command as ProcessCommand, Stdio};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};
use zeroize::{Zeroize, Zeroizing};

pub use ax::{EXIT_DONE, EXIT_ERROR, EXIT_FINDINGS, EXIT_REFUSED, EXIT_USAGE};

/// Configure database tracking for the executable, without changing library consumers.
pub fn track_installation() -> Result<(), String> {
    schema_compatibility::track()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Output {
    pub stdout: String,
    pub stderr: String,
    pub exit: i32,
}

#[derive(Clone, Copy)]
struct Flag {
    name: &'static str,
    kind: &'static str,
    takes_value: bool,
    required: bool,
    description: &'static str,
    values: &'static [&'static str],
    /// The least and most a `number` flag takes; its value is a whole number in this range.
    range: Option<(u64, u64)>,
    /// What stands for the value in the usage line, when not the flag's own name.
    placeholder: Option<&'static str>,
}

impl Flag {
    const fn str_opt(name: &'static str, description: &'static str) -> Self {
        Self {
            name,
            kind: "string",
            takes_value: true,
            required: false,
            description,
            values: &[],
            range: None,
            placeholder: None,
        }
    }

    const fn str_req(name: &'static str, description: &'static str) -> Self {
        Self {
            name,
            kind: "string",
            takes_value: true,
            required: true,
            description,
            values: &[],
            range: None,
            placeholder: None,
        }
    }

    const fn enum_opt(
        name: &'static str,
        values: &'static [&'static str],
        description: &'static str,
    ) -> Self {
        Self {
            name,
            kind: "enum",
            takes_value: true,
            required: false,
            description,
            values,
            range: None,
            placeholder: None,
        }
    }

    const fn bool_opt(name: &'static str, description: &'static str) -> Self {
        Self {
            name,
            kind: "boolean",
            takes_value: false,
            required: false,
            description,
            values: &[],
            range: None,
            placeholder: None,
        }
    }

    /// The same flag, with `<placeholder>` standing for its value in the usage line.
    const fn shown_as(self, placeholder: &'static str) -> Self {
        Self {
            placeholder: Some(placeholder),
            ..self
        }
    }

    /// An optional whole number from `min` to `max`; the parser refuses anything else.
    const fn number(name: &'static str, min: u64, max: u64, description: &'static str) -> Self {
        Self {
            name,
            kind: "number",
            takes_value: true,
            required: false,
            description,
            values: &[],
            range: Some((min, max)),
            placeholder: None,
        }
    }
}

/// A word a command takes after its name, such as the query of `memory search`.
struct Arg {
    name: &'static str,
    description: &'static str,
    required: bool,
    /// Takes every remaining word, joined with spaces.
    rest: bool,
    /// The command that lists the values this takes, named when it is missing.
    listed_by: Option<&'static str>,
}

struct Command {
    name: &'static str,
    aliases: &'static [&'static str],
    summary: &'static str,
    effect: AxEffect,
    read_only: bool,
    protocol: bool,
    args: &'static [Arg],
    flags: &'static [Flag],
    refusals: &'static [&'static str],
    example: &'static str,
}

const BUNDLE: Flag = Flag::str_opt(
    "bundle",
    "Path to the .ouro bundle (default: the current folder when it is an agent, otherwise the one agent on ouro-v2 in ~/AgentBundles; overrides --agent)",
);
const AGENT: Flag = Flag::str_opt(
    "agent",
    "Agent name to resolve under OURO_AGENT_HOME or ~/AgentBundles/<name>.ouro (overridden by --bundle)",
);
const LANE: Flag = Flag::enum_opt(
    "lane",
    &["outward", "inner"],
    "Provider lane: outward or inner (default: outward)",
);
const TRUST: Flag = Flag::enum_opt(
    "trust",
    &["stranger", "acquaintance", "friend", "own", "family"],
    "Trust level: stranger, acquaintance or friend for a guest, own for the agent's own work, or family (default: own)",
);
const SYNTHETIC: Flag = Flag::bool_opt(
    "synthetic",
    "Use the offline synthetic model instead of the lane's provider",
);
const CRED_STDIN: Flag = Flag::bool_opt(
    "credential-stdin",
    "Read the provider credential from stdin",
);
const CRED_FILE: Flag = Flag::str_opt("credential-file", "File holding the provider credential");
const ALLOW_ENV: Flag = Flag::bool_opt(
    "allow-env",
    "Allow standard provider env var fallback (for headless CI/tests)",
);

const SERVE_MCP_FLAGS: &[Flag] = &[
    BUNDLE,
    AGENT,
    LANE,
    TRUST,
    SYNTHETIC,
    CRED_FILE,
    ALLOW_ENV,
    Flag::str_opt(
        "http",
        "Serve bearer-authenticated Streamable HTTP on a loopback address (e.g. 127.0.0.1:0)",
    ),
    Flag::str_opt(
        "token",
        "Bearer token for --http mode (mints random if omitted)",
    ),
    Flag::str_opt(
        "friend",
        "Friend this server speaks for (id, name or local handle in friends/): v1 tools' turns carry it, at its trust unless --trust is given",
    ),
];

const SERVE_ACP_FLAGS: &[Flag] = &[BUNDLE, AGENT, LANE, TRUST, SYNTHETIC, CRED_FILE, ALLOW_ENV];

const COMMANDS: &[Command] = &[
    Command {
        name: "status",
        aliases: &[],
        summary: "Show which build is running, whether the daemon and bundle are ready and what the arc store holds",
        effect: AxEffect::Private,
        read_only: true,
        protocol: false,
        args: &[],
        flags: &[BUNDLE, AGENT],
        refusals: &["bundle_unreadable", "arc_store_error"],
        example: "ouro-v2 status --bundle ~/AgentBundles/me.ouro --json",
    },
    Command {
        name: "clone",
        aliases: &[],
        summary: "Bring an agent to this computer from its git remote: fetch it, turn its sync on, check that its vault opens, start it, set up its channels from the vault on a Mac, and list what it could do on its other computers and can't do here (`doctor --moved`). Run it again after a stop and it goes on from there",
        effect: AxEffect::Private,
        read_only: false,
        protocol: false,
        args: &[Arg {
            name: "remote",
            description: "The git remote of the agent's bundle, as `git clone` takes it",
            required: true,
            rest: false,
            listed_by: None,
        }],
        flags: &[
            Flag::str_opt(
                "agent",
                "The agent's name here (default: the remote's last part, without .ouro.git)",
            ),
            Flag::bool_opt(
                "stopped-there",
                "Say that no other computer runs the agent any more, when its own notes can't show it. Both would answer if one still does",
            ),
        ],
        refusals: &[
            "agent_json_unwritable",
            "already_here",
            "branch_missing",
            "clone_failed",
            "folder_taken",
            "folder_unwritable",
            "git_missing",
            "key_missing",
            "no_home",
            "not_an_agent",
            "remote_unreachable",
            "runs_on_v1",
            "sync_off_there",
            "vault_locked",
            "vault_unreachable",
            "vault_unusable",
        ],
        example: "ouro-v2 clone https://github.com/you/ada.ouro.git",
    },
    Command {
        name: "up",
        aliases: &[],
        summary: "Start the daemon and check its health. Plain up has the agent start again by itself at sign-in or boot and backs up a new hatchling's files to a private repository on the signed-in GitHub account",
        effect: AxEffect::Private,
        read_only: false,
        protocol: false,
        args: &[],
        flags: &[
            BUNDLE, AGENT,
            Flag::str_opt("addr", "Loopback bind address (default: 127.0.0.1:0)"),
            Flag::str_opt(
                "sense-socket",
                "Unix domain socket path for out-of-process senses (default: <bundle>/state/sense.sock)",
            ),
            Flag::bool_opt(
                "foreground",
                "Run the daemon in the foreground until shutdown instead of detaching",
            ),
            Flag::bool_opt(
                "check",
                "Check whether the daemon can start without starting it; use doctor to check stored credentials",
            ),
            LANE,
            SYNTHETIC,
            CRED_FILE,
            CRED_STDIN,
            ALLOW_ENV,
        ],
        refusals: &[
            "bundle_unreadable",
            "bundle_not_ready",
            "credential_required",
            "provider_unsupported",
            "control_api_error",
        ],
        example: "ouro-v2 up --bundle ~/AgentBundles/me.ouro --synthetic --json",
    },
    Command {
        name: "down",
        aliases: &[],
        summary: "Stop the daemon until `up` or its next automatic start at login or boot. To start it again at once, use restart",
        effect: AxEffect::Private,
        read_only: false,
        protocol: false,
        args: &[],
        flags: &[BUNDLE, AGENT],
        refusals: &[
            "bundle_unreadable",
            "control_api_error",
            "stop_failed",
            "still_running",
            "sense_socket_unconfirmed",
        ],
        example: "ouro-v2 down --bundle ~/AgentBundles/me.ouro --json",
    },
    Command {
        name: "restart",
        aliases: &[],
        summary: "Restart the daemon, and each sense whose code or settings changed, on what is now on disk, or one sense with --sense; safe to run from inside the agent, whose running turns go on after it",
        effect: AxEffect::Private,
        read_only: false,
        protocol: false,
        args: &[],
        flags: &[
            BUNDLE,
            AGENT,
            Flag::str_opt(
                "sense",
                "Restart only this sense, such as mail, and leave the daemon and the other senses running",
            ),
            Flag::str_opt(
                "replacing",
                "Set by the restart this command starts: when the daemon being replaced started",
            ),
        ],
        refusals: &["bundle_unreadable", "restart_failed"],
        example: "ouro-v2 restart --agent me --json",
    },
    Command {
        name: "mind",
        aliases: &[],
        summary: "Look at the daemon from outside it, as the job `up` writes does every minute: one that runs and doesn't answer, or whose timers stopped, three looks running is stopped and started again, and a build that freezes twice in ten minutes is first put back. A daemon that isn't running is left alone. It also undoes a change set with `undo-later` that nobody confirmed",
        effect: AxEffect::Private,
        read_only: false,
        protocol: false,
        args: &[],
        flags: &[
            BUNDLE,
            AGENT,
            Flag::number(
                "wait",
                1,
                120,
                "Seconds the daemon has to answer each look, 1 to 120 (default: 30)",
            ),
        ],
        refusals: &[
            "bundle_unreadable",
            "restart_failed",
            "undo_failed",
            "unsupported_target",
        ],
        example: "ouro-v2 mind --agent me --json",
    },
    Command {
        name: "hatch",
        aliases: &[],
        summary: "Make somebody their own agent on this computer from a file of answers, test its model account, start it and connect their Telegram; run again after a stop, it carries on from there. The file is JSON with agentName, humanName, helpWith, computer, provider and credentials, and can have manner, model and talk",
        effect: AxEffect::Private,
        read_only: false,
        protocol: false,
        args: &[],
        flags: &[
            Flag::str_req(
                "answers",
                "The answers file; the `set-up-an-agent` skill shows one, and so does the error for a file that isn't there",
            ),
            Flag::bool_opt(
                "sign-in",
                "With `github-copilot` and no token: print a code the person types on their phone, wait for them, then set up",
            ),
        ],
        refusals: &[
            "no_home",
            "answers_wrong",
            "other_computer",
            "sign_in_ended",
            "model_not_ready",
            "bundle_exists",
            "bundle_not_made",
            "bundle_unreadable",
            "hatch_unfinished",
        ],
        example: "ouro-v2 hatch --answers ./answers.json --json",
    },
    Command {
        name: "undo-later",
        aliases: &[],
        summary: "Before a change that could cut you off, such as a setting, a restart or the network, set how to undo it. Unless `undo-later keep` confirms the change in time, the undo runs, even with the daemon down, and you are told. After the machine restarts, that waits until its user is logged in",
        effect: AxEffect::Private,
        read_only: false,
        protocol: false,
        args: &[Arg {
            name: "command",
            description: "The shell command that puts things back, quoted as one word. It runs in this folder with this PATH, and again while it fails, so it must be safe to repeat. Leave the daemon out of it: one the change stopped is started again, and one that started with the change is restarted",
            required: true,
            rest: false,
            listed_by: None,
        }],
        flags: &[
            BUNDLE,
            AGENT,
            Flag::str_req(
                "what",
                "The change in a few words, shown when it is confirmed or undone; leave logins out",
            ),
            Flag::number(
                "minutes",
                1,
                undo::MOST_MINUTES,
                "Minutes until it is undone, 1 to 1440 (default: 5)",
            ),
        ],
        refusals: &["bundle_unreadable", "undo_not_set", "unsupported_target"],
        example: "ouro-v2 undo-later \"cp state/agent.json.saved agent.json\" --what \"a new model\"",
    },
    Command {
        name: "undo-later keep",
        aliases: &[],
        summary: "Confirm a change once you have seen it work, so it isn't undone",
        effect: AxEffect::Private,
        read_only: false,
        protocol: false,
        args: &[Arg {
            name: "number",
            description: "The number `undo-later` gave; not needed when only one change waits",
            required: false,
            rest: false,
            listed_by: None,
        }],
        flags: &[BUNDLE, AGENT],
        refusals: &["bundle_unreadable", "undo_not_kept"],
        example: "ouro-v2 undo-later keep 1",
    },
    Command {
        name: "connect-messages",
        aliases: &[],
        summary: "Let agents read this Mac's iMessage and SMS chats with `read_chat`: installs the imsg reader for launchd to start, and says whether macOS lets it read",
        effect: AxEffect::Private,
        read_only: false,
        protocol: false,
        args: &[],
        flags: &[
            Flag::str_opt(
                "for",
                "The one other login on this Mac that may read them too, by its short name: the one your person's agent runs as. It can't send or delete. Without this, no other login can",
            ),
            Flag::str_opt(
                "from",
                "Run in the agent's login: the login on this Mac whose Messages `read_chat` reads too, your person's. That login lets you with `--for`. Changes nothing else",
            ),
        ],
        refusals: &["connect_messages_failed"],
        example: "ouro-v2 connect-messages --for agent --json",
    },
    Command {
        name: "cancel",
        aliases: &[],
        summary: "Stop the turn running in one session at its current step; the daemon and every other turn keep going",
        effect: AxEffect::Private,
        read_only: false,
        protocol: false,
        args: &[],
        flags: &[
            BUNDLE,
            AGENT,
            Flag::str_req(
                "session",
                "The session whose turn to stop; `ouro-v2 status` lists the turns running now",
            ),
        ],
        refusals: &["bundle_unreadable", "turn_not_stopped", "control_api_error"],
        example: "ouro-v2 cancel --agent me --session cli --json",
    },
    Command {
        name: "flight",
        aliases: &[],
        summary: "Say where a flight stands on any airline (times, gates, delays, its incoming plane) and give the call that watches it until it is over",
        effect: AxEffect::Private,
        read_only: true,
        protocol: false,
        args: &[
            Arg {
                name: "flight",
                description: "The flight number, as XY123",
                required: true,
                rest: false,
                listed_by: None,
            },
            Arg {
                name: "date",
                description: "The day it leaves, by the departure airport's calendar, as 2026-12-24",
                required: true,
                rest: false,
                listed_by: None,
            },
        ],
        flags: &[
            BUNDLE,
            AGENT,
            Flag::str_opt("from", "Departure airport, as TPA, for a number that flies several legs"),
            Flag::str_opt("to", "Arrival airport, for a number with several legs from one airport"),
            Flag::str_opt(
                "watch",
                "Keep looking, and print a line only when plans change, until it lands or is cancelled. Takes a name to remember what it said by; the look without this flag gives the whole call to make",
            ),
        ],
        refusals: &[
            "bundle_unreadable",
            "not_a_flight",
            "no_flightbyte_key",
            "flight_not_found",
            "which_leg",
            "watch_ended",
        ],
        example: "ouro-v2 flight XY123 2027-03-04 --from JFK --agent me",
    },
    Command {
        name: "peer-board",
        aliases: &[],
        summary: "Show what each message to an agent in Family carries beside its words (cards, lessons, limits) and what `senses.a2a.keepOffBoard` in agent.json keeps off",
        effect: AxEffect::Private,
        read_only: true,
        protocol: false,
        args: &[],
        flags: &[BUNDLE, AGENT],
        refusals: &["bundle_unreadable"],
        example: "ouro-v2 peer-board --agent me --json",
    },
    Command {
        name: "doctor",
        aliases: &[],
        summary: "Say whether the agent is working for the people who talk to it: one green or red line per sense, its model lanes, stuck work and its bundle, each red line with its fix and who makes it; --all checks every agent in ~/.ouro-cli/fleet.json; --fix makes the safe bundle-hygiene repairs",
        effect: AxEffect::Private,
        read_only: false,
        protocol: false,
        args: &[],
        flags: &[
            BUNDLE,
            AGENT,
            #[cfg(windows)]
            Flag::enum_opt(
                "windows-shell",
                &["install", "uninstall"],
                "With --bundle only: add or remove this copy's AppContainer profile and folder access entry for foreground commands",
            ),
            Flag::bool_opt(
                "probe",
                "Also call each model in each lane's chain (its own and each providerFallback) once, live, with a one-line request, and check Copilot vault backups against /models",
            ),
            Flag::str_opt(
                "sense",
                "Also have this one sense, such as imessage, try the service it stands for, and call no model",
            ),
            Flag::bool_opt(
                "moved",
                "After a move to this machine: try each thing the agent could do before (senses, models, tool servers, Mac-only readers, sign-ins), and list what works here, what doesn't and how to bring it, and what couldn't be tried. Calls the models and starts the tool servers",
            ),
            Flag::bool_opt(
                "all",
                "Check every agent in ~/.ouro-cli/fleet.json where it lives (this machine, or its own ouro-v2 doctor over ssh)",
            ),
            Flag::str_opt(
                "tell",
                "Tell this local v2 agent when its own lines turn red or have stayed green for 3 hours, or the fleet's with --all. One red again sooner for the same problem is counted until the next reminder, unless it is about messages. Reminders after 6 hours skip fixes that need a person or have an open owner in fleet.json. Its bundle keeps state/doctor-said.json",
            ),
            Flag::str_opt(
                "in-hand",
                "With --agent, --owner and --until: say that this red line of that agent, named by its area, is in hand, so nobody is reminded of it before then. It stays red, and another problem is still told. Kept in this machine's fleet.json",
            ),
            Flag::str_opt("owner", "With --in-hand: the task or issue that has it, as track/task or org/repo#123"),
            Flag::str_opt("until", "With --in-hand: when to look again, like 2099-01-31T18:00Z. If the line is still red then, reminders start again"),
            Flag::str_opt("on", "With --in-hand: the machine that agent is on, for one fleet.json doesn't list yet"),
            Flag::bool_opt(
                "fix",
                "Make the safe bundle-hygiene repairs: create state/media and state/senses, make them and the sense tokens private (Unix), and add paused frontmatter to habit files that have none; data.fix lists each repair and every finding left",
            ),
            Flag::bool_opt(
                "progress",
                "Say on stderr which check starts, as a line of JSON with what was found before it, so a doctor that never ends still says where it is",
            ),
            Flag::bool_opt(
                "dry-run",
                "With --fix: list the repairs it would make in data.fix.planned and write nothing",
            ),
        ],
        refusals: &["bundle_unreadable", "fix_failed"],
        example: "ouro-v2 doctor --json",
    },
    Command {
        name: "auth",
        aliases: &[],
        summary: "Store, check, or delete a provider credential in OS keychain or agent vault",
        effect: AxEffect::Private,
        read_only: false,
        protocol: false,
        args: &[],
        flags: &[
            BUNDLE, AGENT,
            Flag::str_req(
                "provider",
                "Provider name (e.g. anthropic, openai, github-copilot)",
            ),
            Flag::bool_opt(
                "check",
                "Look up a credential and its source without showing it or testing the provider",
            ),
            Flag::bool_opt(
                "can-keep",
                "Check that this machine can keep a credential, by storing and removing a made-up one. Needs no agent",
            ),
            Flag::bool_opt("delete", "Remove a local credential or a second Copilot sign-in, not a shared vault credential"),
            Flag::bool_opt(
                "second",
                "With github-copilot: act on the agent's second sign-in, which it uses while GitHub refuses the first. Use one from another app or account, so that one cancelled approval can't end both",
            ),
            Flag::bool_opt(
                "from-vault",
                "Use the provider credential now in the agent's vault on this machine",
            ),
            Flag::bool_opt(
                "replace",
                "With --from-vault: take the vault's API key even when this machine holds a different one, which is then gone",
            ),
            CRED_STDIN,
            CRED_FILE,
            ALLOW_ENV,
        ],
        refusals: &["bundle_unreadable", "credential_error"],
        example: "ouro-v2 auth --provider anthropic --check --json",
    },
    Command {
        name: "models",
        aliases: &[],
        summary: "List the models this agent's own credential can use and which are newer than its lanes; --use <model> moves lanes onto one after it answers a test request on each, and leaves agent.json as it was when it doesn't. A running daemon uses the new model from its next turn. --test asks the models its lanes already have, and changes nothing",
        effect: AxEffect::Private,
        read_only: false,
        protocol: false,
        args: &[],
        flags: &[
            BUNDLE,
            AGENT,
            Flag::str_opt(
                "use",
                "Model to move onto, as the provider lists it (e.g. claude-opus-5.7); tested before agent.json changes",
            )
            .shown_as("model"),
            Flag::enum_opt(
                "lane",
                &["outward", "inner", "both"],
                "With --use: which lane moves (default: each lane on an earlier release of the same model line). With --test: which lane to test (default: both)",
            ),
            Flag::str_opt(
                "provider",
                "With --use: the provider to move onto (default: the moving lane's own). With --test: test only this provider's credential and models",
            ),
            Flag::bool_opt(
                "test",
                "Send each lane's model and fallbacks one short live request with the agent's own credential. Exit 0: all answered; 3: every lane tested still answers, but a model in its chain doesn't; 1: a lane, or the provider asked for, can't answer",
            ),
            Flag::bool_opt(
                "second",
                "With --test alone: ask each Copilot model of the lanes, and web search, with the agent's second sign-in only, even while the first works. A running daemon asks, and doctor then goes by how it went",
            ),
        ],
        refusals: &[
            "bundle_unreadable",
            "models_unavailable",
            "lane_ambiguous",
            "provider_missing",
            "model_not_offered",
            "credential_required",
            "model_test_failed",
            "model_unanswered",
            "agent_json_changed",
            "agent_json_write_failed",
        ],
        example: "ouro-v2 models --agent me --use claude-opus-5.7 --json",
    },
    Command {
        name: "bundle inspect",
        aliases: &[],
        summary: "List the lanes, senses, psyche files, habits, skills, and plugins of a bundle",
        effect: AxEffect::Private,
        read_only: true,
        protocol: false,
        args: &[],
        flags: &[BUNDLE, AGENT],
        refusals: &["bundle_unreadable"],
        example: "ouro-v2 bundle inspect --json",
    },
    Command {
        name: "migrate-arc",
        aliases: &[],
        summary: "Import v1 arc/ into the v2 SQLite store and optionally export git-sync snapshots",
        effect: AxEffect::Private,
        read_only: false,
        protocol: false,
        args: &[],
        flags: &[
            BUNDLE, AGENT,
            Flag::bool_opt(
                "export",
                "Export deterministic arc/ git-sync snapshots after import",
            ),
            Flag::bool_opt(
                "prune-stale",
                "Remove stale v2-exported snapshot files whose records were deleted",
            ),
        ],
        refusals: &["bundle_unreadable", "arc_store_error"],
        example: "ouro-v2 migrate-arc --export --prune-stale --json",
    },
    Command {
        name: "ax usage",
        aliases: &[],
        summary: "Show tool searches and what the agent used afterward, plus calls, errors, retries, abandonments and time to success for tools, commands, skills and prompt sections, least-used first; and how long its steps take",
        effect: AxEffect::Private,
        read_only: true,
        protocol: false,
        args: &[],
        flags: &[
            BUNDLE,
            AGENT,
            Flag::str_opt("days", "Days of usage to count, today included (default: 30)"),
        ],
        refusals: &["bundle_unreadable", "arc_store_error"],
        example: "ouro-v2 ax usage --agent me --days 30 --json",
    },
    Command {
        name: "db compact",
        aliases: &[],
        summary: "Remove old flight events. With --dry-run, show which finished scheduled tasks' saved histories could be shortened",
        effect: AxEffect::Private,
        read_only: false,
        protocol: false,
        args: &[],
        flags: &[
            BUNDLE,
            AGENT,
            Flag::str_opt(
                "retain-days",
                "Days of flight_events history to keep (default: 30)",
            ),
            Flag::str_opt(
                "max-rows",
                "Optional maximum number of flight_events rows to retain after age pruning",
            ),
            Flag::bool_opt("dry-run", "Show what would go from finished scheduled tasks' histories, and change nothing. With --retain-days or --max-rows, show flight events instead"),
            Flag::str_opt("apply-history", "Shorten exactly the histories a --dry-run listed, using the token it gave, with the agent stopped. Leaves flight events alone"),
        ],
        refusals: &["bundle_unreadable", "arc_store_error"],
        example: "ouro-v2 db compact --bundle ~/AgentBundles/me.ouro --dry-run --json",
    },
    Command {
        name: "senses",
        aliases: &[],
        summary: "Inspect configured senses and toggle the non-LLM outbound pause switch",
        effect: AxEffect::Private,
        read_only: false,
        protocol: false,
        args: &[],
        flags: &[
            BUNDLE, AGENT,
            Flag::bool_opt(
                "pause",
                "Pause outbound notices immediately without calling a model",
            ),
            Flag::bool_opt("resume", "Resume outbound notices across senses"),
            Flag::enum_opt(
                "connect",
                &["telegram", "imessage", "teams", "a2a", "mail", "voice"],
                "Set up a channel and restart the agent to take it (telegram: the bot's token on stdin; imessage: BlueBubbles' password on stdin, with --listen; teams: the bot's client secret on stdin, with --listen, --app-id and --allowed-tenant; a2a: with --listen; mail: the mail service's token on stdin, with --listen; voice: the Twilio auth token and OpenAI key as JSON on stdin, with --listen)",
            ),
            Flag::bool_opt(
                "bring",
                "Set up here every channel the agent has on, with the secrets its last computer left in its vault; one stays on another computer that has it until the agent said it stopped there",
            ),
            Flag::bool_opt(
                "stopped-there",
                "With --bring: say that no other computer runs the agent any more, so channels also come from one that went quiet without saying it stopped. Both would answer if one still runs",
            ),
            Flag::str_opt(
                "listen",
                "With --connect a2a, imessage, teams, mail or voice: the address and port on this Mac to listen on",
            ),
            Flag::str_opt(
                "server-url",
                "With --connect imessage: where BlueBubbles answers on this Mac (default: where it did, or http://127.0.0.1:1234). With --connect mail: the mail service (default: the one it has, or https://mail.ouro.bot)",
            ),
            Flag::str_opt(
                "app-id",
                "With --connect teams: the bot's Application (client) ID (default: the one it has)",
            ),
            Flag::str_opt(
                "allowed-tenant",
                "With --connect teams: the Directory (tenant) ID of the organisation whose people it works with (default: the one it has)",
            ),
            Flag::str_opt(
                "public-url",
                "With --connect a2a, teams or voice: the https address that leads there from other machines (default: the one it has; a2a without one is for this Mac only)",
            ),
            Flag::str_opt(
                "may-write",
                "With --connect mail: the addresses and domains the agent may write to, with spaces between, in place of the ones it has; `nobody` for none",
            ),
            Flag::str_opt(
                "account-sid",
                "With --connect voice: the Twilio Account SID (default: the one it has)",
            ),
            Flag::str_opt(
                "number",
                "With --connect voice: which of the account's numbers people call (default: the one it has, or the only free one)",
            ),
            Flag::str_opt(
                "voice",
                "With --connect voice: the OpenAI voice it speaks with (default: the one it has, or cedar)",
            ),
            Flag::str_opt(
                "speech-model",
                "With --connect voice: the OpenAI model that reads its replies aloud (default: the one it has; for a new line, gpt-4o-mini-tts if the key can use it); `none` for the Realtime model",
            ),
            Flag::str_opt(
                "realtime-model",
                "With --connect voice: the OpenAI model that holds calls by itself, so callers don't wait for a turn (default: the one it has; for a new line, gpt-realtime-2.1 if the key can use it); `none` to have a turn write every reply",
            ),
            Flag::bool_opt(
                "rotate-missing-mail-keys",
                "With --connect mail: give the mailbox a new key when the one it has is not on this Mac",
            ),
        ],
        refusals: &["bundle_unreadable", "arc_store_error", "sense_connect_failed"],
        example: "ouro-v2 senses --json",
    },
    Command {
        name: "approvals",
        aliases: &["approve"],
        summary: "List pending digest-bound approvals or decide one with its exact digest",
        effect: AxEffect::Others,
        read_only: false,
        protocol: false,
        args: &[],
        flags: &[
            BUNDLE, AGENT,
            Flag::str_opt(
                "session",
                "Session id of the waiting turn (resolved from checkpoint if omitted)",
            ),
            Flag::str_opt("checkpoint", "checkpoint_id to approve or deny"),
            Flag::str_opt(
                "digest",
                "Exact SHA-256 digest bound to the pending tool call",
            ),
            Flag::bool_opt("deny", "Deny instead of approve"),
            LANE,
            TRUST,
            SYNTHETIC,
            CRED_STDIN,
            CRED_FILE,
            ALLOW_ENV,
        ],
        refusals: &["turn_failed", "approval_not_found", "credential_required"],
        example: "ouro-v2 approvals --json",
    },
    Command {
        name: "mcp-serve",
        aliases: &[],
        summary: "Serve MCP 2025-11-25 (tools, resources, prompts, Composed UI App Views) on stdio or loopback HTTP",
        effect: AxEffect::Private,
        read_only: false,
        protocol: true,
        args: &[],
        flags: SERVE_MCP_FLAGS,
        refusals: &[
            "agent_not_found",
            "bundle_unreadable",
            "bundle_not_ready",
            "credential_required",
            "provider_unsupported",
            "serve_failed",
        ],
        example: "ouro-v2 mcp-serve --agent default --synthetic",
    },
    Command {
        name: "acp-serve",
        aliases: &[],
        summary: "Serve the Agent Client Protocol on stdio so IDEs and agent panes can drive this agent",
        effect: AxEffect::Private,
        read_only: false,
        protocol: true,
        args: &[],
        flags: SERVE_ACP_FLAGS,
        refusals: &[
            "bundle_not_ready",
            "credential_required",
            "provider_unsupported",
            "serve_failed",
        ],
        example: "ouro-v2 acp-serve --bundle ~/AgentBundles/me.ouro --synthetic",
    },
    Command {
        name: "run-turn",
        aliases: &[],
        summary: "Run one journaled turn for a session with built-in tools, sub-agents, and context trimming, and wait until it ends, however long it takes and through a restart of the daemon. The turn uses the agent's live model and is kept in its record, as one with `--synthetic` is too. To time the engine, use `ouro-v2 time-turns`",
        effect: AxEffect::Private,
        read_only: false,
        protocol: false,
        args: &[],
        flags: &[
            BUNDLE,
            AGENT,
            Flag::str_req("message", "The user message for this turn"),
            Flag::str_opt("from", "Claimed sender name; does not identify a friend or change access"),
            Flag::str_opt("why", "Who asked and what they said, shown as unverified caller text"),
            Flag::str_opt(
                "session",
                "Session id; the same id continues the same conversation (default: cli)",
            ),
            LANE,
            TRUST,
            Flag::str_opt(
                "inbound-key",
                "Idempotency key; replaying a key never runs the model twice",
            ),
            Flag::bool_opt(
                "local",
                "Run locally even if ouro-daemon is running for this bundle",
            ),
            Flag::bool_opt(
                "synthetic",
                "Use the offline synthetic model instead of the lane's provider; the turn is still kept in the agent's record",
            ),
            CRED_STDIN,
            CRED_FILE,
            ALLOW_ENV,
        ],
        refusals: &[
            "agent_not_found",
            "bundle_unreadable",
            "bundle_not_ready",
            "credential_required",
            "provider_unsupported",
            "turn_failed",
        ],
        example: "ouro-v2 run-turn --agent default --message 'hello' --json",
    },
    Command {
        name: "time-turns",
        aliases: &[],
        summary: "Time the engine's own part of a reply: sends messages to a throwaway agent with the offline model, says how long they took and deletes it. No real agent is used and no model is paid; needs no bundle",
        effect: AxEffect::Private,
        read_only: false,
        protocol: false,
        args: &[],
        flags: &[Flag::number(
            "count",
            1,
            time_turns::MOST,
            "How many messages to time, one after another, each in a conversation of its own (default: 100)",
        )],
        refusals: &["timing_failed"],
        example: "ouro-v2 time-turns --count 100 --json",
    },
    Command {
        name: "chat",
        aliases: &[],
        summary: "Start an interactive terminal chat REPL (or piped non-TTY loop) with slash commands",
        effect: AxEffect::Private,
        read_only: false,
        protocol: false,
        args: &[],
        flags: &[
            BUNDLE,
            AGENT,
            Flag::str_opt("session", "Session id to start or resume (default: chat)"),
            LANE,
            Flag::enum_opt(
                "trust",
                &["family", "friend"],
                "Trust level for chat turns: family or friend (default: family)",
            ),
            Flag::bool_opt(
                "local",
                "Run turns locally even if ouro-daemon is running for this bundle",
            ),
            SYNTHETIC,
            CRED_FILE,
            ALLOW_ENV,
        ],
        refusals: &[
            "agent_not_found",
            "bundle_unreadable",
            "bundle_not_ready",
            "credential_required",
            "provider_unsupported",
        ],
        example: "ouro-v2 chat --bundle ~/AgentBundles/me.ouro --trust family",
    },
    Command {
        name: "memory search",
        aliases: &[],
        summary: "Search what the agent remembers, and the messages people sent it and it sent on a channel: memories as its look_up tool ranks them before a model reads the closest, then each message that has every word, with who sent it, if known, and the command that prints it whole; secrets redacted. Its answers in a terminal or coding tool aren't searched: `sessions` shows them",
        effect: AxEffect::Private,
        read_only: true,
        protocol: false,
        args: &[Arg {
            name: "query",
            description: "Words to search for; every word after `memory search` is part of it",
            required: true,
            rest: true,
            listed_by: None,
        }],
        flags: &[
            BUNDLE,
            AGENT,
            Flag::enum_opt(
                "kind",
                ouro_arc::MEMORY_KINDS,
                "Search only this kind of memory (default: every kind, and messages)",
            ),
            Flag::number(
                "limit",
                1,
                ouro_arc::MAX_MEMORY_LIMIT as u64,
                "Most memories to show, and most messages, 1 to 30 (default: 10)",
            ),
        ],
        refusals: &["agent_not_found", "bundle_unreadable", "arc_store_error"],
        example: "ouro-v2 memory search coffee order --kind episodes --json",
    },
    Command {
        name: "obligations",
        aliases: &["promises"],
        summary: "List the promises older versions kept, open ones by default, newest first, optionally to one friend, or show one in full. What people ask for now is on desk cards",
        effect: AxEffect::Private,
        read_only: true,
        protocol: false,
        args: &[],
        flags: &[
            BUNDLE,
            AGENT,
            Flag::str_opt(
                "show",
                "Show this promise in full instead of the list: the id the list gives, or its whole `[obligation:…]` tag",
            )
            .shown_as("promise-id"),
            Flag::enum_opt(
                "status",
                &["pending", "closed", "all"],
                "pending (still open), closed or all (default: pending)",
            ),
            Flag::str_opt(
                "friend",
                "Only promises to this friend: a friend id, or a name only one friend has",
            ),
            Flag::str_opt("to", "Alias for --friend").shown_as("friend"),
            Flag::bool_opt("all", "Include closed promises, like --status all"),
            Flag::number(
                "limit",
                1,
                memory_cli::OBLIGATIONS_MAX_LIMIT as u64,
                "Most promises to show, 1 to 200 (default: 30)",
            ),
        ],
        refusals: &[
            "agent_not_found",
            "bundle_unreadable",
            "arc_store_error",
            "friend_not_found",
            "friend_ambiguous",
            "obligation_not_found",
        ],
        example: "ouro-v2 obligations --friend jordan --json",
    },
    Command {
        name: "sessions",
        aliases: &[],
        summary: "List saved sessions with who each is with, message counts and when each changed, or show one's recent messages or one whole message, redacted",
        effect: AxEffect::Private,
        read_only: true,
        protocol: false,
        args: &[Arg {
            name: "session-id",
            description: "Show this saved session, like --show",
            required: false,
            rest: false,
            listed_by: None,
        }],
        flags: &[
            BUNDLE,
            AGENT,
            Flag::str_opt(
                "show",
                "Show this session's most recent messages instead of the list",
            )
            .shown_as("session-id"),
            Flag::str_opt("session", "Alias for --show").shown_as("session-id"),
            Flag::str_opt(
                "message",
                "Print only this message's text, whole and as it was sent, to pipe or pass on",
            )
            .shown_as("message-id"),
            Flag::number(
                "limit",
                1,
                memory_cli::SESSIONS_MAX_LIMIT as u64,
                "Most sessions to list, or with --show most messages to show, 1 to 200 (default: 20)",
            ),
        ],
        refusals: &[
            "agent_not_found",
            "bundle_unreadable",
            "session_not_found",
            "history_unreadable",
            "message_not_found",
            "message_ambiguous",
            "arc_store_error",
        ],
        example: "ouro-v2 sessions --limit 5 --json",
    },
    Command {
        name: "mcp list",
        aliases: &[],
        summary: "Show the agent's MCP servers, Desk's among them, and the tools and arguments each offers",
        effect: AxEffect::Private,
        read_only: true,
        protocol: false,
        args: &[],
        flags: &[BUNDLE, AGENT],
        refusals: &["agent_not_found", "bundle_unreadable"],
        example: "ouro-v2 mcp list --agent me",
    },
    Command {
        name: "mcp updates",
        aliases: &[],
        summary: "Pin one Friends MCP server to its exact version, or let it follow new releases again, as it does by default. A new release is tried before it replaces the running one",
        effect: AxEffect::Private,
        read_only: false,
        protocol: false,
        args: &[Arg {
            name: "server",
            description: "The server's name, as `ouro-v2 mcp list` shows it",
            required: true,
            rest: false,
            listed_by: Some("mcp list"),
        }],
        flags: &[
            BUNDLE,
            AGENT,
            Flag {
                required: true,
                ..Flag::enum_opt(
                    "mode",
                    &["auto", "pinned"],
                    "auto follows published releases; pinned keeps the version in agent.json",
                )
            },
        ],
        refusals: &["agent_not_found", "bundle_unreadable", "mcp_updates_failed"],
        example: "ouro-v2 mcp updates friends --mode auto --agent me",
    },
    Command {
        name: "mcp call",
        aliases: &[],
        summary: "Run one tool on one of the agent's MCP servers and print its answer, with the trust of the turn whose shell it runs in; a tool that needs the person's approval is refused",
        effect: AxEffect::Others,
        read_only: false,
        protocol: false,
        args: &[
            Arg {
                name: "server",
                description: "The server's name, as `ouro-v2 mcp list` shows it",
                required: true,
                rest: false,
                listed_by: Some("mcp list"),
            },
            Arg {
                name: "tool",
                description: "The tool's name on that server",
                required: true,
                rest: false,
                listed_by: Some("mcp list"),
            },
        ],
        flags: &[
            BUNDLE,
            AGENT,
            Flag::str_opt(
                "args",
                "The tool's arguments as one JSON object (default: none)",
            ),
        ],
        refusals: &[
            "agent_not_found",
            "bundle_unreadable",
            "trust_needed",
            "mcp_arguments_invalid",
            "mcp_server_unknown",
            "mcp_server_failed",
            "mcp_tool_unknown",
            "approval_needed",
            "mcp_call_failed",
        ],
        example: "ouro-v2 mcp call desk desk_status --agent me",
    },
    Command {
        name: "friction add",
        aliases: &[],
        summary: "Record friction locally in desk/_friction/ as the agent's report_friction tool does. A maintainer is not guaranteed to receive it; the receipt says whether a worker accepted it.",
        effect: AxEffect::Private,
        read_only: false,
        protocol: false,
        args: &[Arg {
            name: "symptom",
            description: "What got in the way; every word after the flags is part of it",
            required: true,
            rest: true,
            listed_by: None,
        }],
        flags: &[
            BUNDLE,
            AGENT,
            Flag::str_req(
                "component",
                "What it happened in, e.g. sense:imessage, mcp:browser or desk:disk-floor",
            ),
            Flag {
                required: true,
                ..Flag::enum_opt(
                    "severity",
                    &["low", "medium", "high", "critical"],
                    "low (drag), medium, high or critical (broken now)",
                )
            },
            Flag::str_opt(
                "fingerprint",
                "Stable id that groups repeats (default: a hash of component and symptom)",
            ),
            Flag::str_opt("evidence", "A pointer to evidence: a log path, URL or excerpt"),
            Flag::str_opt("suggested-fix", "What would fix it"),
        ],
        refusals: &["agent_not_found", "bundle_unreadable", "friction_write_failed"],
        example: "ouro-v2 friction add --agent me --component desk:disk-floor --severity high --fingerprint desk-disk-floor-stale-lock the disk sweep held its lock for 5 h --json",
    },
    Command {
        name: "backup",
        aliases: &[],
        summary: "Back up the agent's database while it runs: a checked, hashed copy in state/backups/, keeping the newest 7",
        effect: AxEffect::Private,
        read_only: false,
        protocol: false,
        args: &[],
        flags: &[
            BUNDLE,
            AGENT,
            Flag::str_opt(
                "out",
                "Write one backup to this file, or into this folder as ouro-<UTC time>.db, instead of state/backups/; removes no backup",
            )
            .shown_as("path"),
            Flag::number(
                "keep",
                1,
                ouro_arc::MAX_BACKUP_KEEP as u64,
                "Backups state/backups/ keeps, the new one included, 1 to 100 (default: 7)",
            ),
        ],
        refusals: &[
            "agent_not_found",
            "bundle_unreadable",
            "arc_store_error",
            "backup_failed",
            "control_api_error",
        ],
        example: "ouro-v2 backup --keep 14 --json",
    },
    Command {
        name: "backup list",
        aliases: &[],
        summary: "List the backups in state/backups/, newest first, with when each was taken and its size",
        effect: AxEffect::Private,
        read_only: true,
        protocol: false,
        args: &[],
        flags: &[BUNDLE, AGENT],
        refusals: &["agent_not_found", "bundle_unreadable", "backups_unreadable"],
        example: "ouro-v2 backup list --json",
    },
    Command {
        name: "backup verify",
        aliases: &[],
        summary: "Check a backup without changing it: SQLite's integrity check, its SHA-256 and its records; needs no bundle",
        effect: AxEffect::Private,
        read_only: true,
        protocol: false,
        args: &[Arg {
            name: "path",
            description: "The backup file, or the name of one in state/backups/ as `ouro-v2 backup list` shows it",
            required: true,
            rest: false,
            listed_by: Some("backup list"),
        }],
        flags: &[BUNDLE, AGENT],
        refusals: &[
            "agent_not_found",
            "backup_not_found",
            "backup_unreadable",
            "live_database",
        ],
        example: "ouro-v2 backup verify ouro-20261214T103000.123Z.db --json",
    },
    Command {
        name: "update",
        aliases: &[],
        summary: "Check for or install a SHA-256-verified GitHub release, or build and install a commit on origin/main from source; then restart each agent still on an older build, daemon and senses together",
        effect: AxEffect::Private,
        read_only: false,
        protocol: false,
        args: &[],
        flags: &[
            Flag::bool_opt(
                "check",
                "Check for the latest v2-* release and print its SHA-256 without modifying disk",
            ),
            Flag::str_opt(
                "version",
                "Specific v2-* release tag to check or install (e.g. v2-0.1.0)",
            ),
            Flag::bool_opt(
                "from-main",
                "Build and install ouro-v2 and all shipped senses from a clean checkout of any commit on origin/main. Requires --install-dir; excludes --check, --version and --repo",
            ),
            Flag::str_opt(
                "install-dir",
                "Target directory for atomic binary installation (default: directory of current ouro-v2 binary)",
            ),
            Flag::str_opt(
                "repo",
                "GitHub repository in <owner>/<repo> form (default: ourostack/ouroboros)",
            ),
            BUNDLE,
            Flag::bool_opt(
                "at-lull",
                "Set by the launchd job a daemon starts while autoUpdate is on: look for a newer release every half minute, install it as soon as no turn runs in any agent this install starts (at once when it is urgent, and after half a minute anyway, though never during a phone call), restart them, check them and roll back a build that fails. Takes only --bundle, the agent that started it",
            ),
        ],
        refusals: &["unsupported_target", "rate_limited", "checksum_mismatch", "database_incompatible", "update_failed"],
        example: "ouro-v2 update --check --json",
    },
    Command {
        name: "rollback",
        aliases: &[],
        summary: "Go back to the build the last update replaced, then restart each agent onto it; automatic updates wait 7 days, or until you run `ouro-v2 update`. For another release, run `ouro-v2 update --version <tag>`",
        effect: AxEffect::Private,
        read_only: false,
        protocol: false,
        args: &[],
        flags: &[],
        refusals: &["no_previous_build", "rollback_failed"],
        example: "ouro-v2 rollback --json",
    },
    Command {
        name: "help",
        aliases: &[],
        summary: "List every command, or show what one command does and takes (--json for the machine-readable catalog)",
        effect: AxEffect::Private,
        read_only: true,
        protocol: false,
        args: &[Arg {
            name: "command",
            description: "The command to show; leave it out to list them all",
            required: false,
            rest: true,
            listed_by: None,
        }],
        flags: &[],
        refusals: &[],
        example: "ouro-v2 help --json",
    },
];

fn command_input_schema(c: &Command) -> Value {
    let mut properties = serde_json::Map::new();
    let mut required = Vec::new();
    for a in c.args {
        properties.insert(
            a.name.to_string(),
            json!({"type": "string", "description": a.description}),
        );
        if a.required {
            required.push(json!(a.name));
        }
    }
    for f in c.flags {
        let schema_type = match f.kind {
            "boolean" => "boolean",
            "number" => "number",
            _ => "string",
        };
        let mut field = json!({
            "type": schema_type,
            "description": f.description,
        });
        if !f.values.is_empty() {
            field["enum"] = json!(f.values);
        }
        if let Some((min, max)) = f.range {
            field["minimum"] = json!(min);
            field["maximum"] = json!(max);
        }
        if f.required {
            required.push(json!(f.name));
        }
        properties.insert(f.name.to_string(), field);
    }
    json!({
        "type": "object",
        "properties": properties,
        "required": required,
        "additionalProperties": false,
    })
}

/// How `c`'s words are written in its usage line: `<query...>`, `<session-id>`, `[<name>]`.
fn args_usage(c: &Command) -> String {
    c.args
        .iter()
        .map(|a| {
            let word = format!("<{}{}>", a.name, if a.rest { "..." } else { "" });
            if a.required {
                word
            } else {
                format!("[{word}]")
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn flag_usage(f: &Flag) -> String {
    if !f.takes_value {
        format!("--{}", f.name)
    } else if !f.values.is_empty() {
        format!("--{} {}", f.name, f.values.join("|"))
    } else if f.range.is_some() {
        format!("--{} <N>", f.name)
    } else {
        format!("--{} <{}>", f.name, f.placeholder.unwrap_or(f.name))
    }
}

/// `backup list` for `backup`: the commands that begin with `name` and another word.
fn commands_under(name: &str) -> Vec<&'static Command> {
    let start = format!("{name} ");
    COMMANDS
        .iter()
        .filter(|c| c.name.starts_with(&start))
        .collect()
}

fn command_list<'a>(commands: impl IntoIterator<Item = &'a Command>) -> String {
    commands
        .into_iter()
        .map(|c| format!("{:<18}{}", c.name, c.summary))
        .collect::<Vec<_>>()
        .join("\n")
}

/// What one command does and takes, as `up --help` shows it.
fn command_help(c: &Command) -> String {
    let mut takes: Vec<(String, &str)> = c
        .args
        .iter()
        .map(|a| (format!("<{}>", a.name), a.description))
        .collect();
    takes.extend(c.flags.iter().map(|f| (flag_usage(f), f.description)));
    if !c.protocol {
        takes.push(("--json".into(), "Print one line of JSON instead of text"));
    }
    let mut text = format!("{}\n\nUsage: {}\n", c.summary, command_usage(c));
    for (what, does) in takes {
        text.push_str(&format!("\n  {what}\n      {does}"));
    }
    text.push_str(&format!("\n\nExample: {}", c.example));
    let under = commands_under(c.name);
    if !under.is_empty() {
        text.push_str(&format!("\n\nSee also:\n{}", command_list(under)));
    }
    text
}

fn help(topic: Option<&str>) -> std::result::Result<ExecResult, Usage> {
    let Some(topic) = topic else {
        return Ok(ExecResult::Help {
            text: format!(
                "{}\n\nFor what one takes: {TOOL_NAME} <command> --help",
                command_list(COMMANDS)
            ),
            json: help_json(),
        });
    };
    let words: Vec<&str> = topic.split_whitespace().collect();
    // `no_roster` answers v1's commands, so they aren't unknown, but the catalog has no page for them.
    if matches!(words.first(), Some(&("move" | "presence"))) && lookup(&words).is_none() {
        return help(None);
    }
    if let Some((command, _)) = lookup(&words) {
        return Ok(ExecResult::Help {
            text: command_help(command),
            json: command_manifest(command),
        });
    }
    let under = commands_under(words.first().unwrap_or(&""));
    if under.is_empty() {
        return Err(unknown_command(&words));
    }
    Ok(ExecResult::Help {
        json: json!({"commands": under.iter().map(|c| command_manifest(c)).collect::<Vec<_>>()}),
        text: command_list(under),
    })
}

fn command_usage(c: &Command) -> String {
    let mut parts = vec![TOOL_NAME.to_string()];
    parts.extend(c.name.split_whitespace().map(str::to_string));
    if !c.args.is_empty() {
        parts.push(args_usage(c));
    }
    for f in c.flags {
        let token = flag_usage(f);
        if f.required {
            parts.push(token);
        } else {
            parts.push(format!("[{token}]"));
        }
    }
    parts.join(" ")
}

fn command_manifest(c: &Command) -> Value {
    let mut m = json!({
        "name": c.name,
        "aliases": c.aliases,
        "effect": c.effect.as_str(),
        "whoSees": c.effect.who_sees(),
        "readOnly": c.read_only,
        "needsWhy": false,
        "dryRun": c.flags.iter().any(|f| f.name == "dry-run"),
        "runs": true,
        "summary": c.summary,
        "usage": command_usage(c),
        "inputSchema": command_input_schema(c),
        "args": c.args.iter().map(|a| json!({
            "name": a.name,
            "description": a.description,
            "required": a.required,
            "rest": a.rest,
        })).collect::<Vec<_>>(),
        "flags": c.flags.iter().map(|f| {
            let mut flag = json!({
                "name": format!("--{}", f.name),
                "type": f.kind,
                "takes_value": f.takes_value,
                "required": f.required,
                "values": f.values,
                "description": f.description,
            });
            if let Some((min, max)) = f.range {
                flag["minimum"] = json!(min);
                flag["maximum"] = json!(max);
            }
            flag
        }).collect::<Vec<_>>(),
        "refusals": c.refusals,
        "examples": [c.example],
        "example": c.example,
        "hidden": false,
    });
    if c.protocol {
        m["protocol"] = json!(true);
    }
    m
}

/// Machine-readable Ouro AX catalog matching `ourostack/ouro-ui-core/rust/ouro-ax::CliCatalog::help_json`.
pub fn help_json() -> Value {
    json!({
        "tool": TOOL_NAME,
        "name": TOOL_NAME,
        "about": [
            "Ouroboros v2 engine CLI: run the daemon, inspect bundles, manage auth/senses/approvals, run turns, search the agent's memory, promises and sessions, and back up its database."
        ],
        "effects": {
            "private": "Only you see these",
            "others": "Other people see these",
        },
        "global_flags": [
            {"name": "--json", "description": "Print one single-line JSON document on stdout instead of text."},
            {"name": "--help", "description": "Show command help."},
            {"name": "--version", "description": "Print the ouro-v2 version."}
        ],
        "commands": COMMANDS.iter().map(command_manifest).collect::<Vec<_>>(),
        "switches": [],
        "agents": [],
        "personOnly": [],
        "exitCodes": exit_codes_manifest(),
        "voice": [],
        "errorShape": {
            "error": {
                "code": "<slug>",
                "exit": "<exit code>",
                "thing": "<command or flag>",
                "problem": "<what's wrong>",
                "fix": "<exact command or action to run instead, or null>",
                "message": "<thing>: <problem>. Fix: <fix>."
            }
        }
    })
}

struct Parsed {
    json: bool,
    command: String,
    invoked_as: String,
    /// The words after the command's name, by the name of the [`Arg`] each one is.
    args: BTreeMap<String, String>,
    flags: BTreeMap<String, Option<String>>,
    /// The agent the command turned out to be about, for the usage ledger.
    bundle: std::cell::OnceCell<PathBuf>,
    /// The daemon reached by status, independently of whether status itself succeeded.
    status_daemon: std::cell::OnceCell<(ouro_daemon::DaemonDescriptor, bool)>,
}

struct Usage {
    thing: String,
    problem: String,
    fix: String,
    valid: Vec<String>,
}

fn all_command_names() -> Vec<&'static str> {
    COMMANDS
        .iter()
        .flat_map(|c| std::iter::once(c.name).chain(c.aliases.iter().copied()))
        .collect()
}

fn lookup(words: &[&str]) -> Option<(&'static Command, usize)> {
    if words.len() >= 2 {
        let two = format!("{} {}", words[0], words[1]);
        if let Some(c) = COMMANDS
            .iter()
            .find(|c| c.name == two || c.aliases.contains(&two.as_str()))
        {
            return Some((c, 2));
        }
    }
    let first = *words.first()?;
    COMMANDS
        .iter()
        .find(|c| c.name == first || c.aliases.contains(&first))
        .map(|c| (c, 1))
}

fn unknown_command(words: &[&str]) -> Usage {
    let bad = words.join(" ");
    // `memory coffee` reads as `memory search coffee`: the first word names the command.
    let close = did_you_mean(&bad, &all_command_names()).or_else(|| {
        words
            .first()
            .and_then(|first| did_you_mean(first, &all_command_names()))
    });
    let fix = match close {
        Some(s) => {
            format!("run `{TOOL_NAME} {s}` (or `{TOOL_NAME} help --json` to list all commands)")
        }
        None => format!("run `{TOOL_NAME} help --json` to list valid commands"),
    };
    Usage {
        thing: bad.clone(),
        problem: format!("unknown command `{bad}`"),
        fix,
        valid: COMMANDS.iter().map(|c| c.name.to_string()).collect(),
    }
}

fn any_flag_takes_value(name: &str) -> bool {
    COMMANDS
        .iter()
        .flat_map(|c| c.flags.iter())
        .any(|f| f.name == name && f.takes_value)
}

/// What the usage ledger calls every word that isn't a command, so what was typed never lands there.
const UNKNOWN_COMMAND: &str = "unknown-command";

/// The command `args` ask for, or the refusal and the name the usage ledger counts it under.
fn parse(args: &[String]) -> std::result::Result<Parsed, (Usage, &'static str)> {
    let mut json = false;
    let mut help_flag = false;
    let mut version_flag = false;
    let mut words: Vec<&str> = Vec::new();
    let mut raw_flags: Vec<(String, Option<String>)> = Vec::new();
    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        if a == "--json" || a == "--json=true" {
            json = true;
        } else if a == "--help" || a == "-h" {
            help_flag = true;
        } else if (a == "--version" || a == "-V") && words.is_empty() && raw_flags.is_empty() {
            version_flag = true;
        } else if let Some(rest) = a.strip_prefix("--") {
            if let Some((name, val)) = rest.split_once('=') {
                raw_flags.push((name.to_string(), Some(val.to_string())));
            } else {
                let next = args.get(i + 1).map(String::as_str);
                if any_flag_takes_value(rest)
                    && next.is_some_and(|n| !n.starts_with("--") && n != "-h")
                {
                    raw_flags.push((rest.to_string(), next.map(str::to_string)));
                    i += 1;
                } else {
                    raw_flags.push((rest.to_string(), None));
                }
            }
        } else {
            words.push(a);
        }
        i += 1;
    }

    if help_flag {
        let topic = words.strip_prefix(&["help"]).unwrap_or(&words).join(" ");
        return with_known_topic(Parsed {
            bundle: std::cell::OnceCell::new(),
            status_daemon: std::cell::OnceCell::new(),
            json,
            command: "help".into(),
            invoked_as: "help".into(),
            args: (!topic.is_empty())
                .then(|| ("command".to_string(), topic))
                .into_iter()
                .collect(),
            flags: BTreeMap::new(),
        });
    }

    if version_flag && words.is_empty() && raw_flags.is_empty() {
        return Ok(Parsed {
            bundle: std::cell::OnceCell::new(),
            status_daemon: std::cell::OnceCell::new(),
            json,
            command: "version".into(),
            invoked_as: "version".into(),
            args: BTreeMap::new(),
            flags: BTreeMap::new(),
        });
    }

    if words.is_empty() {
        return Ok(Parsed {
            bundle: std::cell::OnceCell::new(),
            status_daemon: std::cell::OnceCell::new(),
            json,
            command: "help".into(),
            invoked_as: "help".into(),
            args: BTreeMap::new(),
            flags: BTreeMap::new(),
        });
    }

    let Some((command, consumed)) = lookup(&words) else {
        return Err((unknown_command(&words), UNKNOWN_COMMAND));
    };
    parse_command(command, consumed, &words, raw_flags, json)
        .map_err(|u| (u, command.name))
        .and_then(with_known_topic)
}

/// Refuses `help` about a command there isn't, here where a refusal still finds the agent whose
/// usage ledger counts it.
fn with_known_topic(p: Parsed) -> std::result::Result<Parsed, (Usage, &'static str)> {
    if p.command == "help" {
        help(p.args.get("command").map(String::as_str)).map_err(|u| (u, "help"))?;
    }
    Ok(p)
}

/// The rest of [`parse`], once `command` is known to be the first `consumed` of `words`.
fn parse_command(
    command: &Command,
    consumed: usize,
    words: &[&str],
    raw_flags: Vec<(String, Option<String>)>,
    json: bool,
) -> std::result::Result<Parsed, Usage> {
    let invoked_as = words[..consumed].join(" ");
    let mut given = words[consumed..].iter().copied();
    let mut args = BTreeMap::new();
    for spec in command.args {
        let value = if spec.rest {
            given.by_ref().collect::<Vec<_>>().join(" ")
        } else {
            given.next().unwrap_or_default().to_string()
        };
        if !value.trim().is_empty() {
            args.insert(spec.name.to_string(), value);
        }
    }
    if let Some(extra) = given.next() {
        // `backup lst` reads as `backup list`: a word after a command that takes none may be one
        // of its own subcommands, misspelt.
        let typed = format!("{} {extra}", command.name);
        let subcommand = did_you_mean(&typed, &all_command_names())
            .filter(|s| s.starts_with(&format!("{} ", command.name)));
        if command.args.is_empty()
            && let Some(s) = subcommand
        {
            return Err(Usage {
                thing: typed.clone(),
                problem: format!("unknown command `{typed}`"),
                fix: format!("run `{TOOL_NAME} {s}`"),
                valid: COMMANDS.iter().map(|c| c.name.to_string()).collect(),
            });
        }
        let problem = if command.args.is_empty() {
            format!("unexpected argument `{extra}`")
        } else {
            format!(
                "`{extra}` is one word too many: it takes {}",
                args_usage(command)
            )
        };
        return Err(Usage {
            thing: command.name.into(),
            problem,
            fix: format!("use `{}`", command.example),
            valid: vec![command.example.to_string()],
        });
    }
    if let Some(spec) = command
        .args
        .iter()
        .find(|a| a.required && !args.contains_key(a.name))
    {
        return Err(missing_arg(command, spec, &raw_flags, json));
    }

    let mut flags = BTreeMap::new();
    let flag_names: Vec<&str> = command.flags.iter().map(|f| f.name).collect();
    for (name, value) in raw_flags {
        let Some(spec) = command.flags.iter().find(|f| f.name == name) else {
            let valid: Vec<String> = command
                .flags
                .iter()
                .map(|f| format!("--{}", f.name))
                .collect();
            let as_arg = command.args.iter().find(|a| names_arg(a, &name));
            let fix = match (did_you_mean(&name, &flag_names), as_arg) {
                (Some(s), _) => format!("use `--{s}` instead of `--{name}`"),
                (None, Some(a)) => format!(
                    "drop `--{name}`: `{}` takes the {} as a word, e.g. `{}`",
                    command.name,
                    a.name.replace('-', " "),
                    command.example
                ),
                (None, None) if !valid.is_empty() => {
                    format!("use one of {}", valid.join(", "))
                }
                (None, None) => format!("remove `--{name}`; `{}` takes no flags", command.name),
            };
            return Err(Usage {
                thing: format!("--{name}"),
                problem: format!("`{}` does not accept --{name}", command.name),
                fix,
                valid,
            });
        };
        if spec.takes_value && value.as_deref().is_none_or(|v| v.is_empty()) {
            let example = if command.name == "restart" && name == "sense" {
                "ouro-v2 restart --sense <name>"
            } else {
                command.example
            };
            return Err(Usage {
                thing: format!("--{name}"),
                problem: format!("--{name} requires a value"),
                fix: format!("pass `--{name} <value>`, e.g. `{example}`"),
                valid: vec![example.to_string()],
            });
        }
        if !spec.values.is_empty()
            && let Some(val) = value.as_deref()
            && !spec.values.contains(&val)
        {
            return Err(Usage {
                thing: format!("--{name}"),
                problem: format!("unknown value `{val}` for --{name}"),
                fix: format!("choose one of: {}", spec.values.join(", ")),
                valid: spec.values.iter().map(|s| (*s).to_string()).collect(),
            });
        }
        if let Some((min, max)) = spec.range
            && let Some(val) = value.as_deref()
            && !val.parse::<u64>().is_ok_and(|n| (min..=max).contains(&n))
        {
            let near = match val.parse::<i128>() {
                Ok(n) if n < i128::from(min) => min,
                _ => max,
            };
            return Err(Usage {
                thing: format!("--{name}"),
                problem: format!("`{val}` is not a whole number from {min} to {max}"),
                fix: format!("pass a whole number from {min} to {max}, e.g. `--{name} {near}`"),
                valid: vec![format!("{min} to {max}")],
            });
        }
        flags.insert(name, value);
    }

    if command.name == "obligations" {
        if let Some(to) = flags.remove("to") {
            if flags.contains_key("friend") {
                return Err(Usage {
                    thing: "--to".into(),
                    problem: "--to and --friend both select a friend".into(),
                    fix: "pass only one of --to and --friend".into(),
                    valid: vec!["--friend <friend>".into()],
                });
            }
            flags.insert("friend".into(), to);
        }
        if let Some(all) = flags.remove("all") {
            if all.is_some() {
                return Err(Usage {
                    thing: "--all".into(),
                    problem: "--all does not take a value".into(),
                    fix: "use --all to include closed promises, or omit it".into(),
                    valid: vec!["--all".into()],
                });
            }
            if flags
                .get("status")
                .is_some_and(|s| s.as_deref() != Some("all"))
            {
                return Err(Usage {
                    thing: "--all".into(),
                    problem: "--all conflicts with --status".into(),
                    fix: "drop --all or use --status all".into(),
                    valid: vec!["--status all".into()],
                });
            }
            flags.insert("status".into(), Some("all".into()));
        }
    }
    if command.name == "sessions" {
        let positional = args.remove("session-id");
        let alias = flags.remove("session").flatten();
        if usize::from(positional.is_some())
            + usize::from(alias.is_some())
            + usize::from(flags.contains_key("show"))
            > 1
        {
            return Err(Usage {
                thing: "sessions".into(),
                problem: "more than one session selector was given".into(),
                fix: "pass one session id, --session or --show".into(),
                valid: vec!["--show <session-id>".into()],
            });
        }
        if let Some(session) = positional.or(alias) {
            flags.insert("show".into(), Some(session));
        }
    }

    // Check required flags declared in the catalog.
    let missing: Vec<&str> = command
        .flags
        .iter()
        .filter(|f| f.required && !flags.contains_key(f.name))
        .map(|f| f.name)
        .collect();
    if !missing.is_empty() {
        let list = missing
            .iter()
            .map(|m| format!("--{m}"))
            .collect::<Vec<_>>()
            .join(", ");
        return Err(Usage {
            thing: command.name.into(),
            problem: format!("{} requires {list}", command.name),
            fix: format!("run `{}`", command.example),
            valid: vec![command.example.to_string()],
        });
    }

    Ok(Parsed {
        bundle: std::cell::OnceCell::new(),
        status_daemon: std::cell::OnceCell::new(),
        json,
        command: command.name.to_string(),
        invoked_as,
        args,
        flags,
    })
}

fn flag<'a>(p: &'a Parsed, name: &str) -> Option<&'a str> {
    p.flags.get(name).and_then(|v| v.as_deref())
}

/// The word given for the command's [`Arg`] called `name`.
fn arg<'a>(p: &'a Parsed, name: &str) -> Option<&'a str> {
    p.args.get(name).map(String::as_str)
}

/// Whether `--flag` names `arg`, as `--session` names `<session-id>`.
fn names_arg(arg: &Arg, flag: &str) -> bool {
    arg.name == flag
        || arg
            .name
            .strip_prefix(flag)
            .is_some_and(|rest| rest.starts_with('-'))
}

/// The refusal for a command run without a word it needs. When the word came as a flag
/// (`backup verify --path x.db`), the fix is the command with the word in its place.
fn missing_arg(
    command: &Command,
    spec: &Arg,
    raw_flags: &[(String, Option<String>)],
    json: bool,
) -> Usage {
    let word = format!("<{}>", spec.name);
    let misplaced = raw_flags.iter().find(|(name, value)| {
        names_arg(spec, name) && value.as_deref().is_some_and(|v| !v.trim().is_empty())
    });
    let fix = match (misplaced, spec.listed_by) {
        (Some((misused, value)), _) => {
            let rest: String = raw_flags
                .iter()
                .filter(|(name, _)| name != misused)
                .map(|(name, value)| match value {
                    Some(value) => format!(" --{name} {}", memory_cli::shell_word(value)),
                    None => format!(" --{name}"),
                })
                .collect();
            format!(
                "give it as a word, not as --{misused}: `{TOOL_NAME} {} {}{rest}{}`",
                command.name,
                memory_cli::shell_word(value.as_deref().unwrap_or_default()),
                if json { " --json" } else { "" }
            )
        }
        (None, Some(lister)) => format!(
            "run `{TOOL_NAME} {lister}` to list them, then `{TOOL_NAME} {} {word}`",
            command.name
        ),
        (None, None) => format!(
            "put the {} after `{}`, e.g. `{}`",
            spec.name.replace('-', " "),
            command.name,
            command.example
        ),
    };
    Usage {
        thing: command.name.into(),
        problem: format!("needs {word}"),
        fix,
        valid: vec![command.example.to_string()],
    }
}

fn has(p: &Parsed, name: &str) -> bool {
    p.flags.contains_key(name)
}

fn parse_trust(p: &Parsed) -> Trust {
    flag(p, "trust")
        .and_then(Trust::parse)
        .unwrap_or(Trust::Own)
}

fn parse_lane(p: &Parsed) -> LaneName {
    match flag(p, "lane").unwrap_or("outward") {
        "inner" => LaneName::Inner,
        _ => LaneName::Outward,
    }
}

const MAX_CREDENTIAL_STDIN_BYTES: usize = 64 * 1024;

fn read_bounded_stdin(stdin: &mut dyn Read) -> std::result::Result<Zeroizing<String>, String> {
    let mut buf = Zeroizing::new(Vec::new());
    stdin
        .take((MAX_CREDENTIAL_STDIN_BYTES as u64) + 1)
        .read_to_end(&mut buf)
        .map_err(|e| format!("failed to read credential from stdin: {e}"))?;
    if buf.len() > MAX_CREDENTIAL_STDIN_BYTES {
        return Err(format!(
            "credential on stdin exceeds maximum size ({MAX_CREDENTIAL_STDIN_BYTES} bytes)"
        ));
    }
    let raw = std::mem::take(&mut *buf);
    match String::from_utf8(raw) {
        Ok(s) => Ok(Zeroizing::new(s)),
        Err(e) => {
            let mut bytes = e.into_bytes();
            bytes.zeroize();
            Err("credential on stdin is not valid UTF-8".into())
        }
    }
}

/// A failure the agent can repair by doing what `fix` says.
pub(crate) fn failure(action: &str, code: &str, problem: String, fix: String) -> OutcomeBuilder {
    OutcomeBuilder::failed(
        action,
        AxErrorShape {
            code: code.into(),
            exit: EXIT_ERROR,
            thing: action.into(),
            problem,
            fix: Some(fix),
            actor: Some("agent-runnable".into()),
            valid: None,
            detail: None,
        },
    )
}

fn connect_messages(named: Option<&str>, from: Option<&str>) -> ExecResult {
    let installed = user_home_dir()
        .filter(|_| cfg!(target_os = "macos"))
        .ok_or_else(|| "Messages chats can only be read on a Mac".to_string())
        .and_then(|home| {
            let run = &ouro_daemon::heart::launchd::system;
            if let Some(from) = from {
                if named.is_some() {
                    return Err("`--for` is run in your person's login and `--from` in the agent's, so give one of them".into());
                }
                return ouro_daemon::hands::messages::read_from(run, &home, from);
            }
            let now = ouro_core::Clock::now_ms(&ouro_core::SystemClock);
            let program = std::env::current_exe().map_err(|e| e.to_string())?;
            ouro_daemon::hands::messages::install(
                run,
                &home,
                ouro_daemon::senses::peers::this_kvm,
                now,
                named,
                &program,
            )
        });
    let (out, text) = match installed {
        Ok(text) => (OutcomeBuilder::done("connect-messages", &text), text),
        Err(problem) => {
            use ouro_daemon::hands::messages::{needs_access, needs_person};
            let person = needs_person(&problem);
            let fix = match needs_access(&problem) {
                true => "`imsg` is installed; give it the access as the problem says, and `read_chat` works from then on".into(),
                false => {
                    let which = match (named, from) {
                        (Some(_), Some(_)) => " --for <login>".into(),
                        (Some(login), None) => format!(" --for {login}"),
                        (None, Some(login)) => format!(" --from {login}"),
                        (None, None) => String::new(),
                    };
                    format!("clear what it names, then run `{TOOL_NAME} connect-messages{which}` again")
                }
            };
            let mut out = failure("connect-messages", "connect_messages_failed", problem, fix);
            if let Some(error) = out.error.as_mut().filter(|_| person) {
                error.actor = Some("human-required".into());
            }
            (out, String::new())
        }
    };
    backup_cli::reply(out, text)
}

fn credential_input_error(action: &str, problem: String) -> OutcomeBuilder {
    OutcomeBuilder::failed(
        action,
        AxErrorShape {
            code: "credential_error".into(),
            exit: EXIT_ERROR,
            thing: action.into(),
            problem,
            fix: Some(format!(
                "pipe a valid UTF-8 credential (at most {MAX_CREDENTIAL_STDIN_BYTES} bytes) to `--credential-stdin`"
            )),
            actor: Some("agent-runnable".into()),
            valid: None,
            detail: None,
        },
    )
}

fn read_credential_lookup(
    p: &Parsed,
    stdin: &mut dyn Read,
) -> std::result::Result<CredentialLookup, String> {
    let inline = if let Some(path) = flag(p, "credential-file") {
        Some((
            std::fs::read_to_string(path).map_err(|error| {
                format!("cannot read provider credential file: {}", error.kind())
            })?,
            CredentialSource::File,
        ))
    } else if has(p, "credential-stdin") {
        let secret = read_bounded_stdin(stdin)?;
        Some((secret.as_str().to_string(), CredentialSource::Stdin))
    } else {
        None
    };
    Ok(CredentialLookup {
        inline,
        allow_env_fallback: has(p, "allow-env"),
        env_override: None,
    })
}

fn daemon_error_outcome(
    action: &str,
    e: &DaemonError,
    actor: &'static str,
    fix: &str,
) -> OutcomeBuilder {
    let detail = match e {
        DaemonError::BundleNotReady(d) => Some(json!({"diagnostics": d})),
        _ => Some(json!({})),
    };
    OutcomeBuilder::failed(
        action,
        AxErrorShape {
            code: e.code().into(),
            exit: EXIT_ERROR,
            thing: action.into(),
            problem: e.to_string(),
            fix: Some(fix.into()),
            actor: Some(actor.into()),
            valid: None,
            detail,
        },
    )
}

fn model_for(
    p: &Parsed,
    daemon: &Daemon,
    lane: LaneName,
    stdin: &mut dyn Read,
) -> std::result::Result<Arc<dyn ModelExecutor>, Box<OutcomeBuilder>> {
    let provider = daemon
        .bundle()
        .agent
        .lane(lane)
        .provider
        .clone()
        .unwrap_or_default();
    if has(p, "synthetic") || provider == SYNTHETIC_PROVIDER {
        return Ok(Arc::new(SyntheticModel));
    }
    let mut lookup = read_credential_lookup(p, stdin)
        .map_err(|problem| Box::new(credential_input_error(&p.command, problem)))?;
    let built = daemon.build_lane_executor(lane, &lookup);
    if let Some((ref mut raw, _)) = lookup.inline {
        raw.zeroize();
    }
    match built {
        Ok(exec) => Ok(exec),
        Err(DaemonError::CredentialRequired { provider }) => Err(Box::new(OutcomeBuilder::failed(
            &p.command,
            AxErrorShape {
                code: "credential_required".into(),
                exit: EXIT_ERROR,
                thing: format!("lane `{}`", lane.as_str()),
                problem: format!("provider `{provider}` needs a credential"),
                fix: Some(format!(
                    "run `{TOOL_NAME} auth --provider {provider} --credential-stdin`, pass `--credential-stdin`, or use `--synthetic`"
                )),
                actor: Some("agent-runnable".into()),
                valid: None,
                detail: Some(json!({"provider": provider})),
            },
        ))),
        Err(e @ DaemonError::UnsupportedProvider(_)) => Err(Box::new(daemon_error_outcome(
            &p.command,
            &e,
            "human-choice",
            "choose a supported provider with `ouro use`",
        ))),
        Err(e) => Err(Box::new(daemon_error_outcome(
            &p.command,
            &e,
            "agent-runnable",
            &format!("run `{TOOL_NAME} doctor --json` and fix the reported lane problem"),
        ))),
    }
}

/// Asks a daemon that answers to pause or resume. It gets as long as any quick request, not the
/// minutes a turn may take.
fn ask_to_pause(client: &ControlClient, pause: bool) -> Result<(), String> {
    client
        .clone()
        .with_turn_timeout(ControlClient::DEFAULT_READ_TIMEOUT)
        .action(if pause { "pause" } else { "resume" }, &json!({}))
        .map(|_| ())
}

type Reach = (ouro_daemon::DaemonDescriptor, ControlClient);

/// Reads a daemon record only when it can be used to contact this bundle's daemon.
fn contact_descriptor(root: &Path) -> Option<ouro_daemon::DaemonDescriptor> {
    let desc = read_descriptor(root)?;
    #[cfg(windows)]
    if !desc.may_contact(root) {
        return None;
    }
    Some(desc)
}

/// The daemon a bundle's `state/daemon.json` names.
pub(crate) enum Reached {
    Live(Box<ouro_daemon::DaemonDescriptor>, ControlClient),
    /// It runs but couldn't serve the request, and why.
    Silent(ouro_daemon::DaemonDescriptor, String),
    /// None runs.
    Gone,
}

impl Reached {
    /// The daemon of the bundle at `root`, given `wait` to answer.
    pub(crate) fn look(root: &Path, wait: Duration) -> Self {
        Self::probe(root, wait).unwrap_or_else(|stopping| {
            let why = format!("the daemon is stopping (pid {})", stopping.pid);
            Self::Silent(*stopping, why)
        })
    }

    /// `status` distinguishes a daemon that explicitly refused new work during shutdown.
    /// Other callers treat it like any daemon that still runs but can't take their request.
    fn probe(root: &Path, wait: Duration) -> Result<Self, Box<ouro_daemon::DaemonDescriptor>> {
        loop {
            let Some(desc) = contact_descriptor(root) else {
                return Ok(Self::Gone);
            };
            let client = ControlClient::from_descriptor(&desc);
            let stopping = client.clone().with_read_timeout(wait).is_stopping();
            let gone = stopping.is_err() && !still_runs(&desc);
            // A probe belongs to the record it read, not the daemon that replaced it meanwhile.
            if read_descriptor(root).as_ref() != Some(&desc) {
                continue;
            }
            return match stopping {
                Ok(false) => Ok(Self::Live(Box::new(desc), client)),
                Ok(true) => Err(Box::new(desc)),
                Err(_) if gone => Ok(Self::Gone),
                Err(why) => {
                    let pid = desc.pid;
                    Ok(Self::Silent(
                        desc,
                        format!("the daemon is running (pid {pid}) but isn't ready: {why}"),
                    ))
                }
            };
        }
    }

    fn live(self) -> Option<Reach> {
        match self {
            Self::Live(desc, client) => Some((*desc, client)),
            _ => None,
        }
    }

    fn available(self) -> Result<Option<Reach>, String> {
        match self {
            Self::Silent(_, why) => Err(why),
            reached => Ok(reached.live()),
        }
    }
}

/// Whether the daemon `desc` names is still there. One that is only slow doesn't refuse a
/// connection; where one is refused, its process id may be another program's by now.
pub(crate) fn still_runs(desc: &ouro_daemon::DaemonDescriptor) -> bool {
    !process_exited(desc) && !nobody_listens(&desc.addr)
}

fn process_exited(desc: &ouro_daemon::DaemonDescriptor) -> bool {
    #[cfg(unix)]
    if desc.process_start_token.is_some() {
        return desc.unix_process_gone();
    }
    #[cfg(windows)]
    if desc.windows_process.is_some() {
        return desc.windows_process_gone();
    }
    !ouro_core::turn::is_os_pid_alive(desc.pid)
}

pub(crate) fn live_client_for(root: &Path) -> Option<Reach> {
    Reached::look(root, ControlClient::DEFAULT_READ_TIMEOUT).live()
}

/// How long a command that only shows how things are gives the daemon before it says it isn't
/// answering. Lane work-stays-on-its-mac chose 2 seconds on 2026-12-24
/// (ourostack/ouroboros#3540), a guess: Slugger asked for an answer straight away, and a health
/// check takes milliseconds.
pub(crate) const SOON: Duration = Duration::from_secs(2);
const _: () = assert!(ouro_arc::DAEMON_STATUS_READ_LIMIT.as_millis() < SOON.as_millis());

/// How long `status` gives a daemon that has just missed [`SOON`] to take the use, and then to say
/// it counted it. A request it took stays with it, to be counted once it gets there. Copilot chose
/// 100 ms on 2026-12-28 (ourostack/ouroboros#4710), a guess: the person has waited long enough.
const LEFT_WITH_A_SILENT_DAEMON: Duration = Duration::from_millis(100);

/// How long a daemon that runs and doesn't answer is waited for. Lane work-stays-on-its-mac chose a
/// minute on 2026-12-24 (ourostack/ouroboros#3529), a guess: a Mac with load averages above 100 took
/// longer than one health check allows, and a person is told within a minute or so.
const ANSWERS_WITHIN: Duration = Duration::from_secs(60);

/// [`live_client_for`] for a command that would do the daemon's work itself: `None` only when no
/// daemon runs. One that runs and is slow is waited for, and an error if it stays silent.
pub(crate) fn daemon_for(
    p: &Parsed,
    root: &Path,
) -> std::result::Result<Option<(ouro_daemon::DaemonDescriptor, ControlClient)>, Box<ExecResult>> {
    wait_for_daemon(root, ANSWERS_WITHIN).map_err(|problem| unavailable(p, root, problem))
}

fn unavailable(p: &Parsed, root: &Path, problem: String) -> Box<ExecResult> {
    let fix = format!(
        "try again when `{TOOL_NAME} status {} --json` shows `data.daemon_running` is false or `data.ready` is true",
        shortest_name(root)
    );
    Box::new(refused(Box::new(failure(
        &p.command,
        "daemon_not_answering",
        problem,
        fix,
    ))))
}

fn wait_for_daemon(
    root: &Path,
    wait: Duration,
) -> std::result::Result<Option<(ouro_daemon::DaemonDescriptor, ControlClient)>, String> {
    let give_up = Instant::now() + wait;
    let mut told = false;
    loop {
        let left = give_up.saturating_duration_since(Instant::now());
        // Looked for each time: a restart puts another daemon in its place.
        let silent = match Reached::look(root, left.max(Duration::from_secs(1))).available() {
            Err(why) => why,
            Ok(None) => match owning_daemon(root) {
                Some(why) => why,
                None => return Ok(None),
            },
            Ok(running) => return Ok(running),
        };
        if Instant::now() >= give_up {
            return Err(silent);
        }
        if !told {
            crate::printing::say_err!("{TOOL_NAME}: {silent}. Waiting for it.");
            told = true;
        }
        std::thread::sleep(Duration::from_millis(500));
    }
}

/// Whether `addr` refuses a connection. A daemon that is only slow doesn't.
pub(crate) fn nobody_listens(addr: &str) -> bool {
    let Ok(addr) = addr.parse() else {
        return true;
    };
    std::net::TcpStream::connect_timeout(&addr, Duration::from_secs(3))
        .is_err_and(|e| e.kind() == std::io::ErrorKind::ConnectionRefused)
}

/// A status count, or `unknown` where the status couldn't read it: never a zero nobody counted.
pub(crate) fn count_or_unknown(value: &Value) -> String {
    value
        .as_u64()
        .map_or_else(|| "unknown".into(), |n| n.to_string())
}

/// Turns, habit runs and sense connections are only in the daemon's memory, so what this process
/// says about them is unknown while the daemon is silent.
fn leave_live_state_unread(status: &mut serde_json::Map<String, Value>) {
    const IN_MEMORY: [&str; 7] = [
        "active_turns",
        "running_habits",
        "running_habits_elsewhere",
        "habit_workers",
        "habits_after_person",
        "habits_held_since_ms",
        "habit_process_waits",
    ];
    for key in IN_MEMORY {
        status.insert(key.into(), Value::Null);
    }
    let senses = status
        .get_mut("senses")
        .and_then(|senses| senses["senses"].as_array_mut());
    for sense in senses.into_iter().flatten() {
        if sense["enabled"] == json!(true) {
            sense["connected"] = Value::Null;
            sense["health"] = Value::Null;
            sense["status"] = json!("unknown");
        }
    }
    if let Some(state) = status.get_mut("state").and_then(Value::as_object_mut) {
        let unread = state.entry("unread").or_insert_with(|| json!([]));
        if let Some(unread) = unread.as_array_mut() {
            unread.extend(IN_MEMORY.map(Value::from));
            unread.push(json!("senses"));
        }
    }
}

/// Fills what a live status ran out of time to read with what this process read of the same
/// database, so only what neither could read stays unknown.
fn fill_unread(status: &mut Value, here: &Value) {
    let Some(parts) = status["state"]["unread"].as_array().cloned() else {
        return;
    };
    let unread_here = |part: &str| {
        let parts = here["state"]["unread"].as_array();
        parts.is_some_and(|parts| parts.iter().any(|p| p == part))
    };
    // Whether one sense is paused also depends on the overall pause, so the two go together.
    let pauses_read = !unread_here("paused") && !unread_here("senses.paused");
    let mut left = Vec::new();
    for part in parts {
        let key = part.as_str().unwrap_or_default();
        match key {
            "paused" | "senses.paused" if pauses_read => {
                status["paused"] = here["paused"].clone();
                status["senses"]["paused"] = here["senses"]["paused"].clone();
                let read = here["senses"]["senses"].as_array();
                let senses = status["senses"]["senses"].as_array_mut();
                for sense in senses.into_iter().flatten() {
                    let same = read.and_then(|all| all.iter().find(|s| s["id"] == sense["id"]));
                    if let Some(same) = same {
                        sense["paused"] = same["paused"].clone();
                    }
                }
            }
            "db_present" if !unread_here(key) => {
                status["state"][key] = here["state"][key].clone();
            }
            "records" => {
                if let Some(read) = here["state"]["records"].as_object() {
                    if status["state"]["records"].is_null() {
                        status["state"]["records"] = json!(read);
                    } else if let Some(counts) = status["state"]["records"].as_object_mut() {
                        for (kind, count) in read {
                            if counts.get(kind).is_none_or(Value::is_null) {
                                counts.insert(kind.clone(), count.clone());
                            }
                        }
                    }
                    if unread_here(key) {
                        left.push(part);
                    }
                } else {
                    left.push(part);
                }
            }
            "pending_approvals" | "running_jobs" | "last_inbound_ms" | "recent_turn_failures"
                if !unread_here(key) =>
            {
                // `last_inbound_ms` is left out when it can't be read: null says nobody wrote.
                if let Some(read) = here.get(key) {
                    status[key] = read.clone();
                }
                if key == "last_inbound_ms" && here["last_inbound_error"].is_string() {
                    status["last_inbound_error"] = here["last_inbound_error"].clone();
                }
            }
            _ => {
                if let Some(kind) = key.strip_prefix("records.")
                    && !unread_here(key)
                    && here["state"]["records"][kind].is_number()
                {
                    if status["state"]["records"][kind].is_null() {
                        status["state"]["records"][kind] = here["state"]["records"][kind].clone();
                    }
                } else {
                    left.push(part);
                }
            }
        }
    }
    if left.is_empty() {
        for key in ["status", "ready", "message"] {
            status[key] = here[key].clone();
        }
        if let Some(state) = status["state"].as_object_mut() {
            state.remove("read_error");
            state.remove("unread");
        }
    } else {
        let names: Vec<&str> = left.iter().filter_map(Value::as_str).collect();
        let message = format!(
            "Agent `{}` was only partly read: {}. Not read: {}.",
            status["agent"].as_str().unwrap_or_default(),
            status["state"]["read_error"].as_str().unwrap_or_default(),
            names.join(", ")
        );
        status["message"] = json!(message);
        status["state"]["unread"] = json!(left);
    }
}

/// What a status's work line adds about the pause.
pub(crate) fn pause_note(status: &Value) -> &'static str {
    match status.get("paused") {
        Some(Value::Bool(true)) => "; paused",
        Some(Value::Null) => "; pause unknown",
        _ => "",
    }
}

/// Why a status is only partly read and which parts it lacks, when it is.
pub(crate) fn partial_line(status: &Value) -> Option<String> {
    let why = status["state"]["read_error"].as_str()?;
    let parts = status["state"]["unread"].as_array().into_iter().flatten();
    let parts: Vec<&str> = parts.filter_map(Value::as_str).collect();
    Some(format!(
        "partial status: {why}; not read: {}",
        parts.join(", ")
    ))
}

pub(crate) fn fill_unread_locally(status: &mut Value, daemon: &Daemon, why: &str) {
    match daemon.status() {
        Ok(here) => fill_unread(status, &here),
        Err(error) => {
            let detail = format!("{why}. This process could not read status: {error}");
            status["state"]["read_error"] = json!(detail);
            status["state"]["retry_error"] = json!(error.to_string());
            status["message"] = json!(partial_line(status));
        }
    }
}

fn live_status(client: &ControlClient) -> Result<Value, String> {
    Ok(status_with_commit(client, client.status()?))
}

fn status_with_commit(client: &ControlClient, mut status: Value) -> Value {
    // Earlier daemons carried their commit only on /health.
    if status["engine"]["commit"].is_null()
        && let Ok(health) = client.health()
    {
        status["engine"]["commit"] = health["engine"]["commit"].clone();
    }
    status
}

/// `doctor --agent <name> --in-hand <area> --owner <ref> --until <time>`. `asked` is one of those
/// flags that was given.
fn doctor_in_hand(p: &Parsed, asked: &str) -> std::result::Result<ExecResult, Usage> {
    let shape = "doctor --agent <name> [--on <machine>, if it runs elsewhere] --in-hand <area> --owner <track/task> --until <time>";
    let refuse = |thing: String, problem: String| Usage {
        thing,
        problem,
        fix: format!("run `{TOOL_NAME} {shape}`"),
        valid: vec![shape.into()],
    };
    if let Some(other) = ["all", "tell", "fix", "dry-run", "probe", "sense", "bundle"]
        .into_iter()
        .find(|o| has(p, o) || flag(p, o).is_some())
    {
        return Err(refuse(
            format!("--{asked}"),
            format!("`--{asked}` can't be combined with `--{other}`"),
        ));
    }
    let need = |name: &str| {
        flag(p, name)
            .ok_or_else(|| refuse(format!("--{name}"), format!("`--{asked}` needs `--{name}`")))
    };
    let ask = doctor_fleet::InHand {
        agent: need("agent")?,
        on: flag(p, "on"),
        what: need("in-hand")?,
        owner: need("owner")?,
        until: need("until")?,
    };
    let home = user_home_dir();
    let path = doctor_fleet::fleet_path(home.as_deref().unwrap_or(Path::new("~")));
    let (outcome, text) = doctor_fleet::in_hand(&path, home.as_deref(), &ask)?;
    Ok(ExecResult::Outcome {
        outcome: Box::new(outcome),
        text,
    })
}

/// `doctor --all`, `doctor --tell <agent>`, or `doctor --agent <name>` for an agent `fleet.json`
/// says lives elsewhere (or on v1). `None` hands the command back to the ordinary one-bundle doctor.
fn doctor_for_fleet(p: &Parsed) -> Option<std::result::Result<ExecResult, Usage>> {
    let home = user_home_dir();
    let path = doctor_fleet::fleet_path(home.as_deref().unwrap_or(Path::new("~")));
    let fleet = doctor_fleet::read_fleet(&path);
    let members = if has(p, "all") {
        match fleet {
            Ok(members) => members,
            Err(problem) => {
                return Some(Err(Usage {
                    thing: "--all".into(),
                    problem,
                    fix: format!(
                        "write {} listing each agent and where it lives, like {{\"agents\": [{{\"agent\": \"slugger\"}}, {{\"agent\": \"ouroboros\", \"ssh\": \"aris-mac-mini\"}}]}}",
                        path.display()
                    ),
                    valid: vec!["--all".into(), "--agent <name>".into()],
                }));
            }
        }
    } else if let Some(agent) = flag(p, "tell") {
        // Its own doctor, where it lives here.
        vec![doctor_fleet::Member::for_self(
            agent,
            flag(p, "bundle"),
            home.as_deref(),
            fleet.as_deref().unwrap_or_default(),
        )]
    } else {
        let name = flag(p, "agent")?;
        let member = doctor_fleet::elsewhere(&fleet.ok()?, name)?.clone();
        if flag(p, "sense").is_some() {
            return Some(Err(Usage {
                thing: "--sense".into(),
                problem: format!("{name} doesn't run on ouro-v2 on this machine"),
                fix: "run this on the machine it runs on, or use `--probe`".into(),
                valid: vec!["--probe".into()],
            }));
        }
        vec![member]
    };
    let infra = if has(p, "all") {
        doctor_fleet::read_infra(&path)
    } else {
        Vec::new()
    };
    let (outcome, text) = doctor_fleet::outcome(
        &members,
        &infra,
        home.as_deref(),
        doctor_fleet::Mode {
            probe: has(p, "probe"),
            fix: has(p, "fix"),
            apart: !has(p, "all"),
        },
        flag(p, "tell"),
    );
    Some(Ok(ExecResult::Outcome {
        outcome: Box::new(outcome),
        text,
    }))
}

/// What [`live_status_for`] learned of a bundle's daemon. Neither field is set when none runs.
#[derive(Default)]
pub(crate) struct LiveStatus {
    /// Its `GET /v1/status`, or only how it and its senses are when it couldn't give that.
    pub status: Option<Value>,
    /// Why a daemon that runs didn't give its status, so what is missing from `status` proves
    /// nothing.
    pub silent: Option<String>,
}

/// The status of the daemon running for this bundle. One that can't read its own database, or is
/// too slow to give all of it, still says how it and its senses are.
pub(crate) fn live_status_for(bundle_root: &Path) -> LiveStatus {
    let (desc, client) = match Reached::look(bundle_root, ControlClient::DEFAULT_READ_TIMEOUT) {
        Reached::Live(desc, client) => (desc, client),
        Reached::Silent(_, why) => {
            return LiveStatus {
                status: None,
                silent: Some(why),
            };
        }
        Reached::Gone => return LiveStatus::default(),
    };
    let why = match live_status(&client) {
        Ok(status) => {
            return LiveStatus {
                status: Some(status),
                silent: None,
            };
        }
        Err(why) => why,
    };
    let status = client
        .health()
        .and_then(|mut health| {
            health["senses"] = client.senses()?;
            Ok(health)
        })
        .ok();
    // A 503 is a daemon with too many callers. Any other error is its answer.
    let answered = why.starts_with("HTTP ") && !why.starts_with("HTTP 503");
    let silent = (!(answered && status.is_some()) && still_runs(&desc)).then(|| {
        let pid = desc.pid;
        format!("the daemon is running (pid {pid}) but didn't give its status: {why}")
    });
    LiveStatus { status, silent }
}

/// How often a turn whose stream broke is looked at again. Lane harness-small-fixes chose two
/// seconds on 2026-12-24, a guess: one small read, and nobody waits long for a turn that ended.
const LOOK_AGAIN: Duration = Duration::from_secs(2);

/// Runs the turn `req` in the live daemon and answers how it ended. The stream stays open for as
/// long as the turn runs. Should it break, as when the daemon restarts, this waits for what is saved
/// of the turn, and never sends the message again: a turn that had failed would run twice.
fn live_turn(
    client: &ControlClient,
    daemon: &Daemon,
    req: &TurnRequest,
    mut body: Value,
) -> Result<Value, String> {
    body["session"] = json!(req.session);
    body["inbound_key"] = json!(req.inbound_key);
    body["unattended"] = json!(true);
    let answered = match client.stream_turn(&body) {
        Ok(TurnStream::Events(mut events)) => loop {
            match events.next() {
                Some(Ok(e)) if e.event == "done" => break Ok(e.data),
                Some(Ok(e)) if e.event == "error" => {
                    let why = e.data.pointer("/error/message").and_then(Value::as_str);
                    return Err(why.unwrap_or("the turn failed").to_string());
                }
                Some(Ok(_)) => {}
                Some(Err(broke)) => break Err(broke),
                None => break Err("the daemon's stream ended before the turn did".into()),
            }
        },
        Ok(TurnStream::Unsupported) => client.post_message(&req.session, &body),
        Err(e) => Err(e),
    };
    let lost = match answered {
        Ok(end) if end["status"] != "in_progress" => return Ok(end),
        Ok(_) => "the turn already runs".to_string(),
        Err(refused) if refused.starts_with("HTTP ") => return Err(refused),
        Err(lost) => lost,
    };
    let mut told = false;
    loop {
        match daemon.turn_end(req) {
            Ok(Some(end)) if end.status == "not_recorded" => return Err(lost),
            Ok(Some(end)) if end.status == "abandoned" => return Err(end.text),
            Ok(Some(end)) => return Ok(end.to_json()),
            Ok(None) if told => {}
            Ok(None) => {
                crate::printing::say_err!(
                    "run-turn: {lost}. Waiting for the turn to end, here or in the next daemon."
                );
                told = true;
            }
            Err(DaemonError::Arc(e)) if e.is_busy() => {}
            Err(e) => return Err(format!("{lost}, and how the turn ended can't be read: {e}")),
        }
        std::thread::sleep(LOOK_AGAIN);
    }
}

/// What a turn's outcome prints: its status and reply, or why it ended early.
fn turn_text(out: &OutcomeBuilder, r: &Value) -> String {
    out.error.as_ref().map_or_else(
        || turn_summary(&out.action, r),
        |e| error_line(TOOL_NAME, e),
    )
}

/// How a turn ended and what it said, and after a decision what became of the call it was about.
fn turn_summary(action: &str, r: &Value) -> String {
    let status = r["status"].as_str().unwrap_or("completed");
    let call = match r["call_ran"].as_bool() {
        Some(true) => " (the call ran)",
        Some(false) => " (the call didn't run)",
        None if action == "approvals" => {
            " (the call was started, but it isn't known whether it took effect)"
        }
        None => "",
    };
    format!("{status}{call}: {}", r["text"].as_str().unwrap_or(""))
}

/// A turn's outcome, a failure when it ended early. Its follow-up commands name the bundle, so
/// running one reaches the same agent.
fn turn_outcome(action: &str, root: &Path, session: &str, r: &Value) -> OutcomeBuilder {
    let status = r["status"].as_str().unwrap_or("completed");
    let text = r["text"].as_str().unwrap_or("");
    let early = match status {
        "cancelled" => "the turn was stopped before it finished",
        "loop_broken" => "the turn repeated itself and was stopped",
        "budget_exceeded" => "the turn reached its token budget",
        "timed_out" => "the turn ran out of time",
        "abandoned" => "the turn was given up",
        _ => "",
    };
    if !early.is_empty() {
        let why = if text.is_empty() { "" } else { ": " };
        let mut out = OutcomeBuilder::failed(
            action,
            AxErrorShape {
                code: format!("turn_{status}"),
                exit: EXIT_ERROR,
                thing: action.into(),
                problem: format!("{early}{why}{text}"),
                fix: Some(format!(
                    "read what it did with `{TOOL_NAME} sessions --bundle {} --show {}` before you ask again",
                    memory_cli::path_word(root),
                    memory_cli::shell_word(session)
                )),
                actor: Some("agent-runnable".into()),
                valid: None,
                detail: None,
            },
        );
        out.data = Some(r.clone());
        return out;
    }
    let mut out = OutcomeBuilder::done(action, turn_summary(action, r));
    out.target = Some(AxRef {
        kind: "conversation".into(),
        id: session.into(),
        name: None,
    });
    out.data = Some(r.clone());
    if let Some(a) = r.get("approval").filter(|v| !v.is_null()) {
        let cp = a["checkpoint_id"].as_str().unwrap_or("");
        let digest = a["digest"].as_str().unwrap_or("");
        let tool = a["tool"].as_str().unwrap_or("tool");
        let resume_cmd = format!(
            "{TOOL_NAME} approvals --bundle {} --session {} --checkpoint {cp} --digest {digest} --json",
            memory_cli::path_word(root),
            memory_cli::shell_word(session)
        );
        out.state = OutcomeState::NeedsHuman;
        out.summary = format!("Turn paused awaiting digest-bound approval for `{tool}`.");
        out.postcondition = Postcondition {
            checked: true,
            holds: Some(false),
            how: "consequential tool suspended in SQLite approval checkpoint".into(),
        };
        out.human = Some(OutcomeHuman {
            reason: format!("A person must approve `{tool}` with its exact digest."),
            resume: next_step(
                resume_cmd.clone(),
                "approve this exact call (add --deny to refuse)",
            ),
        });
        out.next = vec![next_step(
            resume_cmd,
            "approve or deny the pending consequential tool call",
        )];
    } else {
        out.postcondition = Postcondition {
            checked: true,
            holds: Some(true),
            how: "persisted turn history and journaled completion".into(),
        };
        out.next = vec![next_step(
            format!(
                "{TOOL_NAME} run-turn --bundle {} --session {} --message <next> --json",
                memory_cli::path_word(root),
                memory_cli::shell_word(session)
            ),
            "continue the same conversation",
        )];
    }
    out
}

pub type Stdout = Option<Box<dyn Write + Send>>;

enum ExecResult {
    Help {
        text: String,
        json: Value,
    },
    Outcome {
        outcome: Box<OutcomeBuilder>,
        text: String,
    },
    /// Text for a pipe: no newline is added, and what keeps it from being exact goes to stderr.
    Exact {
        outcome: Box<OutcomeBuilder>,
        text: String,
    },
    ProtocolDone,
}

fn refused(outcome: Box<OutcomeBuilder>) -> ExecResult {
    let line = outcome.error.as_ref().map(|e| error_line(TOOL_NAME, e));
    ExecResult::Outcome {
        text: line.unwrap_or_default(),
        outcome,
    }
}

/// After a crash another listener can take the port before the old descriptor is replaced.
fn previous_daemon_exited(root: &Path) -> bool {
    read_descriptor(root).is_some_and(|desc| process_exited(&desc))
}

fn interruption_line(data: &Value) -> Option<String> {
    data["last_interruption"]["summary"]
        .as_str()
        .or_else(|| data["last_interruption_error"].as_str())
        .map(|summary| format!("  last interruption: {summary}"))
}

fn owning_daemon(root: &Path) -> Option<String> {
    Startup::active(root).map(|(pid, phase)| {
        let state = match phase {
            DaemonPhase::Starting => "starting",
            DaemonPhase::Running => "still running",
            DaemonPhase::Stopping => "stopping",
        };
        format!("the daemon is {state} (pid {pid})")
    })
}

fn transition_status(
    daemon: &Daemon,
    agent: String,
    state: &str,
    pid: Option<u32>,
    socket: Option<&str>,
) -> ExecResult {
    let root = daemon.bundle().root();
    let mut text = format!("agent {agent}: daemon is {state}");
    let mut out = OutcomeBuilder::done("status", &text);
    let mut data = json!({
        "agent": agent, "status": state, "ready": false, "daemon_running": state != "starting",
    });
    if let Some(pid) = pid {
        data["pid"] = json!(pid);
    }
    if let Some(sock) = socket {
        data["sense_socket"] = json!(sock);
    }
    daemon.add_last_interruption(&mut data);
    if let Some(line) = interruption_line(&data) {
        text.push('\n');
        text.push_str(&line);
    }
    out.data = Some(data);
    out.target = Some(AxRef {
        kind: "agent".into(),
        id: agent,
        name: None,
    });
    out.next.push(next_step(
        format!("{TOOL_NAME} status {} --json", shortest_name(root)),
        if state == "stopping" {
            "check whether the daemon has stopped"
        } else {
            "check whether the daemon is ready"
        },
    ));
    if let Some(data) = &mut out.data {
        can_answer::settle(data);
    }
    ExecResult::Outcome {
        outcome: Box::new(out),
        text,
    }
}

fn owning_status(daemon: &Daemon, agent: &str) -> Option<ExecResult> {
    let root = daemon.bundle().root();
    let (pid, phase) = Startup::active(root)?;
    let desc = read_descriptor(root);
    let state = match phase {
        DaemonPhase::Starting => "starting",
        DaemonPhase::Stopping => "stopping",
        DaemonPhase::Running if desc.is_none() => "not_answering",
        DaemonPhase::Running => return None,
    };
    Some(transition_status(
        daemon,
        agent.to_string(),
        state,
        Some(pid),
        desc.as_ref().and_then(|d| d.sense_socket.as_deref()),
    ))
}

fn run_up(p: &Parsed, daemon: Daemon, lane: LaneName, stdin: &mut dyn Read) -> ExecResult {
    let root = daemon.bundle().root().to_path_buf();
    let result = start_daemon(p, daemon, lane, stdin);
    if has(p, "foreground")
        && !has(p, "check")
        && let ExecResult::Outcome { outcome, .. } = &result
        && let Some(error) = &outcome.error
    {
        early_end::leave(&root, error);
    }
    result
}

/// The refusal for a sense socket path longer than this system allows.
fn socket_path_refusal(p: &Parsed, root: &Path) -> Option<Box<OutcomeBuilder>> {
    let path = flag(p, "sense-socket")
        .map(PathBuf::from)
        .unwrap_or_else(|| default_sense_socket_path(root));
    let problem = ouro_daemon::sense_bridge::socket_path_too_long(&path)?;
    Some(Box::new(failure(
        "up",
        "control_api_error",
        format!("cannot make the sense socket `{}`: {problem}", path.display()),
        "move the agent to a folder with a shorter path, or pass `--sense-socket <path>` naming a shorter one"
            .into(),
    )))
}

fn start_daemon(p: &Parsed, daemon: Daemon, lane: LaneName, stdin: &mut dyn Read) -> ExecResult {
    let root = daemon.bundle().root().to_path_buf();
    let agent = daemon.bundle().agent.name.clone();
    let explicit_model =
        has(p, "synthetic") || has(p, "credential-stdin") || has(p, "credential-file");
    if has(p, "check") {
        if explicit_model && let Err(o) = model_for(p, &daemon, lane, stdin) {
            return refused(o);
        }
        if let Some(o) = socket_path_refusal(p, &root) {
            return refused(o);
        }
        let text = format!("The daemon for `{agent}` would start.");
        let out = OutcomeBuilder::done("up", &text);
        return ExecResult::Outcome {
            text,
            outcome: Box::new(out),
        };
    }
    let uses_synthetic = has(p, "synthetic")
        || daemon.bundle().agent.lane(lane).provider.as_deref() == Some(SYNTHETIC_PROVIDER);
    // Only an agent kept where agents live changes this machine, never a throwaway or synthetic one.
    let kept = !uses_synthetic
        && agent_folders(env_agent_home().as_deref(), user_home_dir().as_deref())
            .iter()
            .any(|folder| root.parent() == Some(folder.as_path()));
    let minded = || {
        if kept {
            minder::for_up(&root, &agent)
        } else {
            String::new()
        }
    };
    let mut starting = None;
    let give_up = Instant::now() + SOON;
    // A daemon that won the race runs before we see its record, or while we take the lock.
    let won = || {
        let runs = matches!(Startup::active(&root), Some((_, DaemonPhase::Running)));
        let look_again = runs && Instant::now() < give_up;
        if look_again {
            std::thread::sleep(Duration::from_millis(20));
        }
        look_again
    };
    let running = loop {
        let running = if previous_daemon_exited(&root) {
            None
        } else if has(p, "foreground") {
            match Reached::look(&root, SOON).available() {
                Ok(running) => running,
                Err(why) => return *unavailable(p, &root, why),
            }
        } else {
            match daemon_for(p, &root) {
                Ok(running) => running,
                Err(silent) => return *silent,
            }
        };
        if running.is_some() || !has(p, "foreground") || starting.is_some() {
            break running;
        }
        if won() {
            continue;
        }
        if let Some(why) = owning_daemon(&root) {
            return *unavailable(p, &root, why);
        }
        // Another start could have published its descriptor since our first look. Check
        // again with the startup lock held before touching the bundle or the sense socket.
        starting = Some(match Startup::begin(&root) {
            Ok(starting) => starting,
            Err(_) if won() => continue,
            Err(e) => {
                return refused(Box::new(failure(
                    "up",
                    "control_api_error",
                    early_end::no_lock(&root, &e),
                    format!("check `{TOOL_NAME} status` and that state/ is writable"),
                )));
            }
        });
    };
    if running.is_none()
        && let Some(o) = socket_path_refusal(p, &root)
    {
        return refused(o);
    }
    let custom = UP_SETUP.iter().any(|name| has(p, name));
    let managed = kept && !custom && !has(p, "foreground");
    // Before `prepare`, which has systemd start the daemon.
    let asked_ms = early_end::now_ms();
    let (systemd_unit, startup_message) = if managed && startup::valid_name(&agent) {
        startup::prepare(&agent, &root, running.is_some())
    } else {
        (None, String::new())
    };
    let finish = || {
        let minder = minded();
        let backup = managed.then(|| first_backup::for_up(&root)).flatten();
        let said = backup.as_ref().map_or("", |b| b.message.as_str());
        (format!("{startup_message}{minder}{said}"), backup)
    };
    if let Some((desc, _)) = running {
        let (how, backup) = finish();
        let mut out = OutcomeBuilder::done(
            "up",
            format!(
                "Daemon for `{agent}` is already running at http://{}.{how}",
                desc.addr
            ),
        );
        out.target = Some(AxRef {
            kind: "daemon".into(),
            id: agent.clone(),
            name: None,
        });
        out.postcondition = Postcondition {
            checked: true,
            holds: Some(true),
            how: "verified live GET /v1/health on existing loopback control API".into(),
        };
        out.data = Some(json!({
            "agent": agent,
            "pid": desc.pid,
            "addr": desc.addr,
            "url": desc.base_url(),
            "sense_socket": desc.sense_socket,
            "already_running": true,
            "systemd_unit": systemd_unit,
            "startup": startup_message.trim(),
            "first_backup": backup,
        }));
        out.next = vec![
            next_step(
                format!(
                    "{TOOL_NAME} status --bundle {} --json",
                    memory_cli::path_word(&root)
                ),
                "check daemon status",
            ),
            next_step(
                format!(
                    "{TOOL_NAME} down --bundle {} --json",
                    memory_cli::path_word(&root)
                ),
                "stop the daemon",
            ),
        ];
        return ExecResult::Outcome {
            text: format!(
                "daemon {agent} already running at http://{}{}",
                desc.addr,
                after(how.trim_end_matches('.'))
            ),
            outcome: Box::new(out),
        };
    }

    if let Some(mut starting) = starting {
        let mut daemon = daemon.with_trial(auto_update::trial_of(&agent));
        daemon.watch_for_exit();
        if !uses_synthetic {
            prepare_desk(&daemon, DESK_AT_START);
            daemon = daemon.with_desk(user_home_dir());
        }
        #[cfg(windows)]
        if let Err(error) = daemon.observe_commands() {
            return refused(Box::new(daemon_error_outcome(
                "up",
                &error,
                "agent-runnable",
                "check the bundle's foreground job records",
            )));
        }
        daemon.log_provider_events();
        let model = if explicit_model {
            match model_for(p, &daemon, lane, stdin) {
                Ok(m) => m,
                Err(o) => return refused(o),
            }
        } else {
            daemon.deferred_lane_executor(
                lane,
                &CredentialLookup {
                    allow_env_fallback: has(p, "allow-env"),
                    ..CredentialLookup::default()
                },
            )
        };
        let daemon = Arc::new(daemon);
        daemon.log_unread_agent_json_keys();
        let checking = Arc::clone(&daemon);
        std::thread::spawn(move || checking.log_lane_problems());
        let watching = Arc::downgrade(&daemon);
        std::thread::spawn(move || Daemon::watch_for_newer_models(watching));
        ouro_daemon::heart::sign_ins::keep(&daemon);
        sense_connect::keep(&daemon);
        // launchd starts it without the variable that says where else agents are kept.
        let from_launchd = || {
            use ouro_daemon::heart::launchd;
            let agents = launchd::agents_dir();
            launchd::runs_daemon(&launchd::system, &agents, &agent, &root).unwrap_or(false)
        };
        if kept || (cfg!(target_os = "macos") && !uses_synthetic && from_launchd()) {
            ouro_daemon::hands::messages::keep_current(&daemon);
        }
        let not_started = |error: &DaemonError| {
            daemon.finish_run();
            refused(Box::new(daemon_error_outcome(
                "up",
                error,
                "agent-runnable",
                &start_fix::fix(&root, flag(p, "addr"), error),
            )))
        };
        let sense_host = match build_sense_host_once_free(&daemon, &model, lane) {
            Ok(host) => Arc::new(host),
            Err(e) => return not_started(&e),
        };
        if !has(p, "synthetic") {
            sense_host.get_ready_for_files();
        }
        // Before anything can arrive or fall due, so the first turn sees what is still to do. The
        // scheduler's first look sees to the rest.
        daemon.put_old_asks_on_cards();
        ouro_arc::close_state(&root);
        let beating = ouro_daemon::heart::copies::meet(&daemon, Some(&sense_host));
        let custom_sock = flag(p, "sense-socket");
        let sock_path = custom_sock
            .map(PathBuf::from)
            .unwrap_or_else(|| default_sense_socket_path(&root));
        let mut sense_socket_server: Option<SenseSocketServer> = None;
        let mut sense_socket_str: Option<String> = None;
        ouro_daemon::clear_dead_sense_socket(&daemon, &sock_path);
        // The senses launchd runs for this bundle connect to its own socket, so none of them
        // is missing from another one.
        if sock_path == default_sense_socket_path(&root) {
            let senses = daemon.bundle().agent.senses.iter();
            sense_host.expect(senses.filter(|(_, s)| s.enabled).map(|(id, _)| id.clone()));
        }
        match SenseSocketServer::bind_within(
            &sock_path,
            Arc::clone(&sense_host),
            SOCKET_CLOSES_WITHIN,
        ) {
            Ok(srv) => {
                sense_socket_str = Some(srv.path().to_string_lossy().into_owned());
                sense_socket_server = Some(srv);
            }
            Err(e) if e.kind() == std::io::ErrorKind::Unsupported && custom_sock.is_none() => {
                crate::printing::say_err!(
                    "{TOOL_NAME}: no sense can connect, since this computer has no sockets of that kind: {e}"
                );
            }
            Err(e) => {
                let o = OutcomeBuilder::failed(
                    "up",
                    AxErrorShape {
                        code: "control_api_error".into(),
                        exit: EXIT_ERROR,
                        thing: "--sense-socket".into(),
                        problem: format!(
                            "cannot bind sense socket `{}`: {e}",
                            sock_path.display()
                        ),
                        fix: Some(
                            "leave what is at that path and pass `--sense-socket <path>` naming a writable path where nothing exists"
                                .into(),
                        ),
                        actor: Some("agent-runnable".into()),
                        valid: None,
                        detail: None,
                    },
                );
                let text = o
                    .error
                    .as_ref()
                    .map(|s| error_line(TOOL_NAME, s))
                    .unwrap_or_default();
                return ExecResult::Outcome {
                    outcome: Box::new(o),
                    text,
                };
            }
        }
        // Before any turn runs, so a stop leaves none of their commands behind, except those the next
        // daemon waits for.
        daemon.watch_for_stop();
        #[cfg(unix)]
        if let Ok(program) = std::env::current_exe() {
            daemon.start_commands_with(program);
        }
        let bind_addr = flag(p, "addr").unwrap_or("127.0.0.1:0").to_string();
        let server = match ControlServer::start(
            Arc::clone(&daemon),
            model,
            Some((*sense_host).clone()),
            ControlConfig {
                bind_addr,
                bearer_token: None,
                write_descriptor: true,
                default_lane: lane,
                sense_socket: sense_socket_str,
                sense_socket_id: sense_socket_server
                    .as_ref()
                    .and_then(SenseSocketServer::socket_id),
            },
        ) {
            Ok(s) => s,
            Err(e) => {
                if let Some(mut srv) = sense_socket_server {
                    srv.stop();
                }
                return not_started(&e);
            }
        };
        early_end::clear(&root);
        // A service can start this process directly, with no `up` waiting for it to answer.
        let minder = minded();
        if !minder.is_empty() {
            crate::printing::say_err!("{TOOL_NAME}: {}", minder.trim());
        }
        if let Err(e) = starting.set_phase(DaemonPhase::Running) {
            daemon.finish_run();
            return refused(Box::new(failure(
                "up",
                "control_api_error",
                format!("cannot record the running daemon: {e}"),
                format!("check `{TOOL_NAME} status` and that state/ is writable"),
            )));
        }
        let syncing = sync::start(daemon.bundle().root());
        let mut marked_stopping = false;
        let mut phase_error = None;
        while !server.is_stopped() {
            if !marked_stopping && server.is_stopping() {
                marked_stopping = true;
                // It was asked to stop, so however long its last turns take, this isn't an
                // interruption.
                daemon.finish_run();
                phase_error = starting.set_phase(DaemonPhase::Stopping).err();
            }
            std::thread::sleep(Duration::from_millis(50));
            if server.is_left_over() {
                crate::printing::say_err!(
                    "{TOOL_NAME}: a restart let the turns go and never came back; ending so launchd starts the next daemon"
                );
                ouro_daemon::stop_self();
            }
            ouro_daemon::stop_if_told(|| {
                if ouro_daemon::told_by_hand() {
                    daemon.end_commands();
                }
                daemon.finish_run();
                drop(daemon.flush_snapshots_now());
            });
            let _ = daemon.flush_snapshots_if_due();
            daemon.seen_running();
        }
        if !marked_stopping {
            phase_error = starting.set_phase(DaemonPhase::Stopping).err();
        }
        daemon.finish_run();
        // Before what may take a while, so that no turn goes on meanwhile.
        daemon.end_commands();
        if let Some(mut srv) = sense_socket_server {
            srv.stop();
        }
        let _ = daemon.flush_snapshots_now();
        // First, so its descriptor is gone before a next daemon writes its own: sync may take a
        // while to finish its step.
        drop(server);
        syncing.stop();
        drop(beating);
        let _stopped = ouro_daemon::stop_foreground();
        if let Some(e) = phase_error {
            return refused(Box::new(failure(
                "up",
                "control_api_error",
                format!("the daemon stopped but could not record its stopping state: {e}"),
                "check that the bundle's state/ is writable before starting it again".into(),
            )));
        }
        let mut out = OutcomeBuilder::done("up", format!("Daemon for `{agent}` stopped cleanly."));
        out.data = Some(json!({"agent": agent, "stopped": true}));
        return ExecResult::Outcome {
            text: format!("daemon {agent} stopped"),
            outcome: Box::new(out),
        };
    }

    // Background mode: read optional stdin credential once (bounded + zeroized), validate
    // explicit credential input up front, spawn detached `ouro-v2 up --foreground`, and verify `/v1/health`
    // before returning.
    let forwarded_stdin =
        if !uses_synthetic && flag(p, "credential-file").is_none() && has(p, "credential-stdin") {
            match read_bounded_stdin(stdin) {
                Ok(secret) => Some(secret),
                Err(problem) => {
                    let o = credential_input_error("up", problem);
                    let text = o
                        .error
                        .as_ref()
                        .map(|e| error_line(TOOL_NAME, e))
                        .unwrap_or_default();
                    return ExecResult::Outcome {
                        outcome: Box::new(o),
                        text,
                    };
                }
            }
        } else {
            None
        };
    if forwarded_stdin.is_some() || has(p, "credential-file") {
        let checked = match &forwarded_stdin {
            Some(secret) => model_for(
                p,
                &daemon,
                lane,
                &mut std::io::Cursor::new(secret.as_bytes()),
            ),
            None => model_for(p, &daemon, lane, stdin),
        };
        if let Err(o) = checked {
            return refused(o);
        }
    }
    let exe = match std::env::current_exe() {
        Ok(e) => e,
        Err(e) => {
            let o = OutcomeBuilder::failed(
                "up",
                AxErrorShape {
                    code: "spawn_failed".into(),
                    exit: EXIT_ERROR,
                    thing: "up".into(),
                    problem: format!("cannot locate ouro-v2 executable: {e}"),
                    fix: Some(format!("run `{TOOL_NAME} up --foreground` directly")),
                    actor: Some("agent-runnable".into()),
                    valid: None,
                    detail: None,
                },
            );
            let text = o
                .error
                .as_ref()
                .map(|s| error_line(TOOL_NAME, s))
                .unwrap_or_default();
            return ExecResult::Outcome {
                outcome: Box::new(o),
                text,
            };
        }
    };
    // A LaunchAgent has its own arguments, so launchd starts only a daemon nothing else is asked of.
    let by_launchd = if custom || systemd_unit.is_some() {
        Ok(None)
    } else {
        launchd::start(
            &launchd::system,
            &launchd::agents_dir(),
            &agent,
            &root,
            Duration::from_secs(1),
        )
    };
    let how = match &by_launchd {
        Ok(Some(label)) => format!(" launchd runs it, as {label}."),
        Ok(None) => String::new(),
        Err(why) => {
            format!(
                " It runs outside launchd, which won't start it again if it stops, because launchd could not start it: {why}"
            )
        }
    };
    let launch_agent = by_launchd.ok().flatten();
    let spawned = if launch_agent.is_some() || systemd_unit.is_some() {
        Ok(None)
    } else {
        let bg_args = build_background_up_args(p, &root, lane, forwarded_stdin.is_some());
        spawn_detached_daemon(&exe, &bg_args, forwarded_stdin.as_ref())
    };
    drop(forwarded_stdin);
    let child = match spawned {
        Ok(child) => child,
        Err(e) => {
            let o = OutcomeBuilder::failed(
                "up",
                AxErrorShape {
                    code: "spawn_failed".into(),
                    exit: EXIT_ERROR,
                    thing: "up".into(),
                    problem: format!("failed to launch background daemon: {e}"),
                    fix: Some(format!(
                        "run `{TOOL_NAME} up --foreground --bundle {}`",
                        memory_cli::path_word(&root)
                    )),
                    actor: Some("agent-runnable".into()),
                    valid: None,
                    detail: None,
                },
            );
            let text = o
                .error
                .as_ref()
                .map(|s| error_line(TOOL_NAME, s))
                .unwrap_or_default();
            return ExecResult::Outcome {
                outcome: Box::new(o),
                text,
            };
        }
    };
    let mut watch = early_end::Watch::new(&root, asked_ms, child);
    let deadline = Instant::now() + UP_ANSWERS;
    while Instant::now() < deadline {
        if let Some((desc, _)) = live_client_for(&root) {
            let (setup, backup) = finish();
            let how = format!("{how}{setup}");
            let mut out = OutcomeBuilder::done(
                "up",
                format!("Started daemon for `{agent}` at http://{}.{how}", desc.addr),
            );
            out.target = Some(AxRef {
                kind: "daemon".into(),
                id: agent.clone(),
                name: None,
            });
            out.postcondition = Postcondition {
                checked: true,
                holds: Some(true),
                how: "verified GET /v1/health on loopback control API".into(),
            };
            out.data = Some(json!({
                "agent": agent,
                "pid": desc.pid,
                "addr": desc.addr,
                "url": desc.base_url(),
                "sense_socket": desc.sense_socket,
                "already_running": false,
                "launch_agent": launch_agent,
                "systemd_unit": systemd_unit,
                "startup": startup_message.trim(),
                "first_backup": backup,
            }));
            out.next = vec![
                next_step(
                    format!(
                        "{TOOL_NAME} status --bundle {} --json",
                        memory_cli::path_word(&root)
                    ),
                    "check daemon status",
                ),
                next_step(
                    format!(
                        "{TOOL_NAME} down --bundle {} --json",
                        memory_cli::path_word(&root)
                    ),
                    "stop the daemon",
                ),
            ];
            return ExecResult::Outcome {
                text: format!(
                    "daemon {agent} up at http://{} (pid {}){}",
                    desc.addr,
                    desc.pid,
                    after(&how)
                ),
                outcome: Box::new(out),
            };
        }
        if let Some(ended) = watch.ended() {
            let again = match (&launch_agent, &systemd_unit) {
                (Some(label), _) => format!("; launchd starts it again, as {label}"),
                (_, Some(unit)) => {
                    format!("; systemd runs it, as {unit}, and may stop trying if it keeps failing")
                }
                _ => String::new(),
            };
            let error = match ended {
                early_end::Ended::Because(mut error) => {
                    error.problem = format!(
                        "the daemon stopped while starting: {}{again}",
                        error.problem.trim_end_matches('.')
                    );
                    error
                }
                early_end::Ended::Unexplained(exit) => {
                    let how = exit.map_or(String::new(), |exit| format!(" ({exit})"));
                    let inspect = failure(
                        "up",
                        "control_api_error",
                        format!("the daemon stopped while starting{how} and left no reason{again}"),
                        format!(
                            "run `{TOOL_NAME} up --foreground --bundle {}` to see what it says",
                            memory_cli::path_word(&root)
                        ),
                    );
                    return refused(Box::new(inspect));
                }
            };
            return refused(Box::new(OutcomeBuilder::failed("up", error)));
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    let o = OutcomeBuilder::failed(
        "up",
        AxErrorShape {
            code: "control_api_error".into(),
            exit: EXIT_ERROR,
            thing: "up".into(),
            problem: format!(
                "daemon did not report healthy on loopback within {}s",
                UP_ANSWERS.as_secs()
            ),
            fix: Some(format!(
                "run `{TOOL_NAME} doctor --bundle {} --json` or `{TOOL_NAME} up --foreground` to inspect startup",
                memory_cli::path_word(&root)
            )),
            actor: Some("agent-runnable".into()),
            valid: None,
            detail: None,
        },
    );
    let text = o
        .error
        .as_ref()
        .map(|s| error_line(TOOL_NAME, s))
        .unwrap_or_default();
    ExecResult::Outcome {
        outcome: Box::new(o),
        text,
    }
}

/// How long `up` waits for an old daemon's sense socket to go. A stopping daemon removes its record
/// just before it closes that socket, so `up` straight after `down` can find it still in use.
// 5 s: slugger-mini 12-28, far above the 0.07 s a stopping daemon took on Ubuntu; a guess at a busy machine
const SOCKET_CLOSES_WITHIN: Duration = Duration::from_secs(5);

/// `up`'s flags that ask for a daemon other than the one a LaunchAgent runs.
const UP_SETUP: [&str; 7] = [
    "addr",
    "sense-socket",
    "lane",
    "synthetic",
    "credential-file",
    "credential-stdin",
    "allow-env",
];

fn build_background_up_args(
    p: &Parsed,
    root: &Path,
    lane: LaneName,
    forward_credential_stdin: bool,
) -> Vec<String> {
    let mut bg_args: Vec<String> = vec![
        "up".into(),
        "--foreground".into(),
        "--bundle".into(),
        root.to_string_lossy().into_owned(),
        "--lane".into(),
        lane.as_str().into(),
    ];
    if let Some(addr) = flag(p, "addr") {
        bg_args.push("--addr".into());
        bg_args.push(addr.into());
    }
    if let Some(sock) = flag(p, "sense-socket") {
        bg_args.push("--sense-socket".into());
        bg_args.push(sock.into());
    }
    if has(p, "synthetic") {
        bg_args.push("--synthetic".into());
    }
    if has(p, "allow-env") {
        bg_args.push("--allow-env".into());
    }
    if let Some(cf) = flag(p, "credential-file") {
        bg_args.push("--credential-file".into());
        bg_args.push(cf.into());
    } else if forward_credential_stdin {
        bg_args.push("--credential-stdin".into());
    }
    bg_args
}

#[cfg(any(windows, test))]
fn windows_quote_args(args: &[String]) -> String {
    args.iter()
        .map(|arg| {
            if !arg.is_empty() && !arg.chars().any(|c| matches!(c, ' ' | '\t' | '"')) {
                return arg.clone();
            }
            let mut out = String::from("\"");
            let mut backslashes = 0usize;
            for ch in arg.chars() {
                if ch == '\\' {
                    backslashes += 1;
                } else if ch == '"' {
                    for _ in 0..(backslashes * 2 + 1) {
                        out.push('\\');
                    }
                    out.push('"');
                    backslashes = 0;
                } else {
                    for _ in 0..backslashes {
                        out.push('\\');
                    }
                    backslashes = 0;
                    out.push(ch);
                }
            }
            for _ in 0..(backslashes * 2) {
                out.push('\\');
            }
            out.push('"');
            out
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Spawns the background daemon without leaking the caller's stdout/stderr pipes, and answers its
/// process where this one is its parent (not on Windows).
///
/// When `credential_stdin` is provided, the secret is piped solely over the child's stdin
/// (never in argv, environment variables, or disk files).
///
/// On Windows, `std::process::Command::spawn()` passes `bInheritHandles = TRUE` to
/// `CreateProcessW`, which causes a long-lived child process to inherit piped stdout/stderr
/// handles from callers like `Command::output()` and block EOF indefinitely. Launching via
/// PowerShell `Start-Process` creates the daemon with `bInheritHandles = FALSE` and exits at once.
/// When a stdin credential must also be piped on Windows, a current-user-ACL-only named pipe
/// hands the bytes across the `Start-Process` handle-isolation boundary into the child's stdin.
/// The daemon outlives the shell it was started from, so it doesn't get that shell's turn.
fn spawn_detached_daemon(
    exe: &Path,
    args: &[String],
    credential_stdin: Option<&Zeroizing<String>>,
) -> std::io::Result<Option<Child>> {
    #[cfg(windows)]
    {
        fn ps_quote(s: &str) -> String {
            format!("'{}'", s.replace('\'', "''"))
        }
        let exe_q = ps_quote(&exe.to_string_lossy());
        if let Some(cred) = credential_stdin {
            let pipe_name = format!("ouro-v2-cred-{}", random_hex(&OsRng, 16));
            let arg_str_q = ps_quote(&windows_quote_args(args));
            let child_script = format!(
                "$ErrorActionPreference = 'Stop'; \
                 $c = [System.IO.Pipes.NamedPipeClientStream]::new('.', '{pipe_name}', [System.IO.Pipes.PipeDirection]::In); \
                 $c.Connect(10000); \
                 $m = [System.IO.MemoryStream]::new(); \
                 $c.CopyTo($m); $c.Dispose(); \
                 $b = $m.ToArray(); \
                 $p = [System.Diagnostics.ProcessStartInfo]::new(); \
                 $p.FileName = {exe_q}; \
                 $p.Arguments = {arg_str_q}; \
                 $p.UseShellExecute = $false; \
                 $p.CreateNoWindow = $true; \
                 $p.RedirectStandardInput = $true; \
                 $proc = [System.Diagnostics.Process]::Start($p); \
                 $proc.StandardInput.BaseStream.Write($b, 0, $b.Length); \
                 $proc.StandardInput.BaseStream.Flush(); \
                 $proc.StandardInput.Close(); \
                 [Array]::Clear($b, 0, $b.Length)"
            );
            let child_q = ps_quote(&child_script);
            let script = format!(
                "$ErrorActionPreference = 'Stop'; \
                 $ms = [System.IO.MemoryStream]::new(); \
                 $in = [Console]::OpenStandardInput(); \
                 $in.CopyTo($ms); \
                 $bytes = $ms.ToArray(); \
                 $ps = [System.IO.Pipes.PipeSecurity]::new(); \
                 $sid = [System.Security.Principal.WindowsIdentity]::GetCurrent().User; \
                 $rule = [System.IO.Pipes.PipeAccessRule]::new($sid, [System.IO.Pipes.PipeAccessRights]::FullControl, [System.Security.AccessControl.AccessControlType]::Allow); \
                 $ps.AddAccessRule($rule); \
                 $server = [System.IO.Pipes.NamedPipeServerStream]::new('{pipe_name}', [System.IO.Pipes.PipeDirection]::Out, 1, [System.IO.Pipes.PipeTransmissionMode]::Byte, [System.IO.Pipes.PipeOptions]::Asynchronous, 4096, 65536, $ps); \
                 $enc = [Convert]::ToBase64String([Text.Encoding]::Unicode.GetBytes({child_q})); \
                 Start-Process -WindowStyle Hidden -FilePath 'powershell' -ArgumentList @('-NoProfile', '-NonInteractive', '-EncodedCommand', $enc); \
                 $iar = $server.BeginWaitForConnection($null, $null); \
                 if (-not $iar.AsyncWaitHandle.WaitOne(10000)) {{ $server.Dispose(); [Array]::Clear($bytes, 0, $bytes.Length); exit 1 }}; \
                 $server.EndWaitForConnection($iar); \
                 $server.Write($bytes, 0, $bytes.Length); \
                 $server.Flush(); \
                 $server.WaitForPipeDrain(); \
                 $server.Dispose(); \
                 [Array]::Clear($bytes, 0, $bytes.Length)"
            );
            let mut child = ProcessCommand::new("powershell")
                .env_remove(ouro_core::Trust::SHELL_ENV)
                .args([
                    "-NoProfile",
                    "-NonInteractive",
                    "-InputFormat",
                    "None",
                    "-Command",
                    &script,
                ])
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()?;
            if let Some(mut child_stdin) = child.stdin.take() {
                child_stdin.write_all(cred.as_bytes())?;
                child_stdin.flush()?;
            }
            let status = child.wait()?;
            return if status.success() {
                Ok(None)
            } else {
                Err(std::io::Error::other(format!(
                    "powershell credential relay exited with {status}"
                )))
            };
        }
        let arg_items: Vec<String> = args
            .iter()
            .map(|a| {
                if a.contains(' ') || a.contains('\t') {
                    ps_quote(&format!("\"{}\"", a.replace('"', "\\\"")))
                } else {
                    ps_quote(a)
                }
            })
            .collect();
        let script = format!(
            "Start-Process -WindowStyle Hidden -FilePath {exe_q} -ArgumentList @({})",
            arg_items.join(", ")
        );
        let status = ProcessCommand::new("powershell")
            .env_remove(ouro_core::Trust::SHELL_ENV)
            .args(["-NoProfile", "-NonInteractive", "-Command", &script])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()?;
        if status.success() {
            Ok(None)
        } else {
            Err(std::io::Error::other(format!(
                "powershell Start-Process exited with {status}"
            )))
        }
    }
    #[cfg(not(windows))]
    {
        let mut daemon = ProcessCommand::new(exe);
        daemon
            .args(args)
            .env_remove(ouro_core::Trust::SHELL_ENV)
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        // A terminal that closes, or Ctrl-C in it, ends everything in the group of what it runs.
        ouro_core::hooks::own_process_group(&mut daemon);
        let child = if let Some(cred) = credential_stdin {
            let mut child = daemon.stdin(Stdio::piped()).spawn()?;
            if let Some(mut child_stdin) = child.stdin.take() {
                child_stdin.write_all(cred.as_bytes())?;
                child_stdin.flush()?;
            }
            child
        } else {
            daemon.stdin(Stdio::null()).spawn()?
        };
        Ok(Some(child))
    }
}

/// How long `down` waits for the stopped daemon's process to be gone before it tells the agent's
/// other machines. 20 s: worker 3590 2026-12-29, a daemon a signal ends is gone in about one, and
/// `ouro stop` gives `down` 2 minutes in all; a guess.
const ENDS_WITHIN: Duration = Duration::from_secs(20);

/// Tells the agent's other machines that it stopped here. The daemon does so itself only when it
/// is asked to stop: the signal launchd and systemd send ends it at once. Gives what to add to
/// `down`'s answer, and the same as data: `told`, `not_yet`, `not_told`, or null when
/// there is nothing to tell.
fn tell_other_machines(
    daemon: &Daemon,
    ending: Option<&ouro_daemon::DaemonDescriptor>,
) -> (String, Value) {
    let root = daemon.bundle().root();
    let end = Instant::now() + ENDS_WITHIN;
    while let Some(desc) = ending.filter(|desc| !process_exited(desc)) {
        if Instant::now() >= end {
            return (
                format!(
                    " It is still finishing (pid {}), and leaves word for any other machine of its as it ends.",
                    desc.pid
                ),
                json!("not_yet"),
            );
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    // Someone may start it again meanwhile, and then it hasn't stopped.
    let gone = || {
        Startup::active(root).is_none()
            && read_descriptor(root).is_none_or(|desc| process_exited(&desc))
    };
    match ouro_daemon::heart::copies::say_stopped(daemon, &gone) {
        Ok(true) => (
            " Any other machine of its can see that it stopped.".into(),
            json!("told"),
        ),
        Ok(false) => (String::new(), Value::Null),
        Err(why) => (
            format!(
                " It couldn't leave word for another machine of its ({}), which would wait for it as if it had gone quiet. Run `{TOOL_NAME} down {}` again to leave it.",
                daemon.redactor().redact(&why),
                shortest_name(root)
            ),
            json!("not_told"),
        ),
    }
}

/// `sentence` after a line that ends without a full stop.
fn after(sentence: &str) -> String {
    let stop = if sentence.is_empty() { "" } else { "." };
    format!("{stop}{sentence}")
}

fn still_running_outcome(agent: &str, root: &Path, pid: u32, stays: &str) -> ExecResult {
    let fix = format!(
        "wait until `{TOOL_NAME} status {} --json` shows `data.daemon_running` is false before starting another daemon",
        shortest_name(root)
    );
    let problem = format!("the daemon for `{agent}` is still running (pid {pid}).{stays}");
    refused(Box::new(failure("down", "still_running", problem, fix)))
}

/// Whether the daemon `pid` has let go of the bundle. Its record goes before its last sync, and it
/// keeps the bundle until that is done, so one without a record is given [`ENDS_WITHIN`].
fn lets_go(root: &Path, pid: u32) -> bool {
    let holds = || Startup::active(root).is_some_and(|(holder, _)| holder == pid);
    let deadline = Instant::now() + ENDS_WITHIN;
    while read_descriptor(root).is_none() && holds() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(25));
    }
    !holds()
}

/// Ends a daemon that is still starting and has no record yet: one that waits for its database would
/// come up long after it was told to stop. One with a record answers, so it is asked. Answers its process id, or with
/// an error that and why it still runs.
fn end_starting(root: &Path) -> Result<Option<u32>, (u32, String)> {
    let Some(starter) = Startup::starter(root) else {
        return Ok(None);
    };
    let pid = starter.pid;
    if read_descriptor(root).is_some_and(|desc| desc.pid == pid) {
        return Ok(None);
    }
    let id = pid.to_string();
    let told = if cfg!(windows) {
        launchd::system("taskkill", &["/PID", &id, "/F"])
    } else {
        launchd::system("kill", &["-TERM", &id])
    };
    // It may have come up just before, and then it is stopped like any other.
    let came_up = || matches!(Startup::active(root), Some((now, phase)) if now == pid && phase != DaemonPhase::Starting);
    if restart_cli::wait(ENDS_WITHIN, Duration::from_millis(25), || {
        came_up() || starter.is_gone(root)
    }) {
        return Ok((!came_up() && read_descriptor(root).is_none()).then_some(pid));
    }
    let why = told.err();
    Err((
        pid,
        why.unwrap_or_else(|| "it was asked to stop and hasn't".into()),
    ))
}

fn run_down(daemon: &Daemon) -> ExecResult {
    let root = daemon.bundle().root();
    undo::stays_down(root);
    let agent = &daemon.bundle().agent.name;
    let answered = !matches!(Reached::look(root, SOON), Reached::Gone);
    let systemd_unit = match startup::stop(agent, root) {
        Ok(unit) => unit,
        Err(problem) => {
            let fix = format!(
                "check `systemctl --user status`, then retry `ouro-v2 down {}`",
                shortest_name(root)
            );
            return refused(Box::new(failure("down", "stop_failed", problem, fix)));
        }
    };
    // First, because launchd starts a daemon that only stops again within seconds.
    let unloaded = launchd::stop(
        &launchd::system,
        &launchd::agents_dir(),
        agent,
        root,
        Duration::from_secs(1),
    );
    let launch_agent = match unloaded {
        Ok(label) => label,
        Err(problem) => {
            let fix = format!(
                "run `{TOOL_NAME} down --bundle {}` outside any command sandbox",
                memory_cli::path_word(root)
            );
            return refused(Box::new(failure("down", "stop_failed", problem, fix)));
        }
    };
    // launchd ends the daemon with a signal, which leaves its descriptor in place.
    let by_service = answered && (launch_agent.is_some() || systemd_unit.is_some());
    let stays = if let Some(unit) = &systemd_unit {
        format!(
            " systemd ({unit}) won't start it until `{TOOL_NAME} up {}` or its next boot or login.",
            shortest_name(root)
        )
    } else if let Some(label) = &launch_agent {
        format!(
            " launchd ({label}) won't start it until `{TOOL_NAME} up {}` or the next login.",
            shortest_name(root)
        )
    } else if startup::at_sign_in(agent, root) {
        format!(
            " Windows starts it again at the next sign-in, unless Task Manager's Startup apps has it off. To start it before then: `{TOOL_NAME} up {}`.",
            shortest_name(root)
        )
    } else {
        String::new()
    };
    let ended = match end_starting(root) {
        Ok(ended) => ended,
        Err((pid, why)) => {
            let problem =
                format!("the daemon for `{agent}` is still starting (pid {pid}): {why}.{stays}");
            let fix = format!("end process {pid}");
            return refused(Box::new(failure("down", "still_running", problem, fix)));
        }
    };
    let Some(desc) = read_descriptor(root) else {
        if let Some((pid, _)) = Startup::active(root)
            && !lets_go(root, pid)
        {
            return still_running_outcome(agent, root, pid, &stays);
        }
        let (heard, other_machines) = tell_other_machines(daemon, None);
        let stays = stays + &heard;
        // A daemon that is gone may have left these, and none comes to wait for them.
        ouro_daemon::end_commands(root);
        let (summary, text) = match ended {
            Some(pid) => (
                format!("Stopped daemon for `{agent}` (pid {pid}) while it was starting.{stays}"),
                "stopped while it was starting",
            ),
            None => (
                format!("Daemon for `{agent}` is not running.{stays}"),
                "not running",
            ),
        };
        let mut out = OutcomeBuilder::done("down", summary);
        out.data = Some(
            json!({"agent": agent, "was_running": answered || ended.is_some(), "launch_agent": launch_agent, "systemd_unit": systemd_unit, "other_machines": other_machines}),
        );
        out.next = vec![next_step(
            format!(
                "{TOOL_NAME} up --bundle {} --json",
                memory_cli::path_word(root)
            ),
            "start the daemon",
        )];
        return ExecResult::Outcome {
            text: format!("daemon {agent}: {text}{}", after(&stays)),
            outcome: Box::new(out),
        };
    };
    #[cfg(windows)]
    if !desc.belongs_to_bundle(root) {
        return refused(Box::new(failure(
            "down",
            "sense_socket_unconfirmed",
            format!("kept the daemon record: it doesn't identify this copy of `{agent}`"),
            format!(
                "check the original bundle path with `{TOOL_NAME} status --bundle <path>` before stopping it"
            ),
        )));
    }
    let client = ControlClient::from_descriptor(&desc);
    #[cfg(windows)]
    let shut_ok = !process_exited(&desc) && client.shutdown().is_ok();
    #[cfg(not(windows))]
    let shut_ok = client.shutdown().is_ok();
    // It can stop before its reply gets here.
    let was_running = shut_ok || answered;
    let deadline = Instant::now() + Duration::from_secs(3);
    while (shut_ok || !by_service) && Instant::now() < deadline && read_descriptor(root).is_some() {
        std::thread::sleep(Duration::from_millis(25));
    }
    // Without its record, nothing could find a daemon that still runs.
    if !lets_go(root, desc.pid)
        || (read_descriptor(root).is_some_and(|now| now.pid == desc.pid) && still_runs(&desc))
    {
        return still_running_outcome(agent, root, desc.pid, &stays);
    }
    // A copied record can point to another bundle. Only use the path we can derive here.
    #[cfg(windows)]
    if let Some(socket) = desc.sense_socket.as_deref()
        && read_descriptor(root).as_ref() == Some(&desc)
    {
        let expected = default_sense_socket_path(root);
        if Path::new(socket) != expected
            || (!ouro_daemon::clear_dead_sense_socket(daemon, &expected)
                && !matches!(std::fs::symlink_metadata(&expected), Err(e) if e.kind() == std::io::ErrorKind::NotFound))
        {
            return refused(Box::new(failure(
                "down",
                "sense_socket_unconfirmed",
                format!(
                    "kept the daemon record: cannot confirm and remove `{socket}` for `{agent}`"
                ),
                format!(
                    "check the bundle and socket path before retrying `{TOOL_NAME} down --bundle {}`; for a custom socket, start with the original `--sense-socket` path",
                    memory_cli::path_word(root)
                ),
            )));
        }
    }
    #[cfg(windows)]
    if let Err(error) = desc.remove_if_current(root) {
        return refused(Box::new(failure(
            "down",
            "stop_failed",
            format!("could not remove the daemon record for `{agent}`: {error}"),
            format!(
                "check `{TOOL_NAME} status --bundle {}` before retrying",
                memory_cli::path_word(root)
            ),
        )));
    }
    #[cfg(not(windows))]
    ouro_daemon::remove_descriptor(root, desc.pid);
    // As above.
    ouro_daemon::end_commands(root);
    // One that was gone before may have left its process id to another program.
    let ending = (shut_ok || by_service).then_some(&desc);
    let (heard, other_machines) = tell_other_machines(daemon, ending);
    let stays = stays + &heard;
    let mut out = OutcomeBuilder::done(
        "down",
        if was_running {
            format!(
                "Stopped daemon for `{agent}` (pid {}) and flushed snapshots.{stays}",
                desc.pid
            )
        } else {
            format!(
                "Cleaned up stale daemon descriptor for `{agent}` (pid {}).{stays}",
                desc.pid
            )
        },
    );
    out.target = Some(AxRef {
        kind: "daemon".into(),
        id: agent.clone(),
        name: None,
    });
    out.postcondition = Postcondition {
        checked: true,
        holds: Some(read_descriptor(root).is_none()),
        how: "stopped the daemon and removed state/daemon.json".into(),
    };
    out.data = Some(json!({
        "agent": agent,
        "pid": desc.pid,
        "was_running": was_running,
        "launch_agent": launch_agent,
        "systemd_unit": systemd_unit,
        "other_machines": other_machines,
    }));
    out.next = vec![next_step(
        format!(
            "{TOOL_NAME} up --bundle {} --json",
            memory_cli::path_word(root)
        ),
        "start the daemon again",
    )];
    ExecResult::Outcome {
        text: format!("daemon {agent}: stopped{}", after(&stays)),
        outcome: Box::new(out),
    }
}

/// What a running daemon does about a provider credential that was just stored or removed.
struct ToldDaemon {
    /// `reloaded`, `not-running` or `needs-restart`.
    state: &'static str,
    /// A sentence for the end of the answer, or nothing when no daemon runs.
    said: String,
    /// The commands that restart it, in order, when it has to be.
    restart: Vec<String>,
}

impl ToldDaemon {
    fn tell(root: &Path, provider: &str) -> Self {
        let not_running = Self {
            state: "not-running",
            said: String::new(),
            restart: Vec::new(),
        };
        let Some(desc) = contact_descriptor(root) else {
            return not_running;
        };
        match ControlClient::from_descriptor(&desc).reload_credential(provider) {
            Ok(answer) => Self {
                state: "reloaded",
                said: if answer["lanes"].as_array().is_some_and(|l| !l.is_empty()) {
                    " The running daemon picks this up from its next turn.".into()
                } else if matches!(provider, "tavily" | "brave-search") {
                    // The search tool reads its key at each search, so no lane has to.
                    " The agent uses it from its next web search.".into()
                } else {
                    " The running daemon was told; none of its lanes reads this credential.".into()
                },
                restart: Vec::new(),
            },
            // The next daemon reads it as it starts.
            Err(e) if restart_cli::nobody_there(&e) || refused_while_stopping(&e) => not_running,
            // A daemon from before this action answers 404.
            Err(e) => {
                let restart = Self::how_to_restart(&desc.agent, root);
                Self {
                    state: "needs-restart",
                    said: format!(
                        " The running daemon still uses the one from before ({e}); restart it with `{}`.",
                        restart.join("`, then `")
                    ),
                    restart,
                }
            }
        }
    }

    /// `restart` needs a LaunchAgent that runs this agent.
    fn how_to_restart(agent: &str, root: &Path) -> Vec<String> {
        use ouro_daemon::heart::launchd;
        let bundle = memory_cli::shell_word(&root.display().to_string());
        let steps: &[&str] = if cfg!(target_os = "macos")
            && launchd::find(&launchd::system, &launchd::agents_dir(), agent, root).is_ok()
        {
            &["restart"]
        } else {
            &["down", "up"]
        };
        steps
            .iter()
            .map(|step| format!("{TOOL_NAME} {step} --bundle {bundle}"))
            .collect()
    }

    /// Adds this to an answer about `root`'s credentials.
    fn on(&self, out: &mut OutcomeBuilder) {
        if let Some(data) = out.data.as_mut().and_then(Value::as_object_mut) {
            data.insert("daemon".into(), json!(self.state));
        }
        let steps = self
            .restart
            .iter()
            .map(|step| next_step(step.clone(), "make the running daemon use it"));
        out.next.splice(0..0, steps);
    }
}

fn auth_refused(problem: String, fix: String, actor: &str) -> ExecResult {
    let o = OutcomeBuilder::failed(
        "auth",
        AxErrorShape {
            code: "credential_error".into(),
            exit: EXIT_ERROR,
            thing: "auth".into(),
            problem,
            fix: Some(fix),
            actor: Some(actor.into()),
            valid: None,
            detail: None,
        },
    );
    let text = o
        .error
        .as_ref()
        .map(|s| error_line(TOOL_NAME, s))
        .unwrap_or_default();
    ExecResult::Outcome {
        outcome: Box::new(o),
        text,
    }
}

fn keychain_save_error(error: &CredentialError) -> Option<ExecResult> {
    let (why, fix) = error.macos_save_repair()?;
    let problem = if why == ouro_core::macos_keychain::TIMED_OUT {
        format!("Couldn't confirm the credential was saved: {why}")
    } else {
        format!("Couldn't save the credential: {why}")
    };
    Some(auth_refused(problem, fix.into(), "human-required"))
}

/// `auth --from-vault`: this machine takes the credential the agent's vault holds now, after a
/// sign-in through `ouro auth` or on another machine changed it there.
fn auth_from_vault(
    provider: &str,
    creds: &CredentialManager,
    root: &Path,
    agent: &str,
    replace: bool,
) -> ExecResult {
    if !creds.vault_reads_provider(provider) {
        let store = format!(
            "pipe the credential into `{TOOL_NAME} auth --provider {} --credential-stdin --bundle {}`",
            named(provider),
            memory_cli::shell_word(&root.display().to_string())
        );
        return if ouro_daemon::credentials::vault_provider(provider).is_some() {
            auth_refused(
                "this agent has no vault to read: `agent.json` names none, or its folder isn't in `~/AgentBundles`".into(),
                store,
                "agent-runnable",
            )
        } else {
            auth_refused(
                format!("`--from-vault` doesn't support `{provider}`"),
                store,
                "agent-runnable",
            )
        };
    }
    let source = match creds.store_from_provider_vault(provider, replace) {
        Ok(source) => source,
        Err(CredentialError::Missing { .. }) => {
            return auth_refused(
                format!("the agent's vault holds no `{provider}` credential"),
                format!(
                    "sign in with {}",
                    ouro_daemon::providers::sign_in(&memory_cli::shell_word(agent), provider)
                ),
                "human-required",
            );
        }
        Err(e @ CredentialError::Differs { .. }) => {
            let auth = format!(
                "{TOOL_NAME} auth --provider {} --bundle {}",
                named(provider),
                memory_cli::shell_word(&root.display().to_string())
            );
            return auth_refused(
                format!("{e}, so nothing was changed"),
                format!(
                    "to use the vault's and lose this machine's, run `{auth} --from-vault --replace`; if this machine's is newer, pipe it into `{auth} --credential-stdin` to save it in the vault too"
                ),
                "agent-runnable",
            );
        }
        Err(e) => {
            if let Some(failure) = keychain_save_error(&e) {
                return failure;
            }
            return auth_refused(
                format!("this machine's `{provider}` credential is unchanged: {e}"),
                format!(
                    "fix what that says (a locked vault opens with `ouro vault unlock --agent {}`), then run this again",
                    memory_cli::shell_word(agent)
                ),
                "human-required",
            );
        }
    };
    let told = ToldDaemon::tell(root, provider);
    let unasked = creds.vault_instead().iter().any(|v| v.provider == provider);
    let took = match source {
        // Keeping it here was tried.
        CredentialSource::Vault
            if unasked && (replace || !ouro_vault::takes_api_key(provider)) =>
        {
            format!(
                "is read from the agent's vault here, because the keyring couldn't be asked and the credential couldn't be kept in a sealed file either; if the keyring holds an older one, the agent uses that once it can be asked, and {} lets this machine keep the vault's",
                doctor_report::KEEPS_ONE
            )
        }
        CredentialSource::Vault if unasked => {
            "is read from the agent's vault here, because the keyring couldn't be asked; if the keyring holds one, a running agent may use that instead, and `--replace` makes it use the vault's".to_string()
        }
        CredentialSource::Vault => "is read from the agent's vault on this machine".to_string(),
        kept => format!(
            "came from the agent's vault and is kept in {}",
            kept.as_str()
        ),
    };
    let mut out = OutcomeBuilder::done(
        "auth",
        format!("The `{provider}` credential {took}.{}", told.said),
    );
    out.target = Some(AxRef {
        kind: "provider".into(),
        id: provider.into(),
        name: None,
    });
    out.data = Some(json!({
        "provider": provider,
        "stored": true,
        "source": source.as_str(),
        "from": "vault",
    }));
    told.on(&mut out);
    ExecResult::Outcome {
        text: format!("auth {provider}: {took}{}", after(&told.said)),
        outcome: Box::new(out),
    }
}

/// `provider` as `auth --provider` takes it.
fn named(provider: &str) -> &str {
    match provider {
        SECOND_COPILOT => "github-copilot --second",
        provider => provider,
    }
}

fn auth_can_keep(keychain: &dyn ouro_daemon::KeychainBackend) -> ExecResult {
    match ouro_daemon::credentials::can_keep(keychain) {
        Ok(place) => {
            let said = format!(
                "This machine can keep a credential ({}).",
                place_in_words(place)
            );
            let mut out = OutcomeBuilder::done("auth", said.clone());
            out.data = Some(json!({"can_keep": true, "source": place.as_str()}));
            ExecResult::Outcome {
                outcome: Box::new(out),
                text: said,
            }
        }
        Err(why) => auth_refused(
            format!("this machine can't keep a credential: {why}"),
            "fix what that says, then run this again".into(),
            "human-required",
        ),
    }
}

/// A place a credential was stored, as a person reads it.
fn place_in_words(place: CredentialSource) -> &'static str {
    match place {
        CredentialSource::SealedFile => {
            "a file sealed to this machine and user, because no keyring took it"
        }
        place => place.as_str(),
    }
}

fn run_auth(
    p: &Parsed,
    creds: &CredentialManager,
    root: &Path,
    agent: &str,
    stdin: &mut dyn Read,
) -> ExecResult {
    let mut provider = flag(p, "provider").unwrap_or_default();
    if has(p, "second") {
        if provider != "github-copilot" {
            return auth_refused(
                format!("only github-copilot takes a second sign-in, not `{provider}`"),
                "leave `--second` out".into(),
                "agent-runnable",
            );
        }
        provider = SECOND_COPILOT;
    }
    let named = named(provider);
    let allow_env = has(p, "allow-env");

    if has(p, "from-vault") {
        if let Some(other) = ["check", "delete", "credential-stdin", "credential-file"]
            .into_iter()
            .find(|other| has(p, other) || flag(p, other).is_some())
        {
            return auth_refused(
                format!("`--from-vault` and `--{other}` each say what to do with the credential"),
                "pass one of them".into(),
                "agent-runnable",
            );
        }
        return auth_from_vault(provider, creds, root, agent, has(p, "replace"));
    }
    if has(p, "replace") {
        return auth_refused(
            "`--replace` only goes with `--from-vault`".into(),
            "leave `--replace` out".into(),
            "agent-runnable",
        );
    }

    if has(p, "delete") {
        // Don't remove a local copy only to restore it on the very next lookup. The shared
        // provider item belongs to `ouro` too; only the second Copilot sign-in is v2's alone.
        // A vault that can't be read doesn't keep a credential on a machine it should leave.
        let mut unchecked = String::new();
        if provider != SECOND_COPILOT
            && !creds.vault_connected()
            && creds.vault_reads_provider(provider)
        {
            let why = match creds.provider_has_vault_copy(provider) {
                Ok(false) => None,
                Ok(true) => Some("the agent's vault would supply it again".to_owned()),
                Err(error) => {
                    unchecked = format!(
                        " Couldn't check the agent's vault, and a copy there would be used once it opens: {error}."
                    );
                    None
                }
            };
            if let Some(why) = why {
                return auth_refused(
                    format!(
                        "`{provider}` is unchanged: {why}. `--delete` can't remove a shared vault copy"
                    ),
                    format!(
                        "to replace it, run `{TOOL_NAME} auth --provider {named} --credential-stdin --bundle {}`",
                        memory_cli::shell_word(&root.display().to_string())
                    ),
                    "agent-runnable",
                );
            }
        }
        let deleted = creds.delete(provider);
        // The second sign-in leaves the vault first, so nothing else was touched when that fails.
        let in_vault = provider == SECOND_COPILOT
            && matches!(
                &deleted,
                Err(CredentialError::Backend {
                    backend: "vaultwarden",
                    ..
                })
            );
        // Only this sign-in is looked up again: for any other, a lookup could restore the vault's copy.
        let still = match &deleted {
            Err(e) if in_vault => Some(e.to_string()),
            Ok(()) if provider == SECOND_COPILOT && creds.status(provider, false).configured => {
                Some("the keychain didn't remove it".into())
            }
            _ => None,
        };
        if let Some(e) = still {
            return auth_refused(
                format!("the second Copilot sign-in is still stored: {e}"),
                format!(
                    "fix what that says (a locked vault opens with `ouro vault unlock --agent {}`), then run this again",
                    memory_cli::shell_word(agent)
                ),
                "agent-runnable",
            );
        }
        if let Err(e) = &deleted {
            // Part of it may be gone, so a running daemon looks again.
            let told = ToldDaemon::tell(root, provider);
            return auth_refused(
                format!(
                    "the credential for `{named}` may still be on this machine: {e}.{unchecked}{}",
                    told.said
                ),
                "fix what that says and run this again, unless it says nothing is left".into(),
                "agent-runnable",
            );
        }
        let told = ToldDaemon::tell(root, provider);
        let mut out = OutcomeBuilder::done(
            "auth",
            format!(
                "Removed stored credential for `{provider}`.{unchecked}{}",
                told.said
            ),
        );
        out.target = Some(AxRef {
            kind: "provider".into(),
            id: provider.into(),
            name: None,
        });
        out.data = Some(json!({"provider": provider, "deleted": true}));
        out.next = vec![next_step(
            format!("{TOOL_NAME} auth --provider {named} --check --json"),
            "confirm credential status",
        )];
        told.on(&mut out);
        return ExecResult::Outcome {
            text: format!(
                "auth {provider}: deleted{}",
                after(&format!("{unchecked}{}", told.said))
            ),
            outcome: Box::new(out),
        };
    }

    if has(p, "credential-stdin") || flag(p, "credential-file").is_some() {
        let secret = if let Some(path) = flag(p, "credential-file") {
            Zeroizing::new(std::fs::read_to_string(path).unwrap_or_default())
        } else {
            match read_bounded_stdin(stdin) {
                Ok(s) => s,
                Err(problem) => {
                    let o = credential_input_error("auth", problem);
                    let text = o
                        .error
                        .as_ref()
                        .map(|s| error_line(TOOL_NAME, s))
                        .unwrap_or_default();
                    return ExecResult::Outcome {
                        outcome: Box::new(o),
                        text,
                    };
                }
            }
        };
        let secret = secret.trim();
        if secret.is_empty() {
            let o = OutcomeBuilder::failed(
                "auth",
                AxErrorShape {
                    code: "credential_error".into(),
                    exit: EXIT_ERROR,
                    thing: "auth".into(),
                    problem: format!("empty credential supplied for `{provider}`"),
                    fix: Some(format!(
                        "pipe a non-empty secret into `{TOOL_NAME} auth --provider {named} --credential-stdin`"
                    )),
                    actor: Some("agent-runnable".into()),
                    valid: None,
                    detail: None,
                },
            );
            let text = o
                .error
                .as_ref()
                .map(|s| error_line(TOOL_NAME, s))
                .unwrap_or_default();
            return ExecResult::Outcome {
                outcome: Box::new(o),
                text,
            };
        }
        return match creds.store(provider, secret) {
            Ok(source) => {
                let backup = creds.save_to_provider_vault(provider, secret);
                let (said, vault) = match &backup {
                    None => (String::new(), Value::Null),
                    Some(Ok(())) => (
                        ", and saved a copy in the agent's vault".to_string(),
                        json!("saved"),
                    ),
                    Some(Err(why)) => (
                        format!(", but couldn't save a copy in the agent's vault: {why}"),
                        json!("not-saved"),
                    ),
                };
                let told = ToldDaemon::tell(root, provider);
                let mut out = OutcomeBuilder::done(
                    "auth",
                    format!(
                        "Stored credential for `{provider}` in {}{said}.{}",
                        place_in_words(source),
                        told.said
                    ),
                );
                out.target = Some(AxRef {
                    kind: "provider".into(),
                    id: provider.into(),
                    name: None,
                });
                out.data = Some(json!({
                    "provider": provider,
                    "stored": true,
                    "source": source.as_str(),
                    "vault": vault,
                }));
                out.next = vec![next_step(
                    format!("{TOOL_NAME} auth --provider {named} --check --json"),
                    "verify credential lookup",
                )];
                if matches!(backup, Some(Err(_))) {
                    out.next.push(next_step(
                        format!("{TOOL_NAME} doctor --probe"),
                        "see why the vault couldn't take the copy; run this auth again once it can",
                    ));
                }
                told.on(&mut out);
                ExecResult::Outcome {
                    text: format!(
                        "auth {provider}: stored in {}{said}{}",
                        place_in_words(source),
                        after(&told.said)
                    ),
                    outcome: Box::new(out),
                }
            }
            Err(e) => {
                if let Some(failure) = keychain_save_error(&e) {
                    return failure;
                }
                let o = OutcomeBuilder::failed(
                    "auth",
                    AxErrorShape {
                        code: "credential_error".into(),
                        exit: EXIT_ERROR,
                        thing: "auth".into(),
                        problem: e.to_string(),
                        fix: Some(match e {
                            CredentialError::Invalid { .. } if provider == SECOND_COPILOT => {
                                "give it a token from another app or account".into()
                            }
                            _ => format!(
                                "configure an agent vault or unlock the OS keychain, or pass `--credential-stdin` to `{TOOL_NAME} run-turn`"
                            ),
                        }),
                        actor: Some("human-required".into()),
                        valid: None,
                        detail: None,
                    },
                );
                let text = o
                    .error
                    .as_ref()
                    .map(|s| error_line(TOOL_NAME, s))
                    .unwrap_or_default();
                ExecResult::Outcome {
                    outcome: Box::new(o),
                    text,
                }
            }
        };
    }

    // Default or --check: inspect status without revealing any secret value.
    let status = creds.status(provider, allow_env);
    // A running agent looked from its own place and time, so only it knows which one it uses.
    let reached = Reached::look(root, ControlClient::DEFAULT_READ_TIMEOUT);
    let runs = !matches!(reached, Reached::Gone);
    let live = reached.live().and_then(|(_, c)| live_status(&c).ok());
    let agents = live.as_ref().and_then(|live| {
        let mut all = doctor_report::agents_vault_instead(live).into_iter();
        all.find(|v| v.provider == provider)
    });
    let instead = match (&agents, &status.vault_instead) {
        (Some(v), _) => format!(
            " The running agent uses the vault's, because this machine's own couldn't be read when it looked ({}), and may be newer: {}.",
            v.why,
            doctor_report::vault_instead_repair(root, v)
        ),
        (None, Some(v)) if runs => format!(
            " This command couldn't read this machine's own ({}), so it shows the vault's. The running agent {}.",
            v.why,
            match live {
                Some(_) => "doesn't say it uses the vault's instead",
                None => "didn't answer when asked which one it uses",
            }
        ),
        (None, Some(v)) => format!(
            " This machine's own couldn't be read ({}), and may be newer: {}.",
            v.why,
            doctor_report::vault_instead_repair(root, v)
        ),
        (None, None) => String::new(),
    };
    let lookup = match (status.source, &status.problem) {
        (Some(source), _) => format!("credential found (source: {})", source.as_str()),
        (None, Some(why)) => {
            format!("credential lookup inconclusive, because it can't be read: {why}")
        }
        // An absent credential and an unreadable store both give no source.
        (None, None) => "credential lookup inconclusive".into(),
    };
    let how = format!("{lookup}; provider not tested");
    let text = if instead.is_empty() {
        format!("auth {provider}: {how}")
    } else {
        format!("auth {provider}: {how}.{}", instead.trim_end_matches('.'))
    };
    let mut out = OutcomeBuilder::done("auth", &text);
    out.postcondition = Postcondition {
        checked: status.configured,
        holds: status.configured.then_some(true),
        how,
    };
    out.target = Some(AxRef {
        kind: "provider".into(),
        id: provider.into(),
        name: None,
    });
    let mut data = json!(status);
    data["provider_tested"] = json!(false);
    if let Some(agents) = agents {
        data["agent_vault_instead"] = json!(agents);
    }
    out.data = Some(data);
    let bundle = ouro_core::ouro_cli::shell_word(&root.to_string_lossy());
    out.next = if status.configured {
        vec![next_step(
            format!("{TOOL_NAME} doctor --bundle {bundle} --probe --json"),
            "test the configured lanes and their Copilot backups",
        )]
    } else {
        let scope = if allow_env { " --allow-env" } else { "" };
        let auth = format!("{TOOL_NAME} auth --bundle {bundle} --provider {named}");
        vec![
            next_step(
                format!("{auth} --check{scope} --json"),
                "retry the credential lookup",
            ),
            next_step(
                format!("{auth} --credential-stdin --json"),
                "store a credential if there is none",
            ),
        ]
    };
    ExecResult::Outcome {
        text,
        outcome: Box::new(out),
    }
}

pub fn cli_version() -> &'static str {
    ouro_core::build::VERSION
}

fn update_command(p: &Parsed, version: Option<&str>) -> String {
    let mut command = format!("{TOOL_NAME} update");
    if let Some(tag) = version {
        command.push_str(&format!(" --version {}", memory_cli::shell_word(tag)));
    }
    for name in ["repo", "install-dir"] {
        if let Some(value) = flag(p, name) {
            command.push_str(&format!(" --{name} {}", memory_cli::shell_word(value)));
        }
    }
    command
}

/// How to run `program` from the terminal that is open now: its name if PATH finds it, else its
/// path, since a first install is often run as `./ouro-v2` with nothing on PATH yet.
fn runnable(program: &Path, path: Option<std::ffi::OsString>) -> String {
    let name = format!("{TOOL_NAME}{}", std::env::consts::EXE_SUFFIX);
    let first = path.and_then(|dirs| {
        std::env::split_paths(&dirs)
            .map(|dir| dir.join(&name))
            .find(|candidate| candidate.is_file())
    });
    if let (Some(first), Ok(real)) = (first, program.canonicalize())
        && first.canonicalize().is_ok_and(|first| first == real)
    {
        return TOOL_NAME.into();
    }
    ouro_core::ouro_cli::program_word(program)
}

/// `command`, which starts with this tool's name, as the terminal that is open now can run it.
fn runnable_command(command: &str, program: &Path) -> String {
    let rest = command.strip_prefix(TOOL_NAME).unwrap_or(command);
    format!("{}{rest}", runnable(program, std::env::var_os("PATH")))
}

/// What gets past GitHub's rate limit: waiting, or a sign-in the update can use for `repo`.
fn rate_limit_fix(again: &str, repo: &str, problem: &str) -> String {
    let sign_in = if !problem.contains(updater::ANONYMOUS) {
        ""
    } else if repo == updater::DEFAULT_REPO {
        // `gh` was asked first, so the problem says so when a sign-in is what's missing. One that
        // is there and failed gives way to waiting: another token of that account shares its limit.
        if problem.contains("install `gh`") {
            ". To go on now, sign in to GitHub first: install `gh` and run `gh auth login`, or set `GITHUB_TOKEN` or `GH_TOKEN`"
        } else if problem.contains("gh auth login") {
            ". To go on now, sign in to GitHub first: `gh auth login`, or set `GITHUB_TOKEN` or `GH_TOKEN`"
        } else {
            ""
        }
    } else {
        ". To go on now, set `GITHUB_TOKEN` or `GH_TOKEN` first"
    };
    format!("run `{again}` again after that{sign_in}")
}

fn suggested_install(p: &Parsed, current: &str, latest: &str) -> String {
    // Don't turn an empty-directory check into permission to downgrade a later install.
    if current == updater::NOT_INSTALLED {
        update_command(p, flag(p, "version"))
    } else {
        update_command(p, Some(latest))
    }
}

/// Restarts each agent here that would start from the build in `dir` but still runs another one,
/// once per agent for its daemon and senses together, and says so in `out` and `text`.
/// `but` is an agent the caller restarts itself.
fn restart_onto(dir: &Path, but: Option<&Path>, out: &mut OutcomeBuilder, text: &mut String) {
    let home = env_agent_home().or_else(|| user_home_dir().map(|h| h.join("AgentBundles")));
    restart_in(home, dir, but, out, text);
}

fn restart_in(
    home: Option<PathBuf>,
    dir: &Path,
    but: Option<&Path>,
    out: &mut OutcomeBuilder,
    text: &mut String,
) {
    let engine = match updater::current_main_binary() {
        Ok(main) => dir.join(main),
        Err(why) => {
            text.push_str(&format!(". Agents were not restarted: {why}"));
            return;
        }
    };
    let build = ouro_daemon::installation::Record::read(&engine).map(|r| r.commit);
    let Some(commit) = build.filter(|c| !c.is_empty()) else {
        return;
    };
    let bundles = home.and_then(|h| std::fs::read_dir(h).ok());
    let mut receipts = Vec::new();
    let real = |path: &Path| std::fs::canonicalize(path).ok();
    let but = but.and_then(real);
    for root in bundles.into_iter().flatten().flatten().map(|e| e.path()) {
        if but.is_some() && real(&root) == but {
            continue;
        }
        let answer = match Reached::look(&root, ControlClient::DEFAULT_READ_TIMEOUT) {
            Reached::Gone => continue,
            Reached::Silent(desc, why) => Err((desc.agent, why)),
            Reached::Live(desc, client) => {
                live_status(&client).map_err(|e| (desc.agent, format!("its daemon said: {e}")))
            }
        };
        let status = match answer {
            Ok(status) => status,
            Err((agent, why)) => {
                text.push_str(&format!(
                    ". {agent} wasn't restarted and may still run an older build: {why}"
                ));
                out.next.push(next_step(
                    format!(
                        "{TOOL_NAME} restart --agent {}",
                        memory_cli::shell_word(&agent)
                    ),
                    "put it on this build",
                ));
                receipts.push(json!({"agent": agent, "restart_submitted": false, "error": why}));
                continue;
            }
        };
        let behind = doctor_build::behind(&status, &commit);
        if behind.is_empty() {
            continue;
        }
        let agent = status["agent"].as_str().unwrap_or_default();
        // Another restart would stop the new daemon and have the same call to wait for.
        if behind == ["sense-voice"]
            && doctor_build::on_a_call(&status)
            && launchd::restarting(&launchd::system, agent)
        {
            text.push_str(&format!(
                ". {agent} is on a phone call, and its voice sense moves to this build when that ends"
            ));
            receipts.push(json!({"agent": agent, "behind": behind, "restart_submitted": false}));
            continue;
        }
        let command = format!(
            "{TOOL_NAME} restart --agent {}",
            memory_cli::shell_word(agent)
        );
        let (old, asked) = (behind.join(", "), restart_cli::submit(agent, &root, true));
        let (says, next) = match &asked {
            Ok(()) => (
                format!(
                    ". {agent} still runs the old {old}, so its daemon and senses are restarting; its running turns go on after that"
                ),
                next_step(
                    format!(
                        "{TOOL_NAME} doctor --bundle {} --json",
                        memory_cli::shell_word(&root.to_string_lossy())
                    ),
                    "confirm the daemon and its senses run the installed build",
                ),
            ),
            Err(e) => (
                format!(". {agent} still runs the old {old}: {e}"),
                next_step(
                    command,
                    "once what stopped it is fixed, unless you restart it another way",
                ),
            ),
        };
        text.push_str(&says);
        out.next.push(next);
        receipts.push(json!({
            "agent": agent, "behind": behind,
            "restart_submitted": asked.is_ok(), "error": asked.err(),
        }));
    }
    if let Some(data) = out.data.as_mut() {
        data["restarts"] = json!(receipts);
    }
    out.summary.clone_from(text);
}

fn install_main(p: &Parsed) -> Result<ExecResult, Usage> {
    let Some(dir) = flag(p, "install-dir")
        .filter(|_| !["check", "version", "repo"].iter().any(|key| has(p, key)))
    else {
        return Err(Usage {
            thing: "--from-main".into(),
            problem: "a local install needs a destination and takes no release options".into(),
            fix: "run `ouro-v2 update --from-main --install-dir <directory>` from its checkout"
                .into(),
            valid: vec!["--install-dir".into()],
        });
    };
    let (outcome, text) = match updater::install_main(Path::new(dir)) {
        Ok((binaries, info)) => {
            let behind = match info["commits_behind_main"].as_u64() {
                Some(0) => "the tip of origin/main".to_string(),
                Some(1) => "1 commit behind origin/main".to_string(),
                n => format!("{} commits behind origin/main", n.unwrap_or_default()),
            };
            let commit = info["commit"].as_str().unwrap_or("unknown");
            let mut text = if binaries.is_empty() {
                format!("{dir} already has {commit}, {behind}")
            } else {
                format!(
                    "installed {} from {commit}, {behind}, in {dir}",
                    binaries.join(", ")
                )
            };
            let mut out = OutcomeBuilder::done("update", &text);
            out.data = Some(json!({
                "engine": info, "install_dir": dir,
                "installed_binaries": binaries, "verified": true,
            }));
            out.postcondition = Postcondition {
                checked: true, holds: Some(true),
                how: "verified each staged binary's SHA-256 and build record, rechecked the inputs, confirmed origin/main contains the commit, then installed the set".into(),
            };
            restart_onto(Path::new(dir), None, &mut out, &mut text);
            (out, text)
        }
        Err(problem) => {
            let error = AxErrorShape {
                code: "update_failed".into(), exit: EXIT_ERROR, thing: "--from-main".into(),
                problem: format!("installation failed: {problem}"),
                fix: Some("run it from a clean checkout of a commit on origin/main, or run `ouro-v2 update --check --json` and install data.latest_version with `ouro-v2 update --version <tag> --install-dir <directory>`".into()),
                actor: Some("agent-runnable".into()), valid: None, detail: None,
            };
            (OutcomeBuilder::failed("update", error), String::new())
        }
    };
    Ok(ExecResult::Outcome {
        outcome: Box::new(outcome),
        text,
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgentResolveError {
    InvalidName {
        name: String,
        reason: String,
    },
    NotFound {
        name: String,
        searched: Vec<PathBuf>,
        available: Vec<String>,
    },
}

fn read_bundle_manifest_meta(bundle_dir: &Path) -> Option<(Option<String>, bool)> {
    let text = std::fs::read_to_string(bundle_dir.join("agent.json")).ok()?;
    let value: Value = serde_json::from_str(&text).ok()?;
    let obj = value.as_object()?;
    let name = obj
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let is_library = obj.get("kind").and_then(Value::as_str) == Some("library");
    Some((name, is_library))
}

/// 10 s: Copilot 2026-12-27, keep the old wait for Node, which only runs servers; derived.
const NODE_AT_START: Duration = Duration::from_secs(10);
/// 60 s: Copilot 2026-12-27, give a cold `up` the same deadline as a restart; derived.
const UP_ANSWERS: Duration = restart_cli::COMES_BACK;
/// 45 s: Copilot 2026-12-27, reserve the usual 15 seconds for the rest of startup; derived.
const DESK_AT_START: Duration = UP_ANSWERS.saturating_sub(Duration::from_secs(15));

/// Gets Node, which Desk and many tool servers run on, if this computer lacks it, makes the agent's
/// own desk, and fetches the Desk this build pins and the plugins the agent names, before a daemon
/// starts, so its first turn has their skills. The daemon starts without them when that takes longer
/// than `limit` or fails: an agent on a slow line still answers, and gets the skills once they come.
/// Node is tried until it comes, and the servers that wait for it then start; Desk's own servers get
/// it if it isn't there when they start.
fn prepare_desk(daemon: &Daemon, limit: Duration) {
    /// As long as a voice note's or a video's tools wait (`MediaPolicy::set_up_retry`).
    const TRY_AGAIN: Duration = Duration::from_secs(60);
    let home = user_home_dir();
    let agent = &daemon.bundle().agent;
    let (desk, plugins) = (agent.desk, agent.plugins.clone());
    let own = daemon.bundle().root().join("desk");
    let (node_done, node) = mpsc::channel();
    let (done, fetched) = mpsc::channel();
    let start = Instant::now();
    std::thread::spawn(move || {
        let tools = ouro_core::tools::Tools::of_this_computer();
        while tools.can_get("node") {
            let got = tools.get("node");
            let failed = got.is_err();
            let _ = node_done.send(got);
            if !failed {
                return;
            }
            std::thread::sleep(TRY_AGAIN);
        }
        let _ = node_done.send(Ok(()));
    });
    std::thread::spawn(move || {
        let Some(home) = home else {
            let _ = done.send(Ok(()));
            return;
        };
        if desk && let Err(e) = std::fs::create_dir_all(&own) {
            let _ = done.send(Err(format!("{}: {e}", own.display())));
            return;
        }
        ouro_daemon::hands::desk::fetch(&home, desk, &plugins, |result| {
            let _ = done.send(result);
        });
    });
    use ouro_core::telemetry::{EchoSink, Level, RedactingSink, TelemetryEvent, TelemetrySink};
    let log = RedactingSink::new(
        EchoSink::stderr(daemon.telemetry_sink(), Level::Warn),
        daemon.redactor(),
    );
    finish_desk(node, fetched, start, limit, |why| {
        log.emit(
            TelemetryEvent::new(
                "daemon",
                "desk_not_ready",
                Level::Warn,
                daemon.clock().now_ms(),
            )
            .attr("error", why),
        );
    });
}

/// Waits for Node a little, and for Desk and the plugins up to `limit`. `warn` hears of each that
/// didn't come.
fn finish_desk(
    node: mpsc::Receiver<Result<(), String>>,
    fetched: mpsc::Receiver<Result<(), String>>,
    start: Instant,
    limit: Duration,
    mut warn: impl FnMut(String),
) {
    match node.recv_timeout(NODE_AT_START.min(limit).saturating_sub(start.elapsed())) {
        Ok(Ok(())) => {}
        Ok(Err(why)) => warn(why),
        Err(mpsc::RecvTimeoutError::Timeout) => {
            warn("Node is still downloading in the background".into());
        }
        Err(mpsc::RecvTimeoutError::Disconnected) => {
            warn("Node setup stopped without reporting a result".into());
        }
    }
    match fetched.recv_timeout(limit.saturating_sub(start.elapsed())) {
        Ok(Ok(())) => {}
        Ok(Err(why)) => warn(why),
        Err(mpsc::RecvTimeoutError::Timeout) => {
            warn("the download is slow and goes on in the background".into());
        }
        Err(mpsc::RecvTimeoutError::Disconnected) => {
            warn("Desk and plugin setup stopped without reporting a result".into());
        }
    }
}

pub(crate) fn user_home_dir() -> Option<PathBuf> {
    #[cfg(windows)]
    let vars = ["USERPROFILE", "HOME"];
    #[cfg(not(windows))]
    let vars = ["HOME", "USERPROFILE"];
    vars.iter().find_map(|key| {
        std::env::var_os(key)
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
    })
}

fn env_agent_home() -> Option<PathBuf> {
    std::env::var_os("OURO_AGENT_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

/// The folders agents are kept in: `OURO_AGENT_HOME` and its `AgentBundles` when it is set,
/// otherwise `~/AgentBundles`.
fn agent_folders(agent_home: Option<&Path>, user_home: Option<&Path>) -> Vec<PathBuf> {
    let Some(home) = agent_home else {
        return user_home
            .map(|h| h.join("AgentBundles"))
            .into_iter()
            .collect();
    };
    let nested = Some(home.join("AgentBundles")).filter(|n| n.is_dir());
    std::iter::once(home.to_path_buf()).chain(nested).collect()
}

/// The agent a command with neither `--bundle` nor `--agent` is about: the one whose folder it
/// runs in, at any depth, or else the only one on ouro-v2 that is turned on, leaving out those
/// with no real model when there is one that has. An agent on v1 is never picked, so
/// `up` typed anywhere can't start one on ouro-v2.
fn only_agent(
    here: &Path,
    agent_home: Option<&Path>,
    user_home: Option<&Path>,
) -> std::result::Result<PathBuf, Box<AxErrorShape>> {
    let is_agent = |dir: &Path| dir.join("agent.json").exists();
    // A bundle that lost its agent.json is still the one meant.
    let is_bundle = |dir: &Path| {
        dir.extension().is_some_and(|e| e == "ouro")
            || (is_agent(dir) && dir.join("bundle-meta.json").exists())
    };
    if is_agent(here) {
        return Ok(here.to_path_buf());
    }
    if let Some(around) = here.ancestors().find(|dir| is_bundle(dir)) {
        return Ok(around.to_path_buf());
    }
    if let Some(home) = agent_home.filter(|h| is_agent(h)) {
        return Ok(home.to_path_buf());
    }
    let folders = agent_folders(agent_home, user_home);
    let mut agents = std::collections::BTreeMap::new();
    for folder in &folders {
        for (name, found) in ouro_update::v2_agents(folder) {
            agents.entry(name).or_insert(found);
        }
    }
    let mut on: Vec<_> = agents.iter().filter(|(_, (_, on))| *on).collect();
    // One made to try ouro-v2 gives way to a real one.
    if on.len() > 1 {
        let real = |bundle: &Path| {
            !ouro_update::object(&bundle.join("agent.json"))
                .is_some_and(|a| tryout::has_no_model(&a))
        };
        if on.iter().any(|(_, (bundle, _))| real(bundle)) {
            on.retain(|(_, (bundle, _))| real(bundle));
        }
    }
    if let [(_, (bundle, _))] = on.as_slice() {
        return Ok(bundle.clone());
    }
    let mut names: Vec<String> = on.into_iter().map(|(name, _)| name.clone()).collect();
    let (code, problem) = if !names.is_empty() {
        let several = format!("{} agents here run on ouro-v2", names.len());
        ("which_agent", several)
    } else if agents.is_empty() {
        let places: Vec<_> = folders.iter().map(|f| f.display().to_string()).collect();
        let none = format!(
            "this folder isn't an agent, and no agent in {} runs on ouro-v2",
            if places.is_empty() {
                "~/AgentBundles".into()
            } else {
                places.join(" or ")
            }
        );
        ("agent_not_found", none)
    } else {
        names.extend(agents.into_keys());
        let off = "every agent on ouro-v2 here is turned off (`enabled` in agent.json)";
        ("which_agent", off.into())
    };
    let choices: Vec<_> = names
        .iter()
        .map(|name| format!("`--agent {}`", memory_cli::shell_word(name)))
        .collect();
    let fix = if choices.is_empty() {
        format!(
            "make an agent with `npx ouro.bot@latest hatch`, copy one here with `npx ouro.bot@latest clone <remote>`, or add `--bundle <path/to/agent.ouro>`; to try {TOOL_NAME} with no account or key, run `{TOOL_NAME} up --synthetic`; for an agent on v1, use `ouro`"
        )
    } else {
        format!("run it again with {}", choices.join(" or "))
    };
    Err(Box::new(AxErrorShape {
        code: code.into(),
        exit: EXIT_ERROR,
        thing: "--agent".into(),
        problem,
        fix: Some(fix),
        actor: Some("agent-runnable".into()),
        valid: Some(names).filter(|names| !names.is_empty()),
        detail: None,
    }))
}

/// Resolves `--agent <name>` against `OURO_AGENT_HOME` (when set) or `~/AgentBundles/<name>.ouro`.
///
/// Discovery order:
/// 1. When `agent_home` (`OURO_AGENT_HOME`) is set:
///    - If `agent_home` itself is a `.ouro` bundle (`agent_home/agent.json` exists) matching `<name>`
///      (or `<name> == "default"`), return `agent_home`.
///    - Search `agent_home` and `agent_home/AgentBundles` for `<name>.ouro/agent.json` (or a
///      `*.ouro` bundle whose `agent.json` `"name"` matches `<name>`).
/// 2. Otherwise search `<user_home>/AgentBundles` for `<name>.ouro/agent.json` (or a `*.ouro`
///    bundle whose `agent.json` `"name"` matches `<name>`).
/// 3. For `<name> == "default"`, if no `default.ouro` exists and the searched root(s) hold
///    exactly one non-library `.ouro` bundle, resolve to that unique bundle.
pub fn resolve_agent_bundle(
    name: &str,
    agent_home: Option<&Path>,
    user_home: Option<&Path>,
) -> std::result::Result<PathBuf, AgentResolveError> {
    let trimmed = name.trim();
    let stem = trimmed.strip_suffix(".ouro").unwrap_or(trimmed);
    if stem.is_empty() {
        return Err(AgentResolveError::InvalidName {
            name: name.to_string(),
            reason: "agent name must not be empty".into(),
        });
    }
    if stem == "."
        || stem == ".."
        || stem.contains('/')
        || stem.contains('\\')
        || stem.contains('\0')
        || stem.contains("..")
        || stem.contains(':')
    {
        return Err(AgentResolveError::InvalidName {
            name: name.to_string(),
            reason: "agent name must be a plain bundle name without path separators or `..`".into(),
        });
    }

    let expected_dir = format!("{stem}.ouro");
    if let Some(home) = agent_home
        && home.join("agent.json").is_file()
    {
        let meta = read_bundle_manifest_meta(home);
        let dir_matches = home
            .file_name()
            .and_then(|s| s.to_str())
            .is_some_and(|n| n == expected_dir);
        let name_matches = meta
            .as_ref()
            .and_then(|(n, _)| n.as_deref())
            .is_some_and(|n| n == stem);
        if stem == "default" || dir_matches || name_matches {
            return Ok(home.to_path_buf());
        }
    }
    let search_roots = agent_folders(agent_home, user_home);

    let mut available_set: BTreeSet<String> = BTreeSet::new();
    let mut non_library_bundles: Vec<PathBuf> = Vec::new();
    let mut seen_paths: BTreeSet<PathBuf> = BTreeSet::new();

    for root in &search_roots {
        let direct = root.join(&expected_dir);
        if direct.join("agent.json").is_file() {
            return Ok(direct);
        }

        let Ok(entries) = std::fs::read_dir(root) else {
            continue;
        };
        let mut dirs: Vec<PathBuf> = entries
            .filter_map(|e| e.ok().map(|entry| entry.path()))
            .filter(|p| {
                p.is_dir()
                    && p.file_name()
                        .and_then(|s| s.to_str())
                        .is_some_and(|n| n.ends_with(".ouro"))
                    && p.join("agent.json").is_file()
            })
            .collect();
        dirs.sort();

        for bundle_path in dirs {
            let meta = read_bundle_manifest_meta(&bundle_path);
            let dir_stem = bundle_path
                .file_name()
                .and_then(|s| s.to_str())
                .and_then(|n| n.strip_suffix(".ouro"))
                .unwrap_or_default()
                .to_string();
            let manifest_name = meta.as_ref().and_then(|(n, _)| n.clone());
            let is_library = meta.as_ref().is_some_and(|(_, lib)| *lib);

            if manifest_name.as_deref() == Some(stem) {
                return Ok(bundle_path);
            }
            if !is_library {
                if !dir_stem.is_empty() {
                    available_set.insert(dir_stem);
                }
                if seen_paths.insert(bundle_path.clone()) {
                    non_library_bundles.push(bundle_path);
                }
            }
        }
    }

    if stem == "default" && non_library_bundles.len() == 1 {
        return Ok(non_library_bundles.remove(0));
    }

    Err(AgentResolveError::NotFound {
        name: stem.to_string(),
        searched: search_roots,
        available: available_set.into_iter().collect(),
    })
}

/// `path` from the root of the file system. One that ends in `..` is followed to the folder it
/// means, since an agent without a name in `agent.json` is named by its bundle's folder.
fn absolute(path: &Path) -> PathBuf {
    let full = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    match full.file_name() {
        Some(_) => full,
        None => full.canonicalize().unwrap_or(full),
    }
}

/// The bundle a command is about, always as [`absolute`] gives it.
fn resolve_bundle_dir(
    p: &Parsed,
) -> std::result::Result<PathBuf, std::result::Result<Box<OutcomeBuilder>, Usage>> {
    let bundle = find_bundle_dir(p)?;
    Ok(p.bundle.get_or_init(|| bundle).clone())
}

fn find_bundle_dir(
    p: &Parsed,
) -> std::result::Result<PathBuf, std::result::Result<Box<OutcomeBuilder>, Usage>> {
    if let Some(bundle) = flag(p, "bundle") {
        return Ok(absolute(Path::new(bundle)));
    }
    if let Some(agent_name) = flag(p, "agent") {
        let agent_home = env_agent_home();
        let user_home = user_home_dir();
        return match resolve_agent_bundle(agent_name, agent_home.as_deref(), user_home.as_deref()) {
            Ok(path) => Ok(absolute(&path)),
            Err(AgentResolveError::InvalidName { name, reason }) => Err(Err(Usage {
                thing: format!("--agent {name}"),
                problem: reason,
                fix: format!(
                    "pass a valid agent name like `{TOOL_NAME} {} --agent default` or specify `--bundle <path/to/agent.ouro>`",
                    p.command
                ),
                valid: vec!["--agent <name>".into(), "--bundle <path>".into()],
            })),
            Err(AgentResolveError::NotFound {
                name,
                searched,
                available,
            }) => {
                let searched_str: Vec<String> =
                    searched.iter().map(|d| d.display().to_string()).collect();
                let where_text = if searched_str.is_empty() {
                    "standard bundle locations (HOME/USERPROFILE and OURO_AGENT_HOME are unset)"
                        .to_string()
                } else {
                    searched_str.join(", ")
                };
                let problem = if name == "default" && available.len() > 1 {
                    format!(
                        "multiple agent bundles exist in {where_text} ({}) and none is named `default`",
                        available.join(", ")
                    )
                } else {
                    format!("no .ouro bundle found for agent `{name}` in {where_text}")
                };
                let fix = if !available.is_empty() {
                    let choices = available
                        .iter()
                        .map(|a| format!("--agent {}", memory_cli::shell_word(a)))
                        .collect::<Vec<_>>()
                        .join(", ");
                    format!(
                        "choose an available agent ({choices}) or pass `--bundle <path/to/agent.ouro>`"
                    )
                } else if let Some(first) = searched.first() {
                    format!(
                        "pass `--bundle <path/to/agent.ouro>`, set OURO_AGENT_HOME, or create `{}`",
                        first
                            .join(format!("{name}.ouro"))
                            .join("agent.json")
                            .display()
                    )
                } else {
                    "pass `--bundle <path/to/agent.ouro>` or set OURO_AGENT_HOME to your AgentBundles directory".into()
                };
                let valid = if available.is_empty() {
                    None
                } else {
                    Some(available.clone())
                };
                Err(Ok(Box::new(OutcomeBuilder::failed(
                    &p.command,
                    AxErrorShape {
                        code: "agent_not_found".into(),
                        exit: EXIT_ERROR,
                        thing: format!("--agent {name}"),
                        problem,
                        fix: Some(fix),
                        actor: Some("agent-runnable".into()),
                        valid,
                        detail: Some(json!({
                            "agent": name,
                            "searched": searched_str,
                            "available": available,
                        })),
                    },
                ))))
            }
        };
    }
    only_agent(
        &absolute(Path::new(".")),
        env_agent_home().as_deref(),
        user_home_dir().as_deref(),
    )
    .map(|bundle| absolute(&bundle))
    .map_err(|error| Ok(Box::new(OutcomeBuilder::failed(&p.command, *error))))
}

fn execute(
    p: &Parsed,
    stdin: &mut dyn Read,
    stdout: Stdout,
) -> std::result::Result<ExecResult, Usage> {
    if p.command == "help" {
        return help(p.args.get("command").map(String::as_str));
    }

    if p.command == "version" {
        let text = ouro_core::build::describe(TOOL_NAME);
        let mut out = OutcomeBuilder::done("version", &text);
        out.postcondition = Postcondition {
            checked: true,
            holds: Some(true),
            how: "reported compiled ouro-v2 version".into(),
        };
        let mut info = ouro_daemon::installation::current();
        info["tool"] = json!(TOOL_NAME);
        if p.json
            && let Ok(dir) = updater::default_install_dir()
        {
            let (kept, hold) =
                previous::info(&dir, ouro_core::Clock::now_ms(&ouro_core::SystemClock));
            info["previous"] = kept;
            info["hold"] = hold;
        }
        out.data = Some(info);
        return Ok(ExecResult::Outcome {
            outcome: Box::new(out),
            text,
        });
    }

    if p.command == "rollback" {
        return Ok(previous::command());
    }

    if p.command == "update" {
        if has(p, "at-lull") {
            let others = ["check", "version", "from-main", "install-dir", "repo"];
            if let Some(other) = others.iter().find(|key| has(p, key)) {
                return Err(Usage {
                    thing: "--at-lull".into(),
                    problem: format!(
                        "the lull job installs the latest release where its program is, so it takes no --{other}"
                    ),
                    fix: format!("run `{TOOL_NAME} update --{other} ...` without --at-lull"),
                    valid: vec!["--at-lull".into()],
                });
            }
            return Ok(auto_update::command(flag(p, "bundle")));
        }
        if has(p, "from-main") {
            return install_main(p);
        }
        let repo = flag(p, "repo").unwrap_or(updater::DEFAULT_REPO);
        if let Err(problem) = updater::validate_repo(repo) {
            return Err(Usage {
                thing: "--repo".into(),
                problem,
                fix: format!("pass `--repo {}`", updater::DEFAULT_REPO),
                valid: vec![updater::DEFAULT_REPO.into()],
            });
        }
        let requested_version = flag(p, "version").map(str::to_string);
        if let Some(ref tag) = requested_version
            && let Err(problem) = updater::validate_tag(tag)
        {
            return Err(Usage {
                thing: "--version".into(),
                problem,
                fix: format!(
                    "pass a `v2-*` release tag, e.g. `{TOOL_NAME} update --version v2-0.1.0 --check`"
                ),
                valid: vec!["v2-<semver>".into()],
            });
        }
        let target = match updater::current_target() {
            Ok(t) => t,
            Err(problem) => {
                let o = OutcomeBuilder::failed(
                    "update",
                    AxErrorShape {
                        code: "unsupported_target".into(),
                        exit: EXIT_ERROR,
                        thing: "update".into(),
                        problem,
                        fix: Some(
                            "build `ouro-v2` from source with `cargo build --release`".into(),
                        ),
                        actor: Some("agent-runnable".into()),
                        valid: None,
                        detail: None,
                    },
                );
                let text = o
                    .error
                    .as_ref()
                    .map(|s| error_line(TOOL_NAME, s))
                    .unwrap_or_default();
                return Ok(ExecResult::Outcome {
                    outcome: Box::new(o),
                    text,
                });
            }
        };
        let opts = updater::UpdateOptions {
            current_version: cli_version().to_string(),
            repo: repo.to_string(),
            requested_version,
            check_only: has(p, "check"),
            older: false,
            failed: Vec::new(),
            install_dir: flag(p, "install-dir").map(PathBuf::from),
            target,
        };
        let transport = updater::HttpsReleaseTransport::new(cli_version());
        return Ok(match updater::run_update(&opts, &transport) {
            Ok(updater::UpdateResult::Check(rep)) => {
                let local = !rep.current_version.starts_with("v2-");
                let fresh = rep.current_version == updater::NOT_INSTALLED;
                let install = suggested_install(p, &rep.current_version, &rep.latest_version);
                let text = if fresh {
                    format!(
                        "not installed in the selected directory; {} available (sha256={}). Run `{install}`",
                        rep.latest_version, rep.sha256
                    )
                } else if rep.update_available {
                    format!(
                        "update available: {} -> {} ({}, sha256={})",
                        rep.current_version, rep.latest_version, rep.asset, rep.sha256
                    )
                } else if rep.current_version == "unverified" {
                    format!(
                        "installed version unverified; to request this release, run `{install}` (sha256={})",
                        rep.sha256
                    )
                } else if local {
                    format!(
                        "local build {}; to switch to the published release, run `{install}` (sha256={})",
                        rep.current_version, rep.sha256
                    )
                } else {
                    format!(
                        "up to date: {} (latest {}, sha256={})",
                        rep.current_version, rep.latest_version, rep.sha256
                    )
                };
                let text = text
                    + &bad_release::say(&rep.marked, &rep.current_version, &rep.latest_version);
                let mut out = OutcomeBuilder::done("update", &text);
                out.target = Some(AxRef {
                    kind: "release".into(),
                    id: rep.latest_version.clone(),
                    name: Some(rep.asset.clone()),
                });
                out.postcondition = Postcondition {
                    checked: true,
                    holds: Some(true),
                    how: "queried GitHub Releases and SHA256SUMS.txt without modifying disk".into(),
                };
                out.data = Some(rep.to_json());
                if rep.update_available || local {
                    out.next = vec![next_step(
                        format!("{install} --json"),
                        if fresh && opts.requested_version.is_none() {
                            "recheck the destination and install the latest verified release if needed"
                        } else {
                            "download, verify SHA-256, and atomically install this release"
                        },
                    )];
                }
                ExecResult::Outcome {
                    outcome: Box::new(out),
                    text,
                }
            }
            Ok(updater::UpdateResult::UpToDate(rep)) => {
                let mut text = if rep.current_version.starts_with("v2-") {
                    format!(
                        "already up to date: {} (latest {})",
                        rep.current_version, rep.latest_version
                    )
                } else {
                    format!(
                        "kept local build {}; to switch to a release, run `{}`",
                        rep.current_version,
                        update_command(p, Some(&rep.latest_version))
                    )
                };
                text += &bad_release::say(&rep.marked, &rep.current_version, &rep.latest_version);
                let mut out = OutcomeBuilder::done("update", &text);
                out.target = Some(AxRef {
                    kind: "release".into(),
                    id: rep.latest_version.clone(),
                    name: Some(rep.asset.clone()),
                });
                out.data = Some(rep.to_json());
                let dir = opts.install_dir.clone();
                if let Some(dir) = dir.or_else(|| updater::default_install_dir().ok()) {
                    restart_onto(&dir, None, &mut out, &mut text);
                }
                ExecResult::Outcome {
                    outcome: Box::new(out),
                    text,
                }
            }
            Ok(updater::UpdateResult::Installed(ins)) => {
                let change = if ins.current_version == updater::NOT_INSTALLED {
                    format!("installed ouro-v2 {}", ins.latest_version)
                } else {
                    format!(
                        "updated ouro-v2 {} -> {}",
                        ins.current_version, ins.latest_version
                    )
                };
                let mut text = format!(
                    "{change} in {} ({} binary/binaries, sha256={})",
                    ins.install_dir.display(),
                    ins.installed_binaries.len(),
                    ins.sha256
                );
                text += &bad_release::say(&ins.marked, &ins.current_version, &ins.latest_version);
                text.push_str(&previous::hold_says(&ins.held));
                let mut out = OutcomeBuilder::done("update", &text);
                out.target = Some(AxRef {
                    kind: "release".into(),
                    id: ins.latest_version.clone(),
                    name: Some(ins.asset.clone()),
                });
                out.postcondition = Postcondition {
                    checked: true,
                    holds: Some(true),
                    how: "verified archive SHA-256 against SHA256SUMS.txt and atomically swapped binaries".into(),
                };
                out.data = Some(ins.to_json());
                let binary = match updater::current_main_binary() {
                    Ok(name) => ins.install_dir.join(name),
                    Err(problem) => {
                        return Ok(refused(Box::new(failure(
                            "update",
                            "update_failed",
                            problem,
                            "check the running native executable".into(),
                        ))));
                    }
                };
                out.next = vec![next_step(
                    format!("{} --version", ouro_core::ouro_cli::program_word(&binary)),
                    "confirm the installed binary version",
                )];
                restart_onto(&ins.install_dir, None, &mut out, &mut text);
                ExecResult::Outcome {
                    outcome: Box::new(out),
                    text,
                }
            }
            Ok(updater::UpdateResult::InstalledUnpacked(ins)) => {
                let binary = ins.install_dir.join(&ins.main);
                let again = runnable_command(&update_command(p, None), &binary);
                let mut text = format!(
                    "installed ouro-v2 {} in {} ({} programs), the release unpacked in {}. A newer one couldn't be looked for or downloaded: {}. To check later, run `{again}`",
                    ins.version,
                    ins.install_dir.display(),
                    ins.installed_binaries.len(),
                    ins.from.display(),
                    ins.lookup_problem,
                );
                let mut out = OutcomeBuilder::done("update", &text);
                out.target = Some(AxRef {
                    kind: "release".into(),
                    id: ins.version.clone(),
                    name: None,
                });
                out.postcondition = Postcondition {
                    checked: true,
                    holds: Some(true),
                    how: "read the same release from every unpacked program's build record, copied them all and atomically placed them".into(),
                };
                out.data = Some(ins.to_json());
                out.next = vec![
                    next_step(
                        format!("{} --version", ouro_core::ouro_cli::program_word(&binary)),
                        "confirm the installed binary version",
                    ),
                    next_step(again, "check for a newer release later"),
                ];
                restart_onto(&ins.install_dir, None, &mut out, &mut text);
                ExecResult::Outcome {
                    outcome: Box::new(out),
                    text,
                }
            }
            Err(problem) | Ok(updater::UpdateResult::NoneGood { why: problem, .. }) => {
                let limited = problem.starts_with(updater::RATE_LIMITED);
                let code = if limited {
                    "rate_limited"
                } else if schema_compatibility::refused(&problem) {
                    "database_incompatible"
                } else if problem.contains("SHA-256") {
                    "checksum_mismatch"
                } else {
                    "update_failed"
                };
                let check = update_command(p, flag(p, "version"));
                let fix = if limited {
                    let check_flag = if has(p, "check") { " --check" } else { "" };
                    let mut again = format!("{check}{check_flag}");
                    if let Ok(program) = std::env::current_exe() {
                        again = runnable_command(&again, &program);
                    }
                    rate_limit_fix(&again, repo, &problem)
                } else if schema_compatibility::refused(&problem) {
                    schema_compatibility::REPAIR.to_owned()
                } else if schema_compatibility::busy(&problem) {
                    format!("run `{check}` again in a minute")
                } else if code == "checksum_mismatch" {
                    format!(
                        "retry `{check} --check --json` or verify the release assets on https://github.com/{repo}/releases"
                    )
                } else if problem.contains("is marked bad") {
                    "wait for the next release, or name one to install it anyway with `--version <tag>`"
                        .into()
                } else if problem.contains("unverified") {
                    format!("run `{check} --check --json` and review the explicit install command")
                } else {
                    format!("check network connectivity and retry `{check} --check --json`")
                };
                let o = OutcomeBuilder::failed(
                    "update",
                    AxErrorShape {
                        code: code.into(),
                        exit: EXIT_ERROR,
                        thing: "update".into(),
                        problem,
                        fix: Some(fix),
                        actor: Some("agent-runnable".into()),
                        valid: None,
                        detail: None,
                    },
                );
                let text = o
                    .error
                    .as_ref()
                    .map(|s| error_line(TOOL_NAME, s))
                    .unwrap_or_default();
                ExecResult::Outcome {
                    outcome: Box::new(o),
                    text,
                }
            }
        });
    }

    if p.command == "restart" && has(p, "sense") && has(p, "replacing") {
        return Err(Usage {
            thing: "--sense".into(),
            problem: "`--sense` can't be combined with `--replacing`".into(),
            fix: "leave out `--replacing` to restart only one sense".into(),
            valid: vec!["--sense".into(), "--agent".into(), "--bundle".into()],
        });
    }
    #[cfg(windows)]
    if p.command == "doctor"
        && has(p, "windows-shell")
        && (!has(p, "bundle")
            || p.flags
                .keys()
                .any(|k| !matches!(k.as_str(), "bundle" | "windows-shell")))
    {
        return Err(Usage {
            thing: "--windows-shell".into(),
            problem: "install or uninstall only for one explicit bundle".into(),
            fix: "run `ouro-v2 doctor --bundle <path> --windows-shell install` or replace install with uninstall".into(),
            valid: vec!["--bundle".into(), "--windows-shell".into()],
        });
    }
    if p.command == "doctor"
        && flag(p, "sense").is_some()
        && let Some(other) = ["all", "fix", "tell"].into_iter().find(|o| has(p, o))
    {
        return Err(Usage {
            thing: "--sense".into(),
            problem: format!("`--sense` can't be combined with `--{other}`"),
            fix: format!("leave out `--{other}`"),
            valid: vec!["--sense".into(), "--agent".into(), "--bundle".into()],
        });
    }
    if p.command == "doctor"
        && has(p, "moved")
        && let Some(other) = ["all", "fix", "tell", "sense"]
            .into_iter()
            .find(|o| has(p, o) || flag(p, o).is_some())
    {
        return Err(Usage {
            thing: "--moved".into(),
            problem: format!("`--moved` can't be combined with `--{other}`"),
            fix: format!("leave out `--{other}`"),
            valid: vec!["--moved".into(), "--agent".into(), "--bundle".into()],
        });
    }
    if p.command == "doctor" && has(p, "dry-run") && !has(p, "fix") {
        return Err(Usage {
            thing: "--dry-run".into(),
            problem: "--dry-run previews --fix, which was not given".into(),
            fix: format!(
                "run `{TOOL_NAME} doctor --fix --dry-run` to see the repairs, or drop --dry-run"
            ),
            valid: vec!["--fix".into(), "--fix --dry-run".into()],
        });
    }

    if p.command == "doctor" && has(p, "progress") {
        doctor_progress::say();
        doctor_progress::checking("whether its bundle opens", &Value::Null);
    }
    if p.command == "doctor"
        && let Some(asked) = ["in-hand", "owner", "until", "on"]
            .into_iter()
            .find(|f| flag(p, f).is_some())
    {
        return doctor_in_hand(p, asked);
    }

    if p.command == "doctor"
        && !has(p, "dry-run")
        // Always about this machine.
        && !has(p, "moved")
        && (flag(p, "bundle").is_none() || flag(p, "tell").is_some())
        && let Some(result) = doctor_for_fleet(p)
    {
        return result;
    }

    // A backup is checked anywhere, before it is restored: no bundle needed.
    if p.command == "backup verify" {
        return backup_cli::verify(p);
    }

    // Its bundle isn't here yet.
    if p.command == "clone" {
        return clone_cli::run(p);
    }

    // The reader serves every agent on the Mac: no bundle needed.
    if p.command == "connect-messages" {
        return Ok(connect_messages(flag(p, "for"), flag(p, "from")));
    }

    // The agent isn't there yet: the answers say which one to make.
    if p.command == "hatch" {
        return Ok(hatch::run(p));
    }
    // It makes its own agent, and must never be handed a real one.
    if p.command == time_turns::COMMAND {
        return Ok(time_turns::command(p));
    }
    // Asked before an agent is made, so there is no bundle yet.
    if p.command == "auth" && has(p, "can-keep") {
        if let Some(other) = [
            "check",
            "delete",
            "from-vault",
            "credential-stdin",
            "credential-file",
        ]
        .into_iter()
        .find(|other| has(p, other) || flag(p, other).is_some())
        {
            return Ok(auth_refused(
                format!(
                    "`--can-keep` only asks about this machine, and `--{other}` does something with a credential"
                ),
                "pass one of them".into(),
                "agent-runnable",
            ));
        }
        return Ok(auth_can_keep(&ouro_daemon::OsKeychain));
    }

    let bundle_dir = match resolve_bundle_dir(p) {
        Ok(dir) => dir,
        Err(Ok(o)) => {
            let nobody = o
                .error
                .as_ref()
                .is_some_and(|e| e.code == "agent_not_found");
            let named = flag(p, "agent").is_some() || flag(p, "bundle").is_some();
            let folder = agent_folders(env_agent_home().as_deref(), user_home_dir().as_deref())
                .pop()
                .filter(|_| p.command == "up" && has(p, "synthetic") && nobody && !named);
            return match folder {
                Some(folder) => up_with_a_tryout(p, stdin, stdout, &folder),
                None => Ok(refused(o)),
            };
        }
        Err(Err(usage)) => return Err(usage),
    };
    // Before the bundle is opened: a frozen daemon may hold its database.
    if p.command == "mind" {
        return Ok(minder::command(&bundle_dir, flag(p, "wait")));
    }
    if p.command == "undo-later" {
        let undo = arg(p, "command").unwrap_or_default();
        let what = flag(p, "what").unwrap_or_default();
        return Ok(undo::command(&bundle_dir, undo, what, flag(p, "minutes")));
    }
    if p.command == "undo-later keep" {
        return Ok(undo::keep_cli(&bundle_dir, arg(p, "number")));
    }
    let daemon = match Daemon::open(&bundle_dir) {
        Ok(d) => d,
        Err(e) => {
            if p.command == "status"
                && !Startup::in_progress(&bundle_dir)
                && !previous_daemon_exited(&bundle_dir)
                && let Some(desc) = contact_descriptor(&bundle_dir)
            {
                let _ = p.status_daemon.set((desc, false));
            }
            let o = daemon_error_outcome(
                &p.command,
                &e,
                "agent-runnable",
                &format!(
                    "point --bundle at a .ouro directory containing agent.json, e.g. `{TOOL_NAME} status --bundle ~/AgentBundles/me.ouro`"
                ),
            );
            if p.command == "up"
                && has(p, "foreground")
                && !has(p, "check")
                && let Some(error) = &o.error
            {
                early_end::leave(&bundle_dir, error);
            }
            let text = o
                .error
                .as_ref()
                .map(|s| error_line(TOOL_NAME, s))
                .unwrap_or_default();
            return Ok(ExecResult::Outcome {
                outcome: Box::new(o),
                text,
            });
        }
    };
    execute_for_bundle(p, stdin, stdout, daemon, &doctor_report::report)
}

/// `up --synthetic` where there is no agent: makes one to try and starts it.
fn up_with_a_tryout(
    p: &Parsed,
    stdin: &mut dyn Read,
    stdout: Stdout,
    folder: &Path,
) -> std::result::Result<ExecResult, Usage> {
    if has(p, "check") {
        let text = format!(
            "No agent here runs on {TOOL_NAME} yet. `{TOOL_NAME} up --synthetic` would make one to try, `{}`, in {} and start it.",
            tryout::NAME,
            folder.display()
        );
        return Ok(ExecResult::Outcome {
            outcome: Box::new(OutcomeBuilder::done("up", &text)),
            text,
        });
    }
    let opened = tryout::make(folder)
        .map_err(|e| e.to_string())
        .and_then(|root| {
            let root = p.bundle.get_or_init(|| absolute(&root)).clone();
            Daemon::open(&root)
                .map(|daemon| (root, daemon))
                .map_err(|e| e.to_string())
        });
    let (root, daemon) = match opened {
        Ok(opened) => opened,
        Err(why) => {
            let place = folder.join(format!("{}.ouro", tryout::NAME));
            return Ok(refused(Box::new(failure(
                "up",
                "bundle_unreadable",
                format!(
                    "couldn't make an agent to try in {}: {why}",
                    place.display()
                ),
                format!(
                    "make sure you can write to {} and that nothing else is at that path, then run `{TOOL_NAME} up --synthetic` again",
                    folder.display()
                ),
            ))));
        }
    };
    if has(p, "foreground") {
        // Its answer comes only once it has stopped.
        printing::say_err!("{}", tryout::about(&root));
        return execute_for_bundle(p, stdin, stdout, daemon, &doctor_report::report);
    }
    let mut result = execute_for_bundle(p, stdin, stdout, daemon, &doctor_report::report)?;
    if let ExecResult::Outcome { outcome, text } = &mut result {
        tryout::explain(&root, outcome, text);
    }
    Ok(result)
}

/// The status of an agent whose daemon has stopped. The daemon says it has stopped just before it
/// closes its database, which locks it, so a `status` straight after `down` waits for that.
fn status_when_stopped(daemon: &Daemon) -> ouro_daemon::Result<Value> {
    let give_up = Instant::now() + SOON;
    loop {
        match daemon.status() {
            Err(DaemonError::Arc(e)) if e.is_busy() && Instant::now() < give_up => {
                std::thread::sleep(Duration::from_millis(50));
            }
            done => return done,
        }
    }
}

fn execute_for_bundle(
    p: &Parsed,
    stdin: &mut dyn Read,
    stdout: Stdout,
    daemon: Daemon,
    report: &dyn Fn(&Daemon, &str, bool) -> Value,
) -> std::result::Result<ExecResult, Usage> {
    let lane = parse_lane(p);
    let trust = parse_trust(p);
    let agent = daemon.bundle().agent.name.clone();
    if p.command == "status"
        && let Some(status) = owning_status(&daemon, &agent)
    {
        return Ok(status);
    }
    let offline = has(p, "synthetic")
        || daemon.bundle().agent.lane(lane).provider.as_deref() == Some(SYNTHETIC_PROVIDER);
    let daemon = if offline || (p.command == "up" && has(p, "foreground") && !has(p, "check")) {
        daemon
    } else {
        daemon.with_desk(user_home_dir())
    };

    Ok(match p.command.as_str() {
        "status" => {
            let root = daemon.bundle().root();
            let mut reached = if previous_daemon_exited(root) {
                Reached::Gone
            } else {
                match Reached::probe(root, SOON) {
                    Ok(reached) => reached,
                    Err(stopping) => {
                        return Ok(transition_status(
                            &daemon,
                            agent,
                            "stopping",
                            Some(stopping.pid),
                            stopping.sense_socket.as_deref(),
                        ));
                    }
                }
            };
            let mut answer = None;
            if let Reached::Live(desc, client) = &reached {
                let client = client.clone().with_read_timeout(SOON);
                match client.status_unless_stopping() {
                    Ok(None) => {
                        return Ok(transition_status(
                            &daemon,
                            agent,
                            "stopping",
                            Some(desc.pid),
                            desc.sense_socket.as_deref(),
                        ));
                    }
                    Ok(Some(status))
                        if status["ready"].is_boolean() && status["agent"] == agent =>
                    {
                        answer = Some(Ok(status_with_commit(&client, status)));
                    }
                    Ok(_) => {
                        answer = Some(Err(DaemonError::ControlApi(
                            "invalid daemon status reply".into(),
                        )))
                    }
                    Err(why) if why.starts_with("HTTP ") => {
                        answer = Some(Err(DaemonError::ControlApi(why)))
                    }
                    Err(why) if still_runs(desc) => {
                        reached = Reached::Silent(desc.as_ref().clone(), why);
                    }
                    Err(_) => reached = Reached::Gone,
                }
            }
            let status_daemon = match &reached {
                Reached::Live(desc, _) => Some((desc.as_ref().clone(), true)),
                Reached::Silent(desc, _) => Some((desc.clone(), false)),
                Reached::Gone => None,
            };
            if let Some(reached) = status_daemon {
                let _ = p.status_daemon.set(reached);
            }
            match answer.unwrap_or_else(|| match reached {
                Reached::Gone => status_when_stopped(&daemon),
                _ => daemon.status(),
            }) {
                Ok(mut data) => {
                    if let Some(status) = owning_status(&daemon, &agent) {
                        return Ok(status);
                    }
                    let live = matches!(reached, Reached::Live(..));
                    // This process may read for longer than the daemon, which has work to do.
                    if live
                        && let Some(why) = data["state"]["read_error"].as_str().map(str::to_owned)
                    {
                        fill_unread_locally(&mut data, &daemon, &why);
                    }
                    if let (Reached::Silent(..), Some(obj)) = (&reached, data.as_object_mut()) {
                        leave_live_state_unread(obj);
                    }
                    let lanes = [
                        chat::LaneView::of(&daemon, LaneName::Outward),
                        chat::LaneView::of(&daemon, LaneName::Inner),
                    ];
                    // Starting it here too would run it twice.
                    let on_v1 = matches!(reached, Reached::Gone) && ouro_update::runs_on_v1(root);
                    let runs = !matches!(reached, Reached::Gone);
                    let healing =
                        imessage_health::self_healing_scorecard(&daemon, runs.then_some(&data));
                    if let Some(obj) = data.as_object_mut() {
                        let running = match &reached {
                            Reached::Live(desc, _) => {
                                obj.insert("daemon_addr".into(), json!(desc.addr));
                                Some(desc.as_ref())
                            }
                            Reached::Silent(desc, why) => {
                                obj.insert("ready".into(), json!(false));
                                obj.insert("status".into(), json!("not_answering"));
                                obj.insert(
                                    "daemon_silent".into(),
                                    json!({"pid": desc.pid, "why": why}),
                                );
                                Some(desc)
                            }
                            Reached::Gone => {
                                let status = if on_v1 { "on_v1" } else { "stopped" };
                                if on_v1 || obj["status"] != "partial" {
                                    obj.insert("status".into(), json!(status));
                                }
                                if on_v1 {
                                    obj.insert(
                                        "message".into(),
                                        json!(format!("Agent `{agent}` is not running on ouro-v2")),
                                    );
                                } else if obj["ready"] == json!(true) {
                                    obj.insert(
                                        "message".into(),
                                        json!(format!("Agent `{agent}` is stopped")),
                                    );
                                }
                                None
                            }
                        };
                        obj.insert("daemon_running".into(), json!(running.is_some()));
                        if let Some(sock) = running.and_then(|desc| desc.sense_socket.as_ref()) {
                            obj.entry("sense_socket").or_insert_with(|| json!(sock));
                        }
                        obj.insert("self_healing".into(), healing.to_json());
                        obj.insert(
                            "lanes".into(),
                            json!({"outward": lanes[0].to_json(), "inner": lanes[1].to_json()}),
                        );
                    }
                    let failed_reads: Vec<_> = ["self_healing", "recent_turn_failures"]
                        .into_iter()
                        .filter_map(|part| {
                            data[part]["error"]
                                .as_str()
                                .map(|error| (part, error.to_owned()))
                        })
                        .collect();
                    if !failed_reads.is_empty() && ouro_arc::ReadBudget::stopped().is_some() {
                        let mut parts = data["state"]["unread"]
                            .as_array()
                            .cloned()
                            .unwrap_or_default();
                        let mut errors = data["state"]["read_error"]
                            .as_str()
                            .map(str::to_owned)
                            .into_iter()
                            .collect::<Vec<_>>();
                        for (part, error) in failed_reads {
                            let name = json!(part);
                            if !parts.contains(&name) {
                                parts.push(name);
                            }
                            errors.push(format!("{part}: {error}"));
                        }
                        data["status"] = json!("partial");
                        data["ready"] = json!(false);
                        data["state"]["read_error"] = json!(errors.join("; "));
                        data["state"]["unread"] = json!(parts);
                        let names = parts
                            .iter()
                            .filter_map(Value::as_str)
                            .collect::<Vec<_>>()
                            .join(", ");
                        data["message"] = json!(format!(
                            "Agent `{agent}` was only partly read: {}. Not read: {names}.",
                            errors.join("; ")
                        ));
                    }
                    let ready = data["ready"] == json!(true);
                    let stopped = matches!(reached, Reached::Gone);
                    let headline = format!(
                        "agent {}: {}{}",
                        data["agent"].as_str().unwrap_or(&agent),
                        match (stopped, ready) {
                            _ if on_v1 => "not running on ouro-v2",
                            _ if data["status"] == "partial" => "partly read",
                            (true, true) => "stopped",
                            (true, false) => "stopped, and can't start yet",
                            (false, true) => "ready",
                            (false, false) => "not ready",
                        },
                        match &reached {
                            Reached::Live(desc, _) => format!(" (daemon up at {})", desc.addr),
                            Reached::Silent(desc, _) =>
                                format!(" (daemon running, pid {}, not answering)", desc.pid),
                            Reached::Gone => String::new(),
                        }
                    );
                    let mut lines = vec![headline.clone()];
                    if let Some(line) = partial_line(&data) {
                        lines.push(format!("  {line}"));
                    }
                    if let Some(why) = data["recent_turn_failures"]["error"].as_str() {
                        lines.push(format!("  recent turn failures unreadable: {why}"));
                    }
                    if let Some(why) = data["last_inbound_error"].as_str() {
                        lines.push(format!("  last inbound time unreadable: {why}"));
                    }
                    if let Some(line) = interruption_line(&data) {
                        lines.push(line);
                    }
                    if stopped {
                        lines.push(if on_v1 {
                            format!(
                                "  it is an agent on v1; see it with: ouro status --agent {agent}"
                            )
                        } else if ready {
                            format!("  start it: `{TOOL_NAME} up`")
                        } else {
                            format!("  see what is wrong: `{TOOL_NAME} doctor`")
                        });
                    }
                    let update = (cfg!(target_os = "macos") && daemon.bundle().agent.auto_update)
                        .then(|| auto_update::read_state(user_home_dir().as_deref()))
                        .and_then(|state| auto_update::no_answer(&state));
                    if let Some(says) = update {
                        lines.push(format!("  update: {says}"));
                        data["update_check_failed"] = json!(says);
                    }
                    if live {
                        if let Some(files) = data["process_files"].as_object() {
                            let limit = |key| {
                                files
                                    .get(key)
                                    .and_then(Value::as_u64)
                                    .map_or_else(|| "unlimited".to_string(), |n| n.to_string())
                            };
                            let open = files
                                .get("open")
                                .and_then(Value::as_u64)
                                .map_or_else(|| "unavailable".to_string(), |n| n.to_string());
                            lines.push(format!(
                                "  files: {open} open; soft limit {}, hard limit {} (daemon pid {})",
                                limit("soft_limit"),
                                limit("hard_limit"),
                                files.get("pid").unwrap_or(&Value::Null)
                            ));
                            if let Some(error) = files.get("error").and_then(Value::as_str) {
                                lines.push(format!("    {error}"));
                            }
                        }
                        let restarting = auto_update::restarting_now(user_home_dir().as_deref());
                        let build =
                            doctor_build::report(Some(&data), None, None, restarting.as_ref());
                        lines.push(format!(
                            "  build: {}",
                            build["says"].as_str().unwrap_or_default()
                        ));
                        if build["sense_issues"]
                            .as_array()
                            .is_some_and(|issues| !issues.is_empty())
                            && let Some(fix) = build["fix"].as_str()
                        {
                            lines.push(format!("    Fix: {fix}"));
                        }
                        data["build"] = build;
                    }
                    can_answer::settle(&mut data);
                    let mut headline = headline;
                    if let Some(why) = can_answer::signed_out_line(daemon.bundle().root(), &data) {
                        headline = headline.replacen(": ready", ": can't answer new messages", 1);
                        lines[0].clone_from(&headline);
                        lines.insert(1, why);
                    }
                    let shared =
                        ouro_daemon::providers::backups_on_the_same_sign_in(&daemon.bundle().agent);
                    for view in &lanes {
                        lines.push(format!(
                            "  {}: {}, effort {}, {} window (oldest messages drop past about {})",
                            view.lane.as_str(),
                            view.label(),
                            view.effort_label(),
                            chat::tokens(view.context_window),
                            chat::tokens(view.trims_at)
                        ));
                        let shares = shared.iter().find(|s| s.lane == view.lane.as_str());
                        lines.extend(shares.map(|s| format!("    {}.", s.says())));
                    }
                    lines.push(format!(
                        "  work: {} approval(s) waiting; {} job(s) running{}",
                        count_or_unknown(&data["pending_approvals"]),
                        count_or_unknown(&data["running_jobs"]),
                        pause_note(&data)
                    ));
                    lines.push(format!("  senses: {}", chat::senses_line(&data)));
                    if let Some(week) = doctor_report::imessage_week(&data) {
                        lines.push(format!("  {week}"));
                    }
                    if let Some(late) = healing.late_texts() {
                        lines.push(format!("  late texts: {late}"));
                    }
                    // Quiet while healthy: the line appears only when there is work to repair.
                    if !healing.healthy() {
                        lines.push(format!(
                            "  self-healing: {}; `{TOOL_NAME} doctor` says how to repair it",
                            healing.summary()
                        ));
                    }
                    let text = lines.join("\n");
                    let mut out = OutcomeBuilder::done("status", &headline);
                    if data["state"]["read_error"].is_string() {
                        out.state = OutcomeState::Uncertain;
                        out.postcondition = Postcondition {
                            checked: true,
                            holds: Some(false),
                            how: "some of the status could not be read; its errors name what is missing".into(),
                        };
                        out.next.push(next_step(
                            format!("{TOOL_NAME} status --json"),
                            "retry the unread parts of status",
                        ));
                    }
                    out.target = Some(AxRef {
                        kind: "agent".into(),
                        id: agent,
                        name: None,
                    });
                    out.data = Some(data);
                    if !ready {
                        out.next.push(next_step(
                            format!("{TOOL_NAME} doctor --json"),
                            "see what blocks the bundle",
                        ));
                    } else if !healing.healthy() {
                        out.next.push(next_step(
                            format!("{TOOL_NAME} doctor --json"),
                            "see how to repair the stuck work the self-healing counters found",
                        ));
                    }
                    if stopped && ready && !on_v1 {
                        out.next
                            .push(next_step(format!("{TOOL_NAME} up --json"), "start it"));
                    }
                    if ready && !on_v1 {
                        out.next.push(next_step(
                            format!("{TOOL_NAME} run-turn --message <text> --json"),
                            "run a turn",
                        ));
                    }
                    ExecResult::Outcome {
                        outcome: Box::new(out),
                        text,
                    }
                }
                Err(error) => {
                    let fix = match &error {
                        DaemonError::Arc(ouro_arc::ArcError::SchemaTooOld { .. }) => {
                            format!("run `{TOOL_NAME} migrate-arc`")
                        }
                        DaemonError::Arc(e) if e.is_busy() => {
                            format!("retry `{TOOL_NAME} status` when the database is free")
                        }
                        DaemonError::ControlApi(_) => {
                            format!("retry `{TOOL_NAME} status` or run `{TOOL_NAME} doctor`")
                        }
                        _ => format!("run `{TOOL_NAME} doctor` and inspect state/ouro.db"),
                    };
                    refused(Box::new(failure(
                        "status",
                        "arc_store_error",
                        error.to_string(),
                        fix,
                    )))
                }
            }
        }
        "up" => run_up(p, daemon, lane, stdin),
        "down" => run_down(&daemon),
        "restart" => restart_cli::run(p, &daemon),
        "cancel" => cancel_cli::run(p, &daemon),
        "flight" => flight_cli::run(p, &daemon, stdout),
        "peer-board" => peer_board_cli::run(&daemon, agent),
        #[cfg(windows)]
        "doctor" if has(p, "windows-shell") => {
            let root = daemon.bundle().root();
            let install = flag(p, "windows-shell") == Some("install");
            let result = if install {
                ouro_daemon::install_windows_shell(root)
            } else {
                ouro_daemon::uninstall_windows_shell(root)
            };
            match result {
                Ok(status) => {
                    let action = if install { "installed" } else { "removed" };
                    let text = format!(
                        "{agent}: {action} the Windows shell profile and bundle access entry"
                    );
                    let mut out = OutcomeBuilder::done("doctor", &text);
                    out.data = Some(json!({"sandbox": {"windows": status}}));
                    ExecResult::Outcome {
                        outcome: Box::new(out),
                        text,
                    }
                }
                Err(e) => refused(Box::new(failure(
                    "doctor",
                    "fix_failed",
                    format!("Windows shell: {e}"),
                    "check `ouro-v2 doctor --bundle <path>` in the account that runs this copy"
                        .into(),
                ))),
            }
        }
        "doctor" if has(p, "fix") => {
            doctor_fix::run(&daemon, agent, has(p, "dry-run"), has(p, "probe"))
        }
        "doctor" if has(p, "moved") => {
            let scope = match flag(p, "bundle") {
                Some(bundle) => format!(" --bundle {}", memory_cli::shell_word(bundle)),
                None => format!(" --agent {}", memory_cli::shell_word(&agent)),
            };
            let (data, text) = match doctor_report::moved::run(&daemon, &agent, &scope) {
                Ok(told) => told,
                Err(why) => return Ok(refused(why)),
            };
            let mut out = OutcomeBuilder::done("doctor", doctor_report::moved::headline(&data));
            out.target = Some(AxRef {
                kind: "bundle".into(),
                id: agent,
                name: None,
            });
            out.findings = data["ok"] != true;
            out.postcondition = Postcondition {
                checked: true,
                holds: Some(true),
                how: "asked the running daemon for each sense, model and tool server; `abilities` marks what gave no answer `untried`, and `compared_with` says which machines' records were read"
                    .into(),
            };
            out.data = Some(data);
            out.next = vec![next_step(
                format!("{TOOL_NAME} doctor --moved{scope} --json"),
                "after a fix, try everything again",
            )];
            ExecResult::Outcome {
                outcome: Box::new(out),
                text,
            }
        }
        "doctor" => {
            let scan = doctor_fix::Scan::of(daemon.bundle().root());
            doctor_progress::scanned(&scan.diagnostics);
            let mut data = report(&daemon, &agent, has(p, "probe"));
            if let Some(sense) = flag(p, "sense").filter(|_| !has(p, "probe")) {
                doctor_report::probe_sense(&mut data, daemon.bundle().root(), sense);
            }
            let repairs = doctor_fix::extend_doctor(&scan, &mut data);
            let lines = doctor_report::lines(&data);
            let red = lines.iter().filter(|l| !l.ok).count();
            data["ok"] = json!(red == 0);
            data["lines"] = doctor_report::listed(&data, &lines);
            let ok = red == 0;
            let summary = doctor_report::headline(&lines);
            let text = doctor_report::render(&agent, &lines).join("\n");
            #[cfg(windows)]
            let text = if data["sandbox"]["windows"]["profile"] == false
                && data["sandbox"]["windows"]["entry"] == false
            {
                format!(
                    "{text}\n  shell: AppContainer profile missing, bundle access entry missing. To install both, run `ouro-v2 doctor --bundle <path> --windows-shell install`."
                )
            } else {
                text
            };
            let text = if repairs > 0 {
                format!(
                    "{text}\n  {} ready: `{TOOL_NAME} doctor --fix --dry-run` lists them, `{TOOL_NAME} doctor --fix` makes them",
                    doctor_fix::safe_repairs(repairs)
                )
            } else {
                text
            };
            let mut out = OutcomeBuilder::done("doctor", &summary);
            out.target = Some(AxRef {
                kind: "bundle".into(),
                id: agent,
                name: None,
            });
            out.findings = !ok;
            out.postcondition = Postcondition {
                checked: true,
                holds: Some(true),
                how: "checked each enabled sense against the running daemon (connected, the health it reports) and state/ouro.db (last message, last delivered reply, sends with no receipt), the provider lanes and their live /models offer (skipped when unreachable), the bundle, plugins, sandbox, launchd, stuck runtime work (turns, sends, habits), and state folder and sense-token permissions"
                    .into(),
            };
            out.data = Some(data);
            out.next = vec![next_step(
                format!("{TOOL_NAME} bundle inspect --json"),
                "inspect the bundle's lanes and files",
            )];
            if repairs > 0 {
                out.next.insert(
                    0,
                    next_step(
                        format!("{TOOL_NAME} doctor --fix --dry-run --json"),
                        format!(
                            "see the {} `doctor --fix` would make, without writing",
                            doctor_fix::safe_repairs(repairs)
                        ),
                    ),
                );
            }
            ExecResult::Outcome {
                outcome: Box::new(out),
                text,
            }
        }
        "auth" => {
            let bundle = daemon.bundle();
            run_auth(
                p,
                daemon.credentials(),
                bundle.root(),
                &bundle.agent.name,
                stdin,
            )
        }
        "models" => models_cli::run(p, &daemon),
        "bundle inspect" => {
            let data = daemon.inspect();
            let text = format!("bundle {agent}");
            let mut out = OutcomeBuilder::done("bundle inspect", &text);
            out.target = Some(AxRef {
                kind: "bundle".into(),
                id: agent,
                name: None,
            });
            out.data = Some(data);
            out.next = vec![next_step(
                format!("{TOOL_NAME} doctor --json"),
                "check the bundle for problems",
            )];
            ExecResult::Outcome {
                outcome: Box::new(out),
                text,
            }
        }
        "migrate-arc" => match daemon.migrate_arc() {
            Ok(receipt) => {
                let inserted: u64 = receipt.inserted.values().sum();
                let export_receipt = if has(p, "export") || has(p, "prune-stale") {
                    match daemon.export_snapshots(ExportOptions {
                        prune_stale: has(p, "prune-stale"),
                        require_state_ignored: false,
                    }) {
                        Ok(er) => Some(json!({
                            "written": er.written,
                            "unchanged": er.unchanged,
                            "removed": er.removed,
                            "skipped_modified": er.skipped_modified,
                        })),
                        Err(e) => {
                            let o = daemon_error_outcome(
                                "migrate-arc",
                                &e,
                                "agent-runnable",
                                "check bundle permissions and arc/ directory",
                            );
                            let text = o
                                .error
                                .as_ref()
                                .map(|s| error_line(TOOL_NAME, s))
                                .unwrap_or_default();
                            return Ok(ExecResult::Outcome {
                                outcome: Box::new(o),
                                text,
                            });
                        }
                    }
                } else {
                    None
                };
                let text = format!(
                    "imported {inserted} new record(s); {} quarantined",
                    receipt.quarantined.len()
                );
                let mut out = OutcomeBuilder::done("migrate-arc", &text);
                out.target = Some(AxRef {
                    kind: "bundle".into(),
                    id: agent,
                    name: None,
                });
                out.data = Some(json!({
                    "importer_version": receipt.importer_version,
                    "counts": receipt.counts,
                    "inserted": receipt.inserted,
                    "quarantined": receipt.quarantined,
                    "unknown_kinds": receipt.unknown_kinds,
                    "diagnostics": receipt.diagnostics,
                    "export": export_receipt,
                }));
                out.next = vec![next_step(
                    format!("{TOOL_NAME} status --json"),
                    "see the imported record counts",
                )];
                ExecResult::Outcome {
                    outcome: Box::new(out),
                    text,
                }
            }
            Err(e) => {
                let o = daemon_error_outcome(
                    "migrate-arc",
                    &e,
                    "agent-runnable",
                    "check the arc/ directory and confirm no v1 daemon holds its lock",
                );
                let text = o
                    .error
                    .as_ref()
                    .map(|s| error_line(TOOL_NAME, s))
                    .unwrap_or_default();
                ExecResult::Outcome {
                    outcome: Box::new(o),
                    text,
                }
            }
        },
        "ax usage" => {
            let days: u64 = match flag(p, "days") {
                None => 30,
                Some(raw) => raw
                    .parse::<u64>()
                    .ok()
                    .filter(|d| *d > 0)
                    .ok_or_else(|| Usage {
                        thing: "--days".into(),
                        problem: format!("`{raw}` is not a whole number of days above 0"),
                        fix: format!(
                            "pass a number of days, e.g. `{TOOL_NAME} ax usage --days 30 --json`"
                        ),
                        valid: vec!["7".into(), "30".into(), "90".into()],
                    })?,
            };
            let tools = daemon.tool_descriptors().unwrap_or_default();
            let search = ouro_core::available_tool_name("find_tools", &tools);
            let mut declared: Vec<Surface> = tools
                .into_iter()
                .map(|d| Surface {
                    kind: "tool".into(),
                    name: d.name,
                })
                .collect();
            declared.push(Surface {
                kind: "tool".into(),
                name: search,
            });
            declared.extend(COMMANDS.iter().map(|c| Surface {
                kind: "cli".into(),
                name: c.name.into(),
            }));
            declared.extend(
                ouro_daemon::nerves::experiments::load(daemon.bundle().root())
                    .0
                    .iter()
                    .flat_map(|e| e.surfaces()),
            );
            declared.extend(daemon.extensions().skills.list().map(|s| Surface {
                kind: "skill".into(),
                name: s.name.clone(),
            }));
            declared.extend(
                daemon
                    .prompt_sections(Trust::Family)
                    .into_iter()
                    .map(|(name, _)| Surface {
                        kind: "prompt".into(),
                        name,
                    }),
            );
            let db_path = bundle_db_path(daemon.bundle().root());
            let now_ms = daemon.clock().now_ms();
            declared.extend(
                serve::mcp_tool_names(Arc::new(daemon))
                    .into_iter()
                    .map(|name| Surface {
                        kind: "mcp".into(),
                        name,
                    }),
            );
            let report = if db_path.is_file() {
                ArcStore::open(&db_path).and_then(|store| {
                    Ok((
                        usage_report(&store, now_ms, days, &declared)?,
                        ledger_since(&store)?,
                        dropped_usage(&store, now_ms, days)?,
                        (step_times(&store, now_ms, days)?, step_times_since(&store)?),
                    ))
                })
            } else {
                Ok((
                    usage_from_counters(Vec::new(), now_ms, days, &declared),
                    None,
                    Vec::new(),
                    (Vec::new(), None),
                ))
            };
            match report {
                Ok((surfaces, since, dropped, (steps, steps_since))) => {
                    let unused = surfaces.iter().filter(|u| u.calls == 0).count();
                    let failing = surfaces.iter().filter(|u| u.errors > 0).count();
                    let searches: u64 = surfaces.iter().map(|u| u.searches).sum();
                    let uses: u64 = surfaces.iter().map(|u| u.after_search).sum();
                    let mut text = format!(
                        "ax usage {agent}: {} surface(s) over {days} day(s), counted since {}; {unused} unused, {failing} with errors; searches: {searches}, tools used after search: {uses}",
                        surfaces.len(),
                        since.as_deref().unwrap_or("never")
                    );
                    let mut out = OutcomeBuilder::done("ax usage", &text);
                    out.target = Some(AxRef {
                        kind: "bundle".into(),
                        id: agent,
                        name: None,
                    });
                    out.postcondition = Postcondition {
                        checked: true,
                        holds: Some(true),
                        how: "read the usage ledger in state/ouro.db and joined it with the declared tools and commands".into(),
                    };
                    for used in &dropped {
                        text.push_str(&format!(
                            "\ndropped requests to {}: {} input, {} output, {} cache read and {} cache write tokens",
                            used.model,
                            used.input_tokens,
                            used.output_tokens,
                            used.cache_read_tokens,
                            used.cache_write_tokens
                        ));
                        if used.requests_not_fully_counted > 0 {
                            text.push_str(&format!(
                                "; {} not fully counted",
                                used.requests_not_fully_counted
                            ));
                        }
                    }
                    for times in steps.iter().filter(|t| t.part == "step") {
                        text.push_str(&format!(
                            "\n{} steps: {}, {} s on average, {} s the longest; {} of 10 minutes or more, {} of an hour or more",
                            times.who,
                            times.count,
                            times.mean_ms / 1000,
                            times.longest_ms / 1000,
                            times.over_10_min,
                            times.over_1_h
                        ));
                    }
                    if let Some(since) = &steps_since {
                        text.push_str(&format!(
                            "\nSteps are timed since {since}. {STEP_TIMES_NOTE}"
                        ));
                    }
                    out.data = Some(json!({
                        "days": days,
                        "since": since,
                        "step_times": steps,
                        "step_times_since": steps_since,
                        "step_times_note": STEP_TIMES_NOTE,
                        "surfaces": surfaces,
                        "dropped_model_requests": dropped,
                        "searches": searches,
                        "uses_after_search": uses,
                    }));
                    ExecResult::Outcome {
                        outcome: Box::new(out),
                        text,
                    }
                }
                Err(e) => {
                    let o = OutcomeBuilder::failed(
                        "ax usage",
                        AxErrorShape {
                            code: "arc_store_error".into(),
                            exit: EXIT_ERROR,
                            thing: "ax usage".into(),
                            problem: e.to_string(),
                            fix: Some(format!(
                                "check `{}` opens with `{TOOL_NAME} doctor --json`, then retry",
                                db_path.display()
                            )),
                            actor: Some("agent-runnable".into()),
                            valid: None,
                            detail: None,
                        },
                    );
                    let text = o
                        .error
                        .as_ref()
                        .map(|s| error_line(TOOL_NAME, s))
                        .unwrap_or_default();
                    ExecResult::Outcome {
                        outcome: Box::new(o),
                        text,
                    }
                }
            }
        }
        "db compact" => {
            let retain_days: u32 = match flag(p, "retain-days") {
                None => 30,
                Some(raw) => raw.parse::<u32>().map_err(|_| Usage {
                    thing: "--retain-days".into(),
                    problem: format!("`{raw}` is not a valid non-negative integer"),
                    fix: format!(
                        "pass a whole number of days, e.g. `{TOOL_NAME} db compact --retain-days 30 --json`"
                    ),
                    valid: vec!["0".into(), "7".into(), "30".into(), "90".into()],
                })?,
            };
            let max_rows: Option<u64> = match flag(p, "max-rows") {
                None => None,
                Some(raw) => Some(raw.parse::<u64>().map_err(|_| Usage {
                    thing: "--max-rows".into(),
                    problem: format!("`{raw}` is not a valid non-negative integer"),
                    fix: format!(
                        "pass a whole number of rows, e.g. `{TOOL_NAME} db compact --retain-days 30 --max-rows 50000 --json`"
                    ),
                    valid: vec!["1000".into(), "10000".into(), "50000".into()],
                })?),
            };
            let preview = has(p, "dry-run");
            let confirmation = flag(p, "apply-history");
            let flight_options = has(p, "retain-days") || has(p, "max-rows");
            if (preview || flight_options) && confirmation.is_some() {
                return Err(Usage {
                    thing: "--apply-history".into(),
                    problem:
                        "history confirmation cannot include a preview or flight-event options"
                            .into(),
                    fix: "use --apply-history with just the preview token and the same bundle"
                        .into(),
                    valid: vec!["--dry-run".into()],
                });
            }
            let root = daemon.bundle().root();
            let db_path = bundle_db_path(root);
            let scope = memory_cli::shell_word(&root.display().to_string());
            let cap = max_rows.map_or_else(String::new, |n| format!(" --max-rows {n}"));
            let command = format!("{TOOL_NAME} db compact --bundle {scope}");
            let fail = |problem: String| {
                refused(Box::new(failure(
                    "db compact",
                    "arc_store_error",
                    problem,
                    format!(
                        "check the database and its session files, then look again with `{command} --dry-run`"
                    ),
                )))
            };
            let present = match std::fs::symlink_metadata(&db_path) {
                Ok(meta) if meta.is_file() => true,
                Ok(_) => return Ok(fail("expected a regular state/ouro.db file".into())),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
                Err(e) => return Ok(fail(e.to_string())),
            };
            if !present {
                if confirmation.is_some() {
                    return Ok(fail("the previewed database is gone".into()));
                }
                let text = format!("db compact {agent}: no state/ouro.db present");
                let mut out = OutcomeBuilder::done("db compact", &text);
                out.target = Some(AxRef {
                    kind: "bundle".into(),
                    id: agent,
                    name: None,
                });
                out.postcondition = Postcondition {
                    checked: true,
                    holds: Some(true),
                    how: "verified state/ouro.db does not exist yet".into(),
                };
                out.data = Some(json!({
                    "db_present": false,
                    "dry_run":preview,
                    "would_delete_flight_events":0,
                    "history":ouro_arc::HistoryCompaction::default(),
                    "retain_days": retain_days,
                    "max_rows": max_rows,
                    "before_rows": 0,
                    "after_rows": 0,
                    "deleted_by_age": 0,
                    "deleted_by_cap": 0,
                    "deleted_total": 0,
                    "before_bytes": 0,
                    "after_bytes": 0,
                    "reclaimed_bytes": 0,
                    "vacuumed": false,
                }));
                return Ok(ExecResult::Outcome {
                    outcome: Box::new(out),
                    text,
                });
            }
            let now = daemon.clock().now_ms();
            let (before, _) = match ouro_arc::database_footprint(&db_path) {
                Ok(size) => size,
                Err(e) => return Ok(fail(e.to_string())),
            };
            let history = if preview && !flight_options || confirmation.is_some() {
                let machine = ouro_core::turn::read_local_machine_id();
                match ouro_arc::scheduled_history(root, machine.as_deref(), now, confirmation) {
                    Ok(report) => report,
                    Err(e) => return Ok(fail(e.to_string())),
                }
            } else {
                ouro_arc::HistoryCompaction::default()
            };
            let unfinished = |text: &mut String| {
                if history.conflicts != 0 {
                    text.push_str(&format!(
                        " {} couldn't be read, or changed meanwhile, and stay whole.",
                        history.conflicts
                    ));
                }
                if history.pending_mirrors != 0 {
                    text.push_str(&format!(
                        " Session files not shortened yet: {}.",
                        history.pending_mirrors
                    ));
                }
            };
            // What went wrong, and what an interrupted run left, in the plain answer too.
            let details = |text: &mut String| {
                for error in &history.mirror_errors {
                    text.push_str(&format!(" {error}."));
                }
                for path in &history.leftovers {
                    text.push_str(&format!(
                        " An interrupted run left an old session file in {}: check that the session's own file is there, then delete that folder.",
                        path.display()
                    ));
                }
            };
            if preview {
                let flight = if flight_options {
                    match ouro_arc::preview_flight_events(&db_path, now, retain_days, max_rows) {
                        Ok(n) => n,
                        Err(e) => return Ok(fail(e.to_string())),
                    }
                } else {
                    0
                };
                let mut text = if flight_options {
                    format!(
                        "Preview: {flight} flight events would be removed. No scheduled histories selected. Nothing changed."
                    )
                } else {
                    let mut text = format!(
                        "Nothing changed. {} of {} saved histories of scheduled tasks and watches can be shortened",
                        history.eligible,
                        history.eligible + history.protected,
                    );
                    if history.eligible > 0 {
                        text.push_str(&format!(
                            ", which removes {} from the database and {} from their session files. Those tasks and watches ended more than 14 days ago. Only what the agent's own reading and searching printed goes: messages, everything it sent, receipts and outcomes stay",
                            backup_cli::size(history.payload_bytes),
                            backup_cli::size(history.mirror_bytes),
                        ));
                    }
                    text.push('.');
                    unfinished(&mut text);
                    text
                };
                if history.custody_unverified {
                    text.push_str(" Nothing shows that this database's histories are this Mac's own work rather than a restored copy, so they all stay whole.");
                }
                details(&mut text);
                let mut out = OutcomeBuilder::done("db compact", &text);
                if let Some(token) = &history.confirmation {
                    let apply = format!("{command} --apply-history {token}");
                    text.push_str(&format!(
                        " To shorten them, stop the agent and run `{apply}`."
                    ));
                    out.next.push(next_step(
                        apply,
                        "shorten these histories, with the agent stopped",
                    ));
                }
                if flight_options {
                    out.next.push(next_step(
                        format!("{command} --retain-days {retain_days}{cap}"),
                        "prune flight events only using these options",
                    ));
                }
                out.postcondition.how = "read the selected records without modifying them".into();
                out.data = Some(
                    json!({"db_present":true,"dry_run":true,"would_delete_flight_events":flight,
                    "history":history,"before_bytes":before,"reclaimed_bytes":0,"vacuumed":false}),
                );
                return Ok(ExecResult::Outcome {
                    outcome: Box::new(out),
                    text,
                });
            }
            if confirmation.is_some() {
                let change = |n: Option<i128>| match n {
                    Some(n) if n < 0 => {
                        format!("grew by {}", backup_cli::size(n.unsigned_abs() as u64))
                    }
                    Some(n) => format!("shrank by {}", backup_cli::size(n as u64)),
                    None => "changed by an unknown amount".into(),
                };
                let mut text = format!(
                    "Shortened {} saved histories of scheduled tasks and watches. On disk the database {}, and the session files {}.",
                    history.eligible,
                    change(history.allocated_database_change),
                    change(history.allocated_mirror_change),
                );
                unfinished(&mut text);
                if let Some(error) = &history.reclamation_error {
                    text.push_str(&format!(
                        " The freed space wasn't all given back to the disk: {error}."
                    ));
                }
                if history.checkpoint_busy {
                    text.push_str(" Something else had the database open, so the freed space isn't all given back yet.");
                }
                details(&mut text);
                let partial = history.pending_mirrors != 0
                    || !history.mirror_errors.is_empty()
                    || history.conflicts != 0
                    || history.reclamation_error.is_some()
                    || history.checkpoint_busy;
                let mut out = if partial {
                    failure(
                        "db compact",
                        "arc_store_error",
                        text.clone(),
                        if history.checkpoint_busy {
                            format!(
                                "close whatever has the database open, then run `{command} --dry-run` to see what is left"
                            )
                        } else {
                            format!("run `{command} --dry-run` to see what is left")
                        },
                    )
                } else {
                    OutcomeBuilder::done("db compact", &text)
                };
                out.postcondition=Postcondition {checked:true,holds:Some(!partial),how:"read the shortened histories and their session files back, and measured the space, with nothing else using the database".into()};
                out.data = Some(
                    json!({"db_present":true,"history":history,"deleted_total":0,"history_requested":true,
                    "before_bytes":history.database_before,"after_bytes":history.database_after,
                    "allocated_bytes_saved":history.allocated_database_change.zip(history.allocated_mirror_change).map(|(a,b)|a+b),
                    "vacuumed":history.vacuumed,"checkpoint_busy":history.checkpoint_busy}),
                );
                if partial {
                    return Ok(refused(Box::new(out)));
                }
                return Ok(ExecResult::Outcome {
                    outcome: Box::new(out),
                    text,
                });
            }
            match ArcStore::open(&db_path)
                .and_then(|store| store.compact_flight_events_at(now, retain_days, max_rows))
            {
                Ok(receipt) => {
                    let (after, _) = match ouro_arc::database_footprint(&db_path) {
                        Ok(size) => size,
                        Err(e) => {
                            return Ok(fail(format!(
                                "{} flight events removed; final size unknown: {e}",
                                receipt.deleted_total
                            )));
                        }
                    };
                    let reclaimed = before.saturating_sub(after);
                    let text = format!(
                        "compacted flight_events: deleted {} row(s) ({} -> {}); observed database, WAL and SHM {before} -> {after} bytes including concurrent activity; {}",
                        receipt.deleted_total,
                        receipt.before_rows,
                        receipt.after_rows,
                        if receipt.checkpoint_busy {
                            "WAL checkpoint busy"
                        } else {
                            "WAL checkpoint complete"
                        },
                    );
                    let partial = receipt.checkpoint_busy;
                    let mut out = if partial {
                        failure(
                            "db compact",
                            "arc_store_error",
                            text.clone(),
                            format!(
                                "retry `{command} --retain-days {retain_days}{cap} --dry-run` after writers and readers finish"
                            ),
                        )
                    } else {
                        OutcomeBuilder::done("db compact", &text)
                    };
                    out.target = Some(AxRef {
                        kind: "bundle".into(),
                        id: agent,
                        name: None,
                    });
                    out.postcondition = Postcondition {
                        checked: true,
                        holds: Some(!partial),
                        how: "checked flight counts, VACUUM and the WAL checkpoint result".into(),
                    };
                    out.data = Some(json!({
                        "db_present": true,
                        "retain_days": retain_days,
                        "max_rows": max_rows,
                        "before_rows": receipt.before_rows,
                        "after_rows": receipt.after_rows,
                        "deleted_by_age": receipt.deleted_by_age,
                        "deleted_by_cap": receipt.deleted_by_cap,
                        "deleted_total": receipt.deleted_total,
                        "cutoff_day": receipt.cutoff_day,
                        "before_bytes": before,
                        "after_bytes": after,
                        "reclaimed_bytes": reclaimed,
                        "growth_bytes":after.saturating_sub(before),
                        "allocated_bytes_saved":null,
                        "measurement_includes_concurrent_activity":true,
                        "reusable_bytes_before_vacuum":receipt.reusable_bytes_before_vacuum,
                        "checkpoint_busy":receipt.checkpoint_busy,
                        "history":history,
                        "history_requested":confirmation.is_some(),
                        "vacuumed": receipt.vacuumed,
                    }));
                    if partial {
                        return Ok(refused(Box::new(out)));
                    }
                    out.next = vec![next_step(
                        format!("{TOOL_NAME} status --json"),
                        "verify updated bundle and database status",
                    )];
                    ExecResult::Outcome {
                        outcome: Box::new(out),
                        text,
                    }
                }
                Err(e) => fail(e.to_string()),
            }
        }
        "senses" => {
            if has(p, "pause") && has(p, "resume") {
                return Err(Usage {
                    thing: "senses".into(),
                    problem: "cannot pass both --pause and --resume".into(),
                    fix: format!(
                        "choose either `{TOOL_NAME} senses --pause` or `{TOOL_NAME} senses --resume`"
                    ),
                    valid: vec!["--pause".into(), "--resume".into()],
                });
            }
            let takes: &[&str] = match flag(p, "connect") {
                Some("a2a") => &["listen", "public-url"],
                Some("imessage") => &["listen", "server-url"],
                Some("teams") => &["listen", "app-id", "allowed-tenant", "public-url"],
                Some("mail") => &[
                    "listen",
                    "server-url",
                    "may-write",
                    "rotate-missing-mail-keys",
                ],
                Some("voice") => &[
                    "listen",
                    "public-url",
                    "account-sid",
                    "number",
                    "voice",
                    "speech-model",
                    "realtime-model",
                ],
                _ => &[],
            };
            let mut given = [
                "listen",
                "public-url",
                "server-url",
                "app-id",
                "allowed-tenant",
                "may-write",
                "rotate-missing-mail-keys",
                "account-sid",
                "number",
                "voice",
                "speech-model",
                "realtime-model",
            ]
            .into_iter()
            .filter(|f| has(p, f));
            if let Some(extra) = given.find(|f| !takes.contains(f)) {
                return Err(Usage {
                    thing: format!("--{extra}"),
                    problem: "this channel does not take it".into(),
                    fix: "run `ouro connect` with the channel's name, which chooses these".into(),
                    valid: takes.iter().map(|flag| format!("--{flag}")).collect(),
                });
            }
            if has(p, "stopped-there") && !has(p, "bring") {
                return Err(Usage {
                    thing: "--stopped-there".into(),
                    problem: "it only says something about the channels --bring sets up".into(),
                    fix: format!("run `{TOOL_NAME} senses --bring --stopped-there`"),
                    valid: vec!["--bring".into()],
                });
            }
            if has(p, "bring") {
                if let Some(other) = ["connect", "pause", "resume"].iter().find(|f| has(p, f)) {
                    return Err(Usage {
                        thing: format!("--{other}"),
                        problem: "--bring sets up every channel, so it goes alone".into(),
                        fix: format!("run `{TOOL_NAME} senses --bring` by itself"),
                        valid: vec!["--bring".into()],
                    });
                }
                return Ok(sense_connect::bring(&daemon, has(p, "stopped-there")));
            }
            if has(p, "connect") {
                if has(p, "pause") || has(p, "resume") {
                    return Err(Usage {
                        thing: "senses".into(),
                        problem: "--connect sets a channel up, so it goes alone".into(),
                        fix: "run `ouro connect` for the channel by itself".into(),
                        valid: vec!["--connect".into()],
                    });
                }
                if flag(p, "connect") == Some("a2a") {
                    let Some(listen) = flag(p, "listen") else {
                        return Err(Usage {
                            thing: "--listen".into(),
                            problem: "a2a needs the address on this Mac to listen on".into(),
                            fix: "run `ouro connect a2a`, which chooses one".into(),
                            valid: vec![],
                        });
                    };
                    let public = flag(p, "public-url");
                    return Ok(sense_connect::a2a(&daemon, listen, public));
                }
                if flag(p, "connect") == Some("imessage") {
                    let Some(listen) = flag(p, "listen") else {
                        return Err(Usage {
                            thing: "--listen".into(),
                            problem: "imessage needs the address on this Mac to listen on".into(),
                            fix: "run `ouro connect imessage`, which chooses one".into(),
                            valid: vec![],
                        });
                    };
                    let password = read_bounded_stdin(stdin);
                    let server = flag(p, "server-url");
                    return Ok(sense_connect::imessage(&daemon, password, server, listen));
                }
                if flag(p, "connect") == Some("teams") {
                    let Some(listen) = flag(p, "listen") else {
                        return Err(Usage {
                            thing: "--listen".into(),
                            problem: "teams needs the address on this Mac to listen on".into(),
                            fix: "run `ouro connect teams`, which chooses one".into(),
                            valid: vec![],
                        });
                    };
                    let secret = read_bounded_stdin(stdin);
                    let bot = sense_connect::Bot {
                        app_id: flag(p, "app-id"),
                        tenant: flag(p, "allowed-tenant"),
                        listen,
                        public: flag(p, "public-url"),
                    };
                    return Ok(sense_connect::teams(&daemon, secret, &bot));
                }
                if flag(p, "connect") == Some("mail") {
                    let given = read_bounded_stdin(stdin);
                    let mail = sense_connect::Mail {
                        listen: flag(p, "listen"),
                        server: flag(p, "server-url"),
                        may_write: flag(p, "may-write"),
                        rotate: has(p, "rotate-missing-mail-keys"),
                    };
                    return Ok(sense_connect::mail(&daemon, given, &mail));
                }
                if flag(p, "connect") == Some("voice") {
                    let Some(listen) = flag(p, "listen") else {
                        return Err(Usage {
                            thing: "--listen".into(),
                            problem: "voice needs the address on this Mac to listen on".into(),
                            fix: "run `ouro connect voice`, which chooses one".into(),
                            valid: vec![],
                        });
                    };
                    let given = read_bounded_stdin(stdin);
                    let line = sense_connect::Line {
                        account: flag(p, "account-sid"),
                        listen,
                        public: flag(p, "public-url"),
                        number: flag(p, "number"),
                        voice: flag(p, "voice"),
                        speech_model: flag(p, "speech-model"),
                        realtime_model: flag(p, "realtime-model"),
                    };
                    return Ok(sense_connect::voice(&daemon, given, &line));
                }
                return Ok(sense_connect::telegram(&daemon, read_bounded_stdin(stdin)));
            }
            let root = daemon.bundle().root();
            let want = if has(p, "pause") {
                Some(true)
            } else if has(p, "resume") {
                Some(false)
            } else {
                None
            };
            let mut reached = Reached::look(root, SOON);
            let mut confirmed = false;
            if let Some(pause) = want {
                let asked_at =
                    matches!(reached, Reached::Live(..)).then(|| daemon.clock().now_ms());
                // It may have stopped answering since it was looked for, or only its answer was
                // lost. Asking twice does no more than asking once.
                for _ in 0..2 {
                    let Reached::Live(_, client) = &reached else {
                        break;
                    };
                    confirmed = ask_to_pause(client, pause).is_ok();
                    if confirmed {
                        break;
                    }
                    reached = Reached::look(root, SOON);
                }
                // Unconfirmed, it is saved here, where the daemon reads it.
                let saved = if confirmed {
                    Ok(true)
                } else {
                    daemon.save_pause(pause, asked_at)
                };
                let failed = match saved {
                    Ok(true) => None,
                    Ok(false) => {
                        let (asked, later) = if pause {
                            ("pause", "resumed")
                        } else {
                            ("resume", "paused")
                        };
                        Some((
                            "superseded",
                            format!(
                                "the agent was {later} after this {asked} was asked for, so the {asked} wasn't made"
                            ),
                            format!(
                                "run `{TOOL_NAME} senses --bundle {} --json` to see how it is now",
                                memory_cli::path_word(root)
                            ),
                        ))
                    }
                    Err(msg) => {
                        let daemon_did = match &reached {
                            Reached::Live(..) => Some("didn't make the change"),
                            Reached::Silent(..) => Some("is running but not answering"),
                            Reached::Gone => None,
                        };
                        let (problem, fix) = if let Some(daemon_did) = daemon_did {
                            let (unsaved, flag) = if pause {
                                (
                                    "the pause wasn't saved, so messages may still go out",
                                    "--pause",
                                )
                            } else {
                                ("the resume wasn't saved", "--resume")
                            };
                            (
                                format!(
                                    "{unsaved}. The daemon {daemon_did}, and the setting couldn't be written: {msg}"
                                ),
                                format!(
                                    "run `{TOOL_NAME} senses --bundle {} {flag} --json` again",
                                    memory_cli::path_word(root)
                                ),
                            )
                        } else {
                            (msg.to_string(), format!("run `{TOOL_NAME} doctor --json`"))
                        };
                        Some(("arc_store_error", problem, fix))
                    }
                };
                if let Some((code, problem, fix)) = failed {
                    let o = OutcomeBuilder::failed(
                        "senses",
                        AxErrorShape {
                            code: code.into(),
                            exit: EXIT_ERROR,
                            thing: "senses".into(),
                            problem,
                            fix: Some(fix),
                            actor: Some("agent-runnable".into()),
                            valid: None,
                            detail: None,
                        },
                    );
                    let text = o
                        .error
                        .as_ref()
                        .map(|s| error_line(TOOL_NAME, s))
                        .unwrap_or_default();
                    return Ok(ExecResult::Outcome {
                        outcome: Box::new(o),
                        text,
                    });
                }
            }
            let seen = match &reached {
                Reached::Live(_, client) => client.senses().ok(),
                _ => None,
            };
            if seen.is_none() && matches!(reached, Reached::Live(..)) {
                reached = Reached::look(root, SOON);
            }
            let silent = matches!(reached, Reached::Silent(..));
            let asked = seen.is_some();
            let data = seen.unwrap_or_else(|| daemon.senses_snapshot(None));
            let paused = data["paused"] == json!(true);
            let mut text = format!(
                "{}; the notices it sends are {}",
                chat::senses_line(&json!({ "senses": data })),
                if paused { "paused" } else { "on" },
            );
            if silent {
                text.push_str(
                    "; the daemon is running but not answering, so which are connected isn't known",
                );
            }
            // Messages owed to a conversation go out when the daemon hears of a resume, or when
            // their sense next reconnects.
            let unheard = want.filter(|&pause| {
                let shown = pause && asked && paused;
                !confirmed && !shown && !matches!(reached, Reached::Gone)
            });
            match unheard {
                Some(true) => text.push_str(
                    ". The pause is saved, but the daemon hasn't confirmed it. It reads the setting before each notice",
                ),
                Some(false) => text.push_str(
                    ". The resume is saved, but the daemon hasn't confirmed it. Some messages the pause held back may wait until it does",
                ),
                None => {}
            }
            let mut out = OutcomeBuilder::done("senses", &text);
            out.target = Some(AxRef {
                kind: "agent".into(),
                id: agent,
                name: None,
            });
            out.data = Some(data);
            let holds = want.is_none_or(|pause| pause == paused);
            let how = if asked {
                Some("asked the running daemon")
            } else if confirmed {
                Some("the running daemon made the change")
            } else if matches!(reached, Reached::Gone) {
                Some(
                    "read the saved setting, which the daemon reads when it starts; none is running",
                )
            } else {
                None
            };
            out.postcondition = Postcondition {
                checked: how.is_some(),
                holds: how.map(|_| holds),
                how: how
                    .unwrap_or("read the saved setting; the running daemon didn't answer")
                    .into(),
            };
            if unheard.is_some() || !holds {
                out.state = OutcomeState::Uncertain;
            }
            out.next = vec![if let Some(pause) = unheard {
                next_step(
                    format!(
                        "{TOOL_NAME} senses --bundle {} {} --json",
                        memory_cli::path_word(root),
                        if pause { "--pause" } else { "--resume" }
                    ),
                    "ask again once the daemon answers, so it confirms this",
                )
            } else {
                next_step(
                    format!(
                        "{TOOL_NAME} senses {} --json",
                        if paused { "--resume" } else { "--pause" }
                    ),
                    if paused {
                        "resume outbound notices"
                    } else {
                        "pause outbound notices without calling a model"
                    },
                )
            }];
            ExecResult::Outcome {
                outcome: Box::new(out),
                text,
            }
        }
        "approvals" => {
            let checkpoint = flag(p, "checkpoint");
            let digest = flag(p, "digest");
            if p.invoked_as == "approve" && (checkpoint.is_none() || digest.is_none()) {
                return Err(Usage {
                    thing: "approve".into(),
                    problem: "approve requires --checkpoint and --digest".into(),
                    fix: format!(
                        "run `{TOOL_NAME} approvals --json` to list pending checkpoints, then pass `--checkpoint <id> --digest <digest>`"
                    ),
                    valid: vec!["--checkpoint".into(), "--digest".into()],
                });
            }
            if checkpoint.is_some() != digest.is_some() {
                return Err(Usage {
                    thing: "approvals".into(),
                    problem: "deciding an approval requires both --checkpoint and --digest".into(),
                    fix: format!(
                        "run `{TOOL_NAME} approvals --json` to inspect checkpoint_id and digest"
                    ),
                    valid: vec!["--checkpoint".into(), "--digest".into()],
                });
            }
            if let (Some(cp), Some(dg)) = (checkpoint, digest) {
                let approved = !has(p, "deny");
                let session_opt = flag(p, "session");
                let live = if has(p, "synthetic") {
                    None
                } else {
                    match daemon_for(p, daemon.bundle().root()) {
                        Ok(live) => live,
                        Err(silent) => return Ok(*silent),
                    }
                };
                let decided = if let Some((_, client)) = &live {
                    let mut body = json!({
                        "digest": dg,
                        "approved": approved,
                        "lane": lane.as_str(),
                        "trust": trust,
                    });
                    if let Some(s) = session_opt {
                        body["session"] = json!(s);
                    }
                    client.decide_approval(cp, &body).map_err(|msg| {
                        OutcomeBuilder::failed(
                            "approvals",
                            AxErrorShape {
                                code: "turn_failed".into(),
                                exit: EXIT_ERROR,
                                thing: "approvals".into(),
                                problem: msg,
                                fix: Some(format!(
                                    "run `{TOOL_NAME} approvals --json` for a fresh digest"
                                )),
                                actor: Some("human-required".into()),
                                valid: None,
                                detail: None,
                            },
                        )
                    })
                } else {
                    let model = match model_for(p, &daemon, lane, stdin) {
                        Ok(m) => m,
                        Err(o) => {
                            let text = o
                                .error
                                .as_ref()
                                .map(|s| error_line(TOOL_NAME, s))
                                .unwrap_or_default();
                            return Ok(ExecResult::Outcome { outcome: o, text });
                        }
                    };
                    let answer = ApprovalAnswer {
                        checkpoint_id: cp.into(),
                        digest: dg.into(),
                        approved,
                        actor_trust: trust,
                    };
                    daemon
                        .decide_approval(&answer, session_opt, lane, model.as_ref())
                        .map(|r| r.to_json())
                        .map_err(|e| {
                            daemon_error_outcome(
                                "approvals",
                                &e,
                                "human-required",
                                "verify the exact checkpoint_id and digest, or re-run the turn for a fresh approval",
                            )
                        })
                };
                match decided {
                    Ok(v) => {
                        let mut out = turn_outcome(
                            "approvals",
                            daemon.bundle().root(),
                            session_opt.unwrap_or(cp),
                            &v,
                        );
                        out.effect = AxEffect::Others;
                        out.audience = Audience::others("the agent and the approved tool's target");
                        out.receipt = Some(Receipt {
                            id: cp.into(),
                            at: daemon.clock().now_ms().to_string(),
                            by: "operator".into(),
                            why: Some(if approved {
                                "approved via ouro-v2 approvals".into()
                            } else {
                                "denied via ouro-v2 approvals".into()
                            }),
                        });
                        let text = turn_text(&out, &v);
                        ExecResult::Outcome {
                            outcome: Box::new(out),
                            text,
                        }
                    }
                    Err(o) => {
                        let text = o
                            .error
                            .as_ref()
                            .map(|s| error_line(TOOL_NAME, s))
                            .unwrap_or_default();
                        ExecResult::Outcome {
                            outcome: Box::new(o),
                            text,
                        }
                    }
                }
            } else {
                let live = Reached::look(daemon.bundle().root(), SOON).live();
                let res = match &live {
                    Some((_, client)) => client.approvals(),
                    None => daemon.approvals_snapshot().map_err(|e| e.to_string()),
                };
                match res {
                    Ok(data) => {
                        let text = approvals_text(&data);
                        let count = text.lines().next().unwrap_or_default();
                        let mut out = OutcomeBuilder::done("approvals", count);
                        out.target = Some(AxRef {
                            kind: "agent".into(),
                            id: agent,
                            name: None,
                        });
                        out.data = Some(data);
                        out.next = vec![next_step(
                            format!(
                                "{TOOL_NAME} approvals --checkpoint <id> --digest <digest> --json"
                            ),
                            "approve a pending call (add --deny to refuse)",
                        )];
                        ExecResult::Outcome {
                            outcome: Box::new(out),
                            text,
                        }
                    }
                    Err(msg) => {
                        let o = OutcomeBuilder::failed(
                            "approvals",
                            AxErrorShape {
                                code: "arc_store_error".into(),
                                exit: EXIT_ERROR,
                                thing: "approvals".into(),
                                problem: msg,
                                fix: Some(format!("run `{TOOL_NAME} doctor --json`")),
                                actor: Some("agent-runnable".into()),
                                valid: None,
                                detail: None,
                            },
                        );
                        let text = o
                            .error
                            .as_ref()
                            .map(|s| error_line(TOOL_NAME, s))
                            .unwrap_or_default();
                        ExecResult::Outcome {
                            outcome: Box::new(o),
                            text,
                        }
                    }
                }
            }
        }
        "run-turn" => {
            let message = flag(p, "message").unwrap_or_default();
            let session = flag(p, "session").unwrap_or("cli");
            let mut req = TurnRequest::new(session, message);
            req.lane = lane;
            req.trust = trust;
            req.trust_source = Some(if has(p, "trust") {
                TrustSource::Caller
            } else {
                TrustSource::Default
            });
            daemon.set_caller_claims(&mut req, flag(p, "from"), flag(p, "why"));
            let asked_local = has(p, "local") || has(p, "synthetic");
            let live = if asked_local {
                None
            } else {
                match daemon_for(p, daemon.bundle().root()) {
                    Ok(live) => live,
                    Err(silent) => return Ok(*silent),
                }
            };
            // The words `chat` uses for the same choice.
            let mode = if live.is_some() { "daemon" } else { "local" };
            let mut ran = if let Some((_, client)) = live {
                let body = json!({
                    "message": message,
                    "lane": lane.as_str(),
                    "trust": serve::named(trust),
                    "trust_source": req.trust_source,
                    "claimed_name": req.claimed_name,
                    "caller_why": req.caller_why,
                });
                // As the daemon reads it.
                let key = flag(p, "inbound-key").map(str::trim);
                req.inbound_key = Some(key.filter(|k| !k.is_empty()).map_or_else(
                    || format!("cli:{session}:{}", random_hex(&OsRng, 6)),
                    str::to_string,
                ));
                match live_turn(&client, &daemon, &req, body) {
                    Ok(v) => {
                        let root = daemon.bundle().root();
                        let mut out = turn_outcome("run-turn", root, session, &v);
                        time_turns::kept(p, true, &daemon, lane, session, &mut out);
                        ExecResult::Outcome {
                            text: turn_text(&out, &v),
                            outcome: Box::new(out),
                        }
                    }
                    Err(msg) => {
                        let o = OutcomeBuilder::failed(
                            "run-turn",
                            AxErrorShape {
                                code: "turn_failed".into(),
                                exit: EXIT_ERROR,
                                thing: "run-turn".into(),
                                problem: msg,
                                fix: Some(format!(
                                    "run `{TOOL_NAME} doctor --json`: if it lists the turn as still running, let it finish or stop it with `{TOOL_NAME} cancel --bundle {0} --session {1}`; otherwise look for the reply with `{TOOL_NAME} sessions --bundle {0} --show {1}` before you send it again",
                                    memory_cli::path_word(daemon.bundle().root()),
                                    memory_cli::shell_word(session)
                                )),
                                actor: Some("agent-runnable".into()),
                                valid: None,
                                detail: None,
                            },
                        );
                        let text = o
                            .error
                            .as_ref()
                            .map(|s| error_line(TOOL_NAME, s))
                            .unwrap_or_default();
                        ExecResult::Outcome {
                            outcome: Box::new(o),
                            text,
                        }
                    }
                }
            } else {
                if !asked_local {
                    let root = memory_cli::path_word(daemon.bundle().root());
                    crate::printing::say_err!(
                        "{TOOL_NAME}: {agent}'s daemon isn't running, so this command runs the turn itself. To start the daemon: `{TOOL_NAME} up --bundle {root}`"
                    );
                }
                req.inbound_key = flag(p, "inbound-key").map(str::to_string);
                let model = match model_for(p, &daemon, lane, stdin) {
                    Ok(m) => m,
                    Err(o) => {
                        let text = o
                            .error
                            .as_ref()
                            .map(|s| error_line(TOOL_NAME, s))
                            .unwrap_or_default();
                        return Ok(ExecResult::Outcome { outcome: o, text });
                    }
                };
                match daemon.run_turn_arc(&req, model) {
                    Ok(r) => {
                        let v = r.to_json();
                        let root = daemon.bundle().root();
                        let mut out = turn_outcome("run-turn", root, session, &v);
                        time_turns::kept(p, false, &daemon, lane, session, &mut out);
                        ExecResult::Outcome {
                            text: turn_text(&out, &v),
                            outcome: Box::new(out),
                        }
                    }
                    Err(e) => {
                        let o = daemon_error_outcome(
                            "run-turn",
                            &e,
                            "agent-runnable",
                            &format!(
                                "run `{TOOL_NAME} doctor --json` and fix what it names, then retry"
                            ),
                        );
                        let text = o
                            .error
                            .as_ref()
                            .map(|s| error_line(TOOL_NAME, s))
                            .unwrap_or_default();
                        ExecResult::Outcome {
                            outcome: Box::new(o),
                            text,
                        }
                    }
                }
            };
            if let ExecResult::Outcome { outcome, .. } = &mut ran {
                outcome.data.get_or_insert_with(|| json!({}))["mode"] = mode.into();
            }
            ran
        }
        "memory search" => memory_cli::search(p, &daemon, &agent),
        "obligations" => memory_cli::obligations(p, &daemon, &agent)?,
        "sessions" => memory_cli::sessions(p, &daemon, &agent),
        "mcp list" => mcp_cli::list(&daemon, &agent),
        "mcp updates" => mcp_cli::updates(p, &daemon, &agent),
        "mcp call" => mcp_cli::call(p, &daemon),
        "friction add" => memory_cli::friction_add(p, &daemon, &agent),
        "backup" => backup_cli::backup(p, &daemon, &agent)?,
        "backup list" => backup_cli::list(p, &daemon, &agent),
        "chat" => {
            let chat_trust = match trust {
                Trust::Friend => Trust::Friend,
                _ => Trust::Family,
            };
            let session = flag(p, "session").unwrap_or("chat").to_string();
            let live = if has(p, "local") || has(p, "synthetic") {
                None
            } else {
                match daemon_for(p, daemon.bundle().root()) {
                    Ok(live) => live,
                    Err(silent) => return Ok(*silent),
                }
            };
            let backend = match live {
                Some((desc, client)) => chat::ChatBackend::Live {
                    daemon: &daemon,
                    client: Box::new(client),
                    addr: desc.addr,
                },
                None => {
                    let model = match model_for(p, &daemon, lane, &mut std::io::empty()) {
                        Ok(m) => m,
                        Err(o) => {
                            let text = o
                                .error
                                .as_ref()
                                .map(|s| error_line(TOOL_NAME, s))
                                .unwrap_or_default();
                            return Ok(ExecResult::Outcome { outcome: o, text });
                        }
                    };
                    chat::ChatBackend::Local {
                        daemon: &daemon,
                        model,
                    }
                }
            };
            let mut stdout_opt = stdout;
            let interactive = !p.json
                && stdout_opt.is_some()
                && std::io::stdin().is_terminal()
                && std::io::stdout().is_terminal();
            let stream_output = !p.json && stdout_opt.is_some();
            let summary = {
                let writer_ref: Option<&mut dyn Write> =
                    stdout_opt.as_mut().map(|b| &mut **b as &mut dyn Write);
                chat::run_chat(
                    &backend,
                    chat::ChatOptions {
                        session,
                        lane,
                        trust: chat_trust,
                        interactive,
                        stream_output,
                        synthetic: has(p, "synthetic"),
                    },
                    stdin,
                    writer_ref,
                )
            };
            if stream_output {
                ExecResult::ProtocolDone
            } else {
                let text = summary.text();
                let mut out = OutcomeBuilder::done(
                    "chat",
                    format!(
                        "Chat session `{}` finished ({} turn(s), {} command(s)).",
                        summary.session, summary.turns, summary.commands
                    ),
                );
                out.target = Some(AxRef {
                    kind: "conversation".into(),
                    id: summary.session.clone(),
                    name: None,
                });
                out.postcondition = Postcondition {
                    checked: true,
                    holds: Some(true),
                    how: "processed chat session turns and slash commands cleanly".into(),
                };
                out.data = Some(summary.to_data_json());
                out.next = vec![next_step(
                    format!(
                        "{TOOL_NAME} chat --session {}",
                        memory_cli::shell_word(&summary.session)
                    ),
                    "resume this chat session",
                )];
                ExecResult::Outcome {
                    outcome: Box::new(out),
                    text,
                }
            }
        }
        "mcp-serve" => {
            let daemon = Arc::new(daemon);
            let friend =
                flag(p, "friend").map(|f| serve_v1::resolve_friend(daemon.bundle().root(), f));
            let link = serve_v1::V1Link::new(
                Arc::clone(&daemon),
                friend,
                &serve_v1::session_key(user_home_dir().as_deref()),
                lane,
                flag(p, "trust").map(|_| trust),
            );
            let trust = link.trust();
            let agent = daemon.bundle().agent.name.clone();
            // An in-process runtime only when asked for one (a synthetic model or a credential
            // given here) and no daemon runs; otherwise every turn goes to the daemon.
            let own_runtime =
                has(p, "synthetic") || has(p, "credential-file") || has(p, "allow-env");
            let live_client = if own_runtime {
                match daemon_for(p, daemon.bundle().root()) {
                    Ok(live) => live,
                    Err(silent) => return Ok(*silent),
                }
            } else {
                live_client_for(daemon.bundle().root())
            };
            let driver = match live_client {
                Some((desc, client)) => {
                    serve::make_live_mcp_driver(Arc::clone(&daemon), desc, client, lane, trust)
                }
                None if own_runtime => {
                    let model = match model_for(p, &daemon, lane, &mut std::io::empty()) {
                        Ok(m) => m,
                        Err(o) => {
                            let text = o
                                .error
                                .as_ref()
                                .map(|s| error_line(TOOL_NAME, s))
                                .unwrap_or_default();
                            return Ok(ExecResult::Outcome { outcome: o, text });
                        }
                    };
                    serve::make_standalone_mcp_driver(Arc::clone(&daemon), model, lane, trust)
                }
                None => serve::make_detached_mcp_driver(Arc::clone(&daemon), lane, trust),
            };
            if let Some(addr) = flag(p, "http") {
                let token = flag(p, "token")
                    .map(str::to_string)
                    .unwrap_or_else(|| random_hex(&OsRng, 24));
                return Ok(
                    match serve::serve_mcp_http(addr, driver, link, &agent, Some(token)) {
                        Ok(server) => {
                            let url = server.url();
                            let mut out = OutcomeBuilder::done(
                                "mcp-serve",
                                format!("MCP Streamable HTTP server bound at {url}."),
                            );
                            out.data = Some(json!({"url": url, "auth": "bearer"}));
                            ExecResult::Outcome {
                                text: format!("mcp-serve http listening on {url}"),
                                outcome: Box::new(out),
                            }
                        }
                        Err(e) => {
                            let o = OutcomeBuilder::failed(
                                "mcp-serve",
                                AxErrorShape {
                                    code: "serve_failed".into(),
                                    exit: EXIT_ERROR,
                                    thing: "mcp-serve".into(),
                                    problem: e.to_string(),
                                    fix: Some(
                                        "pass a loopback address like `--http 127.0.0.1:0`".into(),
                                    ),
                                    actor: Some("agent-runnable".into()),
                                    valid: None,
                                    detail: None,
                                },
                            );
                            let text = o
                                .error
                                .as_ref()
                                .map(|s| error_line(TOOL_NAME, s))
                                .unwrap_or_default();
                            ExecResult::Outcome {
                                outcome: Box::new(o),
                                text,
                            }
                        }
                    },
                );
            }
            let Some(writer) = stdout else {
                let o = OutcomeBuilder::failed(
                    "mcp-serve",
                    AxErrorShape {
                        code: "serve_failed".into(),
                        exit: EXIT_ERROR,
                        thing: "mcp-serve".into(),
                        problem: "mcp-serve needs the process's stdin and stdout".into(),
                        fix: Some(format!(
                            "run `{TOOL_NAME} mcp-serve` from an MCP client or pass `--http 127.0.0.1:0`"
                        )),
                        actor: Some("agent-runnable".into()),
                        valid: None,
                        detail: None,
                    },
                );
                let text = o
                    .error
                    .as_ref()
                    .map(|s| error_line(TOOL_NAME, s))
                    .unwrap_or_default();
                return Ok(ExecResult::Outcome {
                    outcome: Box::new(o),
                    text,
                });
            };
            match serve::serve_mcp(driver, link, &agent, stdin, writer) {
                Ok(()) => ExecResult::ProtocolDone,
                Err(e) => {
                    let o = OutcomeBuilder::failed(
                        "mcp-serve",
                        AxErrorShape {
                            code: "serve_failed".into(),
                            exit: EXIT_ERROR,
                            thing: "mcp-serve".into(),
                            problem: e.to_string(),
                            fix: Some(
                                "check that the MCP client speaks newline-delimited JSON-RPC on stdio".into(),
                            ),
                            actor: Some("agent-runnable".into()),
                            valid: None,
                            detail: None,
                        },
                    );
                    let text = o
                        .error
                        .as_ref()
                        .map(|s| error_line(TOOL_NAME, s))
                        .unwrap_or_default();
                    ExecResult::Outcome {
                        outcome: Box::new(o),
                        text,
                    }
                }
            }
        }
        "acp-serve" => {
            let Some(writer) = stdout else {
                let o = OutcomeBuilder::failed(
                    "acp-serve",
                    AxErrorShape {
                        code: "serve_failed".into(),
                        exit: EXIT_ERROR,
                        thing: "acp-serve".into(),
                        problem: "acp-serve needs the process's stdin and stdout".into(),
                        fix: Some(format!("run `{TOOL_NAME} acp-serve` from an ACP client")),
                        actor: Some("agent-runnable".into()),
                        valid: None,
                        detail: None,
                    },
                );
                let text = o
                    .error
                    .as_ref()
                    .map(|s| error_line(TOOL_NAME, s))
                    .unwrap_or_default();
                return Ok(ExecResult::Outcome {
                    outcome: Box::new(o),
                    text,
                });
            };
            let model = match model_for(p, &daemon, lane, &mut std::io::empty()) {
                Ok(m) => m,
                Err(o) => {
                    let text = o
                        .error
                        .as_ref()
                        .map(|s| error_line(TOOL_NAME, s))
                        .unwrap_or_default();
                    return Ok(ExecResult::Outcome { outcome: o, text });
                }
            };
            let driver = acp::AcpDriver::new(Arc::new(daemon), model, lane, trust);
            match acp::serve(&driver, stdin, writer) {
                Ok(()) => ExecResult::ProtocolDone,
                Err(e) => {
                    let o = OutcomeBuilder::failed(
                        "acp-serve",
                        AxErrorShape {
                            code: "serve_failed".into(),
                            exit: EXIT_ERROR,
                            thing: "acp-serve".into(),
                            problem: e.to_string(),
                            fix: Some(
                                "check that the ACP client speaks newline-delimited JSON-RPC on stdio".into(),
                            ),
                            actor: Some("agent-runnable".into()),
                            valid: None,
                            detail: None,
                        },
                    );
                    let text = o
                        .error
                        .as_ref()
                        .map(|s| error_line(TOOL_NAME, s))
                        .unwrap_or_default();
                    ExecResult::Outcome {
                        outcome: Box::new(o),
                        text,
                    }
                }
            }
        }
        other => {
            let o = OutcomeBuilder::failed(
                other,
                AxErrorShape {
                    code: "unknown_command".into(),
                    exit: EXIT_USAGE,
                    thing: other.into(),
                    problem: format!("`{other}` has no handler"),
                    fix: Some(format!("run `{TOOL_NAME} help --json`")),
                    actor: Some("agent-runnable".into()),
                    valid: None,
                    detail: None,
                },
            );
            let text = o
                .error
                .as_ref()
                .map(|s| error_line(TOOL_NAME, s))
                .unwrap_or_default();
            ExecResult::Outcome {
                outcome: Box::new(o),
                text,
            }
        }
    })
}

/// Every pending approval in full, since a person comes here for what a card had to cut.
fn approvals_text(data: &Value) -> String {
    let pending = data["approvals"].as_array().map_or(&[][..], Vec::as_slice);
    let mut text = format!("{} pending approval(s)", pending.len());
    for a in pending {
        let of = |k: &str| a[k].as_str().unwrap_or_default();
        text.push_str(&format!(
            "\n\n{}\n  {}\n  digest: {}",
            of("checkpoint_id"),
            of("summary"),
            of("digest")
        ));
    }
    text
}

fn render_outcome(outcome: &OutcomeBuilder, text: String, json_mode: bool) -> Output {
    let exit = outcome.exit_code();
    if json_mode {
        let line = outcome.to_json().to_string();
        return Output {
            stdout: format!("{line}\n"),
            stderr: String::new(),
            exit,
        };
    }
    if exit == EXIT_ERROR || exit == EXIT_USAGE {
        let err_text = outcome
            .error
            .as_ref()
            .map(|e| error_line(TOOL_NAME, e))
            .unwrap_or(text);
        Output {
            stdout: String::new(),
            stderr: format!("{err_text}\n"),
            exit,
        }
    } else {
        Output {
            stdout: format!("{text}\n"),
            stderr: time_turns::kept_note(outcome),
            exit,
        }
    }
}

/// What a reader of step times has to know.
const STEP_TIMES_NOTE: &str = "Steps include waiting for sub-agents, whose own steps are counted too, so don't add the two together. What runs after an approval or a refusal is a step of its own. A step still running, or cut off by a restart, isn't counted.";

fn usage_output(mut u: Usage, json_mode: bool, command: &str) -> Output {
    let help = if COMMANDS.iter().any(|c| c.name == command) && command != "help" {
        format!("{TOOL_NAME} {command} --help")
    } else {
        format!("{TOOL_NAME} --help")
    };
    if command != UNKNOWN_COMMAND && command != "help" {
        u.fix.push_str(&format!("; see `{help}` for usage"));
    }
    // A usage error repeats what was typed, so a secret typed in the wrong place is redacted.
    let redactor = ouro_core::redact::SecretRedactor::new();
    let shape = AxErrorShape {
        code: "usage".into(),
        exit: EXIT_USAGE,
        thing: redactor.redact(&u.thing),
        problem: redactor.redact(&u.problem),
        fix: Some(redactor.redact(&u.fix)),
        actor: Some("agent-runnable".into()),
        valid: Some(u.valid.iter().map(|v| redactor.redact(v)).collect()),
        detail: None,
    };
    let text = error_line(TOOL_NAME, &shape);
    let mut outcome = OutcomeBuilder::failed("usage", shape);
    outcome.next = vec![NextStep {
        command: help,
        why: "inspect valid commands and flags".into(),
    }];
    render_outcome(&outcome, text, json_mode)
}

/// Runs the CLI over `args` (without the program name); `stdin` is read only for
/// `--credential-stdin`.
///
/// The binary calls [`prepare_process`] first; embedded CLI readers leave their
/// host process's limits alone.
pub fn run(args: &[String], stdin: &mut dyn Read) -> Output {
    run_with(args, stdin, None)
}

/// Pre-thread setup for a real foreground daemon, including old LaunchAgent argv.
pub fn prepare_process(args: &[String]) -> Result<(), Output> {
    let Ok(parsed) = parse(args) else {
        return Ok(());
    };
    if parsed.command == "up" && has(&parsed, "foreground") && !has(&parsed, "check") {
        ouro_daemon::process_files::raise_soft_limit()
            .map_err(|why| process_startup_error(&parsed, why))?;
    }
    Ok(())
}

fn process_startup_error(parsed: &Parsed, why: String) -> Output {
    let outcome = failure(
        "up",
        "control_api_error",
        why,
        "check the process's open-file limits, then retry `ouro-v2 up --foreground`".into(),
    );
    if let (Ok(root), Some(error)) = (resolve_bundle_dir(parsed), outcome.error.as_ref()) {
        early_end::leave(&root, error);
    }
    render_outcome(&outcome, String::new(), parsed.json)
}

/// Like [`run`], with the writer the `mcp-serve` and `acp-serve` commands speak their protocol
/// on. A clean end of a served session prints nothing, so stdout carries only protocol bytes.
pub fn run_with(args: &[String], stdin: &mut dyn Read, stdout: Stdout) -> Output {
    run_printing(args, stdin, stdout, |_| ())
}

/// Like [`run_with`], giving the answer to `print` before the command is counted, so a slow
/// daemon doesn't hold the answer back.
pub fn run_printing(
    args: &[String],
    stdin: &mut dyn Read,
    stdout: Stdout,
    print: impl FnOnce(&Output),
) -> Output {
    ouro_core::build::set_commit(env!("OURO_BUILD_COMMIT"));
    ouro_daemon::installation::record(concat!(
        "\x1eouro-v2-build:",
        env!("OURO_BUILD_COMMIT"),
        "|",
        env!("OURO_BUILD_LINEAGE"),
        "\x1e"
    ));
    let json_mode = args.iter().any(|a| a == "--json" || a == "--json=true");
    let parsed = match parse(args) {
        Ok(p) => p,
        Err((mut u, command)) => {
            if let Some(answer) = no_roster::answer(args) {
                print(&answer);
                return answer;
            }
            let mut refused = only_names_agent(args);
            refused.command = command.into();
            if let Some(who) = agent_for_follow_ups(&refused) {
                u.fix = name_agent_in_commands(&u.fix, &who);
            }
            let out = usage_output(u, json_mode, command);
            print(&out);
            // It never got as far as looking for its agent.
            if about_default_agent(command, args) {
                let _ = resolve_bundle_dir(&refused);
            }
            record_cli_use(&refused, out.exit, SOON);
            return out;
        }
    };
    #[cfg(unix)]
    let parent = std::os::unix::process::parent_id();
    let _status_budget = (parsed.command == "status").then(|| {
        ouro_arc::ReadBudget::enter(ouro_arc::STATUS_READ_LIMIT, move || {
            #[cfg(unix)]
            {
                parent > 1 && std::os::unix::process::parent_id() != parent
            }
            #[cfg(not(unix))]
            {
                false
            }
        })
    });
    let out = match execute(&parsed, stdin, stdout) {
        Ok(ExecResult::ProtocolDone) => Output {
            stdout: String::new(),
            stderr: String::new(),
            exit: EXIT_DONE,
        },
        Ok(ExecResult::Help { text, json }) => Output {
            stdout: format!("{}\n", if parsed.json { json.to_string() } else { text }),
            stderr: String::new(),
            exit: EXIT_DONE,
        },
        Ok(ExecResult::Exact { outcome, text }) if !parsed.json => Output {
            stdout: text,
            stderr: match outcome.postcondition.holds {
                Some(true) => String::new(),
                _ => format!("{TOOL_NAME}: {}\n", outcome.postcondition.how),
            },
            exit: outcome.exit_code(),
        },
        Ok(ExecResult::Outcome { mut outcome, text } | ExecResult::Exact { mut outcome, text }) => {
            let text = name_agent_in_follow_ups(&parsed, &mut outcome, text);
            render_outcome(&outcome, text, parsed.json)
        }
        Err(mut u) => {
            if let Some(who) = agent_for_follow_ups(&parsed) {
                u.fix = name_agent_in_commands(&u.fix, &who);
            }
            usage_output(u, parsed.json, &parsed.command)
        }
    };
    print(&out);
    if parsed.command == "status" {
        if let Some((desc, live)) = parsed.status_daemon.get()
            && !process_exited(desc)
            && parsed.bundle.get().is_some_and(|root| {
                !Startup::in_progress(root) && read_descriptor(root).as_ref() == Some(desc)
            })
        {
            let ok = matches!(out.exit, EXIT_DONE | EXIT_FINDINGS);
            #[cfg(windows)]
            if parsed
                .bundle
                .get()
                .is_none_or(|root| !desc.may_contact(root))
            {
                return out;
            }
            let wait = if *live && ok {
                SOON
            } else {
                LEFT_WITH_A_SILENT_DAEMON
            };
            let client = ControlClient::from_descriptor(desc).within(wait);
            let _ = client.record_use("cli", "status", ok, "cli");
        }
    } else {
        record_cli_use(&parsed, out.exit, SOON);
    }
    out
}

/// Whether a refused `command` that names no agent was about the default one: not when it takes
/// no agent, nor when it tried to name one, as `--agnt ada` or `doctor --all` does.
fn about_default_agent(command: &str, args: &[String]) -> bool {
    let takes_agent = COMMANDS
        .iter()
        .find(|c| c.name == command)
        .is_none_or(|c| c.name == "help" || c.flags.iter().any(|f| f.name == AGENT.name));
    let tried_to_name = args.iter().filter_map(|a| a.strip_prefix("--")).any(|a| {
        let flag = a.split_once('=').map_or(a, |(name, _)| name);
        did_you_mean(flag, &["agent", "bundle"]).is_some()
            || (command == "doctor" && matches!(flag, "all" | "tell"))
    });
    takes_agent && !tried_to_name
}

/// What is known of a command that didn't parse: the agent it names.
fn only_names_agent(args: &[String]) -> Parsed {
    let mut flags = BTreeMap::new();
    for (i, arg) in args.iter().enumerate() {
        for name in ["bundle", "agent"] {
            let Some(rest) = arg.strip_prefix("--").and_then(|a| a.strip_prefix(name)) else {
                continue;
            };
            let value = match rest.strip_prefix('=') {
                Some(value) => Some(value),
                None if rest.is_empty() => args.get(i + 1).map(String::as_str),
                None => None,
            };
            if let Some(value) = value.filter(|v| !v.is_empty() && !v.starts_with("--")) {
                flags.insert(name.to_string(), Some(value.to_string()));
            }
        }
    }
    Parsed {
        json: false,
        command: String::new(),
        invoked_as: String::new(),
        args: BTreeMap::new(),
        flags,
        bundle: std::cell::OnceCell::new(),
        status_daemon: std::cell::OnceCell::new(),
    }
}

fn runs_inside(bundle: &Path) -> bool {
    std::env::current_dir().is_ok_and(|here| here.starts_with(bundle))
}

/// `--agent <name>` where that finds this bundle, else its path.
pub(crate) fn shortest_name(bundle: &Path) -> String {
    let (agent_home, user_home) = (env_agent_home(), user_home_dir());
    let name = bundle.file_stem().and_then(|name| name.to_str());
    match name.map(|name| {
        let found = resolve_agent_bundle(name, agent_home.as_deref(), user_home.as_deref());
        (name, found)
    }) {
        Some((name, Ok(found))) if absolute(&found) == bundle => {
            format!("--agent {}", memory_cli::shell_word(name))
        }
        _ => format!(
            "--bundle {}",
            memory_cli::shell_word(&bundle.display().to_string())
        ),
    }
}

/// How the commands an answer says to run next name the agent, unless it's the only one there is.
/// Without a name, one run from another folder could act on another agent.
fn agent_for_follow_ups(p: &Parsed) -> Option<String> {
    if let (Some(agent), None) = (flag(p, "agent"), flag(p, "bundle")) {
        return Some(format!("--agent {}", memory_cli::shell_word(agent)));
    }
    // A usage error can come before the command looked for its agent.
    let bundle = p
        .bundle
        .get()
        .cloned()
        .or_else(|| find_bundle_dir(p).ok())?;
    (flag(p, "bundle").is_some() || runs_inside(&bundle)).then(|| shortest_name(&bundle))
}

fn name_agent_in_follow_ups(p: &Parsed, outcome: &mut OutcomeBuilder, text: String) -> String {
    let Some(who) = agent_for_follow_ups(p) else {
        return text;
    };
    for step in &mut outcome.next {
        step.command = name_agent_in_command(&step.command, &who);
    }
    if let Some(fix) = outcome.error.as_mut().and_then(|e| e.fix.as_mut()) {
        *fix = name_agent_in_commands(fix, &who);
    }
    // The other commands can print what an agent, a person or a pending tool call wrote, which
    // has to stay as it was written.
    if !matches!(p.command.as_str(), "auth" | "doctor" | "senses" | "status") {
        return text;
    }
    if let Some(data) = &mut outcome.data {
        name_agent_in_strings(data, &who);
    }
    name_agent_in_commands(&text, &who)
}

fn name_agent_in_strings(value: &mut Value, who: &str) {
    match value {
        Value::String(text) => *text = name_agent_in_commands(text, who),
        Value::Array(items) => items.iter_mut().for_each(|v| name_agent_in_strings(v, who)),
        Value::Object(fields) => fields
            .values_mut()
            .for_each(|v| name_agent_in_strings(v, who)),
        _ => {}
    }
}

/// Puts `who` after the command's name when `command` is an `ouro-v2` command that takes an agent
/// and names none. What it quotes is somebody's own words, so that is neither read nor changed.
fn name_agent_in_command(command: &str, who: &str) -> String {
    let start = format!("{TOOL_NAME} ");
    let Some(rest) = command.strip_prefix(&start) else {
        return command.to_string();
    };
    let mut quote = None;
    let unquoted: String = rest
        .replace(r"\'", "")
        .chars()
        .filter(|&c| {
            match quote {
                Some(open) if open == c => quote = None,
                None if matches!(c, '\'' | '"') => quote = Some(c),
                None => return true,
                _ => {}
            }
            false
        })
        .collect();
    let named = unquoted
        .split_whitespace()
        .any(|word| ["--bundle", "--agent", "--fleet"].contains(&word));
    let name = COMMANDS
        .iter()
        .filter(|c| c.flags.iter().any(|f| f.name == "agent"))
        .map(|c| c.name)
        .filter(|name| {
            rest.strip_prefix(name)
                .is_some_and(|after| after.is_empty() || after.starts_with(' '))
        })
        .max_by_key(|name| name.len());
    match name {
        Some(name) if !named => format!("{start}{name} {who}{}", &rest[name.len()..]),
        _ => command.to_string(),
    }
}

/// [`name_agent_in_command`] for `text` that is one command, or for each one it has between
/// backticks. One to run "there" is for another machine, where this one's path means nothing.
pub(crate) fn name_agent_in_commands(text: &str, who: &str) -> String {
    if !text.contains('`') {
        return name_agent_in_command(text, who);
    }
    let parts: Vec<&str> = text.split('`').collect();
    let named: Vec<String> = parts
        .iter()
        .enumerate()
        .map(|(i, part)| {
            let there = parts
                .get(i + 1)
                .is_some_and(|next| next.starts_with(" there"));
            if i % 2 == 1 && !there {
                name_agent_in_command(part, who)
            } else {
                part.to_string()
            }
        })
        .collect();
    named.join("`")
}

/// Counts a command about an agent in that agent's usage ledger (`ouro-v2 ax usage`): a refusal or
/// failure is an error; a command that ran and reported findings worked. The running daemon
/// is the ledger's one writer, so with no daemon up the use goes uncounted and the CLI never
/// writes the database itself. The daemon is given `wait` to say it did.
fn record_cli_use(p: &Parsed, exit: i32, wait: Duration) {
    if (p.command == "help" && exit == EXIT_DONE)
        || (p.command == "up" && has(p, "foreground") && exit == EXIT_ERROR)
    {
        return;
    }
    if flag(p, "bundle").is_some() || flag(p, "agent").is_some() {
        let _ = resolve_bundle_dir(p);
    }
    let Some(root) = p.bundle.get() else {
        return;
    };
    let Some(desc) = contact_descriptor(root) else {
        return;
    };
    #[cfg(windows)]
    if p.command == "down" && !desc.belongs_to_bundle(root) {
        return;
    }
    // A slow daemon counts it later; the person has their answer and shouldn't wait for that.
    let client = ControlClient::from_descriptor(&desc).within(wait);
    let _ = client.record_use(
        "cli",
        &p.command,
        matches!(exit, EXIT_DONE | EXIT_FINDINGS),
        "cli",
    );
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
pub(crate) mod tests {
    use super::*;

    #[test]
    fn retrying_unread_record_kinds_keeps_each_already_measured_count() {
        let mut status = json!({"agent": "synthetic", "status": "partial", "ready": false,
            "state": {"records": {"obligations": 7, "cares": null, "packets": null},
                "read_error": "deadline expired", "unread": ["records.cares", "records", "records.packets"]}});
        let partial = json!({"state": {"records": {"obligations": 9, "cares": 4, "packets": null},
            "unread": ["records.packets", "records"]}});
        fill_unread(&mut status, &partial);
        assert_eq!(status["state"]["records"]["obligations"], 7);
        assert_eq!(status["state"]["records"]["cares"], 4);
        assert!(status["state"]["records"]["packets"].is_null());
        assert_eq!(
            status["state"]["unread"],
            json!(["records", "records.packets"])
        );
        let whole = json!({"status": "ready", "ready": true, "message": "Read.",
            "state": {"records": {"obligations": 9, "cares": 5, "packets": 3}}});
        fill_unread(&mut status, &whole);
        assert_eq!(
            status["state"]["records"],
            json!({"obligations": 7, "cares": 4, "packets": 3})
        );
        assert_eq!(status["status"], "ready");
        assert!(status["state"]["unread"].is_null());
        let mut older = json!({"agent": "synthetic", "status": "partial",
            "state": {"records": null, "read_error": "deadline expired", "unread": ["records"]}});
        fill_unread(&mut older, &partial);
        assert_eq!(older["state"]["records"]["cares"], 4);
        assert_eq!(older["state"]["unread"], json!(["records"]));
    }

    #[test]
    fn a_file_limit_startup_failure_keeps_its_reason_for_a_background_reader() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("files.ouro");
        std::fs::create_dir(&root).unwrap();
        let args = [
            "up",
            "--foreground",
            "--bundle",
            root.to_str().unwrap(),
            "--json",
        ]
        .map(str::to_string);
        let parsed = parse(&args).ok().unwrap();
        let why = "cannot raise the daemon's open-file soft limit: permission denied";
        let output = process_startup_error(&parsed, why.into());
        let answer: Value = serde_json::from_str(&output.stdout).unwrap();
        assert_eq!(answer["error"]["problem"], why, "{answer}");
        assert_eq!(output.exit, EXIT_ERROR);
        let mut reader = early_end::Watch::new(&root, 0, None);
        assert!(
            matches!(reader.ended(), Some(early_end::Ended::Because(error)) if error.problem == why)
        );
        assert!(root.join("state/daemon.start-failed.json").exists());
    }

    #[cfg(windows)]
    #[test]
    fn a_copied_daemon_record_is_not_used_for_credential_reload() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("original.ouro");
        std::fs::create_dir_all(root.join("psyche")).unwrap();
        std::fs::write(
            root.join("agent.json"),
            json!({
                "name": "keeper",
                "outward": {"provider": "synthetic", "model": "synthetic-1"},
                "inner": {"provider": "synthetic", "model": "synthetic-1"}
            })
            .to_string(),
        )
        .unwrap();
        std::fs::write(root.join("psyche/SOUL.md"), "Keep promises.").unwrap();
        let daemon = Arc::new(Daemon::open(&root).unwrap());
        let server = ouro_daemon::ControlServer::start(
            daemon,
            Arc::new(ouro_daemon::SyntheticModel),
            None,
            ouro_daemon::ControlConfig::default(),
        )
        .unwrap();
        let copy = dir.path().join("copy.ouro");
        std::fs::create_dir_all(copy.join("state")).unwrap();
        std::fs::copy(
            root.join("state/daemon.json"),
            copy.join("state/daemon.json"),
        )
        .unwrap();
        assert!(contact_descriptor(&root).is_some());
        assert!(contact_descriptor(&copy).is_none());
        assert_eq!(ToldDaemon::tell(&copy, "anthropic").state, "not-running");
        assert_eq!(restart_cli::turns_running(&copy), Some(0));
        drop(server);
    }

    #[test]
    fn node_does_not_stand_in_for_desk_and_a_slow_desk_does_not_stop_the_daemon() {
        let (node_done, node) = mpsc::channel();
        let (_held, fetched) = mpsc::channel();
        node_done.send(Err("Node unavailable".into())).unwrap();
        node_done.send(Ok(())).unwrap();
        let mut warnings = Vec::new();
        finish_desk(node, fetched, Instant::now(), Duration::ZERO, |why| {
            warnings.push(why);
        });
        assert_eq!(warnings[0], "Node unavailable");
        assert!(warnings[1].contains("in the background"), "{warnings:?}");
    }

    #[test]
    fn lost_setup_workers_are_not_reported_as_a_successful_fetch() {
        let (_, node) = mpsc::channel();
        let (_, fetched) = mpsc::channel();
        let mut warnings = Vec::new();
        finish_desk(node, fetched, Instant::now(), DESK_AT_START, |why| {
            warnings.push(why);
        });
        assert!(warnings[0].contains("Node setup stopped"));
        assert!(warnings[1].contains("Desk and plugin setup stopped"));
    }

    #[test]
    fn desk_can_arrive_after_nodes_deadline_and_a_finished_failure_allows_offline_work() {
        for result in [Ok(()), Err("offline".to_string())] {
            let (_held, node) = mpsc::channel();
            let (done, fetched) = mpsc::channel();
            let mut warnings = Vec::new();
            let start = Instant::now() - NODE_AT_START;
            finish_desk(node, fetched, start, DESK_AT_START, |why| {
                // Sent only once Desk is being waited for: Node's limit, Desk's too before
                // #3787, is over by then.
                if warnings.is_empty() {
                    let (done, result) = (done.clone(), result.clone());
                    std::thread::spawn(move || {
                        std::thread::sleep(Duration::from_millis(200));
                        done.send(result).unwrap();
                    });
                }
                warnings.push(why);
            });
            assert!(warnings[0].contains("Node"));
            assert_eq!(warnings.get(1), result.as_ref().err());
        }
    }

    #[test]
    fn a_command_to_run_again_works_where_path_does_not_find_the_program() {
        let dir = tempfile::tempdir().unwrap();
        let program = dir
            .path()
            .join(format!("{TOOL_NAME}{}", std::env::consts::EXE_SUFFIX));
        std::fs::write(&program, "").unwrap();
        let whole = ouro_core::ouro_cli::program_word(&program);
        assert_eq!(runnable(&program, None), whole);
        let other = tempfile::tempdir().unwrap();
        std::fs::write(other.path().join(program.file_name().unwrap()), "").unwrap();
        let on_path = |dirs: &[&Path]| Some(std::env::join_paths(dirs).unwrap());
        assert_eq!(runnable(&program, on_path(&[dir.path()])), TOOL_NAME);
        let shadowed = runnable(&program, on_path(&[other.path(), dir.path()]));
        assert_eq!(shadowed, whole);
    }

    #[test]
    fn a_rate_limit_only_suggests_a_sign_in_the_update_can_use() {
        let problem = format!("{} {}", updater::RATE_LIMITED, updater::ANONYMOUS);
        let signed_out = format!("{problem}; to sign in, run `gh auth login`");
        let ours = rate_limit_fix("x", updater::DEFAULT_REPO, &signed_out);
        assert!(ours.contains("gh auth login"), "{ours}");
        let missing = format!("{problem}; to sign in, install `gh`, then run `gh auth login`");
        let missing = rate_limit_fix("x", updater::DEFAULT_REPO, &missing);
        assert!(missing.contains("install `gh`"), "{missing}");
        // `gh` is signed in and its own limit is used up.
        let spent = rate_limit_fix("x", updater::DEFAULT_REPO, &problem);
        assert_eq!(spent, "run `x` again after that");
        let other = rate_limit_fix("x", "someone/else", &problem);
        assert!(
            other.contains("GH_TOKEN") && !other.contains("gh auth"),
            "{other}"
        );
        let signed_in = rate_limit_fix("x", updater::DEFAULT_REPO, updater::RATE_LIMITED);
        assert_eq!(signed_in, "run `x` again after that");
    }

    #[test]
    fn an_update_names_an_agent_whose_daemon_did_not_answer() {
        let dir = tempfile::tempdir().unwrap();
        let engine = dir
            .path()
            .join(format!("{TOOL_NAME}{}", std::env::consts::EXE_SUFFIX));
        let commit = "a".repeat(40);
        let record = format!("\x1eouro-v2-build:{commit}|{commit}|true|false||||\x1e");
        std::fs::write(&engine, record).unwrap();
        // Takes connections and says nothing, as a daemon on an overloaded machine does.
        let silent = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let desc = json!({"pid": std::process::id(), "token": "t", "agent": "slow",
            "addr": silent.local_addr().unwrap().to_string(), "started_at_ms": 1});
        let state = dir.path().join("agents/slow.ouro/state");
        std::fs::create_dir_all(&state).unwrap();
        std::fs::write(state.join("daemon.json"), desc.to_string()).unwrap();

        let mut out = OutcomeBuilder::done("update", "Updated");
        out.data = Some(json!({}));
        let mut text = "Updated".to_string();
        restart_in(
            Some(dir.path().join("agents")),
            dir.path(),
            None,
            &mut out,
            &mut text,
        );
        assert!(
            text.contains(
                "slow wasn't restarted and may still run an older build: the daemon is running (pid"
            ),
            "{text}"
        );
        let receipt = &out.data.as_ref().unwrap()["restarts"][0];
        assert_eq!(receipt["restart_submitted"], false, "{receipt}");
        assert!(out.next[0].command.contains("restart --agent slow"));
    }
    use std::io::Cursor;

    /// `ouro-v2 auth <args>` for an agent whose keychain is only in memory.
    fn auth(creds: &CredentialManager, root: &Path, args: &[&str], stdin: &str) -> Value {
        let raw: Vec<String> = ["auth", "--provider"]
            .iter()
            .chain(args)
            .map(ToString::to_string)
            .collect();
        let Ok(parsed) = parse(&raw) else {
            panic!("{raw:?} parses")
        };
        let mut stdin = Cursor::new(stdin.to_string());
        let ExecResult::Outcome { outcome, text } =
            run_auth(&parsed, creds, root, "ada", &mut stdin)
        else {
            panic!("auth answers with an outcome")
        };
        let out = render_outcome(&outcome, text, false);
        let mut answer = outcome.to_json();
        answer["text"] = json!(format!("{}{}", out.stdout, out.stderr));
        answer["exit"] = json!(out.exit);
        answer
    }

    pub(crate) fn keychain_only() -> CredentialManager {
        CredentialManager::new("ada", Arc::new(ouro_core::redact::SecretRedactor::new()))
            .with_keychain(Arc::new(ouro_daemon::MemoryKeychain::new()))
    }

    #[test]
    fn api_key_auth_recovers_each_provider_and_reports_a_local_only_save() {
        let dir = tempfile::tempdir().unwrap();
        let server = ouro_vault::stand_in::StandIn::start("fixture@example.invalid", "stand-in");
        let vault = server.vault(dir.path(), "ada");
        let local = || keychain_only().with_agent_vault(vault.clone());
        let creds = local();
        for provider in [
            "anthropic",
            "openai-codex",
            "minimax",
            "openai",
            "openai-compat",
        ] {
            let key = format!("dummy-{provider}");
            let saved = auth(&creds, dir.path(), &[provider, "--credential-stdin"], &key);
            assert_eq!(saved["data"]["source"], "keychain");
            assert_eq!(saved["data"]["vault"], "saved");
            assert!(!saved.to_string().contains(&key));
            let empty = local();
            let lookup = || {
                empty
                    .resolve(provider, &CredentialLookup::default())
                    .unwrap()
            };
            assert_eq!(lookup().source, CredentialSource::Vault);
            empty.forget(provider);
            assert_eq!(lookup().source, CredentialSource::Keychain);
            assert_eq!(lookup().secret.as_str(), key);
            vault
                .save_provider_api_key(provider, "dummy-replacement")
                .unwrap();
            // The key here may be the newer one, so it goes only when that is asked for.
            let kept = auth(&empty, dir.path(), &[provider, "--from-vault"], "");
            assert_eq!(kept["exit"], EXIT_ERROR);
            assert!(kept["text"].as_str().unwrap().contains("--replace"));
            assert!(!kept.to_string().contains("dummy-"));
            assert_eq!(lookup().secret.as_str(), key);
            empty.forget(provider);
            assert_eq!(lookup().secret.as_str(), key);
            let replace = [provider, "--from-vault", "--replace"];
            let taken = auth(&empty, dir.path(), &replace, "");
            assert_eq!(taken["data"]["from"], "vault");
            // The same key on both sides needs no such say.
            let same = auth(&empty, dir.path(), &[provider, "--from-vault"], "");
            assert_eq!(same["data"]["from"], "vault");
            assert_eq!(lookup().secret.as_str(), "dummy-replacement");
        }
        server.account().instead = vec![("/api/ciphers", 403, json!({"message":"dummy-local"}))];
        let answer = auth(
            &creds,
            dir.path(),
            &["anthropic", "--credential-stdin"],
            "dummy-local",
        );
        assert_eq!(answer["exit"], EXIT_DONE);
        assert_eq!(answer["data"]["source"], "keychain");
        assert_eq!(answer["data"]["vault"], "not-saved");
        assert!(answer["text"].as_str().unwrap().contains("couldn't save"));
        assert!(!answer.to_string().contains("dummy-local"));
        server.account().instead = vec![("/api/sync", 403, json!({}))];
        let failed = auth(&creds, dir.path(), &["anthropic", "--from-vault"], "");
        assert_eq!(failed["exit"], EXIT_ERROR);
        let retained = creds
            .resolve("anthropic", &CredentialLookup::default())
            .unwrap();
        assert_eq!(retained.secret.as_str(), "dummy-local");
        let alone = auth(&creds, dir.path(), &["anthropic", "--replace"], "");
        assert!(alone["text"].as_str().unwrap().contains("--from-vault"));
    }

    #[test]
    fn a_check_says_when_the_vaults_is_used_because_this_machines_cant_be_read() {
        let dir = tempfile::tempdir().unwrap();
        let from_vault = |_: &str| Ok(Some(Zeroizing::new("dummy-vault".to_string())));
        let shut = || {
            keychain_only()
                .with_keychain(Arc::new(Shut))
                .with_provider_vault(Arc::new(from_vault))
        };
        let open = || {
            let creds = keychain_only();
            creds.store("anthropic", "dummy-here").unwrap();
            creds.with_provider_vault(Arc::new(from_vault))
        };
        let lane = json!({"provider": "synthetic", "model": "synthetic-1"});
        let agent = json!({"name": "ada", "outward": lane, "inner": lane});
        let bundle = |name: &str| {
            let root = dir.path().join(name);
            std::fs::create_dir_all(&root).unwrap();
            std::fs::write(root.join("agent.json"), agent.to_string()).unwrap();
            root
        };
        let check = |creds, root: &Path| {
            let said = auth(&creds, root, &["anthropic", "--check"], "");
            assert_eq!(said["exit"], EXIT_DONE);
            assert!(!said.to_string().contains("dummy-"), "{said}");
            said
        };
        let advice = "--from-vault --replace";

        let said = check(shut(), &bundle("stopped.ouro"));
        assert_eq!(said["data"]["source"], "vault");
        assert_eq!(said["data"]["vault_instead"]["why"], "fixture is shut");
        let text = said["text"].as_str().unwrap();
        for part in ["fixture is shut", "may be newer", advice] {
            assert!(text.contains(part), "{part}: {text}");
        }
        let quiet = check(open(), &bundle("stopped.ouro"));
        assert!(quiet["data"].get("vault_instead").is_none(), "{quiet}");
        assert!(
            !quiet["text"].as_str().unwrap().contains("vault"),
            "{quiet}"
        );

        // Which one a running agent uses is the agent's to say, whatever this shell can read.
        for (agents, shell, uses_vaults) in [(shut(), open(), true), (open(), shut(), false)] {
            let root = bundle(&format!("{uses_vaults}.ouro"));
            agents
                .resolve("anthropic", &CredentialLookup::default())
                .unwrap();
            let daemon = Daemon::open(&root)
                .unwrap()
                .with_credentials(Arc::new(agents));
            let daemon = Arc::new(daemon);
            let config = ControlConfig::default();
            let _server =
                ControlServer::start(daemon, Arc::new(SyntheticModel), None, config).unwrap();
            let said = check(shell, &root);
            let text = said["text"].as_str().unwrap();
            assert_eq!(text.contains(advice), uses_vaults, "{text}");
            assert_eq!(text.contains("running agent uses the vault's"), uses_vaults);
            let agents = said["data"].get("agent_vault_instead");
            assert_eq!(agents.is_some(), uses_vaults, "{said}");

            let live = live_status_for(&root).status.unwrap();
            let own = bundle(&format!("{uses_vaults}-doctor.ouro"));
            let other = if uses_vaults { open() } else { shut() };
            other
                .resolve("anthropic", &CredentialLookup::default())
                .unwrap();
            let doctor = Daemon::open(&own)
                .unwrap()
                .with_credentials(Arc::new(other));
            let found = |live| doctor_report::vault_instead_findings(&doctor, live).len();
            assert_eq!(found(Some(&live)), usize::from(uses_vaults));
            assert_eq!(found(None), usize::from(!uses_vaults));
        }

        // One that runs and doesn't answer may be on a newer credential than the vault's.
        let root = bundle("silent.ouro");
        let unread = shut();
        unread
            .resolve("anthropic", &CredentialLookup::default())
            .unwrap();
        let doctor = Daemon::open(&root)
            .unwrap()
            .with_credentials(Arc::new(unread));
        assert_eq!(
            doctor_report::vault_instead_findings(&doctor, None).len(),
            1
        );
        let hangs_up = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let desc = json!({"pid": std::process::id(), "token": "t", "agent": "ada",
            "addr": hangs_up.local_addr().unwrap().to_string(), "started_at_ms": 1});
        std::thread::spawn(move || hangs_up.incoming().for_each(drop));
        std::fs::create_dir_all(root.join("state")).unwrap();
        std::fs::write(root.join("state/daemon.json"), desc.to_string()).unwrap();
        let said = check(shut(), &root);
        let text = said["text"].as_str().unwrap();
        assert!(text.contains("didn't answer"), "{text}");
        assert!(!text.contains(advice), "{text}");
        assert!(doctor_report::vault_instead_findings(&doctor, None).is_empty());
    }

    struct Shut;
    impl ouro_daemon::KeychainBackend for Shut {
        fn get(&self, _: &str, _: &str) -> Result<Option<String>, String> {
            Err("fixture is shut".into())
        }
        fn set(&self, _: &str, _: &str, _: &str) -> Result<(), String> {
            Err("fixture is shut".into())
        }
        fn delete(&self, _: &str, _: &str) -> Result<(), String> {
            Err("fixture is shut".into())
        }
        fn backend_name(&self) -> &'static str {
            "shut"
        }
    }

    #[test]
    fn a_vault_that_cant_be_read_stops_neither_the_environment_nor_a_delete() {
        let dir = tempfile::tempdir().unwrap();
        let shut = || {
            keychain_only().with_provider_vault(Arc::new(|_: &str| Err("fixture refusal".into())))
        };
        let lookup = |allow_env_fallback| CredentialLookup {
            allow_env_fallback,
            env_override: Some([("ANTHROPIC_API_KEY".into(), "dummy-env".into())].into()),
            ..Default::default()
        };
        let kept = Arc::new(ouro_daemon::MemoryKeychain::new());
        let creds = shut().with_keychain(kept.clone());
        let refused = creds.resolve("anthropic", &lookup(false)).unwrap_err();
        assert!(refused.to_string().contains("fixture refusal"));
        let found = creds.resolve("anthropic", &lookup(true)).unwrap();
        assert_eq!(found.source, CredentialSource::Env);
        assert_eq!(found.secret.as_str(), "dummy-env");
        // It isn't remembered: once a store can be read, its own key is used.
        let item = ("ouroboros-v2.ada", "providers/anthropic");
        ouro_daemon::KeychainBackend::set(&*kept, item.0, item.1, "dummy-kept").unwrap();
        let found = creds.resolve("anthropic", &lookup(true)).unwrap();
        assert_eq!(found.source, CredentialSource::Keychain);

        let creds = shut();
        creds.store("anthropic", "dummy-here").unwrap();
        let deleted = auth(&creds, dir.path(), &["anthropic", "--delete"], "");
        assert_eq!(deleted["exit"], EXIT_DONE);
        let said = deleted["text"].as_str().unwrap();
        assert!(
            said.contains("deleted. Couldn't check the agent's vault"),
            "{said}"
        );
        assert!(said.contains("fixture refusal"), "{said}");
        assert!(!deleted.to_string().contains("dummy-here"));
        assert!(creds.resolve("anthropic", &lookup(false)).is_err());
    }

    #[test]
    fn auth_check_reports_a_lookup_not_a_provider_verification() {
        let dir = tempfile::tempdir().unwrap();
        for present in [true, false] {
            let creds = keychain_only().with_provider_vault(Arc::new(move |_: &str| {
                Ok(present.then(|| COPILOT.to_string().into()))
            }));
            let args = [
                "auth",
                "--provider",
                "github-copilot",
                "--second",
                "--check",
            ];
            let Ok(parsed) = parse(&args.map(str::to_string)) else {
                panic!("auth check must parse")
            };
            let ExecResult::Outcome { outcome, text } =
                run_auth(&parsed, &creds, dir.path(), "ada", &mut Cursor::new([]))
            else {
                panic!("auth check must report its lookup")
            };
            let plain = render_outcome(&outcome, text.clone(), false);
            let result = render_outcome(&outcome, text, true);
            let answer: Value = serde_json::from_str(&result.stdout).unwrap();
            assert!(ax::validate_outcome(&answer).is_empty());
            assert_eq!(answer["data"]["configured"], present);
            assert_eq!(answer["data"]["provider_tested"], false);
            assert_eq!(answer["data"]["vault_configured"], true);
            assert_eq!(answer["data"]["source"], json!(present.then_some("vault")));
            for said in [
                plain.stdout.as_str(),
                answer["summary"].as_str().unwrap(),
                answer["postcondition"]["how"].as_str().unwrap(),
            ] {
                assert!(!said.contains("verified") && said.contains("provider not tested"));
                assert!(said.contains(if present { "vault" } else { "inconclusive" }));
            }
            assert_eq!(answer["postcondition"]["checked"], present);
            assert_eq!(
                answer["postcondition"]["holds"],
                json!(present.then_some(true))
            );
            assert!(!result.stdout.contains("gho_"));
            if present {
                let probe = answer["next"][0]["command"].as_str().unwrap();
                assert!(probe.contains("doctor --bundle") && probe.ends_with("--probe --json"));
            } else {
                let retry = answer["next"][0]["command"].as_str().unwrap();
                assert!(retry.contains("--provider github-copilot --second --check"));
                let store = answer["next"][1]["command"].as_str().unwrap();
                assert!(store.contains("--provider github-copilot --second --credential-stdin"));
            }
        }
    }

    #[cfg(target_os = "linux")]
    mod missing_default_keychain {
        use super::*;
        use ouro_core::ManualClock;
        use ouro_providers::{FakeResponse, FakeTransport, RecordingSleeper};
        use ouro_sandbox::{Capabilities, HostOs, Sandbox};
        use ouro_vault::stand_in::security::Security;

        const VALUE: &str = r#"{"token":"fixture-only","base_url":"https://fixture.invalid"}"#;

        fn offline_report(daemon: &Daemon, agent: &str, probe: bool) -> Value {
            let clock = Arc::new(ManualClock::new(1_000));
            let transport = Arc::new(FakeTransport::new());
            transport.route(
                "refused.invalid/models",
                FakeResponse::new(401, "fixture-only"),
            );
            transport.route(
                "/models",
                FakeResponse::json(
                    200,
                    &json!({"data":[{"id":"m1","supported_endpoints":["/chat/completions"]}]}),
                ),
            );
            transport.route(
                "/chat/completions",
                FakeResponse::sse(
                    "data: {\"choices\":[{\"delta\":{\"content\":\"OK\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n",
                ),
            );
            let data = doctor_report::report_with(
                None,
                daemon,
                agent,
                probe,
                doctor_report::ProviderChecks {
                    offers: |d: &Daemon| {
                        ouro_daemon::model_offer_diagnostics(
                            &ouro_core::ouro_cli::agent_word(d.bundle().root()),
                            &d.bundle().agent,
                            d.credentials(),
                            transport.clone(),
                            clock.clone(),
                        )
                    },
                    ask_models: |d: &Daemon| {
                        ouro_daemon::providers::probe_lane_models(
                            &d.bundle().agent,
                            &|_, _| true,
                            d.credentials(),
                            transport.clone(),
                            clock.clone(),
                            Arc::new(RecordingSleeper::advancing(clock.clone())),
                            &d.redactor(),
                        )
                    },
                    sign_ins: &ouro_providers::BuildContext {
                        transport: transport.clone(),
                        clock: clock.clone(),
                        sink: Arc::new(ouro_core::telemetry::NullSink),
                    },
                },
                &|_, _| Err(doctor_build::NoAnswer::NotNow("offline fixture".into())),
                &|_, _| {},
            );
            for request in transport.requests() {
                let expected = if request.url == "https://refused.invalid/models" {
                    "Bearer backup-only"
                } else {
                    "Bearer fixture-only"
                };
                assert!(request.header("authorization") == Some(expected));
            }
            data
        }

        fn check(args: &[&str], input: &str, verify: impl Fn(&str, Output)) {
            for mode in ["missing", "missing-file"] {
                Security::case(mode, |fake| {
                    let fake = Arc::new(fake);
                    let out = handler(args, input, fake.clone());
                    fake.assert_reaped(&["probe"]);
                    verify(mode, out);
                });
            }
        }

        fn handler(args: &[&str], input: &str, fake: Arc<Security>) -> Output {
            with_fixture(args, input, |daemon| {
                // Only the provider-vault reader runs *after* the local miss, exercising backfill.
                CredentialManager::new("fixture", daemon.redactor())
                    .with_keychain(fake)
                    .with_provider_vault(Arc::new(|name: &str| {
                        Ok((name == "github-copilot").then(|| Zeroizing::new(VALUE.into())))
                    }))
            })
        }

        fn with_fixture(
            args: &[&str],
            input: &str,
            credentials: impl FnOnce(&Daemon) -> CredentialManager,
        ) -> Output {
            let root = std::env::current_dir().unwrap().join("fixture.ouro");
            std::fs::create_dir(&root).unwrap();
            let lane = json!({"provider":"github-copilot","model":"m1"});
            let agent = json!({"name":"fixture","desk":false,"outward":lane,"inner":lane});
            std::fs::write(root.join("agent.json"), agent.to_string()).unwrap();
            let daemon = Daemon::open(&root)
                .unwrap()
                .with_clock(Arc::new(ManualClock::new(1_000)));
            let creds = credentials(&daemon);
            let sandbox = Sandbox::with_capabilities(Capabilities {
                os: HostOs::Linux,
                native: None,
                containers: Vec::new(),
            });
            let daemon = daemon
                .with_credentials(Arc::new(creds))
                .with_sandbox(Arc::new(sandbox));
            let words: Vec<String> = args
                .iter()
                .copied()
                .chain(["--bundle", root.to_str().unwrap()])
                .map(str::to_owned)
                .collect();
            let Ok(parsed) = parse(&words) else {
                panic!("the check must parse")
            };
            let mut stdin = Cursor::new(input.as_bytes());
            let Ok(ExecResult::Outcome { outcome, text }) =
                execute_for_bundle(&parsed, &mut stdin, None, daemon, &offline_report)
            else {
                panic!("expected a command outcome")
            };
            let output = render_outcome(&outcome, text, parsed.json);
            assert!(!output.stdout.contains("fixture-only"));
            assert!(!output.stderr.contains("fixture-only"));
            output
        }

        #[test]
        fn auth_check_reports_the_vault_copy_without_adding_it() {
            let args = ["auth", "--provider", "github-copilot", "--check", "--json"];
            check(&args, "", |_, out| {
                assert_eq!(out.exit, EXIT_DONE);
                let answer: Value = serde_json::from_str(&out.stdout).unwrap();
                assert_eq!(answer["data"]["configured"], true);
                assert_eq!(answer["data"]["source"], "vault");
            });
        }

        #[test]
        fn doctor_probe_finishes_both_lanes_without_adding_the_vault_copy() {
            check(&["doctor", "--probe", "--json"], "", |_, out| {
                assert!(matches!(out.exit, EXIT_DONE | EXIT_FINDINGS));
                let answer: Value = serde_json::from_str(&out.stdout).unwrap();
                let data = &answer["data"];
                assert_eq!(data["vault_provider_copies"], json!(["github-copilot"]));
                assert_eq!(
                    data["vault_provider_health"]["github-copilot"]["status"],
                    "verified"
                );
                let lanes = data["probe"]["lanes"].as_array().unwrap();
                assert_eq!(lanes.len(), 2);
                assert!(lanes.iter().all(|lane| lane["answered_ms"].is_number()));
            });
        }

        #[test]
        fn doctor_keeps_undated_primary_and_fallback_credentials() {
            Security::case("missing", |_| {
                let root = std::env::current_dir().unwrap().join("undated.ouro");
                std::fs::create_dir(&root).unwrap();
                let lane = json!({"provider": "openai", "model": "m1"});
                let agent = json!({
                    "name": "undated", "desk": false, "outward": lane, "inner": lane,
                    "providerFallback": {
                        "outward": [{"provider": "anthropic", "model": "m2"}],
                        "inner": [{"provider": "anthropic", "model": "m2"}]
                    }
                });
                std::fs::write(root.join("agent.json"), agent.to_string()).unwrap();
                let daemon = Daemon::open(&root)
                    .unwrap()
                    .with_clock(Arc::new(ManualClock::new(1_000)));
                let creds = CredentialManager::new("undated", daemon.redactor())
                    .with_keychain(Arc::new(ouro_daemon::MemoryKeychain::new()));
                let daemon = daemon.with_credentials(Arc::new(creds));
                let transport = Arc::new(FakeTransport::new());
                let ctx = ouro_providers::BuildContext {
                    transport: transport.clone(),
                    clock: daemon.clock(),
                    sink: Arc::new(ouro_core::telemetry::NullSink),
                };
                for probe in [false, true] {
                    let data = doctor_report::report_with(
                        None,
                        &daemon,
                        "undated",
                        probe,
                        doctor_report::ProviderChecks {
                            offers: |_: &Daemon| Vec::new(),
                            ask_models: |_: &Daemon| Vec::new(),
                            sign_ins: &ctx,
                        },
                        &|_, _| Err(doctor_build::NoAnswer::NotNow("offline fixture".into())),
                        &|_, _| (),
                    );
                    assert_eq!(
                        data["sign_ins_undated"],
                        json!([
                            {"credential": "anthropic", "none": false, "why": "the provider doesn't say"},
                            {"credential": "openai", "none": false, "why": "the provider doesn't say"}
                        ])
                    );
                    let lines = doctor_report::lines(&data);
                    let line = lines
                        .iter()
                        .find(|l| l.problem.as_deref() == Some("sign_ins_undated"))
                        .unwrap();
                    assert!(line.ok && line.unread);
                    assert!(line.says.contains("not known when these end"));
                    assert!(line.says.contains("anthropic") && line.says.contains("openai"));
                    eprintln!("{}", line.says);
                }
                assert!(transport.requests().is_empty());
            });
        }

        #[test]
        fn doctor_flags_a_refused_vault_copy_even_when_both_lanes_answer() {
            Security::case("missing", |_| {
                let out = with_fixture(&["doctor", "--probe", "--json"], "", |daemon| {
                    let creds = CredentialManager::new("fixture", daemon.redactor())
                        .with_keychain(Arc::new(ouro_daemon::MemoryKeychain::new()))
                        .with_provider_vault(Arc::new(|name: &str| {
                            Ok((name == "github-copilot").then(|| {
                                r#"{"githubToken":"backup-only","baseUrl":"https://refused.invalid"}"#
                                    .to_string().into()
                            }))
                        }))
                        .with_provider_vault_save(Arc::new(|_, _| panic!("must not replace a backup")));
                    creds.store("github-copilot", VALUE).unwrap();
                    creds.forget("github-copilot");
                    let lookup = auth(
                        &creds,
                        daemon.bundle().root(),
                        &["github-copilot", "--check"],
                        "",
                    );
                    assert_eq!(lookup["data"]["source"], "keychain");
                    assert_eq!(lookup["data"]["provider_tested"], false);
                    creds.forget("github-copilot");
                    creds
                });
                assert!(!out.stdout.contains("backup-only") && !out.stderr.contains("backup-only"));
                let answer: Value = serde_json::from_str(&out.stdout).unwrap();
                let data = &answer["data"];
                let lanes = data["probe"]["lanes"].as_array().unwrap();
                assert_eq!(lanes.len(), 2);
                assert!(lanes.iter().all(|lane| lane["answered_ms"].is_number()));
                let lines = data["lines"].as_array().unwrap();
                assert!(
                    lines
                        .iter()
                        .any(|l| l["area"] == "lanes" && l["ok"] == true)
                );
                let backups: Vec<_> = lines
                    .iter()
                    .filter(|l| {
                        l["area"] == "custody"
                            && l["says"].as_str().unwrap().contains("github-copilot")
                    })
                    .collect();
                assert_eq!(backups.len(), 1);
                assert_eq!(
                    backups[0]["ok"], false,
                    "a refused backup must not be green"
                );
                assert!(backups[0]["says"].as_str().unwrap().contains("refused"));
                assert!(
                    backups[0]["fix"]
                        .as_str()
                        .unwrap()
                        .contains("--provider github-copilot")
                );
                assert_eq!(out.exit, EXIT_FINDINGS);
                assert_eq!(data["ok"], false);
                assert!(answer["summary"].as_str().unwrap().contains("red"));
                assert_eq!(data["vault_provider_copies"], json!(["github-copilot"]));
                let backup = &data["vault_provider_health"]["github-copilot"];
                assert_eq!(backup["status"], "refused");
                assert_eq!(backup["token_differs"], true);
            });
        }

        fn refused_save(mode: &str, out: Output) {
            assert_eq!(out.exit, EXIT_ERROR);
            if mode == "missing-file" {
                assert!(out.stderr.contains("default keychain file is missing"));
                assert!(!out.stderr.contains("login keychain.db"));
            } else {
                assert!(out.stderr.contains("no default keychain"));
            }
            assert!(out.stderr.contains("Keychain Access"));
            assert!(!out.stderr.contains("run-turn"));
        }

        #[test]
        fn auth_save_explains_the_missing_default() {
            let args = ["auth", "--provider", "github-copilot", "--credential-stdin"];
            check(&args, VALUE, refused_save);
        }

        #[test]
        fn explicitly_restoring_a_local_copy_must_not_claim_it_was_saved() {
            let args = ["auth", "--provider", "github-copilot", "--from-vault"];
            check(&args, "", refused_save);
        }

        #[test]
        fn failed_preflight_is_not_a_successful_vault_only_restore() {
            let args = [
                "auth",
                "--provider",
                "github-copilot",
                "--from-vault",
                "--json",
            ];
            for mode in [
                "uninstalled",
                "non-executable",
                "refused",
                "stopped",
                "mixed",
                "malformed",
                "missing-file",
                "slow-probe",
                "write-refused",
            ] {
                Security::case(mode, |fake| {
                    let fake = Arc::new(fake);
                    let out = handler(&args, "", fake.clone());
                    let answer: Value = serde_json::from_str(&out.stdout).unwrap();
                    if mode == "write-refused" {
                        // An ordinary refusal *after* a valid probe retains #3478's behavior.
                        fake.assert_reaped(&["probe", "add"]);
                        assert_eq!(out.exit, EXIT_DONE);
                        assert_eq!(answer["data"]["source"], "vault");
                        return;
                    }
                    if matches!(mode, "uninstalled" | "non-executable") {
                        fake.assert_reaped(&[]);
                    } else {
                        fake.assert_reaped(&["probe"]);
                    }
                    assert_eq!(out.exit, EXIT_ERROR, "{mode}");
                    assert_ne!(answer["data"]["stored"], true);
                    assert_eq!(answer["error"]["code"], "credential_error");
                    assert!(!out.stdout.contains("no default keychain"));
                });
            }
        }
    }

    const COPILOT: &str = r#"{"token":"gho_synthetic_0123456789"}"#;

    #[test]
    fn auth_takes_the_vaults_copy_and_says_why_when_it_cannot() {
        let dir = tempfile::tempdir().unwrap();
        let take = ["github-copilot", "--from-vault"];
        let reads = |answer: Result<Option<&'static str>, String>| {
            keychain_only().with_provider_vault(Arc::new(move |_: &str| {
                Ok(answer.clone()?.map(|held| held.to_string().into()))
            }))
        };
        let creds = reads(Ok(Some(COPILOT)));
        let out = auth(&creds, dir.path(), &take, "");
        assert_eq!(out["data"]["from"], "vault");
        assert_eq!(out["data"]["daemon"], "not-running");
        assert!(creds.status("github-copilot", false).configured);

        let refused = |creds: &CredentialManager, args: &[&str]| {
            let out = auth(creds, dir.path(), args, "");
            assert!(!out.to_string().contains("gho_"), "{out}");
            format!("{} {}", out["error"]["problem"], out["error"]["fix"])
        };
        let empty = refused(&reads(Ok(None)), &take);
        assert!(
            empty.contains("ouro auth --agent ada --provider github-copilot"),
            "{empty}"
        );
        let locked = refused(&reads(Err("the vault is locked".into())), &take);
        assert!(locked.contains("the vault is locked"), "{locked}");
        let none = refused(&keychain_only(), &take);
        assert!(none.contains("no vault to read"), "{none}");
        let other = refused(&creds, &["unsupported", "--from-vault"]);
        assert!(other.contains("doesn't support"), "{other}");
        let both = refused(&creds, &["github-copilot", "--from-vault", "--delete"]);
        assert!(both.contains("--delete"), "{both}");
        assert!(creds.status("github-copilot", false).configured);
    }

    #[test]
    fn auth_adds_and_removes_a_second_copilot_sign_in() {
        let dir = tempfile::tempdir().unwrap();
        let vault = Arc::new(std::sync::Mutex::new(BTreeMap::new()));
        let locked = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (read, save) = (Arc::clone(&vault), Arc::clone(&vault));
        let shut = Arc::clone(&locked);
        let creds = keychain_only()
            .with_provider_vault(Arc::new(move |name: &str| {
                let vault: &BTreeMap<String, String> = &read.lock().unwrap();
                Ok(vault.get(name).map(|held| held.clone().into()))
            }))
            .with_provider_vault_save(Arc::new(move |name: &str, secret: Option<&str>| {
                if shut.load(std::sync::atomic::Ordering::SeqCst) {
                    return Err("the vault is locked".into());
                }
                let mut vault = save.lock().unwrap();
                match secret {
                    Some(secret) => vault.insert(name.to_string(), secret.to_string()),
                    None => vault.remove(name),
                };
                Ok(())
            }));
        let second = |args: &[&str], stdin: &str| {
            let args = [&["github-copilot"], args].concat();
            let out = auth(&creds, dir.path(), &args, stdin);
            assert!(!out.to_string().contains("0123456789"), "{out}");
            out
        };
        let holds = |name: &str| creds.status(name, false).configured;
        let store = ["--second", "--credential-stdin"];

        assert_eq!(second(&["--second"], "")["data"]["configured"], false);
        let none = second(&["--second", "--from-vault"], "");
        let fix = none["error"]["fix"].as_str().unwrap();
        assert!(fix.contains("--provider github-copilot --second"), "{fix}");

        second(&["--credential-stdin"], COPILOT);
        let same = second(&store, "gho_synthetic_0123456789");
        let fix = same["error"]["fix"].as_str().unwrap();
        assert!(fix.contains("another app or account"), "{same}");
        assert!(!holds(SECOND_COPILOT));

        let other = r#"{"token":"ghu_other_0123456789","integration_id":"some-app"}"#;
        let stored = second(&store, other);
        assert_eq!(stored["data"]["vault"], "saved", "{stored}");
        let next = stored["next"][0]["command"].as_str().unwrap();
        assert!(
            next.contains("--provider github-copilot --second --check"),
            "{next}"
        );
        assert_eq!(vault.lock().unwrap().len(), 2);
        assert_eq!(
            second(&["--second", "--from-vault"], "")["data"]["from"],
            "vault"
        );

        locked.store(true, std::sync::atomic::Ordering::SeqCst);
        let kept = second(&["--second", "--delete"], "");
        let problem = kept["error"]["problem"].as_str().unwrap();
        assert!(
            problem.contains("still stored") && problem.contains("locked"),
            "{problem}"
        );
        assert!(holds(SECOND_COPILOT));

        locked.store(false, std::sync::atomic::Ordering::SeqCst);
        assert_eq!(
            second(&["--second", "--delete"], "")["data"]["deleted"],
            true
        );
        assert!(!holds(SECOND_COPILOT) && holds("github-copilot"));
        assert_eq!(vault.lock().unwrap().len(), 1);

        let refused = auth(&creds, dir.path(), &["anthropic", "--second"], "");
        let problem = refused["error"]["problem"].as_str().unwrap();
        assert!(problem.contains("only github-copilot"), "{problem}");
    }

    /// Keeps what it is given, and can't be asked to remove it.
    struct WontDelete(ouro_daemon::MemoryKeychain);

    impl ouro_daemon::KeychainBackend for WontDelete {
        fn get(&self, service: &str, account: &str) -> Result<Option<String>, String> {
            self.0.get(service, account)
        }

        fn set(&self, service: &str, account: &str, secret: &str) -> Result<(), String> {
            self.0.set(service, account, secret)
        }

        fn delete(&self, _: &str, _: &str) -> Result<(), String> {
            Err("the keyring didn't answer".into())
        }

        fn backend_name(&self) -> &'static str {
            "wont-delete"
        }
    }

    #[test]
    fn a_second_sign_in_gone_from_the_vault_is_not_called_still_stored() {
        let dir = tempfile::tempdir().unwrap();
        let gone = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let removed = Arc::clone(&gone);
        let creds =
            CredentialManager::new("ada", Arc::new(ouro_core::redact::SecretRedactor::new()))
                .with_keychain(Arc::new(WontDelete(ouro_daemon::MemoryKeychain::new())))
                .with_provider_vault_save(Arc::new(move |_: &str, secret: Option<&str>| {
                    removed.store(secret.is_none(), std::sync::atomic::Ordering::SeqCst);
                    Ok(())
                }));
        let args = ["github-copilot", "--second", "--delete"];
        let out = auth(&creds, dir.path(), &args, "");
        let problem = out["error"]["problem"].as_str().unwrap();
        assert!(gone.load(std::sync::atomic::Ordering::SeqCst));
        assert!(
            problem.contains("`github-copilot --second` may still be on this machine")
                && problem.contains("the keyring didn't answer"),
            "{problem}"
        );

        let creds = keychain_only()
            .with_keychain(Arc::new(WontDelete(ouro_daemon::MemoryKeychain::new())))
            .with_provider_vault(Arc::new(|_: &str| Err("fixture refusal".into())));
        let out = auth(&creds, dir.path(), &["anthropic", "--delete"], "");
        let problem = out["error"]["problem"].as_str().unwrap();
        assert!(problem.contains("the keyring didn't answer"), "{problem}");
        assert!(
            problem.contains("Couldn't check the agent's vault"),
            "{problem}"
        );
    }

    #[test]
    fn auth_tells_the_running_daemon_and_says_when_it_must_restart() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("ada.ouro");
        std::fs::create_dir_all(&root).unwrap();
        let lane = json!({"provider": "synthetic", "model": "synthetic-1"});
        let agent = json!({"name": "ada", "outward": lane, "inner": lane});
        std::fs::write(root.join("agent.json"), agent.to_string()).unwrap();
        let creds = keychain_only();
        let store = ["github-copilot", "--credential-stdin"];
        let told = |args: &[&str]| {
            let out = auth(&creds, &root, args, COPILOT);
            assert!(out["error"].is_null(), "{out}");
            out
        };
        {
            let daemon = Arc::new(Daemon::open(&root).unwrap());
            let config = ControlConfig::default();
            let _server =
                ControlServer::start(daemon, Arc::new(SyntheticModel), None, config).unwrap();
            assert_eq!(told(&store)["data"]["daemon"], "reloaded");
            let removed = told(&["github-copilot", "--delete"]);
            assert_eq!(removed["data"]["daemon"], "reloaded");
        }
        assert_eq!(told(&store)["data"]["daemon"], "not-running");

        // A daemon from before it could be told.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        // Open until it's read: on macOS ureq panics when the other end has already closed.
        let (keep, _open) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let (mut client, _) = listener.accept().unwrap();
            let _ = client.read(&mut [0; 4096]);
            let _ = client.write_all(
                b"HTTP/1.1 404 Not Found\r\ncontent-length: 2\r\nconnection: close\r\n\r\n{}",
            );
            let _ = keep.send(client);
        });
        let descriptor =
            json!({"pid": 1, "addr": addr, "token": "t", "agent": "ada", "started_at_ms": 1});
        std::fs::create_dir_all(root.join("state")).unwrap();
        std::fs::write(root.join("state/daemon.json"), descriptor.to_string()).unwrap();
        let old = told(&store);
        assert_eq!(old["data"]["daemon"], "needs-restart", "{old}");
        let next = old["next"][0]["command"].as_str().unwrap_or_default();
        // No LaunchAgent runs this one, so `restart` could not.
        assert!(next.starts_with("ouro-v2 down --bundle "), "{old}");
        let then = old["next"][1]["command"].as_str().unwrap_or_default();
        assert!(then.starts_with("ouro-v2 up --bundle "), "{old}");
    }

    #[test]
    fn every_command_the_engine_suggests_exists() {
        fn sources(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
            for entry in std::fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    sources(&path, out);
                } else if path.extension().is_some_and(|ext| ext == "rs") {
                    out.push(path);
                }
            }
        }
        let crates = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
        let mut files = Vec::new();
        for entry in std::fs::read_dir(crates).unwrap() {
            let src = entry.unwrap().path().join("src");
            if src.is_dir() {
                sources(&src, &mut files);
            }
        }
        let mut found = 0;
        for file in files {
            let text = std::fs::read_to_string(&file).unwrap();
            for suggestion in text.split("`ouro-v2 ").skip(1) {
                let words: Vec<&str> = suggestion
                    .split('`')
                    .next()
                    .unwrap()
                    .split_whitespace()
                    .take(2)
                    .collect();
                // A flag of the program itself, or a name filled in at run time.
                if words
                    .first()
                    .is_none_or(|word| !word.starts_with(|c: char| c.is_ascii_lowercase()))
                {
                    continue;
                }
                found += 1;
                assert!(
                    lookup(&words).is_some(),
                    "{} suggests `ouro-v2 {}`, which doesn't exist",
                    file.display(),
                    words.join(" ")
                );
            }
        }
        assert!(found > 0, "no suggestions found, so this checks nothing");
    }

    #[test]
    fn update_follow_up_keeps_the_selected_repo_and_install_directory() {
        for dir in ["/opt/shared bin", r"C:\Program Files\Ouro"] {
            let shown = memory_cli::shell_word(dir);
            let args = [
                "update",
                "--repo",
                "owner/repo",
                "--install-dir",
                dir,
                "--check",
            ]
            .map(str::to_owned);
            let Ok(p) = parse(&args) else {
                panic!("valid update options")
            };
            assert_eq!(
                suggested_install(&p, updater::NOT_INSTALLED, "v2-alpha.20"),
                format!("ouro-v2 update --repo owner/repo --install-dir {shown}")
            );
            assert_eq!(
                update_command(&p, Some("v2-alpha.20")),
                format!(
                    "ouro-v2 update --version v2-alpha.20 --repo owner/repo --install-dir {shown}"
                )
            );
        }
    }

    #[test]
    fn read_bounded_stdin_accepts_valid_and_rejects_oversized_or_non_utf8() {
        let mut ok = Cursor::new(b"test-token\n".to_vec());
        assert_eq!(
            read_bounded_stdin(&mut ok).unwrap().as_str(),
            "test-token\n"
        );

        let exact = vec![b'a'; MAX_CREDENTIAL_STDIN_BYTES];
        let mut at_limit = Cursor::new(exact);
        assert_eq!(
            read_bounded_stdin(&mut at_limit).unwrap().len(),
            MAX_CREDENTIAL_STDIN_BYTES
        );

        let too_big = vec![b'a'; MAX_CREDENTIAL_STDIN_BYTES + 1];
        let mut over_limit = Cursor::new(too_big);
        let err = read_bounded_stdin(&mut over_limit).unwrap_err();
        assert!(err.contains("exceeds maximum size"), "{err}");

        let mut bad_utf8 = Cursor::new(vec![0xff, 0xfe]);
        let err = read_bounded_stdin(&mut bad_utf8).unwrap_err();
        assert!(err.contains("UTF-8"), "{err}");
    }

    #[test]
    fn build_background_up_args_forwards_credential_stdin_flag_without_secret() {
        let args: Vec<String> = [
            "up",
            "--bundle",
            "/tmp/a.ouro",
            "--lane",
            "inner",
            "--credential-stdin",
        ]
        .iter()
        .map(|s| (*s).to_string())
        .collect();
        let Ok(parsed) = parse(&args) else {
            panic!("expected valid up args");
        };
        let bg = build_background_up_args(&parsed, Path::new("/tmp/a.ouro"), LaneName::Inner, true);
        assert!(bg.contains(&"--foreground".to_string()));
        assert!(bg.contains(&"--credential-stdin".to_string()));
        assert!(!bg.iter().any(|a| a.contains("secret")));

        let bg_no_fwd =
            build_background_up_args(&parsed, Path::new("/tmp/a.ouro"), LaneName::Inner, false);
        assert!(!bg_no_fwd.contains(&"--credential-stdin".to_string()));
    }

    #[test]
    fn windows_quote_args_handles_spaces_quotes_and_trailing_backslashes() {
        let args: Vec<String> = [
            "up",
            "--bundle",
            r"C:\Program Files\Ouro Agent\me.ouro",
            r#"a"b"#,
            r"trail\",
        ]
        .iter()
        .map(|s| (*s).to_string())
        .collect();
        let q = windows_quote_args(&args);
        assert_eq!(
            q,
            r#"up --bundle "C:\Program Files\Ouro Agent\me.ouro" "a\"b" trail\"#
        );
    }

    #[test]
    fn a_turn_that_ended_early_fails_and_says_why() {
        for (status, text, says) in [
            ("cancelled", "", "the turn was stopped before it finished"),
            (
                "abandoned",
                "gave up after 3 attempts",
                "the turn was given up: gave up after 3 attempts",
            ),
        ] {
            let ended = json!({"status": status, "text": text});
            let out = turn_outcome("run-turn", Path::new("/a.ouro"), "desk", &ended);
            assert_eq!(out.error.as_ref().unwrap().problem, says);
            assert!(turn_text(&out, &ended).contains(says));
        }
    }

    #[test]
    fn a_decision_says_whether_the_call_ran() {
        for (ran, says) in [
            (json!(true), "completed (the call ran): hi"),
            (json!(false), "completed (the call didn't run): hi"),
            (
                json!(null),
                "completed (the call was started, but it isn't known whether it took effect): hi",
            ),
        ] {
            let done = json!({"status": "completed", "text": "hi", "call_ran": ran});
            let out = turn_outcome("approvals", Path::new("/a.ouro"), "desk", &done);
            assert_eq!(turn_text(&out, &done), says);
        }
    }

    #[test]
    fn a_turns_follow_up_commands_name_its_bundle_so_they_reach_the_same_agent() {
        let root = Path::new("/agents/aria.ouro");
        let done = turn_outcome(
            "run-turn",
            root,
            "orca-worker",
            &json!({"status": "completed", "text": "hi"}),
        );
        assert_eq!(
            done.next[0].command,
            "ouro-v2 run-turn --bundle /agents/aria.ouro --session orca-worker --message <next> --json"
        );

        let paused = turn_outcome(
            "run-turn",
            root,
            "orca-worker",
            &json!({
                "status": "paused",
                "text": "",
                "approval": {"checkpoint_id": "cp1", "digest": "d1", "tool": "shell"},
            }),
        );
        let resume = "ouro-v2 approvals --bundle /agents/aria.ouro --session orca-worker --checkpoint cp1 --digest d1 --json";
        assert_eq!(paused.next[0].command, resume);
        assert_eq!(paused.human.unwrap().resume.command, resume);
    }
}

#[cfg(test)]
mod approvals_text_tests {
    use super::*;

    #[test]
    fn each_pending_approval_is_listed_in_full() {
        let long = "x".repeat(5000);
        let data = json!({"approvals": [{"checkpoint_id": "c1", "digest": "d1",
            "summary": format!("Session `s` requested `shell` ({long})")}]});
        assert_eq!(
            approvals_text(&data),
            format!(
                "1 pending approval(s)\n\nc1\n  Session `s` requested `shell` ({long})\n  digest: d1"
            )
        );
        assert_eq!(approvals_text(&json!({})), "0 pending approval(s)");
    }
}

#[cfg(test)]
mod follow_up_tests {
    use super::{name_agent_in_command, name_agent_in_commands};

    #[test]
    fn a_follow_up_names_the_agent_once_and_only_where_it_means_something() {
        let named = |text: &str| name_agent_in_commands(text, "--bundle /a.ouro");
        for (text, wanted) in [
            (
                "ouro-v2 senses --resume mail --json",
                "ouro-v2 senses --bundle /a.ouro --resume mail --json",
            ),
            (
                "run `ouro-v2 doctor --fix`, then `ouro-v2 bundle inspect`",
                "run `ouro-v2 doctor --bundle /a.ouro --fix`, then `ouro-v2 bundle inspect --bundle /a.ouro`",
            ),
        ] {
            assert_eq!(named(text), wanted);
        }
        for kept in [
            "ouro-v2 up --bundle /b.ouro --json",
            "ouro-v2 doctor --agent b",
            "ouro-v2 update --check",
            "start it with `ouro-v2 up` there",
            "ouro-v2 upwards",
            "the `ouro-v2` program",
        ] {
            assert_eq!(named(kept), kept);
        }
    }

    #[test]
    fn a_command_that_does_not_parse_still_names_the_agent_to_try_again_with() {
        let args =
            |given: &[&str]| -> Vec<String> { given.iter().map(|a| a.to_string()).collect() };
        let root = std::path::absolute("/x/a.ouro").unwrap();
        let root = crate::memory_cli::shell_word(&root.display().to_string());
        for given in [
            &["backup", "verify", "--bundle", "/x/a.ouro"][..],
            &["backup", "verify", "--bundle=/x/a.ouro"],
        ] {
            let said = super::run(&args(given), &mut std::io::empty()).stderr;
            assert!(
                said.contains(&format!("`ouro-v2 backup list --bundle {root}`"))
                    && said.contains(&format!("`ouro-v2 backup verify --bundle {root} <path>`")),
                "{said}"
            );
        }
        let said = super::run(
            &args(&["backup", "restore", "--agent", "a"]),
            &mut std::io::empty(),
        );
        assert!(
            said.stderr.contains("`ouro-v2 backup --agent a --keep"),
            "{}",
            said.stderr
        );
    }

    #[test]
    fn a_follow_up_keeps_the_words_it_searches_for() {
        let named = |text: &str| name_agent_in_command(text, "--agent a");
        for words in [
            "'why `ouro-v2 status` failed'",
            "'what --agent does'",
            r"'it'\''s --bundle'",
            r#""it's --bundle""#,
        ] {
            assert_eq!(
                named(&format!("ouro-v2 memory search {words} --json")),
                format!("ouro-v2 memory search --agent a {words} --json")
            );
        }
    }
}
