//! Debug harness: run a build/test command, extract diagnostics from its
//! output (rustc/cargo, TypeScript, gcc/clang, Go, Python tracebacks, Jest),
//! then hand them to the ECC `build-error-resolver` persona.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::OnceLock;
use std::time::Duration;

use anyhow::Result;
use regex::Regex;
use serde::{Deserialize, Serialize};

use crate::agents::process::run_capture;
use crate::agents::strip_ansi;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Diagnostic {
    pub tool: String,
    pub file: Option<String>,
    pub line: Option<u32>,
    pub column: Option<u32>,
    pub code: Option<String>,
    pub message: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DebugReport {
    pub command: String,
    pub exit_code: Option<i32>,
    pub timed_out: bool,
    pub success: bool,
    pub diagnostics: Vec<Diagnostic>,
    /// Last lines of combined output.
    pub output_tail: String,
    pub llm_analysis: Option<String>,
    pub llm_agent: Option<String>,
    pub llm_error: Option<String>,
}

fn re(cell: &'static OnceLock<Regex>, pat: &str) -> &'static Regex {
    cell.get_or_init(|| Regex::new(pat).unwrap())
}

/// Extract diagnostics from tool output.
pub fn parse_diagnostics(output: &str) -> Vec<Diagnostic> {
    static RUST_HEAD: OnceLock<Regex> = OnceLock::new();
    static RUST_LOC: OnceLock<Regex> = OnceLock::new();
    static TSC: OnceLock<Regex> = OnceLock::new();
    static GCC: OnceLock<Regex> = OnceLock::new();
    static GO: OnceLock<Regex> = OnceLock::new();
    static PY_FILE: OnceLock<Regex> = OnceLock::new();
    static PY_ERR: OnceLock<Regex> = OnceLock::new();
    static PANIC: OnceLock<Regex> = OnceLock::new();

    let rust_head = re(&RUST_HEAD, r"^(error|warning)(\[(E\d{4})\])?: (.+)$");
    let rust_loc = re(&RUST_LOC, r"^\s*--> ([^:]+):(\d+):(\d+)");
    let tsc = re(&TSC, r"^(.+?)\((\d+),(\d+)\): error (TS\d+): (.+)$");
    let gcc = re(&GCC, r"^([^\s:][^:]*\.[A-Za-z0-9]+):(\d+):(\d+): (?:fatal )?error: (.+)$");
    let go = re(&GO, r"^(\S+\.go):(\d+):(\d+): (.+)$");
    let py_file = re(&PY_FILE, r#"^\s*File "([^"]+)", line (\d+)"#);
    let py_err = re(&PY_ERR, r"^([A-Za-z_][A-Za-z0-9_.]*(Error|Exception)): (.*)$");
    let panic = re(&PANIC, r"panicked at ([^:]+):(\d+):(\d+):?\s*(.*)$");

    let clean = strip_ansi(output);
    let lines: Vec<&str> = clean.lines().collect();
    let mut out = Vec::new();
    let mut last_py: Option<(String, u32)> = None;
    let mut i = 0;
    while i < lines.len() {
        let l = lines[i];
        if let Some(c) = rust_head.captures(l) {
            if &c[1] == "error" && !c[4].starts_with("could not compile") && !c[4].starts_with("aborting") {
                let mut d = Diagnostic {
                    tool: "rustc".into(),
                    file: None,
                    line: None,
                    column: None,
                    code: c.get(3).map(|m| m.as_str().to_string()),
                    message: c[4].to_string(),
                };
                if let Some(loc) = lines.get(i + 1).and_then(|n| rust_loc.captures(n)) {
                    d.file = Some(loc[1].to_string());
                    d.line = loc[2].parse().ok();
                    d.column = loc[3].parse().ok();
                }
                out.push(d);
            }
        } else if let Some(c) = tsc.captures(l) {
            out.push(Diagnostic {
                tool: "tsc".into(),
                file: Some(c[1].to_string()),
                line: c[2].parse().ok(),
                column: c[3].parse().ok(),
                code: Some(c[4].to_string()),
                message: c[5].to_string(),
            });
        } else if let Some(c) = gcc.captures(l) {
            out.push(Diagnostic {
                tool: "cc".into(),
                file: Some(c[1].to_string()),
                line: c[2].parse().ok(),
                column: c[3].parse().ok(),
                code: None,
                message: c[4].to_string(),
            });
        } else if let Some(c) = go.captures(l) {
            out.push(Diagnostic {
                tool: "go".into(),
                file: Some(c[1].to_string()),
                line: c[2].parse().ok(),
                column: c[3].parse().ok(),
                code: None,
                message: c[4].to_string(),
            });
        } else if let Some(c) = py_file.captures(l) {
            last_py = Some((c[1].to_string(), c[2].parse().unwrap_or(0)));
        } else if let Some(c) = py_err.captures(l) {
            if let Some((f, ln)) = last_py.take() {
                out.push(Diagnostic {
                    tool: "python".into(),
                    file: Some(f),
                    line: Some(ln),
                    column: None,
                    code: Some(c[1].to_string()),
                    message: c[3].to_string(),
                });
            }
        } else if let Some(c) = panic.captures(l) {
            let msg = if c[4].is_empty() { lines.get(i + 1).copied().unwrap_or("").to_string() } else { c[4].to_string() };
            out.push(Diagnostic {
                tool: "rust-panic".into(),
                file: Some(c[1].to_string()),
                line: c[2].parse().ok(),
                column: c[3].parse().ok(),
                code: None,
                message: msg.trim().to_string(),
            });
        }
        i += 1;
    }
    out.dedup();
    out
}

pub fn tail(s: &str, n: usize) -> String {
    let lines: Vec<&str> = s.lines().collect();
    lines[lines.len().saturating_sub(n)..].join("\n")
}

/// Run `command` through `sh -c` in `workdir` and analyse the result.
pub async fn run(command: &str, workdir: &Path, timeout: Duration) -> Result<DebugReport> {
    let out = run_capture("sh", &["-c".into(), command.into()], &BTreeMap::new(), Some(workdir), None, timeout).await?;
    let combined = strip_ansi(&format!("{}\n{}", out.stdout, out.stderr));
    Ok(DebugReport {
        command: command.into(),
        exit_code: out.code,
        timed_out: out.timed_out,
        success: out.success(),
        diagnostics: parse_diagnostics(&combined),
        output_tail: tail(&combined, 80),
        llm_analysis: None,
        llm_agent: None,
        llm_error: None,
    })
}

pub fn llm_prompt(r: &DebugReport, max_chars: usize) -> String {
    let diags = r
        .diagnostics
        .iter()
        .take(30)
        .map(|d| {
            format!(
                "- [{}{}] {}:{}:{} {}",
                d.tool,
                d.code.as_deref().map(|c| format!(" {c}")).unwrap_or_default(),
                d.file.as_deref().unwrap_or("?"),
                d.line.unwrap_or(0),
                d.column.unwrap_or(0),
                d.message
            )
        })
        .collect::<Vec<_>>()
        .join("\n");
    let tail: String = r.output_tail.chars().rev().take(max_chars).collect::<Vec<_>>().into_iter().rev().collect();
    format!(
        "The command `{}` failed (exit {:?}).\n\nParsed diagnostics:\n{}\n\nOutput tail:\n```\n{}\n```\n\n\
         Explain the root cause of each error and propose the minimal diff that makes the build green. \
         Do not refactor unrelated code.",
        r.command,
        r.exit_code,
        if diags.is_empty() { "(none parsed)".into() } else { diags },
        tail
    )
}

impl DebugReport {
    pub fn to_markdown(&self) -> String {
        let mut s = format!(
            "## Debug: `{}`\n\n**Status:** {} (exit {:?}{})\n\n",
            self.command,
            if self.success { "✅ success" } else { "❌ failed" },
            self.exit_code,
            if self.timed_out { ", timed out" } else { "" }
        );
        if !self.diagnostics.is_empty() {
            s.push_str("### Diagnostics\n\n");
            for d in &self.diagnostics {
                s.push_str(&format!(
                    "- `{}:{}` [{}{}] {}\n",
                    d.file.as_deref().unwrap_or("?"),
                    d.line.unwrap_or(0),
                    d.tool,
                    d.code.as_deref().map(|c| format!(" {c}")).unwrap_or_default(),
                    d.message
                ));
            }
        }
        if let Some(a) = &self.llm_analysis {
            s.push_str(&format!("\n### Fix plan ({})\n\n{}\n", self.llm_agent.as_deref().unwrap_or("?"), a));
        }
        if let Some(e) = &self.llm_error {
            s.push_str(&format!("\n> LLM analysis skipped: {e}\n"));
        }
        s
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_rustc_errors() {
        let o = "error[E0308]: mismatched types\n  --> src/main.rs:4:18\n   |\nerror: could not compile `x`\n";
        let d = parse_diagnostics(o);
        assert_eq!(d.len(), 1);
        assert_eq!(d[0].code.as_deref(), Some("E0308"));
        assert_eq!(d[0].file.as_deref(), Some("src/main.rs"));
        assert_eq!(d[0].line, Some(4));
    }

    #[test]
    fn parses_tsc_gcc_go_python() {
        let o = "src/a.ts(3,5): error TS2322: Type 'string' is not assignable to type 'number'.\n\
                 main.c:10:2: error: expected ';' before '}' token\n\
                 ./main.go:7:2: undefined: foo\n\
                 Traceback (most recent call last):\n  File \"app.py\", line 12, in <module>\n    x = 1/0\nZeroDivisionError: division by zero\n";
        let d = parse_diagnostics(o);
        let tools: Vec<_> = d.iter().map(|x| x.tool.as_str()).collect();
        assert_eq!(tools, vec!["tsc", "cc", "go", "python"]);
        assert_eq!(d[3].line, Some(12));
        assert_eq!(d[3].code.as_deref(), Some("ZeroDivisionError"));
    }

    #[tokio::test]
    async fn runs_failing_command() {
        let dir = tempfile::tempdir().unwrap();
        let r = run("echo 'main.c:1:1: error: boom' >&2; exit 2", dir.path(), Duration::from_secs(10)).await.unwrap();
        assert!(!r.success);
        assert_eq!(r.exit_code, Some(2));
        assert_eq!(r.diagnostics[0].message, "boom");
        assert!(llm_prompt(&r, 1000).contains("main.c:1:1"));
    }
}
