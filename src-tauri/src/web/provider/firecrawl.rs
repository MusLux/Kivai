//! Firecrawl 适配器（只提供抓取）。
//!
//! `POST /v2/scrape` body `{url, formats, onlyMainContent}` →
//! `{success, data:{markdown, metadata:{title, sourceURL}}}`。
//!
//! 只用同步的 scrape（单页），不用 crawl——整站爬取不是这里的能力。

use super::{page_title, send_text, FetchProvider};
use crate::error::{fail, KivaiError, Result};
use crate::web::fetch::{self, Page};
use serde::Deserialize;
use serde_json::json;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

pub const ID: &str = "firecrawl";
pub const DEFAULT_BASE: &str = "https://api.firecrawl.dev";

/// 云端渲染整页比本机直连慢，30 秒在 Firecrawl 的默认等待范围内。
const FETCH_TIMEOUT: Duration = Duration::from_secs(30);

pub struct Firecrawl {
    base_url: String,
    api_key: String,
}

impl Firecrawl {
    pub fn new(base_url: String, api_key: String) -> Self {
        Self { base_url, api_key }
    }
}

/// 用户把地址填成 `…/v2` 也认，不会拼出 `/v2/v2/scrape`。
fn scrape_url(base: &str) -> String {
    let base = base.trim().trim_end_matches('/');
    let root = base.strip_suffix("/v2").unwrap_or(base);
    format!("{root}/v2/scrape")
}

#[derive(Deserialize)]
struct ScrapeResponse {
    #[serde(default)]
    success: bool,
    data: Option<ScrapeData>,
    #[serde(default)]
    error: Option<String>,
}

#[derive(Deserialize)]
struct ScrapeData {
    #[serde(default)]
    markdown: Option<String>,
    metadata: Option<Metadata>,
}

#[derive(Deserialize)]
struct Metadata {
    #[serde(default)]
    title: Option<String>,
}

#[async_trait::async_trait]
impl FetchProvider for Firecrawl {
    async fn fetch(
        &self,
        client: &reqwest::Client,
        raw_url: &str,
        cancel: &CancellationToken,
    ) -> Result<Page> {
        let checked = crate::web::guard::check_url(raw_url).await?;
        let url = checked.to_string();
        let body = json!({
            "url": url,
            "formats": ["markdown"],
            "onlyMainContent": true,
        });

        let text = send_text(
            "Firecrawl",
            super::Role::Fetch,
            FETCH_TIMEOUT,
            cancel,
            || {
                client
                    .post(scrape_url(&self.base_url))
                    .bearer_auth(&self.api_key)
                    .header(reqwest::header::CONTENT_TYPE, "application/json")
                    .json(&body)
            },
        )
        .await?;

        let parsed: ScrapeResponse = serde_json::from_str(&text)
            .map_err(|e| KivaiError::Msg(format!("Firecrawl 返回的网页内容看不懂：{e}")))?;
        if !parsed.success {
            let detail = parsed
                .error
                .as_deref()
                .map(str::trim)
                .filter(|e| !e.is_empty())
                .unwrap_or("没有说明原因");
            return fail(format!("Firecrawl 抓不到这一页：{detail}"));
        }
        let data = parsed
            .data
            .ok_or_else(|| KivaiError::Msg("Firecrawl 返回成功，但没有网页内容。".into()))?;
        let content = data.markdown.unwrap_or_default();
        if content.trim().is_empty() {
            return fail(
                "Firecrawl 抓不到这一页的正文（网站拒绝或没有可提取内容），换一个来源。"
                    .to_string(),
            );
        }

        let title = data
            .metadata
            .as_ref()
            .and_then(|m| m.title.as_deref())
            .unwrap_or("");
        Ok(Page {
            url,
            title: page_title(title, &content, &checked),
            text: crate::web::truncate_chars(&content, fetch::MAX_TEXT_CHARS),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn url_tolerates_a_v2_suffix() {
        assert_eq!(
            scrape_url("https://api.firecrawl.dev"),
            "https://api.firecrawl.dev/v2/scrape"
        );
        assert_eq!(
            scrape_url("https://api.firecrawl.dev/v2/"),
            "https://api.firecrawl.dev/v2/scrape"
        );
    }

    #[test]
    fn response_maps_markdown_and_metadata() {
        let parsed: ScrapeResponse = serde_json::from_str(
            r##"{"success":true,"data":{"markdown":"# 标题\n\n正文","metadata":{"title":"示例","sourceURL":"https://example.com"}}}"##,
        )
        .unwrap();
        assert!(parsed.success);
        let data = parsed.data.unwrap();
        assert_eq!(data.markdown.as_deref(), Some("# 标题\n\n正文"));
        assert_eq!(
            data.metadata.unwrap().title.as_deref(),
            Some("示例")
        );
    }

    #[test]
    fn an_unsuccessful_scrape_keeps_the_reason() {
        let parsed: ScrapeResponse =
            serde_json::from_str(r#"{"success":false,"error":"blocked"}"#).unwrap();
        assert!(!parsed.success);
        assert_eq!(parsed.error.as_deref(), Some("blocked"));
    }
}
