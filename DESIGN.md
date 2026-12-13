# 单二进制融合网关设计文档（Rust GemLatch v2）

## 1. 目标与架构演进

本方案面向 Windows（兼顾 Linux / macOS）本机环境，将原双进程代理（`server.py` + `gemlatch.exe`）与外围 PowerShell/Python 胶水脚本全部收拢为单一 Rust 二进制 `bin\gemlatch.exe`，实现零运行时 Python 依赖、零焦点抢占、防串台会话池、长任务分级自愈与多客户端标准 MCP 接入。

```mermaid
flowchart LR
    AG["Antigravity / Codex / Claude / Cursor"] -->|"1. gemlatch mcp-stdio (dispatch / followup / wait / status)"| GL["bin/gemlatch.exe (127.0.0.1:18020)"]
    GL -->|"2. 无焦点 DOM 注入 + conv_pool.json 四重护栏 + 14s~24s 连续 2 次空闲回退/停顿续跑"| GW_WEB["Gemini 网页端 (Neon High + @Agy)"]
    GW_WEB -->|"3. HTTPS Streamable HTTP + Bearer"| TF["Tailscale Funnel (443)"]
    TF -->|"4. 127.0.0.1:18020"| GL
    GL -->|"5. 内置 OAuth 2.0 / SSE 15s 心跳 / 沙箱工具 / start_verify_job"| WS["工作区 / Git Worktree"]
```

## 2. 核心模块能力

1. **内置 OAuth 2.0 + 15s SSE 保活 + 异步作业**（[oauth.rs](upstream/gemlatch-main/src/main/oauth.rs)、[async_jobs.rs](upstream/gemlatch-main/src/async_jobs.rs)）：
   - 单端口同时提供 `/mcp`（Bearer OAuth 2.0）、`/oauth/*`、`/.well-known/*`、`/healthz`（公网隧道入口）与 `local_only` 控制面 `/health`、`/local/*`。
   - `rmcp` Streamable HTTP 原生开启 15s SSE keepalive；`start_verify_job` / `wait_job_step` / `cancel_verify_job` 复用 `allowlist.toml` 预设与 Windows Job Object 进程树监管。
2. **无焦点 CDP 注入与四重防串台护栏**（[pool.rs](upstream/gemlatch-main/src/delegate/pool.rs)、[gemini_dom.rs](upstream/gemlatch-main/src/gemini_dom.rs)）：
   - 移除 `Page.bringToFront` / `activate_tab`（仅 `Login`/`Captcha` 人工干预时唤醒），Chrome 启用后台防节流参数，采用 DOM `focus` + `execCommand` 静默注入并支持 `--thinking high`。
   - `conv_pool.json` 维护 PID 绑定租约，按原始仓库根目录（`pool_workspace_root`）归并并校验 `stop_button`、`ui_mode` 与规范化 `workspace_root`，复用槽位附加独立任务隔离声明；`@mention` 下拉选中失败时清空输入框重试或显式报错，绝不退化为纯文本 `@Agy` 发送。
3. **长任务分级自愈**（[watchdog.rs](upstream/gemlatch-main/src/delegate/watchdog.rs)）：
   - `--auto-approve-safe-tools` 在 `allow_shell_exec = false` 沙箱前提下自动放行安全 Allow 确认卡（含 `model-response` 内嵌 `remy-confirmation-card-v2` 卡片）。
   - 统一普通与托管隔离模式（`--isolate` / `--detach`）的故障切换状态机：持有同一隔离租约时，14s~24s 连续 2 次空闲判定静默发送回退或触发 `RateLimited` 自动切换候选模型（`Neon -> Hydrogen`）；复用槽位 0 MCP 调用失败自动驱逐旧槽位并换新标签 `@mention` 重派 1 次；中途停顿最多自动续跑 2 次；连续 3 次续跑失败自动换新会话重派 1 次；兜底保存完整网页回复到 `.mcp-trash/reports/<task_id>.md`。
4. **多宿主标准 MCP 与全链路体检**（[mcp_stdio.rs](upstream/gemlatch-main/src/main/mcp_stdio.rs)、[setup_agent.rs](upstream/gemlatch-main/src/setup_agent.rs)、[doctor.rs](upstream/gemlatch-main/src/delegate/doctor.rs)）：
   - `gemlatch setup-agent --agent all` 一键接入 Antigravity / Codex / Claude / Cursor（含 `.bak` 备份）。
   - `gemlatch doctor --port 18020 --public-host <host> --fix` 串联检测网关、OAuth、Tailscale Funnel、CDP、Git 代理一致性与 `conv_pool`。
