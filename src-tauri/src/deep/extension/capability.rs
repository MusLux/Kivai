//! 扩展能力授权：这个包允许碰宿主哪些东西。
//!
//! 第 2 层权限。清单只能**请求**能力（`capabilities` 数组 + 动作推断），
//! 真正能不能用由这里的授权行决定：
//!
//! 1. 请求集 = 清单声明 ∪ 动作推断（`file_read` → `fs.read`，`run` →
//!    `process.run`，`native` → 被转发工具的能力……）；
//! 2. 用户逐项授权，授权行绑定 `manifest_hash`——清单改一个字就作废；
//! 3. 运行期每个入口（模型动作、UI 桥、打开工具、插件开关）都查同一份授权。
//!
//! 它**不**改变任何既有边界：原生工具的工作目录、程序白名单、确认规则，
//! 以及 `kivai_*` 工具原来的权限，仍然在各自的工具里判。这一层只回答
//! 「这个扩展配不配碰这项能力」。
//!
//! 不写 `built_in` 分支：内置包同样要用户授权、同样按哈希作废。内置只影响
//! 管理器能不能移除/移模块（见记忆 `kivai-builtin-parity`）。

use super::discovery::ExtensionPackage;
use super::manifest::{Capability, Exec};
use crate::db;
use crate::error::Result;
use crate::state::AppState;
use rusqlite::{Connection, OptionalExtension, params};
use serde::Serialize;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use tauri::{AppHandle, Emitter, State};

/// 审计表保留条数，和策略审计同一档。
pub const MAX_AUDIT_ROWS: i64 = 2000;

/// 授权变化时发给界面的事件。管理器/授权框据此重读列表。
pub const CAPABILITY_CHANGED_EVENT: &str = "extension-capability-changed";

/// 一条授权记录。
struct Grant {
    manifest_hash: String,
    capabilities: Vec<Capability>,
    validity: String,
}

fn grant_of(conn: &Connection, extension_id: &str) -> Result<Option<Grant>> {
    let row: Option<(String, String, String)> = conn
        .query_row(
            "SELECT manifest_hash, capabilities, validity
               FROM extension_capability_grants WHERE extension_id = ?1",
            params![extension_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    let Some((manifest_hash, json, validity)) = row else {
        return Ok(None);
    };
    // 认不出来的能力当成没授权（比如以后删掉了某项）。
    let capabilities = serde_json::from_str::<Vec<String>>(&json)
        .unwrap_or_default()
        .iter()
        .filter_map(|s| Capability::parse(s))
        .collect();
    Ok(Some(Grant {
        manifest_hash,
        capabilities,
        validity,
    }))
}

/// 一个动作推断出来的能力。`None` 表示这个动作不需要能力（理论上不存在）。
pub fn exec_capability(exec: &Exec) -> Option<Capability> {
    match exec {
        Exec::FileRead { .. } => Some(Capability::FsRead),
        Exec::FileWrite { .. } => Some(Capability::FsWrite),
        Exec::Http { .. } => Some(Capability::NetHttp),
        Exec::Run { .. } => Some(Capability::ProcessRun),
        Exec::Native { tool, .. } => crate::deep::registry::native_capability(tool),
    }
}

/// 包实际请求的能力：声明 ∪ 动作推断，按 `ALL` 顺序。
pub fn requested(package: &ExtensionPackage) -> Vec<Capability> {
    let mut wanted: HashSet<Capability> = package.manifest.capabilities.iter().copied().collect();
    for action in &package.manifest.actions {
        if let Some(capability) = exec_capability(&action.exec) {
            wanted.insert(capability);
        }
    }
    Capability::ALL
        .into_iter()
        .filter(|capability| wanted.contains(capability))
        .collect()
}

/// 哪几个动作需要某项能力（授权框里用来源说明）。声明来的能力不在里面。
pub fn inferred_by(package: &ExtensionPackage) -> HashMap<Capability, Vec<String>> {
    let mut out: HashMap<Capability, Vec<String>> = HashMap::new();
    for action in &package.manifest.actions {
        if let Some(capability) = exec_capability(&action.exec) {
            out.entry(capability).or_default().push(action.id.clone());
        }
    }
    out
}

/// 用户已经授予、而且清单没改过的能力。
pub fn granted(conn: &Connection, package: &ExtensionPackage) -> Result<HashSet<Capability>> {
    let Some(grant) = grant_of(conn, package.id())? else {
        return Ok(HashSet::new());
    };
    if grant.manifest_hash != package.manifest_hash {
        return Ok(HashSet::new());
    }
    Ok(grant.capabilities.into_iter().collect())
}

/// 还缺哪些需要授权的能力。空的就表示这个包的每个动作都能用。
///
/// 缺一项不代表整个包不能用：用户拒授的那一项只挡住需要它的动作
/// （运行期按动作自己的能力判，见 `action::ExtensionAction::ensure_capability`）。
pub fn missing(conn: &Connection, package: &ExtensionPackage) -> Result<Vec<Capability>> {
    let granted = granted(conn, package)?;
    Ok(requested(package)
        .into_iter()
        .filter(|capability| capability.needs_grant() && !granted.contains(capability))
        .collect())
}

/// 这个包是不是**一次都还没授权过**（或者清单改过、旧授权全部作废）。
///
/// 只有这一档才拦「打开 / 开启」并弹授权框。用户勾了一部分能力之后，
/// `needs_approval` 就是 `false`：已经授的照常可用，没授的动作在运行期
/// 由 `EXT_CAPABILITY_DENIED` 单独挡——这是「拒授一项只影响那一项」的判据。
pub fn needs_approval(conn: &Connection, package: &ExtensionPackage) -> Result<bool> {
    if !requested(package).iter().any(|c| c.needs_grant()) {
        return Ok(false);
    }
    let Some(grant) = grant_of(conn, package.id())? else {
        return Ok(true);
    };
    if grant.manifest_hash != package.manifest_hash {
        return Ok(true);
    }
    Ok(grant
        .capabilities
        .iter()
        .all(|capability| !capability.needs_grant()))
}

/// 一次性取出一批包的授权集合（运行期拼工具表用）。
pub fn grants_for(
    conn: &Connection,
    packages: &[Arc<ExtensionPackage>],
) -> Result<HashMap<String, HashSet<Capability>>> {
    let mut out = HashMap::with_capacity(packages.len());
    for package in packages {
        out.insert(package.id().to_string(), granted(conn, package)?);
    }
    Ok(out)
}

/// 写一条授权。`capabilities` 必须非空、必须是请求集的子集、只能包含
/// 需要授权的能力。授权不会顺手改清单——清单是磁盘上的文件，改不了。
pub fn save_grant(
    conn: &Connection,
    package: &ExtensionPackage,
    capabilities: &[Capability],
    validity: &str,
) -> Result<()> {
    if capabilities.is_empty() {
        return Err(crate::error::KivaiError::Msg(
            "至少要勾一项能力，不然这个包还是什么都不能做。".into(),
        ));
    }
    if !matches!(validity, "always" | "session") {
        return Err(crate::error::KivaiError::Msg(
            "授权有效期只能是 always 或 session。".into(),
        ));
    }
    let requested = requested(package);
    let mut out: Vec<Capability> = Vec::new();
    for capability in capabilities {
        if !capability.needs_grant() {
            return Err(crate::error::KivaiError::Msg(format!(
                "能力「{}」由既有机制管理，不在这个授权框里。",
                capability.as_str()
            )));
        }
        if !requested.contains(capability) {
            return Err(crate::error::KivaiError::Msg(format!(
                "这份清单没有请求「{}」，不能授权。",
                capability.as_str()
            )));
        }
        if !out.contains(capability) {
            out.push(*capability);
        }
    }
    let json = serde_json::to_string(&out.iter().map(|c| c.as_str()).collect::<Vec<_>>())?;
    let now = db::now_ms();
    conn.execute(
        "INSERT INTO extension_capability_grants
             (extension_id, manifest_hash, capabilities, validity, created_at, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?5)
         ON CONFLICT(extension_id) DO UPDATE SET manifest_hash = excluded.manifest_hash,
                                                 capabilities = excluded.capabilities,
                                                 validity = excluded.validity,
                                                 updated_at = excluded.updated_at",
        params![package.id(), package.manifest_hash, json, validity, now],
    )?;
    log(
        conn,
        package.id(),
        "grant",
        &format!(
            "{}{}",
            out.iter()
                .map(|c| c.as_str())
                .collect::<Vec<_>>()
                .join(","),
            if validity == "session" { "（本次运行）" } else { "" }
        ),
    )?;
    Ok(())
}

/// 收回授权。工具没有开关；插件可能在提供别的东西，开关不在这里动——
/// 交给 [`disable_without_grant`] 按「还缺不缺能力」统一判。
pub fn revoke(conn: &Connection, extension_id: &str) -> Result<()> {
    conn.execute(
        "DELETE FROM extension_capability_grants WHERE extension_id = ?1",
        params![extension_id],
    )?;
    log(conn, extension_id, "revoke", "")?;
    Ok(())
}

/// 启动时清掉「仅本次运行」的授权。
pub fn clear_session_grants(conn: &Connection) -> Result<()> {
    conn.execute(
        "DELETE FROM extension_capability_grants WHERE validity = 'session'",
        [],
    )?;
    Ok(())
}

/// 把「开着、却一次都没授权」的插件落成关。
///
/// 和策略插件同一条理由：开关亮着却什么都做不了，管理器只能显示成
/// 「开 + 待授权」，用户不知道该怎么办。授权成功那一步会把开关打开。
///
/// 判据是 [`needs_approval`]，不是「还有没有缺项」：用户只勾了一部分能力时，
/// 包要能继续开着——没勾的那几项在运行期各自挡各自的动作。
pub fn disable_without_grant(
    conn: &Connection,
    packages: &[Arc<ExtensionPackage>],
    enabled: &mut HashSet<String>,
) -> Result<Vec<String>> {
    let mut turned_off = Vec::new();
    for package in packages {
        if !package.is_plugin() || !enabled.contains(package.id()) {
            continue;
        }
        if !needs_approval(conn, package)? {
            continue;
        }
        super::store::set_plugin_enabled(conn, package.id(), false)?;
        enabled.remove(package.id());
        turned_off.push(package.id().to_string());
    }
    Ok(turned_off)
}

fn log(conn: &Connection, extension_id: &str, action: &str, detail: &str) -> Result<()> {
    let detail: String = detail.chars().take(300).collect();
    conn.execute(
        "INSERT INTO extension_capability_log (at, extension_id, action, detail)
         VALUES (?1, ?2, ?3, ?4)",
        params![db::now_ms(), extension_id, action, detail],
    )?;
    conn.execute(
        "DELETE FROM extension_capability_log
          WHERE id <= (SELECT MAX(id) FROM extension_capability_log) - ?1",
        params![MAX_AUDIT_ROWS],
    )?;
    Ok(())
}

// ─────────────────────────── 给界面 ───────────────────────────

/// 授权框里的一项能力。
#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct CapabilityInfo {
    pub id: &'static str,
    pub title: &'static str,
    pub description: &'static str,
    /// 清单里显式写了。
    pub declared: bool,
    /// 哪些动作推断了这项能力。
    pub inferred_by: Vec<String>,
    pub granted: bool,
    /// 旧能力（mcp.* / policy.*）由既有机制管理，这里只展示。
    pub needs_grant: bool,
}

/// 管理器/授权框要的一份能力状态。
#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct CapabilityDetail {
    pub extension_id: String,
    pub name: String,
    pub built_in: bool,
    pub enabled: bool,
    pub needs_approval: bool,
    /// 有旧授权、但清单哈希对不上。
    pub manifest_changed: bool,
    /// 现有授权的有效期：`"always"` / `"session"`；没有有效授权时为 `None`。
    pub validity: Option<String>,
    /// 请求集全集（含旧能力），按 `ALL` 顺序。
    pub requested: Vec<CapabilityInfo>,
    /// 已授予的能力（只含需要授权的那些）。
    pub granted: Vec<&'static str>,
}

pub fn detail_of(
    conn: &Connection,
    package: &ExtensionPackage,
    enabled: bool,
) -> Result<CapabilityDetail> {
    let requested = requested(package);
    let inferred = inferred_by(package);
    let approved = granted(conn, package)?;
    let grant = grant_of(conn, package.id())?;
    let manifest_changed = grant
        .as_ref()
        .is_some_and(|g| g.manifest_hash != package.manifest_hash);
    let validity = grant
        .filter(|g| g.manifest_hash == package.manifest_hash)
        .map(|g| g.validity);
    Ok(CapabilityDetail {
        extension_id: package.id().to_string(),
        name: package.manifest.name.clone(),
        built_in: package.built_in,
        enabled,
        needs_approval: needs_approval(conn, package)?,
        manifest_changed,
        validity,
        requested: requested
            .iter()
            .map(|capability| CapabilityInfo {
                id: capability.as_str(),
                title: capability.title(),
                description: capability.description(),
                declared: package.manifest.capabilities.contains(capability),
                inferred_by: inferred.get(capability).cloned().unwrap_or_default(),
                granted: approved.contains(capability),
                needs_grant: capability.needs_grant(),
            })
            .collect(),
        granted: requested
            .iter()
            .filter(|capability| approved.contains(capability))
            .map(|capability| capability.as_str())
            .collect(),
    })
}

fn find_package(
    ctx: &super::host::LoadedContext,
    extension_id: &str,
) -> Result<Arc<ExtensionPackage>> {
    ctx.packages
        .iter()
        .find(|p| p.id() == extension_id)
        .cloned()
        .ok_or_else(|| crate::error::KivaiError::Msg(format!("找不到扩展「{extension_id}」。")))
}

/// 一个扩展的当前能力状态（授权框、管理器详情用）。
#[tauri::command]
pub async fn extension_capability_status(
    state: State<'_, AppState>,
    session_id: Option<String>,
    extension_id: String,
) -> Result<CapabilityDetail> {
    let ctx = super::host::access_and_packages(&state, session_id.as_deref())?;
    let package = find_package(&ctx, &extension_id)?;
    let enabled = ctx.enabled_plugins.contains(package.id());
    state.with_db(|conn| detail_of(conn, &package, enabled))
}

/// 用户点了授权框的「确定」：记授权、打开插件（工具没有开关）、立即生效。
#[tauri::command]
pub async fn extension_capability_approve(
    app: AppHandle,
    state: State<'_, AppState>,
    session_id: Option<String>,
    extension_id: String,
    capabilities: Vec<String>,
    validity: String,
) -> Result<CapabilityDetail> {
    let ctx = super::host::access_and_packages(&state, session_id.as_deref())?;
    let package = find_package(&ctx, &extension_id)?;

    let mut parsed = Vec::with_capacity(capabilities.len());
    for value in &capabilities {
        let capability = Capability::parse(value.trim()).ok_or_else(|| {
            crate::error::KivaiError::Msg(format!("不认识的能力「{value}」。"))
        })?;
        parsed.push(capability);
    }

    let detail = state.with_db(|conn| {
        save_grant(conn, &package, &parsed, &validity)?;
        let mut enabled = ctx.enabled_plugins.clone();
        if package.is_plugin() {
            // 策略插件还差自己的授权时先不打开：两个授权都齐了再亮开关，
            // 否则「开了却不放行」会一直显示到下一轮加载被落成关。
            let policy_ok = !package.has_capability(Capability::PolicyAutoApprove)
                || super::policy::has_valid_grant(conn, &package)?;
            // MCP 插件还有一道「它会启动什么命令」的确认，和授权是两回事。
            super::runtime::ensure_mcp_enable_allowed(conn, &package)?;
            if policy_ok {
                super::store::set_plugin_enabled(conn, package.id(), true)?;
                enabled.insert(package.id().to_string());
            }
        }
        // 插件被打开可能让确认策略生效，顺手重算一次。
        state
            .extension_policy
            .refresh(conn, &ctx.packages, &enabled);
        detail_of(conn, &package, enabled.contains(package.id()))
    })?;
    let _ = app.emit(CAPABILITY_CHANGED_EVENT, ());
    // 中转插件的授权会顺手把它打开；宿主服务也得跟着起来，不然界面显示
    // 「已启用」而端口根本没开。
    if package.id() == crate::relay::PLUGIN_ID && detail.enabled {
        let relay = state.relay.clone();
        if let Err(e) = relay.enable(app.clone()).await {
            eprintln!("[relay] 授权后启动中转失败：{e}");
        }
    }
    Ok(detail)
}

/// 收回授权。插件开关由下一次扩展加载按 [`disable_without_grant`] 统一回落，
/// 判据只写在一处。
#[tauri::command]
pub async fn extension_capability_revoke(
    app: AppHandle,
    state: State<'_, AppState>,
    session_id: Option<String>,
    extension_id: String,
) -> Result<()> {
    state.with_db(|conn| revoke(conn, &extension_id))?;
    // 走一次完整加载：项目级包也在这轮里重新对齐开关。
    let _ = super::host::access_and_packages(&state, session_id.as_deref());
    if extension_id == crate::relay::PLUGIN_ID {
        let relay = state.relay.clone();
        let _ = relay.disable(Some(app.clone())).await;
    }
    let _ = app.emit(CAPABILITY_CHANGED_EVENT, ());
    Ok(())
}

// ─────────────────────────── 测试 ───────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::deep::extension::manifest;

    fn conn() -> Connection {
        let conn = Connection::open_in_memory().expect("memory db");
        conn.execute_batch(
            "CREATE TABLE extension_capability_grants (
                 extension_id TEXT PRIMARY KEY,
                 manifest_hash TEXT NOT NULL,
                 capabilities TEXT NOT NULL,
                 validity TEXT NOT NULL,
                 created_at INTEGER NOT NULL,
                 updated_at INTEGER NOT NULL
             );
             CREATE TABLE extension_capability_log (
                 id INTEGER PRIMARY KEY AUTOINCREMENT,
                 at INTEGER NOT NULL,
                 extension_id TEXT NOT NULL,
                 action TEXT NOT NULL,
                 detail TEXT NOT NULL
             );
             CREATE TABLE extension_settings (
                 extension_id TEXT PRIMARY KEY,
                 enabled INTEGER NOT NULL,
                 updated_at INTEGER NOT NULL
             );",
        )
        .expect("schema");
        conn
    }

    fn package(id: &str, capabilities: &[&str], actions: &str, kind: &str) -> Arc<ExtensionPackage> {
        package_with(id, capabilities, actions, kind, &format!("hash-{id}"))
    }

    fn package_with(
        id: &str,
        capabilities: &[&str],
        actions: &str,
        kind: &str,
        hash: &str,
    ) -> Arc<ExtensionPackage> {
        let extra = if kind == "tool" {
            r#","ui":{"mode":"html","entry":"ui/index.html","title":"测试","width":900,"height":640}"#
        } else {
            ""
        };
        let bytes = format!(
            r#"{{"schema":1,"kind":"{kind}","id":"{id}","name":"测试","version":"1.0.0",
                "description":"测试包","icon":"","capabilities":[{caps}]{extra},
                "actions":[{actions}]}}"#,
            caps = capabilities
                .iter()
                .map(|c| format!("\"{c}\""))
                .collect::<Vec<_>>()
                .join(","),
        );
        let dir = std::env::temp_dir().join(format!("kivai-cap-{}-{}", id, db::new_id()));
        std::fs::create_dir_all(dir.join("ui")).expect("dir");
        std::fs::write(dir.join("ui/index.html"), "<html></html>").expect("ui");
        let manifest = manifest::parse(
            bytes.as_bytes(),
            if kind == "tool" {
                manifest::ExtensionKind::Tool
            } else {
                manifest::ExtensionKind::Plugin
            },
            &dir,
        )
        .expect("manifest");
        Arc::new(ExtensionPackage {
            manifest_hash: hash.to_string(),
            manifest,
            root: dir,
            scope: crate::tools::ToolScope::Workspace,
            built_in: false,
        })
    }

    const READ: &str = r#"{"id":"read","title":"读","description":"读一个文件",
        "parameters":{"type":"object"},"exec":{"kind":"file_read","path":"a.txt"}}"#;
    /// 插件的动作只能是 `model`；同一段动作换个暴露面。
    const READ_PLUGIN: &str = r#"{"id":"read","title":"读","description":"读一个文件",
        "expose":"model","parameters":{"type":"object"},
        "exec":{"kind":"file_read","path":"a.txt"}}"#;

    #[test]
    fn a_file_action_implies_the_read_capability() {
        let p = package("draw", &[], READ, "tool");
        assert_eq!(requested(&p), vec![Capability::FsRead]);
        let c = conn();
        assert_eq!(missing(&c, &p).expect("missing"), vec![Capability::FsRead]);
        save_grant(&c, &p, &[Capability::FsRead], "always").expect("grant");
        assert!(missing(&c, &p).expect("missing").is_empty());
        assert!(granted(&c, &p).expect("granted").contains(&Capability::FsRead));
    }

    #[test]
    fn the_manifest_hash_invalidates_the_grant() {
        let p = package_with("draw", &[], READ, "tool", "hash-old");
        let c = conn();
        save_grant(&c, &p, &[Capability::FsRead], "always").expect("grant");
        let changed = package_with("draw", &[], READ, "tool", "hash-new");
        assert!(granted(&c, &changed).expect("granted").is_empty());
        assert_eq!(missing(&c, &changed).expect("missing"), vec![Capability::FsRead]);
        assert!(detail_of(&c, &changed, true).expect("detail").manifest_changed);
    }

    #[test]
    fn only_requested_capabilities_can_be_granted() {
        let p = package("draw", &[], READ, "tool");
        let c = conn();
        assert!(save_grant(&c, &p, &[Capability::FsWrite], "always").is_err());
        // 旧能力不走这张表。
        assert!(save_grant(&c, &p, &[Capability::McpConnect], "always").is_err());
        assert!(save_grant(&c, &p, &[], "always").is_err());
        assert!(save_grant(&c, &p, &[Capability::FsRead], "forever").is_err());
    }

    #[test]
    fn session_grants_are_cleared_on_startup() {
        let p = package("draw", &[], READ, "tool");
        let c = conn();
        save_grant(&c, &p, &[Capability::FsRead], "session").expect("grant");
        clear_session_grants(&c).expect("clear");
        assert_eq!(missing(&c, &p).expect("missing"), vec![Capability::FsRead]);
    }

    #[test]
    fn a_plugin_without_grants_is_switched_off() {
        let p = package("notes", &[], READ_PLUGIN, "plugin");
        let c = conn();
        crate::deep::extension::store::set_plugin_enabled(&c, p.id(), true).expect("on");
        let mut enabled: HashSet<String> = [p.id().to_string()].into_iter().collect();
        let off = disable_without_grant(&c, std::slice::from_ref(&p), &mut enabled).expect("off");
        assert_eq!(off, vec![p.id().to_string()]);
        assert!(!enabled.contains(p.id()));
        assert!(!crate::deep::extension::store::plugin_enabled(&c, p.id(), true).expect("state"));
    }

    #[test]
    fn native_and_run_actions_imply_their_capabilities() {
        let actions = r#"
            {"id":"read","title":"读","description":"读一个文件","expose":"model",
             "parameters":{"type":"object"},
             "exec":{"kind":"native","tool":"kivai_read_file","args":{"path":"${path}"}}},
            {"id":"run","title":"跑","description":"跑一个程序","expose":"model",
             "parameters":{"type":"object"},
             "exec":{"kind":"run","program":"cmd","args":["/C","echo hi"]}}"#;
        let p = package("toolbox", &[], actions, "plugin");
        assert_eq!(
            requested(&p),
            vec![Capability::FsRead, Capability::ProcessRun]
        );
        let inferred = inferred_by(&p);
        assert_eq!(inferred[&Capability::FsRead], vec!["read"]);
        assert_eq!(inferred[&Capability::ProcessRun], vec!["run"]);
    }
}
