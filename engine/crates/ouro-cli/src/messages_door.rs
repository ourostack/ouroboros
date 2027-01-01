//! `messages-door`: what launchd starts for each connection another login makes to read this
//! login's Messages. [`door`] decides what it may do.

use ouro_daemon::hands::messages::door;
use std::os::fd::AsFd;
use std::os::unix::net::UnixStream;

/// Answers the connection launchd gave as standard input, and says how the process ends.
pub fn messages_door(args: &[String]) -> i32 {
    match answer(args) {
        Ok(()) => 0,
        Err(why) => {
            crate::printing::say_err!("{why}");
            1
        }
    }
}

fn answer(args: &[String]) -> Result<(), String> {
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let ["--login", login, "--uid", uid] = args[..] else {
        return Err("launchd starts this; `ouro-v2 connect-messages` sets it up".into());
    };
    let named = door::Named {
        login: login.into(),
        uid: uid.parse::<u32>().map_err(|e| format!("`--uid`: {e}"))?,
    };
    let home = crate::user_home_dir().ok_or("this login has no home folder")?;
    let stdin = std::io::stdin();
    let connection = stdin.as_fd().try_clone_to_owned();
    let connection = UnixStream::from(connection.map_err(|e| e.to_string())?);
    door::serve(
        &ouro_daemon::heart::launchd::system,
        &home,
        &named,
        &connection,
    )
    .map_err(|e| e.to_string())
}
