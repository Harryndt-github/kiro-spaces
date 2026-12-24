use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{bail, Result};
use clap::{Parser, Subcommand};
use kiro_spaces::agents::AgentRequest;
use kiro_spaces::config::HubConfig;
use kiro_spaces::harness::ecc::{self, EccCatalog, EccKind};
use kiro_spaces::harness::{kiro_export, review::Verdict, scaffold};
use kiro_spaces::hub::{DebugParams, Hub, HubMcp, ReviewParams};
use kiro_spaces::mcp::server::McpServer;

#[derive(Parser)]
#[command(name = "kspaces", version, about = "OrchestraAI — agent hub for Kiro, Teams Copilot and MCP agents, orchestrated by Sentie 1.0 3B, with the ECC harness")]
struct Cli {
    /// Path to kspaces.toml (default: ./kspaces.toml if present)
    #[arg(long, short, global = true, env = "KSPACES_CONFIG")]
    config: Option<PathBuf>,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Write an example kspaces.toml and spaces/ folder
    Init {
        #[arg(long)]
        force: bool,
    },
    /// Run the web console, REST API and MCP HTTP endpoint (/mcp)
    Serve {
        #[arg(long)]
        bind: Option<String>,
    },
    /// Run as an MCP server on stdio (for .kiro/settings/mcp.json)
    Mcp,
    /// List agents
    Agents {
        #[arg(long)]
        health: bool,
    },
    /// Send one prompt to one agent
    Ask { agent: String, prompt: Vec<String> },
    /// List the model ids an API agent (claude, openai, gemini) can use
    Models { agent: String },
    /// List an MCP agent's tools with their argument schemas
    Tools { agent: String },
    /// Tokens, calls and remaining budget per agent
    Usage {
        /// Also run each agent's quota_command (e.g. `nlm usage`)
        #[arg(long)]
        quota: bool,
        #[arg(long)]
        json: bool,
    },
    /// Show how Sentie would split and route a task
    Plan { task: Vec<String> },
    /// Plan, run across agents and print the merged answer
    Run {
        task: Vec<String>,
        /// Restrict to these agent ids (comma separated)
        #[arg(long, value_delimiter = ',')]
        agents: Vec<String>,
        #[arg(long)]
        notify_teams: bool,
        #[arg(long)]
        json: bool,
    },
    /// Autopilot: an agent operates a web browser to do the task (asks you in
    /// the terminal before risky actions)
    Autopilot {
        task: Vec<String>,
        /// Page to open first
        #[arg(long)]
        url: Option<String>,
        /// Agent that decides each action (default autopilot.brain)
        #[arg(long)]
        brain: Option<String>,
        #[arg(long)]
        max_steps: Option<u32>,
        /// Run a saved recipe instead of a free task
        #[arg(long)]
        recipe: Option<String>,
        /// Recipe parameter, e.g. --param item=kettle (repeatable)
        #[arg(long = "param")]
        params: Vec<String>,
        /// Show / hide the browser window
        #[arg(long, conflicts_with = "hidden")]
        show: bool,
        #[arg(long)]
        hidden: bool,
        /// Approve risky actions without asking
        #[arg(long)]
        yes: bool,
        #[arg(long)]
        json: bool,
    },
    /// ECC code review of uncommitted changes (exit 2 on Block)
    Review {
        #[arg(long)]
        path: Option<String>,
        #[arg(long)]
        base: Option<String>,
        #[arg(long)]
        no_llm: bool,
        #[arg(long)]
        backend: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Run a build/test command and get an ECC build-error-resolver fix plan
    Debug {
        command: Vec<String>,
        #[arg(long)]
        path: Option<String>,
        #[arg(long)]
        no_llm: bool,
        #[arg(long)]
        backend: Option<String>,
    },
    /// Evaluate agents on a TOML suite
    Eval {
        suite: String,
        #[arg(long, value_delimiter = ',', required = true)]
        agents: Vec<String>,
    },
    /// Scaffold a new Space (openai | mcp | process | persona | app)
    New {
        id: String,
        #[arg(long, short, default_value = "process")]
        template: String,
        /// ECC agent for --template persona
        #[arg(long)]
        persona: Option<String>,
    },
    /// List Spaces
    Spaces,
    /// ECC harness catalog
    Ecc {
        #[command(subcommand)]
        cmd: EccCmd,
    },
    /// Kiro integration
    Kiro {
        #[command(subcommand)]
        cmd: KiroCmd,
    },
    /// Sentie orchestrator model server
    Orchestrator {
        #[command(subcommand)]
        cmd: OrchCmd,
    },
}

#[derive(Subcommand)]
enum EccCmd {
    /// List agents/commands/skills
    List {
        kind: Option<String>,
        #[arg(long, short)]
        query: Option<String>,
    },
    /// Print one item
    Show { kind: String, name: String },
    /// Clone or update https://github.com/affaan-m/ECC
    Sync {
        #[arg(long, default_value = "vendor/ECC")]
        dest: PathBuf,
    },
}

#[derive(Subcommand)]
enum KiroCmd {
    /// Write .kiro/settings/mcp.json, steering, custom agents and hooks
    Export {
        #[arg(long, default_value = ".")]
        target: PathBuf,
        /// Register the running hub by URL (e.g. http://127.0.0.1:7860/mcp) instead of stdio
        #[arg(long)]
        remote: Option<String>,
        #[arg(long)]
        no_hooks: bool,
    },
}

#[derive(Subcommand)]
enum OrchCmd {
    Status,
    /// Start llama-server with the Sentie GGUF and wait until ready
    Start,
}

const EXAMPLE_CONFIG: &str = include_str!("../kspaces.example.toml");

#[tokio::main]
async fn main() -> Result<()> {
    // logs always go to stderr: stdout is the MCP channel in `kspaces mcp`
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::try_from_env("KSPACES_LOG").unwrap_or_else(|_| "kiro_spaces=info,warn".into()))
        .with_writer(std::io::stderr)
        .init();
    let cli = Cli::parse();
    // Plain CLI commands should exit quietly when piped into `head`; long-running
    // servers keep Rust's default (SIGPIPE ignored, EPIPE returned as an error).
    #[cfg(unix)]
    if !matches!(cli.cmd, Cmd::Serve { .. } | Cmd::Mcp) {
        // SAFETY: called once at startup, before any other thread writes to stdout.
        unsafe {
            libc::signal(libc::SIGPIPE, libc::SIG_DFL);
        }
    }

    if let Cmd::Init { force } = &cli.cmd {
        let p = cli.config.clone().unwrap_or_else(|| "kspaces.toml".into());
        if p.exists() && !force {
            bail!("{} exists (use --force)", p.display());
        }
        std::fs::write(&p, EXAMPLE_CONFIG)?;
        std::fs::create_dir_all("spaces")?;
        std::fs::create_dir_all("models")?;
        println!("wrote {}; put Sentie1.0-3B.F16.gguf in ./models/ and run `kspaces serve`", p.display());
        return Ok(());
    }
    if let Cmd::Ecc { cmd: EccCmd::Sync { dest } } = &cli.cmd {
        print!("{}", ecc::sync(dest).await?);
        println!("ECC synced to {} — set harness.ecc_path = \"{}\" in kspaces.toml", dest.display(), dest.display());
        return Ok(());
    }

    let mut cfg = HubConfig::load(cli.config.as_deref())?;
    if let Cmd::Autopilot { show, hidden, yes, .. } = &cli.cmd {
        if *show {
            cfg.autopilot.headless = Some(false);
        }
        if *hidden {
            cfg.autopilot.headless = Some(true);
        }
        if *yes {
            cfg.autopilot.approve_sensitive = false;
        }
    }
    if let Cmd::New { id, template, persona } = &cli.cmd {
        let t = scaffold::Template::parse(template).ok_or_else(|| anyhow::anyhow!("unknown template '{template}'"))?;
        let dir = scaffold::create(&cfg.resolve(&cfg.server.spaces_dir), id, t, persona.as_deref())?;
        println!("created {}", dir.display());
        return Ok(());
    }

    let hub = Hub::new(cfg).await?;
    let result = dispatch(cli.cmd, hub.clone()).await;
    hub.shutdown().await;
    result
}

async fn dispatch(cmd: Cmd, hub: Arc<Hub>) -> Result<()> {
    match cmd {
        Cmd::Init { .. } | Cmd::New { .. } => unreachable!(),
        Cmd::Serve { bind } => {
            let bind = bind.unwrap_or_else(|| hub.cfg.server.bind.clone());
            hub.autostart_spaces().await;
            let app = kiro_spaces::web::router(hub.clone());
            let listener = tokio::net::TcpListener::bind(&bind).await?;
            eprintln!("OrchestraAI console: http://{bind}   MCP: http://{bind}/mcp");
            axum::serve(listener, app)
                .with_graceful_shutdown(async {
                    // Ctrl-C, or SIGTERM from `kill` / a service manager: shut down
                    // cleanly so the Autopilot browser and Space apps are closed.
                    #[cfg(unix)]
                    {
                        let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).expect("SIGTERM handler");
                        tokio::select! {
                            _ = tokio::signal::ctrl_c() => {}
                            _ = term.recv() => {}
                        }
                    }
                    #[cfg(not(unix))]
                    let _ = tokio::signal::ctrl_c().await;
                })
                .await?;
        }
        Cmd::Mcp => {
            McpServer::new(Arc::new(HubMcp(hub.clone()))).serve_stdio().await?;
        }
        Cmd::Agents { health } => {
            match &hub.cfg.source {
                Some(p) => eprintln!("config: {}", p.display()),
                None => eprintln!("config: none found — using built-in defaults (run `kspaces init` or copy kspaces.example.toml to kspaces.toml)"),
            }
            for a in hub.registry.list().await {
                let h = if health {
                    match hub.registry.get(&a.id).await {
                        Some(ag) => {
                            let h = ag.health().await;
                            format!("  [{:?}] {}", h.state, h.detail)
                        }
                        None => String::new(),
                    }
                } else {
                    String::new()
                };
                println!("{} {:<24} {:<14} {:<10} [{}]{}", a.emoji, a.id, a.kind, a.source, a.capabilities.join(","), h);
            }
        }
        Cmd::Ask { agent, prompt } => {
            let r = hub.registry.invoke(&agent, AgentRequest::text(prompt.join(" "))).await?;
            println!("{}", r.output);
        }
        Cmd::Usage { quota, json } => {
            let rep = hub.usage_report().await;
            if json {
                println!("{}", serde_json::to_string_pretty(&rep)?);
                return Ok(());
            }
            let k = |n: u64| match n {
                n if n >= 1_000_000 => format!("{:.1}M", n as f64 / 1e6),
                n if n >= 10_000 => format!("{:.1}k", n as f64 / 1e3),
                n => n.to_string(),
            };
            println!("{:<24} {:>12} {:>12} {:>12} {:>9}  remaining / status", "agent", "calls 5h", "tokens 24h", "tokens 30d", "USD 30d");
            for u in &rep {
                let mut notes: Vec<String> =
                    u.remaining.iter().map(|r| format!("{}: {} of {}", r.label, k(r.remaining as u64), k(r.limit as u64))).collect();
                if let Some(l) = &u.limits {
                    if let (Some(rem), Some(lim)) = (l.tokens_remaining, l.tokens_limit) {
                        notes.push(format!("API tokens/min: {} of {}", k(rem), k(lim)));
                    }
                }
                if let Some(x) = &u.exhausted {
                    notes.push(format!("⛔ {x}"));
                }
                println!(
                    "{:<24} {:>12} {:>12} {:>12} {:>9.2}  {}",
                    u.agent,
                    u.last_5h.calls,
                    k(u.last_24h.tokens),
                    k(u.last_30d.tokens),
                    u.last_30d.cost_usd,
                    notes.join(" · ")
                );
            }
            if quota {
                for u in rep.iter().filter(|u| u.has_quota_command) {
                    println!("\n── {} (provider quota) ──", u.agent);
                    match hub.usage.provider_quota(&u.agent).await {
                        Ok(t) => println!("{t}"),
                        Err(e) => println!("error: {e:#}"),
                    }
                }
            }
        }
        Cmd::Tools { agent } => {
            let a = hub.registry.get(&agent).await.ok_or_else(|| anyhow::anyhow!("no agent '{agent}'"))?;
            for t in a.tools().await? {
                let props = t.input_schema["properties"].as_object().map(|p| p.keys().cloned().collect::<Vec<_>>().join(", ")).unwrap_or_default();
                let req = t.input_schema["required"].as_array().map(|r| r.iter().filter_map(|x| x.as_str()).collect::<Vec<_>>().join(", ")).unwrap_or_default();
                println!("{}\n    args: {props}\n    required: {req}\n    {}", t.name, t.description.chars().take(160).collect::<String>());
            }
        }
        Cmd::Models { agent } => {
            let a = hub.registry.get(&agent).await.ok_or_else(|| anyhow::anyhow!("no agent '{agent}'"))?;
            for id in a.models().await? {
                println!("{id}");
            }
        }
        Cmd::Plan { task } => {
            let p = hub.plan(&task.join(" "), None).await;
            println!("{}", serde_json::to_string_pretty(&p)?);
        }
        Cmd::Run { task, agents, notify_teams, json } => {
            let only = (!agents.is_empty()).then_some(agents);
            let rec = hub.submit(&task.join(" "), "cli", only, true, notify_teams).await;
            let r = rec.read().await;
            if json {
                println!("{}", serde_json::to_string_pretty(&*r)?);
            } else {
                println!("{}", r.to_markdown());
            }
        }
        Cmd::Autopilot { task, url, brain, max_steps, recipe, params, json, .. } => {
            use kiro_spaces::autopilot::{Control, RunStatus, StartRun};
            let run = match recipe {
                Some(name) => {
                    let p = params.iter().filter_map(|kv| kv.split_once('=')).map(|(k, v)| (k.trim().to_string(), v.trim().to_string())).collect();
                    hub.autopilot_recipe(&name, &p, brain).await?
                }
                None => hub.autopilot_start(StartRun { task: task.join(" "), brain, start_url: url, max_steps, recipe: None }).await?,
            };
            let id = run.read().await.id.to_string();
            {
                let r = run.read().await;
                eprintln!("autopilot run {id} · brain {} · {}", r.brain, if hub.autopilot.headless() { "hidden browser" } else { "browser window" });
            }
            let mut printed = 0;
            let ask = |q: &str| -> String {
                use std::io::Write;
                eprint!("{q} ");
                let _ = std::io::stderr().flush();
                let mut line = String::new();
                let _ = std::io::stdin().read_line(&mut line);
                line.trim().to_string()
            };
            loop {
                let r = run.read().await.clone();
                for st in &r.steps[printed..] {
                    let mark = if st.ok { "✓" } else { "✗" };
                    eprintln!("{mark} {:>2}. {} — {}", st.n, st.action, st.result.chars().take(160).collect::<String>());
                    if !st.thought.is_empty() {
                        eprintln!("      {}", st.thought);
                    }
                }
                printed = r.steps.len();
                match r.status {
                    RunStatus::AwaitingApproval => {
                        let p = r.pending.clone().unwrap();
                        let a = ask(&format!("⚠  Autopilot wants to {} [{}]. Allow? (y = yes, anything else = no, text = reason)", p.reason, p.target));
                        let c = if a.eq_ignore_ascii_case("y") || a.eq_ignore_ascii_case("yes") { Control::Approve } else { Control::Deny { note: Some(if a.eq_ignore_ascii_case("n") { String::new() } else { a }) } };
                        hub.autopilot.control(&id, c).await?;
                    }
                    RunStatus::AwaitingInput => {
                        let a = ask(&format!("?  {}", r.question.clone().unwrap_or_default()));
                        hub.autopilot.control(&id, Control::Reply { text: a }).await?;
                    }
                    s if s.is_finished() => {
                        if json {
                            println!("{}", serde_json::to_string_pretty(&serde_json::json!({"run_id": r.id, "status": r.status, "answer": r.answer, "data": r.data, "error": r.error, "url": r.url}))?);
                        } else {
                            println!("{:?}: {}", r.status, r.answer.clone().or(r.error.clone()).unwrap_or_default());
                            if r.data.as_object().is_some_and(|o| !o.is_empty()) {
                                println!("{}", serde_json::to_string_pretty(&r.data)?);
                            }
                        }
                        if r.status != RunStatus::Done {
                            anyhow::bail!("autopilot run {:?}", r.status);
                        }
                        break;
                    }
                    _ => {}
                }
                tokio::time::sleep(std::time::Duration::from_millis(250)).await;
            }
        }
        Cmd::Review { path, base, no_llm, backend, json } => {
            let r = hub.review(ReviewParams { path, base, diff: None, llm: Some(!no_llm), backend }).await?;
            if json {
                println!("{}", serde_json::to_string_pretty(&r)?);
            } else {
                println!("{}", r.to_markdown());
            }
            if r.verdict == Verdict::Block {
                std::process::exit(2);
            }
        }
        Cmd::Debug { command, path, no_llm, backend } => {
            let r = hub.debug(DebugParams { command: command.join(" "), path, llm: Some(!no_llm), backend, timeout_secs: None }).await?;
            println!("{}", r.to_markdown());
            if !r.success {
                std::process::exit(1);
            }
        }
        Cmd::Eval { suite, agents } => {
            println!("{}", hub.eval(&suite, &agents).await?.to_markdown());
        }
        Cmd::Spaces => {
            for s in hub.spaces.list().await {
                println!("{} {:<20} {:<8} {:?} {}", s.meta.emoji, s.meta.id, s.meta.sdk, s.status, s.meta.description);
            }
        }
        Cmd::Ecc { cmd } => {
            let ecc: Arc<EccCatalog> = hub.ecc().await;
            match cmd {
                EccCmd::List { kind, query } => {
                    let k = kind.as_deref().and_then(EccKind::parse);
                    println!("source: {}  {:?}", ecc.root.as_ref().map(|p| p.display().to_string()).unwrap_or_else(|| "bundled".into()), ecc.counts());
                    for i in ecc.search(k, query.as_deref()) {
                        let d: String = i.description.chars().take(100).collect();
                        println!("{:<8} {:<32} {}", format!("{:?}", i.kind).to_lowercase(), i.name, d);
                    }
                }
                EccCmd::Show { kind, name } => {
                    let k = EccKind::parse(&kind).ok_or_else(|| anyhow::anyhow!("kind: agent|command|skill"))?;
                    let item = ecc.get(k, &name).ok_or_else(|| anyhow::anyhow!("not found"))?;
                    println!("{}", ecc.body(item)?);
                }
                EccCmd::Sync { .. } => unreachable!(),
            }
        }
        Cmd::Kiro { cmd: KiroCmd::Export { target, remote, no_hooks } } => {
            let cfg_path = hub.cfg.base_dir.join("kspaces.toml");
            let opts = kiro_export::ExportOptions {
                target,
                remote_url: remote,
                binary: std::env::current_exe()?,
                config: cfg_path.exists().then_some(cfg_path),
                personas: hub.cfg.harness.personas.clone(),
                hooks: !no_hooks,
            };
            let r = kiro_export::export(&opts, &*hub.ecc().await)?;
            for w in r.written {
                println!("wrote {w}");
            }
        }
        Cmd::Orchestrator { cmd } => match cmd {
            OrchCmd::Status => println!("{}", serde_json::to_string_pretty(&hub.sentie.status().await)?),
            OrchCmd::Start => {
                hub.sentie.ensure_started().await?;
                println!("Sentie ready at {}", hub.sentie.endpoint());
            }
        },
    }
    Ok(())
}
