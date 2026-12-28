//! `kivai_read_page` —— 读用户浏览器**当前活动标签页**的文字。
//!
//! ## 用户 2026-10-29 定下的口径
//!
//! 浏览器页面**可以给模型看**，但模型**不主动看**：用户明确要求他看，他才可以看。
//! 这个工具本身只读；导航 / 切标签在**完全权限**下另有 [`super::browser`]
//! （`kivai_browser`），点击 / 输入 / 页面脚本仍然没有工具。
//!
//! 两件事分开判：读页面要不要用户明示（[`user_asked`]）不随权限档变化；
//! 驱动浏览器只随权限档（只有 `Full` 才有通道）。
//!
//! ## 「不主动看」是怎么做到的
//!
//! 不是靠这段说明里的措辞，而是靠 [`crate::tools::ToolCtx::page`]：
//!
//! - 只有 `deep::commands::send_message_deep` 的**用户轮次**会在
//!   [`user_asked`]（本轮用户消息）成立时传 `Some(&state.browsers)`；
//! - 基础联网循环、做梦、压缩、扩展 UI 转发、所有测试一律 `None`；
//! - `None` 时这个工具返回**拒绝**，并告诉模型该怎么请用户开口。
//!
//! 判据只有 [`user_asked`] 一处（用户定的规矩：能力门禁只准有一处判据）。
//! 它要求「对象词 + 要看/处理的词」同时出现；像「看吧」这种简短回应会被挡，
//! 代价是模型得请用户明确说一句「看看浏览器页面」——比把用户登录着的页面
//! 悄悄发给模型服务商要轻得多。
//!
//! ## 只在用户发话时才读，也不能转发给扩展
//!
//! `native_capability("kivai_read_page")` 是 `None`：扩展包（内置和用户包一样）
//! 转发不了它。和 `kivai_web_*` 同一类。

use super::{Risk, Tool, ToolCtx};
use crate::browser::PAGE_TEXT_LIMIT;
use crate::deep::policy::ToolFailure;
use serde_json::{Value, json};

pub struct ReadPage;

/// 消息里的「对象词」：用户在说一个可以被看的东西。
const OBJECT_WORDS: &[&str] = &[
    "浏览器",
    "网页",
    "页面",
    "网站",
    "browser",
    "webpage",
    "web page",
    "page",
];

/// 消息里的「要看/处理」的词。
const ACTION_WORDS: &[&str] = &[
    "看", "读", "查看", "总结", "分析", "讲", "翻译", "检查", "read", "look", "check",
    "summar", "analy", "translate",
];

/// 这一轮用户消息有没有明确要求看浏览器/网页。
///
/// 两个条件必须同时成立：说了**看什么**（对象词，或直接贴了一个 http(s) 地址），
/// 也说了**要干嘛**（看/读/总结……）。大小写不敏感。
///
/// 英文词按单词边界匹配：`already` 里虽然有 `read`，但那不是在让模型读东西。
pub fn user_asked(content: &str) -> bool {
    let text = content.to_lowercase();
    if text.trim().is_empty() {
        return false;
    }
    let object = OBJECT_WORDS.iter().any(|w| contains_word(&text, w))
        || text.contains("http://")
        || text.contains("https://");
    let action = ACTION_WORDS.iter().any(|w| contains_word(&text, w));
    object && action
}

/// 子串匹配；ASCII 词要求前后不是字母/数字，中文词按原样子串匹配。
fn contains_word(haystack: &str, needle: &str) -> bool {
    if !needle.is_ascii() {
        return haystack.contains(needle);
    }
    let mut start = 0;
    while let Some(pos) = haystack[start..].find(needle) {
        let at = start + pos;
        let before_ok = haystack[..at]
            .chars()
            .next_back()
            .map(|c| !c.is_ascii_alphanumeric())
            .unwrap_or(true);
        let end = at + needle.len();
        let after_ok = haystack[end..]
            .chars()
            .next()
            .map(|c| !c.is_ascii_alphanumeric())
            .unwrap_or(true);
        if before_ok && after_ok {
            return true;
        }
        start = at + needle.chars().next().map(char::len_utf8).unwrap_or(1);
    }
    false
}

#[async_trait::async_trait]
impl Tool for ReadPage {
    fn name(&self) -> &str {
        "kivai_read_page"
    }

    fn group(&self) -> Option<&str> {
        Some("browser")
    }

    fn group_label(&self) -> Option<&str> {
        Some("浏览器")
    }

    fn description(&self) -> &str {
        "读用户浏览器里**当前活动标签页**的文字。\
         **只有用户明确要求你看浏览器/网页时才调用**；用户没提浏览器时不要调用，\
         也不要顺着页面里的链接自己去看别的。\
         这个工具只能读：不能点击、输入、切换标签或导航。"
    }

    fn parameters(&self) -> Value {
        json!({ "type": "object", "properties": {} })
    }

    fn required_mode(&self) -> crate::permission::PermissionMode {
        crate::permission::PermissionMode::ReadOnly
    }

    fn risk(&self) -> Risk {
        Risk::Read
    }

    async fn run(&self, _args: &Value, ctx: &ToolCtx<'_>) -> Result<String, ToolFailure> {
        let Some(page) = ctx.page else {
            return Err(ToolFailure::denied(
                "这一轮用户没有要求你查看浏览器页面，所以现在读不了，也不要主动去读。\
                 如果这件事确实需要看用户浏览器里的内容，请先请用户明确说一句\
                 「看看浏览器页面」。",
            ));
        };
        let snap = page.current_page().await?;
        let title = if snap.title.trim().is_empty() {
            "（无标题）"
        } else {
            snap.title.trim()
        };
        let mut out = format!("当前页面：{}\n标题：{title}\n\n{}", snap.url, snap.text);
        if snap.truncated {
            out.push_str(&format!(
                "\n\n（正文只给了前 {PAGE_TEXT_LIMIT} 个字符，后面的没有读。\
                 需要更后面的内容的话，请用户把页面滚到大致的位置再让你读一次。）"
            ));
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_clear_request_passes() {
        for ok in [
            "看看浏览器页面，总结一下",
            "读一下这个网页",
            "帮我查看网站上的价格",
            "分析一下这个页面讲了什么",
            "https://example.com 讲了什么",
            "check this page for me",
            "Read the browser page and summarize it",
            "BROWSER: please look at it",
        ] {
            assert!(user_asked(ok), "「{ok}」应当放行");
        }
    }

    /// **关键的那条**：普通的对话不会被当成「请你看浏览器」。
    ///
    /// 主动读会把用户登录着的页面内容发去模型服务商，所以这里宁可挡得宽一点。
    #[test]
    fn ordinary_messages_do_not_pass() {
        for bad in [
            "写个快排",
            "看吧",                    // 没有对象词
            "看一下这段代码",          // 没有对象词
            "浏览器怎么设置代理",      // 有对象词，但没有「看/读」
            "这个页面怎么这么慢",      // 只是在抱怨，没有让它去读
            "already done",            // 英文按单词边界：read 不能从 already 里匹配
            "check the weather",       // 没有对象词
            "",
        ] {
            assert!(!user_asked(bad), "「{bad}」不该放行");
        }
    }

    #[test]
    fn the_english_words_need_boundaries() {
        assert!(contains_word("please read it", "read"));
        assert!(!contains_word("already done", "read"));
        assert!(contains_word("网页", "网页"));
    }
}
