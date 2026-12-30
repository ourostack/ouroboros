//! Temporary: run by .github/workflows/probe-5346.yml around real changes of the machine's clock.
use ouro_arc::{ArcStore, JobStatus};
use ouro_core::exec::*;
use ouro_hands::*;
use ouro_sandbox::{NetworkScope, Sandbox, SandboxSpec};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

fn wait_for(mut done: impl FnMut() -> bool) -> bool {
    (0..400).any(|_| {
        std::thread::sleep(Duration::from_millis(50));
        done()
    })
}

#[test]
#[ignore = "run in steps"]
fn clock_probe() {
    let dir = PathBuf::from(std::env::var("PROBE_DIR").unwrap());
    let phase = std::env::var("PROBE_PHASE").unwrap();
    std::fs::create_dir_all(&dir).unwrap();
    let store = Arc::new(ArcStore::open(&dir.join("state/ouro.db")).unwrap());
    let jobs = JobManager::new(store, Arc::new(Sandbox::detect()), dir.join("jobs"));
    let id = |name: &str| std::fs::read_to_string(dir.join(name)).unwrap();
    let boot = |name: &str| dir.join("jobs").join(id(name)).join("boot");
    let restarted = |name: &str| {
        let job = jobs.status(&id(name)).unwrap();
        assert_eq!(
            (job.status, job.exit_code),
            (JobStatus::Exited, Some(143)),
            "{name}"
        );
        jobs.ended_by_restart(&job)
    };
    println!(
        "{phase}: booted at {:?}, now {:?}",
        ouro_sandbox::booted_at(),
        std::time::SystemTime::now()
    );
    match phase.as_str() {
        "start" => {
            let work: &Path = &dir;
            let spec = SandboxSpec::locked_down("workspace")
                .network(NetworkScope::Deny)
                .reads(work)
                .writes(work);
            let ctx = ToolContext {
                bundle_id: "b".into(),
                session_id: "s".into(),
                trust: Trust::Own,
                approved: false,
                subagent_depth: 0,
                action_key: None,
            };
            let long = "until [ -e end ]; do sleep 0.2; done; kill -TERM $$";
            for (name, command) in [("quick", "kill -TERM $$"), ("long", long), ("older", long)] {
                std::fs::write(
                    dir.join(name),
                    jobs.start(&spec, command, work, &ctx).unwrap(),
                )
                .unwrap();
            }
            std::fs::remove_file(boot("older")).unwrap();
            assert!(wait_for(
                || jobs.status(&id("quick")).unwrap().status == JobStatus::Exited
            ));
        }
        "look" => {
            assert_eq!(jobs.reconcile().unwrap(), Vec::<String>::new());
            for name in ["long", "older"] {
                assert_eq!(
                    jobs.status(&id(name)).unwrap().status,
                    JobStatus::Running,
                    "{name}"
                );
                assert!(boot(name).exists(), "{name}");
            }
            assert!(!restarted("quick"));
        }
        "end" => {
            std::fs::write(dir.join("end"), "").unwrap();
            for name in ["long", "older"] {
                assert!(wait_for(
                    || jobs.status(&id(name)).unwrap().status == JobStatus::Exited
                ));
            }
        }
        "judge" => {
            for name in ["quick", "long", "older"] {
                assert!(!restarted(name), "{name}");
                // Without the boot, the times alone call it a restart: the fault this fixes.
                std::fs::remove_file(boot(name)).unwrap();
                assert!(restarted(name), "{name} by its times");
            }
        }
        other => panic!("{other}"),
    }
}
