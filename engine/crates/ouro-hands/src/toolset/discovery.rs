//! Search the executor a turn actually holds. A result names an existing tool; it never
//! grants access to one, copies its policy, or runs it on the caller's behalf.

use crate::SkillTools;
use ouro_core::{
    CancelToken, ContentBlock, ToolCall, ToolContext, ToolDescriptor, ToolExecutor, ToolOutcome,
    Trust, available_tool_name, offered_tools,
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::sync::Arc;

/// What a chat needs to answer a person and look things up. All built in, so no outside server can
/// take it away.
const FRONT: &[&str] = &[
    "send_message",
    "shell",
    "read_file",
    "look_up",
    "web_search",
    "peek_session",
    "hand_off",
    "first_look",
    "load_skill",
];
/// How a Friend's chat gets somebody a thing it can't open. Nothing makes the agent look for it: its
/// own searches come back empty, and it turns the person away. So it's loaded whatever the agent's
/// own list says, and for every guest, since their turns share one cached prefix. The call itself
/// refuses anyone below Friend.
const FOR_GUESTS: &str = "family_request";
// 8 matches: Ari 2026-12-26, keep the v1 search size in #3805; documented target, not a measured optimum.
const RESULTS: usize = 8;

#[derive(Deserialize)]
struct Query {
    #[serde(default)]
    need: String,
    #[serde(default)]
    names: Vec<String>,
}

pub struct Hidden {
    inner: Arc<dyn ToolExecutor>,
    front: BTreeSet<String>,
    skills: Option<Arc<SkillTools>>,
    connectors: Vec<Value>,
}

impl Hidden {
    pub fn new(inner: Arc<dyn ToolExecutor>, front: Option<&[String]>) -> Self {
        Self {
            inner,
            front: front.map_or_else(
                || FRONT.iter().map(|s| s.to_string()).collect(),
                |names| names.iter().cloned().collect(),
            ),
            skills: None,
            connectors: Vec::new(),
        }
    }

    pub fn with_skills(mut self, skills: Arc<SkillTools>) -> Self {
        self.skills = Some(skills);
        self
    }

    pub fn connector(&mut self, name: &str, description: &str, setup: Option<&str>) {
        let mut entry = json!({"kind":"connector", "name":name, "description":description, "configured":setup.is_none()});
        if let Some(setup) = setup {
            entry["setup"] = json!(setup);
        }
        self.connectors.push(entry);
    }

    fn defer(&self, tools: &mut [ToolDescriptor], trust: Trust) {
        let spawn = self.front.contains("hand_off") && !tools.iter().any(|d| d.name == "hand_off");
        for d in tools {
            d.defer_loading = !(d.name == "rest"
                || (spawn && d.name == "subagent_spawn")
                || (trust.is_guest() && d.name == FOR_GUESTS)
                || self.front.contains(&d.name));
        }
    }

    fn find(&self, input: &Value, search: &str, tools: &[ToolDescriptor]) -> ToolOutcome {
        let Ok(query) = serde_json::from_value::<Query>(input.clone()) else {
            return ToolOutcome::error(format!(
                "Call {search} with need (a few words) or names (a list of exact names)."
            ));
        };
        let need = query.need.trim();
        let wanted: Vec<_> = query
            .names
            .iter()
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .collect();
        if need.is_empty() && wanted.is_empty() {
            return ToolOutcome::error(format!(
                "Give {search} a job in need or exact names in names."
            ));
        }
        let terms = words(need);
        let rank = |name: &str, text: &str| {
            let local = server_and_tool(name).map(|(_, tool)| tool);
            let named = wanted.iter().position(|&s| s == name || Some(s) == local);
            if let Some(i) = named {
                return usize::MAX - i;
            }
            if name.eq_ignore_ascii_case(need) {
                return usize::MAX - wanted.len();
            }
            score(&terms, name, text)
        };
        let mut hits = Vec::new();
        let mut servers = BTreeSet::new();
        for d in tools {
            if let Some((server, _)) = mcp_name(d) {
                servers.insert(server);
            }
            if !d.defer_loading
                && mcp_name(d).is_none()
                && !wanted.contains(&d.name.as_str())
                && !d.name.eq_ignore_ascii_case(need)
            {
                continue;
            }
            let description = description(d);
            // A named desk is a destination. "Update work on task" does not ask
            // to write to desk-work; only its full server or tool name does.
            let weight = match mcp_name(d) {
                Some((server, local))
                    if server.starts_with("desk-")
                        && wanted.is_empty()
                        && !d.name.eq_ignore_ascii_case(need)
                        && !need
                            .split(|c: char| !c.is_alphanumeric() && c != '-')
                            .any(|word| word.eq_ignore_ascii_case(server)) =>
                {
                    score(&terms, &format!("mcp__desk__{local}"), description)
                }
                _ => rank(&d.name, description),
            };
            if weight > 0 {
                hits.push((
                    weight,
                    json!({"kind":"tool","name":d.name,"description":description}),
                    Some(d),
                ));
            }
        }
        for server in servers {
            let weight = rank(server, "MCP connector");
            if weight > 0 {
                hits.push((
                    weight,
                    json!({
                        "kind":"connector", "name":server, "configured":true,
                        "description":format!("MCP server. Its tools start with mcp__{server}__.")
                    }),
                    None,
                ));
            }
        }
        if let Some(skills) = &self.skills
            && let Some(load) = tools.iter().find(|t| t.name == "load_skill")
        {
            for skill in skills.registry().list() {
                let mut weight = rank(&skill.name, &skill.description);
                let mut section = None;
                let mut heading = None;
                let mut in_code = false;
                for line in skill.body.lines() {
                    if line.starts_with("```") || line.starts_with("~~~") {
                        in_code = !in_code;
                        continue;
                    }
                    if in_code || terms.is_empty() {
                        continue;
                    }
                    if let Some(title) = line
                        .strip_prefix('#')
                        .and_then(|s| s.trim_start_matches('#').strip_prefix(' '))
                    {
                        heading = Some(title);
                    }
                    let here = if line.starts_with('#') {
                        score(&terms, "", line)
                    } else {
                        words(line).intersection(&terms).count()
                    };
                    if here > weight {
                        weight = here;
                        section = heading;
                    }
                }
                if weight > 0 {
                    let entry = json!({"kind":"skill", "name":skill.name, "description":skill.description,
                        "section":section, "tool":"load_skill"});
                    hits.push((weight, entry, Some(load)));
                }
            }
        }
        for entry in &self.connectors {
            let weight = rank(
                entry["name"].as_str().unwrap_or_default(),
                entry["description"].as_str().unwrap_or_default(),
            );
            if weight > 0 {
                hits.push((weight, entry.clone(), None));
            }
        }
        hits.sort_by(|a, b| {
            let primary = |tool: Option<&ToolDescriptor>| {
                tool.and_then(mcp_name)
                    .is_some_and(|(server, _)| server == "desk")
            };
            b.0.cmp(&a.0)
                .then_with(|| primary(b.2).cmp(&primary(a.2)))
                .then_with(|| a.1["name"].as_str().cmp(&b.1["name"].as_str()))
        });
        let asked = |weight: usize| usize::MAX - weight < wanted.len();
        let missing: Vec<_> = (wanted.iter())
            .filter(|&&name| {
                !hits.iter().any(|(_, entry, _)| {
                    let hit = entry["name"].as_str().unwrap_or_default();
                    hit == name || server_and_tool(hit).is_some_and(|(_, tool)| tool == name)
                })
            })
            .collect();
        let mut matches = Vec::new();
        let mut references = Vec::new();
        let mut returned: Vec<(&str, &ToolDescriptor)> = Vec::new();
        let (mut last, mut more) = (0, 0);
        for (weight, entry, tool) in hits {
            if let Some(d) = tool {
                // Keep different contracts (and exact names) distinct, even for two
                // servers that both call their tool "search".
                if let Some((_, local)) = mcp_name(d) {
                    if !wanted.contains(&d.name.as_str())
                        && returned.iter().any(|(name, previous)| {
                            *name == local
                                && previous.input_schema == d.input_schema
                                && previous.effect == d.effect
                                && previous.confirm == d.confirm
                                && previous.family_requirement == d.family_requirement
                                && description(previous) == description(d)
                        })
                    {
                        continue;
                    }
                    returned.push((local, d));
                }
            }
            if matches.len() >= RESULTS && !asked(weight) {
                more += usize::from(weight == last);
                continue;
            }
            last = weight;
            if let Some(d) = tool.filter(|d| d.defer_loading)
                && !references.iter().any(|part| matches!(part, ContentBlock::ToolReference {tool_name} if tool_name == &d.name))
            {
                references.push(ContentBlock::ToolReference {
                    tool_name: d.name.clone(),
                });
            }
            matches.push(entry);
        }
        if matches.is_empty() {
            return ToolOutcome::error(format!(
                "Nothing matched. Try {search} with other words in need or copy exact names from its description."
            ));
        }
        let mut found = json!({"matches":matches});
        if !missing.is_empty() {
            found["not_found"] = json!(missing);
        }
        if more > 0 {
            found["more"] = format!("{more} fit as well as the last one; say more in need").into();
        }
        ToolOutcome::ok_with_media(found.to_string(), references)
    }
}

impl ToolExecutor for Hidden {
    fn descriptors(&self) -> Vec<ToolDescriptor> {
        let mut tools = self.inner.descriptors();
        let mut seen = HashSet::new();
        tools.retain(|d| seen.insert(d.name.clone()));
        let mut search = ToolDescriptor::new(
            available_tool_name("find_tools", &tools),
            "Your other tools. If one below fits the job, load it here and use it before you try shell, which can't see most of what these reach. Search here before you say you can't do something, too; it also knows connectors that aren't set up. Give names from the list, or need in a few words, then call what it finds.",
            json!({
                "type":"object",
                "properties":{
                    "need":{"type":"string"},
                    "names":{"type":"array","items":{"type":"string"}}
                },
                "additionalProperties":false
            }),
        );
        search.is_tool_search = true;
        tools.push(search);
        tools
    }

    fn describe_offered(&self, tools: &mut [ToolDescriptor], trust: Trust) {
        // A stranger's turn has no search, so none of its tools waits to be found.
        if let Some((find, catalog)) = tools.split_last_mut().filter(|(d, _)| d.is_tool_search) {
            self.defer(catalog, trust);
            if self.skills.is_some() && catalog.iter().any(|t| t.name == "load_skill") {
                find.description
                    .push_str(" For skills, call load_skill by name.");
            }
            find.description.push_str(&list(catalog));
        }
    }

    fn execute(&self, call: &ToolCall, ctx: &ToolContext) -> ToolOutcome {
        self.execute_cancellable(call, ctx, &CancelToken::new())
    }

    fn why_missing(&self, tool: &str) -> Option<String> {
        self.inner.why_missing(tool)
    }

    fn execute_cancellable(
        &self,
        call: &ToolCall,
        ctx: &ToolContext,
        cancel: &CancelToken,
    ) -> ToolOutcome {
        if call.name.starts_with("find_tools") {
            let tools = offered_tools(self, ctx.trust);
            if let Some((search, catalog)) = tools.split_last()
                && call.name == search.name
            {
                return self.find(&call.input, &search.name, catalog);
            }
        }
        self.inner.execute_cancellable(call, ctx, cancel)
    }
}

// 50 tools: Slugger 2027-01-01, from a trial on made-up jobs; fairly sure. With words for servers of
// 30 or more, as many jobs came out right as with every name. But a 39-tool server's line was only
// about 30 tokens shorter, and its jobs took 3.3 steps instead of 2.8.
const BIG_SERVER: usize = 50;

/// What `names` are about: the words in them, the most used first, without the verbs most tools
/// share.
fn about(names: &BTreeSet<&str>) -> String {
    const COMMON: &str = "add and clear create delete export find for fork from get import invite \
        join leave list make merge off organize plan poll print regenerate remove rename revoke \
        save search set start the turn update upload";
    let common = Vec::from_iter(COMMON.split(' '));
    let mut uses: BTreeMap<&str, usize> = BTreeMap::new();
    for word in names
        .iter()
        .flat_map(|n| n.split(|c: char| !c.is_alphanumeric()))
    {
        if says_something(word) && !common.contains(&word) {
            *uses.entry(word).or_default() += 1;
        }
    }
    let mut words = Vec::from_iter(uses);
    words.sort_by_key(|&(_, n)| std::cmp::Reverse(n));
    Vec::from_iter(words.into_iter().map(|(word, _)| word)).join(" ")
}

/// The tools that aren't loaded, a line for each server: their names, or what they're about when it
/// has [`BIG_SERVER`] or more. Servers with the same tools share a line.
fn list(tools: &[ToolDescriptor]) -> String {
    let mut servers: BTreeMap<_, BTreeSet<_>> = BTreeMap::new();
    for tool in tools.iter().filter(|t| t.defer_loading) {
        let (server, name) = server_and_tool(&tool.name).unwrap_or(("", &tool.name));
        servers.entry(server).or_default().insert(name);
    }
    let mut out = String::new();
    if let Some(own) = servers.remove("") {
        out = format!("\nbuilt in: {}", Vec::from_iter(own).join(" "));
    }
    let mut lines: Vec<(Vec<&str>, BTreeSet<&str>)> = Vec::new();
    for (server, names) in servers {
        match lines.iter_mut().find(|(_, same)| *same == names) {
            Some((servers, _)) => servers.push(server),
            None => lines.push((vec![server], names)),
        }
    }
    if !lines.is_empty() {
        out.push_str("\nFrom MCP servers, each called mcp__<server>__<tool>:");
    }
    for (servers, names) in lines {
        out.push_str(&format!("\n{}", servers.join(", ")));
        out.push_str(&match names.len() {
            BIG_SERVER.. => format!(
                " ({} tools, names not shown; say what you need): about {}",
                names.len(),
                about(&names)
            ),
            _ => format!(": {}", Vec::from_iter(names).join(" ")),
        });
    }
    out
}

fn server_and_tool(name: &str) -> Option<(&str, &str)> {
    name.strip_prefix("mcp__")?.split_once("__")
}

fn mcp_name(tool: &ToolDescriptor) -> Option<(&str, &str)> {
    if let Some((server, local)) = &tool.mcp_origin {
        return Some((server, local));
    }
    server_and_tool(&tool.name)
}

fn description(tool: &ToolDescriptor) -> &str {
    // MCP's transport advice would make every tool match a request for the shell.
    tool.description
        .split_once(" Runs through the configured `")
        .map_or(tool.description.as_str(), |(job, _)| job)
}

/// Words of two letters that say nothing about a tool, ends of `you'll` among them. `tv` does.
const SMALL: &str =
    "am an as at be by do go he id if in is it ll me my no of on or re so to up us ve we";

fn says_something(word: &str) -> bool {
    let two = word.len() == 2 && word.chars().all(char::is_alphabetic);
    word.len() > 2 || (two && !SMALL.split(' ').any(|small| small == word))
}

// As in the v1 catalog, match plurals and common verb forms, without counting
// repeated words or giving a long description more votes.
fn words(text: &str) -> HashSet<String> {
    const STOP: &[&str] = &[
        "the", "and", "for", "with", "that", "this", "from", "into", "again", "please", "need",
        "use", "can", "you", "tool", "tools", "pick", "when", "what", "want", "how", "are", "its",
        "your", "his", "her", "they", "their", "out", "about",
    ];
    text.to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|s| says_something(s) && !STOP.contains(s))
        .map(|s| {
            match s.len() {
                6.. if s.ends_with("ing") => &s[..s.len() - 3],
                5.. if s.ends_with("ed") => &s[..s.len() - 2],
                4.. if s.ends_with('s') && !s.ends_with("ss") => &s[..s.len() - 1],
                _ => s,
            }
            .to_owned()
        })
        .collect()
}

fn score(terms: &HashSet<String>, name: &str, text: &str) -> usize {
    let names = words(name);
    let description = words(text);
    let summary = words(text.split_once(". ").map_or(text, |(first, _)| first));
    let mut covered: usize = 0;
    let mut score = 0;
    for term in terms {
        let in_name = names.contains(term);
        let in_text = description.contains(term);
        if in_name || in_text {
            covered += 1;
            score += 5 * usize::from(in_name)
                + usize::from(in_text)
                + 2 * usize::from(summary.contains(term));
        }
    }
    score + 3 * covered.saturating_sub(1)
}
