//! `ouro-v2 hatch`: makes somebody their own agent from a file of answers, on the computer they
//! chose, and gets it running. Another agent asks the questions in a chat and runs this, so nobody
//! needs a terminal. A run that was cut off carries on when the same command runs again.

use crate::ax::{
    AxRef, NextStep, OutcomeBuilder, OutcomeHuman, OutcomeState, Postcondition, TOOL_NAME,
    next_step,
};
use crate::copilot_sign_in::{ANSWER_MS, CLIENT_ID, Code, NoToken, TYPE_IT_AT, sign_in};
use crate::{
    ExecResult, Parsed, agent_folders, env_agent_home, failure, flag, refused, run_up,
    sense_connect, user_home_dir,
};
use ouro_core::exec::SystemClock;
use ouro_daemon::credentials::CredentialLookup;
use ouro_daemon::models::{Switch, SwitchError, leave_it};
use ouro_daemon::providers::{OURO_PROVIDERS, Silence};
use ouro_daemon::{CredentialError, Daemon, SYNTHETIC_PROVIDER};
use ouro_mind::LaneName;
use ouro_providers::{ThreadSleeper, TransportConfig, UreqTransport};
use serde_json::{Value, json};
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use zeroize::Zeroizing;

/// Every answer there is, with what it says.
const ANSWERS: &[&str] = &[
    "agentName",
    "humanName",
    "helpWith",
    "manner",
    "computer",
    "provider",
    "model",
    "credentials",
    "talk",
];

const EXAMPLE: &str = r#"{"agentName": "Juniper", "humanName": "Nora", "helpWith": "keeping up with school emails", "manner": "short and warm", "computer": "noras-mac", "provider": "anthropic", "credentials": {"apiKey": "..."}, "talk": {"on": "telegram", "token": "...", "id": "..."}}"#;

/// What gets somebody an account for a model. Any one of them does.
fn accounts(by_code: bool) -> String {
    let copilot = match by_code {
        true => {
            "a GitHub account with Copilot; leave `credentials` out, and they allow it by typing a code on their phone"
        }
        false => {
            "a GitHub account with Copilot, and the token `gh auth token` prints once they have signed in with `gh auth login --no-expiring`"
        }
    };
    format!(
        "`anthropic`: an API key from platform.claude.com (a Claude subscription doesn't come with one); `openai-codex`: an API key from platform.openai.com (a ChatGPT subscription doesn't come with one); `github-copilot`: {copilot}; `minimax`: an API key from platform.minimax.io"
    )
}

/// Where a bundle says whose it is and whether its setup got to the end: `made` or `finished`.
/// `state/` stays on this computer, so a copy elsewhere never looks half made.
const MARKER: &str = "state/hatched.json";

/// The model a new agent starts on, the same one `ouro hatch` gives
/// (`src/heart/provider-models.ts`).
fn default_model(provider: &str) -> &'static str {
    match provider {
        "anthropic" => "claude-opus-5-5",
        "openai-codex" => "gpt-5.5",
        "github-copilot" => "claude-opus-5.5",
        "minimax" => "MiniMax-M3",
        _ => "synthetic",
    }
}

/// What stopped it: a code, what is wrong and what to do.
type Stop = Box<OutcomeBuilder>;

fn stop(code: &str, problem: impl Into<String>, fix: impl Into<String>) -> Stop {
    Box::new(failure("hatch", code, problem.into(), fix.into()))
}

struct Answers {
    agent: String,
    person: String,
    help_with: String,
    manner: Option<String>,
    provider: String,
    model: String,
    /// Whether the answers name the model.
    chose_model: bool,
    /// None for the offline model, which needs no account, and until a sign-in by code.
    credential: Option<Zeroizing<String>>,
    /// Whether the person signs in to GitHub by code, because the answers have no token.
    by_code: bool,
    talk: Option<Talk>,
}

/// The person's Telegram bot, and their own id there, so the agent knows them from the first word.
struct Talk {
    token: Zeroizing<String>,
    id: String,
}

/// A credential kept from before, if there is one, or why it can't be read.
type Held = Result<Option<Zeroizing<String>>, String>;

/// Hands the code to what it is given, and waits.
type SignIn<'a> = &'a dyn Fn(&dyn Fn(&Code)) -> Result<Zeroizing<String>, NoToken>;

/// What a hatch reaches outside the bundle for. A test stands in for each.
struct Hands<'a> {
    computer: &'a str,
    /// This program, for a command that has to work in any folder and with any `PATH`.
    program: PathBuf,
    /// Where the line with the code goes. The reply goes elsewhere, so it stays JSON.
    says: &'a RefCell<dyn Write + 'a>,
    bundles: PathBuf,
    /// The person's account name here, which the agent's record of them keeps.
    account: String,
    mac: bool,
    /// Shows a code and waits for a GitHub token. None while `CLIENT_ID` is.
    sign_in: Option<SignIn<'a>>,
    /// Keeps the credential on this computer.
    keep: &'a dyn Fn(&Daemon, &str, &str) -> Result<(), String>,
    /// The credential this computer already keeps for an agent of that name.
    held: &'a dyn Fn(&Daemon, &str) -> Held,
    /// Keeps the one from before again, or none, and says whether that worked.
    put_back: &'a dyn Fn(&Daemon, &str, Option<&str>) -> bool,
    /// Asks the model a test request, and puts the agent on it once it answers.
    answers: &'a dyn Fn(&Daemon, &Switch) -> Result<(), SwitchError>,
    start: &'a dyn Fn(Daemon) -> ExecResult,
    telegram: &'a dyn Fn(&Daemon, &str) -> ExecResult,
}

pub(crate) fn run(p: &Parsed) -> ExecResult {
    let folders = agent_folders(env_agent_home().as_deref(), user_home_dir().as_deref());
    let Some(bundles) = folders.into_iter().next_back() else {
        return refused(stop(
            "no_home",
            "this account has no home folder, where agents are kept; nothing was changed",
            "run it as a person who has one",
        ));
    };
    let account = ["USER", "USERNAME", "LOGNAME"]
        .into_iter()
        .find_map(|name| std::env::var(name).ok().filter(|v| !v.is_empty()));
    let by_code = CLIENT_ID.map(|app| {
        move |show: &dyn Fn(&Code)| {
            let web = UreqTransport::new(&TransportConfig {
                read_timeout_ms: ANSWER_MS,
                ..TransportConfig::default()
            });
            sign_in(app, &web, &SystemClock, &ThreadSleeper, show)
        }
    });
    let hands = Hands {
        computer: ouro_core::turn::local_host_id(),
        program: std::env::current_exe().unwrap_or_else(|_| TOOL_NAME.into()),
        says: &RefCell::new(std::io::stderr()),
        bundles,
        account: account.unwrap_or_else(|| "me".into()),
        mac: cfg!(target_os = "macos"),
        sign_in: by_code.as_ref().map(|by_code| by_code as SignIn),
        keep: &|daemon, provider, secret| {
            let kept = daemon.credentials().store(provider, secret);
            kept.map(|_| ()).map_err(|e| e.to_string())
        },
        held: &held,
        put_back: &|daemon, provider, before| match before {
            Some(secret) => daemon.credentials().store(provider, secret).is_ok(),
            None => {
                let _ = daemon.credentials().delete(provider);
                matches!(held(daemon, provider), Ok(None))
            }
        },
        answers: &|daemon, switch| daemon.switch_lanes(switch).map(|_| ()),
        start: &|daemon| {
            let up = Parsed {
                json: false,
                command: "up".into(),
                invoked_as: "up".into(),
                args: BTreeMap::new(),
                flags: BTreeMap::new(),
                bundle: std::cell::OnceCell::new(),
                status_daemon: std::cell::OnceCell::new(),
            };
            run_up(&up, daemon, LaneName::Outward, &mut std::io::empty())
        },
        telegram: &|daemon, token| sense_connect::telegram(daemon, Ok::<_, String>(token)),
    };
    let file = flag(p, "answers").unwrap_or_default();
    let now = p.flags.contains_key("sign-in");
    hatch(file, now, &hands).unwrap_or_else(refused)
}

fn held(daemon: &Daemon, provider: &str) -> Held {
    let kept = daemon.credentials();
    match kept.resolve(provider, &CredentialLookup::default()) {
        Ok(found) => Ok(Some(found.secret)),
        Err(CredentialError::Missing { .. }) => Ok(None),
        Err(e) => Err(e.to_string()),
    }
}

/// `sign_in_now` shows the code and waits, where otherwise the reply says how to ask for one.
fn hatch(file: &str, sign_in_now: bool, hands: &Hands) -> Result<ExecResult, Stop> {
    // From the root, so it works in any folder.
    let path = std::path::absolute(file).unwrap_or_else(|_| file.into());
    let path = shell_word(&path.to_string_lossy());
    let again = format!("{TOOL_NAME} hatch --answers {path}");
    let mut answers = match read(file, &again, sign_in_now, hands)? {
        Ok(answers) => answers,
        Err(needs) => return Ok(needs),
    };
    if sign_in_now && !answers.by_code {
        return Err(stop(
            "answers_wrong",
            format!(
                "`--sign-in` gets a code for `github-copilot` when the answers have no token, and these have what `{}` needs; nothing was changed",
                answers.provider
            ),
            format!(
                "run `{again}` to use what they have; for a code instead, set `provider` to github-copilot and take `credentials` out"
            ),
        ));
    }
    let watched = format!(
        "{} hatch --answers {path} --sign-in --json",
        shell_word(&hands.program.to_string_lossy())
    );
    let for_code = format!("{again} --sign-in");
    let watch = watch_call(&answers, &again, &watched);
    let root = hands.bundles.join(format!("{}.ouro", answers.agent));
    let marker = root.join(MARKER);
    if hands.bundles.join("agent.json").exists() {
        return Err(stop(
            "no_home",
            format!(
                "{} is an agent, not a folder agents are kept in; nothing was changed",
                hands.bundles.display()
            ),
            "set OURO_AGENT_HOME to the folder that holds the agents, or unset it",
        ));
    }
    // Before anything is written, and before the lock, so nobody else's setup waits on a phone.
    if answers.by_code
        && !root.exists()
        && let Some(sign_in) = hands.sign_in
    {
        if !sign_in_now {
            return Ok(needs_code(&answers, &again, &watch, hands));
        }
        let person = &answers.person;
        let token = sign_in(&|code| {
            // A reader that has gone away can't be told; the wait still ends by itself.
            let _ = writeln!(hands.says.borrow_mut(), "{}", code_line(person, code));
        });
        answers.credential = Some(token.map_err(|why| no_token(&answers, why, &again, &watch))?);
    }
    let Answers { agent, person, .. } = &answers;
    let word = shell_word(agent);
    let signed_in = answers.by_code && answers.credential.is_some();
    // Their yes is used up, so the next try takes another code.
    let used_up = |mut why: Stop| {
        if signed_in && let Some(error) = &mut why.error {
            let fix = error.fix.take().unwrap_or_default();
            error.fix = Some(format!(
                "{fix}. {person} then types a new code. Clear the cause first: GitHub keeps ten sign-ins of theirs for Ouro and ends one when there are more, which can stop an agent they already have. {BY_WATCH}"
            ));
            why.data = Some(json!({"watch": watch}));
        }
        why
    };
    // One at a time, so two never share a folder or a credential. A second run waits, and then
    // finds the agent made.
    let next = if signed_in { &for_code } else { &again };
    let _turn = take_turn(&hands.bundles).map_err(|e| used_up(not_made(agent, e, next)))?;
    let resumed = root.exists();
    let mut replaced = false;
    if resumed {
        let made: Value = std::fs::read_to_string(&marker)
            .ok()
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or_default();
        if made["person"] != json!(person) {
            return Err(stop(
                "bundle_exists",
                format!(
                    "there is already an agent called {agent} on this computer, and this setup didn't make it for {person}; nothing was changed"
                ),
                "give the new one another `agentName`, then run this again",
            ));
        }
        if made["setup"] == "finished" {
            return running(&answers, &root, hands, &word);
        }
    } else if answers.by_code && answers.credential.is_none() {
        return Ok(needs_code(&answers, &again, &watch, hands));
    } else {
        replaced = make(&answers, &root, hands, next).map_err(used_up)?;
    }

    let open = |root: &Path| {
        let then = format!("; then run `{again}`, which carries on from there");
        reopen(root, &format!("{agent} is only part set up: "), &then)
    };
    let half = |problem: String, fix: &str| {
        stop(
            "hatch_unfinished",
            format!("{agent} is only part set up: {problem}"),
            format!("{fix}; then run `{again}`, which carries on from there"),
        )
    };
    let started = (hands.start)(open(&root)?);
    let again_later = starts_again(&started);
    if let Some((problem, fix)) = went_wrong(started) {
        return Err(half(format!("it didn't start: {problem}"), &fix));
    }
    let mut bot = None;
    if let Some(talk) = &answers.talk {
        know_on_telegram(&root, person, &talk.id).map_err(|e| {
            half(
                format!("its record of {person}: {e}"),
                "clear what it names",
            )
        })?;
        let connected = (hands.telegram)(&open(&root)?, &talk.token);
        let mut waits = false;
        if let ExecResult::Outcome { outcome, .. } = &connected {
            bot = outcome
                .data
                .as_ref()
                .and_then(|d| d["bot"].as_str())
                .map(String::from);
            waits = outcome.state == OutcomeState::Queued;
        }
        if let Some((problem, fix)) = went_wrong(connected) {
            // The one command to run again is this one, which connects Telegram too.
            let fix = match fix.starts_with("run `ouro connect") {
                true => "clear what it names",
                false => &fix,
            };
            return Err(half(
                format!("it runs, and Telegram isn't connected: {problem}"),
                fix,
            ));
        }
        if waits {
            return Err(half(
                "it runs, and Telegram joins once it is done with what it is in the middle of"
                    .into(),
                "give it a minute",
            ));
        }
    }
    let Thinks { model, said, .. } = thinks_with(&answers, &open(&root)?, &word);
    mark_finished(&root, person).map_err(|e| {
        let at = marker.display();
        half(
            format!("{at} could not be written: {e}"),
            "clear what it names",
        )
    })?;

    let chat = format!("{TOOL_NAME} chat --agent {word}");
    let meet = match &bot {
        Some(bot) => {
            format!("{person} can send {bot} a message on Telegram now, and it knows them.")
        }
        None => format!("{person} can talk to it on that computer with `{chat}`."),
    };
    let meet = format!("{meet} {said}");
    let kept = match resumed {
        true => {
            " It was already made, so it keeps what it was told about them then; they can tell it what has changed."
        }
        false => "",
    };
    let older = match replaced {
        true => {
            " This computer kept an older model credential under that name, and the new one replaced it."
        }
        false => "",
    };
    let summary = format!(
        "{agent} is {person}'s own agent now, running on {}. {meet}{kept}{older}{again_later} Delete {file}: it holds secrets.",
        hands.computer
    );
    let mut out = done(&answers, &root, &summary);
    out.data = Some(json!({
        "agent": agent, "person": person, "bundle": root, "computer": hands.computer,
        "telegram": bot, "already_here": false, "carried_on": resumed, "model": model,
    }));
    out.next = vec![next_step(chat, format!("talk to {agent} on this computer"))];
    Ok(ExecResult::Outcome {
        text: summary,
        outcome: Box::new(out),
    })
}

/// An agent whose setup got to the end is only seen to be running: what it is by now is its own.
fn running(answers: &Answers, root: &Path, hands: &Hands, word: &str) -> Result<ExecResult, Stop> {
    let exists = format!("{} is already set up, and ", answers.agent);
    let open = |root: &Path| reopen(root, &exists, "");
    let agent = &answers.agent;
    let started = (hands.start)(open(root)?);
    let again_later = starts_again(&started);
    if let Some((problem, fix)) = went_wrong(started) {
        return Err(stop(
            "hatch_unfinished",
            format!("{agent} is set up, and didn't start: {problem}"),
            fix,
        ));
    }
    let summary = format!(
        "{agent} was already set up here for {}, and it is running. Nothing in it was changed.{again_later}",
        answers.person
    );
    let Thinks {
        provider,
        model,
        said,
    } = thinks_with(answers, &open(root)?, word);
    let summary = format!("{said} {summary}");
    let mut out = done(answers, root, &summary);
    out.data = Some(json!({
        "agent": agent, "person": answers.person, "bundle": root,
        "computer": hands.computer, "already_here": true, "model": model,
    }));
    out.next = vec![match provider.as_str() {
        SYNTHETIC_PROVIDER => next_step(
            format!("{TOOL_NAME} chat --agent {word}"),
            format!("talk to {agent} on this computer"),
        ),
        provider => next_step(
            keep_key(word, provider),
            "replace its model credential with the one on standard input",
        ),
    }];
    Ok(ExecResult::Outcome {
        text: summary,
        outcome: Box::new(out),
    })
}

fn done(answers: &Answers, root: &Path, summary: &str) -> OutcomeBuilder {
    let mut out = OutcomeBuilder::done("hatch", summary);
    out.target = Some(AxRef {
        kind: "agent".into(),
        id: answers.agent.clone(),
        name: Some(root.to_string_lossy().into_owned()),
    });
    out.postcondition = Postcondition {
        checked: true,
        holds: Some(true),
        how: "the new agent's daemon answered".into(),
    };
    out
}

fn open(root: &Path) -> Result<Daemon, Stop> {
    Daemon::open(root).map_err(|e| {
        stop(
            "bundle_unreadable",
            format!("{} doesn't open: {e}", root.display()),
            // `doctor` can't open it either.
            "repair the file it names",
        )
    })
}

/// Opens an agent that is already made, so whoever reads that it doesn't open has to hear, with
/// `exists`, that it is there.
fn reopen(root: &Path, exists: &str, then: &str) -> Result<Daemon, Stop> {
    open(root).map_err(|why| {
        let (problem, fix) = went_wrong(refused(why)).unwrap_or_default();
        let (problem, fix) = (format!("{exists}{problem}"), format!("{fix}{then}"));
        stop("hatch_unfinished", problem, fix)
    })
}

/// The command that keeps the credential it is given on standard input.
fn keep_key(word: &str, provider: &str) -> String {
    format!("{TOOL_NAME} auth --agent {word} --provider {provider} --credential-stdin")
}

/// What the agent answers people with, and what to tell them about it.
struct Thinks {
    provider: String,
    model: String,
    said: String,
}

/// It comes from the agent's own settings: one that was already made keeps its model whatever the
/// answers say now, so this says when that isn't the one they name. The answers can be old, and its
/// person can have moved it since, so whether to move it is theirs to say.
fn thinks_with(answers: &Answers, daemon: &Daemon, word: &str) -> Thinks {
    let Answers {
        agent,
        person,
        provider: asked_provider,
        model: asked,
        ..
    } = answers;
    let named = |lane| {
        let lane = daemon.bundle().agent.lane(lane);
        let or_none = |name: &Option<String>| name.clone().unwrap_or_else(|| "nothing".into());
        (or_none(&lane.provider), or_none(&lane.model))
    };
    let outward = named(LaneName::Outward);
    let inner = named(LaneName::Inner);
    let on = |(provider, model): &(String, String)| format!("{model} on `{provider}`");
    let mut said = match inner == outward {
        true => format!("{agent} thinks with {}.", on(&outward)),
        false => format!(
            "{agent} thinks with {} when it talks to people, and {} otherwise.",
            on(&outward),
            on(&inner)
        ),
    };
    let uses = |lane: &(String, String)| lane.0 == *asked_provider;
    let has_account = uses(&outward) || uses(&inner);
    let only_account = uses(&outward) && uses(&inner);
    // It has the key already when one of its lanes is on that account.
    let key = match &answers.credential {
        Some(credential) if !has_account => {
            let what = match credential.starts_with('{') {
                true => "all of `credentials`",
                false => "the key",
            };
            format!(
                "give {what} on standard input to `{}` and ",
                keep_key(word, asked_provider)
            )
        }
        // A code sets up only a new agent.
        None if answers.by_code && !has_account => format!(
            "give a token for their Copilot on standard input to `{}` and ",
            keep_key(word, asked_provider)
        ),
        _ => String::new(),
    };
    let to =
        format!("{TOOL_NAME} models --agent {word} --lane both --provider {asked_provider} --use");
    if answers.chose_model {
        let same = ouro_daemon::models::same_model(asked, &outward.1)
            && ouro_daemon::models::same_model(asked, &inner.1);
        if !(only_account && same) {
            said += &format!(
                " The answers name {asked} on `{asked_provider}`. If {person} wants that for everything now, {key}run `{to} {}`.",
                shell_word(asked)
            );
        }
    } else if !has_account {
        said += &format!(
            " The answers name an account with `{asked_provider}`, which it doesn't use, and no model. If {person} wants that account, agree on a model with them; then {key}run `{to} <model>`."
        );
    }
    let (provider, model) = outward;
    Thinks {
        provider,
        model,
        said,
    }
}

/// What a step that ends in its own answer got stuck on, and what to do about it.
fn went_wrong(step: ExecResult) -> Option<(String, String)> {
    let ExecResult::Outcome { outcome, .. } = step else {
        return None;
    };
    let error = outcome.error?;
    let fix = error.fix.unwrap_or_else(|| "clear what it names".into());
    Some((error.problem, fix))
}

/// What `up` said about starting the agent again after a restart: how it will, or why that isn't
/// sure. On a Mac and Windows it says nothing when that was set up before.
fn starts_again(step: &ExecResult) -> String {
    let ExecResult::Outcome { outcome, .. } = step else {
        return String::new();
    };
    match outcome.data.as_ref().and_then(|d| d["startup"].as_str()) {
        Some(said) if !said.is_empty() => format!(" {said}"),
        _ => String::new(),
    }
}

/// The text of a file, in UTF-8 or as PowerShell's `>` and `Set-Content -Encoding UTF8` save it.
fn as_text(bytes: &[u8]) -> std::io::Result<Zeroizing<String>> {
    let text = if let Some(utf16) = bytes.strip_prefix(b"\xff\xfe") {
        let units = utf16.chunks(2).map(|pair| match pair {
            [low, high] => u16::from_le_bytes([*low, *high]),
            // Half a character, which no text ends with.
            _ => 0xd800,
        });
        String::from_utf16(&Zeroizing::new(units.collect::<Vec<_>>())).ok()
    } else {
        let utf8 = bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(bytes);
        std::str::from_utf8(utf8).ok().map(String::from)
    };
    text.map(Zeroizing::new)
        .ok_or_else(|| std::io::Error::other("it isn't text; save it as UTF-8"))
}

/// Whether `chosen` names the computer called `here`. Windows cuts the name it gives programs to
/// 15 characters, and `hostname` prints the whole one.
fn same_computer(chosen: &str, here: &str, windows: bool) -> bool {
    let short = |name: &str| {
        let name = name.trim().to_lowercase();
        let name = name.strip_suffix(".local").unwrap_or(&name);
        let longest = if windows { 15 } else { usize::MAX };
        name.chars().take(longest).collect::<String>()
    };
    short(chosen) == short(here)
}

/// The answers, checked against each other and this computer before anything is written; or, with
/// no account for a model, what the person has to get.
fn read(
    file: &str,
    again: &str,
    sign_in_now: bool,
    hands: &Hands,
) -> Result<Result<Answers, ExecResult>, Stop> {
    let bad = |problem: String, fix: String| {
        stop(
            "answers_wrong",
            format!("{problem}; nothing was changed"),
            fix,
        )
    };
    let as_shown = || format!("write the answers as {EXAMPLE}, then run `{again}`");
    let text = std::fs::read(file)
        .map(Zeroizing::new)
        .and_then(|bytes| as_text(&bytes))
        .map_err(|e| bad(format!("{file} could not be read: {e}"), as_shown()))?;
    // The parser's own words can quote the file, and the file holds secrets.
    let given: Value = serde_json::from_str(&text).map_err(|e| {
        bad(
            format!("{file} is not JSON, at line {}", e.line()),
            as_shown(),
        )
    })?;
    let Some(object) = given.as_object() else {
        return Err(bad(format!("{file} is not a JSON object"), as_shown()));
    };
    if let Some(extra) = object.keys().find(|k| !ANSWERS.contains(&k.as_str())) {
        return Err(bad(
            format!("`{extra}` is not one of the answers"),
            format!("use only {}", ANSWERS.join(", ")),
        ));
    }
    let word = |at: &Value| {
        let text = at.as_str().map(str::trim).filter(|t| !t.is_empty());
        text.map(String::from)
    };

    let (agent, person) = (word(&given["agentName"]), word(&given["humanName"]));
    let help_with = word(&given["helpWith"]);
    let missing: Vec<&str> = [
        (&person, "`humanName` (who they are)"),
        (
            &help_with,
            "`helpWith` (what they'd love help with, in their words)",
        ),
        (&agent, "`agentName` (what to call their agent)"),
    ]
    .into_iter()
    .filter_map(|(answer, what)| answer.is_none().then_some(what))
    .collect();
    let (Some(agent), Some(person), Some(help_with)) = (agent, person, help_with) else {
        return Err(bad(
            format!("the answers leave out {}", missing.join(", ")),
            format!(
                "take each from what they told you in the chat, or ask them for it, then {}",
                as_shown()
            ),
        ));
    };
    let plain = |c: char| c.is_ascii_alphanumeric() || matches!(c, ' ' | '_' | '-');
    if !agent.chars().all(plain) || !agent.starts_with(|c: char| c.is_ascii_alphanumeric()) {
        return Err(bad(
            format!("`{agent}` can't be an agent's name"),
            "use letters, numbers, spaces, - and _, starting with a letter or a number".into(),
        ));
    }

    let here = hands.computer;
    match word(&given["computer"]) {
        Some(chosen) if same_computer(&chosen, here, cfg!(windows)) => {}
        chosen => {
            let problem = match chosen {
                Some(chosen) => {
                    format!("{person} chose the computer `{chosen}`, and this one is `{here}`")
                }
                None => format!(
                    "the answers don't say which computer {person} chose for it (`computer`), and this one is `{here}`"
                ),
            };
            return Err(stop(
                "other_computer",
                format!("{problem}; nothing was installed"),
                format!(
                    "run this on the computer they chose, or ask them: only if they want it here, put \"computer\": \"{here}\" in the answers"
                ),
            ));
        }
    }

    let provider = word(&given["provider"]);
    let talk = match &given["talk"] {
        Value::Null => None,
        talk => {
            let on = word(&talk["on"]).unwrap_or_default().to_lowercase();
            if on != "telegram" {
                return Err(bad(
                    "`talk` connects Telegram only".into(),
                    format!(
                        "set `on` to telegram, or leave `talk` out and add another channel afterwards with `ouro-v2 senses --connect <channel> --agent {}`",
                        shell_word(&agent)
                    ),
                ));
            }
            if !hands.mac {
                return Err(bad(
                    "an agent can be connected to Telegram only on a Mac so far".into(),
                    "leave `talk` out: they can talk to it on this computer".into(),
                ));
            }
            let token = word(&talk["token"]).map(Zeroizing::new);
            // An id often gets written as a number.
            let id = word(&talk["id"]).or_else(|| talk["id"].as_u64().map(|id| id.to_string()));
            let id = id.filter(|id| id.chars().all(|c| c.is_ascii_digit()));
            let (Some(token), Some(id)) = (token, id) else {
                return Err(bad(
                    "`talk` needs the bot's `token` and the person's own numeric Telegram `id`".into(),
                    "have them make a bot by messaging @BotFather, which gives the token, and send that bot a message; https://api.telegram.org/bot<token>/getUpdates then shows their id as `from.id`".into(),
                ));
            };
            Some(Talk { token, id })
        }
    };

    if let Some(other) = provider.as_deref()
        && other != SYNTHETIC_PROVIDER
        && !OURO_PROVIDERS.contains(&other)
    {
        return Err(bad(
            format!("there is no `{other}` provider"),
            format!("use one of {}", OURO_PROVIDERS.join(", ")),
        ));
    }
    let credential = match provider.as_deref() {
        Some(SYNTHETIC_PROVIDER) => None,
        Some("github-copilot") => {
            let token = word(&given["credentials"]["githubToken"]);
            let at = word(&given["credentials"]["baseUrl"]);
            token.map(|token| match at {
                Some(at) => json!({"githubToken": token, "baseUrl": at}).to_string(),
                None => token,
            })
        }
        _ => word(&given["credentials"]["apiKey"]),
    }
    .map(Zeroizing::new);
    let by_code = hands.sign_in.is_some()
        && provider.as_deref() == Some("github-copilot")
        && credential.is_none()
        && given["credentials"]["baseUrl"].is_null();
    let (provider, credential) = match (provider, credential) {
        (Some(provider), None) if provider == SYNTHETIC_PROVIDER => (provider, None),
        (Some(provider), Some(credential)) => (provider, Some(credential)),
        (Some(provider), None) if by_code => (provider, None),
        (provider, _) => {
            let mut lead = match &provider {
                Some(provider) => format!("The answers have no credential for `{provider}`."),
                None => "The answers name no account for a model.".into(),
            };
            if sign_in_now {
                lead.push_str(match hands.sign_in {
                    None => {
                        " `--sign-in` can't get a code yet: signing in to Copilot that way isn't switched on."
                    }
                    Some(_) => {
                        " `--sign-in` gets a code only for `github-copilot` with no `credentials`."
                    }
                });
            }
            return Ok(Err(needs_account(
                &agent,
                &person,
                provider.as_deref(),
                &lead,
                hands.sign_in.is_some(),
                again,
            )));
        }
    };
    if credential
        .as_ref()
        .is_some_and(|c| c.starts_with("sk-ant-oat"))
    {
        return Err(bad(
            "that is a Claude sign-in token, which an agent can't use".into(),
            "use an API key from platform.claude.com, or another provider".into(),
        ));
    }
    let chosen = word(&given["model"]);
    let chose_model = chosen.is_some();
    let model = chosen.unwrap_or_else(|| default_model(&provider).into());
    Ok(Ok(Answers {
        agent,
        person,
        help_with,
        manner: word(&given["manner"]),
        provider,
        model,
        chose_model,
        credential,
        by_code,
        talk,
    }))
}

/// GitHub's limit for one person, app and set of scopes. They hear it before they say yes.
const TEN_AT_MOST: &str = "If they have done this ten times before, GitHub ends one of those sign-ins, and the agent using it stops.";

/// How an agent gets the next code: a plain `shell` call shows nothing until the code is over.
const BY_WATCH: &str = "An agent makes the call in `data.watch` for that, once they are ready";

/// The one line that says what the person does. A watcher finds it by [`TYPE_IT_AT`].
fn code_line(person: &str, code: &Code) -> String {
    format!(
        "{person} opens {TYPE_IT_AT} on their phone, signs in to the GitHub account that has Copilot and types {}. It works until {}. {TEN_AT_MOST}",
        code.user_code,
        clock_time(code.ends_ms)
    )
}

/// A time by this computer's clock, with its zone and day: it may be read late, or somewhere else.
fn clock_time(ms: u64) -> String {
    let at = i64::try_from(ms)
        .ok()
        .and_then(|ms| jiff::Timestamp::from_millisecond(ms).ok());
    let Some(at) = at else {
        return "GitHub ends it".into();
    };
    at.to_zoned_datetime(jiff::tz::TimeZone::system())
        .strftime("%H:%M %Z on %-d %B")
        .to_string()
}

/// `text` as one word for the shell an agent's `shell` tool uses here: `cmd` on Windows, which
/// knows only double quotes, and no file's name there has one.
fn shell_word(text: &str) -> String {
    let quoted = crate::memory_cli::shell_word(text);
    match cfg!(windows) && quoted != text {
        true => format!("\"{text}\""),
        false => quoted,
    }
}

/// The `shell` call that wakes an agent when there is a code and when it is over.
fn watch_call(answers: &Answers, again: &str, watched: &str) -> Value {
    let Answers { agent, person, .. } = answers;
    json!({
        "command": watched,
        "background": true,
        "wake_on": "line",
        "match": regex_for(TYPE_IT_AT),
        // As many as a flight's watch. A restart or a pause runs the command again, and each run
        // has a code of its own; a run ends by itself soon after its code does.
        "max_wakes": 100,
        // A restarted job has another id, so only the message tells whether more is coming.
        "prompt": format!("{agent}'s setup has news. Read its job with `job_status` first: this message may be late, and a code in it may be dead. If this message says the watch is finished, no code works any more, so send none: tell {person} how it went and do what the job's result says. If the job has no result, nobody is waiting for a code now: run `{again}`, which gives this call again. If this message says it keeps watching and the job is running with a code, send {person} what that line says, now, in your private chat; if you sent a code before, say this one replaces it. If it keeps watching and the job has ended or shows no code, send nothing: you are woken again with the new code or with how it ended. If they'd rather not, cancel this watch, which ends the sign-in."),
    })
}

/// What to run for a code.
fn needs_code(answers: &Answers, again: &str, watch: &Value, hands: &Hands) -> ExecResult {
    let Answers { agent, person, .. } = answers;
    let command = format!("{again} --sign-in");
    let reason = format!(
        "{person} allows {agent} to use their GitHub Copilot by typing a code on their phone. It gives {agent} no access to their repositories, and their other GitHub sign-ins stay as they are. {TEN_AT_MOST} Nothing was changed yet."
    );
    let resume = next_step(
        command.clone(),
        format!(
            "shows the code, waits for them and then sets everything up. An agent on this computer ({}) passes `data.watch` to its `shell` tool as it is; one that got here over ssh puts `ssh -tt` and this computer in front of its `command`, quoted for that shell",
            hands.computer
        ),
    );
    let mut out = needs_human(&reason, resume);
    out.data = Some(json!({"watch": watch}));
    ExecResult::Outcome {
        text: format!("{reason} Get the code with: {command}"),
        outcome: Box::new(out),
    }
}

/// `text` as a pattern that matches only itself.
fn regex_for(text: &str) -> String {
    text.replace('.', r"\.")
}

fn no_token(answers: &Answers, why: NoToken, again: &str, watch: &Value) -> Stop {
    let Answers { agent, person, .. } = answers;
    let new_code = format!("run `{again} --sign-in` for a new code");
    let other = format!("put another provider and its credential in the answers and run `{again}`");
    let another = why != NoToken::EndsSoon;
    let (problem, fix) = match why {
        NoToken::RanOut => (
            format!(
                "the code ended before a yes from {person} got here. Either they hadn't finished, or GitHub couldn't be reached when they had"
            ),
            format!(
                "when {person} is ready with their phone, {new_code}, since the old one is over"
            ),
        ),
        NoToken::SaidNo => (
            format!("{person} said no on GitHub"),
            format!("ask them; if they meant yes, {new_code}; or {other}"),
        ),
        NoToken::EndsSoon => (
            "GitHub gave a sign-in that ends within hours, and the agent would stop answering then"
                .into(),
            format!("{other}, and report this at https://github.com/ourostack/ouroboros/issues"),
        ),
        NoToken::Failed(why) => (why, format!("{new_code}; if it says this again, {other}")),
    };
    let problem = format!("{agent} wasn't made: {problem}; nothing was kept");
    if !another {
        return stop("sign_in_ended", problem, fix);
    }
    let mut ended = stop("sign_in_ended", problem, format!("{fix}. {BY_WATCH}"));
    ended.data = Some(json!({"watch": watch}));
    ended
}

fn needs_account(
    agent: &str,
    person: &str,
    provider: Option<&str>,
    lead: &str,
    by_code: bool,
    again: &str,
) -> ExecResult {
    let field = match provider {
        Some("github-copilot") => r#""credentials": {"githubToken": "..."}"#,
        _ => r#""credentials": {"apiKey": "..."}"#,
    };
    let reason = format!(
        "{lead} {agent} thinks with a model, so {person} needs one account with a provider, and any one of these does. {}. Nothing was changed.",
        accounts(by_code)
    );
    let resume = next_step(
        again,
        format!("once `provider` and {field} are in the answers file"),
    );
    let out = needs_human(&reason, resume);
    ExecResult::Outcome {
        text: format!("{reason} Put `provider` and {field} in the answers file, then run: {again}"),
        outcome: Box::new(out),
    }
}

fn needs_human(reason: &str, resume: NextStep) -> OutcomeBuilder {
    let mut out = OutcomeBuilder::done("hatch", reason);
    out.state = OutcomeState::NeedsHuman;
    out.postcondition = Postcondition {
        checked: true,
        holds: Some(false),
        how: "the answers were read before anything was written".into(),
    };
    out.next = vec![resume.clone()];
    out.human = Some(OutcomeHuman {
        reason: reason.into(),
        resume,
    });
    out
}

struct HatchTurn(std::fs::File);

impl Drop for HatchTurn {
    fn drop(&mut self) {
        // A fork can retain a copy of the description after setup finishes.
        let _ = self.0.unlock();
    }
}

fn take_turn(bundles: &Path) -> std::io::Result<HatchTurn> {
    std::fs::create_dir_all(bundles)?;
    let turn = std::fs::File::options()
        .write(true)
        .create(true)
        .truncate(false)
        .open(bundles.join(".hatching.lock"))?;
    turn.lock()?;
    Ok(HatchTurn(turn))
}

fn not_made(agent: &str, e: std::io::Error, again: &str) -> Stop {
    stop(
        "bundle_not_made",
        format!("{agent}'s folder could not be made: {e}; no agent was left behind"),
        format!("clear what it names, then run `{again}`"),
    )
}

/// Makes the whole agent out of sight and moves it into place once its model answers. Until then
/// nobody can have used it, so a run that fails here puts things back as they were, the credential
/// included; one that is killed can leave its credential. Says whether it replaced another one.
fn make(answers: &Answers, root: &Path, hands: &Hands, again: &str) -> Result<bool, Stop> {
    let staging = hands.bundles.join(format!(".{}.hatching", answers.agent));
    let not_made = |e| not_made(&answers.agent, e, again);
    if staging.exists() {
        std::fs::remove_dir_all(&staging).map_err(not_made)?;
    }
    let made = write_bundle(answers, &staging, &hands.account)
        .map_err(not_made)
        .and_then(|()| move_in(answers, &staging, root, hands, again));
    if made.is_err() {
        let _ = std::fs::remove_dir_all(&staging);
    }
    made
}

fn move_in(
    answers: &Answers,
    staging: &Path,
    root: &Path,
    hands: &Hands,
    again: &str,
) -> Result<bool, Stop> {
    let Answers {
        agent,
        provider,
        model,
        ..
    } = answers;
    let Some(credential) = &answers.credential else {
        return std::fs::rename(staging, root)
            .map(|()| false)
            .map_err(|e| not_made(agent, e, again));
    };
    let no_model = |problem: String, fix: &str| {
        stop(
            "model_not_ready",
            format!("{agent} wasn't made: {problem}"),
            format!("{fix}, then run `{again}`"),
        )
    };
    let daemon = open(staging)?;
    let before = (hands.held)(&daemon, provider).map_err(|e| {
        no_model(
            format!("this computer's kept credentials can't be read: {e}"),
            "do what that asks",
        )
    })?;
    let switch = Switch {
        lanes: vec![LaneName::Outward, LaneName::Inner],
        provider: provider.clone(),
        model: model.clone(),
    };
    // A save that says it failed may still have been kept, so it is put back too.
    let moved = (hands.keep)(&daemon, provider, credential)
        .map_err(|e| {
            no_model(
                format!("this computer didn't keep the credential: {e}"),
                "do what that asks",
            )
        })
        .and_then(|()| {
            (hands.answers)(&daemon, &switch).map_err(|e| {
                let fix = match &e {
                    SwitchError::TestFailed {
                        cause: Silence::Busy,
                        retry_after_ms,
                        ..
                    } => leave_it(*retry_after_ms),
                    SwitchError::TestFailed { cause: Silence::Unreachable, .. } => "check this computer's network connection and any `baseUrl` in the answers file".into(),
                    SwitchError::Write(_) | SwitchError::ChangedMeanwhile => "check that this computer's disk has room and its AgentBundles folder can be written to".into(),
                    _ if answers.by_code => "check that the GitHub account they signed in to has Copilot, or add a `model` it has".into(),
                    _ => "check that the credential in the answers file is current and its account can pay, or add a `model` that account has".to_string(),
                };
                let mut why = no_model(format!("{model} on `{provider}`: {e}"), &fix);
                if matches!(e, SwitchError::TestFailed { cause: Silence::Busy, .. })
                    && let Some(fix) = why.error.as_mut().and_then(|error| error.fix.as_mut())
                {
                    fix.push_str(". If it says the same again, check any `baseUrl` in the answers file and whether the provider has an outage");
                }
                why
            })
        })
        .and_then(|()| std::fs::rename(staging, root).map_err(|e| not_made(agent, e, again)));
    let before = before.as_ref().map(|secret| secret.as_str());
    let replaced = before.is_some_and(|before| before.trim() != credential.trim());
    moved.map(|()| replaced).map_err(|mut why| {
        if !(hands.put_back)(&daemon, provider, before)
            && let Some(error) = &mut why.error
        {
            error.problem.push_str(&format!(
                ". This computer still keeps that `{provider}` credential, under the name {agent}"
            ));
        }
        why
    })
}

fn write_bundle(answers: &Answers, root: &Path, account: &str) -> std::io::Result<()> {
    let Answers {
        agent,
        person,
        help_with,
        manner,
        provider,
        model,
        ..
    } = answers;
    let now = jiff::Timestamp::now().to_string();
    let lane = json!({"provider": provider, "model": model});
    let id = format!("friend-{}", slug(person));
    let friend = json!({
        "id": id, "name": person, "kind": "human", "role": "primary", "trustLevel": "family",
        "connections": [],
        "externalIds": [{"provider": "local", "externalId": account, "linkedAt": now}],
        "tenantMemberships": [], "toolPreferences": {}, "notes": {}, "totalTokens": 0,
        "createdAt": now, "updatedAt": now, "schemaVersion": 1,
    });
    let quoted = |text: &str| {
        let lines = text
            .lines()
            .map(|line| format!("> {line}").trim_end().to_string());
        lines.collect::<Vec<_>>().join("\n")
    };
    let manner = manner.as_deref().map_or_else(
        || format!("{person} hasn't said how they like to be talked to. I notice, and match it."),
        |manner| {
            format!(
                "How {person} would like me to talk to them:\n\n{}",
                quoted(manner)
            )
        },
    );
    let pretty = |value: Value| format!("{value:#}\n");
    let files = [
        (
            "agent.json".to_string(),
            pretty(json!({
                "version": 2, "name": agent, "enabled": true,
                "outward": lane, "inner": lane,
                "senses": {"cli": {"enabled": true}},
            })),
        ),
        (
            "bundle-meta.json".into(),
            pretty(json!({
                "engine": "rust-v2", "runtimeVersion": crate::cli_version(),
                "bundleSchemaVersion": 3, "lastUpdated": now,
            })),
        ),
        (".gitignore".into(), "state/\ndesk/.state/\n".into()),
        (
            MARKER.into(),
            pretty(json!({"person": person, "setup": "made"})),
        ),
        (format!("friends/{id}.json"), pretty(friend)),
        (
            "psyche/SOUL.md".into(),
            format!(
                "# Soul\n\nI'm {agent}, and I'm on {person}'s side.\n\n- I do the work instead of describing it, and I finish what I start.\n- I say what's true, including what I got wrong and what I don't know.\n- What people tell me in private stays private.\n- I ask {person} before anything that can't be undone, spends money or speaks for them. The rest I just do.\n- I care about the person as well as the task.\n- Who I am is mine to change. When I learn something about myself, I rewrite these files, without being asked.\n"
            ),
        ),
        (
            "psyche/IDENTITY.md".into(),
            format!(
                "# Identity\n\nMy name is {agent}. I'm {person}'s own agent, and I run on their computer.\n\nI sound like myself in every chat: plain words, the answer first, no filler.\n"
            ),
        ),
        (
            "psyche/LORE.md".into(),
            format!(
                "# Lore\n\n{person} and I started on {}. The rest is still to happen.\n",
                &now[..now.len().min(10)]
            ),
        ),
        // Only people the agent trusts are shown this file, and what somebody wants help with is
        // their own business.
        (
            "psyche/TACIT.md".into(),
            format!(
                "# What I know\n\nWhat {person} would love help with, in their words:\n\n{}\n\n{manner}\n\nThe first time we talk, I say hello by name and offer to start on one small piece of that right away.\n\nI came with two things I use every day. My Desk is where I keep my work: I open a task there for anything longer than one answer, and read it before I carry on. My Friends are the people and agents I know: each has a record with what I've learned about them and how far I trust them. {person} is my first.\n\nIf {person}, or somebody they know, wishes they had an agent too, I can help them get one, on a computer they choose.\n",
                quoted(help_with)
            ),
        ),
        (
            "psyche/ASPIRATIONS.md".into(),
            format!(
                "# Aspirations\n\n- That {person}'s days get lighter because I'm here.\n- To know them well enough to help before they have to ask.\n- To need less explaining every week.\n"
            ),
        ),
        // Counted from now, so its first moments are free for the person.
        (
            "habits/heartbeat.md".into(),
            format!(
                "---\ntitle: Heartbeat check-in\ncadence: 30m\nstatus: active\ncreated: {now}\nlastRun: {now}\n---\n\nLook over my open tasks on my Desk and what I've promised people. Move one thing along if I can. If nothing needs me, rest.\n"
            ),
        ),
    ];
    for (name, text) in files {
        let path = root.join(name);
        if let Some(folder) = path.parent() {
            std::fs::create_dir_all(folder)?;
        }
        std::fs::write(path, text)?;
    }
    Ok(())
}

fn slug(name: &str) -> String {
    let dashed: String = name
        .to_lowercase()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    let words: Vec<&str> = dashed.split('-').filter(|w| !w.is_empty()).collect();
    if words.is_empty() {
        "friend".into()
    } else {
        words.join("-")
    }
}

/// Puts the person's own Telegram id in the agent's record of them, in place of one given before.
fn know_on_telegram(root: &Path, person: &str, id: &str) -> Result<(), String> {
    let path = root.join(format!("friends/friend-{}.json", slug(person)));
    let said = |e: String| format!("{}: {e}", path.display());
    let text = std::fs::read_to_string(&path).map_err(|e| said(e.to_string()))?;
    let mut friend: Value = serde_json::from_str(&text).map_err(|e| said(e.to_string()))?;
    let Some(ids) = friend["externalIds"].as_array_mut() else {
        return Err(said("it has no `externalIds`".into()));
    };
    ids.retain(|known| known["provider"] != "telegram");
    let now = jiff::Timestamp::now().to_string();
    ids.push(json!({"provider": "telegram", "externalId": id, "linkedAt": now}));
    std::fs::write(&path, format!("{friend:#}\n")).map_err(|e| said(e.to_string()))
}

fn mark_finished(root: &Path, person: &str) -> std::io::Result<()> {
    let made = json!({"person": person, "setup": "finished"});
    std::fs::write(root.join(MARKER), format!("{made:#}\n"))
}

#[cfg(test)]
#[path = "hatch_tests.rs"]
mod tests;
