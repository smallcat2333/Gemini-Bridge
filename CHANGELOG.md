# Changelog

> 本文件由 `fc-feat-5-close` 维护，按 Feat 关闭顺序记录面向使用者的变更。

## [2026-12-25] Feat_261225_1 协议与工具调用深度兼容
- 补齐 OpenAI 多轮工具调用历史上下文保真（支持 `tool_calls` 与旧版 `function_call`），冷启动或账号限额接力不再丢失前序工具调用记录
- 新增流式（SSE）客户端断连 2 秒内自动止损机制：及时中止后台任务并自动触发网页端停止生成，释放并发槽位且不触发错误退避冷却
- 新增 Anthropic Token 计数接口 `POST /v1/messages/count_tokens`（及 `/messages/count_tokens`），协议接口统一支持标准 CORS 响应头与 `OPTIONS` 204 预检，同时本地管理接口 `/api/*` 拦截未授权跨源访问
- 完善双协议 `tool_choice`（自动/禁用/必选/指定工具/禁用并行）、工具调用 JSON 容错解析，以及默认关闭的可选思考过程透传（Anthropic `thinking` / OpenAI `reasoning_content`）
