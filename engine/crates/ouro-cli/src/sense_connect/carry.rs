//! An agent's channels on its next computer. The computer that has a channel keeps what it takes
//! in the agent's vault ([`keep`]), and `ouro-v2 senses --bring` sets it up from that on another one.

use super::*;
use ouro_core::telemetry::{Level, TelemetryEvent};
use ouro_vault::AgentVault;
use std::collections::{BTreeMap, BTreeSet};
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

/// [`command`], with a person's word that no other computer runs the agent when it was given.
fn again(bundle: &Path, stopped_there: bool) -> String {
    let word = if stopped_there {
        " --stopped-there"
    } else {
        ""
    };
    command(bundle) + word
}

/// The copies of [`copies::report`], where `gone` marks each that no longer has its channels: one
/// declared lost since it was last heard from, and with `stopped_there`, a person's word that no
/// other computer runs the agent, each that has gone quiet.
pub(super) fn without_gone(
    mut copies: Value,
    stopped_there: bool,
    lost: &BTreeMap<String, u64>,
    now: u64,
) -> Value {
    for copy in copies.as_array_mut().into_iter().flatten() {
        let Some(seen_s) = copy["seen_s_ago"].as_u64() else {
            continue;
        };
        let lost_at = copy["machine"].as_str().and_then(|id| lost.get(id));
        // One heard from again has come back. Its age is in whole seconds.
        let lost = lost_at.is_some_and(|at| now.saturating_sub(seen_s * 1000) <= at + 1000);
        let quiet = seen_s >= copies::SILENT / 1000;
        if copy["here"] != true && (lost || stopped_there && quiet) {
            copy["gone"] = json!(true);
        }
    }
    copies
}

/// The channels that aren't set up on this computer, each with the command that brings it here,
/// where one can.
pub(crate) fn not_set_up(bundle: &Path, senses: &[String]) -> Vec<(String, Option<String>)> {
    let jobs = launchd::defined_senses(&launchd::system, &launchd::agents_dir(), bundle);
    let absent = senses
        .iter()
        .filter(|id| jobs.iter().all(|(s, _)| s != *id));
    let moves = |id: &str| cfg!(target_os = "macos") && CHANNELS.iter().any(|c| c.id == id);
    absent
        .map(|id| (id.clone(), moves(id).then(|| command(bundle))))
        .collect()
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

/// Saves `record`, unless the vault has one another computer made later.
pub(super) fn save(
    vault: &AgentVault,
    sense: &str,
    record: &Value,
) -> Result<(), ouro_vault::VaultError> {
    let at = |record: &Value| record["changed"].as_u64();
    let older = |kept: &str| {
        let kept = serde_json::from_str::<Value>(kept).ok();
        kept.is_none_or(|kept| at(&kept) < at(record))
    };
    vault.save_channel(sense, &Zeroizing::new(record.to_string()), &older)
}

/// What became of one channel.
pub(super) struct Brought {
    sense: &'static str,
    state: &'static str,
    text: String,
    fix: Option<String>,
    /// The other computers that had it.
    was_on: Vec<String>,
}

impl Brought {
    fn new(channel: &Channel, state: &'static str, text: String) -> Self {
        Self {
            sense: channel.id,
            state,
            text,
            fix: None,
            was_on: Vec::new(),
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

/// Sets up on this computer every channel the agent has on, from what its vault keeps.
/// `stopped_there` is a person's word that no other computer runs the agent any more.
pub(crate) fn bring(daemon: &Daemon, stopped_there: bool) -> ExecResult {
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
                    again(bundle, stopped_there)
                ),
            )
        })?;
        Ok(readable(read))
    };
    let on = |channel: &'static Channel, what: &mut dyn FnMut(&Connect)| {
        on_this(daemon, channel, String::new(), |here| {
            let copies = || {
                let now = daemon.clock().now_ms();
                // Without the list, a channel only stays where it may still be.
                let lost = daemon.arc_store().ok();
                let lost = lost.and_then(|store| store.machine_losses().ok());
                let lost = lost.unwrap_or_default();
                without_gone((here.copies)(), stopped_there, &lost, now)
            };
            what(&Connect {
                asked: String::new(),
                copies: &copies,
                stopped_there,
                ..*here
            });
        });
    };
    told(
        &daemon.bundle().agent.name,
        again(bundle, stopped_there),
        bring_to(&on, &wanted, &records),
    )
}

fn readable(read: Vec<(&'static str, Zeroizing<String>)>) -> Records {
    let read = read.into_iter();
    let read = read.filter_map(|(sense, kept)| Some((sense, serde_json::from_str(&kept).ok()?)));
    read.filter(|(_, record): &(_, Value)| record["version"] == 1)
        .collect()
}

/// Sets up each channel that isn't yet, and says which other computers had the ones here now.
pub(super) fn bring_to(
    on: On,
    wanted: &[&'static Channel],
    records: &dyn Fn(Vec<&'static str>) -> Result<Records, Stop>,
) -> Result<Vec<Brought>, Stop> {
    let mut all = set_up_all(on, wanted, records)?;
    for now in &mut all {
        let Some(channel) = wanted.iter().find(|c| c.id == now.sense) else {
            continue;
        };
        on(channel, &mut |here| {
            if now.state != "elsewhere" && here.plist().exists() {
                now.was_on = here.was_on();
            }
        });
    }
    Ok(all)
}

/// Sets each channel up, then restarts the agent once for all of them, then sees each one work.
fn set_up_all(
    on: On,
    wanted: &[&'static Channel],
    records: &dyn Fn(Vec<&'static str>) -> Result<Records, Stop>,
) -> Result<Vec<Brought>, Stop> {
    let later = RefCell::new(None);
    let began = Instant::now();
    let with = |channel: &'static Channel, what: &mut dyn FnMut(&Connect)| {
        on(channel, &mut |here| {
            what(&Connect {
                asked: String::new(),
                bringing: Some(&later),
                // One wait for the other machines' notes serves every channel.
                hears_limit: here.hears_limit.saturating_sub(began.elapsed()),
                brought: true,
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
    for (channel, waits) in set_up {
        with(channel, &mut |here| {
            all.push(match &restarted {
                Ok(true) => Brought::new(channel, waits.state, waits.text.clone()),
                Ok(false) => match here.listens() {
                    Ok(()) => {
                        let record = records.get(channel.id).unwrap_or(&Value::Null);
                        Brought::of(channel, here.from(record))
                    }
                    Err(stop) => Brought::stopped(channel, stop),
                },
                Err(problem) => Brought::stopped(channel, (problem.clone(), here.again())),
            });
        });
    }
    Ok(all)
}

pub(super) fn told(agent: &str, again: String, brought: Result<Vec<Brought>, Stop>) -> ExecResult {
    let brought = match brought {
        Ok(brought) => brought,
        Err((problem, fix)) => {
            let out = failure("senses", "sense_connect_failed", problem, fix);
            return reply(out, String::new());
        }
    };
    let lines = brought.iter().map(|b| match &b.fix {
        Some(fix) => format!(
            "{}: {}. To fix it: {}.",
            b.sense,
            b.text,
            fix.trim_end_matches('.')
        ),
        None => format!("{}: {}", b.sense, b.text),
    });
    let mut text = lines.collect::<Vec<_>>().join("\n");
    if brought.is_empty() {
        text = format!("`{agent}` has no channels to bring.");
    }
    let had = brought.iter().flat_map(|b| &b.was_on).map(String::as_str);
    let had: Vec<&str> = had.collect::<BTreeSet<_>>().into_iter().collect();
    let warning = (!had.is_empty()).then(|| {
        let had = had.join(" and ");
        let job = launchd::label_for(agent);
        let word = shell_word(agent);
        let [daemon, minder] = ["plist", "minder.plist"].map(|end| shell_word(&format!("{job}.{end}")));
        format!(
            "{had} had channels that are set up here now. `ouro-v2 down` stops `{agent}` there only until the next login, and then both would answer. So stop it for good on {had}: run `ouro-v2 down --agent {word}`, then `rm -f ~/Library/LaunchAgents/{daemon} ~/Library/LaunchAgents/{minder}`."
        )
    });
    if let Some(warning) = &warning {
        text += &format!("\n{warning}");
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
        out.next = vec![next_step(again, "bring what isn't here yet")];
    }
    let channels = brought
        .iter()
        .map(|b| json!({"sense": b.sense, "state": b.state, "text": b.text, "fix": b.fix}));
    out.data = Some(json!({"channels": channels.collect::<Vec<_>>(), "warning": warning}));
    reply(out, text)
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

    /// What a person runs to go on with [`bring`].
    pub(super) fn bring_again(&self) -> String {
        again(self.bundle, self.stopped_there)
    }

    /// The other computers whose last note says they have this channel or had it.
    fn was_on(&self) -> Vec<String> {
        let copies = (self.copies)();
        let others = copies.as_array().into_iter().flatten().filter(|c| {
            // One that stopped has closed its senses, and still says what worked there.
            let mut had = ["senses", "senses_worked"]
                .into_iter()
                .filter_map(|of| c[of].as_array())
                .flatten();
            c["here"] == false && had.any(|s| s == self.channel.id)
        });
        others
            .filter_map(|c| c["name"].as_str().map(String::from))
            .collect()
    }

    /// Sets this channel up from `record`, unless another computer has it.
    fn bring(&self, record: Option<&Value>) -> Brought {
        let channel = self.channel;
        let stays = |machine: String| {
            let text = format!(
                "it stays on {machine}, which has it now. Once `{}` no longer runs there, run `{}` again.",
                self.agent,
                command(self.bundle)
            );
            Brought::new(channel, "elsewhere", text)
        };
        // With nothing to set it up from, waiting could only change why it isn't.
        match self.elsewhere(record.is_some()) {
            Err(stop) => return Brought::stopped(channel, stop),
            Ok(Some(holder)) => {
                let silent = holder.silent();
                let Holder {
                    machine,
                    seen_s,
                    worked,
                } = holder;
                let ago = minutes(seen_s);
                let (agent, again) = (self.agent, self.bring_again());
                let word = agent_word(self.bundle);
                let text = if silent {
                    format!(
                        "it stays on {machine}, which was last heard from {ago} ago and never said it stopped, so it may only be asleep. Run `ouro-v2 down --agent {word}` there and `{again}` here 3 minutes later. If no other computer runs `{agent}` any more, run `{again} --stopped-there`."
                    )
                } else {
                    // Within a minute is what a machine that runs always is.
                    let heard = if seen_s > 60 {
                        format!(" (last heard from {ago} ago)")
                    } else {
                        String::new()
                    };
                    if worked {
                        let command = self.command();
                        return Brought::new(
                            channel,
                            "elsewhere",
                            format!(
                                "it stays on {machine}, where it worked and `{agent}` still runs{heard}. Once `{agent}` no longer runs there, run `{again}` again. If {machine} no longer has this channel, run `{command}` here."
                            ),
                        );
                    }
                    format!(
                        "it stays on {machine}, which has it now{heard}. Once `{agent}` no longer runs there, run `{again}` again."
                    )
                };
                return Brought::new(channel, "elsewhere", text);
            }
            Ok(None) => {}
        }
        let Some(record) = record else {
            let mut problem = "the agent's vault doesn't have it yet".to_string();
            if !(self.hears)() {
                problem += ", and another computer that can't be heard yet may have it";
            }
            return Brought::stopped(
                channel,
                (
                    problem,
                    format!(
                        "run `{}` here, or run `ouro update` on the computer that had it, wait two minutes, and run `{}` here again",
                        self.command(),
                        self.bring_again()
                    ),
                ),
            );
        };
        let did = self.from(record);
        // Another computer brought it at the same moment, and was first.
        match self.theirs.take() {
            Some(machine) => stays(machine),
            None => Brought::of(channel, did),
        }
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
                            self.bring_again()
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
                // Someone may have set the line up here since, and chosen otherwise.
                let here = |name: &str| self.option(name).filter(|_| set_up);
                let kept = |name: &str| here(name).or_else(|| option(name).map(str::to_string));
                let account = kept("--twilio-account-sid");
                let at = kept("--listen").unwrap_or_default();
                let public = kept("--public-base-url");
                // A job without one of these has the usual voice, or no speech model.
                let chosen = |name: &str| match set_up {
                    true => here(name),
                    false => kept(name),
                };
                let (voice, speech) = (chosen("--voice"), chosen("--speech-model"));
                let realtime = chosen("--realtime-model");
                let line = Line {
                    account: account.as_deref(),
                    listen: &at,
                    public: public.as_deref(),
                    number: None,
                    voice: voice.as_deref(),
                    // A line that had none comes as it was, not as a new one.
                    speech_model: speech.as_deref().or(Some("none")),
                    realtime_model: realtime.as_deref().or(Some("none")),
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
