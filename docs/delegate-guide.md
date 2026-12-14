# GemLatch `delegate` 使用指南

GemLatch 提供 **本地任务总线 + 纯 Rust CDP 闭环委派 + 服务端验收门 + 交叉审查 + 批量队列**，让 Antigravity（或任何本地 CLI/IDE Agent）仅负责规划、验收与交付，把高 Token 的读码、改码与编译修错闭环交给已登录的 Gemini Web Custom MCP App 执行。

## 1. 启动前提

### 1.1 以远程调试端口启动独立配置目录 Chrome（仅回环 `127.0.0.1`）

```powershell
# Windows 一键脚本（推荐：自动探测 9222 端口、定位 chrome.exe 并创建独立 profile；双击 start-delegate.bat 时也会自动调用）
.\scripts\start-chrome.ps1

# Windows 手动命令（PowerShell: auto-locate chrome.exe and expand $env:LOCALAPPDATA）
$chrome = @(
  "$env:ProgramFiles\Google\Chrome\Application\chrome.exe",
  "${env:ProgramFiles(x86)}\Google\Chrome\Application\chrome.exe",
  "$env:LOCALAPPDATA\Google\Chrome\Application\chrome.exe"
) | Where-Object { Test-Path $_ } | Select-Object -First 1
if (-not $chrome) { throw "chrome.exe not found in standard paths; specify its full path manually." }
& $chrome --remote-debugging-port=9222 --user-data-dir="$env:LOCALAPPDATA\gemlatch-chrome-profile"
```

```bash
# macOS
open -na "Google Chrome" --args --remote-debugging-port=9222 --user-data-dir="$HOME/.gemlatch-chrome-profile"
# Linux
google-chrome --remote-debugging-port=9222 --user-data-dir="$HOME/.gemlatch-chrome-profile"
```

> **Chrome 136+ 与安全提示**：自 Chrome 136 起，默认用户配置目录会静默忽略 `--remote-debugging-port`，因此必须配合独立 `--user-data-dir=<path>`，首次需在该独立 profile 中登录一次 Gemini。`--remote-debugging-port=9222` 默认仅绑定本机回环 `127.0.0.1`。GemLatch 的 CDP 客户端严格拒绝任何非 `127.0.0.1`/`localhost` 地址，绝不外发公网请求，也不会绕过 Google 登录、人机校验或 Allow/Deny 确认卡片。

### 1.2 开启 `--enable-delegate` 启动网关

```powershell
# Windows 发布包根目录可直接双击 start-delegate.bat（自动拉起网关并检测/启动调试版 Chrome 9222），或运行 PowerShell 一键脚本
.\scripts\start.ps1 -Workspace "D:\path\to\your\project" -EnableDelegate

# 或手动启动
gemlatch --root D:\path\to\your\project --allowlist .\allowlist.toml --key-file .\secret.key --enable-delegate
```

默认不加 `--enable-delegate` 时仍保持 **8 工具（安全模式）/ 9 工具（`--enable-shell-exec`）**；开启后增加 `get_pending_task`（纯只读）与 `report_task_done`（变为 10 / 11 工具）。也可在 `allowlist.toml` 中设置 `enable_delegate = true`。

> **重要提示**：**首次从模式一（8 工具）切到模式二（10 工具）时，务必回 Gemini 网页端 Developer Mode 刷新 / 重新保存一次 MCP App，确认工具数变为 10 个后再派单**（Gemini 网页端会缓存旧工具列表）。

### 1.3 `gemlatch install-rule` 一键安装主 Agent 全局规则

无需手动复制模板并替换绝对路径，直接运行 `gemlatch install-rule` 即可把委派规则写入对应宿主 Agent 的规则位置（自动填入当前 `gemlatch` 所在目录绝对路径与 `--mention` 名称）：

```bash
gemlatch install-rule --agent antigravity --mention <YourAppName>
```

| 参数 | 说明 |
|---|---|
| `--agent antigravity\|claude\|cursor` | 目标宿主 Agent（必填） |
| `--mention <name>` | Gemini Web 中绑定的 Custom MCP App 名称（默认 `gemlatch`） |
| `--lang zh\|en` | 规则语言（默认 `zh`） |
| `--scope global\|project` | 写入全局配置或当前项目配置（Antigravity / Claude 默认 `global`，Cursor 默认 `project` 且不支持 `global`，除非显式指定 `--output`） |
| `--ui-mode <mode>` | 可选，预设默认 `-UiMode` / `--ui-mode` 门禁（如 `task`） |
| `--web-model <models>` | 可选，预设默认 `-WebModel` / `--web-model` 门禁（如 `"Pro,Thinking"`） |
| `--dry-run` | 仅预览写入路径与内容，不实际落盘 |

各 Agent 默认写入路径：
- **Antigravity**：`~/.gemini/config/rules/gemlatch-delegation.md`（保留 `trigger: always_on` frontmatter）。
- **Claude Code**：global 为 `~/.claude/CLAUDE.md`，project 为当前目录 `CLAUDE.md`（使用幂等标记块更新，不破坏已有内容）。
- **Cursor**：当前项目 `.cursor/rules/gemlatch-delegation.mdc`（Cursor `.mdc` frontmatter 格式）。

## 2. 诊断与常用命令

```powershell
# 0. 一键全链路体检（网关 + delegate 模式 + Chrome CDP + Gemini 登录与输入框）
gemlatch doctor --port 3006 --cdp-port 9222
gemlatch doctor --port 3006 --skip-cdp   # 仅检查模式一本地网关

# 1. 体检 Chrome CDP 连接、Gemini 标签页、登录态与 DOM 选择器
gemlatch task probe-cdp --cdp-port 9222

# 2. 发起新对话委派（阻塞直到完工，等待期间上层 Agent 0 Token）
gemlatch delegate --task-file .gemlatch/task.md --mention gemlatch --new-chat --format json

# 3. 验收不通过时复用同一会话打回返工（跳过 @ 唤醒）
gemlatch delegate --task-file .gemlatch/review.md --continue --format json

# 4. 查看当前任务状态与 MCP 心跳 / 取消卡死任务
gemlatch task status --port 3006
gemlatch task cancel --port 3006 <task_id> --abort-inflight

# 5. 查看或热切网关工作区（仅本机回环可用，且要求无活跃任务/飞行中写入）
gemlatch workspace get --port 3006
gemlatch workspace set D:\path\to\another\project --port 3006

# 6. 派单时自动热切工作区（无需重启网关）
gemlatch delegate --task-file .gemlatch/task.md --workspace D:\path\to\another\project --mention gemlatch --new-chat --format json

# 7. 任务模板 + 服务端验收门 + 第二会话交叉审查 + 候选模型回退
gemlatch delegate --task-file .gemlatch/build.md --template build --acceptance "preset:cargo_check" --acceptance "cargo test --locked" --cross-review --fail-on-review-blocker --web-model "Pro,Thinking" --format json

# 8. 顺序执行批量任务队列（全部完成后只唤醒一次）
gemlatch delegate-batch --batch-file .gemlatch/batch.json --stop-on-error --web-model "Pro,Thinking" --format json
```

#### `gemlatch doctor` 输出样例

当 Chrome 136+ 未以独立 `--user-data-dir` 开启 CDP `9222` 端口时，运行 `gemlatch doctor` 会定位到 `cdp_connection` 失败并给出可直接复制的启动 `Hint`：

```text
[PASS] gateway: reachable on 127.0.0.1:3006 (version=0.6.6, tools=10, fs_mode=sandbox, root=D:\path\to\your\project)
[PASS] tunnel: active (ngrok, https://your-domain.ngrok-free.app)
[PASS] delegate_mode: enable_delegate=true (get_pending_task & report_task_done active)
[FAIL] cdp_connection: cannot connect to 127.0.0.1:9222: connection refused
  Hint: On Windows, run .\scripts\start-chrome.ps1 -CdpPort 9222. Chrome 136+ requires a dedicated --user-data-dir. Manual PowerShell launch: $chrome = @("$env:ProgramFiles\Google\Chrome\Application\chrome.exe", "${env:ProgramFiles(x86)}\Google\Chrome\Application\chrome.exe", "$env:LOCALAPPDATA\Google\Chrome\Application\chrome.exe") | Where-Object { Test-Path $_ } | Select-Object -First 1; & $chrome --remote-debugging-port=9222 --user-data-dir="$env:LOCALAPPDATA\gemlatch-chrome-profile" (macOS: open -na "Google Chrome" --args --remote-debugging-port=9222 --user-data-dir="$HOME/.gemlatch-chrome-profile"; Linux: google-chrome --remote-debugging-port=9222 --user-data-dir="$HOME/.gemlatch-chrome-profile")
[SKIP] gemini_tab: skipped because CDP connection failed
[SKIP] gemini_language: skipped because CDP connection failed
[SKIP] gemini_login: skipped because CDP connection failed
[SKIP] gemini_input: skipped because CDP connection failed
Summary: 1 check(s) failed; resolve the Hint(s) above and re-run `gemlatch doctor`.
```

全部就绪时，`gemlatch doctor` 会输出完整 `[PASS]` 状态以及当前观测到的 `ui_mode`、`web_model`，并附带 `tunnel`（本地隧道轻量检测，macOS 自动回退探测 `/Applications/Tailscale.app/Contents/MacOS/Tailscale`，未检测到时输出 `[WARN]` 而不阻塞退出码）与 `gemini_language`（检测页面 `lang` 属性，非 `en*` 时输出 `[WARN]` 提示切至 English (US)）两项检查：

```text
[PASS] gateway: reachable on 127.0.0.1:3006 (version=0.6.6, tools=10, fs_mode=sandbox, root=D:\path\to\your\project)
[PASS] tunnel: active (ngrok, https://your-domain.ngrok-free.app)
[PASS] delegate_mode: enable_delegate=true (get_pending_task & report_task_done active)
[PASS] cdp_connection: connected to 127.0.0.1:9222 (2 page tab(s))
[PASS] gemini_tab: found 'Gemini' (https://gemini.google.com/app/9f3eb000901ad530)
[PASS] gemini_language: page lang='en-US' (English UI)
[PASS] gemini_login: logged in (ready_state=complete)
[PASS] gemini_input: input_ready=true, ui_mode=task, web_model=Pro, url=https://gemini.google.com/app/9f3eb000901ad530
Summary: all active checks passed (port=3006, cdp_port=9222, skip_cdp=false).
```

上述示例启用 delegate、关闭 shell_exec/read_image，因此提供 10 个工具；实际数量随配置变化。

### 2.1 `--ui-mode` 与 `--web-model` 硬性门禁（Fail-Closed）

`gemlatch delegate` 支持强制校验 Gemini Web 的 UI 模式与模型名称，未达标时**直接取消远端任务并以退出码 `13`（`gate_mismatch`）拒发**，避免误在普通对话或非目标模型上空耗额度：

- **参数优先级**：CLI 参数（`--ui-mode` / `--web-model`） > 环境变量（`GEMLATCH_UI_MODE` / `GEMLATCH_WEB_MODEL`） > 默认值（`delegate` 子命令默认 `None`；`mcp-stdio` 未指定时默认 `task`，传 `--ui-mode none` 或 `auto` 可关闭强制切换，单次 `agy_run` 还可在 `options.ui_mode` 中覆盖）。
- **模式切换恢复**：当 `ensure_ui_mode` 在新开标签页上实际切换了 `ui_mode` 且随后 `send_prompt` 遇到 `SendFailed` 时，Watchdog 会执行一次 `reload_ignore_cache` 后再重试发送，避免未刷新标签页 `@` 提及弹层失效。
- **匹配语义**：
  - `--ui-mode`：忽略大小写的精确匹配（如 `task` / `chat`）。模式探测和切换共用同一套控件发现逻辑：优先使用 `selectors.toml` 的 `mode_button`，并兼容可见按钮、ARIA button/tab/menuitem 等语义控件；名称从精确文本、`aria-label`、`title`、显式 mode data 属性识别。控件必须位于输入区所属主区域，且可见、可操作、未禁用。当前状态由控件自身的 `aria-pressed`、`aria-selected`、`aria-current` 或明确的选中 class token 判断。发现 Task 按钮本身不会被当作已经处于 Task。
  - `--web-model`：支持逗号分隔或重复传参的候选模型列表（如 `"Pro,Thinking"`），按优先级依次匹配；按非字母数字分词，选择菜单项时优先精确匹配，再回退子集包含匹配。
- **执行链路**：`ensure_ui_mode`（`--continue` 续接时若 DOM 切换栏不可见，可回退校验 `delegate-session.json` 中已保存的 `ui_mode`） → `ensure_web_model` → 发送前 `probe_page` 二次复核。

若 Gemini 更新后无法发现模式控件，委派会继续 fail-closed 并返回退出码 `13`。可用 `gemlatch task probe-cdp --cdp-port 9222` 检查 `ui_mode`，或通过 `selectors.toml` 的 `mode_button` 配置经页面验证的选择器：

```toml
mode_button = ["gem-segmented-button button", "button[aria-pressed]"]
```

自定义选择器只影响控件发现；控件仍须通过可见性、可操作性、区域和选中状态检查。

```powershell
# 同时要求处于 task 模式且使用指定模型
gemlatch delegate --task-file .gemlatch/task.md --mention gemlatch --ui-mode task --web-model Pro --format json
```

### 2.2 `probe-cdp` 与委派报告新增字段

`gemlatch task probe-cdp` 的 `probe` 对象、`delegate` 最终 JSON/Markdown 报告以及 `.mcp-trash/delegate-session.json` 均包含当前观测到的 `ui_mode` 与 `web_model`（不存在时在报告中自动省略）：

```json
// gemlatch task probe-cdp --cdp-port 9222（节选）
{
  "ok": true,
  "gemini_tab_found": true,
  "probe": {
    "url": "https://gemini.google.com/app/9f3eb000901ad530",
    "logged_in": true,
    "input_ready": true,
    "ui_mode": "task",
    "web_model": "Pro"
  }
}
```

```json
// gemlatch delegate --format json（节选）
{
  "task_id": "task_20261202_095051_377ec4",
  "status": "completed",
  "chat_url": "https://gemini.google.com/app/9f3eb000901ad530",
  "ui_mode": "task",
  "web_model": "Pro",
  "summary": "..."
}
```

### 2.3 本机热切工作区与显式 `--unrestricted-fs` 自由模式

- **本机热切工作区（默认安全模式可用）**：通过 `POST /local/workspace`、`gemlatch workspace set <PATH>` 或 `gemlatch delegate --workspace <DIR>`（以及派单脚本 `-AutoSwitchWorkspace` / `--auto-switch-workspace`），可在**无活跃任务且无飞行中写入**时原子切换网关 `--root`（忙碌返回 `409 Conflict`，安全模式下目标目录包含 `allowlist.toml` / `secret.key` 返回 `400`；接口受 `local_only` 中间件保护，经公网隧道访问一律 `403`）。
- **显式 `--unrestricted-fs` 自由模式（Safe-by-Default）**：默认关闭；仅当启动时显式传入 `--unrestricted-fs` 或在 `allowlist.toml` 中设置 `allow_unrestricted_fs = true` 时启用。开启后允许工具使用绝对路径与 `..` 跨目录/跨盘读写，并支持省略 `--root`（默认当前目录）；但 **`allowlist.toml`、`secret.key`、`.git`、`.mcp-trash` 与 NTFS ADS (`:`) 仍强制受保护并拒绝访问**。

### 2.4 核心特性速览

- **任务书模板（`--template recon|build|test|review`）**：由服务端在 `get_pending_task` 中自动注入标准化工具约束与汇报规范。
- **服务端验收门（`--acceptance` / `--acceptance-note` / `--acceptance-cwd` / `--acceptance-timeout-sec` / `--max-acceptance-retries`）**：`report_task_done` 触发服务端真实执行命令（支持 `preset:<name>`），失败则自动打回 Web 端修错直至通过或耗尽重试上限。
- **两层汇报（`--max-stdout-bytes` 默认 `3072` + `--report-path`）**：stdout 严格控制在 `<= 3 KB` 内，完整报告自动落盘至 `.mcp-trash/reports/<task_id>.json` 按需读取。
- **第二会话交叉审查（`--cross-review` / `--review-model` / `--review-timeout-sec` / `--fail-on-review-blocker`）**：任务完成后另开独立只读会话审查 `git diff`，不污染主任务会话；若发现 `BLOCKER` 或 `CHANGES_REQUESTED` 且开启 `--fail-on-review-blocker`，返回退出码 `14`。
- **批量队列（`gemlatch delegate-batch --batch-file`）**：顺序执行 JSON 清单中的多个独立子任务，支持 `--stop-on-error` 与优先级退出码聚合（单个任务项支持 `"attach": [...]` 与 `"attach_any": true/false`）。

### 2.5 本地图片与文档附件（`--attach` / `--attach-any`）

由于 Gemini Web Developer Mode 云端 MCP 桥当前会剥离 MCP 工具返回的 `ImageContent` 图像块，需要在 Gemini 网页端查看本机图片、截图、PDF 或文档时，请直接通过模式二原生附件通道上传：

```powershell
# 启动网关时配置只读外部目录白名单（严禁写入与作为命令 cwd）
gemlatch --root D:\path\to\your\project --enable-delegate --read-root shots=C:\Users\you\Pictures\Screenshots

# 派单时可重复传入 --attach（支持工作区路径、@alias/rel/path 与白名单内绝对路径）
gemlatch delegate --prompt "分析这张 UI 截图与需求文档" --template recon --mention gemlatch --attach @shots/ui.png --attach docs/spec.pdf --format json

# 确需上传白名单外文件或敏感文件名时，须显式传 --attach-any（网关控制文件仍永久禁止）
gemlatch delegate --prompt "检查临时日志" --attach C:\temp\debug.log --attach-any --format json
```

- **安全边界（Fail-Closed）**：默认仅允许位于 `workspace_root ∪ extra_read_roots` 内、`<= 20 MiB` 的普通文件，禁止 `..` 穿越与符号链接逃逸，默认拦截 `.env*`、`id_rsa*`、`id_ed25519*`、`id_ecdsa*`、`id_dsa*`、`*.pem`、`*.p12`、`*.key`；受保护网关控制文件（`allowlist.toml`、`secret.key`、`current-mcp-url.txt`、`.runtime`）即使传入 `--attach-any` 亦永久禁止。校验失败在触碰 Chrome 前即返回退出码 `1`。
- **上传与就绪保障**：优先通过 CDP `Page.setInterceptFileChooserDialog` + 受信任点击触发 `Page.fileChooserOpened`（并回退 `DOM.querySelector`），上传后等待预览芯片渲染且加载动画消失再发 Prompt；超时或被网页拒绝返回退出码 `12`，绝不静默丢附件继续发消息。
- **可选环境变量**：`GEMLATCH_ATTACH_TIMEOUT_SEC`（附件预览等待超时，默认 `30`，范围 `1..=120`）；`GEMLATCH_READY_TIMEOUT_SEC`（新标签页冷启动输入框就绪超时，默认 `60`，范围 `1..=300`）。

## 3. 退出码规范

| 退出码 | 状态 | 含义 |
| :---: | :--- | :--- |
| `0` | `completed` | 任务完成，可检查 `report_path` 与改动验收 |
| `1` | `local_error` | 本地参数或脚本前置错误 |
| `2` | `failed` | Gemini Web 回报失败，或服务端 `--acceptance` 耗尽重试仍未通过 |
| `3` | `needs_input` | Gemini Web 提出澄清问题（见 `questions` / `web_reply_excerpt`） |
| `4` | `needs_human` | 登录过期、人机校验或 Allow/Deny 确认卡片超时，需切去 Chrome 人工处理 |
| `5` | `timed_out` | 超过 `--timeout-sec` |
| `6` | `cancelled` | 任务被取消（`task cancel` 或 `Ctrl+C`） |
| `7` | `completed_unreported` | Web 停止生成但未调用 `report_task_done`（默认不采信文本中的 `GEMLATCH_DONE:`；仅在显式开启 `--allow-text-sentinel`、`task_id` 匹配且未配置服务端 `--acceptance` 门时作为兜底生效），可查看 `web_reply_excerpt` |
| `10` | `gateway_unreachable` | 网关未启动或未开启 `--enable-delegate` |
| `11` | `workspace_conflict` | 存在未完成的活跃任务（可传 `--force`）或目标目录位于 `gateway_root` 外 |
| `12` | `cdp_unavailable` | Chrome CDP 不可达或页面未就绪 |
| `13` | `gate_mismatch` | 当前 `--ui-mode` 或 `--web-model` 不满足门禁要求 |
| `14` | `review_rejected` | `--cross-review` 发现 `BLOCKER` / `CHANGES_REQUESTED` 且开启 `--fail-on-review-blocker` |
| `15` | `rate_limited` | Gemini Web 模型限流，`retry_after_sec` 表示重试前的等待秒数 |

## 4. 自定义 DOM 选择器覆盖

若 Gemini Web 前端更新导致默认选择器失效，无需重新编译，传入 `--selectors path\to\selectors.toml` 即可覆盖：

```toml
input = ['div.ql-editor[contenteditable="true"]', 'rich-textarea [contenteditable="true"]', 'div[role="textbox"][contenteditable="true"]']
send_button = ['button[aria-label*="Send"]', 'button[aria-label*="发送"]', 'button[aria-label*="提交"]', 'button[data-test-id="send-button"]', 'button.send-button']
stop_button = ['button[aria-label*="Stop"]', 'button[aria-label*="停止"]', 'button[data-test-id="stop-button"]', 'button.stop-button']
assistant_message = ['model-response', 'message-content', '[data-test-id*="model-response"]', '.model-response-text']
mention_option = ['[role="option"]', '[role="menuitem"]', 'mat-option', '.mention-item']
approval_button = ['button[aria-label*="Allow"]', 'button[aria-label*="允许"]', 'button[data-test-id*="allow"]']
mode_button = ['gem-segmented-button button', 'button[aria-pressed]']
model_picker = ['button[data-test-id="bard-mode-menu-button"]', 'button[aria-label*="mode picker"]']
model_option = ['[role="menuitemradio"]', 'gem-menu-item', '[data-test-id^="bard-mode-option-"]', '[role="menuitem"]']
upload_button = ['button[aria-label*="Upload & tools"]', 'button[aria-label*="Upload"]', 'button[aria-label*="Add files"]', 'button[aria-label*="上传"]', 'button[aria-label*="添加文件"]', 'button[data-test-id="open-upload-menu-button"]', 'button[data-test-id="local-images-files-uploader-button"]']
upload_menu_item = ['.cdk-overlay-container gem-menu-item', '.cdk-overlay-container [role="menuitem"]', 'button[data-test-id="local-images-files-uploader-button"]', 'gem-menu-item', '[role="menuitem"]']
file_input = ['input[type="file"][name="Filedata"]', 'images-files-uploader input[type="file"]', 'input[type="file"].hidden-file-input', 'input[type="file"]']
attachment_preview = ['uploader-file-preview', '[data-test-id*="file-preview"]', '.file-preview-chip', 'file-preview', 'gem-media-attachment']
```

## 5. 开箱即用模板（省额委派规则与单回合派单脚本）

仓库 `examples/` 目录内置了可直接复用的委派规则与跨平台单回合派单脚本：

- **委派规则模板**：[`examples/delegation-rule.md`](../examples/delegation-rule.md)（中文）与 [`examples/delegation-rule.en.md`](../examples/delegation-rule.en.md)（English），可直接复制到 Antigravity（`~/.gemini/config/rules/`）、Claude Code（`CLAUDE.md`）或 Cursor（`.cursor/rules/`），并按需调整项目路径、Mention 名称与 `--ui-mode` / `--web-model` 门禁。
- **单回合派单脚本**：
  - Windows PowerShell：[`examples/dispatch-delegate.ps1`](../examples/dispatch-delegate.ps1)
  - Linux / macOS Bash：[`examples/dispatch-delegate.sh`](../examples/dispatch-delegate.sh)

脚本会绕过代理检查 `/health`（不可达返回 `10`），并校验目标目录（越出 `gateway_root` 返回 `11`）。目标目录位于 `gateway_root` 的子目录且传了 `-Acceptance` / `--acceptance` 时，脚本默认用仓库相对路径填充 `--acceptance-cwd`。`-AutoSwitchWorkspace` / `--auto-switch-workspace` 支持单任务与 `-BatchFile` / `--batch-file` 模式热切工作区。

脚本支持 `-Template` / `-TaskText` / `-Acceptance` / `-CrossReview` / `-BatchFile` / `--ui-mode` / `--web-model`。可通过 `GEMLATCH_WEB_MODEL` 或参数指定模型。

单任务模式还透传 `-Isolate` / `--isolate`、`-BaseRef` / `--base-ref`、`-ExportPatchOnly` / `--export-patch-only`、`-ShareCargoTarget` / `--share-cargo-target`、`-Detach` / `--detach`、`-AllowWrite` / `--allow-write` 和 `-ForbidWrite` / `--forbid-write`。PowerShell 可用数组传入多个路径模式，Bash 可重复传入相应选项。前台新对话遇到输入框冷启动超时（退出码 `1` 或 `12`）时，脚本会自动重试一次。

## 6. FAQ：为什么 Gemini 网页端会一直弹 Allow / Deny 授权窗口？如何减少弹窗？

### 为什么会弹窗？
这是 **Google Gemini Developer Mode 的原生安全机制**：
- 声明了 `readOnlyHint: true` 的只读工具（`workspace_snapshot`、`code_outline`、`code_search`、`batch_read`、`git_diff`、`get_pending_task`）默认 **0 弹窗**自动放行；
- 写文件工具（`safe_patch`、`rollback_last`）和执行命令工具（`scoped_exec`、`shell_exec`）会被 Gemini 网页端强制拦截并弹出 **Allow / Deny** 确认卡片；
- **GemLatch 合规红线**：严禁通过 CDP 自动代点 Allow 或绕过安全确认卡片。检测到 Allow / Deny 确认卡片时，CLI 会即时在终端响铃提示并在桌面端弹出提醒通知（不会自动点击，设置 `GEMLATCH_NO_NOTIFY=1` 可静音桌面通知）。

### 如何合规减少弹窗？
1. **两阶段漏斗（Recon → 一次合并施工）**：先用 `-Template recon` 让 Gemini 纯只读摸清所有路径与行号（0 弹窗），再用 `-Template build` 要求它把所有文件改动合并成 **1–2 次多文件 `safe_patch`** 一次性提交，而不是改一个文件弹一次。
2. **用 `-Acceptance` 服务端验收门替代对话内跑命令**：把 `cargo check` / `cargo test` / `pytest` 等放进 `--acceptance`（或 `-Acceptance`），由网关在 `report_task_done` 后直接在本地执行并打回报错，省掉 Gemini 在对话里反复调用 `scoped_exec` 的弹窗。
3. **按需使用 Gemini 原生“本对话始终允许”选项**：在可信仓库中，若 Gemini 网页端官方弹窗提供了类似“本对话始终允许”的原生勾选/选项，可由用户本人按需手动开启。

> **重要澄清**：`--unrestricted-fs`（自由模式）**仅放开跨目录/跨盘路径边界**，**不会**关闭或减少 Gemini 网页端的 Allow / Deny 确认卡片。

## 隔离派单与后台等待

```powershell
gemlatch delegate --isolate --detach --task-file task.md --allow-write "src/**" --forbid-write "Cargo.toml"
gemlatch wait <task_id> --timeout 600 --format json
```

隔离 checkout 在系统缓存目录中从 `HEAD` 或 `--base-ref` 建立。原工作区的未提交改动不会进入 checkout。网关同一时刻持有一个租约，隔离期间外部工作区切换返回 `409 workspace_conflict`。`--share-cargo-target` 可复用原仓库的 Cargo 构建目录。

成功交付生成以任务 base 为父提交的单个完整提交，报告包含 `commit_sha`、`delivery_tree`、`diff_stat` 和 `merge_command`。此提交由 `refs/gemlatch/deliveries/<task_id>` 保持可达，原隔离分支历史不被重写。多提交和剩余未提交变更一起参与交付；子目录任务只交付约定目录内的内容。base 不再是 HEAD 的祖先、分支变化或验证失败时，不返回交付命令并保留 worktree。

`--export-patch-only` 支持文本和二进制新增、修改及删除。`delivery_patch_path` 指向经过应用验证的原始交付补丁，位于 `.runtime/<port>/reports/recovery/<task_id>/`；在具有相同 base 的仓库中使用 `git apply --binary <delivery_patch_path>` 应用。`recovery_path` 指向完整 worktree 恢复补丁，包含交付范围外及被 Git 忽略的普通文件；`recovery_sha256` 是校验值。运行时目录和快照垃圾目录不参与此类 Git 交付。普通 `patch_path` 用于检查；`patch_applicable=false` 表示已脱敏或缺少二进制 payload，不能用于恢复。

原始恢复产物可能含秘密，不经过文本脱敏，不应上传、粘贴到 MCP 报告或提供给不受信任调用方。其目录在 Unix 下限制为当前用户访问（0700，文件 0600），Windows 下取消继承权限并授予当前用户 SID 完全控制。它们一直保留，直到用户确认交付或恢复完成后显式清理。对外检查补丁执行脱敏且不包含 Git 二进制编码内容。 捕获和验证通过临时 Git index 完成，文件内容也会成为原仓库对象库中的 Git blob，因此原仓库及其 `.git` 目录必须属于相同受信任的本地访问边界；恢复目录权限不能隔离已共享的 Git 对象库。

清理 worktree 前会重新捕获内容，验证持久化 manifest、产物哈希，并将恢复补丁应用到独立 Git index，比较完整树。`artifact_status=verified` 表示产物验证成功；`empty` 表示没有变更；`worktree_retained` 表示保全、交付或验证失败，`retained_worktree` 和 `preservation_error` 给出位置和原因。导出超过 8 MiB、写入失败、恢复校验失败或收集后发生新修改时，自动清理被阻止。解除磁盘、权限或大小限制并重新成功收集后才可重试清理，不能只删除错误标记。完整报告和冷却状态仍位于 `.runtime/<port>/`。


`--detach` 输出任务 ID 和后台 worker PID。`wait` 仅读取回环长轮询和已持久化的报告，可反复运行。`wait` 超时会返回退出码 `5`，后台任务仍可继续。登录、CAPTCHA 和审批卡返回 `4`。模型限流返回 `15` 与 `retry_after_sec`，下次派单会跳过冷却中的 `--web-model` 候选项。
