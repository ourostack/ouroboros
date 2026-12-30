//! The door through which one other login on this Mac may read this login's Messages.
//!
//! `imsg rpc` also sends and deletes, and has no mode without that, so the other login never
//! reaches its socket, which stays this login's alone. It reaches this door: launchd in this login
//! starts it for each connection. It asks the system who connected, lets in only the login it was
//! set up for, and asks `imsg` for that login only the two reads below, in words of its own. What
//! it can't prove or doesn't know, it refuses.
//!
//! The door is a copy of `ouro-v2` in this login's own folder, where the other login can't change
//! it.
//!
//! The other side is guarded too: a login reads only through the doors of logins it said yes to
//! ([`accept`]), since any login on the Mac can put up a door.

use super::{READ_TIMEOUT, folder, ignore_gone, listen, socket};
use crate::heart::launchd::{Runner, Service};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use std::io::{ErrorKind, Read, Write};
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, PermissionsExt};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

pub(super) const LABEL: &str = "bot.ouro.imsg-door";
/// The door's error code for what it won't do.
pub(super) const REFUSED: i64 = -32099;
/// How long whoever connects has to ask, in all.
// 10 s: Claude 12-29, the request is one line sent at once, even on a busy Mac; guess
const ASK_TIMEOUT: Duration = Duration::from_secs(10);
/// The longest request read.
// 4 KiB: Claude 12-29, the reads below take under 200 bytes; derived
const ASK_LIMIT: usize = 4096;

/// The one login that may read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Named {
    pub login: String,
    pub uid: u32,
}

impl Named {
    /// The login called `login`, for the person whose home folder is `home` to let in.
    pub fn find(run: Runner<'_>, home: &Path, login: &str) -> Result<Self, String> {
        let uid = uid_of(run, login)?;
        let own = home
            .metadata()
            .map_err(|e| format!("can't tell which login this is: {e}"))?;
        if uid == own.uid() {
            return Err(format!(
                "`{login}` is the login you are in, which reads its own Messages without `--for`. Run this in your person's login, and name the one their agent runs as"
            ));
        }
        if uid == 0 {
            return Err("name the login the agent runs as, not the Mac's administrator".into());
        }
        Ok(Self {
            login: login.into(),
            uid,
        })
    }
}

/// The number the system knows the login called `login` by.
fn uid_of(run: Runner<'_>, login: &str) -> Result<u32, String> {
    // `id` would take an option or a number too.
    let is_name = login
        .chars()
        .all(|c| c.is_alphanumeric() || "._-".contains(c))
        && login.chars().any(|c| !c.is_ascii_digit())
        && !login.starts_with('-');
    if !is_name {
        return Err(format!("`{login}` isn't the short name of a login"));
    }
    run("/usr/bin/id", &["-u", login])
        .map_err(|e| format!("this Mac has no login called `{login}` ({e})"))?
        .trim()
        .parse()
        .map_err(|_| format!("the system gave no number for the login `{login}`"))
}

/// Answers the one request on `stream`, for the login whose home folder is `home`.
pub fn serve(
    run: Runner<'_>,
    home: &Path,
    named: &Named,
    mut stream: &UnixStream,
) -> std::io::Result<()> {
    match stream.set_write_timeout(Some(READ_TIMEOUT)) {
        // macOS says this when whoever connected has already gone, as Doctor does.
        Err(e) if e.kind() == ErrorKind::InvalidInput => return Ok(()),
        set => set?,
    }
    if let Err(why) = is_named(run, named, ouro_sandbox::peer_uid(stream)) {
        // At once, so a login that isn't let in can't keep this open.
        return refuse(stream, &why);
    }
    let line = asked(stream)?;
    if line.is_empty() {
        // Doctor only looked whether anyone is here.
        return Ok(());
    }
    match read_only(&line).and_then(|request| ask_imsg(home, &request)) {
        Ok(mut imsg) => std::io::copy(&mut imsg, &mut stream).map(drop),
        Err(why) => refuse(stream, &why),
    }
}

fn refuse(mut stream: &UnixStream, why: &str) -> std::io::Result<()> {
    let error = json!({"code": REFUSED, "message": why});
    let answer = json!({"jsonrpc": "2.0", "id": 1, "error": error});
    match stream.write_all(format!("{answer}\n").as_bytes()) {
        Err(e) if e.kind() == ErrorKind::BrokenPipe => Ok(()),
        said => said,
    }
}

/// The line asked. Nobody can keep the door open to ask later, once it has been closed to them.
fn asked(mut stream: &UnixStream) -> std::io::Result<Vec<u8>> {
    let ends = Instant::now() + ASK_TIMEOUT;
    let (mut asked, mut part) = (Vec::new(), [0; 512]);
    while !asked.contains(&b'\n') && asked.len() < ASK_LIMIT {
        let left = ends.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(ErrorKind::TimedOut.into());
        }
        match stream.set_read_timeout(Some(left)) {
            // Whoever connected has gone.
            Err(e) if e.kind() == ErrorKind::InvalidInput => return Ok(Vec::new()),
            set => set?,
        }
        match stream.read(&mut part)? {
            0 => break,
            n => asked.extend_from_slice(&part[..n]),
        }
    }
    let line = asked.split(|b| *b == b'\n').next();
    Ok(line.unwrap_or_default().to_vec())
}

/// Whether `peer`, who connected, is the login named. The name is looked up again, because the
/// system can give a deleted login's number to a new one.
fn is_named(run: Runner<'_>, named: &Named, peer: std::io::Result<u32>) -> Result<(), String> {
    let peer = peer.map_err(|e| format!("the system didn't say which login connected: {e}"))?;
    if peer != named.uid || uid_of(run, &named.login)? != named.uid {
        return Err("only the login its person named may read these Messages".into());
    }
    Ok(())
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ListChats {
    limit: u32,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ReadChat {
    chat_id: i64,
    limit: u32,
    attachments: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    end: Option<String>,
}

/// The request to give `imsg` for `line`, if it is one of the two reads. It is written anew, so
/// nothing `imsg` might understand differently gets through.
fn read_only(line: &[u8]) -> Result<Value, String> {
    fn only<P: Serialize + DeserializeOwned>(params: &Value) -> Result<Value, String> {
        P::deserialize(params)
            .and_then(serde_json::to_value)
            .map_err(|e| format!("this door doesn't take that: {e}"))
    }
    let asked: Value =
        serde_json::from_slice(line).map_err(|e| format!("that is no request: {e}"))?;
    let (method, params) = match asked["method"].as_str() {
        Some("chats.list") => ("chats.list", only::<ListChats>(&asked["params"])?),
        Some("messages.history") => ("messages.history", only::<ReadChat>(&asked["params"])?),
        _ => return Err("this door only lists chats and reads their messages".into()),
    };
    Ok(json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params}))
}

fn ask_imsg(home: &Path, request: &Value) -> Result<UnixStream, String> {
    let ask = || {
        let mut imsg = UnixStream::connect(socket(home))?;
        imsg.set_read_timeout(Some(READ_TIMEOUT))?;
        writeln!(imsg, "{request}")?;
        ignore_gone(imsg.shutdown(std::net::Shutdown::Write))?;
        Ok(imsg)
    };
    ask().map_err(|e: std::io::Error| format!("this login's own reader isn't answering: {e}"))
}

/// Where logins on this Mac leave what others may open: `/Users/Shared`, beside the home folders.
fn shared(home: &Path) -> PathBuf {
    home.with_file_name("Shared")
}

/// Whose door it is, by the login's number, and its socket.
pub(super) struct Door {
    pub(super) uid: u32,
    pub(super) socket: PathBuf,
}

/// Whether the login `uid` made `folder` and nobody else can write in it.
pub(super) fn is_theirs(folder: &Path, uid: u32) -> bool {
    folder
        .symlink_metadata()
        .is_ok_and(|is| is.is_dir() && is.uid() == uid && is.mode() & 0o022 == 0)
}

/// The doors other logins on this Mac made for the login whose home folder is `home`. Nothing in
/// them is opened. A folder counts only when the login in its name owns it and nobody else can
/// write in it, so nobody passes for someone else.
fn doors(home: &Path) -> Vec<Door> {
    let Ok(me) = home.metadata() else {
        return Vec::new();
    };
    let entries = std::fs::read_dir(shared(home));
    let mut found: Vec<Door> = entries
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| {
            let (uid, made_for) = whose(entry.file_name().to_str()?)?;
            let folder = entry.path();
            let socket = folder.join(SOCKET);
            let leads_away =
                (socket.symlink_metadata()).is_ok_and(|socket| !socket.file_type().is_socket());
            (is_theirs(&folder, uid) && made_for == me.uid() && !leads_away)
                .then_some(Door { uid, socket })
        })
        .collect();
    found.sort_by_key(|door| door.uid);
    found
}

/// The doors made for the login whose home folder is `home`, each with the name of its login:
/// those it said yes to, then the others. `name_of` tells a login's name now, because the system
/// can give a deleted login's number to a new one.
pub(super) fn sorted(
    home: &Path,
    name_of: impl Fn(u32) -> Option<String>,
) -> (Vec<(String, Door)>, Vec<String>) {
    let doors = doors(home);
    if doors.is_empty() {
        return (Vec::new(), Vec::new());
    }
    let accepted = std::fs::read_to_string(accepted(home)).unwrap_or_default();
    let (mut yes, mut others) = (Vec::new(), Vec::new());
    for door in doors {
        let Some(login) = name_of(door.uid) else {
            continue;
        };
        let line = format!("{} {login}", door.uid);
        match accepted.lines().any(|l| l == line) {
            true => yes.push((login, door)),
            false => others.push(login),
        }
    }
    (yes, others)
}

/// Where a login keeps which others it reads from, one a line: number and name.
fn accepted(home: &Path) -> PathBuf {
    folder(home).join("reads-from")
}

/// Has the login whose home folder is `home` read from `login`'s door from now on. Says so.
pub(super) fn accept(run: Runner<'_>, home: &Path, login: &str) -> Result<String, String> {
    let uid = uid_of(run, login)?;
    let me = home.metadata().map_err(|e| e.to_string())?.uid();
    if uid == me {
        return Err(format!(
            "`{login}` is the login you are in. `ouro-v2 connect-messages` alone sets up its own Messages"
        ));
    }
    // As the system writes it, which [`sorted`] compares with.
    let login = run("/usr/bin/id", &["-un", &uid.to_string()])?;
    let login = login.trim();
    let (list, line) = (accepted(home), format!("{uid} {login}"));
    let mut lines = std::fs::read_to_string(&list).unwrap_or_default();
    if !lines.lines().any(|l| l == line) {
        lines += &format!("{line}\n");
        std::fs::create_dir_all(folder(home))
            .and_then(|()| std::fs::write(&list, lines))
            .map_err(|e| format!("can't write {}: {e}", list.display()))?;
    }
    Ok(match doors(home).iter().any(|door| door.uid == uid) {
        true => format!("`read_chat` now reads `{login}`'s Messages too."),
        false => format!(
            "`read_chat` will read `{login}`'s Messages once that login lets this one: in it, run `ouro-v2 connect-messages --for` with this login's name."
        ),
    })
}

const PREFIX: &str = "ouro-messages-";
const SOCKET: &str = "sock";

/// The folder's name says whose door it is and whom it is for, so nobody has to open a file of
/// someone else's to know.
fn name(uid: u32, made_for: u32) -> String {
    format!("{PREFIX}{uid}-for-{made_for}")
}

fn whose(name: &str) -> Option<(u32, u32)> {
    let (uid, made_for) = name.strip_prefix(PREFIX)?.split_once("-for-")?;
    Some((uid.parse().ok()?, made_for.parse().ok()?))
}

fn plist(home: &Path) -> PathBuf {
    home.join("Library/LaunchAgents")
        .join(format!("{LABEL}.plist"))
}

/// This login's folders among what others may open, each with the login it is for.
fn own_folders(home: &Path) -> Result<Vec<(PathBuf, u32)>, String> {
    let me = home.metadata().map_err(|e| e.to_string())?.uid();
    let entries = match std::fs::read_dir(shared(home)) {
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        entries => entries.map_err(|e| format!("can't look in {}: {e}", shared(home).display()))?,
    };
    let own = entries.flatten().filter_map(|entry| {
        let (uid, made_for) = whose(entry.file_name().to_str()?)?;
        let is = entry.path().symlink_metadata().ok()?;
        (uid == me && is.is_dir() && is.uid() == me).then(|| (entry.path(), made_for))
    });
    Ok(own.collect())
}

/// Whether some login other than `named` may read this login's Messages, as far as it shows.
pub(super) fn is_open_to_another(home: &Path, named: Option<&Named>) -> Result<bool, String> {
    let own = own_folders(home)?;
    let named = named.map(|named| named.uid);
    Ok(own.iter().any(|(_, made_for)| Some(*made_for) != named)
        || own.is_empty() && plist(home).exists())
}

/// Lets `named`, and only that login, read this login's Messages from now on, through a copy of
/// `program`.
pub(super) fn open(
    run: Runner<'_>,
    home: &Path,
    named: &Named,
    program: &Path,
) -> Result<(), String> {
    let io = |e: std::io::Error| format!("can't set up the door for `{}`: {e}", named.login);
    let me = home.metadata().map_err(io)?.uid();
    let theirs = shared(home).join(name(me, named.uid));
    let exists = match theirs.symlink_metadata() {
        Ok(is) if is.is_dir() && is.uid() == me => true,
        Ok(_) => {
            return Err(format!(
                "{} is in the way, and isn't this login's; whoever owns it, or the Mac's administrator, has to remove it",
                theirs.display()
            ));
        }
        Err(_) => false,
    };
    let (door, new) = (folder(home).join("door"), folder(home).join("door.new"));
    std::fs::copy(program, &new).map_err(io)?;
    let mode = std::fs::Permissions::from_mode;
    std::fs::set_permissions(&new, mode(0o700)).map_err(io)?;
    std::fs::rename(&new, &door).map_err(io)?;
    if !exists {
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&theirs)
            .map_err(io)?;
    }
    std::fs::set_permissions(&theirs, mode(0o700)).map_err(io)?;
    // Only the login named gets as far as the socket, so no other can keep the door busy.
    let (at, may) = (
        theirs.to_string_lossy(),
        format!("user:{} allow search,readattr", named.login),
    );
    run("/bin/chmod", &["-N", &at])?;
    run("/bin/chmod", &["+a", &may, &at])?;
    let (door, uid) = (door.to_string_lossy(), named.uid.to_string());
    let args = [
        &door,
        "messages-door",
        "--login",
        &named.login,
        "--uid",
        &uid,
    ];
    // The folder keeps the others out, and the door itself asks who connected.
    listen(run, home, LABEL, &args, &theirs.join(SOCKET), 0o666)
}

/// Lets no other login in any more. Whether one was let in before.
pub(super) fn close(run: Runner<'_>, home: &Path) -> Result<bool, String> {
    let still = |why: String| {
        format!("{why}. Until this works, the login that was let in may still read these Messages")
    };
    // First what the other login connects by, so it is out even if launchd takes its time.
    for (theirs, _) in own_folders(home).map_err(still)? {
        std::fs::remove_dir_all(&theirs)
            .map_err(|e| still(format!("can't remove {}: {e}", theirs.display())))?;
    }
    let plist = plist(home);
    let had = plist.exists();
    if had {
        let service = Service::new(run, LABEL, plist.clone()).map_err(still)?;
        if !service.unload(run, Duration::from_millis(200)) {
            return Err(still(
                "launchd still runs the door for the other login".into(),
            ));
        }
        std::fs::remove_file(&plist)
            .map_err(|e| still(format!("can't remove {}: {e}", plist.display())))?;
    }
    Ok(had)
}
