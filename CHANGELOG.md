# 变更记录（CHANGELOG）

> 本文件由 `fc-feat-5-close` 维护，按完成时间倒序记录各 Feat 的用户可见变更。

## [2026-12-25] Feat_261225_5 权限人工审批闭环与审计中心
- 新增 `GET /api/events` 管理 SSE 事件流，兼容现有 API Key 鉴权与受信任控制台 CORS，支持连接/重连（`Last-Event-ID`）自动全量快照同步、慢消费滞后补发快照及 Tauri Rust 侧无总超时指数退避重连。
- 打通 `project` 模式人工审批闭环：支持热配置审批超时（5~600s）与超时自动处理（默认自动跳过并写审计、可选阻塞）、审批原因留存、一键沉淀规则及受鉴权的离线模拟审批演练（`POST /api/permissions/simulate`）。
- 新增按目录与操作类型的权限规则表 CRUD（`GET/POST/PUT/DELETE /api/permissions/rules*`）与严格外部路径安全校验（拦截 `..` 穿越、UNC/设备路径、相对路径与控制字符，目录边界匹配且多目标允许全命中），规则与审计历史均采用同目录临时文件原子替换落盘，全程无持锁跨 `.await`。
- 新增权限审批审计多维筛选与清空接口（`GET/DELETE /api/permissions/audit`，准确返回截断前真实命中数 `filtered`）及扩展审计字段（决策来源、原因、命中规则、耗时）。
- 在 Tauri v2 桌面控制台新增「权限审批 & 审计」标签页、跨页悬浮待审批弹窗（摘要/路径/倒计时/快捷规则沉淀）、托盘直达入口与可开关的系统通知提醒（任务栏闪烁 + 托盘待审计数 + 无窗口原生通知）。

## [2026-12-25] Feat_261225_2 控制台缺陷修复与多客户端一键接入
- 修复点击「接入 Pi」成功后误报失败的前后端字段不匹配，补充 `model_count` 并清理 `pi_config` 的 `Box::leak` 内存泄漏风险。
- 补齐控制台持久化 API Key 配置、显隐切换、鉴权状态胶囊与 401 提示，实现启动网关、管理/流式请求及打开浏览器全链路鉴权透传。
- 新增桌面控制台 Windows 系统托盘驻留（关闭最小化到托盘保活网关、托盘菜单联动与隐藏态停轮询）、单实例防多开唤醒及高 DPI 最小高度适配。
- 新增统一「客户端接入」中心，覆盖 Pi Agent / Claude Code 一键无损写入、Cursor 配置与模型胶囊复制、通用 OpenAI / Anthropic SDK 与 cURL 模板及连通性测试。
- 新增请求流水协议/状态/模型/关键词组合筛选、结构化重放元数据留存、一键重放及带入 Playground 调试。

## [2026-12-25] Feat_261225_1 协议与工具调用深度兼容
- 补齐 OpenAI 多轮工具调用历史上下文保真（支持 `tool_calls` 与旧版 `function_call`），冷启动或账号限额接力不再丢失前序工具调用记录
- 新增流式（SSE）客户端断连 2 秒内自动止损机制：及时中止后台任务并自动触发网页端停止生成，释放并发槽位且不触发错误退避冷却
- 新增 Anthropic Token 计数接口 `POST /v1/messages/count_tokens`（及 `/messages/count_tokens`），协议接口统一支持标准 CORS 响应头与 `OPTIONS` 204 预检，同时本地管理接口 `/api/*` 拦截未授权跨源访问
- 完善双协议 `tool_choice`（自动/禁用/必选/指定工具/禁用并行）、工具调用 JSON 容错解析，以及默认关闭的可选思考过程透传（Anthropic `thinking` / OpenAI `reasoning_content`）

## [2026-12-25] Feat_261225_3 多模态图片与文档输入打通
- 打通 OpenAI（`image_url` / `input_image` / `file` / `input_file`）与 Anthropic（`image` / `document` 及 `tool_result` 嵌套块）base64 图片与文档输入解析、MIME/魔数/限额校验、CDP 多文件上传、增量会话仅传新增附件及全路径临时目录自动清理，网关请求体上限提升至 64MB，显式拒绝公网外链拉图并脱敏 Trace 日志。
- 升级 Pi Agent 接入配置，全部 5 个 `gemini-bridge` 模型声明 `"input": ["text", "image"]` 并上报多模态图像启用状态，保持对既有 `models.json` 无损合并。
- 桌面控制台（Tauri Harness）与网关内置 Web 控制台 Playground 新增粘贴截图（`Ctrl+V`）、选择与拖放图片/文档、附件预览移除栏及 OpenAI/Anthropic 双协议多模态请求自动组装。
