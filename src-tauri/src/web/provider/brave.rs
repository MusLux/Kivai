//! Brave Search 适配器（只提供搜索）。
//!
//! `GET /res/v1/web/search?q=…&count=…`，认证走 `X-Subscription-Token`，
//! 不是常见的 `Authorization: Bearer`。一次最多 20 条，这里按 `MAX_RESULTS` 取。

use super::{push_hit, send_text, strip_tags, SearchProvider};
use crate::error::{KivaiError, Result};
use crate::web::search::{self, Hit};
use reqwest::Url;
use serde::Deserialize;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

pub const ID: &str = "brave";
pub const DEFAULT_BASE: &str = "https://api.search.brave.com";

const SEARCH_TIMEOUT: Duration = Duration::from_secs(20);

pub struct Brave {
    base_url: String,
    api_key: String,
}

impl Brave {
    pub fn new(base_url: String, api_key: String) -> Self {
        Self { base_url, api_key }
    }
}

/// 用户把地址填成 `…/res/v1` 也认，不会拼出 `/res/v1/res/v1/…`。
fn search_url(base: &str) -> Result<Url> {
    let base = base.trim().trim_end_matches('/');
    let root = base.strip_suffix("/res/v1").unwrap_or(base);
    let mut url = Url::parse(&format!("{root}/res/v1/web/search"))
        .map_err(|_| KivaiError::Msg("Brave Search 的服务地址不是有效的网址。".into()))?;
    url.query_pairs_mut()
        .append_pair("count", &search::MAX_RESULTS.to_string());
    Ok(url)
}

#[derive(Deserialize)]
struct SearchResponse {
    /// 有些查询只返回新闻/视频，没有 `web` 段；这不是错误，就是没有网页结果。
    web: Option<WebSection>,
}

#[derive(Deserialize)]
struct WebSection {
    results: Option<Vec<SearchItem>>,
}

#[derive(Deserialize)]
struct SearchItem {
    #[serde(default)]
    title: String,
    #[serde(default)]
    url: String,
    #[serde(default)]
    description: String,
}

#[async_trait::async_trait]
impl SearchProvider for Brave {
    async fn search(
        &self,
        client: &reqwest::Client,
        query: &str,
        cancel: &CancellationToken,
    ) -> Result<Vec<Hit>> {
        let mut url = search_url(&self.base_url)?;
        url.query_pairs_mut().append_pair("q", query);

        let text = send_text(
            "Brave Search",
            super::Role::Search,
            SEARCH_TIMEOUT,
            cancel,
            || {
                client
                    .get(url.clone())
                    .header("X-Subscription-Token", &self.api_key)
                    .header(reqwest::header::ACCEPT, "application/json")
                    // Brave 的文档要求带 UA，缺了会被当成匿名脚本拒绝。
                    .header(
                        reqwest::header::USER_AGENT,
                        "Mozilla/5.0 (Windows NT 10.0; Win64; x64) Kivai/0.1",
                    )
            },
        )
        .await?;

        let parsed: SearchResponse = serde_json::from_str(&text)
            .map_err(|e| KivaiError::Msg(format!("Brave Search 返回的搜索结果看不懂：{e}")))?;
        let items = parsed
            .web
            .and_then(|w| w.results)
            .unwrap_or_default();

        let mut hits = Vec::new();
        for item in items {
            push_hit(
                &mut hits,
                &item.title,
                &item.url,
                &strip_tags(&item.description),
            );
        }
        search::sort_for_fetching(&mut hits);
        Ok(hits)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn url_tolerates_a_res_v1_suffix() {
        assert_eq!(
            search_url("https://api.search.brave.com")
                .unwrap()
                .as_str(),
            "https://api.search.brave.com/res/v1/web/search?count=8"
        );
        assert_eq!(
            search_url("https://api.search.brave.com/res/v1/")
                .unwrap()
                .path(),
            "/res/v1/web/search"
        );
    }

    #[test]
    fn response_maps_and_strips_highlight_tags() {
        let parsed: SearchResponse = serde_json::from_str(
            r#"{"web":{"results":[
                {"title":"结果","url":"https://example.com","description":"带 <strong>高亮</strong> 的摘要"},
                {"title":"没有网页","url":"not-a-url","description":""}
            ]}}"#,
        )
        .unwrap();
        let mut hits = Vec::new();
        for item in parsed.web.unwrap().results.unwrap() {
            push_hit(&mut hits, &item.title, &item.url, &strip_tags(&item.description));
        }
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].snippet, "带 高亮 的摘要");
    }

    #[test]
    fn a_missing_web_section_means_no_web_results() {
        let parsed: SearchResponse = serde_json::from_str(r#"{"type":"search"}"#).unwrap();
        assert!(parsed.web.is_none());
    }
}
