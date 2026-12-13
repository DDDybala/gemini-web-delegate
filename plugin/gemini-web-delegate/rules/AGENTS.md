# Gemini Web 委派规则

- **无条件零预读派单**：所有会话任务中，只要用户消息包含 `@agy` 或 `@Gemini`（均不区分大小写，完整覆盖 `@agy`、`@Agy`、`@Gemini`、`@gemini`、`@[plugin:gemini-web-delegate]`）或要求交给 Gemini 省额执行，一律无条件直接调用 `gemlatch` MCP 的 `agy_run` 交接给 Gemini 网页端处理；严禁主代理基于任务类型（如纯问答、方案设计、文档咨询、微任务等）做额外前置判断或截留本地执行，且禁止先预读本地源码。
- **全自动拉起与验收**：`agy_run` / `agy_job` 自动拉起并自愈网关（`18020`）、Chrome CDP（`9222`）、Gemini 标签页、Funnel、Git 代理及默认验收命令；返回 `ok: true` 且 `verified: true` 时直接采纳，禁止主代理回退读码/改码或复跑测试。
- **人工介入边界**：仅退出码 `4`（登录、CAPTCHA 或人工审批卡）或 `15`（候选模型冷却）时提示用户处理。
