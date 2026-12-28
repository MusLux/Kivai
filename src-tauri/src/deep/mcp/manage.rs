//! 「MCP 服务器」窗口的后端：远端服务器在 `mcp.json` 里，本地服务器在插件包里。
//!
//! 开元窗口是安装目录里的普通工具 `kivai_mcp_config`，界面是包里的
//! `ui/index.html`，经 `kivai-ext` 协议提供。这个文件只做数据：
//!
//! - 远端行：真值就是 `mcp.json` 的 `mcpServers`，可以自由增删改；
//! - 本地行：真值是插件清单里的 `mcp` 块，这里只**读**出来给界面看，命令和
//!   参数不可改；用户能改的只有 `localServers.<包 id>.env` 里的值；
//!
//! - 读：**不展开 `${VAR}`**，占位符原样回给界面，用户才能接着编辑；密钥也就
//!   待在窗口里，不进事件、不进日志、不进模型能看到的任何地方；
//! - 存：只做**形状校验**（连接方式、必填字段、类型），不展开变量——否则带
//!   `${TOKEN}` 的配置根本存不进去；
//! - 改一个服务器时**保留它自己的未知键**，也保留文件顶层的其他键（包括
//!   `permissions`，除了用户明确选择迁移/清理的放行规则）；
//! - 写：临时文件 + `rename`（见 [`config::write_root_atomic`]）。
//!
//! ## 谁能调这些命令
//!
//! 只有打开着、且所属包声明了公开能力 `mcp.manage` 的工具窗口。每个命令都拿
//! 调用方的 `WebviewWindow`，按 label 去 [`AppState::extension_hosts`] 里找宿主
//! 登记，再检查包清单里的能力。宿主页的白名单只是第一道，真正的边界在这里——
//! 别的扩展窗口、主窗口、甚至伪造的 `invoke` 都过不去。
//!
//! 能改哪些字段也在这里收口：插件来源的行不能在这里删/改/启停，`env` 也只能
//! 写清单声明过的键——否则一个声明了 `mcp.manage` 的工具就能替别的插件注入
//! `NODE_OPTIONS` 之类的启动环境。
//!
//! ## 不改的东西
//!
//! 不碰 `mcpServers` 之外的语义：不知道的顶层键原样保留；不读项目级
//! `.mcp.json`；不替用户自动清理放行规则——删服务器/改名时把受影响的规则
//! 交给界面展示，由用户勾选。

use super::client::McpClient;
use super::config::{self, FileServer};
use crate::deep::extension::discovery::ExtensionPackage;
use crate::deep::extension::host::HostWindow;
use crate::deep::extension::manifest::Capability;
use crate::error::{KivaiError, Result, fail};
use crate::state::AppState;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, HashSet};
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tauri::{State, Webview};
use tokio_util::sync::CancellationToken;

/// 「测试连接」最多等多久（包含起进程、initialize、列工具）。
const TEST_TIMEOUT: Duration = Duration::from_secs(35);
/// 测试成功时最多回多少个工具名（界面只展示前几个）。
const MAX_TEST_TOOLS: usize = 50;
/// 测试失败时错误信息的上限（字符数）。
const MAX_TEST_ERROR_CHARS: usize = 4096;
/// 服务器名的上限。
const MAX_NAME_CHARS: usize = 80;

// ─────────────────────────── 数据形状（camelCase 进出）───────────────────────────

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct KeyValue {
    pub key: String,
    pub value: String,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct McpServerView {
    pub name: String,
    /// `file`（`mcp.json` 里的远端服务器）或 `plugin`（本地 MCP 插件）。
    pub source: &'static str,
    /// 插件来源才有：清单 id，`localServers` 按它记 env。
    pub package_id: Option<String>,
    /// 插件来源才有：清单里给人看的名字。
    pub package_name: Option<String>,
    /// 插件来源才有：这个插件的开关现在是不是开着（只读）。
    pub plugin_enabled: Option<bool>,
    /// 命令/参数能不能在界面里改。远端行为 `true`，插件行恒为 `false`。
    pub command_editable: bool,
    /// `stdio` / `http`；文件里写了个别的也原样带回来，`problem` 里说明。
    pub transport: String,
    pub enabled: bool,
    pub command: String,
    pub args: Vec<String>,
    pub env: Vec<KeyValue>,
    pub url: String,
    pub headers: Vec<KeyValue>,
    /// 属于这台服务器的 `permissions.allow` 精确规则。
    pub allow_rules: Vec<String>,
    /// 形状上的问题（不展开 `${VAR}`）。`None` = 至少形状是对的。
    pub problem: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct McpConfigView {
    pub path: String,
    pub servers: Vec<McpServerView>,
    pub allow: Vec<String>,
    /// 文件读不了/不是合法 JSON/顶层形状不对。有值时界面不给保存入口。
    pub config_error: Option<String>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpServerInput {
    /// `None` = 新增；`Some(old)` = 编辑（可能同时改名）。旧名字必须存在。
    #[serde(default)]
    pub original_name: Option<String>,
    pub name: String,
    pub transport: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: Vec<KeyValue>,
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub headers: Vec<KeyValue>,
    /// 改名时把旧前缀下的放行规则迁移到新名字（默认勾选）。
    #[serde(default = "default_true")]
    pub migrate_allow: bool,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct McpTestResult {
    pub ok: bool,
    pub tool_count: usize,
    pub tool_names: Vec<String>,
    pub truncated: bool,
    pub elapsed_ms: u64,
    pub error: Option<String>,
}

fn default_true() -> bool {
    true
}

// ─────────────────────────── 窗口鉴权 ───────────────────────────

fn caller(
    state: &AppState,
    webview: &Webview,
    process_id: Option<&str>,
) -> Result<Arc<HostWindow>> {
    let host = crate::deep::extension::host::resolve_host(
        &state.extension_hosts,
        webview.label(),
        process_id,
    )?;
    if !host.package.is_tool()
        || !host
            .package
            .has_capability(Capability::McpManage)
    {
        return fail("这个窗口没有 MCP 管理权限。");
    }
    Ok(host)
}

fn config_path(state: &AppState) -> std::path::PathBuf {
    config::path(&state.db_path)
}

/// 界面上这个服务器名是不是某张本地 MCP 插件卡。
fn plugin_package<'a>(
    packages: &'a [Arc<ExtensionPackage>],
    server_name: &str,
) -> Option<&'a Arc<ExtensionPackage>> {
    packages.iter().find(|package| {
        package.is_plugin()
            && package.manifest.mcp.is_some()
            && format!("plugin_{}", package.id()) == server_name
    })
}

/// 文件里有没有这一行。
///
/// 用来区分「插件行」和「碰巧和插件内部名重名的文件行」：前者只存在于清单里，
/// 后者在 `mcpServers` 里。冲突文件行必须允许改名/删除，否则冲突在界面上解不开。
fn file_has_server(path: &Path, name: &str) -> bool {
    let Ok(text) = std::fs::read_to_string(path) else {
        return false;
    };
    let Ok(root) = config::parse_json(&text) else {
        return false;
    };
    root.as_object()
        .and_then(|object| object.get("mcpServers"))
        .and_then(Value::as_object)
        .is_some_and(|servers| servers.contains_key(name))
}

/// 这一行只来自插件（清单里的 `mcp`），文件里没有同名行 → 配置工具不能改/删/启停。
fn plugin_only_row(packages: &[Arc<ExtensionPackage>], path: &Path, name: &str) -> bool {
    plugin_package(packages, name).is_some() && !file_has_server(path, name)
}

/// 这个窗口对应的包列表和插件开关状态。MCP 配置工具的读/写都以它为准。
fn host_context(
    state: &AppState,
    host: &HostWindow,
) -> Result<(Vec<Arc<ExtensionPackage>>, HashSet<String>)> {
    let ctx = crate::deep::extension::host::access_and_packages(
        state,
        Some(host.session_id.as_str()),
    )?;
    Ok((ctx.packages, ctx.enabled_plugins))
}

// ─────────────────────────── 读 ───────────────────────────

/// 读文件 + 插件，转成界面要的形状。**永远不展开 `${VAR}`**。
///
/// 先放文件行、再放插件行；插件行只来自清单，和文件里有没有同名服务器无关。
/// `mcpServers` 不存在时**不能提前返回**——那样插件行会跟着丢。
pub(crate) fn read(
    path: &Path,
    packages: &[Arc<ExtensionPackage>],
    enabled_plugins: &HashSet<String>,
) -> McpConfigView {
    let shown = crate::workspace::display(path);
    let mut view = McpConfigView {
        path: shown,
        servers: Vec::new(),
        allow: Vec::new(),
        config_error: None,
    };

    // 本地 env 跟运行时用同一份读取：缺文件、坏文件的处理口径必须一致。
    let loaded = config::load_all(path);

    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => {
            view.config_error = Some(format!("读不了这个文件：{e}"));
            return view;
        }
    };
    if !text.is_empty() {
        let root = match config::parse_json(&text) {
            Ok(root) => root,
            Err(e) => {
                view.config_error = Some(format!("不是合法的 JSON：{e}"));
                return view;
            }
        };
        if let Err(e) = config::validate_root(&root) {
            view.config_error = Some(format!("形状不对：{e}"));
            return view;
        }

        view.allow = config::allow_of(&root);
        if let Some(servers) = root
            .as_object()
            .and_then(|object| object.get("mcpServers"))
            .and_then(Value::as_object)
        {
            for (name, raw) in servers {
                let Some(raw) = raw.as_object() else {
                    continue; // validate_root 已经挡过；真到这儿就跳过
                };
                view.servers.push(server_view(name, raw, &view.allow));
            }
        }
    }

    for package in packages {
        if !package.is_plugin() {
            continue;
        }
        let Some(spec) = package.manifest.mcp.as_ref() else {
            continue;
        };
        let id = package.id().to_string();
        let name = format!("plugin_{id}");
        let overrides = loaded.local_env.get(&id);

        // 只展示清单声明过的键：用户能在界面里改的是值，不是键。文件里手写的
        // 其它键运行时仍会生效（用户自己的文件），但界面不该把它们当成可编辑项。
        let env: Vec<KeyValue> = spec
            .env
            .iter()
            .map(|(key, default)| KeyValue {
                key: key.clone(),
                value: overrides
                    .and_then(|map| map.get(key))
                    .cloned()
                    .unwrap_or_else(|| default.clone()),
            })
            .collect();

        let mut problems = Vec::new();
        if let Some(map) = overrides {
            let extra: Vec<&str> = map
                .keys()
                .filter(|key| !spec.env.contains_key(*key))
                .map(String::as_str)
                .collect();
            if !extra.is_empty() {
                problems.push(format!(
                    "localServers 里还有清单没声明的环境变量（{}），运行时仍会生效；\
                     用「打开配置文件」删掉，或让插件作者补进清单",
                    extra.join("、")
                ));
            }
        }

        view.servers.push(McpServerView {
            name,
            source: "plugin",
            package_id: Some(id.clone()),
            package_name: Some(package.manifest.name.clone()),
            plugin_enabled: Some(enabled_plugins.contains(&id)),
            command_editable: false,
            transport: "stdio".to_string(),
            enabled: enabled_plugins.contains(&id),
            command: spec.command.clone(),
            args: spec.args.clone(),
            env,
            url: String::new(),
            headers: Vec::new(),
            allow_rules: config::rules_for_server(&view.allow, &format!("plugin_{id}")),
            problem: (!problems.is_empty()).then(|| problems.join("；")),
        });
    }

    // 内部名冲突：文件里正好有一台叫 `plugin_<id>` 的服务器。运行时两边都不连
    // （见 `config::merge`），这里把两边都标出来，用户才知道改谁。
    // 只有**两边都在**才算冲突：插件行本来就叫这个名字，不能拿它自己跟自己比。
    let plugin_names: HashSet<String> = view
        .servers
        .iter()
        .filter(|server| server.source == "plugin")
        .map(|server| server.name.clone())
        .collect();
    let file_names: HashSet<String> = view
        .servers
        .iter()
        .filter(|server| server.source == "file")
        .map(|server| server.name.clone())
        .collect();
    for server in &mut view.servers {
        if !(plugin_names.contains(&server.name) && file_names.contains(&server.name)) {
            continue;
        }
        let note = if server.source == "plugin" {
            "这个内部名和 mcp.json 里的一台服务器重名，运行时两边都不会连接；\
             给文件里那台改个名字"
        } else {
            "这个名字和本地 MCP 插件的内部名重名，运行时两边都不会连接；给它改个名字"
        };
        server.problem = Some(match server.problem.take() {
            Some(existing) => format!("{existing}；{note}"),
            None => note.to_string(),
        });
    }

    view
}

fn server_view(name: &str, raw: &Map<String, Value>, allow: &[String]) -> McpServerView {
    let transport = raw
        .get("type")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .unwrap_or("stdio")
        .to_string();
    let enabled = raw.get("enabled").and_then(Value::as_bool).unwrap_or(true);
    let args = string_array(raw.get("args"));
    let (env, env_bad) = string_pairs(raw.get("env"));
    let (headers, headers_bad) = string_pairs(raw.get("headers"));

    let command = raw
        .get("command")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let url = raw
        .get("url")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();

    let mut problems = Vec::new();
    match transport.as_str() {
        "stdio" => {
            if command.trim().is_empty() {
                problems.push("没有填启动命令".to_string());
            }
        }
        "http" => {
            if url.trim().is_empty() {
                problems.push("没有填服务器地址".to_string());
            } else if !(url.starts_with("http://") || url.starts_with("https://")) {
                problems.push("地址要以 http:// 或 https:// 开头".to_string());
            }
        }
        other => problems.push(format!("连接方式「{other}」不认识，只支持 stdio 和 http")),
    }
    if raw.get("args").is_some_and(|v| !v.is_array()) {
        problems.push("args 应该是数组".to_string());
    } else if raw
        .get("args")
        .and_then(Value::as_array)
        .is_some_and(|a| a.iter().any(|v| !v.is_string()))
    {
        problems.push("args 里每一项都应该是字符串".to_string());
    }
    if env_bad {
        problems.push("env 应该是「键 → 字符串值」的对象".to_string());
    }
    if headers_bad {
        problems.push("headers 应该是「键 → 字符串值」的对象".to_string());
    }
    if raw.get("command").is_some_and(|v| !v.is_string()) {
        problems.push("command 应该是字符串".to_string());
    }
    if raw.get("url").is_some_and(|v| !v.is_string()) {
        problems.push("url 应该是字符串".to_string());
    }
    if raw.get("enabled").is_some_and(|v| v.as_bool().is_none()) {
        problems.push("enabled 应该是 true / false".to_string());
    }

    McpServerView {
        name: name.to_string(),
        source: "file",
        package_id: None,
        package_name: None,
        plugin_enabled: None,
        command_editable: true,
        transport,
        enabled,
        command,
        args,
        env,
        url,
        headers,
        allow_rules: config::rules_for_server(allow, name),
        problem: (!problems.is_empty()).then(|| problems.join("；")),
    }
}

fn string_array(value: Option<&Value>) -> Vec<String> {
    value
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

/// 键值对象 → 有序键值对。第二个返回值表示「形状不对」，但可读的部分照样带回来。
fn string_pairs(value: Option<&Value>) -> (Vec<KeyValue>, bool) {
    let Some(value) = value else {
        return (Vec::new(), false);
    };
    let Some(object) = value.as_object() else {
        return (Vec::new(), true);
    };
    let mut pairs = Vec::with_capacity(object.len());
    let mut bad = false;
    for (key, value) in object {
        match value.as_str() {
            Some(value) => pairs.push(KeyValue {
                key: key.clone(),
                value: value.to_string(),
            }),
            None => bad = true,
        }
    }
    (pairs, bad)
}

// ─────────────────────────── 读写文件 ───────────────────────────

/// 读整份文件；不存在 = 空对象。形状不对是**错误**（不覆盖读不懂的内容）。
fn read_root(path: &Path) -> std::result::Result<Value, String> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(json!({})),
        Err(e) => return Err(format!("读不了配置文件：{e}")),
    };
    let root = config::parse_json(&text)?;
    config::validate_root(&root)?;
    Ok(root)
}

fn servers_mut(root: &mut Value) -> std::result::Result<&mut Map<String, Value>, String> {
    let object = root
        .as_object_mut()
        .ok_or_else(|| "顶层应该是一个 JSON 对象".to_string())?;
    object
        .entry("mcpServers")
        .or_insert_with(|| Value::Object(Map::new()))
        .as_object_mut()
        .ok_or_else(|| "mcpServers 应该是一个对象".to_string())
}

fn set_allow(root: &mut Value, rules: &[String]) {
    let Some(object) = root.as_object_mut() else {
        return;
    };
    let Some(permissions) = object.get_mut("permissions").and_then(Value::as_object_mut) else {
        return;
    };
    if let Some(allow) = permissions.get_mut("allow") {
        *allow = json!(rules);
    } else if !rules.is_empty() {
        permissions.insert("allow".to_string(), json!(rules));
    }
}

// ─────────────────────────── 校验 ───────────────────────────

fn check_name(name: &str) -> std::result::Result<(), String> {
    if name.is_empty() {
        return Err("服务器名不能空。".to_string());
    }
    if name.chars().count() > MAX_NAME_CHARS {
        return Err(format!("服务器名最多 {MAX_NAME_CHARS} 个字符。"));
    }
    if name.chars().any(char::is_control) {
        return Err("服务器名里不能有换行/控制字符。".to_string());
    }
    Ok(())
}

fn check_pairs(pairs: &[KeyValue], what: &str) -> std::result::Result<(), String> {
    let mut seen = HashSet::new();
    for pair in pairs {
        let key = pair.key.trim();
        if key.is_empty() {
            return Err(format!("{what}里有一个空的名字。"));
        }
        if key.chars().count() > 200 {
            return Err(format!("{what}「{key}」的名字太长了。"));
        }
        if pair.value.chars().count() > 8192 {
            return Err(format!("{what}「{key}」的值太长了。"));
        }
        if !seen.insert(key.to_string()) {
            return Err(format!("{what}里的「{key}」写了不止一次。"));
        }
    }
    Ok(())
}

/// 配置工具只写远端 HTTP：本地 stdio 一律做成 MCP 插件，编辑能力跟着插件走。
///
/// 放在命令边界而不是 `save` 里：`save` 仍要能处理文件里的旧 stdio 行
/// （读取、测试、删除），只是窗口不再提供新增/编辑入口。
fn check_config_tool_transport(input: &McpServerInput) -> std::result::Result<(), String> {
    if input.transport.trim() != "http" {
        return Err(
            "这个窗口只添加和编辑远端 HTTP 服务器。本地 stdio 服务器请做成 MCP 插件，\
             装进「MCP（自建）」后在插件行里改环境变量。"
                .to_string(),
        );
    }
    Ok(())
}

/// 形状校验 + 转成 `FileServer`。**不展开 `${VAR}`**（测试连接时才展开）。
fn checked_input(input: &McpServerInput) -> std::result::Result<FileServer, String> {
    let name = input.name.trim();
    check_name(name)?;
    let transport = input.transport.trim();
    if !matches!(transport, "stdio" | "http") {
        return Err("连接方式只支持 stdio 和 http。".to_string());
    }
    if input.args.len() > 200 {
        return Err("参数最多 200 条。".to_string());
    }
    if input.args.iter().any(|a| a.chars().count() > 8192) {
        return Err("有一条参数太长了。".to_string());
    }
    if input.env.len() > 100 || input.headers.len() > 100 {
        return Err("环境变量/请求头最多各 100 条。".to_string());
    }
    check_pairs(&input.env, "环境变量")?;
    check_pairs(&input.headers, "请求头")?;

    let mut server = FileServer {
        r#type: Some(transport.to_string()),
        enabled: Some(input.enabled),
        ..FileServer::default()
    };
    if transport == "stdio" {
        let command = input.command.trim();
        if command.is_empty() {
            return Err("stdio 服务器要填启动命令。".to_string());
        }
        if command.chars().count() > 1024 {
            return Err("启动命令太长了。".to_string());
        }
        server.command = Some(command.to_string());
        server.args = input.args.clone();
        server.env = input
            .env
            .iter()
            .map(|pair| (pair.key.trim().to_string(), pair.value.clone()))
            .collect();
    } else {
        let url = input.url.trim();
        if url.is_empty() {
            return Err("http 服务器要填服务器地址。".to_string());
        }
        if !(url.starts_with("http://") || url.starts_with("https://")) {
            return Err("服务器地址要以 http:// 或 https:// 开头。".to_string());
        }
        if url.chars().count() > 2048 {
            return Err("服务器地址太长了。".to_string());
        }
        server.url = Some(url.to_string());
        server.headers = input
            .headers
            .iter()
            .map(|pair| (pair.key.trim().to_string(), pair.value.clone()))
            .collect();
    }
    Ok(server)
}

/// 输入 → 文件里存的那个对象。编辑时保留旧对象里的未知键。
fn server_object(input: &McpServerInput, old: Option<&Map<String, Value>>) -> Map<String, Value> {
    let mut object = old.cloned().unwrap_or_default();
    let transport = input.transport.trim();

    object.remove("type");
    object.remove("command");
    object.remove("args");
    object.remove("env");
    object.remove("url");
    object.remove("headers");

    if transport == "http" {
        object.insert("type".to_string(), json!("http"));
        object.insert("url".to_string(), json!(input.url.trim()));
        object.insert("headers".to_string(), pairs_object(&input.headers));
    } else {
        object.insert("command".to_string(), json!(input.command.trim()));
        object.insert("args".to_string(), json!(input.args));
        object.insert("env".to_string(), pairs_object(&input.env));
    }
    object.insert("enabled".to_string(), json!(input.enabled));
    object
}

fn pairs_object(pairs: &[KeyValue]) -> Value {
    let mut map = Map::new();
    for pair in pairs {
        map.insert(pair.key.trim().to_string(), json!(pair.value));
    }
    Value::Object(map)
}

// ─────────────────────────── 写：存 / 删 / 启停 / 撤销放行 ───────────────────────────

/// 新增或编辑一台服务器。
pub(crate) fn save(path: &Path, input: McpServerInput) -> std::result::Result<(), String> {
    checked_input(&input)?;
    let mut root = read_root(path)?;
    let new_name = input.name.trim().to_string();

    let old_name = input.original_name.as_deref().map(str::trim);
    let mut allow = config::allow_of(&root);

    {
        let servers = servers_mut(&mut root)?;
        let old = match old_name {
            Some(old) => {
                if old.is_empty() {
                    return Err("旧服务器名是空的。".to_string());
                }
                Some(
                    servers
                        .get(old)
                        .and_then(Value::as_object)
                        .cloned()
                        .ok_or_else(|| format!("找不到要编辑的服务器「{old}」，刷新一下再试。"))?,
                )
            }
            None => None,
        };
        if servers.contains_key(&new_name) && old_name != Some(new_name.as_str()) {
            return Err(format!("已经有一台叫「{new_name}」的服务器了。"));
        }

        // 改名时先迁移放行规则，再换键。
        if let Some(old) = old_name
            && old != new_name
            && input.migrate_allow
        {
            migrate_rules(&mut allow, old, &new_name);
        }

        // 新版 Object 插到末尾，旧键删掉。
        if let Some(old) = old_name
            && old != new_name
        {
            servers.remove(old);
        }
        servers.insert(new_name, Value::Object(server_object(&input, old.as_ref())));
    }

    set_allow(&mut root, &allow);
    config::write_root_atomic(path, &root)
}

fn migrate_rules(allow: &mut Vec<String>, old: &str, new: &str) {
    let old_prefix = config::wire_prefix(old);
    let new_prefix = config::wire_prefix(new);
    for rule in allow.iter_mut() {
        if let Some(rest) = rule.strip_prefix(&old_prefix) {
            *rule = format!("{new_prefix}{rest}");
        }
    }
    // 迁移后可能和新服务器原有的规则重复。保序去重。
    let mut seen = HashSet::new();
    allow.retain(|rule| seen.insert(rule.clone()));
}

/// 删一台服务器。返回受影响的放行规则（界面已经展示过；这里回报一声）。
pub(crate) fn delete(
    path: &Path,
    name: &str,
    remove_allow: bool,
) -> std::result::Result<Vec<String>, String> {
    let name = name.trim();
    check_name(name)?;
    let mut root = read_root(path)?;
    {
        let servers = servers_mut(&mut root)?;
        if servers.remove(name).is_none() {
            return Err(format!("找不到服务器「{name}」，刷新一下再试。"));
        }
    }

    let mut affected = Vec::new();
    if remove_allow {
        let mut allow = config::allow_of(&root);
        affected = config::rules_for_server(&allow, name);
        if !affected.is_empty() {
            let prefix = config::wire_prefix(name);
            allow.retain(|rule| !rule.starts_with(&prefix));
            set_allow(&mut root, &allow);
        }
    }
    config::write_root_atomic(path, &root)?;
    Ok(affected)
}

/// 启停一台服务器：只写 `enabled`，不动其他字段。
pub(crate) fn set_enabled(
    path: &Path,
    name: &str,
    enabled: bool,
) -> std::result::Result<(), String> {
    let name = name.trim();
    check_name(name)?;
    let mut root = read_root(path)?;
    let server = servers_mut(&mut root)?
        .get_mut(name)
        .and_then(Value::as_object_mut)
        .ok_or_else(|| format!("找不到服务器「{name}」，刷新一下再试。"))?;
    server.insert("enabled".to_string(), json!(enabled));
    config::write_root_atomic(path, &root)
}

/// 撤销一条精确的放行规则。规则不在名单里就当已经删过（幂等）。
pub(crate) fn allow_remove(path: &Path, rule: &str) -> std::result::Result<(), String> {
    if rule.trim().is_empty() {
        return Err("规则是空的。".to_string());
    }
    let mut root = read_root(path)?;
    let mut allow = config::allow_of(&root);
    let before = allow.len();
    allow.retain(|r| r != rule);
    if allow.len() == before {
        return Ok(());
    }
    set_allow(&mut root, &allow);
    config::write_root_atomic(path, &root)
}

// ─────────────────────────── 测试连接 ───────────────────────────

/// 测试一台（可能还没保存的）服务器：真连一次、列工具、立刻断开。
///
/// **不落盘。** stdio 用安静模式：服务器的 stderr 不进后端日志。返回的错误按
/// 草稿里的 env/header 值做脱敏，再截断——服务器和网络库经常把请求头原样回显。
pub(crate) async fn test(
    input: &McpServerInput,
    http: &reqwest::Client,
    cancel: &CancellationToken,
) -> McpTestResult {
    let started = Instant::now();
    let empty = |error: String| McpTestResult {
        ok: false,
        tool_count: 0,
        tool_names: Vec::new(),
        truncated: false,
        elapsed_ms: started.elapsed().as_millis() as u64,
        error: Some(error),
    };

    let server = match checked_input(input) {
        Ok(server) => server,
        Err(e) => return empty(e),
    };
    let secrets = secrets_of(input);
    let name = input.name.trim().to_string();
    let parsed = match config::parse_server(&name, server) {
        Ok(parsed) => parsed,
        Err(e) => return empty(redact(&e, &secrets)),
    };

    let http = http.clone();
    let cancel = cancel.clone();
    let outcome = tokio::time::timeout(TEST_TIMEOUT, async move {
        let client = McpClient::connect_with(&parsed, &http, &cancel, true).await?;
        let mut tools: Vec<String> = client.tools().into_iter().map(|t| t.name).collect();
        client.close().await;
        let truncated = tools.len() > MAX_TEST_TOOLS;
        tools.truncate(MAX_TEST_TOOLS);
        Ok::<(Vec<String>, bool), String>((tools, truncated))
    })
    .await;

    match outcome {
        Ok(Ok((tool_names, truncated))) => McpTestResult {
            ok: true,
            tool_count: tool_names.len(),
            tool_names,
            truncated,
            elapsed_ms: started.elapsed().as_millis() as u64,
            error: None,
        },
        Ok(Err(e)) => empty(redact(&e, &secrets)),
        Err(_) => empty(format!(
            "{} 秒内没有连上并完成初始化，先检查命令/地址和网络。",
            TEST_TIMEOUT.as_secs()
        )),
    }
}

/// 可能出现在错误信息里的秘密：草稿里的环境变量值和请求头值（长度够才会替换）。
fn secrets_of(input: &McpServerInput) -> Vec<String> {
    let mut secrets: Vec<String> = input
        .env
        .iter()
        .chain(input.headers.iter())
        .map(|pair| pair.value.clone())
        .filter(|v| v.chars().count() >= 4)
        .collect();
    // 长的先换，避免短值先命中把长值拆碎。
    secrets.sort_by_key(|s| std::cmp::Reverse(s.chars().count()));
    secrets.dedup();
    secrets
}

fn redact(text: &str, secrets: &[String]) -> String {
    let mut out = text.to_string();
    for secret in secrets {
        if !secret.is_empty() {
            out = out.replace(secret, "***");
        }
    }
    truncate_chars(out, MAX_TEST_ERROR_CHARS)
}

fn truncate_chars(text: String, max: usize) -> String {
    if text.chars().count() <= max {
        return text;
    }
    let mut out: String = text.chars().take(max).collect();
    out.push_str("\n…（错误信息太长，后面截掉了）");
    out
}

// ─────────────────────────── Tauri 命令 ───────────────────────────

#[tauri::command]
pub async fn mcp_config_read(
    webview: Webview,
    state: State<'_, AppState>,
    process_id: Option<String>,
) -> Result<McpConfigView> {
    let host = caller(&state, &webview, process_id.as_deref())?;
    let (packages, enabled) = host_context(&state, &host)?;
    Ok(read(&config_path(&state), &packages, &enabled))
}

#[tauri::command]
pub async fn mcp_server_save(
    webview: Webview,
    state: State<'_, AppState>,
    input: McpServerInput,
    process_id: Option<String>,
) -> Result<()> {
    let host = caller(&state, &webview, process_id.as_deref())?;
    let (packages, _) = host_context(&state, &host)?;
    let path = config_path(&state);

    // 2026-11-02：窗口只收远端 HTTP。旧 stdio 行留在文件里照常运行，
    // 但要改成插件包之后才能在插件行里编辑。
    check_config_tool_transport(&input).map_err(KivaiError::Msg)?;

    // 插件行只读：它的真值在插件清单里。碰巧和插件内部名重名的**文件行**要放行，
    // 否则用户没法把它改名来解决冲突——判据是这一行到底在不在文件里。
    if let Some(old) = input.original_name.as_deref().map(str::trim)
        && plugin_only_row(&packages, &path, old)
    {
        return fail(format!(
            "「{old}」是本地 MCP 插件的内部名，不能在这里改。\
             要调整它就在扩展面板里操作那个插件。"
        ));
    }
    let new_name = input.name.trim();
    if plugin_package(&packages, new_name).is_some()
        && input.original_name.as_deref().map(str::trim) != Some(new_name)
    {
        return fail(format!(
            "「{new_name}」已经被本地 MCP 插件占用了，换一个名字。"
        ));
    }

    save(&path, input).map_err(KivaiError::Msg)
}

#[tauri::command]
pub async fn mcp_server_delete(
    webview: Webview,
    state: State<'_, AppState>,
    name: String,
    remove_allow: bool,
    process_id: Option<String>,
) -> Result<Vec<String>> {
    let host = caller(&state, &webview, process_id.as_deref())?;
    let (packages, _) = host_context(&state, &host)?;
    let path = config_path(&state);
    if plugin_only_row(&packages, &path, name.trim()) {
        return fail("这一行来自本地 MCP 插件，不能在这里删除。要移除就去扩展面板卸载那个插件。");
    }
    delete(&path, &name, remove_allow).map_err(KivaiError::Msg)
}

#[tauri::command]
pub async fn mcp_server_set_enabled(
    webview: Webview,
    state: State<'_, AppState>,
    name: String,
    enabled: bool,
    process_id: Option<String>,
) -> Result<()> {
    let host = caller(&state, &webview, process_id.as_deref())?;
    let (packages, _) = host_context(&state, &host)?;
    let path = config_path(&state);
    if plugin_only_row(&packages, &path, name.trim()) {
        return fail(
            "本地 MCP 插件的开关在扩展面板里（扩展 → 插件 → 自建插件 → MCP（自建））。",
        );
    }
    set_enabled(&path, &name, enabled).map_err(KivaiError::Msg)
}

#[tauri::command]
pub async fn mcp_server_test(
    webview: Webview,
    state: State<'_, AppState>,
    input: McpServerInput,
    process_id: Option<String>,
) -> Result<McpTestResult> {
    let _ = caller(&state, &webview, process_id.as_deref())?;
    let cancel = CancellationToken::new();
    Ok(test(&input, &state.http, &cancel).await)
}

/// 用系统默认程序打开 `mcp.json`。文件不存在时先建一个最小模板；已存在的文件
/// 一个字节都不碰（写坏了也照常打开，让用户自己看/改）。
#[tauri::command]
pub async fn mcp_config_open(
    webview: Webview,
    state: State<'_, AppState>,
    process_id: Option<String>,
) -> Result<()> {
    let _ = caller(&state, &webview, process_id.as_deref())?;
    let path = config_path(&state);
    config::ensure_file(&path)?;
    tokio::task::spawn_blocking(move || crate::deep::tools::opener::shell_open(&path))
        .await
        .map_err(|e| KivaiError::Msg(format!("打开配置文件失败：{e}")))?
        .map_err(KivaiError::Msg)
}

/// 打开本机 Agent 中转的数据目录（`relay.json`、`relay.db` 和两份连接器）。
///
/// 和中转状态一样只读：界面传不了路径，目录由宿主自己推出来；权限仍走
/// `mcp.manage`，和 MCP 配置窗口共用同一个校验。
#[tauri::command]
pub async fn relay_dir_open(
    webview: Webview,
    state: State<'_, AppState>,
    process_id: Option<String>,
) -> Result<()> {
    let _ = caller(&state, &webview, process_id.as_deref())?;
    let dir = state.relay.data_dir();
    // 降级运行（配置没写成功）时目录可能还不存在；先补上再打开。
    std::fs::create_dir_all(&dir)
        .map_err(|e| KivaiError::Msg(format!("创建中转文件夹失败：{e}")))?;
    tokio::task::spawn_blocking(move || crate::deep::tools::opener::shell_open(&dir))
        .await
        .map_err(|e| KivaiError::Msg(format!("打开中转文件夹失败：{e}")))?
        .map_err(KivaiError::Msg)
}

/// 从界面发来的 env 收出要落盘的覆盖值。
///
/// **只接受清单声明过的键**。界面只发这些键；万一有别的调用方（比如以后某个
/// 声明了 `mcp.manage` 的第三方工具）想写 `NODE_OPTIONS`/`PATH` 这类启动环境，
/// 在这里直接拒掉。值等于清单默认值的就不落盘，用户想恢复默认就填回默认值。
fn local_env_overrides(
    package: &ExtensionPackage,
    env: &[KeyValue],
) -> Result<BTreeMap<String, String>> {
    let spec = package
        .manifest
        .mcp
        .as_ref()
        .ok_or_else(|| KivaiError::Msg("这个插件没有声明本地 MCP 服务器。".into()))?;

    let mut overrides = BTreeMap::new();
    let mut seen = HashSet::new();
    for pair in env {
        let key = pair.key.trim();
        if !seen.insert(key.to_string()) {
            return fail(format!("环境变量「{key}」写了不止一次。"));
        }
        let Some(default) = spec.env.get(key) else {
            return fail(format!(
                "插件「{}」没有声明环境变量「{key}」，不能从界面上加。",
                package.manifest.name
            ));
        };
        if pair.value != *default {
            overrides.insert(key.to_string(), pair.value.clone());
        }
    }
    Ok(overrides)
}

/// 保存一个本地 MCP 插件的 env 覆盖值。
#[tauri::command]
pub async fn mcp_local_env_save(
    webview: Webview,
    state: State<'_, AppState>,
    server_name: String,
    env: Vec<KeyValue>,
    process_id: Option<String>,
) -> Result<()> {
    let host = caller(&state, &webview, process_id.as_deref())?;
    let (packages, _) = host_context(&state, &host)?;
    let package = plugin_package(&packages, server_name.trim()).ok_or_else(|| {
        KivaiError::Msg(format!(
            "找不到本地 MCP 插件「{}」，刷新一下列表。",
            server_name.trim()
        ))
    })?;
    let overrides = local_env_overrides(package, &env)?;
    config::set_local_env(&config_path(&state), package.id(), &overrides)
}

/// 测试一个本地 MCP 插件的服务器。
///
/// **不能复用 `mcp_server_test`**：那条路没有 `cwd`，清单里的相对命令/参数会在
/// 应用安装目录里执行，测试通过、真正运行时却起不来（或反过来）。
#[tauri::command]
pub async fn mcp_plugin_test(
    webview: Webview,
    state: State<'_, AppState>,
    server_name: String,
    process_id: Option<String>,
) -> Result<McpTestResult> {
    let host = caller(&state, &webview, process_id.as_deref())?;
    let (packages, _) = host_context(&state, &host)?;
    let package = plugin_package(&packages, server_name.trim()).ok_or_else(|| {
        KivaiError::Msg(format!(
            "找不到本地 MCP 插件「{}」，刷新一下列表。",
            server_name.trim()
        ))
    })?;

    let started = Instant::now();
    let loaded = config::load_all(&config_path(&state));
    let parsed = match crate::deep::extension::runtime::local_server(package, &loaded.local_env) {
        Some(Ok(config)) => config,
        Some(Err(e)) => {
            return Ok(McpTestResult {
                ok: false,
                tool_count: 0,
                tool_names: Vec::new(),
                truncated: false,
                elapsed_ms: started.elapsed().as_millis() as u64,
                error: Some(e),
            });
        }
        None => {
            return fail("这个插件没有声明本地 MCP 服务器。");
        }
    };
    let secrets: Vec<String> = parsed
        .env
        .values()
        .filter(|v| v.chars().count() >= 4)
        .cloned()
        .collect();

    let http = state.http.clone();
    let cancel = CancellationToken::new();
    let outcome = tokio::time::timeout(TEST_TIMEOUT, async move {
        let client = McpClient::connect_with(&parsed, &http, &cancel, true).await?;
        let mut tools: Vec<String> = client.tools().into_iter().map(|t| t.name).collect();
        client.close().await;
        let truncated = tools.len() > MAX_TEST_TOOLS;
        tools.truncate(MAX_TEST_TOOLS);
        Ok::<(Vec<String>, bool), String>((tools, truncated))
    })
    .await;

    let empty = |error: String| McpTestResult {
        ok: false,
        tool_count: 0,
        tool_names: Vec::new(),
        truncated: false,
        elapsed_ms: started.elapsed().as_millis() as u64,
        error: Some(redact(&error, &secrets)),
    };
    Ok(match outcome {
        Ok(Ok((tool_names, truncated))) => McpTestResult {
            ok: true,
            tool_count: tool_names.len(),
            tool_names,
            truncated,
            elapsed_ms: started.elapsed().as_millis() as u64,
            error: None,
        },
        Ok(Err(e)) => empty(e),
        Err(_) => empty(format!(
            "{} 秒内没有连上并完成初始化，先检查命令/地址和网络。",
            TEST_TIMEOUT.as_secs()
        )),
    })
}

/// 用系统默认程序打开一个本地 MCP 插件的 `extension.json`。
///
/// 路径由后端按插件卡推出的包根拼出来（`<包根>/extension.json`），界面传不了
/// 任何路径，只能传服务器内部名。
#[tauri::command]
pub async fn mcp_plugin_config_open(
    webview: Webview,
    state: State<'_, AppState>,
    server_name: String,
    process_id: Option<String>,
) -> Result<()> {
    let host = caller(&state, &webview, process_id.as_deref())?;
    let (packages, _) = host_context(&state, &host)?;
    let name = server_name.trim();
    let package = plugin_package(&packages, name).ok_or_else(|| {
        KivaiError::Msg(format!("找不到本地 MCP 插件「{name}」，刷新一下列表。"))
    })?;

    let path = package.root.join("extension.json");
    if !path.is_file() {
        return fail(format!(
            "插件「{}」的 extension.json 不存在：{}",
            package.manifest.name,
            path.display()
        ));
    }
    tokio::task::spawn_blocking(move || crate::deep::tools::opener::shell_open(&path))
        .await
        .map_err(|e| KivaiError::Msg(format!("打开插件清单失败：{e}")))?
        .map_err(KivaiError::Msg)
}

#[tauri::command]
pub async fn mcp_allow_remove(
    webview: Webview,
    state: State<'_, AppState>,
    rule: String,
    process_id: Option<String>,
) -> Result<()> {
    let _ = caller(&state, &webview, process_id.as_deref())?;
    allow_remove(&config_path(&state), &rule).map_err(KivaiError::Msg)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn temp_dir(tag: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!(
            "kivai-mcp-manage-{tag}-{}",
            crate::db::new_id()
        ));
        std::fs::create_dir_all(&p).expect("建临时目录");
        p
    }

    /// 没有插件包的普通读取（大多数文件形状测试用这个）。
    fn read_plain(path: &Path) -> McpConfigView {
        read(path, &[], &HashSet::new())
    }

    fn input(name: &str) -> McpServerInput {
        McpServerInput {
            original_name: None,
            name: name.to_string(),
            transport: "stdio".to_string(),
            enabled: true,
            command: "python".to_string(),
            args: vec!["server.py".to_string()],
            env: Vec::new(),
            url: String::new(),
            headers: Vec::new(),
            migrate_allow: true,
        }
    }

    #[test]
    fn config_tool_only_accepts_http_saves() {
        let stdio = input("local");
        assert!(
            check_config_tool_transport(&stdio)
                .unwrap_err()
                .contains("MCP 插件")
        );

        let mut http = input("remote");
        http.transport = "http".to_string();
        http.command.clear();
        http.args.clear();
        http.url = "https://example.com/mcp".to_string();
        assert!(check_config_tool_transport(&http).is_ok());
    }

    #[test]
    fn a_missing_file_reads_as_no_servers() {
        let dir = temp_dir("missing");
        let view = read_plain(&dir.join("mcp.json"));
        assert!(view.servers.is_empty());
        assert!(view.allow.is_empty());
        assert!(view.config_error.is_none());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn read_keeps_placeholders_and_reports_broken_json_without_writing() {
        let dir = temp_dir("read");
        let path = dir.join("mcp.json");
        std::fs::write(
            &path,
            r#"{
              "mcpServers": {
                "remote": {
                  "type": "http",
                  "url": "https://x/mcp",
                  "headers": { "Authorization": "Bearer ${TOKEN}" }
                }
              },
              "permissions": { "allow": ["mcp__remote__echo", "mcp__other__x"] },
              "其它": { "留着": true }
            }"#,
        )
        .unwrap();
        let view = read_plain(&path);
        assert!(view.config_error.is_none());
        assert_eq!(view.servers.len(), 1);
        assert_eq!(view.servers[0].headers[0].value, "Bearer ${TOKEN}");
        assert_eq!(view.servers[0].allow_rules, vec!["mcp__remote__echo"]);

        std::fs::write(&path, "{ broken").unwrap();
        let view = read_plain(&path);
        assert!(view.config_error.is_some());
        assert!(view.servers.is_empty());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "{ broken", "读只读，不改文件");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn save_adds_edits_and_keeps_unknown_keys() {
        let dir = temp_dir("save");
        let path = dir.join("mcp.json");
        std::fs::write(
            &path,
            r#"{
              "mcpServers": {
                "demo": { "command": "old", "x-note": "keep me" }
              },
              "permissions": { "allow": ["mcp__demo__echo"] },
              "其它": 1
            }"#,
        )
        .unwrap();

        let mut edit = input("demo");
        edit.original_name = Some("demo".to_string());
        edit.command = "new".to_string();
        edit.env = vec![KeyValue {
            key: "TOKEN".to_string(),
            value: "${TOKEN}".to_string(),
        }];
        save(&path, edit).unwrap();

        let root: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(root["mcpServers"]["demo"]["command"], "new");
        assert_eq!(root["mcpServers"]["demo"]["x-note"], "keep me");
        assert_eq!(root["mcpServers"]["demo"]["env"]["TOKEN"], "${TOKEN}");
        assert_eq!(root["其它"], 1);
        assert_eq!(root["permissions"]["allow"][0], "mcp__demo__echo");

        save(&path, input("second")).unwrap();
        let root: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(root["mcpServers"]["second"]["command"], "python");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn save_rejects_duplicates_and_bad_shapes() {
        let dir = temp_dir("save-bad");
        let path = dir.join("mcp.json");
        save(&path, input("a")).unwrap();
        assert!(save(&path, input("a")).unwrap_err().contains("已经有一台"));

        let mut missing = input("b");
        missing.command = "  ".to_string();
        assert!(save(&path, missing).unwrap_err().contains("启动命令"));

        let mut bad_url = input("c");
        bad_url.transport = "http".to_string();
        bad_url.url = "ftp://x".to_string();
        assert!(save(&path, bad_url).unwrap_err().contains("http"));

        let mut bad_type = input("d");
        bad_type.transport = "sse".to_string();
        assert!(save(&path, bad_type).unwrap_err().contains("stdio"));

        let mut bad_env = input("e");
        bad_env.env = vec![
            KeyValue { key: "A".into(), value: "1".into() },
            KeyValue { key: "A".into(), value: "2".into() },
        ];
        assert!(save(&path, bad_env).unwrap_err().contains("不止一次"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn switching_transport_drops_the_other_side() {
        let dir = temp_dir("switch");
        let path = dir.join("mcp.json");
        save(&path, input("demo")).unwrap();

        let mut http = input("demo");
        http.original_name = Some("demo".to_string());
        http.transport = "http".to_string();
        http.url = "https://x/mcp".to_string();
        http.command = String::new();
        http.args.clear();
        save(&path, http).unwrap();

        let root: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        let server = &root["mcpServers"]["demo"];
        assert_eq!(server["type"], "http");
        assert!(server.get("command").is_none());
        assert!(server.get("args").is_none());
        assert!(server.get("env").is_none());
        assert_eq!(server["url"], "https://x/mcp");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn delete_and_rename_handle_allow_rules() {
        let dir = temp_dir("allow");
        let path = dir.join("mcp.json");
        std::fs::write(
            &path,
            r#"{
              "mcpServers": { "old": { "command": "x" }, "keep": { "command": "y" } },
              "permissions": { "allow": ["mcp__old__echo", "mcp__old__echo2", "mcp__keep__x"] }
            }"#,
        )
        .unwrap();

        let mut renamed = input("new");
        renamed.original_name = Some("old".to_string());
        save(&path, renamed).unwrap();
        let root: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert!(root["mcpServers"].get("old").is_none());
        assert!(root["mcpServers"].get("new").is_some());
        assert_eq!(
            config::allow_of(&root),
            vec!["mcp__new__echo", "mcp__new__echo2", "mcp__keep__x"]
        );

        let removed = delete(&path, "new", true).unwrap();
        assert_eq!(removed, vec!["mcp__new__echo", "mcp__new__echo2"]);
        let root: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(config::allow_of(&root), vec!["mcp__keep__x"]);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn rename_without_migration_leaves_the_rules_alone() {
        let dir = temp_dir("rename-keep");
        let path = dir.join("mcp.json");
        std::fs::write(
            &path,
            r#"{ "mcpServers": { "old": { "command": "x" } },
                "permissions": { "allow": ["mcp__old__echo"] } }"#,
        )
        .unwrap();
        let mut renamed = input("new");
        renamed.original_name = Some("old".to_string());
        renamed.migrate_allow = false;
        save(&path, renamed).unwrap();
        let root: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(config::allow_of(&root), vec!["mcp__old__echo"]);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn set_enabled_and_allow_remove_are_narrow() {
        let dir = temp_dir("narrow");
        let path = dir.join("mcp.json");
        std::fs::write(
            &path,
            r#"{ "mcpServers": { "demo": { "command": "x", "env": { "A": "1" } } },
                "permissions": { "allow": ["mcp__demo__echo", "mcp__demo__echo2"] } }"#,
        )
        .unwrap();

        set_enabled(&path, "demo", false).unwrap();
        let root: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(root["mcpServers"]["demo"]["enabled"], false);
        assert_eq!(root["mcpServers"]["demo"]["env"]["A"], "1");

        allow_remove(&path, "mcp__demo__echo").unwrap();
        let root: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(config::allow_of(&root), vec!["mcp__demo__echo2"]);
        allow_remove(&path, "mcp__not__there").unwrap(); // 幂等
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_broken_file_is_never_overwritten() {
        let dir = temp_dir("broken");
        let path = dir.join("mcp.json");
        std::fs::write(&path, "{ broken").unwrap();
        assert!(save(&path, input("x")).is_err());
        assert!(delete(&path, "x", true).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "{ broken");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn secrets_are_redacted_and_errors_truncated() {
        let mut draft = input("x");
        draft.env = vec![KeyValue {
            key: "TOKEN".into(),
            value: "super-secret".into(),
        }];
        let secrets = secrets_of(&draft);
        assert_eq!(
            redact("请求失败：Bearer super-secret", &secrets),
            "请求失败：Bearer ***"
        );
        let long = "x".repeat(MAX_TEST_ERROR_CHARS + 10);
        let cut = redact(&long, &[]);
        assert!(cut.chars().count() < MAX_TEST_ERROR_CHARS + 100);
        assert!(cut.contains("截掉"));
    }

    #[test]
    fn test_rejects_bad_shape_without_touching_disk() {
        let mut bad = input("x");
        bad.command = String::new();
        let rt = tokio::runtime::Runtime::new().unwrap();
        let result = rt.block_on(test(&bad, &reqwest::Client::new(), &CancellationToken::new()));
        assert!(!result.ok);
        assert!(result.error.unwrap().contains("启动命令"));
    }

    fn mcp_package(dir: &Path, id: &str) -> Arc<ExtensionPackage> {
        let root = dir.join(id);
        std::fs::create_dir_all(&root).expect("package dir");
        let manifest = json!({
            "schema": 1,
            "kind": "plugin",
            "id": id,
            "name": "微信发送",
            "version": "1.0.0",
            "description": "测试本地 MCP 插件。",
            "icon": "",
            "actions": [],
            "mcp": {
                "command": "python",
                "args": ["server.py"],
                "env": { "APP_ID": "默认", "APP_TOKEN": "" }
            }
        });
        std::fs::write(root.join("extension.json"), manifest.to_string()).expect("manifest");
        Arc::new(
            crate::deep::extension::discovery::load_standalone(&root).expect("load package"),
        )
    }

    #[test]
    fn plugin_rows_come_from_the_manifest_without_mcp_json() {
        let dir = temp_dir("plugin-row");
        let path = dir.join("mcp.json");
        let package = mcp_package(&dir, "wechat_send");

        let view = read(&path, std::slice::from_ref(&package), &HashSet::new());
        assert_eq!(view.servers.len(), 1, "没有 mcp.json 也要有插件行");
        let row = &view.servers[0];
        assert_eq!(row.source, "plugin");
        assert_eq!(row.name, "plugin_wechat_send");
        assert_eq!(row.package_name.as_deref(), Some("微信发送"));
        assert_eq!(row.command, "python");
        assert!(!row.command_editable);
        assert_eq!(row.plugin_enabled, Some(false));
        assert_eq!(row.env[0].value, "默认");
        assert!(
            row.problem.is_none(),
            "没有同名文件行时，插件行不该报内部名冲突：{:?}",
            row.problem
        );

        // 覆盖值和未声明的键：值照常显示，未声明的键在 problem 里点名。
        std::fs::write(
            &path,
            r#"{ "localServers": { "wechat_send": { "env": { "APP_ID": "mine", "EXTRA": "x" } } } }"#,
        )
        .unwrap();
        let enabled: HashSet<String> = ["wechat_send".to_string()].into_iter().collect();
        let view = read(&path, &[package], &enabled);
        let row = view
            .servers
            .iter()
            .find(|s| s.source == "plugin")
            .expect("plugin row");
        assert_eq!(
            row.env
                .iter()
                .find(|kv| kv.key == "APP_ID")
                .map(|kv| kv.value.as_str()),
            Some("mine")
        );
        assert_eq!(row.plugin_enabled, Some(true));
        assert!(row.problem.as_deref().unwrap_or("").contains("EXTRA"));

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_colliding_file_row_and_the_plugin_row_are_both_marked() {
        let dir = temp_dir("collision");
        let path = dir.join("mcp.json");
        std::fs::write(
            &path,
            r#"{ "mcpServers": { "plugin_wechat_send": { "command": "other" } } }"#,
        )
        .unwrap();
        let package = mcp_package(&dir, "wechat_send");

        let view = read(&path, &[package], &HashSet::new());
        assert_eq!(view.servers.len(), 2);
        let file = view
            .servers
            .iter()
            .find(|s| s.source == "file")
            .expect("file row");
        let plugin = view
            .servers
            .iter()
            .find(|s| s.source == "plugin")
            .expect("plugin row");
        assert!(file.command_editable, "冲突文件行要能改名，否则解不开");
        assert!(file.problem.as_deref().unwrap_or("").contains("重名"));
        assert!(plugin.problem.as_deref().unwrap_or("").contains("重名"));

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn plugin_only_rows_are_distinguished_from_colliding_file_rows() {
        let dir = temp_dir("plugin-only");
        let path = dir.join("mcp.json");
        let package = mcp_package(&dir, "wechat_send");

        assert!(plugin_only_row(std::slice::from_ref(&package), &path, "plugin_wechat_send"));
        assert!(!plugin_only_row(std::slice::from_ref(&package), &path, "elsewhere"));

        std::fs::write(
            &path,
            r#"{ "mcpServers": { "plugin_wechat_send": { "command": "other" } } }"#,
        )
        .unwrap();
        assert!(
            !plugin_only_row(std::slice::from_ref(&package), &path, "plugin_wechat_send"),
            "同名文件行必须允许改名/删除"
        );

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn local_env_overrides_accept_only_declared_keys() {
        let dir = temp_dir("local-env-filter");
        let package = mcp_package(&dir, "wechat_send");
        let pairs = |items: &[(&str, &str)]| -> Vec<KeyValue> {
            items
                .iter()
                .map(|(key, value)| KeyValue {
                    key: (*key).to_string(),
                    value: (*value).to_string(),
                })
                .collect()
        };

        let kept = local_env_overrides(
            &package,
            &pairs(&[("APP_ID", "mine"), ("APP_TOKEN", "")]),
        )
        .expect("declared keys");
        assert_eq!(kept.len(), 1, "等于默认值的键不落盘");
        assert_eq!(kept["APP_ID"], "mine");

        assert!(local_env_overrides(&package, &pairs(&[("NODE_OPTIONS", "x")])).is_err());
        assert!(
            local_env_overrides(&package, &pairs(&[("APP_ID", "a"), ("APP_ID", "b")])).is_err()
        );

        let _ = std::fs::remove_dir_all(dir);
    }
}
