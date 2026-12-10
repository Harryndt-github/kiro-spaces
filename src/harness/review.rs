//! ECC-style code review: deterministic checks on the added lines of a git
//! diff (ported from ECC's code-reviewer checklist and hook guards), followed
//! by an optional LLM pass using the ECC `code-reviewer` prompt on any hub
//! agent. Verdicts follow ECC's approval criteria:
//! Approve (no CRITICAL/HIGH) · Warning (HIGH only) · Block (any CRITICAL).

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::OnceLock;
use std::time::Duration;

use anyhow::Result;
use regex::Regex;
use serde::{Deserialize, Serialize};

use crate::agents::process::run_capture;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, Hash)]
#[serde(rename_all = "UPPERCASE")]
pub enum Severity {
    Critical,
    High,
    Medium,
    Low,
}

impl Severity {
    pub fn label(&self) -> &'static str {
        match self {
            Severity::Critical => "CRITICAL",
            Severity::High => "HIGH",
            Severity::Medium => "MEDIUM",
            Severity::Low => "LOW",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Finding {
    pub severity: Severity,
    pub rule: String,
    pub file: String,
    pub line: Option<u32>,
    pub message: String,
    pub snippet: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Verdict {
    Approve,
    Warning,
    Block,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct FileDiff {
    pub path: String,
    /// (new line number, text) of added lines
    pub added: Vec<(u32, String)>,
    pub removed: usize,
}

/// Parse unified diff output into per-file added lines.
pub fn parse_diff(diff: &str) -> Vec<FileDiff> {
    let mut files: Vec<FileDiff> = Vec::new();
    let mut new_line: u32 = 0;
    for line in diff.lines() {
        if let Some(rest) = line.strip_prefix("+++ ") {
            let path = rest.trim().trim_start_matches("b/").to_string();
            if path != "/dev/null" {
                files.push(FileDiff { path, ..Default::default() });
            }
        } else if line.starts_with("--- ") || line.starts_with("diff --git") || line.starts_with("index ") {
            continue;
        } else if let Some(h) = line.strip_prefix("@@ ") {
            // @@ -a,b +c,d @@
            if let Some(plus) = h.split_whitespace().find(|p| p.starts_with('+')) {
                new_line = plus[1..].split(',').next().and_then(|n| n.parse().ok()).unwrap_or(1);
            }
        } else if let Some(f) = files.last_mut() {
            if let Some(a) = line.strip_prefix('+') {
                f.added.push((new_line, a.to_string()));
                new_line += 1;
            } else if line.starts_with('-') {
                f.removed += 1;
            } else if !line.starts_with('\\') {
                new_line += 1;
            }
        }
    }
    files
}

struct Rule {
    id: &'static str,
    severity: Severity,
    re: Regex,
    message: &'static str,
    /// Only apply to files with these extensions (empty = all).
    exts: &'static [&'static str],
    skip_tests: bool,
}

fn rules() -> &'static [Rule] {
    static RULES: OnceLock<Vec<Rule>> = OnceLock::new();
    RULES.get_or_init(|| {
        let r = |id, severity, pat: &str, message, exts, skip_tests| Rule {
            id,
            severity,
            re: Regex::new(pat).unwrap(),
            message,
            exts,
            skip_tests,
        };
        vec![
            r("hardcoded-secret", Severity::Critical,
              r#"(?i)(api[_-]?key|secret|passw(or)?d|access[_-]?token|auth[_-]?token|private[_-]?key)\s*[:=]\s*["'][^"'\s]{8,}["']"#,
              "Hardcoded credential — load it from env or a secret manager", &[], false),
            r("aws-access-key", Severity::Critical, r"\bAKIA[0-9A-Z]{16}\b", "AWS access key id committed", &[], false),
            r("private-key-block", Severity::Critical, r"-----BEGIN (RSA |EC |OPENSSH |DSA )?PRIVATE KEY-----", "Private key material committed", &[], false),
            r("provider-token", Severity::Critical, r"\b(ghp_[A-Za-z0-9]{30,}|github_pat_[A-Za-z0-9_]{30,}|xox[baprs]-[A-Za-z0-9-]{10,}|sk-[A-Za-z0-9]{32,}|sk-ant-[A-Za-z0-9-]{20,})",
              "Provider token committed (GitHub/Slack/OpenAI/Anthropic)", &[], false),
            r("sql-concat", Severity::High, r#"(?i)["'`]\s*(select|insert|update|delete)\b[^"'`]*["'`]\s*(\+|\.\s*format|%)|f["'](select|insert|update|delete)\b.*\{"#,
              "SQL built by string concatenation/formatting — use parameterised queries", &[], false),
            r("eval-call", Severity::High, r"\beval\s*\(|new\s+Function\s*\(", "Dynamic code execution (eval/new Function)", &["js", "ts", "jsx", "tsx", "py"], false),
            r("shell-injection", Severity::High, r"(?i)(shell\s*=\s*True|child_process\.exec\(|os\.system\()", "Shell execution with possible untrusted input", &["py", "js", "ts"], false),
            r("xss-sink", Severity::High, r"dangerouslySetInnerHTML|\.innerHTML\s*=", "Unescaped HTML sink (XSS)", &["js", "ts", "jsx", "tsx", "html"], false),
            r("tls-verify-off", Severity::High, r"(?i)verify\s*=\s*False|rejectUnauthorized\s*:\s*false|danger_accept_invalid_certs\(true\)|InsecureSkipVerify:\s*true",
              "TLS verification disabled", &[], false),
            r("rust-unsafe", Severity::Medium, r"\bunsafe\s*\{", "`unsafe` block — document the safety invariant (// SAFETY:)", &["rs"], false),
            r("debug-output", Severity::Medium, r"console\.log\(|\bdbg!\(|^\s*print\(|\bdebugger;|System\.out\.println\(", "Debug output left in code", &["js", "ts", "jsx", "tsx", "rs", "py", "java"], true),
            r("empty-catch", Severity::Medium, r"catch\s*(\([^)]*\))?\s*\{\s*\}|except\s*:\s*pass|except\s+Exception\s*:\s*pass", "Swallowed error (empty catch / bare except)", &[], false),
            r("rust-unwrap", Severity::Low, r"\.unwrap\(\)|\.expect\(", "unwrap/expect in non-test code — propagate the error with `?`", &["rs"], true),
            r("todo-without-ticket", Severity::Low, r"\b(TODO|FIXME|XXX)\b", "TODO/FIXME without a ticket reference", &[], false),
            r("no-verify", Severity::High, r"--no-verify", "Skipping git hooks (--no-verify)", &[], false),
        ]
    })
}

fn is_test_path(p: &str) -> bool {
    let l = p.to_lowercase();
    l.contains("/tests/") || l.starts_with("tests/") || l.contains("test_") || l.contains("_test.") || l.contains(".test.") || l.contains(".spec.") || l.contains("__tests__")
}

fn is_source(p: &str) -> bool {
    matches!(ext(p), "rs" | "py" | "ts" | "tsx" | "js" | "jsx" | "go" | "java" | "kt" | "cs" | "cpp" | "c" | "rb" | "php" | "swift")
}

fn ext(p: &str) -> &str {
    Path::new(p).extension().and_then(|e| e.to_str()).unwrap_or("")
}

/// Run the static checklist over a diff.
pub fn static_review(files: &[FileDiff]) -> Vec<Finding> {
    let mut out = Vec::new();
    // `regex` has no lookahead; emulate the TODO rule's negative lookahead.
    let ticket = Regex::new(r"(TODO|FIXME|XXX)\s*[\(\[:]?\s*([A-Z]+-\d+|#\d+)").unwrap();
    for f in files {
        let e = ext(&f.path);
        let test = is_test_path(&f.path);
        let mut in_rust_tests = false;
        for (ln, text) in &f.added {
            if e == "rs" && text.contains("#[cfg(test)]") {
                in_rust_tests = true;
            }
            for rule in rules() {
                if rule.id == "todo-without-ticket" {
                    if rule.re.is_match(text) && !ticket.is_match(text) {
                        out.push(finding(rule, f, *ln, text));
                    }
                    continue;
                }
                if !rule.exts.is_empty() && !rule.exts.contains(&e) {
                    continue;
                }
                if rule.skip_tests && (test || in_rust_tests) {
                    continue;
                }
                if rule.re.is_match(text) {
                    out.push(finding(rule, f, *ln, text));
                }
            }
        }
        if f.added.len() > 800 {
            out.push(Finding {
                severity: Severity::Medium,
                rule: "large-change".into(),
                file: f.path.clone(),
                line: None,
                message: format!("{} lines added to one file — ECC recommends files < 800 lines; split it", f.added.len()),
                snippet: String::new(),
            });
        }
    }
    let src_changed = files.iter().any(|f| is_source(&f.path) && !is_test_path(&f.path) && !f.added.is_empty());
    let tests_changed = files.iter().any(|f| is_test_path(&f.path))
        || files.iter().any(|f| f.added.iter().any(|(_, t)| t.contains("#[test]") || t.contains("#[tokio::test]")));
    if src_changed && !tests_changed {
        out.push(Finding {
            severity: Severity::Low,
            rule: "missing-tests".into(),
            file: "(diff)".into(),
            line: None,
            message: "Source changed without test changes".into(),
            snippet: String::new(),
        });
    }
    out.sort_by(|a, b| (a.severity, &a.file, a.line).cmp(&(b.severity, &b.file, b.line)));
    out
}

fn finding(rule: &Rule, f: &FileDiff, ln: u32, text: &str) -> Finding {
    let mut snippet: String = text.trim().chars().take(160).collect();
    if rule.severity == Severity::Critical {
        snippet = redact(&snippet);
    }
    Finding {
        severity: rule.severity,
        rule: rule.id.into(),
        file: f.path.clone(),
        line: Some(ln),
        message: rule.message.into(),
        snippet,
    }
}

/// Mask the middle of long tokens so reports never re-leak secrets.
fn redact(s: &str) -> String {
    let re = Regex::new(r"[A-Za-z0-9_\-+/=]{12,}").unwrap();
    re.replace_all(s, |c: &regex::Captures| {
        let m = &c[0];
        format!("{}…{}", &m[..4], &m[m.len() - 2..])
    })
    .into_owned()
}

pub fn verdict(findings: &[Finding]) -> Verdict {
    if findings.iter().any(|f| f.severity == Severity::Critical) {
        Verdict::Block
    } else if findings.iter().any(|f| f.severity == Severity::High) {
        Verdict::Warning
    } else {
        Verdict::Approve
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReviewReport {
    pub verdict: Verdict,
    pub files: Vec<String>,
    pub added_lines: usize,
    pub removed_lines: usize,
    pub counts: BTreeMap<String, usize>,
    pub findings: Vec<Finding>,
    /// Output of the LLM reviewer, when one ran.
    pub llm_review: Option<String>,
    pub llm_agent: Option<String>,
    pub llm_error: Option<String>,
}

/// Generated files that are never worth reviewing line by line.
pub fn is_lockfile(path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or(path);
    matches!(
        name,
        "Cargo.lock" | "package-lock.json" | "yarn.lock" | "pnpm-lock.yaml" | "poetry.lock" | "uv.lock" | "Gemfile.lock" | "composer.lock" | "go.sum"
    )
}

impl ReviewReport {
    pub fn from_diff(diff: &str) -> Self {
        Self::from_diff_excluding(diff, &[])
    }

    /// Review, skipping lockfiles and paths starting with any of `exclude`.
    pub fn from_diff_excluding(diff: &str, exclude: &[String]) -> Self {
        let files: Vec<FileDiff> = parse_diff(diff)
            .into_iter()
            .filter(|f| !is_lockfile(&f.path) && !exclude.iter().any(|e| !e.is_empty() && f.path.starts_with(e.as_str())))
            .collect();
        let findings = static_review(&files);
        let mut counts = BTreeMap::new();
        for f in &findings {
            *counts.entry(f.severity.label().to_string()).or_insert(0) += 1;
        }
        Self {
            verdict: verdict(&findings),
            files: files.iter().map(|f| f.path.clone()).collect(),
            added_lines: files.iter().map(|f| f.added.len()).sum(),
            removed_lines: files.iter().map(|f| f.removed).sum(),
            counts,
            findings,
            llm_review: None,
            llm_agent: None,
            llm_error: None,
        }
    }

    pub fn to_markdown(&self) -> String {
        let mut s = String::from("## ECC Code Review\n\n");
        s.push_str(&format!(
            "**Verdict:** {:?} · {} file(s), +{} / -{}\n\n",
            self.verdict,
            self.files.len(),
            self.added_lines,
            self.removed_lines
        ));
        s.push_str("| Severity | Count |\n|---|---|\n");
        for sev in ["CRITICAL", "HIGH", "MEDIUM", "LOW"] {
            s.push_str(&format!("| {sev} | {} |\n", self.counts.get(sev).copied().unwrap_or(0)));
        }
        if !self.findings.is_empty() {
            s.push_str("\n### Findings\n\n");
            for f in &self.findings {
                let loc = match f.line {
                    Some(l) => format!("{}:{}", f.file, l),
                    None => f.file.clone(),
                };
                s.push_str(&format!("- **[{}]** `{}` {} — {}", f.severity.label(), loc, f.rule, f.message));
                if !f.snippet.is_empty() {
                    s.push_str(&format!("\n  `{}`", f.snippet.replace('`', "'")));
                }
                s.push('\n');
            }
        }
        if let Some(r) = &self.llm_review {
            s.push_str(&format!("\n### LLM review ({})\n\n{}\n", self.llm_agent.as_deref().unwrap_or("?"), r));
        }
        if let Some(e) = &self.llm_error {
            s.push_str(&format!("\n> LLM review skipped: {e}\n"));
        }
        s
    }
}

/// Collect the diff to review in `repo`.
/// `base` = None → all uncommitted changes (staged + unstaged) vs HEAD.
pub async fn git_diff(repo: &Path, base: Option<&str>) -> Result<String> {
    let env = BTreeMap::new();
    let t = Duration::from_secs(60);
    let run = |args: Vec<&str>| {
        let mut a = vec!["-C".to_string(), repo.to_string_lossy().into_owned()];
        a.extend(args.into_iter().map(String::from));
        a
    };
    let args = match base {
        Some(b) => run(vec!["diff", "--no-color", "--unified=3", b]),
        None => run(vec!["diff", "--no-color", "--unified=3", "HEAD"]),
    };
    let out = run_capture("git", &args, &env, None, None, t).await?;
    let mut diff = if out.success() {
        out.stdout
    } else if base.is_none() {
        // no commits yet: staged + unstaged
        let staged = run_capture("git", &run(vec!["diff", "--no-color", "--cached"]), &env, None, None, t).await?;
        let unstaged = run_capture("git", &run(vec!["diff", "--no-color"]), &env, None, None, t).await?;
        if !staged.success() {
            anyhow::bail!("git diff failed: {}", out.stderr.trim());
        }
        format!("{}{}", staged.stdout, unstaged.stdout)
    } else {
        anyhow::bail!("git diff failed: {}", out.stderr.trim())
    };
    if base.is_none() {
        diff.push_str(&untracked_diff(repo, &env, t).await?);
    }
    Ok(diff)
}

/// New files git does not track yet, rendered as `/dev/null -> file` diffs.
async fn untracked_diff(repo: &Path, env: &BTreeMap<String, String>, t: Duration) -> Result<String> {
    let r = repo.to_string_lossy().into_owned();
    let ls = run_capture("git", &["-C".into(), r.clone(), "ls-files".into(), "--others".into(), "--exclude-standard".into()], env, None, None, t).await?;
    let mut out = String::new();
    for file in ls.stdout.lines().filter(|l| !l.is_empty()).take(MAX_UNTRACKED) {
        let size = std::fs::metadata(repo.join(file)).map(|m| m.len()).unwrap_or(0);
        if size > MAX_UNTRACKED_BYTES {
            continue;
        }
        // exit code 1 means "files differ", which is the normal case here
        let d = run_capture(
            "git",
            &["-C".into(), r.clone(), "diff".into(), "--no-color".into(), "--no-index".into(), "--".into(), "/dev/null".into(), file.into()],
            env,
            None,
            None,
            t,
        )
        .await?;
        if !d.stdout.contains("Binary files") {
            out.push_str(&d.stdout);
        }
    }
    Ok(out)
}

const MAX_UNTRACKED: usize = 300;
const MAX_UNTRACKED_BYTES: u64 = 512 * 1024;

/// Prompt handed to the LLM reviewer (ECC code-reviewer persona is the system prompt).
pub fn llm_prompt(diff: &str, report: &ReviewReport, max_chars: usize) -> String {
    let mut d: String = diff.chars().take(max_chars).collect();
    if diff.chars().count() > max_chars {
        d.push_str("\n... [diff truncated]\n");
    }
    let static_summary = if report.findings.is_empty() {
        "none".to_string()
    } else {
        report
            .findings
            .iter()
            .take(40)
            .map(|f| format!("- [{}] {}:{} {}", f.severity.label(), f.file, f.line.unwrap_or(0), f.message))
            .collect::<Vec<_>>()
            .join("\n")
    };
    format!(
        "Review the following git diff. Static analysis already found:\n{static_summary}\n\n\
         Confirm or dismiss those, add only issues you are >80% confident about, \
         use the CRITICAL/HIGH/MEDIUM/LOW format and end with an Approve/Warning/Block verdict.\n\n```diff\n{d}\n```"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const DIFF: &str = r#"diff --git a/src/app.ts b/src/app.ts
index 1..2 100644
--- a/src/app.ts
+++ b/src/app.ts
@@ -1,3 +1,6 @@
 import x from 'y';
+const apiKey = "abcd1234efgh5678ijkl";
+console.log(user);
+db.query("SELECT * FROM users WHERE id = " + id);
 export default x;
+// TODO fix later
diff --git a/src/lib.rs b/src/lib.rs
--- a/src/lib.rs
+++ b/src/lib.rs
@@ -10,2 +10,3 @@ fn a() {
     let v = 1;
+    let f = std::fs::read("x").unwrap();
 }
"#;

    #[test]
    fn parses_diff_line_numbers() {
        let files = parse_diff(DIFF);
        assert_eq!(files.len(), 2);
        assert_eq!(files[0].path, "src/app.ts");
        assert_eq!(files[0].added[0].0, 2);
        assert_eq!(files[0].added[3], (6, "// TODO fix later".to_string()));
        assert_eq!(files[1].added[0].0, 11);
    }

    #[test]
    fn static_rules_and_verdict() {
        let r = ReviewReport::from_diff(DIFF);
        let rules: Vec<_> = r.findings.iter().map(|f| f.rule.as_str()).collect();
        for expected in ["hardcoded-secret", "debug-output", "sql-concat", "todo-without-ticket", "rust-unwrap", "missing-tests"] {
            assert!(rules.contains(&expected), "missing {expected}: {rules:?}");
        }
        assert_eq!(r.verdict, Verdict::Block);
        let secret = r.findings.iter().find(|f| f.rule == "hardcoded-secret").unwrap();
        assert!(!secret.snippet.contains("abcd1234efgh5678ijkl"), "secret must be redacted");
        assert!(r.to_markdown().contains("**Verdict:** Block"));
    }

    #[test]
    fn exclusions_and_lockfiles_are_skipped() {
        let d = "+++ b/vendor/x.js\n@@ -0,0 +1,1 @@\n+console.log(1)\n+++ b/Cargo.lock\n@@ -0,0 +1,1 @@\n+x\n";
        let r = ReviewReport::from_diff_excluding(d, &["vendor/".into()]);
        assert!(r.files.is_empty());
        assert_eq!(r.verdict, Verdict::Approve);
    }

    #[test]
    fn todo_with_ticket_is_fine_and_clean_diff_approves() {
        let d = "+++ b/a.md\n@@ -0,0 +1,1 @@\n+TODO(ABC-123) later\n";
        let r = ReviewReport::from_diff(d);
        assert!(r.findings.is_empty(), "{:?}", r.findings);
        assert_eq!(r.verdict, Verdict::Approve);
    }

    #[tokio::test]
    async fn reads_git_diff() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path();
        let git = |args: &[&str]| {
            std::process::Command::new("git").arg("-C").arg(p).args(args).output().unwrap();
        };
        git(&["init", "-q"]);
        git(&["-c", "user.email=a@b", "-c", "user.name=t", "commit", "--allow-empty", "-qm", "init"]);
        std::fs::write(p.join("a.py"), "print('debug')\n").unwrap();
        git(&["add", "a.py"]);
        std::fs::write(p.join("new.js"), "const api_key = \"abcdefgh12345678\";\n").unwrap();
        let diff = git_diff(p, None).await.unwrap();
        let r = ReviewReport::from_diff(&diff);
        assert!(r.findings.iter().any(|f| f.rule == "debug-output"));
        assert!(r.findings.iter().any(|f| f.rule == "hardcoded-secret" && f.file == "new.js"), "untracked file reviewed");
    }
}
