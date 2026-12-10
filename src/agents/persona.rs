//! An ECC agent definition (e.g. `code-reviewer`, `build-error-resolver`)
//! running on top of another hub agent. This is how the ECC harness prompts
//! become first-class agents that the orchestrator can route work to.

use std::sync::{Arc, Weak};
use std::time::Instant;

use anyhow::{anyhow, Result};
use async_trait::async_trait;

use super::{Agent, AgentInfo, AgentRegistry, AgentRequest, AgentResponse, Health, HealthState};
use crate::config::AgentConfig;
use crate::harness::ecc::EccCatalog;

pub struct PersonaAgent {
    info: AgentInfo,
    backend: String,
    system: String,
    registry: Weak<AgentRegistry>,
}

impl PersonaAgent {
    pub fn from_config(
        cfg: &AgentConfig,
        mut info: AgentInfo,
        registry: Weak<AgentRegistry>,
        ecc: &EccCatalog,
    ) -> Result<Self> {
        let persona = cfg.persona.as_deref().ok_or_else(|| anyhow!("persona agent '{}' needs `persona`", cfg.id))?;
        let item = ecc
            .agent(persona)
            .ok_or_else(|| anyhow!("ECC agent '{persona}' not found in harness catalog"))?;
        let body = ecc.body(item)?;
        if info.description.is_empty() {
            info.description = item.description.clone();
        }
        let mut system = body;
        if let Some(extra) = &cfg.system_prompt {
            system.push_str("\n\n");
            system.push_str(extra);
        }
        Ok(Self {
            info,
            backend: cfg.backend.clone().unwrap_or_else(|| "sentie".into()),
            system,
            registry,
        })
    }

    pub fn new(info: AgentInfo, backend: String, system: String, registry: Weak<AgentRegistry>) -> Self {
        Self { info, backend, system, registry }
    }

    fn registry(&self) -> Result<Arc<AgentRegistry>> {
        self.registry.upgrade().ok_or_else(|| anyhow!("registry dropped"))
    }

    /// The configured backend, then the hub's fallback agents.
    async fn backends(&self) -> Vec<String> {
        let mut v = vec![self.backend.clone()];
        if let Some(reg) = self.registry.upgrade() {
            for id in reg.fallback_backends().await {
                if !v.contains(&id) && id != self.info.id {
                    v.push(id);
                }
            }
        }
        v
    }
}

#[async_trait]
impl Agent for PersonaAgent {
    fn info(&self) -> AgentInfo {
        self.info.clone()
    }

    async fn health(&self) -> Health {
        let Ok(reg) = self.registry() else { return Health::down("registry dropped") };
        let mut primary: Option<String> = None;
        for (n, id) in self.backends().await.iter().enumerate() {
            let detail = match reg.get(id).await {
                Some(b) => {
                    let h = b.health().await;
                    if h.state == HealthState::Up {
                        return Health::up(match primary {
                            None => format!("backend '{id}': {}", h.detail),
                            Some(p) => format!("backend '{}' unavailable ({p}) → using '{id}'", self.backend),
                        });
                    }
                    h.detail
                }
                None => "not registered".to_string(),
            };
            if n == 0 {
                primary = Some(detail);
            }
        }
        Health::down(format!("backend '{}': {} (no fallback available)", self.backend, primary.unwrap_or_default()))
    }

    async fn invoke(&self, mut req: AgentRequest) -> Result<AgentResponse> {
        let start = Instant::now();
        req.system = Some(match req.system.take() {
            Some(extra) => format!("{}\n\n{}", self.system, extra),
            None => self.system.clone(),
        });
        let reg = self.registry()?;
        let mut errors = Vec::new();
        for id in self.backends().await {
            if reg.get(&id).await.is_none() {
                continue;
            }
            match reg.invoke(&id, req.clone()).await {
                Ok(mut r) => {
                    r.agent_id = self.info.id.clone();
                    r.elapsed_ms = start.elapsed().as_millis();
                    r.usage = None; // already recorded under the backend agent
                    return Ok(r);
                }
                Err(e) => errors.push(format!("{id}: {e:#}")),
            }
        }
        Err(anyhow!("persona '{}': every backend failed — {}", self.info.id, errors.join("; ")))
    }
}
