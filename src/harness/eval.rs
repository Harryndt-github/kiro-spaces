//! Agent evaluation (after ECC's `agent-eval` skill): run the same task suite
//! against several hub agents, `trials` times each, and report pass rate,
//! latency and consistency.
//!
//! ```toml
//! name = "smoke"
//! trials = 2
//! [[cases]]
//! id = "fizzbuzz"
//! prompt = "Write fizzbuzz in Python"
//! expect_contains = ["def ", "Fizz"]
//! expect_regex = ["(?i)buzz"]
//! forbid_contains = ["I cannot"]
//! ```

use std::collections::BTreeMap;
use std::time::Instant;

use anyhow::Result;
use regex::Regex;
use serde::{Deserialize, Serialize};

use crate::agents::{AgentRegistry, AgentRequest};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EvalSuite {
    pub name: String,
    #[serde(default = "one")]
    pub trials: u32,
    #[serde(default)]
    pub system: Option<String>,
    pub cases: Vec<EvalCase>,
}

fn one() -> u32 {
    1
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EvalCase {
    pub id: String,
    pub prompt: String,
    #[serde(default)]
    pub expect_contains: Vec<String>,
    #[serde(default)]
    pub expect_regex: Vec<String>,
    #[serde(default)]
    pub forbid_contains: Vec<String>,
    #[serde(default)]
    pub max_ms: Option<u128>,
}

impl EvalCase {
    /// Returns failure reasons (empty = pass).
    pub fn check(&self, output: &str, elapsed_ms: u128) -> Vec<String> {
        let mut fails = Vec::new();
        let lower = output.to_lowercase();
        for c in &self.expect_contains {
            if !lower.contains(&c.to_lowercase()) {
                fails.push(format!("missing '{c}'"));
            }
        }
        for r in &self.expect_regex {
            match Regex::new(r) {
                Ok(re) if re.is_match(output) => {}
                Ok(_) => fails.push(format!("no match for /{r}/")),
                Err(e) => fails.push(format!("bad regex /{r}/: {e}")),
            }
        }
        for f in &self.forbid_contains {
            if lower.contains(&f.to_lowercase()) {
                fails.push(format!("forbidden '{f}'"));
            }
        }
        if let Some(m) = self.max_ms {
            if elapsed_ms > m {
                fails.push(format!("took {elapsed_ms}ms > {m}ms"));
            }
        }
        fails
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TrialResult {
    pub agent: String,
    pub case: String,
    pub trial: u32,
    pub passed: bool,
    pub elapsed_ms: u128,
    pub failures: Vec<String>,
    pub output_preview: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentScore {
    pub agent: String,
    pub runs: usize,
    pub passed: usize,
    pub pass_rate: f64,
    pub avg_ms: f64,
    /// Fraction of cases whose trials all agreed (all pass or all fail).
    pub consistency: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EvalReport {
    pub suite: String,
    pub scores: Vec<AgentScore>,
    pub trials: Vec<TrialResult>,
}

pub fn load_suite(text: &str) -> Result<EvalSuite> {
    Ok(toml::from_str(text)?)
}

pub async fn run(suite: &EvalSuite, agents: &[String], registry: &AgentRegistry) -> Result<EvalReport> {
    let mut trials = Vec::new();
    for agent in agents {
        for case in &suite.cases {
            for t in 0..suite.trials.max(1) {
                let start = Instant::now();
                let mut req = AgentRequest::text(case.prompt.clone());
                req.system = suite.system.clone();
                let res = registry.invoke(agent, req).await;
                let elapsed = start.elapsed().as_millis();
                let (passed, failures, preview) = match res {
                    Ok(r) => {
                        let f = case.check(&r.output, elapsed);
                        (f.is_empty(), f, r.output.chars().take(300).collect())
                    }
                    Err(e) => (false, vec![format!("error: {e:#}")], String::new()),
                };
                trials.push(TrialResult {
                    agent: agent.clone(),
                    case: case.id.clone(),
                    trial: t + 1,
                    passed,
                    elapsed_ms: elapsed,
                    failures,
                    output_preview: preview,
                });
            }
        }
    }
    let scores = agents.iter().map(|a| score(a, &trials)).collect();
    Ok(EvalReport { suite: suite.name.clone(), scores, trials })
}

fn score(agent: &str, trials: &[TrialResult]) -> AgentScore {
    let mine: Vec<_> = trials.iter().filter(|t| t.agent == agent).collect();
    let passed = mine.iter().filter(|t| t.passed).count();
    let runs = mine.len();
    let mut by_case: BTreeMap<&str, Vec<bool>> = BTreeMap::new();
    for t in &mine {
        by_case.entry(&t.case).or_default().push(t.passed);
    }
    let consistent = by_case.values().filter(|v| v.iter().all(|x| *x) || v.iter().all(|x| !*x)).count();
    AgentScore {
        agent: agent.into(),
        runs,
        passed,
        pass_rate: if runs == 0 { 0.0 } else { passed as f64 / runs as f64 },
        avg_ms: if runs == 0 { 0.0 } else { mine.iter().map(|t| t.elapsed_ms as f64).sum::<f64>() / runs as f64 },
        consistency: if by_case.is_empty() { 0.0 } else { consistent as f64 / by_case.len() as f64 },
    }
}

impl EvalReport {
    pub fn to_markdown(&self) -> String {
        let mut s = format!("## Agent eval: {}\n\n| Agent | Pass rate | Passed/Runs | Avg latency | Consistency |\n|---|---|---|---|---|\n", self.suite);
        for sc in &self.scores {
            s.push_str(&format!(
                "| {} | {:.0}% | {}/{} | {:.0} ms | {:.0}% |\n",
                sc.agent,
                sc.pass_rate * 100.0,
                sc.passed,
                sc.runs,
                sc.avg_ms,
                sc.consistency * 100.0
            ));
        }
        let fails: Vec<_> = self.trials.iter().filter(|t| !t.passed).collect();
        if !fails.is_empty() {
            s.push_str("\n### Failures\n\n");
            for t in fails {
                s.push_str(&format!("- `{}` / `{}` #{}: {}\n", t.agent, t.case, t.trial, t.failures.join("; ")));
            }
        }
        s
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agents::process::ProcessAgent;
    use crate::agents::AgentInfo;
    use crate::config::{AgentConfig, AgentKind};
    use std::sync::Arc;

    #[tokio::test]
    async fn scores_agents() {
        let reg = AgentRegistry::new();
        for (id, cmd) in [("echo", "cat"), ("silent", "true")] {
            let mut c = AgentConfig::new(id, AgentKind::Process);
            c.command = Some(cmd.into());
            let info = AgentInfo::from_config(&c, "test");
            reg.insert(Arc::new(ProcessAgent::new(c, info))).await;
        }
        let suite = load_suite(
            r#"
            name = "t"
            trials = 2
            [[cases]]
            id = "hello"
            prompt = "hello world"
            expect_contains = ["HELLO"]
            expect_regex = ["w.rld"]
            "#,
        )
        .unwrap();
        let r = run(&suite, &["echo".into(), "silent".into()], &reg).await.unwrap();
        assert_eq!(r.scores[0].pass_rate, 1.0);
        assert_eq!(r.scores[1].pass_rate, 0.0);
        assert_eq!(r.scores[1].consistency, 1.0);
        assert!(r.to_markdown().contains("| echo | 100%"));
    }
}
