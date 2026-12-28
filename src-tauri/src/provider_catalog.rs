//! 随安装包分发的第三方服务商目录。
//!
//! 这份数据属于 Kivai 产品内容，不是用户配置：由发布方统一维护，编译进二进制
//! （仓库里是 `builtin/providers.json`），不写用户数据库，也不会因为用户手改
//! 本机文件而漂移。它只回答两件事：
//!
//! - 「新增第三方服务商」时列哪些候选；
//! - 「获取可用模型 / 恢复默认模型」时某家默认有哪些模型。
//!
//! 用户真正启用了哪些服务商、模型目录是什么，只存在数据目录下的 `models.yml`。
//! **目录里下架一家服务商，不影响已经配置过它的用户**：文件里记着自己的
//! `kind` 和 `protocol`，目录只负责新增候选。

use crate::domain::{CacheUsage, ChatThinking, Protocol, ProviderCatalogEntry};
use crate::error::{KivaiError, Result};
use serde::Deserialize;
use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;

const SCHEMA: u32 = 1;
const BUNDLED: &[u8] = include_bytes!("../builtin/providers.json");

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawCatalog {
    schema: u32,
    providers: Vec<ProviderCatalogEntry>,
}

static CACHE: OnceLock<std::result::Result<Vec<ProviderCatalogEntry>, String>> = OnceLock::new();

/// 整份目录，保持随包文件里的顺序（界面下拉也按这个顺序）。解析失败说明
/// 打进去的数据坏了。
pub fn list() -> Result<Vec<ProviderCatalogEntry>> {
    Ok(entries()?.to_vec())
}

/// 按 id 索引的目录。保存和同步时用来判断一家是不是内置第三方。
pub fn map() -> Result<HashMap<String, ProviderCatalogEntry>> {
    Ok(entries()?
        .iter()
        .cloned()
        .map(|entry| (entry.id.clone(), entry))
        .collect())
}

fn entries() -> Result<&'static [ProviderCatalogEntry]> {
    match CACHE.get_or_init(|| parse(BUNDLED)) {
        Ok(list) => Ok(list.as_slice()),
        Err(e) => Err(KivaiError::Msg(format!("内置服务商目录不可用：{e}"))),
    }
}

/// 某次请求该用哪套缓存字段路径。
///
/// 先按「协议 + 地址」在内置目录里找这家服务商的声明；找不到（自定义服务商、
/// 用户改了第三方地址、目录里已下架）就用协议默认口径。自定义服务商不在目录
/// 里，走的就是默认那份，所以不需要把字段路径写进 `models.yml`。
///
/// 目录解析失败也不让聊天失败：只是退回默认口径，最多统计少一项。
pub fn cache_usage_for(protocol: Protocol, base_url: &str) -> CacheUsage {
    let needle = crate::provider::normalize_base(base_url).to_ascii_lowercase();
    if let Ok(list) = entries() {
        for provider in list {
            if provider.protocol == protocol
                && crate::provider::normalize_base(&provider.base_url).to_ascii_lowercase()
                    == needle
                && let Some(usage) = &provider.cache_usage
            {
                return usage.clone();
            }
        }
    }
    CacheUsage::protocol_default(protocol)
}

/// 某次 Chat 流式请求该用哪套「打开思考」的字段。
///
/// 和 [`cache_usage_for`] 同一套查找：按「协议 + 归一化地址」在目录里找。
/// 没声明就返回 `None`，请求体里一个多余键都不加——未知服务商可能把不认识
/// 的字段直接 400 掉。目录解析失败也只当作没声明，不让聊天失败。
pub fn chat_thinking_for(protocol: Protocol, base_url: &str) -> Option<ChatThinking> {
    let needle = crate::provider::normalize_base(base_url).to_ascii_lowercase();
    entries().ok()?.iter().find_map(|provider| {
        (provider.protocol == protocol
            && crate::provider::normalize_base(&provider.base_url).to_ascii_lowercase() == needle)
            .then(|| provider.thinking.clone())
            .flatten()
    })
}

fn parse(bytes: &[u8]) -> std::result::Result<Vec<ProviderCatalogEntry>, String> {
    // Windows 记事本可能存成带 BOM 的 UTF-8；JSON 本身不认 BOM，这里吞掉。
    let bytes = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes);
    let raw: RawCatalog = serde_json::from_slice(bytes)
        .map_err(|e| format!("不是合法 JSON，或字段名/类型不对：{e}"))?;
    if raw.schema != SCHEMA {
        return Err(format!("schema 必须是 {SCHEMA}。"));
    }

    let mut seen = HashSet::new();
    for provider in &raw.providers {
        if provider.id.trim().is_empty() {
            return Err("有服务商缺少 id。".into());
        }
        if provider
            .id
            .chars()
            .any(|c| c.is_control() || c.is_whitespace())
        {
            return Err(format!("服务商 id 不能包含空白或控制字符：{}。", provider.id));
        }
        if provider.name.trim().is_empty() {
            return Err(format!("服务商「{}」缺少显示名。", provider.id));
        }
        if provider.base_url.trim().is_empty() {
            return Err(format!("服务商「{}」缺少 baseUrl。", provider.id));
        }
        if !seen.insert(provider.id.as_str()) {
            return Err(format!("服务商 id 重复：{}。", provider.id));
        }

        let mut model_ids = HashSet::new();
        for model in &provider.models {
            if model.id.trim().is_empty() {
                return Err(format!("服务商「{}」有模型缺少 id。", provider.id));
            }
            if !model_ids.insert(model.id.as_str()) {
                return Err(format!(
                    "服务商「{}」的模型 id 重复：{}。",
                    provider.id, model.id
                ));
            }
        }

        // 思考开关是数据，但只允许「布尔开关塞进 chat_template_kwargs」这一种
        // 形状：它只服务已知服务商，不开放任意请求体。
        if let Some(thinking) = &provider.thinking {
            let Some(kwargs) = &thinking.chat_template_kwargs else {
                return Err(format!(
                    "服务商「{}」的 thinking 缺少 chatTemplateKwargs。",
                    provider.id
                ));
            };
            if kwargs.is_empty() {
                return Err(format!(
                    "服务商「{}」的 thinking.chatTemplateKwargs 不能为空。",
                    provider.id
                ));
            }
            for (key, on) in kwargs {
                let valid_key = !key.is_empty()
                    && key.len() <= 64
                    && key
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || c == '_');
                if !valid_key {
                    return Err(format!(
                        "服务商「{}」的 thinking.chatTemplateKwargs 键不合法：{key}。",
                        provider.id
                    ));
                }
                if !on {
                    return Err(format!(
                        "服务商「{}」的 thinking.chatTemplateKwargs.{key} 只能是 true。",
                        provider.id
                    ));
                }
            }
        }

        // 缓存字段路径是数据，但只允许「点分的小写字段名」这一种形状：
        // 它不是给用户随便填的表达式，解析器只按 `.get(段)` 一层层取。
        if let Some(usage) = &provider.cache_usage {
            for (kind, paths) in [("read", &usage.read), ("write", &usage.write)] {
                if paths.len() > 8 {
                    return Err(format!(
                        "服务商「{}」的 cacheUsage.{kind} 最多 8 条候选。",
                        provider.id
                    ));
                }
                for path in paths {
                    let valid = !path.is_empty()
                        && path.len() <= 96
                        && path.split('.').count() <= 6
                        && path.split('.').all(|seg| {
                            !seg.is_empty()
                                && seg
                                    .chars()
                                    .all(|c| c.is_ascii_alphanumeric() || c == '_')
                        });
                    if !valid {
                        return Err(format!(
                            "服务商「{}」的 cacheUsage.{kind} 路径不合法：{path}。",
                            provider.id
                        ));
                    }
                }
            }
        }
    }

    // 顺序就是维护者排的顺序：普通服务商在前，套餐变体紧跟其后。
    Ok(raw.providers)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bundled_catalog_parses_and_contains_expected_providers() {
        let list = parse(BUNDLED).expect("随包服务商目录必须能解析");
        for id in [
            "deepseek",
            "qwen",
            "qwen-token-plan-cn",
            "qwen-token-plan-individual-cn",
            "agnes",
        ] {
            let entry = list
                .iter()
                .find(|p| p.id == id)
                .unwrap_or_else(|| panic!("目录里应当有 {id}"));
            assert_eq!(entry.protocol, crate::domain::Protocol::OpenAi);
            assert!(!entry.models.is_empty(), "{id} 应当有默认模型");
        }

        let deepseek = list.iter().find(|p| p.id == "deepseek").unwrap();
        assert_eq!(deepseek.base_url, "https://api.deepseek.com");

        let individual = list
            .iter()
            .find(|p| p.id == "qwen-token-plan-individual-cn")
            .unwrap();
        assert!(
            !individual.models.iter().any(|m| m.id == "glm-5"),
            "个人版目录不应该混进团队版专属模型"
        );

        // 火山方舟走 Responses 协议：后付费和 Coding Plan 两个入口共用一套适配器，
        // 差别只在 baseUrl 和短模型名，不进代码分支。
        for (id, base_url) in [
            ("volcengine-ark", "https://ark.cn-beijing.volces.com/api/v3"),
            (
                "volcengine-coding-plan",
                "https://ark.cn-beijing.volces.com/api/coding/v3",
            ),
        ] {
            let entry = list
                .iter()
                .find(|p| p.id == id)
                .unwrap_or_else(|| panic!("目录里应当有 {id}"));
            assert_eq!(entry.protocol, crate::domain::Protocol::OpenAiResponses);
            assert_eq!(entry.base_url, base_url);
            assert!(!entry.models.is_empty(), "{id} 应当有默认模型");
        }
    }

    #[test]
    fn duplicate_provider_ids_are_rejected() {
        let raw = br#"{
            "schema": 1,
            "providers": [
                {"id":"a","name":"A","protocol":"openai","baseUrl":"https://a.example","models":[]},
                {"id":"a","name":"B","protocol":"openai","baseUrl":"https://b.example","models":[]}
            ]
        }"#;
        let err = parse(raw).unwrap_err();
        assert!(err.contains("重复"), "{err}");
    }

    #[test]
    fn unknown_schema_is_rejected() {
        let raw = br#"{"schema":2,"providers":[]}"#;
        assert!(parse(raw).unwrap_err().contains("schema"));
    }

    /// 思考开关按「协议 + 地址」从目录里取；没声明的服务商一个键都不加。
    #[test]
    fn chat_thinking_comes_from_catalog_only_for_declared_provider() {
        let agnes = chat_thinking_for(Protocol::OpenAi, "https://api.agnes-ai.cn/v1/")
            .expect("Agnes 的 Chat 思考开关应当写在目录里");
        let kwargs = agnes.chat_template_kwargs.expect("Agnes 用 chat_template_kwargs");
        assert_eq!(kwargs.get("enable_thinking"), Some(&true));

        assert!(
            chat_thinking_for(Protocol::OpenAi, "https://example.invalid/v1").is_none(),
            "自定义地址没声明，不能凭空多发字段"
        );
        assert!(
            chat_thinking_for(Protocol::OpenAiResponses, "https://api.agnes-ai.cn/v1").is_none(),
            "声明只属于 Chat 协议那条目录，Responses 不吃"
        );
    }

    /// 开关只能是 `chat_template_kwargs` 里的布尔 true；别的形状解析阶段就拒绝。
    #[test]
    fn malformed_chat_thinking_is_rejected() {
        for thinking in [
            r#"{"chatTemplateKwargs":{"enable_thinking":false}}"#,
            r#"{"chatTemplateKwargs":{}}"#,
            r#"{"other":"x"}"#,
        ] {
            let raw = format!(
                r#"{{"schema":1,"providers":[{{"id":"a","name":"A","protocol":"openai",
                    "baseUrl":"https://a.example","thinking":{thinking},"models":[]}}]}}"#
            );
            let err = parse(raw.as_bytes()).unwrap_err();
            // 未知键由 serde 在类型层拒绝，报的是字段名；false/空对象走我们的校验。
            assert!(
                err.contains("thinking") || err.contains("chatTemplateKwargs"),
                "{thinking}: {err}"
            );
        }
    }

    /// 缓存字段路径从目录里取；自定义地址没有条目时退回协议默认。
    #[test]
    fn cache_usage_comes_from_catalog_and_falls_back() {
        let deepseek = cache_usage_for(Protocol::OpenAi, "https://api.deepseek.com/");
        assert_eq!(
            deepseek.read,
            vec![
                "prompt_tokens_details.cached_tokens".to_string(),
                "prompt_cache_hit_tokens".to_string()
            ]
        );
        assert!(deepseek.write.is_empty(), "DeepSeek 不报缓存写入");

        let custom = cache_usage_for(Protocol::OpenAi, "https://example.invalid/v1");
        assert!(custom.read.iter().any(|p| p == "prompt_cache_hit_tokens"));
        assert!(
            custom
                .write
                .iter()
                .any(|p| p == "prompt_tokens_details.cache_creation_input_tokens")
        );
    }

    /// 目录里的路径只能是点分字段名；写成通配/表达式要在解析阶段拒绝。
    #[test]
    fn malformed_cache_usage_path_is_rejected() {
        let raw = br#"{
            "schema": 1,
            "providers": [{
                "id":"a","name":"A","protocol":"openai","baseUrl":"https://a.example",
                "cacheUsage":{"read":["usage.foo"],"write":["prompt_tokens_details[0]"]},
                "models":[]
            }]
        }"#;
        let err = parse(raw).unwrap_err();
        assert!(err.contains("cacheUsage"), "{err}");
    }
}
