//! # OrchestraAI
//!
//! A Hugging Face Spaces–style hub for AI agents that plugs into Kiro:
//!
//! * **One console for every agent** — Kiro (kiro-cli), Microsoft 365 Copilot
//!   in Teams (Graph Copilot Chat API + Teams webhooks), MCP servers, any
//!   OpenAI-compatible LLM, local processes, and ECC personas ([`agents`]).
//! * **Spaces** — each agent/app is a card folder with `space.toml` +
//!   `README.md`, startable/stoppable with live logs ([`spaces`]).
//! * **Sentie orchestrator** — the local `Sentie1.0-3B.F16.gguf` model (served
//!   by llama.cpp) plans and routes tasks across agents ([`orchestrator`]).
//! * **ECC harness** — ECC agents/commands/skills drive code review,
//!   debugging, agent evals, scaffolding and Kiro export ([`harness`]).
//! * **MCP server** — Kiro (or any MCP client) uses the hub as tools ([`mcp`]).

pub mod agents;
pub mod assistant;
pub mod autopilot;
pub mod config;
pub mod harness;
pub mod hub;
pub mod integrations;
pub mod mcp;
pub mod connections;
pub mod orchestrator;
pub mod secrets;
pub mod spaces;
pub mod usage;
pub mod web;
