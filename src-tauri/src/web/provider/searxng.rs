//! SearXNG 适配器（只提供搜索，自建/无 Key）。
//!
//! `GET {base}/search?q=…&format=json`。SearXNG 默认不开 JSON 输出：
//! 实例的 `settings.yml` 里 `search.formats` 要有 `json`，否则会回一个 HTML
//! 页面或 403。这里把「回了 HTML」单独翻译成一句人能照着改的话。

use super::{push_hit, send_text, SearchProvider};
use crate::error::{fail, KivaiError, Result};
use crate::web::search::{self, Hit};
use reqwest::Url;
use serde::Deserialize;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

pub const ID: &str = "searxng";

const SEARCH_TIMEOUT: Duration = Duration::from_secs(20);

pub struct SearxNg {
    base_url: String,
}

impl SearxNg {
    pub fn new(base_url: String) -> Self {
        Self { base_url }
    }
}

/// 用户把地址填成 `…/search` 也认，不会拼出 `/search/search`。
fn search_url(base: &str) -> Result<Url> {
    let base = base.trim().trim_end_matches('/');
    let root = base.strip_suffix("/search").unwrap_or(base);
    if root.is_empty() {
        return fail("SearXNG 还没有填服务地址。");
    }
    Url::parse(&format!("{root}/search"))
        .map_err(|_| KivaiError::Msg("SearXNG 的服务地址不是有效的网址。".into()))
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

#[async_trait::async_trait]
impl SearchProvider for SearxNg {
    async fn search(
        &self,
        client: &reqwest::Client,
        query: &str,
        cancel: &CancellationToken,
    ) -> Result<Vec<Hit>> {
        let mut url = search_url(&self.base_url)?;
        url.query_pairs_mut()
            .append_pair("q", query)
            .append_pair("format", "json");

        let text = send_text(
            "SearXNG",
            super::Role::Search,
            SEARCH_TIMEOUT,
            cancel,
            || {
                client
                    .get(url.clone())
                    .header(reqwest::header::ACCEPT, "application/json")
                    .header(
                        reqwest::header::USER_AGENT,
                        "Mozilla/5.0 (Windows NT 10.0; Win64; x64) Kivai/0.1",
                    )
            },
        )
        .await?;

        // 最常见的一种配置错误：实例没开 json，返回的是搜索页 HTML。
        if text.trim_start().starts_with('<') {
            return fail(
                "SearXNG 返回的不是 JSON：实例可能没有开启 json 输出（settings.yml 的 search.formats 里要加 json）。"
                    .to_string(),
            );
        }
        let parsed: SearchResponse = serde_json::from_str(&text)
            .map_err(|e| KivaiError::Msg(format!("SearXNG 返回的搜索结果看不懂：{e}")))?;
        let items = parsed
            .results
            .ok_or_else(|| KivaiError::Msg("SearXNG 返回的内容里没有搜索结果。".into()))?;

        let mut hits = Vec::new();
        for item in items {
            push_hit(&mut hits, &item.title, &item.url, &item.content);
        }
        search::sort_for_fetching(&mut hits);
        Ok(hits)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn url_tolerates_a_search_suffix() {
        assert_eq!(
            search_url("http://127.0.0.1:8080").unwrap().as_str(),
            "http://127.0.0.1:8080/search"
        );
        assert_eq!(
            search_url("http://127.0.0.1:8080/search/").unwrap().path(),
            "/search"
        );
        assert!(search_url("").is_err());
    }

    #[test]
    fn response_maps_into_hits() {
        let parsed: SearchResponse = serde_json::from_str(
            r#"{"results":[
                {"title":"A","url":"https://example.com/a","content":"摘要"},
                {"title":"坏链接","url":"javascript:alert(1)","content":"x"}
            ]}"#,
        )
        .unwrap();
        let mut hits = Vec::new();
        for item in parsed.results.unwrap() {
            push_hit(&mut hits, &item.title, &item.url, &item.content);
        }
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].snippet, "摘要");
    }
}
