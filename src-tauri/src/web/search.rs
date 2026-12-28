//! 搜索：走 Bing 的 RSS 输出（`format=rss`）。
//!
//! ## 为什么是 RSS
//!
//! 不需要 Key、不需要登录、返回的是结构化的 XML。网页版 Bing 的 HTML 里有大量
//! 脚本和广告位，手写解析会脆得没法维护；RSS 只有标题、链接、摘要三样东西，
//! 正好是「先找几个候选页面」需要的全部。
//!
//! ## 它不保证能一直用
//!
//! 搜索引擎随时可能改策略（限流、要求登录、换域名）。失败时这里返回的是一句
//! **人话**，基础那条路会把它当成「这次没查到」照常回答，而不是把整轮对话弄挂。

use crate::error::{fail, Result};
use reqwest::Url;
use tokio_util::sync::CancellationToken;

/// 一次搜索最多拿几条候选。多抓几条不是为了全给模型，是为了挑出能抓开的。
pub const MAX_RESULTS: usize = 8;

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Hit {
    pub title: String,
    pub url: String,
    pub snippet: String,
}

fn endpoint() -> &'static str {
    "https://cn.bing.com/search"
}

pub async fn search(
    client: &reqwest::Client,
    query: &str,
    cancel: &CancellationToken,
) -> Result<Vec<Hit>> {
    if cancel.is_cancelled() {
        return fail("已中断。");
    }
    let mut url = Url::parse(endpoint()).map_err(|e| crate::error::KivaiError::Msg(e.to_string()))?;
    url.query_pairs_mut()
        .append_pair("q", query)
        .append_pair("format", "rss")
        .append_pair("count", &MAX_RESULTS.to_string());

    // 超时/连不上时重试一次：一次抖动的代价是整轮没查到，重试一次很便宜。
    // 只在「请求根本没发成」时重试；HTTP 错误（限流等）不重试，免得火上浇油。
    let mut attempt = 0;
    let resp = loop {
        if cancel.is_cancelled() {
            return fail("已中断。");
        }
        match client
            .get(url.clone())
            .header(
                reqwest::header::USER_AGENT,
                "Mozilla/5.0 (Windows NT 10.0; Win64; x64) Kivai/0.1",
            )
            .header(reqwest::header::ACCEPT, "application/rss+xml, application/xml, text/xml")
            .send()
            .await
        {
            Ok(r) => break r,
            Err(e) if attempt == 0 && (e.is_timeout() || e.is_connect()) => {
                attempt += 1;
                tokio::time::sleep(std::time::Duration::from_millis(400)).await;
            }
            Err(e) => {
                return fail(format!("连不上搜索服务：{}", short(&e)));
            }
        }
    };

    let status = resp.status();
    if !status.is_success() {
        return fail(format!(
            "搜索服务返回 HTTP {status}，这次没查到。等一会儿再试。"
        ));
    }
    let body = resp.text().await.map_err(|e| {
        crate::error::KivaiError::Msg(format!("读取搜索结果失败：{}", short(&e)))
    })?;

    let mut hits = parse_rss(&body);
    // 知乎的正文几乎总要登录/人机验证，排在后面，别让前三条全耗在它身上。
    sort_for_fetching(&mut hits);
    if hits.is_empty() {
        // 200 但没有 item：可能是没有结果，也可能是 Bing 换了输出形状。
        // 两种情况下用户看到的都是「没查到」，措辞就别断言是哪一种。
        if body.contains("<rss") {
            return Ok(Vec::new());
        }
        return fail("搜索服务返回的内容不是 RSS，这次没查到。");
    }
    Ok(hits)
}

/// 把难读的站点排到后面。**所有搜索服务商共用一个判据**：
/// 云端搜索（DeepSeek）返回的结果同样可能是知乎/百度系，不能只给 Bing 排序。
pub(crate) fn sort_for_fetching(hits: &mut [Hit]) {
    hits.sort_by_key(|h| hard_to_read(&h.url));
}

/// 这些站点抓正文的成功率极低（登录墙/人机验证），排序时放最后。
/// 不删掉：万一某天能读，模型仍然看得见；只是别占着最前面的位置。
///
/// 搜狗百科（`baike.sogou.com`）实测连无头 Edge 都只拿到腾讯 EdgeOne 的
/// 安全防护页，正文一个字也没有，和知乎/爱企查同一档。
fn hard_to_read(url: &str) -> bool {
    let u = url.to_ascii_lowercase();
    u.contains("zhihu.com") || u.contains("aiqicha.baidu.com") || u.contains("baike.sogou.com")
}

/// 只做一件事：把 reqwest 的错误缩成一句能读的话。
fn short(e: &reqwest::Error) -> &'static str {
    if e.is_timeout() {
        "超时"
    } else if e.is_connect() {
        "连接失败"
    } else {
        "网络错误"
    }
}

/// 解析 RSS 的 `<item>`。手写而不是引 XML 库：形状只有三个字段，
/// 而且搜索结果的 HTML 经常不严格合法，严格的解析器反而会整份拒掉。
fn parse_rss(xml: &str) -> Vec<Hit> {
    let mut out = Vec::new();
    let mut rest = xml;
    while let Some(start) = rest.find("<item") {
        let Some(gt) = rest[start..].find('>') else {
            break;
        };
        let body_start = start + gt + 1;
        let Some(end) = rest[body_start..].find("</item>") else {
            break;
        };
        let item = &rest[body_start..body_start + end];
        rest = &rest[body_start + end + 7..];

        let title = tag_text(item, "title").unwrap_or_default();
        let link = tag_text(item, "link").unwrap_or_default();
        let snippet = tag_text(item, "description").unwrap_or_default();
        if link.is_empty() || !link.starts_with("http") {
            continue;
        }
        let title = clean(&title);
        let snippet = clean(&snippet);
        if out.iter().any(|h: &Hit| h.url == link) {
            continue;
        }
        out.push(Hit {
            title: if title.is_empty() {
                link.clone()
            } else {
                title
            },
            url: link,
            snippet,
        });
        if out.len() >= MAX_RESULTS {
            break;
        }
    }
    out
}

/// 取一个标签的文本。支持 `<tag attr="...">`、CDATA、以及内容里的实体。
fn tag_text(s: &str, tag: &str) -> Option<String> {
    let lower = s.to_ascii_lowercase();
    let open = format!("<{tag}");
    let start = lower.find(&open)?;
    let after = lower.as_bytes().get(start + open.len()).copied();
    if !matches!(after, Some(b'>') | Some(b' ') | Some(b'\n') | Some(b'\t') | Some(b'/')) {
        return None;
    }
    let open_end = lower[start..].find('>')? + start + 1;
    let close = format!("</{tag}>");
    let end = lower[open_end..].find(&close)? + open_end;
    let mut text = s[open_end..end].trim().to_string();
    if let Some(inner) = text
        .strip_prefix("<![CDATA[")
        .and_then(|t| t.strip_suffix("]]>"))
    {
        text = inner.to_string();
    }
    Some(text)
}

/// RSS 的 description 里常有 HTML 片段。去掉标签、解码实体、收敛空白。
fn clean(s: &str) -> String {
    // `html_to_text` 已经做过实体解码；再解一次会把 `&amp;lt;` 变成 `<`，
    // 等于替搜索结果做了一次转义还原——不必要，也可能改变原文。
    let text = super::guard::html_to_text(s);
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = r#"<?xml version="1.0"?>
<rss version="2.0"><channel><title>x</title>
<item><title>Rust 1.90 发布</title><link>https://example.com/rust</link>
<description><![CDATA[<b>新版本</b>带来了 &amp; 一些改进]]></description></item>
<item><title>第二条</title><link>https://example.com/second</link>
<description>摘要</description></item>
</channel></rss>"#;

    #[test]
    fn parses_titles_links_and_snippets() {
        let hits = parse_rss(SAMPLE);
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0].title, "Rust 1.90 发布");
        assert_eq!(hits[0].url, "https://example.com/rust");
        assert_eq!(hits[0].snippet, "新版本带来了 & 一些改进");
        assert_eq!(hits[1].url, "https://example.com/second");
    }

    #[test]
    fn skips_items_without_a_usable_link() {
        let xml = "<item><title>没有链接</title></item>\
                   <item><title>有</title><link>https://x.test/</link></item>";
        let hits = parse_rss(xml);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].url, "https://x.test/");
    }

    #[test]
    fn does_not_confuse_title_with_titlefoo() {
        assert_eq!(tag_text("<titlefoo>x</titlefoo>", "title"), None);
    }

    #[test]
    fn login_walled_hosts_are_deprioritized() {
        assert!(hard_to_read("https://zhuanlan.zhihu.com/p/1"));
        assert!(hard_to_read("https://www.zhihu.com/question/1"));
        assert!(hard_to_read("https://aiqicha.baidu.com/"));
        assert!(hard_to_read("https://baike.sogou.com/v7811579.htm"));
        assert!(!hard_to_read("https://baike.baidu.com/item/x"));
        assert!(!hard_to_read("https://news.qq.com/a"));
    }
}
