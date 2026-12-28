//! 抓一个网页，变成能读的正文。
//!
//! 三件事必须自己管，不能交给 reqwest 默认值：
//!
//! 1. **自动重定向**：默认会跟。跟过去的每一跳都要重新过 SSRF 检查，否则
//!    「首跳是公网、302 到 127.0.0.1」就绕开了 `guard`。所以 client 那边
//!    `redirect(Policy::none())`，这里手动跟，最多 5 跳。
//! 2. **体积**：一个网页可以是几十 MB（视频页、日志页）。边读边数，到 2 MB
//!    就停——不是「读完再截」，那已经晚了。
//! 3. **字符集**：国内站点 GBK/GB18030 很常见。按 UTF-8 硬解会得到满屏乱码，
//!    等于没抓。先看响应头，再看 `<meta charset>`。

use crate::error::{fail, Result};
use futures_util::StreamExt;
use reqwest::header::{CONTENT_TYPE, LOCATION};
use reqwest::Url;
use tokio_util::sync::CancellationToken;

/// 一个页面最多读多少字节。正文提取之后另有字符上限。
const MAX_BYTES: usize = 2 * 1024 * 1024;
/// 交给提炼模型之前，一个页面最多留多少字符。
pub const MAX_TEXT_CHARS: usize = 30_000;
const MAX_REDIRECTS: usize = 5;

#[derive(Clone, Debug)]
pub struct Page {
    /// 最终地址（跟完重定向之后）。给来源列表和缓存键用。
    pub url: String,
    pub title: String,
    pub text: String,
}

pub async fn fetch(
    client: &reqwest::Client,
    raw_url: &str,
    cancel: &CancellationToken,
) -> Result<Page> {
    let mut url = super::guard::check_url(trim_url(raw_url)).await?;
    // 百度百科的桌面页对非浏览器客户端一律回 403 + 人机验证，但同一词条的
    // 手机版（wapbaike）能直接读。只降级一次，避免两个域名互相跳。
    let mut wap_tried = false;

    for _ in 0..=MAX_REDIRECTS {
        if cancel.is_cancelled() {
            return fail("已中断。");
        }
        let resp = client
            .get(url.clone())
            .header(
                reqwest::header::USER_AGENT,
                "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 \
                 (KHTML, like Gecko) Chrome/126.0 Safari/537.36",
            )
            .header(
                reqwest::header::ACCEPT,
                "text/html,application/xhtml+xml,application/xml;q=0.9,\
                 image/avif,image/webp,image/apng,*/*;q=0.8",
            )
            .header(reqwest::header::ACCEPT_LANGUAGE, "zh-CN,zh;q=0.9,en;q=0.6")
            // 下面这几个是真实 Chrome 顶层导航时会带的。加它们不是为了让请求
            // 「看起来像浏览器」去绕过验证——百度/知乎的验证看的是 TLS 指纹、
            // 行为和登录态，光加头挡不住（实测过）；加是因为有些小站只做浅层
            // 检查，缺了这些反而给 403/空白页。
            .header("Sec-Fetch-Dest", "document")
            .header("Sec-Fetch-Mode", "navigate")
            .header("Sec-Fetch-Site", "none")
            .header("Sec-Fetch-User", "?1")
            .header("Upgrade-Insecure-Requests", "1")
            .header("sec-ch-ua", r#""Chromium";v="126", "Not)A;Brand";v="24""#)
            .header("sec-ch-ua-mobile", "?0")
            .header("sec-ch-ua-platform", "\"Windows\"")
            .send()
            .await;
        let resp = match resp {
            Ok(r) => r,
            Err(e) => {
                // 桌面词条连不上（超时/被重置）时也试一次手机版：国内网络里
                // 百科的桌面域名偶尔整段不可达，手机版仍是通的。
                if !wap_tried && is_baike_desktop(&url) {
                    wap_tried = true;
                    url = super::guard::check_url(wap_baike(&url)?.as_str()).await?;
                    continue;
                }
                return fail(format!("打开 {} 失败：{}", host_of(&url), short(&e)));
            }
        };

        let status = resp.status();
        if status.is_redirection() {
            let Some(loc) = resp.headers().get(LOCATION).map(header_text) else {
                return fail(format!("{url} 返回了跳转，但没给地址。"));
            };
            if loc.trim().is_empty() {
                return fail(format!("{url} 返回了跳转，但没给地址。"));
            }
            let next = url
                .join(&loc)
                .map_err(|_| crate::error::KivaiError::Msg(format!("跳转地址看不懂：{loc}")))?;
            // **每一跳都重新过闸**——首跳合法不代表跳过去的那一下也合法。
            url = super::guard::check_url(next.as_str()).await?;
            continue;
        }
        if !status.is_success() {
            if status.as_u16() == 403 && !wap_tried && is_baike_desktop(&url) {
                wap_tried = true;
                url = super::guard::check_url(wap_baike(&url)?.as_str()).await?;
                continue;
            }
            return fail(format!(
                "{} 返回 HTTP {status}。{}",
                host_of(&url),
                status_hint(status.as_u16())
            ));
        }

        let content_type = resp
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_ascii_lowercase();
        let kind = classify(&content_type);
        if kind == Kind::Other {
            return fail(format!(
                "{} 不是网页（{}），读不了。",
                host_of(&url),
                if content_type.is_empty() {
                    "没有类型"
                } else {
                    &content_type
                }
            ));
        }

        let bytes = read_capped(resp, cancel).await?;
        let text_raw = decode(&bytes, &content_type);
        let (title, text) = match kind {
            Kind::Html => {
                let title = super::guard::html_title(&text_raw).unwrap_or_default();
                let text = super::guard::html_to_text(&text_raw);
                if let Some(reason) = block_reason(&url, &title, &text, &text_raw) {
                    if !wap_tried && is_baike_desktop(&url) {
                        wap_tried = true;
                        url = super::guard::check_url(wap_baike(&url)?.as_str()).await?;
                        continue;
                    }
                    return fail(format!("{} {}", host_of(&url), reason));
                }
                (title, text)
            }
            Kind::Text => (String::new(), text_raw),
            // 上面已经提前挡掉并返回了；这里只是让 match 完整（`Kind` 是私有的，
            // 编译器不会替我们记住那道判断）。给空文本，下面那句「抓回来是空的」
            // 兜底，不 panic。
            Kind::Other => (String::new(), String::new()),
        };
        let text = truncate_chars(&text, MAX_TEXT_CHARS);
        if text.trim().is_empty() {
            return fail(format!("{} 抓回来是空的（可能要登录，或者是纯脚本页）。", host_of(&url)));
        }
        return Ok(Page {
            url: url.to_string(),
            title: if title.is_empty() {
                host_of(&url).to_string()
            } else {
                title
            },
            text,
        });
    }

    fail(format!("{url} 跳转太多次，放弃了。"))
}

fn is_baike_desktop(url: &Url) -> bool {
    url.host_str()
        .is_some_and(|h| h.eq_ignore_ascii_case("baike.baidu.com"))
}

/// 桌面词条 → 手机词条。路径和查询串保持不变，手机版对同一词条给的是完整正文。
fn wap_baike(url: &Url) -> Result<Url> {
    let mut u = url.clone();
    u.set_host(Some("wapbaike.baidu.com"))
        .map_err(|_| crate::error::KivaiError::Msg("百度百科的手机版地址拼接失败。".into()))?;
    Ok(u)
}

/// 403 之类失败时补一句「为什么、下一步怎么办」。模型看到的是这句话，
/// 写得含糊它就会反复重试同一个网址，白白烧掉抓取次数。
fn status_hint(code: u16) -> &'static str {
    match code {
        401 | 403 => "网站拒绝自动访问（多半有人机验证或需要登录），换一个来源，别反复重试同一个网址。",
        404 | 410 => "页面不存在，换一个来源。",
        429 => "被限流了，等一会儿或换一个来源。",
        _ => "",
    }
}

/// 200 也可能是验证页：百度回「百度安全验证」、知乎回一段 JS 挑战、Cloudflare
/// 回「Just a moment...」。这类页面转成正文后往往只剩几十个字，**当成功返回
/// 会让模型拿一段广告词当资料**，所以宁可判失败，并明说原因。
fn block_reason(url: &Url, title: &str, text: &str, raw: &str) -> Option<&'static str> {
    let host = url.host_str().unwrap_or("").to_ascii_lowercase();
    let t = title.trim();
    let chars = text.trim().chars().count();

    if t.contains("百度安全验证") || (host.ends_with("baidu.com") && raw.contains("百度安全验证")) {
        return Some("要过百度的人机验证，读不到正文。换一个来源。");
    }
    if host == "zhihu.com" || host.ends_with(".zhihu.com") {
        // 正常知乎文章在未登录状态下会带 zse-ck 挑战；真读到正文时文字量不会只有一句。
        if raw.contains("zse-ck") || chars < 300 {
            return Some("知乎要求登录/人机验证，读不到正文。换一个来源。");
        }
    }
    if host == "aiqicha.baidu.com" && chars < 200 {
        return Some("这个页面靠脚本加载，读不到正文。换一个来源。");
    }
    if chars < 1_000
        && (t.eq_ignore_ascii_case("Just a moment...")
            || t.starts_with("Attention Required")
            || t.eq_ignore_ascii_case("Access Denied")
            || t.contains("人机验证")
            || t.contains("安全验证")
            || t.contains("访问验证"))
    {
        return Some("触发了网站的人机验证，读不到正文。换一个来源。");
    }
    None
}

#[derive(Debug, PartialEq, Eq, Clone, Copy)]
enum Kind {
    Html,
    Text,
    Other,
}

fn classify(content_type: &str) -> Kind {
    let ct = content_type.split(';').next().unwrap_or("").trim();
    if ct.is_empty() {
        // 没有类型头时按网页试一次：不少小站真的不返回 Content-Type。
        return Kind::Html;
    }
    if ct == "text/html" || ct == "application/xhtml+xml" {
        Kind::Html
    } else if ct.starts_with("text/")
        || ct == "application/json"
        || ct == "application/xml"
        || ct.ends_with("+json")
        || ct.ends_with("+xml")
    {
        Kind::Text
    } else {
        Kind::Other
    }
}

/// 读 body，到上限就停。**边读边数**：读完再截的话，内存已经被吃掉了。
async fn read_capped(resp: reqwest::Response, cancel: &CancellationToken) -> Result<Vec<u8>> {
    let mut stream = resp.bytes_stream();
    let mut out: Vec<u8> = Vec::new();
    while let Some(chunk) = stream.next().await {
        if cancel.is_cancelled() {
            return fail("已中断。");
        }
        let chunk = chunk.map_err(|e| {
            crate::error::KivaiError::Msg(format!("读取网页内容失败：{}", short(&e)))
        })?;
        let room = MAX_BYTES.saturating_sub(out.len());
        if room == 0 {
            break;
        }
        if chunk.len() > room {
            out.extend_from_slice(&chunk[..room]);
            break;
        }
        out.extend_from_slice(&chunk);
    }
    Ok(out)
}

/// 按字符集解码。顺序：响应头 → `<meta charset>` → UTF-8。
fn decode(bytes: &[u8], content_type: &str) -> String {
    let mut label = charset_from_header(content_type);
    if label.is_none() {
        label = charset_from_meta(bytes);
    }
    let encoding = label
        .as_deref()
        .and_then(|l| encoding_rs::Encoding::for_label(l.as_bytes()))
        .unwrap_or(encoding_rs::UTF_8);
    let (text, _, _) = encoding.decode(bytes);
    text.into_owned()
}

fn charset_from_header(content_type: &str) -> Option<String> {
    for part in content_type.split(';').skip(1) {
        let part = part.trim();
        if let Some(v) = part
            .strip_prefix("charset=")
            .or_else(|| part.strip_prefix("Charset="))
        {
            return Some(v.trim_matches('"').trim().to_string());
        }
    }
    None
}

fn charset_from_meta(bytes: &[u8]) -> Option<String> {
    // 只看开头 4KB。声明总在 head 里，没必要扫全文。
    let head = &bytes[..bytes.len().min(4096)];
    let text = String::from_utf8_lossy(head).to_ascii_lowercase();
    let i = text.find("charset=")?;
    // `<meta charset="gbk">` / `charset='gbk'` / `charset=gbk` 三种写法都有，
    // 引号必须先剥掉——不剥的话 `take_while` 第一个字符就停，返回空。
    let rest = text[i + 8..].trim_start_matches(['"', '\'']);
    let value: String = rest
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .collect();
    (!value.is_empty()).then_some(value)
}

fn truncate_chars(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let mut out: String = s.chars().take(max).collect();
    out.push_str("\n…（后面还有，没读完）");
    out
}

/// `Location` 头不保证是可见 ASCII。百度百科的词条别名会把
/// `fromtitle=当年明月` 原样写进查询串；这时 `HeaderValue::to_str()` 返回
/// `Err`，以前用 `unwrap_or_default()` 会拿到空串，`url.join("")` 又指回
/// 同一地址，5 跳后报「跳转太多次」。按字节解成 UTF-8 再交给 `Url::join`
/// 去百分号编码。
fn header_text(value: &reqwest::header::HeaderValue) -> String {
    match value.to_str() {
        Ok(s) => s.to_string(),
        Err(_) => String::from_utf8_lossy(value.as_bytes()).into_owned(),
    }
}

fn host_of(url: &Url) -> &str {
    url.host_str().unwrap_or(url.as_str())
}

fn trim_url(raw: &str) -> &str {
    raw.trim().trim_end_matches(&[
        '，', '。', '；', '）', ')', '】', ']', '”', '"', '\'',
    ][..])
}

fn short(e: &reqwest::Error) -> &'static str {
    if e.is_timeout() {
        "超时"
    } else if e.is_connect() {
        "连接失败"
    } else {
        "网络错误"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn charset_prefers_header() {
        assert_eq!(
            charset_from_header("text/html; charset=GBK").as_deref(),
            Some("GBK")
        );
        assert_eq!(charset_from_header("text/html"), None);
    }

    #[test]
    fn charset_falls_back_to_meta() {
        let html = br#"<html><head><meta charset="gb18030"></head>"#;
        assert_eq!(charset_from_meta(html).as_deref(), Some("gb18030"));
    }

    #[test]
    fn gbk_pages_decode() {
        let (bytes, _, _) = encoding_rs::GBK.encode("中文网页");
        let text = decode(&bytes, "text/html; charset=gbk");
        assert_eq!(text, "中文网页");
    }

    #[test]
    fn non_web_content_is_refused() {
        assert_eq!(classify("application/pdf"), Kind::Other);
        assert_eq!(classify("image/png"), Kind::Other);
        assert_eq!(classify("text/html; charset=utf-8"), Kind::Html);
        assert_eq!(classify("text/plain"), Kind::Text);
    }

    #[test]
    fn long_text_says_it_was_cut() {
        let s = "字".repeat(MAX_TEXT_CHARS + 10);
        let t = truncate_chars(&s, MAX_TEXT_CHARS);
        assert!(t.ends_with("没读完）"));
    }

    #[test]
    fn non_ascii_location_headers_are_not_dropped() {
        // 百度百科手机版把别名原样写进查询串；`HeaderValue::to_str()` 会失败。
        let raw = b"/item/%E7%9F%B3%E6%82%A6/5943993?fromtitle=\
                    \xe5\xbd\x93\xe5\xb9\xb4\xe6\x98\x8e\xe6\x9c\x88&fromid=4702551";
        let value = reqwest::header::HeaderValue::from_bytes(raw).unwrap();
        let loc = header_text(&value);
        assert!(loc.contains("fromtitle=当年明月"), "{loc}");

        let base = Url::parse("https://wapbaike.baidu.com/item/%E5%BD%93%E5%B9%B4%E6%98%8E%E6%9C%88")
            .unwrap();
        let next = base.join(&loc).unwrap();
        assert_eq!(next.host_str(), Some("wapbaike.baidu.com"));
        assert_eq!(next.path(), "/item/%E7%9F%B3%E6%82%A6/5943993");
        assert!(next.as_str().contains("fromid=4702551"));

        // 正常 ASCII 跳转不受影响。
        let ascii = reqwest::header::HeaderValue::from_static("/item/x");
        assert_eq!(header_text(&ascii), "/item/x");
    }

    #[test]
    fn baike_desktop_falls_back_to_the_mobile_page() {
        let url = Url::parse("https://baike.baidu.com/item/%E9%95%BF%E6%B2%99%E5%B8%82/12020819").unwrap();
        assert!(is_baike_desktop(&url));
        let wap = wap_baike(&url).unwrap();
        assert_eq!(wap.host_str(), Some("wapbaike.baidu.com"));
        assert_eq!(wap.path(), url.path());
        assert!(!is_baike_desktop(&wap));
    }

    #[test]
    fn verification_pages_are_not_mistaken_for_articles() {
        let baike = Url::parse("https://baike.baidu.com/item/x").unwrap();
        assert!(block_reason(&baike, "百度安全验证", "", "<title>百度安全验证</title>").is_some());

        let zhihu = Url::parse("https://zhuanlan.zhihu.com/p/1").unwrap();
        assert!(block_reason(&zhihu, "", "知乎，让每一次点击都充满意义", "zse-ck").is_some());

        let normal = Url::parse("https://example.com/a").unwrap();
        assert!(block_reason(&normal, "正常文章", &"字".repeat(500), "<html>").is_none());
    }

    #[test]
    fn forbidden_statuses_tell_the_model_to_try_elsewhere() {
        assert!(status_hint(403).contains("换一个来源"));
        assert!(status_hint(429).contains("限流"));
        assert!(status_hint(500).is_empty());
    }
}
