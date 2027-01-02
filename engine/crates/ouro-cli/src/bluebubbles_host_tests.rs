//! The BlueBubbles job with a made-up app, home folder, shared folder and launchd. Nothing here
//! reads or starts anything of the real Mac's.

use super::unix::{Login, Mac, declared, plist};
use super::*;
use serde_json::json;
use std::cell::{Cell, RefCell};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};

/// A launchd that has the job or not.
struct Launchd {
    loaded: Cell<bool>,
    asked: RefCell<Vec<String>>,
}

impl Launchd {
    fn run(&self, program: &str, args: &[&str]) -> Result<String, String> {
        if program == "pgrep" {
            return if self.loaded.get() {
                Ok("1".into())
            } else {
                Err("none".into())
            };
        }
        assert_eq!(program, "launchctl");
        let (verb, target) = (args[0], args[1]);
        if verb == "print" {
            let job = target.ends_with("com.bluebubbles.server");
            return if !job || self.loaded.get() {
                Ok("state = running".into())
            } else {
                Err("no such job".into())
            };
        }
        self.asked.borrow_mut().push(args.join(" "));
        match verb {
            "bootstrap" if self.loaded.get() => return Err("already bootstrapped".into()),
            "bootstrap" => {
                assert!(Path::new(args[2]).is_file());
                self.loaded.set(true);
            }
            "bootout" => self.loaded.set(false),
            _ => {}
        }
        Ok(String::new())
    }

    fn verbs(&self) -> Vec<String> {
        let asked = self.asked.take();
        let verb = |line: &String| line.split(' ').next().unwrap().to_string();
        asked.iter().map(verb).collect()
    }
}

struct World {
    dir: tempfile::TempDir,
    launchd: Launchd,
    uid: u32,
}

impl World {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        for made in ["BlueBubbles.app", "home", "ada"] {
            std::fs::create_dir(dir.path().join(made)).unwrap();
        }
        std::fs::write(dir.path().join("ouro-v2"), "a program").unwrap();
        Self {
            uid: std::fs::metadata(dir.path()).unwrap().uid(),
            launchd: Launchd {
                loaded: Cell::new(false),
                asked: RefCell::default(),
            },
            dir,
        }
    }

    fn at(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    fn with<T>(&self, home: &str, now_ms: u64, test: impl FnOnce(&Mac) -> T) -> T {
        test(&Mac {
            home: self.at(home),
            uid: self.uid,
            app: self.at("BlueBubbles.app"),
            shared: self.at("Shared/Ouro"),
            program: self.at("ouro-v2"),
            now_ms,
            run: &|program, args| self.launchd.run(program, args),
            http: &|| {
                if self.launchd.loaded.get() {
                    Ok("answered with 200".into())
                } else {
                    Err("connection refused".into())
                }
            },
        })
    }
}

fn why<T>(done: Done<T>) -> (&'static str, String) {
    match done {
        Ok(_) => panic!("it worked"),
        Err(Problem(code, why, _)) => (code, why),
    }
}

#[test]
fn the_job_goes_in_once_is_mended_and_comes_out() {
    let world = World::new();
    world.with("home", 0, |mac| {
        let status = mac.act(STATUS).ok().unwrap();
        assert_eq!(status.data["state"]["plist"], "missing");
        assert!(
            status.text.contains("ouro-v2 bluebubbles host repair"),
            "{}",
            status.text
        );
        assert!(world.launchd.verbs().is_empty(), "status changes nothing");

        let installed = mac.act(INSTALL).ok().unwrap();
        assert_eq!(installed.data["changed"], true);
        assert_eq!(installed.data["state"]["service"], "loaded");
        assert!(!installed.text.contains("to fix it"), "{}", installed.text);
        assert_eq!(world.launchd.verbs(), ["disable", "enable", "bootstrap"]);
        let text = std::fs::read_to_string(mac.file()).unwrap();
        assert_eq!(text, plist(&mac.app));

        // BlueBubbles going on undisturbed is the point of asking first.
        assert_eq!(mac.act(INSTALL).ok().unwrap().data["changed"], false);
        assert!(world.launchd.verbs().is_empty());

        std::fs::write(mac.file(), "older").unwrap();
        assert_eq!(
            mac.act(STATUS).ok().unwrap().data["state"]["plist"],
            "drifted"
        );
        assert_eq!(mac.act(REPAIR).ok().unwrap().data["changed"], true);
        assert_eq!(
            world.launchd.verbs(),
            ["bootout", "disable", "enable", "bootstrap"]
        );

        assert_eq!(mac.act(REMOVE).ok().unwrap().data["changed"], true);
        assert!(!mac.file().exists());
        assert_eq!(world.launchd.verbs(), ["disable", "bootout"]);
        assert_eq!(mac.act(REMOVE).ok().unwrap().data["changed"], false);
    });
}

#[test]
fn without_the_app_nothing_is_put_in() {
    let world = World::new();
    std::fs::remove_dir(world.at("BlueBubbles.app")).unwrap();
    world.with("home", 0, |mac| {
        assert_eq!(why(mac.act(INSTALL)).0, "bluebubbles_missing");
        assert!(!mac.file().exists());
    });
    assert!(world.launchd.verbs().is_empty());
}

/// The file v1 wrote, which ouro-v2 has to take for the same job: the app would restart for
/// nothing if it didn't.
#[test]
fn the_job_is_v1s_word_for_word() {
    let v1 = include_str!("../../../../src/heart/daemon/bluebubbles-host.ts");
    let start = v1.find("return `<?xml").unwrap() + "return `".len();
    let end = start + v1[start..].find("</plist>`").unwrap() + "</plist>".len();
    let app = "/Applications/BlueBubbles.app";
    let theirs = v1[start..end]
        .replace(
            "${appExecutablePath}",
            &format!("{app}/Contents/MacOS/BlueBubbles"),
        )
        .replace("\\t", "\t");
    assert_eq!(plist(Path::new(app)), theirs);
}

fn ada(world: &World) -> Login {
    Login {
        name: "ada".into(),
        uid: world.uid,
        home: world.at("ada"),
    }
}

/// Asks for `action` in Ada's login at time 0; the request's id and file.
fn asked(world: &World, action: &str) -> (String, PathBuf) {
    world.with("home", 0, |mac| {
        let said = mac.ask(action, &ada(world)).ok().unwrap();
        let id = said.data["requestId"].as_str().unwrap().to_string();
        // What the person has to copy comes through the redactor whole.
        let shown = SecretRedactor::new().redact(&said.text);
        assert_eq!(shown, said.text);
        assert!(shown.contains(&id), "{shown}");
        (id, said.data["requestPath"].as_str().unwrap().into())
    })
}

#[test]
fn another_login_is_asked_does_it_and_is_read_back() {
    let world = World::new();
    if world.uid < 500 {
        // Only the system's logins are below 500 on a Mac, and a request never is for one.
        let (id, _) = asked(&world, INSTALL);
        world.with("home", 0, |mac| {
            assert_eq!(why(mac.collect(&id)).0, "request_unusable");
        });
        return;
    }
    let (id, request) = asked(&world, INSTALL);
    let helper = world.at("Shared/Ouro/ouro-bluebubbles-host");
    assert_eq!(std::fs::read(&helper).unwrap(), b"a program");
    let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o7777;
    assert_eq!(mode(&helper), 0o755);
    assert_eq!(
        mode(&world.at("Shared/Ouro/bluebubbles-host-receipts")),
        0o1777
    );
    world.with("home", 1_000, |mac| {
        assert_eq!(why(mac.collect(&id)).0, "request_not_done");
    });

    world.with("ada", 2_000, |mac| {
        let other = mac.carry_out(&request, "bob").unwrap_err();
        assert!(other.contains("you are bob"), "{other}");
        let copy = world.at("copy.json");
        std::fs::copy(&request, &copy).unwrap();
        assert!(
            mac.carry_out(&copy, "ada")
                .unwrap_err()
                .contains("isn't a request")
        );
        assert_eq!(mac.carry_out(&request, "ada").unwrap(), "install verified");
        assert_eq!(mac.state().plist, "current");
        // One request does one thing.
        assert!(mac.carry_out(&request, "ada").is_err());
    });
    world.with("home", 3_000, |mac| {
        assert!(!mac.file().exists(), "only Ada's login has the job");
        let said = mac.collect(&id).ok().unwrap();
        assert_eq!(said.data["receipt"]["result"], "verified");
        assert!(said.text.contains("1970-01-01T00:00:02Z"), "{}", said.text);
    });
}

#[test]
fn a_request_runs_out_and_a_made_up_answer_is_not_believed() {
    let world = World::new();
    if world.uid < 500 {
        return;
    }
    let (_, late) = asked(&world, INSTALL);
    world.with("ada", 301_000, |mac| {
        assert!(mac.carry_out(&late, "ada").unwrap_err().contains("run out"));
        assert!(!mac.file().exists());
    });
    let (id, _) = asked(&world, STATUS);
    let (other, done) = asked(&world, STATUS);
    world.with("ada", 2_000, |mac| {
        // The job isn't there, and the answer says so.
        assert!(mac.carry_out(&done, "ada").is_err());
    });
    let receipts = world.at("Shared/Ouro/bluebubbles-host-receipts");
    let answer = |id: &str| receipts.join(format!("{id}.json"));
    world.with("home", 3_000, |mac| {
        let said = mac.collect(&other).ok().unwrap();
        assert_eq!(said.data["receipt"]["result"], "failed");
        assert!(said.text.contains("its file is missing"), "{}", said.text);
        std::fs::copy(answer(&other), answer(&id)).unwrap();
        assert!(why(mac.collect(&id)).1.contains("doesn't belong"));
        std::fs::remove_file(answer(&id)).unwrap();
        std::os::unix::fs::symlink(answer(&other), answer(&id)).unwrap();
        assert!(why(mac.collect(&id)).1.contains("ordinary file"));
        for bad in ["", "501", "501-../../x", &format!("501-{}", "a".repeat(64))] {
            assert_eq!(why(mac.collect(bad)).0, "request_unusable", "{bad}");
        }
    });
}

#[test]
fn a_login_has_to_be_real_and_the_shared_folder_ones_own() {
    let world = World::new();
    world.with("home", 0, |mac| {
        let named = |name: &str| Login {
            name: name.into(),
            ..ada(&world)
        };
        assert_eq!(why(mac.ask(STATUS, &named("a; rm"))).0, "login_invalid");
        let elsewhere = Login {
            home: world.at("gone"),
            ..ada(&world)
        };
        assert_eq!(why(mac.ask(STATUS, &elsewhere)).0, "login_invalid");
        let wrong = Login {
            uid: world.uid + 1,
            ..ada(&world)
        };
        assert!(why(mac.ask(STATUS, &wrong)).1.contains("belongs to login"));
        std::fs::create_dir_all(world.at("Shared")).unwrap();
        std::os::unix::fs::symlink(world.at("ada"), world.at("Shared/Ouro")).unwrap();
        assert!(
            why(mac.ask(STATUS, &ada(&world)))
                .1
                .contains("ordinary folder")
        );
    });
    assert_eq!(std::fs::read_dir(world.at("ada")).unwrap().count(), 0);
}

#[test]
fn only_a_login_an_agent_names_may_get_the_app() {
    let world = World::new();
    let bundle = |name: &str, senses: Value| {
        let root = world.at(&format!("{name}.ouro"));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(
            root.join("agent.json"),
            json!({"senses": senses}).to_string(),
        )
        .unwrap();
        root
    };
    let off = bundle(
        "off",
        json!({"bluebubbles": {"enabled": false, "hostUsername": "ada"}}),
    );
    let v2 = bundle(
        "v2",
        json!({"imessage": {"enabled": true},
        "bluebubbles": {"enabled": false, "hostUsername": "ada"}}),
    );
    let v1 = bundle(
        "v1",
        json!({"bluebubbles": {"enabled": true, "hostUsername": "bob"}}),
    );
    let (code, said) = why(declared(&[off.clone(), v1.clone()], "ada"));
    assert_eq!(code, "not_imessage_host");
    assert!(said.contains("v1 says bob"), "{said}");
    assert!(why(declared(&[off], "ada")).1.contains("none names one"));
    assert!(declared(&[v1, v2], "ada").is_ok());
}
