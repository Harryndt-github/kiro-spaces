# OrchestraAI v0.1.1

The console, guided demo, CLI help, MCP display title and Teams messages now use **OrchestraAI**. The new circular mark represents the handoff between agents.

Existing installations keep the same command (`kspaces`), config file (`kspaces.toml`), MCP key (`kiro-spaces`) and repository URL. No migration is required. The attached baseline is the original v0.1.0 offline comparison.

---

## Kiro Spaces v0.1.0

First developer preview. Run a local task through one process or a pair of workers and inspect the results in a browser.

## Try it

From the checkout, run `cargo build --locked` followed by `./target/debug/kspaces -c demo/local.toml serve`. Open http://127.0.0.1:7860/demo and select **Run locally**. The demo needs Python 3.10+ and no provider credentials.

## Included

- Rust CLI and web hub with process, API and MCP adapters.
- Task planning, manual approvals, reviewer feedback and usage tracking.
- A guided reconciliation example with an inspectable execution trace.
- A repeatable comparison across six input cases, with CSV output.
- English and Vietnamese guides, architecture notes, contribution and security guidance.

## Known limits

This is a source release for a trusted workstation. Use synthetic data in the demo. Provider integrations require their own credentials and configuration. The included benchmark uses local processes and whitespace units. It cannot predict live model quality, token charges or API latency. Linux CI exercises the locked Rust suite and local demo. Other operating systems may need additional setup.
