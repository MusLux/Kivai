# Kivai 开发文档：整体架构与源码框架

本文记录 Kivai 的代码结构、数据形状和主要流程。面向要改代码的人：先看目录表和依赖规则，再按「改什么 → 去哪里」查对应章节。

- 产品：Tauri 2 桌面应用，Windows 优先。
- 前端：React 19 + TypeScript + Vite + Tailwind CSS 4。
- 后端：单个 Rust crate `kivai_lib`（edition 2024）。
- 存储：SQLite（rusqlite bundled），API Key 用 Windows DPAPI 加密。
- 打包：NSIS；前端 `dist/` 嵌进 exe，内置扩展与配置随安装包放在 exe 同目录。

---

## 1. 运行形态

| 进程 / 窗口 | 由谁创建 | 用途 |
|---|---|---|
| 主窗口 `main` | `tauri.conf.json` | 聊天、会话、设置、扩展管理器、内嵌工具 |
| 小对话浮窗 `chat-float` | `chat_float.rs` | 独立的小对话窗口：同一份前端带 `?float=1&session=<id>`，进简化版界面（`FloatChat.tsx`） |
| 工具窗口 `ext-*` | `deep/extension/host.rs` | 独立扩展工具；宿主页 + sandbox iframe |
| 浏览器子 webview | `browser/mod.rs` | 用户浏览网页；模型只能读当前页，完全权限可导航 |
| 终端 ConPTY | `terminal/mod.rs` | 用户亲手敲的 PowerShell/cmd；模型无通道 |
| MCP 子进程 | `deep/mcp/stdio.rs` | stdio MCP 服务器；一轮结束关闭 |
| 内嵌工具进程 `proc-*` | `deep/extension/host.rs` | 侧栏内嵌工具的运行期进程 |

Rust 入口是 `src-tauri/src/main.rs` → `lib.rs::run()`。前端入口两个：`index.html`（主界面；`main.tsx` 按地址里的 `?float=1` 在 `App` 与 `FloatChat` 之间分流）和 `extension-host.html`（工具窗口宿主页）。

---

## 2. 仓库结构

```text
Kivai/
├─ src/                     React 前端
│  ├─ App.tsx               主界面状态与面板调度（约 8000 行）
│  ├─ components/           聊天、侧栏、设置、扩展、终端等组件
│  ├─ lib/                  ipc / 主题 / 快捷键 / 终端总线 / 扩展桥
│  ├─ extension-host.ts     工具窗口宿主页入口
│  ├─ types.ts              与 Rust domain.rs 对应的 TS 类型
│  └─ index.css             全局变量与 Tailwind 入口
├─ src-tauri/
│  ├─ src/                  Rust 后端
│  ├─ builtin/              随包内置扩展包、模块清单、默认标题栏
│  ├─ vendor/pdf_oxide/     文档解析用的 vendored crate（0.3.78 源码副本，补丁见 PATCH.md）
│  ├─ resources/embedding/  内置 bge-small-zh ONNX 模型
│  ├─ tauri.conf.json       窗口、打包、资源映射
│  ├─ build.rs              Windows manifest / 图标资源
│  └─ nsis-hooks.nsh        安装卸载钩子
├─ scripts/copy-builtin.mjs 把内置包铺到 target/debug|release
├─ docs/                    扩展格式、手册、本文件
└─ package.json
```

### 2.1 Rust 模块总表

| 路径 | 职责 |
|---|---|
| `lib.rs` | 启动、插件、托盘、窗口生命周期、全部 Tauri 命令注册 |
| `main.rs` | 调用 `kivai_lib::run()` |
| `state.rs` | `AppState`：DB 锁、取消令牌、确认框、缓存、各子系统注册表 |
| `commands.rs` | 基础对话与通用命令（会话、接入点、附件、记忆、设置） |
| `domain.rs` | 前后端共享类型；`ChatMessage`、`ToolCall`、`StreamEvent` 等 |
| `db.rs` | SQLite schema、迁移、全部查询 |
| `error.rs` | `KivaiError`，统一转成人话 `{message}` |
| `dpapi.rs` | Windows DPAPI 加解密 API Key |
| `ops.rs` | 操作幂等（`op_id`） |
| `permission.rs` | 三档权限与生效规则 |
| `turn.rs` | 一轮对话的准备/收尾，基础与深度共用；上下文层：历史裁剪、工具回放分层/裁剪/冷清理、稳定分段快照接入 |
| `chat_float.rs` | 小对话浮窗：单实例独立窗口 `chat-float`，不进托盘逻辑；`open_chat_float` / `close_float_to_main` / `close_chat_float` |
| `context_snapshot.rs` | 会话级记忆快照与稳定分段快照：冻结基线进 system 头，变化以隐藏 user「上下文更新」追加进历史；压缩/清空/硬裁剪时重置或 rebase |
| `environment.rs` | 运行环境摘要（本地日期、系统、终端、是否 git 仓库）；走分段快照，刻意不含环境变量 |
| `replay_policy.rs` | 工具回放时间清理的唯一判据：`Clearable` / `RecoverableOnly` / `NeverClear`，`can_clear_cold` |
| `agent/mod.rs` | 中立 agent 工具循环 |
| `compact.rs` | 会话压缩（九段式摘要）与自动压缩统一路径 `maybe_compact_turn`：每轮请求前检查、按 API 回合切（`inrun_units`）、摘要立刻落库并和后续请求/手动 `/compress` 共用同一份；手动压缩切点整轮对齐（`align_end_to_turn_boundary` / `cut_orphans_plain_assistant`） |
| `compact_slim.rs` | L2 零成本规则瘦身：摘要转录与轮内请求投影共用 |
| `context_budget.rs` | 按接入点窗口算历史/工具预算 |
| `tokens.rs` | 粗略 token 估算 |
| `cache_stats.rs` | 会话缓存漏命中统计；界面另按 `缓存读取 ÷ 输入` 显示最近一次命中率，以及 Kivai 自算的可复用前缀命中率 |
| `provider/` | 四种协议接入：OpenAI Chat / Ollama / Anthropic Messages / OpenAI Responses，含 `compat`、`shape` 适配 |
| `provider_catalog.rs` | 随包服务商目录（`builtin/providers.json`） |
| `model_config.rs` | `models.yml` 服务商与模型目录，接入点数据的唯一事实来源 |
| `tools/` | 工具抽象、工具集、确认闸门、失败语义、按需加载；`read_state` 记每会话读过的文件（去重 + 压缩后回摆）；`console_text` 统一解控制台字节（UTF-8 → GB18030 → lossy） |
| `tool_replay.rs` | 工具调用回放、归档与按句柄取回；payload v4 保存当时发出去的 wire 原文快照，有快照就逐字重放（老行退回重写 id 的旧路径） |
| `stream_segments.rs` | provider 内容事件 → 有序段落 + UI 事件 |
| `workspace.rs` | 路径白名单（所有文件读写的唯一判定点） |
| `plan.rs` | 会话执行计划的状态机、校验、请求尾注入与收尾核对 |
| `prompt_layout.rs` | system prompt 分段身份与唯一顺序表 `ORDER`；`render_split` 把 `is_tail` 的易变段分到请求尾部（只剩 `CorrectedMemory` / `DeepMemory` / `DailyMemory` / `ReplayNote`） |
| `subagent_reports.rs` | 子 Agent 长结果落盘、卡片预览与清理 |
| `process_job.rs` | Windows Job Object 管住拉起的进程树 |
| `deep/` | 深度设置：门禁、提示词、项目、记忆标记落库与沉淀、扩展、MCP、技能、计划、子 Agent、检查点 |
| `relay/` | 外部任务中转：回环 HTTP、独立 `relay.db`、`kivai_relay_*` 工具 |
| `web/` | 联网：搜索、抓取、提炼、SSRF、预算、缓存 |
| `media/` | 图像/视频生成、云端配音接口、媒体设置/落盘/工具 |
| `speech/` | 配音统一入口：云端 + 本地插件（Matcha / MOSS-TTS-Nano）、音色管理、命令 |
| `voice/` | 语音输入与音频转写：本地插件引擎 + 云端，含 `kivai_transcribe_audio` 文件转写 |
| `ocr/` | 文字识别：本机 PP-OCR 插件与云端视觉模型、命令 |
| `embedding.rs` / `embedding/` | 向量化与内置 ONNX 模型 |
| `vector_cache.rs` | 召回向量的进程内缓存 |
| `memory.rs` | 日常记忆抽取与操作标记（含 `relate`）、召回查询、去重、注入 |
| `project_memory.rs` | 项目记忆：跟着项目目录走的经历/事实文件 |
| `project_docs.rs` | `KIVAI.md` / `AGENTS.md` 读取与缓存 |
| `attachment.rs` | 用户附件识别（图片 / 文档 / 自动识别编码的文本）、校验、回放；文本正文入库 + 引用，由 `kivai_read_file(attachment=…)` 取 |
| `document/` | 本地文档文字抽取（PDF / PPTX / DOCX）：`pdf.rs`、`ooxml.rs`；附件和 `kivai_read_file` 共用同一份判据、上限与错误文案 |
| `text_encoding.rs` | 本地文本编码识别：BOM → 严格 UTF-8 → chardetng 猜 CJK 组 → 候选解码打分；读文件 / grep / 附件共用，`lossy` 必须显式告诉模型 |
| `capture.rs` | 截图、图片解码/缩放/缩略图 |
| `browser/` | 宿主绘制的网页视图 |
| `terminal/` | 宿主绘制的 ConPTY 终端 |
| `chat_capability.rs` | 「这个模型不能聊天」的本地结论缓存 |
| `tray.rs` | 托盘「正在生成」标识 |
| `notify.rs` | 全部轮次跑完后的系统通知：整个应用（主窗口 / 工具窗 / 扩展窗）都不在前台才发；并行会话、排队和后台续聊合并成一条 |
| `live_tests.rs` | 打真实服务的测试，默认 `#[ignore]` |

### 2.2 前端结构

| 路径 | 职责 |
|---|---|
| `App.tsx` | 全局状态中心：会话、消息、流事件、面板开关、快捷键、主题、扩展、语音；也是浮窗会话操作的执行方 |
| `main.tsx` | 前端入口：`isFloatWindow()` 为真时渲染 `FloatChat`，否则渲染 `App`；外层统一包 `ErrorBoundary` |
| `components/FloatChat.tsx` | 小对话浮窗简化界面：标题行图钉（窗口置顶）、新建会话、退出浮窗、在主窗口中打开、会话操作；不含模型选择/推理等级/计划条/语音通话；确认框在浮窗内用紧凑版 `ConfirmDialog` |
| `components/ChatStream.tsx` | 消息列表与流式气泡 |
| `components/Composer.tsx` | 输入框、附件、斜杠命令、语音按钮 |
| `components/Toolbar.tsx` | 左侧常驻工具栏：项目与会话开关、内嵌工具进程、产出/记忆/扩展/设置 |
| `components/Sidebar.tsx` | 独立侧边栏：会话/项目/归档列表（不含固定入口） |
| `components/SettingsDialog.tsx` | 设置：接入点、通用、深度、联网、媒体、语音、快捷键 |
| `components/ExtensionPanel.tsx` | 两层四区扩展管理器与标题栏 |
| `components/ToolViewHost.tsx` | 主窗口里的内嵌工具宿主 |
| `components/MemoryPanel.tsx` / `OutputPanel.tsx` | 日常记忆面板 / 产出汇总面板 |
| `components/PlanStrip.tsx` / `TaskBoardPanel.tsx` | 当前会话计划条 / 跨会话任务看板 |
| `components/SkillsSidebar.tsx` / `SkillEditorPanel.tsx` / `SkillAutomationPanel.tsx` | 技能列表、阅读/编辑、自动化与 Curator |
| `components/AgentSidebar.tsx` / `AgentSettingsPanel.tsx` / `ProjectAgentsDialog.tsx` | 子 Agent 列表、定义设置、项目应用 |
| `components/CheckpointDialog.tsx` | 工作区检查点回滚 |
| `components/ConfirmDialog.tsx` / `ConfirmActionDialog.tsx` | 工具确认框（`compact` = 浮窗用小窗版）/ 通用动作确认 |
| `components/PermissionDialog.tsx` | 权限档选择 |
| `components/PolicyDialog.tsx` / `CapabilityDialog.tsx` | 确认策略 / 能力授权 |
| `components/TerminalView.tsx` / `BrowserView.tsx` | 终端与浏览器标签界面 |
| `components/Markdown.tsx` / `MessageView.tsx` | Markdown、过程头与步骤时间线、工具轨迹、图片/文件/结果区媒体渲染；失败/停止状态落过程头，老库的 notice 才走 `LegacyNotice` |
| `components/MessageVideos.tsx` / `MessageAudios.tsx` | 消息结果区的视频带 / 音频带：只渲染 `MessageView` 映射进来的交付物，不再按 `deliver` 过滤，也不做「最后一条」兜底 |
| `components/ModelPicker.tsx` / `PopMenu.tsx` | 接入点 + 模型下拉（portal 浮层，空间不够向上翻）/ 所有点击浮层的统一外壳与行样式 |
| `components/StatusLine.tsx` / `ErrorCard.tsx` / `OutboxBar.tsx` | 输入框上方的单槽状态行、单槽错误卡、生成中排入的「待发」队列（正常结束后逐条自动发） |
| `components/FlowingSelection.tsx` | 会话列表的滑动选中块（选中底色垫在行下面，换行时整块滑过去） |
| `components/Notice.tsx` / `ErrorBoundary.tsx` / `SessionDialogs.tsx` | 提示条、错误边界、会话级弹框 |
| `lib/skill-*.ts` / `lib/sidebar-prefs.ts` | 技能筛选/标签/置顶与左栏状态记忆 |
| `lib/needsComputer.ts` | 深度设置未激活时判断这句话像不像要动本机，供回复末尾拼指路话；只影响文案，不拦任何东西 |
| `lib/streamEvents.ts` | 流事件应用到待生成气泡的共享纯逻辑（主窗口与浮窗共用，含 8 类确认 `ConfirmAsk`） |
| `lib/chatBridge.ts` | 主窗口 ↔ 浮窗跨窗口事件桥：`kivai-chat-bridge:` 前缀事件（轮次广播、会话操作请求/结果、列表变化、浮窗开关、深度/语音/项目/主题/模型/自动放行同步）与 `kivai.voiceOwner` 归属 |
| `lib/appearance.ts` | 应用外观（`applyAppearance`）：主窗口与浮窗共用，写 `data-kivai-appearance*` 与背景/遮罩/字体 CSS 变量 |
| `lib/toolSteps.ts` | 把工具调用翻译成中文步骤标题与分组类别（`describeTool`）；不直接露内部工具名 |
| `lib/ipc.ts` | 全部 `invoke` 的薄封装与参数名映射 |
| `lib/extension-bridge.ts` | iframe ↔ 宿主 ↔ Tauri 的消息白名单与调度 |
| `lib/theme-bridge.ts` | 主窗口向工具窗口/iframe 推送主题快照 |
| `lib/preferences.ts` | 主题、字号、快捷键的 localStorage |
| `lib/terminal-bus.ts` | 终端数据分发 |
| `extension-host.ts` | 工具窗口宿主页：标题栏、沙箱 iframe、桥、确认框 |

`src/components/` 目前有 67 个 `.tsx`，上表只列主要入口；弹框类组件多数是单用途的。

---

## 3. 分层与依赖规则

```mermaid
flowchart TB
  UI[React 组件] --> IPC[lib/ipc.ts]
  IPC --> CMD[Tauri commands<br/>commands.rs / deep::commands]
  CMD --> TURN[turn::prepare / save_assistant]
  CMD --> AGENT[agent 循环]
  CMD --> DEEP[deep 门禁/提示词/项目]
  TURN --> DB[(SQLite)]
  TURN --> MEM[memory / embedding]
  AGENT --> PROV[provider]
  AGENT --> TOOLS[ToolBox / Tool]
  TOOLS --> WS[workspace 白名单]
  TOOLS --> EXT[扩展动作 / MCP]
  DEEP --> EXT
  EXT --> DB
  AGENT --> WEB[web / media]
```

硬性规则：

1. **基础对话不依赖深度设置的运行时能力**。`commands.rs` 会调用 `deep` 的少数公共入口（门禁、深度设置、梦境与标记落库、产出、打开工具），但不碰 `deep::prompt`、扩展运行时和 MCP；深度命令只在 `lib.rs` 注册。
2. **依赖方向以「深度设置单向依赖基础层」为主**。`deep/` 可以用 `db`、`provider`、`domain`、`turn`、`tools`；基础层只在上面那几个公共入口反向调用 `deep`，不要新增到提示词/扩展运行时的反向依赖。
3. **agent 循环不认识数据库**。它只拿 `AgentEnv`（已读好的数据 + `Confirmer` trait），不加锁。
4. **数据库锁绝不跨 `.await`**。统一走 `AppState::with_db` 同步闭包。
5. **工具声明、查表、执行用同一份 `ToolBox`**，避免「声明里有、执行时找不到」。
6. **路径判定只有一处**：`workspace.rs::Workspace::inside`。

---

## 4. 启动与生命周期

`lib.rs::run()`：

1. 单实例插件必须最先注册；随后 dialog、扩展 URI scheme、window-state。
2. 创建 `AppState`：
   - 打开 `%APPDATA%\com.kivai.app\kivai.db`，启用 WAL + 外键；
   - `ops::sweep_running` 把上次遗留的 `running` 改成 `unknown`；
   - 清掉「仅本次运行」的策略/能力授权。
3. `setup`：
   - `model_config::ensure_loaded` 把 `models.yml` 同步进数据库（失败只记日志）；全新安装时播种默认工作目录和默认标题栏；
   - `subagent_reports::sweep_orphans` 清理子 Agent 孤儿报告，`deep::supervisor::builtin::sync` 同步随包内置子 Agent 定义；
   - 把老 `mcp.json` 顶层的 MCP 总开关一次性消化成每台服务器自己的 `enabled`（升级前全关的，同时关掉本地 MCP 插件开关）；用 `meta` 记「已迁移」，不重复执行；
   - 写入内置 embedding 资源目录（必须早于后台任务）；
   - 启动过期日常记忆清理（`memory::spawn_daily_cleanup`）和技能 curator 调度器（`deep::curator::spawn_scheduler`）；
   - 启动时先跑一遍 `deep::flush::flush_and_report`，再按上次是否在回填选择 `deep::dream::spawn_backfill` 或 `spawn_if_enabled`；
   - 若中转插件是开着的才启动 `relay` 监听；任务心跳 `relay::spawn_ticker` 每次启动都会起；
   - `app.manage(state)`、创建托盘。
4. 关闭窗口只 hide 到托盘（`on_window_event`）：主窗口和普通窗口的 `CloseRequested` 在 `QUITTING` 未置位时 `prevent_close` + `hide`。例外有两类：
   - 扩展工具窗口 `ext-*` 的关闭/销毁是真的关，并顺手 `forget_window` 收回登记；
   - 小对话浮窗 `chat-float` 也不走托盘逻辑，关闭就是真关；主窗口藏托盘或最小化都不碰它。浮窗真正 `Destroyed` 时向主窗口发事件 `kivai-chat-bridge:float-closed`：载荷是 `PENDING_MAIN_SESSION`（点「在主窗口中打开」时为浮窗当前会话 id，点「退出对话浮窗」/原生关窗时为 null）；主窗口据此收掉浮窗占着的空白新会话，`Some(id)` 时切到该会话。
5. 退出时关闭终端与浏览器子 webview；应用退出会把浮窗一起收掉。
6. 小对话浮窗的生命周期（`chat_float.rs`）：全应用只有一个；`open_chat_float(session_id)` 是 **`async` 命令**（同步命令在 Windows 上建 WebView2 会死锁）——已有窗口就 `unminimize` / `show` / `focus`、恢复 `set_always_on_top(true)` 并给浮窗发 `chat-float-set-session` 切会话；没有才新建：标题「Kivai 对话」，380×580（最小 300×360），无系统边框、可缩放、`skip_taskbar`（不进任务栏和 Alt+Tab）、有阴影、默认置顶、居中。`close_float_to_main(session_id)` 记下 `PENDING_MAIN_SESSION`、关浮窗并叫回主窗口；`close_chat_float()` 只关浮窗，不聚焦主窗口、不改主窗口会话。

窗口尺寸首次按屏幕工作区比例算；之后由 window-state 插件恢复。

---

## 5. 数据与存储

### 5.1 文件位置

| 位置 | 内容 |
|---|---|
| `%APPDATA%\com.kivai.app\kivai.db` | 全部对话、记忆、扩展配置、审计 |
| `%APPDATA%\com.kivai.app\mcp.json` | MCP 服务器配置，唯一真值 |
| `%APPDATA%\com.kivai.app\extensions\` | 用户扩展包（全局，和 `kivai.db` 同级） |
| `%APPDATA%\com.kivai.app\skills\` | 全局技能根 |
| `%APPDATA%\com.kivai.app\checkpoints\<工作目录哈希>\` | 内容寻址检查点，与用户的 `.git` 无关 |
| `%APPDATA%\com.kivai.app\relay\` | `relay.json`、`relay.db`、连接器配置 |
| `%APPDATA%\com.kivai.app\backups\` | 覆盖文件前的备份 |
| `%APPDATA%\com.kivai.app\.window-state-v3.json` | 窗口尺寸 |
| exe 同目录 `ExtensionTool\` / `ExtensionPlugin\` | 内置扩展包 |
| exe 同目录 `builtin-modules.json` | 发布方模块清单 |
| exe 同目录 `builtin-titlebar.json` | 默认标题栏 |
| 安装资源 `embedding\` | ONNX 模型、tokenizer、onnxruntime.dll |
| 安装资源 `docs\` | 只读公共文档 |
| `%APPDATA%\com.kivai.app\media\`（默认） | 生成的图片、视频、配音：`images` / `videos` / `audio` 下按会话 id 分目录；媒体根可在设置里改，老文件仍按库里的绝对路径读 |

### 5.2 SQLite 表

**对话与接入点**

| 表 | 用途 |
|---|---|
| `endpoints` | AI 接入点：协议、base_url、DPAPI 密文 Key、上下文窗口 |
| `sessions` | 会话：标题、项目、最近模型 |
| `messages` | 消息：正文、thinking、统计、`segments_json`（按真实输出顺序的内容块）、`turn_meta_json`（过程终态/用时/轮数/错误）、工具轨迹、模型名 |
| `session_summaries` | 压缩摘要；`upto_message_id` 是回放水位线，`upto_tool_round_seq` 记边界落在工具链中间时已覆盖的轮数 |
| `session_compactions` | 压缩边界（只追加）：每次成功压缩一条，存 `anchor_message_id` / `anchor_tool_round_seq` / `covered_count` / 当时的摘要全文 / `source`（auto/overflow/manual/legacy） / `created_at`；界面按它画压缩分隔线，`session_summaries` 仍只存当前生效摘要用于回放与预算 |
| `session_memory_snapshots` | 会话级记忆快照：`base_json` 冻结进 system 头、`seen_json` 模型已见版本；压缩/清空/删会话一起清 |
| `session_section_snapshots` | 稳定分段快照（`project_memory` / `git_context` / `environment` / `history_note` / `legacy_tools`）：每个 kind 一份 `base` + `seen` |
| `session_context_appends` | 追加到历史的上下文更新/回放说明：锚在 `anchor_message_id` 后面；不在 `messages` 表里，界面不显示、不进记忆抽取转录 |
| `message_images` | 图片 BLOB：模型副本、原图、缩略图 |
| `media_files` | 视频/配音文件索引（落库时才补 `message_id`）；`external = 1` 表示用户指定目录里的产出，删会话/清空对话时不动 |
| `message_files` | 文本附件正文 |
| `message_audios` | 用户随消息添加的音频附件（WAV）元数据：文件在数据目录 `attachment-audio/<id>.wav`，库里只存路径和采样参数 |
| `outputs` | 交付物唯一登记处：按 `path_key` 全局唯一；消息结果区和产出面板只渲染这张表；会话删除/清空不动记录，删记录也不删磁盘文件 |
| `projects` | 深度设置项目（目录 + 一组会话），支持归档 |
| `plans` | 计划：属于会话，步骤/状态/阻塞项，任务看板读它 |
| `subagents` / `subagent_projects` | 子 Agent 定义（全局唯一名）与「定义 ↔ 项目」多对多关联 |
| `tool_turns` | 工具轮归档表头：已压缩/外置的工具结果与 wire 回放快照；新路径下 `payload` 为空，老行整段 JSON 存在这里，读取时两种形状合流 |
| `tool_rounds` | 逐 API 轮落库的工具调用/结果（`tool_turn_id` + `seq`），摘要边界按 `upto_tool_round_seq` 落在工具链中间 |
| `tool_result_files` | 需要外置（被截断）的原始工具结果文件索引与保留期清理（`evicted_at`），未截断结果留在 `tool_rounds.payload` |
| `tool_replay_overrides` | 工具结果被冷清理/裁剪替换后逐字冻结的 `replacement`（按 `archive_id`），之后请求原样重放 |
| `web_providers` | 联网服务商凭据与自定义声明 |

**记忆与后台**

| 表 | 用途 |
|---|---|
| `memories` | 日常/深度记忆及状态 |
| `memory_vectors` | 记忆向量，按 `(memory_id, model)` |
| `memory_links` | 深度记忆 ← 日常记忆的来源关系；用于溯源和「面板删除已晋升行」的连带删除，不参与召回 |
| `memory_relations` | 深度记忆之间的无向语义关联，目前只有 `related` |
| `embedding_endpoints` | embedding 接入点（内置 / 云） |
| `dreams` | 做梦 / flush 运行记录 |
| `organize_cursors` | 后台记忆整理的增量游标 |
| `meta` | 全局设置键值（深度开关、工作目录、权限档等） |
| `operations` | 操作幂等状态 |

**扩展系统**

| 表 | 用途 |
|---|---|
| `extension_registry` | 用户关联的外部扩展包路径 |
| `extension_modules` / `extension_module_members` | 模块与成员 |
| `extension_settings` | 插件启用开关 |
| `extension_mcp_approvals` | 本地 MCP 插件首次启用确认 |
| `extension_titlebar` | 标题栏节点树 |
| `extension_storage` | 工具 UI 的 `window.kivai.storage` |
| `extension_policy_grants` / `auto_approve_log` | 确认策略授权与审计 |
| `extension_capability_grants` / `extension_capability_log` | 能力授权与审计 |
| `extension_action_switches` | 模型可见的扩展动作开关 |
| `extension_links` | 管理器「外部关联」进来的包路径（只记路径，不复制） |

迁移规则：新库由 `SCHEMA` 建；老库由 `db.rs::migrate` 用 `ALTER TABLE ADD COLUMN` 补齐。加列必须两处都改，否则只在别人的老机器上出错。

**`relay.db` 是另一个库**：本机 Agent 中转（`relay/`）在数据目录下单独建库，表为 `tasks`、`task_events`、`task_artifacts`、`worker_seen`、`meta`，不和 `kivai.db` 混用；旁边的 `relay.json` 和两份连接器配置也放在中转目录里。

### 5.3 凭据

- 接入点 Key：DPAPI 加密后存 `endpoints.api_key_enc`；明文只在 Rust 内存和 HTTP 请求里出现。
- DPAPI 密钥由当前 Windows 账户派生；换机器/换账户解不开，提示重新填。
- `mcp.json` 的 `permissions.allow`、`enabled`、`localServers` 禁止工具自改。

---

## 6. 一轮对话

### 6.1 基础对话（`commands::send_message`）

入口：`src-tauri/src/commands.rs`。

1. 校验空消息、模型、归档项目只读。
2. 构造媒体运行时；决定 `web_ok` / `media_ok`。
3. `begin_generation()`：同一会话已有轮次时直接拒绝（不打断旧的），建取消令牌、重置本轮的「本轮全部允许」和未决确认。
4. 先把用户消息落库——必须在 `begin_generation` 之后（被拒时不能留下一条没发出去的消息），又要在排队/压缩之前（用户按停止也不丢这句话）。
5. 拿「工作目录组锁 + 全局名额」：立刻拿不到就先发 `Queued { ahead }`，再异步等名额；等待期间可取消。
6. `embedding::query_vector`：取召回向量；无 embedding 时降级关键词。
7. `turn::prepare`：读凭据、附件、历史、记忆、system prompt、裁剪。
8. 发 `Started`；查 `chat_capability`，命中直接返回上次原话。
9. 分支：
    - 有联网/媒体工具：`agent::run`，只挂对应工具；本轮只要有工具就额外挂 `kivai_tool_result`（`ReadToolResult`）；带媒体工具时确认器用 `FrontendConfirmer`，只联网时保持 `DenyAll`；
    - 工具循环失败（含 `ModelUnavailable`）或模型不支持工具/把调用写成正文：退回 `run_plain`；服务商明说工具不支持时按 `web_ok` / `media_sent` 分别 `mark_unsupported`；
    - 无工具：`run_plain`，可先做联网预检索。
10. 识别正文伪工具调用/假工具结果，`turn::save_assistant` 落库。
11. 发 `Done` / `Failed`；后台记忆整理、标记落库与做梦。

自动压缩不再单独占发送前一步：两条分支都在每次模型请求前调用 `compact::maybe_compact_turn`（`agent::run_inner` 每轮请求前、`run_plain` 发请求前）。

### 6.2 深度设置（`deep::commands::send_message_deep`）

1. 附件/空消息校验；`deep::gate::check` 判定 `Access`；读权限档。
2. 加载扩展运行时、确认策略、MCP 配置、工作目录工具范围。
3. 提前构造 `MediaRuntime`（保证提示词和工具表同源）。
4. `begin_generation()`（同一会话已有轮次就拒绝）；用户消息先落库，再拿组锁/全局名额，拿不到先发 `Queued { ahead }`。
5. 查询向量，调用同一个 `turn::prepare`（`basic_path=false`）；后台续聊和卡片选择没有新问题，跳过召回。
6. 构造 `ToolSet`：本地 + MCP + 扩展动作 + 技能 + 计划 + 记忆检索 + 联网 + 媒体 + 按需加载。
7. 建 `FrontendConfirmer`；自动允许的旗标已由 `begin_generation` 按会话重置。
8. 组装 `AgentEnv`，`deep::prompt::inject_with_tools` 注入深度提示词。
9. `agent::run` 跑工具循环（自动压缩在循环内每次请求前做）。
10. 关闭 MCP 连接；记录能力；`turn::save_assistant`；产出登记。
11. 发结束事件；后台记忆整理、标记落库与做梦。

### 6.3 共用与分叉

| 阶段 | 共用 | 分叉 |
|---|---|---|
| 轮次登记与取消 | `AppState::begin_generation`：同一会话并发直接拒绝；按工作目录分组 `Semaphore(1)` + 全局 `TurnLimiter`，排队时发 `Queued` | — |
| 自动压缩 | `compact::maybe_compact_turn`（每轮模型请求前；深度在 `agent::run_inner`，基础在 `run_plain`） | — |
| 查询向量 | `embedding::query_vector` | — |
| 上下文准备 | `turn::prepare` | 深度传 `basic_path=false` |
| 执行 | `agent::run` | 基础只挂联网/媒体，且有 `run_plain` 回退 |
| 提示词 | 基础 `memory::build_system_prompt_recalled` | 深度额外 `deep::prompt::inject_with_tools` |
| 收尾 | `turn::save_assistant`（含 `turn_meta`）、能力缓存、记忆整理（含标记落库） | 深度多产出落库、MCP 关闭、回复末尾说明 |

### 6.4 流式事件

`domain::StreamEvent`，前端在 `App.tsx` 里 `listen`：

| 事件 | 用途 |
|---|---|
| `Started { message_id }` | 建占位气泡 |
| `Status { text }` | 压缩、收工检查等状态文案；空串 = 清除 |
| `Queued { ahead }` | 在等组锁/全局名额；此时还没有 `Started`，可按停止取消 |
| `TextStart/TextDelta/TextEnd { block, … }` | 正文内容块生命周期，`End` 带权威全文 |
| `ThinkingStart/ThinkingDelta/ThinkingEnd` | 思维链内容块，不落历史 |
| `ToolCallStart/ToolCallDelta/ToolCallEnd` | 工具调用参数流，`End` 带原样 JSON |
| `ToolCall { id, name, args, source }` | 执行前的工具调用行 |
| `ToolConfirm { ... }` | 等用户确认（含 `grant_label` / `can_remember`） |
| `ToolResult { id, ok, summary, duration_ms, artifact?, diff? }` | 工具完成；`diff` 只给界面看 |
| `ToolProgress` | 长任务进度 |
| `ToolDenied` | 未执行 |
| `ToolRound { index }` | 轮次提示，第二轮起 |
| `Done { stats, finish }` / `Failed { message, finish }` | 结束；`finish` 区分正常/截断/审核拦截 |

- 一轮的过程终态写进助手消息的 `turn_meta`（`domain::TurnMeta`）：`status` 是 `done` / `stopped` / `failed`，另记 `elapsed_ms`、`error`（只给人看的人话，不回放给模型）和 `rounds`（实际模型请求数，含首轮、工具轮、计划核对、自动验证）。失败/停止时后端仍落占位助手消息，前端把状态并进过程头；老库里才有的 system 提示消息由 `LegacyNotice` 兜底。
- 流事件（以及浮窗事件桥）由 `src/lib/streamEvents.ts` 应用到待生成气泡：主窗口和浮窗共用同一份纯逻辑（含 8 类 `ConfirmAsk`）。主窗口是会话账本唯一权威，浮窗的会话操作（新建/改名/置顶/删除）发事件回主窗口执行；一轮生成不管在哪边发起，`EV_TURN_*` 事件在两边各画一份；确认框在发起那一侧的窗口里弹；主窗口切会话不广播给浮窗。
- 小对话浮窗的窗口自己状态（图钉 = 窗口始终置顶）和会话置顶是两回事；浮窗的权限档位和深度设置激活状态用 `EV_DEEP_CHANGED` 双向同步，语音录音全局一份、按 `kivai.voiceOwner` 决定哪边消费识别结果，主题/外观/会话模型跟随主窗口。

所有轮次（基础 / 深度 / 排队 / 后台续聊）都用 `notify::CompletionGuard` 计数：归零且主窗口、工具窗口、扩展窗口都不在前台时，发一条 Windows 通知；并行会话合并成一条，不逐个会话各发。

---

## 7. Agent 循环

文件：`src-tauri/src/agent/mod.rs`。

- `AgentOutcome`：成功/失败共用；失败时保留已经生成的正文、思考、轨迹、图片。
- `AgentEnv`：`confirmer`、`backup_dir`、`checkpoints`、`background_tasks`、`verify`、`apps`、`tools`、`default_source`、`outputs`、`plan`、`relay`、`page`、`browser`、`mode`、`turn_sink`、`summary_sink`、`read_state`、`attachments`、`ocr`、`audio_asr`。
- `agent::run` → `run_inner`：
  1. 检查取消；重算工具声明。
  2. 在 30/55/75 轮及之后每 20 轮插入一条进度核对 system 消息（不落库）。
  3. 请求前自动压缩（`compact::maybe_compact_turn`，round 0 和所有工具轮走同一条
     路径）：请求超过**压缩阈值**时，先做**请求级 L2**——把重复/失效的工具结果在
     内存请求里换成占位符，重新估算后够回阈值就直接发送，不再摘要（零模型成本）；
     不够才按 API 回合（`inrun_units`）把较早的执行记录折成九段式摘要，经
     `SummarySink` 立刻落 `session_summaries`（和手动 `/compress` 共用同一份，旧
     摘要作为 `previous` 折叠），成功后摘要替换为 `messages[1]` 的独立 system
     消息（摘要 + 最近文件 + 归档边界 + 继续指令），后续请求和下一轮继续用。
     连续失败熔断按 `AppState` 状态级 3 次（`MAX_AUTO_COMPRESS_FAILURES`，额度/
     鉴权/模型/限流和取消不计；无落库口的子 Agent 用本地 2 次兜底）；压完仍超阈值
     就交给溢出兜底。触发值优先用上一次成功请求的实测 `context_tokens` 加新增
     消息/请求尾部增量估算，没有可信实测值时才用粗略估算 ×4/3。服务商报上下文
     溢出时先**强制**走同一条链（跳过「估算没超就不压」），压不动才
     `shrink_tool_context`；压缩重试和削工具重试各只一次，round 0 没有本轮工具
     结果、不走 `shrink_tool_context`。
  4. `provider::chat_stream` 发一次请求。
  5. 无 `tool_calls` → 最终回答；识别正文伪调用/假工具结果。
  6. 有 `tool_calls` → assistant 消息入历史 → 逐个 `execute_one`（结果在生成层
     统一截断：读文件 2000 行、命令 30k 字符、其余 8k token；原文可按句柄取回）。
     一批结果落完后按**合计 token 预算**再看一次：超了就只把较早的几条换成
     1200 字预览 + `live_…` 句柄，最新的保持原文。
- 收工两道闸门（只有深度设置的父轮次）：
  - **计划核对优先**：模型不再调工具、但计划里还有未落定步骤时（有 `blocked` 步骤或后台子 Agent 在跑则放行），把这一轮正文压回上下文并在下一轮末尾补核对提示，最多 `PLAN_CHECK_MAX_ROUNDS = 2` 轮。
  - **自动验证**：这一轮有写工具真正改过文件时，跑项目自带检查——`Cargo.toml` 跑 `cargo check`，`tsconfig.json` + 本地 `typescript` 跑 `tsc --noEmit`；失败回灌给模型，最多 `VERIFY_MAX_ROUNDS = 2` 轮。环境问题（没装工具、超时）静默跳过，不算失败。
- 单个工具执行顺序（`run_tool`）：
  1. 查表；
  2. 是否已加载（按需加载）；
  3. 权限档；
  4. 本地工具必须有工作目录；
  5. 建 `ToolCtx`；
  6. 确认闸门；
  7. 确认后再次检查取消；
  8. 计时执行。
- 工具结果按 `role="tool"` 回填；一轮取回的所有图片先攒着，**整批 tool 结果落完后再补一条 user 消息**。这是协议硬要求：assistant(tool_calls) 后必须先把每个调用都回完，不能插入别的角色。
- 没有轮数上限；结束条件只有模型不再调工具、出错、取消。

上下文管理（2026-12-03 重构；2026-12-22 稳定块/前缀缓存改版）：

| 层 | 位置 | 作用 |
|---|---|---|
| 生成层截断 | `tool_replay::cap_for_context` | 工具结果在产生和回放时走同一个上限；超长原文留在 `tool_turns` / `LiveArchive`，用 `ar_…` / `live_…` 句柄取回 |
| 每轮聚合预算 | `agent::mask_round_tool_results` | 一批工具结果的合计超出预算时（全局预算/3，夹 1500–20000），较早的结果换成 1200 字预览 + `live_…` 句柄；零模型成本，先于任何摘要 |
| 稳定块快照 | `context_snapshot.rs` | 记忆与稳定分段不再每轮拼在请求尾部：首次冻结基线进 system 头（`session_memory_snapshots` / `session_section_snapshots`），之后的变化按锚点作为隐藏 user 角色「上下文更新」写进 `session_context_appends`，模型可见内容只追加、不变；压缩/清空/删除/硬裁剪时重置基线或 `rebase` 到当前值。分段 kind：`memory`、`project_memory`、`git_context`、`environment`、`history_note`、`legacy_tools`；单条更新上限 2400 字，清空也发一条「已清空」 |
| 运行环境 | `environment.rs` | 注入当前本地日期（只到 `YYYY-MM-DD`，刻意不带时刻）、系统名、终端后端；深度路径且工作区是 git 仓库时加一行。不含环境变量；走 `environment` 分段快照 |
| 时间触发清理 | `turn::cold_gap_reached` + `replay_policy.rs` | 距最后一条助手消息超过 60 分钟（`COLD_GAP_MS`），服务商前缀缓存必然已过期；回放里较早的结果换成占位（只留最近 5 条），模型可凭 `ar_…` 取回。哪些工具允许清只由 `replay_policy::classify` 一处判：`Clearable`（只读/查询/命令/联网/记忆检索等）、`RecoverableOnly`（写改、MCP/自定义、子 Agent、界面动作、后台任务、媒体等，默认档）、`NeverClear`（`kivai_tool_result`）；`can_clear_cold` 还要求非空 `archive_id`（老 v1 行不动）、非 Denied、结果非空。零模型成本 |
| 规则瘦身（L2） | `compact_slim.rs` | 零成本替换结果正文：完全重复的工具结果留最新一条；同一文件、被后一次读取**在转录里可见的行号**完全覆盖的旧读取；先失败、后用相同参数成功的旧失败；读取失败后同一文件又成功读过；不同参数但输出完全相同的命令结果。用于两处：摘要转录；轮内超预算时的请求级投影（原地替换内存里的 `ChatMessage`，够回预算就短路掉 L4 摘要）。不碰库里的消息、`tool_turns` 或读取去重；占位符保持结果行的成败前缀，不制造回合开头 |
| 手动持久压缩（`/compress`） | `compact::compress_with` | 把旧历史（含工具调用与结果）折成九段式摘要，约 4000 字；提示词要求纯文本、先写 `<analysis>` 草稿（保存前删掉）、正文放 `<summary>`。`/compress <要求>` 会把这句要求追加到压缩器提示词（只作用于这一次，不落库）。摘要请求本身超窗时按 **API 回合**成段丢掉最旧的约 1/5（工具行跟着它那一句走；只有一个超长回合时退回按行丢）重试，最多 3 次；正文不足 200 字、或结构化摘要不足 2 段且不足 500 字的退化摘要视为失败，不落库。压缩切点按整轮对齐（`align_end_to_turn_boundary`），也不拆开一轮的收尾回复（`cut_orphans_plain_assistant`） |
| 压缩边界微合并（L3） | `compact::chunks_with_micro_merge` | 手动 `/compress` 的 `compress_with` 路径里，把最旧的一段回合对齐、工具密集（≥40%）且不超过窗口 3/5 的转录折成一个 ≤1200 字短块，再分块走九段式。最多一次轻量调用；窗口 <16k、块数 <3、失败/截断/省得不够（少于一整块或只省不到三成）、重建后块数没减少都回退原转录；取消向上抛。自动压缩 `maybe_compact_turn` 不分块走这一步 |
| 自动压缩（统一） | `compact::maybe_compact_turn` | 在 `agent::run_inner` 每次请求前（round 0 + 工具轮）和 `commands::run_plain` 发请求前调用；超压缩阈值先做请求级 L2 短路，不够才按 API 回合（`inrun_units`）把较早内容折成九段式摘要，经 `SummarySink` 在同一事务里落 `session_summaries` 并向 `session_compactions` 追加一条边界（`source=auto/overflow`），同时发 `StreamEvent::Compaction`，界面立刻按锚点插入分隔线；成功后摘要替换为 `messages[1]`（`turn::summary_message_text` 拼摘要 + 最近文件 + 归档边界 + 继续指令）。手动 `/compress` 写 `source=manual`，老库升级时从现存摘要回填 `source=legacy`；`/uncompress` 同时清合成摘要和全部边界。摘要即会话摘要，后续请求和下一轮复用、旧摘要作 `previous` 折叠；连续失败熔断按 `AppState` 状态级 3 次（`MAX_AUTO_COMPRESS_FAILURES`，额度/鉴权/模型/限流/取消不计；无落库口的子 Agent 本地 2 次兜底；压完仍超阈值交给溢出兜底）；服务商报溢出时 `force` 强制走同一条链。压缩成功后 ReadState 先整体标 stale，再由 `recent_files_section_from_chat` 回摆最近文件正文并标回可见 |
| 历史裁剪 | `turn::trim_history` | 自动压缩之后的硬上限兜底：估算超过有效窗口硬上限才动手，保留开头连续的 system 消息（system prompt + 摘要消息），删掉中间 `head..cut` 的旧历史（`head` = 开头连续 system 条数），从最浅的用户边界试到历史分配配额（实在降不下去才用最深允许切点），至少保留最近 4 条真实用户消息；硬裁剪后 `context_snapshot::rebase` 重建基线并清掉追加行 |
| 历史回放 | `turn::plan_tool_replay` | 摘要水位线之后**所有**锚点都按原文回放，请求主体只追加、不重排。**完成轮不再因为「不是最近一次完成轮」跨轮整行降级**（旧行为会改写历史中段、打穿前缀缓存）：每个用户锚点（同一锚点的多行共用）有 30k token 组预算（`COMPLETED_TURN_FULL_TOKENS`），组内从最新 API 轮往前保留全文，超出的更早 API 轮只留元数据；**未完成链永远全文**，纯元数据行不占预算；单个 API 回合另有 30k 硬上限（`cap_replayed_rounds`），先预览最旧调用，仍超就整对丢弃最旧的、至少留最新一对，用冻结的 overrides 计费且不截短冻结文本。整个过程 `tier_replay_rows → cap_replayed_rounds → clear_cold → 应用冻结 overrides → 元数据段` 顺序执行；已经摘要掉的锚点不再为孤儿助手回复补 `LegacyTools`（`assistant_owner_anchors`）。回放优先用 `tool_replay` payload v4 的 wire 原文快照，让同一归档在相邻请求间逐字一致（老行退回旧的重写 id 路径） |
| 压缩后文件指针 | `turn::recent_files_section` / `turn::recent_files_section_from_chat` | `summary_message_text` 把摘要包装成 `messages[1]` 时，列出归档区读过/改过的文件路径（最多 8 条），并从 `tools::read_state` 把最近读过的 4 个文件各附一段当时正文（每个 ≤1500 字、合计 ≤4500 字，标明磁盘可能已变，不现场读盘）；实时轮次由 `recent_files_section_from_chat` 用同一套回摆，并标回可见 |
| 读取去重 | `tools::read_state` | 同路径、同 `from_line`/`max_lines`、mtime 未变、且上次正文还在上下文里时，`kivai_read_file` 只回一句「没变」，不重发全文（mtime 相等才认）；写/改/补丁工具落盘后显式作废该文件；自动/手动压缩、60 分钟清理、历史裁剪、溢出压缩都会把整张表标 stale（压缩成功后由 `maybe_compact_turn` 统一先标），重新摆进摘要消息的文件再标回可见 |

前缀缓存布局（12-14 起）：`prompt_layout::ORDER` 是唯一顺序表；`is_tail` 为真的四段（`CorrectedMemory`、`DeepMemory`、`DailyMemory`、`ReplayNote`）由 `SystemPrompt::render_split` 分出来、作为请求尾部的一条 system 消息发出，其余按轮稳定的段留在 system 正文。12-22 起 `Environment`、`MemorySnapshot`、`ProjectMemory`、`GitContext`、`HistoryNote`、`LegacyTools` 也归稳定块：头部冻结基线 + 变化时走隐藏追加（见上表），因此 `is_tail` 只剩那四段；尾部塞不下的临时提示（进度核对、收工核对等）仍留在请求尾部。12-27 起会话摘要不再拼进 system prompt 的 Section：它是 `messages[0]` 系统提示之后的独立 `messages[1]` 系统消息，由 `turn::summary_message_text` 统一生成（摘要 + 最近文件 + 归档边界 + 继续指令），自动压缩和下一轮 `build_messages` 逐字共用。

预算：窗口来自接入点声明，缺省 64k；输出预留 = `min(有声明则声明值，否则 max(8k, 窗口×10%), 20k, 窗口/2)`；**压缩阈值** = `窗口 − 输出预留 − min(13k, 有效窗口/4)`，所有自动压缩（每轮模型请求前）共用这一条线；触发判断优先用服务商上一次实测的 `context_tokens` + 之后新增内容估算（换模型/接入点、刚压缩后、无实测值时退回 `(历史估算 + 回放 + 固定开销) × 4/3`）。分配预算：全局输入 = `min(窗口×80%, 窗口−输出预留−安全余量)`，工具子预算 30%，历史配额 = 全局 − 工具；这两份只用于裁剪水位和工具结果预留，不再触发压缩。摘要存在时归档区/活跃区边界和继续指令在 `messages[1]` 摘要消息末尾。

缓存统计：**命中率** = `缓存读取 ÷ 输入`，只看最新一轮回复（消息脚注 + 会话统计「单轮命中率」）；会话级不再把漏命中反推成累计百分比。**会话漏命中**：每次请求 `min(上一请求输入, 本请求输入) − cacheRead`，单次超过 1024 token 才计数。判据集中在 `cache_stats::CacheScan`，agent 循环（`Acc::push_round`）和普通对话（`commands::run_plain`）两条路都按请求喂同一次 `GenStats`。只有**压缩**会重置：自动压缩成功后调 `CacheScan::reset`（基础路径清 `prev_request`），手动持久压缩由 `turn::last_request_seed` 不给种子；普通 prompt 变短（巨轮裁剪、L2 裁剪、基础路摘工具对）照常算漏命中，模型切换也不豁免。12-22 起完成轮只在各自 30k 组预算内分层、不再随新轮跨轮降级，稳定块快照的变化也只追加在历史里，同一归档在两次压缩之间请求逐字只增不改，前缀缓存不会被新轮次改写。「有没有缓存」看读/写字段是否存在（粘性），不看值是否 >0。跨轮基准用上一轮**最后一次请求**的 `context_tokens`。`GenStats` 落 `cache_missed_tokens` / `cache_miss_count` 两个汇总数（`Some(0)` = 比较过没漏，缺字段 = 没参与比较），前端相加显示。另有一行 **Kivai 自算、非服务商口径**的「总体命中率」（内部叫可复用前缀率）：沿用同一条比较链，`base = min(上一请求输入, 本请求输入)`、`hit = min(cacheRead, base)`，落 `cache_base_tokens` / `cache_hit_tokens`，面板显示 `Σhit ÷ Σbase`；新增内容不进分母，压缩时比较链重新起算但历史累计保留（和漏命中一致）。`opening_context_tokens` 已删。

---

## 8. Provider 层

文件：`provider/mod.rs`、`openai.rs`、`ollama.rs`、`anthropic.rs`、`responses.rs`、`compat.rs`、`shape.rs`。

协议四档：`Ollama`、`OpenAi`（Chat Completions）、`Anthropic`（原生 Messages）、`OpenAiResponses`。

| 事项 | 做法 |
|---|---|
| 协议选择 | `probe_order`：Key 以 `sk-ant-` 开头或地址带 `anthropic` 时先试 Anthropic；否则有 Key 走 Ollama → OpenAI → Anthropic，没 Key 只试 Ollama → OpenAI。Responses 与 Chat 共用 `/v1/models`，不在探测顺序里单独出现 |
| 地址 | `normalize_base` 去尾斜杠、剥接口尾巴；`v1_path` 处理已带 `/v1` |
| 消息 | 中立 `ChatMessage`；`compat.rs` 管各协议共用的编码差异，各适配器再转线上形状 |
| 工具声明 | 统一 `{"type":"function","function":{...}}`；Anthropic / Responses 各自转换 |
| 流式 | OpenAI SSE；Ollama NDJSON；Anthropic SSE；Responses 按 `type` 分派的 SSE |
| 工具调用 | `ToolCallAccumulator` 按 `index` 归并，参数只拼字符串，结束时补 id/`{}` |
| 重试 | 仅响应头之前；429 按 `Retry-After`（单次 ≤10 秒、累计 ≤15 秒）、500/502/503/504/529、连接类错误；最多 3 次 |
| 400 兜底 | `shape.rs`：识别协议形状类 400/422，适配层用同一份 canonical 消息重编码一次（思考签名过滤、推理字段回传/去掉、工具配对补全、Responses 参数/回放/输入形状降级）；只降一次，分类 `Other` 不污染能力缓存。另保留 OpenAI 去掉 `stream_options` 再试一次 |
| 超时 | 探测 6 秒；聊天只设 10 秒连接超时，不设整体超时 |

返回统一 `ChatOutcome { text, thinking, stats, tool_calls }`。错误统一经 `error::describe_http` 转人话。

服务商私有字段不写代码特判：`provider_catalog` 按「协议 + 归一化地址」查随包目录（`src-tauri/builtin/providers.json`）。`cacheUsage` 决定从响应 `usage` 的哪个路径读缓存计数；`thinking` 决定 Chat 流式请求怎么**显式打开思考**（目前只支持 `chat_template_kwargs` 里的布尔开关，Agnes 用这个；`Auto`/`Off` 都不发，官方默认就是关）。目录没声明的服务商，请求体一个多余键都不加——未知实现可能把不认识的字段直接 400 掉。接入点能不能显示「推理等级」由 `Endpoint::thinking_supported` 带给前端：协议原生支持，或目录声明过 `thinking`。

---

## 9. 工具系统

### 9.1 抽象

文件：`tools/mod.rs`、`tools/set.rs`、`tools/catalog.rs`、`tools/confirm.rs`、`tools/failure.rs`、`tools/result.rs`。

| 类型 | 作用 |
|---|---|
| `Tool` trait | `name` / `description` / `parameters` / `run` / `needs_confirmation` / `gate` / `is_local` / `required_mode` / `parallel_safe`（同一段只读调用可并发）/ `mutates_files`（跑之前留检查点） |
| `ToolBox` | 一轮可见工具：声明 + 按名查 |
| `ToolList` | 基础路径的固定工具列表 |
| `ToolSet` | 深度路径组合：本地 + MCP + 扩展 + 联网 + 媒体 |
| `ToolCtx` | 工作目录、取消、图片/媒体/产出接收器、应用名单、权限档 |
| `ToolFailure::{Denied, Failed}` | 「没执行」与「执行失败」分开 |
| `Risk` | 工具有多危险，决定确认与展示 |
| `Confirmer` | 问用户的 trait；生产实现是 `FrontendConfirmer` |

`ToolCtx` 提供 `ImageSink` / `MediaSink` / `OutputSink` / `PageSource` / `BrowserControl`，工具不直接碰数据库或 Tauri 窗口。

### 9.2 原生工具名单

注册表：`deep/registry.rs` 的 `static TOOLS`。

| 分组 | 工具 |
|---|---|
| 文件只读 | `kivai_list_dir`、`kivai_read_file`、`kivai_search_files`、`kivai_grep`、`kivai_read_image` |
| 文件写入 | `kivai_write_file`、`kivai_edit_file` |
| 程序 | `kivai_launch_app`、`kivai_open`、`kivai_run_command`、`kivai_command_task`、`kivai_shell` |
| 界面 | `kivai_ui_windows`、`kivai_ui_controls`、`kivai_ui_wait`、`kivai_ui_act` |
| 画面 | `kivai_screenshot`、`kivai_ocr_image`、`kivai_read_page`、`kivai_browser`（完全权限才挂） |
| 产出 | `kivai_output` |
| 动态加入 | `kivai_web_search`、`kivai_web_fetch`、`kivai_generate_image`、`kivai_generate_video`、`kivai_generate_speech`、`kivai_transcribe_audio`、`kivai_skill`、`kivai_skill_draft`、`kivai_extension_doc`、`kivai_load`、`kivai_memory_search`、`kivai_plan`、`kivai_tool_result`、`kivai_relay_*`、`list_subagents` / `spawn_subagent`、MCP 工具、扩展动作 |

限制集中在 `tools::limits`：读 256 KB、列 500 条、搜 200 条 / 访问 20k 项、grep 默认 250 处 / 输出 1500 行 / 128 KB、写 64 KB、批量编辑 1 MB、备份 8 MB、命令输出 64 KB / 120 秒（可到 600 秒）。

`kivai_read_file` 另有 `paths`（一次 8 个、每个 300 行、合计约 7.5k token）、`pages`（PDF 超过 10 页必须给，每次 ≤20 页）和 `attachment`（读附件正文的句柄）三种入参。文档单次 ≤50 MB、抽取正文 ≤4 MB；附件入口仍受 `capture::MAX_FILE_BYTES` 20 MB 约束。

### 9.3 确认与权限

| 概念 | 位置 | 说明 |
|---|---|---|
| 权限档 | `permission.rs` | `ReadOnly < Default < Full`；Full 只在深度设置已激活时生效 |
| 门禁 | `deep/gate.rs` | `Off / NoWorkspace / Broken / Ready`，工具是否有工作目录只看这里 |
| 确认框 | `state.rs` + `deep/commands.rs` | 待确认表 `Mutex<HashMap<String, PendingConfirm>>`，可同时挂多个；取消/5 分钟超时都按拒绝 |
| 本轮自动放行 | `AppState.auto_approve` | 按会话一张表（`Arc<AtomicBool>`），`begin_generation` 每轮重置，不落库 |
| 跨轮放行 | `mcp.json permissions.allow` | 只有 MCP 工具可持久化 |
| 确认策略 | `deep/extension/policy.rs` | 清单哈希 + 授权 + 开关 + 未暂停才生效，仅决定「问不问」 |
| 能力授权 | `deep/extension/capability.rs` | 扩展能碰宿主哪些能力，第 2 层 |

Full 只去掉「确认」和「工作目录包含」；程序白/黑名单、扩展能力、`user_asked`、路径规范化、`mcp.json` 保护、UAC 都还在。

### 9.4 按需加载

`tools/catalog.rs` + `deep/tools/load.rs` + `deep/registry.rs`：

- 工具分 `core`（常驻）与若干组；
- 每会话一份 `ActivationState`：已加载组在会话内保留，但档位/配置变化时整体清空（`clear_groups`），压缩/清空消息/删会话/改接入点时按会话清，每轮还会用 `retain_active` 剔除当前不再 eligible 的组；
- 开关打开后分两档：**自动**（默认）在工具声明超过上下文窗口的 10% 或工具数到 20 时才启用，**完全**始终启用；启用时模型只能看到 core，`kivai_load` 把组 schema 装进本轮请求并记入会话；单会话同时最多加载 20 组（`MAX_ACTIVE_GROUPS`）。

---

## 10. 深度设置目录：`src-tauri/src/deep/`。

| 文件 | 职责 |
|---|---|
| `mod.rs` | 与基础功能的边界说明、开关、设置 |
| `commands.rs` | 深度一轮的命令入口、确认框、扩展窗口与设置类命令 |
| `gate.rs` | 唯一门禁，产出 `Access` |
| `project.rs` | 项目 = 目录 + 一组会话；项目会话只认项目目录 |
| `prompt.rs` | 按门禁分支拼深度提示词、工具结果 `<result>` 包裹规则 |
| `registry.rs` | 原生工具静态名单与动态挂载开关 |
| `settings.rs` | 深度开关、工作目录、做梦开关（存 `meta`） |
| `policy.rs` / `confirm.rs` / `paths.rs` | 兼容层，实际实现已搬到 `tools` / `workspace` |
| `agent.rs` | 兼容层：agent 循环已搬到中立的 `crate::agent` |
| `background.rs` | 后台命令：起进程后放它跑，回头用 `kivai_command_task`（action=output/stop）取输出或停掉 |
| `checkpoints.rs` | 内容寻址的检查点：会改文件的工具调用之前整份记下工作目录，可回滚 |
| `git_context.rs` | 每条用户消息开始时读一眼工作目录的 `git status`，防止模型凭旧记忆改文件 |
| `plan.rs` | 计划运行时：读写 `plans`、请求尾注入、收尾核对、任务看板查询 |
| `verify.rs` | 收工自动验证：`cargo check` / `tsc --noEmit`，失败回灌 |
| `skills.rs` / `skill_*.rs` | 技能索引、草稿、导入、归档、评审、Curator 状态 |
| `curator.rs` | 技能维护：标记过期；用户打开自动归档后才归档 |
| `off_reply.rs` | 基础路径回复末尾的能力说明 |
| `output.rs` | 交付物唯一登记处与打开：`outputs` 表是消息结果区和产出面板的唯一来源；一轮最多 20 件草稿（同路径覆盖、落库时复核文件还在）；`kivai_output` 路径必须在工作目录内且过可执行/脚本拦截 |
| `flush.rs` | 日常行上的 `update` / `delete` / `dedupe` / `promote` 标记立即落到深度层（`add` 已不是标记） |
| `dream.rs` | 未晋升日常行 → `chunk` / `fact` 的向量 ETL（按 `kind` 分簇），以及深度层确定性维护 |
| `launch.rs` / `program.rs` | 开始菜单程序定位、裸程序名 → exe |
| `guard.rs` | 写 `mcp.json` 前的守卫 |
| `skip_dirs.rs` | 扫描/验证时跳过哪些目录 |
| `tools/` | 原生工具实现（含 `plan.rs`、`memory.rs`、`archive`、`relay.rs`） |
| `supervisor/` | 子 Agent 定义、后台运行、工具 `list_subagents` / `spawn_subagent`、结果回灌 |
| `extension/` | 扩展运行时、管理器、窗口宿主、授权、策略 |
| `mcp/` | MCP 客户端、传输、配置、管理窗口后端 |

门禁顺序（`gate::check`）：

1. 项目会话且深度设置未激活 → `Off`；
2. 没有工作目录 → `NoWorkspace`；
3. 目录打不开 → `Broken { path, source }`；
4. 可用 → `Ready(Workspace)`。

只有 `Ready` 带本机工具。提示词、工具表、错误文案都从同一个 `Access` 出。

---

## 11. 扩展系统

格式权威文档：`docs/extension-format.md`；schema：`docs/extension.schema.json`。

### 11.1 包形态

```text
ExtensionTool/<id>/extension.json + ui/
ExtensionPlugin/<id>/extension.json
```

安装目录、数据目录 `extensions/`、外部关联目录都是这个形状。技能导入（`SkillImportDialog`）可把文件夹或 zip 导入到项目自己的 `.kivai/skills` 或全局 `skills/`（技能，不是扩展包）。

`ocr-pack.zip`、`tts-pack.zip`、`voice-pack.zip` 是随 Release 附件单独发布的**独立外部扩展包**：解压后仍是 `ExtensionPlugin/<id>/` 包，不进入安装目录或安装包，与 Kivai 本体分开发布，每个包内有自己的 README。其中 `tts-pack` 里的 `kivai_tts_moss_nano/voices/` 是用户本机的个人克隆音色数据，不随发布包提供。

- **工具**：有 `ui`，双击开窗；静态页跑在 `sandbox="allow-scripts"` iframe。
- **插件**：声明式，无 UI；提供动作、能力、策略、MCP 服务器、语音模型。
- `built_in` 只决定界面能否修改，**不参与运行时判据**。内置与用户包同权。

### 11.2 发现优先级

`deep/extension/discovery.rs::discover`：

```text
外部关联 > 全局扩展目录（数据目录 extensions/） > 安装目录
```

两个扫描根都是全局范围，不随工作目录/项目变化。同 id 只加载优先级最高的一份；其余记入 `shadowed`。同一个根里出现重复 id（如 `ExtensionTool/x` 与 `ExtensionPlugin/x`）是错误，两份都不加载。

### 11.3 运行时管线

| 阶段 | 文件 | 做什么 |
|---|---|---|
| 解析校验 | `manifest.rs` | `Raw*` → 强类型；`deny_unknown_fields` + 值域/长度/路径校验 |
| 发现 | `discovery.rs` | 扫外部关联 + 两个全局根，解析 `extension.json` |
| 能力 | `capability.rs` | 请求集 = 清单声明 ∪ 动作推断；授权行决定能否用 |
| 开关 | `store.rs` | 插件开关真值在库；无行时用 `default_enabled` |
| 可见性 | `visibility.rs` | `expose` 且用户开关打开，动作才进模型工具表 |
| 组装 | `runtime.rs` | 门禁 Ready 后加载、过滤动作、生成 `ToolSet` |
| 执行 | `action.rs` | 声明式动作适配成 `Tool`；风险/确认/限额来自清单 |
| 窗口 | `host.rs` | `kivai-ext://` 协议、宿主页、iframe 桥、窗口命令 |
| 策略 | `policy.rs` | 自动放行哪些确认框；只改「问不问」 |
| 外观 | `appearance.rs` | 主窗口背景/字体，扩展工具上传与应用 |
| 创作 | `authoring.rs` | `/et`、`/ep` 让模型写扩展包 |
| 内置配置 | `builtin_config.rs` | `builtin-modules.json`，只由出包流程铺设 |
| 默认标题栏 | `titlebar_default.rs` | 全新安装时读取并播种 `builtin-titlebar.json` |

### 11.4 扩展动作

`exec` 类型：`file_read`、`file_write`、`http`、`native`、`run`。

- `native` 只能转发到白名单原生工具；
- `run` 仍受程序白名单、确认、超时和输出上限约束；
- 写文件仍过 `workspace`，写 `mcp.json` 仍过 `guard`；
- HTTP 仍受 https/回环、域名、长度、超时限制。

### 11.5 UI 桥

- 宿主页：`src/extension-host.ts`（独立 Vite 入口）。
- iframe 里只有注入的 `window.kivai`；消息由 `lib/extension-bridge.ts` 逐字段校验后转 Tauri 命令。
- 扩展内容一律 `textContent`，不拼 HTML。
- `ui.host = window | embedded`：独立窗口或侧栏内嵌工具进程。
- 两种形态共用同一份桥和动作执行，差别只在确认框、标题、关闭收尾。
- `ui.mode = html | terminal | browser`：`html` 是包自己的页面；`terminal` / `browser` 是宿主自己画的界面，**只留给安装目录里的内置包**，且必须 `ui.host = embedded`、不能声明 `actions`。违反时报 `EXT_UI_MODE_RESERVED` / `EXT_UI_ACTIONS_FORBIDDEN`，整包不加载。

---

## 12. MCP

目录：`src-tauri/src/deep/mcp/`。

| 文件 | 职责 |
|---|---|
| `mod.rs` | 模块声明与对外导出 |
| `config.rs` | `mcp.json` 读写、校验、原子写、受保护字段守卫 |
| `protocol.rs` | JSON-RPC 线上形状：initialize / tools / prompts |
| `transport.rs` | 传输抽象 |
| `stdio.rs` | 长驻子进程，一行一条 JSON-RPC |
| `http.rs` | Streamable HTTP：JSON 或 SSE |
| `client.rs` | 单台服务器：连接、列工具、调工具、提示词、断开 |
| `servers.rs` | 一轮要连的服务器：云端来自 `mcp.json`，本地来自已启用插件 |
| `pool.rs` | 并行连接；单台失败不影响其他 |
| `tool.rs` | MCP 工具包装成 `Tool`；默认每次确认，可持久化放行 |
| `manage.rs` | 「MCP 服务器」窗口后端；按窗口校验 `mcp.manage` |
| `prompt.rs` | 主窗口 MCP 提示词，只读，不进 agent 循环 |

约束：

- `mcp.json` 是唯一真值，界面只是编辑器。
- 每台服务器有自己的启停开关：云端看 `mcp.json` 里那一行的 `enabled`，本地看插件卡开关；没有另外的总开关。
- 工具不能改 `permissions.allow`、`localServers`，也不能新增或重新打开服务器（可以关掉或删掉）。
- 本地 MCP 插件首次启用需确认，绑定包根与命令哈希。
- MCP 工具与本地工具并列，不共享工作目录白名单；MCP 源码目录作为额外根加入 `Workspace`。

---

## 13. 辅助子系统

### 13.1 联网 `web/`

| 文件 | 职责 |
|---|---|
| `mod.rs` | `WebRuntime`、预检索 `prestep`、提炼、注入上下文 |
| `provider/` | 两个槽位：搜索 / 抓取；Bing、直连、DeepSeek、Tavily、Brave、Firecrawl、Jina、SearXNG、自定义 |
| `search.rs` | Bing RSS 搜索 |
| `fetch.rs` | 抓网页转正文；手动重定向，每跳重新过 SSRF |
| `guard.rs` | 只许 http/https、公网、无凭据；DNS 每个 IP 都检查 |
| `extract.rs` | 小模型把正文压成要点 |
| `decide.rs` | 模型判断「这句要不要联网」，关键词只粗筛 |
| `budget.rs` | 软提醒 4 搜/8 抓，硬上限 12/24 |
| `cache.rs` | 进程内 15 分钟、200 条、24 MB |
| `settings.rs` | 提炼模型配置 |
| `tools.rs` | `kivai_web_search` / `kivai_web_fetch` |
| `commands.rs` | 联网配置/状态/搜索测试等 Tauri 命令 |

两条路：基础对话的预检索/工具循环；深度设置的工具循环。底层只有一份。

### 13.2 媒体 `media/`

- `mod.rs`：模块声明与媒体子模块导出。
- `settings.rs`：图像/视频/语音识别模型配置，除 Ollama 原生外任何已有接入点都可选（`allows_media`）；配音提供方/音色配置已挪到 `speech::config`；媒体根（`meta.media_root`）也在这里。
- `runtime.rs`：一轮可用媒体能力；配置不完整时工具根本不出现；生成结果按 `<媒体根>/images|videos|audio/<会话 id>/` 落盘。
- `tools.rs`：`kivai_generate_image` / `kivai_generate_video` / `kivai_generate_speech`。视频和配音有 `deliver` 参数（默认 `false`）：模型标 `deliver: true` 的最终成品才登记为交付物、出现在聊天结果区和产出面板；中间稿、重试候选不标，只在工具记录里。图像生成没有这个开关，图片本体走 `message_images` 直接显示，artifact 以 `deliver: true` 留给定位按钮用。
- `provider.rs`：图像生成（Agnes 扩展形状 + OpenAI 通用）。
- `video.rs`：异步视频任务的公共管道：提交 → 轮询 → 下载。
- `video_api.rs`：视频接口适配器，只描述一家服务商的提交地址、轮询候选形状和结果地址藏在哪；`models.yml` 可用 `videoApi` 指定，未写时按模型名/域名推断，认不出来走通用适配器。换候选形状不重新提交、不重复计费。
- `storage.rs`：媒体落点与边界——默认目录；用户指定 `output_dir` 时，发付费请求前只判边界（仅可查看拒绝、默认权限限项目/工作目录、完全权限放开），运行前建目录并试写，失败回落默认目录且不登记产出；删会话只删默认目录里的文件，外部位置的文件是产出，不跟着会话走。文件名永远由 Kivai 生成。
- `speech.rs`：云端配音（TTS）接口：OpenAI 兼容 `POST /v1/audio/speech` 与 DashScope 原生两种协议；OpenAI 兼容上限 2000 字、DashScope 600 字，支持 mp3 / wav，Qwen-Audio TTS 支持 0.5–2.0 语速。本地配音插件经 `speech/` 的 `SpeechHub` 接入，云端与本地一次只走一个提供方。
- `commands.rs`：媒体根的读取/切换命令。
- 生成图只给用户看，不回灌纯文本模型。

### 13.3 语音 `voice/`

| 文件 | 职责 |
|---|---|
| `mod.rs` | 状态机、提供方选择、命令、事件 |
| `audio.rs` | cpal 录音，16 kHz 单声道，30 秒，只进内存 |
| `engine.rs` | 引擎注册表，v1 只有 `sensevoice` |
| `sensevoice.rs` | ONNX fbank/LFR/CMVN/CTC 解码 |
| `cloud.rs` | 云端整段转写：OpenAI / DashScope |
| `realtime.rs` | 云端实时 WebSocket PCM |
| `report.rs` | 音频客观数据（峰值/RMS/削波/底噪/静音/语速估算）、语音标签与转写报告、≤30 秒切段 |
| `file_audio.rs` | 文件转写用的 WAV 解析（PCM/浮点），上限 200 MB、10 分钟 |
| `file_transcribe.rs` | `kivai_transcribe_audio` 的文件转写后端，按提供方走本地或云端 |

本地语音是普通用户插件（`built_in=false`），受深度设置与 `voice.input` 授权约束；云端是宿主级提供方，不走进授权，只看是否配置语音模型。文件转写（`kivai_transcribe_audio`）与语音输入共用同一套提供方选择（`active_service`），但不受语音输入主开关影响，也不受 30 秒录音上限约束（音频文件可到 10 分钟，按 ≤30 秒切段转写）。

### 13.4 浏览器与终端

| 子系统 | 模型通道 | 关键约束 |
|---|---|---|
| `browser/` | 只读当前页（用户明确要求时）；完全权限可导航/切标签 | 点击/输入/脚本永不开放；命令只接主窗口；不持锁调窗口 API |
| `terminal/` | **无** | 只在主窗口、只认内置终端进程；数据按 base64 字节传 |

### 13.5 记忆与向量

**先分清两条通道。**「攒够 30 条才做梦」约束的是**没有操作标记**的普通日常；带操作标记的日常行（承运行）不计入这个数，`update` / `delete` / `dedupe` / `promote` 在深度设置已激活且梦境开着时每轮整理后由 `flush` 立即处理。

| | 普通日常：经历 | 普通日常：事实 | 带标记的日常（承运） |
|---|---|---|---|
| 判据 | `mark IS NULL AND kind = 'chunk'` | `mark IS NULL AND kind = 'fact'` | `mark` 为 `update` / `delete` / `dedupe` / `promote` |
| 来源 | 模型 `none`、普通日常合并 | 模型 general `add` | 模型对注入的 `D#` 做改/删/合并，或把 `[chunk]` 中的稳定信息用 `promote` 晋升为 fact（可带 `fact_target`） |
| 触发 | 攒够 30 条才做 ETL（更正、上批没清完、保留期到期会提前） | 同左，跟经历一起等批次 | 深度设置已激活且梦境开着时每轮 `flush`；任一未满足时这一轮不收，也不排队 |
| 结果 | 聚簇后并入深度 `chunk` 或新建 `chunk` | 聚簇后并入深度 `fact` 或新建 `fact` | 改/删/合并目标深度条目，或取代旧 chunk / 按 `fact_target` 替换或新建 fact；处理完承运行删除 |

- **日常行的 `kind` 就是深度层的归属标签**：`fact` 和 `chunk` 都是普通日常行，面板可见可改，唯一区别是 `kind`；ETL 按 `kind` 分别聚簇，事实和片段永远不会合成同一条深度条目。
- **general `add` 不再直接写深度层**：它先落成一条普通 `kind = fact` 日常行，晋升后日常行保留（和 chunk 的来源行一样）。深度事实和片段一样带向量、参与语义检索。
- **深度侧删改只在深度设置已激活且梦境开着时接受**：做梦关着时抽取提示词不给 `D#` 清单，general 的 `update` / `delete` / `dedupe` / `promote` 一律不收、不写标记排队（模型硬要输出时，`update` / `dedupe` 的新说法降级成日常候选，`delete` 丢弃，`promote` 降级成普通 `kind = fact` 日常行，均计入 `dropped_ops`）；`add` 仍可用（落日常层）。深度设置未激活时同样不收深度操作，日常记忆整理照旧。措辞上「封存」只留给深度设置未激活，梦境关着叫「长期记忆只读」。
- **日常层不受这条限制**：面板手动改/删普通日常行、自动清理照旧。
- **面板修改已晋升的日常行**：写 `manual_edit_at`，下一轮 `apply_manual_edits` 同步到深度层；深度 fact 原地替换（不新建），`promoted_at` 保持，日常行继续留着。
- **面板删除已晋升的日常行**：`promoted_at` 不为空、且深度设置已激活、梦境开着时，沿 `memory_links` 找到链接的深度条目并**字面删除**（即便被其他日常行共享），再删日常行并清掉相关链接；没晋升或任一未满足时只删日常行，不排队。批量清理按每行同一规则，不加确认框。
- **注入资格**：日常注入只取 `promoted_at IS NULL` 的行；晋升后由深度层负责召回，不再重复注入。
- **chunk 修正和 fact 修正走同一套逻辑**：同一个 `update` 入口、同一套快照核对/失败重试/降级规则，只有落库方式不同——fact 原地替换；chunk 因为老来源链接指向旧文，新建一条 chunk、旧的标 `superseded`、关联边改挂到新条目。
- **用户更正已沉淀的日常记忆**（`correct`）是另一条立即通道：置 `correction_pending`，做梦绕过 30 条门槛立刻传播（仍受失败退避），同样按目标 fact/chunk 分别处理。
- 30 条计数、ETL 取批、更正传播和注入都只碰 `mark IS NULL`；注入再叠 `promoted_at IS NULL`。面板和手动改/删也只认普通行，承运行不可见。
- 升级时旧版 `mark = 'add'` 的日常行一次性改成普通 `kind = 'fact'` 行（`db::migrate`）；没有日常来源的存量深度 fact 不回填。

- `embedding.rs`：配置解析、批量调用、L2 归一化、余弦。
- `embedding/builtin.rs`：内置 `bge-small-zh-v1.5` int8 ONNX，纯 CPU，随包分发。
- `memory.rs`：用当前会话模型从对话里提炼日常记忆。模型可以把稳定事实记为 `add`（落成普通 `kind = fact` 日常行，不再直接写深度层），可以对这一轮注入的 `D#` 打 `update` / `delete` / `dedupe` / `promote`（并附正文快照；`promote` 只针对 `[chunk]`，可带 `fact_target` 指向同槽位的 `[fact]`；做梦关着时这些不收）；`add` / `update` / `promote` 还可以用 `relate` 声明最多 2 条关联。带标记的行不参与日常召回和 ETL；召回失败和丢弃都会显式提示。再次抽到同一条同 kind 的日常记忆时，正文按深度层的合并规则合并（上限 120 字），清掉 `promoted_at` 并标 `embedding_stale`，让它重新进入 ETL；没有可合并的新内容才只累加命中。
- `deep/flush.rs`：只在深度设置已激活且梦境开着时，每轮整理后立即处理标记：普通标记按 `delete → update → dedupe → add`（历史兼容）落定，随后 `promote` 单独一趟，按最终状态找要取代的 chunk、要替换或新建的 fact；深度设置未激活或梦境关着时这一轮不收深度标记，取消激活前遗留的标记留到重新激活后由 `catch_up_after_enable` 处理。深度写入和日常行删除在同一个事务里完成；目标快照对不上时，`update` / `dedupe` 降级成普通日常，`delete` 放弃，`promote` 仍写入事实但不取代/不替换旧条目，绝不按过期指令覆盖。临时失败保留标记重试，累计 5 次后按操作类型降级/放弃（`delete` 删日常行，`promote` 改成普通日常 fact 等 ETL，其余退回普通日常），并写入 `dreams` 的 `flush` 阶段。
- `deep/dream.rs`：未晋升的日常行（`promoted_at IS NULL AND mark IS NULL`）按 `kind` 分别聚簇、走向量 ETL：并入最近的同 kind 深度条目或新建，同时记录 `memory_links` 来源并写 `promoted_at`。维护仍是确定性的：近邻合并、到期归档、过期删除、stale 向量补算；面板改过（`manual_edit_at`）的已晋升行在 ETL 里同步进对应深度 fact/chunk；合并或更正取代时，关联边改挂到幸存者。
- 日常注入仍是 30 条 / 800 字符，深度注入仍是 1200 字符；带标记行和已晋升行不注入。深度事实常驻层（≤40 条 / 1200 字）之外，模型可调 `kivai_memory_search` 按需检索 fact 和 chunk，两者都走向量与关键词打分。追问句（当前句不超过 12 字，或以「那/这/它/继续/刚才/所以/为什么/怎么」等开头）会把上一条用户消息截到 120 字拼进召回查询，只影响关键词/FTS，查询向量仍用当前句。深度层超出预算时跳过当前条目、继续尝试后面的条目，不会因为一条过长就放弃整层；冷层关键词检索按 5 倍过采样后再打分截断，`embedding_stale` 的条目本轮不走向量缓存。
- 直接召回后若剩余预算不少于 40 字，从本轮注入条目的 `related` 邻居里补最多 3 条、240 字；严格一跳、只取 active，不挤掉直接命中，补进来的条目照常计入召回反馈。召回反馈按「条目被拼进上下文」计一次，不判断回复里是否真的用到；提示词回退到常规工具说明时直接复用本轮 `TurnContext::injected_deep` 重建，不重新召回，避免重复计反馈和丢掉查询向量。
- `memory_relations` 只有无向 `related`：每条操作最多声明 2 条，每条记忆最多 4 条边（合并改挂不受这个上限约束）。删除时清两端，合并/取代/更新时改挂。明确不做知识图谱、多跳、自动抽边、关系 UI、存量回填，也不在日常层建边。
- `project_docs.rs`：目录根 `KIVAI.md` / `AGENTS.md`，按目录缓存，单文件 16 KB。

### 13.6 图片与附件

- `capture.rs`：窗口截图、图片解码、缩放、缩略图；模型副本长边 1568，原图另存。
- `attachment.rs`：文件选择/拖拽/粘贴三个入口；按**内容**判断：图片 → `capture` 同一条链路；否则认文档（PDF/PPTX/DOCX 在本地抽文字）或常见编码的文本（UTF-8 / GBK / Big5 / Shift_JIS 等，`text_encoding.rs` 自动识别）。最多 8 个；源文件统一 20 MB，纯文本另限 2 MB；文档抽取后和文本一样按 20 万字符截断，截断时明说。
- **文本/文档附件跟着深度设置**：正文不再是直接塞进上下文，而是入库 + 引用，由 `kivai_read_file(attachment=…)` 按需取；深度设置未激活时在添加这一步就拒绝（图片不受影响），不抽取、不落库。
- 回放：只有最新一条带附件的用户消息发全文/原图；更早的只留开头和图片说明。
- 上下文里的工具图片是滑动窗口：最多同时带 12 张、24 MB；再新的图照收，更早的换成文字占位（不拒收新图）。生成图不进上下文，一轮最多 12 张、24 MB。token 估算每张 1500。

### 13.7 其他

| 文件 | 职责 |
|---|---|
| `chat_capability.rs` | 记录「该模型不能聊天」，避免每轮重撞同一个 400；进程内缓存，10 分钟 TTL、最多 32 条（按协议+地址+模型），重启即清，不落库 |
| `ops.rs` | 按 `op_id` 去重；超时/取消/崩溃记 `unknown`，不自动重试 |
| `tray.rs` | 生成中托盘橙点；RAII 计数 |
| `notify.rs` | 轮次全部结束时的 Windows 通知；整个应用不在前台才发，成功/失败混合时只按成功轮数说话 |

---

## 14. 前端数据流

1. 组件调 `lib/ipc.ts` 的 `api.*`；参数名用 camelCase（Tauri 自动映射到 Rust snake_case）。
2. 长任务通过 `Channel` 收 `StreamEvent`；`App.tsx` 用 `lib/streamEvents.ts` 的共享纯逻辑分发给消息气泡、工具轨迹、确认框。浮窗不直接调生成命令，只通过 `lib/chatBridge.ts` 的全局事件与主窗口联动。
3. `App.tsx` 持有全局状态，面板通过 props 拿数据与回调；没有引入额外状态库。`FloatChat.tsx` 自己只维护当前会话视图和输入态，会话账本与操作都在主窗口。
4. 主题：
   - `lib/preferences.ts` 存主题、字号、快捷键；
   - `<html>` 上挂 CSS 变量；`lib/appearance.ts::applyAppearance` 统一应用背景/遮罩/字体（主窗口与浮窗共用）；
   - 主窗口主题变化通过 `EV_THEME_CHANGED` 让浮窗跟随；
   - `lib/theme-bridge.ts` 向工具窗口/iframe 推快照。
5. 工具窗口：
   - `extension-host.ts` 画标题栏、装 iframe、转发 `window.kivai`；
   - 内嵌工具用 `ToolViewHost.tsx`，共用 `extension-bridge.ts`。
6. 类型：`src/types.ts` 与 `domain.rs` 一一对应，改一边必须改另一边。

### 14.1 界面结构、视图与外观分层

- **主区一次只摆一屏**。会话（含内嵌工具）、技能、子 Agent 三者互斥：`mainCovered = toolActive || skillView !== null || agentCovered` 时，对话层整层 `invisible + inert` 藏掉。不能指望面板不透明——外观带背景图时 canvas 只盖 0.82，光靠面板挡不住会话正文。
- **模块点的是落点**（`App.tsx` 的 `enterSessionModule` / `enterSkillsModule` / `enterAgentsModule`）：点工具栏模块回到该模块自己上次那一屏，不再收起左栏；落点记忆只在运行期（`skillLandingRef` / `agentLandingRef`），退出即丢。技能落点顺序：上次那一屏 → 筛选后左栏第一个（在用 → 归档 → 待审核）→ 新建技能页；子 Agent 同理。扩展工具窗口只改主区、不改左栏面孔，不算落点。
- **视图历史只留一层前后对**，不做栈。`MainView` = 会话 + 内嵌工具 + 技能/子 Agent 那一屏 + `face`（左栏面孔）；`sameView` 拿它比较，`restoreView` 连左栏一起还原。推不出面孔的情况（编辑器返回后的对话、工具窗口）靠显式 `face` 记准。
- **窗口标题栏高度**：主窗口无系统边框、整条标题栏自绘（`components/TitleBar.tsx`），高 **36px**（`h-9`，2026-12-23 从 40px 收紧 4px）；里面的导航/菜单/窗口按钮都是 `h-full` 自动居中，改高度只动根节点这一处。独立工具窗口的宿主标题栏也是 36px（`extension-host.css`），小浮窗标题栏是 40px（`FloatChat.tsx`），三处各自独立、不联动。
- **会话标题行**（`App.tsx` 的 AI 交互区头部，2026-12-21 定）：左右两格都是 `flex-1 basis-0`，宽度永远相等，标题靠这个居中、不会被两侧内容挤偏。左格最左是「新建会话」图标按钮（和侧栏 `+ 新会话`、`Ctrl+N`、`/new` 走同一个 `newSession()`），项目会话时项目徽标贴着标题左侧、在左格内右对齐并在左格里截断（`data-tip` 显示完整路径）。右格从右到左是会话操作 `···` 菜单（置顶/取消置顶、重命名、删除；空白会话和已归档只读会话不给入口）、「在对话浮窗中打开」按钮（有当前会话就显示；先记 `floatSessionRef`，避免浮窗还没加载完时空白会话被误收）、已归档时的「已归档 · 只读」徽标。上下内边距不对称（`pt-[9.5px] pb-[2.5px]`），让标题离 36px 标题栏和离下方「计划」文字的视觉间距相等，整行总高不变。
- **过程头与步骤时间线**（`components/MessageView.tsx` + `lib/toolSteps.ts`，2026-12-23）：每一轮只有一个可折叠过程头，默认收起，只报当前状态（「正在思考…」「正在读取 ……」「等你确认 · …」「正在准备 · ……」）；运行中实时计时，完成后显示「已完成，用时 …」，失败/停止显示「处理失败」「已停止」（这两种强制展开、不能收起），下面汇总「N 次工具调用 · M 轮」（模型请求数取自 `turnMeta.rounds`，老消息没有就不显示）。展开后思考与工具按 `segments` 的真实顺序排成一条时间线，连续同类调用合成一组（次级汇总默认收起）；单步点开看参数、完整输出、错误和 diff。工具名经 `describeTool` 翻成中文步骤标题，MCP 归「MCP 工具」、扩展动作归「扩展插件」，认不出的自定义工具才原样显示名字。失败/停止状态住在这里，不再单独弹停止/报错气泡。
- **小对话浮窗界面**（`components/FloatChat.tsx`）：主对话的简化版——只有消息 + 发送/停止 + 流式输出，没有模型选择器、推理等级、计划条和语音通话。标题行（40px、可拖拽）左边是窗口图钉（窗口始终置顶，和会话置顶无关；每次从主窗口重新打开会恢复默认置顶）和新建会话，右边是退出对话浮窗、在主窗口中打开、会话操作；不含最前面的最小化按钮。工具确认框用紧凑版 `ConfirmDialog` 在浮窗内弹，关闭/切换前先按拒绝结掉挂着的确认并中断本轮。
- **外观分层**（`src/index.css`）：背景图在 `#kivai-backdrop`（z-index: -1），一级区域用 `data-surface` 角色（`canvas` / `panel` / `chrome` / `raised` / `sheet` / `cover` / `tint` / `glass`）各铺**一层**半透明；嵌套的整屏界面必须 `data-surface="none"` + `bg-canvas`（没有外观时 canvas 仍是实色），叠两层半透明会把背景图闷死。
- **浮层不用原生 `<select>`**：系统弹层和主题是两套风格。点击浮层统一用 `components/PopMenu.tsx`（鼠标移出收起）；贴在按钮上、可能被滚动容器裁掉的用 portal + fixed（参照 `ModelPicker.tsx`），左右夹回视口、下面放不下时向上翻。
- **各屏底部操作条**在滚动区外固定、和正文同宽居中，按钮组右对齐、主操作最右；表单短时内容框跟内容走，不撑满可用高度。

---

## 15. 安全不变量

改代码时不能破坏这些：

1. 文件读写只经过 `Workspace::inside`；先 canonicalize，再按 `Path::starts_with` 比。
2. `Full` 不等于绕过硬边界：程序名单、窗口要求、扩展能力、页面 `user_asked`、`mcp.json` 保护都还在。
3. 工具声明与执行前各核一次 `required_mode`。
4. 「拒绝」和「失败」必须是两种 `ToolFailure`。
5. 取消和确认超时都按拒绝处理，绝不静默放行。
6. 数据库锁不跨 `.await`；工具/agent 不直接拿 `AppState`。
7. 模型给的一切路径、URL、工具名都不可信；URL 每跳重定向重新过 SSRF。
8. 扩展内容只当纯文本；iframe 只给 `allow-scripts`。
9. 内置包与用户包同权；`built_in` 在运行时只有一处判据：`ui.mode = "terminal" | "browser"` 只留给安装目录里的内置包（`EXT_UI_MODE_RESERVED`）。除此之外内置只影响界面能否修改，不参与授权、确认和能力判断。
10. 历史回放不能制造假工具结果；assistant(tool_calls) 后必须回完全部 tool 消息。
11. API Key 明文只在 Rust 内存和请求里出现，前端只拿 `hasApiKey`。
12. 工具写 `mcp.json` 必须过 `guard`，且不能改受保护字段。

---

## 16. 构建、测试与出包

### 16.1 命令

```bash
npm install                 # 前端依赖
npm run dev                 # 只起 Vite；tauri dev 的 beforeDevCommand 会先复制内置包再调它
npm run build               # tsc + vite build（两个入口）
node scripts/copy-builtin.mjs
npm run tauri build         # 出 exe + NSIS 安装包
```

- `tauri.conf.json` 的 `beforeBuildCommand` 已包含 `npm run build && node scripts/copy-builtin.mjs`。
- `bundle.resources` 把内置包、模块清单、标题栏、embedding、docs 映射进安装包。
- `build.rs` 嵌入 Windows manifest 和图标资源。

### 16.2 测试

```bash
cargo check
cargo test --lib
npx tsc --noEmit
```

- `live_tests.rs` 默认 `#[ignore]`，需要真实服务时手动跑。
- 常用覆盖点：workspace 路径、消息顺序、工具确认、扩展清单、MCP 配置、上下文裁剪、provider 工具调用累积。

### 16.3 出包纪律

- 本地可自行编写出包脚本（只本地使用，不入库）；脚本若含中文必须是 **GBK + CRLF**。
- 典型流程是：先结束 `Kivai.exe`，再 `npm run tauri build`，最后启动新 exe。
- 前端改动也要重编，因为 `dist/` 被嵌进 exe。
- `cargo` 不在 PATH 时用 `%USERPROFILE%\.cargo\bin\cargo.exe`。

---

## 17. 常见改动入口

| 要改什么 | 改哪里 |
|---|---|
| 新增 Tauri 命令 | `commands.rs` 或对应子系统；在 `lib.rs` 的 `generate_handler!` 注册；`src/lib/ipc.ts` 加封装 |
| 新增原生工具 | `deep/tools/xxx.rs` 实现 `Tool`；`deep/registry.rs::TOOLS` 加一行；必要时加 `ToolCtx` 通道 |
| 新增联网服务商 | `web/provider/` 实现 `SearchProvider` / `FetchProvider`；`PROVIDERS` 注册；设置面板加选项 |
| 新增接入协议 | `domain::Protocol` + `provider/` 分支 + 探测；前端类型同步 |
| 新增数据库列 | `db.rs::SCHEMA` 和 `migrate` 两处都改；`domain.rs` / `types.ts` 同步 |
| 新增扩展能力 | `manifest.rs::Capability`、校验、`capability.rs`、提示词模板、schema、文档、前端同一轮全改 |
| 新增扩展动作类型 | `manifest.rs::Exec`、`action.rs` 执行、确认/限额、文档与 schema |
| 新增 MCP 传输 | `deep/mcp/transport.rs` + `client.rs` 装配 |
| 新增记忆策略 | `memory.rs`、`deep/flush.rs`、`deep/dream.rs`、`embedding.rs` |
| 新增设置项 | `meta` 表键 + `deep/settings.rs` 或 `media/settings.rs`；命令回完整状态；`SettingsDialog.tsx` |
| 新增前端面板 | `App.tsx` 状态 + `components/`；需要后端数据就加命令与 IPC |
| 新增文档格式 | `document/mod.rs` 的 `detect_*` / 抽取分支，必要时加 `pdf.rs` / `ooxml.rs` 同级的解析器；附件和 `kivai_read_file` 自动生效 |
| 新增视频接口形状 | `media/video_api.rs` 加适配器；`models.yml` 里用 `videoApi` 显式指定，推断规则只作兜底 |
| 新增点击浮层 | 统一用 `components/PopMenu.tsx`；贴按钮定位、可能被滚动容器裁掉的照 `ModelPicker.tsx` 走 portal + fixed |
| 改标题栏高度 | 主窗口只改 `components/TitleBar.tsx` 根节点的 `h-9`；工具窗口改 `extension-host.css` 的 `.titlebar`；小浮窗改 `FloatChat.tsx` 自己的标题栏（三处不联动） |
| 改工具调用显示文案 | `src/lib/toolSteps.ts` 的 `describeTool`；时间线分组与折叠在 `components/MessageView.tsx` |
| 加主窗口↔浮窗同步事件 | 常量与收发在 `src/lib/chatBridge.ts`；浮窗侧状态在 `FloatChat.tsx`，主窗口侧接线在 `App.tsx` |
| 改交付物登记 | `deep/output.rs`（唯一登记处）与 `deep/tools/output.rs`；媒体工具看 `media/tools.rs` 的 `deliver` 参数；结果区渲染在 `MessageView.tsx` |
| 改稳定上下文快照 | `context_snapshot.rs`（基线/追加/rebase）、`environment.rs`（运行环境）、`prompt_layout.rs`（`Section` 与 `ORDER`） |
| 改工具回放冷清理判据 | 只改 `replay_policy.rs::classify` / `can_clear_cold`，调用点不另写白名单 |
| 改提示词 | 基础：`memory.rs`；深度：`deep/prompt.rs`；工具结果包裹：`tools/result.rs` |

---

## 18. 已知架构缺口

- MCP 只做了 Tools 和 Prompts；Resources 未做；Sampling / Roots 按新规范不做。
- MCP 作用域只有用户级 `mcp.json`，项目级留待多项目模块。
- 每轮固定上下文开销约 11.3k token，其中本机工具声明占大头；工具 schema 精简已识别但暂缓。
- 记忆抽取、操作标记与做梦都依赖当前会话模型，弱模型可能输出不合规 JSON；失败会显式提示，标记会保留重试。
- 文档解析以文字层抽取为主：没有文字层的扫描页在用户开启文字识别后，取页面里覆盖整页的那张图走 OCR（每份文档最多自动识别 10 页）。OCR 有两个提供方：本机识别包（扩展插件，识别在宿主里完成、图片不出网）和云端视觉模型（AI 模型页里配的、支持看图的 OpenAI 兼容对话模型，图片会上传到接入点）；自动选择时本机优先，用户也可以显式指定云端。仍不做 XLSX、旧版 Office（`.doc/.ppt/.xls`）、PDF 页面渲染；复杂排版（公式、多栏）的抽取顺序有已知上限。坏文件直接给类型化错误，不回落到「当文本读」——那样会把坏内容带进历史，之后每轮请求都可能 400。
- 完成提醒是 Windows toast（`tauri-plugin-notification`），没有应用内的通知中心；只在应用完全不在前台时发。
