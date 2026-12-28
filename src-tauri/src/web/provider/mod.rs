//! 联网服务商：搜索和抓取两个槽位背后的注册表与适配器。
//!
//! ## 为什么是「两个槽位 + 能力声明」
//!
//! 有的服务商只提供搜索（Brave），有的只提供抓取（Firecrawl），有的两样都
//! 提供（DeepSeek）。如果把「服务商」当成一个整体绑定，只提供一样的那家就会被
//! 逼着实现另一半。所以这里拆成两个 trait、两个槽位：
//!
//! - 服务商在 [`PROVIDERS`] 里声明自己会什么；
//! - 设置页按槽位过滤，界面不可能让用户选到不支持的能力；
//! - 运行时按槽位各取各的实现，搜索和抓取互不感知。
//!
//! ## 内置的也算服务商
//!
//! 「内置 Bing」和「内置直连」不是特例，只是两家不需要 Key 的服务商。这样默认
//! 值、配置、界面都走同一条路径，不需要在运行时判断「这是不是内置」。
//!
//! ## Key 从哪来
//!
//! 云端服务商的 Key 存在 `web_providers` 表里（密文）。同厂商的还可以**引用**
//! 一个已有的 AI 接入点（DeepSeek 的对话和 Search/Fetch 共用一个 Key）——
//! 引用而不是复制，用户改了接入点的 Key，这边自动跟着变。不同厂商的接入点
//! 永远不允许引用，避免把 A 的 Key 发给 B。

pub mod brave;
pub mod custom;
pub mod deepseek;
pub mod firecrawl;
pub mod jina;
pub mod searxng;
pub mod tavily;

use crate::db;
use crate::error::{fail, KivaiError, Result};
use reqwest::Url;
use rusqlite::Connection;
use std::sync::Arc;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

use super::fetch::Page;
use super::search::Hit;

/// 两个绑定在 meta 表里的键。缺省时用内置的那两个。
pub const SEARCH_META: &str = "web_search_provider";
pub const FETCH_META: &str = "web_fetch_provider";
pub const DEFAULT_SEARCH: &str = "builtin:bing";
pub const DEFAULT_FETCH: &str = "builtin:direct";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    Search,
    Fetch,
}

impl Role {
    pub fn parse(raw: &str) -> Result<Self> {
        match raw.trim() {
            "search" => Ok(Role::Search),
            "fetch" => Ok(Role::Fetch),
            _ => fail("未知的联网用途。"),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Role::Search => "search",
            Role::Fetch => "fetch",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Role::Search => "搜索",
            Role::Fetch => "网页抓取",
        }
    }

    fn meta_key(self) -> &'static str {
        match self {
            Role::Search => SEARCH_META,
            Role::Fetch => FETCH_META,
        }
    }

    fn default_id(self) -> &'static str {
        match self {
            Role::Search => DEFAULT_SEARCH,
            Role::Fetch => DEFAULT_FETCH,
        }
    }
}

#[derive(Clone, Copy)]
pub struct ProviderDef {
    pub id: &'static str,
    pub label: &'static str,
    pub capabilities: &'static [Role],
    /// 内置服务商没有配置行，也没有 Key。
    pub builtin: bool,
    pub needs_key: bool,
    /// Key 可以不填（自定义服务里有些自建接口不需要鉴权）。`needs_key` 仍为
    /// true，界面才会显示 Key 输入框；这里只决定「不填能不能保存」。
    pub key_optional: bool,
    /// 自定义服务商：实现来自库里存着的声明，不是编译期适配器。
    pub custom: bool,
    /// 没有默认地址、必须由用户填写（自建服务，例如 SearXNG）。
    pub needs_base_url: bool,
    pub default_base_url: &'static str,
    /// 哪些接入点 host 算「同厂商」，允许引用它的 Key。
    pub credential_hosts: &'static [&'static str],
    /// 配置窗口里的一句说明（地址怎么填、服务端要开什么）。空串就不显示。
    pub note: &'static str,
}

pub const PROVIDERS: &[ProviderDef] = &[
    ProviderDef {
        id: DEFAULT_SEARCH,
        label: "内置 Bing",
        capabilities: &[Role::Search],
        builtin: true,
        needs_key: false,
        key_optional: false,
        custom: false,
        needs_base_url: false,
        default_base_url: "",
        credential_hosts: &[],
        note: "",
    },
    ProviderDef {
        id: DEFAULT_FETCH,
        label: "内置直连",
        capabilities: &[Role::Fetch],
        builtin: true,
        needs_key: false,
        key_optional: false,
        custom: false,
        needs_base_url: false,
        default_base_url: "",
        credential_hosts: &[],
        note: "",
    },
    ProviderDef {
        id: deepseek::ID,
        label: "DeepSeek",
        capabilities: &[Role::Search, Role::Fetch],
        builtin: false,
        needs_key: true,
        key_optional: false,
        custom: false,
        needs_base_url: false,
        default_base_url: deepseek::DEFAULT_BASE,
        // DeepSeek 的对话、搜索、抓取共用一个 Key。只有直连官方地址的接入点
        // 才能引用；走聚合平台/代理的接入点 Key 不是这家厂商的，不能借。
        credential_hosts: &["api.deepseek.com"],
        note: "",
    },
    ProviderDef {
        id: tavily::ID,
        label: "Tavily",
        capabilities: &[Role::Search, Role::Fetch],
        builtin: false,
        needs_key: true,
        key_optional: false,
        custom: false,
        needs_base_url: false,
        default_base_url: tavily::DEFAULT_BASE,
        credential_hosts: &[],
        note: "搜索和正文提取共用一个 Tavily Key。",
    },
    ProviderDef {
        id: brave::ID,
        label: "Brave Search",
        capabilities: &[Role::Search],
        builtin: false,
        needs_key: true,
        key_optional: false,
        custom: false,
        needs_base_url: false,
        default_base_url: brave::DEFAULT_BASE,
        credential_hosts: &[],
        note: "只提供搜索，不读网页正文；抓取槽位请另选服务商。",
    },
    ProviderDef {
        id: firecrawl::ID,
        label: "Firecrawl",
        capabilities: &[Role::Fetch],
        builtin: false,
        needs_key: true,
        key_optional: false,
        custom: false,
        needs_base_url: false,
        default_base_url: firecrawl::DEFAULT_BASE,
        credential_hosts: &[],
        note: "只负责读取单页正文，不会整站爬取。",
    },
    ProviderDef {
        id: jina::ID,
        label: "Jina Reader",
        capabilities: &[Role::Fetch],
        builtin: false,
        needs_key: true,
        key_optional: false,
        custom: false,
        needs_base_url: false,
        default_base_url: jina::DEFAULT_BASE,
        credential_hosts: &[],
        note: "只负责读取单页正文，返回 Markdown。",
    },
    ProviderDef {
        id: searxng::ID,
        label: "SearXNG",
        capabilities: &[Role::Search],
        builtin: false,
        needs_key: false,
        key_optional: false,
        custom: false,
        needs_base_url: true,
        default_base_url: "",
        credential_hosts: &[],
        note: "填自建实例的地址；实例的 settings.yml 里要允许 json 格式输出。",
    },
    ProviderDef {
        id: custom::SEARCH_ID,
        label: "自定义搜索",
        capabilities: &[Role::Search],
        builtin: false,
        // Key 可以不填：声明里用到 `${key}` 时才要求。
        needs_key: true,
        key_optional: true,
        custom: true,
        needs_base_url: false,
        default_base_url: "",
        credential_hosts: &[],
        note: "填请求方式、地址和返回字段路径；返回必须是 JSON。域名固定，不支持分页。",
    },
    ProviderDef {
        id: custom::FETCH_ID,
        label: "自定义抓取",
        capabilities: &[Role::Fetch],
        builtin: false,
        needs_key: true,
        key_optional: true,
        custom: true,
        needs_base_url: false,
        default_base_url: "",
        credential_hosts: &[],
        note: "填请求方式、地址和正文所在路径；返回必须是 JSON。地址仍要过内网检查。",
    },
];

pub fn find(id: &str) -> Option<&'static ProviderDef> {
    PROVIDERS.iter().find(|p| p.id == id)
}

pub fn supports(def: &ProviderDef, role: Role) -> bool {
    def.capabilities.contains(&role)
}

// ─────────────────────────── 能力 trait ───────────────────────────

#[async_trait::async_trait]
pub trait SearchProvider: Send + Sync {
    async fn search(
        &self,
        client: &reqwest::Client,
        query: &str,
        cancel: &CancellationToken,
    ) -> Result<Vec<Hit>>;
}

#[async_trait::async_trait]
pub trait FetchProvider: Send + Sync {
    async fn fetch(
        &self,
        client: &reqwest::Client,
        url: &str,
        cancel: &CancellationToken,
    ) -> Result<Page>;
}

/// 内置 Bing：直接复用 `web/search.rs` 那套 RSS 解析。
struct BuiltinBing;

#[async_trait::async_trait]
impl SearchProvider for BuiltinBing {
    async fn search(
        &self,
        client: &reqwest::Client,
        query: &str,
        cancel: &CancellationToken,
    ) -> Result<Vec<Hit>> {
        super::search::search(client, query, cancel).await
    }
}

/// 内置直连：本机访问目标站点，正文提取、编码、SSRF 闸都在 `web/fetch.rs` 里。
struct BuiltinDirect;

#[async_trait::async_trait]
impl FetchProvider for BuiltinDirect {
    async fn fetch(
        &self,
        client: &reqwest::Client,
        url: &str,
        cancel: &CancellationToken,
    ) -> Result<Page> {
        super::fetch::fetch(client, url, cancel).await
    }
}

// ─────────────────────────── 配置解析 ───────────────────────────

pub struct ProviderConfig {
    pub base_url: String,
    pub api_key: String,
    /// 自定义服务商的声明；带适配器的服务商恒为 `None`。
    pub custom: Option<custom::Spec>,
}

/// 解析一个服务商的可用配置。**明文 Key 只活在这个结构里**，不落库、不进日志。
///
/// 失败时给的是给用户看的话，不是 `rusqlite`/`reqwest` 的 Debug 输出。
pub fn config_for(
    conn: &Connection,
    def: &ProviderDef,
) -> std::result::Result<ProviderConfig, String> {
    if def.builtin {
        return Ok(ProviderConfig {
            base_url: def.default_base_url.to_string(),
            api_key: String::new(),
            custom: None,
        });
    }
    let row = db::get_web_provider(conn, def.id)
        .map_err(|e| format!("读不到 {} 的配置：{e}", def.label))?;

    // 自定义服务商：配置行里存的是声明；地址模板只用来显示。
    if def.custom {
        return custom_config(def, row.as_ref());
    }

    let base_url = row
        .as_ref()
        .map(|r| r.base_url.trim())
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| def.default_base_url.to_string());
    if base_url.is_empty() {
        return Err(format!("{} 还没有填服务地址。", def.label));
    }

    // 不需要 Key 的服务（SearXNG 等自建实例）只认地址，配置行里没有凭据。
    if !def.needs_key {
        return Ok(ProviderConfig {
            base_url,
            api_key: String::new(),
            custom: None,
        });
    }

    let row = row.ok_or_else(|| format!("{} 还没有配置。", def.label))?;
    let referenced = row
        .credential_endpoint_id
        .as_deref()
        .filter(|s| !s.trim().is_empty());
    let api_key = match referenced {
        Some(ep_id) => endpoint_key(conn, def, ep_id)?,
        None => own_key(def, &row)?,
    };

    Ok(ProviderConfig {
        base_url,
        api_key,
        custom: None,
    })
}

/// 自定义服务商的配置：声明必需，Key 只在声明用到 `${key}` 时必需。
fn custom_config(
    def: &ProviderDef,
    row: Option<&db::WebProviderRow>,
) -> std::result::Result<ProviderConfig, String> {
    let raw = row
        .and_then(|r| r.config_json.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| format!("{} 还没有配置。", def.label))?;
    let role = def
        .capabilities
        .first()
        .copied()
        .unwrap_or(Role::Search);
    let spec = custom::Spec::parse(raw, role)?;

    let api_key = match row {
        Some(row) if !row.api_key_enc.is_empty() => {
            let key = crate::dpapi::unprotect(&row.api_key_enc).map_err(|e| {
                format!("{} 的 Key 解不开，去设置里重新填：{e}", def.label)
            })?;
            key.trim().to_string()
        }
        _ => String::new(),
    };
    if spec.uses_key() && api_key.is_empty() {
        return Err(format!(
            "{} 的请求里用到了 ${{key}}，先在设置里填 Key。",
            def.label
        ));
    }
    Ok(ProviderConfig {
        base_url: spec.url.clone(),
        api_key,
        custom: Some(spec),
    })
}

/// 给设置页用的声明，**不碰 Key**（快照不该为了显示去解密）。
/// 存的声明解析不了时返回 `None`，界面会当成没配好。
pub fn custom_spec(conn: &Connection, def: &ProviderDef) -> Option<custom::Spec> {
    if !def.custom {
        return None;
    }
    let row = db::get_web_provider(conn, def.id).ok().flatten()?;
    let raw = row.config_json?;
    let role = def.capabilities.first().copied()?;
    custom::Spec::parse(&raw, role).ok()
}

fn own_key(
    def: &ProviderDef,
    row: &db::WebProviderRow,
) -> std::result::Result<String, String> {
    if row.api_key_enc.is_empty() {
        return Err(format!("{} 还没有填 Key。", def.label));
    }
    let key = crate::dpapi::unprotect(&row.api_key_enc)
        .map_err(|e| format!("{} 的 Key 解不开，去设置里重新填：{e}", def.label))?;
    if key.trim().is_empty() {
        return Err(format!("{} 还没有填 Key。", def.label));
    }
    Ok(key)
}

fn endpoint_key(
    conn: &Connection,
    def: &ProviderDef,
    endpoint_id: &str,
) -> std::result::Result<String, String> {
    let ep = db::get_endpoint(conn, endpoint_id)
        .map_err(|e| format!("读不到 {} 引用的接入点：{e}", def.label))?
        .ok_or_else(|| {
            format!(
                "{} 引用的 AI 接入点已经不存在了，去设置 → 联网设置里重新配置。",
                def.label
            )
        })?;
    if !same_vendor(def, &ep.base_url) {
        return Err(format!(
            "{} 引用的接入点不是同一家厂商，不能借用它的 Key。",
            def.label
        ));
    }
    if ep.api_key_enc.is_empty() {
        return Err(format!("{} 引用的接入点没有 Key。", def.label));
    }
    let key = crate::dpapi::unprotect(&ep.api_key_enc)
        .map_err(|e| format!("{} 引用的接入点 Key 解不开：{e}", def.label))?;
    if key.trim().is_empty() {
        return Err(format!("{} 引用的接入点没有 Key。", def.label));
    }
    Ok(key)
}

fn same_vendor(def: &ProviderDef, base_url: &str) -> bool {
    let Some(host) = Url::parse(base_url)
        .ok()
        .and_then(|u| u.host_str().map(|h| h.to_ascii_lowercase()))
    else {
        return false;
    };
    def.credential_hosts
        .iter()
        .any(|allowed| host.eq_ignore_ascii_case(allowed))
}

/// 这个服务商在当前设置下能不能直接用（内置恒为 true）。
pub fn is_configured(conn: &Connection, def: &ProviderDef) -> bool {
    def.builtin || config_for(conn, def).is_ok()
}

/// 库里有没有这个服务商的配置行（不看 Key 能不能解开）。界面据此决定是否
/// 显示「重置配置」——Key 坏了、引用丢了也要能清掉重来。
pub fn has_config(conn: &Connection, def: &ProviderDef) -> bool {
    !def.builtin
        && db::get_web_provider(conn, def.id)
            .ok()
            .flatten()
            .is_some()
}

pub fn effective_base_url(conn: &Connection, def: &ProviderDef) -> String {
    if def.builtin {
        return def.default_base_url.to_string();
    }
    match db::get_web_provider(conn, def.id) {
        Ok(Some(row)) if !row.base_url.trim().is_empty() => row.base_url.trim().to_string(),
        _ => def.default_base_url.to_string(),
    }
}

/// 凭据来自哪里：`"endpoint"` = 引用接入点；`"own"` = 自己存了一把；`None` = 没配。
pub fn credential_source(conn: &Connection, def: &ProviderDef) -> Option<&'static str> {
    if def.builtin {
        return None;
    }
    let row = db::get_web_provider(conn, def.id).ok().flatten()?;
    if row
        .credential_endpoint_id
        .as_deref()
        .is_some_and(|s| !s.trim().is_empty())
    {
        Some("endpoint")
    } else if !row.api_key_enc.is_empty() {
        Some("own")
    } else {
        None
    }
}

#[derive(Clone, Debug, serde::Serialize)]
pub struct EndpointRef {
    pub id: String,
    pub label: String,
}

/// 找一个可以给这个服务商「借用 Key」的接入点（同厂商、有 Key）。
pub fn endpoint_for_credential(
    conn: &Connection,
    def: &ProviderDef,
) -> Option<EndpointRef> {
    if def.credential_hosts.is_empty() {
        return None;
    }
    let endpoints = db::list_endpoints(conn).ok()?;
    endpoints
        .into_iter()
        .find(|e| e.has_api_key && same_vendor(def, &e.base_url))
        .map(|e| EndpointRef {
            id: e.id,
            label: e.label,
        })
}

// ─────────────────────────── 绑定与运行时 ───────────────────────────

pub struct SearchBinding {
    pub id: String,
    pub provider: std::result::Result<Arc<dyn SearchProvider>, String>,
}

pub struct FetchBinding {
    pub id: String,
    pub provider: std::result::Result<Arc<dyn FetchProvider>, String>,
}

pub fn selected_id(conn: &Connection, role: Role) -> String {
    db::get_meta(conn, role.meta_key())
        .ok()
        .flatten()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| role.default_id().to_string())
}

pub fn search_binding(conn: &Connection) -> SearchBinding {
    let id = selected_id(conn, Role::Search);
    let provider = build_binding(conn, &id, Role::Search)
        .and_then(|(def, cfg)| build_search(def, cfg));
    SearchBinding { id, provider }
}

pub fn fetch_binding(conn: &Connection) -> FetchBinding {
    let id = selected_id(conn, Role::Fetch);
    let provider =
        build_binding(conn, &id, Role::Fetch).and_then(|(def, cfg)| build_fetch(def, cfg));
    FetchBinding { id, provider }
}

/// 给设置页用：当前绑定有什么问题。没问题就是 `None`。
pub fn selected_error(conn: &Connection, role: Role) -> Option<String> {
    let id = selected_id(conn, role);
    let Some(def) = find(&id) else {
        return Some(format!(
            "{}来源「{id}」已经不存在了，去设置 → 联网设置里重新选一个。",
            role.label()
        ));
    };
    if !supports(def, role) {
        return Some(format!(
            "{} 不提供{}能力，去设置 → 联网设置里重新选一个。",
            def.label,
            role.label()
        ));
    }
    config_for(conn, def).err()
}

fn build_binding(
    conn: &Connection,
    id: &str,
    role: Role,
) -> std::result::Result<(&'static ProviderDef, ProviderConfig), String> {
    let def = find(id).ok_or_else(|| {
        format!(
            "{}来源「{id}」已经不存在了，去设置 → 联网设置里重新选一个。",
            role.label()
        )
    })?;
    if !supports(def, role) {
        return Err(format!(
            "{} 不提供{}能力，去设置 → 联网设置里重新选一个。",
            def.label,
            role.label()
        ));
    }
    let cfg = config_for(conn, def)?;
    Ok((def, cfg))
}

fn build_search(
    def: &ProviderDef,
    cfg: ProviderConfig,
) -> std::result::Result<Arc<dyn SearchProvider>, String> {
    match def.id {
        DEFAULT_SEARCH => Ok(Arc::new(BuiltinBing)),
        deepseek::ID => Ok(Arc::new(deepseek::DeepSeek::new(
            cfg.base_url,
            cfg.api_key,
        ))),
        tavily::ID => Ok(Arc::new(tavily::Tavily::new(cfg.base_url, cfg.api_key))),
        brave::ID => Ok(Arc::new(brave::Brave::new(cfg.base_url, cfg.api_key))),
        searxng::ID => Ok(Arc::new(searxng::SearxNg::new(cfg.base_url))),
        custom::SEARCH_ID => {
            let spec = cfg.custom.ok_or_else(|| {
                format!("{} 还没有配置。", def.label)
            })?;
            Ok(Arc::new(custom::CustomSearch::new(spec, cfg.api_key)))
        }
        _ => Err(format!("{} 还没有接入。", def.label)),
    }
}

fn build_fetch(
    def: &ProviderDef,
    cfg: ProviderConfig,
) -> std::result::Result<Arc<dyn FetchProvider>, String> {
    match def.id {
        DEFAULT_FETCH => Ok(Arc::new(BuiltinDirect)),
        deepseek::ID => Ok(Arc::new(deepseek::DeepSeek::new(
            cfg.base_url,
            cfg.api_key,
        ))),
        tavily::ID => Ok(Arc::new(tavily::Tavily::new(cfg.base_url, cfg.api_key))),
        firecrawl::ID => Ok(Arc::new(firecrawl::Firecrawl::new(
            cfg.base_url,
            cfg.api_key,
        ))),
        jina::ID => Ok(Arc::new(jina::Jina::new(cfg.base_url, cfg.api_key))),
        custom::FETCH_ID => {
            let spec = cfg.custom.ok_or_else(|| {
                format!("{} 还没有配置。", def.label)
            })?;
            Ok(Arc::new(custom::CustomFetch::new(spec, cfg.api_key)))
        }
        _ => Err(format!("{} 还没有接入。", def.label)),
    }
}

// ─────────────────────────── 设置写入 ───────────────────────────

pub fn set_selected(conn: &Connection, role: Role, provider_id: &str) -> Result<()> {
    let def = find(provider_id).ok_or_else(|| {
        KivaiError::Msg(format!("没有这个联网服务商：{provider_id}"))
    })?;
    if !supports(def, role) {
        return fail(format!(
            "{} 不提供{}能力，不能用作{}来源。",
            def.label,
            role.label(),
            role.label()
        ));
    }
    if !is_configured(conn, def) {
        let what = if def.custom {
            "先把请求配置填好"
        } else if def.needs_key {
            "先把 Key 填上"
        } else {
            "先把服务地址填上"
        };
        return fail(format!("{} 还没有配置好，{what}再选它。", def.label));
    }
    db::set_meta(conn, role.meta_key(), def.id)?;
    Ok(())
}

/// 保存一个服务商的配置。`api_key` / `endpoint_id` 二选一：
/// - `endpoint_id`：引用同厂商的接入点 Key；
/// - `api_key`：自己存一把；
/// - 两个都不给：保留原来的 Key 来源，只允许改地址。
///
/// 自定义服务商不用 `base_url`，而是用 `custom_json` 传整份请求声明。
pub fn set_config(
    conn: &Connection,
    provider_id: &str,
    api_key: Option<&str>,
    base_url: Option<&str>,
    endpoint_id: Option<&str>,
    custom_json: Option<&str>,
) -> Result<()> {
    let def = find(provider_id)
        .ok_or_else(|| KivaiError::Msg(format!("没有这个联网服务商：{provider_id}")))?;
    if def.builtin {
        return fail(format!("{} 是内置服务商，不需要配置。", def.label));
    }

    let current = db::get_web_provider(conn, def.id)?;
    let ep_arg = endpoint_id.map(str::trim).filter(|s| !s.is_empty());
    let key_arg = api_key.map(str::trim).filter(|s| !s.is_empty());
    if ep_arg.is_some() && key_arg.is_some() {
        return fail("Key 来源只能选一种：要么用接入点，要么自己填。");
    }

    // 自定义服务商：声明必需；Key 只在 `${key}` 出现时必需。
    if def.custom {
        if ep_arg.is_some() {
            return fail(format!(
                "{} 不能用接入点的 Key，只能自己填或留空。",
                def.label
            ));
        }
        let raw = custom_json
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                KivaiError::Msg(format!("请填写 {} 的请求配置。", def.label))
            })?;
        let role = def.capabilities.first().copied().unwrap_or(Role::Search);
        let spec = custom::Spec::parse(raw, role).map_err(KivaiError::Msg)?;
        let key_enc = match key_arg {
            Some(key) => crate::dpapi::protect(key)?,
            None => current
                .as_ref()
                .map(|r| r.api_key_enc.clone())
                .unwrap_or_default(),
        };
        if spec.uses_key() && key_enc.is_empty() {
            return fail("请求里用到了 ${key}，请填写 Key。");
        }
        let canonical = serde_json::to_string(&spec)?;
        db::upsert_web_provider(
            conn,
            def.id,
            &spec.url,
            &key_enc,
            None,
            Some(&canonical),
        )?;
        return Ok(());
    }

    // 不需要 Key 的服务（自建 SearXNG）只保存地址。空地址等于没配置，
    // 不能让「保存成功」但实际上选不上。
    if !def.needs_key {
        if ep_arg.is_some() || key_arg.is_some() {
            return fail(format!("{} 不需要 Key。", def.label));
        }
        let base = base_url
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or_else(|| {
                current
                    .as_ref()
                    .map(|r| r.base_url.trim().to_string())
                    .filter(|s| !s.is_empty())
            })
            .unwrap_or_else(|| def.default_base_url.to_string());
        if base.is_empty() {
            return fail(format!("请填写 {} 的服务地址。", def.label));
        }
        db::upsert_web_provider(conn, def.id, &base, &[], None, None)?;
        return Ok(());
    }

    let (key_enc, ep_ref): (Vec<u8>, Option<String>) = match (ep_arg, key_arg) {
        (Some(ep_id), None) => {
            let ep = db::get_endpoint(conn, ep_id)?.ok_or_else(|| {
                KivaiError::Msg("这个 AI 接入点已经不存在了，刷新一下再选。".into())
            })?;
            if !same_vendor(def, &ep.base_url) {
                return fail(format!(
                    "接入点「{}」不是 {} 的服务，不能借用它的 Key。",
                    ep.label, def.label
                ));
            }
            if ep.api_key_enc.is_empty() {
                return fail(format!("接入点「{}」没有 Key。", ep.label));
            }
            (Vec::new(), Some(ep.id))
        }
        (None, Some(key)) => (crate::dpapi::protect(key)?, None),
        (None, None) => {
            let Some(row) = current else {
                return fail("请填写 Key。");
            };
            if row
                .credential_endpoint_id
                .as_deref()
                .is_some_and(|s| !s.trim().is_empty())
            {
                (Vec::new(), row.credential_endpoint_id)
            } else if !row.api_key_enc.is_empty() {
                (row.api_key_enc, None)
            } else {
                return fail("请填写 Key。");
            }
        }
        // 上面已经挡过；这里只是让 match 穷尽。
        (Some(_), Some(_)) => {
            return fail("Key 来源只能选一种：要么用接入点，要么自己填。");
        }
    };

    let base = base_url
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(def.default_base_url);
    // 借的是这家厂商的 Key，就只能发回这家厂商的地址。否则用户把地址改成
    // 任意代理后，这个 Key 就会被送到那个代理手里。
    if ep_ref.is_some() && !same_vendor(def, base) {
        return fail(format!(
            "借用接入点 Key 时，服务地址必须还是 {} 的官方地址。",
            def.label
        ));
    }
    db::upsert_web_provider(conn, def.id, base, &key_enc, ep_ref.as_deref(), None)?;
    Ok(())
}

/// 重置配置：删掉这个服务商的整行配置，回到「没配过」。
///
/// **不自动改槽位绑定**——搜索/抓取仍然指着它，设置页会显示「不可用」，用户
/// 自己另选。静默把槽位换成内置服务才是这里最不该做的事。
pub fn reset_config(conn: &Connection, provider_id: &str) -> Result<()> {
    let def = find(provider_id)
        .ok_or_else(|| KivaiError::Msg(format!("没有这个联网服务商：{provider_id}")))?;
    if def.builtin {
        return fail(format!("{} 是内置服务商，没有配置可以重置。", def.label));
    }
    db::delete_web_provider(conn, def.id)?;
    Ok(())
}

// ─────────────────────────── 测试连接 ───────────────────────────

pub enum TestTarget {
    Search(Arc<dyn SearchProvider>),
    Fetch(Arc<dyn FetchProvider>),
}

/// 只解析到「一个能发请求的实现」，**不发网络请求**。命令层在 DB 锁外再跑它。
pub fn test_target(conn: &Connection, provider_id: &str, role: Role) -> Result<TestTarget> {
    let def = find(provider_id)
        .ok_or_else(|| KivaiError::Msg(format!("没有这个联网服务商：{provider_id}")))?;
    if !supports(def, role) {
        return fail(format!(
            "{} 不提供{}能力。",
            def.label,
            role.label()
        ));
    }
    let cfg = config_for(conn, def).map_err(KivaiError::Msg)?;
    match role {
        Role::Search => build_search(def, cfg)
            .map(TestTarget::Search)
            .map_err(KivaiError::Msg),
        Role::Fetch => build_fetch(def, cfg)
            .map(TestTarget::Fetch)
            .map_err(KivaiError::Msg),
    }
}

pub async fn run_test(target: TestTarget) -> Result<String> {
    let client = http_client();
    let cancel = CancellationToken::new();
    match target {
        TestTarget::Search(p) => {
            // 一次真实的搜索，会消耗服务商的额度（DeepSeek 只对成功请求计费）。
            let hits = p.search(&client, "Kivai", &cancel).await?;
            if hits.is_empty() {
                Ok("连接正常，但这次搜索没有返回结果。".into())
            } else {
                Ok(format!("连接正常，返回 {} 条结果。", hits.len()))
            }
        }
        TestTarget::Fetch(p) => {
            let page = p.fetch(&client, "https://example.com", &cancel).await?;
            Ok(format!(
                "连接正常：{}（{} 字）。",
                page.title,
                page.text.chars().count()
            ))
        }
    }
}

// ─────────────────────────── 共用小工具 ───────────────────────────

/// 服务商响应体的字节上限。内置直连抓网页是 2 MB（见 `fetch.rs`），云端和
/// 自定义服务商走同一个量级：搜索/抓取的 JSON 再大也不该超过它。超过说明服务端
/// 异常或响应不可信，继续读只会把内存吃光。
const MAX_RESPONSE_BYTES: usize = 2 * 1024 * 1024;

/// 发一次请求并把成功响应的正文原样取回来。
///
/// 只在**连接没建立**时重试一次——这时请求确实没发出去，重试安全。超时不能
/// 重试：请求可能已经到了服务端，重发既可能重复计费，又多等一整个超时周期。
/// HTTP 错误也不重试，429/5xx 再打一次只会加重限流。
///
/// `build` 每次重试都重新构造请求，因为 `RequestBuilder` 不能复用。
pub(crate) async fn send_text(
    provider: &str,
    role: Role,
    timeout: Duration,
    cancel: &CancellationToken,
    build: impl Fn() -> reqwest::RequestBuilder,
) -> Result<String> {
    let mut attempt = 0;
    let resp = loop {
        if cancel.is_cancelled() {
            return fail("已中断。");
        }
        // 发送和取消赛跑：服务商自己的超时可能是 20–30 秒，按 Esc 不该等那么久。
        let sent = tokio::select! {
            _ = cancel.cancelled() => return fail("已中断。"),
            sent = build().timeout(timeout).send() => sent,
        };
        match sent {
            Ok(r) => break r,
            Err(e) if attempt == 0 && e.is_connect() && !cancel.is_cancelled() => {
                attempt += 1;
                tokio::time::sleep(Duration::from_millis(400)).await;
            }
            Err(e) => return fail(format!("连不上 {}：{}", provider, short(&e))),
        }
    };

    let status = resp.status();
    // 不用 `resp.text()`：它会无上限地把整个响应读进内存。这里边读边数，
    // 同时让取消也能打断读 body（服务端可能已经发完头、正文却一直流）。
    let mut resp = resp;
    let mut body = Vec::new();
    let mut too_large = false;
    loop {
        if cancel.is_cancelled() {
            return fail("已中断。");
        }
        let chunk = tokio::select! {
            _ = cancel.cancelled() => return fail("已中断。"),
            chunk = resp.chunk() => chunk,
        };
        match chunk {
            Ok(Some(chunk)) => {
                if body.len() + chunk.len() > MAX_RESPONSE_BYTES {
                    too_large = true;
                    break;
                }
                body.extend_from_slice(&chunk);
            }
            Ok(None) => break,
            Err(e) => {
                return fail(format!("读取 {} 的返回失败：{}", provider, short(&e)));
            }
        }
    }
    let text = String::from_utf8_lossy(&body).into_owned();
    if !status.is_success() {
        return Err(api_error(provider, role, status.as_u16(), &text));
    }
    if too_large {
        return fail(format!(
            "{} 返回的内容超过 {} KB，已放弃。",
            provider,
            MAX_RESPONSE_BYTES / 1024
        ));
    }
    Ok(text)
}

/// 搜索结果里单条字段的长度上限。条数已经封在
/// [`super::search::MAX_RESULTS`]，但服务商返回的 JSON 不可信：一条超长摘要
/// 仍然可能把最新一轮的工具结果顶爆（最新一轮不参与上下文回收裁剪）。
const MAX_TITLE_CHARS: usize = 200;
const MAX_SNIPPET_CHARS: usize = 1_000;
/// 网址不能截断——截出来的就是错网址，抓取时只会白跑一次。超长整条丢掉。
const MAX_URL_CHARS: usize = 2_048;

/// 带省略号地截到 `max` 个字符。标题/摘要不是正文，不需要 `truncate_chars`
/// 那句「后面截掉了」的提示，省得 8 条结果每条都带一遍。
fn clip_chars(s: &str, max: usize) -> String {
    let mut out: String = s.chars().take(max).collect();
    if s.chars().count() > max {
        out.push('…');
    }
    out
}

/// 把一条搜索结果放进列表：只收 http(s)、去重、标题空时用网址顶上、
/// 最多收 [`super::search::MAX_RESULTS`] 条，单条字段超长时截断。各适配器只
/// 负责取出字段；长度边界放在这里，内置、云端和以后插件式服务商一视同仁。
pub(crate) fn push_hit(hits: &mut Vec<Hit>, title: &str, url: &str, snippet: &str) {
    let url = url.trim();
    if !url.starts_with("http") || url.chars().count() > MAX_URL_CHARS {
        return;
    }
    if hits.len() >= super::search::MAX_RESULTS || hits.iter().any(|h| h.url == url) {
        return;
    }
    let title = title.trim();
    hits.push(Hit {
        title: clip_chars(if title.is_empty() { url } else { title }, MAX_TITLE_CHARS),
        url: url.to_string(),
        snippet: clip_chars(snippet.trim(), MAX_SNIPPET_CHARS),
    });
}

/// 从 Markdown 的第一个一级标题里取网页标题。很多抓取服务只给正文，
/// 标题自己从正文里找比直接显示域名好读。
fn markdown_title(text: &str) -> Option<String> {
    text.lines()
        .map(str::trim)
        .find(|line| line.starts_with("# "))
        .map(|line| line.trim_start_matches('#').trim().to_string())
        .filter(|s| !s.is_empty())
}

/// 抓取结果的标题：服务商给的 > 正文里的第一个标题 > 域名。
pub(crate) fn page_title(title: &str, body: &str, url: &Url) -> String {
    let title = title.trim();
    if !title.is_empty() {
        return title.chars().take(200).collect();
    }
    if let Some(title) = markdown_title(body) {
        return title.chars().take(200).collect();
    }
    url.host_str().unwrap_or(url.as_str()).to_string()
}

/// 去掉搜索结果摘要里的高亮标签（Brave 会用 `<strong>` 标关键词）。
pub(crate) fn strip_tags(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut in_tag = false;
    for ch in raw.chars() {
        match ch {
            '<' => in_tag = true,
            '>' => in_tag = false,
            _ if !in_tag => out.push(ch),
            _ => {}
        }
    }
    out.trim().to_string()
}

/// 和 `WebRuntime` 用同一套 client：不自动跟重定向、12 秒整体超时。
pub fn http_client() -> reqwest::Client {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(8))
        .timeout(super::FETCH_TIMEOUT)
        .build()
        .unwrap_or_else(|_| reqwest::Client::new())
}

pub(crate) fn short(e: &reqwest::Error) -> &'static str {
    if e.is_timeout() {
        "超时"
    } else if e.is_connect() {
        "连接失败"
    } else {
        "网络错误"
    }
}

/// 把云端服务商的 HTTP 错误翻成模型/用户都能照着做的一句话。
pub(crate) fn api_error(provider: &str, role: Role, status: u16, body: &str) -> KivaiError {
    let detail = serde_json::from_str::<serde_json::Value>(body)
        .ok()
        .and_then(|v| {
            // 各家错误体的形状不一样：OpenAI 系是 /error/message，Firecrawl 是
            // /error 字符串，其余常见的是 /message 或 /detail。
            ["/error/message", "/error", "/message", "/detail"]
                .iter()
                .find_map(|path| v.pointer(path).and_then(|m| m.as_str()))
                .map(str::trim)
                .filter(|m| !m.is_empty())
                .map(|m| m.chars().take(200).collect::<String>())
        });
    let base = match status {
        401 => format!("{provider} 的 Key 不对或已过期，去设置 → 联网设置里检查。"),
        402 => format!("{provider} 账户余额不足，充值后再试。"),
        403 if role == Role::Fetch => {
            format!("{provider} 拒绝了这次抓取（安全策略），换一个来源。")
        }
        403 => format!(
            "{provider} 拒绝了这次搜索（Key 权限不足，或服务没有开启 JSON 输出）。"
        ),
        404 if role == Role::Fetch => {
            format!("{provider} 抓不到这一页的正文（网站拒绝或没有可提取内容），换一个来源。")
        }
        408 => format!("{provider} 读取请求超时了，等一会儿再试。"),
        429 => format!("{provider} 说请求太频繁或额度用完了（HTTP 429），等一会儿再试。"),
        s if (500..600).contains(&s) => {
            format!("{provider} 服务端出错（HTTP {s}），等一会儿再试。")
        }
        _ => format!("{provider} 返回 HTTP {status}。"),
    };
    match detail {
        Some(d) => KivaiError::Msg(format!("{base}（{d}）")),
        None => KivaiError::Msg(base),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capabilities_are_declared_per_provider() {
        let bing = find(DEFAULT_SEARCH).unwrap();
        assert!(supports(bing, Role::Search));
        assert!(!supports(bing, Role::Fetch));

        let direct = find(DEFAULT_FETCH).unwrap();
        assert!(supports(direct, Role::Fetch));
        assert!(!supports(direct, Role::Search));

        let ds = find(deepseek::ID).unwrap();
        assert!(supports(ds, Role::Search));
        assert!(supports(ds, Role::Fetch));

        let tavily = find(tavily::ID).unwrap();
        assert!(supports(tavily, Role::Search));
        assert!(supports(tavily, Role::Fetch));

        let brave = find(brave::ID).unwrap();
        assert!(supports(brave, Role::Search));
        assert!(!supports(brave, Role::Fetch));

        let firecrawl = find(firecrawl::ID).unwrap();
        assert!(!supports(firecrawl, Role::Search));
        assert!(supports(firecrawl, Role::Fetch));

        let jina = find(jina::ID).unwrap();
        assert!(!supports(jina, Role::Search));
        assert!(supports(jina, Role::Fetch));

        let searxng = find(searxng::ID).unwrap();
        assert!(supports(searxng, Role::Search));
        assert!(!supports(searxng, Role::Fetch));
        assert!(!searxng.needs_key);
        assert!(searxng.needs_base_url);

        let custom_search = find(custom::SEARCH_ID).unwrap();
        assert!(custom_search.custom);
        assert!(custom_search.key_optional);
        assert!(supports(custom_search, Role::Search));
        assert!(!supports(custom_search, Role::Fetch));

        let custom_fetch = find(custom::FETCH_ID).unwrap();
        assert!(custom_fetch.custom);
        assert!(custom_fetch.key_optional);
        assert!(!supports(custom_fetch, Role::Search));
        assert!(supports(custom_fetch, Role::Fetch));
    }

    #[test]
    fn a_keyless_self_hosted_provider_needs_only_a_base_url() {
        let t = TempDb::new("keyless");
        let conn = db::open(&t.db).unwrap();
        let def = find(searxng::ID).unwrap();

        // 没有地址就不能选，也不能假装已配置。
        assert!(!is_configured(&conn, def));
        assert!(set_selected(&conn, Role::Search, searxng::ID).is_err());

        // 只填地址（不填 Key）即可。
        set_config(
            &conn,
            searxng::ID,
            None,
            Some("http://127.0.0.1:8080"),
            None,
            None,
        )
        .unwrap();
        assert!(is_configured(&conn, def));
        let cfg = config_for(&conn, def).unwrap();
        assert_eq!(cfg.base_url, "http://127.0.0.1:8080");
        assert!(cfg.api_key.is_empty());
        set_selected(&conn, Role::Search, searxng::ID).unwrap();
        assert_eq!(selected_id(&conn, Role::Search), searxng::ID);

        // 库里如果留着一条空地址（旧版本/外部写入），也要判成「没配置」，
        // 不能当成可用服务去发请求。
        db::upsert_web_provider(&conn, searxng::ID, "", &[], None, None).unwrap();
        assert!(!is_configured(&conn, def));
    }

    #[test]
    fn a_keyless_provider_refuses_key_material() {
        let t = TempDb::new("keyless-key");
        let conn = db::open(&t.db).unwrap();
        assert!(set_config(
            &conn,
            searxng::ID,
            Some("sk-whatever"),
            Some("http://127.0.0.1:8080"),
            None,
            None,
        )
        .is_err());
    }

    #[test]
    fn only_same_vendor_endpoints_can_lend_a_key() {
        let ds = find(deepseek::ID).unwrap();
        assert!(same_vendor(ds, "https://api.deepseek.com"));
        assert!(same_vendor(ds, "https://api.deepseek.com/v1"));
        assert!(!same_vendor(ds, "https://api.siliconflow.cn/v1"));
        assert!(!same_vendor(ds, "https://registry.example.com"));
        assert!(!same_vendor(ds, "not a url"));
    }

    #[test]
    fn role_parsing_accepts_only_the_two_known_values() {
        assert_eq!(Role::parse("search").unwrap(), Role::Search);
        assert_eq!(Role::parse("fetch").unwrap(), Role::Fetch);
        assert!(Role::parse("crawl").is_err());
    }

    struct TempDb {
        db: std::path::PathBuf,
    }
    impl TempDb {
        fn new(tag: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "kivai-provider-{tag}-{}",
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_nanos())
                    .unwrap_or_default()
            ));
            std::fs::create_dir_all(&dir).unwrap();
            Self {
                db: dir.join("kivai.db"),
            }
        }
    }
    impl Drop for TempDb {
        fn drop(&mut self) {
            if let Some(dir) = self.db.parent() {
                let _ = std::fs::remove_dir_all(dir);
            }
        }
    }

    fn add_endpoint(conn: &Connection, id: &str, base: &str, key: Option<&str>) {
        // 和真实保存路径一样用 DPAPI 加密：`is_configured` 会去解密，
        // 塞一段假密文会让「已配置」判成 false。
        let enc = key.map(|k| crate::dpapi::protect(k).unwrap());
        db::upsert_endpoint(
            conn,
            id,
            crate::domain::EndpointKind::Cloud,
            "测试",
            base,
            crate::domain::Protocol::OpenAi,
            enc.as_deref(),
        )
        .unwrap();
    }

    #[test]
    fn the_default_slots_are_the_builtin_providers() {
        let t = TempDb::new("defaults");
        let conn = db::open(&t.db).unwrap();
        assert_eq!(selected_id(&conn, Role::Search), DEFAULT_SEARCH);
        assert_eq!(selected_id(&conn, Role::Fetch), DEFAULT_FETCH);
        assert!(selected_error(&conn, Role::Search).is_none());
        assert!(selected_error(&conn, Role::Fetch).is_none());
    }

    #[test]
    fn an_unconfigured_provider_cannot_be_selected() {
        let t = TempDb::new("unconfigured");
        let conn = db::open(&t.db).unwrap();
        assert!(set_selected(&conn, Role::Search, deepseek::ID).is_err());
        // 默认来源没被这次失败改掉。
        assert_eq!(selected_id(&conn, Role::Search), DEFAULT_SEARCH);
    }

    #[test]
    fn a_same_vendor_endpoint_can_lend_its_key() {
        let t = TempDb::new("borrow");
        let conn = db::open(&t.db).unwrap();
        add_endpoint(&conn, "ds", "https://api.deepseek.com/v1", Some("fake-key"));
        set_config(&conn, deepseek::ID, None, None, Some("ds"), None).unwrap();

        let row = db::get_web_provider(&conn, deepseek::ID).unwrap().unwrap();
        assert_eq!(row.credential_endpoint_id.as_deref(), Some("ds"));
        assert!(row.api_key_enc.is_empty());
        assert_eq!(
            credential_source(&conn, find(deepseek::ID).unwrap()),
            Some("endpoint")
        );
        // 借到 Key 之后就可以选了。
        set_selected(&conn, Role::Search, deepseek::ID).unwrap();
        assert_eq!(selected_id(&conn, Role::Search), deepseek::ID);
    }

    #[test]
    fn resetting_a_config_returns_the_provider_to_unconfigured() {
        let t = TempDb::new("reset");
        let conn = db::open(&t.db).unwrap();
        add_endpoint(&conn, "ds", "https://api.deepseek.com/v1", Some("fake-key"));
        set_config(&conn, deepseek::ID, None, None, Some("ds"), None).unwrap();
        assert!(has_config(&conn, find(deepseek::ID).unwrap()));
        set_selected(&conn, Role::Search, deepseek::ID).unwrap();

        reset_config(&conn, deepseek::ID).unwrap();

        assert!(!has_config(&conn, find(deepseek::ID).unwrap()));
        assert!(!is_configured(&conn, find(deepseek::ID).unwrap()));
        assert!(db::get_web_provider(&conn, deepseek::ID).unwrap().is_none());
        // 槽位仍然指着它，但会明确报「没配置」，不会静默换成内置服务。
        assert_eq!(selected_id(&conn, Role::Search), deepseek::ID);
        assert!(selected_error(&conn, Role::Search)
            .unwrap()
            .contains("还没有配置"));

        // 内置服务没有配置可以重置。
        assert!(reset_config(&conn, DEFAULT_SEARCH).is_err());
    }

    #[test]
    fn borrowing_a_key_to_a_proxy_address_is_refused() {
        let t = TempDb::new("borrow-proxy");
        let conn = db::open(&t.db).unwrap();
        add_endpoint(&conn, "ds", "https://api.deepseek.com/v1", Some("fake-key"));
        let err = set_config(
            &conn,
            deepseek::ID,
            None,
            Some("https://proxy.example.com/v1"),
            Some("ds"),
            None,
        )
        .unwrap_err();
        assert!(err.to_string().contains("官方地址"));
        // 失败的写入没有留下半套配置。
        assert!(db::get_web_provider(&conn, deepseek::ID).unwrap().is_none());
    }

    #[test]
    fn a_different_vendor_endpoint_cannot_lend_its_key() {
        let t = TempDb::new("borrow-other");
        let conn = db::open(&t.db).unwrap();
        add_endpoint(
            &conn,
            "sf",
            "https://api.siliconflow.cn/v1",
            Some("fake-key"),
        );
        assert!(
            set_config(&conn, deepseek::ID, None, None, Some("sf"), None).is_err()
        );
    }

    #[test]
    fn a_custom_provider_needs_a_declaration_and_only_the_key_it_uses() {
        let t = TempDb::new("custom");
        let conn = db::open(&t.db).unwrap();
        let def = find(custom::SEARCH_ID).unwrap();

        // 没有声明 = 没配置，不能选。
        assert!(!is_configured(&conn, def));
        assert!(set_selected(&conn, Role::Search, custom::SEARCH_ID).is_err());

        // 声明里没用 ${key}：不填 Key 也能保存、能选中。
        let keyless = r#"{
            "method": "GET",
            "url": "https://example.com/s?q=${query}",
            "response": {"hits": "/results", "url": "/url"}
        }"#;
        set_config(&conn, custom::SEARCH_ID, None, None, None, Some(keyless)).unwrap();
        assert!(is_configured(&conn, def));
        let cfg = config_for(&conn, def).unwrap();
        assert!(cfg.api_key.is_empty());
        assert_eq!(cfg.custom.unwrap().method, custom::Method::Get);
        set_selected(&conn, Role::Search, custom::SEARCH_ID).unwrap();
        assert_eq!(selected_id(&conn, Role::Search), custom::SEARCH_ID);

        // 声明里用了 ${key}：没有 Key 就拒绝保存；填了才通过。
        let with_key = r#"{
            "method": "GET",
            "url": "https://example.com/s?q=${query}&k=${key}",
            "response": {"hits": "/results", "url": "/url"}
        }"#;
        assert!(set_config(&conn, custom::SEARCH_ID, None, None, None, Some(with_key)).is_err());
        set_config(&conn, custom::SEARCH_ID, Some("k-1"), None, None, Some(with_key)).unwrap();
        assert_eq!(config_for(&conn, def).unwrap().api_key, "k-1");

        // 自定义服务商不能借接入点的 Key。
        add_endpoint(&conn, "ds", "https://api.deepseek.com/v1", Some("fake-key"));
        assert!(set_config(
            &conn,
            custom::SEARCH_ID,
            None,
            None,
            Some("ds"),
            Some(keyless)
        )
        .is_err());
    }

    #[test]
    fn a_custom_declaration_is_stored_canonically_and_readable_by_the_ui() {
        let t = TempDb::new("custom-json");
        let conn = db::open(&t.db).unwrap();
        let raw = r#"{
            "method": "POST",
            "url": "https://example.com/s",
            "headers": {"Authorization": "Bearer ${key}"},
            "body": "{\"q\":\"${query}\"}",
            "response": {"hits": "/data", "title": "/t", "url": "/u", "snippet": "/s"}
        }"#;
        set_config(&conn, custom::SEARCH_ID, Some("k-1"), None, None, Some(raw)).unwrap();

        let spec = custom_spec(&conn, find(custom::SEARCH_ID).unwrap()).unwrap();
        assert_eq!(spec.method, custom::Method::Post);
        assert_eq!(spec.response.hits.as_deref(), Some("/data"));
        // 存的是规范化之后的 JSON：空白被压掉，但字段一个不少。
        let stored = db::get_web_provider(&conn, custom::SEARCH_ID)
            .unwrap()
            .unwrap()
            .config_json
            .unwrap();
        assert!(!stored.contains('\n'));
        assert!(stored.contains("\"hits\":\"/data\""));
    }

    /// 超长摘要/标题要截，超长网址要整条丢：截网址只会得到抓不开的错地址。
    #[test]
    fn search_hits_are_clipped_so_one_provider_cannot_blow_the_context() {
        let mut hits = Vec::new();

        let too_long_url = format!("https://example.com/{}", "a".repeat(MAX_URL_CHARS));
        push_hit(&mut hits, "标题", &too_long_url, "摘要");
        assert!(hits.is_empty(), "超长网址应该整条丢掉");

        let title = "标".repeat(MAX_TITLE_CHARS + 10);
        let snippet = "摘".repeat(MAX_SNIPPET_CHARS + 10);
        push_hit(&mut hits, &title, "https://example.com/a", &snippet);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].title.chars().count(), MAX_TITLE_CHARS + 1);
        assert_eq!(hits[0].snippet.chars().count(), MAX_SNIPPET_CHARS + 1);
        assert!(hits[0].title.ends_with('…'));
        assert!(hits[0].snippet.ends_with('…'));

        // 正常长度原样保留。
        push_hit(&mut hits, "正常标题", "https://example.com/b", "正常摘要");
        assert_eq!(hits[1].title, "正常标题");
        assert_eq!(hits[1].snippet, "正常摘要");
    }

    /// 服务商返回超过上限的正文时必须早点停，不能把它整个读进内存。
    #[tokio::test]
    async fn an_oversized_provider_response_is_refused() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            // 先把请求头读掉：不读就关连接，Windows 会发 RST，客户端读正文时会
            // 先拿到「网络错误」，测不到字节上限那条分支。
            let mut request = [0u8; 1024];
            let _ = stream.read(&mut request).await;
            let body_len = MAX_RESPONSE_BYTES + 1;
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\
                 Content-Length: {body_len}\r\nConnection: close\r\n\r\n"
            );
            if stream.write_all(head.as_bytes()).await.is_err() {
                return;
            }
            let chunk = vec![b'x'; 64 * 1024];
            let mut sent = 0usize;
            while sent < body_len {
                let n = (body_len - sent).min(chunk.len());
                if stream.write_all(&chunk[..n]).await.is_err() {
                    return;
                }
                sent += n;
            }
        });

        let client = http_client();
        let cancel = CancellationToken::new();
        let err = send_text("测试服务商", Role::Search, Duration::from_secs(5), &cancel, || {
            client.get(format!("http://{addr}/"))
        })
        .await
        .unwrap_err();
        assert!(err.to_string().contains("超过"), "{err}");
        server.abort();
    }

    /// 按 Esc 时，云端请求不能继续等到服务商自己的 20–30 秒超时。
    #[tokio::test]
    async fn cancellation_aborts_an_in_flight_provider_request() {
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            // 接住连接但永远不回包。
            let (_stream, _) = listener.accept().await.unwrap();
            tokio::time::sleep(Duration::from_secs(30)).await;
        });

        let cancel = CancellationToken::new();
        let trigger = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            trigger.cancel();
        });

        let client = http_client();
        let started = std::time::Instant::now();
        let err = send_text("测试服务商", Role::Search, Duration::from_secs(20), &cancel, || {
            client.get(format!("http://{addr}/"))
        })
        .await
        .unwrap_err();
        assert!(err.to_string().contains("已中断"), "{err}");
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "取消要立刻生效，不能等服务商超时"
        );
        server.abort();
    }
}
