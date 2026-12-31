//! `person.locate`: the Find My app first, then BlueBubbles, and what each said when neither knows.

use sense_imessage::api::{BlueBubblesApi, BlueBubblesConfig};
use sense_imessage::find_my::{App, Blank, Shown, locate};
use serde_json::{Value, json};
use std::cell::{Cell, RefCell};
use std::sync::mpsc;
use std::time::{Duration, Instant};

/// A BlueBubbles server that lists `friends`; `None` refuses.
fn bridge(friends: Option<Value>) -> BlueBubblesApi {
    let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
    let addr = server.server_addr().to_ip().unwrap();
    std::thread::spawn(move || {
        for req in server.incoming_requests() {
            assert!(req.url().starts_with("/api/v1/icloud/findmy/friends?"));
            let reply = match &friends {
                Some(f) => tiny_http::Response::from_string(json!({"data": f}).to_string()),
                None => tiny_http::Response::from_string("{}").with_status_code(500),
            };
            let _ = req.respond(reply);
        }
    });
    BlueBubblesApi::new(BlueBubblesConfig {
        base_url: format!("http://{addr}"),
        password: "pw".into(),
        allow_loopback_http: true,
        timeout: Duration::from_secs(5),
    })
    .unwrap()
}

/// A Find My on a clock of its own, that shows `sheets` first and then its list of `rows`, each a
/// person as shown, and who they share as.
#[derive(Default)]
struct FindMy {
    rows: Vec<(&'static str, &'static str)>,
    sheets: RefCell<Vec<&'static str>>,
    /// How many looks at the list show only its first person.
    loading: Cell<usize>,
    /// The place in each look at someone's details, the last one for good.
    places: Vec<&'static str>,
    looks: Cell<usize>,
    /// The person picked, and whose details are open.
    picked: RefCell<String>,
    open: RefCell<Option<&'static str>>,
    did: RefCell<Vec<String>>,
    clock: Cell<Duration>,
    quit: Cell<bool>,
    /// Why it shows nothing from this time on, until it has been opened this many times.
    blank: Option<(Blank, Duration, usize)>,
    /// When it shows something again without that.
    back: Option<Duration>,
    /// When each opening and look had to end.
    untils: RefCell<Vec<Duration>>,
    /// When it was opened without a link.
    opens: RefCell<Vec<Duration>>,
    /// How long opening it takes.
    opening: Duration,
}

fn thing(id: &str, words: &str, depth: usize) -> Shown {
    let (id, words) = (id.into(), words.into());
    Shown {
        id,
        words,
        depth,
        ..Shown::default()
    }
}

const OPEN_DETAILS: &str = "Name:Open Details\nTarget:0x0";

impl App for FindMy {
    fn open(&self, link: Option<&str>, until: Duration) -> Result<(), String> {
        self.untils.borrow_mut().push(until);
        let Some(link) = link else {
            self.opens.borrow_mut().push(self.clock.get());
            self.wait(self.opening);
            return Ok(());
        };
        self.did.borrow_mut().push(link.into());
        *self.picked.borrow_mut() = link.replace("findmyfriends://friend/", "");
        Ok(())
    }

    fn shown(&self, until: Duration) -> Result<Vec<Shown>, Blank> {
        self.untils.borrow_mut().push(until);
        if let Some((why, from, opens)) = &self.blank
            && self.clock.get() >= *from
            && self.back.is_none_or(|back| self.clock.get() < back)
            && self.opens.borrow().len() < *opens
        {
            return Err(why.clone());
        }
        let button = |words| Shown {
            button: true,
            ..thing("", words, 1)
        };
        let mut all = vec![thing("window", "Find My", 0)];
        if let Some(sheet) = self.sheets.borrow().first() {
            all.extend([thing("", "What's New", 1), button(sheet)]);
        } else if let Some(who) = *self.open.borrow() {
            let look = self.looks.replace(self.looks.get() + 1);
            let place = self.places.get(look).or(self.places.last()).unwrap_or(&"");
            all.extend([
                thing("PrimaryLabel", "", 1),
                thing("", who, 2),
                thing("SecondaryLabel", place, 1),
                thing("TertiaryLabel", "Live", 1),
                button("Share"),
                button("Remove"),
                Shown {
                    button: true,
                    ..thing("Close", "Close", 1)
                },
            ]);
        } else {
            let loading = self.loading.get();
            self.loading.set(loading.saturating_sub(1));
            let drawn = if loading > 0 { 1 } else { self.rows.len() };
            for (shown, shares_as) in &self.rows[..drawn] {
                let mut row = thing("ListEntityRow", &format!("{shown}\u{a0}· 16 mi"), 1);
                if *self.picked.borrow() == *shares_as {
                    row.actions = vec!["AXPress".into(), OPEN_DETAILS.into()];
                }
                all.push(row);
            }
        }
        Ok(all)
    }

    fn act(&self, at: usize, action: &str) {
        let on = self.shown(Duration::ZERO).unwrap().remove(at);
        self.did
            .borrow_mut()
            .push(format!("{action} {}{}", on.id, on.words));
        if on.id == "Close" {
            *self.open.borrow_mut() = None;
        } else if on.button {
            self.sheets.borrow_mut().remove(0);
        } else {
            let who = on.words.split('\u{a0}').next().unwrap();
            *self.open.borrow_mut() = self.rows.iter().map(|r| r.0).find(|r| *r == who);
        }
    }

    fn quit(&self) {
        self.quit.set(true);
    }

    fn wait(&self, time: Duration) {
        self.clock.set(self.clock.get() + time);
    }

    /// Two looks at a real clock never agree.
    fn now(&self) -> Duration {
        self.wait(Duration::from_micros(1));
        self.clock.get()
    }
}

fn sam() -> Vec<String> {
    vec!["+15550100142".into(), "sam@example.com".into()]
}

/// What a read of Sam in `app` found, when BlueBubbles knows nothing.
fn sam_in(app: &FindMy) -> Result<Value, String> {
    let found = locate(&bridge(Some(json!([]))), Ok(app), &sam(), "Sam R");
    assert!(app.quit.get(), "Find My was left open");
    let did = app.did.borrow().join("\n");
    assert!(!did.contains("Share") && !did.contains("Remove"), "{did}");
    found
}

#[test]
fn the_app_answers_first_once_the_place_has_settled() {
    let app = FindMy {
        // They share from their email, so the link by number picks nobody.
        rows: vec![
            ("Pat", "+15550100177"),
            ("(555) 010-0142", "sam@example.com"),
        ],
        places: vec!["", "Springfield", "1 Main St, Springfield"],
        ..FindMy::default()
    };
    let found = sam_in(&app).unwrap();
    assert_eq!(found["place"], "1 Main St, Springfield");
    assert_eq!(found["status"], "Live");
    assert_eq!(found["source"], "Find My app");
    assert_eq!(found["matched_by"], "number or email");
    assert!(found["read_at"].as_str().unwrap().ends_with('Z'));
}

#[test]
fn a_number_in_a_list_still_loading_is_waited_for_and_beats_a_shared_name() {
    let app = FindMy {
        rows: vec![
            ("Sam R", "a"),
            ("sam r", "b"),
            ("(555) 010-0142", "+15550100142"),
        ],
        places: vec!["Springfield"],
        ..FindMy::default()
    };
    assert_eq!(sam_in(&app).unwrap()["who"], "(555) 010-0142");
    let app = FindMy {
        rows: vec![("Pat", ""), ("Sam R", "+15550100142")],
        loading: Cell::new(4),
        places: vec!["Springfield"],
        ..FindMy::default()
    };
    assert_eq!(sam_in(&app).unwrap()["who"], "Sam R");
}

/// A Find My that is stuck opening, on a clock that runs this many times too fast.
struct Stuck(Instant, mpsc::Sender<()>, u32);

impl App for Stuck {
    fn open(&self, _: Option<&str>, _: Duration) -> Result<(), String> {
        self.1.send(()).unwrap();
        std::thread::sleep(Duration::from_millis(200));
        Err("it is stuck".into())
    }
    fn shown(&self, _: Duration) -> Result<Vec<Shown>, Blank> {
        Ok(vec![])
    }
    fn act(&self, _: usize, _: &str) {}
    fn quit(&self) {}
    fn wait(&self, _: Duration) {}
    fn now(&self) -> Duration {
        self.0.elapsed() * self.2
    }
}

#[test]
fn a_read_that_waited_too_long_for_another_says_so_and_opens_nothing() {
    let (opens, opened) = mpsc::channel();
    let read = move |speed| {
        let app = Stuck(Instant::now(), opens.clone(), speed);
        locate(&bridge(None), Ok(&app), &sam(), "Sam").unwrap_err()
    };
    let slow = read.clone();
    let first = std::thread::spawn(move || slow(1));
    opened.recv().unwrap();
    assert!(read(1000).contains("busy with another request"));
    assert!(first.join().unwrap().contains("it is stuck"));
    assert!(opened.try_recv().is_err());
}

#[test]
fn someone_elses_open_details_are_closed_and_never_taken_for_theirs() {
    let app = FindMy {
        rows: vec![("Pat", "+15550100177"), ("Sam R", "+15550100142")],
        places: vec!["Springfield"],
        open: RefCell::new(Some("Pat")),
        ..FindMy::default()
    };
    let found = sam_in(&app).unwrap();
    assert_eq!(found["who"], "Sam R");
    assert_eq!(found["matched_by"], "name only");
    assert_eq!(app.did.borrow()[0], "AXPress CloseClose");
}

#[test]
fn the_sheets_after_an_update_are_answered() {
    let app = FindMy {
        rows: vec![("+1 (555) 010-0142", "+15550100142")],
        sheets: RefCell::new(vec!["Continue", "Not Now"]),
        places: vec!["Springfield"],
        ..FindMy::default()
    };
    assert_eq!(sam_in(&app).unwrap()["place"], "Springfield");
    assert_eq!(
        app.did.borrow()[..2],
        ["AXPress Continue", "AXPress Not Now"]
    );
}

#[test]
fn each_way_the_app_can_fail_is_said_without_what_it_shows() {
    let why = |rows: Vec<(&'static str, &'static str)>| {
        let why = sam_in(&FindMy {
            rows,
            ..FindMy::default()
        })
        .unwrap_err();
        assert!(!why.contains("Pat"), "{why}");
        why
    };
    assert!(why(vec![]).contains("did not load"));
    assert!(why(vec![("Pat", "")]).contains("not in its list"));
    assert!(why(vec![("Sam R", "a"), ("sam r", "b")]).contains("more than one person"));
    assert!(why(vec![("Sam R", "elsewhere")]).contains("details did not open"));
    assert!(why(vec![("Sam R", "+15550100142")]).contains("showed no place"));
}

/// A Find My that lists Sam, but shows nothing from `from` until it has been opened `opens` times.
fn blank(why: Blank, from: u64, opens: usize) -> FindMy {
    FindMy {
        rows: vec![("Pat", ""), ("Sam R", "+15550100142")],
        places: vec!["Springfield"],
        blank: Some((why, Duration::from_secs(from), opens)),
        ..FindMy::default()
    }
}

/// What it says when it shows nothing from `from` to the end, and how often it was opened.
fn said_when(why: Blank, from: u64) -> (String, usize) {
    let app = blank(why, from, usize::MAX);
    let said = sam_in(&app).unwrap_err();
    let took = app.clock.get();
    assert!(took < Duration::from_secs(51), "it looked for {took:?}");
    let opens = app.opens.borrow().len();
    (said, opens)
}

#[test]
fn a_find_my_that_isnt_running_is_said_to_be_that() {
    let (said, opens) = said_when(Blank::NotRunning, 0);
    assert!(said.contains("Find My isn't running"), "{said}");
    assert!(!said.contains("window"), "{said}");
    assert_eq!(opens, 2);
}

#[test]
fn a_find_my_with_no_window_is_said_to_be_that() {
    let (said, opens) = said_when(Blank::NoWindow, 0);
    assert!(said.contains("macOS lists no window for Find My"), "{said}");
    assert_eq!(opens, 2);
}

#[test]
fn a_find_my_that_isnt_answering_is_said_to_be_that_and_worth_another_try() {
    // From the start, and once it had shown its list.
    for from in [0, 1] {
        let (said, opens) = said_when(Blank::NotAnswering, from);
        assert!(said.contains("isn't answering"), "{said}");
        assert!(said.contains("again in a few minutes may work"), "{said}");
        assert!(!said.contains("window"), "{said}");
        // Opening it again wouldn't help: it is open.
        assert_eq!(opens, 1);
    }
}

#[test]
fn a_find_my_that_took_all_the_time_to_open_is_said_to_be_that() {
    let said = sam_in(&FindMy {
        opening: Duration::from_secs(60),
        ..FindMy::default()
    });
    let said = said.unwrap_err();
    assert!(said.contains("took too long to open"), "{said}");
}

#[test]
fn every_opening_and_look_is_told_when_the_time_is_up() {
    let app = blank(Blank::NoWindow, 0, usize::MAX);
    sam_in(&app).unwrap_err();
    let untils = app.untils.borrow();
    assert!(untils.len() > 50, "{untils:?}");
    assert!(
        untils.iter().all(|until| until.as_secs() == 50),
        "{untils:?}"
    );
}

#[test]
fn a_look_cut_off_by_the_time_keeps_what_was_said_before() {
    let (said, opens) = said_when(Blank::Late, 1);
    assert!(said.contains("details did not open"), "{said}");
    assert_eq!(opens, 1);
}

#[test]
fn a_find_my_that_stalled_while_its_list_loaded_is_given_time_to_load_it() {
    let app = FindMy {
        // Pat alone, before it stalls and for the first looks after.
        loading: Cell::new(10),
        back: Some(Duration::from_secs(9)),
        ..blank(Blank::NotAnswering, 3, usize::MAX)
    };
    assert_eq!(sam_in(&app).unwrap()["who"], "Sam R");
}

#[test]
fn a_bluebubbles_that_hangs_leaves_time_to_say_why() {
    // It takes the connection and never answers.
    let deaf = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let api = BlueBubblesApi::new(BlueBubblesConfig {
        base_url: format!("http://{}", deaf.local_addr().unwrap()),
        password: "pw".into(),
        allow_loopback_http: true,
        timeout: Duration::from_secs(40),
    });
    let began = Instant::now();
    let why = locate(&api.unwrap(), Err("it is stuck".into()), &sam(), "Sam").unwrap_err();
    assert!(why.contains("it is stuck"), "{why}");
    let took = began.elapsed();
    assert!(took < Duration::from_secs(25), "{took:?}");
}

#[test]
fn a_find_my_that_is_closed_is_opened_once_more_and_read() {
    for why in [Blank::NotRunning, Blank::NoWindow] {
        let app = blank(why, 0, 2);
        assert_eq!(sam_in(&app).unwrap()["place"], "Springfield");
        let opens = app.opens.borrow();
        let secs: Vec<_> = opens.iter().map(Duration::as_secs).collect();
        assert_eq!(secs, [0, 10]);
    }
}

#[test]
fn a_find_my_that_closed_while_its_list_loaded_loads_it_anew() {
    let app = FindMy {
        // Pat alone, before it closes and for the first looks after.
        loading: Cell::new(10),
        ..blank(Blank::NotRunning, 3, 2)
    };
    assert_eq!(sam_in(&app).unwrap()["who"], "Sam R");
}

#[test]
fn bluebubbles_stands_in_with_the_time_it_last_heard() {
    let blind = || Err("macOS doesn't allow it".to_string());
    let friend = |handle: &str, at: Value, address: Value| {
        json!({"handle": handle, "coordinates": at, "long_address": address,
               "last_updated": 1_798_000_000_000_i64, "status": "live"})
    };
    let someone = friend("+15550177", json!([1.0, 1.0]), json!("Elsewhere"));
    let silent = friend("sam@example.com", json!([0, 0]), Value::Null);
    let api = bridge(Some(json!([
        someone,
        silent,
        friend(
            "+1 (555) 010-0142",
            json!([39.5, -89.25]),
            json!("1 Main St")
        )
    ])));
    let found = locate(&api, blind(), &sam(), "Sam").unwrap();
    assert_eq!(found["place"], "1 Main St (39.5000,-89.2500)");
    assert_eq!(found["source"], "BlueBubbles");
    assert!(found["read_at"].as_str().unwrap().starts_with("2026-12-"));

    let bare = friend("+15550100142", json!([39.5, -89.25]), json!(" "));
    let found = locate(&bridge(Some(json!([bare]))), blind(), &sam(), "Sam").unwrap();
    assert_eq!(found["place"], "39.5000,-89.2500");
}

#[test]
fn when_neither_knows_the_error_says_what_each_answered() {
    let blind = Err("macOS doesn't allow it".into());
    let why = locate(&bridge(Some(json!([]))), blind, &sam(), "Sam").unwrap_err();
    assert_eq!(
        why,
        "Find My app: macOS doesn't allow it; BlueBubbles: has no location for them"
    );
}
