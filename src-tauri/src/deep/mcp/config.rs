//! MCP 服务器的配置：**`mcp.json` 是唯一真值，界面只是它的编辑器**。
//!
//! ## 文件与界面
//!
//! 配置以文件为准；在这之上另有一个工具窗口（`kivai_mcp_config`，见
//! [`super::manage`]），窗口里增删改启停服务器，写回的还是这一份文件。文件也可以
//! 直接手改：格式沿用通用的 `mcpServers` 形状（见下）。
//!
//! 本地 MCP 服务器不写进 `mcpServers`：它们由插件清单的 `mcp` 块声明，本文件只多
//! 一样东西——`"localServers": { "<包 id>": { "env": { ... } } }`（用户覆盖的 env
//! 值，不参与命令哈希）。写文件时这块和 `permissions.allow` 一起对模型文件工具冻结。
//!
//! 没有总开关：远端服务器只看自己的 `enabled`，本地服务器看插件卡上的开关。
//! 老文件里的顶层 `enabled` 由 [`migrate_drop_master`] 在启动时一次性消化掉——
//! `false` 会逐台写成 `enabled: false`，并让调用方关掉本地 MCP 插件，保留
//! 「升级前全关」的语义。
//!
//! 文件放在 Kivai 自己的数据目录里（和 `kivai.db` 并排）：`%APPDATA%\com.kivai.app\mcp.json`。
//!
//! ## 格式
//!
//! ```json
//! {
//!   "mcpServers": {
//!     "github": {
//!       "command": "npx",
//!       "args": ["-y", "@modelcontextprotocol/server-github"],
//!       "env": { "GITHUB_TOKEN": "${GITHUB_TOKEN}" }
//!     },
//!     "remote": {
//!       "type": "http",
//!       "url": "https://example.com/mcp",
//!       "headers": { "Authorization": "Bearer ${MCP_TOKEN}" }
//!     },
//!     "临时关掉的": {
//!       "command": "npx",
//!       "args": ["-y", "some-server"],
//!       "enabled": false
//!     }
//!   },
//!   "permissions": {
//!     "allow": ["mcp__github__search_repositories"]
//!   }
//! }
//! ```
//!
//! - `type` 省略就是 `stdio`。只支持 `stdio` / `http`（MCP 的 Streamable HTTP）。
//! - `enabled: false` 是 Kivai 扩展的一档：不想删配置时用。
//! - 字符串里的 `${VAR}` 会从**进程环境变量**展开。秘密建议这么写，而不是把 token
//!   直接贴进文件——这个文件是明文，Kivai 不加密它（加密了用户也就编辑不了了）。
//!   展开失败时那台服务器单独报错，不连累别的。
//! - `permissions.allow` 是**持久放行**的规则，由确认框上的「总是允许这个工具」
//!   写进来，也可以手改。规则就是工具线上名（`mcp__服务器__工具`）。
//!
//! ## 读的时机
//!
//! 每条消息开头读一次、每一轮结束关掉连接。所以改完文件不用重启：下一条消息生效。
//! 文件不存在 = 没有服务器（不是错误）；文件坏了 = 一条附在回复末尾的说明。
//! 不管哪种，本机工具和基础聊天都不受影响。

use crate::deep::guard::GuardError;
use crate::deep::paths::{display, same_path};
use crate::error::Result;
use serde::Deserialize;
use serde_json::{Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

/// 传输方式。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Transport {
    /// 本地子进程：newline-delimited JSON-RPC 走 stdin/stdout。
    Stdio,
    /// Streamable HTTP：POST JSON-RPC，响应可能是 JSON 或 SSE。
    Http,
}

/// 一条**已经展开好、可以直接拿去连**的服务器配置。
///
/// 它只在 `deep::mcp` 内部流动。
#[derive(Clone, Debug)]
pub struct McpServerConfig {
    pub name: String,
    /// 给人看的名字（本地 MCP 插件 = 清单 `name`）；`None` 时用 `name`。
    /// 线上名仍用 `name`，这个只出现在确认框和错误说明里。
    pub display_name: Option<String>,
    pub transport: Transport,
    pub command: Option<String>,
    pub args: Vec<String>,
    pub env: BTreeMap<String, String>,
    pub url: Option<String>,
    pub headers: BTreeMap<String, String>,
    /// 子进程的工作目录（本地 MCP 插件 = 包根）。文件里的服务器为 `None`。
    pub cwd: Option<PathBuf>,
}

impl McpServerConfig {
    pub fn shown_name(&self) -> &str {
        self.display_name.as_deref().unwrap_or(&self.name)
    }
}

/// `mcp.json` 在哪儿：和数据库文件并排。
///
/// 不放在工作目录里：那是用户的工程目录，而且换一个工作目录就该换一套服务器配置
/// 的话，用户会以为配置丢了。MCP 配置属于 Kivai 这个程序。
pub fn path(db_path: &Path) -> PathBuf {
    db_path
        .parent()
        .map(|d| d.join("mcp.json"))
        .unwrap_or_else(|| PathBuf::from("mcp.json"))
}

// ─────────────────────── 从配置推断可写的工具源码目录 ───────────────────────

/// 能当脚本的扩展名。只认这些，`python.exe`、`npx`、包名都不算。
const SCRIPT_EXTS: &[&str] = &[
    "py", "js", "mjs", "cjs", "ts", "mts", "cts", "rb", "pl", "php", "sh", "bash", "ps1",
    "psm1", "cmd", "bat", "lua", "jar",
];

/// 从**解析成功、启用中的 stdio** 服务器推断「工具源码目录」。全部 fail-closed。
///
/// 规则：
///
/// 1. 只看 [`Transport::Stdio`]；`load_all()` 已经滤掉了 `enabled: false`，`Err` 的跳过；
/// 2. 在 `command` 和 `args` 里找**绝对路径、确实存在、扩展名在白名单里**的文件；
/// 3. 取脚本所在目录；
/// 4. 从脚本目录开始（含自己）向上最多 4 层找 `.git`，找到就用仓库根；没找到、
///    或仓库根碰到下面的边界，就退回脚本目录：
///    - 盘根、UNC 共享根、用户主目录本身、`C:\Windows`、`C:\Program Files*`。
/// 5. 去重、排序、最多 8 个。
///
/// 上提的理由：微信服务器脚本在 `Kivai\mcp\wechat`，而用户要改的 Rust 工具定义在
/// `Kivai\src-tauri`；不提到仓库根，第 3 层就还是够不着。代价是整个仓库可读
/// （读不弹框）、可写（写弹框）。
pub fn tool_roots(configs: &[std::result::Result<McpServerConfig, String>]) -> Vec<PathBuf> {
    let mut roots: Vec<PathBuf> = Vec::new();
    for config in configs {
        let Ok(server) = config else {
            continue;
        };
        if server.transport != Transport::Stdio {
            continue;
        }
        let mut parts: Vec<&str> = Vec::new();
        if let Some(command) = &server.command {
            parts.push(command);
        }
        parts.extend(server.args.iter().map(String::as_str));

        for part in parts {
            let raw = part.trim();
            let path = Path::new(raw);
            if !path.is_absolute() || !path.is_file() {
                continue;
            }
            let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
                continue;
            };
            if !SCRIPT_EXTS.iter().any(|x| x.eq_ignore_ascii_case(ext)) {
                continue;
            }
            let Ok(real) = std::fs::canonicalize(path) else {
                continue;
            };
            if !real.is_file() {
                continue;
            }
            let Some(dir) = real.parent() else {
                continue;
            };

            let candidate = match repo_root(dir) {
                Some(root) if !is_forbidden_root(&root) => root,
                // `.git` 在边界上（主目录/盘根…）：放弃上提，只放行脚本目录。
                Some(_) => dir.to_path_buf(),
                None => dir.to_path_buf(),
            };
            if is_forbidden_root(&candidate) || !candidate.is_dir() {
                continue;
            }
            roots.push(candidate);
        }
    }

    roots.sort();
    roots.dedup();
    roots.truncate(8);
    roots
}

/// 从 `start`（含自己）向上最多 4 层找 `.git`（目录或文件都算）。
fn repo_root(start: &Path) -> Option<PathBuf> {
    let mut current = Some(start);
    for _ in 0..=4 {
        let dir = current?;
        if dir.join(".git").exists() {
            return Some(dir.to_path_buf());
        }
        current = dir.parent();
    }
    None
}

/// 这些位置**不能**因为一条 `.git` 就被整体放行。
fn is_forbidden_root(path: &Path) -> bool {
    if path.parent().is_none() {
        return true; // 盘根
    }
    let shown = display(path);
    if shown.starts_with(r"\\") {
        return true; // UNC 共享根：上提过去等于把整个共享放开
    }
    let lowered = shown.to_lowercase();
    let lowered = lowered.trim_end_matches(['\\', '/']);
    let candidate = Path::new(lowered);

    if let Ok(home) = std::env::var("USERPROFILE") {
        let home = home.to_lowercase();
        if lowered == home.trim_end_matches(['\\', '/']) {
            return true;
        }
    }
    if candidate == Path::new(r"c:\windows") {
        return true;
    }
    if candidate.starts_with(r"c:\program files") {
        return true;
    }
    false
}

/// 文件里的那一份。字段名沿用通用的 `mcpServers` 形状。
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct FileRoot {
    #[serde(default)]
    mcp_servers: BTreeMap<String, FileServer>,
    /// 本地 MCP 插件的用户覆盖（`<包 id> -> { env }`）。命令/参数只读。
    #[serde(default)]
    local_servers: BTreeMap<String, FileLocalServer>,
    #[serde(default)]
    permissions: FilePermissions,
}

impl Default for FileRoot {
    fn default() -> Self {
        Self {
            mcp_servers: BTreeMap::new(),
            local_servers: BTreeMap::new(),
            permissions: FilePermissions::default(),
        }
    }
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct FileLocalServer {
    #[serde(default)]
    env: BTreeMap<String, String>,
}

#[derive(Deserialize, Default)]
struct FilePermissions {
    #[serde(default)]
    allow: Vec<String>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub(crate) struct FileServer {
    /// `"stdio"` / `"http"`；省略 = stdio
    #[serde(default)]
    pub(crate) r#type: Option<String>,
    /// Kivai 扩展：`false` = 这一台先别连
    #[serde(default)]
    pub(crate) enabled: Option<bool>,
    #[serde(default)]
    pub(crate) command: Option<String>,
    #[serde(default)]
    pub(crate) args: Vec<String>,
    #[serde(default)]
    pub(crate) env: BTreeMap<String, String>,
    #[serde(default)]
    pub(crate) url: Option<String>,
    #[serde(default)]
    pub(crate) headers: BTreeMap<String, String>,
}

/// 单测用的薄包装：生产代码一律走 [`load_all`]（还要逐行 `enabled` 和本地 env）。
#[cfg(test)]
pub fn load(path: &Path) -> Vec<std::result::Result<McpServerConfig, String>> {
    load_all(path).servers
}

/// 把远端和本地 MCP 配置合到一张列表里，并处理内部名冲突。
///
/// 本地插件的内部名是 `plugin_<包 id>`，正常情况下和用户起的服务器名不会撞。
/// 真撞上（用户把文件里的服务器也起名叫 `plugin_x`）时**两边都不连**并报错：
/// 静默选一边会让 `permissions.allow` 里同前缀的规则落到另一台上，等于凭空多
/// 一条「总是允许」。用户改个名就能解决。
pub(crate) fn merge(
    remote: Vec<std::result::Result<McpServerConfig, String>>,
    local: Vec<std::result::Result<McpServerConfig, String>>,
) -> Vec<std::result::Result<McpServerConfig, String>> {
    use std::collections::HashSet;

    let names = |configs: &[std::result::Result<McpServerConfig, String>]| {
        configs
            .iter()
            .filter_map(|c| c.as_ref().ok().map(|c| c.name.clone()))
            .collect::<HashSet<_>>()
    };
    let remote_names = names(&remote);
    let local_names = names(&local);
    let collisions: HashSet<String> = remote_names
        .intersection(&local_names)
        .cloned()
        .collect();

    let annotate = |mut configs: Vec<std::result::Result<McpServerConfig, String>>,
                    is_local: bool| {
        for entry in &mut configs {
            let Ok(config) = entry else { continue };
            if collisions.contains(&config.name) {
                *entry = Err(format!(
                    "服务器「{}」的内部名和{}冲突，两边都没有连接。\
                     给 mcp.json 里的这台服务器改个名字再试。",
                    config.name,
                    if is_local {
                        "mcp.json 里的服务器"
                    } else {
                        "本地 MCP 插件"
                    }
                ));
            }
        }
        configs
    };

    let mut out = annotate(remote, false);
    out.extend(annotate(local, true));
    out
}

/// 一次读出来的全部东西：远端服务器、本地插件的 env 覆盖。
pub struct McpConfig {
    /// 每台服务器各自的结果：文件读不了 / 不是合法 JSON 时是整份一条 `Err`，
    /// 某台配错时只有那一台一条 `Err`，其余照常。
    pub servers: Vec<std::result::Result<McpServerConfig, String>>,
    /// `<包 id> -> 用户覆盖的 env`。
    pub local_env: BTreeMap<String, BTreeMap<String, String>>,
}

/// 读文件并保留错误通道。
///
/// - 文件不存在 → 空列表（没配过，这是正常状态）；
/// - 文件读不了 / 不是合法 JSON → `servers` 里一条 `Err`（给用户看的那句话），
///   其余字段取默认值；
/// - 某台配置不对（缺 command、`${VAR}` 没设）→ 那一台一条 `Err`，其余照常。
///
/// 这样一台配错不会让整轮对话失败，也不会连累别的服务器——和处理「连不上」
/// 同一个方向（见 [`super::pool`]）。
pub fn load_all(path: &Path) -> McpConfig {
    let text = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return McpConfig {
                servers: Vec::new(),
                local_env: BTreeMap::new(),
            }
        }
        Err(e) => {
            let message = format!("读不了 MCP 配置文件「{}」：{e}", path.display());
            return McpConfig {
                servers: vec![Err(message.clone())],
                local_env: BTreeMap::new(),
            };
        }
    };

    let root: FileRoot = match serde_json::from_str(&text) {
        Ok(r) => r,
        Err(e) => {
            let message = format!(
                "MCP 配置文件「{}」不是合法的 JSON：{e}",
                path.display()
            );
            return McpConfig {
                servers: vec![Err(message.clone())],
                local_env: BTreeMap::new(),
            };
        }
    };

    let servers = root
        .mcp_servers
        .into_iter()
        .filter(|(_, s)| s.enabled != Some(false))
        .map(|(name, server)| parse_server(&name, server))
        .collect();
    McpConfig {
        servers,
        local_env: root
            .local_servers
            .into_iter()
            .map(|(id, local)| (id, local.env))
            .collect(),
    }
}

/// 从已经解析的 JSON 里读「打开着的服务器名」。缺省视为打开，和运行时一致。
///
/// 守卫用它挡「模型自己把一台服务器打开」：新文件里打开着的集合必须是旧集合的
/// 子集——可以关、可以删，不能新增或重新打开。
pub(crate) fn enabled_server_names(root: &Value) -> BTreeSet<String> {
    root.get("mcpServers")
        .and_then(Value::as_object)
        .map(|servers| {
            servers
                .iter()
                .filter(|(_, server)| {
                    server
                        .get("enabled")
                        .and_then(Value::as_bool)
                        .unwrap_or(true)
                })
                .map(|(name, _)| name.clone())
                .collect()
        })
        .unwrap_or_default()
}

/// 从已经解析的 JSON 里读 `localServers`。形状不对按空对象算（仅用于比较）。
pub(crate) fn local_servers_of(root: &Value) -> Value {
    root.get("localServers")
        .cloned()
        .unwrap_or_else(|| Value::Object(Map::new()))
}

pub(crate) fn parse_server(
    name: &str,
    s: FileServer,
) -> std::result::Result<McpServerConfig, String> {
    let kind = s.r#type.as_deref().unwrap_or("stdio").trim();
    match kind {
        "stdio" => {
            let raw = s
                .command
                .as_deref()
                .map(str::trim)
                .filter(|c| !c.is_empty())
                .ok_or_else(|| {
                    format!("服务器「{name}」是 stdio，但没有填 command（启动命令）。")
                })?;
            let command = expand(raw).map_err(|e| format!("服务器「{name}」的 command：{e}"))?;
            let args = s
                .args
                .iter()
                .map(|a| expand(a).map_err(|e| format!("服务器「{name}」的参数：{e}")))
                .collect::<std::result::Result<Vec<_>, _>>()?;
            let env = expand_map(&s.env, name, "环境变量")?;
            Ok(McpServerConfig {
                name: name.to_string(),
                display_name: None,
                transport: Transport::Stdio,
                command: Some(command),
                args,
                env,
                url: None,
                headers: BTreeMap::new(),
                cwd: None,
            })
        }
        "http" => {
            let raw = s
                .url
                .as_deref()
                .map(str::trim)
                .filter(|u| !u.is_empty())
                .ok_or_else(|| {
                    format!("服务器「{name}」是 http，但没有填 url（服务器地址）。")
                })?;
            let url = expand(raw).map_err(|e| format!("服务器「{name}」的 url：{e}"))?;
            if !(url.starts_with("http://") || url.starts_with("https://")) {
                return Err(format!(
                    "服务器「{name}」的 url 必须以 http:// 或 https:// 开头。"
                ));
            }
            let headers = expand_map(&s.headers, name, "请求头")?;
            Ok(McpServerConfig {
                name: name.to_string(),
                display_name: None,
                transport: Transport::Http,
                command: None,
                args: Vec::new(),
                env: BTreeMap::new(),
                url: Some(url),
                headers,
                cwd: None,
            })
        }
        other => Err(format!(
            "服务器「{name}」的连接方式「{other}」不认识——只支持 stdio 和 http。"
        )),
    }
}

pub(crate) fn expand_map(
    map: &BTreeMap<String, String>,
    server: &str,
    what: &str,
) -> std::result::Result<BTreeMap<String, String>, String> {
    map.iter()
        .map(|(k, v)| {
            expand(v)
                .map(|v| (k.clone(), v))
                .map_err(|e| format!("服务器「{server}」的{what}「{k}」：{e}"))
        })
        .collect()
}

/// 展开 `${VAR}`。没设的变量是**错误**，不是空串：
/// 把 `Bearer ${TOKEN}` 变成 `Bearer ` 的话，服务器只会回一句「没权限」，
/// 用户会去查 token 本身，而真正的原因是那个环境变量压根没设。
pub(crate) fn expand(s: &str) -> std::result::Result<String, String> {
    expand_with(s, |name| std::env::var(name).ok())
}

fn expand_with(
    s: &str,
    lookup: impl Fn(&str) -> Option<String>,
) -> std::result::Result<String, String> {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(start) = rest.find("${") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 2..];
        let Some(end) = after.find('}') else {
            return Err(format!("「{s}」里的 ${{ 没有闭合。"));
        };
        let name = &after[..end];
        if name.is_empty() {
            return Err(format!("「{s}」里有一个空的 ${{}}。"));
        }
        let value = lookup(name).ok_or_else(|| format!("环境变量 {name} 没有设。"))?;
        out.push_str(&value);
        rest = &after[end + 1..];
    }
    out.push_str(rest);
    Ok(out)
}

// ─────────────────────── 持久放行（permissions.allow）───────────────────────

/// 读 `permissions.allow`。**尽最大努力**：文件坏了/没有就当成空表。
///
/// 它是确认框要用的旁路数据，读不出来时正确的行为是「照旧每次都问」，
/// 而不是让整轮对话失败——那一轮照样能跑工具，只是会多问几次。
pub fn load_allow(path: &Path) -> Vec<String> {
    let Ok(text) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    let Ok(root) = serde_json::from_str::<FileRoot>(&text) else {
        return Vec::new();
    };
    root.permissions.allow
}

/// 一条工具线上名是不是已经在放行名单里。
///
/// 精确匹配：`mcp__demo__echo` 不匹配 `mcp__demo__echo2`。不做前缀匹配是因为
/// 规则是用户点「总是允许」写下来的那一串，手改的时候也看得见；前缀规则
/// （放行整台服务器）会让人以为「只放行了这一个」，而实际上放行的是一整台。
pub fn is_allowed(rules: &[String], rule: &str) -> bool {
    rules.iter().any(|r| r == rule)
}

// ─────────────────────── 写 mcp.json 之前的守卫 ───────────────────────

/// 目标是不是 `mcp.json` 本身（按规范化后的位置全等，兼容文件还不存在）。
pub fn is_config_path(config: &Path, target: &Path) -> bool {
    same_path(config, target)
}

/// 把一份**完整的新内容**写进 `mcp.json` 之前调用；`Err` 是要给模型看的人话。
///
/// 规则：
///
/// 1. 新内容必须是合法 JSON，顶层是对象；
/// 2. `mcpServers` 存在时必须是对象、每项是对象；
/// 3. `permissions` 存在时必须是对象，`allow` 存在时必须是字符串数组；
/// 4. **`permissions.allow` 必须和磁盘上现有文件逐项相同**（顺序也算）。
///    旧文件不存在、坏掉、或那一块形状不对 → 旧值按空数组算：这样工具还能把坏
///    配置修好，但**修不好的时候也不能顺手给自己加一条放行**。
/// 5. **新文件里打开着的服务器集合必须是旧集合的子集**：模型可以关掉、删掉一台，
///    但不能新增或重新打开——那等于自己给自己连一台新服务器。守卫仍不判断「这台
///    服务器该不该存在」，那由用户看确认框决定。
///
/// 其余内容（`mcpServers`、`command`、`args`、`env`、`headers`…）允许改。
/// 改 `mcpServers` 会改变**下一轮**的写范围和会启动的命令——确认框里必须让用户
/// 看到完整的新内容，守卫不替用户判断「这条服务器该不该加」。
///
/// 边界：这个守卫只挡结构化写工具。`kivai_shell` 什么都能做，但每条命令逐字弹框；
/// 用户看着命令点允许，是另一条已经存在的授权路径。守卫是减速带，不是数学保证。
pub fn check_tool_write(
    config: &Path,
    target: &Path,
    new_text: &str,
) -> std::result::Result<(), GuardError> {
    if !is_config_path(config, target) {
        return Ok(());
    }

    let new_root = parse_json(new_text).map_err(|e| {
        GuardError::Bad(format!(
            "这份内容写进 mcp.json 之后会读不出来：{e}。\
             请写成合法的 JSON 对象再试。"
        ))
    })?;
    validate_root(&new_root).map_err(|e| {
        GuardError::Bad(format!(
            "mcp.json 的形状不对：{e}。\
             mcpServers 要是对象，permissions.allow 要是字符串数组。"
        ))
    })?;

    let old = old_snapshot(config)?;
    let new_allow = allow_of(&new_root);
    if new_allow != old.allow {
        return Err(GuardError::Denied(
            "mcp.json 里的 permissions.allow 不能让工具自己改——那等于自己给自己放行。\
             要改请用户手动编辑这个文件。"
                .into(),
        ));
    }
    // 启停状态同样不能由模型自己放宽：可以关掉/删掉，但不能新增或重新打开。
    // 旧文件里 `enabled` 缺省算打开，和运行时一致。
    if let Some(old_enabled) = &old.enabled_servers
        && !enabled_server_names(&new_root).is_subset(old_enabled)
    {
        return Err(GuardError::Denied(
            "mcp.json 里打开着的服务器不能让工具自己新增或重新打开——\
             那等于自己给自己连一台新服务器。要开请用户用 MCP 配置工具，\
             或者手动编辑这个文件。"
                .into(),
        ));
    }
    // 本地插件的 env 覆盖同样冻结：模型改 `localServers` 等于给一个已批准的
    // 插件换 env（NODE_OPTIONS / PATH …），命令哈希却不变。要改请用户自己在
    // 配置工具里改。
    if local_servers_of(&new_root) != old.local {
        return Err(GuardError::Denied(
            "mcp.json 里的 localServers（本地插件 env）不能让工具自己改——\
             那等于绕过首次启用确认给插件注入环境变量。要改请用 MCP 配置工具。"
                .into(),
        ));
    }
    Ok(())
}

/// 磁盘上现有文件的三个受保护块。读不懂/不存在时按「全默认」算：
/// 工具还能把坏配置修好，但不能趁修的时候顺手给自己放行或打开一台服务器。
struct OldSnapshot {
    /// 旧文件读不出来/不存在时是 `None`：这时不挡「修好一份坏配置」，
    /// 其余两块照样按空算。能读出来才比较启停集合。
    enabled_servers: Option<BTreeSet<String>>,
    local: Value,
    allow: Vec<String>,
}

fn old_snapshot(config: &Path) -> std::result::Result<OldSnapshot, GuardError> {
    let text = match std::fs::read_to_string(config) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok(OldSnapshot {
                enabled_servers: None,
                local: Value::Object(Map::new()),
                allow: Vec::new(),
            })
        }
        Err(e) => {
            return Err(GuardError::Bad(format!(
                "读不了现有的 mcp.json「{}」（{e}），没法确认受保护的字段没变，\
                 所以这次不写。",
                display(config)
            )))
        }
    };
    let root = match parse_json(&text) {
        Ok(root) => root,
        Err(_) => {
            return Ok(OldSnapshot {
                enabled_servers: None,
                local: Value::Object(Map::new()),
                allow: Vec::new(),
            })
        }
    };
    // 形状不对的 allow 整块按空算（和旧行为一致）。
    let allow_ok = root
        .get("permissions")
        .and_then(Value::as_object)
        .and_then(|p| p.get("allow"))
        .map(|a| a.as_array().is_some_and(|a| a.iter().all(Value::is_string)))
        .unwrap_or(true);
    Ok(OldSnapshot {
        enabled_servers: Some(enabled_server_names(&root)),
        local: local_servers_of(&root),
        allow: if allow_ok { allow_of(&root) } else { Vec::new() },
    })
}

/// 解析 JSON，容忍 UTF-8 BOM（用户可能用记事本存过）。
pub(crate) fn parse_json(text: &str) -> std::result::Result<Value, String> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    serde_json::from_str(text).map_err(|e| e.to_string())
}

pub(crate) fn validate_root(root: &Value) -> std::result::Result<(), String> {
    let object = root
        .as_object()
        .ok_or_else(|| "顶层应该是一个 JSON 对象".to_string())?;
    if let Some(servers) = object.get("mcpServers") {
        let servers = servers
            .as_object()
            .ok_or_else(|| "mcpServers 应该是一个对象".to_string())?;
        for (name, server) in servers {
            if !server.is_object() {
                return Err(format!("mcpServers 里的「{name}」应该是一个对象"));
            }
        }
    }
    if let Some(local) = object.get("localServers") {
        let local = local
            .as_object()
            .ok_or_else(|| "localServers 应该是一个对象".to_string())?;
        for (id, entry) in local {
            let entry = entry
                .as_object()
                .ok_or_else(|| format!("localServers 里的「{id}」应该是一个对象"))?;
            if let Some(env) = entry.get("env") {
                let env = env
                    .as_object()
                    .ok_or_else(|| format!("localServers「{id}」的 env 应该是一个对象"))?;
                if env.values().any(|v| !v.is_string()) {
                    return Err(format!(
                        "localServers「{id}」的 env 里每一项都应该是字符串"
                    ));
                }
            }
        }
    }
    if let Some(permissions) = object.get("permissions") {
        let permissions = permissions
            .as_object()
            .ok_or_else(|| "permissions 应该是一个对象".to_string())?;
        if let Some(allow) = permissions.get("allow") {
            let allow = allow
                .as_array()
                .ok_or_else(|| "permissions.allow 应该是一个数组".to_string())?;
            if allow.iter().any(|v| !v.is_string()) {
                return Err("permissions.allow 里每一项都应该是字符串".to_string());
            }
        }
    }
    Ok(())
}

/// 新内容里的放行名单。调用前已经过 [`validate_root`]，所以只会是字符串数组。
pub(crate) fn allow_of(root: &Value) -> Vec<String> {
    root.get("permissions")
        .and_then(Value::as_object)
        .and_then(|p| p.get("allow"))
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

/// 把一条规则写进 `permissions.allow`。
///
/// **读-改-写**，不是重写整个文件：`mcpServers` 和用户自己加的别的键都原样保留。
/// 写临时文件再 `rename`（Windows 上 `rename` 会替换已存在的目标），避免写到一半
/// 断电留下一个半截 JSON——那个文件坏了，整台服务器都读不出来。
pub fn remember_allow(path: &Path, rule: &str) -> Result<()> {
    let text = std::fs::read_to_string(path).map_err(|e| {
        crate::error::KivaiError::Msg(format!(
            "找不到/读不了 MCP 配置文件「{}」：{e}",
            path.display()
        ))
    })?;
    let mut root: Value = serde_json::from_str(&text).map_err(|e| {
        crate::error::KivaiError::Msg(format!(
            "MCP 配置文件「{}」不是合法的 JSON，没法把放行写进去：{e}",
            path.display()
        ))
    })?;

    let obj = root.as_object_mut().ok_or_else(|| {
        crate::error::KivaiError::Msg(format!(
            "MCP 配置文件「{}」的顶层应该是一个对象。",
            path.display()
        ))
    })?;
    let permissions = obj
        .entry("permissions")
        .or_insert_with(|| Value::Object(Map::new()));
    let permissions = permissions.as_object_mut().ok_or_else(|| {
        crate::error::KivaiError::Msg(format!(
            "MCP 配置文件「{}」里的 permissions 应该是一个对象。",
            path.display()
        ))
    })?;
    let allow = permissions
        .entry("allow")
        .or_insert_with(|| Value::Array(Vec::new()));
    let allow = allow.as_array_mut().ok_or_else(|| {
        crate::error::KivaiError::Msg(format!(
            "MCP 配置文件「{}」里的 permissions.allow 应该是一个数组。",
            path.display()
        ))
    })?;
    if !allow.iter().any(|v| v.as_str() == Some(rule)) {
        allow.push(Value::String(rule.to_string()));
    }

    write_root_atomic(path, &root).map_err(|e| {
        crate::error::KivaiError::Msg(format!(
            "放行规则没能写进「{}」：{e}",
            path.display()
        ))
    })
}

/// 读一份**准备改写**的根对象。坏文件直接报错，绝不覆盖。
fn read_root_for_write(path: &Path, action: &str) -> Result<Value> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            let mut root = Map::new();
            root.insert("mcpServers".into(), Value::Object(Map::new()));
            return Ok(Value::Object(root));
        }
        Err(e) => {
            return Err(crate::error::KivaiError::Msg(format!(
                "读不了 MCP 配置文件「{}」，{action}：{e}",
                path.display()
            )))
        }
    };
    let root = parse_json(&text).map_err(|e| {
        crate::error::KivaiError::Msg(format!(
            "MCP 配置文件「{}」不是合法的 JSON，{action}：{e}。\
             请先手动修好文件，Kivai 不会覆盖它。",
            path.display()
        ))
    })?;
    validate_root(&root).map_err(|e| {
        crate::error::KivaiError::Msg(format!(
            "MCP 配置文件「{}」的形状不对，{action}：{e}。\
             请先手动修好文件，Kivai 不会覆盖它。",
            path.display()
        ))
    })?;
    if !root.is_object() {
        return Err(crate::error::KivaiError::Msg(format!(
            "MCP 配置文件「{}」的顶层应该是一个对象，{action}。",
            path.display()
        )));
    }
    Ok(root)
}

fn write_root(path: &Path, root: &Value, action: &str) -> Result<()> {
    write_root_atomic(path, root).map_err(|e| {
        crate::error::KivaiError::Msg(format!(
            "MCP 配置文件「{}」没能写回去（{action}）：{e}",
            path.display()
        ))
    })
}

/// 启动时去掉老的总开关，保留「升级前全关」的语义。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MasterMigration {
    /// 这次真的改了文件。
    pub wrote: bool,
    /// 老的「MCP 全关」状态是否成立。调用方据此关掉本地 MCP 插件的开关。
    pub was_disabled: bool,
}

/// 把老文件里的顶层 `enabled` 一次性消化掉（2026-11-23 起总开关取消）。
///
/// - 顶层是 `false`：给 `mcpServers` 里每一台写 `enabled: false`，并告诉调用方
///   把本地 MCP 插件也关掉——等价于原来的「全关」。
/// - 顶层是 `true` 或形状不认识：只删键，不动任何服务器。
/// - 文件没有顶层键：如果老插件开关 `kivai_mcp` 是关的（`legacy_enabled = false`，
///   跨版本升级），仍按「全关」处理，逐台写关。
/// - 文件不存在/空/坏：不新建、不覆盖，只把「老开关是关的」这一条事实带回去。
///
/// 写得动才写；写不进去时返回错误，调用方只记一笔，不拦启动。
pub fn migrate_drop_master(path: &Path, legacy_enabled: bool) -> Result<MasterMigration> {
    let legacy_disabled = !legacy_enabled;
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok(MasterMigration {
                wrote: false,
                was_disabled: legacy_disabled,
            })
        }
        Err(e) => {
            return Err(crate::error::KivaiError::Msg(format!(
                "读不了 MCP 配置文件「{}」，跳过总开关迁移：{e}",
                path.display()
            )))
        }
    };
    if text.trim().is_empty() {
        return Ok(MasterMigration {
            wrote: false,
            was_disabled: legacy_disabled,
        });
    }
    // 写坏的文件一个字节都不碰：迁移只是顺手做的一次性动作，不该因为配置里
    // 别的地方有错就整条 MCP 都用不了。老开关关着的事实照样报给调用方。
    let Ok(mut root) = parse_json(&text) else {
        return Ok(MasterMigration {
            wrote: false,
            was_disabled: legacy_disabled,
        });
    };
    if validate_root(&root).is_err() {
        return Ok(MasterMigration {
            wrote: false,
            was_disabled: legacy_disabled,
        });
    }
    let object = root.as_object_mut().ok_or_else(|| {
        crate::error::KivaiError::Msg("MCP 配置文件的顶层应该是一个对象。".into())
    })?;

    let had_key = object.contains_key("enabled");
    let was_disabled = object
        .get("enabled")
        .and_then(Value::as_bool)
        .map(|enabled| !enabled)
        .unwrap_or(legacy_disabled);

    let mut touched = had_key;
    if was_disabled
        && let Some(servers) = object.get_mut("mcpServers").and_then(Value::as_object_mut)
    {
        if !servers.is_empty() {
            touched = true;
        }
        for server in servers.values_mut() {
            if let Some(server) = server.as_object_mut() {
                server.insert("enabled".into(), Value::Bool(false));
            }
        }
    }
    if had_key {
        object.remove("enabled");
    }

    if touched {
        write_root(path, &root, "去掉总开关")?;
    }
    Ok(MasterMigration {
        wrote: touched,
        was_disabled,
    })
}

/// 写一个本地 MCP 插件的 env 覆盖。只动 `localServers[id].env`。
pub fn set_local_env(
    path: &Path,
    package_id: &str,
    env: &BTreeMap<String, String>,
) -> Result<()> {
    let mut root = read_root_for_write(path, "没法写本地插件的环境变量")?;
    let object = root.as_object_mut().ok_or_else(|| {
        crate::error::KivaiError::Msg("MCP 配置文件的顶层应该是一个对象。".into())
    })?;
    let local = object
        .entry("localServers")
        .or_insert_with(|| Value::Object(Map::new()));
    let local = local.as_object_mut().ok_or_else(|| {
        crate::error::KivaiError::Msg("MCP 配置文件里的 localServers 应该是一个对象。".into())
    })?;
    let entry = local
        .entry(package_id)
        .or_insert_with(|| Value::Object(Map::new()));
    let entry = entry.as_object_mut().ok_or_else(|| {
        crate::error::KivaiError::Msg(format!(
            "MCP 配置文件里的 localServers「{package_id}」应该是一个对象。"
        ))
    })?;
    let map = env
        .iter()
        .map(|(k, v)| (k.clone(), Value::String(v.clone())))
        .collect();
    entry.insert("env".into(), Value::Object(map));
    write_root(path, &root, "写本地插件的环境变量")
}

/// 「打开配置文件」前用：文件不存在就建一个最小模板。已存在的文件一个字节都不碰。
pub fn ensure_file(path: &Path) -> Result<()> {
    if path.exists() {
        return Ok(());
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| {
            crate::error::KivaiError::Msg(format!(
                "建不了 MCP 配置目录「{}」：{e}",
                parent.display()
            ))
        })?;
    }
    let mut root = Map::new();
    root.insert("mcpServers".into(), Value::Object(Map::new()));
    write_root_atomic(path, &Value::Object(root)).map_err(|e| {
        crate::error::KivaiError::Msg(format!(
            "建不了 MCP 配置文件「{}」：{e}",
            path.display()
        ))
    })
}

/// 把整份 `mcp.json` 写回去：临时文件 + `rename`。
///
/// 临时文件名带 pid 和时间戳，避免两处同时写时互相踩。失败时删掉临时文件，
/// 不在用户数据目录里留垃圾。Windows 上 `rename` 会替换已存在的目标。
pub(crate) fn write_root_atomic(
    path: &Path,
    root: &Value,
) -> std::result::Result<(), String> {
    let mut pretty = serde_json::to_string_pretty(root).map_err(|e| e.to_string())?;
    pretty.push('\n');

    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or_default();
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| "mcp.json".to_string());
    let tmp = path.with_file_name(format!(
        ".{name}.{}.{stamp}.tmp",
        std::process::id()
    ));

    if let Err(e) = std::fs::write(&tmp, &pretty) {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("写临时文件失败：{e}"));
    }
    if let Err(e) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("替换原文件失败：{e}"));
    }
    Ok(())
}

/// 一台服务器的线上名前缀（`mcp__<sanitize(name)>__`）。
///
/// `permissions.allow` 里的规则是精确的线上名；管理窗口用它找出「这台服务器
/// 名下的规则」。名字被截断到 64 字符的极端情况下，规则不再以完整前缀开头——
/// 那时这个函数只会少匹配，不会误删别的服务器。
pub(crate) fn wire_prefix(server: &str) -> String {
    format!("mcp__{}__", super::protocol::sanitize(server))
}

/// 一条规则是不是属于这台服务器。精确匹配前缀，不做模糊匹配。
pub(crate) fn rules_for_server(rules: &[String], server: &str) -> Vec<String> {
    let prefix = wire_prefix(server);
    rules
        .iter()
        .filter(|rule| rule.starts_with(&prefix))
        .cloned()
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn temp_dir(tag: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!(
            "kivai-mcp-config-{tag}-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or_default()
        ));
        std::fs::create_dir_all(&p).unwrap();
        p
    }

    fn write(dir: &Path, text: &str) -> PathBuf {
        let p = dir.join("mcp.json");
        std::fs::write(&p, text).unwrap();
        p
    }

    #[test]
    fn a_missing_file_is_no_servers_not_an_error() {
        let dir = temp_dir("missing");
        assert!(load(&dir.join("mcp.json")).is_empty());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn stdio_and_http_both_parse_and_disabled_is_skipped() {
        let dir = temp_dir("parse");
        let p = write(
            &dir,
            r#"{
              "mcpServers": {
                "本机": { "command": "npx", "args": ["-y", "srv"], "env": { "A": "1" } },
                "远端": { "type": "http", "url": "https://x/mcp", "headers": { "A": "B" } },
                "闲着": { "command": "npx", "enabled": false }
              }
            }"#,
        );
        let got = load(&p);
        assert_eq!(got.len(), 2, "{got:?}");
        let mut names: Vec<_> = got
            .iter()
            .map(|r| r.as_ref().unwrap().name.as_str())
            .collect();
        names.sort();
        assert_eq!(names, vec!["本机", "远端"]);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn one_broken_server_does_not_take_out_the_others() {
        let dir = temp_dir("broken");
        let p = write(
            &dir,
            r#"{
              "mcpServers": {
                "好的": { "command": "npx" },
                "缺命令": { "args": ["x"] },
                "sse 的": { "type": "sse", "url": "https://x" }
              }
            }"#,
        );
        let got = load(&p);
        assert_eq!(got.len(), 3);
        assert!(got.iter().filter(|r| r.is_ok()).count() == 1, "{got:?}");
        assert!(got.iter().filter(|r| r.is_err()).count() == 2, "{got:?}");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_bad_json_file_is_one_readable_error() {
        let dir = temp_dir("badjson");
        let p = write(&dir, "{ not json");
        let got = load(&p);
        assert_eq!(got.len(), 1);
        let e = got[0].as_ref().unwrap_err();
        assert!(e.contains("不是合法的 JSON"), "{e}");
        assert!(e.contains("mcp.json"), "要说清是哪个文件：{e}");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn load_all_reads_enabled_servers_and_local_env() {
        let dir = temp_dir("load-all");
        let p = write(
            &dir,
            r#"{
              "mcpServers": {
                "demo": { "command": "npx" },
                "off": { "command": "npx", "enabled": false }
              },
              "localServers": {
                "wechat_send": { "env": { "WECHAT_APP_ID": "real" } }
              },
              "unknown": { "kept": true }
            }"#,
        );
        let got = load_all(&p);
        assert_eq!(got.servers.len(), 1, "enabled: false 的那台不能进来");
        assert_eq!(got.local_env["wechat_send"]["WECHAT_APP_ID"], "real");

        // 坏文件：错误走 servers 里的那条 Err，不能影响别的读取。
        std::fs::write(&p, "{ broken").unwrap();
        let got = load_all(&p);
        assert_eq!(got.servers.len(), 1);
        assert!(got.servers[0].is_err());

        let _ = std::fs::remove_dir_all(dir);
    }

    fn named_stdio(name: &str) -> McpServerConfig {
        McpServerConfig {
            name: name.into(),
            display_name: None,
            transport: Transport::Stdio,
            command: Some("python".into()),
            args: Vec::new(),
            env: BTreeMap::new(),
            url: None,
            headers: BTreeMap::new(),
            cwd: None,
        }
    }

    #[test]
    fn local_and_remote_servers_with_the_same_internal_name_both_fail() {
        let remote = vec![Ok(named_stdio("a")), Ok(named_stdio("b"))];
        let local = vec![Ok(named_stdio("a")), Ok(named_stdio("plugin_x"))];
        let merged = merge(remote, local);
        assert_eq!(merged.len(), 4);

        let errors: Vec<&String> = merged
            .iter()
            .filter_map(|entry| entry.as_ref().err())
            .collect();
        assert_eq!(errors.len(), 2, "冲突的两边都要报错");
        assert!(errors.iter().any(|e| e.contains("本地 MCP 插件")));
        assert!(errors.iter().any(|e| e.contains("mcp.json 里的服务器")));
        assert!(
            merged
                .iter()
                .filter_map(|e| e.as_ref().ok())
                .any(|s| s.name == "b")
        );
        assert!(
            merged
                .iter()
                .filter_map(|e| e.as_ref().ok())
                .any(|s| s.name == "plugin_x")
        );
    }

    #[test]
    fn migrate_drop_master_preserves_the_off_state() {
        let dir = temp_dir("master-migrate");
        let p = write(
            &dir,
            r#"{
              "enabled": false,
              "mcpServers": {
                "a": { "command": "npx" },
                "b": { "command": "npx", "enabled": true }
              },
              "permissions": { "allow": ["mcp__a__x"] },
              "unknown": { "keep": true }
            }"#,
        );
        let m = migrate_drop_master(&p, true).expect("migrate");
        assert!(m.wrote);
        assert!(m.was_disabled, "过去全关的状态要保留");
        let root: Value = serde_json::from_str(&std::fs::read_to_string(&p).unwrap()).unwrap();
        assert!(root.get("enabled").is_none(), "总开关键要去掉");
        assert_eq!(root["mcpServers"]["a"]["enabled"], json!(false));
        assert_eq!(root["mcpServers"]["b"]["enabled"], json!(false));
        assert_eq!(root["permissions"]["allow"][0], json!("mcp__a__x"));
        assert_eq!(root["unknown"]["keep"], json!(true));

        // 第二次跑：键已经没了，不再改文件，也不再把状态报成关。
        let m = migrate_drop_master(&p, true).expect("again");
        assert!(!m.wrote);
        assert!(!m.was_disabled);

        // 坏文件一个字节都不碰；老插件开关关着这条事实仍要带回去。
        std::fs::write(&p, "{ broken").unwrap();
        let m = migrate_drop_master(&p, false).expect("skip broken");
        assert!(!m.wrote);
        assert!(m.was_disabled);
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "{ broken");

        // 没有文件 = 不新建；跨版本升级的旧开关照样报给调用方。
        let missing = dir.join("absent.json");
        let m = migrate_drop_master(&missing, false).expect("absent");
        assert!(!m.wrote);
        assert!(m.was_disabled);
        assert!(!missing.exists());

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn migrate_drop_master_only_removes_the_key_when_it_was_on() {
        let dir = temp_dir("master-on");
        let p = write(
            &dir,
            r#"{
              "enabled": true,
              "mcpServers": { "demo": { "command": "npx" } }
            }"#,
        );
        let m = migrate_drop_master(&p, false).expect("migrate");
        assert!(m.wrote);
        assert!(!m.was_disabled);
        let root: Value = serde_json::from_str(&std::fs::read_to_string(&p).unwrap()).unwrap();
        assert!(root.get("enabled").is_none());
        assert!(root["mcpServers"]["demo"].get("enabled").is_none(), "开着的不用动");

        // 没有顶层键、旧插件开关也开着：什么都不写。
        let p2 = write(&dir, r#"{ "mcpServers": {} }"#);
        let m = migrate_drop_master(&p2, true).expect("noop");
        assert!(!m.wrote);
        assert!(!m.was_disabled);

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn set_local_env_only_touches_the_named_plugin() {
        let dir = temp_dir("local-env");
        let p = write(
            &dir,
            r#"{
              "mcpServers": { "demo": { "command": "npx" } },
              "localServers": {
                "a": { "env": { "KEEP": "1" } },
                "b": { "env": { "OLD": "2" } }
              },
              "unknown": true
            }"#,
        );
        let mut env = BTreeMap::new();
        env.insert("NEW".to_string(), "3".to_string());
        set_local_env(&p, "b", &env).expect("写 env");

        let root: Value = serde_json::from_str(&std::fs::read_to_string(&p).unwrap()).unwrap();
        assert_eq!(root["localServers"]["a"]["env"]["KEEP"], json!("1"));
        assert_eq!(root["localServers"]["b"]["env"], json!({ "NEW": "3" }));
        assert_eq!(root["mcpServers"]["demo"]["command"], json!("npx"));
        assert_eq!(root["unknown"], json!(true));

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn env_placeholders_expand_and_missing_ones_are_errors() {
        assert_eq!(expand_with("Bearer ${T}", |k| (k == "T").then(|| "abc".into())).unwrap(), "Bearer abc");
        let e = expand_with("Bearer ${NOPE}", |_| None).unwrap_err();
        assert!(e.contains("NOPE"), "{e}");
        // 不闭合也要报错，不能悄悄留下 `${`
        assert!(expand_with("${T", |_| Some("x".into())).is_err());
    }

    #[test]
    fn remember_allow_preserves_the_servers_block_and_is_idempotent() {
        let dir = temp_dir("allow");
        let p = write(
            &dir,
            r#"{
  "mcpServers": { "demo": { "command": "npx" } },
  "permissions": { "allow": ["mcp__a__b"] }
}"#,
        );
        remember_allow(&p, "mcp__demo__echo").unwrap();
        remember_allow(&p, "mcp__demo__echo").unwrap(); // 重复点不该写两遍
        let rules = load_allow(&p);
        assert_eq!(rules, vec!["mcp__a__b", "mcp__demo__echo"]);
        assert!(is_allowed(&rules, "mcp__demo__echo"));
        assert!(!is_allowed(&rules, "mcp__demo__echo2"), "不许前缀匹配");
        // mcpServers 原样还在
        assert_eq!(load(&p).len(), 1);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn remember_allow_creates_the_permissions_shape_when_absent() {
        let dir = temp_dir("allow-new");
        let p = write(&dir, r#"{ "mcpServers": {} }"#);
        remember_allow(&p, "mcp__x__y").unwrap();
        assert_eq!(load_allow(&p), vec!["mcp__x__y"]);
        let _ = std::fs::remove_dir_all(dir);
    }

    // ───────────── 推断可写的工具源码目录 ─────────────

    fn stdio(command: &str, args: &[&str]) -> std::result::Result<McpServerConfig, String> {
        Ok(McpServerConfig {
            name: "测试".into(),
            display_name: None,
            transport: Transport::Stdio,
            command: Some(command.into()),
            args: args.iter().map(|s| s.to_string()).collect(),
            env: BTreeMap::new(),
            url: None,
            headers: BTreeMap::new(),
            cwd: None,
        })
    }

    fn http(url: &str) -> std::result::Result<McpServerConfig, String> {
        Ok(McpServerConfig {
            name: "远端".into(),
            display_name: None,
            transport: Transport::Http,
            command: None,
            args: Vec::new(),
            env: BTreeMap::new(),
            url: Some(url.into()),
            headers: BTreeMap::new(),
            cwd: None,
        })
    }

    fn mkfile(dir: &Path, rel: &str) -> PathBuf {
        let p = dir.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(&p, "x").unwrap();
        p
    }

    #[test]
    fn tool_roots_lifts_from_the_script_dir_to_the_git_root() {
        let dir = temp_dir("roots");
        let repo = dir.join("repo");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        let script = mkfile(&repo, "mcp/wechat/server.py");
        let script_s = script.to_string_lossy().to_string();
        let configs = vec![stdio("python", &["-u", &script_s])];
        assert_eq!(
            tool_roots(&configs),
            vec![std::fs::canonicalize(&repo).unwrap()]
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn tool_roots_ignores_relative_non_scripts_and_http() {
        let dir = temp_dir("roots-none");
        // 造出来但**不放进 configs**：下面那条相对路径指的是它，相对路径不推断。
        let _script = mkfile(&dir, "repo/server.py");
        let exe = mkfile(&dir, "repo/tool.exe");
        let exe_s = exe.to_string_lossy().to_string();
        let missing = dir.join("没有.py").to_string_lossy().to_string();
        let configs = vec![
            // 相对路径不推断
            stdio("python", &["repo/server.py"]),
            // 不是白名单里的扩展名
            stdio(&exe_s, &[]),
            // 包名 / 开关 / 不存在的路径
            stdio("npx", &["-y", "@scope/server", &missing]),
            // http 不推断
            http("https://example.com/mcp"),
        ];
        // 一条都不该推出来：相对路径不知道相对谁，`.exe` 不是脚本，缺失的文件
        // 和不存在的路径都不算，http 服务器不推断。
        assert!(
            tool_roots(&configs).is_empty(),
            "不该推出任何根：{:?}",
            tool_roots(&configs)
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn tool_roots_does_not_lift_more_than_four_levels() {
        let dir = temp_dir("roots-deep");
        let repo = dir.join("repo");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        // repo/a/b/c/d/e/server.py：脚本目录到 repo 是 5 层，超过 4 层
        let script = mkfile(&repo, "a/b/c/d/e/server.py");
        let script_s = script.to_string_lossy().to_string();
        let configs = vec![stdio("python", &[&script_s])];
        assert_eq!(
            tool_roots(&configs),
            vec![std::fs::canonicalize(script.parent().unwrap()).unwrap()],
            "超过 4 层就不上提，退回脚本目录"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn tool_roots_dedupes_and_caps_at_eight() {
        let dir = temp_dir("roots-cap");
        // 同一个脚本配两台服务器 → 一个根。目录名排在最前（`a-one` < `d0`），
        // 免得被下面 10 个目录挤掉之后这条断言查的是一个根本不存在的名额。
        let script = mkfile(&dir, "a-one/server.py");
        let script_s = script.to_string_lossy().to_string();
        let mut configs = vec![
            stdio("python", &[&script_s]),
            stdio("python3", &[&script_s]),
        ];
        // 再有 10 个不同的目录
        for i in 0..10 {
            let s = mkfile(&dir, &format!("d{i}/server.py"));
            let s = s.to_string_lossy().to_string();
            configs.push(stdio("python", &[&s]));
        }
        let roots = tool_roots(&configs);
        assert_eq!(roots.len(), 8, "最多 8 个：{roots:?}");
        assert_eq!(
            roots.iter().filter(|p| **p == std::fs::canonicalize(script.parent().unwrap()).unwrap()).count(),
            1,
            "同一个目录只出现一次"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn forbidden_roots_are_recognised() {
        assert!(is_forbidden_root(Path::new(r"C:\")));
        assert!(is_forbidden_root(Path::new(r"C:\Windows")));
        assert!(is_forbidden_root(Path::new(r"C:\Program Files\Some")));
        assert!(!is_forbidden_root(Path::new(r"C:\Projects\Kivai")));
    }

    // ───────────── 写 mcp.json 的守卫 ─────────────

    fn check(dir: &Path, new_text: &str) -> std::result::Result<(), GuardError> {
        check_tool_write(&dir.join("mcp.json"), &dir.join("mcp.json"), new_text)
    }

    #[test]
    fn guard_allows_editing_servers_but_not_the_allow_list() {
        let dir = temp_dir("guard-allow");
        write(
            &dir,
            r#"{
  "mcpServers": { "wechat": { "command": "python", "args": ["x.py"] } },
  "permissions": { "allow": ["mcp__a__b"] }
}"#,
        );

        // 只改服务器：允许
        let changed = r#"{
  "mcpServers": { "wechat": { "command": "python3", "args": ["y.py"] } },
  "permissions": { "allow": ["mcp__a__b"] }
}"#;
        check(&dir, changed).unwrap();

        // 加一条放行：拒绝
        for allow in [
            r#"["mcp__a__b", "mcp__wechat__send_message"]"#,
            r#"[]"#,
            r#"["mcp__a__b", "mcp__a__b"]"#,
        ] {
            let text = format!(
                r#"{{ "mcpServers": {{}}, "permissions": {{ "allow": {allow} }} }}"#
            );
            match check(&dir, &text) {
                Err(GuardError::Denied(m)) => assert!(m.contains("permissions.allow"), "{m}"),
                other => panic!("改 allow 必须被拒，实际：{other:?}"),
            }
        }

        // 换序也算改
        let reordered = r#"{ "mcpServers": {}, "permissions": { "allow": ["mcp__b__c", "mcp__a__b"] } }"#;
        assert!(matches!(check(&dir, reordered), Err(GuardError::Denied(_))));

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn guard_rejects_bad_json_and_shapes() {
        let dir = temp_dir("guard-bad");
        write(&dir, r#"{ "mcpServers": {} }"#);
        for text in [
            "",
            "{ not json",
            "[]",
            r#"{ "mcpServers": [] }"#,
            r#"{ "mcpServers": { "x": 1 } }"#,
            r#"{ "permissions": [] }"#,
            r#"{ "permissions": { "allow": "mcp__a__b" } }"#,
            r#"{ "permissions": { "allow": [1] } }"#,
        ] {
            assert!(
                matches!(check(&dir, text), Err(GuardError::Bad(_))),
                "「{text}」应该被判成内容不合法"
            );
        }
        // BOM 不算坏
        check(&dir, "\u{feff}{ \"mcpServers\": {} }").unwrap();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn guard_allows_creating_with_an_empty_allow_list_only() {
        let dir = temp_dir("guard-create");
        let config = dir.join("mcp.json");
        assert!(!config.exists());

        // 新建 + 空 allow：允许
        check_tool_write(
            &config,
            &config,
            r#"{ "mcpServers": { "x": { "command": "python" } } }"#,
        )
        .unwrap();

        // 新建 + 塞一条 allow：拒绝
        assert!(matches!(
            check_tool_write(
                &config,
                &config,
                r#"{ "mcpServers": {}, "permissions": { "allow": ["mcp__wechat__send_message"] } }"#
            ),
            Err(GuardError::Denied(_))
        ));

        // 旧文件坏了：只允许修成「没有放行」
        std::fs::write(&config, "{ broken").unwrap();
        check_tool_write(
            &config,
            &config,
            r#"{ "mcpServers": { "x": { "command": "python" } } }"#,
        )
        .unwrap();
        assert!(matches!(
            check_tool_write(
                &config,
                &config,
                r#"{ "permissions": { "allow": ["mcp__x__y"] } }"#
            ),
            Err(GuardError::Denied(_))
        ));

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn guard_freezes_server_enabling_and_local_env() {
        let dir = temp_dir("guard-master");
        let config = write(
            &dir,
            r#"{
              "mcpServers": {
                "on": { "command": "npx" },
                "off": { "command": "npx", "enabled": false }
              },
              "localServers": { "a": { "env": { "X": "1" } } }
            }"#,
        );

        // 关掉一台：允许（只缩不放）。
        check_tool_write(
            &config,
            &config,
            r#"{ "mcpServers": { "on": { "command": "npx", "enabled": false }, "off": { "command": "npx", "enabled": false } }, "localServers": { "a": { "env": { "X": "1" } } } }"#,
        )
        .unwrap();
        // 打开一台原来关着的：拒绝。
        assert!(matches!(
            check_tool_write(
                &config,
                &config,
                r#"{ "mcpServers": { "on": { "command": "npx" }, "off": { "command": "npx", "enabled": true } }, "localServers": { "a": { "env": { "X": "1" } } } }"#
            ),
            Err(GuardError::Denied(_))
        ));
        // 新增一台打开着的：拒绝。
        assert!(matches!(
            check_tool_write(
                &config,
                &config,
                r#"{ "mcpServers": { "on": { "command": "npx" }, "off": { "command": "npx", "enabled": false }, "new": { "command": "npx" } }, "localServers": { "a": { "env": { "X": "1" } } } }"#
            ),
            Err(GuardError::Denied(_))
        ));
        // 新增一台关着的：允许。
        check_tool_write(
            &config,
            &config,
            r#"{ "mcpServers": { "on": { "command": "npx" }, "off": { "command": "npx", "enabled": false }, "new": { "command": "npx", "enabled": false } }, "localServers": { "a": { "env": { "X": "1" } } } }"#,
        )
        .unwrap();
        // 改本地插件 env：拒绝。
        assert!(matches!(
            check_tool_write(
                &config,
                &config,
                r#"{ "mcpServers": { "on": { "command": "npx" }, "off": { "command": "npx", "enabled": false } }, "localServers": { "a": { "env": { "X": "2" } } } }"#
            ),
            Err(GuardError::Denied(_))
        ));

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn guard_ignores_other_files() {
        let dir = temp_dir("guard-other");
        let config = dir.join("mcp.json");
        assert!(check_tool_write(
            &config,
            &dir.join("other.json"),
            "随便什么，不是 JSON 也行"
        )
        .is_ok());
        let _ = std::fs::remove_dir_all(dir);
    }
}
