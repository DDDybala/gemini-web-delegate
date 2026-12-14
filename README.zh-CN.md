**简体中文** | [English](README.md)

# GemLatch

[![CI](https://github.com/DicSeek/gemlatch/actions/workflows/ci.yml/badge.svg)](https://github.com/DicSeek/gemlatch/actions/workflows/ci.yml)
[![Latest Release](https://img.shields.io/github/v/release/DicSeek/gemlatch?sort=semver)](https://github.com/DicSeek/gemlatch/releases/latest)
[![License: GPL v3](https://img.shields.io/badge/License-GPLv3-blue.svg)](LICENSE)

让 Claude Code、Cursor 或 Antigravity（反重力）把重活派给 Gemini 网页端，自己等待期 `0` Token 等结果——或通过官方 MCP Developer Mode 直接把 Gemini 网页端变成你的本地 Coding Agent。

<p align="center">
  <img src="docs/images/demo-2-subagent-split.gif" alt="GemLatch 子代理闭环委派演示" width="820">
</p>
<p align="center">
  <img src="docs/images/quota-comparison-zh.png" alt="GemLatch 主代理额度对比与双模式架构" width="820">
</p>

## Antigravity-网页 Gemini 新手一键安装（无需安装 Rust）

想在新 PC 上 3 分钟复刻 **Antigravity ↔ 网页端 Gemini（`@agy` / `@Gemini`）** 零预读省额调度？完整中文手册见 **[docs/quickstart-agy.md](docs/quickstart-agy.md)**。

1. **运行一键引导安装**（自动检测环境、拉取预编译二进制并校验 SHA256、安装插件、写入 MCP 与规则、初始化 Tailscale Funnel + OAuth 并执行自检）：
   - **Windows**：直接双击仓库根目录 **`install.cmd`**，或在 PowerShell 运行：
     ```powershell
     .\scripts\install.ps1
     ```
   - **macOS / Linux**：
     ```bash
     ./scripts/install.sh
     ```
2. **绑定 Gemini 网页端**：打开 [gemini.google.com](https://gemini.google.com)（账号语言设为 **English (United States)**）→ **Preferences** → `</> Developer Mode` → **Add Custom MCP App**，粘贴安装脚本输出的 `MCP Endpoint URL`（`https://<host>/mcp`）与自动复制到剪贴板的 `Owner Code` 完成授权。
3. **开始使用**：在弹出的调试版 Chrome 中登录 Google 账号，随后在 Antigravity 中**新开一个对话**，输入 `@agy` 或 `@Gemini` 即可。

> 可选参数：`-Agent all`（同时配置 Antigravity / Claude / Cursor / Codex）、`-UiMode chat`（自定义 `mcp-stdio` 的 `--ui-mode`，默认 `task`）、`-FromSource`（本地源码编译）、`-SkipFunnel`（稍后再配 Tailscale Funnel）、`-InstallDaemon`（注册开机自启）、`-NonInteractive`（静默无交互）；Linux/macOS 对应 `--agent` / `--ui-mode` / `--from-source` / `--skip-funnel` / `--install-daemon` / `--non-interactive`。

### 仓库结构

```text
├── install.cmd                 # Windows 双击一键安装入口（自动绕过 PowerShell 执行策略）
├── src/                        # GemLatch 网关、CDP 调度、OAuth 与 MCP stdio 桥源码
├── config/                     # allowlist.toml 模板与 Antigravity 全局委派规则 delegation-rule.md
├── plugin/gemini-web-delegate/ # Antigravity 插件本体（plugin.json、rules/AGENTS.md 等）
├── scripts/                    # install.ps1 / install.sh / init-oauth-funnel.ps1 / init-oauth-funnel.sh
├── docs/                       # quickstart-agy.md、setup.md、delegate-guide.md、reference.md
├── LICENSE / NOTICE            # GNU GPLv3 开源协议与归属声明
```

## 适用前提

GemLatch 依赖 Google 官方的 Custom MCP Apps / Gemini Apps Developer Mode（[gemini.google.com/devmode](https://gemini.google.com/devmode)）。**最主要的条件是使用 English 界面**：先将 Google 账号语言设为 **English (United States)**，重新加载 Gemini 网页端，再查找 Developer Mode 入口。

同时检查账号设置：

1. **使用个人 Google 账号**（暂不支持 Google Workspace 企业 / 教育账号）。
2. **开启 Gemini Apps Activity / History**（历史记录）。

此外，Google 仅接受**公网 HTTPS 的 Streamable HTTP 端点**（MCP `2025-03-26`–`2025-11-25`），不支持 `localhost` 直连或旧版 SSE，需配合 HTTPS 隧道（推荐 `ngrok`，亦支持 `cloudflared`）。可选 `delegate` 模式还要求 Chrome 以 `--remote-debugging-port=9222` 配合独立 `--user-data-dir` 启动（Chrome 136 起强制要求）。

（可用性参考：美国 US 地区、年满 18 岁等因素可能影响入口开放；请以实际账号是否显示 Developer Mode 入口为准，仅切换语言不保证获得访问权限。）

## 安装

前往 [GitHub Releases](https://github.com/DicSeek/gemlatch/releases/latest) 下载对应平台压缩包，解压后直接运行：

```bash
# Linux / macOS — 首次运行自动生成 ./secret.key（0600 权限）；Windows 解压后可直接双击 start.bat
./gemlatch --root /path/to/your/project --allowlist ./allowlist.toml --key-file ./secret.key
```

Windows 一键 PowerShell 脚本（`start.ps1` / `stop.ps1` / `rotate-key.ps1`）、源码编译（`Rust 1.96+`）及隧道配置详见 [docs/setup.md](docs/setup.md)。

## 快速开始

1. **通过 HTTPS 暴露本地网关**：启动 `gemlatch`（默认端口 `3006`）并运行 `ngrok http 127.0.0.1:3006`（或 `cloudflared tunnel --url http://127.0.0.1:3006`），将域名与首次启动自动生成的 43 位密钥（手动运行位于 `./secret.key`，Windows `start.bat` / `scripts/start.ps1` 位于 `.runtime/secret.key`）拼为 `https://<你的域名>/mcp/<key>`。
2. **打开 Gemini 网页端 Developer Mode**：将 Google 账号语言设为 English (US)，打开 [gemini.google.com](https://gemini.google.com)，在左侧边栏 **Preferences** 下进入 `</> Developer Mode`。
3. **添加 Custom MCP App**：填入完整 `https://.../mcp/<key>`、协议选 `Streamable HTTP` 并保存——默认应识别到 **8 个工具**（加 `--enable-shell-exec` 为 `9` 个，加 `--enable-delegate` 为 `10` 个，再加 `--enable-read-image` 最高 `12` 个）。
4. **跑通首个本地 Coding Agent 任务**：新开对话输入一次 `@<你的应用名>` 激活（同一会话后续无需重复 `@`），让 Gemini 调用 `workspace_snapshot` 或 `code_outline` 分析代码；写操作会自动弹原生 **Allow / Deny** 确认卡片。
5. **跑通首个子代理任务（可选）**：加 `--enable-delegate` 启动网关，以 `--remote-debugging-port=9222 --user-data-dir=<独立目录>` 启动已登录 Gemini 的 Chrome，运行 `gemlatch delegate --task-file task.md --mention <应用名> --new-chat --format json`。
6. **接入主 Agent 自动外包**：运行 `gemlatch install-rule --agent antigravity --mention <应用名>`（同样支持 `claude` / `cursor`，自动写入对应规则位置并填入绝对路径与 App 名），随后在主 Agent 中**新开一个对话**即可自动生效。Windows 可直接双击 `start-delegate.bat` 同时启动模式二网关并自动拉起调试版 Chrome（首次从 8 工具切到 10 工具需在 Developer Mode 刷新保存一次）。

> [!IMPORTANT]
> - **在 Gemini 网页端必须 `@<你的应用名>` 才会调用 MCP 工具**：每次在 Gemini 网页端**新开对话**时，首条消息务必输入 `@<你的应用名>`（你在 Developer Mode 里填的 Custom MCP App 名称）激活工具，否则 Gemini 不会调用本地工具；同一对话内后续追问无需重复 `@`。子代理模式（`delegate` / `install-rule`）请在 `--mention <应用名>` 中填同一个名字（不带 `@`）。
> - **主 Agent 自动调用的前提**：完成第 6 步 `gemlatch install-rule` 后，务必在 Antigravity / Claude Code / Cursor 中**新开一个对话**，全局规则才会加载并开始自动派单。

> **排障提示**：模式一（本地 Coding Agent）请运行 `gemlatch doctor --skip-cdp` 检查本地网关（Windows 检查公网 HTTPS 隧道连通可运行 `.\scripts\verify-public.ps1 -FullSmoke`）；模式二（`--enable-delegate`）全链路排查请直接运行 `gemlatch doctor`。

## 两种模式

### 本地 Coding Agent（默认安全模式）

通过官方 Streamable HTTP MCP 与 Gemini 网页端讨论本地仓库，零浏览器自动化。默认模式在 `--root` 下开放 **8 个沙箱工具**，包括用 `safe_patch`（`create: true`）新建文件、用 `scoped_exec` 执行白名单命令，以及用 `rollback_last` 从原子快照恢复。运行 `gemlatch workspace set <dir>` 无需重启即可切换项目。详见 [docs/reference.md](docs/reference.md)。

- **保留协议结构的密钥脱敏**在 v0.6.0 中默认开启，由 `[redaction]` 在 `allowlist.toml` 中配置。读取工具默认拒绝打开 `.env*`、`id_rsa*`、`*.pem`、`*.key` 等敏感文件。`safe_patch` 拒绝引入 `[REDACTED` 占位符的写入。
- **写入围栏**通过 `safe_patch` 应用 `allowed_write_globs` 和 `forbidden_paths`。需要**乐观并发控制**时，将 `batch_read` 的 `sha256:<16hex>` 文件头中的 16 位十六进制值传给 `expected_sha256`，可在整批写入前拒绝基于旧版本的修改。
- **外部只读根目录**通过 `--read-root <alias=DIR>` 配置，现支持 `workspace_snapshot`、`code_outline`、`code_search` 和 `batch_read`。支持渲染 MCP `ImageContent` 的客户端也可用 `--enable-read-image` 启用 `read_image` 读取这些目录。
- **声明行范围**由 `code_outline` 输出，使用零 C 依赖的纯 Rust 解析器，为 Rust 和 TS/TSX 声明提供从 1 开始计数的 `Lstart-Lend` 行范围。`git_diff` 添加带预算的 **`[SYMBOL SUMMARY]`**，标记公开 API 变更。
- **确定性预检**通过 `workspace_snapshot(include_preflight=true)` 启用，无需调用 shell 即可检查 Git 状态、项目清单和锁文件，以及 CI 工作流触发条件。

### 子代理模式（`--enable-delegate`）

此模式额外提供 `get_pending_task`、`report_task_done` 和本机回环 Chrome CDP，让 Claude Code、Cursor 或 Antigravity 单命令派单。`gemlatch delegate --attach <FILE>` 可将本机图片、PDF 或文档直接发送到 Gemini 网页端。工具调用走官方 MCP，主代理等待期消耗 `0` Token，完工收到最多 3 KiB 的 JSON 报告。凭证由已登录的浏览器处理。遇到登录拦截、CAPTCHA 或 Allow/Deny 审批超时会返回 `needs_human`（退出码 `4`）。运行 `gemlatch doctor` 可检查网关、委派模式、Chrome CDP 与 Gemini 网页端就绪情况。详见 [docs/delegate-guide.md](docs/delegate-guide.md)。

- v0.6.0 的**工作树隔离**通过 `--isolate` 从 `HEAD` 或 `--base-ref` 在仓库外创建干净的 `git worktree`。用 `--export-patch-only` 导出补丁，或用 `--share-cargo-target` 复用原有的 Cargo 构建目录。任务提交改动后，报告包含 `isolation_branch`、`commit_sha` 和 `git cherry-pick` 命令。失败任务的补丁保存在 `.runtime/<port>/reports/`。
- **后台执行**通过 `--detach` 启用，返回任务 ID 和后台 worker PID。`gemlatch wait <task_id>` 通过回环接口读取报告，主代理等待期消耗 `0` Token。崩溃后，网关会回收孤立租约。
- **任务级写入围栏**通过 `--allow-write` 与 `--forbid-write` 在网关写入围栏的基础上进一步限制 `safe_patch`。
- **全局模型冷却**状态跨工作区持久化。派单遇到限流会返回 `rate_limited`（退出码 `15`）和 `retry_after_sec`。

## 文档索引

| 文档 | 说明 |
|---|---|
| [docs/quickstart-agy.md](docs/quickstart-agy.md) | Antigravity-网页 Gemini 一键复刻手册（安装脚本、OAuth/Tailscale Funnel、Chrome CDP、`@agy`/`@Gemini`、退出码处置与 `daemon install`） |
| [docs/setup.md](docs/setup.md) | 预编译包、源码构建、Windows 脚本、ngrok/cloudflared 隧道、Gemini 绑定步骤、测试与排障 |
| [docs/reference.md](docs/reference.md) | 双模式架构、8 个默认与 4 个选配工具、`allowlist.toml` 与 `extra_read_roots`、密钥脱敏、写入围栏、比较并交换（CAS）、符号摘要与预检 |
| [docs/delegate-guide.md](docs/delegate-guide.md) | Chrome 136 CDP 配置、`--ui-mode` 与 `--web-model` 门禁、验收、交叉审查、批量队列、`--isolate`、`--detach` 与 `wait`、退出码（含 `15`）和 `selectors.toml` |
| [docs/internal/cdp-findings.md](docs/internal/cdp-findings.md) | 内部开发参考：Chrome CDP 协议契约与 Gemini Web DOM 选择器基线 |
| [examples/README.md](examples/README.md) | 多语言 `allowlist` 变体、宿主 Agent 委派规则与派单脚本模板说明 |
| [CHANGELOG.md](CHANGELOG.md) | 版本发布历史与逐版变更记录 |

## 配套项目

| 项目 | 用途 |
|---|---|
| GemLatch | 面向本地编程和 Gemini Web 多模态委派的单二进制 MCP 网关。 |
| OrchRuntime | 基于 SQLite 的 DAG 调度，支持 Codex 与 GemLatch 并行任务。 [DicSeek/orch-runtime](https://github.com/DicSeek/orch-runtime) |
| tracejit | 确定性仓库预检、加密轨迹和发布合规门禁。 [DicSeek/tracejit](https://github.com/DicSeek/tracejit) |
| mergetx | Rust 声明级三路合并、Cargo 校验和 Git 引用原子推进。 [DicSeek/mergetx](https://github.com/DicSeek/mergetx) |

## 开源协议

本项目基于 [GNU GPLv3](LICENSE)（`GPL-3.0-only`）开源。


### v0.6.6 恢复与资源限制

隔离任务在清理前保存并验证包含二进制内容的本地私有恢复补丁，使用单个交付提交包含任务范围内的完整改动。无法完成保全时返回 `artifact_status`、`retained_worktree` 和 `preservation_error`，并保留工作树。`/health` 与 `gemlatch doctor` 可查询未完成回滚和托管任务恢复诊断。未完成回滚会阻止其他写入；使用记录的快照 ID 重试 `rollback_last`，先补偿到操作前状态，再显式重试完整回滚。

同一规范工作区由一个网关实例持有，跨端口同样约束。输入、队列和持久化记录受预算限制，超限时保留已有有效状态。期限、私有产物保留和恢复操作见[参考文档](docs/reference.md#v066-recovery-and-resource-policy)与[委派指南](docs/delegate-guide.md)。
