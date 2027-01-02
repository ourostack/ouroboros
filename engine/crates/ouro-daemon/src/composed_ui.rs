//! Ouro Composed UI JSON tree builder and validator for native Apple (`ouro-ui-apple`) &
//! Windows (`ouro-ui-windows`) companion apps and MCP App Views (`ui://ouro/*`).
//!
//! Strictly follows `ourostack/ouro-ui-core/src/composed.mts` (`COMPOSED_VERSION = "1"`):
//! every node is `{ id, component, props, children }`, components come from Ouro HX's catalog
//! plus `ActionButton`, and every `ActionButton` derives `label`, `consent`, `press`, and
//! `confirm` from the declared catalog actions.

use serde_json::{Value, json};

pub const COMPOSED_VERSION: &str = "1";
pub const COMPANION_CATALOG_ID: &str = "ouroboros.companion/1";

const HX_COMPONENTS: &[&str] = &[
    "Card",
    "Stack",
    "Heading",
    "Text",
    "Image",
    "Badge",
    "List",
    "DescriptionList",
    "Separator",
    "Alert",
    "TextField",
    "Checkbox",
    "Select",
    "ActionButton",
];

const UNSAFE_POINTER_SEGMENTS: &[&str] = &["__proto__", "constructor", "prototype"];

pub fn is_safe_data_pointer(pointer: &str) -> bool {
    pointer.starts_with('/')
        && !pointer
            .trim_start_matches('/')
            .split('/')
            .any(|seg| UNSAFE_POINTER_SEGMENTS.contains(&seg))
}

/// Declares the companion catalog matching `ourostack/ouro-ui-core/src/composed.mts`'s `Catalog`.
pub fn companion_catalog() -> Value {
    json!({
        "catalogId": COMPANION_CATALOG_ID,
        "components": {
            "Card": { "description": "A raised surface grouping one thing's content." },
            "Stack": { "description": "Lays children out in a column or row with HX spacing." },
            "Heading": { "description": "A title (level 1, 2, or 3)." },
            "Text": { "description": "A paragraph of plain text." },
            "Badge": { "description": "A short label for a status or category." },
            "List": { "description": "A list of short plain-text items." },
            "DescriptionList": { "description": "Pairs of a term and its detail." },
            "Separator": { "description": "A hairline between groups of content." },
            "Alert": { "description": "A message the person should notice." },
            "TextField": { "description": "A text field bound to a JSON pointer in the data model." },
            "Checkbox": { "description": "A yes-or-no choice bound to a JSON pointer." },
            "Select": { "description": "One choice from a short list." },
            "ActionButton": { "description": "A button for one of the declared companion actions." }
        },
        "actions": {
            "get_status": {
                "consent": "read",
                "press": "run",
                "label": "Check Ouro status",
                "description": "See whether Ouro is running and what needs attention.",
                "input": {}
            },
            "inspect_obligations": {
                "consent": "read",
                "press": "run",
                "label": "View obligations",
                "description": "See promises kept by older versions of Ouro.",
                "input": {}
            },
            "set_sense_paused": {
                "consent": "write",
                "press": "run",
                "label": "Change sense activity",
                "description": "Pause or resume the selected sense without calling a model.",
                "input": {
                    "senseId": { "label": "Sense", "kind": "string", "optional": false },
                    "paused": { "label": "Paused", "kind": "boolean", "optional": false }
                }
            },
            "send_message": {
                "consent": "consequential",
                "press": "confirm",
                "label": "Send message",
                "description": "Send this message to the selected conversation.",
                "confirm": "Send this message to the conversation?",
                "input": {
                    "conversationId": { "label": "Conversation", "kind": "string", "optional": false },
                    "text": { "label": "Message", "kind": "string", "optional": false }
                }
            },
            "decide_checkpoint": {
                "consent": "consequential",
                "press": "confirm",
                "label": "Decide checkpoint",
                "description": "Approve or deny a checkpoint after checking its digest.",
                "confirm": "Apply this decision to the checkpoint with the reviewed digest?",
                "input": {
                    "approvalId": { "label": "Checkpoint", "kind": "string", "optional": false },
                    "decision": { "label": "Decision", "kind": "enum", "values": ["approve", "deny"], "optional": false },
                    "digest": { "label": "Reviewed digest", "kind": "string", "optional": false }
                }
            },
            "migrate_bundle": {
                "consent": "person-only",
                "press": "handoff",
                "label": "Migrate bundle",
                "description": "Move this agent bundle to the selected destination.",
                "personOnly": {
                    "how": "Open the Ouro companion and choose Migrate bundle.",
                    "refusal": {
                        "code": "person-only",
                        "means": "Only the person can start this action.",
                        "fix": "Open the Ouro companion and choose Migrate bundle."
                    }
                },
                "input": {
                    "destination": { "label": "Destination", "kind": "string", "optional": false }
                }
            }
        }
    })
}

fn node(id: &str, component: &str, props: Value, children: Vec<Value>) -> Value {
    json!({
        "id": id,
        "component": component,
        "props": props,
        "children": children,
    })
}

fn action_button(id: &str, action: &str, input: Value, emphasis: &str, catalog: &Value) -> Value {
    let spec = &catalog["actions"][action];
    let consent = spec["consent"].as_str().unwrap_or("write");
    let press = spec["press"].as_str().unwrap_or("run");
    let label = spec["label"].as_str().unwrap_or(action);
    let mut props = json!({
        "action": action,
        "label": label,
        "consent": consent,
        "press": press,
        "input": input,
        "emphasis": emphasis,
    });
    if press == "confirm" {
        let mut fields = Vec::new();
        if let (Some(spec_in), Some(prepared)) = (spec["input"].as_object(), input.as_object()) {
            for (k, meta) in spec_in {
                if let Some(val) = prepared.get(k) {
                    let field_label = meta["label"].as_str().unwrap_or(k);
                    let rendered = match val {
                        Value::String(s) => s.clone(),
                        other => other.to_string(),
                    };
                    fields.push(json!({"label": field_label, "value": rendered}));
                }
            }
        }
        props["confirm"] = json!({
            "title": label,
            "description": spec["confirm"].as_str().or_else(|| spec["description"].as_str()).unwrap_or(label),
            "fields": fields,
        });
    }
    node(id, "ActionButton", props, vec![])
}

/// Snapshot of live daemon data rendered into Ouro Composed UI views.
pub struct ViewSnapshot {
    pub agent: String,
    pub status: Value,
    pub conversations: Value,
    pub obligations: Value,
    pub senses: Value,
    pub approvals: Value,
    pub doctor: Value,
}

/// Canonical view names served by `GET /v1/composed-ui/:view`.
pub const CANONICAL_VIEWS: &[&str] = &[
    "status",
    "conversations",
    "obligations",
    "senses",
    "approvals",
    "doctor",
];

pub fn build_view(view: &str, snap: &ViewSnapshot) -> std::result::Result<Value, String> {
    let catalog = companion_catalog();
    let (canonical, (tree, data, text)) = match view {
        "overview" | "status" => ("status", build_status_view(snap, &catalog)),
        "conversations" => ("conversations", build_conversations_view(snap, &catalog)),
        "obligations" => ("obligations", build_obligations_view(snap)),
        "senses" => ("senses", build_senses_view(snap, &catalog)),
        "approvals" => ("approvals", build_approvals_view(snap, &catalog)),
        "doctor" => ("doctor", build_doctor_view(snap, &catalog)),
        other => {
            return Err(format!(
                "unknown view `{other}`; valid views are {}",
                CANONICAL_VIEWS.join(", ")
            ));
        }
    };
    Ok(json!({
        "view": canonical,
        "resourceUri": format!("ui://ouro/{canonical}"),
        "structuredContent": {
            "ouro": {
                "version": COMPOSED_VERSION,
                "catalogId": COMPANION_CATALOG_ID,
                "tree": tree,
                "data": data,
            }
        },
        "catalog": catalog,
        "text": text,
    }))
}

fn build_status_view(snap: &ViewSnapshot, catalog: &Value) -> (Value, Value, String) {
    if snap.status["status"] == "partial" {
        let text = snap.status["message"]
            .as_str()
            .unwrap_or("Status was partly read.");
        let tree = node(
            "root",
            "Card",
            json!({}),
            vec![
                node(
                    "title",
                    "Heading",
                    json!({"text": format!("{} status", snap.agent), "level": 1}),
                    vec![],
                ),
                node(
                    "read-state",
                    "Badge",
                    json!({"text": "Partly read", "tone": "warning"}),
                    vec![],
                ),
                node("message", "Text", json!({"text": text}), vec![]),
                action_button(
                    "refresh-status",
                    "get_status",
                    json!({}),
                    "secondary",
                    catalog,
                ),
            ],
        );
        return (tree, snap.status.clone(), text.to_string());
    }
    let ready = snap.status["ready"].as_bool().unwrap_or(false);
    let paused = snap.senses["paused"].as_bool().unwrap_or(false);
    let pending_approvals = snap.approvals["approvals"].as_array().map_or(0, Vec::len);
    let obligations_total = snap.obligations["total"].as_u64().unwrap_or(0);
    let conv_count = snap.conversations["conversations"]
        .as_array()
        .map_or(0, Vec::len);
    let facts = vec![
        json!({"term": "Agent", "detail": snap.agent}),
        json!({"term": "Engine", "detail": snap.status["engine"]["name"].as_str().unwrap_or("ouroboros-v2")}),
        json!({"term": "Conversations", "detail": conv_count.to_string()}),
        json!({"term": "Obligations", "detail": obligations_total.to_string()}),
        json!({"term": "Pending approvals", "detail": pending_approvals.to_string()}),
    ];
    let badges = vec![
        node(
            "ready-badge",
            "Badge",
            json!({
                "text": if ready { "Ready" } else { "Needs attention" },
                "tone": if ready { "success" } else { "warning" },
            }),
            vec![],
        ),
        node(
            "pause-badge",
            "Badge",
            json!({
                "text": if paused { "Paused" } else { "Active" },
                "tone": if paused { "warning" } else { "info" },
            }),
            vec![],
        ),
    ];
    let tree = node(
        "root",
        "Card",
        json!({}),
        vec![
            node(
                "header",
                "Stack",
                json!({"direction": "horizontal", "gap": "small"}),
                vec![
                    node(
                        "title",
                        "Heading",
                        json!({"text": format!("{} status", snap.agent), "level": 1}),
                        vec![],
                    ),
                    node(
                        "badges",
                        "Stack",
                        json!({"direction": "horizontal", "gap": "small"}),
                        badges,
                    ),
                ],
            ),
            node("facts", "DescriptionList", json!({"items": facts}), vec![]),
            node("sep", "Separator", json!({}), vec![]),
            node(
                "actions",
                "Stack",
                json!({"direction": "horizontal", "gap": "small"}),
                vec![
                    action_button(
                        "toggle-pause",
                        "set_sense_paused",
                        json!({"senseId": "*", "paused": !paused}),
                        "primary",
                        catalog,
                    ),
                    action_button(
                        "refresh-status",
                        "get_status",
                        json!({}),
                        "secondary",
                        catalog,
                    ),
                ],
            ),
        ],
    );
    let text = format!(
        "Agent {}: {} (paused: {}, conversations: {}, obligations: {}, pending approvals: {})",
        snap.agent,
        if ready { "ready" } else { "not ready" },
        paused,
        conv_count,
        obligations_total,
        pending_approvals
    );
    (tree, snap.status.clone(), text)
}

fn build_conversations_view(snap: &ViewSnapshot, catalog: &Value) -> (Value, Value, String) {
    let convs = snap.conversations["conversations"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    let items: Vec<String> = convs
        .iter()
        .map(|c| {
            format!(
                "{} ({} messages)",
                c["id"].as_str().unwrap_or("?"),
                c["message_count"].as_u64().unwrap_or(0)
            )
        })
        .collect();
    let list_node = if items.is_empty() {
        node(
            "empty",
            "Text",
            json!({"text": "No conversations recorded yet.", "tone": "muted"}),
            vec![],
        )
    } else {
        node(
            "conv-list",
            "List",
            json!({"items": items, "ordered": false}),
            vec![],
        )
    };
    let tree = node(
        "root",
        "Card",
        json!({}),
        vec![
            node(
                "title",
                "Heading",
                json!({"text": "Conversations", "level": 1}),
                vec![],
            ),
            list_node,
            node("sep", "Separator", json!({}), vec![]),
            node(
                "compose-input",
                "TextField",
                json!({
                    "label": "Message",
                    "value": "/message",
                    "hint": "Send a message to the default conversation",
                    "type": "text",
                    "multiline": false,
                }),
                vec![],
            ),
            action_button(
                "send-btn",
                "send_message",
                json!({"conversationId": "companion", "text": {"@path": "/message"}}),
                "primary",
                catalog,
            ),
        ],
    );
    let data = json!({
        "conversations": convs,
        "message": "",
    });
    let text = format!("{} conversation(s)", items.len());
    (tree, data, text)
}

fn build_obligations_view(snap: &ViewSnapshot) -> (Value, Value, String) {
    let outward = snap.obligations["outward"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    let inner = snap.obligations["inner"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    let render_list = |id: &str, items: &[Value]| {
        if items.is_empty() {
            node(
                id,
                "Text",
                json!({"text": "None open.", "tone": "muted"}),
                vec![],
            )
        } else {
            let lines: Vec<String> = items
                .iter()
                .map(|r| {
                    let rid = r["id"].as_str().unwrap_or("?");
                    let title = r["body"]["title"]
                        .as_str()
                        .or_else(|| r["body"]["summary"].as_str())
                        .unwrap_or(rid);
                    let status = r["body"]["status"].as_str().unwrap_or("open");
                    format!("{rid} [{status}] {title}")
                })
                .collect();
            node(
                id,
                "List",
                json!({"items": lines, "ordered": false}),
                vec![],
            )
        }
    };
    let tree = node(
        "root",
        "Card",
        json!({}),
        vec![
            node(
                "title",
                "Heading",
                json!({"text": "Obligations", "level": 1}),
                vec![],
            ),
            node(
                "outward-heading",
                "Heading",
                json!({"text": "Outward", "level": 2}),
                vec![],
            ),
            render_list("outward-list", &outward),
            node("sep", "Separator", json!({}), vec![]),
            node(
                "inner-heading",
                "Heading",
                json!({"text": "Inner", "level": 2}),
                vec![],
            ),
            render_list("inner-list", &inner),
        ],
    );
    let text = format!(
        "{} outward and {} inner obligation(s)",
        outward.len(),
        inner.len()
    );
    (tree, snap.obligations.clone(), text)
}

fn build_senses_view(snap: &ViewSnapshot, catalog: &Value) -> (Value, Value, String) {
    let paused = snap.senses["paused"].as_bool().unwrap_or(false);
    let senses = snap.senses["senses"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    let rows: Vec<Value> = senses
        .iter()
        .map(|s| {
            let id = s["id"].as_str().unwrap_or("?");
            let connected = s["connected"].as_bool().unwrap_or(false);
            let enabled = s["enabled"].as_bool().unwrap_or(false);
            let state = if connected {
                "connected"
            } else if enabled {
                "configured"
            } else {
                "disabled"
            };
            json!({"term": id, "detail": state})
        })
        .collect();
    let body = if rows.is_empty() {
        node(
            "none",
            "Text",
            json!({"text": "No senses configured.", "tone": "muted"}),
            vec![],
        )
    } else {
        node(
            "sense-rows",
            "DescriptionList",
            json!({"items": rows}),
            vec![],
        )
    };
    let tree = node(
        "root",
        "Card",
        json!({}),
        vec![
            node(
                "title",
                "Heading",
                json!({"text": "Senses", "level": 1}),
                vec![],
            ),
            node(
                "pause-state",
                "Badge",
                json!({
                    "text": if paused { "Notices paused" } else { "Notices active" },
                    "tone": if paused { "warning" } else { "success" },
                }),
                vec![],
            ),
            body,
            action_button(
                "toggle",
                "set_sense_paused",
                json!({"senseId": "*", "paused": !paused}),
                "primary",
                catalog,
            ),
        ],
    );
    let text = format!("{} sense(s); paused={paused}", senses.len());
    (tree, snap.senses.clone(), text)
}

fn build_approvals_view(snap: &ViewSnapshot, catalog: &Value) -> (Value, Value, String) {
    let approvals = snap.approvals["approvals"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    let mut children = vec![node(
        "title",
        "Heading",
        json!({"text": "Pending approvals", "level": 1}),
        vec![],
    )];
    if approvals.is_empty() {
        children.push(node(
            "empty",
            "Text",
            json!({"text": "No pending approvals.", "tone": "muted"}),
            vec![],
        ));
    } else {
        for (idx, a) in approvals.iter().enumerate() {
            let cp = a["checkpoint_id"].as_str().unwrap_or("?");
            let tool = a["tool"].as_str().unwrap_or("?");
            let session = a["session_id"].as_str().unwrap_or("?");
            let digest = a["digest"].as_str().unwrap_or("");
            let short_digest: String = digest.chars().take(12).collect();
            let facts = vec![
                json!({"term": "Tool", "detail": tool}),
                json!({"term": "Session", "detail": session}),
                json!({"term": "Digest", "detail": short_digest}),
            ];
            children.push(node(
                &format!("approval-{idx}"),
                "Stack",
                json!({"direction": "vertical", "gap": "small"}),
                vec![
                    node(
                        &format!("approval-facts-{idx}"),
                        "DescriptionList",
                        json!({"items": facts}),
                        vec![],
                    ),
                    node(
                        &format!("approval-buttons-{idx}"),
                        "Stack",
                        json!({"direction": "horizontal", "gap": "small"}),
                        vec![
                            action_button(
                                &format!("approve-{idx}"),
                                "decide_checkpoint",
                                json!({"approvalId": cp, "decision": "approve", "digest": digest}),
                                "primary",
                                catalog,
                            ),
                            action_button(
                                &format!("deny-{idx}"),
                                "decide_checkpoint",
                                json!({"approvalId": cp, "decision": "deny", "digest": digest}),
                                "secondary",
                                catalog,
                            ),
                        ],
                    ),
                ],
            ));
        }
    }
    let tree = node("root", "Card", json!({}), children);
    let text = format!("{} pending approval(s)", approvals.len());
    (tree, snap.approvals.clone(), text)
}

fn build_doctor_view(snap: &ViewSnapshot, catalog: &Value) -> (Value, Value, String) {
    let ok = snap.doctor["ok"].as_bool().unwrap_or(false);
    let diags = snap.doctor["diagnostics"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    let mut children = vec![
        node(
            "title",
            "Heading",
            json!({"text": "Doctor", "level": 1}),
            vec![],
        ),
        node(
            "summary-alert",
            "Alert",
            json!({
                "title": if ok { "All checks passed" } else { "Bundle has findings" },
                "text": format!("{} diagnostic(s)", diags.len()),
                "tone": if ok { "success" } else { "warning" },
            }),
            vec![],
        ),
    ];
    for (idx, d) in diags.iter().enumerate() {
        let code = d["code"].as_str().unwrap_or("finding");
        let msg = d["message"].as_str().unwrap_or("");
        let repair = d["repair"].as_str().unwrap_or("");
        let sev = d["severity"].as_str().unwrap_or("warning");
        let tone = match sev {
            "error" => "danger",
            "warning" => "warning",
            _ => "info",
        };
        children.push(node(
            &format!("diag-{idx}"),
            "Alert",
            json!({
                "title": format!("{code}: {msg}"),
                "text": repair,
                "tone": tone,
            }),
            vec![],
        ));
    }
    children.push(action_button(
        "refresh-doctor",
        "get_status",
        json!({}),
        "secondary",
        catalog,
    ));
    let tree = node("root", "Card", json!({}), children);
    let text = format!("doctor ok={ok}, {} diagnostic(s)", diags.len());
    (tree, snap.doctor.clone(), text)
}

/// Validates a Composed UI tree against `ouro-ui-core/src/composed.mts` rules (component catalog,
/// required props, pointer safety, and `ActionButton` consent/press/confirm invariants).
pub fn validate_composed_tree(tree: &Value, catalog: &Value) -> Vec<String> {
    let mut problems = Vec::new();
    validate_node(tree, catalog, "", &mut problems);
    problems
}

fn validate_node(node: &Value, catalog: &Value, path: &str, problems: &mut Vec<String>) {
    let at = if path.is_empty() { "/" } else { path };
    let Some(obj) = node.as_object() else {
        problems.push(format!("{at}: node must be an object"));
        return;
    };
    let id = obj.get("id").and_then(Value::as_str).unwrap_or("");
    if id.trim().is_empty() {
        problems.push(format!("{at}: id must be non-empty text"));
    }
    let comp = obj.get("component").and_then(Value::as_str).unwrap_or("");
    if !HX_COMPONENTS.contains(&comp) {
        problems.push(format!("{at}: unknown component `{comp}`"));
    }
    let Some(props) = obj.get("props").and_then(Value::as_object) else {
        problems.push(format!("{at}: props must be an object"));
        return;
    };
    match comp {
        "Heading" => {
            if props
                .get("text")
                .and_then(Value::as_str)
                .is_none_or(|s| s.is_empty())
            {
                problems.push(format!("{at}: Heading requires non-empty `text`"));
            }
            if let Some(lvl) = props.get("level").and_then(Value::as_u64)
                && !(1..=3).contains(&lvl)
            {
                problems.push(format!("{at}: Heading level must be 1..=3"));
            }
        }
        "Text" | "Badge" => {
            if props.get("text").and_then(Value::as_str).is_none() {
                problems.push(format!("{at}: {comp} requires `text`"));
            }
        }
        "Alert" => {
            if props.get("title").and_then(Value::as_str).is_none() {
                problems.push(format!("{at}: Alert requires `title`"));
            }
        }
        "TextField" | "Checkbox" | "Select" => {
            if let Some(ptr) = props.get("value").and_then(Value::as_str) {
                if !is_safe_data_pointer(ptr) {
                    problems.push(format!("{at}: unsafe or non-absolute data pointer `{ptr}`"));
                }
            } else {
                problems.push(format!("{at}: {comp} requires `value` JSON pointer"));
            }
        }
        "ActionButton" => {
            let action = props.get("action").and_then(Value::as_str).unwrap_or("");
            let spec = &catalog["actions"][action];
            if !spec.is_object() {
                problems.push(format!(
                    "{at}: ActionButton action `{action}` not in catalog"
                ));
            } else {
                let want_consent = spec["consent"].as_str().unwrap_or("");
                let want_press = spec["press"].as_str().unwrap_or("");
                if props.get("consent").and_then(Value::as_str) != Some(want_consent) {
                    problems.push(format!("{at}: ActionButton consent does not match catalog"));
                }
                if props.get("press").and_then(Value::as_str) != Some(want_press) {
                    problems.push(format!("{at}: ActionButton press does not match catalog"));
                }
                if want_press == "confirm" && !props.get("confirm").is_some_and(Value::is_object) {
                    problems.push(format!(
                        "{at}: consequential ActionButton must carry `confirm`"
                    ));
                }
            }
        }
        _ => {}
    }
    let Some(children) = obj.get("children").and_then(Value::as_array) else {
        problems.push(format!("{at}: children must be an array"));
        return;
    };
    for (idx, child) in children.iter().enumerate() {
        validate_node(child, catalog, &format!("{path}/children/{idx}"), problems);
    }
}
