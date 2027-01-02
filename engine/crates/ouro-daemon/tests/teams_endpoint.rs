//! The Teams bot's one address across the agent's copies, each with its own bundle folder and
//! store, sharing only the bundle's git remote. The copies tell which one the bot points at,
//! prove it lost only when its address stops answering, and name the copy first in line to take
//! Teams; nothing ever moves the bot. The bot's registration and every address are made up:
//! nothing here reaches Azure, Teams or a tunnel.

use crate::copy_repos::{init_bundle, init_remote};
use ouro_arc::ArcStore;
use ouro_core::telemetry::{MemorySink, NullSink};
use ouro_core::{Clock, ManualClock};
use ouro_daemon::heart::copies::{Copies, Here, Place, Readiness, readiness, report};
use ouro_daemon::senses::teams_endpoint::{
    Bot, Controller, Doubt, Endpoint, Look, Probe, Setup, Unread, Unready, Verdict,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};

const SECOND: u64 = 1_000;
const MINUTE: u64 = 60 * SECOND;
const T0: u64 = 1_800_000_000_000;
const BOT_A: &str = "00000000-0000-0000-0000-00000000000a";
const BOT_B: &str = "00000000-0000-0000-0000-00000000000b";

fn url(machine: &str) -> String {
    format!("https://{machine}.example.test/api/messages")
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap()
}

/// What the copies share besides their notes: each bot's registration and which addresses
/// answer.
#[derive(Default)]
struct Net {
    /// Where each bot points, by app id.
    points: Mutex<HashMap<String, String>>,
    /// Machines whose reads of the bot fail.
    unreadable: Mutex<HashSet<String>>,
    /// Addresses nothing serves.
    down: Mutex<HashSet<String>>,
    /// An address that fails from one machine only.
    cut: Mutex<HashSet<(String, String)>>,
    /// Machines whose own sense-teams fails its proof.
    broken: Mutex<HashSet<String>>,
    /// Machines whose model provider refuses the agent's sign-in.
    refused: Mutex<HashSet<String>>,
    /// Every address any copy asked.
    probed: Mutex<Vec<String>>,
}

struct Fake {
    machine: String,
    net: Arc<Net>,
    controller: Arc<Mutex<Controller>>,
}

impl Look for Fake {
    fn prove(&self, url: &str, _health: &str, _app_id: &str) -> Result<(), Unready> {
        if lock(&self.net.broken).contains(&self.machine) {
            return Err(Unready::SenseUnhealthy);
        }
        if lock(&self.net.down).contains(url) {
            return Err(Unready::AddressUnproved);
        }
        Ok(())
    }

    fn probe(&self, url: &str) -> Probe {
        lock(&self.net.probed).push(url.to_string());
        let cut = (self.machine.clone(), url.to_string());
        if lock(&self.net.down).contains(url) || lock(&self.net.cut).contains(&cut) {
            Probe::Fails
        } else {
            Probe::Answers
        }
    }

    fn controller(&self) -> Controller {
        *lock(&self.controller)
    }

    fn model_refused(&self) -> bool {
        lock(&self.net.refused).contains(&self.machine)
    }

    fn read(&self, bot: &Bot) -> Result<String, Unread> {
        if lock(&self.net.unreadable).contains(&self.machine) {
            return Err(Unread::Failed);
        }
        let points = lock(&self.net.points);
        points.get(&bot.app_id).cloned().ok_or(Unread::OtherBot)
    }
}

struct World {
    dir: tempfile::TempDir,
    clock: Arc<ManualClock>,
    net: Arc<Net>,
}

struct Copy {
    machine: &'static str,
    copies: Arc<Copies>,
    endpoint: Arc<Endpoint>,
    log: Arc<MemorySink>,
    /// Its operator's setup, which a test may change.
    setup: Arc<Mutex<Option<Setup>>>,
    /// What else on its machine may move the bot, which a test may change.
    controller: Arc<Mutex<Controller>>,
}

impl Copy {
    fn verdict(&self) -> Verdict {
        self.endpoint.word().unwrap().verdict
    }
}

/// How a copy is set up for Teams.
struct As {
    offers: Option<String>,
    bot: &'static str,
    controller: Controller,
}

impl As {
    fn usual(machine: &str) -> Self {
        Self {
            offers: Some(url(machine)),
            bot: BOT_A,
            controller: Controller::None,
        }
    }
}

impl World {
    /// Bot A points at `mini`'s address.
    fn new() -> Self {
        let world = Self {
            dir: tempfile::tempdir().unwrap(),
            clock: Arc::new(ManualClock::new(T0)),
            net: Arc::default(),
        };
        lock(&world.net.points).insert(BOT_A.into(), url("mini"));
        init_remote(world.dir.path());
        world
    }

    fn root(&self, machine: &str) -> PathBuf {
        self.dir.path().join(machine).join("twin.ouro")
    }

    fn copy(&self, machine: &'static str) -> Copy {
        self.copy_as(machine, As::usual(machine))
    }

    fn copy_as(&self, machine: &'static str, set_up: As) -> Copy {
        let root = self.root(machine);
        std::fs::create_dir_all(root.join("state")).unwrap();
        let agent = json!({"name": "twin", "senses": {"teams": {"enabled": true}}, "sync": {"enabled": true}});
        std::fs::write(root.join("agent.json"), agent.to_string()).unwrap();
        std::fs::write(root.join(".gitignore"), "state/\n").unwrap();
        let key = format!("{}=", "A".repeat(43));
        std::fs::write(root.join("state/copies.key"), key).unwrap();
        init_bundle(&root, self.dir.path());
        let setup = set_up.offers.map(|offers| {
            let text = json!({
                "url": offers,
                "health": "http://127.0.0.1:3978/health",
                "bot": {"subscription": "sub-1", "resource_group": "rg", "name": "twin-bot",
                        "app_id": set_up.bot},
            });
            Setup::parse(&text.to_string()).unwrap()
        });
        let clock: Arc<dyn Clock> = self.clock.clone();
        let log = Arc::new(MemorySink::default());
        let controller = Arc::new(Mutex::new(set_up.controller));
        let look = Fake {
            machine: machine.into(),
            net: Arc::clone(&self.net),
            controller: Arc::clone(&controller),
        };
        let setup = Arc::new(Mutex::new(setup));
        let current = Arc::clone(&setup);
        let endpoint = Arc::new(Endpoint::new(
            machine,
            machine,
            Box::new(move || lock(&current).clone().ok_or(Unready::NotSetUp)),
            clock.clone(),
            Box::new(look),
            log.clone(),
        ));
        let says = Arc::clone(&endpoint);
        let place = Place {
            bundle: root.clone(),
            remote: "origin".into(),
            machine: machine.into(),
            name: machine.into(),
            host: format!("host-{machine}"),
            vault: None,
        };
        let copies = Arc::new(Copies::new(
            place,
            ArcStore::open_bundle(&root).unwrap(),
            clock,
            Box::new(move || Here {
                senses: vec!["teams".into()],
                people_senses: vec!["teams".into()],
                teams: says.word(),
                ..Here::default()
            }),
            Arc::new(NullSink),
        ));
        Copy {
            machine,
            copies,
            endpoint,
            log,
            setup,
            controller,
        }
    }

    /// Lets time pass for the copies that are up, a look at a time.
    fn pass(&self, ms: u64, up: &[&Copy]) {
        for _ in 0..ms.div_ceil(30 * SECOND) {
            self.clock.advance(30 * SECOND);
            for copy in up {
                copy.copies.beat();
            }
            for copy in up {
                copy.endpoint
                    .tick(&copy.copies.others(), copy.copies.observing());
            }
        }
    }

    /// Passes time until `copy` finds the holder lost, for at most `ms`; how long it took.
    fn until_lost(&self, ms: u64, copy: &Copy, up: &[&Copy]) -> Option<u64> {
        let from = self.clock.now_ms();
        for _ in 0..ms.div_ceil(30 * SECOND) {
            self.pass(30 * SECOND, up);
            if matches!(copy.verdict(), Verdict::Lost { .. }) {
                return Some(self.clock.now_ms() - from);
            }
        }
        None
    }

    /// `machine`'s address stops answering, from everywhere.
    fn lose(&self, machine: &str) {
        lock(&self.net.down).insert(url(machine));
    }

    /// Every copy's note as doctor reads them, as text.
    fn notes(&self, copy: &Copy) -> String {
        report(&self.root(copy.machine), self.clock.now_ms()).to_string()
    }

    /// What `copy` says about Teams in its note.
    fn says(&self, copy: &Copy) -> Value {
        let copies = report(&self.root(copy.machine), self.clock.now_ms());
        let its = copies
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["name"] == copy.machine);
        its.unwrap()["teams"].clone()
    }
}

/// The first of `machines` in line to take Teams.
fn first_of(machines: &[&'static str]) -> &'static str {
    let place =
        |machine: &str| -> [u8; 32] { Sha256::digest(format!("teams-endpoint\n{machine}")).into() };
    machines.iter().copied().min_by_key(|&m| place(m)).unwrap()
}

/// Held by the copy `holder`, whose machine id is its name here.
fn held(holder: &str, answers: Option<bool>, proves: bool) -> Verdict {
    Verdict::Held {
        holder: holder.into(),
        holder_machine: holder.into(),
        answers,
        proves,
    }
}

#[test]
fn a_lost_holder_is_named_with_the_first_in_line_and_the_bot_stays_where_it_points() {
    let w = World::new();
    let (mini, studio, laptop) = (w.copy("mini"), w.copy("studio"), w.copy("laptop"));
    w.pass(5 * MINUTE, &[&mini, &studio, &laptop]);
    assert_eq!(mini.verdict(), Verdict::Here);
    assert_eq!(laptop.verdict(), held("mini", Some(true), true));
    assert_eq!(w.says(&laptop)["verdict"]["kind"], "held");
    // The notes carry digests and codes: no address, no Azure name.
    let notes = w.notes(&laptop);
    let copies: Vec<Value> = serde_json::from_str(&notes).unwrap();
    for copy in &copies {
        let receives = copy["name"] == "mini";
        assert_eq!(copy["people_senses"], json!(["teams"]), "{copy}");
        let want = if receives {
            Readiness::Ready
        } else {
            Readiness::Standby
        };
        assert_eq!(readiness(copy), want, "{copy}");
    }
    for secret in ["example.test", "sub-1", "twin-bot", BOT_A, "\"rg\""] {
        assert!(!notes.contains(secret), "{secret} in {notes}");
    }

    // The mini dies: its daemon goes quiet and its address stops answering.
    w.lose("mini");
    let took = w.until_lost(10 * MINUTE, &laptop, &[&studio, &laptop]);
    let took = took.unwrap();
    // It waited for the mini to go unheard: 3 minutes in the simulation.
    assert!((3 * MINUTE..=4 * MINUTE).contains(&took), "{took}");
    let first = first_of(&["studio", "laptop"]);
    for copy in [&studio, &laptop] {
        let Verdict::Lost {
            holder,
            holder_machine,
            looks,
            first: named,
            first_machine,
        } = copy.verdict()
        else {
            panic!("{}: {:?}", copy.machine, copy.verdict());
        };
        assert_eq!((holder.as_str(), named.as_deref()), ("mini", Some(first)));
        assert_eq!(
            (holder_machine.as_str(), first_machine.as_deref()),
            ("mini", Some(first))
        );
        assert!(looks >= 3);
    }
    assert_eq!(lock(&w.net.points)[BOT_A], url("mini"));

    w.pass(10 * MINUTE, &[&studio, &laptop]);
    for copy in [&studio, &laptop] {
        let lost: Vec<_> = copy.log.events();
        let lost: Vec<_> = lost.iter().filter(|e| e.name == "holder_lost").collect();
        assert_eq!(lost.len(), 1, "{}", copy.machine);
        assert_eq!(lost[0].attrs["holder"], "mini");
        assert_eq!(lost[0].attrs["first"], first);
        let said = serde_json::to_string(&lost[0].attrs).unwrap();
        assert!(!said.contains("example.test"), "{said}");
    }

    // The mini comes back; the bot never moved, and it holds Teams again.
    lock(&w.net.down).clear();
    w.pass(5 * MINUTE, &[&mini, &studio, &laptop]);
    assert_eq!(studio.verdict(), held("mini", Some(true), true));
    assert_eq!(mini.verdict(), Verdict::Here);
}

#[test]
fn a_holder_whose_address_answers_is_never_lost_whatever_its_note_says() {
    // Its daemon is gone, but its address still answers.
    let w = World::new();
    let (mini, studio) = (w.copy("mini"), w.copy("studio"));
    w.pass(5 * MINUTE, &[&mini, &studio]);
    w.pass(20 * MINUTE, &[&studio]);
    assert_eq!(studio.verdict(), held("mini", Some(true), false));

    // It is heard, but says its sense doesn't work.
    let w = World::new();
    let (mini, studio) = (w.copy("mini"), w.copy("studio"));
    w.pass(5 * MINUTE, &[&mini, &studio]);
    lock(&w.net.broken).insert("mini".into());
    w.pass(20 * MINUTE, &[&mini, &studio]);
    assert_eq!(
        mini.endpoint.word().unwrap().why,
        Some(Unready::SenseUnhealthy)
    );
    assert_eq!(studio.verdict(), held("mini", Some(true), false));
}

#[test]
fn an_address_that_fails_from_one_copy_only_is_no_proof() {
    let w = World::new();
    let (mini, studio, laptop) = (w.copy("mini"), w.copy("studio"), w.copy("laptop"));
    w.pass(5 * MINUTE, &[&mini, &studio, &laptop]);
    lock(&w.net.cut).insert(("studio".into(), url("mini")));
    // While the mini proves its own address, its holding stands. A lost one is found in 3 to 4 minutes.
    w.pass(10 * MINUTE, &[&mini, &studio, &laptop]);
    let doubted = |doubt| Verdict::Doubted {
        holder: "mini".into(),
        holder_machine: "mini".into(),
        looks: 0,
        doubt,
    };
    let looks_aside = |v: Verdict| match v {
        Verdict::Doubted {
            holder,
            holder_machine,
            doubt,
            ..
        } => Verdict::Doubted {
            holder,
            holder_machine,
            looks: 0,
            doubt,
        },
        other => other,
    };
    assert_eq!(looks_aside(studio.verdict()), doubted(Doubt::HolderProves));
    // Once the mini goes quiet, the laptop still reaches its address.
    w.pass(10 * MINUTE, &[&studio, &laptop]);
    let reached = Doubt::Reached {
        by: "laptop".into(),
    };
    assert_eq!(looks_aside(studio.verdict()), doubted(reached));
    assert_eq!(laptop.verdict(), held("mini", Some(true), false));
}

#[test]
fn nothing_is_proven_lost_once_the_bot_cant_be_read() {
    // Reads work, then fail: the old answer isn't carried.
    let w = World::new();
    let (mini, studio) = (w.copy("mini"), w.copy("studio"));
    w.pass(5 * MINUTE, &[&mini, &studio]);
    lock(&w.net.unreadable).insert("studio".into());
    w.lose("mini");
    w.pass(10 * MINUTE, &[&studio]);
    assert_eq!(studio.verdict(), Verdict::Unreadable);
    let word = studio.endpoint.word().unwrap();
    assert!(word.unread && word.points_at.is_none());
}

#[test]
fn an_address_that_isnt_a_teams_one_is_invalid_and_never_asked() {
    for odd in [
        "http://mini.example.test/api/messages",
        "https://mini.example.test/api/messages?to=x",
        "https://me:pw@mini.example.test/api/messages",
        "https://127.0.0.1/api/messages",
        "https://mini.example.test/elsewhere",
    ] {
        let w = World::new();
        lock(&w.net.points).insert(BOT_A.into(), odd.into());
        let (mini, studio) = (w.copy("mini"), w.copy("studio"));
        w.pass(5 * MINUTE, &[&mini, &studio]);
        assert_eq!(studio.verdict(), Verdict::Invalid, "{odd}");
        assert!(!lock(&w.net.probed).iter().any(|p| p == odd), "{odd}");
    }
}

#[test]
fn an_address_that_no_copy_or_two_copies_offer_names_no_holder() {
    // An address no copy offers: another controller's, or an old tunnel's.
    let w = World::new();
    lock(&w.net.points).insert(BOT_A.into(), url("old-tunnel"));
    lock(&w.net.down).insert(url("old-tunnel"));
    let (mini, studio) = (w.copy("mini"), w.copy("studio"));
    w.pass(10 * MINUTE, &[&mini, &studio]);
    assert_eq!(studio.verdict(), Verdict::Unclaimed);

    // Two copies offer it.
    let w = World::new();
    let (mini, studio) = (w.copy("mini"), w.copy_as("studio", As::usual("mini")));
    w.pass(10 * MINUTE, &[&mini, &studio]);
    assert_eq!(studio.verdict(), Verdict::Ambiguous);
    assert_eq!(mini.verdict(), Verdict::Ambiguous);
}

#[test]
fn only_a_copy_that_reads_the_same_bot_and_proves_its_address_is_named_to_take_it() {
    // The studio serves another bot at the mini's very address: the address alone names no
    // holder. The attic can't read the bot.
    let w = World::new();
    lock(&w.net.points).insert(BOT_B.into(), url("mini"));
    let other_bot = As {
        bot: BOT_B,
        ..As::usual("mini")
    };
    let (mini, studio) = (w.copy("mini"), w.copy_as("studio", other_bot));
    let (laptop, attic) = (w.copy("laptop"), w.copy("attic"));
    lock(&w.net.unreadable).insert("attic".into());
    let all = [&mini, &studio, &laptop, &attic];
    w.pass(5 * MINUTE, &all);
    assert_eq!(studio.verdict(), Verdict::Here);
    assert_eq!(laptop.verdict(), held("mini", Some(true), true));
    w.lose("mini");
    w.until_lost(10 * MINUTE, &laptop, &all[1..]).unwrap();
    let Verdict::Lost { first, .. } = laptop.verdict() else {
        panic!("{:?}", laptop.verdict());
    };
    assert_eq!(first.as_deref(), Some("laptop"));
    assert_eq!(attic.verdict(), Verdict::Unreadable);

    // Another job moves the bot on one machine, and launchd can't be asked on another.
    let w = World::new();
    let blocked = |controller| As {
        controller,
        ..As::usual("x")
    };
    let mini = w.copy("mini");
    let studio = w.copy_as(
        "studio",
        As {
            offers: Some(url("studio")),
            ..blocked(Controller::Other)
        },
    );
    let laptop = w.copy_as(
        "laptop",
        As {
            offers: Some(url("laptop")),
            ..blocked(Controller::Unknown)
        },
    );
    let attic = w.copy("attic");
    let all = [&mini, &studio, &laptop, &attic];
    w.pass(5 * MINUTE, &all);
    let why = |c: &Copy| c.endpoint.word().unwrap().why;
    assert_eq!(why(&studio), Some(Unready::OtherController));
    assert_eq!(why(&laptop), Some(Unready::ControllerUnknown));
    w.lose("mini");
    w.until_lost(10 * MINUTE, &attic, &all[1..]).unwrap();
    let Verdict::Lost { first, .. } = attic.verdict() else {
        panic!("{:?}", attic.verdict());
    };
    assert_eq!(first.as_deref(), Some("attic"));
    // A copy that can't take Teams itself proves nothing.
    assert!(matches!(
        studio.verdict(),
        Verdict::Doubted {
            doubt: Doubt::Unsure,
            ..
        }
    ));
}

#[test]
fn a_copy_that_cant_hear_the_others_proves_nothing() {
    let w = World::new();
    let (mini, studio) = (w.copy("mini"), w.copy("studio"));
    w.pass(5 * MINUTE, &[&mini, &studio]);
    let (remote, away) = (w.dir.path().join("remote.git"), w.dir.path().join("away"));
    std::fs::rename(&remote, &away).unwrap();
    w.lose("mini");
    w.pass(10 * MINUTE, &[&studio]);
    assert!(matches!(
        studio.verdict(),
        Verdict::Doubted {
            doubt: Doubt::Unsure,
            ..
        }
    ));
    assert!(studio.log.events().is_empty());
    // Heard again, it proves the loss.
    std::fs::rename(&away, &remote).unwrap();
    assert!(w.until_lost(10 * MINUTE, &studio, &[&studio]).is_some());
}

#[test]
fn what_was_read_for_one_setup_is_never_used_for_another() {
    let w = World::new();
    lock(&w.net.points).insert(BOT_B.into(), url("studio"));
    let (mini, studio) = (w.copy("mini"), w.copy("studio"));
    w.pass(2 * MINUTE, &[&mini, &studio]);
    assert_eq!(studio.verdict(), held("mini", Some(true), true));
    // Its operator points it at another bot: the next look reads that one, though the last read
    // is a minute old.
    let mut other = lock(&studio.setup).clone().unwrap();
    other.bot.app_id = BOT_B.into();
    *lock(&studio.setup) = Some(other.clone());
    w.pass(30 * SECOND, &[&mini, &studio]);
    assert_eq!(studio.verdict(), Verdict::Here);
    // Its setup goes away, and comes back for the first bot: nothing from before is used.
    *lock(&studio.setup) = None;
    w.pass(30 * SECOND, &[&mini, &studio]);
    let word = studio.endpoint.word().unwrap();
    assert_eq!(
        (word.why, word.verdict),
        (Some(Unready::NotSetUp), Verdict::Off)
    );
    lock(&w.net.unreadable).insert("studio".into());
    other.bot.app_id = BOT_A.into();
    *lock(&studio.setup) = Some(other);
    w.pass(30 * SECOND, &[&mini, &studio]);
    assert_eq!(studio.verdict(), Verdict::Unreadable);
}

#[test]
fn a_copy_not_set_up_still_says_what_else_on_its_machine_points_the_bot() {
    let w = World::new();
    let not_set_up = |controller| As {
        offers: None,
        controller,
        ..As::usual("x")
    };
    let mini = w.copy_as("mini", not_set_up(Controller::V1));
    let studio = w.copy_as("studio", not_set_up(Controller::Unknown));
    let laptop = w.copy_as("laptop", not_set_up(Controller::None));
    w.pass(2 * MINUTE, &[&mini, &studio, &laptop]);
    for (copy, controller, code) in [
        (&mini, Controller::V1, "v1"),
        (&studio, Controller::Unknown, "unknown"),
        (&laptop, Controller::None, "none"),
    ] {
        let word = copy.endpoint.word().unwrap();
        assert_eq!(word.why, Some(Unready::NotSetUp), "{}", copy.machine);
        assert_eq!(word.controller, Some(controller), "{}", copy.machine);
        assert_eq!(word.verdict, Verdict::Off, "{}", copy.machine);
        // Doctor reads it from the note, as a code.
        assert_eq!(w.says(copy)["controller"], code, "{}", copy.machine);
    }
    // It reads nothing and asks nothing it isn't set up for.
    assert!(lock(&w.net.probed).is_empty());
}

#[test]
fn moving_a_machine_off_v1s_tunnel_job_proves_the_address_first_and_is_ready_only_after() {
    // The bot points at v1's quick tunnel on the mini, and nothing is set up.
    let w = World::new();
    lock(&w.net.points).insert(BOT_A.into(), url("quick-tunnel"));
    let mini = w.copy_as(
        "mini",
        As {
            offers: None,
            controller: Controller::V1,
            ..As::usual("mini")
        },
    );
    // Another copy, so the mini's note goes out each beat as it would with company.
    let studio = w.copy_as(
        "studio",
        As {
            offers: None,
            ..As::usual("studio")
        },
    );
    w.pass(MINUTE, &[&mini, &studio]);
    let word = mini.endpoint.word().unwrap();
    assert_eq!(
        (word.why, word.controller),
        (Some(Unready::NotSetUp), Some(Controller::V1))
    );
    assert_eq!(word.proved, None);

    // 1-2) A stable address and the setup file, while v1's job stays: the address is proved, but
    // the copy isn't ready, and the guard stands whatever the proof says.
    let stable = Setup::parse(
        &json!({"url": url("mini"), "health": "http://127.0.0.1:3978/health",
            "bot": {"subscription": "sub-1", "resource_group": "rg", "name": "twin-bot",
                    "app_id": BOT_A}})
        .to_string(),
    )
    .unwrap();
    lock(&w.net.down).insert(url("mini"));
    *lock(&mini.setup) = Some(stable);
    w.pass(MINUTE, &[&mini, &studio]);
    let word = mini.endpoint.word().unwrap();
    assert_eq!(word.why, Some(Unready::OtherController));
    assert_eq!(
        (word.proved, word.unproved),
        (Some(false), Some(Unready::AddressUnproved))
    );
    lock(&w.net.down).remove(&url("mini"));
    w.pass(MINUTE, &[&mini, &studio]);
    let word = mini.endpoint.word().unwrap();
    assert_eq!(word.why, Some(Unready::OtherController));
    assert_eq!((word.proved, word.unproved), (Some(true), None));
    assert!(!word.ready());
    assert_eq!(word.verdict, Verdict::Unclaimed);
    assert_eq!(w.says(&mini)["proved"], true);

    // 3) The cutover: the bot is pointed at the stable address while the job still runs, so the
    // copy still isn't ready; once the job is retired, it is.
    lock(&w.net.points).insert(BOT_A.into(), url("mini"));
    // It reads where the bot points every 5 minutes while nothing fails.
    w.pass(6 * MINUTE, &[&mini, &studio]);
    let word = mini.endpoint.word().unwrap();
    assert_eq!(
        (word.verdict, word.why),
        (Verdict::Here, Some(Unready::OtherController))
    );
    *lock(&mini.controller) = Controller::None;
    w.pass(MINUTE, &[&mini, &studio]);
    let word = mini.endpoint.word().unwrap();
    assert_eq!((word.verdict.clone(), word.why), (Verdict::Here, None));
    assert!(word.ready());
    assert_eq!(word.controller, Some(Controller::None));
}

#[test]
fn a_holder_that_proves_its_address_is_not_lost_while_its_tunnel_job_is_still_loaded() {
    let w = World::new();
    let still_on_v1 = As {
        controller: Controller::V1,
        ..As::usual("mini")
    };
    let (mini, studio) = (w.copy_as("mini", still_on_v1), w.copy("studio"));
    // The bot was moved to mini's stable address, which studio alone can't reach.
    lock(&w.net.cut).insert((studio.machine.into(), url("mini")));
    w.pass(6 * MINUTE, &[&mini, &studio]);
    assert!(!mini.endpoint.word().unwrap().ready());
    assert!(
        matches!(
            studio.verdict(),
            Verdict::Doubted {
                doubt: Doubt::HolderProves,
                looks: 3..,
                ..
            }
        ),
        "{:?}",
        studio.verdict()
    );
}

#[test]
fn a_lone_copy_tells_each_step_of_a_move_without_waiting_for_its_next_seldom_note() {
    let w = World::new();
    lock(&w.net.points).insert(BOT_A.into(), url("quick-tunnel"));
    let mini = w.copy_as(
        "mini",
        As {
            controller: Controller::V1,
            ..As::usual("mini")
        },
    );
    w.pass(2 * MINUTE, &[&mini]);
    assert_eq!(w.says(&mini)["verdict"]["kind"], "unclaimed");
    *lock(&mini.controller) = Controller::None;
    w.pass(MINUTE, &[&mini]);
    assert_eq!(w.says(&mini)["controller"], "none");
    // It still writes seldom while nothing changes.
    let refs = || {
        let remote = w.dir.path().join("remote.git");
        let out = std::process::Command::new("git")
            .args(["for-each-ref", "--format=%(objectname)"])
            .current_dir(remote)
            .output()
            .unwrap();
        String::from_utf8(out.stdout).unwrap()
    };
    let before = refs();
    w.pass(5 * MINUTE, &[&mini]);
    assert_eq!(refs(), before);
}

#[test]
fn a_copy_whose_model_refuses_its_sign_in_says_so_and_is_named_for_no_handoff() {
    let w = World::new();
    let (mini, studio, attic) = (w.copy("mini"), w.copy("studio"), w.copy("attic"));
    let all = [&mini, &studio, &attic];
    w.pass(5 * MINUTE, &all);
    lock(&w.net.refused).insert("mini".into());
    w.pass(5 * MINUTE, &all);

    // The holder's address works and still answers Teams, so it isn't lost: it isn't ready.
    let word = w.says(&mini);
    assert_eq!(word["verdict"]["kind"], "here");
    assert_eq!(word["proved"], true);
    assert_eq!(word["model_login_rejected"], true);
    assert_eq!(word["why"], "sense_unhealthy");
    assert_eq!(studio.verdict(), held("mini", Some(true), true));
    // It says nothing when there is nothing to say, so older copies read the note as before.
    assert!(w.says(&studio).get("model_login_rejected").is_none());

    // First in line or not, a copy that would answer nobody isn't named to take Teams.
    let first = first_of(&["studio", "attic"]);
    let other = if first == "studio" { "attic" } else { "studio" };
    lock(&w.net.refused).insert(first.into());
    w.lose("mini");
    let looks_from = if first == "studio" { &attic } else { &studio };
    assert!(
        w.until_lost(10 * MINUTE, looks_from, &[&studio, &attic])
            .is_some()
    );
    let Verdict::Lost { first: named, .. } = looks_from.verdict() else {
        panic!("{:?}", looks_from.verdict())
    };
    assert_eq!(named.as_deref(), Some(other));
    // It can still tell that the holder is lost, and names the same one.
    let refused = if first == "studio" { &studio } else { &attic };
    let Verdict::Lost { first: named, .. } = refused.verdict() else {
        panic!("{:?}", refused.verdict())
    };
    assert_eq!(named.as_deref(), Some(other));
    // With every copy left refused, Teams is still said to be down, and nobody is named.
    lock(&w.net.refused).insert(other.into());
    w.pass(5 * MINUTE, &[&studio, &attic]);
    assert!(matches!(
        refused.verdict(),
        Verdict::Lost { first: None, .. }
    ));

    lock(&w.net.refused).clear();
    w.pass(5 * MINUTE, &[&studio, &attic]);
    let back = if first == "studio" { &studio } else { &attic };
    assert!(back.endpoint.word().unwrap().ready());
}
