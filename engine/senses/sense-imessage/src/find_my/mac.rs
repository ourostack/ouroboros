//! Find My on this Mac.

use super::{App, Blank, Shown};
use accessibility::{AXAttribute, AXUIElement, AXUIElementAttributes, Error};
use accessibility_sys::{kAXErrorCannotComplete, kAXErrorNoValue};
use core_foundation::array::CFArray;
use core_foundation::string::CFString;
use std::cell::RefCell;
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

/// How long one question to Find My waits for its answer, and `id` for its own. 5 s: Claude
/// 2026-12-29; judgment. With a look's 50 s, `QUIT` and BlueBubbles' `BRIDGE` that is 75 s, inside
/// the 80 that `whereabouts` waits.
const ANSWER: Duration = Duration::from_secs(5);
/// How long Find My gets to quit. 5 s: the 20 tries 250 ms apart it had since 2026-12-24, now with
/// the time the tries take counted; Claude 2026-12-29, judgment.
const QUIT: Duration = Duration::from_secs(5);

pub struct FindMy {
    began: Instant,
    /// This account's number: another account's Find My is not ours to read or end.
    account: String,
    /// The things of the last look.
    things: RefCell<Vec<AXUIElement>>,
}

impl FindMy {
    pub fn new() -> Result<Self, String> {
        super::allowed()?;
        limit_answers()?;
        Ok(Self {
            began: Instant::now(),
            account: run("id", &["-u"], ANSWER)?,
            things: RefCell::default(),
        })
    }

    fn left(&self, until: Duration) -> Duration {
        until.saturating_sub(self.now())
    }

    fn pid(&self, until: Duration) -> Result<Option<i32>, String> {
        process(&self.account, "FindMy", self.left(until))
    }
}

/// Has every question this process asks an app through Accessibility give up after `ANSWER`.
fn limit_answers() -> Result<(), String> {
    let all = AXUIElement::system_wide();
    all.set_messaging_timeout(ANSWER.as_secs_f32())
        .map_err(|e| format!("macOS didn't limit how long Find My may take to answer: {e}"))
}

/// The process of this name that the account runs, if it runs one.
fn process(account: &str, name: &str, limit: Duration) -> Result<Option<i32>, String> {
    let found = output("pgrep", &["-x", "-u", account, name], limit)?;
    match found.status.code() {
        Some(0) => Ok(String::from_utf8_lossy(&found.stdout)
            .lines()
            .next()
            .and_then(|pid| pid.parse().ok())),
        // It looked and found none.
        Some(1) => Ok(None),
        _ => Err(format!(
            "`pgrep` failed: {}",
            String::from_utf8_lossy(&found.stderr).trim()
        )),
    }
}

/// The windows in an app's answer, or why there are none.
fn windows(answer: Result<CFArray<AXUIElement>, Error>) -> Result<Vec<AXUIElement>, Blank> {
    match answer {
        Ok(all) if !all.is_empty() => Ok(all.iter().map(|w| w.clone()).collect()),
        Ok(_) => Err(Blank::NoWindow),
        Err(Error::Ax(e)) if e == kAXErrorNoValue => Err(Blank::NoWindow),
        Err(Error::Ax(e)) if e == kAXErrorCannotComplete => Err(Blank::NotAnswering),
        Err(e) => Err(Blank::Unknown(format!(
            "macOS couldn't list Find My's windows: {e}"
        ))),
    }
}

/// What a look asks of each thing Find My shows.
trait Thing: Clone {
    fn kind(&self) -> Result<String, Error>;
    fn id(&self) -> Result<String, Error>;
    fn words(&self) -> Result<String, Error>;
    fn actions(&self) -> Result<Vec<String>, Error>;
    fn inside(&self) -> Result<Vec<Self>, Error>;
}

impl Thing for AXUIElement {
    fn kind(&self) -> Result<String, Error> {
        self.role().map(|t| t.to_string())
    }
    fn id(&self) -> Result<String, Error> {
        self.identifier().map(|t| t.to_string())
    }
    fn words(&self) -> Result<String, Error> {
        self.description().map(|t| t.to_string())
    }
    fn actions(&self) -> Result<Vec<String>, Error> {
        self.action_names()
            .map(|all| all.iter().map(|a| a.to_string()).collect())
    }
    fn inside(&self) -> Result<Vec<Self>, Error> {
        self.children()
            .map(|all| all.iter().map(|t| t.clone()).collect())
    }
}

/// Everything in these windows, each thing before those inside it. It ends at the first question
/// that Find My doesn't answer, and asks none once it is `late`.
fn walk<T: Thing>(windows: Vec<T>, late: &dyn Fn() -> bool) -> Result<Vec<(Shown, T)>, Blank> {
    fn ask<A: Default>(
        late: &dyn Fn() -> bool,
        question: impl FnOnce() -> Result<A, Error>,
    ) -> Result<A, Blank> {
        if late() {
            return Err(Blank::Late);
        }
        match question() {
            Err(Error::Ax(e)) if e == kAXErrorCannotComplete => Err(Blank::NotAnswering),
            // Most things lack some of these, and a thing may go while it is asked.
            answer => Ok(answer.unwrap_or_default()),
        }
    }
    let mut all = Vec::new();
    let mut left: Vec<_> = windows.into_iter().map(|w| (w, 0)).rev().collect();
    while let Some((thing, depth)) = left.pop() {
        let id = ask(late, || thing.id())?;
        let shown = Shown {
            button: ask(late, || thing.kind())? == "AXButton",
            words: ask(late, || thing.words())?,
            actions: match id == "ListEntityRow" {
                true => ask(late, || thing.actions())?,
                false => Vec::new(),
            },
            id,
            depth,
        };
        let inside = ask(late, || thing.inside())?;
        left.extend(inside.into_iter().map(|t| (t, depth + 1)).rev());
        all.push((shown, thing));
    }
    Ok(all)
}

/// What a program said, unless it takes longer than `limit`.
fn output(program: &str, args: &[&str], limit: Duration) -> Result<Output, String> {
    let slow = || format!("`{program}` took too long");
    let failed = |e| format!("`{program}` didn't run: {e}");
    if limit.is_zero() {
        return Err(slow());
    }
    let began = Instant::now();
    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(failed)?;
    while child.try_wait().map_err(failed)?.is_none() {
        if began.elapsed() >= limit {
            let _ = child.kill();
            // On a Mac short of memory even its end can take a while.
            std::thread::spawn(move || child.wait());
            return Err(slow());
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    child.wait_with_output().map_err(failed)
}

fn run(program: &str, args: &[&str], limit: Duration) -> Result<String, String> {
    let out = output(program, args, limit)?;
    match out.status.success() {
        true => Ok(String::from_utf8_lossy(&out.stdout).trim().into()),
        false => Err(format!(
            "`{program}` failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        )),
    }
}

impl App for FindMy {
    fn open(&self, link: Option<&str>, until: Duration) -> Result<(), String> {
        let app = ["-g", "-b", "com.apple.findmy"];
        let args = [&app[..], link.as_slice()].concat();
        let opened = run("open", &args, self.left(until)).map(drop);
        opened.map_err(|e| match self.left(until).is_zero() {
            true => Blank::Late.to_string(),
            false => e,
        })
    }

    fn shown(&self, until: Duration) -> Result<Vec<Shown>, Blank> {
        let mut things = self.things.borrow_mut();
        things.clear();
        let late = || self.left(until).is_zero();
        let pid = self.pid(until).map_err(|e| match late() {
            true => Blank::Late,
            false => Blank::Unknown(format!("couldn't tell whether Find My is running: {e}")),
        })?;
        let app = AXUIElement::application(pid.ok_or(Blank::NotRunning)?);
        if late() {
            return Err(Blank::Late);
        }
        let windows = windows(app.attribute(&AXAttribute::windows()))?;
        let (shown, all) = walk(windows, &late)?.into_iter().unzip();
        *things = all;
        Ok(shown)
    }

    fn act(&self, at: usize, action: &str) {
        if let Some(thing) = self.things.borrow().get(at) {
            let _ = thing.perform_action(&CFString::new(action));
        }
    }

    /// It ignores a polite request while its details are open or sliding shut, and has nothing to
    /// save.
    fn quit(&self) {
        let until = self.now() + QUIT;
        while !self.left(until).is_zero() && self.pid(until) != Ok(None) {
            let pkill = ["-x", "-u", &self.account, "FindMy"];
            let _ = run("pkill", &pkill, self.left(until));
            self.wait(Duration::from_millis(250));
        }
    }

    fn wait(&self, time: Duration) {
        std::thread::sleep(time);
    }

    fn now(&self) -> Duration {
        self.began.elapsed()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use accessibility_sys::{kAXErrorAPIDisabled, kAXErrorInvalidUIElement};
    use std::cell::Cell;
    use std::rc::Rc;

    #[test]
    fn an_app_that_isnt_answering_is_told_from_one_with_no_window() {
        let failed = |code| windows(Err(Error::Ax(code))).unwrap_err();
        assert_eq!(failed(kAXErrorCannotComplete), Blank::NotAnswering);
        assert_eq!(failed(kAXErrorNoValue), Blank::NoWindow);
        let none = CFArray::from_CFTypes(&[]);
        assert_eq!(windows(Ok(none)).unwrap_err(), Blank::NoWindow);
        let other = failed(kAXErrorAPIDisabled).to_string();
        assert!(other.contains("kAXErrorAPIDisabled"), "{other}");
        // Any element will do; it is never asked anything.
        let window = AXUIElement::application(std::process::id().cast_signed());
        let one = CFArray::from_CFTypes(&[window]);
        assert_eq!(windows(Ok(one)).unwrap().len(), 1);
    }

    #[test]
    fn a_failed_search_for_the_app_is_not_taken_for_no_app() {
        let account = run("id", &["-u"], ANSWER).unwrap();
        assert_eq!(process(&account, "no-such-program", ANSWER), Ok(None));
        let why = process("no-such-account", "no-such-program", ANSWER).unwrap_err();
        assert!(why.contains("`pgrep` failed"), "{why}");
        let mut sleep = Command::new("sleep").arg("60").spawn().unwrap();
        let found = process(&account, "sleep", ANSWER);
        let _ = sleep.kill();
        let _ = sleep.wait();
        assert!(found.unwrap().is_some());
    }

    /// A list with a row in it, that answers the question numbered `fails` with `error`.
    #[derive(Clone)]
    struct Fake {
        id: &'static str,
        inside: Vec<Fake>,
        asked: Rc<Cell<usize>>,
        fails: usize,
        error: i32,
    }

    impl Fake {
        fn answer<A>(&self, answer: A) -> Result<A, Error> {
            self.asked.set(self.asked.get() + 1);
            match self.asked.get() == self.fails {
                true => Err(Error::Ax(self.error)),
                false => Ok(answer),
            }
        }
    }

    impl Thing for Fake {
        fn kind(&self) -> Result<String, Error> {
            self.answer("AXButton".into())
        }
        fn id(&self) -> Result<String, Error> {
            self.answer(self.id.into())
        }
        fn words(&self) -> Result<String, Error> {
            self.answer(format!("{} words", self.id))
        }
        fn actions(&self) -> Result<Vec<String>, Error> {
            self.answer(vec!["AXPress".into()])
        }
        fn inside(&self) -> Result<Vec<Self>, Error> {
            self.answer(self.inside.clone())
        }
    }

    fn list(fails: usize, error: i32) -> Fake {
        let row = Fake {
            id: "ListEntityRow",
            inside: vec![],
            asked: Rc::default(),
            fails,
            error,
        };
        Fake {
            id: "List",
            inside: vec![row.clone()],
            ..row
        }
    }

    /// The list is asked four questions, and its row those and what it can do.
    const QUESTIONS: usize = 9;

    #[test]
    fn a_stall_at_any_question_is_said_to_be_that() {
        let never = || false;
        let whole = walk(vec![list(0, 0)], &never).unwrap();
        let seen = whole
            .iter()
            .map(|(s, _)| (s.id.as_str(), s.depth, s.button));
        let seen: Vec<_> = seen.collect();
        assert_eq!(seen, [("List", 0, true), ("ListEntityRow", 1, true)]);
        assert_eq!(whole[1].0.words, "ListEntityRow words");
        assert_eq!(whole[1].0.actions, ["AXPress"]);
        assert_eq!(whole[0].1.asked.get(), QUESTIONS);
        for at in 1..=QUESTIONS {
            let stalls = list(at, kAXErrorCannotComplete);
            let why = walk(vec![stalls.clone()], &never).err();
            assert_eq!(why, Some(Blank::NotAnswering), "question {at}");
            assert_eq!(stalls.asked.get(), at);
            // One that went, or never had an answer, is no stall.
            assert!(walk(vec![list(at, kAXErrorInvalidUIElement)], &never).is_ok());
        }
    }

    #[test]
    fn a_look_asks_nothing_once_its_time_is_up() {
        for at in 0..QUESTIONS {
            let slow = list(0, 0);
            let why = walk(vec![slow.clone()], &|| slow.asked.get() >= at).err();
            assert_eq!(why, Some(Blank::Late), "question {at}");
            assert_eq!(slow.asked.get(), at);
        }
    }

    #[test]
    fn a_program_that_takes_too_long_is_ended() {
        let began = Instant::now();
        let why = output("sleep", &["20"], Duration::from_millis(200)).unwrap_err();
        assert_eq!(why, "`sleep` took too long");
        assert!(began.elapsed() < Duration::from_secs(15));
        // With no time left it isn't started at all.
        assert!(
            output("no-such-program", &[], Duration::ZERO)
                .unwrap_err()
                .contains("too long")
        );
    }

    #[test]
    fn macos_takes_the_limit_on_answers() {
        assert_eq!(limit_answers(), Ok(()));
    }
}
