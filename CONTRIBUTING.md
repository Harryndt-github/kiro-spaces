# Contributing to OrchestraAI

Start with a case you can reproduce. A small routing failure with the expected agent and actual plan is especially useful.

## Run a local check

Use a stable Rust toolchain, Python 3.10+ and Git on Linux or macOS. Run the commands from the repository root. The demo uses the Python standard library and the Rust binary built from this checkout.

```sh
cargo test --locked --all-targets
cargo test --locked --doc
cargo clippy --locked --all-targets
cargo build --locked
python3 demo/smoke.py
python3 benchmarks/compare.py --trials 1
```

Some integration tests use POSIX shell scripts. Use Linux or WSL for the full suite. Keep the lockfile unless you are changing dependencies. Format the code you touch and keep unrelated formatting changes out of the patch.

## Send a change

1. Create a branch from the latest main. For larger changes, open a short design issue first.
2. Add a test that demonstrates the behavior. Use synthetic prompts, temporary directories and local doubles. CI must work without credentials or paid services.
3. Describe the previous behavior, the new behavior, and commands you actually ran. For a UI change include a screenshot with synthetic data.
4. Disclose significant AI assistance and explain what you verified yourself. Keep the original authorship and third-party notices intact.
5. Open a pull request. For regressions in a provider adapter, include the provider protocol and a redacted response shape.

## Good first contributions

- Add a reconciliation case with an independently calculated expected outcome.
- Add a parser fixture for a provider's usage fields with caching enabled.
- Translate a short guide or reproduce the local demo on a different OS.

For sensitive reports use [SECURITY.md](SECURITY.md). Only contribute work you have permission to distribute under the [MIT license](LICENSE).
