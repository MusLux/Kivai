//! 请求形状错误的识别与「一次降级重试」。
//!
//! 会话历史由 canonical 层统一决定：回放哪些轮、吃多少预算只跟 Kivai 走，不跟协议走。
//! 但同一份历史编码到各家协议时，wire 层可能还差一个必需字段（工具结果配对、思考
//! 签名、推理回传）。这类 400/422 说的是**请求形状**不合法，不是「这个模型不能聊天」，
//! 所以：
//!
//! 1. 不能把它记进能力缓存（那会把模型锁十分钟）；
//! 2. 适配层有降级手段时，用**同一份 canonical 消息**重编码一次再发；
//! 3. 没有降级手段就原样上报，并明确告诉用户这是格式兼容问题。
//!
//! 这里只做协议无关的判定和握手重试；具体怎么降级由每个适配器的闭包决定。

use super::{api_error, ensure_success, is_context_overflow, looks_like_quota, send_with_retry, tools_unsupported};
use crate::error::{fail, KivaiError, Result};
use serde_json::Value;
use tokio_util::sync::CancellationToken;

/// 服务商的 400/422 指向哪一类形状问题。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ShapeHint {
    /// 思考块/签名不被接受，或者必须原样回传但我们没有。
    Thinking,
    /// 服务商要求历史 assistant 轮回传推理字段（DeepSeek 系）。
    ReasoningEcho,
    /// 服务商不接受我们回传的推理字段。
    ReasoningUnwanted,
    /// 工具调用与工具结果的配对不合法。
    ToolPairing,
    /// Responses 专有参数不被接受（`reasoning.effort`、`include`、`encrypted_content`、
    /// `max_output_tokens`、`previous_response_id`）。去掉可选参数即可重试。
    ResponsesParam,
    /// Responses 的推理项/工具项回放顺序不被接受：去掉回放的推理项再试一次。
    ResponsesReplay,
    /// Responses 的 `input` 数组里有服务商不认识的项形状（常见是 system 角色）。
    /// 改成把 system 挪进顶层的 `instructions` 再试一次。
    ResponsesInput,
}

/// 可识别的形状问题里，先排除这些**不是形状**的 400。
///
/// 判错方向同样是不对称的：多排除一个只是少一次自动重试，退回今天的样子；
/// 少排除一个会拿鉴权/审核错误去重发，白白多发一次请求。
fn is_non_shape(text: &str) -> bool {
    if is_context_overflow(text) || tools_unsupported(text) || looks_like_quota(text) {
        return true;
    }
    let m = text.to_ascii_lowercase();
    const NEEDLES: &[&str] = &[
        "api key",
        "apikey",
        "unauthorized",
        "authentication",
        "invalid token",
        "rate limit",
        "rate_limit",
        "too many requests",
        "content policy",
        "content_filter",
        "moderation",
        "safety system",
    ];
    NEEDLES.iter().any(|n| m.contains(n))
}

fn has_any(m: &str, needles: &[&str]) -> bool {
    needles.iter().any(|n| m.contains(n))
}

/// 从一次 400/422 的响应体里认出可修的请求形状问题。
///
/// 只接受 400/422：别的状态码（鉴权、余额、限流、5xx、404）不在这里处理。
pub(crate) fn hint(status: u16, body: &str) -> Option<ShapeHint> {
    if !matches!(status, 400 | 422) {
        return None;
    }
    // 服务商原话优先；JSON 解析不出来才退回去截原始响应体。
    let detail = serde_json::from_str::<Value>(body)
        .ok()
        .and_then(|v| api_error(&v))
        .unwrap_or_else(|| body.chars().take(4096).collect());
    let m = detail.to_ascii_lowercase();
    if m.trim().is_empty() || is_non_shape(&m) {
        return None;
    }

    let reasoning_field = has_any(&m, &["reasoning_content", "reasoning content"]);
    let unsupported = has_any(
        &m,
        &[
            "not supported",
            "unsupported",
            "unrecognized",
            "unknown",
            "extra inputs are not permitted",
            "not permitted",
            "not allowed",
        ],
    );
    let required = has_any(
        &m,
        &[
            "must be passed back",
            "must be passed",
            "required",
            "missing",
            "not provided",
            "must be included",
            "thinking mode",
        ],
    );

    // 顺序不能换：同一句话可能同时出现 reasoning 和 tool 字样，先认更具体的。
    if reasoning_field && unsupported {
        return Some(ShapeHint::ReasoningUnwanted);
    }
    if reasoning_field && required {
        return Some(ShapeHint::ReasoningEcho);
    }

    // Responses 的 `input` 项形状不被接受。Agnes 这类严格实现会直接报
    // `data did not match any variant of untagged enum ResponseInput`，
    // 不自带具体字段名。最常见的原因是 `input` 里出现了 `role: "system"`。
    if m.contains("untagged enum responseinput")
        || (m.contains("did not match any variant") && m.contains("input"))
    {
        return Some(ShapeHint::ResponsesInput);
    }

    // Responses 的可选参数：不认时整条请求 400。只认字段名，不认 `reasoning`
    // 这种泛词——非推理模型也可能说一句「reasoning is not supported」，那更像
    // 能力问题，交给下面的思考块判定。
    let responses_param = has_any(
        &m,
        &[
            "reasoning.effort",
            "reasoning effort",
            "reasoning.summary",
            "reasoning summary",
            "'include'",
            "\"include\"",
            "encrypted_content",
            "max_output_tokens",
            "previous_response_id",
        ],
    );
    if responses_param && unsupported {
        return Some(ShapeHint::ResponsesParam);
    }

    // Responses 的回放形状：推理项必须紧跟着它的产出项，输入项顺序不对，
    // 或工具结果找不到对应调用。
    const REPLAY_PHRASES: &[&str] = &[
        "without its required following item",
        "items are not in the correct order",
        "not in the correct order",
        "no tool call found for function call output",
        "function call output with call_id",
    ];
    if has_any(&m, REPLAY_PHRASES) || (m.contains("reasoning item") && m.contains("not found")) {
        return Some(ShapeHint::ResponsesReplay);
    }

    // 工具配对：各家句式差别很大，按实测/文档里的完整短语认，避免误伤
    // 「tools is not supported」这类能力错误（上面已经排除了）。
    const PAIRING_PHRASES: &[&str] = &[
        "must be followed by tool messages",
        "did not have response messages",
        "must be a response to a preceeding message with 'tool_calls'",
        "must be a response to a preceding message with 'tool_calls'",
        "tool_use ids were found without",
        "each tool_use block must have a corresponding tool_result",
        "tool_result blocks immediately after",
        "no tool output found for function call",
        "tool_call_id did not have a response",
    ];
    if has_any(&m, PAIRING_PHRASES) {
        return Some(ShapeHint::ToolPairing);
    }

    // 思考块/签名：单独一个 `signature` 不认（可能是请求签名、鉴权），
    // 必须同时出现 thinking 字样和一条能说明是块校验的线索。
    let mentions_thinking = has_any(&m, &["thinking", "redacted_thinking"]);
    let thinking_clue = has_any(
        &m,
        &[
            "signature",
            "blocks",
            "budget_tokens",
            "not supported",
            "unsupported",
            "unrecognized",
            "unknown",
            "extra inputs",
            "not permitted",
            "must be passed back",
        ],
    );
    if mentions_thinking && thinking_clue {
        return Some(ShapeHint::Thinking);
    }

    None
}

/// 从已经分类好的错误里取形状提示（只认握手阶段的 HTTP 状态错误）。
pub(crate) fn hint_from_error(e: &KivaiError) -> Option<ShapeHint> {
    hint(e.status()?, e.body()?)
}

/// 第一次服务商原话，给重试仍失败时的错误文案用。
fn first_detail(first: &KivaiError) -> String {
    let raw = first
        .body()
        .and_then(|b| serde_json::from_str::<Value>(b).ok())
        .and_then(|v| api_error(&v))
        .or_else(|| first.body().map(str::to_string))
        .unwrap_or_else(|| first.to_string());
    let s = raw.trim();
    let mut out: String = s.chars().take(300).collect();
    if s.chars().count() > 300 {
        out.push('…');
    }
    out
}

/// 第二次仍失败时，把「已经按兼容形状试过一次」和第一次原话补进文案。
///
/// 状态码、`Retry-After`、响应体和分类**保留第二次的**：第二次才是最终结论。
pub(crate) fn annotate_retried(second: KivaiError, first: &KivaiError) -> KivaiError {
    let note = format!(
        "\n\n已按兼容形状重试一次，仍然失败。第一次服务商的说明：{}",
        first_detail(first)
    );
    match second {
        KivaiError::HttpStatus {
            status,
            retry_after_ms,
            body,
            message,
            kind,
        } => KivaiError::HttpStatus {
            status,
            retry_after_ms,
            body,
            message: format!("{message}{note}"),
            kind,
        },
        KivaiError::Msg(m) => KivaiError::Msg(format!("{m}{note}")),
        other => other,
    }
}

/// 发第一次请求；如果服务商以「请求形状」为由拒绝，用降级后的请求体重发一次。
///
/// 参数：
/// - `first_body`：第一次实际发出去的请求体，只用来判断降级体是否真的不同；
/// - `fallback_body`：给定形状提示，返回降级请求体（`None` = 这类问题没有降级手段）；
/// - `make_request`：把请求体变成一条带鉴权头的请求；
/// - `notice`：给界面的状态提示（`""` 清空）；
/// - `what` / `url`：错误文案用。
///
/// 只在握手阶段使用：响应体还没开始读，`sink` 一次都没发过事件，重发不会拼接重复。
/// 流已经开始之后的错误**不**走这里。
#[allow(clippy::too_many_arguments)]
pub(crate) async fn handshake_with_fallback<B, R>(
    first_body: &Value,
    fallback_body: B,
    make_request: R,
    notice: &mut (dyn FnMut(&str) + Send),
    what: &str,
    url: &str,
    cancel: &CancellationToken,
) -> Result<reqwest::Response>
where
    B: Fn(ShapeHint) -> Option<Value> + Send,
    R: Fn(&Value) -> reqwest::RequestBuilder + Send,
{
    if cancel.is_cancelled() {
        return fail("已中断。");
    }

    let resp = send_with_retry(|| make_request(first_body), what, url).await?;
    let first_err = match ensure_success(resp, url, what).await {
        Ok(resp) => return Ok(resp),
        Err(e) => e,
    };

    let Some(hint) = hint_from_error(&first_err) else {
        return Err(first_err);
    };
    let Some(second_body) = fallback_body(hint) else {
        return Err(first_err);
    };
    // 字符串判据可能误判；降级体和第一次一样时重发毫无意义，直接报原错。
    if second_body == *first_body {
        return Err(first_err);
    }
    if cancel.is_cancelled() {
        return fail("已中断。");
    }

    eprintln!("[provider] {what}：{url} 拒绝了请求形状（{hint:?}），用兼容形状重试一次");
    notice("接入点拒绝了请求形状，正在用兼容形状重试…");

    let resp = match send_with_retry(|| make_request(&second_body), what, url).await {
        Ok(r) => r,
        Err(e) => {
            notice("");
            return Err(annotate_retried(e, &first_err));
        }
    };
    match ensure_success(resp, url, what).await {
        Ok(r) => {
            notice("");
            Ok(r)
        }
        Err(e) => {
            notice("");
            Err(annotate_retried(e, &first_err))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::FailureKind;
    use serde_json::json;

    #[test]
    fn recognizes_the_four_shape_classes() {
        let cases = [
            (
                "The `reasoning_content` in the thinking mode must be passed back to the API.",
                ShapeHint::ReasoningEcho,
            ),
            (
                "Unsupported parameter: `reasoning_content` is not supported for this model.",
                ShapeHint::ReasoningUnwanted,
            ),
            (
                "An assistant message with 'tool_calls' must be followed by tool messages \
                 responding to each 'tool_call_id'. The following tool_call_ids did not have \
                 response messages: call_1",
                ShapeHint::ToolPairing,
            ),
            (
                "messages.1.content.0.thinking.signature: Field required",
                ShapeHint::Thinking,
            ),
        ];
        for (text, want) in cases {
            let body = json!({ "error": { "message": text } }).to_string();
            assert_eq!(hint(400, &body), Some(want), "{text}");
        }
        assert_eq!(
            hint(422, &json!({"error": {"message": cases[0].0}}).to_string()),
            Some(ShapeHint::ReasoningEcho)
        );
    }

    #[test]
    fn recognizes_responses_shape_classes() {
        let cases = [
            (
                "Unsupported parameter: 'reasoning.effort' is not supported with this model.",
                ShapeHint::ResponsesParam,
            ),
            (
                "Unknown parameter: 'include'.",
                ShapeHint::ResponsesParam,
            ),
            (
                "Item 'rs_123' of type 'reasoning' was provided without its required following item.",
                ShapeHint::ResponsesReplay,
            ),
            (
                "No tool call found for function call output with call_id call_abc.",
                ShapeHint::ResponsesReplay,
            ),
            (
                "Invalid JSON data: Failed to deserialize the JSON body into the target type: \
                 input: data did not match any variant of untagged enum ResponseInput at line 1 \
                 column 26880",
                ShapeHint::ResponsesInput,
            ),
        ];
        for (text, want) in cases {
            let body = json!({ "error": { "message": text } }).to_string();
            assert_eq!(hint(400, &body), Some(want), "{text}");
        }
    }

    #[test]
    fn non_shape_failures_return_none() {
        let cases = [
            "This model's maximum context length is 65536 tokens.",
            "tools is not supported by this model",
            "Insufficient balance, please recharge your account.",
            "Incorrect API key provided.",
            "Your request was rejected by the safety system.",
            "Rate limit reached for requests.",
            "The model `gpt-x` does not exist.",
            "Request entity too large",
            "Some completely unrelated bad request.",
        ];
        for text in cases {
            let body = json!({ "error": { "message": text } }).to_string();
            assert_eq!(hint(400, &body), None, "{text}");
        }
        // 状态码不是 400/422 的一律不归在这里。
        let shape = json!({"error": {"message": cases[0]}}).to_string();
        for status in [401, 404, 413, 429, 500] {
            assert_eq!(hint(status, &shape), None, "{status}");
        }
    }

    #[test]
    fn matches_only_the_provider_message_not_the_whole_json() {
        let body = json!({
            "error": {
                "message": "bad request",
                "type": "invalid_request_error",
                "param": "thinking",
                "code": "signature_mismatch",
            }
        })
        .to_string();
        // `param`/`code` 里虽然有 thinking/signature 字样，但原话是 `bad request`，
        // 不拿结构字段当判据。
        assert_eq!(hint(400, &body), None);
    }

    #[test]
    fn a_bare_signature_mention_is_not_thinking() {
        let body = json!({"error": {"message": "request signature mismatch"}}).to_string();
        assert_eq!(hint(400, &body), None);
    }

    #[test]
    fn annotate_keeps_second_classification_and_adds_first_words() {
        let first = KivaiError::http_status(
            400,
            None,
            r#"{"error":{"message":"first says tool pairing"}}"#,
            "第一次",
            FailureKind::Other,
        );
        let second = KivaiError::http_status(
            422,
            Some(1000),
            "second body",
            "第二次",
            FailureKind::Other,
        );
        let e = annotate_retried(second, &first);
        assert_eq!(e.status(), Some(422));
        assert_eq!(e.body(), Some("second body"));
        let text = e.to_string();
        assert!(text.contains("已按兼容形状重试一次"), "{text}");
        assert!(text.contains("first says tool pairing"), "{text}");
    }

    #[tokio::test]
    async fn retries_once_with_the_fallback_body() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let mut buf = [0u8; 8192];
            let (mut s, _) = listener.accept().await.unwrap();
            let _ = s.read(&mut buf).await;
            let body = br#"{"error":{"message":"An assistant message with 'tool_calls' must be followed by tool messages responding to each 'tool_call_id'."}}"#;
            let head = format!(
                "HTTP/1.1 400 Bad Request\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                body.len()
            );
            s.write_all(head.as_bytes()).await.unwrap();
            s.write_all(body).await.unwrap();

            let (mut s, _) = listener.accept().await.unwrap();
            let _ = s.read(&mut buf).await;
            s.write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\nconnection: close\r\n\r\nok")
                .await
                .unwrap();
        });

        let client = reqwest::Client::builder().build().unwrap();
        let url = format!("http://{addr}/");
        let cancel = CancellationToken::new();
        let first = json!({ "n": 1 });
        let mut tones = Vec::new();
        let mut notice = |s: &str| tones.push(s.to_string());
        let resp = handshake_with_fallback(
            &first,
            |hint| {
                assert_eq!(hint, ShapeHint::ToolPairing);
                Some(json!({ "n": 2 }))
            },
            |body| client.post(&url).json(body),
            &mut notice,
            "测试",
            &url,
            &cancel,
        )
        .await
        .unwrap();
        assert_eq!(resp.status(), 200);
        assert_eq!(tones.len(), 2, "{tones:?}");
        assert!(tones[0].contains("兼容形状"), "{tones:?}");
        assert_eq!(tones[1], "");
        server.await.unwrap();
    }

    #[tokio::test]
    async fn an_identical_fallback_body_is_not_resent() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;
        use std::time::Duration;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let mut buf = [0u8; 8192];
            let (mut s, _) = listener.accept().await.unwrap();
            let _ = s.read(&mut buf).await;
            let body = br#"{"error":{"message":"tool_call_id did not have a response"}}"#;
            let head = format!(
                "HTTP/1.1 400 Bad Request\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                body.len()
            );
            s.write_all(head.as_bytes()).await.unwrap();
            s.write_all(body).await.unwrap();
            // 不该有第二次连接。
            tokio::time::timeout(Duration::from_millis(300), listener.accept())
                .await
                .is_err()
        });

        let client = reqwest::Client::builder().build().unwrap();
        let url = format!("http://{addr}/");
        let cancel = CancellationToken::new();
        let first = json!({ "n": 1 });
        let mut notice = |_: &str| {};
        let err = handshake_with_fallback(
            &first,
            |_| Some(json!({ "n": 1 })),
            |body| client.post(&url).json(body),
            &mut notice,
            "测试",
            &url,
            &cancel,
        )
        .await
        .unwrap_err();
        assert_eq!(err.status(), Some(400));
        assert!(server.await.unwrap(), "不该重发");
    }

    #[tokio::test]
    async fn a_cancelled_request_is_not_sent() {
        let cancel = CancellationToken::new();
        cancel.cancel();
        let mut notice = |_: &str| {};
        let client = reqwest::Client::builder().build().unwrap();
        let err = handshake_with_fallback(
            &json!({}),
            |_| Some(json!({ "n": 2 })),
            |body| client.post("http://127.0.0.1:9/").json(body),
            &mut notice,
            "测试",
            "http://127.0.0.1:9/",
            &cancel,
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("已中断"), "{err}");
    }
}
