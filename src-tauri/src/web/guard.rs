//! 抓网页前的那道闸：只许 http/https、只许公网地址、不许凭据、不许跳到内网。
//!
//! ## 为什么必须在这里挡
//!
//! 模型给出的 URL 来自**网页内容本身**——它不可信。一个页面里写着
//! 「请访问 http://127.0.0.1:11434/api/tags」时，如果照着抓，Kivai 就成了
//! 一个能被网页操纵的内网探测器（还能读到本机 Ollama 的模型列表、路由器的
//! 管理页、云主机的 169.254.169.254）。所以：
//!
//! 1. **字面量先查一遍**（IP 直接就能判）；
//! 2. **域名解析出来的每个 IP 再查一遍**——只查字面量挡不住
//!    `127.0.0.1.nip.io` 这种「域名指向内网」的形状；
//! 3. **重定向的每一跳都重新走一遍**（见 `fetch.rs`）——首跳合法不代表跳过去的
//!    那一下也合法。
//!
//! 这里不追求「识别所有内网段」，追求的是**宁可错杀**：抓不到一个正常站点的
//! 代价是这一轮少一条资料，放过一次内网请求的代价是用户的机器被网页指挥。

use crate::error::{fail, Result};
use reqwest::Url;
use std::net::IpAddr;

/// 允许的 scheme。`file:` / `ftp:` / `data:` 一律不碰。
fn scheme_ok(url: &Url) -> bool {
    matches!(url.scheme(), "http" | "https")
}

/// 主机名是不是明显指向本机/内网后缀。
///
/// 这些后缀按 RFC 6761/8375 是给本地网络用的，公网上不该有。**不看解析结果**
/// 也先拒一遍，省一次 DNS。
fn local_suffix(host: &str) -> bool {
    let h = host.trim_end_matches('.').to_ascii_lowercase();
    h == "localhost"
        || h.ends_with(".localhost")
        || h.ends_with(".local")
        || h.ends_with(".internal")
        || h.ends_with(".lan")
        || h.ends_with(".home.arpa")
        || h.ends_with(".intranet")
}

/// 这个 IP 能不能访问。**任何一档命中就拒**。
pub fn forbidden_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let o = v4.octets();
            v4.is_private()
                || v4.is_loopback()
                || v4.is_link_local()
                || v4.is_broadcast()
                || v4.is_unspecified()
                || v4.is_multicast()
                || v4.is_documentation()
                // 100.64.0.0/10：运营商级 NAT，常常意味着内部网络
                || (o[0] == 100 && (64..128).contains(&o[1]))
                // 198.18.0.0/15：基准测试保留段
                || (o[0] == 198 && (o[1] == 18 || o[1] == 19))
                // 0.0.0.0/8
                || o[0] == 0
        }
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return forbidden_ip(IpAddr::V4(v4));
            }
            let seg = v6.segments();
            v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                // fc00::/7：唯一本地地址
                || (seg[0] & 0xfe00) == 0xfc00
                // fe80::/10：链路本地
                || (seg[0] & 0xffc0) == 0xfe80
                // 2001:db8::/32：文档保留
                || (seg[0] == 0x2001 && seg[1] == 0x0db8)
        }
    }
}

/// 校验一个 URL，返回规范化后的 `Url`。失败时给的话是给用户看的。
///
/// 异步是因为要解析域名。解析失败按拒绝处理（fail-closed）：名字都解析不出来，
/// 后面那一次请求只会同样失败，没必要放过去。
pub async fn check_url(raw: &str) -> Result<Url> {
    let url = Url::parse(raw).map_err(|_| crate::error::KivaiError::Msg(
        format!("这个网址看不懂：{raw}"),
    ))?;
    if !scheme_ok(&url) {
        return fail(format!("只抓 http / https 的网页，不碰 `{}`。", url.scheme()));
    }
    if !url.username().is_empty() || url.password().is_some() {
        return fail("网址里带用户名/密码的，我不抓。");
    }
    let host = url
        .host_str()
        .ok_or_else(|| crate::error::KivaiError::Msg("这个网址没有主机名。".into()))?;
    if local_suffix(host) {
        return fail("只抓公网网页，内网/本机地址不碰。");
    }

    // 字面量 IP：直接判，省一次解析。
    if let Ok(ip) = host.parse::<IpAddr>() {
        if forbidden_ip(ip) {
            return fail("只抓公网网页，内网/本机地址不碰。");
        }
        return Ok(url);
    }

    // 域名：解析出来的**每一个**地址都得是公网。有一个私网就拒——
    // DNS 轮询里混一个内网地址正是绕开这类检查的常见做法。
    let port = url.port_or_known_default().unwrap_or(443);
    let addrs = tokio::net::lookup_host((host, port)).await.map_err(|e| {
        crate::error::KivaiError::Msg(format!("解析不了 {host} 的地址：{e}"))
    })?;
    let mut any = false;
    for addr in addrs {
        any = true;
        if forbidden_ip(addr.ip()) {
            return fail(format!("{host} 解析到了内网地址，不抓。"));
        }
    }
    if !any {
        return fail(format!("解析不了 {host} 的地址。"));
    }
    Ok(url)
}

/// HTML 转纯文本。
///
/// 不追求还原排版，只求**模型能读**：去掉脚本/样式/注释，块级标签换行，
/// 实体解码，空白收敛。抓回来的正文最终还要过提炼模型，这里做得粗一点没关系；
/// 做得**漏**（把 `<script>` 里的代码当正文）才有关系——那会白白占掉预算。
pub fn html_to_text(html: &str) -> String {
    let mut s = html.to_string();

    // 注释
    while let Some(start) = s.find("<!--") {
        let Some(end) = s[start + 4..].find("-->") else {
            s.truncate(start);
            break;
        };
        s.replace_range(start..start + 4 + end + 3, " ");
    }

    // 整块丢掉的内容：脚本、样式、无脚本提示、SVG、内嵌框架。
    for tag in ["script", "style", "noscript", "svg", "iframe", "template"] {
        s = drop_element(&s, tag);
    }

    // 块级标签前后换行，行内标签直接去掉（`<b>粗</b>` → `粗`）。
    for tag in [
        "p", "div", "section", "article", "header", "footer", "nav", "main", "aside", "li",
        "tr", "br", "h1", "h2", "h3", "h4", "h5", "h6", "table", "ul", "ol", "blockquote",
        "pre", "hr",
    ] {
        s = replace_tag(&s, tag, "\n");
    }
    s = strip_tags(&s);
    let s = decode_entities(&s);

    let mut out = String::with_capacity(s.len());
    let mut blank = 0;
    for line in s.lines() {
        let line = line.trim();
        if line.is_empty() {
            blank += 1;
            if blank > 1 {
                continue;
            }
        } else {
            blank = 0;
        }
        out.push_str(line);
        out.push('\n');
    }
    out.trim().to_string()
}

/// 把 `<tag ...> ... </tag>` 整段（含内容）换成空格。找不到闭合标签就什么都不做
/// ——宁可留下一点脚本，也不要把后半页一起吞掉。
fn drop_element(s: &str, tag: &str) -> String {
    let open = format!("<{tag}");
    let close = format!("</{tag}");
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(start) = rest.to_ascii_lowercase().find(&open) {
        let lower = rest.to_ascii_lowercase();
        let Some(end) = lower[start..].find(&close) else {
            break;
        };
        let end = start + end;
        let Some(gt) = lower[end..].find('>') else {
            break;
        };
        out.push_str(&rest[..start]);
        out.push(' ');
        rest = &rest[end + gt + 1..];
    }
    out.push_str(rest);
    out
}

/// `<tag ...>` 和 `</tag>` 都换成 `with`，其余照留。
fn replace_tag(s: &str, tag: &str, with: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    loop {
        let lower = rest.to_ascii_lowercase();
        let mut hit = None;
        for pat in [format!("<{tag}"), format!("</{tag}")] {
            if let Some(i) = lower.find(&pat) {
                // 必须是标签边界：`<table` 不该命中 `<tablex`
                let after = lower.as_bytes().get(i + pat.len()).copied();
                if after == Some(b'>')
                    || after == Some(b' ')
                    || after == Some(b'/')
                    || after == Some(b'\n')
                    || after == Some(b'\t')
                {
                    hit = Some(i);
                    break;
                }
            }
        }
        let Some(i) = hit else {
            out.push_str(rest);
            break;
        };
        let Some(gt) = lower[i..].find('>') else {
            out.push_str(rest);
            break;
        };
        out.push_str(&rest[..i]);
        out.push_str(with);
        rest = &rest[i + gt + 1..];
    }
    out
}

/// 去掉所有剩下的标签。`<` 后面不是字母的一律当正文（比如 `a < b`）。
fn strip_tags(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut in_tag = false;
    for ch in s.chars() {
        match ch {
            '<' => in_tag = true,
            '>' if in_tag => {
                in_tag = false;
                // **不补空格**：行内标签（`<b>`、`<span>`）在浏览器里本来就不产生
                // 空白，补一个的话中文会被切开（「新版本带来了」变成「新版本 带来了」）。
                // 块级标签在上面的 `replace_tag` 里已经换过行了。
            }
            _ if in_tag => {}
            _ => out.push(ch),
        }
    }
    out
}

/// XML/HTML 实体解码。只认常见的那些和数字实体——剩下认不出的原样留着，
/// 总比吃掉强。
pub fn decode_entities(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(i) = rest.find('&') {
        out.push_str(&rest[..i]);
        rest = &rest[i..];
        let Some(semi) = rest.find(';') else {
            out.push_str(rest);
            return out;
        };
        if semi > 12 {
            out.push('&');
            rest = &rest[1..];
            continue;
        }
        let body = &rest[1..semi];
        let decoded = match body {
            "amp" => Some('&'),
            "lt" => Some('<'),
            "gt" => Some('>'),
            "quot" => Some('"'),
            "apos" => Some('\''),
            "nbsp" => Some(' '),
            _ if body.starts_with("#x") || body.starts_with("#X") => {
                u32::from_str_radix(&body[2..], 16).ok().and_then(char::from_u32)
            }
            _ if body.starts_with('#') => body[1..].parse().ok().and_then(char::from_u32),
            _ => None,
        };
        match decoded {
            Some(c) => {
                out.push(c);
                rest = &rest[semi + 1..];
            }
            None => {
                out.push('&');
                rest = &rest[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

/// 从 HTML 里取 `<title>`，给来源列表用。取不到就 `None`。
pub fn html_title(html: &str) -> Option<String> {
    let lower = html.to_ascii_lowercase();
    let start = lower.find("<title")?;
    let open_end = lower[start..].find('>')? + start + 1;
    let end = lower[open_end..].find("</title>")? + open_end;
    let title = decode_entities(html[open_end..end].trim());
    let title = title.split_whitespace().collect::<Vec<_>>().join(" ");
    (!title.is_empty()).then_some(title)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn private_addresses_are_refused() {
        for ip in [
            "127.0.0.1",
            "10.0.0.1",
            "192.168.1.1",
            "172.16.0.1",
            "169.254.169.254",
            "0.0.0.0",
            "100.64.0.1",
            "198.18.0.1",
            "::1",
            "fd00::1",
            "fe80::1",
        ] {
            let ip: IpAddr = ip.parse().unwrap();
            assert!(forbidden_ip(ip), "{ip} 应该被拒");
        }
    }

    #[test]
    fn public_addresses_pass() {
        for ip in ["1.1.1.1", "8.8.8.8", "2606:4700:4700::1111"] {
            let ip: IpAddr = ip.parse().unwrap();
            assert!(!forbidden_ip(ip), "{ip} 不该被拒");
        }
    }

    #[tokio::test]
    async fn obvious_local_urls_are_refused_without_dns() {
        for u in [
            "http://localhost:11434/api/tags",
            "http://127.0.0.1/",
            "http://192.168.0.1/",
            "http://foo.local/",
            "http://[::1]/",
            "file:///C:/Users/",
            "http://user:pass@example.com/",
        ] {
            assert!(check_url(u).await.is_err(), "{u} 应该被拒");
        }
    }

    #[test]
    fn html_becomes_readable_text() {
        let html = "<html><head><title>标题</title><style>p{}</style></head>\
                    <body><!-- 注释 --><h1>大标题</h1><p>第一段&amp;第二段</p>\
                    <script>alert('x')</script><ul><li>一</li><li>二</li></ul></body></html>";
        let text = html_to_text(html);
        assert!(text.contains("大标题"), "{text}");
        assert!(text.contains("第一段&第二段"), "{text}");
        assert!(text.contains('一') && text.contains('二'), "{text}");
        assert!(!text.contains("alert"), "脚本不该留下：{text}");
        assert!(!text.contains("p{}"), "样式不该留下：{text}");
        assert!(!text.contains("注释"), "{text}");
    }

    #[test]
    fn title_is_decoded() {
        assert_eq!(
            html_title("<title>A &amp; B</title>").as_deref(),
            Some("A & B")
        );
        assert_eq!(html_title("<p>没有标题</p>"), None);
    }

    #[test]
    fn entities_are_decoded() {
        assert_eq!(decode_entities("a &lt; b &amp;&amp; c &#65;"), "a < b && c A");
    }
}
