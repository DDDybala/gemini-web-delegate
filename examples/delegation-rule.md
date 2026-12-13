---
trigger: always_on
description: "Quota-first orchestration rule: reserve the host agent for planning, task specs, and lightweight acceptance while delegating heavy reading, multi-file edits, and build/test loops to Gemini Web via GemLatch."
---
# GemLatch 省额 5 法则 Delegation Rule 模板

> **一键安装（推荐）**：在 GemLatch 解压或仓库根目录执行：
> ```bash
> gemlatch install-rule --agent antigravity --mention <YourAppName>
> ```
> 同样支持 `--agent claude` 与 `--agent cursor`，会自动写入对应规则位置并填入 `<GEMLATCH_DIR>` 绝对路径与 App 名称。
>
> **手动安装**：
> - **Antigravity**：复制到 `~/.gemini/config/rules/gemlatch-delegation.md` 时**必须保留顶部 YAML frontmatter**（缺省会被静默忽略）；或者直接放入免 frontmatter 的 `~/.gemini/config/GEMINI.md`。
> - **Claude Code**：粘贴到 `~/.claude/CLAUDE.md` 或项目 `CLAUDE.md` 时去掉顶部 YAML frontmatter。
> - **Cursor**：保存为 `.cursor/rules/gemlatch-delegation.mdc` 并按 Cursor 格式调整 frontmatter（如 `alwaysApply: true`）。
>
> **跨项目全局规则必改**：下方命令中的 `<GEMLATCH_DIR>` 用作全局规则时**必须替换为 GemLatch 解压或仓库的实际绝对路径**，否则切到其他项目会找不到脚本。按需微调 `-Mention` / `--mention` 名称及 `-UiMode` / `-WebModel` 门禁参数。

## 1. 回合阈值（何时自己做 vs 坚决外包）

- **自己直接做**：
  - 预估 `<= 2` 次工具调用能收工；
  - 涉及本机环境/系统配置/进程启停、高难异步竞态或同一子任务已返工 `2` 轮仍未过；
  - **评估/架构判断类只读任务**（如评估委派方案本身、需要主模型亲自建立心智模型做出架构取舍或方案判断，外包回来仍需自己重读一遍的场景）允许直接读码完成，不强行外包。
- **坚决外包给 Gemini Web**：需要 `>= 3` 次工具调用的任务——大范围读码摸底、跨文件重构、批量补全单元测试或系统性编写文档/注释。

## 2. 两阶段漏斗（0 弹窗侦察 → 精准一次施工 + 服务端验收门）

1. **阶段一（纯只读侦察）**：传 `-Template recon`（或 `--template recon`），要求 Gemini Web 仅用 `workspace_snapshot` / `code_outline` / `code_search` / `batch_read` 摸清路径、行号与边界，严禁写文件，0 弹窗自动返回浓缩简报。
2. **阶段二（精准一次施工）**：传 `-Template build`（或 `test`）并配合 `-Acceptance` 服务端验收命令，要求将改动合并为尽量少的 `safe_patch` 调用，减少 Allow 确认弹窗；若本地验收失败，网关会自动打回 Web 端修错直至通过或耗尽重试次数。

## 3. 单回合写任务书 + 派单（严禁拆轮、严禁轮询）

将编写 UTF-8 任务书与调用派单脚本合并为**同一条 shell 命令**（等待期间上层 Agent `0` Token；**严禁**先单独写文件再另起一回合派单，**严禁**后台轮询状态）：

```powershell
# Windows (PowerShell)：一条命令内先写任务书，再调用绝对路径派单脚本
$taskFile = Join-Path (Get-Location).Path '.gemlatch\task.md'
New-Item -ItemType Directory -Path (Split-Path $taskFile) -Force | Out-Null
[IO.File]::WriteAllText($taskFile, @'
# 任务目标
...
'@, [Text.UTF8Encoding]::new($false))
& "<GEMLATCH_DIR>\examples\dispatch-delegate.ps1" -TaskFile $taskFile -TargetDir (Get-Location).Path -Mode new -Template recon -Mention <YourAppName> -AutoSwitchWorkspace -UiMode task -WebModel "Pro,Thinking"

# 施工 + 验收门 + 交叉审查 + 候选模型回退（-WebModel 按实际可用模型调整，或留空不强制）
& "<GEMLATCH_DIR>\examples\dispatch-delegate.ps1" -TaskFile .gemlatch\build.md -TargetDir (Get-Location).Path -Mode new -Template build -Acceptance "preset:cargo_check","cargo test --locked" -CrossReview -FailOnReviewBlocker -Mention <YourAppName> -AutoSwitchWorkspace -UiMode task -WebModel "Pro,Thinking"

# 批量独立子任务队列（全部完成后只唤醒一次）
& "<GEMLATCH_DIR>\examples\dispatch-delegate.ps1" -BatchFile .gemlatch\batch.json -StopOnError -Mention <YourAppName> -WebModel "Pro,Thinking"
```

```bash
# macOS / Linux (Bash)：一条命令内 heredoc 写任务书 + 派单
mkdir -p .gemlatch
cat <<'EOF' > .gemlatch/task.md
# 任务目标
...
EOF
"<GEMLATCH_DIR>/examples/dispatch-delegate.sh" --task-file .gemlatch/task.md --target-dir "$(pwd)" --mode new --template build --acceptance "preset:cargo_check" --cross-review --fail-on-review-blocker --mention <YourAppName> --auto-switch-workspace --ui-mode task --web-model "Pro,Thinking"
```

- 返工时将 `-Mode` / `--mode` 改为 `continue` 复用当前会话（自动跳过 `@` 唤醒）。
- 跨项目派单：已内置 `-AutoSwitchWorkspace` / `--auto-switch-workspace`（透传 `--workspace` 在无活跃任务时热切网关工作区），或以显式 `--unrestricted-fs` 启动网关；禁止私自绕过安全边界。
- 用 `-Isolate` / `--isolate` 在独立 worktree 中执行任务。用 `-Detach` / `--detach` 后台派单时，通过 `gemlatch wait <task_id>` 等待结果。

## 4. 分层轻量验收与 2 轮熔断

1. **先看紧凑 JSON（`<= 3 KB`）**：优先检查 `status`、`exit_code`、`changed_files`、`acceptance_passed`/`acceptance_summary`、`risk_points` 与 `review`；完整详情已落盘至 `report_path`（`.mcp-trash/reports/<task_id>.json`），仅在排障时按需读取，不要全盘重读所有改动文件。
2. **高风险改动用 `-CrossReview`**：优先让第二只读会话看 `git diff`（`--cross-review --fail-on-review-blocker`），替代主模型直接读大 diff。
3. **2 轮熔断**：同一子任务最多打回返工 `2` 轮；第 2 轮仍不达标时立即熔断，由上层 Agent 直接接管收尾。

## 5. 退出码速查与防烧额度 / Allow 合规红线

| 退出码 | 状态 | 处理方式 |
| :---: | :--- | :--- |
| `0` | `completed` | 进入第 4 节验收 |
| `1` | `local_error` | 参数或本地脚本前置错误 |
| `2` | `failed` | 查看 `summary` / `blockers` / `acceptance_summary`（完整 `acceptance_history` 见 `report_path`），决定返工或熔断 |
| `3` | `needs_input` | 提取 `questions` 向用户澄清，或补充上下文后用脚本 `-Mode continue` / `--mode continue`（原生 CLI `--continue`） |
| `4` | `needs_human` | 提示用户切到 Chrome 处理登录、人机验证或 Allow/Deny 卡片 |
| `5` | `timed_out` | 检查任务拆分粒度或增大脚本 `-TimeoutSec` / `--timeout-sec`（原生 CLI `--timeout-sec`） |
| `6` | `cancelled` | 任务被主动取消（`task cancel` 或 Ctrl+C） |
| `7` | `completed_unreported` | Web 已停止生成但未调 `report_task_done`，检查 `web_reply_excerpt` 或用 `-Mode continue` / `--mode continue`（原生 CLI `--continue`）催交 |
| `10` | `gateway_unreachable` | **立刻停手！严禁主 Agent 自己硬扛大任务**——提醒用户先启动网关（Windows 双击 `start-delegate.bat` 或运行 `start.ps1 -EnableDelegate`） |
| `11` | `workspace_conflict` / `outside_gateway_root` | 检查活跃任务锁（`-Force` / `--force`）或传入 `-AutoSwitchWorkspace` / `--auto-switch-workspace` |
| `12` | `cdp_unavailable` | 检查 Chrome `--remote-debugging-port=9222`（Windows 可运行 `scripts\start-chrome.ps1`）与登录态 |
| `13` | `gate_mismatch` | 检查 Gemini Web 当前 `-UiMode` / `--ui-mode` 或 `-WebModel` / `--web-model` |
| `14` | `review_rejected` | `-CrossReview` / `--cross-review` 发现 `BLOCKER` 或 `CHANGES_REQUESTED`，按 `review` 意见返工 |
| `15` | `rate_limited` | 按 `retry_after_sec` 等待模型冷却后再试 |

> **退出码 `10` 停手防烧额度规则**：当派单返回退出码 `10`（`gateway_unreachable` 或 `delegate_disabled`）时，**严禁主 Agent 退回自己用高额 Token 硬扛大范围读码/改码任务**；必须立即停手并提示用户启动 Mode 2 网关（`start-delegate.bat` 或 `scripts/start.ps1 -EnableDelegate`）。
>
> **Allow 卡片与安全红线**：**严禁自动代点或绕过 Allow/Deny 卡片**、严禁绕过 Google 登录或人机校验、严禁打印 `secret.key` 或完整私密 MCP URL。合规提效方式：`recon`/`review` 纯只读 0 弹窗、施工合并为 1–2 次多文件 `safe_patch`、用 `-Acceptance` 服务端验收门替代对话内反复执行命令、若 Gemini Web 官方界面提供“本对话始终允许”类原生选项可由用户按需勾选。