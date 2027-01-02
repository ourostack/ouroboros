//! Live experiments on an agent's own tools: variants of a tool's name, description or input
//! schema, declared in the bundle, assigned per session and measured in the usage ledger.
//!
//! `<bundle>/experiments/<id>.json` names the tool and its variants; `control` is the tool as
//! it is:
//!
//! ```json
//! {"tool": "web_search", "variants": {"terse": {"description": "Search the web."}}}
//! ```
//!
//! Each session gets one arm, by a stable hash of the session and the experiment id. Every call
//! to the tool counts as an `experiment` surface named `<id>.<arm>`. Once every arm has
//! [`MIN_USES`] calls in the ledger, the experiment is decided: the variant whose first-try
//! success beats control's by [`MARGIN_POINTS`] or more wins, or control does, and every
//! session gets the winner from then on. Writing the winner into the tool for good is the
//! weekly AX review's job.

use crate::nerves::surface_usage::{
    LedgerSink, RETAIN_DAYS, Surface, SurfaceUsage, counter_word, usage_report,
};
use ouro_arc::ArcStore;
use ouro_core::telemetry::{Level, TelemetryEvent, TelemetrySink};
use ouro_core::{
    CancelToken, Clock, ToolCall, ToolContext, ToolDescriptor, ToolExecutor, ToolOutcome,
};
use serde_json::Value;
use std::path::Path;
use std::sync::Arc;

/// Calls every arm needs before an experiment is decided.
pub const MIN_USES: u64 = 50;
/// How many percentage points a variant's success must beat control's by to win.
pub const MARGIN_POINTS: u64 = 5;
pub const CONTROL: &str = "control";

/// One arm's changes to the tool; `None` keeps the tool's own.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Variant {
    pub label: String,
    pub name: Option<String>,
    pub description: Option<String>,
    pub input_schema: Option<Value>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Experiment {
    pub id: String,
    pub tool: String,
    /// Control first, then the declared variants in file order.
    pub arms: Vec<Variant>,
}

impl Experiment {
    /// The ledger surfaces of its arms.
    pub fn surfaces(&self) -> Vec<Surface> {
        self.arms
            .iter()
            .map(|arm| Surface {
                kind: "experiment".into(),
                name: format!("{}.{}", self.id, arm.label),
            })
            .collect()
    }

    /// The arm every session gets once the ledger decides it, if it has.
    pub fn decided(&self, usage: &[SurfaceUsage]) -> Option<usize> {
        let rates: Vec<u64> = self
            .surfaces()
            .iter()
            .map(|s| {
                let name = counter_word(&s.name);
                let u = usage
                    .iter()
                    .find(|u| u.kind == "experiment" && u.name == name)?;
                (u.calls >= MIN_USES).then(|| 100 * (u.calls - u.errors) / u.calls)
            })
            .collect::<Option<_>>()?;
        let (best, rate) = rates
            .iter()
            .enumerate()
            .skip(1)
            .max_by_key(|(i, r)| (**r, std::cmp::Reverse(*i)))?;
        Some(if *rate >= rates[0] + MARGIN_POINTS {
            best
        } else {
            0
        })
    }

    /// The arm `session` gets while the experiment is open.
    pub fn assigned(&self, session: &str) -> usize {
        (fnv1a(&format!("{}\0{session}", self.id)) % self.arms.len() as u64) as usize
    }
}

fn fnv1a(text: &str) -> u64 {
    text.bytes().fold(0xcbf2_9ce4_8422_2325, |h, b| {
        (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3)
    })
}

/// The bundle's experiments, and one line per file that could not be read as one.
pub fn load(bundle_root: &Path) -> (Vec<Experiment>, Vec<String>) {
    let mut experiments = Vec::new();
    let mut problems = Vec::new();
    let Ok(entries) = std::fs::read_dir(bundle_root.join("experiments")) else {
        return (experiments, problems);
    };
    let mut paths: Vec<_> = entries.flatten().map(|e| e.path()).collect();
    paths.sort();
    for path in paths {
        let Some(id) = path
            .file_name()
            .and_then(|n| n.to_str())
            .and_then(|n| n.strip_suffix(".json"))
        else {
            continue;
        };
        match parse(id, &std::fs::read_to_string(&path).unwrap_or_default()) {
            Ok(e) => experiments.push(e),
            Err(why) => problems.push(format!("experiments/{id}.json: {why}")),
        }
    }
    (experiments, problems)
}

fn parse(id: &str, text: &str) -> Result<Experiment, String> {
    let v: Value = serde_json::from_str(text).map_err(|e| e.to_string())?;
    let tool = v["tool"]
        .as_str()
        .filter(|t| !t.is_empty())
        .ok_or("`tool` must name the tool")?;
    let declared = v["variants"]
        .as_object()
        .filter(|m| !m.is_empty())
        .ok_or("`variants` must hold at least one variant")?;
    let mut arms = vec![Variant {
        label: CONTROL.into(),
        ..Variant::default()
    }];
    for (label, body) in declared {
        if label == CONTROL {
            return Err("`control` is the tool as it is; name the variant something else".into());
        }
        let text = |k: &str| body[k].as_str().map(str::to_string);
        let variant = Variant {
            label: label.clone(),
            name: text("name"),
            description: text("description"),
            input_schema: body.get("input_schema").cloned(),
        };
        if variant.name.is_none() && variant.description.is_none() && variant.input_schema.is_none()
        {
            return Err(format!(
                "variant `{label}` changes nothing; give it a name, description or input_schema"
            ));
        }
        arms.push(variant);
    }
    Ok(Experiment {
        id: id.into(),
        tool: tool.into(),
        arms,
    })
}

/// Each experiment's arm for one session: the decided one, else the session's own.
pub fn picks(
    experiments: Vec<Experiment>,
    session: &str,
    store: &ArcStore,
    now_ms: u64,
) -> Vec<(Experiment, usize)> {
    if experiments.is_empty() {
        return Vec::new();
    }
    let usage = usage_report(store, now_ms, RETAIN_DAYS, &[]).unwrap_or_default();
    experiments
        .into_iter()
        .map(|e| {
            let arm = e.decided(&usage).unwrap_or_else(|| e.assigned(session));
            (e, arm)
        })
        .collect()
}

/// A session's tools with its experiment arms applied: descriptors show each arm's changes, a
/// call under a variant's name reaches the real tool, and each call counts for its arm.
pub struct ExperimentTools {
    pub inner: Arc<dyn ToolExecutor>,
    pub picks: Vec<(Experiment, usize)>,
    pub sink: Arc<LedgerSink>,
    pub clock: Arc<dyn Clock>,
}

impl ExperimentTools {
    fn pick_for(&self, called: &str) -> Option<(&Experiment, &Variant)> {
        self.picks.iter().find_map(|(e, arm)| {
            let v = &e.arms[*arm];
            (v.name.as_deref().unwrap_or(&e.tool) == called).then_some((e, v))
        })
    }

    fn run(
        &self,
        call: &ToolCall,
        ctx: &ToolContext,
        go: impl Fn(&ToolCall) -> ToolOutcome,
    ) -> ToolOutcome {
        let Some((experiment, arm)) = self.pick_for(&call.name) else {
            return go(call);
        };
        let real = ToolCall {
            name: experiment.tool.clone(),
            ..call.clone()
        };
        let out = go(&real);
        self.sink.emit(
            TelemetryEvent::new("daemon", "surface_use", Level::Debug, self.clock.now_ms())
                .attr("kind", "experiment")
                .attr("surface", format!("{}.{}", experiment.id, arm.label))
                .attr("ok", !out.is_error)
                .attr("session_id", ctx.session_id.as_str()),
        );
        out
    }
}

impl ToolExecutor for ExperimentTools {
    fn descriptors(&self) -> Vec<ToolDescriptor> {
        let mut descriptors = self.inner.descriptors();
        for (experiment, arm) in &self.picks {
            let arm = &experiment.arms[*arm];
            if let Some(d) = descriptors.iter_mut().find(|d| d.name == experiment.tool) {
                if let Some(name) = &arm.name {
                    d.name.clone_from(name);
                }
                if let Some(description) = &arm.description {
                    d.description.clone_from(description);
                    d.at_family = None;
                }
                if let Some(schema) = &arm.input_schema {
                    d.input_schema.clone_from(schema);
                }
            }
        }
        descriptors
    }

    fn execute(&self, call: &ToolCall, ctx: &ToolContext) -> ToolOutcome {
        self.run(call, ctx, |c| self.inner.execute(c, ctx))
    }

    fn execute_cancellable(
        &self,
        call: &ToolCall,
        ctx: &ToolContext,
        cancel: &CancelToken,
    ) -> ToolOutcome {
        self.run(call, ctx, |c| {
            self.inner.execute_cancellable(c, ctx, cancel)
        })
    }

    fn why_missing(&self, tool: &str) -> Option<String> {
        self.inner.why_missing(tool)
    }
}
