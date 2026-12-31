//! An agent's channels on its next computer. The computer that has a channel keeps what it takes
//! in the agent's vault ([`keep`]), and `ouro-v2 senses --bring` sets it up from that on another one.

use super::*;
use ouro_core::telemetry::{Level, TelemetryEvent};
use ouro_vault::AgentVault;
use std::cell::Cell;
use std::collections::BTreeMap;
use std::sync::{Arc, Weak};
use zeroize::Zeroizing;

/// The channels that move with an agent. A2A stays, since its address belongs to its computer.
const CHANNELS: [&Channel; 5] = [&TELEGRAM_BOT, &MESSAGES, &mail::MAIL, &TEAMS, &voice::VOICE];
/// 60 s: Claude 12-28, a channel is set up long before its computer is replaced; a guess.
const LOOK: Duration = Duration::from_secs(60);
/// 10 min: Claude 12-28, a locked vault waits for a person, so asking often is no use; a guess.
const RETRY: Duration = Duration::from_secs(600);
/// 2 min: Claude 12-28, what the daemon gives its vault too; a guess.
const VAULT: Duration = Duration::from_secs(120);
/// 30 s: Claude 12-28, a lookup takes well under a second unless macOS is asking somebody; a guess.
const KEYCHAIN: Duration = Duration::from_secs(30);
/// What each job starts with before its channel's own options: its program, the daemon's socket
/// and its token.
const COMMON: usize = 5;

pub(super) type Records = BTreeMap<&'static str, Value>;

/// Runs something with a channel on this computer.
pub(super) type On<'a> = &'a dyn Fn(&'static Channel, &mut dyn FnMut(&Connect));

/// How a person starts [`bring`].
pub(super) fn command(bundle: &Path) -> String {
    format!("ouro-v2 senses --bring --agent {}", agent_word(bundle))
}

/// Keeps the vault's copy of each channel this computer has, for as long as `daemon` lives.
pub(crate) fn keep(daemon: &Arc<Daemon>) {
    if !cfg!(target_os = "macos") {
        return;
    }
    let daemon = Arc::downgrade(daemon);
    let _ = std::thread::Builder::new()
        .name("ouro-channels".into())
        .spawn(move || watch(&daemon));
}

fn watch(daemon: &Weak<Daemon>) {
    let mut saved: BTreeMap<&str, u64> = BTreeMap::new();
    let mut retry: BTreeMap<&str, Instant> = BTreeMap::new();
    let mut told: BTreeMap<&str, String> = BTreeMap::new();
    loop {
        for channel in CHANNELS {
            let Some(now) = daemon.upgrade() else {
                return;
            };
            if retry.get(channel.id).is_some_and(|at| Instant::now() < *at) {
                continue;
            }
            let Some(vault) = AgentVault::of(now.bundle().root()) else {
                continue;
            };
            let senses = now.senses_snapshot(None);
            let mut sense = senses["senses"].as_array().into_iter().flatten();
            let sense = sense.find(|s| s["id"] == channel.id);
            let last = saved.get(channel.id).copied();
            let due = on_this(&now, channel, String::new(), |here| {
                here.due(sense.unwrap_or(&Value::Null), last)
            });
            // A slow vault must not hold up a daemon that stops.
            drop(now);
            let Some((changed, record)) = due else {
                continue;
            };
            let done = record.and_then(|record| match record {
                Some(record) => vault
                    .within(VAULT, move |vault| save(vault, channel.id, &record))
                    .map_err(|e| e.to_string()),
                None => Ok(()),
            });
            match done {
                Ok(()) => {
                    saved.insert(channel.id, changed);
                    retry.remove(channel.id);
                    told.remove(channel.id);
                }
                Err(why) => {
                    retry.insert(channel.id, Instant::now() + RETRY);
                    if told.get(channel.id) == Some(&why) {
                        continue;
                    }
                    if let Some(daemon) = daemon.upgrade() {
                        let now = daemon.clock().now_ms();
                        let event =
                            TelemetryEvent::new("daemon", "channel_not_in_vault", Level::Warn, now);
                        let event = event.attr("sense", channel.id).attr("error", why.clone());
                        daemon.telemetry_sink().emit(event);
                    }
                    told.insert(channel.id, why);
                }
            }
        }
        std::thread::sleep(LOOK);
    }
}

/// Saves `record`, unless the vault has one another computer made later. One from before records
/// said whose they are is replaced by the same one that does.
pub(super) fn save(
    vault: &AgentVault,
    sense: &str,
    record: &Value,
) -> Result<(), ouro_vault::VaultError> {
    let at = |record: &Value| record["changed"].as_u64();
    let older = |kept: &str| {
        let kept = serde_json::from_str::<Value>(kept).ok();
        kept.is_none_or(|kept| {
            let says_whose = kept["machine"].is_null() && !record["machine"].is_null();
            at(&kept) < at(record) || (at(&kept) == at(record) && says_whose)
        })
    };
    vault.save_channel(sense, &Zeroizing::new(record.to_string()), &older)
}

/// What became of one channel.
#[derive(Clone)]
pub(super) struct Brought {
    sense: &'static str,
    state: &'static str,
    text: String,
    fix: Option<String>,
    /// What a person still has to do on the computer it came from.
    warning: Option<String>,
}

impl Brought {
    fn new(channel: &Channel, state: &'static str, text: String) -> Self {
        Self {
            sense: channel.id,
            state,
            text,
            fix: None,
            warning: None,
        }
    }

    fn stopped(channel: &Channel, (problem, fix): Stop) -> Self {
        Self {
            fix: Some(fix),
            ..Self::new(channel, "needs_you", problem)
        }
    }

    fn of(channel: &Channel, did: Result<ExecResult, Stop>) -> Self {
        match did {
            Err(stop) => Self::stopped(channel, stop),
            Ok(ExecResult::Outcome { outcome, text }) => match outcome.error {
                Some(error) => {
                    let fix = error.fix.unwrap_or_default();
                    Self::stopped(channel, (error.problem, fix))
                }
                None if outcome.state == OutcomeState::Queued => {
                    Self::new(channel, "restarting", text)
                }
                // Only a person can point a bot in Azure, and nothing here shows that it is done.
                None if channel.id == "teams" => Self::stopped(
                    channel,
                    (
                        "it is connected here, and Microsoft may still send its messages elsewhere"
                            .into(),
                        text,
                    ),
                ),
                None => Self::new(channel, "here", text),
            },
            Ok(_) => Self::new(channel, "here", String::new()),
        }
    }
}

/// Sets up on this computer every channel the agent has on, from what its vault keeps. A channel's
/// old computer has to have said that the agent stopped there, or a person that it is lost.
pub(crate) fn bring(daemon: &Daemon) -> ExecResult {
    if !cfg!(target_os = "macos") {
        let problem = "this sets up launchd jobs, so it only works on a Mac";
        let fix = "docs/migrations/v1-to-v2-cutover.md in ourostack/ouroboros says how to run a channel under this system's own service manager";
        return reply(
            failure("senses", "sense_connect_failed", problem.into(), fix.into()),
            String::new(),
        );
    }
    let bundle = daemon.bundle().root();
    let senses = &daemon.bundle().agent.senses;
    let on = |channel: &&Channel| senses.get(channel.id).is_some_and(|s| s.enabled);
    let wanted: Vec<&'static Channel> = CHANNELS.into_iter().filter(on).collect();
    let records = |senses: Vec<&'static str>| {
        let word = agent_word(bundle);
        let vault = AgentVault::of(bundle).ok_or_else(|| {
            (
                "this agent has no vault, so its channels' secrets are on its old computer alone"
                    .to_string(),
                format!("connect each one here, such as `ouro connect telegram --agent {word}`"),
            )
        })?;
        let read = vault.within(VAULT, move |vault| {
            let mut all = Vec::new();
            for sense in senses {
                all.extend(vault.channel(sense)?.map(|kept| (sense, kept)));
            }
            Ok(all)
        });
        let read = read.map_err(|e| {
            (
                format!("the agent's vault, which keeps its channels, can't be read: {e}"),
                format!(
                    "if it is locked, run `ouro vault unlock --agent {word}`; then run `{}` again",
                    command(bundle)
                ),
            )
        })?;
        Ok(readable(read))
    };
    let on = |channel: &'static Channel, what: &mut dyn FnMut(&Connect)| {
        on_this(daemon, channel, String::new(), |here| what(here));
    };
    told(
        &daemon.bundle().agent.name,
        bundle,
        bring_to(&on, &wanted, &records),
    )
}

fn readable(read: Vec<(&'static str, Zeroizing<String>)>) -> Records {
    let read = read.into_iter();
    let read = read.filter_map(|(sense, kept)| Some((sense, serde_json::from_str(&kept).ok()?)));
    read.filter(|(_, record): &(_, Value)| record["version"] == 1)
        .collect()
}

/// Sets each channel up, then restarts the agent once for all of them, then sees each one work.
pub(super) fn bring_to(
    on: On,
    wanted: &[&'static Channel],
    records: &dyn Fn(Vec<&'static str>) -> Result<Records, Stop>,
) -> Result<Vec<Brought>, Stop> {
    let later = RefCell::new(None);
    // The channels share one wait for the other machines' word.
    let began = Cell::new(Instant::now());
    let with = |channel: &'static Channel, what: &mut dyn FnMut(&Connect)| {
        on(channel, &mut |here| {
            what(&Connect {
                asked: String::new(),
                bringing: Some(&later),
                hears_limit: here.hears_limit.saturating_sub(began.get().elapsed()),
                ..*here
            });
        });
    };
    let mut all = Vec::new();
    let mut to_do = Vec::new();
    for channel in wanted.iter().copied() {
        with(channel, &mut |here| match here.sense() {
            Some(sense) if sense["connected"] == true => all.push(here.already(&sense)),
            _ => to_do.push(channel),
        });
    }
    if to_do.is_empty() {
        return Ok(all);
    }
    let records = records(to_do.iter().map(|channel| channel.id).collect())?;
    let mut set_up = Vec::new();
    for channel in to_do {
        with(channel, &mut |here| {
            let now = here.bring(records.get(channel.id));
            match now.state {
                "restarting" => set_up.push((channel, now)),
                _ => all.push(now),
            }
        });
    }
    let ready = later.take();
    let (Some((first, _)), Some(ready)) = (set_up.first(), ready) else {
        all.extend(set_up.into_iter().map(|(_, now)| now));
        return Ok(all);
    };
    let mut restarted = Ok(true);
    with(first, &mut |here| restarted = here.restarted(&ready));
    began.set(Instant::now());
    for (channel, waits) in set_up {
        with(channel, &mut |here| {
            let mut now = match &restarted {
                Ok(true) => waits.clone(),
                Ok(false) => match here.listens() {
                    Ok(()) => {
                        let record = records.get(channel.id).unwrap_or(&Value::Null);
                        here.brought(record)
                    }
                    Err(stop) => Brought::stopped(channel, stop),
                },
                Err(problem) => Brought::stopped(channel, (problem.clone(), here.again())),
            };
            // It is set up here whatever came after, and the next run finds it here already.
            now.warning = now.warning.or_else(|| waits.warning.clone());
            all.push(now);
        });
    }
    Ok(all)
}

pub(super) fn told(agent: &str, bundle: &Path, brought: Result<Vec<Brought>, Stop>) -> ExecResult {
    let brought = match brought {
        Ok(brought) => brought,
        Err((problem, fix)) => {
            let out = failure("senses", "sense_connect_failed", problem, fix);
            return reply(out, String::new());
        }
    };
    let warning = |b: &Brought| {
        let warning = b.warning.as_deref();
        warning.map_or_else(String::new, |w| format!(" {w}"))
    };
    let lines = brought.iter().map(|b| match &b.fix {
        Some(fix) => format!(
            "{}: {}. To fix it: {}.{}",
            b.sense,
            b.text,
            fix.trim_end_matches('.'),
            warning(b)
        ),
        None => format!("{}: {}{}", b.sense, b.text, warning(b)),
    });
    let mut text = lines.collect::<Vec<_>>().join("\n");
    if brought.is_empty() {
        text = format!("`{agent}` has no channels to bring.");
    }
    let is = |state: &str| brought.iter().any(|b| b.state == state);
    let mut out = OutcomeBuilder::done("senses", &text);
    out.target = Some(AxRef {
        kind: "agent".into(),
        id: agent.into(),
        name: None,
    });
    out.findings = brought.iter().any(|b| b.fix.is_some());
    out.postcondition = Postcondition {
        checked: !is("restarting"),
        holds: (!is("restarting")).then_some(brought.iter().all(|b| b.state == "here")),
        how: "whether every channel is connected here and says it works".into(),
    };
    if is("restarting") {
        out.state = OutcomeState::Queued;
    }
    if out.findings || is("restarting") || is("elsewhere") {
        out.next = vec![next_step(command(bundle), "bring what isn't here yet")];
    }
    let channels = brought.iter().map(|b| {
        json!({"sense": b.sense, "state": b.state, "text": b.text, "fix": b.fix,
            "warning": b.warning})
    });
    out.data = Some(json!({"channels": channels.collect::<Vec<_>>()}));
    reply(out, text)
}

fn came_from(record: &Value) -> String {
    let name = record["machine"]["name"].as_str();
    let name = name.filter(|name| !name.is_empty());
    name.unwrap_or("the computer it came from").into()
}

impl Connect<'_> {
    /// When this computer's channel last changed and what the vault should keep of it, when that
    /// is newer than `saved`. One that doesn't work is no use to another computer.
    pub(super) fn due(
        &self,
        sense: &Value,
        saved: Option<u64>,
    ) -> Option<(u64, Result<Option<Value>, String>)> {
        let changed = self.changed()?;
        let status = sense["health"]["status"].as_str().unwrap_or_default();
        let works = sense["connected"] == true && !["error", "needs_config"].contains(&status);
        (saved != Some(changed) && works).then(|| (changed, self.record(changed)))
    }

    /// When its job, or who its mail may go to, was last written.
    fn changed(&self) -> Option<u64> {
        let at = |file: PathBuf| {
            let at = std::fs::metadata(file).ok()?.modified().ok()?;
            let at = at.duration_since(std::time::UNIX_EPOCH).ok()?;
            u64::try_from(at.as_millis()).ok()
        };
        let job = at(self.plist())?;
        Some(match self.channel.id {
            "mail" => at(self.policy_file()).map_or(job, |policy| job.max(policy)),
            _ => job,
        })
    }

    /// The secrets the job here reads.
    fn accounts(&self) -> Vec<String> {
        let mail = || {
            let server = self.option("--work-substrate-url").unwrap_or_default();
            let keys = self.options_named("--private-key-id");
            let keys = keys.iter().map(|id| mail::key_account(id));
            std::iter::once(mail::token_account(&server))
                .chain(keys)
                .collect()
        };
        match self.channel.id {
            "telegram" => vec![ACCOUNT.into()],
            "imessage" => vec![PASSWORD.into()],
            "teams" => vec![SECRET.into()],
            "voice" => vec![voice::TWILIO_ACCOUNT.into(), voice::OPENAI_ACCOUNT.into()],
            _ => mail(),
        }
    }

    /// What another computer needs to have this channel; `None` for a job somebody set up by hand.
    fn record(&self, changed: u64) -> Result<Option<Value>, String> {
        if self.nothing_else_listens().is_err() {
            return Ok(None);
        }
        let job = self.job_options();
        let service = format!("ouroboros-v2.{}", self.agent);
        let mut secrets = serde_json::Map::new();
        for account in self.accounts() {
            let secret = self.kept_here(&service, &account)?;
            let secret = secret.ok_or_else(|| format!("{account} is not in the login keychain"))?;
            secrets.insert(account, secret.into());
        }
        let mut record = json!({"version": 1, "sense": self.channel.id, "changed": changed,
            "options": job.get(COMMON..).unwrap_or_default(), "secrets": secrets});
        if let Some((id, name)) = (self.machine)() {
            record["machine"] = json!({"id": id, "name": name});
        }
        if self.channel.id == "mail" {
            let policy = std::fs::read_to_string(self.policy_file());
            let policy = policy.map_err(|e| format!("can't read who it may write to: {e}"))?;
            record["policy"] = serde_json::from_str(&policy)
                .map_err(|e| format!("can't read who it may write to: {e}"))?;
        }
        if self.channel.id == "imessage" {
            let server = self.option("--server-url").unwrap_or_default();
            let password = record["secrets"][PASSWORD].as_str().unwrap_or_default();
            let texts = BlueBubbles {
                server: &server,
                password,
            };
            let account = texts.ask("GET", "icloud/account", None);
            let account = account.map_err(|(_, e)| format!("BlueBubbles did not answer: {e}"))?;
            record["account"] = json!(address_of(&account));
        }
        Ok(Some(record))
    }

    fn kept_here(&self, service: &str, account: &str) -> Result<Option<String>, String> {
        let end = Instant::now() + KEYCHAIN;
        self.keychain.get_before(service, account, end)
    }

    fn already(&self, sense: &Value) -> Brought {
        let status = sense["health"]["status"].as_str().unwrap_or_default();
        if ["error", "needs_config"].contains(&status) {
            let detail = sense["health"]["detail"].as_str();
            let detail = detail.unwrap_or("it reports an error");
            return Brought::stopped(self.channel, self.stuck(detail));
        }
        let text = match self.channel.id {
            "teams" => {
                "it is connected here already. Messages reach it once the bot's address in Azure leads here."
            }
            _ => "it works here already.",
        };
        Brought::new(self.channel, "here", text.into())
    }

    /// Sets this channel up from `record`, unless another computer has it.
    fn bring(&self, record: Option<&Value>) -> Brought {
        let channel = self.channel;
        // This can wait for the other machines' word, so nothing is judged before it.
        let holder = match self.elsewhere() {
            Err(stop) => return Brought::stopped(channel, stop),
            Ok(holder) => holder,
        };
        let again = command(self.bundle);
        if let Some(Holder { machine, seen_s }) = holder.filter(|h| !h.silent()) {
            // Within a minute is what a machine that runs always is.
            let heard = if seen_s > 60 {
                format!(" (last heard from {} ago)", minutes(seen_s))
            } else {
                String::new()
            };
            let stays = format!("it stays on {machine}, which has it now{heard}.");
            let text = match record {
                Some(_) => format!(
                    "{stays} To move it here, {}. Then run `{again}` here.",
                    self.leave()
                ),
                None => format!("{stays} To move it here, {}.", self.save_first()),
            };
            return Brought::new(channel, "elsewhere", text);
        }
        // Whatever the vault says it came from, so also when that is this computer.
        let had = (self.may_have)(channel.id);
        let mut others = had.into_iter().filter(|had| !had.stopped);
        if let Some(copies::Had { machine, name, .. }) = others.next() {
            let mut text = self.may_run(&machine, &name, record.is_some());
            let too: Vec<_> = others
                .map(|had| format!("{} (`{}`)", had.name, had.machine))
                .collect();
            if !too.is_empty() {
                text = format!("{text} The same goes for {}.", too.join(" and "));
            }
            return Brought::new(channel, "elsewhere", text);
        }
        if let Some(stays) = record.and_then(|record| self.stays(record)) {
            return Brought::new(channel, "elsewhere", stays);
        }
        let Some(record) = record else {
            let by_hand = self.command();
            let old = self.stopped_on(None);
            let fix = if let Some(last) = old.first() {
                // Started on one only, since each would answer. The line deletes what the vault's
                // copy is made from, so it comes second.
                format!(
                    "on {}, start the agent again with `ouro-v2 up --agent {}`, run `ouro update`, wait two minutes, and run `{again}` here again. Or set it up here by hand: on {}, paste this in Terminal, or both could answer the same person once `{}` runs there again: `{}`. Then run `{by_hand}` here",
                    last,
                    agent_word(self.bundle),
                    old.join(" and on "),
                    self.agent,
                    self.unload()
                )
            } else {
                format!(
                    "run `{by_hand}` here, or run `ouro update` on the computer that had it, wait two minutes, and run `{again}` here again"
                )
            };
            let problem = "the agent's vault doesn't have it yet";
            return Brought::stopped(channel, (problem.into(), fix));
        };
        self.brought(record)
    }

    /// Why the channel stays with the computer `record` came from, and what a person can do, when
    /// nothing says that the agent stopped there.
    fn stays(&self, record: &Value) -> Option<String> {
        let (agent, again) = (self.agent, command(self.bundle));
        let by_hand = self.command();
        let machine = &record["machine"];
        let told = |key: &str| machine[key].as_str().filter(|s| !s.is_empty());
        let Some(id) = told("id") else {
            return Some(format!(
                "it stays on the computer it came from, because the vault doesn't say which one that is, and both could answer the same person. If `{agent}` still runs there, run `ouro update` there, wait two minutes and run `{again}` here. If it doesn't, but that computer still works, paste this in Terminal there: `{}`. Then run `{by_hand}` here.",
                self.unload()
            ));
        };
        let name = told("name").unwrap_or(id);
        match self.stands(record)? {
            Standing::Stopped | Standing::Lost => None,
            Standing::MayRun => Some(self.may_run(id, name, true)),
            Standing::NeverHeard => Some(format!(
                "it stays on {name}, because `{agent}` never heard from that computer here, so nothing can say whether it still runs there, and both could answer the same person. If that computer still works, {}. Then run `{by_hand}` here.",
                self.leave()
            )),
        }
    }

    /// Why the channel stays with a machine that never said the agent stopped there. `kept` is
    /// whether the vault has the channel.
    fn may_run(&self, id: &str, name: &str, kept: bool) -> String {
        let agent = self.agent;
        let (works, then) = if kept {
            (self.leave(), command(self.bundle))
        } else {
            (self.save_first(), self.command())
        };
        let lost = format!(
            "If it is gone for good, tell `{agent}` in a chat to declare the machine `{name}` lost (its id is `{id}`)"
        );
        let end = if kept {
            format!("{lost}. Then run `{then}` here.")
        } else {
            format!("{lost}, and then run `{then}` here.")
        };
        format!(
            "it stays on {name}, because nothing here says that `{agent}` stopped there, and both could answer the same person. If that computer still works, {works}. {end}"
        )
    }

    /// What gets a channel into the vault from the computer that has it. Its job there is what
    /// the vault's copy is made from, so [`Self::leave`] has to wait for that.
    fn save_first(&self) -> String {
        format!(
            "run `ouro update` there first, wait two minutes so the agent's vault has this channel, and run `{}` here again, which then says how to move it. If it says this again, the vault can't keep that setup: run `ouro-v2 down --agent {}` there, paste this in Terminal there: `{}`, and run `{}` here",
            command(self.bundle),
            agent_word(self.bundle),
            self.unload(),
            self.command()
        )
    }

    /// What makes another computer let go of this channel: it stops the agent, which an older
    /// build may not say here, and ends the channel's job. Later runs may not know to say so.
    fn leave(&self) -> String {
        format!(
            "run `ouro update` and then `ouro-v2 down --agent {}` there, and paste this in Terminal there: `{}`",
            agent_word(self.bundle),
            self.unload()
        )
    }

    /// What ends this channel's job on another computer for good. launchd keeps a loaded job
    /// running without its file, and loads the file again at the next login.
    fn unload(&self) -> String {
        let label = self.label();
        format!("launchctl bootout gui/$UID/{label}; rm -f ~/Library/LaunchAgents/{label}.plist")
    }

    /// The computers this channel's job may still be on though the agent stopped there, without
    /// the one `record` came from.
    fn stopped_on(&self, record: Option<&Value>) -> Vec<String> {
        let from = record.and_then(|record| record["machine"]["id"].as_str());
        let had = (self.may_have)(self.channel.id).into_iter();
        had.filter(|had| had.stopped && from != Some(&had.machine))
            .map(|had| had.name)
            .collect()
    }

    /// Sets this channel up from `record`, and warns of every computer that had it: `down` there
    /// stops the agent, and leaves this channel's job to take it up again.
    fn brought(&self, record: &Value) -> Brought {
        let did = self.from(record);
        // Teams counts as needing a person even when it is set up.
        let set_up =
            matches!(&did, Ok(ExecResult::Outcome { outcome, .. }) if outcome.error.is_none());
        let mut brought = Brought::of(self.channel, did);
        let from = self.stands(record).filter(|s| *s != Standing::Lost);
        let mut old: Vec<_> = from.map(|_| came_from(record)).into_iter().collect();
        old.extend(self.stopped_on(Some(record)));
        if set_up && !old.is_empty() {
            brought.warning = Some(format!(
                "On {}, paste this in Terminal: `{}`. Without it, both could answer the same person once `{}` runs there again, such as after a login.",
                old.join(" and on "),
                self.unload(),
                self.agent
            ));
        }
        brought
    }

    /// What is known of the computer `record` came from; `None` when that is this one.
    fn stands(&self, record: &Value) -> Option<Standing> {
        let since = record["changed"].as_u64().unwrap_or(u64::MAX);
        let id = record["machine"]["id"].as_str().unwrap_or_default();
        let here = (self.machine)().is_some_and(|(here, _)| here == id);
        (!here).then(|| (self.standing)(id, since))
    }

    fn from(&self, record: &Value) -> Result<ExecResult, Stop> {
        let service = format!("ouroboros-v2.{}", self.agent);
        let set_up = self.plist().exists();
        let secret = |account: &str| {
            // Someone may have given this computer a newer one since.
            let here = match set_up {
                true => self.kept_here(&service, account).map_err(|e| {
                    (
                        format!("the login keychain can't be used: {e}; nothing was changed"),
                        format!(
                            "unlock the login keychain, then run `{}`",
                            command(self.bundle)
                        ),
                    )
                })?,
                false => None,
            };
            let kept = || record["secrets"][account].as_str().map(str::to_string);
            let secret = here.or_else(kept);
            secret.ok_or_else(|| {
                (
                    "what the vault keeps of it is not whole; nothing was changed".to_string(),
                    format!("run `{}`", self.command()),
                )
            })
        };
        let options: Vec<&str> = record["options"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect();
        let all = |name: &str| {
            let pairs = options.windows(2).filter(|pair| pair[0] == name);
            pairs.map(|pair| pair[1]).collect::<Vec<_>>()
        };
        let option = |name: &str| all(name).first().copied();
        let listen = option("--listen").unwrap_or_default();
        match self.channel.id {
            "telegram" => self.telegram(&secret(ACCOUNT)?),
            "imessage" => {
                let server = option("--server-url");
                let password = secret(PASSWORD)?;
                self.same_account(record, server.unwrap_or(BLUEBUBBLES), &password)?;
                self.imessage(&password, server, listen)
            }
            "teams" => {
                let tenants = all("--allowed-tenant").join(" ");
                let bot = Bot {
                    app_id: option("--app-id"),
                    tenant: Some(&tenants),
                    listen,
                    public: None,
                };
                self.teams(&secret(SECRET)?, &bot)
            }
            "voice" => {
                let line = Line {
                    account: option("--twilio-account-sid"),
                    listen,
                    public: option("--public-base-url"),
                    number: None,
                    voice: option("--voice"),
                    // A line that had none comes as it was, not as a new one.
                    speech_model: option("--speech-model").or((!set_up).then_some("none")),
                };
                let given = json!({"twilioToken": secret(voice::TWILIO_ACCOUNT)?,
                    "openaiKey": secret(voice::OPENAI_ACCOUNT)?});
                // It may need another address here, which only `ouro connect` takes.
                let here = Connect {
                    asked: line.flags(),
                    bringing: self.bringing.filter(|_| !set_up),
                    ..*self
                };
                here.voice(&given.to_string(), &line)
            }
            _ => {
                let server = option("--work-substrate-url").unwrap_or_default();
                let mut keys = serde_json::Map::new();
                for id in all("--private-key-id") {
                    keys.insert(id.into(), secret(&mail::key_account(id))?.into());
                }
                let given = json!({"token": secret(&mail::token_account(server))?,
                    "privateKeys": keys, "autonomousSendPolicy": record["policy"]});
                let mail = Mail {
                    listen: None,
                    server: Some(server),
                    may_write: None,
                    rotate: false,
                };
                self.mail(&given.to_string(), &mail)
            }
        }
    }

    /// The Messages app here may be somebody else's, and an agent must not get their texts.
    fn same_account(&self, record: &Value, server: &str, password: &str) -> Result<(), Stop> {
        let connect = |first: &str| format!("{first}run `{}`", self.command());
        if parts(server).0 != "http" || !on_this_mac(server) {
            return Err((
                format!("{server} is not a BlueBubbles on this Mac; nothing was changed"),
                connect("open BlueBubbles here, then "),
            ));
        }
        let texts = BlueBubbles { server, password };
        let account = texts
            .ask("GET", "icloud/account", None)
            .map_err(|(status, problem)| match status {
                401 | 403 => (
                    "BlueBubbles on this Mac has another password than the old one had; nothing was changed".into(),
                    connect("copy it from BlueBubbles > Settings here, then "),
                ),
                _ => (
                    format!("BlueBubbles does not answer at {server}: {problem}; nothing was changed"),
                    connect("install and open BlueBubbles here, sign Messages in to the agent's Apple account, then "),
                ),
            })?;
        let (here, was) = (address_of(&account), record["account"].as_str());
        match (here, was) {
            (Some(here), Some(was)) if here.eq_ignore_ascii_case(was) => Ok(()),
            (here, was) => Err((
                format!(
                    "Messages on this Mac is {}'s, and the agent's texts came from {}; nothing was changed",
                    here.as_deref().unwrap_or("an unknown account"),
                    was.unwrap_or("an unknown account")
                ),
                connect(
                    "sign Messages in to the agent's Apple account; or, if this account is the agent's, ",
                ),
            )),
        }
    }
}
