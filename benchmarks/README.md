# What does an extra handoff cost?

On six small reconciliation cases, one worker was faster and both modes got the same answers. The extra step added **16.56 ms** to median end-to-end time on this runner. Use this baseline to check orchestration changes. Choosing a model requires a separate evaluation.

| Mode | Exact checks passed | Median | p95 | Calls | Input units | Output units | API spend |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| Direct | 30/30 | 46.69 ms | 47.94 ms | 30 | 90 | 90 | $0 |
| Ledger → Audit | 30/30 | 63.25 ms | 66.26 ms | 60 | 390 | 120 | $0 |

[Raw CSV](baseline.csv) · [CI run](https://github.com/Harryndt-github/kiro-spaces/actions/runs/51260025205) · [Measured revision](https://github.com/Harryndt-github/kiro-spaces/commit/572567e6fa10db0dca7dc45d8a0ff052ac846f3a)

## Reproduce

From the repository root with stable Rust, Cargo and Python 3.10+ installed:

```sh
cargo build --locked
python3 benchmarks/compare.py --trials 5 > target/comparison.csv
```

The script emits CSV on stdout and a summary on stderr. It exits with an error on a failed check. It copies the local fixture into an empty temporary directory so an existing usage ledger or provider configuration cannot affect the run.

## Method

- GitHub-hosted Linux x86_64, Rust 1.100.1, debug binary and Python 3.14.4. Each case runs five times per mode, alternating which mode starts. No warm-up samples are discarded.
- Inputs cover a balanced sale, refund, zero, negative balance, large amount and one-cent discrepancy. The oracle is a list of independently specified expected strings. Repetitions measure timing variability, not independent quality examples.
- Every trial checks the task status, selected agents, dependency edges, exact final answer, successful call count and presence of usage fields. In the two-worker case only the first agent sees the entries. The reviewer receives the subtotal through the real Rust executor.
- Timer boundaries surround one CLI subprocess. The measurement includes CLI startup, planning, Python process creation, execution, local logging, output and shutdown. The median averages the two central observations. The 95th percentile uses nearest rank.
- Calls and units are totals across 30 runs per mode. The worker reports whitespace-separated words as synthetic input and output units through the token counters. These are not provider tokens. API spend is zero because no model service is called. Machine costs are excluded.

## Moving to model evaluation

For a separate experiment, use `kspaces eval` with a reviewed suite and explicitly configured model agents. Collect provider-reported input, output and cache counts from an isolated run via `kspaces usage --json`. Report missing fields as unavailable. Record the exact model, pricing date, rates, retries, evaluation rules and budget before comparing. Never combine paid runs with this fixture baseline.
