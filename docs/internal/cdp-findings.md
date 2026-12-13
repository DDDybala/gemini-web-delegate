> **内部开发参考，非用户文档** (Internal developer reference, not user-facing documentation.)

# Chrome CDP & Gemini Web DOM Reference

> **Status**: Baseline DOM selectors & protocol contract for Chrome CDP (`--remote-debugging-port=9222`). All selectors rely on stable semantic DOM attributes (`role`, `aria-label`, `contenteditable`, Angular custom element tags), are **100% overridable via external TOML** (`--selectors path/to/selectors.toml`), and can be verified on any machine via `gemlatch task probe-cdp --cdp-port 9222`.

## 1. Chrome CDP Launch & Discovery

Launch Chrome with loopback remote debugging and a dedicated `--user-data-dir` (starting with Chrome 136, the default user data directory silently ignores `--remote-debugging-port`; sign in to Gemini once in the separate profile):

```powershell
# Windows
chrome.exe --remote-debugging-port=9222 --user-data-dir="%LOCALAPPDATA%\gemlatch-chrome-profile"
# macOS
open -na "Google Chrome" --args --remote-debugging-port=9222 --user-data-dir="$HOME/.gemlatch-chrome-profile"
# Linux
google-chrome --remote-debugging-port=9222 --user-data-dir="$HOME/.gemlatch-chrome-profile"
```

- Discovery endpoint: `GET http://127.0.0.1:9222/json/list`
- New tab endpoint: `PUT http://127.0.0.1:9222/json/new?https://gemini.google.com/app` (with `GET` fallback for older Chrome builds)
- Target WebSocket URL: `webSocketDebuggerUrl` (`ws://127.0.0.1:9222/devtools/page/<targetId>`)
- **HTTP Keep-Alive Note**: Chrome's built-in CDP HTTP server ignores `Connection: close` and keeps TCP connections open after sending `Content-Length` bytes; `src/local_http.rs` terminates reads immediately upon receiving `Content-Length` bytes (or chunked EOF).

## 2. Gemini Web DOM Selectors (Default Table)

Prioritizes semantic attributes and custom elements over minified class names:

| Element | Default Selectors (ordered fallback) | Notes |
|---|---|---|
| Prompt input | `div.ql-editor[contenteditable="true"]`, `rich-textarea [contenteditable="true"]`, `div[role="textbox"][contenteditable="true"]` | Must use CDP `Input.insertText` after focusing; never mutate `.innerText` directly or Angular/Quill will keep Send disabled. |
| Send button | `button[aria-label*="Send"]`, `button[data-test-id="send-button"]`, `button.send-button` | Check `!disabled && aria-disabled !== "true"`. Fallback to CDP `Input.dispatchKeyEvent` (`Enter`). |
| Stop generating button | `button[aria-label*="Stop"]`, `button[data-test-id="stop-button"]`, `button.stop-button` | Presence indicates Gemini Web is actively streaming/generating. |
| Assistant response container | `model-response`, `message-content`, `[data-test-id*="model-response"]`, `.model-response-text` | Read last visible element's `.innerText`. |
| Mention (`@app`) popup items | `[role="option"]`, `[role="menuitem"]`, `mat-option`, `.mention-item` | Poll up to 2s after `Input.insertText("@<name>")`; click matching item or press `Enter`/`Tab`. |
| Tool approval (Allow/Deny) card | `button[aria-label*="Allow"]`, `button[data-test-id*="allow"]` + visible button text matching `Allow` / `Deny` | Never auto-clicked; triggers `NeedsHuman` warning + stderr bell `\x07` and `--approval-timeout-sec` grace window. |
| Login / Auth wall | URL containing `accounts.google.com` or `servicelogin`, or `Sign in` gate | Immediately exits with code `4` (`NeedsHuman`). |
| Rate-limit / Captcha banner | Visible text matching captcha / rate-limit / unusual traffic patterns | Immediately exits with code `4` (`NeedsHuman`). |
| UI mode button (`mode_button`) | `gem-segmented-button button`, `button[aria-pressed]` | Detects/switches active `chat` or `task` mode (excludes sidenav). |
| Model picker (`model_picker`) | `button[data-test-id="bard-mode-menu-button"]`, `button[aria-label*="mode picker"]` | Reads active model label (`innerText` or `aria-label` `currently ...`) and opens dropdown. |
| Model option (`model_option`) | `[role="menuitemradio"]`, `gem-menu-item`, `[data-test-id^="bard-mode-option-"]`, `[role="menuitem"]` | Matches expected `--web-model` tokens inside the opened model menu. |

## 3. `report_task_done` Annotations & Sentinel Fallback

- `get_pending_task` is annotated `readOnlyHint: true, destructiveHint: false` -> **zero Allow/Deny confirmation prompts**.
- `report_task_done` is honestly annotated `readOnlyHint: false, destructiveHint: false, idempotentHint: true`.
- If Gemini Web Developer Mode still displays an Allow/Deny card for `report_task_done`, or if the model finishes without calling the tool, `gemini_dom.rs` + `delegate.rs` provide a fail-closed fallback:
  1. One optional nudge (enabled by default; pass `--no-nudge` to disable) after DOM settles idle for 3 consecutive samples (~6s).
  2. By default, `report_task_done` MCP receipts are the sole trusted completion signal; any `GEMLATCH_DONE:` line in reply text is ignored. Only when `--allow-text-sentinel` is explicitly passed, the sentinel JSON's `task_id` matches the active task, and no server-side `acceptance_commands` gate is configured does `GEMLATCH_DONE:` take effect as a fallback (otherwise tasks with `acceptance_commands` are forced to `CompletedUnreported`, exit `7`).
  3. If no trusted sentinel applies, heuristic classification into `NeedsInput` (exit `3`, when there is no git diff and the reply ends with `?`/`？`) vs `CompletedUnreported` (exit `7`) with `web_reply_excerpt` + `git_diff_stat`.

## 4. Live Calibration Command

Run against a live Chrome session with Gemini Web open to verify all selectors immediately:

```powershell
gemlatch task probe-cdp --cdp-port 9222
```
