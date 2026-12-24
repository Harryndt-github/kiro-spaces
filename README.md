<p align="center"><img src="docs/mark.png" width="100" height="100" alt="OrchestraAI logo"></p>

# OrchestraAI

**Run a task across agents, inspect each handoff and see what the extra steps cost.**

[![CI](https://github.com/Harryndt-github/kiro-spaces/actions/workflows/ci.yml/badge.svg?branch=main)](https://github.com/Harryndt-github/kiro-spaces/actions/workflows/ci.yml)
[![License MIT](https://img.shields.io/badge/License-MIT-37d5ad)](LICENSE)
[Tiếng Việt](README.vi.md) · [Architecture](docs/architecture.md) · [Benchmark](benchmarks/README.md) · [Contribute](CONTRIBUTING.md)

OrchestraAI is an independent Rust project for developers comparing single-agent and multi-agent workflows. Start a local hub, connect a process, model API or MCP server, then inspect the plan before work begins. You can edit a step, send it back for review and rerun dependent steps.

The CLI remains `kspaces`. The existing `kiro-spaces` repository path and MCP configuration key continue to work.

## Try the one-cent demo

You need stable Rust, Cargo and Python 3.10+ on your path. The first build downloads the locked Rust dependencies. The demo runs locally without accounts, API keys or model weights.

```sh
git clone https://github.com/Harryndt-github/kiro-spaces.git
cd kiro-spaces
cargo build --locked
./target/debug/kspaces -c demo/local.toml serve
```

Open [the local lab](http://127.0.0.1:7860/demo) and choose **Run locally**. Three entries add up to 900 cents. The expected amount is 899. Look for the one-cent difference in the trace, change the expected amount to 900 and try again. Switch to **Single worker** to see what changes.

| Mode | What runs | What to inspect |
| --- | --- | --- |
| Single worker | One Python process adds and compares | Final result and wall time |
| Ledger → Audit | One process adds, another receives the total through the Rust executor | Step order, dependency context and individual timings |

In the [Linux baseline](benchmarks/baseline.csv), each mode passed all 30 checks. Median time was 46.69 ms with one process and 63.25 ms with two.

These workers use deterministic arithmetic. The [benchmark](benchmarks/README.md) measures orchestration overhead and output correctness. It does not measure the reasoning quality of a model.

## Inspect a run from the terminal

Run from the repository root. The demo configuration keeps its history in `demo/.kspaces/`.

```sh
./target/debug/kspaces -c demo/local.toml run --json --agents ledger,audit \
  "data entries=109,790,1 then review target=899"
./target/debug/kspaces -c demo/local.toml usage --json
```

The final step should return `CHECK total=900 delta=1`. Try moving the first task to a different worker or adding a [test case](benchmarks/compare.py).

## Connect your own agents

1. Read [the security guide](SECURITY.md). Inspect the commands and tool permissions in [the full configuration example](kspaces.example.toml).
2. Run `./target/debug/kspaces init` in a trusted workspace. Edit the resulting `kspaces.toml`. Keep only the integrations you intend to use and explicitly disable unwanted built-ins.
3. Set credentials outside Git. For a local model, configure a llama.cpp endpoint or a GGUF file. For API agents, verify that the model identifier and API options match your account.
4. Run `./target/debug/kspaces agents --health` and `./target/debug/kspaces serve`. Open the [console](http://127.0.0.1:7860/). Stop the demo first if it is using the same port.

| Goal | Start here |
| --- | --- |
| Approve a proposed plan or review individual steps | **Orchestrate** in the web console |
| Connect a local process or model provider | [Agent adapters](src/agents) and [example configuration](kspaces.example.toml) |
| Use the hub through MCP | `kspaces mcp` on stdio or `/mcp` on the HTTP server |
| Create a reusable agent | [Example Spaces](spaces) and `kspaces new my-agent` |
| Compare repeated answers | [Evaluation suite](spaces/release-notes/eval.toml) and [scoring logic](src/harness/eval.rs) |
| Review routing and usage limits | [Architecture and limits](docs/architecture.md) |

Use `./target/debug/kspaces` in place of `kspaces` unless installed on your path. Remote providers can bill for requests. Token and cost fields depend on what each adapter receives. Local budgets are routing hints.

## Automate web apps without an API (Autopilot)

Autopilot lets an agent operate a real Chrome or Edge window: it reads the page, clicks and types, and returns an answer plus JSON. Any registered agent can be the brain (`copilot-teams`, `kiro`, `claude-cli`, …). You can pause and take over, stop, answer its questions and add instructions. Passwords, payments, deletes and sends wait for your approval, and `allowed_domains` keeps it on the sites you choose. Save a task with `{parameters}` as a recipe and call it like an API:

```bash
kspaces autopilot "Find the cheapest kettle in stock" --url http://127.0.0.1:8765/ --show
curl -X POST localhost:7860/api/autopilot/recipes/lead_lookup/run -H 'content-type: application/json' -d '{"params":{"company":"Acme"}}'
```

It is also an MCP tool (`autopilot_run`) for Kiro and a Teams command (`autopilot <task>`). Details: [README.vi.md](README.vi.md#autopilot-agent-tự-thao-tác-trình-duyệt-thay-cho-api).

## Assistant, Kiro Enterprise and Copilot without an API

The **Assistant** tab is a chat you can also speak to. Each request is routed to a direct reply, an Autopilot run in a web app, or an orchestrated task. Kiro signs in with a Kiro Enterprise account (IAM Identity Center start URL and region, device code shown in Connections). Copilot can run through the Copilot chat you use in Teams in a signed-in browser (`mode = "browser"`), without a Graph app registration. Details: [README.vi.md](README.vi.md).

## Development

```sh
cargo test --locked --all-targets
cargo build --locked
python3 demo/smoke.py
python3 benchmarks/compare.py > target/comparison.csv
```

Contributions are welcome, particularly small examples of incorrect routing or lost context. Include the expected plan and synthetic inputs. See [contributing](CONTRIBUTING.md), [release notes](CHANGELOG.md) and [security](SECURITY.md).

## License and attribution

[MIT](LICENSE) for original project code. The bundled [ECC](https://github.com/affaan-m/ECC) material retains its [own MIT notice](assets/ecc/LICENSE) and [upstream revision](assets/ecc/UPSTREAM_COMMIT). No model weights or service subscriptions are included. This project is independent of the vendors whose tools it supports.
