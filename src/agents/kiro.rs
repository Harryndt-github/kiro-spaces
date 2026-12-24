//! Kiro agent, driven headlessly through the Kiro CLI:
//!
//! ```text
//! kiro-cli chat --no-interactive --trust-all-tools [--agent <name>] "<prompt>"
//! ```
//!
//! Kiro is itself an MCP client, so a task routed here can use every MCP
//! server configured in `.kiro/settings/mcp.json` — including this hub (see
//! `kspaces kiro export`).

use std::time::Instant;

use anyhow::Result;
use async_trait::async_trait;

use super::process::{run_capture, which};
use super::{strip_ansi, timeout_of, Agent, AgentInfo, AgentRequest, AgentResponse, Health};
use crate::config::AgentConfig;

pub const DEFAULT_KIRO_BIN: &str = "kiro-cli";

pub struct KiroAgent {
    cfg: AgentConfig,
    info: AgentInfo,
}

impl KiroAgent {
    pub fn new(cfg: AgentConfig, info: AgentInfo) -> Self {
        Self { cfg, info }
    }

    fn program(&self) -> String {
        self.cfg.command.clone().unwrap_or_else(|| DEFAULT_KIRO_BIN.into())
    }

    /// Arguments for one non-interactive turn.
    pub fn build_args(&self, prompt: &str) -> Vec<String> {
        let mut args = if self.cfg.args.is_empty() {
            vec!["chat".into(), "--no-interactive".into(), "--trust-all-tools".into()]
        } else {
            self.cfg.args.clone()
        };
        if let Some(a) = &self.cfg.kiro_agent {
            args.push("--agent".into());
            args.push(a.clone());
        }
        args.push(prompt.to_string());
        args
    }
}

#[async_trait]
impl Agent for KiroAgent {
    fn info(&self) -> AgentInfo {
        self.info.clone()
    }

    async fn health(&self) -> Health {
        let p = self.program();
        let Some(path) = which(&p) else {
            return Health::down(format!("'{p}' not on PATH — install Kiro CLI (https://kiro.dev/cli)"));
        };
        // `kiro-cli whoami` tells whether (and as whom) the CLI is signed in.
        match run_capture(&p, &["whoami".to_string()], &self.cfg.env, None, None, std::time::Duration::from_secs(6)).await {
            Ok(o) if o.success() => {
                let who = strip_ansi(o.stdout.trim()).lines().map(str::trim).filter(|l| !l.is_empty()).take(2).collect::<Vec<_>>().join(" · ");
                Health::up(if who.is_empty() { format!("{} at {}", p, path.display()) } else { format!("signed in: {who}") })
            }
            Ok(o) if !o.timed_out => Health::down(format!(
                "not signed in ({}): Connections → Kiro → Sign in",
                strip_ansi(if o.stderr.trim().is_empty() { o.stdout.trim() } else { o.stderr.trim() }).lines().next().unwrap_or("whoami failed")
            )),
            _ => Health::up(format!("{} at {} (sign-in not checked)", p, path.display())),
        }
    }

    async fn invoke(&self, req: AgentRequest) -> Result<AgentResponse> {
        let start = Instant::now();
        let mut prompt = req.full_prompt();
        if let Some(sys) = req.system.as_ref().or(self.cfg.system_prompt.as_ref()) {
            prompt = format!("{sys}\n\n---\n\n{prompt}");
        }
        let program = self.program();
        let workdir = req.workdir.clone().or_else(|| self.cfg.workdir.clone());
        let out = run_capture(
            &program,
            &self.build_args(&prompt),
            &self.cfg.env,
            workdir.as_deref(),
            None,
            timeout_of(&self.cfg, 900),
        )
        .await?;
        if out.timed_out {
            anyhow::bail!("kiro-cli timed out");
        }
        if !out.success() {
            anyhow::bail!("kiro-cli exited with {:?}: {}", out.code, strip_ansi(out.stderr.trim()));
        }
        Ok(AgentResponse {
            agent_id: self.info.id.clone(),
            output: strip_ansi(out.stdout.trim()),
            elapsed_ms: start.elapsed().as_millis(),
            raw: None,
            usage: None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::AgentKind;

    #[test]
    fn builds_noninteractive_args() {
        let mut cfg = AgentConfig::new("kiro", AgentKind::KiroCli);
        cfg.kiro_agent = Some("ecc-code-reviewer".into());
        let info = AgentInfo::from_config(&cfg, "test");
        let a = KiroAgent::new(cfg, info);
        assert_eq!(
            a.build_args("hi"),
            vec!["chat", "--no-interactive", "--trust-all-tools", "--agent", "ecc-code-reviewer", "hi"]
        );
    }

    #[tokio::test]
    async fn runs_a_fake_kiro_binary() {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("kiro-cli");
        std::fs::write(&bin, "#!/bin/sh\nfor last; do :; done\nprintf '\\033[1mKIRO:\\033[0m %s' \"$last\"\n").unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        let mut cfg = AgentConfig::new("kiro", AgentKind::KiroCli);
        cfg.command = Some(bin.to_string_lossy().into());
        let info = AgentInfo::from_config(&cfg, "test");
        let a = KiroAgent::new(cfg, info);
        assert_eq!(a.health().await.state, super::super::HealthState::Up);
        let r = a.invoke(AgentRequest::text("write a spec")).await.unwrap();
        assert_eq!(r.output, "KIRO: write a spec");
    }
}
