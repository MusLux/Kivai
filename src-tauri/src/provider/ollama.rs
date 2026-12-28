//! Ollama 原生接口。
//!
//! 两个接口：
//! - `GET  /api/tags` —— 列本地已有的模型
//! - `POST /api/chat` —— 对话，`stream: true`
//!
//! **关键点：`/api/chat` 流式返回的是一串 JSON 对象（NDJSON，一行一个），不是 SSE。**
//! Ollama 官方 API 文档里通篇没有 `text/event-stream`。所以这里不能像 OpenAI 那样用
//! 事件流解析器，必须自己按 `\n` 切缓冲区。这一点搞错了会表现为「一直转圈但不吐字」。

use crate::domain::{
    ChatMessage, ContentEvent, FinishReason, GenStats, ModelInfo, ThinkingBlock, ThinkingLevel,
    classify_model,
};
use crate::error::{fail, KivaiError, Result};
use crate::provider::{
    BlockEmitter, ChatOutcome, ChatRequest, ToolCallAccumulator, api_error,
    classify_stream_failure, http_err, json_response, normalize_base,
    send_with_retry, tools_json,
};
use futures_util::StreamExt;
use serde_json::Value;
use std::time::Instant;
use tokio_util::sync::CancellationToken;

/// 把消息翻译成 Ollama 要的形状。
///
/// 和 OpenAI 那边的差别是**两处**，都不翻译就会 400 或静默失效：
///
/// 1. Ollama 的 `tool_calls` **不要 `id`、不要 `type: function` 那层包装**，
///    就是 `[{"function":{"name","arguments"}}]`。
/// 2. **`arguments` 要的是对象，不是 JSON 文本。** 我们内部存的是文本（流式累积
///    只能存文本），所以这里要 parse 回来。parse 不了就原样发文本——那种情况说明
///    这一轮的参数本来就是坏的，让 Ollama 自己报错比我们瞎编一个对象强。
///
/// 工具结果那条消息不带 `tool_call_id`：Ollama 没有这一层，靠消息顺序对应。
///
/// 不带工具的消息翻译前后**必须逐字节一样**（`messages` 每条请求都走），所以这里
/// 手工拼 `role` + `content`，不先 `to_value(ChatMessage)`。
fn wire_messages(messages: &[ChatMessage]) -> Vec<Value> {
    messages
        .iter()
        .map(|m| {
            let mut v = serde_json::json!({ "role": m.role, "content": m.content });
            // Ollama 原生格式：图片是消息上的一个裸 base64 数组，只有 user 角色认。
            // 没有图片时字段不出现（和现有请求体保持一致）。
            if m.role == "user" && !m.images.is_empty() {
                v["images"] = Value::Array(
                    m.images
                        .iter()
                        .map(|img| Value::String(img.data.clone()))
                        .collect(),
                );
            }
            if let Some(calls) = &m.tool_calls {
                v["tool_calls"] = Value::Array(
                    calls
                        .iter()
                        .map(|c| {
                            serde_json::json!({
                                "function": {
                                    "name": c.name,
                                    "arguments": serde_json::from_str::<Value>(&c.arguments)
                                        .unwrap_or_else(|_| Value::String(c.arguments.clone())),
                                }
                            })
                        })
                        .collect(),
                );
            }
            v
        })
        .collect()
}

/// Ollama 的 `done_reason` → canonical。
///
/// Ollama 目前只给 `stop` 和 `length`（还有 `load`，那是模型刚加载完的状态，
/// 出现在非最后的行里，不该被当成结束原因）；认不出的一律 `Unknown`。
pub(crate) fn finish_reason(s: &str) -> FinishReason {
    match s {
        "stop" => FinishReason::Stop,
        "length" => FinishReason::Length,
        _ => FinishReason::Unknown,
    }
}

/// 一次性补全（`stream: false`），带回停止原因。后台的记忆整理和联网的分类/提炼
/// 走这条（只要正文时走 `provider::complete_with`）。
pub async fn complete_checked(
    client: &reqwest::Client,
    base_url: &str,
    model: &str,
    messages: &[ChatMessage],
    opts: crate::provider::CompleteOptions,
) -> Result<crate::provider::CompleteOutcome> {
    let url = format!("{}/api/chat", normalize_base(base_url));
    let body = complete_body(model, messages, opts);

    let resp = client
        .post(&url)
        .json(&body)
        .send()
        .await
        .map_err(|e| http_err(e, "后台整理记忆", &url))?;
    let v = json_response(resp, &url, "后台整理记忆").await?;

    if let Some(err) = api_error(&v) {
        return fail(format!("模型报错：{err}"));
    }
    let finish = v["done_reason"]
        .as_str()
        .map(finish_reason)
        .unwrap_or_default();
    Ok(crate::provider::CompleteOutcome {
        text: v["message"]["content"]
            .as_str()
            .unwrap_or_default()
            .to_string(),
        finish,
    })
}

/// 拼 `/api/chat` 的非流式请求体。
///
/// 单独抽出来（和 [`chat_body`] 同一个理由）是因为 `options` 里可能同时有
/// `num_predict` 和 `num_ctx`。以前是两次 `body["options"] = ...`，后一次会把前一次
/// 整个覆盖掉——窗口一加上去，输出上限就悄悄没了。
fn complete_body(
    model: &str,
    messages: &[ChatMessage],
    opts: crate::provider::CompleteOptions,
) -> Value {
    let mut body = serde_json::json!({
        "model": model,
        "messages": wire_messages(messages),
        "stream": false,
    });
    if opts.think_off {
        body["think"] = serde_json::json!(false);
    }
    let mut options = serde_json::Map::new();
    if let Some(n) = opts.max_tokens {
        options.insert("num_predict".into(), serde_json::json!(n));
    }
    if let Some(w) = opts.context_window {
        options.insert("num_ctx".into(), serde_json::json!(w));
    }
    if !options.is_empty() {
        body["options"] = Value::Object(options);
    }
    body
}

pub async fn list_models(client: &reqwest::Client, base_url: &str) -> Result<Vec<ModelInfo>> {
    let url = format!("{}/api/tags", normalize_base(base_url));
    // 和对话走同一套重试，理由同 OpenAI 兼容那边：刚复用的死连接报一次
    // `is_request`，不该直接变成界面上的一句「连接不上」。
    let resp = send_with_retry(|| client.get(&url), "读取模型列表", &url).await?;
    let v = json_response(resp, &url, "读取模型列表").await?;

    // 形状不对就报错而不是返回空列表——探测流程靠这个判断「这不是 Ollama」，
    // 如果这里宽容地返回空，任何一个乱返回 200 的服务器都会被误判成 Ollama。
    let arr = v["models"]
        .as_array()
        .ok_or_else(|| KivaiError::Msg(format!("{url} 没有返回 Ollama 的模型列表结构")))?;

    Ok(arr
        .iter()
        .filter_map(|m| {
            let id = m["name"].as_str()?.to_string();
            Some(ModelInfo {
                kind: classify_model(&id),
                id,
                size: m["size"].as_u64(),
                family: m["details"]["parameter_size"]
                    .as_str()
                    .map(str::to_string)
                    .or_else(|| m["details"]["family"].as_str().map(str::to_string)),
                // `/api/tags` 不报窗口和输出上限；Ollama 的窗口要发 `num_ctx`，
                // 用户仍在模型目录里手填。
                context_window: None,
                max_tokens: None,
            })
        })
        .collect())
}

/// 拼 `/api/chat` 的请求体。
///
/// 单独抽出来是为了能离线测——「开/关深度思考」落在协议上就只有这一个字段的差别，
/// 而它到底有没有被正确地放进（或者正确地**不**放进）请求里，是不需要连模型就能验的。
/// 至于模型收到之后认不认，那是模型的事，实测记录见下面 `think` 那段注释。
fn chat_body_with(req: &ChatRequest<'_>, drop_think: bool) -> serde_json::Value {
    let mut body = serde_json::json!({
        "model": req.model,
        "messages": wire_messages(req.messages),
        "stream": true,
    });
    // 不带工具时这个键**根本不出现**。不送空数组：`tools: []` 在老版本的
    // Ollama 上会被当成「给了一个没有名字的工具」。
    //
    // 形状和 OpenAI 那边**一样**（带 `type: "function"` 包装），所以走的是同一个
    // `tools_json`。本来以为这里要裸的声明，被测试打脸了——见那个函数的注释。
    if let Some(tools) = req.tools
        && !tools.is_empty()
    {
        body["tools"] = tools_json(tools);
    }
    // 推理等级 → Ollama 的 `think` 字段；`Auto` 不写它（不干涉模型默认）。
    //
    // Ollama 原生接口的 `think` 既收布尔值，也收模型在 `/api/show` 里声明的
    // 等级字符串（常见 `low`/`medium`/`high`）。名字不在模型声明的列表里时
    // Ollama **静默回退到默认档**，不会报错，所以这里按 canonical 档位直接翻；
    // `Minimal` 映射成 `low`（模型很少声明 minimal，low 是最接近的一档）。
    //
    // 为什么不写 `think: true`：对不支持思考的模型会直接报错；对支持的模型，
    // 实测和「什么都不发」完全一样（qwen35-4b：发 true 推理 15818 字，不发
    // 14516 字，正文都为空）。而 `think:false` 真的有用（同一道题 2.8 秒给出
    // 正常答案）。所以「开」的语义用等级字符串或省略表达，不用布尔 true。
    //
    // `drop_think` 只用于降级重试：服务商说 `think` 字段不认时，这次重发
    // **不写这个键**（回到 Auto），而不是再发一遍原值——那是同一个请求体，
    // 重发没有任何意义。
    if !drop_think {
        match req.thinking {
            ThinkingLevel::Auto => {}
            ThinkingLevel::Off => body["think"] = serde_json::json!(false),
            ThinkingLevel::Minimal | ThinkingLevel::Low => {
                body["think"] = serde_json::json!("low")
            }
            ThinkingLevel::Medium => body["think"] = serde_json::json!("medium"),
            ThinkingLevel::High => body["think"] = serde_json::json!("high"),
        }
    }
    // 不传 `num_ctx` 时 Ollama 会按显存自己挑（常见 4k/32k），同一份提示词在不同
    // 机器上被截断的位置不一样。Kivai 是通用 Agent，窗口必须显式说。
    //
    // `num_predict`（模型目录里的「最大输出」）和 `num_ctx` 必须在同一个
    // `options` 对象里合并写入——分两次赋值会让后一次把前一次整个盖掉。
    let mut options = serde_json::Map::new();
    if let Some(n) = req.max_tokens {
        options.insert("num_predict".into(), serde_json::json!(n));
    }
    if let Some(w) = req.context_window {
        options.insert("num_ctx".into(), serde_json::json!(w));
    }
    if !options.is_empty() {
        body["options"] = serde_json::Value::Object(options);
    }
    body
}

/// 正常路径的请求体（带 `think`）。
fn chat_body(req: &ChatRequest<'_>) -> serde_json::Value {
    chat_body_with(req, false)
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

    let url = format!("{}/api/chat", normalize_base(req.base_url));
    let body = chat_body(&req);

    // 握手阶段也要能取消：连接、等响应、重试退避都可能卡住。`biased` 让
    // 取消先于请求分支被轮询——已经按了停止就不再发请求；drop 掉整个
    // 握手 future 也会关掉已建立的连接。
    //
    // 降级只有一种：明确写了 `think`（Off 或某个等级）而服务商不认这个字段时，
    // 去掉该键重发一次（回到 Auto）。Auto 本来就不写这个键，重发就是同一个
    // 请求体，不试。
    let resp = tokio::select! {
        biased;
        _ = cancel.cancelled() => return fail("已中断。"),
        r = crate::provider::shape::handshake_with_fallback(
            &body,
            |hint| match hint {
                crate::provider::shape::ShapeHint::Thinking
                    if req.thinking != ThinkingLevel::Auto =>
                {
                    let fallback = chat_body_with(&req, true);
                    (fallback != body).then_some(fallback)
                }
                _ => None,
            },
            |b| client.post(&url).json(b),
            notice,
            "发起对话",
            &url,
            &cancel,
        ) => r?,
    };

    let started = std::time::Instant::now();
    let mut stream = resp.bytes_stream();
    let mut buf: Vec<u8> = Vec::new();
    let mut stats = GenStats::default();
    // 内容块编号器：把「思考 → 正文 → 工具」的先后顺序固定下来。
    // 它只发规范化事件，不碰界面 Channel——收口和落库在 `SegmentStream`。
    let mut emitter = BlockEmitter::new();
    // 边推边累计：命令层拿不到事件流里的内容，落库要靠这份
    let mut text = String::new();
    let mut thinking = String::new();
    // 工具调用只累积、不解析——原因见 `ToolCallAccumulator`
    let mut calls = ToolCallAccumulator::new();
    // 停止原因。Ollama 在最后一行给 `done_reason`（`stop` / `length`）。
    let mut finish = FinishReason::Unknown;
    let mut finish_raw: Option<String> = None;
    // 收了多少行。一个字都没回来时要靠它区分「服务端没给数据」和「给了但没正文」
    let mut lines = 0usize;

    loop {
        // 取消要能打断「等下一块」本身，而不只是等到了再检查：本地模型
        // 静默挂起时，旧写法会一直卡在 `stream.next().await`，点停止没反应。
        // `biased` 让取消优先于同一时刻到达的数据块。
        let chunk = tokio::select! {
            biased;
            _ = cancel.cancelled() => break,
            chunk = stream.next() => chunk,
        };
        let Some(chunk) = chunk else { break };
        // 流读到一半断了：`text` 里是已经推给界面的正文，必须跟着错误一起带出去
        // （见 `KivaiError::Stream`）。
        let chunk = chunk
            .map_err(|e| KivaiError::stream(format!("读取模型的返回流失败：{e}"), text.clone()))?;
        buf.extend_from_slice(&chunk);

        // 按行切；最后可能剩半行，留在 buf 里等下一个 chunk
        while let Some(pos) = buf.iter().position(|&b| b == b'\n') {
            let line: Vec<u8> = buf.drain(..=pos).collect();
            if !line.iter().all(u8::is_ascii_whitespace) {
                lines += 1;
            }
            take_line(
                String::from_utf8_lossy(&line).trim(),
                started,
                &mut text,
                &mut thinking,
                &mut stats,
                &mut calls,
                &mut finish,
                &mut finish_raw,
                &mut emitter,
                sink,
            )?;
        }
    }

    // 收尾：流停了但 buf 里还剩最后一行的情况是真的会遇到——NDJSON 的最后一行
    // 未必带换行符，有的服务/代理就是不给。原来这行会被直接丢掉，
    // 而 `done: true` 和 token 统计**恰好都在这最后一行上**。
    if !buf.is_empty() {
        lines += 1;
        take_line(
            String::from_utf8_lossy(&buf).trim(),
            started,
            &mut text,
            &mut thinking,
            &mut stats,
            &mut calls,
            &mut finish,
            &mut finish_raw,
            &mut emitter,
            sink,
        )?;
    }

    if stats.duration_ms == 0 {
        stats.duration_ms = started.elapsed().as_millis().max(1) as u64;
    }

    // 正常收口：把还开着的正文/思考块补上权威 end。流中途报错的路径不会走到
    // 这里，调用方的 `SegmentStream::finish` 会用已经收到的增量兜底。
    emitter.finish(sink);

    // 什么都没回来就报错，别让界面变成「问了一句、答复凭空消失」——
    // 空的助手消息不落库，静默返回空串的后果就是那条消息在屏幕上彻底不见了。
    // 只有推理没有正文的情况**不算**（带思考的模型可能把额度全用在推理上），
    // 那种由界面上一句解释来兜底。
    //
    // `calls.is_empty()` 那一项不是可有可无的：**模型决定调工具时正文本来就是空的**，
    // 它把话都说在工具调用里了。少这一项的后果是深度AI 的**每一轮**都被自己的兜底
    // 判成失败，报「模型一个字都没返回」——而模型其实干得好好的。
    if text.is_empty() && thinking.is_empty() && calls.is_empty() && !cancel.is_cancelled() {
        return fail(format!(
            "模型一个字都没返回（收到 {lines} 行）。\
             确认一下模型名对不对、`ollama serve` 那边有没有报错。"
        ));
    }

    // tok/s 用墙钟时间算，而不是 Ollama 报的 total_duration —— 后者只包含模型
    // 推理耗时，不含首次连接和加载模型的时间。用户感知到的是墙钟。
    if let Some(n) = stats.output_tokens {
        let secs = started.elapsed().as_secs_f64();
        if secs > 0.0 {
            stats.tokens_per_sec = Some(n as f64 / secs);
        }
    }

    // Ollama 原生的 `message.thinking` 不需要回传，但展示/落库仍要那一段文本。
    let thinking_blocks = if thinking.is_empty() {
        None
    } else {
        Some(vec![ThinkingBlock::text(thinking)])
    };
    Ok(ChatOutcome {
        text,
        thinking: thinking_blocks,
        stats,
        finish,
        finish_raw,
        tool_calls: calls.finish(),
    })
}

/// 处理 NDJSON 里的一行。
///
/// 抽出来是因为**流结束后的收尾也要用同一套逻辑**：最后一行（带 `done` 和统计
/// 的那行）常常没有换行符，留在缓冲里，必须再解析一次，否则统计全丢。
fn take_line(
    line: &str,
    started: Instant,
    text: &mut String,
    thinking: &mut String,
    stats: &mut GenStats,
    calls: &mut ToolCallAccumulator,
    finish: &mut FinishReason,
    finish_raw: &mut Option<String>,
    emitter: &mut BlockEmitter,
    sink: &mut (dyn FnMut(ContentEvent) + Send),
) -> Result<()> {
    if line.is_empty() {
        return Ok(());
    }

    let v: serde_json::Value = serde_json::from_str(line).map_err(|e| {
        KivaiError::stream(
            format!("看不懂模型返回的一段内容：{e}\n{line}"),
            text.clone(),
        )
    })?;

    // Ollama 会在流中途用 error 字段报错（比如模型加载失败）。HTTP 已经是 200，
    // 没有状态码，只能按原话分类（上下文溢出等）。
    if let Some(err) = api_error(&v) {
        return Err(KivaiError::stream_kind(
            format!("模型报错：{err}"),
            text.clone(),
            classify_stream_failure(&err),
        ));
    }

    // 推理过程。带思考的模型（qwen3 系等）回答前会先吐一大段这个，
    // 期间 `content` 一直是空的——不推给界面的话，那边会显得像卡死。
    if let Some(piece) = v["message"]["thinking"].as_str()
        && !piece.is_empty()
    {
        if stats.first_token_ms.is_none() {
            stats.first_token_ms = Some(started.elapsed().as_millis().max(1) as u64);
        }
        thinking.push_str(piece);
        emitter.thinking(piece, sink);
    }

    if let Some(piece) = v["message"]["content"].as_str()
        && !piece.is_empty()
    {
        if stats.first_token_ms.is_none() {
            stats.first_token_ms = Some(started.elapsed().as_millis().max(1) as u64);
        }
        text.push_str(piece);
        emitter.text(piece, sink);
    }

    // 工具调用。Ollama 的 `tool_calls` **通常是一次给全的**（不是分片），所以
    // 这里走 `push_whole`；但仍然按数组顺序收，因为一行里带多个调用是正常的。
    //
    // 解析器写宽容，因为**这一块的形状随 Ollama 版本变**：
    // - `arguments` 有的版本给对象、有的给字符串 → 两种都收
    // - `id` 有的版本压根没有 → 交给 `finish()` 补
    // 实测的原始 NDJSON 记在 `live_tests.rs::ollama_tool_call_shape` 的注释里。
    if let Some(arr) = v["message"]["tool_calls"].as_array() {
        // 工具调用也算首 token：这一轮可能只有工具调用、没有正文。
        if stats.first_token_ms.is_none() && !arr.is_empty() {
            stats.first_token_ms = Some(started.elapsed().as_millis().max(1) as u64);
        }
        for tc in arr {
            let name = tc["function"]["name"].as_str().unwrap_or_default();
            if name.is_empty() {
                continue;
            }
            let args = match &tc["function"]["arguments"] {
                // 已经是字符串：原样收（可能本身就是坏 JSON，那也是原样留痕）
                Value::String(s) => s.clone(),
                // 对象：序列化成文本，之后 agent 循环统一按文本解析
                Value::Object(_) | Value::Array(_) => tc["function"]["arguments"].to_string(),
                // 缺参数或者给了个 null：当作「没有参数」，别让下游收到字符串 "null"
                _ => "{}".to_string(),
            };
            let slot = calls.push_whole(tc["id"].as_str(), name, args.clone());
            // Ollama 是一次给全的，所以这里直接走完 start → delta → end。
            // id 缺省时用和 `finish()` 完全相同的补法，界面和落库才对得上。
            let id = tc["id"]
                .as_str()
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| format!("call_{slot}"));
            let block = emitter.tool_block(sink);
            sink(ContentEvent::ToolCallStart {
                index: block,
                id: id.clone(),
                name: name.to_string(),
            });
            if !args.is_empty() {
                sink(ContentEvent::ToolCallDelta {
                    index: block,
                    text: args.clone(),
                });
            }
            sink(ContentEvent::ToolCallEnd {
                index: block,
                id,
                name: name.to_string(),
                arguments: args,
            });
        }
    }

    if v["done"].as_bool() == Some(true) {
        if let Some(reason) = v["done_reason"].as_str() {
            *finish = finish_reason(reason);
            *finish_raw = Some(reason.to_string());
        }
        stats.output_tokens = v["eval_count"].as_u64();
        stats.prompt_tokens = v["prompt_eval_count"].as_u64();
        // 和 OpenAI 那边一样：单次请求里两者相同，分开记是为了多轮合并后
        // 上下文用量不跟着请求次数累加。
        stats.context_tokens = stats.prompt_tokens;
        // Ollama 报的是纳秒，转成毫秒
        stats.duration_ms = v["total_duration"]
            .as_u64()
            .map(|ns| ns / 1_000_000)
            .unwrap_or(0);
    }

    Ok(())
}

/// 批量 embedding：`POST /api/embed`（Ollama 0.2+）。
///
/// 旧版 Ollama 只有 `/api/embeddings`（单条），这里不退回去：批量接口已经是
/// 当前稳定版的标准，退回去会让回填 425 条变成 425 次请求。
pub async fn embed(
    client: &reqwest::Client,
    base_url: &str,
    model: &str,
    inputs: &[String],
) -> Result<Vec<Vec<f32>>> {
    let url = format!("{}/api/embed", normalize_base(base_url));
    let body = serde_json::json!({ "model": model, "input": inputs });
    let resp = client
        .post(&url)
        .json(&body)
        .send()
        .await
        .map_err(|e| http_err(e, "计算记忆向量", &url))?;
    let v = json_response(resp, &url, "计算记忆向量").await?;

    if let Some(err) = api_error(&v) {
        return fail(format!("embedding 报错：{err}"));
    }
    let arr = v["embeddings"]
        .as_array()
        .ok_or_else(|| KivaiError::Msg(format!("{url} 没有返回 Ollama 的 embedding 结构")))?;
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        let vec = item
            .as_array()
            .ok_or_else(|| KivaiError::Msg(format!("{url} 的 embedding 条目不是数组")))?;
        out.push(
            vec.iter()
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
    use crate::domain::{ChatMessage, ThinkingLevel};

    fn body_for(thinking: ThinkingLevel) -> serde_json::Value {
        let msgs = vec![ChatMessage::user("你好")];
        chat_body(&ChatRequest {
            base_url: "http://127.0.0.1:11434",
            api_key: None,
            model: "qwen35-4b",
            messages: &msgs,
            thinking,
            tools: None,
            context_window: None,
            max_tokens: None,
        })
    }

    /// 会话档位「关闭」= 请求体里必须真的有 `think: false`。
    ///
    /// 少了这一条，字段名写错（比如写成 `thinking`）也是「测试全绿」——
    /// 因为那种情况下模型只是照常思考，什么都不报。
    #[test]
    fn thinking_off_is_actually_sent() {
        let body = body_for(ThinkingLevel::Off);
        assert_eq!(body["think"], serde_json::json!(false));
    }

    /// 「自动」= 这个字段根本不出现。
    ///
    /// 断言的是「键不存在」而不是「值是 true」：发 `think: true` 对不支持思考的模型
    /// 会报错，对支持的模型又毫无作用（见 `chat_body` 上的实测记录），所以正确做法
    /// 就是不发。这条测试锁住这个决定，免得以后有人「顺手」把它补上。
    #[test]
    fn thinking_auto_omits_the_field_entirely() {
        let body = body_for(ThinkingLevel::Auto);
        assert!(
            body.get("think").is_none(),
            "自动档不该出现 think 字段，实际：{body}"
        );
    }

    fn body_pair(thinking: ThinkingLevel) -> (serde_json::Value, serde_json::Value) {
        let msgs = vec![ChatMessage::user("你好")];
        let r = ChatRequest {
            base_url: "http://127.0.0.1:11434",
            api_key: None,
            model: "qwen35-4b",
            messages: &msgs,
            thinking,
            tools: None,
            context_window: None,
            max_tokens: None,
        };
        (chat_body_with(&r, false), chat_body_with(&r, true))
    }

    /// 细分档位按 Ollama 的等级字符串发；Minimal 映射到最接近的 low。
    #[test]
    fn thinking_levels_are_sent_as_ollama_strings() {
        for (level, want) in [
            (ThinkingLevel::Minimal, "low"),
            (ThinkingLevel::Low, "low"),
            (ThinkingLevel::Medium, "medium"),
            (ThinkingLevel::High, "high"),
        ] {
            let body = body_for(level);
            assert_eq!(body["think"], serde_json::json!(want), "{level:?}");
        }
    }

    /// 降级重试只去掉 `think` 键（回到 Auto），**不**再发一遍原值——
    /// 那是同一个请求体，重发没有任何意义。
    #[test]
    fn fallback_body_drops_the_think_key() {
        for level in [
            ThinkingLevel::Off,
            ThinkingLevel::Minimal,
            ThinkingLevel::Low,
            ThinkingLevel::Medium,
            ThinkingLevel::High,
        ] {
            let (normal, fallback) = body_pair(level);
            assert!(normal.get("think").is_some(), "{level:?}：{normal}");
            assert!(fallback.get("think").is_none(), "{level:?}：{fallback}");
            assert_ne!(normal, fallback, "{level:?}");
        }
    }

    /// Auto 档本来就不写 `think`，降级体和正常体一样，不该重发。
    #[test]
    fn auto_body_is_identical_under_fallback() {
        let (normal, fallback) = body_pair(ThinkingLevel::Auto);
        assert_eq!(normal, fallback);
    }

    #[test]
    fn body_carries_model_and_messages() {
        let body = body_for(ThinkingLevel::Auto);
        assert_eq!(body["model"], serde_json::json!("qwen35-4b"));
        assert_eq!(body["stream"], serde_json::json!(true));
        assert_eq!(body["messages"][0]["role"], serde_json::json!("user"));
        assert_eq!(body["messages"][0]["content"], serde_json::json!("你好"));
    }

    /// 摘要消息在 messages[1]：Ollama 原样带 system 消息和位置。
    #[test]
    fn summary_message_keeps_its_position_in_messages() {
        let msgs = vec![
            ChatMessage::system("base"),
            ChatMessage::system("summary"),
            ChatMessage::user("hi"),
        ];
        let body = chat_body(&ChatRequest {
            base_url: "http://127.0.0.1:11434",
            api_key: None,
            model: "qwen35-4b",
            messages: &msgs,
            thinking: ThinkingLevel::Auto,
            tools: None,
            context_window: None,
            max_tokens: None,
        });
        assert_eq!(body["messages"][0]["role"], serde_json::json!("system"));
        assert_eq!(body["messages"][0]["content"], serde_json::json!("base"));
        assert_eq!(body["messages"][1]["role"], serde_json::json!("system"));
        assert_eq!(body["messages"][1]["content"], serde_json::json!("summary"));
        assert_eq!(body["messages"][2]["role"], serde_json::json!("user"));
    }

    /// 窗口要真的落在 `options.num_ctx` 上——不发的话 Ollama 会按显存自己挑，
    /// 同一份提示词在不同机器上被截断的位置就不一样。
    #[test]
    fn context_window_becomes_num_ctx() {
        let msgs = vec![ChatMessage::user("你好")];
        let body = chat_body(&ChatRequest {
            base_url: "http://127.0.0.1:11434",
            api_key: None,
            model: "qwen35-4b",
            messages: &msgs,
            thinking: ThinkingLevel::Auto,
            tools: None,
            context_window: Some(32_768),
            max_tokens: None,
        });
        assert_eq!(body["options"]["num_ctx"], serde_json::json!(32_768));
    }

    /// 主对话也要把「最大输出」落成 `num_predict`，而且和 `num_ctx` 合并在同一个
    /// `options` 里——分两次赋值会让后一次盖掉前一次。
    #[test]
    fn chat_body_merges_num_predict_and_num_ctx() {
        let msgs = vec![ChatMessage::user("你好")];
        let body = chat_body(&ChatRequest {
            base_url: "http://127.0.0.1:11434",
            api_key: None,
            model: "qwen35-4b",
            messages: &msgs,
            thinking: ThinkingLevel::Auto,
            tools: None,
            context_window: Some(32_768),
            max_tokens: Some(2_000),
        });
        assert_eq!(body["options"]["num_predict"], serde_json::json!(2_000));
        assert_eq!(body["options"]["num_ctx"], serde_json::json!(32_768));

        // 没填输出上限时只发窗口，`num_predict` 不出现。
        let plain = chat_body(&ChatRequest {
            base_url: "http://127.0.0.1:11434",
            api_key: None,
            model: "qwen35-4b",
            messages: &msgs,
            thinking: ThinkingLevel::Auto,
            tools: None,
            context_window: Some(32_768),
            max_tokens: None,
        });
        assert!(plain["options"].get("num_predict").is_none());
    }

    /// 后台补全的 `options` 里可能同时有 `num_predict` 和 `num_ctx`：以前两次
    /// `body["options"] = …` 会让后一次整个盖掉前一次，输出上限就这么悄悄没了。
    #[test]
    fn complete_body_merges_num_predict_and_num_ctx() {
        let msgs = vec![ChatMessage::user("你好")];
        let body = complete_body(
            "qwen3",
            &msgs,
            crate::provider::CompleteOptions {
                think_off: true,
                max_tokens: Some(2_000),
                context_window: Some(32_768),
            },
        );
        assert_eq!(body["options"]["num_predict"], serde_json::json!(2_000));
        assert_eq!(body["options"]["num_ctx"], serde_json::json!(32_768));
        assert_eq!(body["think"], serde_json::json!(false));

        // 两个都没有时 `options` 键根本不出现。
        let plain = complete_body(
            "qwen3",
            &msgs,
            crate::provider::CompleteOptions {
                think_off: false,
                max_tokens: None,
                context_window: None,
            },
        );
        assert!(plain.get("options").is_none(), "实际：{plain}");
    }

    fn spec() -> crate::domain::ToolSpec {
        crate::domain::ToolSpec {
            name: "kivai_list_dir".into(),
            description: "列出一个目录里的文件".into(),
            parameters: serde_json::json!({ "type": "object", "properties": {} }),
        }
    }

    /// 一个把内容事件直接丢掉的上报口。这里只关心 `take_line` 把工具调用收进
    /// 累积器没有，不关心它往事件层推了什么。
    fn drop_sink() -> impl FnMut(ContentEvent) {
        |_| {}
    }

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
        let old = serde_json::to_string(&serde_json::json!({ "messages": msgs })).unwrap();
        let new = serde_json::to_string(&serde_json::json!({ "messages": wire_messages(&msgs) })).unwrap();
        assert_eq!(new, old, "不带工具时的形状必须一字不变");
    }

    /// 带图的 user 消息：多一个 `images` 键，值是**裸 base64**（不带 `data:` 前缀）。
    ///
    /// 这是 Ollama 和 OpenAI 最不一样的一处形状；写成 OpenAI 的 data URL 会被
    /// 它当成坏图，而且报错只是一句「invalid image」。
    #[test]
    fn wire_messages_carries_images_as_bare_base64_on_user_messages() {
        let msgs = vec![ChatMessage::user_with_images(
            "看看这个",
            vec![crate::domain::ImagePart {
                mime: "image/png".into(),
                data: "QUJD".into(),
            }],
        )];
        let v = &wire_messages(&msgs)[0];
        assert_eq!(v["content"], "看看这个", "正文还是字符串，不拆 parts");
        assert_eq!(v["images"][0], "QUJD");
    }

    /// 没有图片时连 `images` 键都不能有（维持老请求体一字不变），
    /// 而且 assistant / tool 上就算带了图也不写。
    #[test]
    fn wire_messages_omits_images_when_there_are_none_or_role_is_not_user() {
        let plain = wire_messages(&[ChatMessage::user("你好")]);
        assert!(plain[0].get("images").is_none(), "实际：{plain:?}");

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
            let v = &wire_messages(&msgs)[0];
            assert!(v.get("images").is_none(), "{role} 不该带 images：{v}");
        }
    }

    /// 带工具时，`tools` 键要出现，形状是 `{"type":"function","function":…}`。
    ///
    /// 原本以为 Ollama 要的是裸声明（`ToolSpec` 直接序列化出来的样子），
    /// 这条测试当场打脸：它和 OpenAI 要的是**同一个形状**。所以两家共用
    /// `provider::tools_json`，免得改了一家忘了另一家。
    #[test]
    fn body_carries_tools_in_the_type_function_shape() {
        let msgs = vec![ChatMessage::user("看看目录")];
        let tools = vec![spec()];
        let body = chat_body(&ChatRequest {
            base_url: "http://127.0.0.1:11434",
            api_key: None,
            model: "qwen3",
            messages: &msgs,
            thinking: ThinkingLevel::Auto,
            tools: Some(&tools),
            context_window: None,
            max_tokens: None,
        });
        assert_eq!(body["tools"][0]["type"], "function");
        assert_eq!(body["tools"][0]["function"]["name"], "kivai_list_dir");
        assert_eq!(body["tools"][0]["function"]["parameters"]["type"], "object");
    }

    /// 空工具列表 = 这个键根本不出现。
    ///
    /// 不送 `tools: []`：老版本的 Ollama 会把空数组当成「给了一个没有名字的工具」。
    #[test]
    fn empty_tools_are_omitted_entirely() {
        let msgs = vec![ChatMessage::user("你好")];
        let body = chat_body(&ChatRequest {
            base_url: "http://127.0.0.1:11434",
            api_key: None,
            model: "qwen35-4b",
            messages: &msgs,
            thinking: ThinkingLevel::Auto,
            tools: Some(&[]),
            context_window: None,
            max_tokens: None,
        });
        assert!(body.get("tools").is_none(), "实际：{body}");
    }

    /// 回放助手那轮的 tool_calls 时，`arguments` 必须是**对象**、且没有 `id`。
    ///
    /// 我们内部存的是 JSON 文本（流式累积只能存文本），照原样发过去就成了
    /// `"arguments": "{\"path\":\"…\"}"` —— 那是字符串，Ollama 不认。
    #[test]
    fn wire_messages_turns_arguments_back_into_an_object() {
        let msgs = vec![ChatMessage {
            role: "assistant".into(),
            content: String::new(),
            images: Vec::new(),
            tool_calls: Some(vec![crate::domain::ToolCall {
                id: "call_1".into(),
                name: "kivai_list_dir".into(),
                arguments: r#"{"path":"E:\\proj"}"#.into(),
            }]),
            tool_call_id: None,
            thinking: None,
        }];
        let v = &wire_messages(&msgs)[0];
        assert!(v["tool_calls"][0]["function"]["arguments"].is_object(), "实际：{v}");
        assert_eq!(v["tool_calls"][0]["function"]["arguments"]["path"], r"E:\proj");
        assert!(v["tool_calls"][0].get("id").is_none(), "Ollama 没有 id 这一层");
        assert!(v["tool_calls"][0].get("type").is_none());
    }

    /// 一行 NDJSON 里的 `tool_calls` 要能被收下来，`arguments` 对象和字符串两种都收。
    ///
    /// ⚠️ 这两条 NDJSON 是**照文档形状手写的**，不是实测抄下来的。Ollama 这块随版本变，
    /// 真实形状要跑 `live_tests.rs::ollama_tool_call_shape` 才能确认。
    #[test]
    fn take_line_collects_tool_calls_in_both_argument_shapes() {
        let mut sink = drop_sink();
        let mut emitter = BlockEmitter::new();
        let mut text = String::new();
        let mut thinking = String::new();
        let mut stats = GenStats::default();
        let mut calls = ToolCallAccumulator::new();
        let mut finish = FinishReason::Unknown;
        let mut finish_raw = None;

        // 对象形状（Ollama 文档上的写法）
        let line = r#"{"message":{"role":"assistant","content":"","tool_calls":[{"function":{"name":"kivai_list_dir","arguments":{"path":"E:\\proj"}}}]},"done":false}"#;
        take_line(line, Instant::now(), &mut text, &mut thinking, &mut stats, &mut calls, &mut finish, &mut finish_raw, &mut emitter, &mut sink).unwrap();
        // 字符串形状（有的版本给 JSON 文本）
        let line = r#"{"message":{"role":"assistant","content":"","tool_calls":[{"id":"c9","function":{"name":"kivai_read_file","arguments":"{\"path\":\"E:\\a.txt\"}"}}]},"done":true}"#;
        take_line(line, Instant::now(), &mut text, &mut thinking, &mut stats, &mut calls, &mut finish, &mut finish_raw, &mut emitter, &mut sink).unwrap();

        let got = calls.finish();
        assert_eq!(got.len(), 2, "两次调用都要收到：{got:?}");
        assert_eq!(got[0].name, "kivai_list_dir");
        assert_eq!(got[0].arguments, r#"{"path":"E:\\proj"}"#);
        assert_eq!(got[1].name, "kivai_read_file");
        assert_eq!(got[1].arguments, r#"{"path":"E:\a.txt"}"#);
        // 有 id 用给的，没有的补一个——两种都要非空
        assert_eq!(got[1].id, "c9");
        assert!(!got[0].id.is_empty());
    }

    /// 工具调用那一行**不能**被判成「模型一个字都没返回」的那一类。
    ///
    /// 这是空正文兜底里那个 `calls.is_empty()` 的意义：模型决定调工具时正文本来就
    /// 是空的。少了它，深度AI 每一轮都会被自己的兜底打成失败。
    #[test]
    fn tool_calls_count_as_something_being_returned() {
        let mut sink = drop_sink();
        let mut emitter = BlockEmitter::new();
        let mut text = String::new();
        let mut thinking = String::new();
        let mut stats = GenStats::default();
        let mut calls = ToolCallAccumulator::new();
        let mut finish = FinishReason::Unknown;
        let mut finish_raw = None;

        let line = r#"{"message":{"role":"assistant","content":"","tool_calls":[{"function":{"name":"kivai_list_dir","arguments":{"path":"E:\\"}}}]},"done":true}"#;
        take_line(line, Instant::now(), &mut text, &mut thinking, &mut stats, &mut calls, &mut finish, &mut finish_raw, &mut emitter, &mut sink).unwrap();

        assert!(text.is_empty(), "这一轮本来就没有正文");
        assert!(!calls.is_empty(), "但收了工具调用，不该被当成「什么都没返回」");
    }
}
