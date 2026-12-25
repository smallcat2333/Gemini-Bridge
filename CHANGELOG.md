# 变更记录（CHANGELOG）

> 本文件由 `fc-feat-5-close` 维护，按完成时间倒序记录各 Feat 的用户可见变更。

## [2026-12-25] Feat_261225_3 多模态图片与文档输入打通
- 打通 OpenAI（`image_url` / `input_image` / `file` / `input_file`）与 Anthropic（`image` / `document` 及 `tool_result` 嵌套块）base64 图片与文档输入解析、MIME/魔数/限额校验、CDP 多文件上传、增量会话仅传新增附件及全路径临时目录自动清理，网关请求体上限提升至 64MB，显式拒绝公网外链拉图并脱敏 Trace 日志。
- 升级 Pi Agent 接入配置，全部 5 个 `gemini-bridge` 模型声明 `"input": ["text", "image"]` 并上报多模态图像启用状态，保持对既有 `models.json` 无损合并。
- 桌面控制台（Tauri Harness）与网关内置 Web 控制台 Playground 新增粘贴截图（`Ctrl+V`）、选择与拖放图片/文档、附件预览移除栏及 OpenAI/Anthropic 双协议多模态请求自动组装。
