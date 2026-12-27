//! Puts the change notes a release job collected (`tools/release_changes.py`) in the daemon, which
//! tells its agent of them after an update. Any other build has none.

use std::{env, fs, path::Path};

fn main() {
    println!("cargo:rerun-if-env-changed=OURO_V2_CHANGES");
    let out = env::var_os("OUT_DIR").expect("Cargo sets OUT_DIR");
    let out = Path::new(&out).join("changes.json");
    let notes = match env::var("OURO_V2_CHANGES") {
        Ok(path) if !path.is_empty() => {
            println!("cargo:rerun-if-changed={path}");
            fs::read_to_string(&path).unwrap_or_else(|e| panic!("cannot read {path}: {e}"))
        }
        _ => r#"{"versions": []}"#.into(),
    };
    fs::write(out, notes).expect("cannot write the change notes");
}
