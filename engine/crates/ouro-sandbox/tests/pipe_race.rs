//! Probe for #4802: can asking about a process wait on an unrelated long-lived one?
#![allow(clippy::unwrap_used)]
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

fn old() {
    let _ = Command::new("/usr/sbin/sysctl").args(["-n", "kern.boottime"]).output();
    let me = std::process::id().to_string();
    let _ = Command::new("/bin/ps").args(["-o", "stat=,lstart=", "-p", &me]).output();
}

fn new() {
    assert!(ouro_sandbox::booted_at().is_some());
    assert!(ouro_sandbox::inspect_process(std::process::id()).unwrap().is_some());
}

fn show(what: &str, script: &str) {
    println!("== {what}");
    let _ = Command::new("/bin/sh").args(["-c", script]).status();
}

/// One round: 8 threads ask while 4 start 160 long-lived children. Returns (asked, stuck).
fn round(name: &str, ask: fn(), explain: bool) -> (usize, usize) {
    let stop = Arc::new(AtomicBool::new(false));
    let asked = Arc::new(AtomicUsize::new(0));
    let kids: Arc<Mutex<Vec<Child>>> = Arc::default();
    let askers: Vec<_> = (0..8).map(|_| {
        let (stop, asked) = (stop.clone(), asked.clone());
        std::thread::spawn(move || while !stop.load(SeqCst) { ask(); asked.fetch_add(1, SeqCst); })
    }).collect();
    let starters: Vec<_> = (0..4).map(|_| {
        let kids = kids.clone();
        std::thread::spawn(move || for _ in 0..40 {
            let kid = Command::new("/bin/sleep").arg("600")
                .stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn();
            if let Ok(kid) = kid { kids.lock().unwrap().push(kid); }
        })
    }).collect();
    for s in starters { s.join().unwrap(); }
    stop.store(true, SeqCst);
    std::thread::sleep(Duration::from_secs(12));
    let left = || askers.iter().filter(|a| !a.is_finished()).count();
    let stuck = left();
    if stuck > 0 {
        println!("STUCK {name}: {stuck} of 8 threads still waiting 12 s after the last start");
        if explain {
            let me = std::process::id();
            show("commands of ours still alive (none but sleep means they all ended)",
                &format!("ps -axo ppid,stat,comm | awk '$1=={me}' | sort | uniq -c"));
            show("stack", &format!("sample {me} 1 -mayDie -file /tmp/s.txt >/dev/null 2>&1; sed -n '/^Call graph/,/^Total number/p' /tmp/s.txt | grep -E 'Thread_|output|read|pipe_race' | cut -c1-200 | head -120"));
            show("pipes held by this test and by the sleeps", &format!("lsof -nP -a -c sleep -d 3-99 | grep PIPE; lsof -nP -a -p {me} | grep PIPE"));
        }
    }
    let killed = Instant::now();
    for mut kid in kids.lock().unwrap().drain(..) { let _ = kid.kill(); let _ = kid.wait(); }
    if stuck > 0 {
        while left() > 0 && killed.elapsed() < Duration::from_secs(20) { std::thread::sleep(Duration::from_millis(20)); }
        println!("FREED {name}: {} of {stuck} stuck threads went on within {} ms of ending the sleeps", stuck - left(), killed.elapsed().as_millis());
    }
    for a in askers { a.join().unwrap(); }
    (asked.load(SeqCst), stuck)
}

#[test]
#[ignore = "probe"]
fn asking_beside_long_lived_children() {
    for (name, ask) in [("old", old as fn()), ("new", new as fn())] {
        let (mut asked, mut stuck, mut rounds) = (0, 0, 0);
        for n in 0..25 {
            let (a, s) = round(name, ask, stuck == 0);
            asked += a; stuck += s; rounds += usize::from(s > 0);
            println!("ROUND {name} {n}: asked={a} stuck={s}");
        }
        println!("TOTAL {name}: asked={asked} stuck_threads={stuck} in {rounds} of 25 rounds");
    }
}
