//! MCP 的线上形状：JSON-RPC 2.0、`initialize`、`tools/list`、`tools/call`、
//! `prompts/list`、`prompts/get`。
//!
//! ## 只做 Tools + Prompts
//!
//! 本版接 MCP 的 **tools** 和 **prompts**。Resources / Sampling / Roots 仍然不做
//! ——Resources 是「用户挑资源给模型」，Sampling 是「服务器反过来问模型」，各自
//! 要有自己的界面和闸门；Prompts 则是用户主动挑一段文本填进输入框，和附件同类，
//! 所以先做。服务器在 `initialize` 里声明了别的能力也不影响：我们不声明会用，
//! 也不去调。
//!
//! ## 工具名为什么要改写
//!
//! MCP 服务器自己起的名字只在它那一台机器里有意义，而且**格式不受我们控制**——
//! 可能是 `read-file`，也可能是 `mcp.server/read`。模型那边的工具名要和本地工具
//! (`kivai_*`) 放在同一张表里，所以统一改写成：
//!
//! ```text
//! mcp__<服务器名>__<工具名>
//! ```
//!
//! 只保留 ASCII 字母、数字、`_`、`-`，其余字符一律变 `_`，整名不超过 64 个字符。
//! 改写是**单向**的：`McpTool` 自己记着原始名字，调用时不从线上名字反推。
//! 因此重名时加 `_2`、`_3` 后缀是安全的——路由不靠解析。
//!
//! ## 输出上限
//!
//! 一个 MCP 工具完全可以一次吐回几百 KB（它没理由替我们省上下文）。和本地工具
//! 同一条规矩：**截断时必须明说还有多少没给**，否则模型会以为自己看到了全部。

use serde_json::{Value, json};
use std::collections::HashSet;

/// 一次工具调用的产出最多留多少字节。
pub const OUTPUT_BYTES: usize = 64 * 1024;

/// 一页 `tools/list` 最多收多少个工具。防的是服务器返回一个巨大的列表把上下文打满。
pub const MAX_TOOLS: usize = 200;

/// 一个服务器声明的提示词列表最多收多少条。
pub const MAX_PROMPTS: usize = 200;

/// 一条提示词最多收多少个参数。
pub const MAX_PROMPT_ARGUMENTS: usize = 32;

/// 分页最多翻多少页。正常服务器一页就完了；一页一页无穷无尽的，是在把我们的
/// 上下文当垃圾桶。
pub const MAX_PAGES: usize = 20;

/// 取回来的一段提示词最多留多少字节。提示词会填进输入框，上限比工具产出略宽，
/// 但仍然是上限。
pub const MAX_PROMPT_BYTES: usize = 64 * 1024;

/// 一个服务器声明的工具。
#[derive(Clone, Debug)]
pub struct ToolDef {
    /// 服务器那边认识的名字（**调用时原样发回去**）
    pub name: String,
    pub description: String,
    pub schema: Value,
}

/// `initialize` 返回里我们关心的能力。**键存在**就算支持（值通常是 `{}`）。
#[derive(Clone, Debug, Default)]
pub struct ServerCapabilities {
    pub prompts: bool,
}

/// 一个服务器声明的提示词。
#[derive(Clone, Debug)]
pub struct PromptDef {
    /// 服务器那边认识的名字（`prompts/get` 原样发回去）。
    pub name: String,
    pub title: Option<String>,
    pub description: String,
    pub arguments: Vec<PromptArgument>,
}

/// 提示词声明的一个参数。
#[derive(Clone, Debug)]
pub struct PromptArgument {
    pub name: String,
    pub description: String,
    pub required: bool,
}

/// `prompts/get` 返回的一条消息。角色只会是 `user` / `assistant`。
#[derive(Clone, Debug)]
pub struct PromptMessage {
    pub role: String,
    pub text: String,
}

pub fn initialize_params() -> Value {
    json!({
        "protocolVersion": "2024-11-05",
        "capabilities": {},
        "clientInfo": {
            "name": "kivai",
            "version": env!("CARGO_PKG_VERSION"),
        }
    })
}

/// 一条请求。`id` 由 transport 分配（同一个连接里单调递增）。
pub fn request(id: u64, method: &str, params: Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params })
}

/// 一条通知（没有 id，服务器不回）。
pub fn notification(method: &str, params: Value) -> Value {
    json!({ "jsonrpc": "2.0", "method": method, "params": params })
}

/// 从一条响应里认出「这是不是给 `id` 的答复」，并拆成结果或错误。
///
/// `None` = 不是答复（通知、或者别的 id）。
pub fn take_response(v: &Value, id: u64) -> Option<std::result::Result<Value, String>> {
    if v.get("id").and_then(Value::as_u64) != Some(id) {
        return None;
    }
    if let Some(err) = v.get("error") {
        let code = err.get("code").and_then(Value::as_i64).unwrap_or(0);
        let message = err
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("服务器没有说明原因");
        return Some(Err(format!("MCP 错误 {code}：{message}")));
    }
    Some(Ok(v.get("result").cloned().unwrap_or(Value::Null)))
}

/// 解析一页 `tools/list`。返回这一页的工具和下一页的 cursor。
pub fn parse_tool_list(result: &Value) -> std::result::Result<(Vec<ToolDef>, Option<String>), String> {
    let arr = result
        .get("tools")
        .and_then(Value::as_array)
        .ok_or_else(|| "服务器的 tools/list 返回里没有 tools 数组。".to_string())?;

    let mut out = Vec::new();
    for t in arr {
        let name = t.get("name").and_then(Value::as_str).unwrap_or("").trim();
        if name.is_empty() {
            continue;
        }
        let description = t
            .get("description")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
        let schema = t
            .get("inputSchema")
            .filter(|s| s.get("type").and_then(Value::as_str) == Some("object"))
            .cloned()
            .unwrap_or_else(|| json!({ "type": "object", "properties": {} }));
        out.push(ToolDef {
            name: name.to_string(),
            description,
            schema,
        });
        if out.len() >= MAX_TOOLS {
            break;
        }
    }

    let cursor = result
        .get("nextCursor")
        .and_then(Value::as_str)
        .filter(|c| !c.is_empty())
        .map(str::to_string);
    Ok((out, cursor))
}

/// 从 `initialize` 的结果里读能力声明。没有 `capabilities` 就当什么都没声明。
pub fn parse_capabilities(init: &Value) -> ServerCapabilities {
    let caps = init.get("capabilities").and_then(Value::as_object);
    ServerCapabilities {
        prompts: caps.is_some_and(|c| c.contains_key("prompts")),
    }
}

/// 解析一页 `prompts/list`。返回这一页的提示词和下一页的 cursor。
pub fn parse_prompt_list(
    result: &Value,
) -> std::result::Result<(Vec<PromptDef>, Option<String>), String> {
    let arr = result
        .get("prompts")
        .and_then(Value::as_array)
        .ok_or_else(|| "服务器的 prompts/list 返回里没有 prompts 数组。".to_string())?;

    let mut out = Vec::new();
    for p in arr {
        let name = p.get("name").and_then(Value::as_str).unwrap_or("").trim();
        if name.is_empty() {
            continue;
        }

        let mut arguments = Vec::new();
        let mut seen = HashSet::new();
        if let Some(list) = p.get("arguments").and_then(Value::as_array) {
            for a in list {
                let arg_name = a.get("name").and_then(Value::as_str).unwrap_or("").trim();
                // 空名和重名都跳过：重名时保留第一个，界面才画得出唯一一行。
                if arg_name.is_empty() || !seen.insert(arg_name.to_string()) {
                    continue;
                }
                arguments.push(PromptArgument {
                    name: arg_name.to_string(),
                    description: a
                        .get("description")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .trim()
                        .to_string(),
                    required: a
                        .get("required")
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                });
                if arguments.len() >= MAX_PROMPT_ARGUMENTS {
                    break;
                }
            }
        }

        out.push(PromptDef {
            name: name.to_string(),
            title: p
                .get("title")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string),
            description: p
                .get("description")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_string(),
            arguments,
        });
        if out.len() >= MAX_PROMPTS {
            break;
        }
    }

    let cursor = result
        .get("nextCursor")
        .and_then(Value::as_str)
        .filter(|c| !c.is_empty())
        .map(str::to_string);
    Ok((out, cursor))
}

/// 解析 `prompts/get` 的 `messages`。
///
/// 只收文本：图片、音频、二进制资源一律报错，不静默丢——用户会以为提示词里
/// 本来就没有那部分，而服务器其实给了。内容块在 2024-11-05 里是单个对象，
/// 后来的修订允许数组，两种都收。
pub fn parse_prompt_get(
    result: &Value,
) -> std::result::Result<Vec<PromptMessage>, String> {
    let messages = result
        .get("messages")
        .and_then(Value::as_array)
        .ok_or_else(|| "服务器的 prompts/get 返回里没有 messages 数组。".to_string())?;
    if messages.is_empty() {
        return Err("服务器返回的提示词是空的。".to_string());
    }

    let mut out = Vec::new();
    for m in messages {
        let role = m.get("role").and_then(Value::as_str).unwrap_or("");
        if role != "user" && role != "assistant" {
            return Err(format!("服务器返回了不认识的提示词角色「{role}」。"));
        }

        let mut parts = Vec::new();
        if let Some(content) = m.get("content") {
            match content {
                Value::Array(items) => {
                    for item in items {
                        parts.push(content_text(item)?);
                    }
                }
                Value::Object(_) => parts.push(content_text(content)?),
                _ => return Err("服务器返回的提示词内容形状不对。".to_string()),
            }
        }
        out.push(PromptMessage {
            role: role.to_string(),
            text: parts.join("\n\n"),
        });
    }

    if out.iter().all(|m| m.text.trim().is_empty()) {
        return Err("服务器返回的提示词是空的。".to_string());
    }
    Ok(out)
}

fn content_text(item: &Value) -> std::result::Result<String, String> {
    match item.get("type").and_then(Value::as_str).unwrap_or("") {
        "text" => Ok(item
            .get("text")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string()),
        "resource" => {
            let res = item.get("resource").unwrap_or(&Value::Null);
            if let Some(text) = res.get("text").and_then(Value::as_str) {
                Ok(text.to_string())
            } else {
                let uri = res.get("uri").and_then(Value::as_str).unwrap_or("没有地址");
                Err(format!(
                    "提示词里带了二进制资源「{uri}」，这一版只能插入文本。"
                ))
            }
        }
        "image" => Err("提示词里带了图片，这一版只能插入文本。".to_string()),
        "audio" => Err("提示词里带了音频，这一版只能插入文本。".to_string()),
        other => Err(format!(
            "提示词里带了这一版不支持的内容（{}），这一版只能插入文本。",
            if other.is_empty() { "没有类型" } else { other }
        )),
    }
}

/// 多条消息拼成一段可编辑文本。
///
/// 只有一条时原样返回；多于一条才加「用户：/助手：」前缀——输入框发出去永远
/// 是一条 user 消息，角色只能靠文字保留，不能凭空变成两条历史消息。
pub fn prompt_text(messages: &[PromptMessage]) -> String {
    let text = if messages.len() == 1 {
        messages[0].text.clone()
    } else {
        messages
            .iter()
            .map(|m| {
                let role = if m.role == "assistant" { "助手" } else { "用户" };
                format!("{role}：{}", m.text)
            })
            .collect::<Vec<_>>()
            .join("\n\n")
    };
    cap_prompt_with_note(&text, MAX_PROMPT_BYTES)
}

/// `tools/call` 的结果 → 给模型看的一段文本。
///
/// `isError` 为真时返回 `Err`（策略层会把它记成「执行了但失败」，而不是「没执行」——
/// 服务器确实跑过那个工具，只是它自己说没成）。
pub fn call_result_text(result: &Value) -> std::result::Result<String, String> {
    let mut parts: Vec<String> = Vec::new();

    if let Some(items) = result.get("content").and_then(Value::as_array) {
        for item in items {
            match item.get("type").and_then(Value::as_str).unwrap_or("") {
                "text" => {
                    if let Some(s) = item.get("text").and_then(Value::as_str) {
                        parts.push(s.to_string());
                    }
                }
                // 图片/音频**不往模型那边塞 base64**：那会把上下文瞬间打满，而且
                // 现在的对话框也显示不了它们。明说「有、但没显示」比假装没有好。
                "image" | "audio" => {
                    let mime = item.get("mimeType").and_then(Value::as_str).unwrap_or("未知类型");
                    let bytes = item
                        .get("data")
                        .and_then(Value::as_str)
                        .map(|d| d.len() * 3 / 4)
                        .unwrap_or(0);
                    parts.push(format!("[{}：{}，约 {} 字节，没有显示]", if item.get("type").and_then(Value::as_str) == Some("audio") { "音频" } else { "图片" }, mime, bytes));
                }
                "resource" => {
                    let res = item.get("resource").unwrap_or(&Value::Null);
                    if let Some(text) = res.get("text").and_then(Value::as_str) {
                        parts.push(text.to_string());
                    } else {
                        let uri = res.get("uri").and_then(Value::as_str).unwrap_or("没有地址");
                        let mime = res.get("mimeType").and_then(Value::as_str).unwrap_or("");
                        parts.push(format!("[资源：{uri}{}]", if mime.is_empty() { String::new() } else { format!("（{mime}）") }));
                    }
                }
                "resource_link" => {
                    let name = item.get("name").and_then(Value::as_str).unwrap_or("资源");
                    let uri = item.get("uri").and_then(Value::as_str).unwrap_or("");
                    parts.push(format!("[资源链接：{name} {uri}]"));
                }
                _ => {
                    // 认不出的类型原样带上（截短），总比默默丢掉强。
                    let s = serde_json::to_string(item).unwrap_or_default();
                    parts.push(format!("[未识别的内容：{}]", cap(&s, 500)));
                }
            }
        }
    }

    if parts.is_empty()
        && let Some(structured) = result.get("structuredContent")
    {
        parts.push(serde_json::to_string_pretty(structured).unwrap_or_default());
    }

    let text = parts.join("\n\n");
    let is_error = result.get("isError").and_then(Value::as_bool).unwrap_or(false);

    if is_error {
        return Err(if text.trim().is_empty() {
            "MCP 工具说它失败了，但没有给出原因。".to_string()
        } else {
            text
        });
    }

    if text.trim().is_empty() {
        return Ok("（MCP 工具执行完了，没有返回任何内容。）".to_string());
    }
    Ok(cap_with_note(&text, OUTPUT_BYTES))
}

fn cap(s: &str, bytes: usize) -> String {
    if s.len() <= bytes {
        return s.to_string();
    }
    let mut end = bytes;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &s[..end])
}

/// 按字节截断，并**明说**截掉了多少。
fn cap_with_note(s: &str, bytes: usize) -> String {
    if s.len() <= bytes {
        return s.to_string();
    }
    let mut end = bytes;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    let rest = s.len() - end;
    format!("{}\n\n（输出太长，后面还有 {rest} 字节没给——你没看到全部。）", &s[..end])
}

/// 提示词的截断说明和工具产出分开写：用户看到的是「没有插入」，不是「没给模型」。
fn cap_prompt_with_note(s: &str, bytes: usize) -> String {
    if s.len() <= bytes {
        return s.to_string();
    }
    let mut end = bytes;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    let rest = s.len() - end;
    format!("{}\n\n（提示词太长，后面还有 {rest} 字节没有插入。）", &s[..end])
}

/// 改写后的工具名。`used` 是已经占用的名字（本地工具 + 之前分配过的）。
pub fn wire_name(server: &str, tool: &str, used: &HashSet<String>) -> String {
    let base = format!("mcp__{}__{}", sanitize(server), sanitize(tool));
    let mut base = base;
    if base.len() > 64 {
        base.truncate(64);
    }
    if !used.contains(&base) {
        return base;
    }
    // 重名：加 `_2`、`_3`…… 后缀。base 一定是 ASCII（sanitize 保证了），
    // 所以按字节截断不会切坏字符。
    for n in 2.. {
        let suffix = format!("_{n}");
        let keep = 64usize.saturating_sub(suffix.len());
        let cut = keep.min(base.len());
        let candidate = format!("{}{suffix}", &base[..cut]);
        if !used.contains(&candidate) {
            return candidate;
        }
    }
    unreachable!()
}

pub(crate) fn sanitize(s: &str) -> String {
    let mut out = String::new();
    for ch in s.chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' {
            out.push(ch);
        } else {
            out.push('_');
        }
    }
    if out.is_empty() {
        out.push('_');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wire_names_are_prefixed_sanitized_and_safe() {
        let used = HashSet::new();
        assert_eq!(wire_name("files", "read", &used), "mcp__files__read");
        // 中文服务器/工具名的具体形状不重要，重要的是：只有 ASCII、带前缀
        let n = wire_name("我的 服务器", "读/文件", &used);
        assert!(n.starts_with("mcp__"));
        assert!(n.chars().all(|c| c.is_ascii()));
    }

    #[test]
    fn collisions_get_a_suffix_and_stay_within_64() {
        let mut used = HashSet::new();
        let a = wire_name("s", "t", &used);
        used.insert(a.clone());
        let b = wire_name("s", "t", &used);
        assert_ne!(a, b);
        assert!(b.ends_with("_2"));

        let long = "x".repeat(200);
        let n = wire_name(&long, &long, &used);
        assert!(n.len() <= 64, "{}", n.len());
    }

    #[test]
    fn tool_list_parses_and_caps_a_missing_schema() {
        let v = json!({
            "tools": [
                { "name": "echo", "description": "回显" },
                { "name": "", "description": "没有名字" },
            ]
        });
        let (tools, cursor) = parse_tool_list(&v).unwrap();
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0].schema["type"], "object");
        assert!(cursor.is_none());
    }

    #[test]
    fn call_result_joins_text_and_reports_is_error() {
        let ok = json!({ "content": [ { "type": "text", "text": "一" }, { "type": "text", "text": "二" } ] });
        assert_eq!(call_result_text(&ok).unwrap(), "一\n\n二");

        let bad = json!({ "isError": true, "content": [ { "type": "text", "text": "磁盘满了" } ] });
        assert!(call_result_text(&bad).unwrap_err().contains("磁盘满了"));
    }

    #[test]
    fn long_output_says_how_much_was_cut() {
        let s = "字".repeat(OUTPUT_BYTES);
        let long = json!({ "content": [ { "type": "text", "text": s } ] });
        let out = call_result_text(&long).unwrap();
        assert!(out.contains("没给"), "{out}");
        assert!(out.len() < OUTPUT_BYTES + 200);
    }

    #[test]
    fn responses_are_routed_by_id() {
        let v = json!({ "jsonrpc": "2.0", "id": 3, "result": { "ok": true } });
        assert!(take_response(&v, 2).is_none());
        assert!(take_response(&v, 3).unwrap().is_ok());

        let e = json!({ "jsonrpc": "2.0", "id": 4, "error": { "code": -32601, "message": "没有这个方法" } });
        let err = take_response(&e, 4).unwrap().unwrap_err();
        assert!(err.contains("没有这个方法"));
    }

    #[test]
    fn capabilities_are_read_by_presence() {
        assert!(parse_capabilities(&json!({ "capabilities": { "prompts": {} } })).prompts);
        assert!(parse_capabilities(&json!({ "capabilities": { "prompts": { "listChanged": true } } })).prompts);
        assert!(!parse_capabilities(&json!({ "capabilities": { "tools": {} } })).prompts);
        assert!(!parse_capabilities(&json!({})).prompts);
    }

    #[test]
    fn prompt_list_parses_titles_arguments_and_cursor() {
        let v = json!({
            "prompts": [
                {
                    "name": "review",
                    "title": "代码审查",
                    "description": "审查一段代码",
                    "arguments": [
                        { "name": "code", "description": "要审查的代码", "required": true },
                        { "name": "language", "required": false },
                    ],
                },
                { "name": "plain" },
            ],
            "nextCursor": "p2",
        });
        let (prompts, cursor) = parse_prompt_list(&v).unwrap();
        assert_eq!(prompts.len(), 2);
        assert_eq!(prompts[0].title.as_deref(), Some("代码审查"));
        assert_eq!(prompts[0].arguments.len(), 2);
        assert!(prompts[0].arguments[0].required);
        assert!(!prompts[0].arguments[1].required);
        assert_eq!(prompts[0].arguments[1].description, "");
        assert!(prompts[1].title.is_none());
        assert_eq!(cursor.as_deref(), Some("p2"));
    }

    #[test]
    fn prompt_list_skips_empty_names_and_dedupes_arguments() {
        let v = json!({
            "prompts": [
                { "name": "", "description": "没有名字" },
                {
                    "name": "p",
                    "arguments": [
                        { "name": "a", "description": "第一个" },
                        { "name": "a", "description": "第二个" },
                        { "name": "", "description": "空名" },
                    ],
                },
            ],
        });
        let (prompts, cursor) = parse_prompt_list(&v).unwrap();
        assert_eq!(prompts.len(), 1);
        assert_eq!(prompts[0].arguments.len(), 1);
        assert_eq!(prompts[0].arguments[0].description, "第一个");
        assert!(cursor.is_none());
    }

    #[test]
    fn prompt_list_requires_the_array() {
        let err = parse_prompt_list(&json!({})).unwrap_err();
        assert!(err.contains("prompts/list"), "{err}");
    }

    #[test]
    fn prompt_get_flattens_text_and_embedded_resource() {
        let v = json!({
            "messages": [
                { "role": "user", "content": { "type": "text", "text": "一" } },
                {
                    "role": "assistant",
                    "content": [
                        { "type": "text", "text": "二" },
                        { "type": "resource", "resource": { "uri": "f.txt", "text": "三" } },
                    ],
                },
            ],
        });
        let messages = parse_prompt_get(&v).unwrap();
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0].text, "一");
        assert_eq!(messages[1].text, "二\n\n三");
        assert_eq!(prompt_text(&messages), "用户：一\n\n助手：二\n\n三");
    }

    #[test]
    fn prompt_get_rejects_non_text_content() {
        for content in [
            json!({ "type": "image", "mimeType": "image/png", "data": "AAAA" }),
            json!({ "type": "audio", "mimeType": "audio/wav", "data": "AAAA" }),
            json!({ "type": "resource", "resource": { "uri": "f.bin", "blob": "AAAA" } }),
            json!({ "type": "resource_link", "uri": "f.txt" }),
        ] {
            let v = json!({ "messages": [{ "role": "user", "content": content }] });
            let err = parse_prompt_get(&v).unwrap_err();
            assert!(err.contains("文本"), "{err}");
        }
    }

    #[test]
    fn prompt_get_rejects_empty_or_bad_shape() {
        assert!(parse_prompt_get(&json!({})).is_err());
        assert!(parse_prompt_get(&json!({ "messages": [] })).is_err());
        let empty = json!({ "messages": [{ "role": "user", "content": { "type": "text", "text": "  " } }] });
        assert!(parse_prompt_get(&empty).is_err());
        let bad_role = json!({ "messages": [{ "role": "system", "content": { "type": "text", "text": "x" } }] });
        assert!(parse_prompt_get(&bad_role).unwrap_err().contains("角色"));
    }

    #[test]
    fn prompt_text_truncates_and_says_how_much_is_missing() {
        let messages = vec![PromptMessage {
            role: "user".to_string(),
            text: "字".repeat(MAX_PROMPT_BYTES),
        }];
        let out = prompt_text(&messages);
        assert!(out.contains("没有插入"), "{out}");
        assert!(out.len() < MAX_PROMPT_BYTES + 200);
    }
}
