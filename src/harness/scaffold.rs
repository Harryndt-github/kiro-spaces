//! Agent development: scaffold a new Space (agent card + config + eval suite)
//! from a template, in the spirit of `huggingface-cli repo create --type space`.

use std::path::{Path, PathBuf};

use anyhow::{bail, Result};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Template {
    /// OpenAI-compatible LLM endpoint
    Openai,
    /// MCP server over stdio
    McpStdio,
    /// Local executable
    Process,
    /// ECC persona on top of a hub agent
    Persona,
    /// Long-running web app (Gradio/Streamlit/anything on $PORT)
    App,
}

impl Template {
    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "openai" => Self::Openai,
            "mcp" | "mcp-stdio" => Self::McpStdio,
            "process" => Self::Process,
            "persona" | "ecc" => Self::Persona,
            "app" => Self::App,
            _ => return None,
        })
    }
}

pub fn valid_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 64 && id.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_')
}

/// Create `spaces/<id>/` and return its path.
pub fn create(spaces_dir: &Path, id: &str, template: Template, persona: Option<&str>) -> Result<PathBuf> {
    if !valid_id(id) {
        bail!("space id must be lowercase letters, digits, '-' or '_'");
    }
    let dir = spaces_dir.join(id);
    if dir.exists() {
        bail!("{} already exists", dir.display());
    }
    std::fs::create_dir_all(&dir)?;
    let (emoji, sdk, body) = match template {
        Template::Openai => (
            "🧠",
            "agent",
            "[agent]\nkind = \"openai\"\nbase_url = \"http://127.0.0.1:11434/v1\"   # Ollama / vLLM / llama.cpp / OpenAI\nmodel = \"qwen2.5-coder:7b\"\n# api_key_env = \"OPENAI_API_KEY\"\ncapabilities = [\"code\", \"general\"]\n".to_string(),
        ),
        Template::McpStdio => (
            "🔌",
            "mcp",
            "[agent]\nkind = \"mcp-stdio\"\ncommand = \"npx\"\nargs = [\"-y\", \"@modelcontextprotocol/server-everything\"]\ntool = \"echo\"          # default tool for free-text tasks\nprompt_arg = \"message\"\ncapabilities = [\"tools\"]\n".to_string(),
        ),
        Template::Process => (
            "⚙️",
            "agent",
            "[agent]\nkind = \"process\"\ncommand = \"python3\"\nargs = [\"agent.py\"]     # prompt arrives on stdin, answer on stdout\ncapabilities = [\"general\"]\n".to_string(),
        ),
        Template::Persona => {
            let p = persona.unwrap_or("code-reviewer");
            (
                "🎭",
                "ecc",
                format!("[agent]\nkind = \"persona\"\npersona = \"{p}\"      # any ECC agent: `kspaces ecc list agents`\nbackend = \"sentie\"     # hub agent that runs the prompt\ncapabilities = [\"review\"]\n"),
            )
        }
        Template::App => (
            "🚀",
            "app",
            "[app]\ncommand = \"python3\"\nargs = [\"-m\", \"http.server\"]   # replace with your Gradio/Streamlit app\nport = 7871\nautostart = false\n\n# Uncomment to also expose it as an agent:\n# [agent]\n# kind = \"openai\"\n# base_url = \"http://127.0.0.1:7871/v1\"\n".to_string(),
        ),
    };
    let manifest = format!(
        "[space]\ntitle = \"{title}\"\nemoji = \"{emoji}\"\nsdk = \"{sdk}\"\ndescription = \"Describe what this agent does.\"\ntags = []\ncolor_from = \"indigo\"\ncolor_to = \"pink\"\n\n{body}",
        title = id.replace(['-', '_'], " ")
    );
    std::fs::write(dir.join("space.toml"), manifest)?;
    std::fs::write(
        dir.join("README.md"),
        format!("# {emoji} {id}\n\nDescribe the agent, its inputs and outputs.\n\nRun the eval suite:\n\n```bash\nkspaces eval spaces/{id}/eval.toml --agents {id}\n```\n"),
    )?;
    std::fs::write(
        dir.join("eval.toml"),
        "name = \"smoke\"\ntrials = 1\n\n[[cases]]\nid = \"responds\"\nprompt = \"Reply with the single word READY.\"\nexpect_contains = [\"ready\"]\n",
    )?;
    if template == Template::Process {
        std::fs::write(
            dir.join("agent.py"),
            "import sys\n\nprompt = sys.stdin.read()\nprint(f\"READY. You asked: {prompt.strip()}\")\n",
        )?;
    }
    Ok(dir)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::spaces::SpaceManifest;

    #[test]
    fn every_template_produces_a_valid_manifest() {
        let root = tempfile::tempdir().unwrap();
        for (i, t) in [Template::Openai, Template::McpStdio, Template::Process, Template::Persona, Template::App].into_iter().enumerate() {
            let id = format!("s{i}");
            let d = create(root.path(), &id, t, None).unwrap();
            let m = SpaceManifest::parse(&std::fs::read_to_string(d.join("space.toml")).unwrap(), &id).unwrap();
            assert_eq!(m.space.id, id);
            if t == Template::App {
                assert!(m.app.is_some());
            } else {
                assert!(m.agent_config(&d).unwrap().is_some());
            }
        }
        assert!(create(root.path(), "Bad Id", Template::Process, None).is_err());
    }
}
