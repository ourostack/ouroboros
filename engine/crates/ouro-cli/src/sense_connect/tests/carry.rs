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
        let out = told("ada", &self.bundle(), brought);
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
        self.id = "new";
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
    // Its job there is all there is of Teams until the vault has it, so that is saved first.
    let (telegram, teams) = said.split_once("teams").unwrap();
    assert!(
        telegram.contains("`ouro update` and then `ouro-v2 down"),
        "{said}"
    );
    assert!(telegram.contains("launchctl bootout gui/$UID/"), "{said}");
    let save = "run `ouro update` there first, wait two minutes so the agent's vault has";
    let by_hand = "and run `ouro connect teams --agent ada` here";
    assert!(!telegram.contains(save), "{said}");
    assert!(teams.contains(save) && teams.contains(by_hand), "{said}");
    new.untouched();

    // The same for one that has gone quiet.
    new.copies = json!([{"name": "Old Mac", "machine": "old", "here": false,
        "senses": ["teams"], "seen_s_ago": 90_000, "alive": false}, {"here": true, "alive": true}]);
    let (said, states) = new.bring(&[&TEAMS], &[]);
    assert_eq!(states, ["teams elsewhere"], "{said}");
    assert!(said.contains(save) && said.contains(by_hand), "{said}");
    assert!(
        said.contains("(its id is `old`), and then run `ouro connect teams"),
        "{said}"
    );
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

    let here = Mac::new().alone();
    here.says.replace(vec![working()]);
    let (_, states) = here.bring(&[&TELEGRAM_BOT], &kept);
    assert_eq!(states, ["telegram here"]);
    here.untouched();
}

/// Its job there starts again at the next login, whichever computer the vault's copy names.
#[test]
fn every_computer_that_stopped_gets_the_line_that_ends_its_channel() {
    for (id, on) in [
        ("old", "On Desk Mac, paste"),
        ("new", "On old Mac and on Desk Mac, paste"),
    ] {
        let old = Mac::new();
        old.connect(TOKEN);
        let kept = [old.record(&TELEGRAM_BOT)];
        let mut new = Mac::new().alone();
        new.id = id;
        let stopped = |machine: &str, name: &str| {
            json!({"machine": machine, "name": name, "here": false, "stopped": true,
                "senses": ["telegram"], "seen_s_ago": 90_000, "alive": false})
        };
        new.copies = json!([stopped("desk", "Desk Mac"), new.copies[0]]);
        if id == "new" {
            let copies = new.copies.as_array_mut().unwrap();
            copies.push(stopped("old", "old Mac"));
        }
        new.needs_a_restart(2);
        let (said, states) = new.bring(&[&TELEGRAM_BOT], &kept);
        assert_eq!(states, ["telegram here"], "{said}");
        assert!(said.contains(on), "{said}");

        // The vault may never get one that somebody set up there by hand.
        new.says.replace(vec![json!({})]);
        let mut last = stopped("mini", "Mini Mac");
        last["senses"] = json!(["teams"]);
        new.copies[0]["senses"] = json!(["teams"]);
        new.copies.as_array_mut().unwrap().insert(0, last);
        let (said, states) = new.bring(&[&TEAMS], &[]);
        assert_eq!(states, ["teams needs_you"], "{said}");
        assert!(
            said.contains("on Mini Mac, start the agent again"),
            "{said}"
        );
        // Started on both, both would answer.
        assert!(!said.contains("Desk Mac, start"), "{said}");
        assert!(
            said.contains("on Mini Mac and on Desk Mac, paste"),
            "{said}"
        );
        let line = "bot.ouro.v2.ada.teams.plist`. Then run `ouro connect teams --agent ada` here";
        assert!(said.contains(line), "{said}");
    }
}

/// Its old computer may be asleep, or have its sync off, and then says nothing.
#[test]
fn a_clone_takes_a_channel_only_from_a_computer_that_said_it_stopped() {
    let old = Mac::new();
    old.connect(TOKEN);
    let kept = old.record(&TELEGRAM_BOT);
    assert_eq!(kept["machine"], json!({"id": "old", "name": "old Mac"}));
    let mut before = kept.clone();
    before.as_object_mut().unwrap().remove("machine");

    let mut new = Mac::new().alone();
    let down = "`ouro update` and then `ouro-v2 down --agent ada` there";
    let lost = "declare the machine `old Mac` lost (its id is `old`)";
    let unload =
        "paste this in Terminal there: `launchctl bootout gui/$UID/bot.ouro.v2.ada.telegram;";
    // Nobody can declare a computer lost that was never heard from, so a person vouches.
    let vouch = "Then run `ouro connect telegram --agent ada` here";
    for (record, stands, on, then) in [
        (&kept, Standing::MayRun, "old Mac", vec![down, unload, lost]),
        (
            &kept,
            Standing::NeverHeard,
            "old Mac",
            vec![down, unload, vouch],
        ),
        (
            &before,
            Standing::NeverHeard,
            "the computer it came from",
            vec!["run `ouro update` there", unload, vouch],
        ),
    ] {
        new.old = stands;
        new.says.replace(vec![json!({})]);
        let (said, states) = new.bring(&[&TELEGRAM_BOT], std::slice::from_ref(record));
        assert_eq!(states, ["telegram elsewhere"], "{said}");
        let stays = format!("stays on {on}, because");
        assert!(said.contains(&stays), "{said}");
        assert!(then.iter().all(|then| said.contains(then)), "{said}");
        new.untouched();
    }

    // Its own record needs nobody's word, and one declared lost has nothing left to end.
    let line = "launchctl bootout gui/$UID/bot.ouro.v2.ada.telegram; rm -f ~/Library/LaunchAgents/bot.ouro.v2.ada.telegram.plist";
    let file = format!("On old Mac, paste this in Terminal: `{line}`");
    for (id, stands, warns) in [
        ("new", Standing::Stopped, true),
        ("new", Standing::Lost, false),
        ("old", Standing::MayRun, false),
    ] {
        let mut mac = Mac::new().alone();
        (mac.id, mac.old) = (id, stands);
        mac.needs_a_restart(2);
        let (said, states) = mac.bring(&[&TELEGRAM_BOT], std::slice::from_ref(&kept));
        assert_eq!(states, ["telegram here"], "{said}");
        assert_eq!(said.contains(&file), warns, "{said}");
        assert_eq!(said.contains("paste this in Terminal"), warns, "{said}");
    }
}

/// The next run finds the channel here already and has nothing more to say.
#[test]
fn a_channel_set_up_before_an_error_still_warns_of_its_old_computer() {
    let old = Mac::new();
    old.connect(TOKEN);
    let mut new = Mac::new().alone();
    new.says.replace(vec![json!({})]);
    new.comes_back = false;
    let (said, states) = new.bring(&[&TELEGRAM_BOT], &[old.record(&TELEGRAM_BOT)]);
    assert_eq!(states, ["telegram needs_you"], "{said}");
    assert_eq!(new.restarts.borrow().len(), 1);
    assert!(
        said.contains("On old Mac, paste this in Terminal"),
        "{said}"
    );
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
    assert!(
        said.contains("On old Mac, paste this in Terminal"),
        "{said}"
    );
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
    new.mac.untouched();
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
    // One kept before records said whose they are, as this same computer now says it.
    let mut whose = made(6);
    whose["machine"] = json!({"id": "old", "name": "old Mac"});
    save(&vault, "telegram", &whose).unwrap();
    save(&vault, "telegram", &made(6)).unwrap();
    assert_eq!(kept(), whose);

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
    assert!(said.contains("bot.ouro.v2.ada.teams.plist"), "{said}");
    assert!(!said.contains("right~one"), "{said}");
    assert_eq!(new.app_secret().as_deref(), Some("right~one"));
    let job = new.job_of("teams");
    let tenants = job.windows(2).filter(|o| o[0] == "--allowed-tenant");
    assert_eq!(tenants.count(), 2, "{job:?}");
    assert_eq!(new.restarts.borrow().len(), 1);
}

#[test]
fn a_machine_gone_quiet_says_since_when_and_how_long_to_wait() {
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

    // No silence is long enough to say that it stopped, even for a channel this computer saved.
    for id in ["new", "old"] {
        let mut new = Mac::new().alone();
        new.id = id;
        new.says.replace(vec![json!({})]);
        new.copies = json!([
            quiet("Older Mac", 90_000),
            quiet("Old Mac", 1200),
            new.copies[0]
        ]);
        let (said, states) = new.bring(&[&TELEGRAM_BOT], &kept);
        assert_eq!(states, ["telegram elsewhere"], "{said}");
        assert!(said.contains("ouro-v2 down --agent ada` there"), "{said}");
        assert!(said.contains("The same goes for Old Mac"), "{said}");
        new.untouched();
    }

    // One declared lost holds nothing back, however lately it spoke before.
    let declared = |s: u64| {
        let mut new = Mac::new().alone();
        new.old = Standing::Lost;
        let mut lost = quiet("old Mac", s);
        lost["machine"] = json!("old");
        new.copies = json!([lost, new.copies[0]]);
        new
    };
    let new = declared(100);
    new.needs_a_restart(2);
    let (said, states) = new.bring(&[&TELEGRAM_BOT], &kept);
    assert_eq!(states, ["telegram here"], "{said}");
    assert_eq!(declared(390).connect(TOKEN).0, "done");
}
