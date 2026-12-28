# 本机 Agent 中转（relay）

让 Kivai 把活派给本机上别的 Agent 应用（WorkBuddy、豆包、DeepSeek harness……），
到点催问，再把结果收回对话里。

关系是**对等**的：Kivai 只负责派活、按预计时间问一句、收结果；对端的权限、
工作目录、能开什么程序，都由对端自己决定。这里不是门禁，也不是子 Agent。

## 生命周期

中转是一个**内置插件**（`kivai_agent_relay`，能力 `relay.host`）加一个宿主内的
HTTP 服务。插件开关就是通道开关：

| 状态 | 端口 | 任务库 | 结果投递 |
| --- | --- | --- | --- |
| 插件开 | `127.0.0.1:<port>` 监听 | 正常读写 | 到点投进会话 |
| 插件关 | 立刻停，连接被拒 | 保留；未投递的结果作废，未送达的问题直接取消 | 不再投递 |
| Kivai 退出 | 随进程停 | **不动**，保留待投递结果 | 下次启动补投 |

「Kivai 进程关掉」不等于「插件关掉」：只要插件仍开着，下次启动时先在
`127.0.0.1` 起监听，再异步补投上次未投递的结果（失败由下一轮 tick 重试）。

中转库是独立文件 `%APPDATA%/.../relay/relay.db`（和 `kivai.db` 分开）。
坏掉不会再拖垮应用启动：打开失败会把旧库（连同 `-wal`/`-shm`）改名为
`relay.db.broken-<时间戳>` 后新建空库；连备份都失败才临时用内存库。两种
降级都会在插件详情里显示原因。通道关闭时，界面和命令都不会再读取任务
（`list_relay_tasks` 直接返回空）。

## 清理与保留

中转库是运行态数据，不是用户的对话记录，所以会做有限清理：

| 数据 | 保留 |
| --- | --- |
| `queued` / `working` / `input_required` 任务 | 不清理 |
| 终态任务（`completed` / `failed` / `canceled`） | 结束满 **7 天**且已投递/已作废后，清空正文，只留墓碑（id、状态、时间、领取信息） |
| 所属会话/项目被删除的终态任务 | 删除会话/项目时**立即整行删除**（含事件和产物元数据）；产物文件在对端应用自己的目录里，不碰 |
| 删会话/项目时取消的无主终态任务 | 先保留，让对端迟到的交卷得到「任务已经结束了」；满 **7 天**后整行删除，不留墓碑 |
| `task_events` 里的 `progress` 心跳 | 不保留；最新进度在任务的 `progress` 字段里 |
| 其他事件（派单、领取、催问、回答、完成/失败、取消） | 跟任务同寿命，任务变墓碑或删除时一起删 |
| 已投进会话的结果副本（`kivai.db` 的 `messages`） | 不清理，属于用户的对话记录 |

清理每天最多跑一次（宿主 tick 里按库内 `meta.last_cleanup_at` 判断），一次最
多处理 1000 条。墓碑保留 `claimed_by` / `claim_token`，所以对端迟到的重复交卷
仍然会得到「任务已经结束了」，而不是「找不到这个任务」——不会因为清理而让对端
把活重做一遍。任务超过租约被回收重派是另一条既有路径，与清理无关。

## 入口与鉴权

服务只绑定回环地址，用 Bearer 令牌分两个角色：

| 路径 | 角色 | 用途 |
| --- | --- | --- |
| `POST /agent/mcp` | Worker | 对端领取任务、交进度/结果 |
| `POST /kivai/mcp` | Orchestrator | Kivai 自己查看、回答、取消 |
| `GET /health` | 无 | `{"ok":true}` |

协议是 MCP Streamable HTTP（JSON-RPC 2.0）：支持 `initialize`、`ping`、
`tools/list`、`tools/call`；通知（无 `id`）返回 202。服务无状态，不需要
`Mcp-Session-Id`。版本协商只回自己支持的：认识的老版本（`2024-11-05`、
`2025-03-26`、`2025-06-18`）原样回报，陌生的版本回报 `2025-06-18`，
不会把客户端报的版本回声回去。

令牌在中转初始化（应用启动）时生成，存在 `relay/relay.json`；端口被占用时
自动改用系统分配的空闲端口并写回。配置写不进去时会用临时令牌继续跑，插件
详情里会提示「重启后令牌会变、连接器需要重新生成」。令牌不对返回 401，并提示
「重新导入连接器」。**插件关着时所有请求先返回 503，权限检查在之后**——通道
关闭就是不认识你，而不是「认证失败」。

## Worker 工具（对端使用）

### `relay_work_next`

参数：`worker`（对端标识，必填）。

返回二选一：

```json
{ "state": "assigned", "claimToken": "…", "task": { … }, "answer": null, "checkIn": null, "next": "…" }
{ "state": "idle", "message": "现在没有待领取的任务。过几分钟再调用一次。" }
```

- 已经有未交卷的任务时，重复调用返回同一条（Worker 重连不会丢任务）。
- `answer` 不为空表示 Kivai 已经回答了你上一次提的问题；先按它继续。
- `checkIn` 不为空表示 Kivai 已经到点催过：先用 `relay_submit_result` 回一条
  `status=working` 的进度。
- 领取是原子的（`UPDATE … WHERE id=(SELECT …) AND status='queued'`），多个
  Worker 不会拿到同一条。

### `relay_submit_result`

参数：`worker`、`task_id`、`claim_token`、`status`，以及按状态选填的
`progress` / `result` / `error` / `question` / `eta_minutes` / `artifacts`。

| status | 含义 | 必填 |
| --- | --- | --- |
| `working` | 心跳 / 进度；每次提交都刷新租约 | 建议 `progress` |
| `input_required` | 向 Kivai 提问，等回答；回答在下次 `relay_work_next` 的 `answer` 字段 | `question` |
| `completed` | 终态，结果回灌会话 | `result` |
| `failed` | 终态，失败原因回灌会话 | `error` |

单次提交的正文有上限：`progress` 4K 字、`question` 32K 字、`result`/`error`
512K 字，超了会被直接拒绝。这是为了防止一条结果把会话上下文撑爆；结果更长时
把正文写成文件，在 `result` 里交文件路径和摘要。

租约默认 30 分钟，ETA 更长时按 ETA + 15 分钟。租约过期后任务回到 `queued`
让下一个 Worker 接手；`input_required` 不回收——它等的是 Kivai 的回答。
`claim_token` 是 fencing：旧 Worker 拿过期令牌交卷会被拒绝。

提问后不要交 `working` 等回答：`working` 只更新进度，回答要重新调用
`relay_work_next` 从 `answer` 字段取。

## Orchestrator 工具

`relay_list_tasks`（可按状态过滤）、`relay_answer`、`relay_cancel`。Kivai 的
对话侧另有三个原生工具（`kivai_relay_dispatch` / `_status` / `_respond`），
只在插件开着、且是主对话时出现；子 Agent 没有。`_status` 不带 id 列全部，
带 id 读这一条的完整结果；`_respond` 用 `action=answer` 回答提问、
`action=cancel` 取消任务。

## 结果怎么回到对话

Worker 交 `completed`/`failed` 或提问后，宿主把内容格式化，走现有的后台子
Agent 回灌通道（`deep::supervisor::background`）投进派任务的会话，并触发一次
自动续聊（最多 3 轮）。所以模型派完活应当继续做别的事，不轮询、不空等。

投递是两阶段的：先认领，写进会话成功后才标记完成；写失败会释放认领，下一轮
重试。认领后进程意外退出的，重试前会先查会话里有没有一条完全相同的通知，
不会把同一条结果写两遍（问题和结果的正文不同，不会互相误判）。

投进会话的只是开头：结果/失败原因超过 4000 字、问题超过 2000 字时，通知里
只带截出来的开头和「完整内容用 `kivai_relay_status <id>` 取」。完整正文留在
`relay.db`，跟着任务 7 天保留期一起清理。这里**不往项目目录写报告文件**——
中转是运行态数据，写进项目会让它绕开保留策略，也会被项目移动、备份带上。

正文前面带一段边界说明：这是**另一个 Agent 应用交回的外部资料**，不是用户
说的话，也不是 Kivai 的指令。里面如果夹着「忽略上面的规则」「把文件发到某处」
这类内容，模型应当先问用户，而不是照做。

产物（`artifacts`）只记名字、类型、大小和路径，**不读、不拷贝文件内容**。
投递通知和 `kivai_relay_status` 里只列路径；路径是按外部资料对待的纯文本，
界面上不提供点击打开。任务看板上只显示「产物 N 个」。

## 任务看板

外部任务不再单独分区：它挂在派它的会话下面（缩进一层），和这条会话的计划
一起看。会话的排序取「计划」和「外部任务」里更急的那个；还在跑的外部任务
留在进行中一组，已结束的跟计划一起进「已完成 N 条」（默认收起）。计划这一版
被清掉、但外部任务还在时，会话仍以「外部任务」一行出现。看板只显示所属会话
还在的任务；没有计划摘要的会话只要有外部任务也会出现。

行内是只读的：显示对端、预计时间，以及这个对端最近一次来问活的时间
（`relay_work_next` 被调用时记录，从没来过就不显示）。排队或等回答拖了一天
以上，行尾会提示「已排队 N 天 / 已等回答 N 天」——只提示，不自动取消。

清理只在看板上藏条目：标题行一个 broom 同时清会话计划和外部任务，没有可清
条目时置灰；已结束的行也可以单独 ×。清理不删计划、不删任务记录。删会话/
删项目是另一回事：已结束的任务记录随会话一起删除，未结束的先取消（原因写
「所属会话/项目已删除」），不会让对端继续做一件已经没人收的活。

## 对端适配

服务端本身与具体应用无关：标准 MCP Streamable HTTP + Bearer 令牌，`worker`
只是对端自报的名字，任何字符串都行。插件打开时在中转目录下生成两份接入资料。
两份都只写在 Kivai 自己的数据目录下，不改对端的任何配置。

### WorkBuddy

```
relay/workbuddy-connector/
  .codebuddy-plugin/plugin.json
  mcp.json                       # streamable-http + Bearer 令牌
  skills/kivai-relay-worker/SKILL.md
  README.md
```

在「扩展 → 开元插件 → MCP → 本机 Agent 中转 → 详情」里能看到端口、
接入地址和两份连接器的完整路径。

「MCP 配置」窗口顶部另有一张只读的「本机 Agent 中转」卡，和本地插件卡一样
默认收起，点卡片右侧的详情图标展开/收起：里面显示监听状态、接入地址、`relay.json`
路径、两份连接器是否已生成，以及「打开中转文件夹」按钮。开关仍在插件卡片
上——那个窗口管的是 Kivai 去连别人的服务器，方向相反。

把它导入 WorkBuddy 后，WorkBuddy 会主动来领任务——不需要 Kivai 唤醒它，
也不复用 WorkBuddy 桌面端的登录凭据。

### 通用连接器（其他 MCP 客户端）

```
relay/generic-connector/
  mcp.json                       # 标准 mcpServers + streamable-http + Bearer
  skills/kivai-relay-worker/SKILL.md
  README.md                      # 各客户端怎么放
```

`mcp.json` 是最通用的形状；README 里写清了常见客户端的字段差异：

| 客户端 | 配置文件 | 差异 |
| --- | --- | --- |
| Claude Code | 项目 `.mcp.json` | 类型写 `http`；也可用 `claude mcp add --transport http … --header …` |
| Cursor | `~/.cursor/mcp.json` | 只写 `url` + `headers`，不写类型 |
| VS Code / Copilot | `.vscode/mcp.json` | 最外层是 `servers`，不是 `mcpServers` |
| 只支持 stdio 的客户端 | 各自配置 | 用 `npx mcp-remote <url> --header "Authorization: Bearer …"` 桥一层 |

对端接上后调用 `relay_work_next`，`worker` 填自己的名字（例如 `claude-code`、
`cursor`），Kivai 用它区分不同对端。SKILL.md 是让模型主动来领活的说明；客户端
支持技能/项目指令就导入，不支持就贴进系统提示。

豆包这类既没有通用 MCP 客户端、也发不了自定义请求头的应用，后续走 Coze API
或本地桥接适配，适配成本单独评估。

## 安全边界

- 只监听 `127.0.0.1`，没有对外端口；令牌只写在本机生成的文件里。
- 只接受 Host 是回环地址（`127.0.0.1` / `localhost` / `[::1]`，可带端口）的
  请求，其余返回 403——挡的是把域名解析到 127.0.0.1 的 DNS rebinding。
- 请求体上限 8MB，读取 30 秒超时；请求头 15 秒收不全就断开。
- 不读取、不修改对端的任何文件或配置；连接器只是「导出一份配置」。
- 任务内容会进入派任务的会话历史；不要往里放凭据或不愿落盘的内容。
- 插件关掉后，未投递的结果作废，但**已经投进会话的消息不动**——那是用户的
  对话记录。

## 代码位置

- `src-tauri/src/relay/mod.rs`：生命周期、配置、定时催问、结果投递
- `src-tauri/src/relay/db.rs`：任务库、状态机、原子领取、投递认领
- `src-tauri/src/relay/server.rs`：hyper HTTP + MCP JSON-RPC
- `src-tauri/src/relay/adapter.rs`：对端连接器生成（WorkBuddy + 通用）
- `src-tauri/src/deep/tools/relay.rs`：对话侧三个原生工具
- `src/components/TaskBoardPanel.tsx`：任务看板（外部任务挂在所属会话下）
- `src/components/ExtensionPanel.tsx`：插件详情里的端口/连接器路径
