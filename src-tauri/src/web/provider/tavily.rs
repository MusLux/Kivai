//! Tavily 的 Search / Extract 适配器。
//!
//! - `POST /search`  body `{query, search_depth, max_results}` → `{results:[…]}`
//! - `POST /extract` body `{urls:[…], extract_depth, format}` → `{results:[…], failed_results:[…]}`
//!
//! 两样都提供，Key 是同一个。抓取仍然先过 SSRF 闸：本机不再直连目标，但把
//! 内网地址交给第三方同样是在泄露用户的网络结构。

use super::{
    page_title, push_hit, send_text, FetchProvider, SearchProvider,
};
use crate::error::{fail, KivaiError, Result};
use crate::web::fetch::{self, Page};
use crate::web::search::{self, Hit};
use serde::Deserialize;
use serde_json::json;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

pub const ID: &str = "tavily";
pub const DEFAULT_BASE: &str = "https://api.tavily.com";

const SEARCH_TIMEOUT: Duration = Duration::from_secs(20);
const FETCH_TIMEOUT: Duration = Duration::from_secs(30);

pub struct Tavily {
    base_url: String,
    api_key: String,
}

impl Tavily {
    pub fn new(base_url: String, api_key: String) -> Self {
        Self { base_url, api_key }
    }
}

fn endpoint(base: &str, path: &str) -> String {
    format!("{}/{}", base.trim().trim_end_matches('/'), path)
}

#[derive(Deserialize)]
struct SearchResponse {
    results: Option<Vec<SearchItem>>,
}

#[derive(Deserialize)]
struct SearchItem {
    #[serde(default)]
    title: String,
    #[serde(default)]
    url: String,
    #[serde(default)]
    content: String,
}

#[derive(Deserialize)]
struct ExtractResponse {
    results: Option<Vec<ExtractItem>>,
    #[serde(default)]
    failed_results: Vec<FailedItem>,
}

#[derive(Deserialize)]
struct ExtractItem {
    #[serde(default)]
    url: String,
    #[serde(default)]
    raw_content: Option<String>,
}

#[derive(Deserialize)]
struct FailedItem {
    #[serde(default)]
    error: Option<String>,
}

async fn post(
    client: &reqwest::Client,
    url: &str,
    api_key: &str,
    body: &serde_json::Value,
    role: super::Role,
    timeout: Duration,
    cancel: &CancellationToken,
) -> Result<String> {
    send_text("Tavily", role, timeout, cancel, || {
        client
            .post(url)
            .bearer_auth(api_key)
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .json(body)
    })
    .await
}

#[async_trait::async_trait]
impl SearchProvider for Tavily {
    async fn search(
        &self,
        client: &reqwest::Client,
        query: &str,
        cancel: &CancellationToken,
    ) -> Result<Vec<Hit>> {
        let body = json!({
            "query": query,
            "search_depth": "basic",
            "max_results": search::MAX_RESULTS,
        });
        let text = post(
            client,
            &endpoint(&self.base_url, "search"),
            &self.api_key,
            &body,
            super::Role::Search,
            SEARCH_TIMEOUT,
            cancel,
        )
        .await?;
        let parsed: SearchResponse = serde_json::from_str(&text)
            .map_err(|e| KivaiError::Msg(format!("Tavily 返回的搜索结果看不懂：{e}")))?;
        let items = parsed
            .results
            .ok_or_else(|| KivaiError::Msg("Tavily 返回的内容里没有搜索结果。".into()))?;

        let mut hits = Vec::new();
        for item in items {
            push_hit(&mut hits, &item.title, &item.url, &item.content);
        }
        search::sort_for_fetching(&mut hits);
        Ok(hits)
    }
}

#[async_trait::async_trait]
impl FetchProvider for Tavily {
    async fn fetch(
        &self,
        client: &reqwest::Client,
        raw_url: &str,
        cancel: &CancellationToken,
    ) -> Result<Page> {
        let checked = crate::web::guard::check_url(raw_url).await?;
        let url = checked.to_string();

        let body = json!({
            "urls": [url],
            "extract_depth": "basic",
            "format": "markdown",
        });
        let text = post(
            client,
            &endpoint(&self.base_url, "extract"),
            &self.api_key,
            &body,
            super::Role::Fetch,
            FETCH_TIMEOUT,
            cancel,
        )
        .await?;
        let parsed: ExtractResponse = serde_json::from_str(&text)
            .map_err(|e| KivaiError::Msg(format!("Tavily 返回的网页内容看不懂：{e}")))?;

        let content = parsed
            .results
            .unwrap_or_default()
            .into_iter()
            // 请求只带了一个网址，正常只会有一条；按网址挑更稳。
            .find(|item| item.url.trim().is_empty() || item.url.trim() == url)
            .and_then(|item| item.raw_content)
            .unwrap_or_default();
        if content.trim().is_empty() {
            let reason = parsed
                .failed_results
                .iter()
                .filter_map(|f| f.error.as_deref())
                .map(str::trim)
                .find(|e| !e.is_empty());
            return fail(match reason {
                Some(e) => format!("Tavily 抓不到这一页：{e}"),
                None => "Tavily 抓不到这一页的正文（网站拒绝或没有可提取内容），换一个来源。"
                    .to_string(),
            });
        }

        Ok(Page {
            url,
            title: page_title("", &content, &checked),
            text: crate::web::truncate_chars(&content, fetch::MAX_TEXT_CHARS),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn endpoints_tolerate_a_trailing_slash() {
        assert_eq!(
            endpoint("https://api.tavily.com", "search"),
            "https://api.tavily.com/search"
        );
        assert_eq!(
            endpoint("https://api.tavily.com/", "extract"),
            "https://api.tavily.com/extract"
        );
    }

    #[test]
    fn search_response_maps_into_hits() {
        let parsed: SearchResponse = serde_json::from_str(
            r#"{
                "results": [
                    {"title": "A", "url": "https://example.com/a", "content": "摘要"},
                    {"title": "", "url": "https://example.com/b", "content": ""},
                    {"title": "坏链接", "url": "not-a-url", "content": "x"}
                ]
            }"#,
        )
        .unwrap();
        let mut hits = Vec::new();
        for item in parsed.results.unwrap() {
            push_hit(&mut hits, &item.title, &item.url, &item.content);
        }
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[1].title, "https://example.com/b");
    }

    #[test]
    fn extract_response_keeps_markdown_and_title() {
        let parsed: ExtractResponse = serde_json::from_str(
            r##"{"results":[{"url":"https://example.com","raw_content":"# 示例\n\n正文"}]}"##,
        )
        .unwrap();
        let content = parsed
            .results
            .unwrap()
            .into_iter()
            .next()
            .and_then(|i| i.raw_content)
            .unwrap();
        let url = reqwest::Url::parse("https://example.com").unwrap();
        assert_eq!(page_title("", &content, &url), "示例");
    }

    #[test]
    fn failed_extract_explains_why() {
        let parsed: ExtractResponse = serde_json::from_str(
            r#"{"results":[],"failed_results":[{"url":"https://x","error":"blocked"}]}"#,
        )
        .unwrap();
        assert!(parsed.results.unwrap().is_empty());
        assert_eq!(parsed.failed_results[0].error.as_deref(), Some("blocked"));
    }
}
