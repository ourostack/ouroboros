//! The places `read_chat` can read, one after the other: this login's own reader, the readers of
//! other logins on this Mac that let this one in, then the agent's other Macs. One that can't
//! answer is named with its reason, and the next is asked.

use super::{
    ABSENT, CHOOSE, Chats, HUNG, Kvm, MessagesTools, READ_TIMEOUT, SHUT, check, is_set_up,
    needs_access, phone, same_address, socket, text, was_installed,
};
use crate::hands::tools::others;
use crate::heart::copies::Copies;
use ouro_core::{CancelToken, ToolCall, ToolContext};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

/// A program that reads one login's Messages on this Mac.
#[derive(Clone, Serialize, Deserialize)]
#[cfg_attr(not(unix), allow(dead_code))]
pub(super) struct Reader {
    pub(super) socket: PathBuf,
    /// Whose Messages they are, when they are another login's.
    pub(super) login: Option<String>,
    /// That login's number, which has to own the folder its socket is in.
    pub(super) uid: Option<u32>,
    /// The login this agent runs as, which the other one has to name.
    me: String,
    /// How long one answer may take.
    pub(super) wait: Duration,
}

#[cfg_attr(not(unix), allow(dead_code))]
impl Reader {
    pub(super) fn own(home: &Path) -> Self {
        Self {
            socket: socket(home),
            login: None,
            uid: None,
            me: String::new(),
            wait: READ_TIMEOUT,
        }
    }

    /// The command that sets it up.
    pub(super) fn connect(&self) -> String {
        match &self.login {
            Some(_) => format!("ouro-v2 connect-messages --for {}", self.me),
            None => "ouro-v2 connect-messages".into(),
        }
    }

    /// Where that command is run, after it.
    pub(super) fn there(&self) -> String {
        let login = self.login.as_ref();
        login.map_or(String::new(), |login| {
            format!(", run in `{login}`'s login,")
        })
    }

    pub(super) fn here(&self) -> String {
        match &self.login {
            Some(login) => format!("in `{login}`'s login"),
            None => "on this Mac".into(),
        }
    }

    pub(super) fn copy(&self) -> String {
        match &self.login {
            Some(login) => format!("`{login}`'s Messages"),
            None => "this Mac's Messages".into(),
        }
    }

    /// Why nobody answers at its socket.
    pub(super) fn closed(&self, e: &std::io::Error) -> String {
        match &self.login {
            Some(login) => format!(
                "`{login}`'s login on this Mac isn't open ({e}). Sign in to it on this Mac and leave it open, which every restart needs again; if it is open, `{}`{} sets the reader up afresh.",
                self.connect(),
                self.there(),
            ),
            None => format!(
                "reading your person's Messages {ABSENT} ({e}). `ouro-v2 connect-messages` sets it up, on the Mac where they are signed in to Messages. If that is this one, run it yourself, then try again; its error says how to give any access macOS withholds. A Mac whose Messages are your own account doesn't have their chats."
            ),
        }
    }

    /// How fresh what it reads is, or why it can't.
    pub(super) fn tried(&self, kvm: Kvm, now_ms: u64) -> Result<String, String> {
        let newest = Chats::read(self, kvm)?.newest(now_ms);
        Ok(newest.map_or("no messages yet".into(), |at| {
            format!("newest message {at}")
        }))
    }
}

/// The readers of other logins that made a door for the login whose home folder is `home`, which
/// said yes to them ([`super::read_from`]).
#[cfg(unix)]
fn let_in_by(home: &Path) -> Vec<Reader> {
    let (doors, _) = super::door::sorted(home, name_of);
    if doors.is_empty() {
        return Vec::new();
    }
    let me = login_of(home).unwrap_or_default();
    doors
        .into_iter()
        .map(|(login, door)| Reader {
            socket: door.socket,
            login: Some(login),
            uid: Some(door.uid),
            me: me.clone(),
            wait: READ_TIMEOUT,
        })
        .collect()
}

#[cfg(not(unix))]
fn let_in_by(_: &Path) -> Vec<Reader> {
    Vec::new()
}

/// What to know of the logins that made a door for the login whose home folder is `home`, which
/// hasn't said yes to them. Any login on the Mac can make one.
#[cfg(unix)]
pub fn unanswered(home: &Path) -> Option<String> {
    let (_, others) = super::door::sorted(home, name_of);
    let others = others.iter().map(|login| {
        format!(
            "The login `{login}` on this Mac offers you its Messages. If that is your person's, `ouro-v2 connect-messages --from {login}` has `read_chat` read them; if you don't know it, leave it."
        )
    });
    let said = others.collect::<Vec<_>>().join(" ");
    (!said.is_empty()).then_some(said)
}

#[cfg(not(unix))]
pub fn unanswered(_: &Path) -> Option<String> {
    None
}

#[cfg(unix)]
fn name_of(uid: u32) -> Option<String> {
    let name = crate::heart::launchd::system("/usr/bin/id", &["-un", &uid.to_string()]);
    name.ok().map(|name| name.trim().to_string())
}

/// The login whose home folder is `home`.
#[cfg(unix)]
pub(super) fn login_of(home: &Path) -> Option<String> {
    use std::os::unix::fs::MetadataExt;
    name_of(home.metadata().ok()?.uid())
}

#[cfg(not(unix))]
pub(super) fn login_of(_: &Path) -> Option<String> {
    None
}

/// Whether some reader on this Mac may answer the login whose home folder is `home`.
pub fn can_ask_here(home: &Path) -> bool {
    is_set_up(home) || let_in_by(home).iter().any(|r| r.socket.exists())
}

/// How another login's reader stands.
pub struct Offered {
    pub login: String,
    /// How fresh its Messages are, unless it wasn't asked; or why it can't be read.
    pub found: Result<Option<String>, String>,
}

/// Every other login on this Mac whose Messages the one whose home folder is `home` reads.
/// Without `probe`, each is only looked at for whether its login is open.
pub fn offered(home: &Path, kvm: Kvm, now_ms: u64, probe: bool) -> Vec<Offered> {
    let readers = let_in_by(home).into_iter();
    readers
        .filter_map(|reader| {
            let found = match probe {
                true => reader.tried(kvm, now_ms).map(Some),
                false => is_open(&reader).map(|()| None),
            };
            Some(Offered {
                login: reader.login?,
                found,
            })
        })
        .collect()
}

/// A socket's file can outlast the login that made it, so only connecting tells.
#[cfg(unix)]
fn is_open(reader: &Reader) -> Result<(), String> {
    std::os::unix::net::UnixStream::connect(&reader.socket)
        .map(drop)
        .map_err(|e| reader.closed(&e))
}

#[cfg(not(unix))]
fn is_open(_: &Reader) -> Result<(), String> {
    Ok(())
}

/// Why a reader gave no messages.
#[derive(Debug, Serialize, Deserialize)]
pub(super) enum Why {
    /// Several chats fit, which only the caller can choose between.
    Choose(String),
    /// Another place may do better.
    Cannot(String),
}

impl From<String> for Why {
    fn from(why: String) -> Self {
        Self::Cannot(why)
    }
}

/// What a reader answered.
#[derive(Serialize, Deserialize)]
pub(super) struct Page {
    pub(super) said: String,
    pub(super) short: Option<Short>,
}

/// What another login's copy ran out before giving, which another place may have.
#[derive(Serialize, Deserialize)]
pub(super) struct Short {
    /// What the chat is called, if anything.
    pub(super) title: Option<String>,
    /// Who is in the chat; `None` for a list of chats.
    pub(super) people: Option<Vec<String>>,
    pub(super) before: Option<String>,
    pub(super) left: u64,
}

/// Whose leave an answer needs when it is given.
#[derive(Default, Serialize, Deserialize)]
pub(super) struct Sources {
    /// The other logins' readers here it came from.
    pub(super) readers: Vec<Reader>,
    pub(super) macs: Vec<FromMac>,
}

/// An answer of another Mac, which knows whose logins it read there.
#[derive(Serialize, Deserialize)]
pub(super) struct FromMac {
    pub(super) id: String,
    pub(super) name: String,
    /// The ask it answered.
    pub(super) ask: String,
    /// The turn it was asked on, from `next_turn`. It checks whose leave it needs after that.
    pub(super) turn: u64,
}

pub(super) type Used = Mutex<Sources>;

/// The places left to ask, and why those already asked didn't answer.
struct Rest<'r> {
    readers: &'r [Reader],
    copies: Option<&'r Arc<Copies>>,
    why: Vec<(String, String)>,
}

impl MessagesTools {
    /// What this Mac is called.
    fn mac(&self) -> String {
        self.copies
            .get()
            .map_or("this Mac".into(), |copies| copies.name().into())
    }

    /// What an answer calls `reader`, for `from`.
    pub(super) fn place(&self, reader: &Reader) -> String {
        match &reader.login {
            Some(login) => format!("{login} on {}", self.mac()),
            None => self.mac(),
        }
    }

    /// Said when this login's own reader has given a chat from its start. Another login's chat with
    /// the same people is a different one, so it is only named.
    pub(super) fn nothing_older(&self) -> String {
        let others = let_in_by(&self.home);
        let others: Vec<_> = (others.iter())
            .map(|reader| format!("\"{}\"", self.place(reader)))
            .collect();
        match others.is_empty() {
            true => "Nothing older on this Mac.".into(),
            false => format!(
                "Nothing older in this login's Messages. To read another login's here, `from` can be {}.",
                others.join(" or ")
            ),
        }
    }

    /// Who reads here. The one who asked goes on meanwhile, so each gets [`HUNG`] to answer.
    pub(super) fn readers(&self) -> Vec<Reader> {
        let others = let_in_by(&self.home);
        let own = is_set_up(&self.home) || was_installed(&self.home) || others.is_empty();
        let own = own.then(|| Reader::own(&self.home));
        own.into_iter()
            .chain(others)
            .map(|reader| Reader {
                wait: HUNG,
                ..reader
            })
            .collect()
    }

    /// Why `reader` may not be read now, if so: another login's door shut, or the yes to it was
    /// taken back.
    pub(super) fn still_lets(&self, reader: &Reader) -> Result<(), String> {
        let Some(login) = &reader.login else {
            return Ok(());
        };
        let is = |r: &Reader| {
            (&r.login, r.uid, &r.socket) == (&reader.login, reader.uid, &reader.socket)
        };
        match let_in_by(&self.home).iter().any(is) {
            true => Ok(()),
            false => Err(format!("`{login}`'s login {SHUT}")),
        }
    }

    /// `used` gets whose leave the answer needs.
    pub(super) fn read(
        &self,
        call: &ToolCall,
        ctx: &ToolContext,
        cancel: &CancelToken,
        used: &Used,
    ) -> Result<String, String> {
        let input = &call.input;
        check(input, ctx.trust)?;
        self.read_places(self.readers(), call, ctx, cancel, used)
            .map_err(|why| match unanswered(&self.home) {
                Some(offered) if !why.contains(CHOOSE) => format!("{why}\n{offered}"),
                _ => why,
            })
    }

    pub(super) fn read_places(
        &self,
        mut readers: Vec<Reader>,
        call: &ToolCall,
        ctx: &ToolContext,
        cancel: &CancelToken,
        used: &Used,
    ) -> Result<String, String> {
        let input = &call.input;
        let mut copies = others(&self.copies, &call.id, ctx);
        let from = text(input, "from").map(str::trim).filter(|f| !f.is_empty());
        if let Some(from) = from {
            let is = |place: String| place.to_lowercase() == from.to_lowercase();
            let meant = readers.iter().position(|r| is(self.place(r)));
            // Another Mac calls this one by its name alone, and means what it reads first.
            match meant.or_else(|| is(self.mac()).then_some(0)) {
                Some(n) => {
                    readers = vec![readers.swap_remove(n)];
                    copies = None;
                }
                None => readers.clear(),
            }
        }
        let by_number = from.is_none() && is_number(&input["chat"]);
        if by_number {
            readers.truncate(1);
        }
        let mut why = Vec::new();
        for (n, reader) in readers.iter().enumerate() {
            if cancel.is_cancelled() {
                break;
            }
            match self.read_one(reader, input, cancel, used) {
                Ok(page) => {
                    // For another Mac files stay as found: it brings them over, then lists them.
                    let said = match ctx.action_key.as_ref() == Some(&call.id) {
                        true => page.said,
                        false => self.list_files(&page.said, cancel).unwrap_or(page.said),
                    };
                    let Some(short) = page.short else {
                        return Ok(said);
                    };
                    let readers = &readers[n + 1..];
                    let rest = Rest {
                        readers,
                        copies,
                        why,
                    };
                    return Ok(self.with_the_rest(&said, &short, rest, ctx, cancel, used));
                }
                Err(Why::Choose(why)) => return Err(why),
                Err(Why::Cannot(cannot)) => why.push((self.place(reader), cannot)),
            }
        }
        // The number is this Mac's, unless it never could have listed one.
        let is_theirs = |why: &String| why.contains(ABSENT) || needs_access(why);
        if by_number && !why.iter().any(|(_, why)| is_theirs(why)) {
            copies = None;
        }
        let here = match &why[..] {
            [(_, only)] => only.clone(),
            all => each(all),
        };
        let there = match copies.filter(|_| !cancel.is_cancelled()) {
            None => String::new(),
            Some(copies) => match self.ask_macs(copies, input, ctx, cancel, used) {
                Ok((on, said)) => return Ok(self.said_on(&on, &said, input, cancel)),
                Err(there) => there,
            },
        };
        let numbers = match there.contains(CHOOSE) {
            true => "\nWith a chat's number from there, give that machine's name as `from`.",
            false => "",
        };
        Err(match (there.is_empty(), here.is_empty(), from) {
            (true, false, _) => here,
            (false, false, _) => format!("{there}{numbers}\nHere, {here}"),
            (false, true, _) => format!("{there}{numbers}"),
            (true, true, Some(from)) if !cancel.is_cancelled() => format!(
                "no place to read is called `{from}`. Leave `from` out to read whichever answers, which says its name."
            ),
            (true, true, _) => "it was stopped before anything was read".into(),
        })
    }

    /// What `reader` has, saying whose it is and on which Mac.
    fn read_one(
        &self,
        reader: &Reader,
        input: &Value,
        cancel: &CancelToken,
        used: &Used,
    ) -> Result<Page, Why> {
        let read = self.read_shared(reader, input, cancel);
        // Why it can't answer can name its chats too. One that shut its door said nothing.
        if reader.login.is_some() && !matches!(&read, Err(Why::Cannot(why)) if why.contains(SHUT)) {
            let mut used = used.lock().unwrap_or_else(PoisonError::into_inner);
            used.readers.push(reader.clone());
        }
        let mut page = read?;
        let whose = reader.login.clone().or_else(|| login_of(&self.home));
        let whose = match whose {
            Some(login) => format!("Messages of the login `{login}` on {}.", self.mac()),
            None => format!("Messages on {}.", self.mac()),
        };
        page.said = match serde_json::from_str::<Value>(&page.said) {
            Ok(mut files) if files["head"].is_string() => {
                let head = text(&files, "head").unwrap_or_default();
                files["head"] = json!(format!("{whose}\n{head}"));
                files.to_string()
            }
            _ => format!("{whose}\n{}", page.said),
        };
        Ok(page)
    }

    /// `said`, which stops short, with what the other places have from before it, or why none
    /// gave it.
    fn with_the_rest(
        &self,
        said: &str,
        short: &Short,
        rest: Rest<'_>,
        ctx: &ToolContext,
        cancel: &CancelToken,
        used: &Used,
    ) -> String {
        let mut input = json!({"limit": short.left});
        if let Some(people) = &short.people {
            input["chat"] = json!(short.title.clone().unwrap_or_else(|| people.join(", ")));
        }
        if let Some(before) = &short.before {
            input["before"] = json!(before);
        }
        let mut why = rest.why;
        let usable = |said: &str| match &short.people {
            Some(people) if !is_chat(said, short.title.as_deref(), people) => {
                Err("it isn't sure its chat is the same one")
            }
            // Its answer may be in two parts, and the older one always has messages.
            Some(_) if said.contains("\nNo messages here.") && !said.contains(NEWER_PART) => {
                Err("it has no older ones")
            }
            _ => Ok(()),
        };
        let nobody = short.people.as_ref().is_some_and(Vec::is_empty);
        let (readers, copies) = match nobody {
            true => (&[][..], None),
            false => (rest.readers, rest.copies),
        };
        let mut found = None;
        for reader in readers {
            if cancel.is_cancelled() {
                break;
            }
            let cannot = match self.read_one(reader, &input, cancel, used) {
                Ok(page) => match usable(&page.said) {
                    Ok(()) => {
                        found = Some(page.said);
                        break;
                    }
                    Err(why) => why.into(),
                },
                Err(Why::Choose(why) | Why::Cannot(why)) => why,
            };
            why.push((self.place(reader), cannot));
        }
        if let Some(copies) = copies.filter(|_| found.is_none() && !cancel.is_cancelled()) {
            match self.ask_macs(copies, &input, ctx, cancel, used) {
                Ok((on, there)) => match usable(&there) {
                    Ok(()) => found = Some(self.said_on(&on, &there, &input, cancel)),
                    Err(cannot) => why.push((on, cannot.into())),
                },
                Err(there) if there.is_empty() => {}
                Err(there) => why.push(("your other Macs".into(), there)),
            }
        }
        match (found, why.is_empty()) {
            (Some(older), _) if short.people.is_some() => format!(
                "This is in two parts, from two places, the older messages first.\n\n{older}{NEWER_PART}{said}"
            ),
            (Some(more), _) => format!(
                "This is two lists, from two places; a chat can be in both.\n\n{said}\n\nThe other list:\n{more}"
            ),
            (None, true) => format!("This may not be all: there is no other place to ask.\n{said}"),
            (None, false) => format!(
                "This may not be all, and no other place gave more: {}\n{said}",
                each(&why)
            ),
        }
    }
}

fn each(why: &[(String, String)]) -> String {
    let each = why.iter().map(|(place, why)| format!("{place}: {why}"));
    each.collect::<Vec<_>>().join("\n")
}

/// Whether `chat` is a number from a list, not a phone number.
fn is_number(chat: &Value) -> bool {
    let written = match chat {
        Value::String(written) => written.trim().to_string(),
        chat => chat.to_string(),
    };
    written.parse::<u64>().is_ok() && phone(&written).is_none()
}

/// Between the two parts of a chat read from two places.
const NEWER_PART: &str = "\n\nThe newer part:\n";

/// Whether every chat `said` tells of is called `title` and has exactly `people`, by their numbers
/// and emails. Another Mac's answer can list chats it didn't read before the one it did, so one that
/// fits isn't enough. Anything it can't make out is a no.
pub(super) fn is_chat(said: &str, title: Option<&str>, people: &[String]) -> bool {
    let mut chats = said.lines().filter_map(|line| {
        let (number, chat) = line.strip_prefix("chat ")?.split_once(": ")?;
        number.parse::<u64>().ok()?;
        Some(chat.rsplit_once(", last message ")?.0)
    });
    let Some(first) = chats.next() else {
        return false;
    };
    is_called(first, title, people) && chats.all(|chat| is_called(chat, title, people))
}

fn is_called(chat: &str, title: Option<&str>, people: &[String]) -> bool {
    let (called, chat) = match chat.strip_prefix('"').map(|c| c.rsplit_once("\" with ")) {
        None => (None, chat),
        Some(Some((called, chat))) => (Some(called), chat),
        Some(None) => return false,
    };
    if called != title {
        return false;
    }
    let mut left: Vec<&String> = people.iter().collect();
    // A name can have a comma of its own, as in `Rivera, Pat (+15550142)`. Only a part with the
    // name's own address ends it; before a bare one, what was read is someone else, not a name.
    let mut in_name = false;
    for part in chat.split(", ") {
        let named = part.strip_suffix(')').and_then(|p| p.rsplit_once('('));
        let handle = named.map_or(part, |(_, handle)| handle);
        if let Some(n) = left.iter().position(|p| same_address(p, handle)) {
            if in_name && named.is_none() {
                return false;
            }
            left.swap_remove(n);
            in_name = false;
        } else if part.contains(['@', '(', ')']) || !part.contains(char::is_alphabetic) {
            return false;
        } else {
            in_name = true;
        }
    }
    left.is_empty() && !in_name
}
