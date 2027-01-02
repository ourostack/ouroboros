use ouro_arc::ArcStore;
use ouro_core::{
    SystemClock, ToolCall, ToolContext, ToolDescriptor, ToolExecutor, ToolOutcome, Trust,
    offered_tools,
};
use ouro_daemon::nerves::experiments::{
    CONTROL, Experiment, ExperimentTools, MIN_USES, Variant, load,
};
use ouro_daemon::nerves::surface_usage::{LedgerSink, Surface, UsageLedger, usage_report};
use ouro_daemon::{Daemon, SyntheticModel, TurnRequest};
use serde_json::json;
use std::path::Path;
use std::sync::Arc;

const T0: u64 = 1_797_724_800_000;

fn write(root: &Path, rel: &str, text: &str) {
    let path = root.join(rel);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

fn bundle(dir: &Path) -> std::path::PathBuf {
    let root = dir.join("trial.ouro");
    write(&root, ".gitignore", "state/\n");
    write(
        &root,
        "agent.json",
        r#"{"name":"trial","outward":{"provider":"synthetic","model":"synthetic-1"},"inner":{"provider":"synthetic","model":"synthetic-1"}}"#,
    );
    write(&root, "psyche/SOUL.md", "Try things and keep what works.");
    write(
        &root,
        "experiments/skills-name.json",
        r#"{"tool":"list_skills","variants":{"renamed":{"name":"skills_index","description":"Every skill you can load."}}}"#,
    );
    root
}

fn experiment(root: &Path) -> Experiment {
    let (mut found, problems) = load(root);
    assert!(problems.is_empty(), "{problems:?}");
    found.remove(0)
}

#[test]
fn a_bundle_declares_variants_beside_control_and_bad_files_say_why() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    let e = experiment(&root);
    assert_eq!(
        (e.id.as_str(), e.tool.as_str()),
        ("skills-name", "list_skills")
    );
    let labels: Vec<&str> = e.arms.iter().map(|a| a.label.as_str()).collect();
    assert_eq!(labels, [CONTROL, "renamed"]);

    write(
        &root,
        "experiments/empty.json",
        r#"{"tool":"shell","variants":{"same":{}}}"#,
    );
    write(&root, "experiments/broken.json", "{");
    let (found, problems) = load(&root);
    assert_eq!(found.len(), 1);
    assert_eq!(problems.len(), 2, "{problems:?}");
    assert!(
        problems.iter().any(|p| p.contains("changes nothing")),
        "{problems:?}"
    );
}

#[test]
fn sessions_keep_their_arm_and_spread_across_arms() {
    let dir = tempfile::tempdir().unwrap();
    let e = experiment(&bundle(dir.path()));
    let arms: Vec<usize> = (0..40).map(|i| e.assigned(&format!("s{i}"))).collect();
    assert_eq!(
        arms,
        (0..40)
            .map(|i| e.assigned(&format!("s{i}")))
            .collect::<Vec<_>>()
    );
    assert!(arms.contains(&0) && arms.contains(&1), "{arms:?}");
}

#[test]
fn the_ledger_decides_once_every_arm_has_enough_uses() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    let e = experiment(&root);
    let store = Arc::new(ArcStore::open_bundle(&root).unwrap());
    let ledger = UsageLedger::new(Arc::clone(&store));
    let arm = |label: &str| Surface {
        kind: "experiment".into(),
        name: format!("skills-name.{label}"),
    };
    let decided = || e.decided(&usage_report(&store, T0, 90, &[]).unwrap());
    // Control fails 1 call in 5, the variant 1 in 50.
    for i in 0..MIN_USES {
        ledger.record(T0, &arm(CONTROL), &format!("c{i}"), i % 5 != 0);
        ledger.record(T0, &arm("renamed"), &format!("r{i}"), i % 50 != 0);
        if i + 2 < MIN_USES {
            assert_eq!(decided(), None, "undecided at {i} uses");
        }
    }
    assert_eq!(decided(), Some(1));
}

#[test]
fn a_turn_sees_its_arm_and_a_renamed_call_reaches_the_real_tool() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    let e = experiment(&root);
    let session = (0..100)
        .map(|i| format!("trial-{i}"))
        .find(|s| e.assigned(s) == 1)
        .unwrap();
    let daemon = Daemon::open(&root).unwrap();
    daemon
        .run_turn(
            &TurnRequest::new(&session, "/tool skills_index {}"),
            &SyntheticModel,
        )
        .unwrap();
    let store = daemon.arc_store().unwrap();
    let report = usage_report(&store, daemon.clock().now_ms(), 1, &[]).unwrap();
    let used = |kind: &str, name: &str| {
        report
            .iter()
            .find(|u| u.kind == kind && u.name == name)
            .map(|u| (u.calls, u.errors))
    };
    assert_eq!(
        used("experiment", "skills-name.renamed"),
        Some((1, 0)),
        "{report:?}"
    );
    assert_eq!(used("tool", "skills_index"), Some((1, 0)), "{report:?}");
}

/// A tool can have words of its own for Family turns, and the arm's count there too.
#[test]
fn an_arms_description_reaches_a_family_turn() {
    struct Reads;
    impl ToolExecutor for Reads {
        fn descriptors(&self) -> Vec<ToolDescriptor> {
            let all = "Read a file. Guests read less.";
            vec![ToolDescriptor::new("read", all, json!({})).told_at_family("Read a file.")]
        }

        fn execute(&self, _: &ToolCall, _: &ToolContext) -> ToolOutcome {
            unreachable!()
        }
    }
    let arm = |label: &str, description: Option<&str>| Variant {
        label: label.into(),
        description: description.map(Into::into),
        ..Variant::default()
    };
    let experiment = Experiment {
        id: "reading".into(),
        tool: "read".into(),
        arms: vec![arm(CONTROL, None), arm("terse", Some("Read."))],
    };
    for (picked, told) in [(0, "Read a file."), (1, "Read.")] {
        let tools = ExperimentTools {
            inner: Arc::new(Reads),
            picks: vec![(experiment.clone(), picked)],
            sink: Arc::new(LedgerSink::default()),
            clock: Arc::new(SystemClock),
        };
        assert_eq!(offered_tools(&tools, Trust::Family)[0].description, told);
    }
}
