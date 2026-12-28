//! OpenAI Responses API 适配器。
//!
//! 与 Chat Completions 的区别不是「多一层包装」，而是整套 wire 形状都不同：
//! `input` 是有序项数组（message / reasoning / function_call / function_call_output），
//! 事件流按 `output_index` 分槽，工具调用的配对键是 `call_id` 而不是项 `id`。
//!
//! 口径（2026-12-02 定）：
//!
//! - **无状态**：始终 `store: false`，整段历史重编码，不用 `previous_response_id`。
//!   服务端不保存会话，Kivai 的本地可编辑历史才是唯一事实来源。
//! - **推理回传**：带 `include: ["reasoning.encrypted_content"]`；只有签名里确实是
//!   完整的 ReasoningItem（含非空加密内容）才回放，别的协议的签名一律跳过。
//! - **配对键**：canonical `ToolCall.id` 用响应的 `call_id`，`function_call_output`
//!   也用它，两者必须逐字一致；项 `id` 是服务端标识，回放时省略。
//! - **思考档位**：Auto 不写 `reasoning`（与服务商默认一致）；Off 写 `effort: "none"`；
//!   其余档位写 `effort` + `summary: "auto"`。服务商不认时由形状降级去掉一次。
//!
//! 已知限制：历史只存思考纯文本，跨轮没有推理签名，所以 Responses 的推理项
//! 只在同一轮工具循环里完整回放；跨轮回放被服务端拒绝时，`ResponsesReplay`
//! 降级会去掉 reasoning 回放重试一次。

use crate::domain::{
    CacheUsage, ChatMessage, ContentEvent, FinishReason, GenStats, ThinkingBlock, ThinkingLevel,
    ToolSpec,
};
use crate::error::{fail, KivaiError, Result};
use crate::provider::{
    BlockEmitter, ChatOutcome, ChatRequest, ToolCallAccumulator, api_error, classify_stream_failure,
    json_response, send_with_retry, v1_path,
};
use eventsource_stream::Eventsource;
use futures_util::StreamExt;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::time::Instant;
use tokio_util::sync::CancellationToken;

const MISSING_TOOL_RESULT: &str = "[tool result unavailable]";
/// Responses 的 `call_id` 长度上限（1–64）。
const CALL_ID_MAX: usize = 64;
const MIN_OUTPUT_TOKENS: u32 = 16;

/// 翻译 wire 消息时的开关。正常路径一律补全配对、回放推理项。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct WireOptions {
    /// 补全工具调用与结果的配对（正常历史输出逐字节不变）。
    repair_tool_pairing: bool,
    /// 回放 assistant 思考块里的 ReasoningItem（形状降级时可关）。
    include_reasoning: bool,
    /// 严格输入模式：system 消息改放顶层 `instructions`，不留在 `input` 数组里。
    /// 有的严格实现只接受 user/assistant 输入项，见到 system 会整条 400。
    system_as_instructions: bool,
}

impl Default for WireOptions {
    fn default() -> Self {
        Self {
            repair_tool_pairing: true,
            include_reasoning: true,
            system_as_instructions: false,
        }
    }
}

/// 请求体里可选参数组的开关。服务商不认这些参数时整组去掉重试一次；
/// **`store: false` 不在可降级项里**——去掉它等于默认让服务端保存。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct BodyOptions {
    reasoning: bool,
    include_encrypted: bool,
    max_output_tokens: bool,
}

/// 和 Chat Completions 一样的 Bearer 鉴权；Key 为空时不加头。
fn auth(req: reqwest::RequestBuilder, api_key: Option<&str>) -> reqwest::RequestBuilder {
    match api_key {
        Some(k) if !k.trim().is_empty() => req.bearer_auth(k.trim()),
        _ => req,
    }
}

/// Responses 的工具声明是**扁平**的，和 Chat Completions 那层
/// `{type:"function", function:{…}}` 不一样，不能复用 `provider::tools_json`。
fn responses_tools_json(tools: &[ToolSpec]) -> Value {
    Value::Array(
        tools
            .iter()
            .map(|t| {
                json!({
                    "type": "function",
                    "name": t.name,
                    "description": t.description,
                    "parameters": t.parameters,
                })
            })
            .collect(),
    )
}

/// 推理等级 → Responses 的 `reasoning` 对象。
///
/// `Auto` 不写（服务商默认）；`Off` 发 `effort: "none"`（真正关思考；
/// 不支持的服务商由 400 降级去掉这一组字段）。
fn reasoning_field(level: ThinkingLevel) -> Option<Value> {
    match level {
        ThinkingLevel::Auto => None,
        ThinkingLevel::Off => Some(json!({ "effort": "none" })),
        ThinkingLevel::Minimal => Some(json!({ "effort": "minimal", "summary": "auto" })),
        ThinkingLevel::Low => Some(json!({ "effort": "low", "summary": "auto" })),
        ThinkingLevel::Medium => Some(json!({ "effort": "medium", "summary": "auto" })),
        ThinkingLevel::High => Some(json!({ "effort": "high", "summary": "auto" })),
    }
}

fn request_body(
    req: &ChatRequest<'_>,
    stream: bool,
    body: BodyOptions,
    wire: WireOptions,
) -> Value {
    let (input, instructions) = wire_input(req.messages, wire);
    let mut v = json!({
        "model": req.model,
        "input": input,
        "stream": stream,
        "store": false,
    });
    if let Some(text) = instructions {
        v["instructions"] = json!(text);
    }
    if body.include_encrypted {
        v["include"] = json!(["reasoning.encrypted_content"]);
    }
    if body.reasoning
        && let Some(reasoning) = reasoning_field(req.thinking)
    {
        v["reasoning"] = reasoning;
    }
    if body.max_output_tokens
        && let Some(n) = req.max_tokens
    {
        v["max_output_tokens"] = json!(n.max(MIN_OUTPUT_TOKENS));
    }
    // 不带工具时这个键根本不出现：有的兼容实现见到空 `tools: []` 会报错。
    if stream
        && let Some(tools) = req.tools
        && !tools.is_empty()
    {
        v["tools"] = responses_tools_json(tools);
    }
    v
}

/// 把原 id 映射成合法的 `call_id`：只保留字母数字/下划线/连字符，最多 64 字符。
fn sanitize_call_id(raw: &str, seq: usize) -> String {
    let s: String = raw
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
        return format!("call_{seq}");
    }
    s.chars().take(CALL_ID_MAX).collect()
}

/// 分配一个不冲突且不超过 64 字符的 `call_id`。
///
/// 冲突后缀必须在截断**之前**预留位置，否则 `64 字符主体 + "_1"` 会超长，
/// 而 Responses 会直接拒绝超长 `call_id`。
fn unique_call_id(raw: &str, seq: usize, used: &mut HashSet<String>) -> String {
    let base = sanitize_call_id(raw, seq);
    let mut candidate = base.clone();
    let mut n = 1usize;
    while used.contains(&candidate) {
        let suffix = format!("_{n}");
        let keep = CALL_ID_MAX.saturating_sub(suffix.len());
        candidate = format!("{}{}", base.chars().take(keep).collect::<String>(), suffix);
        n += 1;
    }
    used.insert(candidate.clone());
    candidate
}

/// 同一张映射表同时用于 `function_call.call_id` 和 `function_call_output.call_id`，
/// 否则回放时对不上。同一个原始 id 出现多次时保留第一次的映射。
fn tool_id_map(messages: &[ChatMessage]) -> HashMap<String, String> {
    let mut map = HashMap::new();
    let mut used = HashSet::new();
    let mut seq = 0usize;
    for m in messages {
        let Some(calls) = &m.tool_calls else {
            continue;
        };
        for call in calls {
            let id = unique_call_id(&call.id, seq, &mut used);
            seq += 1;
            map.entry(call.id.clone()).or_insert(id);
        }
    }
    map
}

/// 把思考块里的签名还原成 ReasoningItem。
///
/// 只接受**完整**的 Responses 推理项：`type == "reasoning"`、字符串 `id`、
/// `summary` 数组、非空 `encrypted_content`。Anthropic 的签名或残缺项一律跳过——
/// 盲转一个别的协议的签名只会换来一次难懂的 400。
fn reasoning_item(block: &ThinkingBlock) -> Option<Value> {
    let v: Value = serde_json::from_str(block.signature.as_deref()?).ok()?;
    if v["type"].as_str() != Some("reasoning") {
        return None;
    }
    if !v["id"].is_string() {
        return None;
    }
    if !v["summary"].is_array() {
        return None;
    }
    if v["encrypted_content"].as_str().is_none_or(str::is_empty) {
        return None;
    }
    Some(v)
}

fn reasoning_items(m: &ChatMessage) -> Vec<Value> {
    m.thinking
        .as_deref()
        .unwrap_or_default()
        .iter()
        .filter_map(reasoning_item)
        .collect()
}

/// 用户内容：纯文本保持字符串；带图时用 `input_text` + `input_image` 数据 URL。
fn user_content(m: &ChatMessage) -> Value {
    if m.images.is_empty() {
        return Value::String(m.content.clone());
    }
    let mut parts = Vec::new();
    if !m.content.is_empty() {
        parts.push(json!({ "type": "input_text", "text": m.content }));
    }
    parts.extend(m.images.iter().map(|img| {
        json!({
            "type": "input_image",
            "image_url": format!("data:{};base64,{}", img.mime, img.data),
        })
    }));
    Value::Array(parts)
}

/// canonical 消息 → Responses 的 `input` 数组（严格模式下另有 `instructions`）。
///
/// 配对修复沿用 `openai::wire_messages_with` 的规则：声明过调用但没有结果的补一条
/// 明确占位；找不到「谁问的」的工具结果降级成 user 文本。历史合法时输出里不会
/// 多出任何项。
fn wire_input(messages: &[ChatMessage], opts: WireOptions) -> (Value, Option<String>) {
    let ids = tool_id_map(messages);
    let mut out: Vec<Value> = Vec::with_capacity(messages.len());
    let mut system_text: Vec<&str> = Vec::new();
    let mut declared: HashSet<&str> = HashSet::new();
    let mut i = 0usize;
    while i < messages.len() {
        let m = &messages[i];
        if m.role == "assistant" {
            if let Some(calls) = &m.tool_calls {
                declared.extend(calls.iter().map(|c| c.id.as_str()));
            }
            // Responses 的输出项顺序通常是 reasoning → message → function_call，
            // 回放按同一顺序近似。canonical 层没有更细的顺序信息。
            if opts.include_reasoning {
                out.extend(reasoning_items(m));
            }
            if !m.content.trim().is_empty() {
                out.push(json!({ "role": "assistant", "content": m.content }));
            }
            if let Some(calls) = &m.tool_calls {
                for call in calls {
                    if let Some(id) = ids.get(&call.id) {
                        let mut item = json!({
                            "type": "function_call",
                            "call_id": id,
                            "name": call.name,
                            "arguments": call.arguments,
                            "status": "completed",
                        });
                        // 严格实现里有把 `id` 当必填项的（只认调用项的完整形状）。
                        // 旧版 OpenAI 文档里 id 可选，所以只在兼容模式补一个稳定值。
                        if opts.system_as_instructions {
                            item["id"] = json!(format!("fc_{id}"));
                        }
                        out.push(item);
                    }
                }
            }

            // 这一条 assistant 后面紧跟的连续 tool 消息里，哪些 id 已经有回应。
            let mut answered: HashSet<&str> = HashSet::new();
            let mut j = i + 1;
            while j < messages.len() && messages[j].role == "tool" {
                if let Some(id) = messages[j].tool_call_id.as_deref() {
                    answered.insert(id);
                }
                j += 1;
            }
            if opts.repair_tool_pairing
                && let Some(calls) = &m.tool_calls
            {
                for call in calls {
                    if answered.contains(call.id.as_str()) {
                        continue;
                    }
                    if let Some(id) = ids.get(&call.id) {
                        out.push(json!({
                            "type": "function_call_output",
                            "call_id": id,
                            "output": MISSING_TOOL_RESULT,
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
            if opts.repair_tool_pairing && !declared_before {
                let text = if m.content.is_empty() {
                    MISSING_TOOL_RESULT
                } else {
                    &m.content
                };
                out.push(json!({
                    "role": "user",
                    "content": format!("[历史工具结果] {text}"),
                }));
            } else if let Some(id) = m.tool_call_id.as_deref().and_then(|id| ids.get(id)) {
                out.push(json!({
                    "type": "function_call_output",
                    "call_id": id,
                    "output": m.content,
                }));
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

        if m.role == "system" {
            if opts.system_as_instructions {
                system_text.push(&m.content);
            } else {
                out.push(json!({ "role": "system", "content": m.content }));
            }
        } else {
            out.push(json!({ "role": "user", "content": user_content(m) }));
        }
        i += 1;
    }
    let instructions = (!system_text.is_empty()).then(|| system_text.join("\n\n"));
    (Value::Array(out), instructions)
}

/// 一个推理项的展示文本：优先 `summary[].text`，没有才退回 `content[].text`。
fn reasoning_text_from_item(item: &Value) -> String {
    fn join(item: &Value, key: &str) -> String {
        item[key]
            .as_array()
            .map(|parts| {
                parts
                    .iter()
                    .filter_map(|p| p["text"].as_str())
                    .filter(|s| !s.trim().is_empty())
                    .collect::<Vec<_>>()
                    .join("\n\n")
            })
            .unwrap_or_default()
    }
    let summary = join(item, "summary");
    if !summary.trim().is_empty() {
        return summary;
    }
    join(item, "content")
}

/// 非流式 message 项里的正文（只取 `output_text`）。
fn message_text_from_item(item: &Value) -> String {
    item["content"]
        .as_array()
        .map(|parts| {
            parts
                .iter()
                .filter(|c| c["type"].as_str() == Some("output_text"))
                .filter_map(|c| c["text"].as_str())
                .collect::<Vec<_>>()
                .join("")
        })
        .unwrap_or_default()
}

fn refusal_from_item(item: &Value) -> String {
    item["content"]
        .as_array()
        .map(|parts| {
            parts
                .iter()
                .filter(|c| c["type"].as_str() == Some("refusal"))
                .filter_map(|c| c["refusal"].as_str())
                .collect::<Vec<_>>()
                .join("")
        })
        .unwrap_or_default()
}

fn call_id_of(item: &Value, index: u64) -> String {
    item["call_id"]
        .as_str()
        .filter(|s| !s.is_empty())
        .or_else(|| item["id"].as_str().filter(|s| !s.is_empty()))
        .map(str::to_string)
        .unwrap_or_else(|| format!("call_{index}"))
}

fn finish_from(
    status: &str,
    reason: Option<&str>,
    has_tools: bool,
    refusal_only: bool,
) -> Option<FinishReason> {
    match status {
        "completed" => Some(if refusal_only {
            FinishReason::ContentFilter
        } else if has_tools {
            FinishReason::ToolCall
        } else {
            FinishReason::Stop
        }),
        "incomplete" => Some(match reason {
            Some("max_output_tokens") => FinishReason::Length,
            Some("content_filter") => FinishReason::ContentFilter,
            _ => FinishReason::Other,
        }),
        "" => None,
        _ => Some(FinishReason::Other),
    }
}

#[derive(Default)]
struct ReasoningSlot {
    /// 权威 ReasoningItem（`output_item.done` / 终端 `response.output` 覆盖 added）。
    item: Option<Value>,
    /// summary_index → 文本。part 之间用 `\n\n` 拼接。
    parts: BTreeMap<u64, String>,
    /// 没有 summary 时退回的原始 reasoning 文本缓冲。
    raw: String,
}

fn slot_text(slot: &ReasoningSlot) -> String {
    let joined = slot
        .parts
        .values()
        .filter(|s| !s.trim().is_empty())
        .cloned()
        .collect::<Vec<_>>()
        .join("\n\n");
    if !joined.trim().is_empty() {
        return joined;
    }
    if let Some(item) = &slot.item {
        let text = reasoning_text_from_item(item);
        if !text.trim().is_empty() {
            return text;
        }
    }
    slot.raw.clone()
}

/// 流式状态机。抽成结构体是为了能离线喂事件做测试。
struct ResponsesStream {
    started: Instant,
    stats: GenStats,
    emitter: BlockEmitter,
    /// 缓存用量字段路径，按服务商目录解析；测试里直接用协议默认。
    cache_usage: CacheUsage,
    calls: ToolCallAccumulator,
    /// output_index → 内容块号。
    tool_blocks: BTreeMap<u64, usize>,
    /// 已经发过 `ToolCallStart` 的 output_index。
    tool_seen: BTreeSet<u64>,
    /// 已经喂过 name 的 output_index（accumulator 的 name 是追加，不能喂两次）。
    saw_name: BTreeSet<u64>,
    /// 只在没有任何参数增量时使用的完整参数。
    tool_full_args: BTreeMap<u64, String>,
    reasoning: BTreeMap<u64, ReasoningSlot>,
    /// item_id → output_index，给只带 `item_id` 的事件兜底。
    item_index: HashMap<String, u64>,
    text: String,
    output_text_seen: bool,
    refusal_seen: bool,
    finish: FinishReason,
    finish_raw: Option<String>,
    chunks: usize,
}

impl ResponsesStream {
    fn new(cache_usage: CacheUsage) -> Self {
        Self {
            started: Instant::now(),
            stats: GenStats::default(),
            emitter: BlockEmitter::new(),
            cache_usage,
            calls: ToolCallAccumulator::new(),
            tool_blocks: BTreeMap::new(),
            tool_seen: BTreeSet::new(),
            saw_name: BTreeSet::new(),
            tool_full_args: BTreeMap::new(),
            reasoning: BTreeMap::new(),
            item_index: HashMap::new(),
            text: String::new(),
            output_text_seen: false,
            refusal_seen: false,
            finish: FinishReason::Unknown,
            finish_raw: None,
            chunks: 0,
        }
    }

    fn touch_first_token(&mut self) {
        if self.stats.first_token_ms.is_none() {
            self.stats.first_token_ms = Some(self.started.elapsed().as_millis().max(1) as u64);
        }
    }

    /// 事件里的 output_index；没有就按 item_id 查，再没有就落到 0。
    fn event_index(&self, v: &Value) -> u64 {
        if let Some(i) = v["output_index"].as_u64() {
            return i;
        }
        if let Some(i) = v["item_id"]
            .as_str()
            .and_then(|id| self.item_index.get(id))
        {
            return *i;
        }
        0
    }

    fn handle(
        &mut self,
        data: &str,
        sink: &mut (dyn FnMut(ContentEvent) + Send),
    ) -> Result<bool> {
        if data.trim().is_empty() {
            return Ok(false);
        }
        self.chunks += 1;
        let v: Value = serde_json::from_str(data).map_err(|e| {
            KivaiError::stream(
                format!("看不懂 OpenAI Responses 返回的一段内容：{e}\n{data}"),
                self.text.clone(),
            )
        })?;

        // 只认 JSON 里的 `type`，不依赖 SSE 的 `event:` 头：网关不一定带。
        match v["type"].as_str().unwrap_or_default() {
            "response.output_item.added" => self.item_event(&v, false, sink),
            "response.output_item.done" => self.item_event(&v, true, sink),
            "response.output_text.delta" => {
                if let Some(piece) = v["delta"].as_str()
                    && !piece.is_empty()
                {
                    self.touch_first_token();
                    self.output_text_seen = true;
                    self.text.push_str(piece);
                    self.emitter.text(piece, sink);
                }
            }
            "response.output_text.done" => {
                let piece = v["text"].as_str().unwrap_or("");
                if !self.output_text_seen && !piece.is_empty() {
                    self.touch_first_token();
                    self.output_text_seen = true;
                    self.text.push_str(piece);
                    self.emitter.text(piece, sink);
                }
            }
            "response.refusal.delta" => {
                if let Some(piece) = v["delta"].as_str()
                    && !piece.is_empty()
                {
                    self.touch_first_token();
                    self.refusal_seen = true;
                    self.text.push_str(piece);
                    self.emitter.text(piece, sink);
                }
            }
            "response.refusal.done" => {
                let piece = v["refusal"].as_str().unwrap_or("");
                if !self.refusal_seen && !piece.is_empty() {
                    self.touch_first_token();
                    self.refusal_seen = true;
                    self.text.push_str(piece);
                    self.emitter.text(piece, sink);
                }
            }
            "response.reasoning_summary_text.delta" => {
                let index = self.event_index(&v);
                let part = v["summary_index"].as_u64().unwrap_or(0);
                if let Some(piece) = v["delta"].as_str() {
                    self.reasoning_delta(index, part, piece, sink);
                }
            }
            "response.reasoning_summary_text.done" => {
                let index = self.event_index(&v);
                let part = v["summary_index"].as_u64().unwrap_or(0);
                let text = v["text"].as_str().unwrap_or("");
                self.reasoning_piece(index, part, text, sink);
            }
            "response.reasoning_summary_part.done" => {
                let index = self.event_index(&v);
                let part = v["summary_index"].as_u64().unwrap_or(0);
                let text = v["part"]["text"].as_str().unwrap_or("");
                self.reasoning_piece(index, part, text, sink);
            }
            "response.reasoning_text.delta" => {
                let index = self.event_index(&v);
                if let Some(piece) = v["delta"].as_str()
                    && !piece.is_empty()
                {
                    self.reasoning.entry(index).or_default().raw.push_str(piece);
                }
            }
            "response.reasoning_text.done" => {
                let index = self.event_index(&v);
                if let Some(text) = v["text"].as_str()
                    && !text.is_empty()
                {
                    self.reasoning.entry(index).or_default().raw = text.to_string();
                }
            }
            "response.function_call_arguments.delta" => {
                let index = self.event_index(&v);
                if let Some(piece) = v["delta"].as_str()
                    && !piece.is_empty()
                {
                    self.touch_first_token();
                    let chunk =
                        self.calls
                            .push_delta_tracked(Some(index), None, None, Some(piece));
                    if let Some(block) = self.tool_blocks.get(&chunk.index).copied() {
                        sink(ContentEvent::ToolCallDelta {
                            index: block,
                            text: piece.to_string(),
                        });
                    }
                }
            }
            "response.function_call_arguments.done" => {
                let index = self.event_index(&v);
                if let Some(args) = v["arguments"].as_str()
                    && !args.trim().is_empty()
                {
                    self.tool_full_args
                        .entry(index)
                        .or_insert_with(|| args.to_string());
                }
            }
            "response.completed" | "response.incomplete" => {
                self.apply_terminal(&v["response"], sink);
                return Ok(true);
            }
            "response.failed" => {
                let msg = v["response"]["error"]["message"]
                    .as_str()
                    .or_else(|| v["response"]["error"].as_str())
                    .map(str::to_string)
                    .unwrap_or_else(|| v["response"]["error"].to_string());
                return Err(KivaiError::stream_kind(
                    format!("模型报错：{msg}"),
                    self.text.clone(),
                    classify_stream_failure(&msg),
                ));
            }
            "error" => {
                let msg = v["message"]
                    .as_str()
                    .map(str::to_string)
                    .unwrap_or_else(|| v.to_string());
                return Err(KivaiError::stream_kind(
                    format!("模型报错：{msg}"),
                    self.text.clone(),
                    classify_stream_failure(&msg),
                ));
            }
            _ => {}
        }
        Ok(false)
    }

    /// 一个 summary 片段（done 事件里的权威文本）。
    fn reasoning_piece(
        &mut self,
        index: u64,
        part: u64,
        text: &str,
        sink: &mut (dyn FnMut(ContentEvent) + Send),
    ) {
        if text.is_empty() {
            return;
        }
        let seen = {
            let slot = self.reasoning.entry(index).or_default();
            let seen = slot.parts.get(&part).is_some_and(|s| !s.is_empty());
            slot.parts.insert(part, text.to_string());
            seen
        };
        if seen {
            return;
        }
        self.touch_first_token();
        if part > 0 {
            self.emitter.thinking("\n\n", sink);
        }
        self.emitter.thinking(text, sink);
    }

    fn reasoning_delta(
        &mut self,
        index: u64,
        part: u64,
        delta: &str,
        sink: &mut (dyn FnMut(ContentEvent) + Send),
    ) {
        if delta.is_empty() {
            return;
        }
        let first = {
            let slot = self.reasoning.entry(index).or_default();
            let first = slot.parts.get(&part).map_or(true, |s| s.is_empty());
            slot.parts.entry(part).or_default().push_str(delta);
            first
        };
        self.touch_first_token();
        if first && part > 0 {
            self.emitter.thinking("\n\n", sink);
        }
        self.emitter.thinking(delta, sink);
    }

    /// `output_item.added` / `output_item.done`。
    fn item_event(
        &mut self,
        v: &Value,
        done: bool,
        sink: &mut (dyn FnMut(ContentEvent) + Send),
    ) {
        let index = v["output_index"].as_u64().unwrap_or(0);
        let item = &v["item"];
        if let Some(id) = item["id"].as_str() {
            self.item_index.insert(id.to_string(), index);
        }
        match item["type"].as_str().unwrap_or_default() {
            "reasoning" => {
                let text = if done {
                    reasoning_text_from_item(item)
                } else {
                    String::new()
                };
                let emit = {
                    let slot = self.reasoning.entry(index).or_default();
                    // added 的加密内容可能不完整；done 才是权威版本，直接覆盖。
                    if done || slot.item.is_none() {
                        slot.item = Some(item.clone());
                    }
                    if done && !text.is_empty() {
                        let seen = slot.parts.values().any(|s| !s.is_empty());
                        if !seen {
                            slot.parts.insert(0, text.clone());
                        }
                        !seen
                    } else {
                        false
                    }
                };
                if emit {
                    self.touch_first_token();
                    self.emitter.thinking(&text, sink);
                }
            }
            "message" => {
                // 正文主要由增量事件负责；只有整段没有任何增量时才用项里的全文补发。
                if !self.output_text_seen {
                    let text = message_text_from_item(item);
                    if !text.is_empty() {
                        self.touch_first_token();
                        self.output_text_seen = true;
                        self.text.push_str(&text);
                        self.emitter.text(&text, sink);
                    }
                }
                if !self.refusal_seen {
                    let refusal = refusal_from_item(item);
                    if !refusal.is_empty() {
                        self.touch_first_token();
                        self.refusal_seen = true;
                        self.text.push_str(&refusal);
                        self.emitter.text(&refusal, sink);
                    }
                }
            }
            "function_call" => {
                let id = call_id_of(item, index);
                let name = item["name"].as_str().unwrap_or("");
                self.start_tool(index, &id, name, sink);
                if done
                    && let Some(args) = item["arguments"].as_str()
                    && !args.trim().is_empty()
                {
                    self.tool_full_args
                        .entry(index)
                        .or_insert_with(|| args.to_string());
                }
            }
            _ => {}
        }
    }

    /// 确保这个 output_index 的工具调用已经开块并喂过 name；name 只喂一次。
    fn start_tool(
        &mut self,
        index: u64,
        id: &str,
        name: &str,
        sink: &mut (dyn FnMut(ContentEvent) + Send),
    ) {
        let id_opt = (!id.is_empty()).then_some(id);
        if self.tool_seen.contains(&index) {
            if id_opt.is_some() {
                // 首片可能没给 id，后到的覆盖前面空值；同一个值重复喂无害。
                self.calls.push_delta_tracked(Some(index), id_opt, None, None);
            }
            if !self.saw_name.contains(&index) && !name.is_empty() {
                self.calls.push_delta_tracked(Some(index), None, Some(name), None);
                self.saw_name.insert(index);
            }
            return;
        }
        if name.is_empty() {
            return;
        }
        self.touch_first_token();
        let block = self.emitter.tool_block(sink);
        self.tool_blocks.insert(index, block);
        self.tool_seen.insert(index);
        self.saw_name.insert(index);
        sink(ContentEvent::ToolCallStart {
            index: block,
            id: id.to_string(),
            name: name.to_string(),
        });
        self.calls
            .push_delta_tracked(Some(index), id_opt, Some(name), None);
    }

    fn apply_usage(&mut self, usage: &Value) {
        if usage.is_null() {
            return;
        }
        let input = usage["input_tokens"]
            .as_u64()
            .or_else(|| usage["prompt_tokens"].as_u64());
        if let Some(n) = input {
            self.stats.prompt_tokens = Some(n);
            self.stats.context_tokens = Some(n);
        }
        if let Some(n) = usage["output_tokens"]
            .as_u64()
            .or_else(|| usage["completion_tokens"].as_u64())
        {
            self.stats.output_tokens = Some(n);
        }
        // 缓存字段路径来自服务商目录（协议默认兜底）：Responses 一般是
        // `input_tokens_details.*`，代理有时给 Chat Completions 那层嵌套。
        if let Some(n) = crate::provider::usage_number(usage, &self.cache_usage.read) {
            self.stats.cache_read_tokens = Some(n);
        }
        if let Some(n) = crate::provider::usage_number(usage, &self.cache_usage.write) {
            self.stats.cache_write_tokens = Some(n);
        }
        if let Some(n) = usage["output_tokens_details"]["reasoning_tokens"].as_u64() {
            self.stats.reasoning_tokens = Some(n);
        }
    }

    /// 终端事件：落 usage、落 finish，并用 `response.output` 补我们没收到的事件。
    fn apply_terminal(
        &mut self,
        resp: &Value,
        sink: &mut (dyn FnMut(ContentEvent) + Send),
    ) {
        self.apply_usage(&resp["usage"]);

        let status = resp["status"].as_str().unwrap_or("");
        let reason = resp["incomplete_details"]["reason"].as_str();

        let empty: Vec<Value> = Vec::new();
        let items = resp["output"].as_array().unwrap_or(&empty);
        for (i, item) in items.iter().enumerate() {
            let index = i as u64;
            if let Some(id) = item["id"].as_str() {
                self.item_index.insert(id.to_string(), index);
            }
            match item["type"].as_str().unwrap_or_default() {
                "reasoning" => {
                    let text = reasoning_text_from_item(item);
                    let slot = self.reasoning.entry(index).or_default();
                    if slot.item.is_none() {
                        slot.item = Some(item.clone());
                    }
                    if !slot.parts.values().any(|s| !s.is_empty()) && !text.is_empty() {
                        slot.parts.insert(0, text);
                    }
                }
                "message" => {
                    if !self.output_text_seen {
                        let text = message_text_from_item(item);
                        if !text.is_empty() {
                            self.touch_first_token();
                            self.output_text_seen = true;
                            self.text.push_str(&text);
                            self.emitter.text(&text, sink);
                        }
                    }
                    if !self.refusal_seen {
                        let refusal = refusal_from_item(item);
                        if !refusal.is_empty() {
                            self.touch_first_token();
                            self.refusal_seen = true;
                            self.text.push_str(&refusal);
                            self.emitter.text(&refusal, sink);
                        }
                    }
                }
                "function_call" => {
                    let id = call_id_of(item, index);
                    let name = item["name"].as_str().unwrap_or("");
                    self.start_tool(index, &id, name, sink);
                    if let Some(args) = item["arguments"].as_str()
                        && !args.trim().is_empty()
                    {
                        self.tool_full_args
                            .entry(index)
                            .or_insert_with(|| args.to_string());
                    }
                }
                _ => {}
            }
        }

        // finish 必须在回填之后再算：只有终端事件的流里，工具调用是这里才出现的。
        let has_tools = !self.calls.is_empty();
        let refusal_only = self.refusal_seen && !self.output_text_seen;
        if let Some(finish) = finish_from(status, reason, has_tools, refusal_only) {
            self.finish = finish;
            self.finish_raw = Some(reason.unwrap_or(status).to_string());
        }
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

        let mut tool_calls = Vec::new();
        for (slot, mut call) in self.calls.finish_with_index() {
            // 参数只在没有任何增量时用 done/终端项里的完整字符串补上。
            if call.arguments == "{}"
                && let Some(full) = self.tool_full_args.get(&slot)
                && !full.trim().is_empty()
            {
                call.arguments = full.clone();
            }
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

        let mut thinking = Vec::new();
        for (_, slot) in self.reasoning {
            let text = slot_text(&slot);
            let signature = slot.item.as_ref().map(|v| v.to_string());
            let redacted = text.trim().is_empty() && signature.is_some();
            if text.trim().is_empty() && signature.is_none() {
                continue;
            }
            thinking.push(ThinkingBlock {
                text,
                signature,
                redacted,
            });
        }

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
                 如果这是 OpenAI Responses 接口，确认 Key 有效、额度够用、模型名正确；\
                 如果用的是代理，确认它把 `responses` 流原样透传。",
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

    let url = v1_path(req.base_url, "responses");
    let wire = WireOptions::default();
    let body = BodyOptions {
        reasoning: true,
        include_encrypted: true,
        max_output_tokens: true,
    };
    let first = request_body(&req, true, body, wire);

    // 握手阶段的形状降级：
    // - `ResponsesParam`：服务商不认 reasoning/include/max_output_tokens，
    //   整组去掉重试一次；`store: false` 绝不能去掉。
    // - `ResponsesReplay`：推理项回放被拒，去掉 reasoning 回放重试一次。
    let resp = tokio::select! {
        biased;
        _ = cancel.cancelled() => return fail("已中断。"),
        r = crate::provider::shape::handshake_with_fallback(
            &first,
            |hint| match hint {
                crate::provider::shape::ShapeHint::ResponsesParam => {
                    let fallback = request_body(
                        &req,
                        true,
                        BodyOptions {
                            reasoning: false,
                            include_encrypted: false,
                            max_output_tokens: false,
                        },
                        wire,
                    );
                    (fallback != first).then_some(fallback)
                }
                crate::provider::shape::ShapeHint::ResponsesReplay => {
                    let fallback = request_body(
                        &req,
                        true,
                        body,
                        WireOptions {
                            include_reasoning: false,
                            ..wire
                        },
                    );
                    (fallback != first).then_some(fallback)
                }
                crate::provider::shape::ShapeHint::ResponsesInput => {
                    // 一次把几种已知的严格解析差异都修掉：system 挪走、推理项不回放
                    // （可选）、function_call 补 id。只要有一项是原因就能过去。
                    let fallback = request_body(
                        &req,
                        true,
                        body,
                        WireOptions {
                            include_reasoning: false,
                            system_as_instructions: true,
                            ..wire
                        },
                    );
                    (fallback != first).then_some(fallback)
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
        crate::provider_catalog::cache_usage_for(crate::domain::Protocol::OpenAiResponses, req.base_url);
    let mut state = ResponsesStream::new(cache_usage);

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
        // 文档里没有 `[DONE]`；个别网关仍会发，兼容一下。
        if ev.data.trim() == "[DONE]" {
            break;
        }
        if state.handle(&ev.data, sink)? {
            break;
        }
    }

    state.into_outcome(sink, cancel.is_cancelled())
}

/// 非流式响应 → 正文 + 停止原因（后台整理/做梦用）。
fn complete_outcome(v: &Value) -> Result<crate::provider::CompleteOutcome> {
    if let Some(err) = api_error(v) {
        return fail(format!("模型报错：{err}"));
    }

    let mut text = String::new();
    let mut refusal = String::new();
    if let Some(items) = v["output"].as_array() {
        for item in items {
            if item["type"].as_str() != Some("message") {
                continue;
            }
            text.push_str(&message_text_from_item(item));
            refusal.push_str(&refusal_from_item(item));
        }
    }
    let output_text_seen = !text.is_empty();
    if text.is_empty() && !refusal.is_empty() {
        text = refusal;
    }

    let status = v["status"].as_str().unwrap_or("");
    let reason = v["incomplete_details"]["reason"].as_str();
    let finish = finish_from(status, reason, false, !output_text_seen && !text.is_empty())
        .unwrap_or(FinishReason::Unknown);
    Ok(crate::provider::CompleteOutcome { text, finish })
}

pub async fn complete_checked(
    client: &reqwest::Client,
    base_url: &str,
    api_key: Option<&str>,
    model: &str,
    messages: &[ChatMessage],
    opts: crate::provider::CompleteOptions,
) -> Result<crate::provider::CompleteOutcome> {
    let url = v1_path(base_url, "responses");
    let req = ChatRequest {
        base_url,
        api_key,
        model,
        messages,
        // 后台小调用不需要思考；Auto 本来就只在显式档位时才写 reasoning。
        thinking: ThinkingLevel::Auto,
        tools: None,
        context_window: None,
        max_tokens: opts.max_tokens,
    };
    let body = request_body(
        &req,
        false,
        BodyOptions {
            reasoning: false,
            include_encrypted: false,
            max_output_tokens: true,
        },
        WireOptions::default(),
    );

    let resp = send_with_retry(
        || auth(client.post(&url), api_key).json(&body),
        "后台整理记忆",
        &url,
    )
    .await?;
    let v = json_response(resp, &url, "后台整理记忆").await?;
    complete_outcome(&v)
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
            base_url: "https://api.openai.com",
            api_key: Some("test-key"),
            model: "gpt-test",
            messages,
            thinking: ThinkingLevel::Auto,
            tools: None,
            context_window: None,
            max_tokens: None,
        }
    }

    fn body_for(req: &ChatRequest<'_>) -> Value {
        request_body(
            req,
            true,
            BodyOptions {
                reasoning: true,
                include_encrypted: true,
                max_output_tokens: true,
            },
            WireOptions::default(),
        )
    }

    fn body(messages: &[ChatMessage]) -> Value {
        body_for(&req(messages))
    }

    fn drive(events: &[Value]) -> Result<(ChatOutcome, Vec<ContentEvent>)> {
        let mut state =
            ResponsesStream::new(CacheUsage::protocol_default(crate::domain::Protocol::OpenAiResponses));
        let mut out = Vec::new();
        {
            let mut sink = |ev: ContentEvent| out.push(ev);
            for ev in events {
                if state.handle(&ev.to_string(), &mut sink)? {
                    break;
                }
            }
            let outcome = state.into_outcome(&mut sink, false)?;
            Ok((outcome, out))
        }
    }

    fn call(id: &str, name: &str, args: &str) -> ToolCall {
        ToolCall {
            id: id.into(),
            name: name.into(),
            arguments: args.into(),
        }
    }

    // ── 请求体 / 历史编码 ───────────────────────────────

    #[test]
    fn text_and_system_are_in_place_easy_messages() {
        let messages = vec![msg("system", "rules"), msg("user", "hi")];
        let b = body(&messages);
        assert_eq!(b["store"], json!(false));
        assert_eq!(b["stream"], json!(true));
        assert_eq!(
            b["input"],
            json!([
                {"role": "system", "content": "rules"},
                {"role": "user", "content": "hi"},
            ])
        );
        assert_eq!(b["include"], json!(["reasoning.encrypted_content"]));
        // 正常模式 system 留在 input；instructions 不出现。
        assert!(b.get("instructions").is_none());
        // Auto 不写 reasoning，走服务商默认。
        assert!(b.get("reasoning").is_none());
        // 不带工具时键根本不出现。
        assert!(b.get("tools").is_none());
    }

    /// 摘要消息在 messages[1]：普通模式原样留在 input[1]，strict 模式和
    /// system prompt 一起按顺序并进 instructions。
    #[test]
    fn summary_message_keeps_its_position_in_input_and_instructions() {
        let messages = vec![
            msg("system", "rules"),
            msg("system", "summary"),
            msg("user", "hi"),
        ];
        let b = body(&messages);
        assert_eq!(
            b["input"],
            json!([
                {"role": "system", "content": "rules"},
                {"role": "system", "content": "summary"},
                {"role": "user", "content": "hi"},
            ])
        );
        assert!(b.get("instructions").is_none());

        let strict = request_body(
            &req(&messages),
            true,
            BodyOptions {
                reasoning: true,
                include_encrypted: true,
                max_output_tokens: true,
            },
            WireOptions {
                system_as_instructions: true,
                ..WireOptions::default()
            },
        );
        assert_eq!(strict["instructions"], json!("rules\n\nsummary"));
        assert_eq!(strict["input"], json!([{"role": "user", "content": "hi"}]));
    }

    #[test]
    fn strict_input_moves_system_into_instructions() {
        let messages = vec![
            msg("system", "rules"),
            msg("user", "hi"),
            msg("system", "tail note"),
        ];
        let b = request_body(
            &req(&messages),
            true,
            BodyOptions {
                reasoning: true,
                include_encrypted: true,
                max_output_tokens: true,
            },
            WireOptions {
                system_as_instructions: true,
                ..WireOptions::default()
            },
        );
        assert_eq!(b["instructions"], json!("rules\n\ntail note"));
        assert_eq!(b["input"], json!([{"role": "user", "content": "hi"}]));
    }

    #[test]
    fn strict_input_adds_call_id_and_skips_reasoning() {
        let item = json!({
            "id": "rs_1",
            "type": "reasoning",
            "summary": [{"type": "summary_text", "text": "think"}],
            "encrypted_content": "enc",
        });
        let mut assistant = msg("assistant", "");
        assistant.tool_calls = Some(vec![call("call_1", "read_file", r#"{"path":"a"}"#)]);
        assistant.thinking = Some(vec![ThinkingBlock {
            text: "think".into(),
            signature: Some(item.to_string()),
            redacted: false,
        }]);
        let messages = vec![msg("system", "rules"), assistant];
        let b = request_body(
            &req(&messages),
            true,
            BodyOptions {
                reasoning: true,
                include_encrypted: true,
                max_output_tokens: true,
            },
            WireOptions {
                include_reasoning: false,
                system_as_instructions: true,
                ..WireOptions::default()
            },
        );
        assert_eq!(b["instructions"], json!("rules"));
        assert_eq!(
            b["input"],
            json!([
                {
                    "type": "function_call",
                    "id": "fc_call_1",
                    "call_id": "call_1",
                    "name": "read_file",
                    "arguments": r#"{"path":"a"}"#,
                    "status": "completed",
                },
                {
                    "type": "function_call_output",
                    "call_id": "call_1",
                    "output": MISSING_TOOL_RESULT,
                },
            ])
        );
        assert!(
            !b["input"].to_string().contains("reasoning"),
            "兼容模式不回放推理项"
        );
    }

    #[test]
    fn user_images_become_input_image_parts() {
        let mut m = msg("user", "");
        m.images.push(ImagePart {
            mime: "image/png".into(),
            data: "AAA".into(),
        });
        let b = body(&[m]);
        assert_eq!(
            b["input"][0]["content"],
            json!([{"type": "input_image", "image_url": "data:image/png;base64,AAA"}])
        );
    }

    #[test]
    fn tool_round_pairs_by_call_id_without_item_id() {
        let mut assistant = msg("assistant", "");
        assistant.tool_calls = Some(vec![call("call_1", "read_file", r#"{"path":"a"}"#)]);
        let mut tool = msg("tool", "ok");
        tool.tool_call_id = Some("call_1".into());
        let b = body(&[msg("user", "go"), assistant, tool]);
        let input = b["input"].as_array().unwrap();
        assert_eq!(
            input[1],
            json!({
                "type": "function_call",
                "call_id": "call_1",
                "name": "read_file",
                "arguments": r#"{"path":"a"}"#,
                "status": "completed",
            })
        );
        assert!(input[1].get("id").is_none(), "回放不伪造项 id");
        assert_eq!(
            input[2],
            json!({"type": "function_call_output", "call_id": "call_1", "output": "ok"})
        );
    }

    #[test]
    fn missing_tool_output_is_placeholder_and_orphan_degrades() {
        let mut assistant = msg("assistant", "");
        assistant.tool_calls = Some(vec![call("call_1", "read_file", "{}")]);
        let mut orphan = msg("tool", "stray");
        orphan.tool_call_id = Some("call_missing".into());
        let b = body(&[assistant, orphan]);
        let input = b["input"].as_array().unwrap();
        assert_eq!(
            input[1],
            json!({
                "type": "function_call_output",
                "call_id": "call_1",
                "output": MISSING_TOOL_RESULT,
            })
        );
        assert_eq!(
            input[2],
            json!({"role": "user", "content": "[历史工具结果] stray"})
        );
    }

    #[test]
    fn reasoning_signature_replays_before_assistant_text() {
        let item = json!({
            "id": "rs_1",
            "type": "reasoning",
            "summary": [{"type": "summary_text", "text": "think"}],
            "encrypted_content": "enc",
        });
        let mut assistant = msg("assistant", "answer");
        assistant.thinking = Some(vec![ThinkingBlock {
            text: "think".into(),
            signature: Some(item.to_string()),
            redacted: false,
        }]);
        let b = body(&[assistant]);
        assert_eq!(b["input"][0], item);
        assert_eq!(
            b["input"][1],
            json!({"role": "assistant", "content": "answer"})
        );
    }

    #[test]
    fn foreign_or_incomplete_signatures_are_not_replayed() {
        let mut assistant = msg("assistant", "answer");
        assistant.thinking = Some(vec![
            // Anthropic 签名
            ThinkingBlock {
                text: "a".into(),
                signature: Some("sig-anthropic".into()),
                redacted: false,
            },
            // 合法类型但缺加密内容
            ThinkingBlock {
                text: "b".into(),
                signature: Some(
                    json!({"id": "rs_2", "type": "reasoning", "summary": []}).to_string(),
                ),
                redacted: false,
            },
        ]);
        let b = body(&[assistant]);
        assert_eq!(
            b["input"],
            json!([{"role": "assistant", "content": "answer"}])
        );
    }

    #[test]
    fn thinking_levels_map_to_reasoning_effort() {
        let messages = vec![msg("user", "x")];

        let mut r = req(&messages);
        assert!(body_for(&r).get("reasoning").is_none(), "Auto 不写");

        r.thinking = ThinkingLevel::Off;
        assert_eq!(body_for(&r)["reasoning"], json!({"effort": "none"}));

        for (level, effort) in [
            (ThinkingLevel::Minimal, "minimal"),
            (ThinkingLevel::Low, "low"),
            (ThinkingLevel::Medium, "medium"),
            (ThinkingLevel::High, "high"),
        ] {
            r.thinking = level;
            assert_eq!(
                body_for(&r)["reasoning"],
                json!({"effort": effort, "summary": "auto"})
            );
        }
    }

    #[test]
    fn max_output_tokens_only_when_configured_and_clamped() {
        let messages = vec![msg("user", "x")];
        let mut r = req(&messages);
        assert!(body_for(&r).get("max_output_tokens").is_none());
        r.max_tokens = Some(4);
        assert_eq!(body_for(&r)["max_output_tokens"], json!(16));
        r.max_tokens = Some(128);
        assert_eq!(body_for(&r)["max_output_tokens"], json!(128));
    }

    #[test]
    fn tools_use_the_flat_responses_shape() {
        let tools = vec![ToolSpec {
            name: "read_file".into(),
            description: "read".into(),
            parameters: json!({"type": "object"}),
        }];
        let messages = vec![msg("user", "x")];
        let mut r = req(&messages);
        r.tools = Some(&tools);
        assert_eq!(
            body_for(&r)["tools"],
            json!([{
                "type": "function",
                "name": "read_file",
                "description": "read",
                "parameters": {"type": "object"},
            }])
        );
    }

    #[test]
    fn call_ids_are_sanitized_truncated_and_collision_safe() {
        let mut used = HashSet::new();
        let long = "a".repeat(80);
        let first = unique_call_id(&long, 0, &mut used);
        assert_eq!(first.len(), CALL_ID_MAX);
        let second = unique_call_id(&long, 1, &mut used);
        assert!(second.len() <= CALL_ID_MAX, "{second}");
        assert_ne!(first, second);
        assert_eq!(unique_call_id("bad id!", 2, &mut used), "bad_id_");
        assert_eq!(unique_call_id("", 3, &mut used), "call_3");
    }

    // ── 流式事件 ────────────────────────────────────────

    #[test]
    fn streams_text_and_maps_usage() {
        let (o, _) = drive(&[
            json!({
                "type": "response.output_item.added",
                "output_index": 0,
                "item": {"id": "msg_1", "type": "message", "role": "assistant",
                         "content": [], "status": "in_progress"},
            }),
            json!({"type": "response.output_text.delta", "item_id": "msg_1",
                   "output_index": 0, "delta": "Hello"}),
            json!({"type": "response.output_text.delta", "item_id": "msg_1",
                   "output_index": 0, "delta": " world"}),
            json!({"type": "response.output_text.done", "item_id": "msg_1",
                   "output_index": 0, "text": "Hello world"}),
            json!({
                "type": "response.completed",
                "response": {
                    "status": "completed",
                    "output": [{
                        "id": "msg_1", "type": "message", "role": "assistant",
                        "content": [{"type": "output_text", "text": "Hello world"}],
                        "status": "completed",
                    }],
                    "usage": {
                        "input_tokens": 10,
                        "output_tokens": 2,
                        "input_tokens_details": {"cached_tokens": 4, "cache_write_tokens": 3},
                        "output_tokens_details": {"reasoning_tokens": 1},
                    },
                },
            }),
        ])
        .unwrap();
        assert_eq!(o.text, "Hello world");
        assert_eq!(o.finish, FinishReason::Stop);
        assert_eq!(o.stats.prompt_tokens, Some(10));
        assert_eq!(o.stats.context_tokens, Some(10));
        assert_eq!(o.stats.cache_read_tokens, Some(4));
        assert_eq!(o.stats.cache_write_tokens, Some(3));
        assert_eq!(o.stats.reasoning_tokens, Some(1));
        assert!(o.tool_calls.is_empty());
        assert!(o.thinking.is_none());
    }

    #[test]
    fn reasoning_summary_parts_join_and_signature_uses_done_item() {
        let (o, _) = drive(&[
            json!({
                "type": "response.output_item.added",
                "output_index": 0,
                "item": {"id": "rs_1", "type": "reasoning", "summary": []},
            }),
            json!({"type": "response.reasoning_summary_text.delta", "item_id": "rs_1",
                   "output_index": 0, "summary_index": 0, "delta": "part a"}),
            json!({"type": "response.reasoning_summary_text.delta", "item_id": "rs_1",
                   "output_index": 0, "summary_index": 1, "delta": "part b"}),
            json!({
                "type": "response.output_item.done",
                "output_index": 0,
                "item": {
                    "id": "rs_1", "type": "reasoning",
                    "summary": [
                        {"type": "summary_text", "text": "part a"},
                        {"type": "summary_text", "text": "part b"},
                    ],
                    "encrypted_content": "enc-full",
                },
            }),
            json!({"type": "response.output_text.delta", "item_id": "msg_1",
                   "output_index": 1, "delta": "answer"}),
            json!({
                "type": "response.completed",
                "response": {
                    "status": "completed",
                    "output": [
                        {"id": "rs_1", "type": "reasoning",
                         "summary": [{"type": "summary_text", "text": "part a"}],
                         "encrypted_content": "enc-full"},
                        {"id": "msg_1", "type": "message", "role": "assistant",
                         "content": [{"type": "output_text", "text": "answer"}]},
                    ],
                },
            }),
        ])
        .unwrap();
        let blocks = o.thinking.expect("应当有思考块");
        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0].text, "part a\n\npart b");
        let sig = blocks[0].signature.as_deref().unwrap();
        let item: Value = serde_json::from_str(sig).unwrap();
        assert_eq!(item["encrypted_content"], json!("enc-full"));
        assert_eq!(o.text, "answer");
    }

    #[test]
    fn function_call_uses_call_id_and_does_not_duplicate_name_or_args() {
        let (o, _) = drive(&[
            json!({
                "type": "response.output_item.added",
                "output_index": 0,
                "item": {"id": "fc_1", "type": "function_call",
                         "call_id": "call_abc", "name": "read_file",
                         "arguments": "", "status": "in_progress"},
            }),
            json!({"type": "response.function_call_arguments.delta", "item_id": "fc_1",
                   "output_index": 0, "delta": "{\"pa"}),
            json!({"type": "response.function_call_arguments.delta", "item_id": "fc_1",
                   "output_index": 0, "delta": "th\":\"a\"}"}),
            json!({"type": "response.function_call_arguments.done", "item_id": "fc_1",
                   "output_index": 0, "arguments": "{\"path\":\"a\"}"}),
            json!({
                "type": "response.output_item.done",
                "output_index": 0,
                "item": {"id": "fc_1", "type": "function_call", "call_id": "call_abc",
                         "name": "read_file", "arguments": "{\"path\":\"a\"}",
                         "status": "completed"},
            }),
            json!({
                "type": "response.completed",
                "response": {
                    "status": "completed",
                    "output": [{
                        "id": "fc_1", "type": "function_call", "call_id": "call_abc",
                        "name": "read_file", "arguments": "{\"path\":\"a\"}",
                        "status": "completed",
                    }],
                },
            }),
        ])
        .unwrap();
        assert_eq!(o.tool_calls.len(), 1);
        assert_eq!(o.tool_calls[0].id, "call_abc");
        assert_eq!(o.tool_calls[0].name, "read_file");
        assert_eq!(o.tool_calls[0].arguments, "{\"path\":\"a\"}");
        assert_eq!(o.finish, FinishReason::ToolCall);
    }

    #[test]
    fn args_from_done_item_are_used_when_no_deltas_arrive() {
        let (o, _) = drive(&[
            json!({
                "type": "response.output_item.added",
                "output_index": 0,
                "item": {"id": "fc_1", "type": "function_call", "call_id": "call_abc",
                         "name": "read_file", "arguments": ""},
            }),
            json!({
                "type": "response.output_item.done",
                "output_index": 0,
                "item": {"id": "fc_1", "type": "function_call", "call_id": "call_abc",
                         "name": "read_file", "arguments": "{\"path\":\"b\"}",
                         "status": "completed"},
            }),
            json!({"type": "response.completed",
                   "response": {"status": "completed", "output": []}}),
        ])
        .unwrap();
        assert_eq!(o.tool_calls[0].arguments, "{\"path\":\"b\"}");
    }

    #[test]
    fn terminal_only_stream_backfills_text_thinking_and_tools() {
        let reasoning = json!({
            "id": "rs_1", "type": "reasoning",
            "summary": [{"type": "summary_text", "text": "thought"}],
            "encrypted_content": "enc",
        });
        let (o, _) = drive(&[json!({
            "type": "response.completed",
            "response": {
                "status": "completed",
                "output": [
                    reasoning,
                    {"id": "msg_1", "type": "message", "role": "assistant",
                     "content": [{"type": "output_text", "text": "hi"}]},
                    {"id": "fc_1", "type": "function_call", "call_id": "call_x",
                     "name": "read_file", "arguments": "{\"p\":1}",
                     "status": "completed"},
                ],
            },
        })])
        .unwrap();
        assert_eq!(o.text, "hi");
        assert_eq!(o.tool_calls.len(), 1);
        assert_eq!(o.tool_calls[0].id, "call_x");
        assert_eq!(o.tool_calls[0].arguments, "{\"p\":1}");
        assert_eq!(o.finish, FinishReason::ToolCall);
        assert_eq!(o.thinking.unwrap()[0].text, "thought");
    }

    #[test]
    fn incomplete_maps_reasons_to_finish() {
        for (reason, want) in [
            ("max_output_tokens", FinishReason::Length),
            ("content_filter", FinishReason::ContentFilter),
            ("max_messages", FinishReason::Other),
        ] {
            let (o, _) = drive(&[
                json!({"type": "response.output_text.delta", "output_index": 0,
                       "delta": "partial"}),
                json!({"type": "response.incomplete",
                       "response": {"status": "incomplete",
                                    "incomplete_details": {"reason": reason},
                                    "output": []}}),
            ])
            .unwrap();
            assert_eq!(o.finish, want, "{reason}");
            assert_eq!(o.text, "partial");
        }
    }

    #[test]
    fn failed_and_error_events_surface_the_message() {
        let err = drive(&[json!({"type": "response.failed",
                                 "response": {"status": "failed",
                                              "error": {"message": "boom"}}})])
        .err()
        .expect("response.failed 应当报错");
        assert!(err.to_string().contains("boom"), "{err}");

        let err = drive(&[json!({"type": "error", "message": "bad thing"})])
            .err()
            .expect("error 事件应当报错");
        assert!(err.to_string().contains("bad thing"), "{err}");
    }

    #[test]
    fn an_empty_stream_is_an_explicit_error() {
        let err = drive(&[json!({"type": "response.completed",
                                 "response": {"status": "completed", "output": []}})])
        .err()
        .expect("空流应当报错");
        assert!(err.to_string().contains("一个字都没返回"), "{err}");
    }

    // ── 非流式解析 ──────────────────────────────────────

    #[test]
    fn complete_outcome_parses_output_text_and_status() {
        let out = complete_outcome(&json!({
            "status": "completed",
            "output": [{
                "id": "msg_1", "type": "message", "role": "assistant",
                "content": [
                    {"type": "output_text", "text": "hello "},
                    {"type": "output_text", "text": "world"},
                ],
                "status": "completed",
            }],
        }))
        .unwrap();
        assert_eq!(out.text, "hello world");
        assert_eq!(out.finish, FinishReason::Stop);
    }

    #[test]
    fn complete_outcome_handles_refusal_and_truncation() {
        let out = complete_outcome(&json!({
            "status": "completed",
            "output": [{"id": "msg_1", "type": "message", "role": "assistant",
                        "content": [{"type": "refusal", "refusal": "nope"}]}],
        }))
        .unwrap();
        assert_eq!(out.text, "nope");
        assert_eq!(out.finish, FinishReason::ContentFilter);

        let out = complete_outcome(&json!({
            "status": "incomplete",
            "incomplete_details": {"reason": "max_output_tokens"},
            "output": [],
        }))
        .unwrap();
        assert_eq!(out.text, "");
        assert_eq!(out.finish, FinishReason::Length);
    }

    #[test]
    fn complete_outcome_surfaces_api_errors() {
        let err = complete_outcome(&json!({
            "error": {"message": "quota exhausted"},
        }))
        .err()
        .expect("error 响应应当报错");
        assert!(err.to_string().contains("quota exhausted"), "{err}");
    }
}
