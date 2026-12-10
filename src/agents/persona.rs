//! An ECC agent definition (e.g. `code-reviewer`, `build-error-resolver`)
//! running on top of another hub agent. This is how the ECC harness prompts
//! become first-class agents that the orchestrator can route work to.

use std::sync::{Arc, Weak};
use std::time::Instant;

use anyhow::{anyhow, Result};
use async_trait::async_trait;

use super::{Agent, AgentInfo, AgentRegistry, AgentRequest, AgentResponse, Health};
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
}

#[async_trait]
impl Agent for PersonaAgent {
    fn info(&self) -> AgentInfo {
        self.info.clone()
    }

    async fn health(&self) -> Health {
        let Ok(reg) = self.registry() else { return Health::down("registry dropped") };
        match reg.get(&self.backend).await {
            Some(b) => {
                let h = b.health().await;
                Health { state: h.state, detail: format!("backend '{}': {}", self.backend, h.detail) }
            }
            None => Health::down(format!("backend agent '{}' not registered", self.backend)),
        }
    }

    async fn invoke(&self, mut req: AgentRequest) -> Result<AgentResponse> {
        let start = Instant::now();
        req.system = Some(match req.system.take() {
            Some(extra) => format!("{}\n\n{}", self.system, extra),
            None => self.system.clone(),
        });
        let mut r = self.registry()?.invoke(&self.backend, req).await?;
        r.agent_id = self.info.id.clone();
        r.usage = None; // already recorded under the backend agent
        r.elapsed_ms = start.elapsed().as_millis();
        Ok(r)
    }
}
