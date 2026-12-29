//! Find My on this Mac.

use super::{App, Blank, Shown};
use accessibility::{AXAttribute, AXUIElement, AXUIElementAttributes};
use accessibility_sys::{kAXErrorCannotComplete, kAXErrorNoValue};
use core_foundation::array::CFArray;
use core_foundation::string::CFString;
use std::cell::RefCell;
use std::process::Command;
use std::time::{Duration, Instant};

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
        Ok(Self {
            began: Instant::now(),
            account: run("id", &["-u"])?,
            things: RefCell::default(),
        })
    }

    fn pid(&self) -> Result<Option<i32>, String> {
        process(&self.account, "FindMy")
    }
}

/// The process of this name that the account runs, if it runs one.
fn process(account: &str, name: &str) -> Result<Option<i32>, String> {
    let found = Command::new("pgrep")
        .args(["-x", "-u", account, name])
        .output();
    let found = found.map_err(|e| format!("`pgrep` didn't run: {e}"))?;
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
fn windows(
    answer: Result<CFArray<AXUIElement>, accessibility::Error>,
) -> Result<Vec<AXUIElement>, Blank> {
    use accessibility::Error::Ax;
    match answer {
        Ok(all) if !all.is_empty() => Ok(all.iter().map(|w| w.clone()).collect()),
        Ok(_) => Err(Blank::NoWindow),
        Err(Ax(e)) if e == kAXErrorNoValue => Err(Blank::NoWindow),
        Err(Ax(e)) if e == kAXErrorCannotComplete => Err(Blank::NotAnswering),
        Err(e) => Err(Blank::Unknown(format!(
            "macOS couldn't list Find My's windows: {e}"
        ))),
    }
}

fn run(program: &str, args: &[&str]) -> Result<String, String> {
    let out = Command::new(program).args(args).output();
    let out = out.map_err(|e| format!("`{program}` didn't run: {e}"))?;
    match out.status.success() {
        true => Ok(String::from_utf8_lossy(&out.stdout).trim().into()),
        false => Err(format!(
            "`{program}` failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        )),
    }
}

impl App for FindMy {
    fn open(&self, link: Option<&str>) -> Result<(), String> {
        let app = ["-g", "-b", "com.apple.findmy"];
        run("open", &[&app[..], link.as_slice()].concat()).map(drop)
    }

    fn shown(&self) -> Result<Vec<Shown>, Blank> {
        let mut things = self.things.borrow_mut();
        things.clear();
        let mut shown = Vec::new();
        let pid = self.pid().map_err(|e| {
            Blank::Unknown(format!("couldn't tell whether Find My is running: {e}"))
        })?;
        let pid = pid.ok_or(Blank::NotRunning)?;
        let windows = windows(AXUIElement::application(pid).attribute(&AXAttribute::windows()))?;
        let mut left: Vec<_> = windows.into_iter().map(|w| (w, 0)).collect();
        left.reverse();
        while let Some((thing, depth)) = left.pop() {
            let text = |of: Result<CFString, _>| of.map(|t| t.to_string()).unwrap_or_default();
            let role = thing.role();
            // Each question to a Find My that is stuck waits seconds, so the look ends at the first.
            if matches!(role, Err(accessibility::Error::Ax(e)) if e == kAXErrorCannotComplete) {
                return Err(Blank::NotAnswering);
            }
            let id = text(thing.identifier());
            let actions = thing.action_names().ok().filter(|_| id == "ListEntityRow");
            shown.push(Shown {
                words: text(thing.description()),
                button: text(role) == "AXButton",
                actions: (actions.iter())
                    .flat_map(|all| all.iter().map(|a| a.to_string()))
                    .collect(),
                id,
                depth,
            });
            if let Ok(inside) = thing.children() {
                let inside: Vec<_> = inside.iter().map(|t| (t.clone(), depth + 1)).collect();
                left.extend(inside.into_iter().rev());
            }
            things.push(thing);
        }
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
        for _ in 0..20 {
            if self.pid() == Ok(None) {
                return;
            }
            let _ = run("pkill", &["-x", "-u", &self.account, "FindMy"]);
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
    use accessibility_sys::kAXErrorAPIDisabled;

    #[test]
    fn an_app_that_isnt_answering_is_told_from_one_with_no_window() {
        let failed = |code| windows(Err(accessibility::Error::Ax(code))).unwrap_err();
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
        let account = run("id", &["-u"]).unwrap();
        assert_eq!(process(&account, "no-such-program"), Ok(None));
        let why = process("no-such-account", "no-such-program").unwrap_err();
        assert!(why.contains("`pgrep` failed"), "{why}");
        let mut sleep = Command::new("sleep").arg("60").spawn().unwrap();
        let found = process(&account, "sleep");
        let _ = sleep.kill();
        let _ = sleep.wait();
        assert!(found.unwrap().is_some());
    }
}
