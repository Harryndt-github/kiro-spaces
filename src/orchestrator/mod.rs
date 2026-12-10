//! Orchestration: plan with Sentie, execute the plan as a DAG across agents
//! (independent subtasks in parallel), then synthesize one answer.

pub mod planner;
pub mod sentie;

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Instant;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use tokio::sync::{RwLock, Semaphore};
use uuid::Uuid;

use crate::agents::{AgentRegistry, AgentRequest};
use planner::{topo_levels, Plan};
use sentie::SentieRuntime;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum StepStatus {
    Pending,
    Running,
    Done,
    Failed,
    Skipped,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StepResult {
    pub id: String,
    pub agent: String,
    pub status: StepStatus,
    pub output: String,
    pub error: Option<String>,
    pub elapsed_ms: u128,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TaskStatus {
    Planning,
    Running,
    Done,
    Failed,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaskRecord {
    pub id: Uuid,
    pub task: String,
    pub source: String,
    pub status: TaskStatus,
    pub created_at: DateTime<Utc>,
    pub finished_at: Option<DateTime<Utc>>,
    pub plan: Option<Plan>,
    pub steps: BTreeMap<String, StepResult>,
    pub answer: Option<String>,
    pub synthesized_by: Option<String>,
}

impl TaskRecord {
    pub fn new(task: &str, source: &str) -> Self {
        Self {
            id: Uuid::new_v4(),
            task: task.into(),
            source: source.into(),
            status: TaskStatus::Planning,
            created_at: Utc::now(),
            finished_at: None,
            plan: None,
            steps: BTreeMap::new(),
            answer: None,
            synthesized_by: None,
        }
    }

    pub fn to_markdown(&self) -> String {
        let mut s = format!("## Task {}\n\n> {}\n\n", self.id, self.task.replace('\n', "\n> "));
        if let Some(p) = &self.plan {
            s.push_str(&format!("**Planner:** {} — {}\n\n", p.planner, p.rationale));
            for st in &p.subtasks {
                let r = self.steps.get(&st.id);
                s.push_str(&format!(
                    "- `{}` → **{}** [{:?}] {}\n",
                    st.id,
                    st.agent,
                    r.map(|r| r.status).unwrap_or(StepStatus::Pending),
                    st.title
                ));
            }
        }
        if let Some(a) = &self.answer {
            s.push_str(&format!("\n### Result\n\n{a}\n"));
        }
        s
    }
}

pub type SharedTask = Arc<RwLock<TaskRecord>>;

fn clip(s: &str, n: usize) -> String {
    if s.chars().count() <= n {
        s.to_string()
    } else {
        format!("{}… [truncated]", s.chars().take(n).collect::<String>())
    }
}

/// Execute `plan`, recording progress into `record`.
pub async fn execute(
    plan: Plan,
    registry: Arc<AgentRegistry>,
    record: SharedTask,
    max_parallel: usize,
    workdir: Option<std::path::PathBuf>,
) {
    {
        let mut r = record.write().await;
        r.status = TaskStatus::Running;
        for st in &plan.subtasks {
            r.steps.insert(
                st.id.clone(),
                StepResult { id: st.id.clone(), agent: st.agent.clone(), status: StepStatus::Pending, output: String::new(), error: None, elapsed_ms: 0 },
            );
        }
        r.plan = Some(plan.clone());
    }
    let levels = topo_levels(&plan.subtasks).unwrap_or_else(|| vec![plan.subtasks.iter().map(|s| s.id.clone()).collect()]);
    let by_id: BTreeMap<String, planner::Subtask> = plan.subtasks.iter().map(|s| (s.id.clone(), s.clone())).collect();
    let sem = Arc::new(Semaphore::new(max_parallel.max(1)));

    for level in levels {
        let mut set = tokio::task::JoinSet::new();
        for id in level {
            let st = by_id[&id].clone();
            // gather dependency outputs; skip when a dependency did not succeed
            let (ctx, blocked) = {
                let r = record.read().await;
                let mut ctx = Vec::new();
                let mut blocked = None;
                for d in &st.depends_on {
                    match r.steps.get(d) {
                        Some(res) if res.status == StepStatus::Done => {
                            ctx.push(format!("### {} ({})\n{}", d, res.agent, clip(&res.output, 6000)))
                        }
                        _ => blocked = Some(d.clone()),
                    }
                }
                (ctx, blocked)
            };
            if let Some(d) = blocked {
                let mut r = record.write().await;
                if let Some(s) = r.steps.get_mut(&st.id) {
                    s.status = StepStatus::Skipped;
                    s.error = Some(format!("dependency '{d}' did not complete"));
                }
                continue;
            }
            let reg = registry.clone();
            let rec = record.clone();
            let sem = sem.clone();
            let wd = workdir.clone();
            set.spawn(async move {
                let _permit = sem.acquire_owned().await.ok();
                if let Some(s) = rec.write().await.steps.get_mut(&st.id) {
                    s.status = StepStatus::Running;
                }
                let start = Instant::now();
                let req = AgentRequest { prompt: st.instruction.clone(), context: ctx, workdir: wd, ..Default::default() };
                let res = reg.invoke(&st.agent, req).await;
                let mut r = rec.write().await;
                if let Some(s) = r.steps.get_mut(&st.id) {
                    s.elapsed_ms = start.elapsed().as_millis();
                    match res {
                        Ok(out) => {
                            s.status = StepStatus::Done;
                            s.output = out.output;
                        }
                        Err(e) => {
                            s.status = StepStatus::Failed;
                            s.error = Some(format!("{e:#}"));
                        }
                    }
                }
            });
        }
        while set.join_next().await.is_some() {}
    }
}

/// Merge step outputs into a final answer (Sentie when available, else Markdown concat).
async fn synth_with_agent(agents: &[Arc<dyn crate::agents::Agent>], prompt: &str) -> Option<(String, String)> {
    for a in agents {
        let req = crate::agents::AgentRequest {
            prompt: prompt.to_string(),
            system: Some("You merge results from several AI agents into one answer. Be concise and factual.".into()),
            ..Default::default()
        };
        match a.invoke(req).await {
            Ok(r) => return Some((r.output, a.info().id.clone())),
            Err(e) => tracing::warn!("synthesis by {} failed: {e:#}", a.info().id),
        }
    }
    None
}

pub async fn synthesize(record: &SharedTask, sentie: Option<&SentieRuntime>, fallback: Vec<Arc<dyn crate::agents::Agent>>) {
    let (task, steps, plan) = {
        let r = record.read().await;
        (r.task.clone(), r.steps.clone(), r.plan.clone())
    };
    let order: Vec<String> = plan.map(|p| p.subtasks.into_iter().map(|s| s.id).collect()).unwrap_or_default();
    let mut concat = String::new();
    for id in &order {
        if let Some(s) = steps.get(id) {
            match s.status {
                StepStatus::Done => concat.push_str(&format!("### {} — {}\n\n{}\n\n", id, s.agent, s.output)),
                _ => concat.push_str(&format!(
                    "### {} — {} ({:?})\n\n{}\n\n",
                    id,
                    s.agent,
                    s.status,
                    s.error.clone().unwrap_or_default()
                )),
            }
        }
    }
    let ok = steps.values().filter(|s| s.status == StepStatus::Done).count();
    let all_ok = ok == steps.len() && !steps.is_empty();
    let single = steps.len() == 1;

    let (answer, by) = match sentie {
        Some(rt) if !single && ok > 0 => {
            let prompt = format!(
                "Original task:\n{task}\n\nResults from the agents:\n\n{}\n\nWrite the final answer for the user: merge the results, keep concrete details (code, file names, decisions), and list any step that failed.",
                clip(&concat, 12000)
            );
            match rt.chat(Some("You are Sentie, the Kiro Spaces orchestrator. Be concise and factual."), &prompt).await {
                Ok(a) => (a, "sentie".to_string()),
                Err(e) => match synth_with_agent(&fallback, &prompt).await {
                    Some(r) => r,
                    None => (format!("{concat}\n> Synthesis by Sentie unavailable: {e}"), "concat".to_string()),
                },
            }
        }
        None if !single && ok > 0 && !fallback.is_empty() => {
            let prompt = format!(
                "Original task:\n{task}\n\nResults from the agents:\n\n{}\n\nWrite the final answer for the user: merge the results, keep concrete details (code, file names, decisions), and list any step that failed.",
                clip(&concat, 12000)
            );
            synth_with_agent(&fallback, &prompt).await.unwrap_or((concat, "concat".to_string()))
        }
        _ if single && ok == 1 => (steps.values().next().unwrap().output.clone(), "passthrough".to_string()),
        _ => (concat, "concat".to_string()),
    };
    let mut r = record.write().await;
    r.answer = Some(answer);
    r.synthesized_by = Some(by);
    r.status = if all_ok { TaskStatus::Done } else { TaskStatus::Failed };
    r.finished_at = Some(Utc::now());
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agents::process::ProcessAgent;
    use crate::agents::AgentInfo;
    use crate::config::{AgentConfig, AgentKind};

    async fn registry() -> Arc<AgentRegistry> {
        let reg = AgentRegistry::new();
        let mut up = AgentConfig::new("upper", AgentKind::Process);
        up.command = Some("tr".into());
        up.args = vec!["a-z".into(), "A-Z".into()];
        let mut bad = AgentConfig::new("broken", AgentKind::Process);
        bad.command = Some("false".into());
        for c in [up, bad] {
            let info = AgentInfo::from_config(&c, "test");
            reg.insert(Arc::new(ProcessAgent::new(c, info))).await;
        }
        reg
    }

    fn st(id: &str, agent: &str, deps: &[&str]) -> planner::Subtask {
        planner::Subtask {
            id: id.into(),
            title: id.into(),
            instruction: format!("step {id}"),
            agent: agent.into(),
            depends_on: deps.iter().map(|s| s.to_string()).collect(),
        }
    }

    #[tokio::test]
    async fn executes_dag_with_context_and_skips() {
        let reg = registry().await;
        let plan = Plan {
            task: "t".into(),
            planner: "test".into(),
            rationale: String::new(),
            subtasks: vec![st("a", "upper", &[]), st("b", "upper", &["a"]), st("c", "broken", &[]), st("d", "upper", &["c"])],
            fallback_reason: None,
        };
        let rec: SharedTask = Arc::new(RwLock::new(TaskRecord::new("t", "test")));
        execute(plan, reg, rec.clone(), 2, None).await;
        synthesize(&rec, None, Vec::new()).await;
        let r = rec.read().await;
        assert_eq!(r.steps["a"].output, "STEP A");
        assert!(r.steps["b"].output.contains("CONTEXT FROM PREVIOUS STEPS"), "b received a's output");
        assert!(r.steps["b"].output.contains("STEP A"));
        assert_eq!(r.steps["c"].status, StepStatus::Failed);
        assert_eq!(r.steps["d"].status, StepStatus::Skipped);
        assert_eq!(r.status, TaskStatus::Failed);
        assert_eq!(r.synthesized_by.as_deref(), Some("concat"));
        assert!(r.answer.as_ref().unwrap().contains("STEP A"));
    }
}
