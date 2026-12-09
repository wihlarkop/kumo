# Contributing to kumo

Thank you for your interest in contributing!

## Getting Started

```bash
git clone https://github.com/wihlarkop/kumo
cd kumo
cargo build
cargo test
```

## Running Tests

```bash
# Unit + integration tests
cargo test

# With a specific feature
cargo test --features sqlite

# Derive macro tests
cargo test --features derive --test derive_macro
```

Before release-sensitive changes, also run:

```bash
cargo fmt --check
cargo clippy --workspace -- -D warnings
cargo check --workspace --all-targets --features "postgres sqlite mysql llm claude openai gemini ollama jsonpath xpath browser persistence redis-frontier derive otel cloud cloud-s3 cloud-gcs cloud-azure"
```

## Running Examples

```bash
cargo run --example quotes
cargo run --example books
```

See [`examples/README.md`](examples/README.md) for the full list.

## Development Build Footprint & Debugging

The workspace root `Cargo.toml` sets `debug = "line-tables-only"` under `[profile.dev]` (which `[profile.test]` inherits by default). This preserves file-and-line panic backtraces and default incremental compilation (`incremental = true`), while omitting full type and local-variable debug metadata (such as large Windows MSVC `.pdb` files). `[profile.release]` and `[profile.bench]` are unchanged.

> **Downstream consumers:** Cargo ignores `[profile.*]` settings in dependency crates. This profile applies only to developing and testing inside the Kumo workspace and does not control a downstream consumer's root workspace profiles.

### Full Debugger Symbols (Local Override)

Line tables support stack traces and file/line breakpoints, but interactive debuggers (`lldb`, `gdb`, WinDbg, CodeLLDB) cannot inspect local variables or rich type layouts without full debuginfo. Override per session without editing `Cargo.toml`:

```powershell
# PowerShell (session-scoped)
$env:CARGO_PROFILE_DEV_DEBUG = "full"
# For tests specifically (if needed alongside dev):
$env:CARGO_PROFILE_TEST_DEBUG = "full"
```

```bash
# Bash / zsh (single command)
CARGO_PROFILE_DEV_DEBUG=full cargo test
```

Incremental compilation remains enabled by default for edit-rebuild speed. On constrained disks, you can opt out temporarily per session (`$env:CARGO_INCREMENTAL = "0"` in PowerShell or `CARGO_INCREMENTAL=0` in Bash/zsh).

### Multi-Worktree Target Directory Strategy (Opt-In)

By default, each Git worktree creates its own `target/` directory, duplicating compiled artifacts across checkouts. Rather than committing machine-specific paths to `.cargo/config.toml` or altering global Cargo settings, contributors working across multiple Kumo worktrees can opt into a Kumo-only shared target directory per shell session (for example on a secondary drive):

```powershell
# PowerShell (session-scoped; adjust drive/path for your machine)
$env:CARGO_TARGET_DIR = "D:\cargo-target\kumo"
```

Tradeoffs to keep in mind:
- **Reuse:** Worktrees sharing the same toolchain, profile flags, and `Cargo.lock` dependency versions reuse compiled dependency units.
- **Lock contention:** Concurrent `cargo` commands (or `rust-analyzer` pointing at the same directory) serialize safely on Cargo's target directory lock.
- **Invalidation & growth:** Branches with different `Cargo.lock` versions or feature combinations store separate unit hashes and still require occasional manual cleanup when disk space is tight.

## Pull Requests

1. Fork the repo and create a branch from `main`
2. Make your changes with tests where applicable
3. Run `cargo clippy --all-targets -- -D warnings` and `cargo fmt`
4. Open a pull request — describe what changed and why

## Reporting Bugs

Use the [bug report template](https://github.com/wihlarkop/kumo/issues/new?template=bug_report.md).

Please report security vulnerabilities privately. See [SECURITY.md](SECURITY.md).

## Requesting Features

Use the [feature request template](https://github.com/wihlarkop/kumo/issues/new?template=feature_request.md).

## License

By contributing, you agree that your contributions will be licensed under the [MIT License](LICENSE).
