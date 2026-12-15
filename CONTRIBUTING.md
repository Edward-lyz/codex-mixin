# Contributing

Codex Mixin is licensed under CC BY-NC 4.0 (non-commercial); contributions are accepted under the same license.

## Build

```sh
cargo build
```

## Required checks

Run these checks locally before opening a pull request:

```sh
cargo fmt --all -- --check
cargo clippy --locked --all-targets -- \
  -D clippy::cognitive_complexity \
  -D clippy::redundant_closure_for_method_calls \
  -D clippy::redundant_pattern_matching \
  -D warnings
./scripts/check_arch.sh
cargo test --locked --tests
./scripts/e2e_multi_provider.sh   # Linux
```

CI runs the same test targets on Linux and macOS with `cargo nextest run --locked --no-fail-fast` so tests from different binaries can run in parallel. The local `cargo test` command above needs no extra test runner.

Tests and `scripts/e2e_multi_provider.sh` need `rg` (ripgrep) and `jq`. CI also runs `cargo deny check advisories bans sources`, and clippy plus `./scripts/test_client_auth.sh` with `--features client-auth`.

## Layering rules

See [AGENTS.md](AGENTS.md) for module layering and coding rules; `scripts/check_arch.sh` enforces the boundaries.

For code changes, the PR description must name each touched layer in the [dependency matrix](docs/architecture.md#模块职责), give a representative module or path, and explain why the change belongs there. If several layers change, identify the interface, who depends on whom, and why changing only one layer would not suffice. Name components outside the matrix directly. This applies even when not using the [PR template](.github/pull_request_template.md).

Contributors do not need the `codex/` branch prefix.
