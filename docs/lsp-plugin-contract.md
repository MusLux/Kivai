# LSP 插件合约（v1）

> 状态：契约 v1，仅文档。Kivai 宿主**没有**原生 LSP 运行时、协议实现或语言表。
> 这份文档约束「每种语言一个薄插件包」怎么写；它不是宿主已经校验的清单字段，
> 而是插件作者的义务。和 `extension-format.md` §3.6 的 `mcp` 块配合阅读。

## 0. 定位

LSP 走「本地 stdio MCP 插件」这条既有路线：

```text
Kivai 深度循环
  └─ 本地 MCP 服务器（插件包里的桥）
       ├─ MCP: initialize / tools/list / tools/call（换行 JSON-RPC）
       └─ LSP: initialize / didOpen / definition / references …（Content-Length）
```

- 宿主只认识 MCP，不认识 LSP；`Content-Length`、0-based 位置、`file://` URI、
  `publishDiagnostics` 都由插件内部处理。
- 一种语言一个包，包内自带或调用该语言的语言服务器。不要做一个「万能 LSP 插件」
  再从配置里选语言：那会把语言表和服务器发现逻辑重新塞回一个包里，和「薄插件」
  的目标相反。
- 本轮明确不做：原生 LSP、持久 MCP 池、自动下载语言服务器、编辑后自动诊断回灌、
  只读 MCP 自动免确认。详见 §11。

## 1. 包形状

```text
ExtensionPlugin/lsp_rust/
├─ extension.json
├─ icon.svg
└─ server/
   ├─ index.js          # MCP 入口；stdio 换行 JSON-RPC
   └─ ...               # 桥的依赖，随包提供
```

`extension.json` 示例：

```json
{
  "schema": 1,
  "kind": "plugin",
  "id": "lsp_rust",
  "name": "Rust 代码智能",
  "version": "0.1.0",
  "description": "通过本地 rust-analyzer 提供定义、引用、悬停和符号查询。",
  "icon": "icon.svg",
  "default_enabled": false,
  "capabilities": [],
  "actions": [],
  "mcp": {
    "command": "node",
    "args": ["server/index.js"],
    "env": {
      "KIVAI_LSP_COMMAND": "rust-analyzer",
      "KIVAI_LSP_ARGS": "[]"
    }
  }
}
```

约束：

- `kind` 必须是 `"plugin"`；`actions` 必须是 `[]`；不能带 `policy`、`voice`、`ui`。
- 本地 MCP 插件不需要任何 capability，`capabilities` 建议写 `[]`。不要声明
  `mcp.connect`（已废弃）或 `process.run`。
- `command` / `args` / `env` 就是 §3.6 的规则；`cwd` 永远是**规范化后的包根**，
  不是用户工作区。
- 依赖必须随包提供。运行时不得执行 `npm install`、`npx`、`uvx`、`pip install`
  这类在线安装。语言服务器本身可以由用户预装，也可以在包内带二进制。
- 用户第一次打开插件开关前，会看到将要执行的命令并要求确认；确认绑定
  `command + args + env` 的哈希和包根。随程序发布的内置包免这一步。宿主不哈希
  包内脚本内容。

## 2. MCP 工具面

工具名用服务器本地名；宿主加前缀后，模型看到的是
`mcp__plugin_<包 id>__<工具名>`。**工具名一旦发布不要改**，因为「总是允许这个工具」
按这个线上名持久化。

| 工具 | 要求 | 参数 | 返回 |
|---|---|---|---|
| `definition` | 必选 | `path`, `line`, `column?`, `symbol?`, `root?` | 0-20 个位置，每行 `绝对路径:行:列  符号  |  <截短的行文本>` |
| `references` | 必选 | 同上，另加 `include_declaration?`, `limit?`, `offset?` | 0-200 个位置，按行；截断时明说还有多少 |
| `hover` | 推荐 | `path`, `line`, `column?`, `symbol?`, `root?` | 纯文本或 Markdown，建议 ≤16KB |
| `document_symbols` | 推荐 | `path`, `root?` | 缩进树，每项 `行:列 名字 (kind)` |
| `workspace_symbols` | 推荐 | `root`（必填）, `query`, `limit?`, `offset?` | 平铺列表，绝对路径 |

规则：

- `path` 必须是**绝对原生路径**。相对路径直接拒绝，并在错误里提示模型先取得
  绝对路径（例如用 `kivai_list_dir` / `kivai_read_file`）。
- `line` 和 `column` 都是 **1-based**。`column` 默认 1。
- `symbol` 可选；给了就在该行找第一次出现的子串，覆盖 `column`，避免模型数不清
  CJK/emoji 的列。找不到时返回明确错误，或退回 `column`，但要在描述里说清楚。
- `root` 可选；`workspace_symbols` 必填。`root` 必须是绝对路径；给了就必须包含
  `path`，否则拒绝。
- `limit` 默认 100，最大 200；`offset` 从 0 开始。
- 返回值只给文本，不给 base64 图片/音频/资源链接。空结果用明确句子，例如
  「没有找到定义」，不要返回空字符串。
- 真正的协议/服务器错误用 MCP `isError: true`；「没找到」不是错误。
- 工具描述必须自带这些规则，因为模型主要看工具描述，不一定读这篇文档。

建议的工具名是稳定的英文标识，不要用一个 `lsp` 工具加 `method` 参数：那样
「总是允许这个工具」会把整个 LSP 面一次放行，确认粒度太粗。

## 3. 路径、位置与 URI

- 工具面对外 1-based；LSP 内部 0-based。插件负责 `line - 1`、`character - 1`。
- LSP 的 `character` 是 **UTF-16 code unit**，不是字节、也不是 Unicode 标量。
  CJK、emoji、组合字符都要按 UTF-16 换算。
- 输入输出都用原生绝对路径；内部转 `file:///C:/...`。处理盘符大小写、百分号
  编码、UNC 路径；解析失败时返回可读错误。
- LSP 返回非 `file:` URI（例如 Java 的 `jdt://`）时，照样输出并在行首标
  `[非文件 URI]`，不要静默丢弃。
- 宿主不会通知插件「模型刚改过文件」。每次位置查询前重新读盘，按磁盘原文
  `didOpen` / `didChange` 全文；不要缓存文件内容。CRLF 按原样同步，位置按行语义。
- 文件编码按 UTF-8 处理；遇到非 UTF-8 文件返回明确错误，不要猜编码。

## 4. 工作区根

优先级：

1. 显式 `root` 参数；
2. 从 `path` 向上找最近的语言标记文件；
3. `path` 所在目录。

标记文件示例：

- Rust：`Cargo.toml`
- TS/JS：`tsconfig.json`、`jsconfig.json`、`package.json`
- Python：`pyproject.toml`、`setup.py`、`setup.cfg`
- Go：`go.mod`
- C/C++：`compile_commands.json`、`CMakeLists.txt`、`.clangd`
- Java/Kotlin：`pom.xml`、`build.gradle`、`build.gradle.kts`
- 通用：`.git`

规则：

- 根目录要 `canonicalize`；显式 `root` 不包含 `path` 时拒绝。
- **禁止**用进程 `cwd`（包根）、包内相对路径、宿主环境变量或编辑器状态推断
  工作区。宿主不注入工作区。
- 每个 MCP 服务器进程内按 canonical root 缓存语言服务器；最多 2 个根。第三个
  不同根返回明确错误，v1 不支持多根 workspace。
- `workspace_symbols` 没有文件可推导，必须给 `root`。

## 5. 语言服务器发现与握手

`mcp.env` 里约定三个变量，插件提供默认值，用户可以在「MCP 配置」里按 key 覆盖：

| 变量 | 含义 |
|---|---|
| `KIVAI_LSP_COMMAND` | 语言服务器可执行文件：绝对路径、相对包根路径，或 PATH 上的名字 |
| `KIVAI_LSP_ARGS` | JSON 字符串数组；解析失败时报明确错误 |
| `KIVAI_LSP_TIMEOUT_MS` | 可选；插件自己的请求预算 |

解析顺序：显式绝对路径 → 相对包根 → PATH。

- 找不到服务器时，MCP `initialize` 和 `tools/list` **仍必须成功**，只是工具调用
  返回「缺哪个可执行文件、去哪儿装」的错误。不要让整个插件连不上。
- 禁止自动下载、禁止在线安装、禁止偷偷执行包管理器。
- LSP 握手：`initialize` 带 `rootUri` / `rootPath` / 单个 `workspaceFolders`，
  发 `initialized`，对目标文件 `didOpen`；检查服务器是否声明
  `definitionProvider` / `referencesProvider` / `hoverProvider` /
  `documentSymbolProvider` / `workspaceSymbolProvider`，不支持就明确报错。
- 服务器崩溃后，每个根每轮最多重启一次，避免崩溃循环。

## 6. 进程生命周期

- 宿主**每条用户消息**启动一个 MCP 服务器进程，这条消息结束时关闭；不是常驻。
  插件不得假设跨消息存活。
- MCP `initialize` 必须快速返回（建议 <1s）；`tools/list` 必须静态，不能等语言
  服务器启动或索引。
- 语言服务器在第一次工具调用时才懒启动，按根复用，随插件进程一起退出。
- 语言服务器必须是插件进程的子进程。禁止 `detached`、守护进程、Windows 服务、
  计划任务、固定端口、Unix socket、PID 文件、全局锁。
- stdin EOF / EPIPE 视为关闭信号：杀掉语言服务器进程树并退出。不要依赖宿主发送
  MCP `shutdown` / `exit`。
- 宿主可能为「测试连接」或提示词选择器再启动短命实例；不要假设单例，不要占端口。
  合约建议不声明 `prompts`，避免提示词选择器另起一个进程。

## 7. 超时、取消与输出上限

宿主硬指标：

- MCP `initialize` 最多等 20 秒；
- 单条 MCP 请求最多等 120 秒；
- 单个工具结果 64KB 截断，并注明剩余字节；
- 一台服务器最多 200 个工具。

插件预算建议：

- MCP `initialize` <1s；`tools/list` 静态；
- LSP 启动 + initialize ≤15s；
- `definition` / `references` ≤30s；`hover` ≤10s；
- 单次 `tools/call` 总时长 ≤60s，给宿主留余量。

- 宿主取消（Esc / 停止）只是不再等这条请求，**不会**发送 MCP
  `notifications/cancelled`，也不会发送 LSP `$/cancelRequest`。插件必须自己超时，
  不能无限挂起。
- 插件自限建议 48KB / 200 条；超限时写明「还有 N 处没给，请缩小查询或调小
  limit」，避免宿主的 64KB 截断把最后一行切坏。
- 不做流式、不做进度通知；一次调用一次结果。

## 8. 确认与权限

- 每个 MCP 工具默认都要确认。用户可以点「本轮都允许这个工具」或「总是允许这个
  工具」；后者写进 `mcp.json` 的 `permissions.allow`，按线上名精确匹配。
- **完全权限**：本轮跳过所有确认，包括 MCP。
- **仅可查看**：MCP 工具当前整体不可见（`required_mode` 默认 `Default`）。LSP
  工具需要「默认权限」或更高。
- 独立确认策略插件的 `mcp.call` 范围会放行**所有** MCP 工具，不是按服务器，也
  不是只读识别；带 `mcp` 块的插件自己不能声明 `policy.auto_approve`。
- 本合约不新增「只读 MCP 自动免确认」清单或运行期判据。宿主无法验证插件真的
  只读；这是作者义务和用户信任边界。

## 9. 安全边界

- MCP 插件和它启动的语言服务器都是**未沙箱**的用户进程：能读用户能读的文件、
  能联网、能启动子进程。宿主不中介 LSP 的文件/网络访问。
- 首次启用确认绑定命令哈希和包根，**不绑定**包内脚本内容、依赖内容或 PATH 解析
  结果；脚本被改、PATH 上换了同名程序，旧确认仍然有效。
- 用户对 `mcp.env` 的覆盖不进命令哈希。
- 语言服务器可能执行项目代码（构建脚本、proc macro、TS 插件等）；只应在可信项目
  里使用。
- 宿主只清理直接进程树；插件不得让语言服务器脱离进程树。
- v1 只定义只读操作，不定义 rename / code action / format / workspace edit /
  executeCommand。宿主无法强制插件不写文件。
- stderr 最后 30 行可能在连接失败时展示给用户；不要打印文件内容、令牌或密钥。
- 工具参数会进确认预览、会话轨迹和回放；不要把秘密放在参数里，用 `mcp.env`。

## 10. 宿主保证 / 宿主不保证

### 宿主当前保证

- stdio MCP 是**每行一条 JSON-RPC**，不是 LSP 的 `Content-Length` 分帧。
- 协议版本 `2024-11-05`；只发 `initialize`、`notifications/initialized`、
  `tools/list`、`tools/call`（提示词另说）。
- 请求 `id` 是数字；服务器必须原样回数字 `id`。字符串 `id` 会被忽略，直到超时。
- 非 JSON 的 stdout 行会被忽略；stderr 会被读干，保留最后 30 行。
- `cwd` 是规范化包根；`env` 来自清单默认值加用户覆盖。
- 每条用户消息建连，结束时杀进程树（Job Object + `taskkill /T /F`）。
- 每个 MCP 工具默认确认；按线上名单工具放行；完全权限跳过确认。
- 输出 64KB 截断并注明剩余；初始化 20 秒；单请求 120 秒；每台最多 200 个工具。
- 深度循环当前串行执行 MCP 工具（`parallel_safe` 默认 `false`）。

### 宿主当前不保证

- 不注入工作区根目录、`cwd` 或编辑器状态；没有活动文件/光标/选区。
- 不发送 MCP 取消通知，也不发送 LSP `$/cancelRequest`。
- 不转发 `notifications/progress`、日志、`publishDiagnostics`。
- 不支持服务器反向请求（`roots/list`、`sampling/createMessage` 等）；发了也没人回。
- 不保持 MCP/LSP 进程跨消息存活；每条消息冷启动。
- 不检测、不安装、不升级语言服务器。
- 不校验工具返回的路径/行号/URI 是否真实。
- 不限制插件子进程数量、内存或 CPU。
- 不按文件内容做首次启用确认；不保证 PATH 解析到同一个二进制。
- 不保证工具在「仅可查看」下可用；不保证按需加载模式下 MCP 组自动加载。
- 不保证插件一定被单实例启动（测试连接/提示词选择器可能另起）。
- 不做编辑后自动诊断回灌。

## 11. 非目标

- 宿主原生 LSP 运行时、协议实现、语言表。
- 持久 MCP 池或后台常驻 LSP。
- 自动下载/安装语言服务器。
- 编辑后自动诊断注入。
- 只读 MCP 自动免确认或运行期只读判定。
- rename、code action、format、workspace edit、executeCommand。
- 多根 workspace、项目级 `mcp.json`、LSP over HTTP/socket。
- 宿主侧符号索引或缓存。

## 12. 作者自检清单

- 包能安装，首次启用确认出现，开关能开。
- 未装语言服务器时 `tools/list` 仍成功，调用报清晰错误。
- `kivai_read_file` 的行号与 LSP 工具返回的行号对得上（都是 1-based）。
- 嵌套目录文件能推导出正确根；相对路径被拒绝。
- CJK/emoji 行用 `symbol` 或正确的 UTF-16 列能定位。
- 300 条 references 时输出有截断说明，没有被切坏的尾巴。
- 消息结束时任务管理器无残留 `node` / `rust-analyzer` / `gopls`，无监听端口。
- 首次调用弹确认；本轮允许后同工具不再问；换工具再问；总是允许写入 `mcp.json`。
- 完全权限不弹；仅可查看看不到 MCP 工具。
- 用 `kivai_edit_file` 改文件后再查定义，插件看到的是新内容。
- 取消后界面不挂，下一条消息新进程正常。
