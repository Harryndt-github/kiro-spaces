//! Connections: sign in to providers from the web console.
//!
//! Subscription CLIs (Claude Code, Codex, Antigravity, NotebookLM) keep their
//! own login on this machine (keychain / config dir), so one sign-in lasts
//! until it expires. This module runs a CLI's login command for the user and
//! streams its output (including the browser link), or opens a terminal for
//! CLIs that only sign in interactively. API-key agents get their key from the
//! secret store (see [`crate::secrets`]).

use std::collections::BTreeMap;
use std::process::Stdio;
use std::sync::Arc;

use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use serde::Serialize;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::Mutex;

use crate::config::{AgentConfig, AgentKind};

/// How an agent authenticates.
#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum AuthMethod {
    /// A CLI signed in with the user's subscription.
    Subscription,
    /// An API key (saved in the console or from the environment).
    ApiKey,
    /// Microsoft Entra ID token (Copilot through Graph).
    Microsoft,
    /// A browser profile signed in to the provider's web app (Copilot chat).
    Browser,
    /// Nothing to sign in to.
    None,
}

#[derive(Debug, Clone, Serialize)]
pub struct LoginSpec {
    pub command: Vec<String>,
    /// The CLI signs in only from an interactive terminal (a TUI).
    pub terminal: bool,
}

/// What signs this agent in, if anything.
pub fn login_spec(cfg: &AgentConfig) -> Option<LoginSpec> {
    if let Some(c) = cfg.login_command.clone().filter(|c| !c.is_empty()) {
        let terminal = c.len() == 1;
        return Some(LoginSpec { command: c, terminal });
    }
    let program = cfg.command.as_deref().or(match cfg.kind {
        AgentKind::KiroCli => Some("kiro-cli"),
        _ => None,
    })?;
    let base = std::path::Path::new(program).file_stem()?.to_str()?.to_lowercase();
    let (command, terminal): (Vec<&str>, bool) = match base.as_str() {
        "claude" => (vec![program, "auth", "login"], false),
        "codex" => (vec![program, "login"], false),
        "agy" | "antigravity" => (vec![program], true),
        "gemini" => (vec![program], true),
        "notebooklm-mcp" | "nlm" => (vec!["nlm", "login"], false),
        "kiro-cli" | "kiro" => {
            if let Some(url) = cfg.kiro_start_url.as_deref().filter(|u| !u.trim().is_empty()) {
                // Kiro Enterprise / Pro: IAM Identity Center with a device code,
                // so the sign-in link and code show up in the console.
                let region = cfg.kiro_region.clone().filter(|r| !r.trim().is_empty()).unwrap_or_else(|| "us-east-1".into());
                let command = vec![program.to_string(), "login".into(), "--license".into(), "pro".into(), "--identity-provider".into(), url.trim().to_string(), "--region".into(), region.trim().to_string(), "--use-device-flow".into()];
                return Some(LoginSpec { command, terminal: false });
            }
            (vec![program, "login"], false)
        }
        "gh" => (vec![program, "auth", "login", "--web"], false),
        _ => return None,
    };
    Some(LoginSpec { command: command.into_iter().map(String::from).collect(), terminal })
}

pub fn auth_method(cfg: &AgentConfig) -> AuthMethod {
    match cfg.kind {
        AgentKind::Anthropic | AgentKind::Openai | AgentKind::Gemini => AuthMethod::ApiKey,
        AgentKind::CopilotTeams if crate::agents::copilot_teams::uses_browser(cfg) => AuthMethod::Browser,
        AgentKind::CopilotTeams => AuthMethod::Microsoft,
        AgentKind::McpHttp if cfg.api_key_env.is_some() => AuthMethod::ApiKey,
        _ if login_spec(cfg).is_some() => AuthMethod::Subscription,
        _ => AuthMethod::None,
    }
}

/// Env-var name of the agent's API key (defaults per provider).
pub fn key_name(cfg: &AgentConfig) -> Option<String> {
    cfg.api_key_env.clone().or_else(|| match cfg.kind {
        AgentKind::Anthropic => Some("ANTHROPIC_API_KEY".into()),
        AgentKind::Openai => Some("OPENAI_API_KEY".into()),
        AgentKind::Gemini => Some("GEMINI_API_KEY".into()),
        _ => None,
    })
}

const OUTPUT_LIMIT: usize = 64 * 1024;
const LOGIN_TIMEOUT_SECS: u64 = 600;

#[derive(Debug, Clone, Serialize)]
pub struct LoginSession {
    pub agent: String,
    pub command: Vec<String>,
    pub started_at: DateTime<Utc>,
    pub running: bool,
    pub exit_code: Option<i32>,
    pub output: String,
    /// Links found in the output (sign-in pages, device codes).
    pub urls: Vec<String>,
    #[serde(skip)]
    stdin: Option<Arc<Mutex<tokio::process::ChildStdin>>>,
    #[serde(skip)]
    pid: Option<u32>,
}

fn find_urls(text: &str) -> Vec<String> {
    let re = regex::Regex::new(r#"https?://[^\s"'<>)\]]+"#).unwrap();
    let mut out: Vec<String> = Vec::new();
    for m in re.find_iter(text) {
        let u = m.as_str().trim_end_matches(['.', ',', ';']).to_string();
        if !out.contains(&u) {
            out.push(u);
        }
    }
    out
}

/// Strip ANSI escapes so the console shows plain text.
fn strip_ansi(s: &str) -> String {
    let re = regex::Regex::new(r"\x1b\[[0-9;?]*[ -/]*[@-~]|\x1b\][^\x07]*\x07").unwrap();
    re.replace_all(s, "").replace('\r', "")
}

#[derive(Default)]
pub struct LoginManager {
    sessions: Mutex<BTreeMap<String, Arc<Mutex<LoginSession>>>>,
}

impl LoginManager {
    pub async fn get(&self, agent: &str) -> Option<LoginSession> {
        let s = self.sessions.lock().await.get(agent).cloned()?;
        let out = s.lock().await.clone();
        Some(out)
    }

    /// Start `spec.command` for `agent`, replacing a finished session.
    pub async fn start(&self, agent: &str, spec: &LoginSpec) -> Result<LoginSession> {
        if let Some(s) = self.sessions.lock().await.get(agent) {
            if s.lock().await.running {
                return Ok(s.lock().await.clone());
            }
        }
        let (program, args) = spec.command.split_first().context("empty login command")?;
        let mut child = tokio::process::Command::new(crate::agents::process::resolve_program(program))
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .env("NO_COLOR", "1")
            .kill_on_drop(true)
            .spawn()
            .with_context(|| format!("starting `{}` (is it installed and on PATH?)", spec.command.join(" ")))?;
        let session = Arc::new(Mutex::new(LoginSession {
            agent: agent.into(),
            command: spec.command.clone(),
            started_at: Utc::now(),
            running: true,
            exit_code: None,
            output: String::new(),
            urls: Vec::new(),
            stdin: child.stdin.take().map(|s| Arc::new(Mutex::new(s))),
            pid: child.id(),
        }));
        for stream in [child.stdout.take().map(|s| Box::new(s) as Box<dyn tokio::io::AsyncRead + Unpin + Send>), child.stderr.take().map(|s| Box::new(s) as _)]
            .into_iter()
            .flatten()
        {
            let sess = session.clone();
            tokio::spawn(async move {
                let mut stream = stream;
                let mut buf = [0u8; 4096];
                while let Ok(n) = stream.read(&mut buf).await {
                    if n == 0 {
                        break;
                    }
                    let text = strip_ansi(&String::from_utf8_lossy(&buf[..n]));
                    let mut s = sess.lock().await;
                    if s.output.len() < OUTPUT_LIMIT {
                        s.output.push_str(&text);
                    }
                    s.urls = find_urls(&s.output);
                }
            });
        }
        let sess = session.clone();
        tokio::spawn(async move {
            let status = tokio::time::timeout(std::time::Duration::from_secs(LOGIN_TIMEOUT_SECS), child.wait()).await;
            // let the readers drain
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            let mut s = sess.lock().await;
            s.running = false;
            s.stdin = None;
            match status {
                Ok(Ok(st)) => s.exit_code = st.code(),
                Ok(Err(e)) => s.output.push_str(&format!("\n[kspaces] wait failed: {e}\n")),
                Err(_) => {
                    let _ = child.kill().await;
                    s.output.push_str("\n[kspaces] sign-in timed out after 10 minutes\n");
                }
            }
        });
        self.sessions.lock().await.insert(agent.into(), session.clone());
        let out = session.lock().await.clone();
        Ok(out)
    }

    /// Send a line (e.g. an authorization code) to the login command.
    pub async fn input(&self, agent: &str, text: &str) -> Result<()> {
        let s = self.sessions.lock().await.get(agent).cloned().context("no sign-in in progress")?;
        let stdin = s.lock().await.stdin.clone().context("the sign-in command has finished")?;
        let mut w = stdin.lock().await;
        w.write_all(format!("{}\n", text.trim_end()).as_bytes()).await?;
        w.flush().await?;
        Ok(())
    }

    pub async fn cancel(&self, agent: &str) -> Result<()> {
        let s = self.sessions.lock().await.get(agent).cloned().context("no sign-in in progress")?;
        let pid = s.lock().await.pid;
        if let (Some(pid), true) = (pid, s.lock().await.running) {
            if cfg!(windows) {
                let _ = tokio::process::Command::new("taskkill").args(["/PID", &pid.to_string(), "/T", "/F"]).status().await;
            } else {
                let _ = tokio::process::Command::new("kill").arg(pid.to_string()).status().await;
            }
        }
        Ok(())
    }
}

fn shell_quote(a: &str) -> String {
    if a.chars().all(|c| c.is_ascii_alphanumeric() || "-_./=:@".contains(c)) {
        a.to_string()
    } else {
        format!("'{}'", a.replace('\'', r"'\''"))
    }
}

/// Open a terminal window on this machine running `command` (for CLIs that
/// sign in through an interactive screen). macOS: Terminal.app; Linux: the
/// first terminal emulator found.
pub async fn open_terminal(command: &[String]) -> Result<String> {
    let line = command.iter().map(|a| shell_quote(a)).collect::<Vec<_>>().join(" ");
    if cfg!(windows) {
        // new console window that stays open after the command
        let mut c = tokio::process::Command::new("cmd");
        c.args(["/C", "start", "OrchestraAI sign-in", "cmd", "/K"]).args(command);
        c.spawn().context("opening a Command Prompt window")?;
        return Ok(format!("Opened a Command Prompt running `{}`", command.join(" ")));
    }
    if cfg!(target_os = "macos") {
        let script = format!("tell application \"Terminal\"\nactivate\ndo script \"{}\"\nend tell", line.replace('\\', "\\\\").replace('"', "\\\""));
        let st = tokio::process::Command::new("osascript").arg("-e").arg(&script).status().await.context("running osascript")?;
        anyhow::ensure!(st.success(), "osascript failed ({st})");
        return Ok(format!("Opened Terminal running `{line}`"));
    }
    for (term, flag) in [("x-terminal-emulator", "-e"), ("gnome-terminal", "--"), ("konsole", "-e"), ("xterm", "-e")] {
        if which(term) {
            let mut c = tokio::process::Command::new(term);
            c.arg(flag).arg("sh").arg("-c").arg(format!("{line}; echo; read -p 'Press Enter to close' _"));
            c.spawn().with_context(|| format!("starting {term}"))?;
            return Ok(format!("Opened {term} running `{line}`"));
        }
    }
    anyhow::bail!("no terminal found on this machine: run `{line}` in a terminal yourself")
}

fn which(cmd: &str) -> bool {
    crate::agents::process::which(cmd).is_some()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn proc(cmd: &str) -> AgentConfig {
        let mut c = AgentConfig::new("x", AgentKind::Process);
        c.command = Some(cmd.into());
        c
    }

    #[test]
    fn detects_login_commands() {
        assert_eq!(login_spec(&proc("claude")).unwrap().command, vec!["claude", "auth", "login"]);
        assert_eq!(login_spec(&proc("/opt/homebrew/bin/codex")).unwrap().command, vec!["/opt/homebrew/bin/codex", "login"]);
        assert!(login_spec(&proc("agy")).unwrap().terminal);
        assert!(login_spec(&proc("tr")).is_none());
        assert_eq!(auth_method(&proc("claude")), AuthMethod::Subscription);
        assert_eq!(auth_method(&AgentConfig::new("c", AgentKind::Anthropic)), AuthMethod::ApiKey);
        assert_eq!(key_name(&AgentConfig::new("c", AgentKind::Gemini)).as_deref(), Some("GEMINI_API_KEY"));
    }

    #[test]
    fn kiro_enterprise_signs_in_with_identity_center() {
        let mut c = AgentConfig::new("kiro", AgentKind::KiroCli);
        assert_eq!(login_spec(&c).unwrap().command, vec!["kiro-cli", "login"]);
        c.kiro_start_url = Some("https://d-123.awsapps.com/start".into());
        c.kiro_region = Some("eu-west-1".into());
        assert_eq!(
            login_spec(&c).unwrap().command,
            vec!["kiro-cli", "login", "--license", "pro", "--identity-provider", "https://d-123.awsapps.com/start", "--region", "eu-west-1", "--use-device-flow"]
        );
    }

    #[test]
    fn finds_links_and_strips_ansi() {
        let t = strip_ansi("\x1b[1mOpen\x1b[0m https://claude.ai/oauth/authorize?code=true&x=1.\r\nor https://example.com/device)");
        assert_eq!(find_urls(&t), vec!["https://claude.ai/oauth/authorize?code=true&x=1", "https://example.com/device"]);
        assert!(!t.contains('\x1b'));
    }

    #[tokio::test]
    async fn runs_login_and_takes_input() {
        let m = LoginManager::default();
        let spec = LoginSpec { command: vec!["sh".into(), "-c".into(), "echo visit https://x.test/login; read code; echo got $code".into()], terminal: false };
        let s = m.start("a", &spec).await.unwrap();
        assert!(s.running);
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        m.input("a", "ABC-123").await.unwrap();
        for _ in 0..50 {
            if !m.get("a").await.unwrap().running {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        let s = m.get("a").await.unwrap();
        assert_eq!(s.exit_code, Some(0));
        assert!(s.output.contains("got ABC-123"), "{}", s.output);
        assert_eq!(s.urls, vec!["https://x.test/login"]);
    }
}
