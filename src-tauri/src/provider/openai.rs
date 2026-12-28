//! OpenAI 兼容接口。
//!
//! - `GET  /v1/models` —— 列模型
//! - `POST /v1/chat/completions` —— 对话，`stream: true`，返回 SSE
//!
//! 云端模型（DeepSeek、DashScope 兼容模式、智谱等）几乎都提供这套接口，
//! Ollama 也提供；所以这里是「通用」那条路。

use crate::domain::{
    ChatMessage, ChatThinking, ContentEvent, FinishReason, GenStats, ModelInfo, Protocol,
    ThinkingBlock, ThinkingLevel, classify_model,
};
use crate::error::{fail, KivaiError, Result};
use crate::provider::{
    BlockEmitter, ChatOutcome, ChatRequest, ToolCallAccumulator, api_error,
    classify_stream_failure, compat, http_err, http_failure, json_response, retry_after_ms,
    send_with_retry, tools_json, v1_path,
};
use eventsource_stream::Eventsource;
use futures_util::StreamExt;
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashSet};
use tokio_util::sync::CancellationToken;

/// 历史/回放里没保存原推理时，回传 DeepSeek 用的占位串。
///
/// **不能省成空串**：部分 V4+ 实测会拒绝空 `reasoning_content`；也不能编一段
/// 像推理的内容。这个值只用于通过「键必须在」的校验，旧推理本来就该被忽略。
const MISSING_REASONING: &str = "[reasoning content unavailable]";

/// 历史/回放里的工具调用没有对应结果时补的占位。
///
/// 只为了让 wire 形状合法（OpenAI 要求每个 `tool_call_id` 都有回应）。它对应的是
/// **本来就在历史里**的那次调用，不新增回放轮次、不改变预算。
const MISSING_TOOL_RESULT: &str = "[tool result unavailable]";

/// 翻译 wire 消息时的开关。默认是「补全配对 + 按服务商回传推理」。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct WireOptions {
    /// 服务商要求历史 assistant 轮回传 `reasoning_content`（DeepSeek 系）。
    echo_reasoning: bool,
    /// 服务商不接受我们回传的推理字段：这次完全不写。
    drop_reasoning: bool,
    /// 补全工具调用与结果的配对（默认开，正常历史输出逐字节不变）。
    repair_tool_pairing: bool,
}

impl WireOptions {
    /// 正常路径：按服务商决定是否回传推理，配对补全默认开。
    fn new(echo_reasoning: bool) -> Self {
        Self {
            echo_reasoning,
            drop_reasoning: false,
            repair_tool_pairing: true,
        }
    }
}

/// 把消息翻译成 OpenAI 要的形状。
///
/// **为什么要翻译而不是直接 serde `ChatMessage`**：`ChatMessage` 里存的是协议中立
/// 形状（`tool_calls: [{id, name, arguments}]`），而这里要的是
/// `[{"id","type":"function","function":{"name","arguments"}}]`——多一层 `type`/`function`
/// 包装。硬塞中立形状会得到一个 400，而且报错完全看不出是哪里不对。
///
/// **不带工具的消息，翻译前后必须逐字节一样**：`messages` 是每条请求都走的路，
/// 多点一个键就等于所有现存请求的形状都变了。所以这里手工拼 `role` + `content`
/// 两个键，而不是先 `to_value(ChatMessage)` 再改——后者会把 `tool_calls: null`
/// 之类的东西带进来。
///
/// `echo_reasoning` 只对 DeepSeek 系为真：它要求思考模式下**每一条 assistant
/// 消息**都回传 `reasoning_content`，缺了直接 400。历史/回放里没存推理的旧轮次、
/// 以及工具轮里常见的空推理，统一补非空占位（见 [`MISSING_REASONING`]）。
fn wire_one(m: &ChatMessage, opts: WireOptions) -> Value {
    // 只有 user 消息带图：OpenAI 的 `tool` 角色只收文本，assistant 的
    // content 也按字符串回放。没有图片时**保持原来的字符串形状**，
    // 现有请求一个字节都不变。
    let content = if m.role == "user" && !m.images.is_empty() {
        let mut parts = vec![json!({ "type": "text", "text": m.content })];
        parts.extend(m.images.iter().map(|img| {
            json!({
                "type": "image_url",
                "image_url": {
                    "url": format!("data:{};base64,{}", img.mime, img.data),
                },
            })
        }));
        Value::Array(parts)
    } else {
        Value::String(m.content.clone())
    };
    let mut v = json!({ "role": m.role, "content": content });
    if let Some(calls) = &m.tool_calls {
        v["tool_calls"] = Value::Array(
            calls
                .iter()
                .map(|c| {
                    json!({
                        "id": c.id,
                        "type": "function",
                        "function": { "name": c.name, "arguments": c.arguments },
                    })
                })
                .collect(),
        );
    }
    if let Some(id) = &m.tool_call_id {
        v["tool_call_id"] = json!(id);
    }
    // 思考模式的回传：DeepSeek 要求 assistant 的推理原样带回。
    //
    // **DeepSeek V4 校验的是请求里的每一条 assistant 消息**，不只是带
    // `tool_calls` 的那几条（只补工具轮仍然 400）。旧历史和回放里当时没存
    // 推理的，补非空占位。
    //
    // 空串也一并换成占位：部分版本会拒绝空串，而工具轮恰恰经常返回 `""`。
    // 占位明确告诉模型「这段推理没保存」，不伪造内容，也不比空串更容易被拒。
    //
    // `drop_reasoning` 是降级重试：服务商明确说不认这个字段时，这次一个都不写。
    if m.role == "assistant" && !opts.drop_reasoning {
        // canonical 只存块；OpenAI 兼容这边把块的文本拼起来回传。
        // `None` 和 `Some(空块)` 的区分仍然保留（DeepSeek 的三态校验）。
        let reasoning = m
            .thinking
            .as_ref()
            .map(|blocks| blocks.iter().map(|b| b.text.as_str()).collect::<String>());
        match reasoning {
            Some(reasoning) if !reasoning.is_empty() => {
                v["reasoning_content"] = json!(reasoning);
            }
            _ if opts.echo_reasoning => {
                v["reasoning_content"] = json!(MISSING_REASONING);
            }
            // 非 DeepSeek（`echo_reasoning=false`）：显式存下的空串原样
            // 带回，`None` 才表示不是思考模式、这个键不该出现。
            Some(_) => v["reasoning_content"] = json!(""),
            None => {}
        }
    }
    v
}

/// 把消息翻译成 OpenAI 要的形状（旧入口，不补配对）。
///
/// 只给测试逐字节对照用；正式请求走 [`wire_messages_with`]。
#[cfg(test)]
fn wire_messages(messages: &[ChatMessage], echo_reasoning: bool) -> Vec<Value> {
    let opts = WireOptions {
        echo_reasoning,
        drop_reasoning: false,
        repair_tool_pairing: false,
    };
    messages.iter().map(|m| wire_one(m, opts)).collect()
}

/// 正式路径：先补全协议要求的配对，再翻译。
///
/// **补全优先**：工具调用和工具结果必须成对，否则 OpenAI 兼容接口直接 400。
/// 历史配对本来就完整时，输出和 [`wire_messages`] 逐字节一样——普通会话
/// 不受影响。补出来的只有协议要求的占位，不改变 Kivai 选择哪些轮回放。
fn wire_messages_with(messages: &[ChatMessage], opts: WireOptions) -> Vec<Value> {
    if !opts.repair_tool_pairing {
        return messages.iter().map(|m| wire_one(m, opts)).collect();
    }

    let mut out = Vec::with_capacity(messages.len());
    // 到目前为止被 assistant 声明过的 tool_call id。孤儿 tool 消息降级成
    // user 文本，而不是发一个找不到「谁问的」的 `role=tool`。
    let mut declared: HashSet<&str> = HashSet::new();
    let mut i = 0usize;
    while i < messages.len() {
        let m = &messages[i];
        if m.role == "assistant" {
            if let Some(calls) = &m.tool_calls {
                declared.extend(calls.iter().map(|c| c.id.as_str()));
            }
            out.push(wire_one(m, opts));

            // 这一条 assistant 后面紧跟的那段 tool 消息里，哪些 id 已经有回应。
            let mut answered: HashSet<&str> = HashSet::new();
            let mut j = i + 1;
            while j < messages.len() && messages[j].role == "tool" {
                if let Some(id) = messages[j].tool_call_id.as_deref() {
                    answered.insert(id);
                }
                j += 1;
            }
            if let Some(calls) = &m.tool_calls {
                for call in calls {
                    if !answered.contains(call.id.as_str()) {
                        out.push(json!({
                            "role": "tool",
                            "tool_call_id": call.id,
                            "content": MISSING_TOOL_RESULT,
                        }));
                    }
                }
            }
            i += 1;
            continue;
        }

        if m.role == "tool" {
            let declared_before = m
                .tool_call_id
                .as_deref()
                .is_some_and(|id| declared.contains(id));
            if declared_before {
                out.push(wire_one(m, opts));
            } else {
                let text = if m.content.is_empty() {
                    MISSING_TOOL_RESULT
                } else {
                    &m.content
                };
                out.push(json!({
                    "role": "user",
                    "content": format!("[历史工具结果] {text}"),
                }));
            }
            i += 1;
            continue;
        }

        out.push(wire_one(m, opts));
        i += 1;
    }
    out
}

/// 只读扫描：当前历史里有没有需要补全的工具配对。
///
/// 和 [`wire_messages_with`] 的修复条件同构；返回 `false` 时补全不会改变
/// 任何字节，也就没有理由为 `ToolPairing` 形状错误重发。
fn pairing_needs_repair(messages: &[ChatMessage]) -> bool {
    let mut declared: HashSet<&str> = HashSet::new();
    for (i, m) in messages.iter().enumerate() {
        if m.role == "assistant" {
            if let Some(calls) = &m.tool_calls {
                declared.extend(calls.iter().map(|c| c.id.as_str()));
                let mut answered: HashSet<&str> = HashSet::new();
                let mut j = i + 1;
                while j < messages.len() && messages[j].role == "tool" {
                    if let Some(id) = messages[j].tool_call_id.as_deref() {
                        answered.insert(id);
                    }
                    j += 1;
                }
                if calls.iter().any(|c| !answered.contains(c.id.as_str())) {
                    return true;
                }
            }
        } else if m.role == "tool" {
            let ok = m
                .tool_call_id
                .as_deref()
                .is_some_and(|id| declared.contains(id));
            if !ok {
                return true;
            }
        }
    }
    false
}

/// 给定形状提示，算出这次重试要不要换一套 wire 开关。
///
/// 返回 `None` = 没有降级手段（或降级体不会变化），保持原错误。
fn fallback_wire(
    hint: crate::provider::shape::ShapeHint,
    default: WireOptions,
    messages: &[ChatMessage],
) -> Option<WireOptions> {
    use crate::provider::shape::ShapeHint;
    match hint {
        ShapeHint::ReasoningEcho if !default.echo_reasoning => Some(WireOptions {
            echo_reasoning: true,
            ..default
        }),
        ShapeHint::ReasoningUnwanted => {
            let has_thinking = messages
                .iter()
                .any(|m| m.role == "assistant" && m.thinking.is_some());
            if has_thinking || default.echo_reasoning {
                Some(WireOptions {
                    drop_reasoning: true,
                    ..default
                })
            } else {
                None
            }
        }
        // 「工具结果找不到对应调用」这类话在 Responses 里也算回放形状问题，
        // 但对 Chat Completions 来说能做的修复同样是补全配对。
        ShapeHint::ToolPairing | ShapeHint::ResponsesReplay => {
            if pairing_needs_repair(messages) {
                Some(WireOptions {
                    repair_tool_pairing: true,
                    ..default
                })
            } else {
                None
            }
        }
        // OpenAI 兼容流式没有统一的思考开关，没有可降的字段。
        ShapeHint::Thinking => None,
        ShapeHint::ReasoningEcho => None,
        // Responses 专有的参数名不归 Chat Completions 适配器处理。
        ShapeHint::ResponsesParam => None,
        // `input` 项形状同理，只有 Responses 适配器有降级手段。
        ShapeHint::ResponsesInput => None,
    }
}

/// OpenAI 兼容接口的 `finish_reason` → canonical。
///
/// 映射放在适配器里，canonical 层不认识任何厂商字符串。
pub(crate) fn finish_reason(s: &str) -> FinishReason {
    match s {
        "stop" => FinishReason::Stop,
        "length" => FinishReason::Length,
        "tool_calls" | "function_call" => FinishReason::ToolCall,
        "content_filter" => FinishReason::ContentFilter,
        "" => FinishReason::Unknown,
        _ => FinishReason::Other,
    }
}

/// 一次性补全（`stream: false`），带回停止原因。后台的记忆整理和联网的分类/提炼
/// 走这条（只要正文时走 `provider::complete_with`）。
///
/// 「关思考」各家字段不一样，而且**不能一律塞**：多数兼容实现会把不认识的键
/// 直接 400 掉。所以字段只写在 [`provider::compat`] 认识的域名上，其余原样不动——
/// 宁可多花几秒让它想，也不要因为一个可选字段把整次调用弄失败。
pub async fn complete_checked(
    client: &reqwest::Client,
    base_url: &str,
    api_key: Option<&str>,
    model: &str,
    messages: &[ChatMessage],
    opts: crate::provider::CompleteOptions,
) -> Result<crate::provider::CompleteOutcome> {
    let url = v1_path(base_url, "chat/completions");
    let compat = compat::resolve(Protocol::OpenAi, base_url);

    let mut body = json!({
        "model": model,
        // 后台整理也可能把整段对话（含 assistant 轮）发给 DeepSeek；同一条
        // 校验规则照样生效，所以这里也得按服务商回传推理。
        "messages": wire_messages_with(messages, WireOptions::new(compat.reasoning_echo)),
        "stream": false,
    });
    // `opts.context_window` **故意不发**：OpenAI 兼容协议没有这个字段，窗口由服务端
    // 和模型决定。它只参与 Kivai 自己的预算数学（历史裁剪 / 工具结果压缩）。
    if let Some(n) = opts.max_tokens {
        body["max_tokens"] = json!(n);
    }
    if opts.think_off
        && let Some(mode) = compat.thinking_off
    {
        let (key, value) = mode.body_field();
        body[key] = value;
    }
    let resp = auth(client.post(&url), api_key)
        .json(&body)
        .send()
        .await
        .map_err(|e| http_err(e, "后台整理记忆", &url))?;
    let v = json_response(resp, &url, "后台整理记忆").await?;

    if let Some(err) = api_error(&v) {
        return fail(format!("模型报错：{err}"));
    }
    let finish = v["choices"][0]["finish_reason"]
        .as_str()
        .map(finish_reason)
        .unwrap_or_default();
    Ok(crate::provider::CompleteOutcome {
        text: v["choices"][0]["message"]["content"]
            .as_str()
            .unwrap_or_default()
            .to_string(),
        finish,
    })
}

/// 请求失败时把诊断写到 AppData，方便事后核对。
///
/// - `last-chat-failure.txt`：响应体 + 第一次 400 的响应体 + 每条消息的**形状**
///   （角色、字数、有没有推理、工具调用 id），不含正文；
/// - `last-chat-request.json`：**完整的请求体**，可以直接拿去重放，专门用来查
///   那些看形状查不出来的问题（比如某条消息的具体内容触发了服务端校验）。
///
/// 只写 DeepSeek：这条路的 400 已经排查过几轮。两个文件每次覆盖，不累积。
#[allow(clippy::too_many_arguments)]
fn dump_deepseek_failure(
    url: &str,
    model: &str,
    messages: &[ChatMessage],
    status: u16,
    body: &str,
    first_400: Option<&str>,
    request: &Value,
) {
    if !compat::resolve(Protocol::OpenAi, url).reasoning_echo {
        return;
    }
    let Some(appdata) = std::env::var_os("APPDATA") else {
        return;
    };
    let dir = std::path::PathBuf::from(appdata).join("com.kivai.app");
    if let Err(e) = std::fs::create_dir_all(&dir) {
        let _ = e;
        return;
    }
    let path = dir.join("last-chat-failure.txt");
    let mut out = format!("{url}\nmodel={model}\nstatus={status}\nresponse={body}\n");
    if let Some(first) = first_400 {
        out.push_str(&format!("first_400_response={first}\n"));
    }
    out.push_str("\nmessages:\n");
    for (i, m) in messages.iter().enumerate() {
        let reasoning = match &m.thinking {
            Some(blocks) => format!(
                "{} chars / {} blocks",
                blocks.iter().map(|b| b.text.chars().count()).sum::<usize>(),
                blocks.len()
            ),
            None => "MISSING".into(),
        };
        let calls = m
            .tool_calls
            .as_ref()
            .map(|c| {
                c.iter()
                    .map(|x| format!("{}={}", x.id, x.name))
                    .collect::<Vec<_>>()
                    .join(",")
            })
            .unwrap_or_default();
        out.push_str(&format!(
            "{i}: role={} content={} chars reasoning={reasoning} tool_calls=[{calls}] tool_call_id={}\n",
            m.role,
            m.content.chars().count(),
            m.tool_call_id.as_deref().unwrap_or("-"),
        ));
    }
    let _ = std::fs::write(&path, out);
    // 请求体单独一份：形状看不出问题时的最后一张底牌，可直接拿去重放。
    if let Ok(bytes) = serde_json::to_vec_pretty(request) {
        let _ = std::fs::write(dir.join("last-chat-request.json"), bytes);
    }
}

/// 拼出带认证头的请求。`api_key` 为空时不加头——有些自建服务不需要 Key，
/// 加了空的 `Authorization: Bearer ` 反而会被拒。
fn auth(req: reqwest::RequestBuilder, api_key: Option<&str>) -> reqwest::RequestBuilder {
    match api_key {
        Some(k) if !k.trim().is_empty() => req.bearer_auth(k.trim()),
        _ => req,
    }
}

pub async fn list_models(
    client: &reqwest::Client,
    base_url: &str,
    api_key: Option<&str>,
) -> Result<Vec<ModelInfo>> {
    let url = v1_path(base_url, "models");

    // 和对话走同一套重试：设置里点开接入点时才拉列表，正好撞上网关回收
    // 空闲长连接的那一下（复用死连接报 `is_request`），用户看到的就是
    // 「点了接入点却连接不上」，过一秒再点又好了。
    let resp = send_with_retry(|| auth(client.get(&url), api_key), "读取模型列表", &url).await?;
    let v = json_response(resp, &url, "读取模型列表").await?;

    let arr = v["data"]
        .as_array()
        .ok_or_else(|| KivaiError::Msg(format!("{url} 没有返回 OpenAI 的模型列表结构")))?;

    Ok(arr.iter().filter_map(model_info_from_entry).collect())
}

/// 从 `/v1/models` 的一条记录里读模型 ID 和（如果服务商额外给了）窗口信息。
///
/// OpenAI 规范里 `context_length` / `max_completion_tokens` / `max_output_tokens`
/// **都不存在**（只保证 `id`）；少数兼容服务商自己会加。这里只认这三个最
/// 常见的键，没有就留 `None`，绝不按模型名猜窗口——猜错的代价是预算按错的
/// 窗口算，比按 64K 兜底更糟。
fn model_info_from_entry(m: &Value) -> Option<ModelInfo> {
    let id = m["id"].as_str()?.to_string();
    Some(ModelInfo {
        kind: classify_model(&id),
        id,
        size: None,
        family: None,
        context_window: positive_count(m.get("context_length")),
        // 两个输出键同时出现时取第一个非 0 值。
        max_tokens: positive_count(m.get("max_completion_tokens"))
            .or_else(|| positive_count(m.get("max_output_tokens"))),
    })
}

/// JSON 里的正整数；字符串形式的数字也认（个别网关会把它写成字符串）。
/// 0、负数、小数、非数字一律当「没报」。
fn positive_count(v: Option<&Value>) -> Option<u32> {
    let n = match v? {
        Value::Number(n) => n.as_u64()?,
        Value::String(s) => s.trim().parse::<u64>().ok()?,
        _ => return None,
    };
    u32::try_from(n).ok().filter(|n| *n > 0)
}

/// 这段 400 是不是在明确说「不认 `stream_options`」。
///
/// **只认字面提到字段名的**。判宽了会退回今天的样子：任何 400 都去掉字段重发，
/// 多一次请求，还把第一次的真实原因盖掉；判窄了只是这一次拿不到 token 用量。
fn rejects_stream_options(body: &str) -> bool {
    let m = body.to_ascii_lowercase();
    m.contains("stream_options") || m.contains("stream options") || m.contains("include_usage")
}

/// 把目录声明的「打开思考」字段并进请求体。
///
/// 只在用户显式选了开启档位时发：`Auto` 是「不干涉服务商默认」、`Off` 是
/// 关闭，对只支持开/关的服务商都不发字段（Agnes 官方默认就是关）。没声明就
/// 不动请求形状——未知服务商可能把不认识的键直接 400 掉。
fn apply_chat_thinking(body: &mut Value, level: ThinkingLevel, decl: Option<&ChatThinking>) {
    if !level.wants_thinking() {
        return;
    }
    let Some(kwargs) = decl.and_then(|d| d.chat_template_kwargs.as_ref()) else {
        return;
    };
    body["chat_template_kwargs"] = json!(kwargs);
}

pub async fn chat_stream(
    client: &reqwest::Client,
    req: ChatRequest<'_>,
    sink: &mut (dyn FnMut(ContentEvent) + Send),
    notice: &mut (dyn FnMut(&str) + Send),
    cancel: CancellationToken,
) -> Result<ChatOutcome> {
    // 入口先看一次：用户可能在上一轮工具刚结束时按了停止，这时连请求体
    // 都不该构造，更不该再发一次请求。
    if cancel.is_cancelled() {
        return fail("已中断。");
    }

    let url = v1_path(req.base_url, "chat/completions");

    // 注意：`req.thinking` 在 OpenAI 兼容的流式接口这边**没有统一字段**。默认
    // 一个思考字段都不发；只有随包目录为这家服务商声明了 `thinking`
    // （如 Agnes 的 `chat_template_kwargs.enable_thinking`）才按档位合并，见
    // [`apply_chat_thinking`]。界面也只在协议原生支持、或目录声明过的接入点
    // 上显示档位控件，不让它看起来生效、实际被悄悄忽略。

    // 这几项按服务商走：是否回传推理、关思考写哪个字段、是否带 stream_options。
    // 都收在 `provider::compat` 的表里，这里只读结论。
    let compat = compat::resolve(Protocol::OpenAi, req.base_url);
    // 缓存用量字段按服务商目录里声明的路径读；自定义地址没有条目时用协议默认。
    let cache_usage = crate::provider_catalog::cache_usage_for(Protocol::OpenAi, req.base_url);
    // 思考开关同理：只有目录里声明了「怎么打开思考」的服务商（如 Agnes）才带，
    // 没声明就一个键都不加。
    let thinking_decl = crate::provider_catalog::chat_thinking_for(Protocol::OpenAi, req.base_url);
    // 配对补全默认开：历史合法时输出逐字节不变；不合法时先补成协议要求的形状，
    // 而不是等一次 400 再重试。
    let default_wire = WireOptions::new(compat.reasoning_echo);
    let make_body = |with_usage: bool, wire: WireOptions| {
        let mut body = json!({
            "model": req.model,
            "messages": wire_messages_with(req.messages, wire),
            "stream": true,
        });
        // 状态栏的 tok/s 靠它。已知不认的服务商在 compat 里关掉；未知服务商
        // 带错时，只有 400 明确提到这个字段才去掉重试一次（见下面的判断）。
        if with_usage && compat.stream_usage {
            body["stream_options"] = json!({ "include_usage": true });
        }
        // 用户在模型目录里填了「最大输出」才带。DeepSeek、通义、硅基流动这些
        // OpenAI 兼容端点都认 `max_tokens`；没填时整个键不出现，交给服务商默认。
        if let Some(n) = req.max_tokens {
            body["max_tokens"] = json!(n);
        }
        // 不带工具时这个键**根本不出现**。不送空数组：有的兼容实现见到空
        // `tools: []` 会报错，而基础对话会一直走这条路。
        if let Some(tools) = req.tools
            && !tools.is_empty()
        {
            body["tools"] = tools_json(tools);
        }
        apply_chat_thinking(&mut body, req.thinking, thinking_decl.as_ref());
        body
    };
    let build = |with_usage: bool, wire: WireOptions| {
        auth(client.post(&url), req.api_key).json(&make_body(with_usage, wire))
    };

    // 握手阶段也要能取消：DNS/连接/等响应、重试退避、以及 400 之后的第二次
    // 请求都可能卡住。`biased` 让取消先于请求分支被轮询——用户已经按了停止，
    // 就不该再发出一次请求。drop 掉整个握手 future 会关掉已建立的连接。
    let resp = tokio::select! {
        biased;
        _ = cancel.cancelled() => return fail("已中断。"),
        r = async {
            let first_body = make_body(compat.stream_usage, default_wire);
            let first =
                send_with_retry(|| build(compat.stream_usage, default_wire), "发起对话", &url).await?;
            if first.status().is_success() {
                return Ok(first);
            }
            let status = first.status().as_u16();
            let retry_after = retry_after_ms(first.headers());
            let detail = first.text().await.unwrap_or_default();

            // 1) `stream_options` 的优先级最高，保持今天的行为：明确提到这个字段
            //    就只去掉它重试一次；这一次之后**不再做形状重试**。
            if status == 400 && compat.stream_usage && rejects_stream_options(&detail) {
                let resp = send_with_retry(|| build(false, default_wire), "发起对话", &url).await?;
                if resp.status().is_success() {
                    return Ok(resp);
                }
                let second_status = resp.status().as_u16();
                let second_retry = retry_after_ms(resp.headers());
                let body = resp.text().await.unwrap_or_default();
                dump_deepseek_failure(
                    &url,
                    req.model,
                    req.messages,
                    second_status,
                    &body,
                    Some(&detail),
                    &make_body(false, default_wire),
                );
                return Err(http_failure(
                    "发起对话",
                    &url,
                    second_status,
                    &body,
                    second_retry,
                ));
            }

            let first_err = http_failure("发起对话", &url, status, &detail, retry_after);

            // 2) 请求形状降级：只处理 400/422，且适配层确实能换一套 wire 形状。
            //    `stream_options` 保持第一次的设置；降级只动消息/字段的表达，
            //    回放集合与预算不变。
            if let Some(hint) = crate::provider::shape::hint(status, &detail)
                && let Some(wire) = fallback_wire(hint, default_wire, req.messages)
            {
                let fallback_body = make_body(compat.stream_usage, wire);
                if fallback_body != first_body {
                    if cancel.is_cancelled() {
                        return fail("已中断。");
                    }
                    eprintln!(
                        "[provider] 发起对话：{url} 拒绝了请求形状（{hint:?}），用兼容形状重试一次"
                    );
                    notice("接入点拒绝了请求形状，正在用兼容形状重试…");
                    let second = match send_with_retry(
                        || build(compat.stream_usage, wire),
                        "发起对话",
                        &url,
                    )
                    .await
                    {
                        Ok(r) => r,
                        Err(e) => {
                            notice("");
                            return Err(crate::provider::shape::annotate_retried(e, &first_err));
                        }
                    };
                    if second.status().is_success() {
                        notice("");
                        return Ok(second);
                    }
                    let second_status = second.status().as_u16();
                    let second_retry = retry_after_ms(second.headers());
                    let body = second.text().await.unwrap_or_default();
                    dump_deepseek_failure(
                        &url,
                        req.model,
                        req.messages,
                        second_status,
                        &body,
                        Some(&detail),
                        &fallback_body,
                    );
                    notice("");
                    return Err(crate::provider::shape::annotate_retried(
                        http_failure("发起对话", &url, second_status, &body, second_retry),
                        &first_err,
                    ));
                }
            }

            // 3) 其余失败保持原样：写诊断，把服务商原话交给上层。
            dump_deepseek_failure(
                &url,
                req.model,
                req.messages,
                status,
                &detail,
                None,
                &first_body,
            );
            Err(first_err)
        } => r?,
    };

    let started = std::time::Instant::now();
    let mut stream = resp.bytes_stream().eventsource();
    let mut stats = GenStats::default();
    // 内容块编号器：把「思考 → 正文 → 工具」的先后顺序固定下来。
    // 它只发规范化事件，不碰界面 Channel——收口和落库在 `SegmentStream`。
    let mut emitter = BlockEmitter::new();
    // 工具槽位 → 内容块号。同一次响应的每个调用各占一块。
    let mut tool_blocks: BTreeMap<u64, usize> = BTreeMap::new();
    // 边推边累计：命令层拿不到事件流里的内容，落库要靠这份
    let mut text = String::new();
    let mut thinking = String::new();
    // 工具调用只累积、不解析——原因见 `ToolCallAccumulator`
    let mut calls = ToolCallAccumulator::new();
    // 收了多少块。一个字都没回来时要靠它区分「服务商没给数据」和「给了数据但没正文」
    let mut chunks = 0usize;
    // 这次响应里**出现过**推理字段（哪怕值是空串）。判「出现过」而不是
    // 「非空」，是因为 DeepSeek 要求把空的 `reasoning_content` 也原样带回去。
    let mut saw_reasoning = false;
    // 停止原因只在最后一块出现，中间块是 `null`；记最后一次非空的。
    let mut finish = FinishReason::Unknown;
    let mut finish_raw: Option<String> = None;

    loop {
        // 取消要能打断「等下一块」本身，而不只是等到了再检查：模型或网关
        // 静默挂起时，旧写法会一直卡在 `stream.next().await`，点停止没反应。
        // `biased` 让取消优先于同一时刻到达的数据块。
        let ev = tokio::select! {
            biased;
            _ = cancel.cancelled() => break,
            ev = stream.next() => ev,
        };
        let Some(ev) = ev else { break };
        // 流读到一半断了：`text` 里是已经推给界面的正文，必须跟着错误一起带出去
        // （见 `KivaiError::Stream`）。丢掉它，用户看到的就是「断网后半截回答消失」。
        let ev = ev.map_err(|e| {
            KivaiError::stream(format!("读取模型的返回流失败：{e}"), text.clone())
        })?;

        if ev.data.trim() == "[DONE]" {
            break;
        }
        if ev.data.trim().is_empty() {
            continue;
        }

        let v: serde_json::Value = serde_json::from_str(&ev.data).map_err(|e| {
            KivaiError::stream(
                format!("看不懂模型返回的一段内容：{e}\n{}", ev.data),
                text.clone(),
            )
        })?;
        chunks += 1;

        // 错误也可能是夹在流里送来的（见 api_error 的说明）。HTTP 已经是 200，
        // 没有状态码，只能按服务商原话分类（上下文溢出/额度/限流）。
        if let Some(err) = api_error(&v) {
            return Err(KivaiError::stream_kind(
                format!("模型报错：{err}"),
                text,
                classify_stream_failure(&err),
            ));
        }

        // 推理过程。字段名各家不一样：DeepSeek 系用 `reasoning_content`，
        // 另一些兼容实现用 `reasoning`。都不是标准字段，取到哪个算哪个。
        //
        // 注意判的是**键在不在**，不是值空不空：空串同样是「思考模式」的信号，
        // 回传 agent 时必须带着它（见 `ChatOutcome::reasoning_content`）。
        // 停止原因。`length` 意味着正文（或工具参数）被长度上限砍断了——
        // 交给 agent 决定不要把它当最终回答（见 `FinishReason`）。
        if let Some(fr) = v["choices"][0]["finish_reason"].as_str()
            && !fr.is_empty()
        {
            finish = finish_reason(fr);
            finish_raw = Some(fr.to_string());
        }

        let delta = &v["choices"][0]["delta"];
        let reason_field = delta
            .get("reasoning_content")
            .or_else(|| delta.get("reasoning"));
        if reason_field.is_some() {
            saw_reasoning = true;
        }
        if let Some(piece) = reason_field.and_then(Value::as_str)
            && !piece.is_empty()
        {
            if stats.first_token_ms.is_none() {
                stats.first_token_ms = Some(started.elapsed().as_millis().max(1) as u64);
            }
            thinking.push_str(piece);
            emitter.thinking(piece, sink);
        }

        if let Some(piece) = delta["content"].as_str()
            && !piece.is_empty()
        {
            if stats.first_token_ms.is_none() {
                stats.first_token_ms = Some(started.elapsed().as_millis().max(1) as u64);
            }
            text.push_str(piece);
            emitter.text(piece, sink);
        }

        // 工具调用。碎片在这里**只喂不解析**：`name` 只在首片出现，`arguments`
        // 会在一个 JSON 的中间断开，边收边 parse 必然失败（见 `ToolCallAccumulator`）。
        //
        // `index` 缺席时**故意传 None**而不是拿数组下标顶上：让累积器按
        // 「带 name 就是新的一次、不带就是接着上一条」自己判。拿下标顶的话，
        // 数组长度为 1 的续片会一律落到槽 0，第二次调用的参数就挂到第一次身上了。
        //
        // 有些兼容实现（一些网关 / 老版 vLLM）在流里给的是 `message.tool_calls`
        // 而不是 `delta.tool_calls`——那是非流式的形状漏进了流式响应里。宽容收下，
        // 但 `delta` 优先，免得两边都给时收成两份。
        let mut arr = delta["tool_calls"].as_array();
        if arr.is_none() {
            arr = v["choices"][0]["message"]["tool_calls"].as_array();
        }
        if let Some(arr) = arr {
            // 工具调用也是模型吐出来的 token。深度轮次的第一条请求常常只有
            // 工具调用、一个字正文都没有；只把正文/思考算作首 token 的话，
            // 这些轮次的 TTFT 会永远是空的。
            if stats.first_token_ms.is_none()
                && arr.iter().any(|tc| {
                    tc["id"].as_str().is_some_and(|s| !s.is_empty())
                        || tc["function"]["name"]
                            .as_str()
                            .is_some_and(|s| !s.is_empty())
                        || tc["function"]["arguments"]
                            .as_str()
                            .is_some_and(|s| !s.is_empty())
                })
            {
                stats.first_token_ms = Some(started.elapsed().as_millis().max(1) as u64);
            }
            for tc in arr {
                let chunk = calls.push_delta_tracked(
                    tc["index"].as_u64(),
                    tc["id"].as_str(),
                    tc["function"]["name"].as_str(),
                    tc["function"]["arguments"].as_str(),
                );
                // 没有名字还开不了块：`ToolCallStart` 必须带名字，界面才知道
                // 这一行画的是什么工具。参数会留在累积器里，收口时一并补全。
                if chunk.name.is_empty() {
                    continue;
                }
                let block = match tool_blocks.get(&chunk.index) {
                    Some(block) => *block,
                    None => {
                        // `tool_block` 会先把还没收口的正文/思考结束掉：
                        // 模型是「说完了这一段，改去调工具」，顺序不能反。
                        let block = emitter.tool_block(sink);
                        tool_blocks.insert(chunk.index, block);
                        sink(ContentEvent::ToolCallStart {
                            index: block,
                            id: chunk.id.clone(),
                            name: chunk.name.clone(),
                        });
                        block
                    }
                };
                if let Some(piece) = chunk.arguments.as_deref()
                    && !piece.is_empty()
                {
                    sink(ContentEvent::ToolCallDelta {
                        index: block,
                        text: piece.to_string(),
                    });
                }
            }
        }

        // 有些服务每个 chunk 都带 usage，有些只在最后带一次；取最后一次非空的
        let usage = &v["usage"];
        if !usage.is_null() {
            if let Some(n) = usage["completion_tokens"].as_u64() {
                stats.output_tokens = Some(n);
            }
            if let Some(n) = usage["prompt_tokens"].as_u64() {
                stats.prompt_tokens = Some(n);
                // 单次请求里这两个数相同；分开记是为了多轮合并后仍能回答
                // 「上下文占了多少」——`prompt_tokens` 会被相加，这个不会。
                stats.context_tokens = Some(n);
            }
            // OpenAI 的缓存命中数已经包含在 `prompt_tokens` 里，这里只单列，
            // 不再加总；`reasoning_tokens` 同理只是从输出里拆出来的明细。
            //
            // 字段路径来自服务商目录（协议默认兜底）：OpenAI 是嵌套
            // `prompt_tokens_details.cached_tokens`，DeepSeek 直连常见顶层
            // `prompt_cache_hit_tokens`，Qwen 还会报 `cache_write_tokens`。
            // 同一个数的多个别名按顺序取第一个，不能相加。
            if let Some(n) = crate::provider::usage_number(usage, &cache_usage.read) {
                stats.cache_read_tokens = Some(n);
            }
            if let Some(n) = crate::provider::usage_number(usage, &cache_usage.write) {
                stats.cache_write_tokens = Some(n);
            }
            if let Some(n) = usage["completion_tokens_details"]["reasoning_tokens"].as_u64() {
                stats.reasoning_tokens = Some(n);
            }
        }
    }

    stats.duration_ms = started.elapsed().as_millis().max(1) as u64;
    if let Some(n) = stats.output_tokens {
        let secs = started.elapsed().as_secs_f64();
        if secs > 0.0 {
            stats.tokens_per_sec = Some(n as f64 / secs);
        }
    }

    // 正常收口：把还开着的正文/思考块补上权威 end。流中途报错的路径不会走到
    // 这里，调用方的 `SegmentStream::finish` 会用已经收到的增量兜底。
    emitter.finish(sink);

    // 一个字都没有、连推理也没有 —— 这不是「模型答得短」，这是这次请求废了。
    //
    // 为什么必须在这里报错而不是返回空串：空的助手消息不会落库（见 save_assistant），
    // 于是界面上就是「发送成功、什么都不显示」，用户完全无从下手。
    // 把块数报出来是为了能分辨：0 块说明服务商压根没给数据（多半是网关或限流），
    // 有块但没正文说明形状我们没认出来（那就把原文带上去查）。
    //
    // 被取消的不算——用户自己按的 Esc，一个字没吐出来是正常的。
    //
    // `calls.is_empty()` 那一项不是可有可无的：**模型决定调工具时正文本来就是空的**，
    // 它把话都说在工具调用里了。少这一项的后果是深度AI 的**每一轮**都被自己的兜底
    // 判成失败，报「模型一个字都没返回」——而模型其实干得好好的。
    if text.is_empty()
        && thinking.is_empty()
        && calls.is_empty()
        && !cancel.is_cancelled()
    {
        return fail(format!(
            "模型一个字都没返回（收到 {chunks} 个数据块）。\
             请确认模型名在服务商那边是有效的、账户额度够用；\
             如果别的工具能用、只有这里不行，把这句连同模型名一起告诉我。"
        ));
    }

    // 出现过的推理字段原样交回 agent，由它挂到下一条 assistant 消息上。
    // 空串也必须交：`None` 和 `Some("")` 在请求体里是两种形状。
    // 工具调用收口：带上最终的 id / 名字 / 完整参数。`finish_with_index` 会
    // 给 Ollama 那种没有 id 的调用补一个，保证下一轮能指回这次调用。
    let mut tool_calls = Vec::new();
    for (slot, call) in calls.finish_with_index() {
        if let Some(block) = tool_blocks.get(&slot) {
            sink(ContentEvent::ToolCallEnd {
                index: *block,
                id: call.id.clone(),
                name: call.name.clone(),
                arguments: call.arguments.clone(),
            });
        }
        tool_calls.push(call);
    }

    // 字段出现即 `Some`：空文本交 `Some(vec![])`，这样 DeepSeek 的三态不丢。
    let thinking_blocks = saw_reasoning.then(|| {
        if thinking.is_empty() {
            Vec::new()
        } else {
            vec![ThinkingBlock::text(thinking)]
        }
    });
    Ok(ChatOutcome {
        text,
        thinking: thinking_blocks,
        stats,
        finish,
        finish_raw,
        tool_calls,
    })
}

/// 批量 embedding：`POST /v1/embeddings`。
///
/// 返回的是**原始向量**（未归一化）——归一化统一在 `embedding` 模块做，
/// 这样 OpenAI 和 Ollama 两条路的向量尺度一致，余弦才算得对。
pub async fn embed(
    client: &reqwest::Client,
    base_url: &str,
    api_key: Option<&str>,
    model: &str,
    inputs: &[String],
) -> Result<Vec<Vec<f32>>> {
    let url = v1_path(base_url, "embeddings");
    let body = json!({ "model": model, "input": inputs });
    let resp = auth(client.post(&url), api_key)
        .json(&body)
        .send()
        .await
        .map_err(|e| http_err(e, "计算记忆向量", &url))?;
    let v = json_response(resp, &url, "计算记忆向量").await?;

    if let Some(err) = api_error(&v) {
        return fail(format!("embedding 报错：{err}"));
    }
    let data = v["data"]
        .as_array()
        .ok_or_else(|| KivaiError::Msg(format!("{url} 没有返回 OpenAI 的 embedding 结构")))?;
    let mut out = Vec::with_capacity(data.len());
    for item in data {
        let arr = item["embedding"].as_array().ok_or_else(|| {
            KivaiError::Msg(format!("{url} 的 embedding 条目里没有向量"))
        })?;
        out.push(
            arr.iter()
                .filter_map(|x| x.as_f64().map(|f| f as f32))
                .collect::<Vec<f32>>(),
        );
    }
    if out.len() != inputs.len() {
        return fail(format!(
            "embedding 返回了 {} 条向量，请求的是 {} 条",
            out.len(),
            inputs.len()
        ));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::{ThinkingLevel, ToolCall};

    /// 不带工具时，消息翻译前后必须**逐字节一样**。
    ///
    /// `wire_messages` 是每条请求都走的路，搞出多余键就等于所有现存请求的形状都变了，
    /// 连基础对话也跟着变——而基础对话一个字都不该受影响。
    ///
    /// 参照物是**加 tools 之前的写法本身**（直接让 serde 吃整个 `messages`），
    /// 而不是手写一个期望字符串：手写那个只能证明「我以为的形状」，拿旧写法当参照
    /// 才能证明「形状真的一字没变」。顺带一个反直觉的事实：`json!` 底下是
    /// `BTreeMap`，键是按**字母序**排的（`content` 在 `role` 前），所以两种写法都是
    /// `{"content":…,"role":…}`——JSON 对象的键序本来也无意义，但既然要比逐字节，
    /// 就得跟着实际来。
    #[test]
    fn wire_messages_keeps_the_plain_shape() {
        let msgs = vec![ChatMessage::system("S"), ChatMessage::user("你好")];
        let old = serde_json::to_string(&json!({ "messages": msgs })).unwrap();
        let new = serde_json::to_string(&json!({ "messages": wire_messages(&msgs, false) })).unwrap();
        assert_eq!(new, old, "不带工具时的形状必须一字不变");
    }

    /// 摘要消息在 messages[1]：OpenAI 兼容协议原样保留 system 消息和位置。
    #[test]
    fn wire_messages_keeps_the_summary_system_message_in_place() {
        let msgs = vec![
            ChatMessage::system("base"),
            ChatMessage::system("summary"),
            ChatMessage::user("hi"),
        ];
        let wire = wire_messages(&msgs, false);
        assert_eq!(wire.len(), 3);
        assert_eq!(wire[0]["role"], "system");
        assert_eq!(wire[0]["content"], "base");
        assert_eq!(wire[1]["role"], "system");
        assert_eq!(wire[1]["content"], "summary");
        assert_eq!(wire[2]["role"], "user");
    }

    /// 目录声明了 Chat 思考开关时，只有显式开启档位才并进请求体；Auto/Off
    /// 和没声明的服务商都不加字段。
    #[test]
    fn chat_thinking_is_merged_only_for_explicit_levels() {
        let decl = ChatThinking {
            chat_template_kwargs: Some([("enable_thinking".to_string(), true)].into_iter().collect()),
        };
        let mut body = json!({ "model": "m" });
        apply_chat_thinking(&mut body, ThinkingLevel::High, Some(&decl));
        assert_eq!(body["chat_template_kwargs"]["enable_thinking"], true);

        for level in [ThinkingLevel::Auto, ThinkingLevel::Off] {
            let mut body = json!({ "model": "m" });
            apply_chat_thinking(&mut body, level, Some(&decl));
            assert!(
                body.get("chat_template_kwargs").is_none(),
                "{level:?} 不该发开关：{body}"
            );
        }

        let mut body = json!({ "model": "m" });
        apply_chat_thinking(&mut body, ThinkingLevel::Low, None);
        assert!(
            body.get("chat_template_kwargs").is_none(),
            "没声明就一个字都不加：{body}"
        );
    }

    /// `/v1/models` 里服务商额外给的窗口字段：认常见键、取第一个非 0 值，
    /// 没有就留 None。绝不按模型名猜。
    #[test]
    fn model_list_reads_optional_window_fields() {
        let full = model_info_from_entry(&json!({
            "id": "openrouter/auto",
            "context_length": 200000,
            "max_completion_tokens": 32000,
            "max_output_tokens": 64000
        }))
        .unwrap();
        assert_eq!(full.context_window, Some(200_000));
        assert_eq!(full.max_tokens, Some(32_000), "两个输出键同时出现取第一个非 0 值");

        let fallback = model_info_from_entry(&json!({
            "id": "m",
            "max_completion_tokens": 0,
            "max_output_tokens": 64000
        }))
        .unwrap();
        assert_eq!(fallback.max_tokens, Some(64_000), "0 视为没填，继续看下一个键");

        // 字符串形式的数字也认（个别网关会这么写）。
        let text = model_info_from_entry(&json!({"id": "m", "max_output_tokens": "8192"})).unwrap();
        assert_eq!(text.context_window, None);
        assert_eq!(text.max_tokens, Some(8_192));

        // 没有、0、负数、非数字一律当没报。
        for entry in [
            json!({"id": "m"}),
            json!({"id": "m", "context_length": 0, "max_completion_tokens": -1}),
            json!({"id": "m", "context_length": "unknown", "max_output_tokens": 1.5}),
        ] {
            let info = model_info_from_entry(&entry).unwrap();
            assert_eq!(info.context_window, None, "{entry}");
            assert_eq!(info.max_tokens, None, "{entry}");
        }
    }

    /// 只有 400 明确提到 stream_options / include_usage 才值得去掉重试；
    /// 别的 400 重发一次只会拖慢失败并盖掉第一次的真实原因。
    #[test]
    fn only_a_400_that_names_stream_options_is_retried() {
        for body in [
            r#"{"error":{"message":"Unrecognized request argument: stream_options"}}"#,
            "unknown field: stream options",
            r#"{"error":{"message":"include_usage is not supported"}}"#,
        ] {
            assert!(rejects_stream_options(body), "{body}");
        }
        for body in [
            r#"{"error":{"message":"The `reasoning_content` in the thinking mode must be passed back to the API."}}"#,
            r#"{"error":{"message":"invalid model"}}"#,
            "",
        ] {
            assert!(!rejects_stream_options(body), "{body}");
        }
    }

    /// 带图的 user 消息：`content` 从字符串变成 parts 数组，图是一整个 data URL。
    ///
    /// 这是视觉模型的入口形状。写错（比如把 base64 单独放一个键、或者忘了
    /// `data:` 前缀）时服务商只会回一个 400，看不出是图片的问题。
    #[test]
    fn wire_messages_puts_images_into_user_content_parts() {
        let msgs = vec![ChatMessage::user_with_images(
            "看看这个窗口",
            vec![crate::domain::ImagePart {
                mime: "image/png".into(),
                data: "QUJD".into(),
            }],
        )];
        let v = &wire_messages(&msgs, false)[0];
        assert_eq!(v["content"][0]["type"], "text");
        assert_eq!(v["content"][0]["text"], "看看这个窗口");
        assert_eq!(v["content"][1]["type"], "image_url");
        assert_eq!(
            v["content"][1]["image_url"]["url"],
            "data:image/png;base64,QUJD"
        );
    }

    /// 图片**只认 user 角色**：assistant / tool 上就算带了图，形状也不许变。
    ///
    /// 实现里那几个分支就是按角色写的；这条防止哪天「顺手」把助手消息也换成
    /// parts 数组——OpenAI 对那种形状的报错不会说是角色的问题。
    #[test]
    fn wire_messages_never_attaches_images_to_non_user_roles() {
        for role in ["assistant", "tool"] {
            let msgs = vec![ChatMessage {
                role: role.into(),
                content: "文本".into(),
                images: vec![crate::domain::ImagePart {
                    mime: "image/png".into(),
                    data: "QUJD".into(),
                }],
                tool_calls: None,
                tool_call_id: None,
                thinking: None,
            }];
            let v = &wire_messages(&msgs, false)[0];
            assert!(v["content"].is_string(), "{role} 的 content 必须还是字符串：{v}");
        }
    }

    /// 工具声明要包一层 `{"type":"function","function":…}`。
    ///
    /// 少这一层就是 400，而且报错基本看不出是哪里不对——所以单独锁一条。
    /// （这个函数现在是两家共用的 `provider::tools_json`；Ollama 那边也要包装，
    /// 这一点是测试当场纠正过来的。）
    #[test]
    fn tools_json_wraps_in_type_function() {
        let tools = vec![crate::domain::ToolSpec {
            name: "kivai_list_dir".into(),
            description: "列出一个目录里的文件".into(),
            parameters: serde_json::json!({ "type": "object", "properties": {} }),
        }];
        let v = tools_json(&tools);
        assert_eq!(v[0]["type"], "function");
        assert_eq!(v[0]["function"]["name"], "kivai_list_dir");
        assert_eq!(v[0]["function"]["parameters"]["type"], "object");
        // 裸形状（`ToolSpec` 自己序列化出来的样子）在这里是**错的**
        assert!(v[0].get("name").is_none(), "实际：{v}");
    }

    /// 助手那轮的 tool_calls 回放时，`arguments` 保持**字符串**（OpenAI 就是这个约定），
    /// 并且要补上 `type: "function"`——只有 `id`/`name`/`arguments` 三个键是不认的。
    #[test]
    fn wire_messages_builds_openai_tool_calls() {
        let msgs = vec![ChatMessage {
            role: "assistant".into(),
            content: String::new(),
            images: Vec::new(),
            tool_calls: Some(vec![ToolCall {
                id: "call_abc".into(),
                name: "kivai_read_file".into(),
                arguments: r#"{"path":"E:\\a.txt"}"#.into(),
            }]),
            tool_call_id: None,
            thinking: None,
        }];
        let v = &wire_messages(&msgs, false)[0];
        assert_eq!(v["tool_calls"][0]["id"], "call_abc");
        assert_eq!(v["tool_calls"][0]["type"], "function");
        assert_eq!(v["tool_calls"][0]["function"]["name"], "kivai_read_file");
        // 是**字符串**，不是对象 —— 和 Ollama 那边正好相反
        assert!(
            v["tool_calls"][0]["function"]["arguments"].is_string(),
            "实际：{v}"
        );
    }

    /// 思考模式下，带 `tool_calls` 的 assistant 消息必须把推理原样带回。
    ///
    /// 空串是最容易漏的一格：DeepSeek 在工具调用轮里常常返回 `reasoning_content: ""`。
    /// 省略这个键会直接 400；而 V4+ 有实测连空串都拒，所以 DeepSeek 侧统一换成
    /// 非空占位——没有真实推理可丢，占位只是过校验。
    #[test]
    fn wire_messages_replays_reasoning_content_even_when_empty() {
        let make = |reasoning: Option<String>, echo: bool| {
            // canonical 的三态：None = 没出现过；Some 空串 = 出现过但为空。
            let thinking = reasoning.map(|s| {
                if s.is_empty() {
                    Vec::new()
                } else {
                    vec![ThinkingBlock::text(s)]
                }
            });
            wire_messages(
                &[ChatMessage {
                    role: "assistant".into(),
                    content: String::new(),
                    images: Vec::new(),
                    tool_calls: Some(vec![ToolCall {
                        id: "call_a".into(),
                        name: "kivai_read_file".into(),
                        arguments: "{}".into(),
                    }]),
                    tool_call_id: None,
                    thinking,
                }],
                echo,
            )
            .remove(0)
        };

        let empty = make(Some(String::new()), true);
        assert_eq!(
            empty["reasoning_content"], MISSING_REASONING,
            "DeepSeek 侧空串也换占位：{empty}"
        );

        let text = make(Some("先看看文件。".into()), true);
        assert_eq!(text["reasoning_content"], "先看看文件。");

        // 回放的旧轮次没有推理：DeepSeek 只要键在，补占位（不能编推理内容）。
        let replayed = make(None, true);
        assert_eq!(
            replayed["reasoning_content"], MISSING_REASONING,
            "缺键会 400：{replayed}"
        );

        // **不带工具调用的 assistant 也一样要补**：V4 校验请求里每一条 assistant
        // 消息，只补工具轮时仍然会 400。
        let plain = wire_messages(
            &[ChatMessage {
                role: "assistant".into(),
                content: "答案".into(),
                images: Vec::new(),
                tool_calls: None,
                tool_call_id: None,
                thinking: None,
            }],
            true,
        )
        .remove(0);
        assert_eq!(
            plain["reasoning_content"], MISSING_REASONING,
            "纯文本助手消息也不能缺键：{plain}"
        );

        // 别的服务商不吃这个占位：显式存下的空串照样原样带回。
        let other_empty = make(Some(String::new()), false);
        assert_eq!(other_empty["reasoning_content"], "");

        // 别的服务商不认这个字段，形状一个字都不许多。
        let absent = make(None, false);
        assert!(
            absent.get("reasoning_content").is_none(),
            "非 DeepSeek 不该凭空多一个键：{absent}"
        );
    }

    /// 推理字段只属于 assistant：别的角色就算被塞了值也不许写进请求体。
    #[test]
    fn wire_messages_never_attaches_reasoning_to_other_roles() {
        for role in ["user", "tool"] {
            let msgs = vec![ChatMessage {
                role: role.into(),
                content: "文本".into(),
                images: Vec::new(),
                tool_calls: None,
                tool_call_id: None,
                thinking: Some(vec![ThinkingBlock::text("推理")]),
            }];
            let v = &wire_messages(&msgs, false)[0];
            assert!(v.get("reasoning_content").is_none(), "{role} 不该带推理：{v}");
        }
    }

    /// 工具结果那条消息要带上 `tool_call_id`，否则服务商会说「你没回应那次调用」。
    #[test]
    fn wire_messages_carries_tool_call_id_on_results() {
        let msgs = vec![ChatMessage {
            role: "tool".into(),
            content: "文件内容…".into(),
            images: Vec::new(),
            tool_calls: None,
            tool_call_id: Some("call_abc".into()),
            thinking: None,
        }];
        let v = &wire_messages(&msgs, false)[0];
        assert_eq!(v["role"], "tool");
        assert_eq!(v["tool_call_id"], "call_abc");
        assert!(v.get("tool_calls").is_none());
    }

    fn assistant_with_call(id: &str) -> ChatMessage {
        ChatMessage {
            role: "assistant".into(),
            content: String::new(),
            images: Vec::new(),
            tool_calls: Some(vec![ToolCall {
                id: id.into(),
                name: "kivai_list_dir".into(),
                arguments: "{}".into(),
            }]),
            tool_call_id: None,
            thinking: None,
        }
    }

    fn plain_assistant(content: &str) -> ChatMessage {
        ChatMessage {
            role: "assistant".into(),
            content: content.into(),
            images: Vec::new(),
            tool_calls: None,
            tool_call_id: None,
            thinking: None,
        }
    }

    fn tool_result(id: &str, content: &str) -> ChatMessage {
        ChatMessage {
            role: "tool".into(),
            content: content.into(),
            images: Vec::new(),
            tool_calls: None,
            tool_call_id: Some(id.into()),
            thinking: None,
        }
    }

    /// 配对补全是**首次请求**就做的事，不是等 400 再补。
    ///
    /// 合法历史必须逐字节不变；缺结果的调用补一条协议要求的占位；孤儿 tool
    /// 消息降级成 user 文本（不能发一个找不到「谁问的」的 `role=tool`）。
    #[test]
    fn pairing_repair_is_proactive_and_bytes_are_unchanged_when_valid() {
        let opts = WireOptions::new(false);
        let valid = vec![
            ChatMessage::user("hi"),
            assistant_with_call("call_a"),
            tool_result("call_a", "结果"),
        ];
        assert!(!pairing_needs_repair(&valid));
        assert_eq!(
            wire_messages_with(&valid, opts),
            wire_messages(&valid, false),
            "合法历史一个字节都不许变"
        );

        let missing = vec![ChatMessage::user("hi"), assistant_with_call("call_a")];
        assert!(pairing_needs_repair(&missing));
        let v = wire_messages_with(&missing, opts);
        assert_eq!(v.len(), 3, "{v:?}");
        assert_eq!(v[2]["role"], "tool");
        assert_eq!(v[2]["tool_call_id"], "call_a");
        assert_eq!(v[2]["content"], MISSING_TOOL_RESULT);

        let orphan = vec![tool_result("call_ghost", "旧结果")];
        assert!(pairing_needs_repair(&orphan));
        let v = wire_messages_with(&orphan, opts);
        assert_eq!(v[0]["role"], "user");
        assert!(v[0].get("tool_call_id").is_none(), "{v:?}");
        assert!(
            v[0]["content"].as_str().unwrap().contains("历史工具结果"),
            "{v:?}"
        );

        // 没有 id 的 tool 消息同样按孤儿处理。
        let mut no_id = tool_result("", "无主结果");
        no_id.tool_call_id = None;
        assert!(pairing_needs_repair(&[no_id.clone()]));
        assert_eq!(wire_messages_with(&[no_id], opts)[0]["role"], "user");
    }

    /// 降级开关只在真的会改变请求体时才给：否则重发同一份请求毫无意义。
    #[test]
    fn fallback_wire_gates_on_actual_changes() {
        use crate::provider::shape::ShapeHint;
        let default = WireOptions::new(false);
        let plain = vec![ChatMessage::user("hi"), plain_assistant("答案")];

        assert_eq!(
            fallback_wire(ShapeHint::ReasoningEcho, default, &plain),
            Some(WireOptions {
                echo_reasoning: true,
                ..default
            })
        );
        // 默认已经 echo：没有变化。
        assert_eq!(
            fallback_wire(ShapeHint::ReasoningEcho, WireOptions::new(true), &plain),
            None
        );
        // 没有任何 assistant 推理可丢。
        assert_eq!(
            fallback_wire(ShapeHint::ReasoningUnwanted, default, &plain),
            None
        );
        let mut thinking = plain_assistant("答案");
        thinking.thinking = Some(vec![ThinkingBlock::text("推理")]);
        assert_eq!(
            fallback_wire(ShapeHint::ReasoningUnwanted, default, &[thinking]),
            Some(WireOptions {
                drop_reasoning: true,
                ..default
            })
        );
        // 配对本来就完整：ToolPairing 没有可修项。
        let valid = vec![
            ChatMessage::user("hi"),
            assistant_with_call("call_a"),
            tool_result("call_a", "结果"),
        ];
        assert_eq!(
            fallback_wire(ShapeHint::ToolPairing, default, &valid),
            None
        );
        // Responses 的回放短语里「工具结果找不到调用」对 Chat Completions
        // 同样按配对修复处理。
        let missing = vec![ChatMessage::user("hi"), assistant_with_call("call_a")];
        assert_eq!(
            fallback_wire(ShapeHint::ResponsesReplay, default, &missing),
            Some(WireOptions {
                repair_tool_pairing: true,
                ..default
            })
        );
        // OpenAI 兼容流式没有统一的思考开关。
        assert_eq!(fallback_wire(ShapeHint::Thinking, default, &plain), None);
    }

    /// `drop_reasoning` 一个 assistant 都不写推理字段（服务商明确说不认时）。
    #[test]
    fn drop_reasoning_removes_the_field_everywhere() {
        let mut assistant = plain_assistant("答案");
        assistant.thinking = Some(vec![ThinkingBlock::text("推理")]);
        let opts = WireOptions {
            echo_reasoning: false,
            drop_reasoning: true,
            repair_tool_pairing: true,
        };
        let v = wire_one(&assistant, opts);
        assert!(v.get("reasoning_content").is_none(), "{v}");
    }

    /// 服务商把「推理必须回传」当 400 时，用同一份历史补占位重发一次，
    /// 第二次成功就正常出正文。
    #[tokio::test]
    async fn a_reasoning_echo_400_is_retried_once_with_the_placeholder() {
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let mut bodies = Vec::new();
            for i in 0..2 {
                let (mut s, _) = listener.accept().await.unwrap();
                bodies.push(read_http_request(&mut s).await);
                if i == 0 {
                    respond_json(
                        &mut s,
                        "400 Bad Request",
                        r#"{"error":{"message":"The `reasoning_content` in the thinking mode must be passed back to the API."}}"#,
                    )
                    .await;
                } else {
                    respond_sse(&mut s, "好").await;
                }
            }
            bodies
        });

        let client = reqwest::Client::builder().build().unwrap();
        let base = format!("http://{addr}");
        // 旧轮次没有推理：不知道服务商要回传时，第一次不会带这个键。
        let messages = vec![ChatMessage::user("hi"), plain_assistant("答案")];
        let mut sink = |_: ContentEvent| {};
        let mut notices = Vec::new();
        let mut notice = |s: &str| notices.push(s.to_string());
        let out = chat_stream(
            &client,
            ChatRequest {
                base_url: &base,
                api_key: None,
                model: "test",
                messages: &messages,
                thinking: ThinkingLevel::Auto,
                tools: None,
                context_window: None,
                max_tokens: None,
            },
            &mut sink,
            &mut notice,
            CancellationToken::new(),
        )
        .await
        .unwrap();

        assert_eq!(out.text, "好");
        assert_eq!(notices.len(), 2, "{notices:?}");
        assert!(notices[0].contains("兼容形状"), "{notices:?}");
        assert_eq!(notices[1], "");
        let bodies = server.await.unwrap();
        assert!(
            !bodies[0].contains(MISSING_REASONING),
            "第一次不该凭空补：{}",
            bodies[0]
        );
        assert!(
            bodies[1].contains(MISSING_REASONING),
            "第二次应补上占位：{}",
            bodies[1]
        );
    }

    /// `stream_options` 的重试优先级高于形状重试：去掉它再失败就直接报错，
    /// 不会为了工具配对再发第三次。
    #[tokio::test]
    async fn stream_options_retry_wins_and_stops_the_shape_retry() {
        use tokio::net::TcpListener;
        use std::time::Duration;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            for i in 0..2 {
                let (mut s, _) = listener.accept().await.unwrap();
                let _ = read_http_request(&mut s).await;
                let body = if i == 0 {
                    r#"{"error":{"message":"Unrecognized request argument: stream_options"}}"#
                } else {
                    r#"{"error":{"message":"An assistant message with 'tool_calls' must be followed by tool messages responding to each 'tool_call_id'."}}"#
                };
                respond_json(&mut s, "400 Bad Request", body).await;
            }
            // 不该有第三次。
            tokio::time::timeout(Duration::from_millis(300), listener.accept())
                .await
                .is_err()
        });

        let client = reqwest::Client::builder().build().unwrap();
        let base = format!("http://{addr}");
        let messages = vec![ChatMessage::user("hi"), assistant_with_call("call_a")];
        let mut sink = |_: ContentEvent| {};
        let mut notice = |_: &str| {};
        let err = chat_stream(
            &client,
            ChatRequest {
                base_url: &base,
                api_key: None,
                model: "test",
                messages: &messages,
                thinking: ThinkingLevel::Auto,
                tools: None,
                context_window: None,
                max_tokens: None,
            },
            &mut sink,
            &mut notice,
            CancellationToken::new(),
        )
        .await;
        let err = match err {
            Ok(_) => panic!("第二次仍然 400，应当报错"),
            Err(e) => e,
        };
        assert_eq!(err.status(), Some(400));
        assert!(server.await.unwrap(), "去掉 stream_options 后不该再重试");
    }

    async fn read_http_request(socket: &mut tokio::net::TcpStream) -> String {
        use tokio::io::AsyncReadExt;
        let mut data = Vec::new();
        let mut buf = [0u8; 4096];
        loop {
            let n = socket.read(&mut buf).await.unwrap();
            if n == 0 {
                break;
            }
            data.extend_from_slice(&buf[..n]);
            let text = String::from_utf8_lossy(&data);
            if let Some(pos) = text.find("\r\n\r\n") {
                let len = text[..pos]
                    .lines()
                    .find_map(|line| {
                        line.to_ascii_lowercase()
                            .strip_prefix("content-length:")
                            .map(|v| v.trim().parse::<usize>().unwrap_or(0))
                    })
                    .unwrap_or(0);
                if data.len() >= pos + 4 + len {
                    break;
                }
            }
        }
        String::from_utf8_lossy(&data).to_string()
    }

    async fn respond_json(socket: &mut tokio::net::TcpStream, status: &str, body: &str) {
        use tokio::io::AsyncWriteExt;
        let head = format!(
            "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
            body.len()
        );
        socket.write_all(head.as_bytes()).await.unwrap();
        socket.write_all(body.as_bytes()).await.unwrap();
    }

    async fn respond_sse(socket: &mut tokio::net::TcpStream, text: &str) {
        use tokio::io::AsyncWriteExt;
        let body = format!(
            "data: {{\"choices\":[{{\"delta\":{{\"content\":\"{text}\"}},\"finish_reason\":null}}]}}\n\n\
             data: {{\"choices\":[{{\"delta\":{{}},\"finish_reason\":\"stop\"}}]}}\n\n\
             data: [DONE]\n\n"
        );
        let head = format!(
            "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
            body.len()
        );
        socket.write_all(head.as_bytes()).await.unwrap();
        socket.write_all(body.as_bytes()).await.unwrap();
    }
}
