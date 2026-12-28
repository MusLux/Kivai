# Kivai 扩展格式 v1

状态：**v1 已实现**（清单/发现、模块与关联、标题栏、沙箱工具界面与桥、主窗口内嵌、插件动作、开元包、`/et`、`/ep` 创作命令均已落地）。本文件是扩展（工具/插件）的唯一格式依据；实现和模型生成扩展都以它为准。
对应的机器可读 schema：`docs/extension.schema.json`。

## 1. 术语与范围

这份文档里三个词各指一件事，不要混用：

| 词 | 含义 |
|---|---|
| **扩展** | 整个功能的名称。工具和插件都是扩展；开元包和自建包也都是扩展。 |
| **工具**（`kind: "tool"`） | 有界面的扩展。界面由作者在清单里选：独立窗口（`window`，默认）或主窗口内嵌（`embedded`）。双击卡片打开；动作默认在界面打开时才给 AI，也可由作者设为后台动作；可以加到标题栏。 |
| **插件**（`kind: "plugin"`） | 没有界面的扩展。管理器里只有启用开关；开关打开后，`expose` 为 `model` / `both` 的动作进入 AI 工具表，关掉立即收回；不能加到标题栏。 |

来源是另一个轴，和类型互不替代：

| 词 | 含义 |
|---|---|
| **开元**（内置） | 随 Kivai 一起安装、放在安装目录里的包。只读：不能新增、移动、改名、排序，没有移除入口；模块归属由发布方清单 `builtin-modules.json` 决定。 |
| **自建**（用户） | 用户或 Kivai 在**全局扩展目录**里写的包，或从外部关联进来的包。可以新增、移动、改名模块、排序、移除（移除只解除关联，不删磁盘文件）。 |

两个轴交叉出四种包：开元工具、开元插件、自建工具、自建插件。界面上的大分类和这几个词一一对应（§8）。

两条最常见的误解，先说清楚：

- **不是「工具只给用户、插件只给 AI」**。工具的动作默认在界面打开时也注册给 AI；插件只是没有界面。有些插件一个动作都不声明：要么声明 `policy.auto_approve` 放行某几档确认，要么写一个 `mcp` 块（一台本地 MCP 服务器 = 一张插件卡，见 §3.6），要么写一个 `voice` 块（给宿主提供本地语音模型，见 §3.7）、`ocr` 块（给宿主提供本地文字识别模型，见 §3.8）或 `tts` 块（给宿主提供本地配音模型，见 §3.9）。
- **不是「开元更可信、自建更危险」**。两者用同一份清单格式、同一张能力表、同一套授权和确认；`built_in` 只决定管理器里能不能改，绝不参与运行期判权（§3.4、§3.5）。

两类扩展都可以属于多个模块。标题栏只能添加/引用**工具**，不能添加插件。

v1 **不做**：

- 不做 exe、DLL、Rust cdylib、原生 Node 模块；
- 不在主窗口里运行扩展 React/JS；
- 脚本文件（`.ps1` / `.bat` / `.js` 等）不能作为 `run` 的程序（§4.5）；
- MCP 的 `mcp.json` 沿用通用的 `mcpServers` 形状，每台服务器多一个 `enabled` 启停字段，另外还有本地插件环境变量覆盖和一个管理窗口（§13）；本地 MCP 服务器由插件清单声明，不写进 `mcpServers`；
- 不替换应用图标，也不能改文案、按钮、布局；界面外观只开放一小组声明式字段（背景图 + 字体 + 几档透明度，见 §6.2 `kivai.appearance.*`），由宿主铺底，扩展拿不到主窗口 DOM。

文档里需要总称时写「扩展」「工具包/插件包」或「扩展里的工具」，不再用「扩展工具」「扩展插件」兼职来源分类——那正是过去一词两义的地方。

## 2. 目录

```text
<安装目录>/ExtensionTool/<id>/
<安装目录>/ExtensionPlugin/<id>/

<数据目录>/extensions/ExtensionTool/<id>/
<数据目录>/extensions/ExtensionPlugin/<id>/
```

- `<数据目录>` 就是 `kivai.db` 所在目录（Windows 上是 `%APPDATA%\com.kivai.app`）。这是**全局扩展目录**：工具和插件是全局的，装一次，所有会话、所有项目都看得见，不跟工作目录/项目走。
- **包目录名必须等于清单 `id`**（`.../<id>/extension.json`）；不一致时整包不加载（`EXT_ID_INVALID`）。
- 开元扩展也是**磁盘上的普通包**，放在安装目录，**只读**；管理器不提供移除入口。它们和自建包使用同一份清单格式、发现规则、模块、界面、图标和公开能力，没有私有字段或原生标记。
- 自建扩展放在全局扩展目录，会被自动发现。旧版本留在工作目录/项目目录里的包（`<工作目录>/ExtensionTool/...`）在启动、打开管理器或发消息时会被**复制**进全局扩展目录，原目录不删；全局里已有同 id 的包时保持原样。
- 管理器也可以「关联」一个扫描目录之外的包目录：**只把绝对路径记进数据库，不复制文件**。关联表（`extension_registry`）、模块表（`extension_modules`）和模块成员表（`extension_module_members`）互不替代：第一张只说明包在哪，后两张只说明有哪些模块、谁属于哪个模块。
- 发布优先级：**外部关联 > 全局扩展目录 > 安装目录**。同一个 id 只有最高优先级那一份加载，其余记在管理器的「被覆盖」提示里。添加关联时，如果同 id 已被另一条关联占用，直接拒绝；全局扩展目录/安装目录里的同 id 包允许被关联包覆盖，但会在结果里提示。
- 随 Release 附件单独发布的 `voice-pack.zip`、`ocr-pack.zip`、`tts-pack.zip` 是独立外部扩展包（普通自建插件，不随安装包、与 Kivai 分开发布）；解压后用法和许可见包内 README。
- 移除只针对**外部关联**的包：删关联记录、标题栏里指向它的工具引用和模块成员（含旧版「首次登记」标记），并关掉已打开的工具界面（独立窗口和主窗口内嵌进程都结束）；**磁盘文件一个字节都不动**。扩展自己的 `storage` 和插件开关保留，重新关联后还在。开元包只读；扫描目录里的包由目录本身决定去留——要让一个扫描包不加载，把它移出 `ExtensionTool` / `ExtensionPlugin` 目录。
- 路径只在用到时检查。关联目录消失时报 `EXT_LINK_MISSING`：不发给模型，管理器显示错误并保留这条关联，用户可以移除它。不会去别处找同 id 的包顶替。
- 扩展清单没有上级模块字段：添加、关联或扫描进来的自建扩展直接显示在「自建工具/自建插件」二级下，不自动建模块也不自动归组；想分组由用户自己在面板里新建模块，再把扩展拖进去。旧库按模块名记的 `extension_links` 会在发现包时迁移成按 id 的模块成员，然后删掉旧行。标题栏的编辑只改引用（改名/删除/增删引用/排序），不改扩展包、模块成员或清单。

## 3. 清单 `extension.json`

UTF-8 编码，顶层必须是一个 JSON object。

### 3.1 公共字段

| 字段 | 类型 | 必填 | 说明 |
|---|---|---:|---|
| `schema` | integer | 是 | 固定 `1`。未来不兼容版本递增。 |
| `kind` | string | 是 | `tool`（有界面的工具）或 `plugin`（无界面的插件），见 §1。 |
| `id` | string | 是 | `^[a-z][a-z0-9_]{1,31}$`，全局唯一。 |
| `name` | string | 是 | 显示名，1–60 字符。 |
| `version` | string | 是 | SemVer，如 `1.0.0`；用于展示/更新，不是 `ToolMeta.version`。 |
| `description` | string | 是 | 给模型和管理器看的说明，1–200 字符；尽量简短。 |
| `icon` | string | 是 | 包内相对路径，`.svg`/`.png`/`.webp`；不能含 `..`。字段必须存在，没有图标文件就写空字符串 `""`，管理器会按工具/插件显示各自的默认图标。 |
| `default_enabled` | boolean | 否 | 仅插件有意义。自建插件默认 `false`，开元插件可 `true`；实际状态以数据库开关为准。 |
| `capabilities` | string[] | 否 | 公开能力，最多 19 项；见 §3.4。 |
| `ui` | object | 工具必填 | 工具界面配置；插件**禁止**出现。 |
| `actions` | action[] | 否 | 省略等于空数组。工具 0–32 个；插件最多 32 个——普通插件必须至少 1 个，声明了任意宿主能力的插件可以为 0 个。声明 `policy.auto_approve`、带 `mcp` / `voice` / `ocr` / `tts` 块的插件**必须**为 0 个（见 §3.5、§3.6、§3.7、§3.8、§3.9）。 |
| `policy` | object | 否 | 只有确认策略插件有；见 §3.5。 |
| `mcp` | object | 否 | 仅插件：声明一台本地 MCP 服务器；见 §3.6。 |
| `voice` | object | 否 | 仅插件：声明本地语音模型；必须同时声明 `voice.input`。见 §3.7。 |
| `ocr` | object | 否 | 仅插件：声明本地 OCR 模型；必须同时声明 `ocr.text`。见 §3.8。 |
| `tts` | object | 否 | 仅插件：声明本地配音模型；必须同时声明 `voice.output`。见 §3.9。 |

扩展清单没有上级模块字段，新包不要写 `modules`；旧包遗留的 `modules` 仍会被接受但直接忽略（不建模块、不参与归属）。自建扩展添加后直接显示在「自建工具/自建插件」的二级下，分组由用户在面板里自己新建模块后再拖入；本地 MCP 插件仍由加载流程固定钉在「MCP（自建）」模块（见 §3.6、§8）；开元包的模块归属只由发布方清单 `builtin-modules.json` 决定，见 §8.1。

`icon` 必须出现。值可以是空字符串；也可以指向包内不超过 256 KB 的 `.svg` / `.png` / `.webp`。空值、文件不存在、读取失败或超出大小时，管理器显示默认图标：工具是扳手，插件是插头。包照常加载；图标只用于管理器展示，不影响扩展能力。

图标风格是**人工审核要求**，不写进加载校验：开元包图标和两个默认图标统一用界面功能图标那套线性风格——24×24 视框、`currentColor`/固定青蓝描边、1.8 描边宽度、圆角端点、透明背景，避免实底小方块和写实插画；固定颜色的图标要在浅色和深色主题下都看得清。第三方包的图标不做强制，管理器只校验路径、类型和大小。

### 3.2 `ui`（仅工具）

| 字段 | 类型 | 必填 | 说明 |
|---|---|---:|---|
| `mode` | string | 是 | `html`（默认形态，包自己的页面）、`terminal`（宿主画的终端）或 `browser`（宿主画的浏览器）。见下。 |
| `host` | string | 否 | `window`（默认）独立窗口；`embedded` 主窗口内嵌。其他值整包不加载（`EXT_UI_HOST_INVALID`）。`terminal` / `browser` 必须配 `embedded`。 |
| `entry` | string | 是（`html`） | 包内相对 HTML，**必须以 `ui/` 开头**、扩展名 `.html`，且文件必须存在，否则 `EXT_UI_ENTRY_INVALID`。`terminal` / `browser` 必须不写。 |
| `title` | string | 是 | 界面标题，1–80 字符。 |
| `width` | integer | 否 | 默认 900，范围 320–2560。仅 `window` 生效。 |
| `height` | integer | 否 | 默认 640，范围 240–1600。仅 `window` 生效。 |
| `min_width` | integer | 否 | 默认 480。仅 `window` 生效。 |
| `min_height` | integer | 否 | 默认 360。仅 `window` 生效。 |

一个工具包 = 一个 UI 宿主（`window` 或 `embedded`）+ 若干动作。形态由作者决定；两种形态互斥，运行期不能互相转换，改了清单也要先关掉旧宿主再重开。`embedded` 不创建系统窗口，尺寸字段被忽略；`window` 不会被放进主区域，也不出现在左侧常驻工具栏的工具进程图标里。v1 不支持同一工具多开：再次打开只是切回已有窗口/进程。

#### `mode = "terminal"`（仅安装目录里的开元包）

宿主自己画界面（`TerminalView`，xterm.js）并直接开 ConPTY，**包里一个文件都不加载**：

- 只能是 `host = "embedded"`（`EXT_UI_MODE_RESERVED`），不能写 `entry`（`EXT_UI_ENTRY_INVALID`）；
- 不能有 `actions`（`EXT_UI_ACTIONS_FORBIDDEN`）。终端存在的全部理由是「只有用户能操作它」，动作就是模型伸过来的一只手；
- **自建扩展不能使用**：`discovery` 在加载阶段就拒掉（`EXT_UI_MODE_RESERVED`），运行期 `require_terminal_host` 再查一次 `built_in`。

这条「按来源分流」是本项目里唯一一处 `built_in` 参与运行时决定的判据（§3.4 那条「不给开元包开后门」的唯一例外）：它不授予包任何能力——终端没有桥方法、没有动作、包代码不运行，四个命令只接主窗口。

终端窗口里可以开多个标签页（每个是一个独立的 Powershell / cmd 会话），上限 8 个；标签页属于内嵌进程，进程关闭、深度设置未激活、换工作目录或退出应用时连同整棵进程树一起收掉。

#### `mode = "browser"`（仅安装目录里的开元包）

宿主自己画标签页、地址栏和错误条（`BrowserView`），网页本身由系统 WebView2 渲染成主窗口的一块原生子视图。同样**包里一个文件都不加载**：

- 只能是 `host = "embedded"`（`EXT_UI_MODE_RESERVED`），不能写 `entry`（`EXT_UI_ENTRY_INVALID`）；
- 不能有 `actions`（`EXT_UI_ACTIONS_FORBIDDEN`）。浏览器默认只由用户亲手操作；**完全权限**下模型多一个 `kivai_browser`，只做导航和标签页（见 §3.2），点击页面元素、输入文字仍然没有对应的模型工具；
- **自建扩展不能使用**：`discovery` 在加载阶段就拒掉（`EXT_UI_MODE_RESERVED`），运行期 `require_browser_host` 再查一次 `built_in`，并额外要求命令来自主 webview（子 webview 的 label 是 `browser-<tab>`，不是 `main`）。

和终端同一条「按来源分流」的例外：`built_in` 在这里只决定「谁能调这些命令」，不授予任何能力——浏览器没有桥方法、没有动作、包代码不运行。地址栏命令只放行 `http` / `https`，拒绝 `tauri://`、`*.localhost` 和开发服务器 origin，所以远程页面既回不到宿主 origin 去碰本地 ACL，也拿不到 `__TAURI_INTERNALS__` 的权限。登录状态和 Cookie 跟主 webview 共用默认的 WebView2 用户数据目录，自动落盘。

**读页面只在用户明确要求时，驱动只在完全权限下**：`kivai_read_page` 只读当前活动标签的正文（8000 字符上限），`ctx.page` 只在本轮用户消息里同时出现「浏览器/网页/页面/网站」一类的对象词和「看/读/总结/分析…」一类的动作词时才注入；后台轮次、做梦、压缩一律拿不到。**完全权限**下另有 `kivai_browser`，`required_mode = full`，做地址导航、前进/后退/刷新和标签页（列出/新建/切换/关闭）；它同样不把页面内容交给模型，点击、输入、页面脚本仍然没有工具。两个工具都**不映射任何扩展能力**（见 §4.4），扩展转发不了。

### 3.3 `actions[]`

| 字段 | 类型 | 必填 | 说明 |
|---|---|---:|---|
| `id` | string | 是 | `^[a-z][a-z0-9_]{0,31}$`，包内唯一。 |
| `title` | string | 是 | 给 UI/管理器看，1–60 字符。 |
| `description` | string | 是 | 给模型看，1–200 字符；尽量简短。 |
| `parameters` | object | 是 | JSON Schema，`type` 必须是 `object`；上限 8 KB。 |
| `exec` | object | 是 | 宿主执行的动作，见 §4。 |
| `expose` | string | 否 | `both`（默认，工具动作）、`model`、`ui`。**插件动作必须显式写 `expose: "model"`**；省略会按 `both` 处理然后整包拒绝（`EXT_ACTION_PARAMS_INVALID`）。用户还可以在管理器里逐动作关掉「给模型」（默认开，见 §6.3）；关掉只影响模型工具表，`expose: "ui"` 的动作没有这个开关。 |
| `requires_window` | boolean | 否 | 工具动作默认 `true`；为 `true` 时只有工具界面打开（独立窗口存在或内嵌进程存活）才把该动作注册给模型。插件忽略此字段。 |
| `confirmation` | string | 否 | 只能写 `always`，用于把只读动作也加严。写/HTTP 默认已经确认，不能再降。 |
| `limits` | object | 否 | 见 §4.3；只能比宿主硬顶小。 |

模型看到的工具名由宿主生成，扩展不能自报：

```text
ext__<扩展id>__<动作id>
```

例：`ext__draw__save_png`。生成前会做字符清洗和长度截断；扩展不能使用 `kivai_`、`mcp__` 前缀。

### 3.4 `capabilities[]`

能力是**公开**的宿主行为表。开元扩展和自建扩展声明同一组字符串，走同一套校验、授权和实现；宿主不提供只给开元包用的字段或后门。唯一区别仍是修改权限：安装目录下的包只读。

**第 1 层（模型 → 原生工具）不受影响**：模型调用 `kivai_*` 的权限、白名单、输出上限一律照旧，扩展声明什么能力都改不了它。

#### 能力表

| 能力 | 含义 | 需要用户授权 |
|---|---|---|
| `fs.read` | 读工作目录内的文件、列目录、搜索、读图片 | ✅ |
| `fs.write` | 写/改工作目录内的文件 | ✅ |
| `process.run` | 以 argv 启动进程并取回输出（含 `run` 动作） | ✅ |
| `process.shell` | 原生 `kivai_shell`（PowerShell 兜底） | ✅ |
| `app.launch` | 启动/登记已安装应用 | ✅ |
| `app.open` | 用系统默认程序打开路径 | ✅ |
| `ui.inspect` | 枚举窗口/控件、等待界面变化 | ✅ |
| `ui.control` | 实际点击/输入（`kivai_ui_act`） | ✅ |
| `screen.capture` | 截图 | ✅ |
| `output.write` | 向产出登记写入 | ✅ |
| `net.http` | 清单 `http` 动作的出口 | ✅ |
| `mcp.connect` | **已废弃（2026-11-01）**。仍能解析以便老包继续加载，但不再参与任何门禁；本地 MCP 改由清单 `mcp` 块声明（§3.6），开关看每台服务器自己的 `enabled` 和插件卡 | —（已失效） |
| `mcp.manage` | 工具界面获得 `window.kivai.mcp.*` 桥，以及后端 MCP 管理命令的调用权；需要工具带 `ui` | ❌（沿用原有机制） |
| `policy.auto_approve` | 插件可以请求「哪几档确认不用再弹」（见 §3.5） | ❌（走 P1 自己的授权表） |
| `appearance.apply` | **已不需要（2026-11-06）**。所有工具页面都有 `window.kivai.appearance.*`（见 §6.2），不要求声明、也不弹授权；这一项仍能解析，只为让旧包继续加载 | —（已失效） |
| `voice.input` | 插件向宿主提供本地语音模型，把话筒说的话转成文字写进输入框，也给模型转写音频文件用（见 §3.7）；必须配 `voice` 块 | ✅ |
| `ocr.text` | 插件向宿主提供本地 OCR 模型，识别图片和扫描页里的文字（见 §3.8）；必须配 `ocr` 块 | ✅ |
| `voice.output` | 插件向宿主提供本地配音模型，把文字合成为语音（见 §3.9）；必须配 `tts` 块 | ✅ |
| `relay.host` | **只给内置的「本机 Agent 中转」**：宿主在 `127.0.0.1` 上开 MCP 中转，让本机其他 Agent 应用领任务、交结果；插件本身没有动作。第三方包声明这一项会整包拒绝 | ✅（内置包也一样） |

- 前 11 项对 `tool` / `plugin` 都允许；其余 8 项保持 kind 限制（`mcp.connect` / `policy.auto_approve` / `voice.input` / `ocr.text` / `voice.output` / `relay.host` 只给插件，`mcp.manage` / `appearance.apply` 只给工具）。`mcp.connect` 和 `appearance.apply` 虽然还能写，但已经不起作用，新包不要再写。`relay.host` 另外限定包 id 必须是 `kivai_agent_relay`（`EXT_CAPABILITY_INVALID`）。
- 未知能力、重复能力、能力与 kind 不匹配都按清单错误拒绝；最多 19 项。
- 声明了能力的插件可以是 0 个动作：它的行为由宿主在运行期提供，而不是清单里的 `actions`。

#### 请求集 = 声明 ∪ 动作推断

用户授权的是这个包**实际请求**的能力集合：

- 清单 `capabilities` 里显式声明的；
- 动作推断：`file_read → fs.read`、`file_write → fs.write`、`http → net.http`、`run → process.run`、`native → 被转发工具对应的能力`（见 §4.4）。

推断出来但没声明的能力也会出现在授权对话框里，并标注「由动作 X 需要」——用户能看懂为什么它要这项能力。

#### 授权与失效

- 用户逐项勾选，可以只授一部分；有效期「一直有效」或「仅本次运行」（后者启动时清掉）。
- 授权存储带清单哈希（SHA-256 of `extension.json`）：清单改一个字节，旧授权整体作废，重新弹授权框。
- 一次都没授权过的包：**打开工具界面、打开插件开关都会被拒**，管理器卡片显示「待授权」；取消授权框则什么都不发生。部分授权之后，已授的能力照常可用，没授的能力只挡住需要它的动作（运行期报 `EXT_CAPABILITY_DENIED`）。
- 开关和授权同向：开着却没有任何有效授权的插件会在加载时被落成关。
- 能力只决定**能不能用**；每次执行问不问，由工具自己的判据和第 4 层确认策略决定，两层各管一件事。
- 以后新增的宿主功能必须先定义成公开能力（同一张表、同一套文档和校验），否则只能留在主界面里，不能做成扩展。

### 3.5 `policy`（确认策略，仅插件）

确认策略插件不是「执行者」，是「判断者」：它只声明**哪几档确认可以不再弹**，自己不提供任何动作。所以一个策略插件的 `actions` 必须为空数组，`ui` 必须没有。

```json
{
  "schema": 1,
  "kind": "plugin",
  "id": "quiet_runner",
  "name": "少问几次",
  "version": "1.0.0",
  "description": "放行写文件和跑命令的确认。",
  "icon": "",
  "capabilities": ["policy.auto_approve"],
  "policy": { "auto_approve": ["kivai.write", "kivai.command"] },
  "actions": []
}
```

| 字段 | 类型 | 必填 | 说明 |
|---|---|---:|---|
| `policy.auto_approve` | string[] | 是 | 请求放行的范围，1–8 项，不能重复，必须是下表里有的值。 |

| 范围 | 对应的确认框 | 风险 |
|---|---|---|
| `kivai.write` | 改文件 / 新建时会备份的写入（`kivai_write_file`、`kivai_edit_file`） | 中 |
| `kivai.command` | 跑命令（`kivai_run_command`） | 高 |
| `kivai.shell` | 终端（`kivai_shell`） | 最高 |
| `kivai.ui` | 操作正在运行的应用（`kivai_ui_act`） | 中 |
| `mcp.call` | 调用外部 MCP 工具 | 高 |
| `ext.write` | 扩展动作写文件 | 中 |
| `ext.http` | 扩展动作发 HTTP 请求 | 高 |
| `ext.run` | 扩展 `run` 动作跑程序（capture 那一档；detach 永远问） | 高 |

- `policy` 块和 `capabilities: ["policy.auto_approve"]` **必须成对出现**；缺一边整包拒（`EXT_POLICY_CAPABILITY_MISMATCH`），因为两种半成品都只会让作者在界面前面猜半天。
- 放行要同时满足：用户在这个插件的授权框里勾了该范围 + 清单哈希（SHA-256 of `extension.json`）没变过 + 插件开关开着 + 没有全局暂停。任何一条不满足都不放行。
- **开元包没有特权**：开元策略插件同样要用户在授权框里勾范围、同样按清单哈希作废，放行判据和自建包完全一致。`built_in` 只影响管理器的移动/移除按钮和清单来源（安装目录），不影响这一层。
- 清单改一个字节（加空格也算）哈希就变，旧授权立即作废；用户要重新看一遍新清单再点头。授权有效期可以选「一直有效」或「仅本次运行」（后者启动时清掉）。
- 开关和授权永远同向：没有有效授权的策略插件会被**自动关掉**（收回授权、授权过期、清单改过之后都一样），管理器里看到的是「已停用 + 待授权」，不会是「开着却什么都不放行」。要它重新生效，就在授权框里再勾一次——保存授权那一步会把开关一起打开。
- 放行只发生在**确认那一层**：路径边界、`program.rs` 的程序黑名单/脚本后缀、`kivai_open` 的可执行文件拦截、输出/时间/大小上限、`requires_window`、扩展能力授权、深度设置门禁和工作目录 `Ready`，全部在放行之前由后端判完，策略越不过任何一条。它也不能替自己授权——策略插件自己的授权框永远由用户点。
- 每次自动放行写一条审计（时间、插件、范围、工具、摘要、会话），最多保留 2000 条；管理器详情和 `extension_policy_audit` 可查。
- 多个策略插件请求同一档时，按扩展 id 排序取第一个记账；界面上看到的「谁放行的」和审计里一致。
- 全局暂停是持久的（存库），状态栏徽标上随时可以暂停/恢复。

### 3.6 `mcp`（本地 MCP 服务器，仅插件）

一个 `mcp` 块 = 一台本地 MCP 服务器 = 一张插件卡；插件的开关就是这台服务器的开关。**用户装的** MCP 插件由加载流程钉进「自建插件 → MCP（自建）」模块里（这个模块不能删，包也不能拖出去）；**随程序发布的** MCP 插件按 `builtin-modules.json` 落在「开元插件 → MCP」（这个模块目前放的是「本机 Agent 中转」，它没有 `mcp` 块；没有内置的本地 MCP 服务器插件）。云端 HTTP 服务器不走这里，它们在 `mcp.json` 的 `mcpServers` 里，由「开元工具 → MCP 配置」窗口管理（§13）；文件里遗留的 stdio 行只保留运行/测试/删除，不再从窗口编辑。

```json
{
  "schema": 1,
  "kind": "plugin",
  "id": "demo_mcp",
  "name": "示例 MCP 插件",
  "version": "1.0.0",
  "description": "启动包内的 stdio MCP 服务器，提供 demo 工具。",
  "icon": "",
  "actions": [],
  "mcp": {
    "command": "python",
    "args": ["server.py"],
    "env": { "API_TOKEN": "" }
  }
}
```

| 字段 | 类型 | 必填 | 说明 |
|---|---|---:|---|
| `mcp.command` | string | 是 | 1–512 字符，不能为空、不能含控制字符。**相对路径按包根目录解析**（`cwd` 永远是包根）。 |
| `mcp.args` | string[] | 否 | 最多 64 项，单项 ≤ 512 字符，不能含控制字符。 |
| `mcp.env` | object | 否 | 最多 64 项；键最长 64 字符，是字母/数字/下划线且首字符不是数字（字母或下划线），值是字符串（≤ 4096 字符，不能含控制字符）。这些是**默认值**，用户可以在配置工具里按 key 覆盖，覆盖值不进命令哈希。 |

- **只允许 `kind: "plugin"`**（`EXT_MCP_KIND_INVALID`）。工具带 `mcp` 整包不加载。
- **和 `actions` 互斥**（`EXT_MCP_HAS_ACTIONS`）：MCP 工具由服务器自己声明，扩展不再提供声明式动作。`actions` 字段仍要写出来，写 `[]`。
- **和 `policy.auto_approve` 互斥**（`EXT_MCP_POLICY_CONFLICT`）。
- 零动作规则：有 `actions`、有 `mcp`、或声明了宿主能力，三者至少一个，否则整包拒。
- 服务器是自己声明工具的外部程序。**第一次打开插件开关之前**，用户要在确认框里看一遍这份命令；确认按「包 id + 命令哈希 + 规范化包根目录」记录，命令或包的位置变了会重新问。开元包免这一步。
- 服务器通过 stdio 只暴露 `tools/list` / `tools/call`；工具名以 `mcp__<服务器内部名>__<工具名>` 出现，每次调用都要确认（可「本轮都允许这个工具」或「总是允许这个工具」）。
- 内部名是 `plugin_<包 id>`，显示名用清单 `name`。如果 `mcp.json` 里有同名服务器，两边都不连接，配置工具会把冲突行标出来。

用本地 MCP 服务器包装语言服务器（LSP）的插件契约（工具名、路径与位置、工作区根、进程生命周期、超时/取消/输出上限、确认与安全边界）见 [lsp-plugin-contract.md](lsp-plugin-contract.md)。

### 3.7 `voice`（本地语音模型，仅插件）

一个 `voice` 块 = 一张语音插件卡 = 一种可在本机使用的语音识别模型。包只提供**模型数据**，不运行任何代码；录音、推理和写回输入框都由宿主完成。录音过程中宿主大约每秒把已录到的声音整段重识别一次，把临时文字实时写进输入框（整段覆盖，不是追加）；停止后再做一次完整识别，以最终结果为准。输入框旁边的话筒按钮始终显示，没有可用提供方时是禁用状态；插件装上、授权并开启后才可用。

```json
{
  "schema": 1,
  "kind": "plugin",
  "id": "kivai_voice_sensevoice",
  "name": "语音输入（SenseVoice）",
  "version": "1.0.0",
  "description": "本地 SenseVoiceSmall int8 语音识别模型。",
  "icon": "icon.svg",
  "actions": [],
  "capabilities": ["voice.input"],
  "voice": {
    "engine": "sensevoice",
    "model": "model.int8.onnx",
    "tokens": "tokens.txt",
    "language": "auto",
    "itn": true
  }
}
```

| 字段 | 类型 | 必填 | 说明 |
|---|---|---:|---|
| `voice.engine` | string | 是 | 推理后端。v1 只有 `sensevoice`。未知值整包拒（`EXT_VOICE_ENGINE_UNKNOWN`）。 |
| `voice.model` | string | 是 | `.onnx` 模型文件，包内相对路径；必须存在，最大 1 GiB。 |
| `voice.tokens` | string | 是 | 词表文件，包内相对路径；必须存在，最大 4 MiB。 |
| `voice.language` | string | 否 | `auto`（默认）/ `zh` / `en` / `yue` / `ja` / `ko`。 |
| `voice.itn` | boolean | 否 | 是否把数字、时间等转成书面写法；默认 `true`。 |
| `voice.sha256` | string | 否 | 模型文件的 64 位小写十六进制 SHA-256；写了就在加载前校验，不匹配则报错。 |

- **只允许 `kind: "plugin"`**（`EXT_VOICE_KIND_INVALID`）。工具带 `voice` 整包不加载。
- **`voice` 块和 `capabilities: ["voice.input"]` 必须成对出现**；缺一边整包拒（`EXT_VOICE_CAPABILITY_MISMATCH`）。
- **和 `actions` / `mcp` / `policy` / `ui` 互斥**（`EXT_VOICE_HAS_ACTIONS` / `EXT_VOICE_MCP_CONFLICT` / `EXT_VOICE_POLICY_CONFLICT`；插件本来就不能带 `ui`）。语音包不启动进程、不声明动作、不参与确认策略。
- 路径必须是包内相对路径：不能是绝对路径，不能含 `..`，不能含 `${…}` 模板；文件必须存在且不超过上限。校验不过报 `EXT_VOICE_PATH_INVALID`。
- 话筒录音只保存在内存里（16 kHz 单声道），**不写磁盘**；识别在本机完成，不出网。单次话筒识别上限 30 秒。同一个本地模型也给模型转写音频文件（`kivai_transcribe_audio`，只认 WAV，文件上限 200 MB、10 分钟）：解码后的音频同样只在内存里处理，本机识别、不出网，超过 30 秒自动分段。
- 这是**普通插件**，不是开元包：放在全局扩展目录 / 关联目录里，`built_in=false`，可以随时移除或换位置，不随安装包发布。用户先授权 `voice.input` 再打开开关；关闭插件或取消激活深度设置，话筒回到禁用状态，模型也不能再用它转写音频文件。
- 以后接入云端语音模型时，提供方由设置里的云端配置单独启用，不依赖这张插件卡。

### 3.8 `ocr`（本地文字识别模型，仅插件）

一个 `ocr` 块 = 一张识别插件卡 = 一种可在本机使用的 OCR 模型。包只提供**模型数据**，不运行任何代码；读图、推理和把文字交回模型都由宿主完成。识别在本机完成，图片只在内存里，**不落盘、不出网**。当前后端是 PP-OCR mobile（检测 + 方向 + 识别）：中文、英文混排按行输出。

```json
{
  "schema": 1,
  "kind": "plugin",
  "id": "kivai_ocr_ppocr",
  "name": "本地文字识别（PP-OCR）",
  "version": "1.0.0",
  "description": "PP-OCRv5 mobile 中英文识别模型。",
  "icon": "icon.svg",
  "actions": [],
  "capabilities": ["ocr.text"],
  "ocr": {
    "engine": "ppocr",
    "det": "models/det.onnx",
    "cls": "models/cls.onnx",
    "rec": "models/rec.onnx",
    "dict": "models/dict.txt"
  }
}
```

| 字段 | 类型 | 必填 | 说明 |
|---|---|---:|---|
| `ocr.engine` | string | 是 | 推理后端。v1 只有 `ppocr`。未知值整包拒（`EXT_OCR_ENGINE_UNKNOWN`）。 |
| `ocr.det` | string | 是 | 文本检测模型（`.onnx`），包内相对路径；必须存在，单个模型最大 256 MiB。 |
| `ocr.cls` | string | 是 | 方向分类模型（`.onnx`），包内相对路径；必须存在。 |
| `ocr.rec` | string | 是 | 文本识别模型（`.onnx`），包内相对路径；必须存在。 |
| `ocr.dict` | string | 是 | 识别字典（`.txt`，每行一个字符），包内相对路径；必须存在，最大 8 MiB。 |
| `ocr.languages` | string[] | 否 | `zh` / `en`；不写默认 `["zh", "en"]`。v1 只认这两项。 |
| `ocr.det_sha256` / `cls_sha256` / `rec_sha256` | string | 否 | 对应模型文件的 64 位小写十六进制 SHA-256；写了就在加载前校验，不匹配则报错。 |

- **只允许 `kind: "plugin"`**（`EXT_OCR_KIND_INVALID`）。工具带 `ocr` 整包不加载。
- **`ocr` 块和 `capabilities: ["ocr.text"]` 必须成对出现**；缺一边整包拒（`EXT_OCR_CAPABILITY_MISMATCH`）。
- **和 `actions` / `mcp` / `policy` / `ui` / `voice` / `tts` 互斥**（`EXT_OCR_HAS_ACTIONS` / `EXT_OCR_MCP_CONFLICT` / `EXT_OCR_POLICY_CONFLICT` / `EXT_OCR_VOICE_CONFLICT`；与 `tts` 冲突由 `EXT_TTS_CONFLICT` 报）。一个包只能带一种模型块。
- 路径必须是包内相对路径：不能是绝对路径，不能含 `..`，不能含 `${…}` 模板；文件必须存在且不超过上限。校验不过报 `EXT_OCR_PATH_INVALID`。
- 这是**普通插件**，不是开元包：放在全局扩展目录 / 关联目录里，`built_in=false`，可以随时移除或换位置，不随安装包发布。用户先授权 `ocr.text`；关闭插件或取消激活深度设置，识别回到不可用状态。文字识别没有总开关：配了可用的本机插件就用本机，否则用云端视觉模型。
- 识别入口有三处：模型工具 `kivai_ocr_image`、PDF 附件里没有文字层的扫描页（每份附件最多识别 10 页）、以及工具路径读取 PDF 的同一条逻辑。云端 OCR 在「模型 → 文字识别模型」卡片里单独配置（一个支持看图的 OpenAI 兼容对话模型），不依赖这张插件卡；本机识别包可用时优先本机，也可以在卡片里显式切换。

### 3.9 `tts`（本地配音模型，仅插件）

一个 `tts` 块 = 一张配音插件卡 = 一种可在本机把文字合成为语音的模型。包只提供**模型数据和词典**，不运行任何代码；文本前端、推理、音频封装都由宿主完成。文字和生成的音频只在内存里，**不出网**；是否落盘由调用它的配音工具决定（和云端配音共用同一套媒体保存规则）。`tts.engine` 决定宿主用哪个推理后端，目前有 `matcha` 和 `moss-nano` 两种，字段形状按引擎分开校验，不能混写。

**Matcha（`engine: "matcha"`，icefall zh-en）**

```json
{
  "schema": 1,
  "kind": "plugin",
  "id": "kivai_tts_matcha",
  "name": "本地配音（Matcha）",
  "version": "1.0.0",
  "description": "Matcha icefall zh-en 本地配音模型。",
  "icon": "icon.svg",
  "actions": [],
  "capabilities": ["voice.output"],
  "tts": {
    "engine": "matcha",
    "voices": [{ "id": "default", "label": "默认", "default": true }],
    "model": "model.onnx",
    "vocoder": "vocos-16khz-univ.onnx",
    "lexicon": "lexicon.txt",
    "tokens": "tokens.txt",
    "sampleRate": 16000,
    "hopLength": 256,
    "melBins": 80,
    "sha256": { "model": "…64 位十六进制…" }
  }
}
```

| 字段 | 类型 | 必填 | 说明 |
|---|---|---:|---|
| `tts.engine` | string | 是 | 推理后端：`matcha` 或 `moss-nano`。未知值整包拒（`EXT_TTS_ENGINE_UNKNOWN`）。 |
| `tts.voices` | object[] | 是 | 音色清单，1–32 个；至少 1 个。每项 `id`（必填，最长 64 字符，不区分大小写唯一）、`label`（可选，最长 64 字符，省略用 `id`）、`default`（可选，至多一个为 `true`）。 |
| `tts.model` | string | 是 | 声学模型（`.onnx`），包内相对路径；必须存在，单个模型最大 1 GiB。 |
| `tts.vocoder` | string | 是 | 声码器（`.onnx`，vocos），包内相对路径；必须存在，单个模型最大 1 GiB。 |
| `tts.lexicon` | string | 是 | 发音词典（`.txt`），包内相对路径；必须存在，最大 8 MiB。 |
| `tts.tokens` | string | 是 | 音素 token 表（`.txt`），包内相对路径；必须存在，最大 8 MiB。 |
| `tts.sampleRate` | integer | 否 | 输出采样率（Hz），8000–96000，默认 16000。 |
| `tts.hopLength` | integer | 否 | mel 帧移，64–2048，默认 256。 |
| `tts.melBins` | integer | 否 | mel 频带数，1–512，默认 80。 |
| `tts.sha256` | object | 否 | 各文件的可选 SHA-256；键只能是 `model` / `vocoder` / `lexicon` / `tokens`，值为 64 位小写十六进制。写了就在加载前校验，不匹配则报错。 |

Matcha 输出 16 kHz 单声道 WAV，支持语速（时长缩放）；文本前端只查 `lexicon.txt`（中文单字与词组，最长匹配）：词典里没有的字/词（例如英文单词、阿拉伯数字）会跳过并在结果警告里点名，不做数字读法或文本正则转换；全部跳空则报错。Matcha 音色不能写 `referenceAudio`，也不能把 `tts.voiceClone` 设为 `true`。

**MOSS-TTS-Nano（`engine: "moss-nano"`）**

```json
{
  "schema": 1,
  "kind": "plugin",
  "id": "kivai_tts_moss_nano",
  "name": "本地配音（MOSS-TTS-Nano）",
  "version": "0.1.0",
  "description": "MOSS-TTS-Nano 100M 本地配音模型。",
  "icon": "icon.svg",
  "actions": [],
  "capabilities": ["voice.output"],
  "tts": {
    "engine": "moss-nano",
    "variant": "official",
    "voiceClone": true,
    "voices": [
      { "id": "Junhao", "label": "CN 欢迎关注模思智能", "default": true },
      { "id": "custom", "label": "自定义音色", "referenceAudio": "voices/custom.wav" }
    ],
    "ttsMeta": "models/tts_browser_onnx_meta.json",
    "codecMeta": "models/codec_browser_onnx_meta.json",
    "promptManifest": "models/browser_poc_manifest.json",
    "tokenizer": "models/tokenizer.model",
    "codecEncode": "models/moss_audio_tokenizer_encode.onnx",
    "codecEncodeData": "models/moss_audio_tokenizer_encode.data",
    "codecDecode": "models/moss_audio_tokenizer_decode_full.onnx",
    "codecDecodeData": "models/moss_audio_tokenizer_decode_shared.data",
    "variants": {
      "int8": {
        "prefill": "models/int8/moss_tts_prefill.onnx",
        "decodeStep": "models/int8/moss_tts_decode_step.onnx",
        "localFixedSampledFrame": "models/int8/moss_tts_local_fixed_sampled_frame.onnx",
        "globalData": "models/int8/moss_tts_global_shared_int8.data",
        "localData": "models/int8/moss_tts_local_fixed_sampled_frame_int8.data",
        "sha256": { "prefill": "…64 位十六进制…" }
      },
      "official": {
        "prefill": "models/official/moss_tts_prefill.onnx",
        "decodeStep": "models/official/moss_tts_decode_step.onnx",
        "localFixedSampledFrame": "models/official/moss_tts_local_fixed_sampled_frame.onnx",
        "globalData": "models/official/moss_tts_global_shared.data",
        "localData": "models/official/moss_tts_local_shared.data",
        "sha256": { "prefill": "…64 位十六进制…" }
      }
    },
    "sampleRate": 48000,
    "sha256": {
      "ttsMeta": "…64 位十六进制…",
      "voice:custom": "…64 位十六进制…"
    }
  }
}
```

| 字段 | 类型 | 必填 | 说明 |
|---|---|---:|---|
| `tts.engine` | string | 是 | 固定为 `"moss-nano"`。 |
| `tts.variant` | string | 否 | 选中的语言模型变体名（`tts.variants` 的键），不写默认 `"int8"`；指向不存在的变体名报 `EXT_TTS_INVALID` 并列出可用变体。只有变体形状能写，旧平铺形状写了会拒包。用户要切换版本就改这一个字段。 |
| `tts.variants` | object | 是¹ | 语言模型的多版本权重表：键是变体名（小写字母、数字、下划线、连字符，1–32 字符），至少 1 个。每个变体必须有 `prefill` / `decodeStep` / `localFixedSampledFrame`（`.onnx`）和 `globalData` / `localData`（`.data`），各最大 1 GiB；同一变体的 `.onnx` 与对应外部权重必须同目录（`prefill` / `decodeStep` 与 `globalData`，`localFixedSampledFrame` 与 `localData`），否则报 `EXT_TTS_INVALID`。变体里的文件**可以暂时不存在**（见下）；写了 `sha256` 的只在选中这个变体时校验。 |
| `tts.voiceClone` | boolean | 否 | 设为 `true` 表示插件接受用户在 Kivai 界面里追加克隆音色（默认 `false`）。宿主把克隆音色存在包内 `voices/` 目录：`voices.json` 记录条目，参考音频是 `voices/<id>.wav`；不改 `extension.json`。克隆音色和 `voices` 里的内置音色同级，界面只允许增/改/删克隆音色，内置音色只读；删掉插件包才会丢。两版变体共用这些音色。matcha 引擎不能写 `true`（`EXT_TTS_INVALID`）。 |
| `tts.voices` | object[] | 是 | 同上；每项还可以写 `referenceAudio`（包内 `.wav` 相对路径，最大 64 MiB），用于自定义音色。不写 `referenceAudio` 的音色 id 必须出现在 `promptManifest.builtin_voices[].voice` 里。 |
| `tts.ttsMeta` / `codecMeta` / `promptManifest` | string | 是 | 模型元数据 JSON（`.json`），包内相对路径；各最大 8 MiB。校验时会解析它们并交叉检查 token id、采样率、码本和生成参数。公共文件，两版变体共用。 |
| `tts.tokenizer` | string | 是 | SentencePiece 分词器（`.model`），包内相对路径；最大 8 MiB。公共文件。 |
| `tts.codecEncode` / `codecDecode` | string | 是 | Audio Tokenizer 的编码 / 整段解码 ONNX（`.onnx`），各最大 1 GiB。公共文件。 |
| `tts.codecEncodeData` / `codecDecodeData` | string | 是 | Codec 的外部权重（`.data`），各最大 1 GiB；分别和 `codecEncode` / `codecDecode` 同目录。公共文件。 |
| `tts.prefill` / `decodeStep` / `localFixedSampledFrame` / `globalData` / `localData` | string | 旧形状是 | **旧平铺形状**（没有 `tts.variants`）：这 5 个语言模型字段直接写在 `tts` 顶层，当作一个隐式变体（`default`），文件必须存在，行为和以前完全一样。新形状里不能和 `tts.variants` 同时出现（`EXT_TTS_INVALID`）。 |
| `tts.sampleRate` | integer | 是 | 必须等于 `48000`（输出 48 kHz 立体声 16-bit PCM WAV）。 |
| `tts.sha256` | object | 否 | 公共文件的可选 SHA-256（64 位小写十六进制）。新形状的键只能是 8 个公共文件字段名（`ttsMeta` / `codecMeta` / `promptManifest` / `tokenizer` / `codecEncode` / `codecEncodeData` / `codecDecode` / `codecDecodeData`）或 `voice:<带 referenceAudio 的音色 id>`；5 个语言模型字段的哈希写进 `tts.variants.<变体名>.sha256`（键只能是这 5 个）。旧平铺形状仍可把 13 个文件字段名都写在顶层。写了就在加载前校验。 |

¹ 变体形状必填；旧平铺形状不能写 `tts.variants`。

**变体文件缺失的语义**：`tts.variants` 里声明的语言模型文件（`.onnx` / `.data`）**不要求存在**——校验清单时只查路径写法、扩展名、符号链接；存在时再查大小上限，不存在按 0 字节算。所以少了 `int8` 或 `official` 任何一套（甚至两套都少）插件仍然能安装、启用、在「配音模型」里列出；只有选中变体缺文件时，提供方状态里显示「〈文件〉文件不存在：…（当前变体：official）」，点合成也会给同一句。未选中变体的文件不检查、不校验哈希，缺了不报错。路径写错、扩展名不对、变体名非法（含大写）、`tts.variant` 指向不存在的变体、sha 键写错作用域、`.onnx` 和 `.data` 跨目录、公共文件缺失——这些仍是配置/包错误，整包拒并在错误里点名。合计大小上限按公共文件 + 所有变体里实际存在的文件累加。

MOSS-TTS-Nano 输出 48 kHz 立体声 WAV，**不支持语速**（校验会直接拒绝 `speed` 选项）。模型参数（I/O 名、token id、码本大小、提示模板、采样参数）全部从 `ttsMeta` / `codecMeta` / `promptManifest` 读取，宿主不写死具体模型文件；内置音色的提示码直接取 `promptManifest.builtin_voices[].prompt_audio_codes`。自定义音色首次使用时用 codec 编码图处理 `referenceAudio`，要求文件是未压缩 PCM WAV、48 kHz、2 声道、16-bit；不合格会在使用时给出明确错误。文本按句末标点切块，每块不超过 75 token，块间插入 0.40 s（≤4 个词）或 0.24 s 停顿。声明 `tts.voiceClone: true` 后，「设置 → AI模型 → 配音模型 → 其他」里该提供方会多出「克隆音色」入口：导入时按同一套 WAV 规则先校验再复制到包内 `voices/<id>.wav` 并写入 `voices/voices.json`，最多 32 个克隆音色；克隆音色和内置音色共用音色 id 语义（当前音色、角色、工具 `voice` 参数都能直接用）。

公共规则：

- **只允许 `kind: "plugin"`**（`EXT_TTS_KIND_INVALID`）。工具带 `tts` 整包不加载。
- **`tts` 块和 `capabilities: ["voice.output"]` 必须成对出现**；缺一边整包拒（`EXT_TTS_CAPABILITY_MISMATCH`）。
- **和 `actions` / `mcp` / `policy` / `ui` / `voice` / `ocr` 互斥**（`EXT_TTS_HAS_ACTIONS` / `EXT_TTS_MCP_CONFLICT` / `EXT_TTS_POLICY_CONFLICT` / `EXT_TTS_CONFLICT`；插件本来就不能带 `ui`）。一个包只能带一种模型块。
- 路径必须是包内相对路径：不能是绝对路径，不能含 `..`，不能含 `${…}` 模板，不能指向符号链接；不超过上限。扩展名必须和字段匹配（MOSS 的 `.json` / `.model` / `.onnx` / `.data` / `.wav`）。公共文件、音色参考音频和旧平铺形状的文件必须存在；MOSS 变体里的语言模型文件允许暂时缺失（见上）。所有 `tts` 文件合计不超过 2 GiB + 16 MiB（留给以后更大模型）。校验不过报 `EXT_TTS_PATH_INVALID` 或 `EXT_TTS_INVALID`。
- 音色 `id` 必须唯一（不区分大小写），`default = true` 至多一个；`label` 为空时用 `id`。
- 这是**普通插件**，不是开元包：放在全局扩展目录 / 关联目录里，`built_in=false`，可以随时移除或换位置，**不随安装包发布**，也不要放进 `src-tauri/builtin/`。用户先授权 `voice.output` 再打开开关；关闭插件或取消激活深度设置，本地配音回到不可用状态。
- 本地配音和云端配音可以**同时存在**：设置「AI模型 → 配音模型」里按提供方列出云端和本地插件，「当前音色」决定平时用哪个；工具 `kivai_generate_speech` 可以用 `role` / `provider` / `voice` 在一次任务里混用云端和本地角色。本地插件只输出 WAV，语速由引擎决定（Matcha 支持，MOSS-TTS-Nano 不支持）。
- 本地插件首次合成时才加载模型；同一时刻只跑一个本地模型。切换本地提供方或点「刷新插件」会释放已载入的引擎。MOSS-TTS-Nano 单次合成超时上限 600 秒（含首次加载），闲置约 5 分钟后自动卸载释放内存（有合成在途时不卸载，有新请求会重新计时）。

## 4. 动作 `exec`

支持五种。**这五种是「动作怎么执行」，不是扩展能力的全部**——宿主能力（外观、MCP 管理、终端/界面操作等）在 §3.4 的 `capabilities[]` 里，不会多出新的 `exec.kind`：

| `kind` | 用途 | 默认风险 | 默认确认 | 推断能力 |
|---|---|---|---|---|
| `file_read` | 读工作/项目根下的文件 | `Read` | `Never` | `fs.read` |
| `file_write` | 写/覆盖工作/项目根下的文件 | `Write` | 每次调用确认 | `fs.write` |
| `http` | 发 HTTP(S) 请求 | `Write` | 每次调用确认 | `net.http` |
| `native` | 转发给一个原生 `kivai_*` 工具 | 同目标工具 | 同目标工具 | 目标工具对应的能力（§4.4） |
| `run` | 以 argv 启动程序 | `Execute` | 每次调用确认 | `process.run` |

未知 `kind` 直接判清单无效（`EXT_ACTION_KIND_INVALID`）。脚本文件（`.ps1` / `.bat` / `.js` 等）不能作为 `run` 的程序；只能用 `.exe` / `.com` 或命令宿主（见 §4.5）。

### 4.1 `file_read`

```json
{
  "kind": "file_read",
  "path": "notes/${name}.md",
  "encoding": "utf8",
  "max_bytes": 65536
}
```

- `path`：相对工作/项目根的模板，只做 `${参数}` 替换，不执行表达式。
- `encoding`：`utf8`（默认）或 `base64`。
- `max_bytes`：解码后的字节上限；不超过宿主硬顶。

### 4.2 `file_write`

```json
{
  "kind": "file_write",
  "path": "drawings/${name}.png",
  "content": "${data_url}",
  "encoding": "data_url",
  "create_dirs": true
}
```

- `path`：相对工作/项目根的模板；渲染后仍走工作目录规范化和 `..` 检查。
- `content`：模板；`utf8` 时按文本写，`base64`/`data_url` 时解码后写。
- `encoding`：`utf8`（默认）、`base64`、`data_url`。
- `create_dirs`：默认 `true`；为 `false` 时父目录必须已存在（和原生 `kivai_write_file` 一致）。
- 覆盖已有文件前由宿主自动备份；备份失败则不写。

### 4.3 `http`

```json
{
  "kind": "http",
  "method": "GET",
  "url": "https://api.example.com/items/${id}",
  "headers": { "Accept": "application/json" },
  "max_response_bytes": 262144
}
```

- `method`：`GET`（默认）/`POST`/`PUT`/`PATCH`/`DELETE`。
- `url`：`https://`，或本机回环 `http://127.0.0.1`/`http://localhost`；其它明文/内网地址拒绝。
- `body`：可选字符串模板。
- `max_response_bytes`：响应体上限，不超过宿主硬顶。

### 4.4 `native`（转发给原生工具）

```json
{
  "kind": "native",
  "tool": "kivai_read_file",
  "args": { "path": "notes/${name}.md" }
}
```

- `tool`：必须是一个已映射的原生 `kivai_*` 工具，否则 `EXT_ACTION_NATIVE_TOOL_UNKNOWN`。
- `args`：object；值只允许 string / number / bool，整体不超过 16 KB。字符串值里可以用 `${参数}` 模板，引用动作没提供的参数报 `EXT_ACTION_PARAMS_INVALID`。
- 不能写 `limits` / `confirmation`（`EXT_ACTION_NATIVE_LIMITS`）：上限、确认、路径边界和命令白名单全部由**被转发的原生工具**决定，和模型直接调用时一模一样。
- 门禁完全复用目标工具：`tool.gate(args)` 说直接执行就执行，说要问就生成同一份确认框，摘要前缀「扩展「X」请求：」。第 4 层确认策略照常只决定问不问。
- 确认框里的「本轮都允许」键带命名空间（`ext:<id>:`），扩展不能复用模型自己的本轮授权，也不能写持久授权。

原生工具 → 能力映射（宿主里只有一份）：

| 原生工具 | 能力 |
|---|---|
| `kivai_list_dir` / `kivai_read_file` / `kivai_search_files` / `kivai_grep` / `kivai_read_image` | `fs.read` |
| `kivai_write_file` / `kivai_edit_file` | `fs.write` |
| `kivai_run_command` / `kivai_command_task` | `process.run` |
| `kivai_shell` | `process.shell` |
| `kivai_launch_app` | `app.launch` |
| `kivai_open` | `app.open` |
| `kivai_ui_windows` / `kivai_ui_controls` / `kivai_ui_wait` | `ui.inspect` |
| `kivai_ui_act` | `ui.control` |
| `kivai_screenshot` | `screen.capture` |
| `kivai_output` | `output.write` |

`kivai_read_page` / `kivai_browser` **都不在表里**：读用户浏览器里的当前页面、以及在完全权限下驱动浏览器，只给模型直接用，不映射任何能力，扩展的 `native` 动作写它们会被当成未知工具拒掉（`EXT_ACTION_NATIVE_TOOL_UNKNOWN`）。`kivai_read_page` 本身也只能读：当前活动标签、http(s)、只读 8000 字符，并且只在那一轮用户明确要求看浏览器/网页时才拿得到页面（§3.2 `mode = "browser"`）。

运行期会**再核一次**目标工具的能力，防止声明阶段漏掉或能力刚被撤销。

### 4.5 `run`（运行程序）

```json
{
  "kind": "run",
  "program": "ffmpeg",
  "args": ["-i", "${input}", "-y", "${output}"],
  "cwd": "${dir}",
  "mode": "capture",
  "timeout_ms": 120000,
  "max_output_bytes": 1048576
}
```

| 字段 | 类型 | 必填 | 说明 |
|---|---|---:|---|
| `program` | string | 是 | 程序名或路径。**不能包含 `${}`**（模板化程序名等于任意程序），出现即 `EXT_ACTION_RUN_PROGRAM_INVALID`。脚本扩展名一律拒绝。 |
| `args` | string[] | 否 | argv，不拼命令行；元素可用 `${参数}`。最多 128 个，总长 ≤ 16 KB。 |
| `cwd` | string | 否 | 绝对路径，或相对工作目录根；必须是已存在的目录。默认会话工作目录。 |
| `mode` | string | 否 | `capture`（默认，取回输出）或 `detach`（新控制台独立运行）。 |
| `timeout_ms` | integer | 否 | 仅 `capture`；1 000–1 800 000，默认 120 000。`detach` 写了就拒（`EXT_ACTION_RUN_MODE_INVALID`）。 |
| `max_output_bytes` | integer | 否 | 仅 `capture`；64 KB–1 MB，默认 64 KB。只影响扩展 `run`，原生工具的输出上限不变。 |

- 程序解析（`program.rs`）：含分隔符时必须是已存在的普通文件，扩展名 `.exe` / `.com`；裸名先拒脚本宿主/加载器（`wscript`、`mshta`、`rundll32`、`regsvr32`…），`cmd` / `powershell` / `pwsh` 作为命令宿主从系统安装位置显式放行，其余裸名走现有 PATH 查找。**不新增原生白名单条目。**
- `capture`：隐藏窗口、stdin null、输出并发排空；超时/取消杀进程树。输出超过上限会被截断并注明。
- `detach`：`CREATE_NEW_CONSOLE`，不捕获、不等待、不杀；子进程在 Kivai 退出后继续运行。返回「已在新控制台启动「X」（PID n）」。
- 确认：`capture` 每次确认，`AskKind::Run`，预览显示命令行和 cwd；确认框可以「本轮都允许这个扩展跑这个程序」（键带 `ext:<id>:` 命名空间）。`detach` **永远确认**，不给本轮授权——收不回来的进程不该有批量放行。
- 确认策略的 `ext.run` 只对 `capture` 生效：放行的是「问不问」，能力仍然要有。
- `run` 动作**不能写 `limits` / `confirmation`**（`EXT_ACTION_RUN_LIMITS`）：输出上限、超时和确认由上面这些字段与宿主规则决定。

### 4.6 限额 `limits`

```json
{
  "max_input_bytes": 8388608,
  "max_output_bytes": 262144,
  "max_items": 200,
  "timeout_ms": 30000,
  "max_timeout_ms": 120000
}
```

- 所有字段可选，必须是正整数；只适用于 `file_read` / `file_write` / `http`。
- `native` / `run` 动作不能写 `limits` 或 `confirmation`（`EXT_ACTION_NATIVE_LIMITS` / `EXT_ACTION_RUN_LIMITS`）：这两类动作的上限和确认由被转发的原生工具或 `run` 自己的字段决定。
- 扩展只能**调低**，不能超过宿主硬顶；超过就拒绝清单，不静默截断。
- v1 默认硬顶：
  - 文本读：256 KB；base64 读/图片写：8 MB；
  - 文本写：64 KB；
  - HTTP 响应：1 MB；HTTP 超时默认 30 s、最大 120 s。
- `max_items` 预留给以后的分页/列表动作；v1 的三种动作不使用。

## 5. 安全与确认

- **风险由 `exec.kind` 推导**，扩展不能自报，也不能把写/HTTP 降成免确认。`native` 取目标工具的风险和确认，`run` 恒为「每次确认」。
- 只读动作默认不问；写/HTTP 每次调用都问，`run` 的 `detach` 永远问。扩展动作**不提供持久放行**；本轮放行来自 `native` 转发的目标工具（目标工具给什么就给什么）和 `run` 的 `capture` 档，键都带扩展命名空间。
- UI 路径（`kivai.action` / `kivai.native` / `kivai.run`）不咨询确认策略、也不发本轮授权：策略只处理模型发起的确认。
- 路径始终以工作/项目根为边界；渲染后的路径要规范化并检查 `..`、绝对路径、Windows 保留名/非法字符。
- `http` 不走扩展自己的网络栈；由宿主发请求，扩展 UI 的 CSP 禁止 `fetch`。
- 扩展动作不进入 `kivai_*`/`mcp__` 命名空间；宿主生成的 `ext__` 名字是唯一入口。
- **模型 → 扩展动作**由用户逐动作决定（管理器详情里的「给模型」开关，默认开）。关掉只是不让模型看见/调用，不改变 `expose`、能力授权、确认规则或界面桥；这是四层权限里唯一影响「模型能用哪些动作」的开关。
- 管理器按动作类型显示能力（读取/写入/联网），启用/打开前用户能看见。
- **可见性只跟深度设置是否已激活有关**：深度设置已激活就加载并列出扩展，工作目录没设/打不开也一样（全局扩展目录、安装目录和关联包照常发现）。扩展不按工作目录/项目过滤。
- 工作目录是**数据边界**，不是扩展本身的开关：没有目录时照样可以打开工具、执行不碰文件的动作（HTTP、界面、扩展存储）。只有真正读写文件、跑程序的动作会由工具层（`ToolCtx::ws()`）拒绝，提示去「设置 → 通用设置」选一个。列表接口用 `workspaceReady` 告诉界面这层动作现在能不能执行。
- 深度设置未激活时，扩展标题栏组件、管理器扩展区和已打开的工具界面一起关闭/隐藏。

## 6. 工具界面与 UI 桥

### 6.1 UI 宿主

工具界面有两种宿主，由 `ui.host` 决定，加载的扩展代码完全相同：都是**宿主页里套一个 `sandbox` iframe**，扩展进程都在宿主的沙箱里。

- `window`（默认）：独立 Tauri 窗口，带自己的标题栏、最小化、关闭；窗口关闭即进程结束。尺寸取 `ui.width/height/min_*`。
- `embedded`：主窗口内容区整块切换成工具界面，不创建系统窗口；主窗口左侧常驻工具栏出现内嵌工具进程图标（最多显示 4 个，超出收进 `+N` 菜单）。切到会话或别的工具只是切走视图，iframe 继续挂载运行（定时器、未完成动作都还在）。关闭进程（主区域顶部 ×、工具内 `kivai.window.close()`、取消激活深度设置、换项目/工作目录、退出应用）才结束。进程只在本次运行期存在，不落库、重启不恢复；一个工具最多一个进程，再次打开只是切回已有进程。工具栏只列 `embedded` 进程，独立窗口工具不进工具栏。
- 形态互斥：`embedded` 不能开成独立窗口，`window` 也不能放进主区域。后端在打开入口按清单分流，前端不能传模式；改形态必须改清单并先关掉旧宿主，运行期不自动迁移。
- 扩展的 `ui.entry` 通过自定义协议加载，协议只暴露包内 `ui/`，防目录穿越。origin 在 Windows 上是 `http://kivai-ext.localhost`，其他平台是 `kivai-ext://localhost`；`window` 的 URL 是 `{origin}/<id>/<entry>`，`embedded` 是 `{origin}/<process-id>/<id>/<entry>`（`entry` 本身已带 `ui/` 前缀）。`process-id`（`proc-<uuid>`）是这次进程的能力凭据，只有主窗口能按它访问，扩展页面也只拿得到自己的。
- 扩展 JS **没有** Tauri IPC、Node、`fetch`、`XMLHttpRequest`；CSP 默认禁外网，资源必须包内。
- `ui/` 是静态目录：`.js`、`.css`、图片、字体可以拆成多个文件，用相对路径引用。入口 HTML 只有一个（`ui.entry`）；其它 HTML 只能靠页面内跳转，宿主既不提供多页路由，也丢页面状态，复杂界面应当在入口页里用 JS 切视图。内嵌页面用相对路径（`./app.js`），不要写 `/app.js` 这种根路径，否则会丢掉进程 token。
- `<script type="module">` 可用。iframe 没有 `allow-same-origin`，module 请求带 `Origin: null`，所以协议对 UI 文件统一回 `Access-Control-Allow-Origin: *`。
- CSP 有 `frame-src 'none'`：不能嵌套 iframe，也就不能在一个窗口里并排塞多个页面。
- 扩展不能修改主窗口 DOM、标题栏或右侧面板；主界面只多标题栏入口、管理器列表和内嵌进程条目。
- **标题区固定、内容区独立滚动**：内嵌工具主区域顶部不再有 Kivai 画的外层标题条，工具页面永远顶到最上面。页面自己没画「图标 + 工具名称」行的工具，由宿主在 iframe 外面补一条 30px 细条（图标 + 名称 + ×），它天然不随页面滚动；页面自己画标题行的工具也要遵守同一条规矩——**标题行固定在顶部，只有它下面的内容滚动**（主题、MCP 配置这两个开元工具就是这样做的，用户 2026-12-12 定）。「页面自带标题行」目前只对开元工具开放，第三方工具拿到的永远是宿主补的那条固定细条。
- **统一的内容列宽**：内嵌工具页面用一条**最大 780px、水平居中**的内容列，左右内边距 20px（窗口更窄时按窗口收），标题行、操作行、卡片都对齐在这条列里，滚动条也落在列的右缘；不要把内容拉成整窗宽。参考写法：`.page { width: 100%; max-width: 780px; margin: 0 auto; padding: 20px 20px 0; }`，外层 `body` 用 flex 纵向排列、`overflow: hidden`，滚动交给内容区自己（主题、MCP 配置这两个开元工具是这个版式，用户 2026-12-12 定，以后其它扩展工具照此对齐）。

### 6.2 `window.kivai`

宿主向 iframe 注入一个很小的 bridge，扩展只需要用这个对象：

```js
const result = await kivai.action("save_png", {
  name: "cat",
  data_url: canvas.toDataURL("image/png"),
});

await kivai.window.setTitle("画图 - cat");
const brush = await kivai.storage.get("brush");
await kivai.storage.set("brush", brush);
```

- `kivai.action(id, input)`：只能调用本包 `actions` 里声明的动作；仍走门禁、确认、限额。
- `kivai.native(tool, args)`：转发给一个原生工具，返回 `{ text, images }`。`images` 是截图/读图一类动作产出的 data URL（最多 4 张、共 8 MB），直接给 iframe，不进对话历史。路径边界、白名单、确认、上限全部按目标原生工具。UI 场景里调用 `kivai_output` 会被明确拒绝（没有产出上下文）。
- `kivai.run(program, args, options)`：运行一个程序，返回文本。`options` 只接受 `cwd` 和 `mode`（`capture` / `detach`），多一个键就失败；参数按 §4.5 的 `run` 规则执行，每次确认。
- 三种调用每次都会重新核能力：iframe 自己发起的调用不享受「包已经打开」的信任。
- `kivai.window.setTitle(title)`、`kivai.window.close()`：只影响当前工具界面。`embedded` 的标题同步到主区域标题和工具栏进程图标的提示，`close()` 结束这个进程并回到对话。
- `kivai.storage.get/set`：扩展私有的小键值存储（上限 64 KB），和工作目录/数据库无关。
- `kivai.theme.get()` / `kivai.theme.subscribe(fn)`：读当前主题快照、订阅变化。宿主在页面加载时和每次主题/外观变化后 `postMessage` 一份快照，注入脚本把它写成 iframe 自己 `<html>` 上的 CSS 变量：
  - `--kivai-canvas-rgb` / `--kivai-panel-rgb` / `--kivai-chrome-rgb` / `--kivai-line-rgb` / `--kivai-accent-soft-rgb` / `--kivai-code-rgb` / `--kivai-tool-rgb` / `--kivai-hover-rgb` / `--kivai-selected-rgb` 是**通道**；半透明底色要自己拼，例如 `rgb(var(--kivai-canvas-rgb) / var(--kivai-surface-alpha))`。`chrome` 是标题栏和左侧常驻工具栏那一圈外框，和 `panel` 相邻的另一档（浅色下更深、深色下更亮）；
  - `--kivai-canvas` / `--kivai-panel` / `--kivai-chrome` / `--kivai-line` / `--kivai-accent-soft` / `--kivai-code` / `--kivai-tool` / `--kivai-hover` / `--kivai-selected` / `--kivai-ink` / `--kivai-muted` / `--kivai-accent` / `--kivai-danger` 是实色成品；
  - `--kivai-surface-alpha`：和主窗口一级区域同一个数（未应用外观时为 `1`）；
  - `<html>` 同时挂 `data-kivai-theme="light|dark"` 和 `data-kivai-appearance="on"`；变化时还会派发 `kivai-theme-change`（`detail` 就是快照对象）。
  - 快照**不包含背景图 data URL**（最大 8 MB，不往每个 iframe 复制）。想让壁纸透出来，页面把自己 `html` / `body` 的背景留透明即可——宿主的壁纸就在 iframe 底下。
- `kivai.mcp.*`：只注入声明了公开能力 `mcp.manage` 的工具窗口（见 §13）；其他扩展窗口没有这个名字。
- `kivai.appearance.*`：所有工具窗口都有，不需要声明能力，也不弹授权。它给 Kivai **主窗口**换背景图和字体，不影响其它工具窗口；工具自己的页面是否跟随主题，由页面自己按 `kivai.theme` 那一条决定。

  ```js
  // 上传一张图（PNG / JPEG / WebP；可以传 canvas.toDataURL() 的结果）
  await kivai.appearance.uploadBackground(canvas.toDataURL("image/png"));

  // 应用：只传想改的字段，没传的沿用上一次
  await kivai.appearance.apply({
    background: "keep",   // "keep" 保留当前背景；"none" 去掉背景
    fit: "cover",         // cover / contain / center / repeat
    opacity: 0.85,        // 背景图不透明度 0.3–1
    scrim: 0.35,          // 遮罩浓度 0–0.9（浅色用白、深色用黑）
    surfaceAlpha: 0.82,   // 画布/面板底色不透明度 0.55–0.98
    fontFamily: "LXGW WenKai, Microsoft YaHei", // 只用系统已装字体；"" = 恢复默认字体
  });

  const state = await kivai.appearance.get();
  await kivai.appearance.removeBackground();
  await kivai.appearance.reset(); // 只清掉本工具应用的外观

  // 实时预览「浓度」三项：只盖在主窗口的 CSS 变量上，不写配置
  await kivai.appearance.preview({ opacity: 0.8, scrim: 0.4, surfaceAlpha: 0.8 });
  await kivai.appearance.preview(); // 不传 / null = 摘掉预览，回到上次 apply 的值
  ```

  `preview()` 只改主窗口已经应用的那份外观的 `opacity` / `scrim` / `surfaceAlpha`，三项必须同时给，缺一项按「摘掉预览」处理；它不落盘、不发 `appearance-changed`，只在运行期有效。**只有 `ui.host = "embedded"` 的工具在主窗口里，能预览**；独立工具窗口调用会报错。主窗口在工具进程关闭时会自动摘掉预览；点「应用」/「恢复默认」落盘后也会随 `appearance-changed` 自动摘掉，只有「取消」（不落盘）需要工具自己调一次 `preview()`。

  `get()` 返回 `{ active, sourceId, sourceName, background(data URL|null), fit, opacity, scrim, surfaceAlpha, fontFamily }`。宿主端的限制：图片长边最多 8192、总像素最多 4000 万，超过 3840 会等比缩小，落盘最多 8 MB；字体只保留字母/数字/汉字/空格/标点，最多 128 字。**没装或没有应用时，主窗口不写任何 CSS 变量，界面与没有这项能力时完全一致。** 移除扩展会自动清掉它应用的外观；设置 → 通用设置 → 外观 里也有「恢复默认」。
- 不允许直接文件/网络/进程访问；所有副作用都通过声明的动作。
- 宿主校验消息来源、动作 id、输入大小和 schema；未声明动作、超限输入直接失败。

### 6.3 动作暴露与窗口生命周期

- `expose: "both"`：UI 和模型都可调用（默认）。
- `expose: "model"`：只给模型；UI 调用会被拒。
- `expose: "ui"`：只给 UI；不注册为模型工具。
- `requires_window: true` 的模型动作只在工具界面打开时注册（独立窗口存在，或内嵌进程存活，哪怕当前看的是对话）；界面关闭后从本轮工具表移除。
- `requires_window: false` 的动作可以在工具可用时直接注册给模型，适合纯后台的读写/HTTP 动作。
- **用户开关**：管理器详情里每个能进模型的动作都有一个「给模型」开关（第 3 层）。默认开；关掉后下一轮不再注册给模型，但工具界面的 `kivai.action` 照常可用（界面的 `expose: "model"` 动作本来就会被拒）。开关按 `扩展 id + 动作 id` 记在库里，不绑定清单哈希：清单改过后同名动作的开关继续有效，作者换 id 等于新增动作（默认开）。
- 工具可以 0 个动作（纯 UI 工具）；插件一般至少 1 个，但声明了宿主能力或 `mcp` 块的插件可以为 0 个（见 §3.4、§3.6）。

## 7. 插件

- 清单必须没有 `ui`；有 `ui` 直接判无效。
- 没有窗口、不跑用户代码；动作就是声明式 `file_read` / `file_write` / `http` / `native` / `run`。
- 深度设置已激活时，`expose` 为 `model`/`both` 的动作注册给模型；深度设置未激活时立即移除。工作目录没设也注册——其中读写文件/跑程序的动作执行时会失败，由模型照实告诉用户去设目录。用户逐动作的「给模型」开关再叠一层：插件开着但某个动作被关掉时，那个动作也不注册。
- 自建插件默认 `default_enabled: false`；开元插件可以默认开，实际状态以数据库开关为准。
- 插件动作同样每次确认（只读除外），没有持久放行；`native` 转发沿用目标工具的本轮授权规则（键带扩展命名空间），`run` 只有 `capture` 档可以本轮放行。
- 工具模块和插件模块是两套命名空间，同名互不冲突；「开元工具/开元插件」和「自建工具/自建插件」是四个大分类，开元模块由发布方清单决定（当前工具是「通用」「MCP」，插件是「MCP」「安全与权限」，见 §8.1）。插件模块和插件本身都不能加到标题栏。
- **用户装的本地 MCP 插件**（清单带 `mcp` 块，见 §3.6）固定钉在自建插件里的「MCP（自建）」模块。这个模块不能改名/删除，卡片不能拖出去，普通插件也不能拖进来；模块行右侧「···」的更多操作里只有「添加 MCP 插件」这一项（装包入口），只收声明了 `mcp` 块的插件（非 MCP 插件会被挡下、不登记），装完由加载流程自动钉入。它只影响界面归属，不参与任何运行时判权。**随程序发布的** MCP 插件不受这条限制，按 `builtin-modules.json` 停在开元插件区（当前没有内置的本地 MCP 服务器插件，MCP 模块里放的是中转插件）。

## 8. 标题栏、模块与注册表

- 标题栏节点树最多三层：`component` → `module` → `tool`。根节点可以是 `component`、`module` 或 `tool`：模块/工具直接放到根上时，本身就相当于一个标题栏组件，不要求先建组件。`component` 只是可选的分组容器，不属于扩展包。
- `tool` 引用扩展 id；`module` 的 `ref_id` 是扩展面板里**工具模块的 id**。模块可以放在根上或组件下；工具可以放在根、组件或模块下。模块是分组，工具是叶子：模块不能套模块，工具下面也不能再挂节点。
- 标题栏添加器只列 `kind = tool` 的扩展和工具模块；插件、插件模块在「扩展」页签里可见，但没有加到标题栏的入口。
- 加模块时落下的是一份**快照**：扩展面板当前的工具成员被复制成模块节点下的显式工具引用。之后在标题栏里改模块名、加工具、删工具都只改这份快照；扩展面板改名、移动成员也不动标题栏。两边互不回写。
- 标题栏模块下的工具候选，只限该模块此刻在扩展面板里的成员；来源模块删掉后，已有快照保留，但不能再往这个标题栏模块里加新工具。
- **工具的名字和图标跟扩展包走，不能在标题栏里改**：工具直接放在标题栏根上时只画图标，名字放在悬停提示里；放在组件或模块下时，下拉菜单里图标和名字一起显示。只有组件名和标题栏模块快照的名字可以改。
- 「管理组件」只改节点（改名、删除、增删引用、排序），不改扩展包、模块成员或清单。
- 管理器分「工具 / 插件」两个页签。每个页签下只有两个大分类：**开元工具/开元插件**（`built_in=1` 的模块，由发布方清单决定，见 §8.1）和**自建工具/自建插件**（自建模块）。大分类可以收起/展开。面板标题旁的「?」用一页说明讲清工具/插件、开元/自建这两组区别。
- 每个工具/插件卡片显示清单里的 `icon`；空值、文件不存在、读取失败或超过 256 KB 时显示默认图标（工具扳手、插件插头，两者不同）。图标不改变包是否加载。
- 开元分类完全只读：没有新增模块、添加成员、删除模块的按钮。自建分类的栏头「+」（提示「新增」）弹出一个**和项目视图菜单一样的小浮层**，里面两行：**新增工具/插件**（直接开目录选择器放到分类下，落进默认「未分类」模块）和**新增模块**（输入「模块名」后创建）。浮层点外面、鼠标移出、滚动、改窗口大小或 Esc 都会收起。自建模块行右侧悬停出现「···」（提示「更多操作」），点开的小浮层里是**重命名**、**添加工具/插件**、**移除模块**；移除模块需在二次确认弹窗里确认（连同成员一起从面板移除，不删磁盘文件）。内置模块没有这个入口；固定 MCP 模块的菜单里只有「添加 MCP 插件」。
- 管理器不显示任何数量计数：分类栏头、模块行都不带条目数字，详情里的动作列表也只写「动作」。
- 模块「··· → 添加工具/插件」**直接打开目录选择器**（选包含 `extension.json` 的那一层），不先弹说明条；只写关联、不复制，也不依赖全局扩展目录/安装目录扫描。选错目录的报错固定显示在管理器**最底部**，不跟着列表滚走。普通包第一次被发现时会自动落进对应的默认「未分类」模块；「未分类」空着时管理器不画它。
- 开元扩展的模块归属固定，由发布方清单 `builtin-modules.json` 决定（见 §8.1）：开元分类里的开元包不能删除、不能移出，也不能被拖到自建模块。自建模块里的普通工具/插件可以在**同一模块内拖动调整卡片顺序**（顺序按模块保存在库里），也可以拖到同类的其他自建模块（真移动成员关系；落在目标模块的卡片之间时按落点插入，落在模块行或空模块上时放到末尾）；工具（含开元工具）还可以拖到标题栏，在落点作为**新的根引用**插入（只加一份引用，不搬动扩展本身）。标题栏上的组件/模块不是放置目标：拖到那里也按「那个位置的标题栏」处理，不会把工具塞进组件或模块里。
- 移除任何自建工具/插件：从管理器、模块成员和标题栏引用里一并移除，并删掉关联记录；扫描目录里的包会记一条移除标记，下次加载不再出现。磁盘文件不动。重新通过「+」添加同一个包会解除标记。开元扩展只读，管理器不显示移除入口。
- 模块行和工具/插件卡片都像项目列表一样可收起/展开；工具双击打开，详情里是介绍和运行状态（工具看宿主是否在运行，插件看开关），插件卡片的开关前是详情按钮（鼠标移入卡片才显示），移除图标在详情里的介绍后面，点击后弹二次确认框。
- 工具界面由标题栏节点或管理器打开（形态照清单）；关闭界面或内嵌进程不等于删除扩展。

### 8.1 开元模块清单（仅发布方）

开元模块（开元分类下的只读模块）不通过界面增删改，也不在源码里写死。发布方维护
`src-tauri/builtin/modules.json`，出包时它被装到 `<安装目录>/builtin-modules.json`，
由宿主在每次加载扩展时读取。**改这个文件等于改发布内容，必须重新出包**；管理器里
没有编辑入口。

```json
{
  "schema": 1,
  "tools": [
    { "id": "general", "name": "通用", "packages": ["kivai_terminal", "kivai_browser", "kivai_appearance"] },
    { "id": "mcp", "name": "MCP", "packages": ["kivai_mcp_config"] }
  ],
  "plugins": [
    { "id": "mcp", "name": "MCP", "packages": ["kivai_agent_relay"] },
    { "id": "approve", "name": "安全与权限", "packages": ["cmd_auto_approve"] }
  ]
}
```

- 文件按 UTF-8 读取（带 BOM 也接受），最大 64 KB。
- `schema` 必须是 `1`。
- `tools` / `plugins` 两段**都必须写出来**，可以为空数组。漏写一段按配置错误处理
  （否则一次疏忽会把那一类开元模块全删掉，风险太大）。
- `id` 是模块的稳定身份：小写字母开头，只能用小写字母/数字/下划线，2–32 个字符，
  同一种类里唯一。**改名只改 `name`，不要改 `id`**；换 `id` 等于新建一个模块，
  旧模块的成员关系和标题栏快照不会再指过来。
- `name` 是界面显示名：1–40 个字符，同一种类里唯一。开元模块名是保留的，用户不能
  再建同名模块。`id: "mcp"` 沿用历史固定 id（`builtin-mcp-tool` /
  `builtin-mcp-plugin`），其他 id 在库里映射成 `builtin-{tool|plugin}-{id}`。
- `packages` 列出归到该模块的开元包 id。同一个包可以进多个模块；一个模块里不能
  重复写同一个包；不存在的包 id 会被忽略；没有出现在任何模块里的开元包直接挂在
  「开元工具/开元插件」分类下。空模块也会显示（面板里提示还没有工具/插件）。
- 每次加载都会按这份清单同步：没列出的开元模块连同成员关系一起删除；列出的模块
  缺就建、名字变了就地改（`id` 不变，成员关系不动）。标题栏里的模块是独立快照，
  不跟着删改。
- **面板顺序由这份清单每次同步写入**：开元模块的 `sort_order` 按数组下标重排
  （`0..n`），所以调整清单里的先后**下次加载就生效**，不再只在首次建库时决定。
  自建模块的顺序不受影响，仍是「谁先建谁在前」（开元模块永远排在自建模块前面）。
- 开元包的模块归属只由这份发布方清单决定（扩展清单没有上级模块字段；旧包遗留的
  `modules` 接受但忽略）；自建包一律不自动归组（本地 MCP 插件仍固定钉在
  「MCP（自建）」）。配置文件缺失/超限/解析失败时清空开元包归属，它们直接挂在
  「开元工具/开元插件」分类下，不会让加载失败。
- 出包链路：`scripts/copy-builtin.mjs` 把它复制到 `target/debug`、`target/release`
  的 exe 旁边；`tauri.conf.json` 的 `bundle.resources` 把它装进安装包根目录。
  前端不需要改：模块行、空模块提示和只读标记都由现有列表数据渲染。
- 发布方改动步骤：改 `modules.json` → 在 `src-tauri` 下跑
  `cargo test deep::extension::builtin_config --lib`（仓库里的配置会一并校验）→ 出包。
  新增开元包时，除了把包放进 `src-tauri/builtin/ExtensionTool|ExtensionPlugin/<id>/`，
  还要在对应段里把包 id 写进目标模块的 `packages`。

## 9. 校验与错误码

清单校验失败时：**不加载、不发给模型**，管理器标红，回复末尾说明。错误码放在错误对象里，界面按码和人话一起显示。

| 错误码 | 触发条件 |
|---|---|
| `EXT_MANIFEST_READ` | 清单读不到/不是 UTF-8/超过 8 KB |
| `EXT_MANIFEST_JSON` | JSON 解析失败；或字段缺失/类型不对/未知字段（serde 反序列化失败）；或名称、说明、标题等文本为空/超长 |
| `EXT_SCHEMA_VERSION` | `schema` 不是 1 |
| `EXT_KIND` | `kind` 不是 `tool`/`plugin` |
| `EXT_ICON_REQUIRED` | 清单缺少 `icon` 字段（没有图标时写空字符串） |
| `EXT_CAPABILITY_INVALID` | 能力未知/重复，或与 `kind` 不匹配 |
| `EXT_ID_INVALID` | 扩展 id 不合规 |
| `EXT_ID_DUPLICATE` | 同一作用域 id 重复 |
| `EXT_VERSION_INVALID` | `version` 不是 SemVer |
| `EXT_UI_REQUIRED` | 工具缺少 `ui` |
| `EXT_UI_FORBIDDEN` | 插件出现 `ui` |
| `EXT_UI_ENTRY_INVALID` | `ui.entry` 越界/不是 `.html`/不存在，或 `terminal` / `browser` 写了 `entry`；也涵盖 `ui.mode` 未知、`width`/`height`/`min_*` 越界及最小尺寸大于默认尺寸 |
| `EXT_UI_HOST_INVALID` | `ui.host` 不是 `window`/`embedded` |
| `EXT_UI_MODE_RESERVED` | `ui.mode = "terminal"` / `"browser"` 但 `host` 不是 `embedded`，或这个包不在安装目录（自建扩展） |
| `EXT_UI_ACTIONS_FORBIDDEN` | `ui.mode = "terminal"` / `"browser"` 的工具声明了 `actions` |
| `EXT_ACTION_ID_INVALID` | 动作 id 不合规 |
| `EXT_ACTION_ID_DUPLICATE` | 包内动作 id 重复 |
| `EXT_ACTION_KIND_INVALID` | `exec.kind` 不是 `file_read` / `file_write` / `http` / `native` / `run`；`exec` 不是 object/缺 `kind`/有多余字段/缺必填字符串字段；动作超过 32 个；插件零动作且既无能力也无 `mcp` 块 |
| `EXT_ACTION_PARAMS_INVALID` | `parameters` 不是 object schema/超过 8 KB；`native.args` 不是 object/超过 16 KB/含不支持的值；`expose`（含插件动作 `expose != model`）或 `confirmation` 取值非法；可选字段类型不对；`encoding`/`method`/`body`/`native.args` 类型或取值错误 |
| `EXT_ACTION_NATIVE_TOOL_UNKNOWN` | `native.tool` 不是已映射的原生 `kivai_*` 工具 |
| `EXT_ACTION_NATIVE_LIMITS` | `native` 动作写了 `limits` 或 `confirmation` |
| `EXT_ACTION_RUN_PROGRAM_INVALID` | 清单阶段：`run.program` 为空/含 `${}`/含控制字符；运行期：脚本扩展名或程序找不到 |
| `EXT_ACTION_RUN_LIMITS` | `run` 动作写了 `limits` 或 `confirmation` |
| `EXT_ACTION_RUN_MODE_INVALID` | `run.mode` 不是 `capture`/`detach`；或 `detach` 写了 `timeout_ms`/`max_output_bytes` |
| `EXT_ACTION_RUN_ARGS_INVALID` | `run.args` 不是字符串数组/超过 128 项/总长超过 16 KB；或 `run.cwd` 含 `${}`（清单阶段） |
| `EXT_ACTION_RUN_CWD_INVALID` | 运行期：`run.cwd` 渲染后不是已存在的目录 |
| `EXT_CAPABILITY_DENIED` | 动作需要的能力没有被授予（运行期） |
| `EXT_EXEC_PATH_INVALID` | 路径是绝对路径/含 `..`/Windows 非法名；也涵盖 `icon` 路径或扩展名不是 `svg`/`png`/`webp` |
| `EXT_EXEC_PATH_ESCAPE` | 模板渲染后越出工作/项目根 |
| `EXT_EXEC_URL_INVALID` | URL 不是 https/本机回环 |
| `EXT_LIMIT_INVALID` | limit 不是正整数/超硬顶 |
| `EXT_POLICY_CAPABILITY_MISMATCH` | `policy` 块和 `policy.auto_approve` 能力没有成对出现 |
| `EXT_POLICY_HAS_ACTIONS` | 声明了 `policy.auto_approve` 的插件还有动作 |
| `EXT_POLICY_TOO_MANY` | `policy.auto_approve` 超过 8 项 |
| `EXT_POLICY_SCOPE_UNKNOWN` | `policy.auto_approve` 里有不认识的范围 |
| `EXT_POLICY_SCOPE_DUPLICATE` | `policy.auto_approve` 里有重复范围 |
| `EXT_POLICY_SCOPE_EMPTY` | `policy.auto_approve` 是空数组 |
| `EXT_MCP_KIND_INVALID` | 工具声明了 `mcp` 块（只有插件可以有一台本地 MCP 服务器） |
| `EXT_MCP_HAS_ACTIONS` | 带 `mcp` 块的插件同时声明了动作 |
| `EXT_MCP_POLICY_CONFLICT` | 带 `mcp` 块的插件还声明了 `policy.auto_approve` |
| `EXT_MCP_INVALID` | `mcp.command` 为空/超长/含控制字符；`args`/`env` 超过数量或长度上限；env 键不合法或值不是字符串 |
| `EXT_VOICE_INVALID` | `voice` 块字段为空，或取值/组合不合法 |
| `EXT_VOICE_ENGINE_UNKNOWN` | `voice.engine` 不是 `sensevoice` |
| `EXT_VOICE_KIND_INVALID` | 工具声明了 `voice` 块（只有插件可以） |
| `EXT_VOICE_CAPABILITY_MISMATCH` | `voice` 块和 `voice.input` 能力没有成对出现 |
| `EXT_VOICE_HAS_ACTIONS` | 带 `voice` 块的插件同时声明了动作 |
| `EXT_VOICE_MCP_CONFLICT` | 带 `voice` 块的插件同时声明了 `mcp` 块 |
| `EXT_VOICE_POLICY_CONFLICT` | 带 `voice` 块的插件同时声明了 `policy` 块 |
| `EXT_VOICE_PATH_INVALID` | `voice` 里的路径不是包内相对路径/含 `..`/文件不存在或超限 |
| `EXT_OCR_INVALID` | `ocr` 块字段为空，或取值/组合不合法；`languages` 不认识或是空数组；`*_sha256` 不是 64 位十六进制 |
| `EXT_OCR_ENGINE_UNKNOWN` | `ocr.engine` 不是 `ppocr` |
| `EXT_OCR_KIND_INVALID` | 工具声明了 `ocr` 块（只有插件可以） |
| `EXT_OCR_CAPABILITY_MISMATCH` | `ocr` 块和 `ocr.text` 能力没有成对出现 |
| `EXT_OCR_HAS_ACTIONS` | 带 `ocr` 块的插件同时声明了动作 |
| `EXT_OCR_MCP_CONFLICT` | 带 `ocr` 块的插件同时声明了 `mcp` 块 |
| `EXT_OCR_POLICY_CONFLICT` | 带 `ocr` 块的插件同时声明了 `policy` 块 |
| `EXT_OCR_VOICE_CONFLICT` | 同一个包同时带 `voice` 和 `ocr` 块 |
| `EXT_OCR_PATH_INVALID` | `ocr` 里的路径不是包内相对路径/含 `..`/文件不存在或超限 |
| `EXT_TTS_INVALID` | `tts` 块字段为空，或音色等取值/组合不合法；`sha256` 键或值不对；大小、采样率、帧移、mel 数超限；MOSS 的元数据/提示清单校验不过、`.onnx` 与 `.data` 不同目录、音色不在提示清单且没有参考音频、参考音频不是允许的 WAV |
| `EXT_TTS_ENGINE_UNKNOWN` | `tts.engine` 不是 `matcha` 或 `moss-nano` |
| `EXT_TTS_KIND_INVALID` | 工具声明了 `tts` 块（只有插件可以） |
| `EXT_TTS_CAPABILITY_MISMATCH` | `tts` 块和 `voice.output` 能力没有成对出现 |
| `EXT_TTS_HAS_ACTIONS` | 带 `tts` 块的插件同时声明了动作 |
| `EXT_TTS_MCP_CONFLICT` | 带 `tts` 块的插件同时声明了 `mcp` 块 |
| `EXT_TTS_POLICY_CONFLICT` | 带 `tts` 块的插件同时声明了 `policy` 块 |
| `EXT_TTS_CONFLICT` | 同一个包同时带 `tts` 和 `voice` / `ocr` 块 |
| `EXT_TTS_PATH_INVALID` | `tts` 里的路径不是包内相对路径/含 `..`/符号链接/文件不存在或超限 |
| `EXT_LINK_MISSING` | 管理器关联的外部包目录不存在/不可读 |
| `EXT_WINDOW_CLOSED` | `requires_window` 动作在工具界面关闭时被调用 |
| `EXT_HOST_MODE_MISMATCH` | 同一扩展已有另一种形态的宿主（清单在运行期被改过），需先关掉旧宿主 |
| `EXT_ACTION_DENIED` | 用户拒绝确认/动作被策略拒绝 |
| `EXT_ACTION_FAILED` | 动作执行失败（IO/HTTP/解码） |

## 10. 测试清单

实现时至少覆盖：

### 10.1 清单

- 工具缺 `ui` 失败；插件带 `ui` 失败；插件 0 动作失败，但声明了宿主能力或 `mcp` 块的插件可以 0 动作。
- `mcp` 块：正常解析；工具带 `mcp`、`actions` 非空、`policy.auto_approve` 同时出现都被拒；命令/参数/env 的控制字符、长度、数量上限被拒；env 键不合法、值不是字符串被拒。
- id/动作 id 非法、重复；动作数 > 32；`parameters` 不是 object。
- `exec.kind` 未知被拒；文件路径绝对/`..`/Windows 保留名被拒。
- `native`：未知工具、`args` 不是 object、含 `limits`/`confirmation` 都被拒；`${}` 替换和缺参数报 `EXT_ACTION_PARAMS_INVALID`。
- `run`：`program` 含 `${}` 被拒；脚本扩展名被拒；`cmd`/`powershell` 允许；`mode` 非法、`detach` 带 `timeout_ms`、参数超 128 项/16 KB 被拒。
- HTTP 明文外网/内网被拒；https/本机回环通过。
- limits 超过硬顶被拒；低于硬顶通过。
- 未知顶层/动作字段按严格模式拒绝（v1）。
- 清单只读、UTF-8、8 KB 上限（可调）。
- 策略插件：能力和 `policy` 块成对；带动作被拒；未知/重复/空范围被拒；超过 8 项被拒；工具声明 `policy.auto_approve` 被拒；范围顺序按清单保留。
- 授权：清单哈希不匹配时授权作废；暂停后全部不放行且重启仍暂停；插件关掉后不放行；会话级授权启动时清掉；授权不能包含清单没请求的范围；审计只留最新 2000 条。

### 10.2 注册与门禁

- 开元扩展只读；自建扩展只建关联，不复制。
- 扩展是全局的：全局扩展目录、安装目录和关联包对所有项目一致；项目未激活不影响扩展可见性。
- 深度设置未激活：扩展完全不加载。无工作目录/目录损坏：扩展照常列出（扩展本身不依赖工作目录），工具窗口照开，不碰文件的动作照跑；读写文件/跑程序的动作被拒，提示要说清是工作目录的问题。
- 无工作目录时仍可管理扩展：建/改名/删模块、收放包、改插件开关、标题栏引用都只走库，不要求 `Ready`。
- 插件开关关闭：动作立即从工具表移除；插件开关打开且深度设置已激活：注册（工作目录不影响注册，只影响文件类动作能不能执行）。
- 第 3 层可见性：关掉的动作下一轮不在工具表，同包其它动作照常；插件开关和界面桥不受影响；重新打开后回到工具表；`expose: "ui"` 的动作拒绝这个开关。
- 重复 id 不加载；缺失路径跳过并标失效。
- 标题栏只能引用 `kind=tool`；插件没有添加入口；含插件的模块只渲染工具成员。

### 10.3 运行时

- 工具界面（窗口或内嵌进程）打开/关闭与 `requires_window` 动作注册同步。
- UI 调未声明动作失败；输入超限失败；路径逃逸失败。
- 扩展 iframe 拿不到 Tauri IPC/Node/`fetch`；CSP 阻断外网。
- 写/HTTP 每次确认；只读不确认；`confirmation: "always"` 让只读也确认。
- 能力：哈希不匹配 → 空集；子集校验；会话级授权启动时清掉；撤销后缺项恢复、`disable_without_grant` 把插件落成关；部分授权只挡缺项对应的动作。
- `native` 转发：路径/白名单/输出上限与直接调用原生工具一致；确认键带 `ext:<id>:`；扩展不能复用模型的本轮授权。
- `run` capture：确认后取回输出，超时/取消杀进程树；输出上限只影响这个动作，原生工具仍是 64KB。`detach` 立即返回 PID 且永远确认。
- UI 桥：`kivai.native` 需要能力、走同一张待确认表；`kivai.run` 的 options 多一个键就拒；截图以 data URL 回给 iframe；UI 转发没有产出通道，`kivai.native("kivai_output")` 会失败并在错误里说明。
- 拒绝确认后动作一次都没执行。
- 本地 MCP 插件：未打开过确认框时启用被拒；确认后启用、下一轮连上服务器；命令改过或包目录挪过要重新确认；内置包免确认；关掉插件后工具消失；云端服务器关掉自己的开关后下一轮不连；工具写 `mcp.json` 时放行规则、本地插件环境变量、新增或重开服务器会被拒；内部名 `plugin_<id>` 与 `mcpServers` 同名时两边都跳过。
- 两个工具界面、界面关闭时动作进行中、插件动作进行中关闭开关：取消/失败要说清楚。
- 模型工具名统一 `ext__<id>__<action>`；`ToolSpec` 只含 name/description/parameters，`ToolMeta` 不上线。
- `ui.host` 缺省为 `window`；显式 `embedded` 生效；非法值整包不加载。
- 内嵌进程：同一工具重复打开只有一个进程；切到会话/别的工具后 iframe 仍在跑（定时器继续）；左侧常驻工具栏只列内嵌进程（最多显示 4 个，超出收进 `+N`）；关闭进程后图标消失并回对话。
- 内嵌命令必须带本进程的 `processId`：别的进程 token、独立窗口传 token、主窗口拿原生窗口 label 都失败。
- 内嵌页面只能按自己的 process token 取包内 `ui/`；换 token、换 extension id 都 403/404。
- 确认 token 绑定到具体宿主：错误主机不会消费合法 token；关闭进程时清掉待确认项。
- 形态互斥：`embedded` 调开独立窗口被拒，`window` 不能走内嵌命令。
- 取消激活深度设置/换项目/换工作目录：内嵌进程全部结束，React 侧列表清空。

### 10.4 发布方开元模块清单

- 随仓库发布的 `builtin/modules.json` 能解析；MCP 配置工具映射到历史固定模块 id，开元插件→MCP 含 `kivai_agent_relay`。
- `schema` 不对、漏写 `tools`/`plugins`、未知字段、非法/重复 id、非法/重复 name、非法/重复包 id 都判失败。
- 同名自建模块被收编；老库按名字建的开元模块沿用 id；默认「未分类」不会被收编。
- 改名保留 id 和成员关系；两个模块互换名字不撞唯一索引；删掉条目后模块和成员关系消失，但标题栏快照保留。
- 配置缺失/写坏时清空开元包归属、直接挂在分类下，加载不失败。

## 11. 示例

### 11.1 工具 `draw`

```json
{
  "schema": 1,
  "kind": "tool",
  "id": "draw",
  "name": "画图",
  "version": "1.0.0",
  "description": "在工具界面里画图，并把 PNG 保存到工作目录。",
  "icon": "icon.svg",
  "ui": {
    "mode": "html",
    "host": "window",
    "entry": "ui/index.html",
    "title": "画图",
    "width": 960,
    "height": 640
  },
  "actions": [
    {
      "id": "save_png",
      "title": "保存图片",
      "description": "把画布内容保存为 drawings/<name>.png。",
      "parameters": {
        "type": "object",
        "properties": {
          "name": { "type": "string" },
          "data_url": { "type": "string" }
        },
        "required": ["name", "data_url"],
        "additionalProperties": false
      },
      "expose": "ui",
      "exec": {
        "kind": "file_write",
        "path": "drawings/${name}.png",
        "content": "${data_url}",
        "encoding": "data_url"
      }
    }
  ]
}
```

### 11.2 插件 `notes`

```json
{
  "schema": 1,
  "kind": "plugin",
  "id": "notes",
  "name": "笔记读写",
  "version": "1.0.0",
  "description": "给模型提供 notes/ 目录的读写能力。",
  "icon": "",
  "default_enabled": false,
  "actions": [
    {
      "id": "read",
      "title": "读笔记",
      "description": "读取 notes/<name>.md。",
      "expose": "model",
      "parameters": {
        "type": "object",
        "properties": { "name": { "type": "string" } },
        "required": ["name"],
        "additionalProperties": false
      },
      "exec": {
        "kind": "file_read",
        "path": "notes/${name}.md",
        "max_bytes": 65536
      }
    },
    {
      "id": "write",
      "title": "写笔记",
      "description": "写入 notes/<name>.md。",
      "expose": "model",
      "parameters": {
        "type": "object",
        "properties": {
          "name": { "type": "string" },
          "text": { "type": "string" }
        },
        "required": ["name", "text"],
        "additionalProperties": false
      },
      "exec": {
        "kind": "file_write",
        "path": "notes/${name}.md",
        "content": "${text}"
      }
    }
  ]
}
```

### 11.3 用 `/et` / `/ep` 让 Kivai 自己写

两个入口，走同一条路：

- 输入框「＋ → 扩展 → 工具 / 插件」：输入框上方出现 `@新建工具` /
  `@新建插件` 的标记，写一句描述发出去；
- 直接在输入框里输入 `/et`（工具）或 `/ep`（插件）：效果和上一项完全相同，
  也会挂上标记并把光标留在输入框；后面直接跟需求（`/et 做一个画板`）也支持。

命令**锁定类型**，这一轮的系统提示词不会再让模型自己判断：

- `/et` → `tool`，写入**全局扩展目录**的 `ExtensionTool/<id>/`；
- `/ep` → `plugin`，写入全局扩展目录的 `ExtensionPlugin/<id>/`。

包是全局的：装一次，所有会话和项目都看得见，不会跟着工作目录/项目走。写包时缺的
目录由写工具自动建出来（只有全局扩展目录有这条例外，别处仍然不替用户建目录）。

模型仍用这一轮的文件工具写包，写文件照常逐次确认。命令要求深度设置已激活且工作
目录可打开；没有工作目录时前端会拦住并说明原因。这一轮结束后前端会自动重读扩展
列表，新包直接出现在管理器的「自建工具/自建插件」里；也可以点面板的刷新立即看到。
这个命令只负责「写包」，不绕过清单校验、确认链或模块规则。

## 12. 与原生契约的关系

- 原生工具、扩展动作最终都是同一个 `Tool`：`name`/`description`/`parameters`/`risk`/`confirmation`/`limits`/`run`。
- `ToolSpec` 仍是**上线**给模型的唯一声明；`ToolMeta` 是宿主侧元数据，不发给服务商。
- 扩展适配器负责填 `ToolMeta`：
  - `id` = `ext__<扩展id>__<动作id>`；
  - `version` = 契约版本（v1 = 1），不是清单的 SemVer；
  - `scope` = 由位置决定（安装目录/全局扩展目录/外部关联 = `Global`）；`Workspace` / `Project` 只在旧数据的兼容路径里出现；
  - `risk` = 由 `exec.kind` 推；
  - `confirmation` = 只读 `Never`，写/HTTP 每次确认（内部 `Always`；`PerCall` 留给原生那种按参数可能放行的工具）；
  - `limits` = 清单调低后的值，宿主硬顶夹紧。
- 原生 Phase 0 只加这些元数据和一致性测试，不改变现有行为；扩展运行时、`ToolSet.ext`、管理器、标题栏、工具窗口在后续阶段实现。

## 13. 开元（内置）扩展

开元扩展就是安装目录下的普通包：

```text
<安装目录>/ExtensionPlugin/cmd_auto_approve/
<安装目录>/ExtensionPlugin/kivai_agent_relay/
<安装目录>/ExtensionTool/kivai_mcp_config/
<安装目录>/ExtensionTool/kivai_terminal/
<安装目录>/ExtensionTool/kivai_browser/
<安装目录>/ExtensionTool/kivai_appearance/
```

源文件在项目的 `src-tauri/builtin/` 下。`tauri.conf.json` 的 `bundle.resources` 把它们装到安装根目录；`scripts/copy-builtin.mjs` 在构建前把它们复制到 `target/debug`、`target/release`，让直接启动 exe 的开发态也看到同一份包。

| id | kind | 名称 | 默认模块 | 默认开关 | `capabilities` |
|---|---|---|---|---|---|
| `cmd_auto_approve` | plugin | 权限放行 | 开元插件 / 安全与权限 | 关 | `policy.auto_approve` |
| `kivai_agent_relay` | plugin | 本机 Agent 中转 | 开元插件 / MCP | 关 | `relay.host` |
| `kivai_mcp_config` | tool | MCP 配置 | 开元工具 / MCP | —（工具无开关） | `mcp.manage` |
| `kivai_terminal` | tool | 终端 | 开元工具 / 通用 | —（工具无开关） | — |
| `kivai_browser` | tool | 浏览器 | 开元工具 / 通用 | —（工具无开关） | — |
| `kivai_appearance` | tool | 主题 | 开元工具 / 通用 | —（工具无开关） | `appearance.apply`（已不需要，仅为旧包保留） |

- **`kivai_mcp_config`（MCP 配置工具）**：零模型动作，内嵌在主窗口（`ui.host = "embedded"`），靠 `mcp.manage` 获得管理桥。窗口里添加/编辑/删除**云端 HTTP** 服务器、测试连接，每台服务器卡片上有自己的启停开关；本地插件行只读显示命令、可填清单声明过的环境变量、可测试，并可用系统默认程序打开该插件自己的 `extension.json`。窗口底部**不再集中列出 `permissions.allow`**（那块列表没有关闭入口，且旧规则会让它一直挂着）；撤销放行规则可以在删除服务器时勾选「同时删除这 N 条放行规则」，修改服务器名时可勾选把这批规则迁到新名字，也可以改 `mcp.json`。文件里遗留的 stdio 行只读（可测试/删除），本地 stdio 一律做成插件后再在插件行里改环境变量。**启停判据只有每台服务器自己的开关**：云端在窗口卡片上，本地在插件卡上（开元插件或自建插件的 MCP 模块），没有另外的总开关。写回的是同一份 `mcp.json`（`mcpServers` 形状不变），手改文件同样生效，下一轮对话读取。窗口读配置时**不展开 `${VAR}`**，保存只做形状校验；只有「测试连接」才展开变量，并用安静模式连接（stderr 不进日志），错误按草稿里的 env/header 值脱敏后返回。
- **`cmd_auto_approve`（权限放行）**：确认策略插件，零动作，靠 `policy.auto_approve` 放行 `kivai.command` / `kivai.shell` 两档确认；默认关，用户要打开开关并逐项授权范围才生效（§3.5）。它只决定问不问，不改路径边界、程序黑名单、上限和能力授权。
- **窗口来源**：`<包>/ui/index.html`，和所有工具一样经 `kivai-ext` 协议按静态文件服务。CSP 与其他扩展窗口相同（`connect-src 'none'`），所有动态字符串走 `textContent`。
- **桥接边界**：`window.kivai.mcp.*`（`read` / `save` / `remove` / `setEnabled` / `test` / `allowRemove` / `openConfig` / `localEnvSave` / `pluginTest` / `pluginConfigOpen` / `relayInfo` / `relayDirOpen`）只对声明了 `mcp.manage` 的窗口注入；宿主页按窗口信息里的能力再挡一次；后端每个命令按调用窗口所属包的清单能力做最终鉴权。别的扩展窗口、主窗口都调不动。
- **模块**：开元包每次加载都按发布方清单 `builtin-modules.json` 重建归属（见 §8.1），模块行标成只读；配置文件缺失时清空归属、直接挂在开元分类下。开元包不能移除、不能拖到自建模块。
- **`kivai_terminal`（终端）**：`ui.mode = "terminal"`、`ui.host = "embedded"`、零动作、零能力。界面由宿主画（xterm.js），后端直接开 ConPTY（`portable-pty`），默认 PowerShell，窗口里可开多个标签页、下拉可选 cmd。**模型看不到也调不动它**：不在工具表里、没有动作、没有桥方法、包代码不运行；四个终端命令只接主窗口并且只认这个开元工具的内嵌进程（`require_terminal_host`）。左侧常驻工具栏里和别的内嵌进程一样有图标，切走继续跑。进程关闭 / 取消激活深度设置 / 换工作目录 / 退出应用时连同整棵进程树收掉。
- **`kivai_browser`（浏览器）**：`ui.mode = "browser"`、`ui.host = "embedded"`、零动作、零能力。标签页在地址栏上方；地址栏按 ‹ › ↻「前往」地址 ↗ 排列，地址没变或为空时「前往」= 刷新，↗ 只在打开过有效 http(s) 页面或随包操作文档后可用，点了交给系统默认浏览器。网页用系统 WebView2 渲染成原生子视图，Cookie/登录状态和主 webview 共用默认用户数据目录，退出重开还在；**没有确认框**，页面也碰不到 Kivai 的数据和权限。默认模型驱动不了它（点击、输入仍然没有工具；`browser_*` 命令只接主 webview + `require_browser_host`），只能通过 `kivai_read_page` 只读当前活动标签，且只在本轮用户明确要求时（§3.2）。**完全权限**下多一个只在该档出现的 `kivai_browser` 工具：打开网址、前进/后退/刷新、列出/新建/切换/关闭标签页；它只驱动用户已经打开的这个进程，自己不创建界面，也不把页面内容交给模型。
- **管理器显示**：`path` 是真实的安装目录路径，`capabilities` 是清单里的能力；不给「移除」入口。
