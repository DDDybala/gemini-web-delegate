# Antigravity + 网页 Gemini（`@agy` / `@Gemini`）一键复刻手册

本手册用于从零复刻 **Antigravity ↔ GemLatch ↔ 网页端 Gemini** 的双端省额调度链路：主代理在检测到 `@agy` / `@Gemini` 等触发词时零预读直派 `agy_run`，等待期间消耗 `0` Token，由本地 GemLatch 网关与 Chrome CDP 驱动网页端 Gemini 完成读码、多文件 `safe_patch` 原子改码与服务端验收。

## 1. 仓库目录说明

```text
.
├── install.cmd                   # Windows 双击一键安装入口（绕过 PowerShell 执行策略并暂停显示结果）
├── src/                          # GemLatch Rust 网关、CDP 调度、OAuth 与 MCP stdio 桥源码
├── config/
│   ├── allowlist.toml            # 默认命令白名单与脱敏/安全策略模板
│   └── delegation-rule.md        # 同步到 Antigravity 的全局委派规则
├── plugin/
│   └── gemini-web-delegate/      # Antigravity 插件本体（plugin.json、rules/AGENTS.md 等）
├── scripts/
│   ├── install.ps1               # Windows 一键引导安装（免 Rust 自动下载预编译包 + 插件 + MCP + Funnel/OAuth + 自检）
│   ├── install.sh                # macOS / Linux 一键引导安装（与 install.ps1 全功能对齐）
│   ├── init-oauth-funnel.ps1     # Windows Tailscale Funnel + OAuth 初始化并复制 owner_code
│   └── init-oauth-funnel.sh      # macOS / Linux Tailscale Funnel + OAuth 初始化并复制 owner_code
├── docs/
│   ├── quickstart-agy.md         # 本文档：Antigravity-网页 Gemini 复刻手册
│   ├── setup.md                  # 通用安装、ngrok/cloudflared 隧道与手动配置
│   ├── delegate-guide.md         # 子代理高级用法（隔离分支、后台队列、模型冷却等）
│   └── reference.md              # MCP 工具契约、allowlist 与写入围栏参考
├── LICENSE                       # GNU GPLv3 协议
└── NOTICE                        # 第三方声明与归属说明
```

## 2. 前置条件

1. **Google Chrome 136+**：用于本地回环 CDP（默认端口 `9222`）及独立用户配置目录。
2. **个人 Google 账号与 Gemini Developer Mode**：
   - 将 Google 账号语言设为 **English (United States)** 并重新加载 [gemini.google.com](https://gemini.google.com)。
   - 开启 **Gemini Apps Activity / History**。
   - 确认左侧边栏 **Preferences** 下可见 `</> Developer Mode` 入口。
3. **公网 HTTPS 隧道（推荐 Tailscale Funnel）**：
   - 安装并登录 [Tailscale](https://tailscale.com/download)（Windows 可执行 `winget install Tailscale.Tailscale`），并在 Tailscale 管理后台为当前 tailnet 开启 Funnel 权限。
4. **宿主 Agent**：已安装 Antigravity（同样兼容 Codex、Claude Code、Cursor）。
5. **Rust 工具链（可选）**：仅在指定 `-FromSource` / `--from-source` 或离线环境需要本地编译时才需要 `Rust 1.96+`；默认安装脚本会自动从 GitHub Releases 下载并校验预编译二进制。

## 3. 新手一键引导安装（推荐）

### Windows（双击或 PowerShell 5.1+）

- **最简单方式**：直接在资源管理器中**双击仓库根目录的 `install.cmd`**（自动绕过 PowerShell 执行策略，结束后停留窗口方便复制 URL 与 Owner Code）。
- **命令行方式**（在仓库根目录执行）：

```powershell
.\scripts\install.ps1
```

常用可选参数（均为真实 CLI 对应默认值）：

| 参数 | 默认值 | 说明 |
|---|---|---|
| `-Agent` | `antigravity` | 目标宿主 Agent：`antigravity` / `claude` / `cursor` / `codex` / `all` |
| `-Port` | `18020` | 本地 GemLatch 网关端口 |
| `-CdpPort` | `9222` | Chrome CDP 调试端口 |
| `-Mention` | `agy` | Gemini Developer Mode 中的 Custom MCP App 名称（不带 `@`） |
| `-UiMode` | 留空（`mcp-stdio` 默认 `task`） | 可选，写入 MCP 启动参数的 `--ui-mode`（如 `chat`、`task` 或 `none`） |
| `-WebModel` | `Neon,Hydrogen` | 候选 Gemini 网页端模型列表 |
| `-Thinking` | `high` | 思考模式档位 |
| `-FromSource` | 关闭 | 强制使用本地 `cargo build --release` 从源码编译 |
| `-SkipBuild` | 关闭 | 跳过下载与编译（复用已有 `bin\gemlatch.exe`） |
| `-SkipFunnel` | 关闭 | 跳过 Tailscale Funnel 与 OAuth 初始化（改用 ngrok/cloudflared 或稍后配置） |
| `-InstallDaemon` | 关闭 | 直接注册开机自启后台守护（跳过交互询问） |
| `-NonInteractive` | 关闭 | 静默模式，不弹出交互式确认 |
| `-Force` | 关闭 | 强制重新下载/编译并覆盖已有 `allowlist.toml` |

脚本将自动完成 6 个步骤：
1. **环境预检**：检测 Chrome、Tailscale 与可选 Cargo 状态，缺失时给出精确安装提示。
2. **零 Rust 获取二进制**：优先复用已有 `bin\gemlatch.exe`，否则自动从 GitHub Releases 下载 Windows 预编译包并校验 `SHA256SUMS.txt`；仅当下载不可用或指定 `-FromSource` 时回退到 `cargo build --release`。
3. **安装插件**：复制 `plugin\gemini-web-delegate` 到 `%USERPROFILE%\.gemini\config\plugins\gemini-web-delegate`。
4. **写入配置与规则**：初始化 `%USERPROFILE%\.config\gemini-long-tx-proxy\allowlist.toml` 并执行 `gemlatch setup-agent --agent ... --sync-rules`。
5. **自动串联 Funnel + OAuth**：若已安装 Tailscale（且未传 `-SkipFunnel`），自动执行 `scripts\init-oauth-funnel.ps1` 输出 `MCP Endpoint URL` 并复制 `Owner Code` 到剪贴板。
6. **拉起服务与自检**：按需注册开机自启，自动运行 `ensure-ready` 与 `doctor`。

### macOS / Linux（bash）

```bash
chmod +x ./scripts/install.sh ./scripts/init-oauth-funnel.sh
./scripts/install.sh
```

支持 `--agent`、`--port`、`--cdp-port`、`--mention`、`--ui-mode`、`--web-model`、`--thinking`、`--from-source`、`--skip-build`、`--skip-funnel`、`--install-daemon`、`--non-interactive`、`--force`。插件安装到 `~/.gemini/config/plugins/gemini-web-delegate`，配置目录位于 `~/.config/gemini-long-tx-proxy/`，二进制位于 `bin/gemlatch`（Apple Silicon macOS 与 x86_64 Linux 自动下载预编译包）。macOS 桌面版 `Tailscale.app` 即使未把 `tailscale` 加入 `$PATH`，脚本与 `gemlatch` 均会自动回退探测 `/Applications/Tailscale.app/Contents/MacOS/Tailscale`。

## 4. 单独初始化公网 HTTPS（Tailscale Funnel）与 OAuth

若在安装时跳过了 Funnel，或重装 Tailscale 后需要重新输出凭据，可单独运行：

### Windows

```powershell
.\scripts\init-oauth-funnel.ps1 -Port 18020 -Mention agy
```

### macOS / Linux

```bash
./scripts/init-oauth-funnel.sh --port 18020 --mention agy
```

两个脚本均会自动检查并开启 `tailscale funnel --bg 18020`，提取 `*.ts.net` 公网域名，以 `--oauth-dir` 一次性拉起网关生成 `master_bearer`、`owner_code`、`cookie_secret` 与 `store.json`，复制 `Owner Code` 到剪贴板并在终端输出：
- **MCP Endpoint URL**：`https://<你的域名>.ts.net/mcp`
- **Owner Code**：首次 OAuth 授权时输入的凭据

### 在 Gemini 网页端注册 Custom MCP App

1. 先确保网关已就绪（否则 OAuth 发现与授权页无法访问）：
   ```powershell
   .\bin\gemlatch.exe ensure-ready --port 18020 --cdp-port 9222 --format text
   ```
2. 打开 [gemini.google.com](https://gemini.google.com) → 左侧边栏 **Preferences** → `</> Developer Mode` → **Add Custom MCP App**。
3. 填写：
   - **Name**：`agy`（与 `--mention` 保持一致）
   - **URL**：`https://<your-host>.ts.net/mcp`
   - **Protocol**：`Streamable HTTP`
4. 保存并进入 OAuth 授权页（`https://<your-host>.ts.net/oauth/authorize`），粘贴 `owner_code` 完成授权。授权成功后应可见 `get_pending_task`、`safe_patch`、`report_task_done` 等工具。

## 5. Chrome CDP 登录与 `ensure-ready` / `doctor` 自检

1. **拉起网关与独立调试 Chrome**：
   ```powershell
   .\bin\gemlatch.exe ensure-ready --port 18020 --cdp-port 9222 --format text
   ```
   `ensure-ready` 会自动拉起本地网关、以独立用户目录（Windows 为 `%LOCALAPPDATA%\gemlatch-chrome-profile`，macOS/Linux 为 `~/.gemlatch-chrome-profile`）启动 Chrome CDP、打开 `https://gemini.google.com/app` 标签页，并检查 Tailscale Funnel 与 Git 代理。
2. **完成首次 Google 登录**：在自动弹出的 Chrome 窗口中登录已开通 Developer Mode 的 Google 账号（后续会复用该独立 Profile 的登录态）。
3. **全链路健康检查**：
   ```powershell
   .\bin\gemlatch.exe doctor --port 18020 --cdp-port 9222
   ```
   如需自动修复可自愈项（如 Git 代理配置），可加 `--fix`：
   ```powershell
   .\bin\gemlatch.exe doctor --port 18020 --cdp-port 9222 --fix
   ```
   > 注意：`doctor` 默认端口为 `3006`，使用本方案默认端口 `18020` 时请务必显式传入 `--port 18020`。

## 6. `@agy` / `@Gemini` 日常使用

完成安装后，在 Antigravity 中**新开一个对话**以加载最新的 MCP 与委派规则。

- **触发关键词（不区分大小写）**：消息中包含 `@agy`、`@Agy`、`@Gemini`、`@gemini` 或 `@[plugin:gemini-web-delegate]` 时，主代理会无条件直接调用 `gemlatch` MCP 的 `agy_run`，不预读本地源码，也不按任务类型截留。
- **使用示例**：
  - `@agy 阅读 src/delegate 并为新字段补齐单元测试`
  - `@Gemini 排查当前仓库编译报错并修复，跑通 cargo check --tests`
- **零复读验收**：当 `agy_run` 返回 `ok: true` 且 `verified: true` 时，说明服务端验收命令已通过，主代理直接采纳结果并汇报。

## 7. 退出码 `4` / `15` 处置

| 退出码 | 状态 | 常见原因 | 处置方式 |
|---|---|---|---|
| `4` | `needs_human` | Google 登录态过期、触发 CAPTCHA 人机验证，或网页端弹出 **Allow / Deny** 写操作审批卡片超时 | 切到 `gemlatch-chrome-profile` 对应的 Chrome 窗口完成登录/验证码或点击 **Allow**，随后重新派单或继续当前任务 |
| `15` | `rate_limited` | `--web-model` 配置的全部候选模型均进入冷却期 | 查看返回的 `retry_after_sec` 等待冷却结束，或在 `setup-agent` 中调整 `--web-model` 候选列表 |
| `failed to send trigger prompt` (`SendFailed`) | 发送失败 | 部分账号或网页端前端在 `task` 模式下阻止带 `@Agy` 的消息提交，或同一标签页切换模式后 `@` 弹层未弹出 | 在 `mcp_config.json` 为 `gemlatch mcp-stdio` 传入 `--ui-mode chat`（或设置 `GEMLATCH_UI_MODE=chat`），关闭旧标签页并重启 Antigravity 使新参数生效 |

## 8. 后台常驻（`daemon install`）

若希望开机/登录后自动拉起网关并保持 CDP 就绪，可注册系统守护任务：

```powershell
# 注册开机自启（Windows 计划任务 / macOS LaunchAgent / Linux systemd user）
.\bin\gemlatch.exe daemon install --port 18020 --cdp-port 9222

# 如需卸载
.\bin\gemlatch.exe daemon uninstall --port 18020 --cdp-port 9222
```

## 9. 多设备共存（台式机 + 笔记本）防冲突要点

同一 Google 账号的 Gemini Developer Mode 可以同时注册多台设备（如台式机 + 笔记本）的 Custom MCP App，满足以下要点即可互不干扰：

1. **必须使用不同的 App 名称（`--mention`）**：例如台式机用 `agy-pc`、笔记本用 `agy-laptop`（在安装脚本传入 `-Mention agy-pc` / `--mention agy-laptop`）。不要两台机器都叫同一个名字，否则 Gemini 网页端 `@` 菜单与工具路由会发生混淆。
2. **网络与认证天然隔离**：每台设备的 Tailscale Funnel 域名（`*.ts.net`）、本地 OAuth 凭据（`~/.config/gemini-long-tx-proxy/`）、回环网关端口（`127.0.0.1:18020`）、Chrome CDP（`127.0.0.1:9222`）及本地会话池（按 `workspace_root` + `mentioned_app` 隔离）均相互独立，无需改本地端口。
3. **前缀安全匹配**：内置的 `@mention` 选择逻辑已优先精确匹配应用名，即使一台叫 `agy`、另一台叫 `agy-laptop` 也不会误点到前缀重叠的设备。
4. **避免跨设备共用同一会话与注意账号配额**：不要手动在笔记本上对台式机创建的对话执行 `--continue`；两台机器共享同一 Google 账号的网页端模型额度，若同时高并发派单可能触发限流（退出码 `15`）。
