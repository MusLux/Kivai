//! Jina Reader 适配器（只提供抓取）。
//!
//! `GET {base}/{目标网址}`，认证走 `Authorization: Bearer`。
//! 默认返回 Markdown；这里要 `Accept: application/json`，拿结构化的
//! `data.{title,url,content}`，省得自己剥正文前面的元信息。

use super::{page_title, send_text, FetchProvider};
use crate::error::{fail, Result};
use crate::web::fetch::{self, Page};
use serde::Deserialize;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

pub const ID: &str = "jina";
pub const DEFAULT_BASE: &str = "https://r.jina.ai";

const FETCH_TIMEOUT: Duration = Duration::from_secs(30);

pub struct Jina {
    base_url: String,
    api_key: String,
}

impl Jina {
    pub fn new(base_url: String, api_key: String) -> Self {
        Self { base_url, api_key }
    }
}

/// Reader 的地址就是把目标网址原样接在服务地址后面。
fn reader_url(base: &str, target: &str) -> String {
    format!("{}/{}", base.trim().trim_end_matches('/'), target.trim())
}

#[derive(Deserialize)]
struct ReaderResponse {
    data: Option<ReaderData>,
}

#[derive(Deserialize)]
struct ReaderData {
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    content: Option<String>,
}

/// 把返回体拆成 `(标题, 正文)`。Reader 在没被要求 JSON 时会直接回 Markdown，
/// 这里也接住——不要让一个格式差异把整页内容判成失败。
fn split_body(text: &str) -> (String, String) {
    match serde_json::from_str::<ReaderResponse>(text) {
        Ok(parsed) => {
            let data = parsed.data.unwrap_or(ReaderData {
                title: None,
                content: None,
            });
            (
                data.title.unwrap_or_default(),
                data.content.unwrap_or_default(),
            )
        }
        Err(_) if text.trim_start().starts_with('{') => (String::new(), String::new()),
        Err(_) => (String::new(), text.to_string()),
    }
}

#[async_trait::async_trait]
impl FetchProvider for Jina {
    async fn fetch(
        &self,
        client: &reqwest::Client,
        raw_url: &str,
        cancel: &CancellationToken,
    ) -> Result<Page> {
        let checked = crate::web::guard::check_url(raw_url).await?;
        let url = checked.to_string();
        let endpoint = reader_url(&self.base_url, &url);

        let text = send_text(
            "Jina Reader",
            super::Role::Fetch,
            FETCH_TIMEOUT,
            cancel,
            || {
                client
                    .get(&endpoint)
                    .bearer_auth(&self.api_key)
                    .header(reqwest::header::ACCEPT, "application/json")
                    .header("X-Return-Format", "markdown")
                    .header(
                        reqwest::header::USER_AGENT,
                        "Mozilla/5.0 (Windows NT 10.0; Win64; x64) Kivai/0.1",
                    )
            },
        )
        .await?;

        let (title, content) = split_body(&text);
        if content.trim().is_empty() {
            return fail(
                "Jina Reader 抓不到这一页的正文（网站拒绝或没有可提取内容），换一个来源。"
                    .to_string(),
            );
        }

        Ok(Page {
            url,
            title: page_title(&title, &content, &checked),
            text: crate::web::truncate_chars(&content, fetch::MAX_TEXT_CHARS),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reader_url_appends_the_target() {
        assert_eq!(
            reader_url("https://r.jina.ai", "https://example.com/a?b=1"),
            "https://r.jina.ai/https://example.com/a?b=1"
        );
        assert_eq!(
            reader_url("https://r.jina.ai/", "https://example.com/"),
            "https://r.jina.ai/https://example.com/"
        );
    }

    #[test]
    fn json_and_plain_markdown_are_both_accepted() {
        let (title, content) = split_body(
            r##"{"code":200,"data":{"title":"示例","url":"https://example.com","content":"# 正文"}}"##,
        );
        assert_eq!(title, "示例");
        assert_eq!(content, "# 正文");

        let (title, content) = split_body("# 裸 Markdown\n\n正文");
        assert_eq!(title, "");
        assert_eq!(content, "# 裸 Markdown\n\n正文");

        // 长得像 JSON 却解析失败时，不要把半截 JSON 当正文塞给模型。
        let (_, content) = split_body("{not json");
        assert_eq!(content, "");
    }
}
