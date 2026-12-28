//! DeepSeek 的 Search / Fetch 适配器。
//!
//! 官方接口（2026-10-17 上线）：
//!
//! - `POST /v1/tools/search`  body `{query, count?, need_content?}` → `{results:[…]}`
//! - `POST /v1/tools/fetch`   body `{url}` → `{title, content}`
//!
//! 认证和对话 API 一样是 `Authorization: Bearer <Key>`。它同时提供搜索和抓取，
//! 所以同一个服务商可以挂在两个槽位上，Key 只配一次。
//!
//! ## 第一版不打开 `need_content`
//!
//! 搜索接口可以顺手把正文带回来，但那会模糊「搜索只给摘要、抓取才给正文」的
//! 职责，缓存键、提炼规则和「只看了摘要」的兜底文案都要多一种分支。先不开；
//! 需要省一次抓取时再单独评估。
//!
//! ## 抓取仍然要过 SSRF 闸
//!
//! 本机不再直接连目标了，但把 `127.0.0.1` / 内网地址原样发给第三方，等于把
//! 用户的网络结构交出去。所以发请求前照样走 [`crate::web::guard::check_url`]。

use super::{send_text, FetchProvider, SearchProvider};
use crate::error::{fail, KivaiError, Result};
use crate::web::fetch::{self, Page};
use crate::web::search::{self, Hit};
use serde::Deserialize;
use serde_json::json;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

pub const ID: &str = "deepseek";
pub const DEFAULT_BASE: &str = "https://api.deepseek.com";

/// 搜索比内置 Bing 慢得多：服务端要先检索、再返回结果，冷启动时十几秒很常见。
/// 共享的 `http` client 是 12 秒（为抓网页定的），这里给云端搜索单独放宽。
const SEARCH_TIMEOUT: Duration = Duration::from_secs(30);
/// 抓取同样走云端；网页大时读正文也比本机直连慢。
const FETCH_TIMEOUT: Duration = Duration::from_secs(25);

pub struct DeepSeek {
    base_url: String,
    api_key: String,
}

impl DeepSeek {
    pub fn new(base_url: String, api_key: String) -> Self {
        Self { base_url, api_key }
    }
}

/// 拼接口地址。用户把地址填成 `…/v1` 也认，不会拼出 `/v1/v1/…`。
fn tools_url(base: &str, tool: &str) -> String {
    let base = base.trim().trim_end_matches('/');
    let root = base.strip_suffix("/v1").unwrap_or(base);
    format!("{root}/v1/tools/{tool}")
}

#[derive(Deserialize)]
struct SearchResponse {
    /// 用 `Option` 区分「没有 results 字段」和「results 是空数组」：
    /// 前者说明返回形状不对，应该报错而不是假装没搜到。
    results: Option<Vec<SearchItem>>,
}

#[derive(Deserialize)]
struct SearchItem {
    #[serde(default)]
    title: String,
    #[serde(default)]
    url: String,
    #[serde(default)]
    snippet: String,
    #[serde(default)]
    summary: String,
}

#[derive(Deserialize)]
struct FetchResponse {
    #[serde(default)]
    title: String,
    #[serde(default)]
    content: String,
}

async fn post_json(
    client: &reqwest::Client,
    url: &str,
    api_key: &str,
    body: &serde_json::Value,
    timeout: Duration,
    cancel: &CancellationToken,
) -> Result<String> {
    // 共享的超时/重试逻辑在 `send_text` 里；这里只负责拼请求。
    // `timeout` 会覆盖 client 上 12 秒的抓网页超时，云端搜索/抓取更慢。
    send_text("DeepSeek", role_for(url), timeout, cancel, || {
        client
            .post(url)
            .bearer_auth(api_key)
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .json(body)
    })
    .await
}

fn role_for(url: &str) -> super::Role {
    if url.ends_with("/fetch") {
        super::Role::Fetch
    } else {
        super::Role::Search
    }
}

#[async_trait::async_trait]
impl SearchProvider for DeepSeek {
    async fn search(
        &self,
        client: &reqwest::Client,
        query: &str,
        cancel: &CancellationToken,
    ) -> Result<Vec<Hit>> {
        let url = tools_url(&self.base_url, "search");
        let body = json!({
            "query": query,
            "count": search::MAX_RESULTS,
        });
        let text = post_json(
            client,
            &url,
            &self.api_key,
            &body,
            SEARCH_TIMEOUT,
            cancel,
        )
        .await?;
        let parsed: SearchResponse = serde_json::from_str(&text)
            .map_err(|e| KivaiError::Msg(format!("DeepSeek 返回的搜索结果看不懂：{e}")))?;
        let items = parsed
            .results
            .ok_or_else(|| KivaiError::Msg("DeepSeek 返回的内容里没有搜索结果。".into()))?;

        let mut hits: Vec<Hit> = Vec::new();
        for item in items {
            let url = item.url.trim();
            if !url.starts_with("http") {
                continue;
            }
            if hits.iter().any(|h| h.url == url) {
                continue;
            }
            let snippet = if item.snippet.trim().is_empty() {
                item.summary.trim().to_string()
            } else {
                item.snippet.trim().to_string()
            };
            hits.push(Hit {
                title: if item.title.trim().is_empty() {
                    url.to_string()
                } else {
                    item.title.trim().to_string()
                },
                url: url.to_string(),
                snippet,
            });
            if hits.len() >= search::MAX_RESULTS {
                break;
            }
        }
        // 登录墙/人机验证站点排后面，别让前三条全耗在它们身上。
        search::sort_for_fetching(&mut hits);
        Ok(hits)
    }
}

#[async_trait::async_trait]
impl FetchProvider for DeepSeek {
    async fn fetch(
        &self,
        client: &reqwest::Client,
        raw_url: &str,
        cancel: &CancellationToken,
    ) -> Result<Page> {
        // 发出去之前就挡掉内网/本机地址：云抓取虽然不经过本机，但把内网地址
        // 交给第三方同样是在泄露用户的网络结构。
        let checked = crate::web::guard::check_url(raw_url).await?;
        let url = checked.to_string();

        let body = json!({ "url": url });
        let endpoint = tools_url(&self.base_url, "fetch");
        let text = post_json(
            client,
            &endpoint,
            &self.api_key,
            &body,
            FETCH_TIMEOUT,
            cancel,
        )
        .await?;
        let parsed: FetchResponse = serde_json::from_str(&text)
            .map_err(|e| KivaiError::Msg(format!("DeepSeek 返回的网页内容看不懂：{e}")))?;
        if parsed.content.trim().is_empty() {
            return fail(
                "DeepSeek 抓不到这一页的正文（网站拒绝或没有可提取内容），换一个来源。"
                    .to_string(),
            );
        }

        let host = checked.host_str().unwrap_or(&url).to_string();
        Ok(Page {
            url,
            title: if parsed.title.trim().is_empty() {
                host
            } else {
                parsed.title.trim().to_string()
            },
            // DeepSeek 给的是 Markdown，对模型来说比纯文本还好读；只做长度上限。
            text: crate::web::truncate_chars(&parsed.content, fetch::MAX_TEXT_CHARS),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tool_urls_tolerate_a_v1_suffix() {
        assert_eq!(
            tools_url("https://api.deepseek.com", "search"),
            "https://api.deepseek.com/v1/tools/search"
        );
        assert_eq!(
            tools_url("https://api.deepseek.com/", "fetch"),
            "https://api.deepseek.com/v1/tools/fetch"
        );
        assert_eq!(
            tools_url("https://api.deepseek.com/v1", "search"),
            "https://api.deepseek.com/v1/tools/search"
        );
    }

    #[test]
    fn search_response_maps_into_hits() {
        let body = r#"{
            "results": [
                {
                    "title": "DeepSeek V4",
                    "url": "https://example.com/v4",
                    "snippet": "短摘要",
                    "summary": "长摘要"
                },
                {
                    "title": "",
                    "url": "https://example.com/no-title",
                    "snippet": "",
                    "summary": "只有长摘要"
                },
                {
                    "title": "没有链接",
                    "url": "not-a-url"
                }
            ]
        }"#;
        let parsed: SearchResponse = serde_json::from_str(body).unwrap();
        let mut hits: Vec<Hit> = Vec::new();
        for item in parsed.results.unwrap() {
            if !item.url.starts_with("http") {
                continue;
            }
            let snippet = if item.snippet.trim().is_empty() {
                item.summary.clone()
            } else {
                item.snippet.clone()
            };
            hits.push(Hit {
                title: if item.title.trim().is_empty() {
                    item.url.clone()
                } else {
                    item.title
                },
                url: item.url,
                snippet,
            });
        }
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0].snippet, "短摘要");
        assert_eq!(hits[1].title, "https://example.com/no-title");
        assert_eq!(hits[1].snippet, "只有长摘要");
    }

    #[test]
    fn a_missing_results_field_is_not_an_empty_search() {
        let parsed: SearchResponse = serde_json::from_str("{}").unwrap();
        assert!(parsed.results.is_none());
    }

    #[test]
    fn fetch_response_maps_title_and_markdown() {
        let parsed: FetchResponse =
            serde_json::from_str(r##"{"title":"示例","content":"# 标题\n\n正文"}"##).unwrap();
        assert_eq!(parsed.title, "示例");
        assert!(parsed.content.contains("正文"));
    }
}
