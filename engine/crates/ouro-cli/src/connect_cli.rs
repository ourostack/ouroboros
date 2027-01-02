//! `ouro-v2 connect` and `account ensure`: what an agent is connected to, and the questions that
//! connect it to more.
//!
//! Everything it does, another command does: `models --test`, `auth`, `senses` and `doctor` say how
//! things are, and `auth` and `senses --connect` test what is given and save it. This chooses
//! between them, asks the person for what each needs, and adds the one test they lack: a search key
//! is tried before it is saved.

use crate::ax::{OutcomeBuilder, Postcondition, TOOL_NAME, next_step};
use crate::backup_cli::reply;
use crate::person::{AtTerminal, Left, Person};
use crate::printing::say_err;
use crate::{ExecResult, Parsed, Usage, arg, execute, failure, flag, has, parse, shortest_name};
use ouro_daemon::heart::launchd;
use ouro_daemon::providers::OURO_PROVIDERS;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::io::Read;
use std::path::Path;
use std::time::Duration;
use zeroize::Zeroizing;

const GUIDE: &str = "docs/migrations/v1-to-v2-cutover.md in ourostack/ouroboros";

/// What an agent can be connected to, in the menu's order: its name in the command, what people
/// call it, and the other words that mean it.
const CONNECTIONS: [(&str, &str, &[&str]); 8] = [
    ("providers", "Providers", &["provider", "auth"]),
    ("search", "Web search", &["web-search"]),
    ("imessage", "iMessage", &["bluebubbles", "messages"]),
    ("teams", "Teams", &["msteams", "microsoft-teams"]),
    ("mail", "Mail", &["email", "mailroom"]),
    ("telegram", "Telegram", &[]),
    ("voice", "Voice", &["audio", "speech"]),
    (
        "a2a",
        "Other agents (A2A)",
        &["agent2agent", "agent-to-agent"],
    ),
];

/// What v1 connected and an agent on ouro-v2 has no use for, and what it has instead.
const NOT_HERE: [(&[&str], &str); 3] = [
    (
        &["perplexity", "perplexity-search"],
        "an agent on ouro-v2 searches with a Tavily or Brave Search key instead of Perplexity",
    ),
    (
        &["embeddings", "embedding", "memory", "note-search", "notes"],
        "an agent on ouro-v2 finds its notes without an embeddings key, so there is nothing to connect",
    ),
    (
        &["workbench", "ouro-workbench", "terminal-workbench"],
        "Ouro Workbench doesn't connect to an agent on ouro-v2",
    ),
];

/// A channel `senses --connect` sets up.
struct Channel {
    /// The flags it takes here, besides the agent.
    takes: &'static [&'static str],
    /// The menu's words for it while it is off.
    off: &'static str,
    /// What another run is for once it works, and what that run needs.
    change: (&'static str, &'static str),
}

fn channel(what: &str) -> Option<Channel> {
    Some(match what {
        "imessage" => Channel {
            takes: &["api-key-file", "server-url", "port"],
            off: "Off. It needs BlueBubbles (bluebubbles.app), which passes on this Mac's Messages.",
            change: ("When BlueBubbles' password changes", KEY_FILE),
        },
        "teams" => Channel {
            takes: &["api-key-file", "app-id", "tenant", "public-url", "port"],
            off: "Off. It needs a bot of its own in Azure (portal.azure.com, Azure Bot).",
            change: ("To give it a new client secret", KEY_FILE),
        },
        "mail" => Channel {
            takes: &[
                "api-key-file",
                "server-url",
                "may-write",
                "port",
                "rotate-missing-mail-keys",
            ],
            off: "Off. It gives the agent an address of its own, and needs the mail service's token.",
            change: (
                "To change who it may write to",
                "--may-write <address or domain>, once for each, or `nobody`",
            ),
        },
        "voice" => Channel {
            takes: &[
                "api-key-file",
                "account-sid",
                "public-url",
                "number",
                "voice",
                "speech-model",
                "realtime-model",
                "port",
            ],
            off: "Off. It lets people phone the agent, and needs a Twilio number and an OpenAI key.",
            change: ("To give it a new Twilio auth token or OpenAI key", KEY_FILE),
        },
        "telegram" => Channel {
            takes: &["api-key-file"],
            off: "Off. It needs a bot of its own, which @BotFather in Telegram makes.",
            change: ("To give it another bot", KEY_FILE),
        },
        "a2a" => Channel {
            takes: &["host", "port", "public-url"],
            off: "Off. It lets other agents write to this one.",
            change: (
                "For agents on other machines, or when that address changes",
                "--public-url <https address that leads here>",
            ),
        },
        _ => return None,
    })
}

const KEY_FILE: &str = "--api-key-file <path, or /dev/stdin>";

/// Why it stopped: its code, what is wrong and what to do.
struct Stop(&'static str, String, String);

impl From<Left> for Stop {
    fn from(Left(why): Left) -> Self {
        Self(
            "nothing_typed",
            format!("{why}, so nothing was changed"),
            "run it again when you have what it asks for".into(),
        )
    }
}

/// A stop is an answer too, and a [`Usage`] of a command this runs is passed on as it is.
enum End {
    Stop(Stop),
    Usage(Usage),
}

impl From<Stop> for End {
    fn from(stop: Stop) -> Self {
        Self::Stop(stop)
    }
}

impl From<Left> for End {
    fn from(left: Left) -> Self {
        Self::Stop(left.into())
    }
}

impl From<Usage> for End {
    fn from(usage: Usage) -> Self {
        Self::Usage(usage)
    }
}

type Answer = (Box<OutcomeBuilder>, String);

/// What this does through the rest of ouro-v2, the network and this computer.
struct Hands<'a> {
    person: &'a dyn Person,
    /// Runs another command on this agent, with what goes to its standard input.
    run: &'a dyn Fn(&[&str], &str) -> Result<Answer, Usage>,
    /// Sends one search with a key: how the service answered, or why it couldn't be reached.
    search: &'a dyn Fn(&Service, &str) -> Result<u16, String>,
    /// Whether this computer has the job that listens for a channel.
    has_job: &'a dyn Fn(&str) -> bool,
    /// Whether ouro-v2 sets channels up here.
    sets_up: bool,
}

pub(crate) fn run(p: &Parsed, root: &Path, stdin: &mut dyn Read) -> Result<ExecResult, Usage> {
    let bundle = root.display().to_string();
    let run = |words: &[&str], given: &str| {
        let line = words.iter().copied().chain(["--bundle", &bundle]);
        let line: Vec<String> = line.map(str::to_string).collect();
        let line = parse(&line).map_err(|(why, _)| why)?;
        Ok(match execute(&line, &mut given.as_bytes(), None)? {
            ExecResult::Outcome { outcome, text } | ExecResult::Exact { outcome, text } => {
                (outcome, text)
            }
            _ => (Box::new(OutcomeBuilder::done("connect", "")), String::new()),
        })
    };
    let has_job = |id: &str| {
        let jobs = launchd::defined_senses(&launchd::system, &launchd::agents_dir(), root);
        jobs.iter().any(|(sense, _)| sense == id)
    };
    let hands = Hands {
        person: &AtTerminal { watched: !p.json },
        run: &run,
        search: &try_search_key,
        has_job: &has_job,
        sets_up: cfg!(target_os = "macos"),
    };
    connect(p, root, stdin, &hands)
}

fn connect(
    p: &Parsed,
    root: &Path,
    stdin: &mut dyn Read,
    hands: &Hands,
) -> Result<ExecResult, Usage> {
    let what = match (p.command.as_str(), arg(p, "what")) {
        ("account ensure", _) => Some("mail"),
        (_, None) => None,
        (_, Some(word)) => Some(named(word).ok_or_else(|| unknown(word))?),
    };
    takes(p, what)?;
    let mut here = Here {
        p,
        root,
        name: root
            .file_stem()
            .unwrap_or_default()
            .to_string_lossy()
            .into(),
        who: shortest_name(root),
        key_file: Ok(None),
        hands,
    };
    if let (Some(path), Some(_)) = (flag(p, "api-key-file"), what) {
        here.key_file = read_key(path, stdin).map(Some);
    }
    let end = match what {
        Some(what) => here.to(what),
        None => here.menu(),
    };
    match end {
        Ok((mut outcome, text)) => {
            outcome.action = "connect".into();
            if let Some(error) = &mut outcome.error {
                error.thing = "connect".into();
            }
            Ok(reply(*outcome, text))
        }
        Err(End::Usage(usage)) => Err(usage),
        Err(End::Stop(Stop(code, problem, fix))) => {
            let mut out = failure("connect", code, problem, fix);
            if let (true, Some(error)) = (code == "connect_needs_a_person", out.error.as_mut()) {
                error.actor = Some("human-required".into());
            }
            Ok(reply(out, String::new()))
        }
    }
}

fn named(word: &str) -> Option<&'static str> {
    let word = word.trim().to_lowercase();
    let is = |(name, _, others): &&(&'static str, _, &[&str])| {
        *name == word || others.contains(&word.as_str())
    };
    CONNECTIONS.iter().find(is).map(|(name, ..)| *name)
}

fn unknown(word: &str) -> Usage {
    let names: Vec<String> = CONNECTIONS.iter().map(|c| c.0.to_string()).collect();
    let instead = NOT_HERE.iter().find(|(words, _)| words.contains(&word));
    Usage {
        thing: format!("connect {word}"),
        problem: instead.map_or_else(
            || format!("there is no connection called `{word}`"),
            |(_, why)| (*why).to_string(),
        ),
        fix: format!("use one of {}", names.join(", ")),
        valid: names,
    }
}

/// Refuses a flag the connection doesn't take, which would otherwise be dropped unsaid.
fn takes(p: &Parsed, what: Option<&str>) -> Result<(), Usage> {
    let takes: &[&str] = match what {
        Some("search") => &["api-key-file"],
        Some(what) => channel(what).map_or(&[], |channel| channel.takes),
        None => &[],
    };
    let about_agent = ["bundle", "agent"];
    let extra = p.flags.keys().map(String::as_str);
    let extra = extra.filter(|f| !about_agent.contains(f) && !takes.contains(f));
    let Some(extra) = extra.min() else {
        return Ok(());
    };
    let with: Vec<&str> = CONNECTIONS
        .iter()
        .map(|c| c.0)
        .filter(|name| match *name {
            "search" => extra == "api-key-file",
            name => channel(name).is_some_and(|c| c.takes.contains(&extra)),
        })
        .collect();
    Err(Usage {
        thing: format!("--{extra}"),
        problem: format!(
            "`{TOOL_NAME} connect{}` does not take it",
            what.map(|what| format!(" {what}")).unwrap_or_default()
        ),
        fix: format!("it goes with `{TOOL_NAME} connect {}`", with.join("` or `")),
        valid: takes.iter().map(|flag| format!("--{flag}")).collect(),
    })
}

/// The key in the file at `path`. Standard input is this process's own, so it also works where
/// there is no such file.
fn read_key(path: &str, stdin: &mut dyn Read) -> Result<Zeroizing<String>, String> {
    let key = if path == "/dev/stdin" {
        crate::read_bounded_stdin(stdin)?
    } else {
        let text = std::fs::read_to_string(path)
            .map_err(|e| format!("the key file {path} can't be read: {e}"))?;
        Zeroizing::new(text)
    };
    match key.trim() {
        "" => Err(format!("there is no key in {path}")),
        key => Ok(Zeroizing::new(key.to_string())),
    }
}

/// How a connection is.
#[derive(Debug, Clone, Default, PartialEq)]
struct Row {
    state: State,
    says: String,
    /// The command that gets it further.
    run: Option<String>,
    /// The other machine that has it.
    elsewhere: Option<String>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum State {
    Works,
    #[default]
    Off,
    /// On, and ouro-v2 has yet to set it up on this computer.
    NotHere,
    Broken,
    Unread,
}

impl State {
    fn mark(self) -> &'static str {
        match self {
            Self::Works => "works",
            Self::Off | Self::NotHere => "not set up",
            Self::Broken => "needs attention",
            Self::Unread => "not checked",
        }
    }
}

struct Here<'a> {
    p: &'a Parsed,
    root: &'a Path,
    name: String,
    /// How a command names the agent.
    who: String,
    /// What `--api-key-file` holds, when it is given.
    key_file: Result<Option<Zeroizing<String>>, String>,
    hands: &'a Hands<'a>,
}

impl Here<'_> {
    fn command(&self, what: &str) -> String {
        format!("{TOOL_NAME} connect {what} {}", self.who)
    }

    fn ask_v2(&self, words: &[&str]) -> Result<(Value, String), Usage> {
        let (outcome, _) = (self.hands.run)(words, "")?;
        let problem = outcome.error.as_ref().map(|e| e.problem.clone());
        let data = outcome.data.unwrap_or_default();
        Ok((data, problem.unwrap_or_default()))
    }

    /// A secret from the file given, or from the person; `why` says what it is to a program.
    fn secret(&self, question: &str, what: &str, why: &str) -> Result<Zeroizing<String>, Stop> {
        let given = self.given()?;
        if let Some(key) = given {
            return Ok(key);
        }
        if !self.hands.person.is_there() {
            return Err(self.nobody(what, why));
        }
        let typed = self.hands.person.secret(question)?;
        if typed.is_empty() {
            return Err(Left("nothing was typed".into()).into());
        }
        Ok(typed)
    }

    fn given(&self) -> Result<Option<Zeroizing<String>>, Stop> {
        self.key_file.clone().map_err(|why| {
            let fix =
                "give `--api-key-file` a file with the key in it, or /dev/stdin and pipe it in";
            Stop(
                "credential_error",
                format!("{why}; nothing was changed"),
                fix.into(),
            )
        })
    }

    fn nobody(&self, what: &str, why: &str) -> Stop {
        Stop(
            "connect_needs_a_person",
            format!("{why}, and there is no terminal to type it in; nothing was changed"),
            format!("run `{}{what} {KEY_FILE}`", self.command("")),
        )
    }

    fn to(&self, what: &str) -> Result<Answer, End> {
        match what {
            "providers" => self.provider(),
            "search" => self.search(),
            what => self.channel(what),
        }
    }

    // ---- Providers and search ----------------------------------------------------------------

    fn provider(&self) -> Result<Answer, End> {
        let store = |provider: &str| {
            format!(
                "{TOOL_NAME} auth {} --provider {provider} --credential-stdin",
                self.who
            )
        };
        if !self.hands.person.is_there() {
            let fix = OURO_PROVIDERS.map(|provider| format!("`{}`", store(provider)));
            return Err(Stop(
                "connect_needs_a_person",
                "which provider is a person's choice, and there is no terminal to ask in; nothing was changed".into(),
                format!("pipe the credential to one of {}", fix.join(", ")),
            )
            .into());
        }
        let list = OURO_PROVIDERS.map(|provider| format!("  - {provider}\n"));
        let question = format!(
            "Which provider should {} use credentials for?\n{}\nProvider: ",
            self.name,
            list.concat()
        );
        let provider = self.hands.person.answer(&question)?.to_lowercase();
        if !OURO_PROVIDERS.contains(&provider.as_str()) {
            return Err(Stop(
                "nothing_typed",
                format!("there is no provider called `{provider}`; nothing was changed"),
                format!("run it again and type one of {}", OURO_PROVIDERS.join(", ")),
            )
            .into());
        }
        let question = match provider.as_str() {
            "anthropic" => "Anthropic API key, from console.anthropic.com: ",
            "openai-codex" => "OpenAI API key, from platform.openai.com: ",
            "minimax" => "MiniMax API key: ",
            _ => {
                "GitHub token of an account with Copilot (`gh auth token` prints one on a computer signed in with `gh auth login`): "
            }
        };
        let key = self.hands.person.secret(question)?;
        if key.is_empty() {
            return Err(Left("nothing was typed".into()).into());
        }
        if provider == "anthropic" && key.starts_with("sk-ant-oat") {
            return Err(Stop(
                "key_refused",
                "that is a Claude sign-in token, which works only for agents on v1; nothing was saved".into(),
                "make an API key at console.anthropic.com, then run this again".into(),
            )
            .into());
        }
        let (mut outcome, mut text) = (self.hands.run)(
            &["auth", "--provider", &provider, "--credential-stdin"],
            &key,
        )?;
        if outcome.error.is_none() {
            let test = format!("{TOOL_NAME} models --test {}", self.who);
            text += &format!(". To see whether its models answer: {test}");
            outcome.next = vec![next_step(test, "see whether its models answer")];
        }
        Ok((outcome, text))
    }

    /// The credentials a web search can use, in the order it tries them.
    fn searches_with(&self) -> Result<Vec<&'static str>, Usage> {
        let mut found = Vec::new();
        for (provider, label) in [
            ("github-copilot", "its GitHub Copilot sign-in"),
            ("brave-search", "a Brave Search key"),
            ("tavily", "a Tavily key"),
        ] {
            let (data, _) = self.ask_v2(&["auth", "--provider", provider, "--check"])?;
            if data["configured"] == true {
                found.push(label);
            }
        }
        Ok(found)
    }

    fn search(&self) -> Result<Answer, End> {
        let name = &self.name;
        let question = format!(
            "Tavily key (tavily.com) or Brave Search key (brave.com/search/api) for {name}: "
        );
        let key = self.secret(
            &question,
            "search",
            &format!("{name} searches the web with a Tavily or Brave Search key"),
        )?;
        let refused = |problem: String, fix: &str| {
            End::from(Stop(
                "key_refused",
                format!("{problem} Nothing was saved"),
                fix.into(),
            ))
        };
        let others = [
            (
                &["pplx-"][..],
                "a Perplexity key, which only agents on v1 use",
            ),
            (&["sk-"], "a model provider's key"),
            (
                &["ghp_", "gho_", "ghu_", "ghs_", "ghr_", "github_pat_"],
                "a GitHub token",
            ),
        ];
        let is = |starts: &&(&[&str], _)| starts.0.iter().any(|start| key.starts_with(start));
        if let Some((_, other)) = others.iter().find(is) {
            return Err(refused(
                format!("that looks like {other}, so it was not sent to a search service."),
                "give it a Tavily key, which starts with tvly-, or a Brave Search key",
            ));
        }
        if !key.bytes().all(|byte| byte.is_ascii_graphic()) {
            return Err(refused(
                "that isn't one key: it has a space, a line break or a character no key has."
                    .into(),
                "copy only the key, then run this again",
            ));
        }
        let service = if key.starts_with("tvly-") {
            &TAVILY
        } else {
            &BRAVE
        };
        let Service { name: whose, .. } = service;
        let (tested, how) = match (self.hands.search)(service, &key) {
            Ok(200..=299) => (
                true,
                format!("{whose} answered a test search with this key."),
            ),
            Ok(status) if service.refuses.contains(&status) => {
                return Err(refused(
                    format!("{whose} turned this key down (HTTP {status})."),
                    "copy it again from the service's own site, then run this again",
                ));
            }
            Ok(status) => (
                false,
                format!(
                    "{whose} answered HTTP {status}, which doesn't say whether the key is good, so it is saved without a test."
                ),
            ),
            Err(why) => (
                false,
                format!("{whose} couldn't be reached ({why}), so the key is saved without a test."),
            ),
        };
        let (mut outcome, text) = (self.hands.run)(
            &["auth", "--provider", service.provider, "--credential-stdin"],
            &key,
        )?;
        if outcome.error.is_some() {
            return Ok((outcome, text));
        }
        let all = self.searches_with()?;
        let mut text = format!("{how} {name} uses it from its next search.");
        if all.len() > 1 {
            text += &format!(
                " It searches with {}, each when the one before fails.",
                all.join(", then ")
            );
        }
        outcome.summary = text.clone();
        outcome.postcondition = Postcondition {
            checked: tested,
            holds: tested.then_some(true),
            how: "sent the service one search with the key before saving it".into(),
        };
        if let Some(data) = outcome.data.as_mut() {
            data["tested"] = json!(tested);
        }
        Ok((outcome, text))
    }

    // ---- How things are ----------------------------------------------------------------------

    fn providers_row(&self) -> Result<Row, Usage> {
        let (data, problem) = self.ask_v2(&["models", "--test"])?;
        let lanes = data["lanes"].as_array().into_iter().flatten();
        let lanes: Vec<&Value> = lanes.filter(|lane| lane["fallback"] != true).collect();
        let model = |lane: &Value| {
            let word = |key: &str| lane[key].as_str().unwrap_or_default().to_string();
            format!("{}: {} / {}", word("lane"), word("provider"), word("model"))
        };
        let needs = |says: String, run: String| {
            Ok(Row {
                state: State::Broken,
                says,
                run: Some(run),
                elsewhere: None,
            })
        };
        let test = format!("{TOOL_NAME} models --test {}", self.who);
        if lanes.is_empty() {
            let why = match problem.as_str() {
                "" => "no lane has a model",
                why => why,
            };
            return needs(format!("Not tested: {}.", short(why)), test);
        }
        if let Some(failing) = lanes.iter().find(|lane| lane["answered_ms"].is_null()) {
            let error = failing["error"].as_str().unwrap_or("it gave no reason");
            let provider = &failing["provider"];
            let listing = data["providers"].as_array().into_iter().flatten();
            // One that lists its models took the credential, so another wouldn't help. A busy one
            // may turn the listing away too.
            let refused = failing["busy"] != true
                && listing
                    .into_iter()
                    .any(|one| one["provider"] == *provider && !one["error"].is_null());
            let says = format!("{} didn't answer: {}", model(failing), short(error));
            return needs(
                says,
                match refused {
                    true => self.command("providers"),
                    false => test,
                },
            );
        }
        if let Some(unset) = data["unset"][0].as_str() {
            return needs(format!("The {unset} lane has no model."), test);
        }
        let all: Vec<String> = lanes.into_iter().map(model).collect();
        Ok(Row {
            state: State::Works,
            says: format!("{} answered just now.", all.join("; ")),
            ..Row::default()
        })
    }

    fn search_row(&self) -> Result<Row, Usage> {
        let with = self.searches_with()?;
        Ok(match with.is_empty() {
            true => Row {
                says: "Finds encyclopedia articles only. A Tavily or Brave Search key adds the whole web.".into(),
                run: Some(self.command("search")),
                ..Row::default()
            },
            false => Row {
                state: State::Works,
                says: format!("Searches with {}. Not tested just now.", with.join(", then ")),
                ..Row::default()
            },
        })
    }

    /// What ouro-v2 says of its channels. The one in `proving` also tries the service it stands for.
    fn senses(&self, proving: Option<&str>) -> Result<Senses, Usage> {
        let (senses, problem) = self.ask_v2(&["senses"])?;
        let on: Vec<String> = senses["senses"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|sense| sense["enabled"] == true)
            .filter_map(|sense| sense["id"].as_str().map(str::to_string))
            .collect();
        let (doctor, why) = match proving.filter(|id| on.iter().any(|on| on == id)) {
            Some(id) => self.ask_v2(&["doctor", "--sense", id])?,
            None => self.ask_v2(&["doctor"])?,
        };
        let unread = match (senses["senses"].is_array(), doctor["senses"].is_array()) {
            (false, _) => Some(problem),
            (_, false) => Some(why),
            _ => None,
        };
        Ok(Senses { on, doctor, unread })
    }

    fn row(&self, what: &str, senses: &Senses) -> Row {
        let doctor = format!("{TOOL_NAME} doctor {}", self.who);
        if let Some(why) = &senses.unread {
            return Row {
                state: State::Unread,
                says: format!("Couldn't be checked: {}", short(why)),
                run: Some(doctor),
                elsewhere: None,
            };
        }
        if !senses.on.iter().any(|on| on == what) {
            let off = channel(what).map(|channel| channel.off);
            return Row {
                says: off.unwrap_or("Off.").into(),
                run: Some(self.command(what)),
                ..Row::default()
            };
        }
        let broken = |says: String, run: String| Row {
            state: State::Broken,
            says,
            run: Some(run),
            elsewhere: None,
        };
        let Some(found) = senses.of(what) else {
            return broken("On, and doctor says nothing about it.".into(), doctor);
        };
        let says = sentence(found["says"].as_str().unwrap_or("it says nothing"));
        let elsewhere = found["runs_on"].as_str().map(str::to_string);
        if found["ok"] == true {
            if let Some(machine) = elsewhere {
                return Row {
                    state: State::Works,
                    says: format!("Runs on {machine}, so leave it off here."),
                    run: None,
                    elsewhere: Some(machine),
                };
            }
            return match (what == "imessage").then(|| senses.texts()).flatten() {
                Some(Err(fault)) => broken(sentence(&fault), doctor),
                more => Row {
                    state: State::Works,
                    says: says + more.and_then(Result::ok).unwrap_or_default(),
                    ..Row::default()
                },
            };
        }
        let mut row = match found["code"].as_str().unwrap_or_default() {
            "daemon_not_running" => {
                return broken(
                    format!("On, but {} isn't running here.", self.name),
                    format!("{TOOL_NAME} up {}", self.who),
                );
            }
            // The sense's own job, or the daemon when that has no socket for its senses.
            "sense_disconnected" | "daemon_has_no_sense_socket" => {
                broken(says, format!("{TOOL_NAME} doctor --fix {}", self.who))
            }
            code => {
                let fix = found["fix"].as_str().filter(|fix| {
                    // What only a person can put right. Doctor gives the rest, which are commands.
                    code == "sense_probe_failed" && !fix.contains(TOOL_NAME)
                });
                let fix = fix.map(|fix| format!(" To fix it: {}", sentence(fix)));
                broken(says + &fix.unwrap_or_default(), doctor)
            }
        };
        row.elsewhere = elsewhere;
        // v1 and other Macs turn a channel on in the same file. Only a job says that it is here.
        if self.hands.sets_up && row.elsewhere.is_none() && !(self.hands.has_job)(what) {
            row.state = State::NotHere;
            row.says = "On, from v1 or another computer, and not set up here yet.".into();
            row.run = Some(self.command(what));
        }
        row
    }

    // ---- The menu ----------------------------------------------------------------------------

    fn menu(&self) -> Result<Answer, End> {
        let there = self.hands.person.is_there();
        if there {
            say_err!("Checking what {} is connected to...", self.name);
        }
        let senses = self.senses(None)?;
        let mut rows = Vec::new();
        for (what, label, _) in CONNECTIONS {
            let row = match what {
                "providers" => self.providers_row()?,
                "search" => self.search_row()?,
                what => self.row(what, &senses),
            };
            rows.push((what, label, row));
        }
        let mut lines = vec![format!("What {} is connected to:", self.name)];
        for (at, (_, label, row)) in rows.iter().enumerate() {
            lines.push(format!(
                "{}. {label}: {}. {}",
                at + 1,
                row.state.mark(),
                row.says
            ));
        }
        // A stopped agent first, since nothing else can work until it runs. A channel that is off is
        // a choice.
        let broken = || rows.iter().filter(|(_, _, row)| row.state == State::Broken);
        let starts = format!("{TOOL_NAME} up ");
        let stopped = broken().find(|(_, _, row)| {
            let run = row.run.as_deref();
            run.is_some_and(|run| run.starts_with(&starts))
        });
        let search = || {
            let search = rows.iter().find(|(what, ..)| *what == "search");
            search.filter(|(_, _, row)| row.state == State::Off)
        };
        let first = stopped.or_else(|| broken().next()).or_else(search);
        let next = first.and_then(|(_, label, row)| Some((*label, row.run.clone()?)));
        lines.push(match &next {
            Some((label, run)) => format!("Next, {label}: {run}"),
            None => format!("Nothing {} has turned on is known to be broken.", self.name),
        });
        let screen = lines.join("\n");
        if there {
            let question = format!(
                "{screen}\n\nChoose 1 to {}, or type a name. Press Return to leave: ",
                rows.len()
            );
            let typed = self.hands.person.answer(&question)?;
            if !typed.is_empty() {
                let at = typed.parse::<usize>().ok().and_then(|n| n.checked_sub(1));
                let chosen = at.and_then(|at| rows.get(at)).map(|(what, ..)| *what);
                let chosen = chosen.or_else(|| named(&typed));
                return self.to(chosen.ok_or_else(|| unknown(&typed))?);
            }
            let text = "Nothing was changed.".to_string();
            return Ok((Box::new(OutcomeBuilder::done("connect", &text)), text));
        }
        let run = CONNECTIONS.map(|(what, ..)| format!("\n{}", self.command(what)));
        let text = format!("{screen}\nTo set one up, run:{}", run.concat());
        let mut out = OutcomeBuilder::done("connect", lines[lines.len() - 1].clone());
        out.postcondition.how =
            "asked its models, and read what doctor says of its channels".into();
        out.next = next
            .into_iter()
            .map(|(label, run)| next_step(run, format!("get {label} working")))
            .collect();
        let list = rows.iter().map(|(what, _, row)| {
            json!({"name": what, "state": row.state.mark(), "says": row.says, "run": row.run,
                "runs_on": row.elsewhere})
        });
        out.data = Some(json!({"connections": list.collect::<Vec<_>>()}));
        Ok((Box::new(out), text))
    }

    // ---- Channels ----------------------------------------------------------------------------

    fn channel(&self, what: &str) -> Result<Answer, End> {
        let label = CONNECTIONS
            .iter()
            .find(|c| c.0 == what)
            .map_or(what, |c| c.1);
        let Some(channel) = channel(what) else {
            return Err(unknown(what).into());
        };
        let given = channel.takes.iter().any(|flag| has(self.p, flag));
        if given && self.hands.sets_up {
            return self.set_up(what);
        }
        let row = self.row(what, &self.senses(Some(what))?);
        let name = &self.name;
        let run = row.run.clone().unwrap_or_else(|| self.command(what));
        let stop =
            |problem: String, fix: String| End::from(Stop("connect_not_working", problem, fix));
        match row.state {
            State::Works => {
                if what == "voice" && self.hands.sets_up && row.elsewhere.is_none() {
                    // Its number is set at Twilio, where nothing here sees it change.
                    return self.recheck_voice();
                }
                let mut text = format!("{label} is set up. {}", row.says);
                let (why, with) = channel.change;
                if row.elsewhere.is_none() && self.hands.sets_up {
                    text += &format!(" {why}, run: {} {with}", self.command(what));
                }
                let mut out = OutcomeBuilder::done("connect", &text);
                out.postcondition.how = "asked the channel to try the service it stands for".into();
                out.data = Some(json!({"name": what, "state": row.state.mark(), "says": row.says,
                    "runs_on": row.elsewhere}));
                Ok((Box::new(out), text))
            }
            State::Unread => Err(stop(
                format!("{label}: {} Nothing was changed", sentence(&row.says)),
                format!("run `{run}`"),
            )),
            _ if !self.hands.sets_up && matches!(row.state, State::Off | State::NotHere) => {
                Err(Stop(
                    "needs_a_mac",
                    format!("{label} is off for {name}, and {TOOL_NAME} sets channels up only on a Mac so far; nothing was changed"),
                    format!("run its program, `sense-{what}`, under this system's own service manager; {GUIDE} has its options"),
                )
                .into())
            }
            State::Off | State::NotHere => self.set_up(what),
            State::Broken => {
                let says = format!("{label} is on for {name} but doesn't work: {}", row.says);
                let down = run.starts_with(&format!("{TOOL_NAME} up "));
                if down || !self.hands.sets_up {
                    return Err(stop(
                        format!("{says} Nothing was changed"),
                        format!("run `{run}`"),
                    ));
                }
                let asks = what != "a2a";
                if !asks && row.elsewhere.is_none() {
                    say_err!("{says} Setting it up again.");
                    return self.set_up(what);
                }
                if asks && self.hands.person.is_there() {
                    let again = match &row.elsewhere {
                        Some(machine) => format!("Set it up here only if it is gone from {machine}, or two copies could answer the same person."),
                        None => "Setting it up again usually fixes that.".into(),
                    };
                    say_err!("{says} {again} To leave it as it is, press Ctrl-C and run: {run}");
                    return self.set_up(what);
                }
                let (_, with) = match what {
                    "mail" => ("", KEY_FILE),
                    _ => channel.change,
                };
                let only = row.elsewhere.map(|machine| format!(", only if it is gone from {machine}"));
                Err(stop(
                    format!("{says} Nothing was changed"),
                    format!(
                        "run `{run}`; to set it up again here{}, run `{} {with}`",
                        only.unwrap_or_default(),
                        self.command(what)
                    ),
                ))
            }
        }
    }

    /// Hands `senses --connect` what the channel needs. It tests that, saves it, starts listening
    /// and says how that went.
    fn set_up(&self, what: &str) -> Result<Answer, End> {
        let (line, secret) = match what {
            "telegram" => self.telegram()?,
            "imessage" => self.imessage()?,
            "teams" => self.teams()?,
            "mail" => self.mail()?,
            "voice" => self.voice()?,
            _ => self.a2a(),
        };
        let mut words = vec!["senses", "--connect", what];
        words.extend(line.iter().map(String::as_str));
        Ok((self.hands.run)(&words, &secret)?)
    }

    fn flag(&self, name: &str) -> Option<String> {
        flag(self.p, name).map(str::to_string)
    }

    /// What agent.json says of a channel.
    fn setting(&self, what: &str) -> Value {
        let text = std::fs::read(self.root.join("agent.json")).unwrap_or_default();
        let mut agent: Value = serde_json::from_slice(&text).unwrap_or_default();
        agent["senses"][what].take()
    }

    /// Where it listens: the port asked for, or where it listens now, or `port`.
    fn listen(&self, what: &str, port: u16) -> String {
        match (self.flag("port"), self.setting(what)["listen"].as_str()) {
            (None, Some(now)) => now.to_string(),
            (None, None) => format!("127.0.0.1:{port}"),
            (Some(port), _) => format!("127.0.0.1:{port}"),
        }
    }

    fn telegram(&self) -> Result<Filled, Stop> {
        let name = &self.name;
        let token = self.secret(
            &format!("Bot token for {name}, from @BotFather in Telegram (send it /newbot): "),
            "telegram",
            &format!(
                "{name} needs the token of a Telegram bot, which @BotFather in Telegram gives"
            ),
        )?;
        Ok((Vec::new(), token))
    }

    fn imessage(&self) -> Result<Filled, Stop> {
        let name = &self.name;
        let password = self.secret(
            &format!("BlueBubbles password for {name}, from BlueBubbles > Settings on this Mac: "),
            "imessage",
            &format!("{name} needs the password of BlueBubbles, which its Settings show"),
        )?;
        let listen = self.listen("imessage", 18_790);
        let server = self.flag("server-url");
        Ok((
            line([("--listen", Some(listen)), ("--server-url", server)]),
            password,
        ))
    }

    fn teams(&self) -> Result<Filled, Stop> {
        let name = &self.name;
        let (now, person) = ((self.hands.has_job)("teams"), self.hands.person);
        let (mut app, mut tenant) = (self.flag("app-id"), self.flag("tenant"));
        let mut secret = self.given()?;
        if person.is_there() {
            if !now {
                say_err!(
                    "Once this works, everyone in the organisation can write to {name} in Teams. It treats each of them as an acquaintance until their friend record says more."
                );
            }
            if !now && app.is_none() {
                app = Some(person.answer(&format!("Application (client) ID of {name}'s bot, from the app's Overview page in the Azure portal: "))?);
            }
            if !now && tenant.is_none() {
                tenant = Some(person.answer("Directory (tenant) ID, from the same page: ")?);
            }
            if secret.is_none() {
                let keep = if now { KEEPS } else { "" };
                secret = Some(person.secret(&format!(
                    "Client secret of {name}'s bot, the Value under Certificates & secrets.{keep} "
                ))?);
            }
        } else if !now && (app.is_none() || tenant.is_none() || secret.is_none()) {
            return Err(self.nobody(
                "teams --app-id <id> --tenant <id>",
                &format!("{name} needs a Teams bot's application ID, directory (tenant) ID and client secret, from the app's page in the Azure portal"),
            ));
        }
        let line = line([
            ("--listen", Some(self.listen("teams", 18_791))),
            ("--app-id", app),
            ("--allowed-tenant", tenant),
            ("--public-url", self.flag("public-url")),
        ]);
        Ok((line, secret.unwrap_or_default()))
    }

    fn mail(&self) -> Result<Filled, Stop> {
        let name = &self.name;
        let (now, person) = ((self.hands.has_job)("mail"), self.hands.person);
        let (server, rotate) = (
            self.flag("server-url"),
            has(self.p, "rotate-missing-mail-keys"),
        );
        let mut to = self.flag("may-write");
        let mut token = self.given()?;
        // The token it has still does, unless this is about another service or nothing says what is
        // wrong.
        let keeps = now && server.is_none() && (rotate || to.is_some() || has(self.p, "port"));
        if person.is_there() {
            if token.is_none() && !keeps {
                let keep = if now && server.is_none() { KEEPS } else { "" };
                let service = server.as_deref().unwrap_or("mail.ouro.bot");
                token = Some(person.secret(&format!(
                    "Token of the mail service ({service}), from whoever runs it.{keep} "
                ))?);
            }
            if to.is_none() && !now {
                let typed = person.answer(&format!("Who may {name} write to? Addresses, or a domain such as example.com for everyone there, with spaces between. Press Return for nobody yet: "))?;
                to = Some(typed).filter(|typed| !typed.is_empty());
            }
        }
        // With nobody here and no token, ouro-v2 may have one from an earlier try, and says so when
        // it has none.
        let port = self.flag("port").map(|port| format!("127.0.0.1:{port}"));
        let mut line = line([
            ("--listen", port),
            ("--server-url", server),
            ("--may-write", to),
        ]);
        line.extend(rotate.then(|| "--rotate-missing-mail-keys".to_string()));
        Ok((line, token.unwrap_or_default()))
    }

    fn voice(&self) -> Result<Filled, Stop> {
        let name = &self.name;
        let (now, person) = ((self.hands.has_job)("voice"), self.hands.person);
        let listen = self.listen("voice", VOICE_PORT);
        let port = listen.rsplit(':').next().unwrap_or_default().to_string();
        let (mut account, mut public) = (self.flag("account-sid"), self.flag("public-url"));
        let given = self.given()?;
        let asks = person.is_there();
        if !now && asks {
            say_err!(
                "People will call {name} at a Twilio number, and OpenAI's voice model speaks for it. Both charge for calls. Twilio needs an https address that leads to port {port} of this Mac: start a tunnel to it first, such as Tailscale Funnel or Cloudflare Tunnel. To use Azure OpenAI instead, follow {GUIDE}, 3.6."
            );
            if account.is_none() {
                account = Some(person.answer("Twilio Account SID, from the front page of the Twilio console (it starts with AC): ")?);
            }
            if public.is_none() {
                public = Some(person.answer(&format!(
                    "The tunnel's https address, which leads to port {port}: "
                ))?);
            }
        } else if !now && (account.is_none() || public.is_none() || given.is_none()) {
            return Err(self.nobody(
                "voice --account-sid <AC…> --public-url <https address>",
                &format!("{name} needs a Twilio account with a phone number, an OpenAI API key, and an https address that leads to port {port} of this Mac. The file has the Twilio auth token and the OpenAI key, each on its own line"),
            ));
        }
        // The keys it has still do when this is about something else.
        let about_else = [
            "number",
            "voice",
            "speech-model",
            "realtime-model",
            "public-url",
            "port",
        ];
        let keeps = now && account.is_none() && about_else.iter().any(|flag| has(self.p, flag));
        let secrets = match given {
            Some(given) => phone_secrets(&given)?,
            None if asks && !keeps => {
                let keep = if now { KEEPS } else { "" };
                let twilio =
                    person.secret(&format!("Twilio auth token, from the same page.{keep} "))?;
                let openai =
                    person.secret(&format!("OpenAI API key, from platform.openai.com.{keep} "))?;
                // An Azure key can look like a Twilio token.
                if twilio.is_empty() && phone_secrets(&openai)?["twilioToken"].is_string() {
                    return Err(unclear_secret());
                }
                phone_secrets(&format!("{}\n{}", *twilio, *openai))?
            }
            None => json!({}),
        };
        let line = line([
            ("--listen", Some(listen)),
            ("--account-sid", account),
            ("--public-url", public),
            ("--number", self.flag("number")),
            ("--voice", self.flag("voice")),
            ("--speech-model", self.flag("speech-model")),
            ("--realtime-model", self.flag("realtime-model")),
        ]);
        Ok((line, Zeroizing::new(secrets.to_string())))
    }

    /// Has `senses --connect voice` look at a line that works: whether Twilio and OpenAI still take
    /// its keys, and its number still leads here.
    fn recheck_voice(&self) -> Result<Answer, End> {
        let listen = self.listen("voice", VOICE_PORT);
        let words = ["senses", "--connect", "voice", "--listen", &listen];
        let (outcome, mut text) = (self.hands.run)(&words, "{}")?;
        if outcome.error.is_none() {
            text += &format!(
                "\nTo give it a new Twilio auth token or OpenAI key, run: {} {KEY_FILE}",
                self.command("voice")
            );
        }
        Ok((outcome, text))
    }

    fn a2a(&self) -> Filled {
        let now = self.setting("a2a")["listen"].as_str().map(str::to_string);
        let (host, port) = match now.as_deref().and_then(|now| now.rsplit_once(':')) {
            Some((host, port)) => (host.to_string(), port.to_string()),
            None => ("127.0.0.1".into(), a2a_port(&self.name).to_string()),
        };
        let host = self.flag("host").unwrap_or(host);
        let port = self.flag("port").unwrap_or(port);
        let bare_v6 = host.contains(':') && !host.starts_with('[');
        let listen = match bare_v6 {
            true => format!("[{host}]:{port}"),
            false => format!("{host}:{port}"),
        };
        let line = line([
            ("--listen", Some(listen)),
            ("--public-url", self.flag("public-url")),
        ]);
        (line, Zeroizing::default())
    }
}

/// The options of a `senses --connect`, and what goes to its standard input.
type Filled = (Vec<String>, Zeroizing<String>);

const KEEPS: &str = " Press Return to keep the one it has.";
/// Where v1's setup steps had calls come in, so tunnels already lead there.
const VOICE_PORT: u16 = 18_910;

fn line<const N: usize>(options: [(&str, Option<String>); N]) -> Vec<String> {
    let given = options.into_iter().filter_map(|(name, value)| {
        let value = value.filter(|value| !value.is_empty())?;
        Some([name.to_string(), value])
    });
    given.flatten().collect()
}

/// The port v1 chose for an agent's name, which other agents may have saved.
fn a2a_port(name: &str) -> u16 {
    18_920 + u16::from(Sha256::digest(name.as_bytes())[0] % 60)
}

fn unclear_secret() -> Stop {
    Stop(
        "key_refused",
        "one of these is neither a Twilio auth token, which is 32 letters and digits, nor an OpenAI API key, which starts with sk-. Nothing was sent or saved".into(),
        "copy them again: the auth token (not an API key) from the front page of the Twilio console, the key from platform.openai.com".into(),
    )
}

/// Which of the words given is the Twilio auth token and which the OpenAI key, by their shape, so
/// that neither goes to the other's service.
fn phone_secrets(text: &str) -> Result<Value, Stop> {
    let mut found = json!({});
    for word in text.split_whitespace() {
        let is = if word.len() == 32 && word.bytes().all(|b| b.is_ascii_hexdigit()) {
            "twilioToken"
        } else if word.starts_with("sk-") && word.bytes().all(|b| b.is_ascii_graphic()) {
            "openaiKey"
        } else {
            return Err(unclear_secret());
        };
        if found[is].as_str().is_some_and(|other| other != word) {
            return Err(unclear_secret());
        }
        found[is] = json!(word);
    }
    Ok(found)
}

/// What `senses` and `doctor` say.
struct Senses {
    on: Vec<String>,
    doctor: Value,
    /// Why there is nothing to tell from.
    unread: Option<String>,
}

impl Senses {
    fn of(&self, what: &str) -> Option<&Value> {
        let all = self.doctor["senses"].as_array()?;
        all.iter().find(|sense| sense["sense"] == what)
    }

    /// BlueBubbles can be connected while it refuses every text, which doctor says outside its list
    /// of senses: that fault, or what isn't proven.
    fn texts(&self) -> Option<Result<&'static str, String>> {
        let found = self.doctor["diagnostics"].as_array().into_iter().flatten();
        let mut faults = found.filter(|d| {
            let code = d["code"].as_str().unwrap_or_default();
            code.starts_with("imessage_")
                && matches!(d["severity"].as_str(), Some("warning" | "error"))
        });
        if let Some(fault) = faults.next() {
            return Some(Err(fault["message"].as_str().unwrap_or_default().into()));
        }
        let probe = &self.doctor["self_healing"]["imessage_probe"];
        if probe["reachable"] == false {
            return Some(Ok(
                " Not proven: its health check gave no answer, as while it restarts.",
            ));
        }
        probe["unproven_for_ms"].is_u64().then_some(Ok(
            " Not proven yet: no text has come in since it last failed or started.",
        ))
    }
}

/// An error short enough for a row.
fn short(text: &str) -> String {
    let line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    // told: the row names the command that prints it whole.
    match line.char_indices().nth(150) {
        Some((end, _)) => format!("{}...", &line[..end]),
        None => line,
    }
}

fn sentence(says: &str) -> String {
    match says.ends_with(['.', '!', '?']) {
        true => says.to_string(),
        false => format!("{says}."),
    }
}

/// A web search service, and how it is asked.
struct Service {
    name: &'static str,
    provider: &'static str,
    url: &'static str,
    /// What it answers to a key that is no good. Brave says 422 to one it can't read.
    refuses: &'static [u16],
}

const TAVILY: Service = Service {
    name: "Tavily",
    provider: "tavily",
    url: "https://api.tavily.com/search",
    refuses: &[401, 403],
};
const BRAVE: Service = Service {
    name: "Brave Search",
    provider: "brave-search",
    url: "https://api.search.brave.com/res/v1/web/search?q=ouroboros&count=1",
    refuses: &[401, 403, 422],
};

/// The same request the agent's own search sends (crates/ouro-hands/src/search.rs).
fn try_search_key(service: &Service, key: &str) -> Result<u16, String> {
    /// 20 s: what the agent's own search waits (`DEFAULT_SEARCH_TIMEOUT`); derived.
    const ANSWERS: Duration = Duration::from_secs(20);
    let sent = if service.provider == TAVILY.provider {
        let body = json!({"api_key": key, "query": "ouroboros", "max_results": 1,
            "search_depth": "basic"});
        ureq::post(service.url)
            .timeout(ANSWERS)
            .set("Content-Type", "application/json")
            .send_string(&body.to_string())
    } else {
        ureq::get(service.url)
            .timeout(ANSWERS)
            .set("Accept", "application/json")
            .set("X-Subscription-Token", key)
            .call()
    };
    match sent {
        Ok(answer) => Ok(answer.status()),
        Err(ureq::Error::Status(status, _)) => Ok(status),
        // Its kind alone: the whole error names the address asked, and nobody needs that.
        Err(ureq::Error::Transport(e)) => Err(e.kind().to_string()),
    }
}

#[cfg(test)]
#[path = "connect_cli_tests.rs"]
mod tests;
