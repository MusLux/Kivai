//! 粗略的 token 估算。
//!
//! 两处上下文预算（一轮里的工具结果回收、跨轮回放的历史裁剪）都要用同一条尺子，
//! 所以放在这里，别各写一份——两份估法一旦漂移，用户看到的就是「一边说超了、
//! 另一边说没超」。
//!
//! 它不是分词器：CJK 按一字一 token、其余按四字符一 token。这个精度足够决定
//! 「要不要再省一轮」，也永远不会离谱到把预算算成十倍或十分之一。真正的硬上限
//! 仍然由各工具自己的输出上限和 provider 的上下文窗口兜底。

use crate::domain::ChatMessage;

/// 按给定密度估一段文本的 token：CJK 一字一 token，其余字符每 `chars_per_token`
/// 个算一 token。
fn approx_tokens_at(text: &str, chars_per_token: usize) -> usize {
    let mut cjk = 0usize;
    let mut rest = 0usize;
    for ch in text.chars() {
        if ch as u32 >= 0x2E80 {
            cjk += 1;
        } else {
            rest += 1;
        }
    }
    let per = chars_per_token.max(1);
    cjk + (rest + per - 1) / per + 1
}

/// 一条历史消息的内容大致占多少 token。
pub(crate) fn approx_tokens(text: &str) -> usize {
    approx_tokens_at(text, 4)
}

/// 结构化文本（工具参数 JSON、JSON 工具结果）的估算：ASCII 按 2 字符/token。
///
/// JSON 的标点、键名和转义比自然语言密得多；继续按 4 字符/token 会把工具回放
/// 低估一截，触发线就会「看着没超、发出去才超」。CJK 仍是一字一 token。
pub(crate) fn approx_structured_tokens(text: &str) -> usize {
    approx_tokens_at(text, 2)
}

/// 工具结果真正返回的正文：真实请求里的结果都被 [`crate::tools::result::wrap`]
/// 包成 `<result tool="…" status="…">\n…\n</result>`，JSON 判定要看里面那一段，
/// 不能只看开头（开头永远是 `<result`）。
fn wrapped_result_body(text: &str) -> Option<&str> {
    let trimmed = text.trim();
    let rest = trimmed.strip_prefix("<result")?;
    let open_end = rest.find('>')?;
    let body = rest[open_end + 1..].strip_suffix("</result>")?;
    Some(body.trim())
}

/// 一段工具结果像不像 JSON：先看首个非空字符，不解析；带 `<result>` 包裹的
/// 看包裹里面的正文。
///
/// 不把所有工具结果都按 2 字符/token 算：`kivai_shell` 这类结果常是带中文的
/// 命令输出，按 4 字符/token 已经接近实测；只把真正的 JSON 结果按结构化密度算。
pub(crate) fn looks_structured(text: &str) -> bool {
    let candidate = wrapped_result_body(text).unwrap_or(text);
    matches!(candidate.trim_start().chars().next(), Some('{') | Some('['))
}

/// 一段普通文本按内容形态选密度：JSON 用结构化口径，其余按自然语言。
pub(crate) fn estimate_text_tokens(text: &str) -> usize {
    if looks_structured(text) {
        approx_structured_tokens(text)
    } else {
        approx_tokens(text)
    }
}

/// 一张图片在请求里的大致成本。
///
/// 视觉 token 和像素有关，模型各家不一样；这里取一个偏保守的常数（和 Claude
/// Code 的 `IMAGE_MAX_TOKEN_SIZE` 一致），只用于「历史是不是太长」的判断，不会
/// 拿去计费。图片本身的大小上限在别处管。
pub(crate) const IMAGE_TOKENS: usize = 2_000;

/// 估算分账：普通文本和已按结构化密度校准过的部分分开记。
///
/// 触发线退化到估算时只对 `plain` 套 4/3 的保守放大；`structured`（工具参数、
/// JSON 结果、图片）已经按更贴合实测的口径校准过，再乘一遍 4/3 就是重复放大。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct TokenEstimate {
    pub plain: usize,
    pub structured: usize,
}

impl TokenEstimate {
    pub fn total(self) -> usize {
        self.plain.saturating_add(self.structured)
    }

    /// 退化估算进入压缩判断用的保守值：只放大普通文本。
    pub fn padded(self) -> usize {
        crate::context_budget::pad_estimate_tokens(self.plain)
            .saturating_add(self.structured)
    }

    pub fn merge(self, other: Self) -> Self {
        Self {
            plain: self.plain.saturating_add(other.plain),
            structured: self.structured.saturating_add(other.structured),
        }
    }
}

/// 一条 assistant 消息里的思考块在请求里也会重发（DeepSeek 思考模式要求
/// `reasoning_content` 原样回传，回放行也带着当时的思考快照）。只算正文会漏掉
/// 最大的一块——实测一轮回放里思考能占到十几万 token。
pub(crate) fn thinking_tokens(blocks: &Option<Vec<crate::domain::ThinkingBlock>>) -> usize {
    blocks.as_ref().map_or(0, |blocks| {
        blocks.iter().map(|b| approx_tokens(&b.text)).sum()
    })
}

/// 一条发给模型的消息占多少 token（分文本 / 结构化两部分）。
///
/// 工具调用也算：assistant 的 `tool_calls`（名字 + 原样 JSON 参数）、`thinking`
/// 和 `role="tool"` 的结果都会随每一次后续请求重发。只算 `content` 会低估一大截。
pub(crate) fn chat_message_estimate(m: &ChatMessage) -> TokenEstimate {
    let content = if m.role == "tool" && looks_structured(&m.content) {
        TokenEstimate {
            plain: 0,
            structured: approx_structured_tokens(&m.content),
        }
    } else {
        TokenEstimate {
            plain: approx_tokens(&m.content),
            structured: 0,
        }
    };
    let calls = m.tool_calls.as_ref().map_or(TokenEstimate::default(), |calls| {
        calls.iter().fold(TokenEstimate::default(), |acc, c| {
            acc.merge(TokenEstimate {
                plain: approx_tokens(&c.name),
                structured: approx_structured_tokens(&c.arguments),
            })
        })
    });
    let thinking = TokenEstimate {
        plain: thinking_tokens(&m.thinking),
        structured: 0,
    };
    let images = TokenEstimate {
        plain: 0,
        structured: m.images.len() * IMAGE_TOKENS,
    };
    content.merge(calls).merge(thinking).merge(images)
}

/// 一条发给模型的消息占多少 token（总数）。
pub(crate) fn chat_message_tokens(m: &ChatMessage) -> usize {
    chat_message_estimate(m).total()
}

/// 一组消息的估算（文本 / 结构化分开）。
pub(crate) fn messages_estimate(messages: &[ChatMessage]) -> TokenEstimate {
    messages
        .iter()
        .fold(TokenEstimate::default(), |acc, m| {
            acc.merge(chat_message_estimate(m))
        })
}

/// 一组消息的总 token。历史裁剪和本轮工具回收共用这一条尺子。
pub(crate) fn messages_tokens(messages: &[ChatMessage]) -> usize {
    messages_estimate(messages).total()
}

/// 按字符数留头尾，中间给省略标记。只给命令输出这种「头尾都有用」的结果用。
pub(crate) fn clip_chars_head_tail(
    text: &str,
    max_chars: usize,
    marker: fn(usize) -> String,
) -> String {
    let n = text.chars().count();
    if n <= max_chars {
        return text.to_string();
    }
    let head_len = max_chars / 2;
    let tail_len = max_chars - head_len;
    let head: String = text.chars().take(head_len).collect();
    let tail: String = text.chars().skip(n - tail_len).collect();
    format!("{head}\n\n{}\n\n{tail}", marker(n - max_chars))
}

/// 按 token 估算留头尾。重复调用不会越压越短（已经在上限内就原样返回）。
pub(crate) fn clip_tokens_head_tail(
    text: &str,
    max_tokens: usize,
    marker: fn(usize) -> String,
) -> String {
    // JSON 结果按结构化密度量、也按同一个密度裁；否则估算说超了、裁剪却按
    // 4 字符/token 觉得没超而原样返回，或者只裁掉一半。
    let structured = looks_structured(text);
    let measure = |s: &str| {
        if structured {
            approx_structured_tokens(s)
        } else {
            approx_tokens(s)
        }
    };
    if measure(text) <= max_tokens {
        return text.to_string();
    }
    let head_budget = max_tokens / 2;
    let tail_budget = max_tokens - head_budget;
    let head = take_token_prefix(text, head_budget, structured);
    let tail = take_token_suffix(text, tail_budget, structured);
    let omitted = text
        .chars()
        .count()
        .saturating_sub(head.chars().count() + tail.chars().count());
    format!("{head}\n\n{}\n\n{tail}", marker(omitted))
}

/// 取开头约 `max_tokens` 的文本。CJK 按 1 token/字、其他按 1/4（或结构化时
/// 1/2）算。
fn take_token_prefix(text: &str, max_tokens: usize, structured: bool) -> String {
    let budget = max_tokens.saturating_mul(4);
    let mut used = 0usize;
    let mut out = String::new();
    for ch in text.chars() {
        let cost = token_cost_quarters(ch, structured);
        if used + cost > budget {
            break;
        }
        used += cost;
        out.push(ch);
    }
    out
}

fn take_token_suffix(text: &str, max_tokens: usize, structured: bool) -> String {
    let budget = max_tokens.saturating_mul(4);
    let mut used = 0usize;
    let mut chars: Vec<char> = Vec::new();
    for ch in text.chars().rev() {
        let cost = token_cost_quarters(ch, structured);
        if used + cost > budget {
            break;
        }
        used += cost;
        chars.push(ch);
    }
    chars.into_iter().rev().collect()
}

fn token_cost_quarters(ch: char, structured: bool) -> usize {
    if (ch as u32) >= 0x2E80 {
        4
    } else if structured {
        2
    } else {
        1
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::{ImagePart, ThinkingBlock, ToolCall};

    #[test]
    fn structured_text_uses_two_chars_per_ascii_token() {
        let json = format!("{{\"command\":\"{}\"}}", "x".repeat(400));
        let structured = approx_structured_tokens(&json);
        let plain = approx_tokens(&json);
        assert!(
            structured > plain,
            "JSON 按 2 字符/token 必须比按 4 字符/token 大：plain={plain} structured={structured}"
        );
        // CJK 不受密度影响，仍是一字一 token。
        assert_eq!(approx_tokens("中文"), approx_structured_tokens("中文"));
    }

    #[test]
    fn chat_message_estimate_counts_thinking_and_tool_calls() {
        let mut m = ChatMessage::system("系统提示");
        m.thinking = Some(vec![ThinkingBlock::text("想".repeat(1_000))]);
        m.tool_calls = Some(vec![ToolCall {
            id: "c1".into(),
            name: "kivai_shell".into(),
            arguments: format!("{{\"command\":\"{}\"}}", "x".repeat(400)),
        }]);
        m.images = vec![ImagePart {
            mime: "image/png".into(),
            data: String::new(),
        }];

        let est = chat_message_estimate(&m);
        assert_eq!(
            est.plain,
            approx_tokens("系统提示")
                + approx_tokens(&"想".repeat(1_000))
                + approx_tokens("kivai_shell")
        );
        assert_eq!(
            est.structured,
            approx_structured_tokens(&m.tool_calls.as_ref().unwrap()[0].arguments)
                + IMAGE_TOKENS
        );
        assert_eq!(est.total(), chat_message_tokens(&m));
    }

    #[test]
    fn padded_estimate_only_pads_plain_text() {
        let est = TokenEstimate {
            plain: 300,
            structured: 1_000,
        };
        assert_eq!(
            est.padded(),
            crate::context_budget::pad_estimate_tokens(300) + 1_000
        );
    }

    #[test]
    fn json_tool_result_uses_structured_density() {
        let json = format!("{{\"items\":[\"{}\"]}}", "a".repeat(200));
        let mut tool = ChatMessage::user(json.clone());
        tool.role = "tool".into();
        let est = chat_message_estimate(&tool);
        assert_eq!(est.plain, 0);
        assert_eq!(est.structured, approx_structured_tokens(&json));

        let mut text = ChatMessage::user("命令输出\n已完成");
        text.role = "tool".into();
        let est = chat_message_estimate(&text);
        assert_eq!(est.structured, 0);
        assert_eq!(est.plain, approx_tokens("命令输出\n已完成"));
    }

    #[test]
    fn wrapped_json_tool_result_uses_structured_density() {
        // 真实工具结果统一包在 `<result tool="…" status="…">…</result>` 里。
        let json = format!("{{\"items\":[\"{}\"]}}", "a".repeat(200));
        let wrapped = format!("<result tool=\"kivai_list_dir\" status=\"ok\">\n{json}\n</result>");
        let mut tool = ChatMessage::user(wrapped.clone());
        tool.role = "tool".into();
        let est = chat_message_estimate(&tool);
        assert_eq!(est.plain, 0, "包裹里的 JSON 也要按结构化密度算，不能退回普通文本");
        assert_eq!(est.structured, approx_structured_tokens(&wrapped));
        assert!(est.total() > approx_tokens(&wrapped));

        let plain_wrapped = "<result tool=\"kivai_shell\" status=\"ok\">\n命令输出\n完成\n</result>";
        let mut plain = ChatMessage::user(plain_wrapped);
        plain.role = "tool".into();
        let est = chat_message_estimate(&plain);
        assert_eq!(est.structured, 0);
        assert_eq!(est.plain, approx_tokens(plain_wrapped));
    }

    #[test]
    fn clip_tokens_head_tail_respects_density() {
        let json = format!("{{\"items\":[\"{}\"]}}", "a".repeat(2_000));
        let clipped = clip_tokens_head_tail(&json, 100, |n| format!("…{n}…"));
        assert!(estimate_text_tokens(&clipped) <= 140, "裁剪后应接近给定上限");
        assert_ne!(clipped, json);
        // 普通文本仍按 4 字符/token 裁。
        let text = "字".repeat(500);
        let clipped = clip_tokens_head_tail(&text, 100, |n| format!("…{n}…"));
        assert!(approx_tokens(&clipped) <= 140);
    }
}
