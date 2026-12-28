//! 对端适配器：生成「对端怎么连上中转」的连接器文件。
//!
//! 中转服务本身与具体应用无关（标准 MCP Streamable HTTP + Bearer 令牌），
//! 这里生成两份接入资料：
//!
//! - `workbuddy-connector/`：WorkBuddy 的 Agent Plugin 格式，带
//!   `.codebuddy-plugin/plugin.json`，可以整个文件夹导入；
//! - `generic-connector/`：通用格式，一份 `mcp.json` 加 README，给任何支持
//!   远程 MCP + 自定义请求头的客户端（Claude Code、Cursor、VS Code……）用。
//!
//! ## 为什么是「生成文件」而不是「调对端的安装接口」
//!
//! WorkBuddy 的连接器以目录形式存在（`.codebuddy-plugin/plugin.json` +
//! `mcp.json` + `skills/`），导入是用户在自己的界面里点一下。Kivai 不该去改
//! 别的应用的配置目录——那既脆弱又越界。这里只在**自己的数据目录**下生成
//! 可以直接导入/粘贴的配置，用户自己拿去用。
//!
//! ## 令牌跟着插件走
//!
//! `mcp.json` 里带着回环地址和 Bearer 令牌。端口或令牌变了就整体重写；
//! 用户把文件夹复制走之后，旧令牌自然失效，需要重新导入——这和「插件关了
//! 中转就停」是同一个口径：配置的生命周期跟着插件/中转本身。
//!
//! ## 为什么还写 SKILL.md
//!
//! 光有 MCP 工具，对端的模型不会自己想到「该去领活了」。技能文件把轮询时机、
//! 交卷格式、以及「这是对等协作、不是权限申请」说清楚，让模型在拿到任务时按
//! 固定套路走，而不是每次自由发挥。

use crate::relay::RelayConfig;
use serde_json::json;
use std::path::Path;

pub const CONNECTOR_DIR: &str = "workbuddy-connector";
pub const GENERIC_DIR: &str = "generic-connector";
const CONNECTOR_NAME: &str = "kivai-relay";
const MIN_WORKBUDDY: &str = "4.24.0";

/// 生成（或刷新）两份连接器。每次插件打开都会跑一遍：端口/令牌变了，
/// 文件就跟着变，不需要用户手动改。任何一份写失败都不影响中转本身。
pub fn ensure_all(relay_dir: &Path, cfg: &RelayConfig) -> Result<(), String> {
    let mut errors = Vec::new();
    if let Err(e) = ensure_workbuddy(relay_dir, cfg) {
        errors.push(format!("WorkBuddy 连接器：{e}"));
    }
    if let Err(e) = ensure_generic(relay_dir, cfg) {
        errors.push(format!("通用连接器：{e}"));
    }
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors.join("；"))
    }
}

/// 生成（或刷新）WorkBuddy 连接器。
pub fn ensure_workbuddy(relay_dir: &Path, cfg: &RelayConfig) -> Result<(), String> {
    let root = relay_dir.join(CONNECTOR_DIR);
    write(
        &root.join(".codebuddy-plugin/plugin.json"),
        &pretty(&plugin_json()),
    )?;
    write(&root.join("mcp.json"), &pretty(&mcp_json(cfg)))?;
    write(
        &root.join("skills/kivai-relay-worker/SKILL.md"),
        &skill_md("workbuddy"),
    )?;
    write(&root.join("README.md"), README)?;
    Ok(())
}

/// 生成（或刷新）通用连接器：标准 MCP 配置 + 各客户端接法说明。
///
/// 这里不做针对每个客户端的预设文件，只给一份最通用的 `mcp.json` 和一份
/// README，把字段差异写清楚——客户端的配置格式还在变，生成一堆预设反而
/// 更容易过期。
pub fn ensure_generic(relay_dir: &Path, cfg: &RelayConfig) -> Result<(), String> {
    let root = relay_dir.join(GENERIC_DIR);
    write(&root.join("mcp.json"), &pretty(&generic_mcp_json(cfg)))?;
    write(
        &root.join("skills/kivai-relay-worker/SKILL.md"),
        &skill_md("your-app-name"),
    )?;
    write(&root.join("README.md"), &generic_readme(cfg))?;
    Ok(())
}

fn plugin_json() -> serde_json::Value {
    json!({
        "$schema": "https://agent-plugins.org/schemas/1.0.0/plugin.schema.json",
        "name": CONNECTOR_NAME,
        "version": "1.0.0",
        "description": "从 Kivai 领取本机任务并交回结果。Kivai 只负责派活和收结果，不管控 WorkBuddy 的权限、文件或执行。",
        "keywords": ["mcp", "skills"],
        "extensions": {
            "ai.workbuddy": {
                "schemaVersion": "1.0.0",
                "display": {
                    "name": "Kivai Agent 中转",
                    "name_zh": "Kivai Agent 中转",
                    "name_en": "Kivai Agent Relay",
                    "description_zh": "从 Kivai 领取本机任务并交回结果。适合把写作、排版、资料整理这类活交给 WorkBuddy，做完自动回到 Kivai 的对话里。",
                    "description_en": "Claim local tasks from Kivai and submit results. Kivai only dispatches work and collects results; it does not control WorkBuddy's permissions, files, or execution.",
                    "examples_zh": [
                        "看看 Kivai 有没有派给我的任务",
                        "领取 Kivai 的任务并做完交回去",
                        "把 Kivai 那边等着的活处理一下"
                    ],
                    "examples_en": [
                        "Check whether Kivai has a task for me",
                        "Claim a Kivai task and submit the result",
                        "Work on the pending tasks from Kivai"
                    ]
                },
                "policy": {
                    "mcpServers": {
                        CONNECTOR_NAME: { "timeout": 60000 }
                    },
                    "minWorkbuddyVersion": MIN_WORKBUDDY
                }
            }
        }
    })
}

fn mcp_json(cfg: &RelayConfig) -> serde_json::Value {
    json!({
        "$schema": "https://agent-plugins.org/schemas/1.0.0/mcp.schema.json",
        "mcpServers": {
            CONNECTOR_NAME: {
                "type": "streamable-http",
                "url": format!("http://127.0.0.1:{}/agent/mcp", cfg.port),
                "headers": {
                    "Authorization": format!("Bearer {}", cfg.worker_token)
                }
            }
        }
    })
}

/// 通用客户端的 `mcp.json`：不带 agent-plugins 的 `$schema`，用 MCP 规范的
/// `streamable-http` 类型。README 里说明各客户端要改哪些字段。
fn generic_mcp_json(cfg: &RelayConfig) -> serde_json::Value {
    json!({
        "mcpServers": {
            CONNECTOR_NAME: {
                "type": "streamable-http",
                "url": format!("http://127.0.0.1:{}/agent/mcp", cfg.port),
                "headers": {
                    "Authorization": format!("Bearer {}", cfg.worker_token)
                }
            }
        }
    })
}

fn generic_readme(cfg: &RelayConfig) -> String {
    GENERIC_README
        .replace(
            "__URL__",
            &format!("http://127.0.0.1:{}/agent/mcp", cfg.port),
        )
        .replace("__AUTH__", &format!("Bearer {}", cfg.worker_token))
}

/// 生成 SKILL.md 正文。`worker` 是对端在 Kivai 这边的名字，示例里原样写进去。
fn skill_md(worker: &str) -> String {
    SKILL.replace("__WORKER__", worker)
}

/// 生成给人看/手改的 JSON：两空格缩进，不是压成一整行。
fn pretty(v: &serde_json::Value) -> String {
    serde_json::to_string_pretty(v).expect("JSON 序列化不会失败")
}

fn write(path: &Path, text: &str) -> Result<(), String> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)
            .map_err(|e| format!("创建 {} 失败：{e}", dir.display()))?;
    }
    // 内容没变就不写：避免每次开插件都碰一遍文件时间戳。
    if let Ok(old) = std::fs::read_to_string(path) {
        if old == text {
            return Ok(());
        }
    }
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, text).map_err(|e| format!("写 {} 失败：{e}", path.display()))?;
    std::fs::rename(&tmp, path).map_err(|e| format!("替换 {} 失败：{e}", path.display()))?;
    Ok(())
}

const README: &str = r#"# Kivai Agent 中转 · WorkBuddy 连接器

这个文件夹由 Kivai 自动生成，不需要手动改。

## 怎么用

1. 在 Kivai 里打开「扩展 → 开元插件 → MCP → 本机 Agent 中转」。
2. 回到 WorkBuddy，把这个文件夹作为连接器/插件导入（或在 WorkBuddy 的
   连接器市场里选「从本地导入」，选到本文件夹）。
3. 第一次连接时 WorkBuddy 会让你确认这个本地服务是否可信，选允许即可。
4. 在 WorkBuddy 里说「看看 Kivai 有没有派给我的任务」，它会去领活。

## 注意

- 地址是 `127.0.0.1` 回环，只有这台机器能连。
- Kivai 关掉中转插件后，这个连接器会连不上（503）——这是有意的，插件关着
  就不该还能派活。
- 把文件夹复制到别的机器后，旧令牌不再有效，需要在 Kivai 里重新打开插件，
  拿新生成的文件夹。
"#;

const GENERIC_README: &str = r#"# Kivai Agent 中转 · 通用连接器

这个文件夹由 Kivai 自动生成。中转是标准 MCP Streamable HTTP 服务：任何能
配置「远程 MCP + 自定义请求头」的客户端都能接。

- 接入地址：__URL__
- Authorization：__AUTH__

同目录的 `mcp.json` 里已经填好这两项。端口或令牌变了，Kivai 会重写这个
文件夹，重新导入/粘贴即可。

## Claude Code

项目根的 `.mcp.json`：

```json
{
  "mcpServers": {
    "kivai-relay": {
      "type": "http",
      "url": "__URL__",
      "headers": { "Authorization": "__AUTH__" }
    }
  }
}
```

或者直接用命令加：

```
claude mcp add --transport http kivai-relay __URL__ --header "Authorization: __AUTH__"
```

## Cursor

`~/.cursor/mcp.json`（或项目里的 `.cursor/mcp.json`）：

```json
{
  "mcpServers": {
    "kivai-relay": {
      "url": "__URL__",
      "headers": { "Authorization": "__AUTH__" }
    }
  }
}
```

## VS Code / Copilot

`.vscode/mcp.json`。注意最外层是 `servers`，不是 `mcpServers`：

```json
{
  "servers": {
    "kivai-relay": {
      "type": "http",
      "url": "__URL__",
      "headers": { "Authorization": "__AUTH__" }
    }
  }
}
```

## 只支持 stdio 的客户端

用 `mcp-remote` 桥一层（需要 Node.js）：

```json
{
  "mcpServers": {
    "kivai-relay": {
      "command": "npx",
      "args": [
        "-y", "mcp-remote", "__URL__",
        "--header", "Authorization: __AUTH__"
      ]
    }
  }
}
```

## 接上之后

1. 让对端调用 `relay_work_next`，参数 `worker` 写你这个应用的名字（例如
   `claude-code`、`cursor`），填定之后不要变。Kivai 用它区分不同对端。
2. 有任务就按返回的说明做，交结果用 `relay_submit_result`，带上 `claimToken`。
3. 如果你的客户端支持技能/项目指令，把
   `skills/kivai-relay-worker/SKILL.md` 放进它的技能或指令里；不支持的话，
   把那份文件的内容贴进系统提示，模型才会主动来领活。
4. 没有活时返回 `idle`，不要空转轮询。

## 注意

- 地址是 `127.0.0.1` 回环，只有这台机器能连。
- Kivai 关掉中转插件后，连接会得到 503——插件关着就不该还能派活。
- 把文件夹复制到别的机器后，旧令牌不再有效，需要在 Kivai 里重新打开插件，
  拿新生成的文件夹。
- 中转只负责派活、收结果，不管控对端的权限、工作目录或执行。
"#;

const SKILL: &str = r#"---
name: kivai-relay-worker
description: 从 Kivai 领取本机任务并交回结果。当用户提到 Kivai 派活、检查 Kivai 任务、或者你要把一件事交给 Kivai 的另一侧时使用。
---

# Kivai Agent 中转 · Worker

Kivai 和你是**对等**的两个 Agent 应用。Kivai 只负责派活、到点问进度、
收结果；你在自己的工作环境里怎么做、用什么权限、写到哪，都由你自己决定，
Kivai 不管控。

## 领取任务

调用 `relay_work_next`，参数：

```json
{"worker": "__WORKER__"}
```

这个 `worker` 是你在 Kivai 这边的名字，填定之后每一次调用都用同一个。

返回有两种：

- `{"state": "idle", ...}`：现在没有活。告诉用户「Kivai 那边暂时没有任务」，
  不要空转轮询；
- `{"state": "assigned", "claimToken": "...", "task": {...}}`：接到活了。
  把 `task.id` 和 `claimToken` 都记下来，后面的交卷必须用同一个 `claimToken`。

返回里的 `answer` 不为 null 时，那是 Kivai 对你上一次 `input_required` 问题的
回答——先按它继续做，再交卷或提新问题。

`task.instructions` 是 Kivai 写的任务说明，`task.payload` 是结构化补充。
按说明做完；需要用户参与的地方，照常问用户。

## 交进度 / 交结果

统一用 `relay_submit_result`：

```json
{
  "worker": "__WORKER__",
  "task_id": "tsk_xxx",
  "claim_token": "clm_xxx",
  "status": "working",
  "progress": "已经读完三篇文章，正在合并。"
}
```

`status` 只能是：

- `working`：还在做。带 `progress`；每 10～15 分钟至少交一次，否则 Kivai 会
  认为你掉线并把任务回收。
- `input_required`：需要 Kivai 决定。带 `question`，写清楚要它选什么。
  交完之后**不要**交 `working` 等回答——过一会儿重新调用 `relay_work_next`，
  回答在返回的 `answer` 字段里。
- `completed`：做完了。带 `result`，可以直接写正文，也可以写产物路径。
- `failed`：做不了。带 `error`，说明卡在哪、已经试过什么。

`relay_work_next` 的返回里有 `checkIn` 字段：如果不是 null，说明 Kivai 到点
来问进度了，先回一条 `status: "working"` 的进度再继续。

正文长度：`progress` 最多 4K 字、`question` 最多 32K 字、`result`/`error`
最多 512K 字。结果更长就写成文件，在 `result` 里交文件路径和摘要——Kivai 会
把完整正文留在任务里，但投进对话的只有开头 4000 字。

产物：有文件就放进 `artifacts`，每个只给 `name`、`path`、`size`（字节）、
`mime`。**不要把文件内容塞进 result 或 artifacts**——Kivai 不读文件，只把
路径原样列给用户，用户自己去打开。

## 几条硬规则

1. **一个 claimToken 只对应一次领取**。任务被回收后旧 token 会失效，重新领。
2. **不要伪造完成**。没做完就交 `working`；做不了就交 `failed` 并说原因。
3. **结果要自包含**。Kivai 看不到你的工作过程，`result` 里写清楚结论、
   产物在哪、还有什么没做。
4. **这是协作，不是审批**。Kivai 不会给你的工具授权，你也不需要向它申请
   权限；该不该做、能不能做由你和用户决定。
"#;
