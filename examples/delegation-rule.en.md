---
trigger: always_on
description: "Quota-first orchestration rule: reserve the host agent for planning, task specs, and lightweight acceptance while delegating heavy reading, multi-file edits, and build/test loops to Gemini Web via GemLatch."
---
# GemLatch Token-Saving 5-Rule Delegation Template

> **One-command install (recommended)**: Run from your GemLatch root directory:
> ```bash
> gemlatch install-rule --agent antigravity --mention <YourAppName>
> ```
> Also supports `--agent claude` and `--agent cursor`, automatically writing to the target rule location with the resolved `<GEMLATCH_DIR>` absolute path and app name.
>
> **Manual install**:
> - **Antigravity**: When copying to `~/.gemini/config/rules/gemlatch-delegation.md`, **keep the top YAML frontmatter** (otherwise it is silently ignored); or place directly into `~/.gemini/config/GEMINI.md` without frontmatter.
> - **Claude Code**: Strip the top YAML frontmatter when pasting into `~/.claude/CLAUDE.md` or project `CLAUDE.md`.
> - **Cursor**: Save as `.cursor/rules/gemlatch-delegation.mdc` and adjust the frontmatter to Cursor's format (e.g. `alwaysApply: true`).
>
> **Global rule path warning**: When used as a global rule across projects, **you must replace `<GEMLATCH_DIR>` with the actual absolute path** to your GemLatch folder; otherwise switching to another repository will fail to locate the script. Adjust `-Mention` / `--mention` and `-UiMode` / `-WebModel` gates as needed.

## 1. Turn Threshold (Direct Execution vs. Delegation)

- **Do it yourself**:
  - Tasks solvable in `<= 2` tool calls;
  - Local environment/process setup, tricky async race conditions, or any subtask that already failed `2` rework rounds;
  - **Read-only evaluation / architectural judgment tasks** (e.g., evaluating delegation plans themselves or building a first-hand mental model for architectural trade-offs where you would otherwise have to re-read everything after delegation).
- **Delegate to Gemini Web**: Tasks requiring `>= 3` tool calls — broad codebase reconnaissance, multi-file refactoring, batch unit test generation, or systematic documentation updates.

## 2. Two-Phase Funnel (Zero-Popup Recon -> Targeted Build + Server Acceptance Gate)

1. **Phase 1 (Read-Only Recon)**: Pass `-Template recon` (`--template recon`) so Gemini Web uses only `workspace_snapshot` / `code_outline` / `code_search` / `batch_read` to map exact paths, line numbers, and edge cases with zero Allow popups.
2. **Phase 2 (Targeted Implementation)**: Pass `-Template build` (or `test`) with `-Acceptance` server-side acceptance commands. Instruct Gemini Web to batch edits into minimal `safe_patch` calls to minimize Allow/Deny prompts; if local acceptance fails, GemLatch automatically bounces the error back to Gemini Web until it passes or exhausts retries.

## 3. Single-Turn Write + Dispatch (No Split Turns, No Polling)

Combine writing the UTF-8 task file and running the dispatch script into **one shell command** (0 orchestrator tokens spent while waiting; **never** split file creation and dispatch into separate turns, and **never** poll in the background):

```powershell
# Windows (PowerShell): write task file and dispatch via absolute path in one command
$taskFile = Join-Path (Get-Location).Path '.gemlatch\task.md'
New-Item -ItemType Directory -Path (Split-Path $taskFile) -Force | Out-Null
[IO.File]::WriteAllText($taskFile, @'
# Task Goal
...
'@, [Text.UTF8Encoding]::new($false))
& "<GEMLATCH_DIR>\examples\dispatch-delegate.ps1" -TaskFile $taskFile -TargetDir (Get-Location).Path -Mode new -Template recon -Mention <YourAppName> -AutoSwitchWorkspace -UiMode task -WebModel "Pro,Thinking"

# Build + acceptance gate + cross-review + fallback models (adjust -WebModel to models available in your account, or omit to not enforce)
& "<GEMLATCH_DIR>\examples\dispatch-delegate.ps1" -TaskFile .gemlatch\build.md -TargetDir (Get-Location).Path -Mode new -Template build -Acceptance "preset:cargo_check","cargo test --locked" -CrossReview -FailOnReviewBlocker -Mention <YourAppName> -AutoSwitchWorkspace -UiMode task -WebModel "Pro,Thinking"

# Sequential batch queue (wakes orchestrator only once when all finish)
& "<GEMLATCH_DIR>\examples\dispatch-delegate.ps1" -BatchFile .gemlatch\batch.json -StopOnError -Mention <YourAppName> -WebModel "Pro,Thinking"
```

```bash
# macOS / Linux (Bash): heredoc write + dispatch in one command
mkdir -p .gemlatch
cat <<'EOF' > .gemlatch/task.md
# Task Goal
...
EOF
"<GEMLATCH_DIR>/examples/dispatch-delegate.sh" --task-file .gemlatch/task.md --target-dir "$(pwd)" --mode new --template build --acceptance "preset:cargo_check" --cross-review --fail-on-review-blocker --mention <YourAppName> --auto-switch-workspace --ui-mode task --web-model "Pro,Thinking"
```

- Pass `-Mode continue` / `--mode continue` on rework rounds to reuse the active chat tab without `@`-mentioning again.
- Cross-project dispatch: `-AutoSwitchWorkspace` / `--auto-switch-workspace` forwards `--workspace` to hot-switch the idle gateway, or start the gateway with explicit `--unrestricted-fs`; never bypass checks silently.
- Use `-Isolate` / `--isolate` for a separate worktree. For background dispatch, pass `-Detach` / `--detach` and wait with `gemlatch wait <task_id>`.

## 4. Layered Verification & 2-Round Circuit Breaker

1. **Read the compact JSON first (`<= 3 KB`)**: Inspect `status`, `exit_code`, `changed_files`, `acceptance_passed`/`acceptance_summary`, `risk_points`, and `review`. Full details (including `acceptance_history`) are persisted at `report_path` (`.mcp-trash/reports/<task_id>.json`) — read it only on demand instead of re-reading every modified file.
2. **Use `-CrossReview` for high-risk changes**: Prefer `--cross-review --fail-on-review-blocker` to have a second read-only session inspect the diff instead of reading large diffs in the orchestrator.
3. **2-round circuit breaker**: Cap rework for any subtask at `2` rounds; if round 2 still fails acceptance, stop delegating and finish locally.

## 5. Exit Codes, Quota Protection & Allow Card Red Lines

| Exit Code | Status | Action |
| :---: | :--- | :--- |
| `0` | `completed` | Proceed to layered verification |
| `1` | `local_error` | Fix CLI arguments or local script preflight |
| `2` | `failed` | Inspect `summary` / `blockers` / `acceptance_summary` (full `acceptance_history` at `report_path`); rework or trip circuit breaker |
| `3` | `needs_input` | Surface `questions` to user or clarify via script `-Mode continue` / `--mode continue` (native CLI `--continue`) |
| `4` | `needs_human` | Ask user to resolve Google login, captcha, or Allow/Deny card in Chrome |
| `5` | `timed_out` | Split task smaller or increase script `-TimeoutSec` / `--timeout-sec` (native CLI `--timeout-sec`) |
| `6` | `cancelled` | Task was cancelled (`task cancel` or Ctrl+C) |
| `7` | `completed_unreported` | Web stopped generating without `report_task_done`; inspect `web_reply_excerpt` or follow up via `-Mode continue` / `--mode continue` (native CLI `--continue`) |
| `10` | `gateway_unreachable` | **Stop immediately! Never fall back to burning host tokens on large tasks** — ask the user to start the Mode 2 gateway (`start-delegate.bat` or `start.ps1 -EnableDelegate`) |
| `11` | `workspace_conflict` / `outside_gateway_root` | Check active task lock (`-Force` / `--force`) or pass `-AutoSwitchWorkspace` / `--auto-switch-workspace` |
| `12` | `cdp_unavailable` | Check Chrome `--remote-debugging-port=9222` (on Windows run `scripts\start-chrome.ps1`) and login state |
| `13` | `gate_mismatch` | Check active Gemini Web `-UiMode` / `--ui-mode` or `-WebModel` / `--web-model` |
| `14` | `review_rejected` | `-CrossReview` / `--cross-review` found `BLOCKER` or `CHANGES_REQUESTED`; rework from `review` |
| `15` | `rate_limited` | Wait for the model cooldown indicated by `retry_after_sec` |

> **Exit Code `10` Stop-and-Notify Rule**: If dispatch returns exit code `10` (`gateway_unreachable` or `delegate_disabled`), **never fall back to executing heavy reading or multi-file edits on the host agent**; stop immediately and ask the user to start the Mode 2 gateway (`start-delegate.bat` or `scripts/start.ps1 -EnableDelegate`).
>
> **Allow Card & Security Red Lines**: **Never auto-click or bypass Allow/Deny cards**, never bypass Google login or captcha prompts, and never print `secret.key` or full private MCP URLs. Compliant efficiency practices: keep `recon`/`review` read-only (0 popups), batch writes into 1–2 multi-file `safe_patch` calls, fold tests into `-Acceptance` server-side gates, and optionally use Gemini Web's native per-conversation allow toggle if offered in the UI.