use super::super::carry::*;
use super::super::mail::{MAIL, Mail};
use super::super::voice::{Line, OPENAI_ACCOUNT, TWILIO_ACCOUNT, VOICE};
use super::mail::Service;
use super::voice::{ANSWER, Phones, both, line, number};
use super::*;
use ouro_vault::stand_in::StandIn;
use std::collections::BTreeMap;

impl Mac {
    fn on<T>(&self, channel: &'static Channel, what: impl FnOnce(&Connect) -> T) -> T {
        let mut did = None;
        self.set_up(channel, |here| {
            did = Some(what(here));
            Err((String::new(), String::new()))
        });
        did.unwrap()
    }

    fn record(&self, channel: &'static Channel) -> Value {
        let sense = json!({"connected": true, "health": null});
        let (_, record) = self.on(channel, |here| here.due(&sense, None)).unwrap();
        record.unwrap().unwrap()
    }

    /// Brings `channels` here from what `kept` holds: the text, and each one's state.
    fn bring(&self, channels: &[&'static Channel], kept: &[Value]) -> (String, Vec<String>) {
        let on = |channel: &'static Channel, what: &mut dyn FnMut(&Connect)| {
            self.on(channel, |here| what(here));
        };
        let records = |wanted: Vec<&'static str>| {
            let of = |sense| Some((sense, kept.iter().find(|r| r["sense"] == sense)?.clone()));
            Ok(wanted
                .into_iter()
                .filter_map(of)
                .collect::<BTreeMap<_, _>>())
        };
        let brought = bring_to(&on, channels, &records);
        let out = told("ada", command(&self.bundle()), brought);
        let ExecResult::Outcome { outcome, .. } = out else {
            panic!("it answers an outcome")
        };
        let data = outcome.data.clone().unwrap();
        let states = data["channels"].as_array().unwrap().iter();
        let states = states.map(|c| format!("{} {}", c["sense"], c["state"]).replace('"', ""));
        (outcome.to_json().to_string(), states.collect())
    }

    /// Synced, and the only machine that runs the agent.
    fn alone(mut self) -> Self {
        self.copies = json!([{"name": "New Mac", "here": true, "senses": [], "seen_s_ago": 1,
            "alive": true}]);
        self
    }

    /// Not connected until the daemon was restarted.
    fn needs_a_restart(&self, looks: usize) {
        let mut says = vec![json!({}); looks];
        says.push(working());
        self.says.replace(says);
    }
}

#[test]
fn telegram_and_mail_come_along_with_one_restart() {
    let service = Service::new();
    let old = service.mac();
    let telegram = Mac::new();
    assert_eq!(telegram.connect(TOKEN).0, "done");
    let listen = free();
    let mail = Mail {
        listen: Some(&listen),
        server: None,
        may_write: Some("sam@example.com"),
        rotate: false,
    };
    assert_eq!(old.set_up(&MAIL, |h| h.mail("t-right", &mail)).0, "done");
    let kept = [telegram.record(&TELEGRAM_BOT), old.record(&MAIL)];

    // Each stand-in answers for one service, so this one is given the other's address by its job.
    let new = Mac::new().alone();
    // One look before anything, one for each as it is set up.
    new.needs_a_restart(4);
    let (said, states) = new.bring(&[&TELEGRAM_BOT, &MAIL], &kept);
    assert_eq!(states[0], "mail needs_you", "{said}");
    assert!(said.contains("only goes to an https address"), "{said}");
    assert_eq!(states[1], "telegram here", "{said}");
    assert_eq!(new.saved().as_deref(), Some(TOKEN));
    assert_eq!(new.restarts.borrow().len(), 1);
    assert!(!said.contains("ABC-def"), "{said}");

    let new = service.mac().alone();
    new.needs_a_restart(2);
    let (said, states) = new.bring(&[&MAIL], &kept);
    assert_eq!(states, ["mail here"], "{said}");
    assert!(!service.asked_for("rotate-keys"));
    assert_eq!(new.may_write()["allowedRecipients"][0], "sam@example.com");
    let key = "senses/mail-key/mail_k1";
    assert_eq!(new.kept(key), old.kept(key));
    assert!(new.kept(key).is_some());
}

#[test]
fn what_another_computer_has_or_nobody_saved_is_left_alone() {
    let old = Mac::new();
    old.connect(TOKEN);
    let kept = [old.record(&TELEGRAM_BOT)];

    let mut new = Mac::new();
    new.says.replace(vec![json!({})]);
    new.copies = json!([{"name": "Old Mac", "here": false, "senses": ["telegram", "teams"],
        "seen_s_ago": 5, "alive": true}]);
    let (said, states) = new.bring(&[&TELEGRAM_BOT, &TEAMS], &kept);
    assert_eq!(states, ["telegram elsewhere", "teams elsewhere"], "{said}");
    assert!(said.contains("stays on Old Mac"), "{said}");
    new.untouched();

    // It can't tell whether another machine has it.
    for off in ["sync_off", "no_remote", "no_machine_id"] {
        new.copies = json!({ "off": off });
        let (said, states) = new.bring(&[&TELEGRAM_BOT], &kept);
        assert_eq!(states, ["telegram needs_you"], "{said}");
        assert!(said.contains("can't see its other machines"), "{said}");
        new.untouched();
    }

    let new = new.alone();
    let (said, states) = new.bring(&[&TELEGRAM_BOT], &[]);
    assert_eq!(states, ["telegram needs_you"], "{said}");
    assert!(said.contains("ouro connect telegram"), "{said}");
    new.untouched();

    // One that stopped just now may come back with it. That only matters to who can set it up here.
    let mut new = new;
    new.copies = json!([{"name": "Old Mac", "here": false, "senses": [], "stopped": true,
        "seen_s_ago": 5, "alive": false}]);
    let (said, _) = new.bring(&[&TELEGRAM_BOT], &kept);
    assert!(said.contains("can't hear its copies"), "{said}");
    let (said, _) = new.bring(&[&TELEGRAM_BOT], &[]);
    assert!(said.contains("vault doesn't have it yet"), "{said}");
    assert!(!said.contains("can't be heard yet"), "{said}");
    new.hears = false;
    let (said, _) = new.bring(&[&TELEGRAM_BOT], &[]);
    assert!(said.contains("can't be heard yet"), "{said}");
    new.untouched();

    let here = Mac::new().alone();
    here.says.replace(vec![working()]);
    let (_, states) = here.bring(&[&TELEGRAM_BOT], &kept);
    assert_eq!(states, ["telegram here"]);
    here.untouched();
}

/// Gives `new` a git remote, and says what makes a computer one of those that share it.
fn sharing(new: &Mac) -> impl Fn(&str) -> Place + use<> {
    let bundle = new.bundle();
    let remote = bundle.with_extension("remote");
    let git = |args: &[&str]| {
        let done = std::process::Command::new("git").args(args).status();
        assert!(done.unwrap().success(), "{args:?}");
    };
    let (at, to) = (bundle.to_str().unwrap(), remote.to_str().unwrap());
    git(&["init", "-q", "--bare", to]);
    git(&["init", "-q", at]);
    git(&["-C", at, "remote", "add", "origin", to]);
    std::fs::write(bundle.join(".gitignore"), "state/\n").unwrap();
    move |machine| Place {
        bundle: bundle.clone(),
        remote: "origin".into(),
        machine: machine.to_lowercase(),
        name: format!("{machine} Mac"),
        host: machine.into(),
        vault: None,
    }
}

/// `new` brings `channel` just after another computer took it: both had looked, neither had it.
fn loses(new: &mut Mac, channel: &'static Channel, kept: &[Value]) {
    let place = sharing(new);
    let theirs = copies::claim(&place("Other"), channel.id, 1_800_000_000_000, &[]).unwrap();
    assert!(matches!(theirs, ChannelClaim::Ours(_)), "{theirs:?}");
    new.place = Some(place("New"));
    new.says.replace(vec![json!({})]);
    new.restarts.borrow_mut().clear();
    let (said, states) = new.bring(&[channel], kept);
    assert_eq!(states, [format!("{} elsewhere", channel.id)], "{said}");
    assert!(said.contains("stays on Other Mac"), "{said}");
    assert!(new.restarts.borrow().is_empty());
}

#[test]
fn a_channel_another_computer_takes_at_the_same_moment_stays_there() {
    let old = Mac::new();
    old.connect(TOKEN);
    let mut new = Mac::new().alone();
    loses(&mut new, &TELEGRAM_BOT, &[old.record(&TELEGRAM_BOT)]);
}

#[test]
fn a_channel_on_a_machine_declared_gone_can_be_brought_here() {
    let old = Mac::new();
    old.connect(TOKEN);
    let mut new = Mac::new().alone();
    let place = sharing(&new);
    let claimed = copies::claim(&place("Other"), "telegram", 1_800_000_000_000, &[]).unwrap();
    assert!(matches!(claimed, ChannelClaim::Ours(_)));
    new.place = Some(place("New"));
    new.copies = json!([{
        "machine": "other", "name": "Other Mac", "here": false, "gone": true,
        "alive": false, "seen_s_ago": 180, "senses": ["telegram"]
    }]);
    new.needs_a_restart(2);
    let (said, states) = new.bring(&[&TELEGRAM_BOT], &[old.record(&TELEGRAM_BOT)]);
    assert_eq!(states, ["telegram here"], "{said}");
    let other = copies::claim(&place("Other"), "telegram", 1_800_000_000_000, &[]).unwrap();
    assert!(matches!(other, ChannelClaim::Theirs(_)), "{other:?}");
}

#[test]
fn a_phone_line_another_computer_takes_at_the_same_moment_stays_there() {
    let old = Phones::new(vec![number(1, json!({}))]);
    let listen = free();
    assert_eq!(old.connect(&both(), &line(&listen)).0, "done");
    let mut new = Phones::new(vec![number(1, json!({"voice_url": ANSWER}))]);
    new.mac = new.mac.alone();
    loses(&mut new.mac, &VOICE, &[old.mac.record(&VOICE)]);

    // So does one that still has the line's job from before.
    let mut back = Phones::new(vec![number(1, json!({}))]);
    assert_eq!(back.connect(&both(), &line(&listen)).0, "done");
    back.mac = back.mac.alone();
    loses(&mut back.mac, &VOICE, &[old.mac.record(&VOICE)]);
}

#[test]
fn a_channel_from_before_there_were_records_gets_one_when_it_is_set_up_again() {
    let mut mac = Mac::new().alone();
    assert_eq!(mac.connect(TOKEN).0, "done");
    let place = sharing(&mac);
    mac.place = Some(place("New"));
    assert_eq!(mac.connect(TOKEN).0, "done");
    let other = copies::claim(&place("Other"), "telegram", 1_800_000_000_000, &[]).unwrap();
    assert!(matches!(other, ChannelClaim::Theirs(_)), "{other:?}");

    // It works on without its remote, and says that the others weren't told.
    let remote = mac.bundle().with_extension("remote");
    std::fs::rename(&remote, remote.with_extension("away")).unwrap();
    let (state, said) = mac.connect(TOKEN);
    assert_eq!(state, "done", "{said}");
    assert!(said.contains("couldn't be told"), "{said}");
}

/// Its address picks the computer, so it may be set up on several and needs no remote.
#[test]
fn a_phone_line_set_up_by_hand_asks_no_other_computer() {
    let mut phones = Phones::new(vec![number(1, json!({}))]);
    let place = sharing(&phones.mac);
    let remote = phones.mac.bundle().with_extension("remote");
    std::fs::rename(&remote, remote.with_extension("away")).unwrap();
    phones.mac.place = Some(place("New"));
    let (state, said) = phones.connect(&both(), &line(&free()));
    assert_eq!(state, "done", "{said}");
}

#[test]
fn a_busy_agent_is_restarted_once_and_says_so() {
    let old = Mac::new();
    old.connect(TOKEN);
    let new = Mac::new().alone();
    new.says.replace(vec![json!({})]);
    new.turns.set(Some(1));
    let (said, states) = new.bring(&[&TELEGRAM_BOT], &[old.record(&TELEGRAM_BOT)]);
    assert_eq!(states, ["telegram restarting"], "{said}");
    assert_eq!(*new.restarts.borrow(), [(false, true)]);
}

#[test]
fn texts_only_come_to_the_same_apple_account() {
    let texts = Texts::new(&[]);
    let old = Mac::new();
    let listen = free();
    assert_eq!(old.imessage(&texts, "right one", &listen).0, "done");
    let kept = [old.record(&MESSAGES)];
    assert_eq!(kept[0]["account"], "ada@example.com");

    let theirs = Texts::that_says(&[], json!({}), json!({"active_alias": "sam@example.com"}));
    let new = Mac::new().alone();
    new.needs_a_restart(2);
    let mut record = kept[0].clone();
    let options = record["options"].as_array_mut().unwrap();
    let server = options.iter_mut().find(|o| **o == texts.at).unwrap();
    *server = json!(theirs.at);
    let (said, states) = new.bring(&[&MESSAGES], &[record]);
    assert_eq!(states, ["imessage needs_you"], "{said}");
    assert!(said.contains("sam@example.com"), "{said}");
    assert!(theirs.posts_to().is_empty());
    new.untouched();

    new.needs_a_restart(2);
    let (said, states) = new.bring(&[&MESSAGES], &kept);
    assert_eq!(states, ["imessage here"], "{said}");
    assert!(!said.contains("right one"), "{said}");
    let secret = new.webhook_secret().unwrap();
    let post = format!("http://{listen}/webhook?secret={secret}");
    assert_eq!(texts.posts_to(), [post], "{said}");
}

#[test]
fn a_phone_number_still_rings_the_agent() {
    let old = Phones::new(vec![number(1, json!({}))]);
    let listen = free();
    assert_eq!(old.connect(&both(), &line(&listen)).0, "done");
    let kept = [old.mac.record(&VOICE)];
    let mut free_only = Phones::new(vec![number(2, json!({}))]);
    free_only.mac = free_only.mac.alone();
    free_only.mac.needs_a_restart(2);
    let (said, states) = free_only.mac.bring(&[&VOICE], &kept);
    assert_eq!(states, ["voice needs_you"], "{said}");
    assert_eq!(free_only.now(0)["voice_url"], "");
    free_only.mac.untouched();

    let mut new = Phones::new(vec![
        number(1, json!({"voice_url": ANSWER})),
        number(2, json!({})),
    ]);
    new.mac = new.mac.alone();
    new.mac.needs_a_restart(2);
    let (said, states) = new.mac.bring(&[&VOICE], &kept);
    assert_eq!(states, ["voice here"], "{said}");
    assert!(said.contains("Call +15550000001"), "{said}");
    assert_eq!(new.now(1)["voice_url"], "");
    assert_eq!(new.mac.kept(TWILIO_ACCOUNT), old.mac.kept(TWILIO_ACCOUNT));
    assert_eq!(new.mac.restarts.borrow().len(), 1);
}

#[test]
fn a_phone_line_comes_with_the_speech_model_it_had() {
    for model in ["tts-other", "none"] {
        let old = Phones::new(vec![number(1, json!({}))]);
        let listen = free();
        let had = Line {
            speech_model: Some(model),
            ..line(&listen)
        };
        assert_eq!(old.connect(&both(), &had).0, "done");
        let mut new = Phones::new(vec![number(1, json!({"voice_url": ANSWER}))]);
        new.mac = new.mac.alone();
        new.mac.needs_a_restart(2);
        let (said, states) = new.mac.bring(&[&VOICE], &[old.mac.record(&VOICE)]);
        assert_eq!(states, ["voice here"], "{said}");
        let job = new.mac.job_of("voice");
        let at = job.iter().position(|option| option == "--speech-model");
        let has = at.map_or("none", |at| job[at + 1].as_str());
        assert_eq!(has, model, "{job:?}");
    }
}

#[test]
fn a_phone_line_comes_with_what_held_its_calls() {
    for model in ["gpt-realtime-2.1", "none"] {
        let old = Phones::new(vec![number(1, json!({}))]);
        let listen = free();
        let had = Line {
            realtime_model: Some(model),
            ..line(&listen)
        };
        assert_eq!(old.connect(&both(), &had).0, "done");
        let mut new = Phones::new(vec![number(1, json!({"voice_url": ANSWER}))]);
        new.mac = new.mac.alone();
        new.mac.needs_a_restart(2);
        let (said, states) = new.mac.bring(&[&VOICE], &[old.mac.record(&VOICE)]);
        assert_eq!(states, ["voice here"], "{said}");
        let talks = new.mac.job_of("voice").contains(&"--talks".into());
        assert_eq!(talks, model != "none");
    }
}

#[test]
fn a_phone_line_already_here_keeps_its_own_speech_model() {
    let old = Phones::new(vec![number(1, json!({}))]);
    let listen = free();
    let without = Line {
        speech_model: Some("none"),
        ..line(&listen)
    };
    assert_eq!(old.connect(&both(), &without).0, "done");
    let mut here = Phones::new(vec![number(1, json!({}))]);
    assert_eq!(here.connect(&both(), &line(&listen)).0, "done");
    here.mac = here.mac.alone();
    here.mac.needs_a_restart(2);
    let (said, states) = here.mac.bring(&[&VOICE], &[old.mac.record(&VOICE)]);
    assert_eq!(states, ["voice here"], "{said}");
    let job = here.mac.job_of("voice");
    assert!(job.contains(&"gpt-4o-mini-tts".into()), "{job:?}");
}

#[test]
fn a_brought_line_whose_key_lost_its_speech_model_says_what_works() {
    let old = Phones::new(vec![number(1, json!({}))]);
    let listen = free();
    assert_eq!(old.connect(&both(), &line(&listen)).0, "done");
    let mut record = old.mac.record(&VOICE);
    record["secrets"][OPENAI_ACCOUNT] = json!("sk-no-speech");
    let mut new = Phones::new(vec![number(1, json!({"voice_url": ANSWER}))]);
    new.mac = new.mac.alone();
    new.mac.needs_a_restart(2);
    let (said, states) = new.mac.bring(&[&VOICE], &[record]);
    assert_eq!(states, ["voice needs_you"], "{said}");
    assert!(said.contains("--bring"), "{said}");
    assert!(
        said.contains("--speech-model none --api-key-file"),
        "{said}"
    );
    assert!(!said.contains("--speech-model gpt"), "{said}");
    // Nothing is saved here yet, so the file needs both.
    assert!(!said.contains("only the one to change"), "{said}");
    new.mac.untouched();
}

#[test]
fn an_openai_outage_while_bringing_a_line_asks_for_no_keys() {
    let old = Phones::new(vec![number(1, json!({}))]);
    let listen = free();
    assert_eq!(old.connect(&both(), &line(&listen)).0, "done");
    let mut record = old.mac.record(&VOICE);
    record["secrets"][OPENAI_ACCOUNT] = json!("sk-busy");
    let mut new = Phones::new(vec![number(1, json!({"voice_url": ANSWER}))]);
    new.mac = new.mac.alone();
    new.mac.needs_a_restart(2);
    let (said, states) = new.mac.bring(&[&VOICE], &[record]);
    assert_eq!(states, ["voice needs_you"], "{said}");
    assert!(said.contains("OpenAI could not be used"), "{said}");
    assert!(
        said.contains("goes on from here") && said.contains("--bring"),
        "{said}"
    );
    assert!(!said.contains("--api-key-file"), "{said}");
    new.mac.untouched();
}

#[test]
fn a_line_set_up_here_since_keeps_what_was_chosen_here() {
    let old = Phones::new(vec![number(1, json!({}))]);
    let (before, now) = (free(), free());
    let had = Line {
        voice: Some("ash"),
        ..line(&before)
    };
    assert_eq!(old.connect(&both(), &had).0, "done");
    let mut here = Phones::new(vec![number(1, json!({}))]);
    // Without a voice named, it has the usual one.
    let chosen = Line {
        speech_model: Some("none"),
        ..line(&now)
    };
    assert_eq!(here.connect(&both(), &chosen).0, "done");
    let job = here.mac.job_of("voice");
    here.mac = here.mac.alone();
    here.mac.needs_a_restart(2);
    let (said, states) = here.mac.bring(&[&VOICE], &[old.mac.record(&VOICE)]);
    assert_eq!(states, ["voice here"], "{said}");
    assert_eq!(here.mac.job_of("voice"), job, "{said}");
}

#[test]
fn a_line_here_whose_key_lost_its_speech_model_says_a_whole_command() {
    let old = Phones::new(vec![number(1, json!({}))]);
    let listen = free();
    assert_eq!(old.connect(&both(), &line(&listen)).0, "done");
    let mut here = Phones::new(vec![number(1, json!({}))]);
    assert_eq!(here.connect(&both(), &line(&listen)).0, "done");
    let service = "ouroboros-v2.ada";
    let keychain = &here.mac.keychain;
    keychain
        .set(service, OPENAI_ACCOUNT, "sk-no-speech")
        .unwrap();
    here.mac = here.mac.alone();
    here.mac.needs_a_restart(2);
    let (said, states) = here.mac.bring(&[&VOICE], &[old.mac.record(&VOICE)]);
    assert_eq!(states, ["voice needs_you"], "{said}");
    assert!(said.contains("ouro connect voice"), "{said}");
    assert!(said.contains("--speech-model none` again"), "{said}");
}

#[test]
fn only_a_channel_that_works_is_kept_and_an_older_one_never_wins() {
    let mac = Mac::new();
    mac.connect(TOKEN);
    let good = json!({"connected": true, "health": null});
    for bad in [json!({"connected": false}), broken()] {
        assert!(mac.on(&TELEGRAM_BOT, |here| here.due(&bad, None)).is_none());
    }
    let (at, _) = mac.on(&TELEGRAM_BOT, |here| here.due(&good, None)).unwrap();
    assert!(mac.on(&TELEGRAM_BOT, |h| h.due(&good, Some(at))).is_none());

    let home = tempfile::tempdir().unwrap();
    let server = StandIn::start("ada@example.com", "channels");
    let vault = server.vault(home.path(), "ada");
    let made = |changed: u64| json!({"version": 1, "changed": changed});
    let kept = || {
        let kept = vault.channel("telegram").unwrap().unwrap();
        serde_json::from_str::<Value>(&kept).unwrap()
    };
    save(&vault, "telegram", &made(5)).unwrap();
    save(&vault, "telegram", &made(4)).unwrap();
    assert_eq!(kept(), made(5));
    save(&vault, "telegram", &made(6)).unwrap();
    assert_eq!(kept(), made(6));

    // A job somebody set up by hand stays theirs.
    let plist = std::fs::read_to_string(mac.plist()).unwrap();
    let by_hand = plist.replace("--offset-file", "--other-file");
    std::fs::write(mac.plist(), by_hand).unwrap();
    let (_, record) = mac.on(&TELEGRAM_BOT, |here| here.due(&good, None)).unwrap();
    assert!(record.unwrap().is_none());
}

#[test]
fn teams_comes_with_its_organisations_and_says_what_azure_needs() {
    const OTHER: &str = "11111111-2222-3333-4444-555555555555";
    let mut old = Mac::new();
    old.api = microsoft("botframework.com");
    let at = free();
    assert_eq!(old.teams("right~one", &bot(&at)).0, "done");
    let mut kept = old.record(&TEAMS);
    let options = kept["options"].as_array_mut().unwrap();
    options.extend([json!("--allowed-tenant"), json!(OTHER)]);

    let mut new = Mac::new().alone();
    new.api = old.api.clone();
    new.needs_a_restart(2);
    let (said, states) = new.bring(&[&TEAMS], &[kept]);
    assert_eq!(states, ["teams needs_you"], "{said}");
    assert!(said.contains("messaging endpoint"), "{said}");
    assert!(!said.contains("right~one"), "{said}");
    assert_eq!(new.app_secret().as_deref(), Some("right~one"));
    let job = new.job_of("teams");
    let tenants = job.windows(2).filter(|o| o[0] == "--allowed-tenant");
    assert_eq!(tenants.count(), 2, "{job:?}");
    assert_eq!(new.restarts.borrow().len(), 1);
}

#[test]
fn a_machine_gone_quiet_keeps_its_channel_until_it_is_known_to_have_stopped() {
    let old = Mac::new();
    old.connect(TOKEN);
    let kept = [old.record(&TELEGRAM_BOT)];
    let quiet = |name: &str, s: u64| {
        json!({"name": name, "here": false, "senses": ["telegram"], "seen_s_ago": s,
            "alive": false, "stopped": false})
    };

    let mut new = Mac::new();
    new.says.replace(vec![json!({})]);
    // The one heard from last takes the longest to wait out.
    new.copies = json!([
        quiet("Older Mac", 900),
        quiet("Old Mac", 390),
        quiet("Oldest Mac", 1100)
    ]);
    let (said, states) = new.bring(&[&TELEGRAM_BOT], &kept);
    assert_eq!(states, ["telegram elsewhere"], "{said}");
    assert!(
        said.contains("stays on Old Mac, which was last heard from 7 minutes ago"),
        "{said}"
    );
    assert!(said.contains("--stopped-there"), "{said}");
    assert!(!said.contains("has it now"), "{said}");
    new.untouched();

    let (_, said) = new.connect(TOKEN);
    assert!(said.contains("last heard from 7 minutes ago"), "{said}");
    assert!(said.contains("run this again in 14 minutes"), "{said}");
    new.untouched();

    // One heard from just now has it, however many are quiet; after a minute it says how long ago.
    let runs = json!({"name": "Desk Mac", "here": false, "senses": ["telegram"], "seen_s_ago": 100,
        "alive": true});
    new.copies = json!([quiet("Old Mac", 190), runs]);
    let (said, _) = new.bring(&[&TELEGRAM_BOT], &kept);
    assert!(
        said.contains("stays on Desk Mac, which has it now (last heard from 2 minutes ago)."),
        "{said}"
    );

    // However long it sleeps, it stays there until someone says that it doesn't run there.
    let mut new = Mac::new().alone();
    new.needs_a_restart(2);
    let copies = json!([quiet("Old Mac", 200_000), new.copies[0]]);
    new.copies = copies.clone();
    let (said, states) = new.bring(&[&TELEGRAM_BOT], &kept);
    assert_eq!(states, ["telegram elsewhere"], "{said}");
    new.untouched();

    new.copies = without_gone(copies, true, &BTreeMap::new(), 0);
    new.needs_a_restart(2);
    let (said, states) = new.bring(&[&TELEGRAM_BOT], &kept);
    assert_eq!(states, ["telegram here"], "{said}");
    assert!(
        said.contains("for good on Old Mac: run `ouro-v2 down --agent ada`"),
        "{said}"
    );

    // One that was stopped has closed its senses, and starts them again at its next login.
    let mut new = Mac::new().alone();
    new.copies = json!([{"name": "Old Mac", "here": false, "stopped": true, "seen_s_ago": 300,
        "senses": [], "senses_worked": ["telegram"]}, new.copies[0]]);
    new.needs_a_restart(2);
    let (said, states) = new.bring(&[&TELEGRAM_BOT], &kept);
    assert_eq!(states, ["telegram here"], "{said}");
    assert!(
        said.contains("for good on Old Mac: run `ouro-v2 down --agent ada`"),
        "{said}"
    );
}

#[test]
fn a_machine_whose_sense_was_restarting_at_its_last_note_keeps_its_channel() {
    let old = Mac::new();
    old.connect(TOKEN);
    let kept = [old.record(&TELEGRAM_BOT)];
    for (seen, says) in [(20, "where it worked"), (2_000, "may only be asleep")] {
        let mut new = Mac::new().alone();
        new.copies = json!([{"name": "Old Mac", "here": false, "stopped": false,
            "seen_s_ago": seen, "senses": [], "senses_worked": ["telegram"]}, new.copies[0]]);
        let (said, states) = new.bring(&[&TELEGRAM_BOT], &kept);
        assert_eq!(states, ["telegram elsewhere"], "{said}");
        assert!(said.contains(says), "{said}");
        new.untouched();
    }
}

#[test]
fn only_a_quiet_machine_or_one_declared_lost_since_it_was_heard_is_gone() {
    let now = 10_000_000;
    let copies = json!([
        {"machine": "here", "here": true, "seen_s_ago": 900},
        {"machine": "runs", "here": false, "seen_s_ago": 20},
        {"machine": "quiet", "here": false, "seen_s_ago": 900},
        {"machine": "lost", "here": false, "seen_s_ago": 900},
        {"machine": "back", "here": false, "seen_s_ago": 20},
    ]);
    let lost = BTreeMap::from(["lost", "back"].map(|id| (id.to_string(), now - 600_000)));
    let gone = |stopped_there| -> Vec<String> {
        let all = without_gone(copies.clone(), stopped_there, &lost, now);
        let all = all.as_array().unwrap().iter().filter(|c| c["gone"] == true);
        all.map(|c| c["machine"].as_str().unwrap().into()).collect()
    };
    assert_eq!(gone(false), ["lost"]);
    assert_eq!(gone(true), ["quiet", "lost"]);
}
