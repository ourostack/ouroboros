//! Find My on this Mac.

use super::{App, Shown};
use accessibility::{AXAttribute, AXUIElement, AXUIElementAttributes};
use accessibility_sys::kAXErrorCannotComplete;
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
        if !macos_accessibility_client::accessibility::application_is_trusted() {
            return Err(
                "macOS doesn't let `sense-imessage` read Find My. Add it for Find My, Always, in \
                 System Settings > Privacy & Security > System & App Protection Override \
                 (Accessibility before macOS 27)"
                    .into(),
            );
        }
        Ok(Self {
            began: Instant::now(),
            account: run("id", &["-u"])?,
            things: RefCell::default(),
        })
    }

    fn pid(&self) -> Option<i32> {
        let found = run("pgrep", &["-x", "-u", &self.account, "FindMy"]).ok()?;
        found.lines().next()?.parse().ok()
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

    fn shown(&self) -> Result<Vec<Shown>, String> {
        let mut things = self.things.borrow_mut();
        things.clear();
        let mut shown = Vec::new();
        let Some(pid) = self.pid() else {
            return Ok(shown);
        };
        let windows = AXUIElement::application(pid).attribute(&AXAttribute::windows());
        let mut left: Vec<(AXUIElement, usize)> = windows
            .iter()
            .flat_map(|w| w.iter().map(|w| (w.clone(), 0)))
            .collect();
        left.reverse();
        while let Some((thing, depth)) = left.pop() {
            let text = |of: Result<CFString, _>| of.map(|t| t.to_string()).unwrap_or_default();
            let role = thing.role();
            // Each question to a Find My that is stuck waits seconds, so the look ends at the first.
            if matches!(role, Err(accessibility::Error::Ax(e)) if e == kAXErrorCannotComplete) {
                return Ok(Vec::new());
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
            if self.pid().is_none() {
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
