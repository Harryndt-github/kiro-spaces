//! Loader for the ECC harness (https://github.com/affaan-m/ECC): agent
//! definitions (`agents/*.md`), slash commands (`commands/*.md`) and skills
//! (`skills/*/SKILL.md`), all Markdown with YAML-ish front matter.
//!
//! A subset of ECC (MIT, see `assets/ecc/LICENSE`) is bundled so the harness
//! works offline; point `harness.ecc_path` at a full checkout (or run
//! `kspaces ecc sync`) to load the whole catalog.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{anyhow, Result};
use serde::{Deserialize, Serialize};

pub const ECC_REPO: &str = "https://github.com/affaan-m/ECC.git";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Hash, PartialOrd, Ord)]
#[serde(rename_all = "lowercase")]
pub enum EccKind {
    Agent,
    Command,
    Skill,
}

impl EccKind {
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim_end_matches('s') {
            "agent" => Some(Self::Agent),
            "command" => Some(Self::Command),
            "skill" => Some(Self::Skill),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EccItem {
    pub kind: EccKind,
    pub name: String,
    pub description: String,
    pub tools: Vec<String>,
    pub model: Option<String>,
    pub argument_hint: Option<String>,
    /// File the item was loaded from (None for bundled items).
    pub path: Option<PathBuf>,
    #[serde(skip)]
    bundled_body: Option<&'static str>,
}

/// Split `---\nkey: value\n---\nbody` into (front matter map, body).
pub fn parse_front_matter(text: &str) -> (BTreeMap<String, String>, &str) {
    let mut map = BTreeMap::new();
    let t = text.trim_start_matches('\u{feff}');
    let Some(rest) = t.strip_prefix("---") else { return (map, t) };
    let rest = rest.trim_start_matches(['\r']).strip_prefix('\n').unwrap_or(rest);
    let Some(end) = rest.find("\n---") else { return (map, t) };
    let header = &rest[..end];
    let after = &rest[end + 4..];
    let body = after.strip_prefix('\n').or_else(|| after.strip_prefix("\r\n")).unwrap_or(after);
    let mut current: Option<String> = None;
    for line in header.lines() {
        if line.starts_with(' ') || line.starts_with('\t') {
            // continuation (folded scalars / nested maps): append to current key
            if let Some(k) = &current {
                let e = map.entry(k.clone()).or_insert_with(String::new);
                if !e.is_empty() {
                    e.push(' ');
                }
                e.push_str(line.trim().trim_start_matches("- "));
            }
            continue;
        }
        if let Some((k, v)) = line.split_once(':') {
            let v = v.trim();
            let v = if v == ">" || v == "|" || v == ">-" || v == "|-" { "" } else { v };
            map.insert(k.trim().to_string(), unquote(v).to_string());
            current = Some(k.trim().to_string());
        }
    }
    (map, body)
}

fn unquote(s: &str) -> &str {
    let s = s.trim();
    if s.len() >= 2 && ((s.starts_with('"') && s.ends_with('"')) || (s.starts_with('\'') && s.ends_with('\''))) {
        &s[1..s.len() - 1]
    } else {
        s
    }
}

fn split_list(s: &str) -> Vec<String> {
    s.trim_matches(|c| c == '[' || c == ']')
        .split(',')
        .map(|x| unquote(x).trim().to_string())
        .filter(|x| !x.is_empty())
        .collect()
}

fn item_from(kind: EccKind, fallback_name: &str, text: &str, path: Option<PathBuf>, bundled: Option<&'static str>) -> EccItem {
    let (fm, body) = parse_front_matter(text);
    let description = fm.get("description").cloned().unwrap_or_else(|| {
        body.lines()
            .map(str::trim)
            .find(|l| !l.is_empty() && !l.starts_with('#') && !l.starts_with('>'))
            .unwrap_or("")
            .chars()
            .take(200)
            .collect()
    });
    EccItem {
        kind,
        name: fm.get("name").cloned().filter(|n| !n.is_empty()).unwrap_or_else(|| fallback_name.to_string()),
        description,
        tools: fm.get("tools").map(|t| split_list(t)).unwrap_or_default(),
        model: fm.get("model").cloned(),
        argument_hint: fm.get("argument-hint").cloned(),
        path,
        bundled_body: bundled,
    }
}

macro_rules! bundled {
    ($($kind:ident $name:literal => $file:literal),* $(,)?) => {
        &[$((EccKind::$kind, $name, include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/assets/ecc/", $file)))),*]
    };
}

static BUNDLED: &[(EccKind, &str, &str)] = bundled! {
    Agent "code-reviewer" => "agents/code-reviewer.md",
    Agent "build-error-resolver" => "agents/build-error-resolver.md",
    Agent "planner" => "agents/planner.md",
    Agent "security-reviewer" => "agents/security-reviewer.md",
    Agent "agent-evaluator" => "agents/agent-evaluator.md",
    Agent "harness-optimizer" => "agents/harness-optimizer.md",
    Agent "rust-reviewer" => "agents/rust-reviewer.md",
    Command "code-review" => "commands/code-review.md",
    Command "build-fix" => "commands/build-fix.md",
    Command "plan" => "commands/plan.md",
    Command "harness-audit" => "commands/harness-audit.md",
};

#[derive(Debug, Clone, Default, Serialize)]
pub struct EccCatalog {
    pub root: Option<PathBuf>,
    pub items: Vec<EccItem>,
}

impl EccCatalog {
    /// Bundled subset only.
    pub fn bundled() -> Self {
        let items = BUNDLED
            .iter()
            .map(|(k, n, t)| item_from(*k, n, t, None, Some(t)))
            .collect();
        Self { root: None, items }
    }

    /// Load from an ECC checkout, overlaying the bundled items it lacks.
    pub fn load(root: Option<&Path>) -> Result<Self> {
        let mut cat = Self::bundled();
        let Some(root) = root.filter(|r| r.join("agents").is_dir() || r.join("skills").is_dir()) else {
            return Ok(cat);
        };
        let mut loaded = Vec::new();
        for (dir, kind) in [("agents", EccKind::Agent), ("commands", EccKind::Command)] {
            let d = root.join(dir);
            if let Ok(rd) = std::fs::read_dir(&d) {
                let mut paths: Vec<_> = rd.flatten().map(|e| e.path()).filter(|p| p.extension().is_some_and(|e| e == "md")).collect();
                paths.sort();
                for p in paths {
                    let stem = p.file_stem().unwrap().to_string_lossy().to_string();
                    if let Ok(text) = std::fs::read_to_string(&p) {
                        loaded.push(item_from(kind, &stem, &text, Some(p), None));
                    }
                }
            }
        }
        if let Ok(rd) = std::fs::read_dir(root.join("skills")) {
            let mut dirs: Vec<_> = rd.flatten().map(|e| e.path()).filter(|p| p.join("SKILL.md").is_file()).collect();
            dirs.sort();
            for d in dirs {
                let p = d.join("SKILL.md");
                let stem = d.file_name().unwrap().to_string_lossy().to_string();
                if let Ok(text) = std::fs::read_to_string(&p) {
                    loaded.push(item_from(EccKind::Skill, &stem, &text, Some(p), None));
                }
            }
        }
        // checkout wins over bundled copies
        let keys: std::collections::HashSet<(EccKind, String)> = loaded.iter().map(|i| (i.kind, i.name.clone())).collect();
        cat.items.retain(|i| !keys.contains(&(i.kind, i.name.clone())));
        cat.items.extend(loaded);
        cat.items.sort_by(|a, b| (a.kind, &a.name).cmp(&(b.kind, &b.name)));
        cat.root = Some(root.to_path_buf());
        Ok(cat)
    }

    pub fn get(&self, kind: EccKind, name: &str) -> Option<&EccItem> {
        self.items.iter().find(|i| i.kind == kind && i.name == name)
    }

    pub fn agent(&self, name: &str) -> Option<&EccItem> {
        self.get(EccKind::Agent, name)
    }

    /// Markdown body without front matter.
    pub fn body(&self, item: &EccItem) -> Result<String> {
        let text = match (item.bundled_body, &item.path) {
            (Some(b), _) => b.to_string(),
            (None, Some(p)) => std::fs::read_to_string(p)?,
            _ => return Err(anyhow!("no content for {}", item.name)),
        };
        Ok(parse_front_matter(&text).1.trim().to_string())
    }

    pub fn search(&self, kind: Option<EccKind>, query: Option<&str>) -> Vec<&EccItem> {
        let q = query.map(str::to_lowercase);
        self.items
            .iter()
            .filter(|i| kind.is_none_or(|k| i.kind == k))
            .filter(|i| match &q {
                Some(q) => i.name.to_lowercase().contains(q) || i.description.to_lowercase().contains(q),
                None => true,
            })
            .collect()
    }

    pub fn counts(&self) -> BTreeMap<String, usize> {
        let mut m = BTreeMap::new();
        for i in &self.items {
            *m.entry(format!("{:?}", i.kind).to_lowercase()).or_insert(0) += 1;
        }
        m
    }
}

/// `git clone --depth 1` ECC into `dest` (or `git pull` when it exists).
pub async fn sync(dest: &Path) -> Result<String> {
    use crate::agents::process::run_capture;
    let env = BTreeMap::new();
    let timeout = std::time::Duration::from_secs(300);
    let out = if dest.join(".git").exists() {
        run_capture("git", &["-C".into(), dest.to_string_lossy().into(), "pull".into(), "--ff-only".into()], &env, None, None, timeout).await?
    } else {
        if let Some(p) = dest.parent() {
            std::fs::create_dir_all(p)?;
        }
        run_capture(
            "git",
            &["clone".into(), "--depth".into(), "1".into(), ECC_REPO.into(), dest.to_string_lossy().into()],
            &env,
            None,
            None,
            timeout,
        )
        .await?
    };
    if !out.success() {
        anyhow::bail!("git failed: {}", out.stderr);
    }
    Ok(format!("{}{}", out.stdout, out.stderr))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn front_matter_parsing() {
        let (fm, body) = parse_front_matter("---\nname: x\ndescription: \"hello: world\"\ntools: [Read, Grep]\n---\n# Body\n");
        assert_eq!(fm["name"], "x");
        assert_eq!(fm["description"], "hello: world");
        assert_eq!(split_list(&fm["tools"]), vec!["Read", "Grep"]);
        assert_eq!(body, "# Body\n");
    }

    #[test]
    fn folded_description() {
        let (fm, _) = parse_front_matter("---\nname: y\ndescription: >\n  line one\n  line two\n---\nbody");
        assert_eq!(fm["description"], "line one line two");
    }

    #[test]
    fn bundled_catalog_has_reviewer() {
        let c = EccCatalog::bundled();
        let r = c.agent("code-reviewer").unwrap();
        assert!(r.description.to_lowercase().contains("review"));
        assert!(r.tools.contains(&"Read".to_string()));
        let body = c.body(r).unwrap();
        assert!(body.contains("Approval Criteria"));
        assert!(!body.starts_with("---"));
    }

    #[test]
    fn loads_checkout_layout() {
        let d = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(d.path().join("agents")).unwrap();
        std::fs::create_dir_all(d.path().join("skills/agent-eval")).unwrap();
        std::fs::write(d.path().join("agents/custom.md"), "---\nname: custom\ndescription: Custom agent\n---\nDo things").unwrap();
        std::fs::write(d.path().join("skills/agent-eval/SKILL.md"), "---\nname: agent-eval\ndescription: Eval\n---\nSkill").unwrap();
        let c = EccCatalog::load(Some(d.path())).unwrap();
        assert!(c.agent("custom").is_some());
        assert!(c.agent("code-reviewer").is_some(), "bundled items are kept");
        assert_eq!(c.search(Some(EccKind::Skill), None).len(), 1);
    }
}
