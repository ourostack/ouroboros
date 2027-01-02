//! `ouro-v2 senses --connect voice`: a Twilio number people can call, answered by the agent with
//! OpenAI's voice model. The number is pointed at the agent last, once its address is proved.

use super::*;
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use ouro_daemon::credentials::CredentialError;
use sha1::{Digest, Sha1};
use std::collections::BTreeMap;
use std::io::Read;

const TWILIO: &str = "https://api.twilio.com";
pub(super) const OPENAI: &str = "https://api.openai.com";
/// Where each secret is in the keychain; `sense-voice` looks there.
pub(super) const TWILIO_ACCOUNT: &str = "senses/voice-twilio";
pub(super) const OPENAI_ACCOUNT: &str = "senses/voice-openai";
/// The model `sense-voice` talks through when none holds its calls.
const MODEL: &str = "gpt-realtime";
/// Good enough to hold a call by itself, so callers don't wait for a turn. Its sound costs what
/// `MODEL`'s does, and its text output half as much again.
const TALKER: &str = "gpt-realtime-2.1";
/// Reads the replies as written. The model above can answer a question it was given to ask.
const SPEECH_MODEL: &str = "gpt-4o-mini-tts";
/// The voices OpenAI's realtime and speech models both have.
const VOICES: [&str; 10] = [
    "alloy", "ash", "ballad", "cedar", "coral", "echo", "marin", "sage", "shimmer", "verse",
];
/// The one `sense-voice` speaks with when it's given none.
const DEFAULT_VOICE: &str = "cedar";
/// What Twilio asks when the agent can't be reached at all: a page of Twilio's own that has it say
/// so and hang up. `sense-voice` gives it to numbers that were connected without one.
pub(super) const FALLBACK: &str = include_str!("../../../../senses/sense-voice/fallback-url.txt");
/// Where a number Twilio just sold leads until someone sets it.
const DEMO: &str = "https://demo.twilio.com/";

pub(super) const SERVICE: &str = TWILIO;

pub(super) const VOICE: Channel = Channel {
    id: "voice",
    name: "Voice",
    options: &[
        "--agent-id",
        "--listen",
        "--public-base-url",
        "--keychain",
        "--audio-root-dir",
        "--twilio-account-sid",
        "--voice",
        "--speech-model",
        "--realtime-model",
        "--talks",
    ],
    by_hand: "to change its secrets, put the new ones in the files that job names",
    stuck: "keep the login keychain unlocked",
    one_address: true,
};

/// The phone line an agent gets. What isn't given stays as the job here has it.
pub(crate) struct Line<'a> {
    pub account: Option<&'a str>,
    pub listen: &'a str,
    /// The https address that leads to `listen`.
    pub public: Option<&'a str>,
    /// The number people call, when the account has several it could be.
    pub number: Option<&'a str>,
    pub voice: Option<&'a str>,
    /// The OpenAI model that reads the replies aloud, or `none` for the one that listens.
    pub speech_model: Option<&'a str>,
    /// The OpenAI model that holds calls by itself, or `none` to have a turn write every reply.
    pub realtime_model: Option<&'a str>,
}

impl Line<'_> {
    pub(super) fn flags(&self) -> String {
        let mut asked = String::new();
        let port = self.listen.parse::<SocketAddr>().ok();
        let port = port.map(|at| at.port().to_string());
        for (flag, value) in [
            ("--account-sid", self.account),
            ("--public-url", self.public),
            ("--port", port.as_deref()),
            ("--number", self.number),
            ("--voice", self.voice),
            ("--realtime-model", self.realtime_model),
            ("--speech-model", self.speech_model),
        ] {
            if let Some(value) = value {
                asked = format!("{asked} {flag} {}", shell_word(value));
            }
        }
        asked
    }
}

/// Lets people phone the agent. `given` is JSON with `twilioToken` and `openaiKey`, each empty or
/// left out for the one saved here; `v1`, the same two from v1, for when none is saved; and `was`,
/// the addresses v1 answered this agent's calls at, its own before the one agents shared.
pub(crate) fn voice(
    daemon: &Daemon,
    given: Result<impl AsRef<str>, String>,
    line: &Line,
) -> ExecResult {
    set_up(daemon, &VOICE, line.flags(), |here| match given {
        Ok(given) => here.voice(given.as_ref().trim(), line),
        Err(problem) => Err((problem, here.again())),
    })
}

/// A number of the account that takes calls.
struct Number<'a>(&'a Value);

impl Number<'_> {
    fn says(&self, key: &str) -> &str {
        self.0[key].as_str().unwrap_or_default()
    }

    fn name(&self) -> &str {
        self.says("phone_number")
    }

    /// What answers its calls now. Twilio does not look at the address while there is an
    /// application or a trunk.
    fn rings(&self) -> Option<String> {
        let (app, trunk) = (self.says("voice_application_sid"), self.says("trunk_sid"));
        match (app, trunk, self.says("voice_url")) {
            ("", "", url) if url.is_empty() || url.starts_with(DEMO) => None,
            ("", "", url) => Some(url.to_string()),
            ("", trunk, _) => Some(format!("the SIP trunk {trunk}")),
            (app, _, _) => Some(format!("the Twilio application {app}")),
        }
    }

    fn leads_to(&self, answer: &str) -> bool {
        self.rings().as_deref() == Some(answer)
    }

    fn is_set(&self, answer: &str) -> bool {
        self.leads_to(answer)
            && self.says("voice_method").eq_ignore_ascii_case("POST")
            && self.says("voice_receive_mode") != "fax"
    }

    /// What answers its calls, without the path, which often holds that service's own secret.
    fn shown(&self) -> Option<String> {
        self.rings().map(|at| match at.split_once("://") {
            Some((_, rest)) => {
                let host = rest.split(['/', '?', '#']).next().unwrap_or_default();
                host.rsplit('@').next().unwrap_or_default().to_string()
            }
            None => at,
        })
    }

    fn told(&self) -> String {
        match self.shown() {
            Some(at) => format!("{} (rings {at})", self.name()),
            None => format!("{} (free)", self.name()),
        }
    }
}

/// Which numbers are this agent's.
struct Own<'a> {
    /// Where its calls are to go.
    answer: &'a str,
    /// The numbers a run that stopped halfway had settled on, and what they rang then.
    numbers: serde_json::Map<String, Value>,
    /// Where the agent has answered. An address that was only given may be another agent's.
    used: Vec<String>,
    /// Where v1 answered its calls.
    was: Vec<String>,
}

impl Own<'_> {
    fn has(&self, number: &Number) -> bool {
        number.leads_to(self.answer) || self.knows(number)
    }

    /// Whether `number` is this agent's wherever the address given now leads.
    fn knows(&self, number: &Number) -> bool {
        let noted = self.numbers.get(number.says("sid"));
        self.led_here(number)
            || noted.is_some_and(|rang| *rang == *number.rings().unwrap_or_default())
    }

    /// Whether `number`, one of these, rang the agent before this run.
    fn led_here(&self, number: &Number) -> bool {
        self.used.iter().any(|at| number.leads_to(at))
    }

    /// Whether `number` has a fallback to leave as it is. One that came with another service
    /// would have that service answer this agent's callers.
    fn keeps_fallback(&self, number: &Number) -> bool {
        let others = number.rings().is_some()
            && !number.leads_to(self.answer)
            && !self.led_here(number)
            && !self.was.iter().any(|at| number.leads_to(at));
        !others && !number.says("voice_fallback_url").is_empty()
    }
}

impl Connect<'_> {
    pub(super) fn voice(&self, given: &str, line: &Line) -> Result<ExecResult, Stop> {
        let listen = line.listen;
        let at = listen.parse::<SocketAddr>().ok();
        let at = at.filter(|at| at.ip().is_loopback()).ok_or_else(|| {
            (
                format!("`{listen}` is not a port of this Mac alone, such as 127.0.0.1:18910; nothing was changed"),
                "give the port with `--port`".into(),
            )
        })?;
        let kept = |given: Option<&str>, option: &str| {
            given.map(str::to_string).or_else(|| self.option(option))
        };
        let account = kept(line.account, "--twilio-account-sid").unwrap_or_default();
        if !is_account(&account) {
            let problem = match account.as_str() {
                "" => "the Twilio Account SID is missing".to_string(),
                _ => format!(
                    "`{account}` is not a Twilio Account SID, which is AC and 32 letters and digits"
                ),
            };
            return Err((
                format!("{problem}; nothing was changed"),
                "copy it from the front page of the Twilio console, and give it with `--account-sid`".into(),
            ));
        }
        let had = self.option("--public-base-url");
        let public = line.public.or(had.as_deref()).unwrap_or_default();
        let public = public.trim_end_matches('/');
        let public = public.strip_suffix("/incoming").unwrap_or(public);
        if parts(public).0 != "https" || !reachable(public) || public.contains(['?', '#']) {
            let problem = match public {
                "" => "the https address Twilio reaches this Mac at is missing".to_string(),
                _ => format!("Twilio needs an https address, so not {public}"),
            };
            return Err((
                format!("{problem}; nothing was changed"),
                format!(
                    "start a tunnel to port {}, and give its https address with `--public-url`",
                    at.port()
                ),
            ));
        }
        let asked_voice = line.voice.map(str::to_lowercase);
        let voice = kept(asked_voice.as_deref(), "--voice");
        if let Some(voice) = asked_voice.filter(|v| !VOICES.contains(&v.as_str())) {
            return Err((
                format!("OpenAI has no voice called `{voice}`; nothing was changed"),
                format!("give `--voice` one of {}", VOICES.join(", ")),
            ));
        }
        // Both would be asked to answer, and only the one the tunnel leads to can.
        let same = |value: &str| value.trim_end_matches('/') == public;
        if let Some(job) = self.job_with("--public-base-url", same) {
            return Err((
                format!("{public} already leads to another agent on this Mac; nothing was changed"),
                format!(
                    "give this agent a tunnel of its own to port {} with `--public-url` (the other's job is {})",
                    at.port(),
                    job.display()
                ),
            ));
        }
        let given: Value = serde_json::from_str(given).unwrap_or_default();
        let gave = ["twilioToken", "openaiKey"]
            .iter()
            .any(|key| given[key].as_str().is_some_and(|k| !k.trim().is_empty()));
        let ready = self.ready()?;

        let service = format!("ouroboros-v2.{}", self.agent);
        let locked = |e: String| {
            (
                format!("the login keychain can't be used: {e}"),
                "unlock the login keychain, then run this again; nothing was changed".into(),
            )
        };
        let secret = |key: &str, item: &str, name: &str| -> Result<(String, bool), Stop> {
            let saved = self.keychain.get(&service, item).map_err(locked)?;
            let from = |from: &Value| from[key].as_str().unwrap_or_default().trim().to_string();
            let v1 = from(&given["v1"]);
            let given = match (from(&given), &saved) {
                (none, None) if none.is_empty() => v1,
                (given, _) => given,
            };
            match (given.as_str(), saved) {
                ("", Some(saved)) => Ok((saved, false)),
                ("", None) => Err((
                    format!("there is no {name}; nothing was changed"),
                    self.give_again(),
                )),
                (new, saved) => Ok((new.to_string(), saved.as_deref() != Some(new))),
            }
        };
        let (token, new_token) = secret("twilioToken", TWILIO_ACCOUNT, "Twilio auth token")?;
        let (key, new_key) = secret("openaiKey", OPENAI_ACCOUNT, "OpenAI API key")?;
        // Until they are saved, running this again without them would use the old ones.
        // Without a job, `ouro connect voice` takes this for a first set-up.
        let anew = new_token || new_key || self.option("--listen").is_none();
        // The vault still has those of a line that is being brought here.
        let again = match anew && self.bringing.is_none() {
            true => self.give_again(),
            false => self.again(),
        };
        let twilio = Twilio {
            at: format!("{}/2010-04-01/Accounts/{account}", self.api),
            account: &account,
            token: &token,
        };
        let unchanged = |(problem, fix): Stop| (format!("{problem}; nothing was changed"), fix);
        let refused = |(status, problem): (u16, String)| match status {
            401 | 403 | 404 => (
                format!("Twilio does not take this auth token for the account {account}"),
                format!(
                    "copy both from the front page of the Twilio console; {}. If it is an Azure OpenAI key, make a new one in Azure, since Twilio was sent this one, and set the line up by hand: docs/migrations/v1-to-v2-cutover.md, section 3.6",
                    self.give_again()
                ),
            ),
            _ => (
                format!("Twilio could not be used: {problem}"),
                again.clone(),
            ),
        };
        twilio
            .ask(".json", None)
            .map_err(refused)
            .map_err(unchanged)?;
        // A line that has none keeps taking calls as it is.
        let first = self.option("--listen").is_none();
        let talker = kept(line.realtime_model, "--realtime-model");
        let talker = talker
            .or_else(|| first.then(|| TALKER.into()))
            .filter(|model| model != "none");
        let mut no_talker = false;
        let talker = match talker {
            Some(model) => match self.knows_the_model(&key, &model) {
                Ok(()) => Some(model),
                Err((403 | 404, _)) if first && line.realtime_model.is_none() => {
                    no_talker = true;
                    None
                }
                Err((403 | 404, _)) => {
                    let without = Line {
                        realtime_model: Some("none"),
                        ..*line
                    };
                    return Err((
                        format!(
                            "this OpenAI key can't use {model}, the model that holds calls; nothing was changed"
                        ),
                        format!(
                            "let the key's project use that model on platform.openai.com, {}; or, to have a turn write every reply, {}",
                            self.then_again("`--realtime-model`"),
                            self.with(&without, anew)
                        ),
                    ));
                }
                Err(why) => return Err(unchanged(self.no_model(why, &key, &again))),
            },
            None => None,
        };
        if talker.is_none() {
            self.knows_the_model(&key, MODEL)
                .map_err(|why| unchanged(self.no_model(why, &key, &again)))?;
        }
        let all = twilio
            .ask("/IncomingPhoneNumbers.json?PageSize=1000", None)
            .map_err(refused)
            .map_err(unchanged)?;
        let answer = format!("{public}/incoming");
        let words = |list: &Value| -> Vec<String> {
            let list = list.as_array().into_iter().flatten();
            list.filter_map(Value::as_str).map(str::to_string).collect()
        };
        let unfinished = self.own().join("unfinished.json");
        let before = std::fs::read_to_string(&unfinished).ok();
        let halfway: Value = before
            .as_ref()
            .and_then(|b| serde_json::from_str(b).ok())
            .unwrap_or_default();
        let had = had
            .as_deref()
            .map(|had| format!("{}/incoming", had.trim_end_matches('/')));
        let mut used = words(&halfway["used"]);
        // A run that stopped halfway may have been given an address that isn't this agent's.
        used.extend(had.filter(|_| before.is_none()));
        let mut was = words(&given["was"]);
        was.extend(words(&halfway["was"]));
        let mut own = Own {
            answer: &answer,
            numbers: halfway["numbers"].as_object().cloned().unwrap_or_default(),
            used,
            was,
        };
        // Only an account whose numbers led here has any that stop getting in.
        let mut accounts = words(&halfway["accounts"]);
        accounts.extend(
            self.option("--twilio-account-sid")
                .filter(|_| before.is_none()),
        );
        let left: Vec<&str> = accounts.iter().map(String::as_str).collect();
        let left: Vec<&str> = left.into_iter().filter(|old| *old != account).collect();
        let left = match left.is_empty() {
            true => String::new(),
            false => format!(
                " Numbers of the Twilio account {} no longer get in.",
                left.join(" or ")
            ),
        };
        let mut numbers = self.numbers(&all, line, &own, anew)?;
        // One that only rings the address given now may be another agent's, if that is mistyped.
        let settled = |n: &&Number| line.number.is_some() || !n.leads_to(&answer) || own.knows(n);
        let settled = numbers[..1].iter().filter(settled);
        let settled = settled.chain(numbers[1..].iter().filter(|n| own.knows(n)));
        own.numbers = settled
            .map(|n| {
                let rings = n.rings().unwrap_or_default();
                (n.says("sid").to_string(), rings.into())
            })
            .collect();
        let number = numbers.remove(0);

        let speaker = talker.as_deref().unwrap_or(MODEL);
        // As for the model that holds calls.
        let speech = kept(line.speech_model, "--speech-model");
        let mut cannot = None;
        let speech = match speech.or_else(|| first.then(|| SPEECH_MODEL.into())) {
            Some(model) if model != "none" => {
                match self.reads_aloud(&key, &model, voice.as_deref()) {
                    Ok(()) => Some(model),
                    Err((400 | 401 | 403 | 404, why)) if line.speech_model.is_none() && first => {
                        cannot = Some(why);
                        None
                    }
                    Err((400 | 401 | 403 | 404, why)) => {
                        let problem = format!(
                            "OpenAI won't have {model} read the replies with this key: {why}; nothing was changed"
                        );
                        // The whole command, since what ran may be `--bring`, which takes no options.
                        let without = Line {
                            speech_model: Some("none"),
                            ..*line
                        };
                        let without = self.with(&without, anew);
                        let then = self.then_again("`--speech-model` or `--voice`");
                        return Err((
                            problem,
                            format!(
                                "let the key's project use that model on platform.openai.com, {then}; or, to have {speaker} read them, {without}"
                            ),
                        ));
                    }
                    Err((_, why)) => {
                        return Err((
                            format!("OpenAI could not be used: {why}; nothing was changed"),
                            again,
                        ));
                    }
                }
            }
            _ => None,
        };
        let reads = match &speech {
            Some(model) => format!(" {model} reads its replies."),
            None => {
                let (so, then) = match cannot {
                    Some(why) => (
                        format!(" This OpenAI key can't use {SPEECH_MODEL} ({why}), so"),
                        "let its project use that model on platform.openai.com, then ",
                    ),
                    None => (String::new(), ""),
                };
                format!(
                    "{so} {speaker} reads its replies, and it may answer a question it was given to ask. To have a speech model read them as written, {then}run `{} --speech-model {SPEECH_MODEL}`.",
                    self.command()
                )
            }
        };
        let talks = match &talker {
            Some(model) => format!(" {model} can hold a call by itself."),
            None => {
                let (so, then) = match no_talker {
                    true => (
                        format!(" This OpenAI key can't use {TALKER}, so"),
                        "let its project use that model on platform.openai.com, then ",
                    ),
                    false => (" On a call,".into(), ""),
                };
                format!(
                    "{so} each reply takes seconds. To have a model that answers at once hold calls, {then}run `{} --realtime-model {TALKER}`.",
                    self.command()
                )
            }
        };
        let reads = format!("{reads}{talks}");

        let audio = self.own().join("audio");
        let audio = audio.to_string_lossy();
        let mut options = vec!["--agent-id", self.agent, "--listen", listen];
        options.extend(["--public-base-url", public, "--keychain", &service]);
        options.extend(["--audio-root-dir", &audio, "--twilio-account-sid", &account]);
        if let Some(voice) = &voice {
            options.extend(["--voice", voice]);
        }
        if let Some(model) = &speech {
            options.extend(["--speech-model", model]);
        }
        if let Some(model) = &talker {
            options.extend(["--realtime-model", model, "--talks"]);
        }
        let loaded = self.job()?.loaded(self.run);
        let now = self.option("--listen").and_then(|now| now.parse().ok());
        let same_job = self
            .job_options()
            .get(5..)
            .is_some_and(|now| now == options);
        let as_it_is =
            loaded && ready.bound && same_job && !new_token && !new_key && before.is_none();
        if !as_it_is {
            if !(now == Some(at) && loaded) {
                free_to_listen(at, at)?;
            }
            if let Some(now) = now.filter(|_| loaded)
                && calls_at(now) > 0
            {
                return Err((
                    format!(
                        "`{}` is on a call, and this would cut it off; nothing was changed",
                        self.agent
                    ),
                    "run this again once the call is over".into(),
                ));
            }
        }

        // From here on the job no longer tells where the number leads, nor the keychain which
        // secrets the sense runs with. A run that stops halfway leaves this for the next one.
        let mut halfway =
            json!({"numbers": own.numbers, "used": own.used, "was": own.was, "accounts": accounts});
        // A write that fails must not lose what an earlier run noted.
        let fresh = self.own().join("unfinished.json.new");
        let note = |halfway: &Value, again: String| {
            std::fs::create_dir_all(self.own())
                .and_then(|()| std::fs::write(&fresh, halfway.to_string()))
                .and_then(|()| std::fs::rename(&fresh, &unfinished))
                .map_err(|e| (format!("can't write {}: {e}", unfinished.display()), again))
        };
        note(&halfway, again.clone()).map_err(unchanged)?;
        for (item, value) in [(TWILIO_ACCOUNT, &token), (OPENAI_ACCOUNT, &key)] {
            if let Err(e) = self.save(&service, item, value) {
                let error = CredentialError::Backend {
                    backend: self.keychain.backend_name(),
                    detail: e.clone(),
                };
                if let Some((why, fix)) = error.macos_save_repair() {
                    let mut out = self.refusal((
                        format!("couldn't confirm both the Twilio token and OpenAI key were saved: {why}"),
                        fix.into(),
                    ));
                    if let Some(error) = out.error.as_mut() {
                        error.actor = Some("human-required".into());
                    }
                    return Ok(reply(out, String::new()));
                }
                return Err((
                    format!(
                        "the login keychain can't be used, so the Twilio token and OpenAI key are not both saved: {e}"
                    ),
                    format!("unlock the login keychain, then {}", self.give_again()),
                ));
            }
        }
        let half = |problem: String| {
            (
                format!(
                    "the Twilio token and OpenAI key are saved, and the rest is not done: {problem}"
                ),
                match self.option("--listen") {
                    Some(_) => self.again(),
                    None => self.give_again(),
                },
            )
        };
        ouro_daemon::agent_json::enable_sense(self.bundle, "voice", Some(("listen", listen)))
            .map_err(half)?;
        let name = number.name();
        let mine = std::iter::once(&number).chain(&numbers);
        let mine: Vec<&str> = mine.filter(|n| own.led_here(n)).map(Number::name).collect();
        let cut_off = match mine.is_empty() {
            true => String::new(),
            false => format!("calls to {} don't get in", mine.join(" or ")),
        };
        // The job may answer at the new address by now, and the numbers still lead to the old one.
        let stopped = |(problem, fix): Stop| match cut_off.is_empty() && left.is_empty() {
            true => (problem, fix),
            false if cut_off.is_empty() => (format!("{problem}.{left}"), fix),
            false => (
                format!("{problem}; until this is done, {cut_off}.{left}"),
                fix,
            ),
        };
        if !as_it_is {
            self.start_job(&ready, &options)
                .map_err(half)
                .map_err(stopped)?;
        }

        let unset = std::iter::once(&number).chain(&numbers);
        let unset: Vec<&Number> = unset.filter(|n| !n.is_set(&answer)).collect();
        let data = json!({"sense": "voice", "number": name, "answers_at": answer,
            "listen": listen, "account": account, "voice": voice, "speech_model": speech,
            "realtime_model": talker});
        if self.taken(&ready).map_err(half).map_err(stopped)? {
            let names: Vec<&str> = unset.iter().map(|n| n.name()).collect();
            let rest = match names.is_empty() {
                true => String::new(),
                false => format!(
                    " Calls to {} don't reach it yet: run `{}{}` again after the restart, and they will.",
                    names.join(" or "),
                    self.command(),
                    self.asked
                ),
            };
            return Ok(self.queued("Voice", &format!("{reads}{rest}{left}"), data));
        }
        let silent = |(problem, fix): Stop| match &talker {
            // Only the sense itself tries a call's session with it.
            Some(model) => (
                problem,
                format!(
                    "{fix}. If {model} is what it can't use, run `{} --realtime-model none`",
                    self.command()
                ),
            ),
            None => (problem, fix),
        };
        self.listens().map_err(silent).map_err(stopped)?;
        (self.rings)(public, at, &token).map_err(|why| {
            let not_yet = match (own.led_here(&number), cut_off.is_empty()) {
                (true, _) => cut_off.clone(),
                (false, true) => format!("{name} was left as it is"),
                (false, false) => format!("{name} was left as it is, and {cut_off}"),
            };
            (
                format!(
                    "`{}` is ready for calls on this Mac, but {public} doesn't lead to it ({why}), so {not_yet}.{left}",
                    self.agent
                ),
                format!(
                    "start the tunnel to port {}, then {}. If the tunnel's address is another one now, give it with `--public-url`",
                    at.port(),
                    self.again()
                ),
            )
        })?;
        let before = number.shown().filter(|_| !number.leads_to(&answer));
        let known = accounts.clone();
        if !unset.is_empty() {
            own.used.push(answer.clone());
            halfway["used"] = json!(own.used);
            if !accounts.contains(&account) {
                accounts.push(account.clone());
            }
            halfway["accounts"] = json!(accounts);
            note(&halfway, self.again()).map_err(stopped)?;
        }
        let point = |n: &&Number| self.point(&twilio, n, &own).err();
        let failed: Vec<(String, bool)> = unset.iter().filter_map(point).collect();
        if !failed.is_empty() {
            // Nothing of an account whose every number was refused has led here.
            if mine.is_empty() && failed.len() == unset.len() && failed.iter().all(|(_, no)| *no) {
                halfway["accounts"] = json!(known);
                let _ = note(&halfway, String::new());
            }
            let problems: Vec<&str> = failed.iter().map(|(p, _)| p.as_str()).collect();
            let by_hand = match failed.iter().any(|(_, refused)| *refused) {
                true => format!(
                    "in the Twilio console, set what it does when a call comes in to the webhook {answer} with HTTP POST, then "
                ),
                false => String::new(),
            };
            return Err((
                format!(
                    "`{}` is ready for calls, and {}.{left}",
                    self.agent,
                    problems.join("; ")
                ),
                format!("{by_hand}{}", self.again()),
            ));
        }
        let mut name = name.to_string();
        for also in &numbers {
            name = format!("{name} or {}", also.name());
        }
        if let Err(e) = std::fs::remove_file(&unfinished) {
            let file = unfinished.display();
            return Err((
                format!(
                    "`{}` answers {name}, and {file} is still there: {e}",
                    self.agent
                ),
                "delete that file, or the next run restarts what answers the calls".into(),
            ));
        }
        let speaks = voice.map_or_else(String::new, |v| format!(" It speaks with the voice {v}."));
        let keys = match gave {
            true => " The keys you gave work and are saved.",
            false => "",
        };
        let before = before.map_or_else(String::new, |at| format!(" It rang {at} before."));
        let text = format!(
            "Call {name}: `{agent}` answers.{speaks}{reads}{keys}{before}{left} A call is the last proof, since only one carries sound; calls get in only while the tunnel runs. `{agent}` hangs up on numbers it doesn't know, and treats the ones it knows as acquaintances at most, because caller ID can be faked. To let yours in: ouro friend link {word} --friend <id> --provider imessage-handle --external-id <your number, like +15551234567>. `ouro friend list --agent {word}` has the ids.",
            agent = self.agent,
            word = agent_word(self.bundle)
        );
        Ok(self.outcome(OutcomeState::Done, data, text))
    }

    /// How to give a secret again.
    fn give_again(&self) -> String {
        // None is saved on a computer the line has yet to come to.
        let or = match self.bringing {
            Some(_) => "",
            None => ", or only the one to change",
        };
        format!(
            "run `{}{} --api-key-file <path>`, where the file has the Twilio auth token and the OpenAI API key, each on a line of its own{or}",
            self.command(),
            self.asked
        )
    }

    /// What to run for `line` instead: the whole command, since what ran may be `--bring`, which
    /// takes no options.
    fn with(&self, line: &Line, anew: bool) -> String {
        let other = Connect {
            asked: line.flags(),
            ..*self
        };
        match anew {
            true => other.give_again(),
            false => other.again(),
        }
    }

    fn then_again(&self, other: &str) -> String {
        match self.bringing {
            Some(_) => format!("then run `{}` again", self.bring_again()),
            None => format!(
                "then run this again; give `{}` another {other}",
                self.command()
            ),
        }
    }

    fn knows_the_model(&self, key: &str, model: &str) -> Result<(), (u16, String)> {
        // Anything else would ask for another page than the model's.
        let plain = |b: u8| b.is_ascii_alphanumeric() || b"-._:".contains(&b);
        if model.is_empty() || !model.bytes().all(plain) {
            return Err((404, "no model has such a name".into()));
        }
        let url = format!("{}/v1/models/{model}", self.openai);
        asked("GET", &url, &format!("Bearer {key}"), None).map(drop)
    }

    fn no_model(&self, (status, problem): (u16, String), key: &str, again: &str) -> Stop {
        match status {
            401 => (
                "OpenAI does not take this API key".into(),
                self.give_again(),
            ),
            403 | 404 => (
                format!("this OpenAI key can't use {MODEL}, the model that speaks"),
                "let its project use that model on platform.openai.com, then run this again".into(),
            ),
            _ => (
                format!(
                    "OpenAI could not be used: {}",
                    problem.replace(key, "<the key>")
                ),
                again.to_string(),
            ),
        }
    }

    /// Has `model` say a few words, which nobody hears. A key may see a model it can't use, and
    /// callers would hear nothing.
    fn reads_aloud(
        &self,
        key: &str,
        model: &str,
        voice: Option<&str>,
    ) -> Result<(), (u16, String)> {
        let say = json!({"model": model, "voice": voice.unwrap_or(DEFAULT_VOICE),
            "input": "Hello, this is a test.", "response_format": "pcm"});
        let agent = ureq::AgentBuilder::new().redirects(0).build();
        let answer = agent
            .post(&format!("{}/v1/audio/speech", self.openai))
            .set("Authorization", &format!("Bearer {key}"))
            .set("Content-Type", "application/json")
            // 20 s: as for the other questions here.
            .timeout(Duration::from_secs(20))
            .send_string(&say.to_string());
        let (status, answer) = match answer {
            Ok(answer) | Err(ureq::Error::Status(_, answer)) => (answer.status(), answer),
            Err(ureq::Error::Transport(e)) => {
                return Err((0, format!("no connection ({})", e.kind())));
            }
        };
        if (200..300).contains(&status) {
            let mut sound = vec![];
            // A few words are about 100 KB of 24 kHz sound.
            let read = answer.into_reader().take(1 << 20).read_to_end(&mut sound);
            read.map_err(|_| (0, format!("{model} broke off")))?;
            // Now and then it answers with silence, where no sample passes 60: issue 3862.
            let loud = |two: &[u8; 2]| i16::from_le_bytes(*two).unsigned_abs() > 500;
            return match sound.as_chunks().0.iter().any(loud) {
                true => Ok(()),
                false => Err((0, format!("{model} sent no speech"))),
            };
        }
        let answer = answer.into_string().unwrap_or_default();
        let why = refusal(status, &serde_json::from_str(&answer).unwrap_or_default());
        Err((status, why.replace(key, "<the key>")))
    }

    /// The number people will call, then the others that lead here. One that rings somewhere else
    /// is only taken when it's named. The addresses in `was` may have been shared, so the first one
    /// in use only settles it when a single number leads there.
    fn numbers<'v>(
        &self,
        all: &'v Value,
        line: &Line,
        own: &Own,
        anew: bool,
    ) -> Result<Vec<Number<'v>>, Stop> {
        let asked = line.number;
        let all = all["incoming_phone_numbers"].as_array();
        let mut all: Vec<Number> = all.into_iter().flatten().map(Number).collect();
        all.retain(|n| n.0["capabilities"]["voice"] == true);
        let list = all.iter().map(Number::told).collect::<Vec<_>>().join(", ");
        if all.is_empty() {
            return Err((
                "this Twilio account has no number that takes calls; nothing was changed".into(),
                "buy one in the Twilio console under Phone Numbers, then run this again".into(),
            ));
        }
        let here = |n: &Number| own.has(n);
        let only = |which: &dyn Fn(&Number) -> bool| {
            let mut which = (0..all.len()).filter(|at| which(&all[*at]));
            which.next().filter(|_| which.next().is_none())
        };
        let pick = match asked {
            Some(asked) => {
                let digits = |n: &str| n.chars().filter(char::is_ascii_digit).collect::<String>();
                all.iter().position(|n| digits(n.name()) == digits(asked))
            }
            None => all.iter().position(here).or_else(|| {
                // A free number may be somebody else's to give.
                if self.bringing.is_some() {
                    return None;
                }
                match own.was.iter().find(|w| all.iter().any(|n| n.leads_to(w))) {
                    Some(was) => only(&|n| n.leads_to(was)),
                    None => only(&|n| n.rings().is_none()),
                }
            }),
        };
        let Some(pick) = pick else {
            let problem = match asked {
                Some(asked) => {
                    format!("this Twilio account has no number {asked} that takes calls")
                }
                None => "which number people should call isn't clear".into(),
            };
            let problem = format!("{problem}; nothing was changed. It has {list}");
            let flags = Line {
                number: None,
                ..*line
            }
            .flags();
            let retry = format!("{}{flags}", self.command());
            let keys = if anew {
                " --api-key-file /dev/stdin"
            } else {
                ""
            };
            // Never put a number that rings elsewhere into a command someone may paste.
            let choices: Vec<_> = all
                .iter()
                .filter(|n| n.rings().is_none())
                .map(|n| format!("`{retry} --number {}{keys}`", shell_word(n.name())))
                .collect();
            let fix = if choices.is_empty() {
                format!(
                    "no number is free. To move one to `{}`, run your command again with just that number after --number. It will stop ringing its current destination",
                    self.agent
                )
            } else {
                let how = if anew {
                    "pipe the Twilio auth token and OpenAI key, one per line, into"
                } else {
                    "run"
                };
                match choices.as_slice() {
                    [one] => format!("to use the free number, {how} {one}"),
                    _ => format!(
                        "choose a free number and {how} just one command: {}",
                        choices.join(" or ")
                    ),
                }
            };
            return Err((problem, fix));
        };
        let mut numbers = vec![all.swap_remove(pick)];
        // Naming one leaves alone those a run that stopped halfway had only picked.
        let also =
            |n: &Number| here(n) && (asked.is_none() || n.leads_to(own.answer) || own.led_here(n));
        numbers.extend(all.into_iter().filter(also));
        Ok(numbers)
    }

    /// Has Twilio send the calls to `number` to where `own` answers, and reads back that it does.
    /// Otherwise what went wrong, and whether Twilio surely didn't.
    fn point(&self, twilio: &Twilio, number: &Number, own: &Own) -> Result<(), (String, bool)> {
        let answer = own.answer;
        let name = number.name();
        let not = |problem: String| (format!("{name} doesn't lead to it: {problem}"), true);
        let unknown = |problem: String| {
            (
                format!("Twilio didn't say whether {name} leads to it now: {problem}"),
                false,
            )
        };
        let mut form = vec![
            ("VoiceUrl", answer),
            ("VoiceMethod", "POST"),
            ("VoiceReceiveMode", "voice"),
        ];
        for (key, field) in [
            ("voice_application_sid", "VoiceApplicationSid"),
            ("trunk_sid", "TrunkSid"),
        ] {
            if !number.says(key).is_empty() {
                form.push((field, ""));
            }
        }
        if !own.keeps_fallback(number) {
            form.push(("VoiceFallbackUrl", FALLBACK.trim()));
        }
        let path = format!("/IncomingPhoneNumbers/{}.json", number.says("sid"));
        twilio
            .ask(&path, Some(&form))
            .map_err(|(status, e)| if status == 0 { unknown(e) } else { not(e) })?;
        let now = twilio.ask(&path, None).map_err(|(_, e)| unknown(e))?;
        match Number(&now).is_set(answer) {
            true => Ok(()),
            false => Err(not("Twilio kept its old setting".into())),
        }
    }
}

fn is_account(sid: &str) -> bool {
    let rest = sid.strip_prefix("AC").unwrap_or_default();
    rest.len() == 32 && rest.bytes().all(|b| b.is_ascii_hexdigit())
}

/// How many calls the sense that listens on `at` is on.
fn calls_at(at: SocketAddr) -> u64 {
    let url = format!("http://{at}/health");
    // 2 s: Claude 12-24, for this Mac answering itself; a guess.
    let request = ureq::get(&url).timeout(Duration::from_secs(2));
    // It answers 503 with the same body when something is wrong.
    let answer = match request.call() {
        Ok(answer) | Err(ureq::Error::Status(_, answer)) => answer.into_string(),
        Err(_) => return 0,
    };
    let answer = answer.ok().and_then(|a| serde_json::from_str(&a).ok());
    answer.unwrap_or(Value::Null)["active_calls"]
        .as_u64()
        .unwrap_or(0)
}

struct Twilio<'a> {
    /// The account's address, without its `.json`.
    at: String,
    account: &'a str,
    token: &'a str,
}

impl Twilio<'_> {
    fn ask(&self, path: &str, form: Option<&[(&str, &str)]>) -> Result<Value, (u16, String)> {
        let who = STANDARD.encode(format!("{}:{}", self.account, self.token));
        let method = if form.is_some() { "POST" } else { "GET" };
        let url = format!("{}{path}", self.at);
        asked(method, &url, &format!("Basic {who}"), form)
            .map_err(|(status, says)| (status, says.replace(self.token, "<the token>")))
    }
}

/// The answer at `url`, or the HTTP status (0 for none) and what went wrong. It follows no
/// redirect, which would take the secret elsewhere.
fn asked(
    method: &str,
    url: &str,
    who: &str,
    form: Option<&[(&str, &str)]>,
) -> Result<Value, (u16, String)> {
    let agent = ureq::AgentBuilder::new().redirects(0).build();
    let request = agent
        .request(method, url)
        .set("Authorization", who)
        // 20 s: Claude 12-24, someone is waiting at a prompt; a guess.
        .timeout(Duration::from_secs(20));
    let answer = match form {
        Some(form) => request.send_form(form),
        None => request.call(),
    };
    let (status, answer) = match answer {
        Ok(answer) | Err(ureq::Error::Status(_, answer)) => (answer.status(), answer),
        Err(ureq::Error::Transport(e)) => {
            return Err((0, format!("no connection ({})", e.kind())));
        }
    };
    let answer = answer.into_string().unwrap_or_default();
    let answer: Value = serde_json::from_str(&answer).unwrap_or_default();
    match status {
        200..=299 if answer.is_object() => Ok(answer),
        200..=299 => Err((0, "its answer can't be read".into())),
        _ => Err((status, refusal(status, &answer))),
    }
}

fn refusal(status: u16, answer: &Value) -> String {
    let says = [&answer["message"], &answer["error"]["message"]];
    let says = says.iter().find_map(|s| s.as_str());
    let says = says.unwrap_or("no reason given");
    format!("HTTP {status}, {says}")
}

/// Whether `public` leads to the sense that listens on `at` and holds `token`: it answers what
/// Twilio signed and nothing else, and it is the same process. The question is about a call that
/// doesn't exist, so nothing comes of it.
pub(super) fn rings(public: &str, at: SocketAddr, token: &str) -> Result<(), String> {
    let url = format!("{public}/stream-ended");
    let form = BTreeMap::from([("CallSid", "CA-ouro-connect"), ("CallStatus", "completed")]);
    let signed: String = form.iter().fold(url.clone(), |all, (k, v)| all + k + v);
    let right = STANDARD.encode(hmac_sha1(token.as_bytes(), signed.as_bytes()));
    let form: Vec<(&str, &str)> = form.into_iter().collect();
    let agent = ureq::AgentBuilder::new().redirects(0).build();
    // 10 s: Claude 12-24, a tunnel answers in one or two; a guess.
    let patience = Duration::from_secs(10);
    let read = |answer: Result<ureq::Response, ureq::Error>| match answer {
        Ok(answer) | Err(ureq::Error::Status(_, answer)) => {
            Ok((answer.status(), answer.into_string().unwrap_or_default()))
        }
        Err(ureq::Error::Transport(e)) => Err(format!("no connection, {}", e.kind())),
    };
    let ask = |signature: &str| {
        let request = agent.post(&url).set("X-Twilio-Signature", signature);
        read(request.timeout(patience).send_form(&form))
    };
    let (status, says) = ask(&right)?;
    if status != 200 || !says.contains("<Response>") || !says.contains("<Hangup/>") {
        return Err(format!("something else answers there, with HTTP {status}"));
    }
    if ask("not Twilio's")?.0 != 401 {
        return Err("something else answers there".into());
    }
    let who = |at: String| -> Result<Value, String> {
        let (_, says) = read(agent.get(&format!("{at}/health")).timeout(patience).call())?;
        let says: Value = serde_json::from_str(&says).unwrap_or_default();
        Ok(says["instance"].clone())
    };
    match who(public.to_string())? == who(format!("http://{at}"))? {
        true => Ok(()),
        false => Err("the phone line of another agent or another Mac answers there".into()),
    }
}

fn hmac_sha1(key: &[u8], data: &[u8]) -> [u8; 20] {
    let mut block = [0u8; 64];
    if key.len() > block.len() {
        block[..20].copy_from_slice(&Sha1::digest(key));
    } else {
        block[..key.len()].copy_from_slice(key);
    }
    let pad = |with: u8| block.map(|b| b ^ with);
    let inner = Sha1::new().chain_update(pad(0x36)).chain_update(data);
    let outer = Sha1::new().chain_update(pad(0x5c));
    outer.chain_update(inner.finalize()).finalize().into()
}
