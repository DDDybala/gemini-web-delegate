---
trigger: always_on
description: "GemLatch delegation rule: unconditional zero-preread dispatch and zero-reread acceptance."
---
# GemLatch 双端省额委派规则

1. **无条件零预读派单**：所有会话任务中，只要用户消息包含 `@agy`、`@Agy`、`@Gemini`、`@gemini`、`@[plugin:gemini-web-delegate]`（均不区分大小写）或要求交给 Gemini 省额执行，一律无条件直接调用 `gemlatch` MCP 的 `agy_run(dir, prompt)` 交接给 Gemini 网页端处理；严禁主代理基于任务类型（如纯问答、方案设计、文档咨询、微任务等）做额外前置判断或截留本地执行，且禁止先预读本地源码；网关自动内联相关文件并自动探测验收命令。
2. **全自动拉起与自愈**：`agy_run` / `agy_job` 自动拉起并自愈网关（`18020`）、Chrome CDP（`9222`）、Gemini 标签页、Funnel 与 Git 代理，无需脚本。
3. **零复读验收**：返回 `ok: true` 且 `verified: true`（写任务）时直接采纳结果并汇报，禁止主代理回退重读改动文件或复跑测试。
4. **人工介入边界**：仅退出码 `4`（登录、CAPTCHA 或人工审批卡）或 `15`（全部候选模型冷却）时提示用户处理。

