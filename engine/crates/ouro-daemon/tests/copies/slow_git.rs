//! Git that takes long to start, whatever it is asked, as on a busy machine (#6436).

use super::slow_remote::{SILENT_S, got_ready, heard_s_ago, met, note_on_the_remote, other_copy};
use super::*;
use crate::slow_git::{SlowGit, with_slow_git};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

/// As long as each command took to start where this was seen.
const START_S: u64 = 15;

/// Runs this test with a git of its own.
macro_rules! with_slow_git {
    ($test:ident, $body:expr) => {
        with_slow_git(concat!(module_path!(), "::", stringify!($test)), $body)
    };
}

fn personal() -> Value {
    json!({"conversation_type":"personal","tenant_id":"one"})
}

/// Both copies up with a chat each, having heard all of each other.
fn met_in_teams() -> (World, [Copy; 2], [Chatting; 2]) {
    let (w, a, b) = met();
    let chats = [w.teams_on(&a), w.teams_on(&b)];
    for copy in [&a, &b, &a, &b] {
        copy.copies.beat();
        w.clock.advance(SECOND);
    }
    (w, [a, b], chats)
}

#[test]
fn a_note_starts_git_once_and_a_read_a_few_times() {
    with_slow_git!(a_note_starts_git_once_and_a_read_a_few_times, |git| {
        let (w, [a, b], [here, there]) = met_in_teams();
        let round = |what: &str| {
            git.before_each(&w.root("studio"), "");
            b.copies.beat();
            let started = git.started();
            println!("{what}: {started:?}");
            assert!(started.len() as u64 * START_S < SILENT_S, "{started:?}");
            started
        };
        let quiet = ["fetch", "for-each-ref", "push", "update-ref"];
        assert_eq!(round("nothing new in the chats"), quiet);
        next_in_chat(&w, &a, &here, "the spare is blue", personal());
        a.copies.beat();
        next_in_chat(&w, &b, &there, "which spare?", personal());
        w.clock.advance(SECOND);
        // The chat that was just answered has read what the other copy said.
        assert_eq!(round("news in the chat here"), quiet);
        next_in_chat(&w, &a, &here, "and the other is red", personal());
        a.copies.beat();
        let news = ["cat-file", "fetch", "for-each-ref", "push", "update-ref"];
        assert_eq!(round("news in the chat there"), news);
        assert!(heard_s_ago(&w, "studio") < SILENT_S);
    });
}

#[test]
fn a_message_while_git_lists_slowly_is_answered_meanwhile_from_all_that_was_said() {
    with_slow_git!(
        a_message_while_git_lists_slowly_is_answered_meanwhile_from_all_that_was_said,
        |git| {
            let (w, [a, b], [here, there]) = met_in_teams();
            next_in_chat(&w, &a, &here, "the spare is blue", personal());
            a.copies.beat();
            w.clock.advance(SECOND);
            std::thread::scope(|s| {
                let hold = git.hold(&w.root("studio"), "for-each-ref");
                s.spawn(|| b.copies.beat());
                hold.until_entered();
                let asked = next_in_chat(&w, &b, &there, "which spare?", personal());
                assert!(asked.contains("the spare is blue"), "{asked}");
                assert!(!asked.contains("history may be missing"), "{asked}");
            });
        }
    );
}

#[test]
fn a_turn_says_that_it_waited_for_other_git_in_vain() {
    with_slow_git!(a_turn_says_that_it_waited_for_other_git_in_vain, |git| {
        let (w, [_a, b], [_, there]) = met_in_teams();
        std::thread::scope(|s| {
            let hold = git.hold(&w.root("studio"), "update-ref");
            s.spawn(|| b.copies.beat());
            hold.until_entered();
            next_in_chat(&w, &b, &there, "which spare?", personal());
            let row = got_ready(&b);
            let read = &row["notes_read"];
            assert_eq!(read["ended"], "gave_up", "{row:?}");
            assert!(
                read["git_ms"].as_u64() > read["fetch_ms"].as_u64(),
                "{row:?}"
            );
        });
    });
}

#[test]
fn a_turn_says_how_long_it_went_through_what_the_fetch_brought() {
    with_slow_git!(
        a_turn_says_how_long_it_went_through_what_the_fetch_brought,
        |git| {
            let (w, [_a, b], [_, there]) = met_in_teams();
            let slow = r#"case " $* " in *" for-each-ref "*) sleep 0.2 ;; esac"#;
            git.before_each(&w.root("studio"), slow);
            next_in_chat(&w, &b, &there, "which spare?", personal());
            let row = got_ready(&b);
            let took_in = &row["notes_read"]["take_in_ms"];
            assert!(took_in.as_u64().unwrap() >= 200, "{row:?}");
        }
    );
}

#[test]
fn a_message_whose_read_fails_waits_for_no_other_git() {
    with_slow_git!(a_message_whose_read_fails_waits_for_no_other_git, |git| {
        let (w, [_a, b], [_, there]) = met_in_teams();
        w.lose_remote();
        git.before_each(&w.root("studio"), "");
        next_in_chat(&w, &b, &there, "which spare?", personal());
        assert_eq!(git.started(), ["fetch"]);
    });
}

#[test]
fn the_last_note_goes_out_where_every_git_is_slow_to_start() {
    with_slow_git!(
        the_last_note_goes_out_where_every_git_is_slow_to_start,
        |git| {
            let (w, a, b) = met();
            w.clock.advance(SECOND);
            slow(git, &w.root("studio"));
            let beating = b.copies.start();
            crate::patience::until("the beat has begun", || !git.started().is_empty());
            drop(beating);
            a.copies.beat();
            let studio = other_copy(&w, "mini");
            assert_eq!(studio["stopped"], true, "{studio}");
        }
    );
}

fn slow(git: &SlowGit, place: &Path) {
    git.before_each(place, &format!("sleep {START_S}"));
}

/// Takes seven minutes, so it runs only when asked for: every git of both copies takes as long to
/// start as was seen on a busy machine, and the beats and the chats go as they do in a daemon.
#[test]
#[ignore = "takes seven minutes"]
fn copies_hear_each_other_while_every_git_is_slow_to_start() {
    with_slow_git!(
        copies_hear_each_other_while_every_git_is_slow_to_start,
        |git| {
            let (w, [a, b], [here, there]) = met_in_teams();
            slow(git, w.dir.path());
            let beating = [a.copies.start(), b.copies.start()];
            let (began, mut told) = (Instant::now(), 0);
            let (mut was, mut arrived, mut gaps) = (String::new(), began, Vec::new());
            let over = AtomicBool::new(false);
            std::thread::scope(|s| {
                // News for the notes, as from people who write now and then.
                let chats = s.spawn(|| {
                    for n in 0.. {
                        if over.load(Ordering::SeqCst) {
                            break;
                        }
                        for (copy, chat) in [(&a, &here), (&b, &there)] {
                            let asked = Instant::now();
                            next_in_chat(&w, copy, chat, &format!("message {n}"), personal());
                            println!("answered in {:?}", asked.elapsed());
                        }
                        std::thread::sleep(Duration::from_secs(20));
                    }
                });
                while began.elapsed().as_secs() < 2 * SILENT_S + 60 && !chats.is_finished() {
                    std::thread::sleep(Duration::from_millis(500));
                    let now = began.elapsed().as_millis() as u64;
                    w.clock.advance(now - told);
                    told = now;
                    let note = note_on_the_remote(&w, "studio");
                    if note != was {
                        gaps.push(arrived.elapsed().as_secs());
                        (was, arrived) = (note, Instant::now());
                    }
                }
                over.store(true, Ordering::SeqCst);
            });
            gaps.push(arrived.elapsed().as_secs());
            println!("s between the notes that arrived: {gaps:?}");
            let heard = [heard_s_ago(&w, "mini"), heard_s_ago(&w, "studio")];
            println!("heard s ago: {heard:?}");
            println!("git was started {} times", git.started().len());
            assert!(gaps.iter().all(|gap| *gap < SILENT_S), "{gaps:?}");
            assert!(heard.iter().all(|ago| *ago < SILENT_S), "{heard:?}");
            assert!(b.copies.observing());
            drop(beating);
        }
    );
}
