//! 「这一句要不要联网」——**由模型判断，不是关键词表说了算**。
//!
//! 关键词只做第一道粗筛（明显是寒暄、纯写作、纯代码的句子不必花一次分类调用），
//! 过了粗筛的交给一个便宜的小模型回答一个 JSON。没有可用的小模型时，粗筛的结论
//! 就是结论——**宁可漏查，也不要每条消息都自作主张去搜**：搜索有成本、有延迟，
//! 而且「我没让你搜」本身就是一种冒犯。
//!
//! 用户直接贴了网址的，不分类：那就是明确要读这个页面。

use super::{Llm, WebRuntime};
use crate::domain::ChatMessage;
use crate::error::Result;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Decision {
    pub search: bool,
    pub query: String,
    /// 用户消息里直接出现的网址。非空时优先读它们，不再搜索。
    pub urls: Vec<String>,
}

pub async fn decide(rt: &WebRuntime, user_text: &str) -> Decision {
    let urls = urls_in(user_text);
    if !urls.is_empty() {
        return Decision {
            search: false,
            query: String::new(),
            urls,
        };
    }
    if !worth_checking(user_text) {
        return Decision::default();
    }

    // 有提炼器就用提炼器；没有的话，云端对话模型自己顺手判断一下。
    // 本地对话 + 没有提炼器时**不发这次调用**：本地模型跑一次分类要好几秒，
    // 为了一个「要不要搜」的问题让用户多等一轮不值得，直接用粗筛结论。
    let llm: Option<&Llm> = rt
        .extractor
        .as_ref()
        .map(|e| &e.llm)
        .or_else(|| (!rt.chat.local).then_some(&rt.chat.llm));

    match llm {
        // 分类只是一次很小的调用；12 秒还没回来说明这个模型不配合，
        // 不值得让用户继续等——直接用粗筛结论。
        Some(llm) => match tokio::time::timeout(
            std::time::Duration::from_secs(12),
            classify(rt, llm, user_text),
        )
        .await
        {
            Ok(Ok(d)) => d,
            Ok(Err(e)) => {
                eprintln!("[kivai] 联网判断失败，按粗筛结论走：{e}");
                heuristic(user_text)
            }
            Err(_) => {
                eprintln!("[kivai] 联网判断超时，按粗筛结论走");
                heuristic(user_text)
            }
        },
        None => heuristic(user_text),
    }
}

const SYSTEM: &str = "你是检索判断器。判断用户这句话是否需要**联网查实时或外部信息**\
     才能答得更好（新闻、价格、天气、版本、人物/产品现状、教程、资料、对比等）。\
     纯闲聊、纯写作、纯代码、纯推理、私事不需要。\
     \n只输出一个 JSON 对象，不要任何别的字：\
     \n{\"search\": true, \"query\": \"搜索关键词\"}\
     \n不需要时：{\"search\": false, \"query\": \"\"}\
     \nquery 不超过 30 字，像搜索框里打的词，不要整句照抄。";

async fn classify(rt: &WebRuntime, llm: &Llm, text: &str) -> Result<Decision> {
    let messages = vec![
        ChatMessage::system(SYSTEM),
        ChatMessage::user(super::truncate_chars(text, 2_000)),
    ];
    let reply = rt.complete(llm, &messages, 120).await?;
    Ok(parse(&reply).unwrap_or_else(|| heuristic(text)))
}

/// 从模型输出里抠出那个 JSON。模型常常会包一层 ```json 或者多说一句，
/// 所以按「第一个 { 到最后一个 }」取，不要求整段就是 JSON。
fn parse(reply: &str) -> Option<Decision> {
    let start = reply.find('{')?;
    let end = reply.rfind('}')?;
    if end <= start {
        return None;
    }
    let v: serde_json::Value = serde_json::from_str(&reply[start..=end]).ok()?;
    let search = v["search"].as_bool().unwrap_or_else(|| {
        // 有的模型只给 query 不给 search；有像样的 query 就当作要搜。
        v["query"].as_str().is_some_and(|q| !q.trim().is_empty())
    });
    let query = v["query"].as_str().unwrap_or("").trim().to_string();
    Some(Decision {
        search: search && !query.is_empty(),
        query,
        urls: Vec::new(),
    })
}

/// 分类器不可用时的退路：粗筛认为值得查，就把用户这句话当查询词。
fn heuristic(text: &str) -> Decision {
    if !worth_checking(text) {
        return Decision::default();
    }
    let query: String = text.trim().chars().take(80).collect();
    Decision {
        search: !query.is_empty(),
        query,
        urls: Vec::new(),
    }
}

/// 粗筛。宽进严出：多放几句进去让分类器判，别在这里就把该查的漏掉。
fn worth_checking(text: &str) -> bool {
    let t = text.trim();
    if t.chars().count() < 2 {
        return false;
    }
    if t.contains('?') || t.contains('？') {
        return true;
    }
    let lower = t.to_ascii_lowercase();
    const WORDS: &[&str] = &[
        "搜", "查一下", "查询", "查查", "最新", "今天", "现在", "目前", "新闻", "消息",
        "价格", "多少钱", "贵不贵", "天气", "气温", "股市", "股价", "汇率", "版本",
        "发布", "上线", "官网", "下载", "地址", "是什么", "为什么", "怎么", "如何",
        "推荐", "对比", "区别", "教程", "资料", "介绍", "排名", "评测", "怎么样",
        "latest", "news", "weather", "price", "search", "release", "version",
        "download", "tutorial", "today",
    ];
    WORDS.iter().any(|w| lower.contains(w))
}

/// 从文本里抠出网址。只认 http/https，到空白或中文标点为止，去掉尾部标点。
fn urls_in(text: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let rest = &text[i..];
        let start = if rest.starts_with("https://") {
            Some(i)
        } else if rest.starts_with("http://") {
            Some(i)
        } else {
            None
        };
        let Some(start) = start else {
            i += rest.chars().next().map(char::len_utf8).unwrap_or(1);
            continue;
        };
        let mut end = start;
        for (off, ch) in text[start..].char_indices() {
            let ok = ch.is_ascii_alphanumeric()
                || matches!(
                    ch,
                    '-' | '.' | '_' | '~' | ':' | '/' | '?' | '#' | '[' | ']' | '@' | '!'
                        | '$' | '&' | '\'' | '(' | ')' | '*' | '+' | ',' | ';' | '=' | '%'
                );
            if !ok {
                break;
            }
            end = start + off + ch.len_utf8();
        }
        let mut url = text[start..end].to_string();
        // 句末的 `)` `]` 逗号句号多半不是网址的一部分
        while url.ends_with(&[')', ']', ',', '.', ';', ':'][..]) {
            url.pop();
        }
        if url.len() > "https://".len() && !out.iter().any(|u| u == &url) {
            out.push(url);
        }
        i = end.max(start + 1);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn urls_are_cut_at_punctuation() {
        let d = urls_in("看这个 https://example.com/a?b=1&c=2，还有 http://x.test/。");
        assert_eq!(
            d,
            vec![
                "https://example.com/a?b=1&c=2".to_string(),
                "http://x.test/".to_string()
            ]
        );
    }

    #[test]
    fn plain_chat_does_not_trigger_a_search() {
        assert!(!worth_checking("你好"));
        assert!(!worth_checking("帮我写一首诗"));
        assert!(worth_checking("今天北京天气怎么样"));
        assert!(worth_checking("Rust 最新版本是多少"));
    }

    #[test]
    fn parses_the_json_even_with_fences() {
        let d = parse("```json\n{\"search\": true, \"query\": \"rust 版本\"}\n```").unwrap();
        assert!(d.search);
        assert_eq!(d.query, "rust 版本");
    }

    #[test]
    fn a_missing_search_key_with_a_query_means_search() {
        let d = parse("{\"query\": \"北京天气\"}").unwrap();
        assert!(d.search);
    }

    #[test]
    fn garbage_falls_back_to_the_heuristic() {
        let d = parse("我觉得需要搜一下").unwrap_or_else(|| heuristic("今天天气怎么样"));
        assert!(d.search);
    }
}
