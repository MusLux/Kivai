//! 模型服务商配置：数据目录下的 `models.yml`。
//!
//! **这份文件是服务商和模型目录的唯一事实来源。** 数据库里的 `endpoints` 只是
//! 它的运行期镜像（外加 DPAPI 加密后的 Key）；用户手改文件后，下一次读取
//! （启动、打开「模型」设置、保存）会按文件重算镜像。
//!
//! 文件长得像这样：
//!
//! ```yaml
//! providers:
//!   deepseek:
//!     name: DeepSeek
//!     baseUrl: https://api.deepseek.com
//!     kind: third_party
//!     protocol: openai
//!     models:
//!       - id: deepseek-flash
//!         name: DeepSeek-V4.1-Flash
//!         contextWindow: 1000000
//!         maxTokens: 384000
//! ```
//!
//! 视频模型可以多写一行 `videoApi: agnes`，指定轮询接口的适配器；不写就按
//! 模型名 / 接入点域名推断。它是高级项，设置页的模型表不显示，保存服务商时
//! 由 [`normalize_models`] 按 id 从原文件带回来，不会因为点一次「保存」丢掉。
//!
//! 每家都写 `kind`（`third_party` / `custom`）和 `protocol`：目录只负责
//! 新增时有哪些候选，已有配置的身份不再靠「id 在不在目录里」推断。这样目录
//! 以后下架一家，已经配置过它的用户照常能用。Key **永远不写进这个文件**。

use crate::db;
use crate::domain::{Endpoint, EndpointKind, Protocol, ProviderCatalogEntry, ProviderModel};
use crate::error::{KivaiError, Result};
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};

/// 配置文件放在 `kivai.db` 旁边。
pub const FILE_NAME: &str = "models.yml";

/// `meta` 里的初始化标记。没有它 = 还没从老库迁过（或全新安装第一次启动）。
const META_INITIALIZED: &str = "models_config_initialized";

/// 单个服务商最多挂多少个模型。不是产品限制，是防止一份写坏的配置把界面撑爆。
const MAX_MODELS: usize = 500;
pub(crate) const MAX_MAX_TOKENS: u32 = 1_000_000;

/// 前端新增/修改服务商时提交的那一份。
#[derive(Deserialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct ProviderDraft {
    /// 编辑已有服务商时带原 id；新增时为空。
    pub id: Option<String>,
    /// 新增第三方服务商时选的内置 id（例如 `deepseek`）。
    #[serde(default)]
    pub catalog_id: Option<String>,
    /// 当前是编辑已有服务商（`true`）还是新建（`false`）。
    ///
    /// 后端靠它拒绝「新建时撞上已有 id」：`models.yml` 按 id 索引，直接写会把
    /// 原服务商连模型目录一起冲掉（旧包让已添加的 DeepSeek 又出现在新增候选里，
    /// 就出过这个事故）。
    #[serde(default)]
    pub editing: bool,
    /// 表单类型：第三方还是自定义。老前端不带这个字段时，按「有没有选内置 id」
    /// 推断。带上它能避免自定义服务商恰好用了和内置目录相同的 id 时被认错。
    #[serde(default)]
    pub kind: Option<EndpointKind>,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub base_url: String,
    #[serde(default = "default_protocol")]
    pub protocol: Protocol,
    /// 三态：`None` = 不改 Key，`Some("")` = 清空，`Some(k)` = 设为 k。
    #[serde(default)]
    pub api_key: Option<String>,
    #[serde(default)]
    pub models: Vec<ProviderModel>,
}

fn default_protocol() -> Protocol {
    Protocol::OpenAi
}

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct ModelsFile {
    pub providers: BTreeMap<String, ProviderConfig>,
}

/// 文件里一个服务商的形状。字段都是可选的，手写时只需要写自己关心的那几项。
#[derive(Serialize, Deserialize, Clone, Debug, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct ProviderConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub base_url: Option<String>,
    /// `third_party` / `custom`。老文件没有这一项，读入时补一次并写回；
    /// 有了它，目录下架一家之后已经配置过的用户不会被改成自定义。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kind: Option<EndpointKind>,
    /// 第三方也会写，作为目录下架后的兜底；目录里还在时，同步仍以目录的
    /// 官方协议为准。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub protocol: Option<Protocol>,
    pub models: Vec<ProviderModel>,
}

/// 一个已经解析过、可以落库的服务商。
struct ResolvedProvider {
    id: String,
    kind: EndpointKind,
    name: String,
    base_url: String,
    protocol: Protocol,
    models: Vec<ProviderModel>,
}

pub fn config_path(db_path: &Path) -> PathBuf {
    db_path
        .parent()
        .map(|dir| dir.join(FILE_NAME))
        .unwrap_or_else(|| PathBuf::from(FILE_NAME))
}

/// 启动时调用：保证文件存在，并把文件同步进数据库。
///
/// - 文件在：按文件同步；
/// - 文件不在、也从来没初始化过：把现有聊天接入点迁成自定义服务商，写出文件；
/// - 文件不在但初始化过：报错，不清库。用户可能只是手滑删了文件——
///   静默把所有服务商藏起来比报错更糟。
pub fn ensure_loaded(conn: &Connection, db_path: &Path) -> Result<()> {
    let path = config_path(db_path);
    if path.exists() {
        let mut file = read_file(&path)?;
        // 老文件只记了名字、地址和模型（第三方连协议都没写）。补一次身份，
        // 之后目录里下架这家也不会把它错认成自定义服务商。
        if backfill_identity(&mut file)? {
            write_file(&path, &file)?;
        }
        sync(conn, &file)?;
        db::set_meta(conn, META_INITIALIZED, "1")?;
        return Ok(());
    }

    if db::get_meta(conn, META_INITIALIZED)?.is_some() {
        return Err(KivaiError::Msg(format!(
            "模型配置文件不见了：{}。可以从回收站恢复，或者重新加一次服务商——\
             已存的 Key 还在库里，不会因为文件缺失被删。",
            path.display()
        )));
    }

    // 第一次启动：把老接入点原样迁成自定义服务商。**沿用原 id**，
    // 会话、子 Agent、联网凭据里那些 `endpoint_id` 引用才不会断。
    let file = migrate_from_db(conn)?;
    write_file(&path, &file)?;
    sync(conn, &file)?;
    db::set_meta(conn, META_INITIALIZED, "1")?;
    Ok(())
}

/// 重新读文件并同步，返回同步后的接入点列表。打开「模型」设置时调用。
pub fn reload(conn: &Connection, db_path: &Path) -> Result<Vec<Endpoint>> {
    ensure_loaded(conn, db_path)?;
    db::list_endpoints(conn)
}

/// 保存一个服务商：先写文件，再同步进库。Key 由调用方加密后传进来。
///
/// 编辑时如果地址变了、`key_enc` 又是 `None`（用户没重填 Key），这里会把
/// 旧 Key 清空：旧 Key 只属于旧地址，不能跟着新地址继续用。保存本身不失败。
pub fn save_provider(
    conn: &Connection,
    db_path: &Path,
    draft: &ProviderDraft,
    mut key_enc: Option<Vec<u8>>,
) -> Result<Endpoint> {
    let path = config_path(db_path);
    let mut file = read_existing(&path)?;
    let catalog = crate::provider_catalog::map()?;
    // 编辑已有的第三方服务商时，即使目录里已经下架，也要能按原身份保存。
    let existing = match draft.id.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        Some(id) => db::get_endpoint(conn, id)?,
        None => None,
    };

    // `videoApi` 只在 models.yml 里写，前端不认识；保存时按模型 id 从文件里
    // 带回来。用文件而不是库：手改 YAML 后没重启就保存，文件比库新。
    let previous_models = draft
        .id
        .as_deref()
        .and_then(|id| file.providers.get(id.trim()))
        .map(|cfg| cfg.models.as_slice())
        .unwrap_or(&[]);
    let resolved = resolve_draft(draft, &catalog, existing.as_ref(), previous_models)?;
    // 新建撞上已有 id 一律拒绝：文件是按 id 索引的，直接 insert 会覆盖原条目
    // （包括它的模型目录）。编辑态必须由前端明确带 `editing = true` 才放行。
    if !draft.editing && file.providers.contains_key(&resolved.id) {
        return Err(KivaiError::Msg(format!(
            "服务商「{}」已经添加过了，请到已配置列表里编辑它。",
            resolved.name
        )));
    }
    // 编辑只能覆盖已有的那一条。前端传了 id 就必须原样命中；没传（老前端）
    // 也要求解析出来的 id 已经在文件里。不能因为改名字/改地址/换 Key 就
    // 悄悄生成一个新 id，多出一条服务商。
    if draft.editing {
        if let Some(id) = draft
            .id
            .as_deref()
            .map(str::trim)
            .filter(|id| !id.is_empty())
            && resolved.id != id
        {
            return Err(KivaiError::Msg("编辑时不能改变服务商 ID。".into()));
        }
        if !file.providers.contains_key(&resolved.id) {
            return Err(KivaiError::Msg(format!(
                "要编辑的服务商「{}」不存在，已取消保存。",
                resolved.name
            )));
        }
    }
    // 地址改了、Key 又留空：旧 Key 是为旧地址保存的，不能继续挂在新地址上。
    // 保存照常成功，只把旧 Key 清掉（传空 blob 给 upsert_endpoint），避免
    // 之后聊天或「获取可用模型」把旧 Key 发到用户改过的新地址。
    // 地址没变时留空仍然保留旧 Key；填了新 Key 则直接覆盖。
    if let Some(row) = existing.as_ref()
        && !row.api_key_enc.is_empty()
        && key_enc.is_none()
        && crate::provider::normalize_base(&row.base_url) != resolved.base_url
    {
        key_enc = Some(Vec::new());
    }
    let cfg = ProviderConfig {
        name: Some(resolved.name.clone()),
        base_url: Some(resolved.base_url.clone()),
        kind: Some(resolved.kind),
        // 第三方也写协议，作为目录下架后的兜底；目录里还在时同步仍以目录为准。
        protocol: Some(resolved.protocol),
        models: resolved.models.clone(),
    };
    file.providers.insert(resolved.id.clone(), cfg);
    write_file(&path, &file)?;

    // 只同步这一个服务商就够，但整份同步能顺带恢复「文件里有、库里被手删过」
    // 的其它行，和文件保持完全一致。
    sync(conn, &file)?;
    db::upsert_endpoint(
        conn,
        &resolved.id,
        resolved.kind,
        &resolved.name,
        &resolved.base_url,
        resolved.protocol,
        key_enc.as_deref(),
    )?;
    // `upsert_endpoint` 不碰模型目录和 in_config，单独写。
    db::set_endpoint_models(conn, &resolved.id, &resolved.models)?;
    db::set_endpoint_in_config(conn, &resolved.id, true)?;

    db::get_endpoint(conn, &resolved.id)?
        .map(|row| row.to_public())
        .ok_or_else(|| KivaiError::Msg("保存后读不回这个模型服务商".into()))
}

/// 用户在界面上删除服务商：文件里去掉，库里连 Key 一起删。
///
/// 和「手删 YAML」区分开：手删只同步成 `in_config = 0`，Key 留着；
/// 界面删除是明确的意图，Key 不该继续躺在库里。
pub fn delete_provider(conn: &Connection, db_path: &Path, id: &str) -> Result<()> {
    let path = config_path(db_path);
    let mut file = read_existing(&path)?;
    file.providers.remove(id);
    write_file(&path, &file)?;
    db::delete_endpoint(conn, id)?;
    Ok(())
}

fn resolve_draft(
    draft: &ProviderDraft,
    catalog: &HashMap<String, ProviderCatalogEntry>,
    existing: Option<&db::EndpointRow>,
    previous_models: &[ProviderModel],
) -> Result<ResolvedProvider> {
    // 新前端会明确带 kind；老前端不带时按「有没有选内置 id」推断。
    let wants_third_party = match draft.kind {
        Some(kind) => kind == EndpointKind::ThirdParty,
        None => {
            draft
                .catalog_id
                .as_deref()
                .map(str::trim)
                .is_some_and(|s| !s.is_empty())
                || draft
                    .id
                    .as_deref()
                    .is_some_and(|id| catalog.contains_key(id))
        }
    };

    let (id, kind, protocol, default_name, default_base) = if wants_third_party {
        // 新增第三方：按用户选的内置 id。编辑第三方：draft.id 本身就在目录里。
        let cid = draft
            .catalog_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or_else(|| {
                draft
                    .id
                    .as_deref()
                    .filter(|id| catalog.contains_key(*id))
                    .map(str::to_string)
            })
            .ok_or_else(|| KivaiError::Msg("请选择一个内置服务商。".into()))?;

        match catalog.get(&cid) {
            Some(entry) => (
                entry.id.clone(),
                EndpointKind::ThirdParty,
                entry.protocol,
                entry.name.clone(),
                entry.base_url.clone(),
            ),
            // 目录里下架了，但用户已经配置过：继续按第三方编辑。身份和协议
            // 以用户自己的记录为准，不再回目录里找。
            None if draft.editing
                && draft.id.as_deref() == Some(cid.as_str())
                && existing.is_some_and(|row| row.kind == EndpointKind::ThirdParty) =>
            {
                let row = existing.expect("上面已经检查过");
                (
                    cid,
                    EndpointKind::ThirdParty,
                    draft.protocol,
                    row.label.clone(),
                    row.base_url.clone(),
                )
            }
            None => {
                return Err(KivaiError::Msg(format!(
                    "不认识这个第三方模型服务商：{cid}。"
                )));
            }
        }
    } else {
        let id = draft
            .id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| {
                let raw = db::new_id().replace('-', "");
                format!("custom-{}", &raw[..8])
            });
        (
            id,
            EndpointKind::Custom,
            draft.protocol,
            String::new(),
            String::new(),
        )
    };

    if !valid_id(&id) {
        return Err(KivaiError::Msg(
            "服务商 ID 不能为空，也不能包含空白或控制字符。".into(),
        ));
    }

    let name = {
        let given = draft.name.trim();
        if !given.is_empty() {
            given.to_string()
        } else if !default_name.is_empty() {
            default_name
        } else {
            let base = if draft.base_url.trim().is_empty() {
                default_base.as_str()
            } else {
                draft.base_url.trim()
            };
            crate::provider::suggest_label(base)
        }
    };

    let raw_base = if draft.base_url.trim().is_empty() {
        default_base
    } else {
        draft.base_url.trim().to_string()
    };
    let base_url = crate::provider::normalize_base(&raw_base);
    if base_url.is_empty() {
        return Err(KivaiError::Msg("模型服务地址不能为空。".into()));
    }

    // 前端编辑服务商时不带 `videoApi`（它是高级项，只在 models.yml 里写）。
    // 不按 id 把原来的声明带回来，保存一次就会把它抹掉。
    let mut models = normalize_models(&draft.models, &id)?;
    preserve_video_api(&mut models, previous_models);

    Ok(ResolvedProvider {
        id,
        kind,
        name,
        base_url,
        protocol,
        models,
    })
}

/// 把文件里的每一条都先校验、解析完，再一次性写库。
/// 校验失败时数据库保持原样，不会出现「同步了一半」。
fn sync(conn: &Connection, file: &ModelsFile) -> Result<()> {
    let catalog = crate::provider_catalog::map()?;
    let mut resolved = Vec::with_capacity(file.providers.len());
    let mut seen = HashSet::new();
    for (id, cfg) in &file.providers {
        let id = id.trim();
        if !valid_id(id) {
            return Err(KivaiError::Msg(format!(
                "models.yml 里的服务商 ID「{id}」不合法：不能为空，也不能包含空白或控制字符。"
            )));
        }
        if !seen.insert(id.to_string()) {
            return Err(KivaiError::Msg(format!(
                "models.yml 里的服务商 ID 重复：{id}。"
            )));
        }

        let entry = catalog.get(id);
        // 文件里写了身份就以文件为准；老文件没写才按目录推断（启动时已经补写过，
        // 正常走不到推断这一支）。
        let kind = cfg.kind.unwrap_or_else(|| {
            if entry.is_some() {
                EndpointKind::ThirdParty
            } else {
                EndpointKind::Custom
            }
        });
        // 目录里还在时协议以目录为准：Kivai 调整官方协议，老配置跟着走。
        // 目录下架后才用文件里存的协议。
        let protocol = if kind == EndpointKind::ThirdParty {
            entry
                .map(|e| e.protocol)
                .unwrap_or_else(|| cfg.protocol.unwrap_or(Protocol::OpenAi))
        } else {
            cfg.protocol.unwrap_or(Protocol::OpenAi)
        };
        let name = cfg
            .name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or_else(|| entry.map(|e| e.name.clone()))
            .unwrap_or_else(|| id.to_string());
        let raw_base = cfg
            .base_url
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or_else(|| entry.map(|e| e.base_url.clone()))
            .unwrap_or_default();
        let base_url = crate::provider::normalize_base(&raw_base);
        if base_url.is_empty() {
            return Err(KivaiError::Msg(format!(
                "models.yml 里服务商「{id}」没有可用的 model 地址（baseUrl）。"
            )));
        }
        let models = normalize_models(&cfg.models, id)?;
        resolved.push(ResolvedProvider {
            id: id.to_string(),
            kind,
            name,
            base_url,
            protocol,
            models,
        });
    }

    let tx = conn.unchecked_transaction()?;
    // 先把所有行标成「不在配置里」，再把文件里的逐条标回来。
    // 这样手删 YAML 里的服务商只会隐藏，不会删掉它的 Key。
    tx.execute("UPDATE endpoints SET in_config = 0", [])?;
    for p in resolved {
        db::upsert_endpoint(
            &tx,
            &p.id,
            p.kind,
            &p.name,
            &p.base_url,
            p.protocol,
            // `None` = 不碰已有的 Key。
            None,
        )?;
        db::set_endpoint_models(&tx, &p.id, &p.models)?;
        db::set_endpoint_in_config(&tx, &p.id, true)?;
    }
    tx.commit()?;
    Ok(())
}

/// 第一次启动时把老接入点迁成自定义服务商。模型目录先留空（用户后续自己加）。
fn migrate_from_db(conn: &Connection) -> Result<ModelsFile> {
    let mut stmt = conn.prepare(
        "SELECT id, label, base_url, protocol FROM endpoints ORDER BY created_at",
    )?;
    let rows = stmt.query_map([], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
            Protocol::from_str(&r.get::<_, String>(3)?),
        ))
    })?;

    let mut providers = BTreeMap::new();
    for row in rows {
        let (id, label, base_url, protocol) = row?;
        if !valid_id(&id) {
            // 老库里的 id 都是 UUID，正常不会走到这里；真遇到了就跳过，
            // 不让一条坏行把整次迁移挡死。
            continue;
        }
        providers.insert(
            id,
            ProviderConfig {
                name: Some(label),
                base_url: Some(crate::provider::normalize_base(&base_url)),
                kind: Some(EndpointKind::Custom),
                protocol: Some(protocol),
                models: Vec::new(),
            },
        );
    }
    Ok(ModelsFile { providers })
}

/// 老文件里没有 `kind`（第三方可能也没有 `protocol`）：按随包目录补一次，
/// 并写回文件。补过之后，目录以后下架这家也不会把用户配置认成自定义。
fn backfill_identity(file: &mut ModelsFile) -> Result<bool> {
    let catalog = crate::provider_catalog::map()?;
    let mut changed = false;
    for (id, cfg) in &mut file.providers {
        if cfg.kind.is_none() {
            cfg.kind = Some(if catalog.contains_key(id) {
                EndpointKind::ThirdParty
            } else {
                EndpointKind::Custom
            });
            changed = true;
        }
        if cfg.kind == Some(EndpointKind::ThirdParty) && cfg.protocol.is_none() {
            if let Some(entry) = catalog.get(id) {
                cfg.protocol = Some(entry.protocol);
                changed = true;
            }
        }
    }
    Ok(changed)
}

fn valid_id(id: &str) -> bool {
    !id.is_empty() && id.chars().count() <= 100 && !id.chars().any(|c| c.is_control() || c.is_whitespace())
}

/// 校验并规范化模型目录：去首尾空白、显示名空则用 ID、ID 不许重复、数值有上限。
fn normalize_models(raw: &[ProviderModel], provider_id: &str) -> Result<Vec<ProviderModel>> {
    if raw.len() > MAX_MODELS {
        return Err(KivaiError::Msg(format!(
            "服务商「{provider_id}」的模型太多了（最多 {MAX_MODELS} 个）。"
        )));
    }
    let mut seen = HashSet::new();
    let mut out = Vec::with_capacity(raw.len());
    for m in raw {
        let id = m.id.trim();
        if id.is_empty() {
            return Err(KivaiError::Msg(format!(
                "服务商「{provider_id}」的模型 ID 不能为空。"
            )));
        }
        if id.chars().count() > 200 {
            return Err(KivaiError::Msg(format!(
                "服务商「{provider_id}」的模型 ID 太长了：{id}。"
            )));
        }
        if !seen.insert(id.to_string()) {
            return Err(KivaiError::Msg(format!(
                "服务商「{provider_id}」的模型 ID 重复：{id}。"
            )));
        }
        if m.context_window > crate::context_budget::MAX_CONTEXT_LENGTH {
            return Err(KivaiError::Msg(format!(
                "模型「{id}」的上下文窗口太大了（最多 {}）。",
                crate::context_budget::MAX_CONTEXT_LENGTH
            )));
        }
        if m.max_tokens > MAX_MAX_TOKENS {
            return Err(KivaiError::Msg(format!(
                "模型「{id}」的最大输出 token 太多了（最多 {MAX_MAX_TOKENS}）。"
            )));
        }
        let name = m.name.trim();
        out.push(ProviderModel {
            id: id.to_string(),
            name: if name.is_empty() {
                id.to_string()
            } else {
                name.to_string()
            },
            context_window: m.context_window,
            max_tokens: m.max_tokens,
            video_api: clean_video_api(m.video_api.as_deref()),
        });
    }
    Ok(out)
}

/// 视频接口声明：去掉空白、转小写；空串等于没写。
///
/// 不校验取值：以后加新适配器时，老版本读到一个不认识的词只该回退到推断，
/// 不该让整份 `models.yml` 同步失败。真正的识别在 `media::video_api` 里做。
fn clean_video_api(raw: Option<&str>) -> Option<String> {
    raw.map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_ascii_lowercase)
}

/// 把原来的 `videoApi` 按模型 id 带回来。
///
/// 声明来自 `models.yml`，但界面保存服务商时走的是 `ProviderDraft`，前端不知道
/// 这个字段。只补「草稿里没有声明」的模型；草稿/新版前端自己带了的以它为准。
fn preserve_video_api(models: &mut [ProviderModel], old: &[ProviderModel]) {
    for model in models {
        if model.video_api.is_some() {
            continue;
        }
        if let Some(old) = old.iter().find(|old| old.id == model.id) {
            model.video_api = old.video_api.clone();
        }
    }
}

fn read_existing(path: &Path) -> Result<ModelsFile> {
    if !path.exists() {
        return Err(KivaiError::Msg(format!(
            "模型配置文件不见了：{}。先从回收站恢复，或者重启一次让程序重新生成。",
            path.display()
        )));
    }
    read_file(path)
}

fn read_file(path: &Path) -> Result<ModelsFile> {
    let raw = std::fs::read_to_string(path).map_err(|e| {
        KivaiError::Msg(format!("读不了模型配置文件 {}：{e}", path.display()))
    })?;
    if raw.trim().is_empty() {
        return Ok(ModelsFile::default());
    }
    serde_yaml::from_str(&raw).map_err(|e| {
        KivaiError::Msg(format!(
            "模型配置文件 {} 写得不对：{e}",
            path.display()
        ))
    })
}

/// 原子写：先写 `.tmp` 再换名，避免写到一半断电留下半个文件。
fn write_file(path: &Path, file: &ModelsFile) -> Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let body = serde_yaml::to_string(file).map_err(|e| {
        KivaiError::Msg(format!("生成模型配置文件失败：{e}"))
    })?;
    let text = format!(
        "# Kivai 模型服务商配置。以本文件为准；在设置里保存时会重写这里。\n\
         # API Key 不写在这里，仍然加密存在数据库里。\n{body}"
    );
    let tmp = path.with_extension("yml.tmp");
    std::fs::write(&tmp, text)?;
    std::fs::rename(&tmp, path).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        KivaiError::Msg(format!("写模型配置文件失败 {}：{e}", path.display()))
    })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 每个用例一个独立临时目录：`models.yml` 就放在库旁边，共用一个目录会串。
    fn temp_db(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "kivai-model-config-{tag}-{}",
            db::new_id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir.join("kivai.db")
    }

    fn cleanup(path: &Path) {
        if let Some(dir) = path.parent() {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    fn draft(editing: bool) -> ProviderDraft {
        ProviderDraft {
            id: None,
            catalog_id: Some("deepseek".into()),
            editing,
            kind: Some(EndpointKind::ThirdParty),
            name: "DeepSeek".into(),
            base_url: String::new(),
            protocol: Protocol::OpenAi,
            api_key: None,
            models: vec![ProviderModel {
                id: "deepseek-flash".into(),
                name: "DeepSeek-V4.1-Flash".into(),
                context_window: 1_000_000,
                max_tokens: 384_000,
                video_api: None,
            }],
        }
    }

    fn custom_draft(id: &str, base_url: &str, editing: bool) -> ProviderDraft {
        ProviderDraft {
            id: Some(id.into()),
            catalog_id: None,
            editing,
            kind: Some(EndpointKind::Custom),
            name: "测试 API".into(),
            base_url: base_url.into(),
            protocol: Protocol::OpenAi,
            api_key: None,
            models: Vec::new(),
        }
    }

    /// 改地址但没重填 Key：旧 Key 必须清掉，不能跟着新地址继续用。
    #[test]
    fn changing_address_with_blank_key_clears_old_key() {
        let path = temp_db("clear-key");
        let conn = db::open(&path).unwrap();
        ensure_loaded(&conn, &path).unwrap();

        save_provider(
            &conn,
            &path,
            &custom_draft("custom-clear", "https://a.example/v1", false),
            Some(b"old-key".to_vec()),
        )
        .unwrap();

        let d = custom_draft("custom-clear", "https://b.example/v1", true);
        let saved = save_provider(&conn, &path, &d, None).unwrap();
        assert!(!saved.has_api_key);
        assert_eq!(saved.base_url, "https://b.example/v1");
        let row = db::get_endpoint(&conn, "custom-clear").unwrap().unwrap();
        assert!(row.api_key_enc.is_empty(), "改地址后旧 Key 必须清空");

        // 再保存一次（还是新地址、还是留空）不应把 Key 找回来。
        save_provider(&conn, &path, &d, None).unwrap();
        let row = db::get_endpoint(&conn, "custom-clear").unwrap().unwrap();
        assert!(row.api_key_enc.is_empty());

        cleanup(&path);
    }

    /// 改地址同时填新 Key：新 Key 覆盖旧的，地址一起更新。
    #[test]
    fn changing_address_with_new_key_replaces_old_key() {
        let path = temp_db("replace-key");
        let conn = db::open(&path).unwrap();
        ensure_loaded(&conn, &path).unwrap();

        save_provider(
            &conn,
            &path,
            &custom_draft("custom-replace", "https://a.example/v1", false),
            Some(b"old-key".to_vec()),
        )
        .unwrap();

        save_provider(
            &conn,
            &path,
            &custom_draft("custom-replace", "https://b.example/v1", true),
            Some(b"new-key".to_vec()),
        )
        .unwrap();

        let row = db::get_endpoint(&conn, "custom-replace").unwrap().unwrap();
        assert_eq!(row.base_url, "https://b.example/v1");
        assert_eq!(row.api_key_enc, b"new-key".to_vec());

        cleanup(&path);
    }

    /// `videoApi` 只在 models.yml 里写。设置页保存服务商时前端不带这个字段，
    /// 不能因为保存一次就把声明弄丢。
    #[test]
    fn video_api_survives_saves_that_do_not_know_about_it() {
        let path = temp_db("video-api");
        let conn = db::open(&path).unwrap();
        ensure_loaded(&conn, &path).unwrap();

        let model = |video_api: Option<&str>| ProviderModel {
            id: "agnes-video-v2.0".into(),
            name: "Agnes 视频".into(),
            context_window: 0,
            max_tokens: 0,
            video_api: video_api.map(str::to_string),
        };

        let mut first = custom_draft("custom-video", "https://api.example/v1", false);
        first.models = vec![model(Some("agnes"))];
        save_provider(&conn, &path, &first, None).unwrap();

        // 模拟设置页保存：草稿回传的模型没有 videoApi。
        let mut edit = custom_draft("custom-video", "https://api.example/v1", true);
        edit.models = vec![model(None)];
        save_provider(&conn, &path, &edit, None).unwrap();

        // 走一次从文件同步，确认声明确实写回了 models.yml。
        ensure_loaded(&conn, &path).unwrap();
        let row = db::get_endpoint(&conn, "custom-video").unwrap().unwrap();
        assert_eq!(row.models[0].video_api.as_deref(), Some("agnes"));

        cleanup(&path);
    }

    /// 地址没变，留空照旧保留；地址只是多了尾部斜杠/空白也不算变。
    #[test]
    fn unchanged_address_keeps_old_key() {
        let path = temp_db("keep-key");
        let conn = db::open(&path).unwrap();
        ensure_loaded(&conn, &path).unwrap();

        save_provider(
            &conn,
            &path,
            &custom_draft("custom-keep", "https://a.example/v1", false),
            Some(b"old-key".to_vec()),
        )
        .unwrap();

        save_provider(
            &conn,
            &path,
            &custom_draft("custom-keep", "  https://a.example/v1/  ", true),
            None,
        )
        .unwrap();

        let row = db::get_endpoint(&conn, "custom-keep").unwrap().unwrap();
        assert_eq!(row.api_key_enc, b"old-key".to_vec());

        cleanup(&path);
    }

    /// 新建时撞上已有的第三方服务商：必须拒绝，且配置文件一个字节都不能变。
    /// 旧包就是因为这个路径把用户已配的 DeepSeek 覆盖掉了。
    #[test]
    fn creating_an_existing_provider_is_rejected() {
        let path = temp_db("dup");
        let conn = db::open(&path).unwrap();
        ensure_loaded(&conn, &path).unwrap();

        save_provider(&conn, &path, &draft(false), None).unwrap();
        let before = std::fs::read_to_string(config_path(&path)).unwrap();

        let err = save_provider(&conn, &path, &draft(false), None).unwrap_err();
        assert!(err.to_string().contains("已经添加过了"), "{err}");
        let after = std::fs::read_to_string(config_path(&path)).unwrap();
        assert_eq!(before, after);

        // 编辑态允许保存同一个 id。
        save_provider(&conn, &path, &draft(true), None).unwrap();

        cleanup(&path);
    }

    /// 编辑态找不到原条目时必须拒绝，不能退化成新建多出一条服务商。
    #[test]
    fn editing_a_missing_provider_is_rejected() {
        let path = temp_db("edit-missing");
        let conn = db::open(&path).unwrap();
        ensure_loaded(&conn, &path).unwrap();

        let mut d = draft(true);
        d.id = None;
        d.catalog_id = None;
        d.kind = Some(EndpointKind::Custom);
        d.name = "我的 API".into();
        d.base_url = "https://example.com/v1".into();
        let err = save_provider(&conn, &path, &d, None).unwrap_err();
        assert!(err.to_string().contains("不存在"), "{err}");

        let file = read_file(&config_path(&path)).unwrap();
        assert!(
            file.providers.is_empty(),
            "编辑失败不能留下任何新服务商：{:?}",
            file.providers.keys().collect::<Vec<_>>()
        );

        cleanup(&path);
    }

    /// 第三方保存时把身份和协议写进文件：以后目录下架它，配置还认得自己。
    #[test]
    fn saving_third_party_writes_kind_and_protocol() {
        let path = temp_db("kind");
        let conn = db::open(&path).unwrap();
        ensure_loaded(&conn, &path).unwrap();
        save_provider(&conn, &path, &draft(false), None).unwrap();

        let file = read_file(&config_path(&path)).unwrap();
        let cfg = file.providers.get("deepseek").unwrap();
        assert_eq!(cfg.kind, Some(EndpointKind::ThirdParty));
        assert_eq!(cfg.protocol, Some(Protocol::OpenAi));

        cleanup(&path);
    }

    /// 老文件没有 kind：按目录补成第三方/自定义，并写回文件。
    #[test]
    fn legacy_file_is_backfilled_with_identity() {
        let path = temp_db("backfill");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            config_path(&path),
            "providers:\n  deepseek:\n    name: DeepSeek\n    baseUrl: https://api.deepseek.com\n    models: []\n  my-api:\n    name: My API\n    baseUrl: https://api.example.com/v1\n    protocol: anthropic\n    models: []\n",
        )
        .unwrap();

        let conn = db::open(&path).unwrap();
        ensure_loaded(&conn, &path).unwrap();

        let file = read_file(&config_path(&path)).unwrap();
        assert_eq!(
            file.providers["deepseek"].kind,
            Some(EndpointKind::ThirdParty)
        );
        assert_eq!(
            file.providers["deepseek"].protocol,
            Some(Protocol::OpenAi)
        );
        assert_eq!(file.providers["my-api"].kind, Some(EndpointKind::Custom));

        cleanup(&path);
    }

    /// 目录里已经没有这家，但文件里写着 third_party：同步后仍然是第三方，
    /// 协议用文件里存的，不退回 OpenAI。
    #[test]
    fn retired_third_party_keeps_identity() {
        let path = temp_db("retired");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            config_path(&path),
            "providers:\n  gone:\n    name: Gone\n    baseUrl: https://gone.example/v1\n    kind: third_party\n    protocol: anthropic\n    models: []\n",
        )
        .unwrap();

        let conn = db::open(&path).unwrap();
        ensure_loaded(&conn, &path).unwrap();

        let row = db::get_endpoint(&conn, "gone").unwrap().unwrap();
        assert_eq!(row.kind, EndpointKind::ThirdParty);
        assert_eq!(row.protocol, Protocol::Anthropic);

        cleanup(&path);
    }
}
