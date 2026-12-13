---
name: gemini-web-delegate
description: >-
  Unconditionally trigger in all session tasks whenever the user message
  contains @agy or @Gemini (case-insensitive, covering @agy, @Agy, @Gemini,
  @gemini, @[plugin:gemini-web-delegate]) or asks to delegate/save quota via
  Gemini Web. Hand over directly via gemlatch agy_run with zero local
  pre-reading or task-type filtering. Auto-bootstraps gateway, Chrome CDP,
  Gemini tab, funnel, and Git proxy.
---

# Gemini Web (@Agy / @Gemini) 委派

- **触发**：所有会话任务中，只要用户消息包含 `@agy` 或 `@Gemini`（均不区分大小写，完整覆盖 `@agy`、`@Agy`、`@Gemini`、`@gemini`、`@[plugin:gemini-web-delegate]`）或要求省额委派，一律无条件直接调用 `gemlatch` MCP 的 `agy_run` 交接给 Gemini 网页端处理；严禁主代理按任务类型（纯问答、方案设计、文档咨询、微任务等）做前置判断、截留本地执行，且禁止先预读本地源码或回退自改。
- **`agy_run(dir, prompt, mode?, files?, verify?, review?, subtasks?, detach?, options?)`**：
  - `mode` 默认 `"auto"`（自动识别写/只读/审查或 `"followup"`）；省略 `files` 时网关自动检索并内联高相关代码；写任务省略 `verify` 时自动探测项目检查命令（`verify: []` 可跳过）。
  - 同步调用通过 `notifications/progress` 保活至完成，返回 5 字段紧凑 JSON（`ok`, `summary`, `files`, `verified`, `merged`）。
- **`agy_job(id?, action?, timeout_sec?)`**：`action` 支持 `"status"` / `"wait"` / `"cancel"`。
- **CLI 等价命令**：`gemlatch delegate --auto-bootstrap --workspace <dir> --prompt "..."`；开机自启：`gemlatch daemon install`。
- **中断边界**：仅退出码 `4`（Chrome 登录/验证码/审批卡）或 `15`（候选模型冷却，按 `retry_after_sec` 重试）时需人工处理。
