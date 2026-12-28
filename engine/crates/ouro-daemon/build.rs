//! Puts the change notes a release job collected (`tools/release_changes.py`) in the daemon, which
//! tells its agent of them after an update. Any other build has none.

use std::{env, error::Error, fs, path::Path};

fn main() -> Result<(), Box<dyn Error>> {
    println!("cargo:rerun-if-env-changed=OURO_V2_CHANGES");
    let notes = match env::var("OURO_V2_CHANGES") {
        Ok(path) if !path.is_empty() => {
            println!("cargo:rerun-if-changed={path}");
            fs::read_to_string(&path).map_err(|e| format!("cannot read {path}: {e}"))?
        }
        _ => r#"{"versions": []}"#.into(),
    };
    fs::write(Path::new(&env::var("OUT_DIR")?).join("changes.json"), notes)?;
    Ok(())
}
