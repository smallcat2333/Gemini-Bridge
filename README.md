# Gemini Bridge

当前版本：**0.2.3**。

面向 Windows 的纯 Rust 本地 AI 网关与命令行桥接器：通过 CDP（Chrome DevTools Protocol）与 UIA 驱动 Gemini Web / `Gemini.exe` 桌面端，对外暴露标准 **OpenAI (`/v1/chat/completions`)** 与 **Anthropic (`/v1/messages`)** 协议接口，并配套原生 **Rust + Tauri v2 Desktop Harness** 控制台。

## 功能一览

| 能力 | 说明 |
| --- | --- |
| 双协议本地网关 | 同时兼容 OpenAI Chat Completions 与 Anthropic Messages（含 Claude Code / Cursor / 通用 SDK），支持同步返回与真实增量 SSE 流式输出（含 `ttft_ms` 首字耗时统计）。 |
| 会话池与并发隔离 | 全局信号量并发槽位控制、1:1 URL 会话绑定（Session Pinning）、LRU 空闲标签页回收与后台预热空白标签页（Standby Tabs）。 |
| 任务模式校验与宿主识别 | 通过本地端口进程探测与 `/json/version` 自动区分 `Gemini.exe` 桌面客户端与 `Chrome` / `Edge` 宿主；在 `Gemini.exe` 下真实校验「任务模式」DOM 切换，在无任务开关的浏览器宿主下透明降级并如实上报 `effective_mode`。 |
| 权限模式（Permission Mode） | 默认启用 **Bypass 模式**（自动识别当前轮次的关联文件夹、命令执行等确认卡片并幂等代点「允许」，内置流式防截断守卫、双通道点击回退、单轮 8 次熔断与流水审计），同时支持 `Deny`、`FailFast` 及面向二期权限投射的 `Project` 热切换接口。 |
| 有头 / 无头热切换 | 支持 `--headless` 及 Harness 顶栏一键切换有头 / 无头（Headless Chrome）模式，无头下自动注入 `1440x900` 视口与标准 UA。 |
| 多账号限额自动接力 | 支持扫描同一 Profile 下多个 Google 账号槽位（`u/0`、`u/1`...）、探测模型限额，并在触发配额限制时自动接力切换至可用账号。 |
| Magpie HUD 用量同步 | 请求完成后自动按标准 JSONL 格式实时写入 Flow Coding Magpie HUD 账本（`usage.jsonl`），无需额外配置即可统计账号与模型调用量。 |
| Tool Call 协议桥接与 CLI 代理 | 支持下发 OpenAI / Anthropic Tools Schema 并解析结构化工具调用；CLI `run` 子命令支持 `stream-json` 事件流与本地 PowerShell / `pi` 执行代理循环。 |
| 零中断构建换轨 | `build.bat` / `build.ps1` 全程在 `target\build-stage` 独立目录增量编译双端产物，仅在两者均编译成功后秒级原子替换 `target\release\`。 |

## 构建与运行

```powershell
# 一键增量编译 gemini-bridge.exe 与 gemini-bridge-harness.exe 并完成原子换轨与启动
.\build.bat

# 仅编译换轨、不自动拉起桌面 Harness 窗口
.\build.bat -NoLaunch

# 运行单元测试
cargo test
```

发布产物位于：
- 网关与 CLI：`target\release\gemini-bridge.exe`
- 桌面控制台（Tauri v2）：`target\release\gemini-bridge-harness.exe`

## 常用命令行示例

```powershell
# 启动本地网关（默认端口 14328，CDP 端口 9222，默认权限策略 bypass）
.\target\release\gemini-bridge.exe serve --port 14328 --cdp-port 9222 --permission-mode bypass

# 无头模式后台启动网关
.\target\release\gemini-bridge.exe serve --headless --permission-mode bypass

# 单次 CLI 流式调用（JSONL 事件流输出）
.\target\release\gemini-bridge.exe run --format stream-json --prompt "总结当前目录结构"

# 无损接入 Pi Agent（自动写入 ~/.pi/agent/models.json 的 gemini-bridge provider）
.\target\release\gemini-bridge.exe pi-install
```

## 关键管理接口

- `GET /api/status`：网关运行指标、CDP 宿主类型、任务模式校验状态、权限模式统计与 Magpie 账本状态。
- `GET /api/events`：管理 SSE 实时事件流（兼容 API Key 鉴权、`Last-Event-ID` 断线重连与全量 `snapshot` 同步，实时推送待审批、决策结算与规则变更）。
- `GET /api/permissions`：查看当前权限策略、超时配置、累计放行/跳过次数、待决审批队列、规则表与近期审计记录。
- `POST /api/permissions/mode` / `POST /api/permissions/config`：运行期 0ms 热切换权限策略（`bypass` | `deny` | `fail_fast` | `project`）与 `project` 超时自动策略（5~600s、`skip` | `block`）。
- `POST /api/permissions/:id/decision`：对 `project` 模式下挂起的权限请求提交审批（`allow` | `skip`，支持原因与顺带沉淀规则）。
- `GET/POST/PUT/DELETE /api/permissions/rules`、`GET/DELETE /api/permissions/audit`、`POST /api/permissions/simulate`：目录/操作类型规则表原子持久化 CRUD、历史审计多维筛选清空与离线模拟演练。
- `POST /api/thinking`：运行期 0ms 热切换默认思考强度（`auto` | `low` | `medium` | `high`，支持任务模式协议层 Protobuf 直注）。
- `GET /api/pi/status` / `POST /api/pi/install`：检测与一键无损写入 Pi Agent `gemini-bridge` 模型配置。
- `GET /api/accounts` / `POST /api/quota/check`：多账号槽位管理、自动接力开关与模型配额探测。
- `GET /api/sessions` / `GET /api/traces`：活跃会话标签页管理与最近 80 条请求全量输入/输出流水审计。

## 版本记录

- **2026-12-30（Feat_261229_1 发送防重发状态机与首轮稳态加固）**：落地显式 `SendState` 发送状态机与 `MaybeSent` 三重 DOM 核验，严禁发送确认异常时盲目重发或换号接力；完整吸收首轮临时对话 950ms 防抖、Rust 侧 1.25s 发送确认与 Stop 控件排除、Chat 原生思考强度菜单切换与只读协议观察（修复跨模式复用闭包），以及首部锚定中英文通用兜底错误前置拦截与同标签页干净重试。
- **2026-12-25（Feat_261225_5 权限人工审批闭环与审计中心）**：新增 `GET /api/events` 管理 SSE 事件流（兼容 API Key 鉴权与 `Last-Event-ID` 断线重连）；补齐 `project` 模式审批超时自动处理、目录/操作类型规则表原子持久化 CRUD 与严格路径安全校验、多维筛选审计中心及桌面端「权限审批 & 审计」标签页、跨页悬浮待审批弹窗与系统通知提醒。
- **2026-12-25（Feat_261225_4 多账号智能调度与限额巡检）**：实现账号冷却与分模型受限状态的同目录原子持久化与重启恢复（兼容 v1）；新增顺序接力、按模型分流、负载均衡三种多账号调度策略与低频主动限额巡检后台调度（复用空闲热标签页防闪烁、支持配额耗尽/受限/恢复告警与已读）；升级桌面控制台多账号面板并全面兼容 `--api-key` 鉴权。
- **2026-12-25（Feat_261225_3 多模态图片与文档输入打通）**：打通 OpenAI/Anthropic 双协议 base64 图片与文档输入解析、校验、CDP 多文件上传与自动清理（64MB 限流、拒公网外链、Trace 脱敏）；升级 Pi 接入配置为 `text+image`；桌面与内置控制台 Playground 支持粘贴/选择/拖放图片与文档自测。
- **0.2.3**：新增 Pi Agent 无损一键接入（`pi-install` 子命令、`/api/pi/*` 接口与 Harness「接入 Pi」开关）及真实执行模型/线级思考强度向 Flow Coding / Magpie HUD 的精确回传；新增 DOM 进度停滞看门狗与页内自动停止自愈重试（`--stall-timeout`）；支持对话模式与任务模式统一通过协议层 `/v1/processSession` Protobuf 直注切换思考强度（`POST /api/thinking` 热切换）。
- **0.2.2**：修复「查限额 / 查全部限额」与「扫描已登录账号」每次新建并秒关标签页导致的页面闪烁问题，改为优先原地复用空闲热标签页与已打开页面；修正 Gemini 4 模型选择器 DOM 定位（`.pill-ui-logo-container button.input-area-switch`）与 Harness 前端模型字段映射（`label` / `status`），解决探测后显示空白红色 `(限额)` 标签的问题，并在多账号面板下方新增结构化「限额探测报告」详情面板。
- **0.2.1**：新增 `PermissionMode` 权限模式引擎（默认 `Bypass` 自动识别权限卡片并幂等代点允许，含流式防截断、双通道点击回退、单轮熔断、流水审计及 Harness 顶栏零重启热切换开关）；补齐 `Gemini.exe` / `Chrome` CDP 宿主识别与任务模式真实 DOM 切换校验；修复单轮 `[USER]` 前缀触发拒答与 UTF-8/Markdown 流式增量计算；支持有头/无头模式切换、多账号配额自动接力与 Magpie HUD 用量账本写入。
- **0.2.0**：初始化仓库，建立 Gemini Web CDP 会话池、OpenAI/Anthropic 双协议本地网关、UIA 桌面驱动与 Tauri v2 Desktop Harness。

## SOP的开发信息

### 规划

| 编号 | 简述 | 状态 | 描述 |
| --- | --- | --- | --- |
| Plan_261225_1 | 下一阶段核心能力规划 | 已确认 | 5 个 Feat，2 批 |
| Plan_261229_1 | 核心能力与稳定性演进规划 | 已确认 | 4 个 Feat，2 批 |

### Feat

| 编号 | 简述 | 阶段 | 描述 |
| --- | --- | --- | --- |
| Feat_261225_1 | 协议与工具调用深度兼容 | 已关闭 | 已完成 4 项协议与工具调用深度兼容能力并修复 R1/R2/R3/R5 评审项，同步合入 Feat_261225_3 基线后独立测试 TT160（79/79）通过，已提交关闭候选待终审合入 |
| Feat_261225_2 | 控制台缺陷修复与多客户端一键接入 | 已关闭 | 修复 Pi 接入误报与 Box::leak、补齐 API Key 透传、托盘驻留与单实例、多客户端接入中心及流水筛选重放（RV424 R6 修复后独立盲测 TT166 全绿通过，§4.2 用户跳过确认后提交 R7 关闭候选） |
| Feat_261225_3 | 多模态图片与文档输入打通 | 已关闭 | 双协议多模态图片/文档落盘上传清理、Pi text+image 原子写入与 Playground 贴图自测已完成，RV399 R3 修复后 TT145 独立复测全过（§4.2 真机项用户跳过接受遗留），已提交 R4 关闭候选待终审合并 |
| Feat_261225_4 | 多账号智能调度与限额巡检 | 已关闭 | 完成冷却与受限模型原子持久化及重启恢复、顺序接力/按模型分流/负载均衡策略、低频主动限额巡检与告警及控制台多账号面板升级；RV443 R2 修复与 TT191 缺陷闭环后 TT194 独立复测 0 缺陷全绿，§4.2 沿用用户跳过确认并提交 R3 关闭候选待终审合入 |
| Feat_261225_5 | 权限人工审批闭环与审计中心 | 已关闭 | 已完成权限人工审批闭环与审计中心并全量修复 RV438 R1~RV454 R5 与 TT192~TT206 全部缺陷，TT208 第 4 轮独立盲测全绿通过（双端零 warning、Rust 104+9、API/SSE AC1-AC4、安全与目录分类对抗 298/298、Playwright UI 30/30，0 缺陷；§4.2 真机项用户跳过接受遗留），已提交 R6 关闭候选待终审合入 |
| Feat_261229_1 | 发送防重发状态机与首轮稳态加固 | 已关闭 | 已落地显式 SendState 状态机与 MAYBE_SENT 三重 DOM 核验并完整吸收 912aa2b 四类首轮稳态修复，TT8 第 3 轮独立盲测全绿通过（Rust 86/86 + 既有集成回归 123/123 + 黑盒/VM 盲测 89/89，§4.3 3/3 闭环；§4.2 两项真机确认由用户跳过接受遗留），已提交关闭候选待终审合入 |
