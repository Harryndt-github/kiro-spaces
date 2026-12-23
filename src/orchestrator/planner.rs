//! Task planning: split a request into subtasks and assign each to an agent.
//!
//! Primary planner: Sentie 1.0 3B with JSON-schema constrained decoding (the
//! `agent` field is an enum of registered agent ids, so the small model cannot
//! invent agents). Fallback: a deterministic capability-keyword router, used
//! when the model is unavailable or returns an unusable plan.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::sentie::SentieRuntime;
use crate::agents::AgentInfo;

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Subtask {
    pub id: String,
    pub title: String,
    pub instruction: String,
    pub agent: String,
    #[serde(default)]
    pub depends_on: Vec<String>,
    /// Another agent that reviews this step's output; the author revises
    /// until the reviewer approves (or `max_rounds` is reached).
    #[serde(default, skip_serializing_if = "Option::is_none", deserialize_with = "empty_as_none")]
    pub review_by: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_rounds: Option<u32>,
}

fn empty_as_none<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<String>, D::Error> {
    let v: Option<String> = Option::deserialize(d)?;
    Ok(v.map(|s| s.trim().to_string()).filter(|s| !s.is_empty()))
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Plan {
    pub task: String,
    /// `sentie` or `heuristic`
    pub planner: String,
    pub rationale: String,
    pub subtasks: Vec<Subtask>,
    /// Why the model plan was not used, if it was not.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fallback_reason: Option<String>,
}

/// Capability vocabulary: canonical capability → trigger words.
const VOCAB: &[(&str, &[&str])] = &[
    ("code", &["implement", "code", "write", "build", "create", "add", "feature", "function", "refactor", "fix", "api", "endpoint", "component", "migrate", "rust", "python", "typescript"]),
    ("spec", &["spec", "requirement", "requirements", "design", "architecture", "user story", "acceptance", "plan"]),
    ("review", &["review", "audit", "check", "quality", "pr", "pull request", "diff", "lint"]),
    ("security", &["security", "vulnerability", "secret", "owasp", "injection", "cve", "auth"]),
    ("debug", &["debug", "error", "bug", "crash", "fail", "failing", "broken", "stack trace", "exception", "build error", "panic"]),
    ("test", &["test", "tests", "coverage", "e2e", "unit test", "tdd"]),
    ("docs", &["document", "docs", "readme", "explain", "summarize", "summary", "write-up"]),
    ("teams", &["teams", "meeting", "email", "outlook", "calendar", "sharepoint", "colleague", "stakeholder", "announce", "notify", "m365", "office"]),
    ("research", &["research", "find", "search", "compare", "investigate", "look up"]),
    ("data", &["data", "sql", "query", "dataset", "csv", "analytics", "dashboard"]),
    ("tools", &["tool", "mcp", "file", "filesystem", "browser", "fetch"]),
    ("general", &["answer", "question", "help", "general"]),
];

fn capabilities_in(text: &str) -> Vec<&'static str> {
    let t = format!(" {} ", text.to_lowercase());
    VOCAB
        .iter()
        .filter(|(_, words)| words.iter().any(|w| contains_word(&t, w)))
        .map(|(c, _)| *c)
        .collect()
}

fn contains_word(haystack: &str, word: &str) -> bool {
    let mut from = 0;
    while let Some(pos) = haystack[from..].find(word) {
        let s = from + pos;
        let e = s + word.len();
        let before = haystack[..s].chars().next_back().is_none_or(|c| !c.is_alphanumeric());
        let after = haystack[e..].chars().next().is_none_or(|c| !c.is_alphanumeric());
        if before && after {
            return true;
        }
        from = e;
    }
    false
}

/// Score how well `agent` fits `text`.
pub fn score(agent: &AgentInfo, text: &str) -> f32 {
    let wanted = capabilities_in(text);
    let lower = text.to_lowercase();
    let mut s = 0.0;
    for c in &agent.capabilities {
        let c = c.to_lowercase();
        if wanted.contains(&c.as_str()) {
            s += 3.0;
        }
        if contains_word(&lower, &c) {
            s += 1.0;
        }
    }
    for t in &agent.tags {
        if contains_word(&lower, &t.to_lowercase()) {
            s += 0.5;
        }
    }
    // explicit mention of the agent ("ask Kiro to ...", "@copilot")
    if contains_word(&lower, &agent.id.to_lowercase()) || contains_word(&lower, &agent.name.to_lowercase()) {
        s += 5.0;
    }
    if agent.capabilities.iter().any(|c| c == "general") {
        s += 0.25;
    }
    s - agent.cost * 0.01
}

/// Best agent for a piece of text (ties: lower cost, then id order).
pub fn route<'a>(text: &str, agents: &'a [AgentInfo]) -> Option<&'a AgentInfo> {
    agents
        .iter()
        .filter(|a| a.id != "sentie" || agents.len() == 1)
        .map(|a| (a, score(a, text)))
        .max_by(|(a, x), (b, y)| x.partial_cmp(y).unwrap().then_with(|| b.id.cmp(&a.id)))
        .map(|(a, _)| a)
        .or_else(|| agents.first())
}

/// Split free text into steps: numbered/bulleted lines, else "then"/";" clauses.
pub fn split_steps(task: &str) -> (Vec<String>, bool) {
    let list_re = regex::Regex::new(r"^\s*(\d+[\.\)]|[-*•])\s+").unwrap();
    let lines: Vec<String> = task
        .lines()
        .filter(|l| list_re.is_match(l))
        .map(|l| list_re.replace(l, "").trim().to_string())
        .filter(|l| !l.is_empty())
        .collect();
    if lines.len() >= 2 {
        return (lines, true);
    }
    let seq_re = regex::Regex::new(r"(?i)\s*(?:;|,?\s+and then\s+|,?\s+then\s+|\.\s+(?:then|after that|finally|next),?\s+)").unwrap();
    let parts: Vec<String> = seq_re.split(task).map(|s| s.trim().trim_end_matches('.').to_string()).filter(|s| s.len() > 3).collect();
    if parts.len() >= 2 {
        (parts, true)
    } else {
        (vec![task.trim().to_string()], false)
    }
}

pub fn heuristic_plan(task: &str, agents: &[AgentInfo], max_subtasks: usize) -> Plan {
    let (steps, sequential) = split_steps(task);
    let mut subtasks = Vec::new();
    for (i, step) in steps.iter().take(max_subtasks.max(1)).enumerate() {
        let agent = route(step, agents).map(|a| a.id.clone()).unwrap_or_default();
        subtasks.push(Subtask {
            id: format!("s{}", i + 1),
            title: step.chars().take(80).collect(),
            instruction: step.clone(),
            agent,
            depends_on: if sequential && i > 0 { vec![format!("s{i}")] } else { vec![] },
            ..Default::default()
        });
    }
    Plan {
        task: task.into(),
        planner: "heuristic".into(),
        rationale: format!(
            "Split into {} step(s) ({}); each routed by capability match.",
            subtasks.len(),
            if sequential { "sequential" } else { "single" }
        ),
        subtasks,
        fallback_reason: None,
    }
}

pub fn plan_schema(agent_ids: &[String], max_subtasks: usize) -> Value {
    let mut reviewers: Vec<String> = vec![String::new()];
    reviewers.extend(agent_ids.iter().cloned());
    json!({
        "type": "object",
        "properties": {
            "rationale": {"type": "string"},
            "subtasks": {
                "type": "array",
                "minItems": 1,
                "maxItems": max_subtasks,
                "items": {
                    "type": "object",
                    "properties": {
                        "id": {"type": "string"},
                        "title": {"type": "string"},
                        "instruction": {"type": "string"},
                        "agent": {"type": "string", "enum": agent_ids},
                        "depends_on": {"type": "array", "items": {"type": "string"}},
                        "review_by": {"type": "string", "enum": reviewers}
                    },
                    "required": ["id", "title", "instruction", "agent", "depends_on"],
                    "additionalProperties": false
                }
            }
        },
        "required": ["rationale", "subtasks"],
        "additionalProperties": false
    })
}

pub fn system_prompt(agents: &[AgentInfo], max_subtasks: usize) -> String {
    let mut s = String::from(
        "You are Sentie, the orchestrator of OrchestraAI. You split a user's task into the \
         smallest set of subtasks (at most MAX) and assign each to exactly one agent from the \
         catalog below. Rules:\n\
         - Prefer one subtask when one agent can do everything.\n\
         - Use depends_on (ids of earlier subtasks) when a step needs another step's output; \
           independent steps run in parallel.\n\
         - Write each instruction so the agent can act without seeing the original task.\n\
         - Route Microsoft 365 / Teams / meetings / email work to the Copilot agent, \
           IDE coding and specs to Kiro, reviews to reviewer agents, MCP tool work to MCP agents.\n\
         - Agents collaborate: for code, specs and important documents set review_by to a \
           DIFFERENT agent (prefer reviewer/security agents); the author then revises until the \
           reviewer approves. Leave review_by empty (\"\") for simple lookups.\n\
         Respond with JSON only.\n\nAGENTS:\n",
    )
    .replace("MAX", &max_subtasks.to_string());
    for a in agents {
        s.push_str(&format!(
            "- id: {} | kind: {}{} | capabilities: {} | {}\n",
            a.id,
            a.kind,
            if a.mcp { " (MCP)" } else { "" },
            if a.capabilities.is_empty() { "general".into() } else { a.capabilities.join(", ") },
            a.description.chars().take(160).collect::<String>()
        ));
    }
    s
}

/// Repair a model plan in place; returns an error if nothing usable remains.
pub fn validate(mut plan: Plan, agents: &[AgentInfo], max_subtasks: usize) -> Result<Plan, String> {
    let known: BTreeSet<&str> = agents.iter().map(|a| a.id.as_str()).collect();
    plan.subtasks.retain(|s| !s.instruction.trim().is_empty());
    plan.subtasks.truncate(max_subtasks.max(1));
    if plan.subtasks.is_empty() {
        return Err("model returned no subtasks".into());
    }
    // unique ids
    let mut seen = BTreeSet::new();
    let mut renames: HashMap<String, String> = HashMap::new();
    for (i, s) in plan.subtasks.iter_mut().enumerate() {
        if s.id.trim().is_empty() || !seen.insert(s.id.clone()) {
            let new = format!("s{}", i + 1);
            renames.insert(s.id.clone(), new.clone());
            s.id = new.clone();
            seen.insert(new);
        }
        if s.title.trim().is_empty() {
            s.title = s.instruction.chars().take(80).collect();
        }
        if !known.contains(s.agent.as_str()) {
            s.agent = route(&s.instruction, agents).map(|a| a.id.clone()).unwrap_or_default();
        }
        if s.review_by.as_deref().is_some_and(|r| r == s.agent || !known.contains(r)) {
            s.review_by = None;
        }
        s.max_rounds = s.max_rounds.map(|n| n.clamp(1, 5));
    }
    let ids: BTreeSet<String> = plan.subtasks.iter().map(|s| s.id.clone()).collect();
    for s in plan.subtasks.iter_mut() {
        let own = s.id.clone();
        s.depends_on = s
            .depends_on
            .iter()
            .map(|d| renames.get(d).cloned().unwrap_or_else(|| d.clone()))
            .filter(|d| ids.contains(d) && *d != own)
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
    }
    if topo_levels(&plan.subtasks).is_none() {
        // cycle: fall back to listed order
        let order: Vec<String> = plan.subtasks.iter().map(|s| s.id.clone()).collect();
        for (i, s) in plan.subtasks.iter_mut().enumerate() {
            s.depends_on = if i == 0 { vec![] } else { vec![order[i - 1].clone()] };
        }
    }
    Ok(plan)
}

/// Group subtasks into dependency levels (each level can run in parallel).
pub fn topo_levels(subtasks: &[Subtask]) -> Option<Vec<Vec<String>>> {
    let mut indeg: BTreeMap<&str, usize> = subtasks.iter().map(|s| (s.id.as_str(), s.depends_on.len())).collect();
    let mut levels = Vec::new();
    let mut done = 0;
    loop {
        let ready: Vec<String> = indeg.iter().filter(|(_, d)| **d == 0).map(|(k, _)| k.to_string()).collect();
        if ready.is_empty() {
            break;
        }
        for r in &ready {
            indeg.remove(r.as_str());
        }
        for s in subtasks {
            if let Some(d) = indeg.get_mut(s.id.as_str()) {
                *d -= s.depends_on.iter().filter(|x| ready.contains(x)).count();
            }
        }
        done += ready.len();
        levels.push(ready);
    }
    (done == subtasks.len()).then_some(levels)
}

fn plan_from_value(task: &str, planner: &str, v: &Value) -> Plan {
    Plan {
        task: task.into(),
        planner: planner.into(),
        rationale: v.get("rationale").and_then(Value::as_str).unwrap_or("").to_string(),
        subtasks: v.get("subtasks").cloned().and_then(|s| serde_json::from_value(s).ok()).unwrap_or_default(),
        fallback_reason: None,
    }
}

/// Plan with a general LLM agent (Claude / GPT / Gemini) when Sentie is unavailable.
/// The schema is given in the prompt; the reply is parsed leniently and validated.
pub async fn plan_with_agent(
    task: &str,
    agents: &[AgentInfo],
    planner: &dyn crate::agents::Agent,
    max_subtasks: usize,
) -> Result<Plan, String> {
    let ids: Vec<String> = agents.iter().map(|a| a.id.clone()).collect();
    let system = format!(
        "{}\nReply with a single JSON object (no prose, no code fences) matching this JSON Schema:\n{}",
        system_prompt(agents, max_subtasks).replacen("You are Sentie, the orchestrator", "You are the planner", 1),
        plan_schema(&ids, max_subtasks)
    );
    let req = crate::agents::AgentRequest { prompt: format!("TASK:\n{task}"), system: Some(system), ..Default::default() };
    let out = planner.invoke(req).await.map_err(|e| format!("planner agent: {e:#}"))?;
    let v = crate::orchestrator::sentie::parse_json_loose(&out.output).map_err(|e| format!("planner agent: {e:#}"))?;
    validate(plan_from_value(task, &planner.info().id, &v), agents, max_subtasks)
}

/// Plan with Sentie, falling back to the heuristic planner.
pub async fn plan(task: &str, agents: &[AgentInfo], sentie: Option<&SentieRuntime>, max_subtasks: usize) -> Plan {
    if agents.is_empty() {
        return Plan {
            task: task.into(),
            planner: "none".into(),
            rationale: "no agents registered".into(),
            subtasks: vec![],
            fallback_reason: Some("no agents".into()),
        };
    }
    let reason = match sentie {
        None => "orchestrator model disabled".to_string(),
        Some(rt) => {
            let ids: Vec<String> = agents.iter().map(|a| a.id.clone()).collect();
            match rt.chat_json(&system_prompt(agents, max_subtasks), &format!("TASK:\n{task}"), &plan_schema(&ids, max_subtasks)).await {
                Ok(v) => match validate(plan_from_value(task, "sentie", &v), agents, max_subtasks) {
                    Ok(p) => return p,
                    Err(e) => e,
                },
                Err(e) => format!("{e:#}"),
            }
        }
    };
    let mut p = heuristic_plan(task, agents, max_subtasks);
    p.fallback_reason = Some(reason);
    p
}

#[cfg(test)]
mod tests {
    use super::*;

    fn agent(id: &str, caps: &[&str]) -> AgentInfo {
        AgentInfo {
            id: id.into(),
            name: id.into(),
            kind: "process".into(),
            description: String::new(),
            emoji: String::new(),
            capabilities: caps.iter().map(|s| s.to_string()).collect(),
            tags: vec![],
            cost: 1.0,
            mcp: false,
            source: "test".into(),
        }
    }

    fn agents() -> Vec<AgentInfo> {
        vec![
            agent("kiro", &["code", "spec", "test"]),
            agent("copilot-teams", &["teams", "docs"]),
            agent("ecc-code-reviewer", &["review", "security"]),
            agent("sentie", &["general"]),
        ]
    }

    #[test]
    fn routes_by_capability() {
        let a = agents();
        assert_eq!(route("Implement the login endpoint in Rust", &a).unwrap().id, "kiro");
        assert_eq!(route("Review the diff for security issues", &a).unwrap().id, "ecc-code-reviewer");
        assert_eq!(route("Summarize yesterday's Teams meeting", &a).unwrap().id, "copilot-teams");
    }

    #[test]
    fn heuristic_splits_sequential_steps() {
        let p = heuristic_plan(
            "Write a spec for SSO login, then implement it, then review the code for security issues and then announce it to the team in Teams",
            &agents(),
            8,
        );
        let routed: Vec<_> = p.subtasks.iter().map(|s| s.agent.as_str()).collect();
        assert_eq!(routed, vec!["kiro", "kiro", "ecc-code-reviewer", "copilot-teams"]);
        assert_eq!(p.subtasks[2].depends_on, vec!["s2"]);
        assert_eq!(topo_levels(&p.subtasks).unwrap().len(), 4);
    }

    #[test]
    fn numbered_lists_split() {
        let (steps, seq) = split_steps("Do these:\n1. fix the build\n2. add tests\n");
        assert_eq!(steps, vec!["fix the build", "add tests"]);
        assert!(seq);
    }

    #[test]
    fn validation_repairs_model_output() {
        let p = Plan {
            task: "t".into(),
            planner: "sentie".into(),
            rationale: String::new(),
            subtasks: vec![
                Subtask { id: "a".into(), title: "".into(), instruction: "write code".into(), agent: "ghost".into(), depends_on: vec!["b".into()], review_by: Some("kiro".into()), ..Default::default() },
                Subtask { id: "b".into(), title: "x".into(), instruction: "review it".into(), agent: "ecc-code-reviewer".into(), depends_on: vec!["a".into(), "zzz".into()], review_by: Some("kiro".into()), ..Default::default() },
                Subtask { id: "a".into(), title: "x".into(), instruction: "dup id".into(), agent: "kiro".into(), depends_on: vec![], ..Default::default() },
            ],
            fallback_reason: None,
        };
        let v = validate(p, &agents(), 8).unwrap();
        assert_eq!(v.subtasks[0].agent, "kiro", "unknown agent rerouted");
        assert_eq!(v.subtasks[2].id, "s3", "duplicate id renamed");
        assert!(v.subtasks[1].depends_on.iter().all(|d| d != "zzz"));
        assert!(topo_levels(&v.subtasks).is_some(), "cycle a<->b broken");
        assert_eq!(v.subtasks[0].review_by, None, "self-review dropped");
        assert_eq!(v.subtasks[1].review_by.as_deref(), Some("kiro"));
    }

    #[test]
    fn schema_constrains_agent_enum() {
        let s = plan_schema(&["kiro".into(), "copilot-teams".into()], 4);
        assert_eq!(s["properties"]["subtasks"]["items"]["properties"]["agent"]["enum"][1], "copilot-teams");
        assert_eq!(s["properties"]["subtasks"]["maxItems"], 4);
    }
}
