use std::process::{Command, Stdio};
use std::time::{Duration, Instant};
fn main() {
    for fixed in [false, true] {
        let mut stuck = 0; let mut late = 0;
        for _ in 0..800 {
            let sleeps: Vec<_> = (0..4)
                .map(|_| {
                    std::thread::spawn(|| {
                        Command::new("/bin/sleep").arg("3").stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap()
                    })
                })
                .collect();
            let begun = Instant::now();
            let mut cmd = Command::new("true");
            if fixed {
                let _ = ouro_core::ouro_cli::output_by(&mut cmd, Some(Instant::now() + Duration::from_secs(1)));
            } else {
                cmd.env("PATH", "/usr/bin:/bin").stdout(Stdio::piped()).stderr(Stdio::piped());
                let mut c = cmd.spawn().unwrap();
                if begun.elapsed() < Duration::from_millis(900) { let _ = c.wait(); }
            }
            if begun.elapsed() > Duration::from_millis(2600) { stuck += 1; } else if begun.elapsed() > Duration::from_millis(900) { late += 1; }
            for s in sleeps { let mut c = s.join().unwrap(); let _ = c.kill(); let _ = c.wait(); }
        }
        println!("RACE fixed={fixed} hung_in_spawn={stuck} read_hit_1s_deadline={late} of 800");
    }
}
