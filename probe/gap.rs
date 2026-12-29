use std::{process::*,thread,time::*};
fn main(){
  let t=Instant::now();
  let a=thread::spawn(move||{ let o=Command::new("/usr/bin/true").output().unwrap(); println!("command ended {:?}, output took {:?}",o.status.code(),t.elapsed()); });
  let mut k=vec![];
  for _ in 0..3 { thread::sleep(Duration::from_millis(100)); k.push(Command::new("/bin/sleep").arg("6").stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap()); }
  a.join().unwrap(); for mut c in k { c.wait().unwrap(); }
}
