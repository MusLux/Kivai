//! 「自定义」搜索 / 抓取服务商。
//!
//! 这不是给每家服务商写一个适配器：用户填一份**声明**（请求怎么发、从返回的
//! 哪一段里取字段），这里按声明发请求并映射成 [`Hit`] / [`Page`]。声明存在
//! `web_providers.config_json`，Key 仍走 `api_key_enc`（DPAPI）。
//!
//! ## 边界
//!
//! 用户能改的只有「请求长什么样、字段在哪」。下面这些都留在宿主：
//!
//! - 只允许 https，以及本机回环的 http（和扩展的 `http` 动作同一条线）；
//! - 域名部分不能带占位符——否则一次保存就等于放开一个任意出口；
//! - 请求地址、请求体、请求头有长度上限，头里不能有换行；
//! - 返回必须是 JSON；搜索只收 http(s) 链接、去重、条数上限走 [`push_hit`]；
//! - 抓取前先过 SSRF 闸（和带适配器的云端服务商一样，内网地址不交给第三方）。
//!
//! ## 占位符
//!
//! 只有三个：`${key}`、`${query}`、`${url}`。在 URL 里做百分号编码，在请求体
//! 里做 JSON 转义，在请求头里原样替换（换行换成空格）。

use super::{page_title, push_hit, send_text, FetchProvider, Role, SearchProvider};
use crate::error::{fail, KivaiError, Result};
use crate::web::fetch::{self, Page};
use crate::web::search::{self, Hit};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

pub const SEARCH_ID: &str = "custom:search";
pub const FETCH_ID: &str = "custom:fetch";

const SEARCH_TIMEOUT: Duration = Duration::from_secs(20);
const FETCH_TIMEOUT: Duration = Duration::from_secs(30);
/// 请求地址模板的上限。正常的 API 地址远小于这个。
const MAX_URL_CHARS: usize = 8 * 1024;
/// 请求体的上限。
const MAX_BODY_CHARS: usize = 64 * 1024;
/// 请求头数量和单个值的上限。
const MAX_HEADERS: usize = 32;
const MAX_HEADER_VALUE_CHARS: usize = 4096;
/// 字段路径的上限。
const MAX_PATH_CHARS: usize = 256;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Method {
    #[serde(rename = "GET")]
    Get,
    #[serde(rename = "POST")]
    Post,
    #[serde(rename = "PUT")]
    Put,
    #[serde(rename = "PATCH")]
    Patch,
    #[serde(rename = "DELETE")]
    Delete,
}

impl Method {
    fn reqwest(self) -> reqwest::Method {
        match self {
            Self::Get => reqwest::Method::GET,
            Self::Post => reqwest::Method::POST,
            Self::Put => reqwest::Method::PUT,
            Self::Patch => reqwest::Method::PATCH,
            Self::Delete => reqwest::Method::DELETE,
        }
    }
}

/// 从返回 JSON 里取字段用的路径（RFC 6901，例如 `/data/results`）。
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResponseMap {
    /// 搜索结果数组。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hits: Option<String>,
    /// 抓取到的正文。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    /// 标题。搜索和抓取共用。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// 搜索结果的网址。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    /// 搜索结果的摘要。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snippet: Option<String>,
}

/// 一份校验过的自定义服务声明。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Spec {
    pub method: Method,
    pub url: String,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub headers: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body: Option<String>,
    pub response: ResponseMap,
}

impl Spec {
    /// 解析并校验。`role` 决定哪些字段是必需的。
    pub fn parse(raw: &str, role: Role) -> std::result::Result<Self, String> {
        let spec: Self = serde_json::from_str(raw)
            .map_err(|e| format!("自定义配置不是合法的 JSON：{e}"))?;
        spec.validate(role)?;
        Ok(spec)
    }

    /// 声明里有没有用到 `${key}`。用到就必须配 Key，否则发出去的是空串。
    pub fn uses_key(&self) -> bool {
        let mut uses = Uses::default();
        let _ = self.scan(&mut uses);
        uses.key
    }

    fn validate(&self, role: Role) -> std::result::Result<(), String> {
        let url = self.url.trim();
        if url.is_empty() {
            return Err("请填写请求地址。".into());
        }
        if url.chars().count() > MAX_URL_CHARS {
            return Err("请求地址太长了。".into());
        }
        if url.chars().any(|c| c.is_control()) {
            return Err("请求地址里不能有控制字符。".into());
        }
        // 域名（scheme 之后、第一个 /?# 之前）必须是固定的：占位符只能出现在
        // 路径和查询串里。否则这个声明本身就是「把请求发到任意地址」的出口。
        if let Some(rest) = url.split_once("://").map(|(_, r)| r) {
            let authority = rest
                .split(['/', '?', '#'])
                .next()
                .unwrap_or_default();
            if authority.contains("${") {
                return Err("请求地址的域名部分不能带占位符。".into());
            }
        }

        let mut uses = Uses::default();
        self.scan(&mut uses)?;

        // 用一组样例值渲染一次，确认它真是一个合法的 https/本机地址。
        let sample = Vars {
            key: "k",
            query: "q",
            url: "https://example.com",
        };
        let rendered = render(url, &sample, Context::Url);
        if !allowed_url(&rendered) {
            return Err(
                "请求地址必须是 https://，或本机回环的 http://（localhost / 127.0.0.1）。".into(),
            );
        }

        match role {
            Role::Search => {
                if !uses.query {
                    return Err("搜索请求里必须用 ${query} 把搜索词带进去。".into());
                }
                let hits = self.response.hits.as_deref().unwrap_or_default();
                if hits.is_empty() {
                    return Err("请填写搜索结果数组的路径，例如 /results。".into());
                }
                let url_path = self.response.url.as_deref().unwrap_or_default();
                if url_path.is_empty() {
                    return Err("请填写搜索结果里网址的路径，例如 /url。".into());
                }
            }
            Role::Fetch => {
                if !uses.url {
                    return Err("抓取请求里必须用 ${url} 把目标网址带进去。".into());
                }
                let text = self.response.text.as_deref().unwrap_or_default();
                if text.is_empty() {
                    return Err("请填写返回里正文的路径，例如 /content。".into());
                }
            }
        }
        for (name, path) in [
            ("结果数组", self.response.hits.as_deref()),
            ("正文", self.response.text.as_deref()),
            ("标题", self.response.title.as_deref()),
            ("网址", self.response.url.as_deref()),
            ("摘要", self.response.snippet.as_deref()),
        ] {
            if let Some(path) = path {
                check_path(name, path)?;
            }
        }

        if self.headers.len() > MAX_HEADERS {
            return Err(format!("请求头最多 {MAX_HEADERS} 项。"));
        }
        for (name, value) in &self.headers {
            if name.trim().is_empty() {
                return Err("请求头的名字不能为空。".into());
            }
            if name.len() > 64 || !name.bytes().all(is_header_name_byte) {
                return Err(format!("请求头名字「{name}」不合法。"));
            }
            if value.chars().count() > MAX_HEADER_VALUE_CHARS {
                return Err(format!("请求头「{name}」的值太长了。"));
            }
            if value.contains(['\r', '\n']) {
                return Err(format!("请求头「{name}」的值里不能有换行。"));
            }
        }
        if let Some(body) = &self.body {
            if body.chars().count() > MAX_BODY_CHARS {
                return Err("请求体太长了。".into());
            }
        }
        Ok(())
    }

    /// 把三处模板里的占位符都扫一遍，未知的占位符直接报错。
    fn scan(&self, uses: &mut Uses) -> std::result::Result<(), String> {
        scan_placeholders(&self.url, uses)?;
        for value in self.headers.values() {
            scan_placeholders(value, uses)?;
        }
        if let Some(body) = &self.body {
            scan_placeholders(body, uses)?;
        }
        Ok(())
    }
}

fn check_path(name: &str, path: &str) -> std::result::Result<(), String> {
    if path.chars().count() > MAX_PATH_CHARS {
        return Err(format!("{name}的路径太长了。"));
    }
    if !path.starts_with('/') {
        return Err(format!(
            "{name}的路径要写成 JSON 指针，以 / 开头，例如 /data/results。"
        ));
    }
    Ok(())
}

fn is_header_name_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric()
        || matches!(
            b,
            b'!' | b'#'
                | b'$'
                | b'%'
                | b'&'
                | b'\''
                | b'*'
                | b'+'
                | b'-'
                | b'.'
                | b'^'
                | b'_'
                | b'`'
                | b'|'
                | b'~'
        )
}

#[derive(Default)]
struct Uses {
    key: bool,
    query: bool,
    url: bool,
}

fn scan_placeholders(template: &str, uses: &mut Uses) -> std::result::Result<(), String> {
    let mut rest = template;
    while let Some(start) = rest.find("${") {
        let after = &rest[start + 2..];
        let Some(end) = after.find('}') else {
            return Err("占位符没有闭合：${ 后面要跟占位符名字和 }。".into());
        };
        match &after[..end] {
            "key" => uses.key = true,
            "query" => uses.query = true,
            "url" => uses.url = true,
            name => {
                return Err(format!(
                    "不认识的占位符 ${{{name}}}；只支持 ${{key}}、${{query}}、${{url}}。"
                ))
            }
        }
        rest = &after[end + 1..];
    }
    Ok(())
}

struct Vars<'a> {
    key: &'a str,
    query: &'a str,
    url: &'a str,
}

#[derive(Clone, Copy)]
enum Context {
    Url,
    Header,
    Body,
}

fn render(template: &str, vars: &Vars<'_>, context: Context) -> String {
    let mut out = String::with_capacity(template.len());
    let mut rest = template;
    while let Some(start) = rest.find("${") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 2..];
        let Some(end) = after.find('}') else {
            // 校验已经挡过；这里保底，原样保留。
            out.push_str(&rest[start..]);
            return out;
        };
        let value = match &after[..end] {
            "key" => vars.key,
            "query" => vars.query,
            "url" => vars.url,
            _ => "",
        };
        match context {
            Context::Url => out.push_str(&percent_encode(value)),
            Context::Body => out.push_str(&json_escape(value)),
            // 头里不能出现控制字符；模型给的搜索词可能带换行，统一换成空格。
            Context::Header => out.extend(
                value
                    .chars()
                    .map(|c| if c.is_control() { ' ' } else { c }),
            ),
        }
        rest = &after[end + 1..];
    }
    out.push_str(rest);
    out
}

/// RFC 3986 的 unreserved 之外全部百分号编码（UTF-8 字节逐个编）。
fn percent_encode(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for byte in raw.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                out.push(byte as char)
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

/// 把值转成可以放进 JSON 字符串字面量里的内容（不含两边的引号）。
fn json_escape(raw: &str) -> String {
    let quoted = serde_json::to_string(raw).unwrap_or_else(|_| "\"\"".into());
    quoted[1..quoted.len().saturating_sub(1)].to_string()
}

/// 和扩展 `http` 动作同一条线：https，或本机回环 http。
fn allowed_url(raw: &str) -> bool {
    let Ok(url) = reqwest::Url::parse(raw) else {
        return false;
    };
    match url.scheme() {
        "https" => true,
        "http" => {
            let Some(host) = url.host_str() else {
                return false;
            };
            if host.eq_ignore_ascii_case("localhost") {
                return true;
            }
            let bare = host
                .strip_prefix('[')
                .and_then(|h| h.strip_suffix(']'))
                .unwrap_or(host);
            bare.parse::<std::net::IpAddr>()
                .map(|ip| ip.is_loopback())
                .unwrap_or(false)
        }
        _ => false,
    }
}

// ─────────────────────────── 运行时 ───────────────────────────

pub struct CustomSearch {
    spec: Spec,
    api_key: String,
}

impl CustomSearch {
    pub fn new(spec: Spec, api_key: String) -> Self {
        Self { spec, api_key }
    }
}

pub struct CustomFetch {
    spec: Spec,
    api_key: String,
}

impl CustomFetch {
    pub fn new(spec: Spec, api_key: String) -> Self {
        Self { spec, api_key }
    }
}

async fn send(
    client: &reqwest::Client,
    spec: &Spec,
    vars: &Vars<'_>,
    role: Role,
    cancel: &CancellationToken,
) -> Result<String> {
    let url = render(&spec.url, vars, Context::Url);
    let headers: Vec<(String, String)> = spec
        .headers
        .iter()
        .map(|(name, value)| (name.clone(), render(value, vars, Context::Header)))
        .collect();
    let body = spec
        .body
        .as_ref()
        .map(|body| render(body, vars, Context::Body));
    let provider = match role {
        Role::Search => "自定义搜索",
        Role::Fetch => "自定义抓取",
    };
    let timeout = match role {
        Role::Search => SEARCH_TIMEOUT,
        Role::Fetch => FETCH_TIMEOUT,
    };
    send_text(provider, role, timeout, cancel, || {
        let mut request = client.request(spec.method.reqwest(), url.as_str());
        for (name, value) in &headers {
            request = request.header(name.as_str(), value.as_str());
        }
        if let Some(body) = &body {
            request = request.body(body.clone());
        }
        request
    })
    .await
}

fn parse_json(provider: &str, text: &str) -> Result<Value> {
    serde_json::from_str(text)
        .map_err(|e| KivaiError::Msg(format!("{provider}返回的不是 JSON：{e}")))
}

fn at<'a>(root: &'a Value, path: &str) -> Option<&'a Value> {
    if path.is_empty() {
        Some(root)
    } else {
        root.pointer(path)
    }
}

fn text_at<'a>(root: &'a Value, path: &str) -> &'a str {
    at(root, path).and_then(Value::as_str).unwrap_or("")
}

#[async_trait::async_trait]
impl SearchProvider for CustomSearch {
    async fn search(
        &self,
        client: &reqwest::Client,
        query: &str,
        cancel: &CancellationToken,
    ) -> Result<Vec<Hit>> {
        let vars = Vars {
            key: &self.api_key,
            query,
            url: "",
        };
        let text = send(client, &self.spec, &vars, Role::Search, cancel).await?;
        let root = parse_json("自定义搜索", &text)?;
        let hits_path = self.spec.response.hits.as_deref().unwrap_or_default();
        let items = at(&root, hits_path)
            .and_then(Value::as_array)
            .ok_or_else(|| {
                KivaiError::Msg(format!(
                    "自定义搜索的返回里找不到结果数组 {hits_path}，去设置 → 联网设置里检查这个路径。"
                ))
            })?;

        let url_path = self.spec.response.url.as_deref().unwrap_or_default();
        let title_path = self.spec.response.title.as_deref().unwrap_or_default();
        let snippet_path = self.spec.response.snippet.as_deref().unwrap_or_default();
        let mut hits = Vec::new();
        for item in items {
            push_hit(
                &mut hits,
                text_at(item, title_path),
                text_at(item, url_path),
                text_at(item, snippet_path),
            );
        }
        search::sort_for_fetching(&mut hits);
        Ok(hits)
    }
}

#[async_trait::async_trait]
impl FetchProvider for CustomFetch {
    async fn fetch(
        &self,
        client: &reqwest::Client,
        raw_url: &str,
        cancel: &CancellationToken,
    ) -> Result<Page> {
        // 和带适配器的云端服务商一样：本机不直连目标，但把内网地址交给第三方
        // 同样是在泄露用户的网络结构。
        let checked = crate::web::guard::check_url(raw_url).await?;
        let vars = Vars {
            key: &self.api_key,
            query: "",
            url: checked.as_str(),
        };
        let text = send(client, &self.spec, &vars, Role::Fetch, cancel).await?;
        let root = parse_json("自定义抓取", &text)?;

        let text_path = self.spec.response.text.as_deref().unwrap_or_default();
        let content = text_at(&root, text_path);
        if content.trim().is_empty() {
            return fail("自定义抓取读不到正文（路径不对，或这一页没有可提取内容），换一个来源。");
        }
        let title = text_at(
            &root,
            self.spec.response.title.as_deref().unwrap_or_default(),
        );
        Ok(Page {
            url: checked.to_string(),
            title: page_title(title, content, &checked),
            text: crate::web::truncate_chars(content, fetch::MAX_TEXT_CHARS),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn search_spec() -> Spec {
        serde_json::from_str(
            r#"{
                "method": "POST",
                "url": "https://api.example.com/search?q=${query}",
                "headers": {"Authorization": "Bearer ${key}"},
                "body": "{\"q\":\"${query}\"}",
                "response": {"hits": "/data/results", "title": "/name", "url": "/link", "snippet": "/desc"}
            }"#,
        )
        .unwrap()
    }

    fn fetch_spec() -> Spec {
        serde_json::from_str(
            r#"{
                "method": "POST",
                "url": "https://api.example.com/read",
                "body": "{\"url\":\"${url}\"}",
                "response": {"text": "/content", "title": "/title"}
            }"#,
        )
        .unwrap()
    }

    #[test]
    fn a_valid_search_spec_passes_and_requires_query() {
        assert!(Spec::parse(&serde_json::to_string(&search_spec()).unwrap(), Role::Search).is_ok());

        let mut spec = search_spec();
        spec.body = None;
        spec.url = "https://api.example.com/search".into();
        let err = spec.validate(Role::Search).unwrap_err();
        assert!(err.contains("${query}"), "{err}");
    }

    #[test]
    fn fetch_requires_the_target_url_placeholder() {
        let mut spec = fetch_spec();
        spec.body = None;
        spec.url = "https://api.example.com/read".into();
        let err = spec.validate(Role::Fetch).unwrap_err();
        assert!(err.contains("${url}"), "{err}");
    }

    #[test]
    fn unknown_placeholders_are_refused() {
        let mut spec = search_spec();
        spec.url = "https://api.example.com/search?q=${keyword}".into();
        let err = spec.validate(Role::Search).unwrap_err();
        assert!(err.contains("${keyword}"), "{err}");
    }

    #[test]
    fn a_placeholder_in_the_host_is_refused() {
        let mut spec = search_spec();
        spec.url = "https://${key}.example.com/search?q=${query}".into();
        let err = spec.validate(Role::Search).unwrap_err();
        assert!(err.contains("域名"), "{err}");
    }

    #[test]
    fn plain_http_is_only_allowed_loopback() {
        let mut spec = search_spec();
        spec.url = "http://example.com/search?q=${query}".into();
        assert!(spec.validate(Role::Search).is_err());

        spec.url = "http://127.0.0.1:8080/search?q=${query}".into();
        assert!(spec.validate(Role::Search).is_ok());

        spec.url = "http://localhost:8080/search?q=${query}".into();
        assert!(spec.validate(Role::Search).is_ok());
    }

    #[test]
    fn required_response_paths_are_checked() {
        let mut spec = search_spec();
        spec.response.hits = None;
        assert!(spec.validate(Role::Search).is_err());

        let mut spec = fetch_spec();
        spec.response.text = None;
        assert!(spec.validate(Role::Fetch).is_err());

        let mut spec = fetch_spec();
        spec.response.text = Some("content".into());
        let err = spec.validate(Role::Fetch).unwrap_err();
        assert!(err.contains("JSON 指针"), "{err}");
    }

    #[test]
    fn header_values_cannot_contain_newlines() {
        let mut spec = search_spec();
        spec.headers
            .insert("X-Test".into(), "a\r\nb".into());
        assert!(spec.validate(Role::Search).is_err());
    }

    #[test]
    fn renders_are_encoded_per_context() {
        let vars = Vars {
            key: "sk-1",
            query: "天气 & 温度",
            url: "https://example.com/a b",
        };
        assert_eq!(
            render("https://x/search?q=${query}", &vars, Context::Url),
            "https://x/search?q=%E5%A4%A9%E6%B0%94%20%26%20%E6%B8%A9%E5%BA%A6"
        );
        assert_eq!(
            render(r#"{"q":"${query}"}"#, &vars, Context::Body),
            r#"{"q":"天气 & 温度"}"#
        );
        // 引号进 JSON 字符串时必须转义，不能把请求体拼坏。
        let vars = Vars {
            key: "k",
            query: r#"a"b"#,
            url: "",
        };
        assert_eq!(
            render(r#"{"q":"${query}"}"#, &vars, Context::Body),
            r#"{"q":"a\"b"}"#
        );
    }

    #[test]
    fn uses_key_is_detected_across_url_headers_and_body() {
        assert!(search_spec().uses_key());
        let mut spec = search_spec();
        spec.headers.clear();
        assert!(!spec.uses_key());
    }

    #[test]
    fn search_results_map_from_nested_json() {
        let spec = search_spec();
        let root: Value = serde_json::from_str(
            r#"{
                "data": {"results": [
                    {"name": "A", "link": "https://example.com/a", "desc": "摘要"},
                    {"name": "", "link": "https://example.com/b"},
                    {"name": "坏", "link": "file:///etc/passwd", "desc": "x"}
                ]}
            }"#,
        )
        .unwrap();
        let hits_path = spec.response.hits.as_deref().unwrap();
        let items = at(&root, hits_path).unwrap().as_array().unwrap();
        let mut hits = Vec::new();
        for item in items {
            push_hit(
                &mut hits,
                text_at(item, "/name"),
                text_at(item, "/link"),
                text_at(item, "/desc"),
            );
        }
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[1].title, "https://example.com/b");
    }

    #[test]
    fn fetch_text_and_title_map_from_json() {
        let root: Value =
            serde_json::from_str(r##"{"content":"# 标题\n\n正文","title":"页标题"}"##).unwrap();
        assert_eq!(text_at(&root, "/content"), "# 标题\n\n正文");
        assert_eq!(text_at(&root, "/title"), "页标题");
        // 缺字段 → 空串，由调用方决定是报错还是回退。
        assert_eq!(text_at(&root, "/missing"), "");
    }
}
