//! 提炼模型的配置：这里存的是**用户显式选的**提炼器，没有默认值。
//!
//! ## 选项来自用户自己的接入点
//!
//! 和对话模型一样，从「已经配好的接入点 + 它的模型列表」里选，不另维护一份推荐
//! 名单。用户接入了什么，就在这里选什么；没接入的服务商不会凭空出现。
//!
//! ## 没配也照样提炼
//!
//! 提炼是联网的必要步骤，不是可选优化。这里没配时，`WebRuntime::extract_llm`
//! 会落到**当前对话主模型**：换了执行者，但不会跳过提炼、也不会把原文直接塞给
//! 对话模型。

use super::provider;
use crate::db::{self, EndpointRow};
use crate::domain::Protocol;
use crate::error::{fail, Result};
use rusqlite::Connection;
use serde::Serialize;

const KEY_ENDPOINT: &str = "web_extract_endpoint";
const KEY_MODEL: &str = "web_extract_model";

/// 解析好的提炼器。**明文 Key 只活在这里**，不落库、不进日志。
pub struct Extractor {
    pub protocol: Protocol,
    pub base_url: String,
    pub api_key: String,
    pub model: String,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Config {
    pub endpoint_id: String,
    pub model: String,
}

/// 设置里存着的那一对。缺一半就当作没配。
pub fn config(conn: &Connection) -> Option<Config> {
    let endpoint_id = db::get_meta(conn, KEY_ENDPOINT).ok().flatten()?;
    let model = db::get_meta(conn, KEY_MODEL).ok().flatten()?;
    if endpoint_id.trim().is_empty() || model.trim().is_empty() {
        return None;
    }
    Some(Config {
        endpoint_id,
        model,
    })
}

pub fn set(conn: &Connection, endpoint_id: Option<&str>, model: Option<&str>) -> Result<()> {
    match (endpoint_id, model) {
        (Some(id), Some(model)) if !id.trim().is_empty() && !model.trim().is_empty() => {
            // 接入点必须真的存在。存一个不存在的 id，之后每次查都是空，
            // 用户却会以为「我已经配好了」。
            if db::get_endpoint(conn, id.trim())?.is_none() {
                return fail("这个 AI 模型已经不存在了，刷新一下再选。");
            }
            db::set_meta(conn, KEY_ENDPOINT, id.trim())?;
            db::set_meta(conn, KEY_MODEL, model.trim())?;
        }
        // 清空（两个 key 都写成空串，读的时候按「没配」处理）。
        _ => {
            db::set_meta(conn, KEY_ENDPOINT, "")?;
            db::set_meta(conn, KEY_MODEL, "")?;
        }
    }
    Ok(())
}

/// 把配置解析成能直接发请求的东西。接入点被删了、Key 解不开、模型名空着，
/// 都返回 `None`——联网和提炼照常，只是改用当前对话主模型来提炼。
pub fn resolve(conn: &Connection) -> Option<Extractor> {
    let cfg = config(conn)?;
    let row = db::get_endpoint(conn, &cfg.endpoint_id).ok().flatten()?;
    let api_key = if row.api_key_enc.is_empty() {
        String::new()
    } else {
        match crate::dpapi::unprotect(&row.api_key_enc) {
            Ok(k) => k,
            Err(e) => {
                eprintln!("[kivai] 提炼模型的 Key 解不开：{e}");
                return None;
            }
        }
    };
    Some(from_row(row, cfg.model, api_key))
}

fn from_row(row: EndpointRow, model: String, api_key: String) -> Extractor {
    Extractor {
        protocol: row.protocol,
        base_url: row.base_url,
        api_key,
        model,
    }
}

// ─────────────────────────── 给界面看的 ───────────────────────────

#[derive(Serialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct WebState {
    /// 搜索槽当前选中的服务商 id（缺省是内置 Bing）。
    pub search_provider_id: String,
    /// 抓取槽当前选中的服务商 id（缺省是内置直连）。
    pub fetch_provider_id: String,
    /// 当前绑定有什么问题；`null` = 可用。界面据此显示「不可用」而不是静默回退。
    pub search_error: Option<String>,
    pub fetch_error: Option<String>,
    /// 全部服务商（含内置）。界面按槽位过滤 `capabilities`。
    pub providers: Vec<ProviderInfo>,
    /// 用户显式配置的提炼器；`null` = 没配（提炼改由当前对话主模型完成）。
    pub extractor: Option<ExtractorInfo>,
}

#[derive(Serialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct ProviderInfo {
    pub id: String,
    pub label: String,
    /// `"search"` / `"fetch"`。
    pub capabilities: Vec<String>,
    pub builtin: bool,
    pub needs_key: bool,
    /// Key 可以不填（自定义服务里有些自建接口不需要鉴权）。
    pub key_optional: bool,
    /// 自定义服务商的请求声明；带适配器的服务商为 `null`。
    pub custom: Option<provider::custom::Spec>,
    /// 没有默认地址、必须自己填（自建 SearXNG）。
    pub needs_base_url: bool,
    /// 库里有没有配置行（Key 坏了也算有）。界面据此决定是否显示「重置」。
    pub has_config: bool,
    pub configured: bool,
    pub base_url: String,
    /// 配置窗口里的一句说明。
    pub note: String,
    /// `"endpoint"` = 引用接入点；`"own"` = 自己存了一把；`null` = 没配。
    pub credential_source: Option<String>,
    /// 同厂商、可以用来借 Key 的接入点（没有就是 `null`）。
    pub credential_endpoint: Option<provider::EndpointRef>,
}

#[derive(Serialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct ExtractorInfo {
    pub endpoint_id: String,
    pub endpoint_label: String,
    pub model: String,
}

pub fn snapshot(conn: &Connection) -> Result<WebState> {
    let endpoints = db::list_endpoints(conn)?;
    let extractor = config(conn).and_then(|cfg| {
        let ep = endpoints.iter().find(|e| e.id == cfg.endpoint_id)?;
        Some(ExtractorInfo {
            endpoint_id: ep.id.clone(),
            endpoint_label: ep.label.clone(),
            model: cfg.model,
        })
    });

    let providers = provider::PROVIDERS
        .iter()
        .copied()
        .map(|def| ProviderInfo {
            id: def.id.to_string(),
            label: def.label.to_string(),
            capabilities: def
                .capabilities
                .iter()
                .map(|r| r.as_str().to_string())
                .collect(),
            builtin: def.builtin,
            needs_key: def.needs_key,
            key_optional: def.key_optional,
            custom: provider::custom_spec(conn, &def),
            needs_base_url: def.needs_base_url,
            has_config: provider::has_config(conn, &def),
            configured: provider::is_configured(conn, &def),
            base_url: provider::effective_base_url(conn, &def),
            note: def.note.to_string(),
            credential_source: provider::credential_source(conn, &def).map(str::to_string),
            credential_endpoint: provider::endpoint_for_credential(conn, &def),
        })
        .collect();

    Ok(WebState {
        search_provider_id: provider::selected_id(conn, provider::Role::Search),
        fetch_provider_id: provider::selected_id(conn, provider::Role::Fetch),
        search_error: provider::selected_error(conn, provider::Role::Search),
        fetch_error: provider::selected_error(conn, provider::Role::Fetch),
        providers,
        extractor,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::EndpointKind;
    use std::path::PathBuf;

    struct TempDb {
        db: PathBuf,
    }
    impl TempDb {
        fn new(tag: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "kivai-web-{tag}-{}",
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_nanos())
                    .unwrap_or_default()
            ));
            std::fs::create_dir_all(&dir).unwrap();
            Self { db: dir.join("kivai.db") }
        }
    }
    impl Drop for TempDb {
        fn drop(&mut self) {
            if let Some(dir) = self.db.parent() {
                let _ = std::fs::remove_dir_all(dir);
            }
        }
    }

    fn add_endpoint(conn: &Connection, id: &str, base: &str) {
        db::upsert_endpoint(
            conn,
            id,
            EndpointKind::Cloud,
            "测试",
            base,
            Protocol::OpenAi,
            None,
        )
        .unwrap();
    }

    #[test]
    fn no_config_means_no_default() {
        let t = TempDb::new("no-default");
        let conn = db::open(&t.db).unwrap();
        assert!(config(&conn).is_none());
        assert!(resolve(&conn).is_none());
    }

    #[test]
    fn setting_and_clearing_round_trips() {
        let t = TempDb::new("round-trip");
        let conn = db::open(&t.db).unwrap();
        add_endpoint(&conn, "ep1", "https://api.deepseek.com/v1");
        set(&conn, Some("ep1"), Some("deepseek-flash")).unwrap();
        assert_eq!(
            config(&conn),
            Some(Config {
                endpoint_id: "ep1".into(),
                model: "deepseek-flash".into()
            })
        );
        set(&conn, None, None).unwrap();
        assert!(config(&conn).is_none());
    }

    #[test]
    fn a_missing_endpoint_is_refused() {
        let t = TempDb::new("missing-ep");
        let conn = db::open(&t.db).unwrap();
        assert!(set(&conn, Some("nope"), Some("m")).is_err());
    }

    /// 界面拿到的是「当前生效的是哪个接入点的哪个模型」。接入点被删掉之后
    /// 必须变回 `null`，而不是继续显示一个已经调不通的名字。
    #[test]
    fn snapshot_reports_the_selected_model_until_its_endpoint_is_gone() {
        let t = TempDb::new("snapshot");
        let conn = db::open(&t.db).unwrap();
        add_endpoint(&conn, "ep1", "https://api.deepseek.com/v1");
        set(&conn, Some("ep1"), Some("deepseek-flash")).unwrap();

        let snap = snapshot(&conn).unwrap();
        let ext = snap.extractor.unwrap();
        assert_eq!(ext.endpoint_id, "ep1");
        assert_eq!(ext.endpoint_label, "测试");
        assert_eq!(ext.model, "deepseek-flash");

        db::delete_endpoint(&conn, "ep1").unwrap();
        assert!(snapshot(&conn).unwrap().extractor.is_none());
    }
}
