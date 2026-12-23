//! Orchestration: plan, execute the plan as a DAG across agents (independent
//! subtasks in parallel), let agents review each other's work, then
//! synthesize one answer.
//!
//! Execution is interactive: a task can wait for the user to approve its plan
//! (or each step), be paused, resumed or cancelled, and steps can be edited,
//! retried with feedback, skipped or added while the task runs. Everything the
//! agents and the user say to each other goes into the task's `thread`.

pub mod planner;
pub mod sentie;

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::Instant;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use tokio::sync::{Notify, RwLock, Semaphore};
use uuid::Uuid;

use crate::agents::{AgentRegistry, AgentRequest};
use planner::{Plan, Subtask};
use sentie::SentieRuntime;

/// Default author ↔ reviewer rounds when a step has `review_by`.
pub const DEFAULT_REVIEW_ROUNDS: u32 = 2;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum RunMode {
    /// Run the plan straight away.
    #[default]
    Auto,
    /// Show the plan; run once the user approves it.
    ApprovePlan,
    /// Ask before every step.
    Step,
}

impl std::str::FromStr for RunMode {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, String> {
        match s.trim().to_lowercase().replace('-', "_").as_str() {
            "auto" | "" => Ok(Self::Auto),
            "approve_plan" | "approve" | "plan" => Ok(Self::ApprovePlan),
            "step" | "step_by_step" | "steps" => Ok(Self::Step),
            o => Err(format!("unknown mode '{o}' (auto, approve_plan, step)")),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum StepStatus {
    Pending,
    /// Ready, waiting for the user to approve it (step mode).
    Waiting,
    Running,
    /// The reviewer agent is checking the author's output.
    Reviewing,
    Done,
    Failed,
    Skipped,
}

impl StepStatus {
    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Done | Self::Failed | Self::Skipped)
    }
    pub fn is_active(self) -> bool {
        matches!(self, Self::Running | Self::Reviewing)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StepResult {
    pub id: String,
    pub agent: String,
    pub status: StepStatus,
    pub output: String,
    pub error: Option<String>,
    pub elapsed_ms: u128,
    /// Author ↔ reviewer rounds used.
    #[serde(default)]
    pub rounds: u32,
    /// Last reviewer verdict: approved | changes_requested | unavailable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review: Option<String>,
    /// The user allowed this step to run (step mode) or asked for a re-run.
    #[serde(default)]
    pub approved: bool,
    /// Skipped on purpose by the user: dependents still run.
    #[serde(default)]
    pub user_skipped: bool,
    /// Feedback for the next run of this step (from a retry).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub feedback: Option<String>,
    /// How many times the step has been run.
    #[serde(default)]
    pub attempts: u32,
}

impl StepResult {
    fn new(st: &Subtask) -> Self {
        Self {
            id: st.id.clone(),
            agent: st.agent.clone(),
            status: StepStatus::Pending,
            output: String::new(),
            error: None,
            elapsed_ms: 0,
            rounds: 0,
            review: None,
            approved: false,
            user_skipped: false,
            feedback: None,
            attempts: 0,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskStatus {
    Planning,
    /// Plan ready; waiting for the user to approve it.
    AwaitingApproval,
    Running,
    Paused,
    Done,
    Failed,
    Cancelled,
}

impl TaskStatus {
    pub fn is_finished(self) -> bool {
        matches!(self, Self::Done | Self::Failed | Self::Cancelled)
    }
}

/// One entry in a task's shared conversation (agents and the user).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Message {
    pub ts: DateTime<Utc>,
    pub from: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub step: Option<String>,
    /// plan | output | review | revision | user | system | answer
    pub kind: String,
    pub text: String,
}

/// Wakes the executor when the user changes something.
#[derive(Debug, Default)]
pub struct Control {
    pub notify: Notify,
    pub running: AtomicBool,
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
    #[serde(default)]
    pub mode: RunMode,
    #[serde(default)]
    pub thread: Vec<Message>,
    #[serde(default)]
    pub notify_teams: bool,
    #[serde(skip)]
    pub control: Arc<Control>,
}

const THREAD_TEXT_LIMIT: usize = 8000;
const THREAD_LIMIT: usize = 400;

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
            mode: RunMode::Auto,
            thread: Vec::new(),
            notify_teams: false,
            control: Arc::new(Control::default()),
        }
    }

    pub fn say(&mut self, from: &str, to: Option<&str>, step: Option<&str>, kind: &str, text: &str) {
        self.thread.push(Message {
            ts: Utc::now(),
            from: from.into(),
            to: to.map(String::from),
            step: step.map(String::from),
            kind: kind.into(),
            text: clip(text, THREAD_TEXT_LIMIT),
        });
        let excess = self.thread.len().saturating_sub(THREAD_LIMIT);
        self.thread.drain(..excess);
    }

    /// Install a plan and create step records for it.
    pub fn set_plan(&mut self, plan: Plan) {
        for st in &plan.subtasks {
            self.steps.entry(st.id.clone()).or_insert_with(|| StepResult::new(st));
        }
        let ids: BTreeSet<&String> = plan.subtasks.iter().map(|s| &s.id).collect();
        self.steps.retain(|k, _| ids.contains(k));
        self.plan = Some(plan);
    }

    pub fn subtask(&self, id: &str) -> Option<&Subtask> {
        self.plan.as_ref()?.subtasks.iter().find(|s| s.id == id)
    }

    /// Ids of steps that depend on `id`, directly or not.
    pub fn dependents(&self, id: &str) -> BTreeSet<String> {
        let mut out = BTreeSet::new();
        let Some(p) = &self.plan else { return out };
        let mut frontier = vec![id.to_string()];
        while let Some(cur) = frontier.pop() {
            for s in &p.subtasks {
                if s.depends_on.contains(&cur) && out.insert(s.id.clone()) {
                    frontier.push(s.id.clone());
                }
            }
        }
        out
    }

    fn reset_step(&mut self, id: &str) {
        if let Some(s) = self.steps.get_mut(id) {
            if !s.status.is_active() {
                s.status = StepStatus::Pending;
                s.error = None;
                s.user_skipped = false;
                s.review = None;
            }
        }
    }

    /// Re-open a finished task so the executor picks up new work.
    fn reopen(&mut self) {
        if self.status.is_finished() && self.status != TaskStatus::Cancelled {
            self.status = TaskStatus::Running;
            self.finished_at = None;
        }
    }

    pub fn wake(&self) {
        self.control.notify.notify_one();
    }

    pub fn to_markdown(&self) -> String {
        let mut s = format!("## Task {}\n\n> {}\n\n", self.id, self.task.replace('\n', "\n> "));
        if let Some(p) = &self.plan {
            s.push_str(&format!("**Planner:** {} — {}\n\n", p.planner, p.rationale));
            for st in &p.subtasks {
                let r = self.steps.get(&st.id);
                s.push_str(&format!(
                    "- `{}` → **{}**{} [{:?}] {}\n",
                    st.id,
                    st.agent,
                    st.review_by.as_deref().map(|r| format!(" (reviewed by {r})")).unwrap_or_default(),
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

// ---------------------------------------------------------------------------
// User controls
// ---------------------------------------------------------------------------

/// Changes the user can make to a task while it is planned, running or done.
#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum Action {
    ApprovePlan { mode: Option<RunMode> },
    Pause,
    Resume,
    Cancel,
    SetMode { mode: RunMode },
    /// Replace the plan (only steps that are not running may change).
    SetPlan { subtasks: Vec<Subtask> },
    Message { text: String, step: Option<String> },
    ApproveStep { step: String },
    RetryStep { step: String, feedback: Option<String> },
    SkipStep { step: String },
    EditStep { step: String, patch: StepPatch },
    AddStep { step: Subtask },
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct StepPatch {
    pub title: Option<String>,
    pub instruction: Option<String>,
    pub agent: Option<String>,
    pub depends_on: Option<Vec<String>>,
    /// "" removes the reviewer.
    pub review_by: Option<String>,
    pub max_rounds: Option<u32>,
}

/// Apply a user action. `known` are the registered agent ids.
pub fn apply(r: &mut TaskRecord, action: Action, known: &BTreeSet<String>) -> Result<(), String> {
    let check_agent = |a: &str| -> Result<(), String> {
        if known.contains(a) {
            Ok(())
        } else {
            Err(format!("unknown agent '{a}'"))
        }
    };
    let finished = r.status.is_finished();
    match action {
        Action::ApprovePlan { mode } => {
            if r.status != TaskStatus::AwaitingApproval {
                return Err(format!("task is {:?}, not awaiting approval", r.status));
            }
            if let Some(m) = mode {
                r.mode = m;
            }
            r.status = TaskStatus::Running;
            r.say("you", None, None, "user", "Plan approved.");
        }
        Action::Pause => {
            if r.status != TaskStatus::Running {
                return Err(format!("task is {:?}, not running", r.status));
            }
            r.status = TaskStatus::Paused;
            r.say("you", None, None, "system", "Paused: running steps finish, no new step starts.");
        }
        Action::Resume => {
            if r.status != TaskStatus::Paused {
                return Err(format!("task is {:?}, not paused", r.status));
            }
            r.status = TaskStatus::Running;
            r.say("you", None, None, "system", "Resumed.");
        }
        Action::Cancel => {
            if finished {
                return Err("task already finished".into());
            }
            r.status = TaskStatus::Cancelled;
            r.say("you", None, None, "system", "Cancelled.");
        }
        Action::SetMode { mode } => {
            r.mode = mode;
            r.say("you", None, None, "system", &format!("Run mode set to {mode:?}."));
        }
        Action::SetPlan { subtasks } => {
            if subtasks.is_empty() {
                return Err("a plan needs at least one step".into());
            }
            let mut ids = BTreeSet::new();
            for s in &subtasks {
                if s.id.trim().is_empty() || !ids.insert(s.id.clone()) {
                    return Err(format!("step ids must be unique and non-empty ('{}')", s.id));
                }
                check_agent(&s.agent)?;
                if let Some(rv) = &s.review_by {
                    check_agent(rv)?;
                }
            }
            for s in &subtasks {
                if let Some(d) = s.depends_on.iter().find(|d| !ids.contains(*d) || **d == s.id) {
                    return Err(format!("step '{}' depends on unknown step '{d}'", s.id));
                }
            }
            if planner::topo_levels(&subtasks).is_none() {
                return Err("dependencies form a cycle".into());
            }
            let old = r.plan.clone();
            for s in &subtasks {
                if let (Some(prev), Some(res)) = (old.as_ref().and_then(|p| p.subtasks.iter().find(|x| x.id == s.id)), r.steps.get(&s.id)) {
                    if res.status.is_active() && prev != s {
                        return Err(format!("step '{}' is running and cannot change now", s.id));
                    }
                }
            }
            if r.steps.values().any(|s| s.status.is_active() && !ids.contains(&s.id)) {
                return Err("a running step cannot be removed".into());
            }
            let mut plan = old.unwrap_or_else(|| Plan {
                task: r.task.clone(),
                planner: "user".into(),
                rationale: String::new(),
                subtasks: vec![],
                fallback_reason: None,
            });
            // Changed steps (and what depends on them) run again.
            let mut changed = Vec::new();
            for s in &subtasks {
                if plan.subtasks.iter().find(|x| x.id == s.id) != Some(s) {
                    changed.push(s.id.clone());
                }
            }
            plan.subtasks = subtasks;
            r.set_plan(plan);
            for id in &changed {
                for d in std::iter::once(id.clone()).chain(r.dependents(id)) {
                    r.reset_step(&d);
                    if let Some(st) = r.subtask(&d).cloned() {
                        if let Some(res) = r.steps.get_mut(&d) {
                            res.agent = st.agent;
                        }
                    }
                }
            }
            if !changed.is_empty() {
                r.reopen();
            }
            r.say("you", None, None, "user", &format!("Plan edited ({} step(s) changed).", changed.len()));
        }
        Action::Message { text, step } => {
            if text.trim().is_empty() {
                return Err("message is empty".into());
            }
            if let Some(sid) = &step {
                if r.subtask(sid).is_none() {
                    return Err(format!("unknown step '{sid}'"));
                }
            }
            let to = step.as_deref().and_then(|s| r.subtask(s)).map(|s| s.agent.clone());
            r.say("you", to.as_deref(), step.as_deref(), "user", &text);
        }
        Action::ApproveStep { step } => {
            let s = r.steps.get_mut(&step).ok_or_else(|| format!("unknown step '{step}'"))?;
            if !matches!(s.status, StepStatus::Waiting | StepStatus::Pending) {
                return Err(format!("step '{step}' is {:?}", s.status));
            }
            s.approved = true;
            if s.status == StepStatus::Waiting {
                s.status = StepStatus::Pending;
            }
            r.say("you", None, Some(&step), "user", "Step approved.");
        }
        Action::RetryStep { step, feedback } => {
            let s = r.steps.get_mut(&step).ok_or_else(|| format!("unknown step '{step}'"))?;
            if s.status.is_active() {
                return Err(format!("step '{step}' is still running"));
            }
            if r.status == TaskStatus::Cancelled {
                return Err("task was cancelled".into());
            }
            let fb = feedback.filter(|f| !f.trim().is_empty());
            s.feedback = fb.clone();
            s.approved = true;
            for d in std::iter::once(step.clone()).chain(r.dependents(&step)) {
                r.reset_step(&d);
            }
            r.reopen();
            let agent = r.subtask(&step).map(|s| s.agent.clone());
            r.say("you", agent.as_deref(), Some(&step), "user", &format!("Run again{}", fb.map(|f| format!(": {f}")).unwrap_or_default()));
        }
        Action::SkipStep { step } => {
            let s = r.steps.get_mut(&step).ok_or_else(|| format!("unknown step '{step}'"))?;
            if s.status.is_active() {
                return Err(format!("step '{step}' is running"));
            }
            s.status = StepStatus::Skipped;
            s.user_skipped = true;
            s.error = Some("skipped by user".into());
            // dependents that were auto-skipped because of this step may now run
            for d in r.dependents(&step) {
                if r.steps.get(&d).is_some_and(|x| x.status == StepStatus::Skipped && !x.user_skipped) {
                    r.reset_step(&d);
                    r.reopen();
                }
            }
            r.say("you", None, Some(&step), "user", "Step skipped.");
        }
        Action::EditStep { step, patch } => {
            if r.steps.get(&step).is_some_and(|s| s.status.is_active()) {
                return Err(format!("step '{step}' is running"));
            }
            let mut st = r.subtask(&step).cloned().ok_or_else(|| format!("unknown step '{step}'"))?;
            if let Some(v) = patch.title {
                st.title = v;
            }
            if let Some(v) = patch.instruction {
                st.instruction = v;
            }
            if let Some(v) = patch.agent {
                check_agent(&v)?;
                st.agent = v;
            }
            if let Some(v) = patch.depends_on {
                st.depends_on = v;
            }
            if let Some(v) = patch.review_by {
                let v = v.trim().to_string();
                if v.is_empty() {
                    st.review_by = None;
                } else {
                    check_agent(&v)?;
                    st.review_by = Some(v);
                }
            }
            if let Some(n) = patch.max_rounds {
                st.max_rounds = Some(n.clamp(1, 5));
            }
            let mut subs = r.plan.as_ref().map(|p| p.subtasks.clone()).unwrap_or_default();
            if let Some(x) = subs.iter_mut().find(|x| x.id == step) {
                *x = st;
            }
            return apply(r, Action::SetPlan { subtasks: subs }, known);
        }
        Action::AddStep { mut step } => {
            check_agent(&step.agent)?;
            if r.status == TaskStatus::Cancelled {
                return Err("task was cancelled".into());
            }
            let mut subs = r.plan.as_ref().map(|p| p.subtasks.clone()).unwrap_or_default();
            if step.id.trim().is_empty() || subs.iter().any(|s| s.id == step.id) {
                let mut n = subs.len() + 1;
                while subs.iter().any(|s| s.id == format!("s{n}")) {
                    n += 1;
                }
                step.id = format!("s{n}");
            }
            if step.title.trim().is_empty() {
                step.title = step.instruction.chars().take(80).collect();
            }
            if step.instruction.trim().is_empty() {
                return Err("instruction is empty".into());
            }
            subs.push(step);
            return apply(r, Action::SetPlan { subtasks: subs }, known);
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Executor
// ---------------------------------------------------------------------------

/// Whether step `st` can start: Some(Ok) ready, Some(Err) blocked for good, None not yet.
fn readiness(r: &TaskRecord, st: &Subtask) -> Option<Result<(), String>> {
    for d in &st.depends_on {
        match r.steps.get(d) {
            Some(x) if x.status == StepStatus::Done || (x.status == StepStatus::Skipped && x.user_skipped) => {}
            Some(x) if matches!(x.status, StepStatus::Failed | StepStatus::Skipped) => {
                return Some(Err(format!("dependency '{d}' did not complete")))
            }
            Some(_) => return None,
            None => return Some(Err(format!("dependency '{d}' is not in the plan"))),
        }
    }
    Some(Ok(()))
}

/// Run the task's plan until every step is finished, the task is cancelled,
/// or (with nothing left to do) it waits for the user. Returns when no step
/// can make progress without the user *and* nothing is running, or when all
/// steps are terminal.
pub async fn drive(registry: Arc<AgentRegistry>, record: SharedTask, max_parallel: usize, workdir: Option<std::path::PathBuf>) {
    let control = record.read().await.control.clone();
    let sem = Arc::new(Semaphore::new(max_parallel.max(1)));
    let mut set: tokio::task::JoinSet<()> = tokio::task::JoinSet::new();
    let mut inflight: BTreeSet<String> = BTreeSet::new();
    loop {
        let notified = control.notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        {
            let mut r = record.write().await;
            if r.status == TaskStatus::Cancelled {
                set.abort_all();
                for s in r.steps.values_mut().filter(|s| !s.status.is_terminal()) {
                    s.status = if s.status.is_active() { StepStatus::Failed } else { StepStatus::Skipped };
                    s.error = Some("cancelled".into());
                }
                return;
            }
            inflight.retain(|id| r.steps.get(id).is_some_and(|s| s.status.is_active()));
            if set.is_empty() && !inflight.is_empty() {
                // a job ended without recording its result (panic)
                for id in std::mem::take(&mut inflight) {
                    if let Some(s) = r.steps.get_mut(&id) {
                        s.status = StepStatus::Failed;
                        s.error = Some("the step's job ended unexpectedly".into());
                    }
                }
            }
            let subtasks = r.plan.as_ref().map(|p| p.subtasks.clone()).unwrap_or_default();
            for st in &subtasks {
                r.steps.entry(st.id.clone()).or_insert_with(|| StepResult::new(st));
            }
            let can_start = r.status == TaskStatus::Running;
            let step_mode = r.mode == RunMode::Step;
            // scan until nothing changes (skips can unblock or block others)
            loop {
                let mut changed = false;
                for st in &subtasks {
                    let Some(status) = r.steps.get(&st.id).map(|s| s.status) else { continue };
                    if !matches!(status, StepStatus::Pending | StepStatus::Waiting) {
                        continue;
                    }
                    match readiness(&r, st) {
                        None => {}
                        Some(Err(why)) => {
                            let s = r.steps.get_mut(&st.id).unwrap();
                            s.status = StepStatus::Skipped;
                            s.error = Some(why);
                            changed = true;
                        }
                        Some(Ok(())) => {
                            if step_mode && !r.steps[&st.id].approved {
                                if status != StepStatus::Waiting {
                                    r.steps.get_mut(&st.id).unwrap().status = StepStatus::Waiting;
                                    let msg = format!("Step {} ({}) is ready: approve, edit or skip it.", st.id, st.agent);
                                    r.say("orchestrator", None, Some(&st.id), "system", &msg);
                                }
                                continue;
                            }
                            if !can_start {
                                continue;
                            }
                            {
                                let s = r.steps.get_mut(&st.id).unwrap();
                                s.status = StepStatus::Running;
                                s.agent = st.agent.clone();
                                s.attempts += 1;
                                s.approved = false;
                            }
                            inflight.insert(st.id.clone());
                            let job = StepJob { st: st.clone(), registry: registry.clone(), record: record.clone(), workdir: workdir.clone() };
                            let sem = sem.clone();
                            set.spawn(async move {
                                let _permit = sem.acquire_owned().await.ok();
                                job.run().await;
                            });
                            changed = true;
                        }
                    }
                }
                if !changed {
                    break;
                }
            }
            if inflight.is_empty() && r.steps.values().all(|s| s.status.is_terminal()) {
                return;
            }
        }
        // wait for a step to finish or for the user to act
        if set.is_empty() {
            notified.await;
        } else {
            tokio::select! {
                _ = &mut notified => {}
                _ = set.join_next() => {}
            }
        }
    }
}

struct StepJob {
    st: Subtask,
    registry: Arc<AgentRegistry>,
    record: SharedTask,
    workdir: Option<std::path::PathBuf>,
}

const REVIEW_SYSTEM: &str = "You review another AI agent's work for a multi-agent team. Be specific and brief. \
The FIRST line of your reply must be exactly APPROVED or CHANGES REQUESTED. \
Then list what must change (numbered), or why it is good enough.";

fn verdict(text: &str) -> bool {
    let first = text.trim_start().lines().next().unwrap_or("").to_uppercase();
    let first = first.trim_matches(|c: char| !c.is_alphanumeric() && c != ' ');
    if first.starts_with("CHANGES") {
        return false;
    }
    first.starts_with("APPROVED") || first.starts_with("LGTM")
}

impl StepJob {
    async fn cancelled(&self) -> bool {
        self.record.read().await.status == TaskStatus::Cancelled
    }

    async fn run(self) {
        let st = &self.st;
        let start = Instant::now();
        // context: dependency outputs, the user's notes, retry feedback
        let (ctx, notes, feedback, previous) = {
            let r = self.record.read().await;
            let mut ctx = Vec::new();
            for d in &st.depends_on {
                if let Some(res) = r.steps.get(d).filter(|x| x.status == StepStatus::Done) {
                    ctx.push(format!("### {} ({})\n{}", d, res.agent, clip(&res.output, 6000)));
                }
            }
            let notes: Vec<String> = r
                .thread
                .iter()
                .filter(|m| m.kind == "user" && m.from == "you" && (m.step.is_none() || m.step.as_deref() == Some(&st.id)))
                .filter(|m| !matches!(m.text.as_str(), "Plan approved." | "Step approved." | "Step skipped." | "Run again") && !m.text.starts_with("Plan edited"))
                .map(|m| m.text.trim_start_matches("Run again: ").to_string())
                .collect();
            let s = r.steps.get(&st.id);
            (ctx, notes, s.and_then(|s| s.feedback.clone()), s.map(|s| s.output.clone()).filter(|o| !o.is_empty()))
        };
        let mut prompt = st.instruction.clone();
        if !notes.is_empty() {
            prompt.push_str("\n\nNOTES FROM THE USER (follow them):\n");
            for n in &notes {
                prompt.push_str(&format!("- {n}\n"));
            }
        }
        if let (Some(fb), Some(prev)) = (&feedback, &previous) {
            prompt.push_str(&format!(
                "\n\nYOUR PREVIOUS ANSWER:\n{}\n\nTHE USER ASKED FOR THESE CHANGES:\n{fb}\n\nWrite the improved, complete answer.",
                clip(prev, 6000)
            ));
        }
        {
            let mut r = self.record.write().await;
            if let Some(s) = r.steps.get_mut(&st.id) {
                s.rounds = 0;
                s.review = None;
                s.output.clear();
                s.error = None;
                s.feedback = None;
            }
        }
        let max_rounds = st.max_rounds.unwrap_or(DEFAULT_REVIEW_ROUNDS).clamp(1, 5);
        let mut round = 0;
        let outcome: Result<(String, Option<String>), String> = loop {
            round += 1;
            let req = AgentRequest { prompt: prompt.clone(), context: ctx.clone(), workdir: self.workdir.clone(), ..Default::default() };
            let out = match self.registry.invoke(&st.agent, req).await {
                Ok(o) => o.output,
                Err(e) => break Err(format!("{e:#}")),
            };
            {
                let mut r = self.record.write().await;
                let kind = if round == 1 { "output" } else { "revision" };
                r.say(&st.agent, st.review_by.as_deref(), Some(&st.id), kind, &out);
                if let Some(s) = r.steps.get_mut(&st.id) {
                    s.rounds = round;
                    s.output = out.clone();
                }
            }
            let Some(reviewer) = st.review_by.clone().filter(|r| *r != st.agent) else { break Ok((out, None)) };
            if self.cancelled().await {
                break Ok((out, None));
            }
            if let Some(s) = self.record.write().await.steps.get_mut(&st.id) {
                s.status = StepStatus::Reviewing;
            }
            let review_req = AgentRequest {
                prompt: format!(
                    "TASK GIVEN TO AGENT '{}':\n{}\n\nITS ANSWER (round {round} of {max_rounds}):\n{}\n\nReview it.",
                    st.agent,
                    st.instruction,
                    clip(&out, 12000)
                ),
                system: Some(REVIEW_SYSTEM.into()),
                context: ctx.clone(),
                workdir: self.workdir.clone(),
                ..Default::default()
            };
            let review = match self.registry.invoke(&reviewer, review_req).await {
                Ok(o) => o.output,
                Err(e) => {
                    let mut r = self.record.write().await;
                    r.say("orchestrator", None, Some(&st.id), "system", &format!("Reviewer '{reviewer}' unavailable ({e:#}); keeping the author's answer."));
                    break Ok((out, Some("unavailable".into())));
                }
            };
            let ok = verdict(&review);
            self.record.write().await.say(&reviewer, Some(&st.agent), Some(&st.id), "review", &review);
            if ok {
                break Ok((out, Some("approved".into())));
            }
            if round >= max_rounds || self.cancelled().await {
                let mut r = self.record.write().await;
                r.say("orchestrator", None, Some(&st.id), "system", &format!("Review rounds used up ({max_rounds}); keeping the last revision. Retry the step to continue."));
                break Ok((out, Some("changes_requested".into())));
            }
            if let Some(s) = self.record.write().await.steps.get_mut(&st.id) {
                s.status = StepStatus::Running;
            }
            prompt = format!(
                "{}\n\nYOUR PREVIOUS ANSWER:\n{}\n\nREVIEW FROM '{reviewer}':\n{}\n\nRevise your answer to address the review. Reply with the complete improved answer.",
                st.instruction,
                clip(&out, 8000),
                clip(&review, 4000)
            );
        };
        let mut r = self.record.write().await;
        if let Some(s) = r.steps.get_mut(&st.id) {
            s.elapsed_ms = start.elapsed().as_millis();
            match outcome {
                Ok((out, review)) => {
                    s.status = StepStatus::Done;
                    s.output = out;
                    s.review = review;
                }
                Err(e) => {
                    s.status = StepStatus::Failed;
                    s.error = Some(e.clone());
                    r.say("orchestrator", None, Some(&st.id), "system", &format!("Step failed: {e}"));
                }
            }
        }
        r.wake();
    }
}

/// Run `plan` to completion without user interaction (CLI / MCP / tests).
pub async fn execute(plan: Plan, registry: Arc<AgentRegistry>, record: SharedTask, max_parallel: usize, workdir: Option<std::path::PathBuf>) {
    {
        let mut r = record.write().await;
        r.set_plan(plan);
        r.status = TaskStatus::Running;
    }
    drive(registry, record, max_parallel, workdir).await;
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
    let all_ok = !steps.is_empty() && steps.values().all(|s| s.status == StepStatus::Done || s.user_skipped);
    if record.read().await.status == TaskStatus::Cancelled {
        let mut r = record.write().await;
        r.answer = Some(format!("{concat}\n> Task cancelled."));
        r.synthesized_by = Some("concat".into());
        r.finished_at = Some(Utc::now());
        return;
    }
    let single = steps.len() == 1;

    let (answer, by) = match sentie {
        Some(rt) if !single && ok > 0 => {
            let prompt = format!(
                "Original task:\n{task}\n\nResults from the agents:\n\n{}\n\nWrite the final answer for the user: merge the results, keep concrete details (code, file names, decisions), and list any step that failed.",
                clip(&concat, 12000)
            );
            match rt.chat(Some("You are Sentie, the OrchestraAI orchestrator. Be concise and factual."), &prompt).await {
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
    if r.status == TaskStatus::Cancelled {
        return;
    }
    // the user re-opened a step while we were synthesizing: the executor runs again
    if r.steps.values().any(|s| !s.status.is_terminal()) {
        return;
    }
    r.say(&by, None, None, "answer", &answer);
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
        // asks for changes until the author's answer shows it was revised
        let mut rev = AgentConfig::new("reviewer", AgentKind::Process);
        rev.command = Some("sh".into());
        rev.args = vec!["-c".into(), "if grep -q 'REVIEW FROM'; then echo APPROVED; else echo 'CHANGES REQUESTED'; echo '1. add detail'; fi".into()];
        let mut slow = AgentConfig::new("slow", AgentKind::Process);
        slow.command = Some("sh".into());
        slow.args = vec!["-c".into(), "sleep 5; cat".into()];
        for c in [up, bad, rev, slow] {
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
            ..Default::default()
        }
    }

    fn plan_of(subtasks: Vec<planner::Subtask>) -> Plan {
        Plan { task: "t".into(), planner: "test".into(), rationale: String::new(), subtasks, fallback_reason: None }
    }

    fn known() -> BTreeSet<String> {
        ["upper", "broken", "reviewer", "slow"].iter().map(|s| s.to_string()).collect()
    }

    async fn wait_for(rec: &SharedTask, f: impl Fn(&TaskRecord) -> bool) {
        for _ in 0..200 {
            if f(&*rec.read().await) {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        panic!("condition not reached: {:?}", rec.read().await.steps);
    }

    #[tokio::test]
    async fn reviewer_requests_changes_then_approves() {
        let reg = registry().await;
        let mut a = st("a", "upper", &[]);
        a.review_by = Some("reviewer".into());
        let rec: SharedTask = Arc::new(RwLock::new(TaskRecord::new("t", "test")));
        execute(plan_of(vec![a]), reg, rec.clone(), 2, None).await;
        let r = rec.read().await;
        let s = &r.steps["a"];
        assert_eq!(s.status, StepStatus::Done);
        assert_eq!(s.rounds, 2, "author revised once");
        assert_eq!(s.review.as_deref(), Some("approved"));
        assert!(s.output.contains("REVIEW FROM 'REVIEWER'"), "revision saw the review: {}", s.output);
        let kinds: Vec<&str> = r.thread.iter().map(|m| m.kind.as_str()).collect();
        assert_eq!(kinds, vec!["output", "review", "revision", "review"]);
        assert_eq!(r.thread[1].from, "reviewer");
        assert_eq!(r.thread[1].to.as_deref(), Some("upper"));
    }

    #[tokio::test]
    async fn step_mode_waits_for_approval_and_retry_uses_feedback() {
        let reg = registry().await;
        let rec: SharedTask = Arc::new(RwLock::new(TaskRecord::new("t", "test")));
        {
            let mut r = rec.write().await;
            r.set_plan(plan_of(vec![st("a", "upper", &[]), st("b", "upper", &["a"])]));
            r.mode = RunMode::Step;
            r.status = TaskStatus::Running;
        }
        let h = tokio::spawn(drive(reg.clone(), rec.clone(), 2, None));
        wait_for(&rec, |r| r.steps["a"].status == StepStatus::Waiting).await;
        assert_eq!(rec.read().await.steps["b"].status, StepStatus::Pending, "b waits for a");
        {
            let mut r = rec.write().await;
            apply(&mut r, Action::Message { text: "be loud".into(), step: None }, &known()).unwrap();
            apply(&mut r, Action::ApproveStep { step: "a".into() }, &known()).unwrap();
            r.wake();
        }
        wait_for(&rec, |r| r.steps["b"].status == StepStatus::Waiting).await;
        assert!(rec.read().await.steps["a"].output.contains("BE LOUD"), "user note reached the agent");
        {
            let mut r = rec.write().await;
            apply(&mut r, Action::SkipStep { step: "b".into() }, &known()).unwrap();
            r.wake();
        }
        tokio::time::timeout(std::time::Duration::from_secs(5), h).await.unwrap().unwrap();
        synthesize(&rec, None, Vec::new()).await;
        assert_eq!(rec.read().await.status, TaskStatus::Done, "user-skipped steps do not fail the task");

        // retry a with feedback: a and its dependent b run again
        {
            let mut r = rec.write().await;
            r.mode = RunMode::Auto;
            apply(&mut r, Action::RetryStep { step: "a".into(), feedback: Some("shorter".into()) }, &known()).unwrap();
            assert_eq!(r.status, TaskStatus::Running);
            assert_eq!(r.steps["b"].status, StepStatus::Pending);
        }
        drive(reg, rec.clone(), 2, None).await;
        let r = rec.read().await;
        assert!(r.steps["a"].output.contains("THE USER ASKED FOR THESE CHANGES:\nSHORTER"), "{}", r.steps["a"].output);
        assert_eq!(r.steps["a"].attempts, 2);
        assert_eq!(r.steps["b"].status, StepStatus::Done);
    }

    #[tokio::test]
    async fn approve_plan_pause_and_cancel() {
        let reg = registry().await;
        let rec: SharedTask = Arc::new(RwLock::new(TaskRecord::new("t", "test")));
        {
            let mut r = rec.write().await;
            r.set_plan(plan_of(vec![st("a", "slow", &[]), st("b", "upper", &["a"])]));
            r.status = TaskStatus::AwaitingApproval;
        }
        let h = tokio::spawn(drive(reg, rec.clone(), 2, None));
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        assert_eq!(rec.read().await.steps["a"].status, StepStatus::Pending, "nothing runs before approval");
        {
            let mut r = rec.write().await;
            // edit the plan before approving: b now reviewed, a renamed
            apply(&mut r, Action::EditStep { step: "b".into(), patch: StepPatch { review_by: Some("reviewer".into()), ..Default::default() } }, &known()).unwrap();
            assert!(apply(&mut r, Action::EditStep { step: "b".into(), patch: StepPatch { agent: Some("ghost".into()), ..Default::default() } }, &known()).is_err());
            assert!(apply(&mut r, Action::EditStep { step: "a".into(), patch: StepPatch { depends_on: Some(vec!["b".into()]), ..Default::default() } }, &known()).is_err(), "cycle rejected");
            apply(&mut r, Action::ApprovePlan { mode: None }, &known()).unwrap();
            r.wake();
        }
        wait_for(&rec, |r| r.steps["a"].status == StepStatus::Running).await;
        {
            let mut r = rec.write().await;
            assert!(apply(&mut r, Action::EditStep { step: "a".into(), patch: StepPatch { title: Some("x".into()), ..Default::default() } }, &known()).is_err(), "running step is locked");
            apply(&mut r, Action::Pause, &known()).unwrap();
            apply(&mut r, Action::Cancel, &known()).unwrap();
            r.wake();
        }
        tokio::time::timeout(std::time::Duration::from_secs(3), h).await.expect("cancel stops the running step").unwrap();
        let r = rec.read().await;
        assert_eq!(r.status, TaskStatus::Cancelled);
        assert_eq!(r.steps["a"].status, StepStatus::Failed);
        assert_eq!(r.steps["b"].status, StepStatus::Skipped);
        assert_eq!(r.subtask("b").unwrap().review_by.as_deref(), Some("reviewer"));
    }

    #[test]
    fn verdicts() {
        assert!(verdict("APPROVED\nfine"));
        assert!(verdict("**Approved.**"));
        assert!(!verdict("CHANGES REQUESTED\n1. x"));
        assert!(!verdict("Looks mostly fine but APPROVED is not the first line"));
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
