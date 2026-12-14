//! Agent backed by a local executable. The prompt is written to stdin, or
//! substituted where an argument contains `{prompt}`.

use std::collections::BTreeMap;
use std::path::Path;
use std::process::Stdio;
use std::time::{Duration, Instant};

use anyhow::{anyhow, Context, Result};
use async_trait::async_trait;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;

use super::{strip_ansi, timeout_of, Agent, AgentInfo, AgentRequest, AgentResponse, Health};
use crate::config::AgentConfig;

#[derive(Debug, Clone)]
pub struct CommandOutput {
    pub code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
    pub timed_out: bool,
}

impl CommandOutput {
    pub fn success(&self) -> bool {
        self.code == Some(0) && !self.timed_out
    }
}

/// Run a command to completion with a timeout, capturing output.
pub async fn run_capture(
    program: &str,
    args: &[String],
    env: &BTreeMap<String, String>,
    workdir: Option<&Path>,
    stdin: Option<String>,
    timeout: Duration,
) -> Result<CommandOutput> {
    let resolved = resolve_program(program);
    let is_batch = Path::new(&resolved).extension().and_then(|e| e.to_str()).is_some_and(|e| e.eq_ignore_ascii_case("cmd") || e.eq_ignore_ascii_case("bat"));
    // Windows cannot pass line breaks to .cmd/.bat shims (npm-installed CLIs)
    let args: Vec<String> = if is_batch { args.iter().map(|a| a.replace("\r\n", " ").replace(['\n', '\r'], " ")).collect() } else { args.to_vec() };
    let mut cmd = Command::new(resolved);
    cmd.args(&args)
        .envs(env)
        .stdin(if stdin.is_some() { Stdio::piped() } else { Stdio::null() })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    if let Some(d) = workdir {
        cmd.current_dir(d);
    }
    let mut child = spawn_retrying(&mut cmd).with_context(|| format!("spawning '{program}'"))?;
    if let Some(input) = stdin {
        let mut si = child.stdin.take().ok_or_else(|| anyhow!("no stdin"))?;
        tokio::spawn(async move {
            let _ = si.write_all(input.as_bytes()).await;
            let _ = si.shutdown().await;
        });
    }
    let mut so = child.stdout.take().unwrap();
    let mut se = child.stderr.take().unwrap();
    let out_task = tokio::spawn(async move {
        let mut b = Vec::new();
        let _ = so.read_to_end(&mut b).await;
        b
    });
    let err_task = tokio::spawn(async move {
        let mut b = Vec::new();
        let _ = se.read_to_end(&mut b).await;
        b
    });
    let (code, timed_out) = match tokio::time::timeout(timeout, child.wait()).await {
        Ok(status) => (status?.code(), false),
        Err(_) => {
            let _ = child.kill().await;
            (None, true)
        }
    };
    let stdout = String::from_utf8_lossy(&out_task.await.unwrap_or_default()).into_owned();
    let stderr = String::from_utf8_lossy(&err_task.await.unwrap_or_default()).into_owned();
    Ok(CommandOutput { code, stdout, stderr, timed_out })
}

/// Spawn, retrying briefly on ETXTBSY: a just-written script can still be held
/// open for writing by a child forked concurrently by another thread.
fn spawn_retrying(cmd: &mut Command) -> std::io::Result<tokio::process::Child> {
    #[cfg_attr(not(unix), allow(unused_mut, unused_variables))]
    let mut attempt = 0;
    loop {
        match cmd.spawn() {
            #[cfg(unix)]
            Err(e) if e.raw_os_error() == Some(libc::ETXTBSY) && attempt < 10 => {
                attempt += 1;
                std::thread::sleep(Duration::from_millis(20 * attempt));
            }
            other => return other,
        }
    }
}

/// File names `program` may have on disk: on Windows also `program.exe`,
/// `program.cmd`, … (PATHEXT), since npm installs CLIs as `.cmd` shims.
fn candidates(program: &str) -> Vec<String> {
    let mut v = vec![program.to_string()];
    if cfg!(windows) && Path::new(program).extension().is_none() {
        let exts = std::env::var("PATHEXT").unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD".into());
        v = exts.split(';').filter(|e| !e.is_empty()).map(|e| format!("{program}{}", e.to_lowercase())).collect();
    }
    v
}

/// Locate an executable on PATH (or accept an explicit path).
pub fn which(program: &str) -> Option<std::path::PathBuf> {
    let p = Path::new(program);
    if p.components().count() > 1 {
        return candidates(program).into_iter().map(std::path::PathBuf::from).find(|c| c.is_file());
    }
    std::env::var_os("PATH").and_then(|paths| {
        std::env::split_paths(&paths).find_map(|d| candidates(program).into_iter().map(|n| d.join(n)).find(|c| c.is_file()))
    })
}

/// The program to spawn: on Windows the full path found on PATH (so `claude`
/// runs `claude.cmd`); elsewhere `program` unchanged.
pub fn resolve_program(program: &str) -> std::ffi::OsString {
    if cfg!(windows) {
        if let Some(p) = which(program) {
            return p.into_os_string();
        }
    }
    program.into()
}

pub struct ProcessAgent {
    cfg: AgentConfig,
    info: AgentInfo,
}

impl ProcessAgent {
    pub fn new(cfg: AgentConfig, info: AgentInfo) -> Self {
        Self { cfg, info }
    }
}

#[async_trait]
impl Agent for ProcessAgent {
    fn info(&self) -> AgentInfo {
        self.info.clone()
    }

    async fn health(&self) -> Health {
        match self.cfg.command.as_deref() {
            Some(c) if which(c).is_some() => {}
            Some(c) => return Health::down(format!("{c} not found on PATH")),
            None => return Health::down("no command configured"),
        }
        let Some((prog, args)) = self.cfg.health_command.as_deref().and_then(|v| v.split_first()) else {
            return Health::up(format!("{} found", self.cfg.command.as_deref().unwrap_or("")));
        };
        let out = match run_capture(prog, args, &self.cfg.env, None, None, std::time::Duration::from_secs(20)).await {
            Ok(o) => o,
            Err(e) => return Health::down(format!("{prog}: {e:#}")),
        };
        let text = strip_ansi(&format!("{}\n{}", out.stdout, out.stderr));
        let first = text.lines().map(str::trim).find(|l| l.chars().any(char::is_alphanumeric)).unwrap_or("").chars().take(160).collect::<String>();
        let expected = match self.cfg.health_expect.as_deref().map(regex::Regex::new) {
            None => true,
            Some(Ok(re)) => re.is_match(&text),
            Some(Err(e)) => return Health::down(format!("bad health_expect: {e}")),
        };
        if out.success() && expected && !out.timed_out {
            Health::up(format!("ready: {first}"))
        } else {
            Health::down(format!("not ready (sign in?): {first}"))
        }
    }

    async fn invoke(&self, req: AgentRequest) -> Result<AgentResponse> {
        let start = Instant::now();
        let program = self.cfg.command.as_deref().ok_or_else(|| anyhow!("no command configured"))?;
        let system = req.system.clone().or_else(|| self.cfg.system_prompt.clone()).unwrap_or_default();
        let sys_templated = self.cfg.args.iter().any(|a| a.contains("{system}"));
        let mut prompt = req.full_prompt();
        if !sys_templated && !system.trim().is_empty() {
            // CLIs without a system-prompt flag get the instructions inline.
            prompt = format!("{}\n\n---\n\n{prompt}", system.trim());
        }
        let templated = self.cfg.args.iter().any(|a| a.contains("{prompt}"));
        let args: Vec<String> = self
            .cfg
            .args
            .iter()
            .map(|a| a.replace("{system}", &system).replace("{prompt}", &prompt))
            .collect();
        let workdir = req.workdir.clone().or_else(|| self.cfg.workdir.clone());
        let out = run_capture(
            program,
            &args,
            &self.cfg.env,
            workdir.as_deref(),
            (!templated).then_some(prompt),
            timeout_of(&self.cfg, 300),
        )
        .await?;
        if out.timed_out {
            anyhow::bail!("{program} timed out");
        }
        if !out.success() {
            anyhow::bail!("{program} exited with {:?}: {}", out.code, out.stderr.trim());
        }
        let stdout = strip_ansi(out.stdout.trim());
        let parsed = match self.cfg.output_format.as_deref().unwrap_or("text") {
            "text" => None,
            "claude-json" => Some(crate::usage::parse_claude_json(&stdout)),
            "codex-jsonl" => Some(crate::usage::parse_codex_jsonl(&stdout)),
            "json" => Some(crate::usage::parse_generic_json(&stdout)),
            other => anyhow::bail!("unknown output_format '{other}' (text | claude-json | codex-jsonl | json)"),
        };
        let (output, usage) = match parsed {
            None => (stdout, None),
            Some(Some((text, usage))) => (text, Some(usage)),
            // Unexpected shape: keep the raw output rather than failing the step.
            Some(None) => (stdout, None),
        };
        Ok(AgentResponse { agent_id: self.info.id.clone(), output, elapsed_ms: start.elapsed().as_millis(), raw: None, usage })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::AgentKind;

    #[tokio::test]
    async fn process_agent_reads_stdin() {
        let mut cfg = AgentConfig::new("cat", AgentKind::Process);
        cfg.command = Some("cat".into());
        let info = AgentInfo::from_config(&cfg, "test");
        let a = ProcessAgent::new(cfg, info);
        let r = a.invoke(AgentRequest::text("hello")).await.unwrap();
        assert_eq!(r.output, "hello");
    }

    #[tokio::test]
    async fn process_agent_templates_args() {
        let mut cfg = AgentConfig::new("echo", AgentKind::Process);
        cfg.command = Some("echo".into());
        cfg.args = vec!["got:{prompt}".into()];
        let info = AgentInfo::from_config(&cfg, "test");
        let r = ProcessAgent::new(cfg, info).invoke(AgentRequest::text("x")).await.unwrap();
        assert_eq!(r.output, "got:x");
    }

    #[tokio::test]
    async fn timeout_is_enforced() {
        let out = run_capture("sleep", &["5".into()], &BTreeMap::new(), None, None, Duration::from_millis(200))
            .await
            .unwrap();
        assert!(out.timed_out);
    }

    fn sh_agent(script: &str, health: Option<(&str, &str)>) -> ProcessAgent {
        let mut cfg = AgentConfig::new("sh", AgentKind::Process);
        cfg.command = Some("sh".into());
        cfg.args = vec!["-c".into(), script.into()];
        if let Some((cmd, expect)) = health {
            cfg.health_command = Some(vec!["sh".into(), "-c".into(), cmd.into()]);
            cfg.health_expect = (!expect.is_empty()).then(|| expect.to_string());
        }
        let info = AgentInfo::from_config(&cfg, "test");
        ProcessAgent::new(cfg, info)
    }

    #[tokio::test]
    async fn health_command_and_expectation() {
        use crate::agents::HealthState;
        let ok = sh_agent("cat", Some((r#"echo '{"loggedIn": true}'"#, r#""loggedIn":\s*true"#)));
        assert_eq!(ok.health().await.state, HealthState::Up);
        let out = sh_agent("cat", Some((r#"echo '{"loggedIn": false}'"#, r#""loggedIn":\s*true"#)));
        assert_eq!(out.health().await.state, HealthState::Down);
        let fail = sh_agent("cat", Some(("echo Not logged in; exit 1", "")));
        let h = fail.health().await;
        assert_eq!(h.state, HealthState::Down);
        assert!(h.detail.contains("Not logged in"), "{}", h.detail);
    }

    #[tokio::test]
    async fn system_prompt_inline_or_templated() {
        let req = AgentRequest { prompt: "TASK".into(), system: Some("RULES".into()), ..Default::default() };
        let inline = sh_agent("cat", None).invoke(req.clone()).await.unwrap().output;
        assert_eq!(inline, "RULES\n\n---\n\nTASK");
        let mut cfg = AgentConfig::new("t", AgentKind::Process);
        cfg.command = Some("sh".into());
        cfg.args = vec!["-c".into(), "printf '%s|' \"$0\"; cat".into(), "{system}".into()];
        let a = ProcessAgent::new(cfg.clone(), AgentInfo::from_config(&cfg, "test"));
        assert_eq!(a.invoke(req).await.unwrap().output, "RULES|TASK");
    }
}
