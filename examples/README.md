# Examples & Templates

The repository root [`allowlist.toml`](../allowlist.toml) is the **ready-to-use default** (Rust-focused, non-mutating: `cargo_check`, `cargo_test`, `git_readonly`, with `allow_shell_exec = false` and `enable_delegate = false`). Keep `--allowlist` outside `--root`. The files here are opt-in templates:

| File | Purpose | Difference vs Root `allowlist.toml` |
|---|---|---|
| [`allowlist.python.toml`](allowlist.python.toml) | Python workspace allowlist | Replaces Rust presets with `ruff_check` (`read_only`), `mypy_check` (`read_only`), `pytest_run`, plus `git_readonly` |
| [`allowlist.node.toml`](allowlist.node.toml) | Node.js / TS / JS workspace allowlist | Replaces Rust presets with `tsc_check` (`read_only`), `eslint_check` (`read_only`), `vitest_run`, `npm_test`, plus `git_readonly` |
| [`allowlist.go.toml`](allowlist.go.toml) | Go workspace allowlist | Replaces Rust presets with `go_vet` (`read_only`), `go_test`, plus `git_readonly` |
| [`allowlist.writable.toml`](allowlist.writable.toml) | Opt-in writable Rust/Git presets | Adds mutating `cargo_any` (`build`/`check`/`clippy`/`fmt`/`run`/`test`) and `git_any` (19 local subcommands); neither is snapshotted or valid for `verify` |
| [`delegation-rule.md`](delegation-rule.md) | Host-agent delegation rule (中文) | Global/project rule for Antigravity, Claude Code, or Cursor (or install via `gemlatch install-rule`) |
| [`delegation-rule.en.md`](delegation-rule.en.md) | Host-agent delegation rule (English) | English equivalent of `delegation-rule.md` |
| [`dispatch-delegate.ps1`](dispatch-delegate.ps1) | Single-turn dispatch wrapper (Windows) | Host-agent helper wrapping `gemlatch delegate` / `delegate-batch` (health check, workspace switch, cold-start retry) |
| [`dispatch-delegate.sh`](dispatch-delegate.sh) | Single-turn dispatch wrapper (Linux/macOS) | Bash equivalent of `dispatch-delegate.ps1` |
