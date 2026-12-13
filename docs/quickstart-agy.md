# Antigravity + 网页 Gemini（`@agy` / `@Gemini`）一键复刻手册

本手册用于从零复刻 **Antigravity ↔ GemLatch ↔ 网页端 Gemini** 的双端省额调度链路：主代理在检测到 `@agy` / `@Gemini` 等触发词时零预读直派 `agy_run`，等待期间消耗 `0` Token，由本地 GemLatch 网关与 Chrome CDP 驱动网页端 Gemini 完成读码、多文件 `safe_patch` 原子改码与服务端验收。

## 1. 仓库目录说明

```text
.
├── src/                          # GemLatch Rust 网关、CDP 调度、OAuth 与 MCP stdio 桥源码
├── config/
│   ├── allowlist.toml            # 默认命令白名单与脱敏/安全策略模板
│   └── delegation-rule.md        # 同步到 Antigravity 的全局委派规则
├── plugin/
│   └── gemini-web-delegate/      # Antigravity 插件本体（plugin.json、rules/AGENTS.md 等）
├── scripts/
│   ├── install.ps1               # Windows（PowerShell 5.1+）一键编译、装插件、写 MCP 与规则
│   ├── install.sh                # macOS / Linux 一键安装脚本
│   └── init-oauth-funnel.ps1     # Windows Tailscale Funnel + OAuth 初始化并输出 owner_code
├── docs/
│   ├── quickstart-agy.md         # 本文档：Antigravity-网页 Gemini 复刻手册
│   ├── setup.md                  # 通用安装、ngrok/cloudflared 隧道与手动配置
│   ├── delegate-guide.md         # 子代理高级用法（隔离分支、后台队列、模型冷却等）
│   └── reference.md              # MCP 工具契约、allowlist 与写入围栏参考
├── LICENSE                       # GNU GPLv3 协议
└── NOTICE                        # 第三方声明与归属说明
```

## 2. 前置条件

1. **Rust 工具链**：`Rust 1.96+`（`cargo --version` 可用；若已有预编译二进制放于 `bin/`，安装脚本可加 `-SkipBuild` / `--skip-build` 跳过编译）。
2. **Google Chrome 136+**：用于本地回环 CDP（默认端口 `9222`）及独立用户配置目录。
3. **个人 Google 账号与 Gemini Developer Mode**：
   - 将 Google 账号语言设为 **English (United States)** 并重新加载 [gemini.google.com](https://gemini.google.com)。
   - 开启 **Gemini Apps Activity / History**。
   - 确认左侧边栏 **Preferences** 下可见 `</> Developer Mode` 入口。
4. **公网 HTTPS 隧道（推荐 Tailscale Funnel）**：
   - 安装并登录 [Tailscale](https://tailscale.com/download)，并在 Tailscale 管理后台为当前 tailnet 开启 Funnel 权限。
5. **宿主 Agent**：已安装 Antigravity（同样兼容 Codex、Claude Code、Cursor）。

## 3. 一键安装

### Windows（PowerShell 5.1+）

在仓库根目录执行：

```powershell
.\scripts\install.ps1
```

常用可选参数（均为真实 CLI 对应默认值）：

| 参数 | 默认值 | 说明 |
|---|---|---|
| `-Port` | `18020` | 本地 GemLatch 网关端口 |
| `-CdpPort` | `9222` | Chrome CDP 调试端口 |
| `-Mention` | `agy` | Gemini Developer Mode 中的 Custom MCP App 名称（不带 `@`） |
| `-WebModel` | `Neon,Hydrogen` | 候选 Gemini 网页端模型列表 |
| `-Thinking` | `high` | 思考模式档位 |
| `-SkipBuild` | 关闭 | 跳过 `cargo build --release`（复用已有 `bin\gemlatch.exe`） |
| `-Force` | 关闭 | 强制重新编译并覆盖已有 `allowlist.toml` |

脚本将自动完成：
1. 按需执行 `cargo build --release` 并拷贝 `target\release\gemlatch.exe` 到 `bin\gemlatch.exe`。
2. 复制 `plugin\gemini-web-delegate` 到 `%USERPROFILE%\.gemini\config\plugins\gemini-web-delegate`。
3. 若 `%USERPROFILE%\.config\gemini-long-tx-proxy\allowlist.toml` 不存在（或指定 `-Force`），复制 `config\allowlist.toml`。
4. 执行 `bin\gemlatch.exe setup-agent --agent antigravity --port ... --sync-rules`，写入 MCP 配置并同步全局委派规则。

### macOS / Linux（bash）

```bash
chmod +x ./scripts/install.sh ./scripts/init-oauth-funnel.ps1
./scripts/install.sh
```

支持 `--port`、`--cdp-port`、`--mention`、`--web-model`、`--thinking`、`--skip-build`、`--force`。插件安装到 `~/.gemini/config/plugins/gemini-web-delegate`，配置目录位于 `~/.config/gemini-long-tx-proxy/`，二进制位于 `bin/gemlatch`。

## 4. 公网 HTTPS（Tailscale Funnel）与 OAuth 配置

### Windows 一键初始化

```powershell
.\scripts\init-oauth-funnel.ps1 -Port 18020
```

脚本会自动检查并开启 `tailscale funnel --bg 18020`，提取 `*.ts.net` 公网域名，以 `--oauth-dir` 一次性拉起网关生成 `master_bearer`、`owner_code`、`cookie_secret` 与 `store.json`，并在终端输出：
- **MCP Endpoint URL**：`https://<你的域名>.ts.net/mcp`
- **Owner Code**：首次 OAuth 授权时输入的凭据

### macOS / Linux 手动初始化

```bash
tailscale funnel --bg 18020
tailscale funnel status   # 记录 https://<your-host>.ts.net

./bin/gemlatch \
  --root "$PWD" \
  --allowlist "$HOME/.config/gemini-long-tx-proxy/allowlist.toml" \
  --key-file "$HOME/.config/gemini-long-tx-proxy/secret.key" \
  --host 127.0.0.1 --port 18020 \
  --enable-delegate --enable-async-jobs \
  --oauth-dir "$HOME/.config/gemini-long-tx-proxy" \
  --public-host <your-host>.ts.net
# 看到服务启动并生成凭据后可 Ctrl+C，随后查看 owner_code：
cat "$HOME/.config/gemini-long-tx-proxy/owner_code"
```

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

## 8. 后台常驻（`daemon install`）

若希望开机/登录后自动拉起网关并保持 CDP 就绪，可注册系统守护任务：

```powershell
# 注册开机自启（Windows 计划任务 / macOS LaunchAgent / Linux systemd user）
.\bin\gemlatch.exe daemon install --port 18020 --cdp-port 9222

# 如需卸载
.\bin\gemlatch.exe daemon uninstall --port 18020 --cdp-port 9222
```
