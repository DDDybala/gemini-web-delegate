[简体中文](README.zh-CN.md) | **English**

# GemLatch

[![CI](https://github.com/DicSeek/gemlatch/actions/workflows/ci.yml/badge.svg)](https://github.com/DicSeek/gemlatch/actions/workflows/ci.yml)
[![Latest Release](https://img.shields.io/github/v/release/DicSeek/gemlatch?sort=semver)](https://github.com/DicSeek/gemlatch/releases/latest)
[![License: GPL v3](https://img.shields.io/badge/License-GPLv3-blue.svg)](LICENSE)

Let Claude Code, Cursor, or Antigravity delegate heavy repo work to Gemini Web while spending `0` host tokens waiting — or use Gemini Web directly as your local Coding Agent via official MCP Developer Mode.

<p align="center">
  <img src="docs/images/demo-2-subagent-split.gif" alt="GemLatch subagent delegation demo" width="820">
</p>
<p align="center">
  <img src="docs/images/quota-comparison.png" alt="GemLatch quota comparison and dual-mode architecture" width="820">
</p>

## One-Step Guided Setup (No Rust Required)

Setting up GemLatch on a new PC for **Antigravity / Claude Code / Cursor / Codex ↔ Gemini Web** takes 3 steps (see also [docs/quickstart-agy.md](docs/quickstart-agy.md)):

1. **Run the guided installer** (auto-downloads the prebuilt GitHub Release binary with SHA256 verification, installs the plugin, writes MCP & delegation rules, initializes Tailscale Funnel + OAuth, and runs `ensure-ready` + `doctor`):
   - **Windows**: double-click **`install.cmd`** in the repo root, or run `.\scripts\install.ps1` in PowerShell.
   - **macOS / Linux**: run `./scripts/install.sh`.
   - Useful flags: `-Agent all` / `--agent all`, `-UiMode chat` / `--ui-mode chat`, `-FromSource` / `--from-source`, `-SkipFunnel` / `--skip-funnel`, `-InstallDaemon` / `--install-daemon`, `-NonInteractive` / `--non-interactive`.
2. **Register in Gemini Web**: open [gemini.google.com](https://gemini.google.com) (with **English (United States)** UI) → **Preferences** → `</> Developer Mode` → **Add Custom MCP App**, paste the printed `MCP Endpoint URL` (`https://<host>/mcp`), and approve with the `Owner Code` (copied to clipboard).
3. **Start delegating**: sign in to Google in the opened debug Chrome window, open a **new chat** in your host agent, and mention `@agy` or `@Gemini`.

## Prerequisites

GemLatch relies on Google's official Custom MCP Apps / Gemini Apps Developer Mode ([gemini.google.com/devmode](https://gemini.google.com/devmode)). **The main prerequisite is an English interface**: set your Google Account language to **English (United States)** and reload Gemini Web before looking for Developer Mode.

Also check the account setup:

1. **Use a personal Google account** (Google Workspace business/education accounts are not supported).
2. **Enable Gemini Apps Activity / History.**

Google also requires a **public HTTPS Streamable HTTP** endpoint (MCP `2025-03-26`–`2025-11-25`) — direct `localhost` URLs and legacy SSE are not accepted, so pair GemLatch with an HTTPS tunnel (`ngrok` recommended, or `cloudflared`). Optional `delegate` mode additionally requires Chrome launched with `--remote-debugging-port=9222` and a separate `--user-data-dir` (required since Chrome 136).

(Availability reference: US region and age 18+ may affect access. Check whether Developer Mode is actually available for your account; the language setting alone does not guarantee access.)

## Installation

Download the archive for your platform from [GitHub Releases](https://github.com/DicSeek/gemlatch/releases/latest), extract it, and run:

```bash
# Linux / macOS — auto-creates ./secret.key (0600) on first run; Windows users can double-click start.bat
./gemlatch --root /path/to/your/project --allowlist ./allowlist.toml --key-file ./secret.key
```

For Windows PowerShell scripts (`start.ps1` / `stop.ps1` / `rotate-key.ps1`), building from source (`Rust 1.96+`), and tunnel setup, see [docs/setup.md](docs/setup.md).

## Quick Start

1. **Expose the gateway over HTTPS**: start `gemlatch` (port `3006`) and run `ngrok http 127.0.0.1:3006` (or `cloudflared tunnel --url http://127.0.0.1:3006`), then combine your domain with the auto-generated 43-char key in `./secret.key` (or `.runtime/secret.key` when using Windows `start.bat` / `scripts/start.ps1`): `https://<your-domain>/mcp/<key>`.
2. **Open Developer Mode in Gemini Web**: switch your Google account language to English (US), open [gemini.google.com](https://gemini.google.com), and click `</> Developer Mode` in the sidebar under **Preferences**.
3. **Register the Custom MCP App**: paste your full `https://.../mcp/<key>` URL, select `Streamable HTTP`, and save — confirm **8 tools** appear by default (`9` with `--enable-shell-exec`, `10` with `--enable-delegate`, up to `12` with `--enable-read-image`).
4. **Run your first local Coding Agent task**: open a new Gemini Web chat, mention `@<Your App Name>` once (not needed on follow-up turns in the same chat), and ask Gemini to inspect your repo with `workspace_snapshot` or `code_outline`. Mutating tools trigger Gemini's native **Allow / Deny** card.
5. **Run your first subagent task (optional)**: start with `--enable-delegate`, launch Chrome with `--remote-debugging-port=9222 --user-data-dir=<dir>` (signed in to Gemini), and run `gemlatch delegate --task-file task.md --mention <AppName> --new-chat --format json`.
6. **Wire up your host agent for automatic delegation**: run `gemlatch install-rule --agent antigravity --mention <AppName>` (also supports `claude` / `cursor` — writes the rule file with resolved absolute paths and app name), then **start a new chat** in your host agent so it loads the rule automatically. On Windows, double-click `start-delegate.bat` to start Mode 2 and auto-launch debug Chrome (the first time you switch from 8 to 10 tools, refresh/save the app once in Developer Mode).

> [!IMPORTANT]
> - **You must mention `@<Your App Name>` to invoke MCP tools**: in Gemini Web, include `@<Your App Name>` (the exact Custom MCP App name you registered in Developer Mode) in the **first message of every new chat** to activate GemLatch tools; follow-up turns in the same chat do not need `@`. In `delegate` / `install-rule`, pass the same name without `@` via `--mention <AppName>`.
> - **Host-agent auto-delegation requires installing the rule + opening a new chat**: after running Step 6 (`gemlatch install-rule`), open a new conversation in Antigravity, Claude Code, or Cursor for automatic delegation to take effect.

> **Troubleshooting**: For Mode 1 (Local Coding Agent), run `gemlatch doctor --skip-cdp` to check the local gateway (on Windows, run `.\scripts\verify-public.ps1 -FullSmoke` to verify the public HTTPS tunnel); for Mode 2 (`--enable-delegate`), run `gemlatch doctor` for an end-to-end check.

## Two Modes

### Local Coding Agent (Default Safe Mode)

Chat with Gemini Web about your local repo over official Streamable HTTP MCP with zero browser automation. The default mode exposes **8 sandboxed tools** under `--root`, including file creation with `safe_patch` (`create: true`), allowlisted commands with `scoped_exec`, and atomic snapshot restoration with `rollback_last`. Use `gemlatch workspace set <dir>` to switch projects without a restart. See [docs/reference.md](docs/reference.md).

- **Protocol-safe secret redaction** runs by default in v0.6.0 and is configured under `[redaction]` in `allowlist.toml`. Read tools refuse to open sensitive files such as `.env*`, `id_rsa*`, `*.pem`, and `*.key` by default. `safe_patch` rejects writes that introduce `[REDACTED` placeholders.
- **Write fences** in `safe_patch` enforce `allowed_write_globs` and `forbidden_paths`. For **optimistic concurrency**, pass the 16 hex digits from a `batch_read` `sha256:<16hex>` header as `expected_sha256` to reject stale edits before the batch writes.
- **External read-only roots** configured with `--read-root <alias=DIR>` now cover `workspace_snapshot`, `code_outline`, `code_search`, and `batch_read`. Clients that render MCP `ImageContent` can also use `--enable-read-image` to opt in to `read_image` for these roots.
- **Declaration ranges** in `code_outline` show 1-based `Lstart-Lend` lines for Rust and TS/TSX using pure Rust parsers with zero C dependencies. `git_diff` adds a budgeted **`[SYMBOL SUMMARY]`** that flags public API changes.
- **Deterministic preflight** with `workspace_snapshot(include_preflight=true)` checks Git state, project manifests and lockfiles, and CI workflow triggers without invoking a shell.

### Subagent Delegation (`--enable-delegate`)

This mode adds `get_pending_task`, `report_task_done`, and loopback Chrome CDP for single-command delegation from Claude Code, Cursor, or Antigravity. `gemlatch delegate --attach <FILE>` sends local images, PDFs, or documents directly to Gemini Web. Tool calls use official MCP, and the host receives a JSON report of up to 3 KiB while spending `0` tokens waiting. The signed-in browser handles credentials. Sign-in blocks, CAPTCHA, and Allow/Deny timeouts return `needs_human` (exit code `4`). Run `gemlatch doctor` to check the gateway, delegation, Chrome CDP, and Gemini Web readiness. See [docs/delegate-guide.md](docs/delegate-guide.md).

- **Worktree isolation** in v0.6.0 uses `--isolate` to create a clean `git worktree` outside the repository from `HEAD` or `--base-ref`. Use `--export-patch-only` to export a patch or `--share-cargo-target` to reuse the original Cargo build directory. When the task commits changes, the report includes `isolation_branch`, `commit_sha`, and a `git cherry-pick` command. Failed-task patches are saved under `.runtime/<port>/reports/`.
- **Detached execution** with `--detach` returns a task ID and worker PID. `gemlatch wait <task_id>` reads the report over loopback with `0` host tokens spent waiting. The gateway recovers orphaned leases after a crash.
- **Per-task write fences** from `--allow-write` and `--forbid-write` further constrain `safe_patch` alongside the gateway's write fences.
- **Global model cooldowns** persist across workspaces. A rate-limited dispatch returns `rate_limited` (exit code `15`) with `retry_after_sec`.

## Documentation

| Document | Description |
|---|---|
| [docs/setup.md](docs/setup.md) | Prebuilt archives, source builds, Windows scripts, ngrok/cloudflared, Gemini Web connection, testing, and troubleshooting |
| [docs/reference.md](docs/reference.md) | Dual-mode architecture, 8 default and 4 opt-in tools, `allowlist.toml` and `extra_read_roots`, secret redaction, write fences, compare-and-swap (CAS), symbol summaries, and preflight |
| [docs/delegate-guide.md](docs/delegate-guide.md) | Chrome 136 CDP setup, `--ui-mode` and `--web-model` gates, acceptance, cross-review, batch queues, `--isolate`, `--detach` and `wait`, exit codes including `15`, and `selectors.toml` |
| [docs/internal/cdp-findings.md](docs/internal/cdp-findings.md) | Internal developer reference: Chrome CDP contract and DOM selector baseline |
| [examples/README.md](examples/README.md) | Multi-language `allowlist` variants, host-agent rules, and dispatch script templates |
| [CHANGELOG.md](CHANGELOG.md) | Release history and version-by-version changes |

## Ecosystem

| Project | Role |
|---|---|
| GemLatch | Single-binary MCP gateway for local coding and multimodal Gemini Web delegation. |
| OrchRuntime | SQLite-backed DAG scheduling for concurrent Codex and GemLatch tasks. [DicSeek/orch-runtime](https://github.com/DicSeek/orch-runtime) |
| tracejit | Deterministic repository preflight, encrypted traces, and release compliance gates. [DicSeek/tracejit](https://github.com/DicSeek/tracejit) |
| mergetx | Rust declaration-level three-way merges, Cargo validation, and atomic Git ref updates. [DicSeek/mergetx](https://github.com/DicSeek/mergetx) |

## License

GNU GPLv3 (`GPL-3.0-only`) — see [LICENSE](LICENSE).


### v0.6.6 recovery and limits

Isolated tasks preserve verified private binary recovery patches before cleanup and deliver the complete scoped result as one commit. A retained worktree is reported explicitly; inspect `artifact_status`, `retained_worktree` and `preservation_error` before cleanup. `/health` and `gemlatch doctor` expose interrupted rollback and managed recovery diagnostics. A pending rollback blocks other writes; retry `rollback_last` with the recorded snapshot ID to compensate first, then explicitly retry the rollback.

Only one gateway may own a canonical workspace at a time, including across ports. Input, queue and persistence budgets fail with controlled errors while keeping valid stored state. See [recovery and resource limits](docs/reference.md#v066-recovery-and-resource-policy) and the [delegate guide](docs/delegate-guide.md) for deadlines, private artifact retention and recovery operations.
