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

use super::{READ_TIMEOUT, folder, ignore_gone, listen, socket};
use crate::heart::launchd::{Runner, Service};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::Duration;

pub(super) const LABEL: &str = "bot.ouro.imsg-door";
/// The door's error code for what it won't do.
pub(super) const REFUSED: i64 = -32099;
/// How long whoever connects has to ask.
// 10 s: Claude 12-29, the request is one line sent at once, even on a busy Mac; guess
const ASK_TIMEOUT: Duration = Duration::from_secs(10);
/// The longest request read.
// 4 KiB: Claude 12-29, the reads below take under 200 bytes; derived
const ASK_LIMIT: u64 = 4096;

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
    let let_in = is_named(run, named, ouro_sandbox::peer_uid(stream));
    match stream.set_read_timeout(Some(ASK_TIMEOUT)) {
        // macOS says this when whoever connected has already gone, as Doctor does.
        Err(e) if e.kind() == std::io::ErrorKind::InvalidInput => return Ok(()),
        set => set?,
    }
    stream.set_write_timeout(Some(READ_TIMEOUT))?;
    let (mut asked, mut line) = (BufReader::new(stream.take(ASK_LIMIT)), String::new());
    let nothing = match let_in {
        Ok(()) => asked.read_line(&mut line)? == 0,
        // One look, so a login that isn't let in can't keep this open by asking slowly.
        Err(_) => asked.fill_buf()?.is_empty(),
    };
    if nothing {
        // Doctor only looked whether anyone is here.
        return Ok(());
    }
    let answer = let_in
        .and_then(|()| read_only(&line))
        .and_then(|request| ask_imsg(home, &request));
    match answer {
        Ok(mut imsg) => std::io::copy(&mut imsg, &mut stream).map(drop),
        Err(why) => {
            let error = json!({"code": REFUSED, "message": why});
            writeln!(
                stream,
                "{}",
                json!({"jsonrpc": "2.0", "id": 1, "error": error})
            )
        }
    }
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
fn read_only(line: &str) -> Result<Value, String> {
    fn only<P: Serialize + DeserializeOwned>(params: &Value) -> Result<Value, String> {
        P::deserialize(params)
            .and_then(serde_json::to_value)
            .map_err(|e| format!("this door doesn't take that: {e}"))
    }
    let asked: Value =
        serde_json::from_str(line).map_err(|e| format!("that is no request: {e}"))?;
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

/// The doors other logins on this Mac made for the login whose home folder is `home`. A folder
/// counts only when the login in its name owns it and nobody else can write in it, so nobody
/// passes for someone else.
pub(super) fn doors(home: &Path) -> Vec<Door> {
    let Ok(me) = home.metadata() else {
        return Vec::new();
    };
    let entries = std::fs::read_dir(shared(home));
    let mut found: Vec<Door> = entries
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name();
            let uid = name.to_str()?.strip_prefix(PREFIX)?.parse().ok()?;
            let folder = entry.path();
            let is = folder.symlink_metadata().ok()?;
            let theirs = is.is_dir() && is.uid() == uid && is.mode() & 0o022 == 0;
            let made_for = std::fs::read_to_string(folder.join(MADE_FOR)).ok()?;
            (theirs && made_for.trim().parse() == Ok(me.uid())).then(|| Door {
                uid,
                socket: folder.join(SOCKET),
            })
        })
        .collect();
    found.sort_by_key(|door| door.uid);
    found
}

const PREFIX: &str = "ouro-messages-";
const SOCKET: &str = "sock";
/// Holds the number of the login a door is for, so other agents on the Mac pass it by.
const MADE_FOR: &str = "for";

fn plist(home: &Path) -> PathBuf {
    home.join("Library/LaunchAgents")
        .join(format!("{LABEL}.plist"))
}

/// This login's folder among what others may open, if it has one.
fn own_folder(home: &Path) -> Result<(PathBuf, bool), String> {
    let me = home.metadata().map_err(|e| e.to_string())?.uid();
    let folder = shared(home).join(format!("{PREFIX}{me}"));
    match folder.symlink_metadata() {
        Ok(is) if is.is_dir() && is.uid() == me => Ok((folder, true)),
        Ok(_) => Err(format!(
            "{} is in the way, and isn't this login's; whoever owns it, or the Mac's administrator, has to remove it",
            folder.display()
        )),
        Err(_) => Ok((folder, false)),
    }
}

/// Lets `named`, and only that login, read this login's Messages from now on, through a copy of
/// `program`.
pub(super) fn open(
    run: Runner<'_>,
    home: &Path,
    named: &Named,
    program: &Path,
) -> Result<(), String> {
    let (theirs, exists) = own_folder(home)?;
    let io = |e: std::io::Error| format!("can't set up the door for `{}`: {e}", named.login);
    let (door, new) = (folder(home).join("door"), folder(home).join("door.new"));
    std::fs::copy(program, &new).map_err(io)?;
    let mode = std::fs::Permissions::from_mode;
    std::fs::set_permissions(&new, mode(0o700)).map_err(io)?;
    std::fs::rename(&new, &door).map_err(io)?;
    if !exists {
        std::fs::DirBuilder::new()
            .mode(0o755)
            .create(&theirs)
            .map_err(io)?;
    }
    // Whatever this login's usual permissions for a new file are.
    std::fs::set_permissions(&theirs, mode(0o755)).map_err(io)?;
    let made_for = theirs.join(MADE_FOR);
    std::fs::write(&made_for, named.uid.to_string()).map_err(io)?;
    std::fs::set_permissions(&made_for, mode(0o644)).map_err(io)?;
    let (door, uid) = (door.to_string_lossy(), named.uid.to_string());
    let args = [
        &door,
        "messages-door",
        "--login",
        &named.login,
        "--uid",
        &uid,
    ];
    // Anyone may connect. The door itself turns away everyone but the login named.
    listen(run, home, LABEL, &args, &theirs.join(SOCKET), 0o666)
}

/// Lets no other login in any more. Whether one was let in before.
pub(super) fn close(run: Runner<'_>, home: &Path) -> Result<bool, String> {
    let plist = plist(home);
    let had = plist.exists();
    if had {
        let service = Service::new(run, LABEL, plist.clone())?;
        if !service.unload(run, Duration::from_millis(200)) {
            return Err("launchd still runs the door for the other login; try again".into());
        }
        std::fs::remove_file(&plist)
            .map_err(|e| format!("can't remove {}: {e}", plist.display()))?;
    }
    if let Ok((theirs, true)) = own_folder(home) {
        std::fs::remove_dir_all(&theirs)
            .map_err(|e| format!("can't remove {}: {e}", theirs.display()))?;
    }
    Ok(had)
}
