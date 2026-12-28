//! Anthropic 原生 Messages API。
//!
//! - `GET  /v1/models` —— 列模型
//! - `POST /v1/messages` —— 对话，`stream: true`，返回 SSE
//!
//! 这一层是**翻译官**：外部形状（`system` 顶层、content blocks、`tool_use` /
//! `tool_result`、`thinking` / `redacted_thinking`、`x-api-key`）只在这里出现；
//! 对上层交出的是 canonical 的 `ChatOutcome` / `ContentEvent`。
//!
//! 请求侧的推理等级在**适配层**翻译：`Auto` 什么都不发，`Off` 发
//! `thinking: {"type":"disabled"}`，`Minimal`/`Low`/`Medium`/`High` 发
//! `{"type":"enabled","budget_tokens":…}`。响应里如果带了
//! thinking/signature/redacted，会原样收进 `ChatMessage.thinking`，供本轮
//! 工具循环回传。

use crate::domain::{
    ChatMessage, ContentEvent, FinishReason, GenStats, ImagePart, ModelInfo, ThinkingBlock,
    CacheUsage, ThinkingLevel, ToolCall, ToolSpec, classify_model,
};
use crate::error::{KivaiError, Result, fail};
use crate::provider::{
    BlockEmitter, ChatOutcome, ChatRequest, ToolCallAccumulator, api_error, classify_stream_failure,
    http_err, json_response, send_with_retry, v1_path,
};
use eventsource_stream::Eventsource;
use futures_util::StreamExt;
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::time::Instant;
use tokio_util::sync::CancellationToken;

const ANTHROPIC_VERSION: &str = "2023-06-01";
const DEFAULT_MAX_TOKENS: u32 = 8192;
const EMPTY_TOOL_RESULT: &str = "[tool returned no content]";
const MISSING_TOOL_RESULT: &str = "No result provided";

/// 推理等级 → Anthropic 思考预算（token）。
///
/// `Auto`/`Off` 没有预算：前者什么都不发，后者发 `disabled`。
fn thinking_budget(level: ThinkingLevel) -> Option<u32> {
    match level {
        ThinkingLevel::Minimal => Some(1024),
        ThinkingLevel::Low => Some(2048),
        ThinkingLevel::Medium => Some(8192),
        ThinkingLevel::High => Some(16384),
        ThinkingLevel::Auto | ThinkingLevel::Off => None,
    }
}

/// 主对话实际发出去的 `max_tokens`。
///
/// Anthropic 要求 `budget_tokens < max_tokens`。用户没在接入点上显式设输出上限时，
/// 把默认值抬到「预算 + 1024 回答余量」，否则 Medium/High 会被默认 8192 卡住；
/// 显式设过就尊重用户的上限，预算在 [`request_body_with`] 里夹进去。
fn max_tokens_for(level: ThinkingLevel, configured: Option<u32>) -> u32 {
    let base = configured.unwrap_or(DEFAULT_MAX_TOKENS);
    match thinking_budget(level) {
        Some(budget) if configured.is_none() => base.max(budget + 1024),
        _ => base,
    }
}

/// Anthropic 的 `stop_reason` → canonical。
///
/// `pause_turn` 是服务端工具（server-side tools）暂停，Kivai 不用这类工具；
/// 映射成 `Other`，不自动续跑。`refusal` 是内容审核。
pub(crate) fn finish_reason(s: &str) -> FinishReason {
    match s {
        "end_turn" | "stop_sequence" => FinishReason::Stop,
        "max_tokens" => FinishReason::Length,
        "tool_use" => FinishReason::ToolCall,
        "refusal" => FinishReason::ContentFilter,
        "pause_turn" => FinishReason::Other,
        "" => FinishReason::Unknown,
        _ => FinishReason::Other,
    }
}

/// `x-api-key` + 版本头。Key 为空时不加 `x-api-key`，让服务端自己报 401
/// （自建代理有时不需要 Key）。
fn auth(req: reqwest::RequestBuilder, api_key: Option<&str>) -> reqwest::RequestBuilder {
    let req = req
        .header("anthropic-version", ANTHROPIC_VERSION)
        .header("content-type", "application/json");
    match api_key {
        Some(k) if !k.trim().is_empty() => req.header("x-api-key", k.trim()),
        _ => req,
    }
}

/// 去掉地址里的 `anthropic` 路径段，得到同一服务商的 OpenAI 兼容根地址。
///
/// 第三方的 Anthropic 兼容层常常只实现 `/v1/messages`，不实现 `/v1/models`
/// （DeepSeek 的 `https://api.deepseek.com/anthropic` 就是这样）。它们的普通
/// OpenAI 接口往往在同域名下，模型清单也从那边取。官方 `api.anthropic.com`
/// 没有这一段，返回 `None`，不会多打一次请求。
fn sibling_openai_base(base: &str) -> Option<String> {
    let (scheme, rest) = base.split_once("://")?;
    let (host, path) = rest.split_once('/')?;
    let mut segs: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    let pos = segs
        .iter()
        .position(|s| s.eq_ignore_ascii_case("anthropic"))?;
    segs.remove(pos);
    let tail = segs.join("/");
    Some(if tail.is_empty() {
        format!("{scheme}://{host}")
    } else {
        format!("{scheme}://{host}/{tail}")
    })
}

pub async fn list_models(
    client: &reqwest::Client,
    base_url: &str,
    api_key: Option<&str>,
) -> Result<Vec<ModelInfo>> {
    let url = format!("{}?limit=1000", v1_path(base_url, "models"));
    let resp = send_with_retry(|| auth(client.get(&url), api_key), "读取模型列表", &url).await?;
    // Anthropic 兼容层没有 `/v1/models` 时，去同服务商的 OpenAI 接口借一份
    // 模型清单。只借清单，协议仍是 Anthropic——后面的对话仍然走 `/v1/messages`。
    if matches!(
        resp.status(),
        reqwest::StatusCode::NOT_FOUND | reqwest::StatusCode::METHOD_NOT_ALLOWED
    ) && let Some(root) = sibling_openai_base(base_url)
    {
        match crate::provider::openai::list_models(client, &root, api_key).await {
            Ok(models) if !models.is_empty() => return Ok(models),
            _ => {}
        }
    }
    let v = json_response(resp, &url, "读取模型列表").await?;
    let arr = v["data"]
        .as_array()
        .ok_or_else(|| KivaiError::Msg(format!("{url} 没有返回 Anthropic 的模型列表结构")))?;
    Ok(arr
        .iter()
        .filter_map(|m| {
            let id = m["id"].as_str()?.to_string();
            Some(ModelInfo {
                kind: classify_model(&id),
                id,
                size: None,
                family: m["display_name"].as_str().map(str::to_string),
                // Anthropic 的模型列表不报窗口和输出上限。
                context_window: None,
                max_tokens: None,
            })
        })
        .collect())
}

/// Anthropic 的 tool id 只接受 `[A-Za-z0-9_-]`，最长 64。
///
/// 把原 id 映射成合法 id；同一张映射表同时用于 `tool_use.id` 和
/// `tool_result.tool_use_id`，否则回放时对不上。
fn sanitize_tool_id(raw: &str, seq: usize) -> String {
    let mut s: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();
    if s.is_empty() {
        s = format!("call_{seq}");
    }
    if s.len() > 64 {
        s.truncate(64);
    }
    s
}

fn tool_id_map(messages: &[ChatMessage]) -> HashMap<String, String> {
    let mut map = HashMap::new();
    let mut used = HashSet::new();
    let mut seq = 0usize;
    for m in messages {
        let Some(calls) = &m.tool_calls else {
            continue;
        };
        for call in calls {
            let base = sanitize_tool_id(&call.id, seq);
            seq += 1;
            let mut id = base.clone();
            let mut n = 1;
            while used.contains(&id) {
                id = format!("{base}_{n}");
                n += 1;
            }
            used.insert(id.clone());
            // 同一个原始 id 出现多次时，后面的结果也只能指向第一次那个 tool_use；
            // 保留先到的映射，避免把前一次的 tool_result 改指到后一次。
            map.entry(call.id.clone()).or_insert(id);
        }
    }
    map
}

/// 一条带图的用户内容块。
fn image_block(img: &ImagePart) -> Value {
    json!({
        "type": "image",
        "source": {
            "type": "base64",
            "media_type": img.mime,
            "data": img.data,
        },
    })
}

/// assistant 的 thinking 块。
///
/// **只有带 signature 的才回传**：Anthropic 要求 thinking 块必须原样带回签名；
/// 没签名的思考（OpenAI/Ollama 的）在这里没有意义，强行塞进去会被 400。
fn thinking_blocks_for_wire(m: &ChatMessage) -> Vec<Value> {
    let Some(blocks) = &m.thinking else {
        return Vec::new();
    };
    blocks
        .iter()
        .filter_map(|b| {
            let sig = b.signature.as_deref().filter(|s| !s.is_empty())?;
            if b.redacted {
                Some(json!({ "type": "redacted_thinking", "data": sig }))
            } else {
                Some(json!({
                    "type": "thinking",
                    "thinking": &b.text,
                    "signature": sig,
                }))
            }
        })
        .collect()
}

fn tool_use_block(call: &ToolCall, ids: &HashMap<String, String>) -> Value {
    let id = ids
        .get(&call.id)
        .cloned()
        .unwrap_or_else(|| sanitize_tool_id(&call.id, 0));
    // 历史里的参数是原样 JSON 文本；Anthropic 要对象。坏 JSON 给 `{}`，
    // 让模型自己决定下一步，而不是整轮请求 400。
    let input = serde_json::from_str::<Value>(&call.arguments).unwrap_or_else(|_| json!({}));
    json!({
        "type": "tool_use",
        "id": id,
        "name": call.name,
        "input": input,
    })
}

fn tool_result_block(id: &str, content: &str) -> Value {
    json!({
        "type": "tool_result",
        "tool_use_id": id,
        "content": if content.is_empty() { EMPTY_TOOL_RESULT } else { content },
    })
}

/// `include_thinking = false` 只用于降级重试：服务商拒绝了思考块形状时，
/// 这次重试整段不回传思考块（也不写顶层 `thinking`），而不是删历史/改回放。
fn assistant_blocks(
    m: &ChatMessage,
    ids: &HashMap<String, String>,
    include_thinking: bool,
) -> Vec<Value> {
    let mut blocks = if include_thinking {
        thinking_blocks_for_wire(m)
    } else {
        Vec::new()
    };
    if !m.content.is_empty() {
        blocks.push(json!({ "type": "text", "text": &m.content }));
    }
    if let Some(calls) = &m.tool_calls {
        blocks.extend(calls.iter().map(|c| tool_use_block(c, ids)));
    }
    blocks
}

/// 往输出里追加一条消息；连续同角色合并。
///
/// Anthropic 要求 user/assistant 交替，且 assistant 的 tool_use 后面必须紧跟
/// 一条包含全部 tool_result 的 user 消息。合并同一角色的相邻消息能同时满足
/// 这两条。
fn push_message(out: &mut Vec<Value>, role: &str, blocks: Vec<Value>) {
    if let Some(last) = out.last_mut()
        && last["role"] == role
        && let Some(arr) = last["content"].as_array_mut()
    {
        arr.extend(blocks);
        return;
    }
    out.push(json!({ "role": role, "content": blocks }));
}

/// 把 canonical 消息转成 Anthropic `messages`。
///
/// 规则只覆盖**不依赖模型元数据**的那部分：
/// 合并连续同角色、tool id 规范化、孤儿 tool_result 降级为文本、缺结果补占位、
/// 首条必须是 user。跨模型丢 thinking、图片降级依赖模型能力，暂不做。
fn convert_messages(
    messages: &[ChatMessage],
    ids: &HashMap<String, String>,
    include_thinking: bool,
) -> Vec<Value> {
    let mut out = Vec::new();
    let mut i = 0usize;
    while i < messages.len() {
        let m = &messages[i];
        if m.role == "system" {
            i += 1;
            continue;
        }

        if m.role == "assistant" {
            let blocks = assistant_blocks(m, ids, include_thinking);
            if !blocks.is_empty() {
                push_message(&mut out, "assistant", blocks);
            }

            // 这一条 assistant 后面的连续 tool 结果里，哪些 id 已经有回应。
            let mut answered: HashSet<&str> = HashSet::new();
            let mut j = i + 1;
            while j < messages.len() && messages[j].role == "tool" {
                if let Some(id) = &messages[j].tool_call_id {
                    answered.insert(id.as_str());
                }
                j += 1;
            }
            // Anthropic 要求每个 tool_use 都有 tool_result；缺的补一条明确占位。
            let missing: Vec<Value> = m
                .tool_calls
                .as_ref()
                .map(|calls| {
                    calls
                        .iter()
                        .filter(|c| !answered.contains(c.id.as_str()))
                        .filter_map(|c| {
                            let id = ids.get(&c.id)?;
                            Some(tool_result_block(id, MISSING_TOOL_RESULT))
                        })
                        .collect()
                })
                .unwrap_or_default();
            if !missing.is_empty() {
                push_message(&mut out, "user", missing);
            }
            i += 1;
            continue;
        }

        if m.role == "tool" {
            let mut blocks = Vec::new();
            while i < messages.len() && messages[i].role == "tool" {
                let t = &messages[i];
                match t.tool_call_id.as_deref().and_then(|id| ids.get(id)) {
                    Some(id) => blocks.push(tool_result_block(id, &t.content)),
                    None => blocks.push(json!({
                        "type": "text",
                        "text": format!("[历史工具结果] {}", t.content),
                    })),
                }
                i += 1;
            }
            push_message(&mut out, "user", blocks);
            continue;
        }

        // user 及其它未知角色：按用户内容处理。
        let mut blocks = Vec::new();
        if !m.content.is_empty() {
            blocks.push(json!({ "type": "text", "text": &m.content }));
        }
        blocks.extend(m.images.iter().map(image_block));
        if !blocks.is_empty() {
            push_message(&mut out, "user", blocks);
        }
        i += 1;
    }

    // Anthropic 的第一条消息必须是 user。历史被裁剪/从 assistant 开始时补一句
    // 最小的 user，不要凭空编用户的话。
    if out.first().map_or(true, |m| m["role"] != "user") {
        out.insert(
            0,
            json!({ "role": "user", "content": [{ "type": "text", "text": "（继续）" }] }),
        );
    }
    out
}

fn system_prompt(messages: &[ChatMessage]) -> String {
    messages
        .iter()
        .filter(|m| m.role == "system")
        .map(|m| m.content.trim())
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join("\n\n")
}

fn tools_json_anthropic(tools: &[ToolSpec]) -> Value {
    Value::Array(
        tools
            .iter()
            .map(|t| {
                json!({
                    "name": t.name,
                    "description": t.description,
                    "input_schema": t.parameters,
                })
            })
            .collect(),
    )
}

/// 拼请求体。`stream` 决定流式/非流式；非流式的后台调用不带工具。
///
/// `include_thinking = false` 是降级重试专用的形状：不回传思考块，也不写顶层
/// `thinking`（即使档位是 Off）。正常路径一律走 `true`。
fn request_body_with(
    req: &ChatRequest<'_>,
    stream: bool,
    max_tokens: u32,
    include_thinking: bool,
) -> Value {
    let ids = tool_id_map(req.messages);
    let messages = convert_messages(req.messages, &ids, include_thinking);
    let mut body = json!({
        "model": req.model,
        "max_tokens": max_tokens,
        "messages": messages,
        "stream": stream,
    });
    let system = system_prompt(req.messages);
    if !system.is_empty() {
        body["system"] = json!(system);
    }
    // 推理等级只在适配器层翻译：`Auto` 什么都不写（让模型/服务商按默认走），
    // `Off` 发 `disabled`，其余按等级发预算。`budget_tokens` 必须 ≥1024 且
    // < max_tokens：显式设过输出上限时预算在它里面夹取，夹不下就不开思考，
    // 保持合法形状而不是硬塞一个会被拒绝的预算。
    if include_thinking {
        match req.thinking {
            ThinkingLevel::Auto => {}
            ThinkingLevel::Off => body["thinking"] = json!({ "type": "disabled" }),
            level => {
                if let Some(want) = thinking_budget(level) {
                    let budget = want.min(max_tokens.saturating_sub(1024));
                    if budget >= 1024 {
                        body["thinking"] =
                            json!({ "type": "enabled", "budget_tokens": budget });
                    }
                }
            }
        }
    }
    if stream
        && let Some(tools) = req.tools
        && !tools.is_empty()
    {
        body["tools"] = tools_json_anthropic(tools);
    }
    body
}

/// 正常路径的请求体（带回思考块）。
fn request_body(req: &ChatRequest<'_>, stream: bool, max_tokens: u32) -> Value {
    request_body_with(req, stream, max_tokens, true)
}

fn apply_usage(usage: &Value, stats: &mut GenStats, cache_usage: &CacheUsage) {
    let input = usage["input_tokens"].as_u64();
    // 缓存字段按服务商目录解析（协议默认就是 Anthropic 这两个顶层字段）。
    let cache_read = crate::provider::usage_number(usage, &cache_usage.read);
    let cache_write = crate::provider::usage_number(usage, &cache_usage.write);
    if input.is_some() || cache_read.is_some() || cache_write.is_some() {
        // Anthropic 的 `input_tokens` 不含缓存部分；成本总账和上下文占用都按
        // 「这次实际送进去的输入」算，所以三项相加。
        let total = input.unwrap_or(0) + cache_read.unwrap_or(0) + cache_write.unwrap_or(0);
        stats.prompt_tokens = Some(total);
        stats.context_tokens = Some(total);
    }
    if let Some(n) = cache_read {
        stats.cache_read_tokens = Some(n);
    }
    if let Some(n) = cache_write {
        stats.cache_write_tokens = Some(n);
    }
    if let Some(n) = usage["output_tokens"].as_u64() {
        stats.output_tokens = Some(n);
    }
}

fn apply_output_usage(usage: &Value, stats: &mut GenStats) {
    if let Some(n) = usage["output_tokens"].as_u64() {
        stats.output_tokens = Some(n);
    }
}

/// 流式状态机。
///
/// 抽成结构体是为了能离线喂 SSE 事件做测试——不需要连 Anthropic。
struct AnthropicStream {
    started: Instant,
    stats: GenStats,
    emitter: BlockEmitter,
    cache_usage: CacheUsage,
    calls: ToolCallAccumulator,
    tool_blocks: BTreeMap<u64, usize>,
    thinking_blocks: BTreeMap<u64, ThinkingBlock>,
    text: String,
    finish: FinishReason,
    finish_raw: Option<String>,
    chunks: usize,
}

impl AnthropicStream {
    fn new(cache_usage: CacheUsage) -> Self {
        Self {
            started: Instant::now(),
            stats: GenStats::default(),
            emitter: BlockEmitter::new(),
            cache_usage,
            calls: ToolCallAccumulator::new(),
            tool_blocks: BTreeMap::new(),
            thinking_blocks: BTreeMap::new(),
            text: String::new(),
            finish: FinishReason::Unknown,
            finish_raw: None,
            chunks: 0,
        }
    }

    fn touch_first_token(&mut self) {
        if self.stats.first_token_ms.is_none() {
            self.stats.first_token_ms =
                Some(self.started.elapsed().as_millis().max(1) as u64);
        }
    }

    fn handle(
        &mut self,
        event: &str,
        data: &str,
        sink: &mut (dyn FnMut(ContentEvent) + Send),
    ) -> Result<bool> {
        if data.trim().is_empty() {
            return Ok(false);
        }
        self.chunks += 1;
        let v: Value = serde_json::from_str(data).map_err(|e| {
            KivaiError::stream(
                format!("看不懂 Anthropic 返回的一段内容：{e}\n{data}"),
                self.text.clone(),
            )
        })?;

        match event {
            "message_start" => {
                apply_usage(
                    &v["message"]["usage"],
                    &mut self.stats,
                    &self.cache_usage,
                );
            }
            "content_block_start" => {
                let index = v["index"].as_u64().unwrap_or(0);
                let block = &v["content_block"];
                match block["type"].as_str().unwrap_or_default() {
                    "text" => {
                        if let Some(piece) = block["text"].as_str()
                            && !piece.is_empty()
                        {
                            self.touch_first_token();
                            self.text.push_str(piece);
                            self.emitter.text(piece, sink);
                        }
                    }
                    "thinking" => {
                        self.thinking_blocks.entry(index).or_default();
                        if let Some(piece) = block["thinking"].as_str()
                            && !piece.is_empty()
                        {
                            self.touch_first_token();
                            self.thinking_blocks
                                .entry(index)
                                .or_default()
                                .text
                                .push_str(piece);
                            self.emitter.thinking(piece, sink);
                        }
                    }
                    "redacted_thinking" => {
                        let data = block["data"].as_str().unwrap_or_default().to_string();
                        if !data.is_empty() {
                            self.thinking_blocks.insert(
                                index,
                                ThinkingBlock {
                                    text: String::new(),
                                    signature: Some(data),
                                    redacted: true,
                                },
                            );
                        }
                    }
                    "tool_use" => {
                        let id = block["id"].as_str().unwrap_or_default().to_string();
                        let name = block["name"].as_str().unwrap_or_default().to_string();
                        if name.is_empty() {
                            return Ok(false);
                        }
                        self.touch_first_token();
                        let initial = initial_input(block);
                        let block_index = self.emitter.tool_block(sink);
                        self.tool_blocks.insert(index, block_index);
                        sink(ContentEvent::ToolCallStart {
                            index: block_index,
                            id: id.clone(),
                            name: name.clone(),
                        });
                        let chunk = self.calls.push_delta_tracked(
                            Some(index),
                            Some(id.as_str()),
                            Some(name.as_str()),
                            initial.as_deref(),
                        );
                        if let Some(args) = chunk.arguments.as_deref()
                            && !args.is_empty()
                        {
                            sink(ContentEvent::ToolCallDelta {
                                index: block_index,
                                text: args.to_string(),
                            });
                        }
                    }
                    _ => {}
                }
            }
            "content_block_delta" => {
                let index = v["index"].as_u64().unwrap_or(0);
                let delta = &v["delta"];
                match delta["type"].as_str().unwrap_or_default() {
                    "text_delta" => {
                        if let Some(piece) = delta["text"].as_str()
                            && !piece.is_empty()
                        {
                            self.touch_first_token();
                            self.text.push_str(piece);
                            self.emitter.text(piece, sink);
                        }
                    }
                    "thinking_delta" => {
                        if let Some(piece) = delta["thinking"].as_str()
                            && !piece.is_empty()
                        {
                            self.touch_first_token();
                            self.thinking_blocks
                                .entry(index)
                                .or_default()
                                .text
                                .push_str(piece);
                            self.emitter.thinking(piece, sink);
                        }
                    }
                    "signature_delta" => {
                        if let Some(sig) = delta["signature"].as_str()
                            && !sig.is_empty()
                        {
                            self.thinking_blocks
                                .entry(index)
                                .or_default()
                                .signature = Some(sig.to_string());
                        }
                    }
                    "input_json_delta" => {
                        if let Some(piece) = delta["partial_json"].as_str()
                            && !piece.is_empty()
                        {
                            self.touch_first_token();
                            let chunk = self.calls.push_delta_tracked(
                                Some(index),
                                None,
                                None,
                                Some(piece),
                            );
                            if let Some(block_index) = self.tool_blocks.get(&chunk.index).copied() {
                                sink(ContentEvent::ToolCallDelta {
                                    index: block_index,
                                    text: piece.to_string(),
                                });
                            }
                        }
                    }
                    _ => {}
                }
            }
            "content_block_stop" => {
                self.emitter.close(sink);
            }
            "message_delta" => {
                if let Some(reason) = v["delta"]["stop_reason"].as_str()
                    && !reason.is_empty()
                {
                    self.finish = finish_reason(reason);
                    self.finish_raw = Some(reason.to_string());
                }
                apply_output_usage(&v["usage"], &mut self.stats);
            }
            "message_stop" => return Ok(true),
            "ping" => {}
            "error" => {
                let err = v["error"]["message"]
                    .as_str()
                    .map(str::to_string)
                    .unwrap_or_else(|| v["error"].to_string());
                return Err(KivaiError::stream_kind(
                    format!("模型报错：{err}"),
                    self.text.clone(),
                    classify_stream_failure(&err),
                ));
            }
            _ => {}
        }
        Ok(false)
    }

    fn into_outcome(
        mut self,
        sink: &mut (dyn FnMut(ContentEvent) + Send),
        cancelled: bool,
    ) -> Result<ChatOutcome> {
        self.emitter.finish(sink);
        self.stats.duration_ms = self.started.elapsed().as_millis().max(1) as u64;
        if let Some(n) = self.stats.output_tokens {
            let secs = self.started.elapsed().as_secs_f64();
            if secs > 0.0 {
                self.stats.tokens_per_sec = Some(n as f64 / secs);
            }
        }

        // 工具收口：先补 ToolCallEnd，再交 canonical 列表。
        let mut tool_calls = Vec::new();
        for (slot, call) in self.calls.finish_with_index() {
            if let Some(block) = self.tool_blocks.get(&slot) {
                sink(ContentEvent::ToolCallEnd {
                    index: *block,
                    id: call.id.clone(),
                    name: call.name.clone(),
                    arguments: call.arguments.clone(),
                });
            }
            tool_calls.push(call);
        }

        let thinking: Vec<ThinkingBlock> = self.thinking_blocks.into_values().collect();
        let has_visible_thinking = thinking
            .iter()
            .any(|b| !b.redacted && !b.text.trim().is_empty());
        if self.text.is_empty()
            && !has_visible_thinking
            && tool_calls.is_empty()
            && !cancelled
        {
            return fail(format!(
                "模型一个字都没返回（收到 {} 个事件）。\
                 如果这是 Anthropic 官方接口，确认 Key 有效、额度够用、模型名正确；\
                 如果用的是代理，确认它把 `messages` 流原样透传。",
                self.chunks
            ));
        }

        Ok(ChatOutcome {
            text: self.text,
            thinking: if thinking.is_empty() {
                None
            } else {
                Some(thinking)
            },
            stats: self.stats,
            finish: self.finish,
            finish_raw: self.finish_raw,
            tool_calls,
        })
    }
}

/// `content_block_start` 里 tool_use 的初始 `input`。
///
/// Anthropic 通常给 `input: {}`，真正的参数随后用 `input_json_delta` 拼。空对象
/// 不能当初始参数喂进去，否则会拼出 `{}{...}` 这种非法 JSON；只有非空对象/
/// 非对象值才收。
fn initial_input(block: &Value) -> Option<String> {
    match block.get("input")? {
        Value::Object(map) if map.is_empty() => None,
        Value::Null => None,
        v => Some(v.to_string()),
    }
}

pub async fn chat_stream(
    client: &reqwest::Client,
    req: ChatRequest<'_>,
    sink: &mut (dyn FnMut(ContentEvent) + Send),
    notice: &mut (dyn FnMut(&str) + Send),
    cancel: CancellationToken,
) -> Result<ChatOutcome> {
    if cancel.is_cancelled() {
        return fail("已中断。");
    }

    let url = v1_path(req.base_url, "messages");
    let max_tokens = max_tokens_for(req.thinking, req.max_tokens);
    let body = request_body(&req, true, max_tokens);

    // 握手阶段：服务商说思考块/签名形状不对时，用同一份 canonical 消息、这次
    // 不回传任何思考块（也不写顶层 `thinking`）重发一次。回放集合与预算不变。
    let resp = tokio::select! {
        biased;
        _ = cancel.cancelled() => return fail("已中断。"),
        r = crate::provider::shape::handshake_with_fallback(
            &body,
            |hint| match hint {
                crate::provider::shape::ShapeHint::Thinking => {
                    let fallback = request_body_with(&req, true, max_tokens, false);
                    (fallback != body).then_some(fallback)
                }
                _ => None,
            },
            |b| auth(client.post(&url), req.api_key).json(b),
            notice,
            "发起对话",
            &url,
            &cancel,
        ) => r?,
    };

    let mut stream = resp.bytes_stream().eventsource();
    let cache_usage =
        crate::provider_catalog::cache_usage_for(crate::domain::Protocol::Anthropic, req.base_url);
    let mut state = AnthropicStream::new(cache_usage);

    loop {
        let ev = tokio::select! {
            biased;
            _ = cancel.cancelled() => break,
            ev = stream.next() => ev,
        };
        let Some(ev) = ev else { break };
        let ev = ev.map_err(|e| {
            KivaiError::stream(format!("读取模型的返回流失败：{e}"), state.text.clone())
        })?;
        if ev.data.trim() == "[DONE]" {
            break;
        }
        if state.handle(&ev.event, &ev.data, sink)? {
            break;
        }
    }

    state.into_outcome(sink, cancel.is_cancelled())
}

/// 非流式响应里的正文（只取 text 块；thinking 不进后台整理的正文）。
fn text_from_content(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Array(items) => items
            .iter()
            .filter(|b| b["type"] == "text")
            .filter_map(|b| b["text"].as_str())
            .collect::<Vec<_>>()
            .join(""),
        _ => String::new(),
    }
}

pub async fn complete_checked(
    client: &reqwest::Client,
    base_url: &str,
    api_key: Option<&str>,
    model: &str,
    messages: &[ChatMessage],
    opts: crate::provider::CompleteOptions,
) -> Result<crate::provider::CompleteOutcome> {
    let url = v1_path(base_url, "messages");
    let req = ChatRequest {
        base_url,
        api_key,
        model,
        messages,
        thinking: ThinkingLevel::Auto,
        tools: None,
        context_window: None,
        max_tokens: opts.max_tokens,
    };
    let body = request_body(&req, false, opts.max_tokens.unwrap_or(DEFAULT_MAX_TOKENS));

    let resp = auth(client.post(&url), api_key)
        .json(&body)
        .send()
        .await
        .map_err(|e| http_err(e, "后台整理记忆", &url))?;
    let v = json_response(resp, &url, "后台整理记忆").await?;
    if let Some(err) = api_error(&v) {
        return fail(format!("模型报错：{err}"));
    }

    let text = text_from_content(&v["content"]);
    let finish = v["stop_reason"]
        .as_str()
        .map(finish_reason)
        .unwrap_or_default();
    Ok(crate::provider::CompleteOutcome { text, finish })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::{ImagePart, ToolCall};

    fn msg(role: &str, content: &str) -> ChatMessage {
        ChatMessage {
            role: role.into(),
            content: content.into(),
            images: Vec::new(),
            tool_calls: None,
            tool_call_id: None,
            thinking: None,
        }
    }

    fn req<'a>(messages: &'a [ChatMessage]) -> ChatRequest<'a> {
        ChatRequest {
            base_url: "https://api.anthropic.com",
            api_key: Some("test-key"),
            model: "claude-test",
            messages,
            thinking: ThinkingLevel::Auto,
            tools: None,
            context_window: None,
            max_tokens: None,
        }
    }

    fn body(messages: &[ChatMessage]) -> Value {
        request_body(&req(messages), true, DEFAULT_MAX_TOKENS)
    }

    fn feed(events: &[(&str, &str)]) -> (ChatOutcome, Vec<ContentEvent>) {
        let mut state =
            AnthropicStream::new(CacheUsage::protocol_default(crate::domain::Protocol::Anthropic));
        let mut out = Vec::new();
        {
            let mut sink = |ev: ContentEvent| out.push(ev);
            for (event, data) in events {
                if state.handle(event, data, &mut sink).unwrap() {
                    break;
                }
            }
            let outcome = state.into_outcome(&mut sink, false).unwrap();
            (outcome, out)
        }
    }

    #[test]
    fn sibling_openai_base_only_strips_anthropic_segment() {
        assert_eq!(
            sibling_openai_base("https://api.deepseek.com/anthropic").as_deref(),
            Some("https://api.deepseek.com")
        );
        assert_eq!(
            sibling_openai_base("https://api.deepseek.com/anthropic/v1").as_deref(),
            Some("https://api.deepseek.com/v1")
        );
        assert_eq!(sibling_openai_base("https://api.anthropic.com"), None);
        assert_eq!(sibling_openai_base("https://proxy.example.com/v1"), None);
    }

    /// 第三方 Anthropic 兼容层列不出模型时，回退到同服务商的 OpenAI 模型清单；
    /// 对话协议仍然是 Anthropic。
    #[tokio::test]
    async fn list_models_falls_back_to_sibling_openai_api() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let mut requests = Vec::new();
            for i in 0..2 {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut buf = [0u8; 4096];
                let n = socket.read(&mut buf).await.unwrap();
                requests.push(String::from_utf8_lossy(&buf[..n]).to_string());
                let (status, reason, body) = if i == 0 {
                    // Anthropic 兼容层没实现列模型。
                    (
                        404,
                        "Not Found",
                        r#"{"type":"error","error":{"type":"not_found_error","message":"Not Found"}}"#,
                    )
                } else {
                    (
                        200,
                        "OK",
                        r#"{"data":[{"id":"deepseek-chat"},{"id":"deepseek-reasoner"}]}"#,
                    )
                };
                let head = format!(
                    "HTTP/1.1 {status} {reason}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                    body.len()
                );
                socket.write_all(head.as_bytes()).await.unwrap();
                socket.write_all(body.as_bytes()).await.unwrap();
            }
            requests
        });

        let client = reqwest::Client::new();
        let base = format!("http://{addr}/anthropic");
        let models = list_models(&client, &base, Some("sk-test")).await.unwrap();
        let ids: Vec<&str> = models.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids, vec!["deepseek-chat", "deepseek-reasoner"]);

        let requests = server.await.unwrap();
        assert!(requests[0].starts_with("GET /anthropic/v1/models"));
        assert!(
            requests[1].starts_with("GET /v1/models"),
            "回退地址拼错了：{}",
            requests[1]
        );
        // 回退请求走 OpenAI 兼容的 Bearer，而不是 x-api-key。
        assert!(
            requests[1]
                .to_ascii_lowercase()
                .contains("authorization: bearer sk-test"),
            "回退请求没带 Bearer：{}",
            requests[1]
        );
    }

    #[test]
    fn body_extracts_all_system_messages_to_top_level() {
        let messages = vec![
            msg("system", "系统一"),
            msg("system", "系统二"),
            msg("user", "你好"),
        ];
        let v = body(&messages);
        assert_eq!(v["system"], "系统一\n\n系统二");
        assert_eq!(v["messages"][0]["role"], "user");
        assert!(
            v["messages"]
                .as_array()
                .unwrap()
                .iter()
                .all(|m| m["role"] != "system")
        );
    }

    /// 摘要消息在 messages[1]：和 system prompt 一起按原顺序提到顶层 system，
    /// 不会留在对话消息里变成第二条 system。
    #[test]
    fn body_hides_the_summary_system_message_from_messages() {
        let messages = vec![
            msg("system", "系统提示"),
            msg("system", "会话摘要"),
            msg("user", "继续"),
        ];
        let v = body(&messages);
        assert_eq!(v["system"], "系统提示\n\n会话摘要");
        let wire = v["messages"].as_array().unwrap();
        assert_eq!(wire.len(), 1);
        assert_eq!(wire[0]["role"], "user");
        assert!(wire[0].to_string().contains("继续"));
    }

    #[test]
    fn body_maps_images_to_base64_source() {
        let mut m = msg("user", "看看这个");
        m.images = vec![ImagePart {
            mime: "image/png".into(),
            data: "QUJD".into(),
        }];
        let v = body(&[m]);
        let content = v["messages"][0]["content"].as_array().unwrap();
        assert_eq!(content[0]["type"], "text");
        assert_eq!(content[1]["type"], "image");
        assert_eq!(content[1]["source"]["type"], "base64");
        assert_eq!(content[1]["source"]["media_type"], "image/png");
        assert_eq!(content[1]["source"]["data"], "QUJD");
    }

    #[test]
    fn body_maps_tool_call_to_tool_use_with_parsed_input() {
        let mut assistant = msg("assistant", "");
        assistant.tool_calls = Some(vec![ToolCall {
            id: "call.1".into(),
            name: "kivai_read_file".into(),
            arguments: r#"{"path":"a.txt"}"#.into(),
        }]);
        let v = body(&[msg("user", "读文件"), assistant]);
        let blocks = v["messages"][1]["content"].as_array().unwrap();
        assert_eq!(blocks[0]["type"], "tool_use");
        // Anthropic 只认 [A-Za-z0-9_-]，点号要换掉。
        assert_eq!(blocks[0]["id"], "call_1");
        assert_eq!(blocks[0]["name"], "kivai_read_file");
        assert_eq!(blocks[0]["input"]["path"], "a.txt");
        // 没给结果时补一条 tool_result，保证 tool_use 成对。
        assert_eq!(v["messages"][2]["role"], "user");
        assert_eq!(v["messages"][2]["content"][0]["type"], "tool_result");
        assert_eq!(v["messages"][2]["content"][0]["content"], MISSING_TOOL_RESULT);
    }

    #[test]
    fn body_groups_consecutive_tool_results_into_one_user_message() {
        let mut assistant = msg("assistant", "");
        assistant.tool_calls = Some(vec![
            ToolCall {
                id: "call_1".into(),
                name: "a".into(),
                arguments: "{}".into(),
            },
            ToolCall {
                id: "call_2".into(),
                name: "b".into(),
                arguments: "{}".into(),
            },
        ]);
        let mut t1 = msg("tool", "结果一");
        t1.tool_call_id = Some("call_1".into());
        let mut t2 = msg("tool", "结果二");
        t2.tool_call_id = Some("call_2".into());
        let v = body(&[msg("user", "做两件事"), assistant, t1, t2]);
        let messages = v["messages"].as_array().unwrap();
        assert_eq!(messages.len(), 3, "user → assistant → 一条合并的 tool_result：{v}");
        let results = messages[2]["content"].as_array().unwrap();
        assert_eq!(results.len(), 2);
        assert_eq!(results[0]["tool_use_id"], "call_1");
        assert_eq!(results[1]["tool_use_id"], "call_2");
    }

    #[test]
    fn body_synthesizes_missing_tool_results_for_orphan_calls() {
        let mut assistant = msg("assistant", "");
        assistant.tool_calls = Some(vec![ToolCall {
            id: "call_1".into(),
            name: "a".into(),
            arguments: "{}".into(),
        }]);
        let v = body(&[msg("user", "开始"), assistant]);
        let last = v["messages"].as_array().unwrap().last().unwrap();
        assert_eq!(last["role"], "user");
        assert_eq!(last["content"][0]["type"], "tool_result");
        assert_eq!(last["content"][0]["tool_use_id"], "call_1");
    }

    #[test]
    fn body_downgrades_orphan_tool_result_to_text() {
        let mut t = msg("tool", "没有对应调用");
        t.tool_call_id = Some("missing".into());
        let v = body(&[msg("user", "开始"), t]);
        // 降级成文本后和上一条 user 合并，不会出现悬空的 tool_result。
        let blocks = v["messages"][0]["content"].as_array().unwrap();
        assert!(blocks.iter().all(|b| b["type"] != "tool_result"));
        assert!(
            blocks
                .iter()
                .any(|b| b["text"].as_str().map_or(false, |s| s.contains("没有对应调用")))
        );
    }

    #[test]
    fn body_uses_requested_max_tokens() {
        let messages = vec![msg("user", "hi")];
        let v = request_body(&req(&messages), true, 1234);
        assert_eq!(v["max_tokens"], 1234);
        let v = request_body(&req(&messages), true, DEFAULT_MAX_TOKENS);
        assert_eq!(v["max_tokens"], 8192);
    }

    /// 会话档位「关闭」才写 `thinking.type = disabled`；「自动」必须完全不出现。
    ///
    /// 后者尤其重要：部分老模型/第三方兼容层不认这个键，自动档多发一次就会让
    /// 本来能用的模型报 400。
    #[test]
    fn thinking_off_sends_disabled_and_auto_omits() {
        let messages = vec![msg("user", "hi")];
        let mut r = req(&messages);
        r.thinking = ThinkingLevel::Off;
        let v = request_body(&r, true, DEFAULT_MAX_TOKENS);
        assert_eq!(v["thinking"]["type"], "disabled");

        let r = req(&messages);
        let v = request_body(&r, true, DEFAULT_MAX_TOKENS);
        assert!(v.get("thinking").is_none(), "自动档不该出现 thinking：{v}");
    }

    #[test]
    fn body_omits_unsigned_thinking_but_keeps_redacted() {
        let mut assistant = msg("assistant", "");
        assistant.thinking = Some(vec![ThinkingBlock::text("没签名的推理")]);
        let v = body(&[msg("user", "hi"), assistant]);
        // assistant 没有正文、没有工具、没有可回传的签名块 → 整条被跳过；
        // 只剩用户消息，不会把没签名的推理塞进请求。
        assert_eq!(v["messages"].as_array().unwrap().len(), 1);
        assert!(
            v["messages"]
                .as_array()
                .unwrap()
                .iter()
                .flat_map(|m| m["content"].as_array().unwrap())
                .all(|b| b["type"] != "thinking")
        );

        let mut assistant = msg("assistant", "");
        assistant.thinking = Some(vec![ThinkingBlock {
            text: String::new(),
            signature: Some("opaque-data".into()),
            redacted: true,
        }]);
        let v = body(&[msg("user", "hi"), assistant]);
        let block = &v["messages"][1]["content"][0];
        assert_eq!(block["type"], "redacted_thinking");
        assert_eq!(block["data"], "opaque-data");
    }

    #[test]
    fn body_keeps_signed_thinking_and_text_in_order() {
        let mut assistant = msg("assistant", "答案");
        assistant.thinking = Some(vec![ThinkingBlock {
            text: "推理".into(),
            signature: Some("sig".into()),
            redacted: false,
        }]);
        let v = body(&[msg("user", "hi"), assistant]);
        let blocks = v["messages"][1]["content"].as_array().unwrap();
        assert_eq!(blocks[0]["type"], "thinking");
        assert_eq!(blocks[0]["thinking"], "推理");
        assert_eq!(blocks[0]["signature"], "sig");
        assert_eq!(blocks[1]["type"], "text");
    }

    /// 降级重试的请求体：不回传思考块，也不写顶层 `thinking`（哪怕档位是 Off）。
    /// 这是「服务商拒绝思考形状」时唯一的修复手段，不能靠删回放。
    #[test]
    fn fallback_body_drops_thinking_blocks_and_the_top_level_field() {
        for level in [
            ThinkingLevel::Auto,
            ThinkingLevel::Off,
            ThinkingLevel::Minimal,
            ThinkingLevel::Low,
            ThinkingLevel::Medium,
            ThinkingLevel::High,
        ] {
            let mut assistant = msg("assistant", "答案");
            assistant.thinking = Some(vec![ThinkingBlock {
                text: "推理".into(),
                signature: Some("sig".into()),
                redacted: false,
            }]);
            let messages = vec![msg("user", "hi"), assistant];
            let mut r = req(&messages);
            r.thinking = level;

            let normal = request_body_with(&r, true, DEFAULT_MAX_TOKENS, true);
            let fallback = request_body_with(&r, true, DEFAULT_MAX_TOKENS, false);
            let blocks = fallback["messages"][1]["content"].as_array().unwrap();
            assert!(
                blocks
                    .iter()
                    .all(|b| b["type"] != "thinking" && b["type"] != "redacted_thinking"),
                "{level:?}：{fallback}"
            );
            assert!(fallback.get("thinking").is_none(), "{level:?}：{fallback}");
            if level == ThinkingLevel::Off {
                assert_eq!(normal["thinking"]["type"], "disabled");
            }
            if thinking_budget(level).is_some() {
                assert_eq!(normal["thinking"]["type"], "enabled", "{level:?}");
                assert!(
                    normal["thinking"]["budget_tokens"].as_u64().unwrap() >= 1024,
                    "{level:?}：{normal}"
                );
            }
            assert_ne!(normal, fallback, "{level:?}");
        }
    }

    /// 没有思考块、档位是 Auto 时，降级体和正常体一模一样——这种 400 不该重发。
    #[test]
    fn fallback_body_without_thinking_is_identical() {
        let messages = vec![msg("user", "hi"), msg("assistant", "答案")];
        let r = req(&messages);
        assert_eq!(
            request_body(&r, true, DEFAULT_MAX_TOKENS),
            request_body_with(&r, true, DEFAULT_MAX_TOKENS, false)
        );
    }

    /// 推理等级 → Anthropic 预算；`max_tokens` 未被显式设置时按预算抬高，
    /// 显式设过就尊重用户上限并把预算夹进去。
    #[test]
    fn thinking_levels_become_budgets_and_fit_the_cap() {
        let messages = vec![msg("user", "hi")];
        let mut r = req(&messages);

        for (level, want) in [
            (ThinkingLevel::Minimal, 1024),
            (ThinkingLevel::Low, 2048),
            (ThinkingLevel::Medium, 8192),
            (ThinkingLevel::High, 16384),
        ] {
            r.thinking = level;
            let max = max_tokens_for(level, None);
            assert!(max > want, "{level:?} 的 max_tokens 必须大于预算");
            let v = request_body(&r, true, max);
            assert_eq!(v["thinking"]["type"], "enabled", "{level:?}");
            assert_eq!(v["thinking"]["budget_tokens"], want, "{level:?}");
            assert_eq!(v["max_tokens"], max, "{level:?}");
        }

        // 没设输出上限时，Auto/Off 的默认值和今天一样。
        assert_eq!(max_tokens_for(ThinkingLevel::Auto, None), DEFAULT_MAX_TOKENS);
        assert_eq!(max_tokens_for(ThinkingLevel::Off, Some(1234)), 1234);

        // 显式设过上限：max_tokens 不动，预算夹到 `上限 - 1024`。
        r.thinking = ThinkingLevel::High;
        let max = max_tokens_for(ThinkingLevel::High, Some(4096));
        assert_eq!(max, 4096);
        let v = request_body(&r, true, max);
        assert_eq!(v["max_tokens"], 4096);
        assert_eq!(v["thinking"]["budget_tokens"], 3072);

        // 上限小到连最小预算都放不下：不发 thinking，请求形状保持合法。
        r.thinking = ThinkingLevel::Minimal;
        let v = request_body(&r, true, max_tokens_for(ThinkingLevel::Minimal, Some(1024)));
        assert!(v.get("thinking").is_none(), "{v}");
    }

    #[test]
    fn body_puts_tools_in_anthropic_shape() {
        let messages = vec![msg("user", "hi")];
        let tools = vec![ToolSpec {
            name: "kivai_list_dir".into(),
            description: "列目录".into(),
            parameters: json!({ "type": "object" }),
        }];
        let mut r = req(&messages);
        r.tools = Some(&tools);
        let v = request_body(&r, true, 8192);
        assert_eq!(v["tools"][0]["name"], "kivai_list_dir");
        assert_eq!(v["tools"][0]["input_schema"]["type"], "object");
    }

    #[test]
    fn sse_text_block_emits_start_delta_end() {
        let (out, events) = feed(&[
            (
                "message_start",
                r#"{"type":"message_start","message":{"usage":{"input_tokens":10,"cache_read_input_tokens":2,"cache_creation_input_tokens":3}}}"#,
            ),
            (
                "content_block_start",
                r#"{"index":0,"content_block":{"type":"text","text":""}}"#,
            ),
            (
                "content_block_delta",
                r#"{"index":0,"delta":{"type":"text_delta","text":"你好"}}"#,
            ),
            ("content_block_stop", r#"{"index":0}"#),
            (
                "message_delta",
                r#"{"delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":5}}"#,
            ),
            ("message_stop", r#"{}"#),
        ]);
        assert_eq!(out.text, "你好");
        assert_eq!(out.finish, FinishReason::Stop);
        assert_eq!(out.finish_raw.as_deref(), Some("end_turn"));
        assert_eq!(out.stats.prompt_tokens, Some(15));
        assert_eq!(out.stats.context_tokens, Some(15));
        assert_eq!(out.stats.cache_read_tokens, Some(2));
        assert_eq!(out.stats.cache_write_tokens, Some(3));
        assert_eq!(out.stats.output_tokens, Some(5));
        assert!(matches!(events[0], ContentEvent::TextStart { index: 0 }));
        assert!(matches!(
            events.last(),
            Some(ContentEvent::TextEnd { index: 0, .. })
        ));
    }

    #[test]
    fn sse_multiple_text_blocks_are_separate_segments() {
        let (out, events) = feed(&[
            (
                "content_block_start",
                r#"{"index":0,"content_block":{"type":"text","text":"第一段"}}"#,
            ),
            ("content_block_stop", r#"{"index":0}"#),
            (
                "content_block_start",
                r#"{"index":1,"content_block":{"type":"text","text":"第二段"}}"#,
            ),
            ("content_block_stop", r#"{"index":1}"#),
            (
                "message_delta",
                r#"{"delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":1}}"#,
            ),
        ]);
        assert_eq!(out.text, "第一段第二段");
        let starts: Vec<_> = events
            .iter()
            .filter_map(|e| match e {
                ContentEvent::TextStart { index } => Some(*index),
                _ => None,
            })
            .collect();
        assert_eq!(starts, vec![0, 1]);
    }

    #[test]
    fn sse_tool_use_accumulates_partial_json() {
        let (out, events) = feed(&[
            (
                "content_block_start",
                r#"{"index":1,"content_block":{"type":"tool_use","id":"toolu_1","name":"kivai_read_file","input":{}}}"#,
            ),
            (
                "content_block_delta",
                r#"{"index":1,"delta":{"type":"input_json_delta","partial_json":"{\"path\":"}}"#,
            ),
            (
                "content_block_delta",
                r#"{"index":1,"delta":{"type":"input_json_delta","partial_json":"\"a.txt\"}"}}"#,
            ),
            ("content_block_stop", r#"{"index":1}"#),
            (
                "message_delta",
                r#"{"delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":3}}"#,
            ),
            ("message_stop", r#"{}"#),
        ]);
        assert_eq!(out.tool_calls.len(), 1);
        assert_eq!(out.tool_calls[0].id, "toolu_1");
        assert_eq!(out.tool_calls[0].name, "kivai_read_file");
        assert_eq!(out.tool_calls[0].arguments, r#"{"path":"a.txt"}"#);
        assert_eq!(out.finish, FinishReason::ToolCall);
        assert!(events.iter().any(|e| matches!(
            e,
            ContentEvent::ToolCallStart { id, name, .. } if id == "toolu_1" && name == "kivai_read_file"
        )));
        assert!(matches!(
            events.last(),
            Some(ContentEvent::ToolCallEnd { id, .. }) if id == "toolu_1"
        ));
    }

    #[test]
    fn sse_thinking_delta_and_signature_become_one_block() {
        let (out, _) = feed(&[
            (
                "content_block_start",
                r#"{"index":0,"content_block":{"type":"thinking","thinking":""}}"#,
            ),
            (
                "content_block_delta",
                r#"{"index":0,"delta":{"type":"thinking_delta","thinking":"先想一下"}}"#,
            ),
            (
                "content_block_delta",
                r#"{"index":0,"delta":{"type":"signature_delta","signature":"sig-abc"}}"#,
            ),
            ("content_block_stop", r#"{"index":0}"#),
            (
                "content_block_start",
                r#"{"index":1,"content_block":{"type":"text","text":"答案"}}"#,
            ),
            (
                "message_delta",
                r#"{"delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":2}}"#,
            ),
        ]);
        let blocks = out.thinking.as_ref().unwrap();
        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0].text, "先想一下");
        assert_eq!(blocks[0].signature.as_deref(), Some("sig-abc"));
        assert!(!blocks[0].redacted);
        assert_eq!(out.thinking_text(), "先想一下");
        assert_eq!(out.text, "答案");
    }

    #[test]
    fn sse_redacted_thinking_is_preserved() {
        let (out, _) = feed(&[
            (
                "content_block_start",
                r#"{"index":0,"content_block":{"type":"redacted_thinking","data":"opaque"}}"#,
            ),
            ("content_block_stop", r#"{"index":0}"#),
            (
                "content_block_start",
                r#"{"index":1,"content_block":{"type":"text","text":"答案"}}"#,
            ),
            ("message_delta", r#"{"delta":{"stop_reason":"end_turn"}}"#),
        ]);
        let blocks = out.thinking.as_ref().unwrap();
        assert_eq!(blocks.len(), 1);
        assert!(blocks[0].redacted);
        assert_eq!(blocks[0].signature.as_deref(), Some("opaque"));
        assert_eq!(blocks[0].text, "");
    }

    #[test]
    fn sse_stop_reasons_map_to_finish_reason() {
        assert_eq!(finish_reason("end_turn"), FinishReason::Stop);
        assert_eq!(finish_reason("stop_sequence"), FinishReason::Stop);
        assert_eq!(finish_reason("max_tokens"), FinishReason::Length);
        assert_eq!(finish_reason("tool_use"), FinishReason::ToolCall);
        assert_eq!(finish_reason("refusal"), FinishReason::ContentFilter);
        assert_eq!(finish_reason("pause_turn"), FinishReason::Other);
        assert_eq!(finish_reason("something_new"), FinishReason::Other);
    }

    #[test]
    fn sse_error_event_is_a_stream_error() {
        let mut state =
            AnthropicStream::new(CacheUsage::protocol_default(crate::domain::Protocol::Anthropic));
        let mut sink = |_ev: ContentEvent| {};
        let err = state
            .handle(
                "error",
                r#"{"type":"error","error":{"type":"overloaded_error","message":"Overloaded"}}"#,
                &mut sink,
            )
            .unwrap_err();
        assert!(err.to_string().contains("Overloaded"), "{err}");
    }

    #[test]
    fn non_stream_text_only_takes_text_blocks() {
        let v = json!({
            "content": [
                {"type": "thinking", "thinking": "推理"},
                {"type": "text", "text": "正文一"},
                {"type": "text", "text": "正文二"}
            ]
        });
        assert_eq!(text_from_content(&v["content"]), "正文一正文二");
        assert_eq!(text_from_content(&json!("纯字符串")), "纯字符串");
    }
}
