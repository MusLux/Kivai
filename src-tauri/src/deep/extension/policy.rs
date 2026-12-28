//! 「确认策略」：哪些确认框可以不再弹。
//!
//! ## 它只改「问不问」
//!
//! 策略生效时，[`FrontendConfirmer::ask`](crate::deep::commands) 在发事件之前
//! 先来这里查一次：命中就记一条审计、直接放行，**连确认事件都不发**。
//! 它碰不到确认框之前的任何判断——路径边界、程序黑名单、扩展能力授权、
//! `requires_window`、门禁，全都在更早的地方判完了。
//!
//! ## 三个条件同时成立才生效
//!
//! 1. 插件开关开着（`extension_settings`）；
//! 2. 用户授权过，而且授权的就是**这一份清单**（`manifest_hash` 一致）；
//! 3. 没有全局暂停。
//!
//! 三个条件都从库里/内存里实时读，不缓存跨进程结论：关掉插件、改清单、
//! 点暂停，下一次 `ask` 就恢复弹框。
//!
//! ## 失败一律按「没有放行」
//!
//! 读库失败、JSON 解析失败、锁中毒：全部当成「这一档不生效」。方向只有一个——
//! 多弹一次框只是烦，少弹一次是不可逆的。

use super::discovery::ExtensionPackage;
use super::manifest::Capability;
use crate::db;
use crate::error::{Result, fail};
use crate::state::AppState;
use crate::tools::confirm::AutoScope;
use rusqlite::{Connection, OptionalExtension, params};
use serde::Serialize;
use std::collections::{BTreeMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use tauri::{AppHandle, Emitter, State};

/// 审计表保留多少条。只留最近的，避免这张表跟着用一年长成一本账。
pub const MAX_AUDIT_ROWS: i64 = 2000;
/// 审计里的确认摘要最多留多少字符。确认框里可能有整段文件内容，不能原样进库。
pub const MAX_AUDIT_SUMMARY: usize = 300;
/// 全局暂停的 meta 键。暂停是**持久**的：急停按钮不能重启就复活。
const PAUSED_KEY: &str = "extension_policy_paused";

/// 运行时快照：当下真正生效的范围 → 批准它的插件 id。
///
/// 放在 [`AppState`](crate::state::AppState) 里，只在同步小函数里进出锁，
/// 任何时候都不跨 `.await`。
#[derive(Default)]
pub struct PolicyRegistry {
    active: Mutex<BTreeMap<AutoScope, String>>,
    paused: AtomicBool,
}

impl PolicyRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// 启动时读一次暂停标记（它跨重启保留）。
    pub fn load_paused(&self, conn: &Connection) {
        let paused = db::get_meta(conn, PAUSED_KEY)
            .ok()
            .flatten()
            .as_deref()
            == Some("1");
        self.paused.store(paused, Ordering::SeqCst);
    }

    pub fn is_paused(&self) -> bool {
        self.paused.load(Ordering::SeqCst)
    }

    /// 写暂停标记。内存和库一起改；库写失败也先把这一次停掉（fail-closed）。
    pub fn set_paused(&self, conn: &Connection, on: bool) -> Result<()> {
        self.paused.store(on, Ordering::SeqCst);
        db::set_meta(conn, PAUSED_KEY, if on { "1" } else { "0" })
    }

    pub fn set_active(&self, map: BTreeMap<AutoScope, String>) {
        if let Ok(mut slot) = self.active.lock() {
            *slot = map;
        }
    }

    pub fn clear(&self) {
        if let Ok(mut slot) = self.active.lock() {
            slot.clear();
        }
    }

    /// 这一档现在生效吗？生效就返回批准它的插件 id。
    ///
    /// 暂停时不返回任何东西——暂停的含义就是「全部恢复弹框」。
    pub fn is_active(&self, scope: AutoScope) -> Option<String> {
        if self.is_paused() {
            return None;
        }
        self.active.lock().ok()?.get(&scope).cloned()
    }

    /// 生效中的范围（状态栏徽标、管理器详情用）。
    pub fn snapshot(&self) -> Vec<ActiveScopeInfo> {
        if self.is_paused() {
            return Vec::new();
        }
        let Ok(slot) = self.active.lock() else {
            return Vec::new();
        };
        slot.iter()
            .map(|(scope, extension_id)| ActiveScopeInfo {
                scope: scope.as_str(),
                label: scope.label(),
                extension_id: extension_id.clone(),
            })
            .collect()
    }

    /// 按当前包列表 + 开关 + 授权行重算。
    ///
    /// 任何错误都按「没有放行」收场：`compute` 失败就清空。这条比「保留上一次
    /// 结论」重要得多——保留的话，一次读库抖动会让已经停用的策略继续生效。
    pub fn refresh(
        &self,
        conn: &Connection,
        packages: &[Arc<ExtensionPackage>],
        enabled: &HashSet<String>,
    ) {
        self.set_active(compute(conn, packages, enabled).unwrap_or_default());
    }
}

/// 一条生效中的范围（给前端）。
#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ActiveScopeInfo {
    pub scope: &'static str,
    pub label: &'static str,
    pub extension_id: String,
}

/// 管理器详情里的策略状态。
#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct PolicySummary {
    /// 清单请求的范围（顺序按清单）。
    pub requested: Vec<&'static str>,
    /// 用户勾了、而且清单没改过的范围。
    pub approved: Vec<&'static str>,
    /// 当下真正生效的范围（还要满足开关开着、没暂停）。
    pub active: Vec<&'static str>,
    pub paused: bool,
    /// 已启用但还没有有效授权（或者清单改过）。
    pub needs_approval: bool,
    /// 有旧授权、但清单哈希对不上。
    pub manifest_changed: bool,
}

/// 一次授权记录。
struct Grant {
    manifest_hash: String,
    scopes: Vec<AutoScope>,
    validity: String,
}

fn grant_of(conn: &Connection, extension_id: &str) -> Result<Option<Grant>> {
    let row: Option<(String, String, String)> = conn
        .query_row(
            "SELECT manifest_hash, scopes, validity FROM extension_policy_grants              WHERE extension_id = ?1",
            params![extension_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    let Some((manifest_hash, json, validity)) = row else {
        return Ok(None);
    };
    // 库里的字符串认不出来就当成没有——比如以后删掉了某个范围。
    let scopes = serde_json::from_str::<Vec<String>>(&json)
        .unwrap_or_default()
        .iter()
        .filter_map(|s| AutoScope::parse(s))
        .collect();
    Ok(Some(Grant {
        manifest_hash,
        scopes,
        validity,
    }))
}

/// 这个包现在有有效授权吗（清单哈希对得上）。
pub fn has_valid_grant(conn: &Connection, package: &ExtensionPackage) -> Result<bool> {
    Ok(grant_of(conn, package.id())?
        .is_some_and(|grant| grant.manifest_hash == package.manifest_hash))
}

/// 把「开着、却没有有效授权」的策略插件落成关。
///
/// 授权被收回、仅本次运行的授权在重启时清掉、或者清单改过之后，插件已经
/// 什么都不放行了。开关还亮着的话，管理器只能显示成「开 + 待授权」——用户
/// 看到的是一个自相矛盾的状态，也说不清该不该再点一次。这里统一落成关：
/// 要它重新生效，就回授权框再勾一次（授权成功那一步会把开关打开）。
///
/// 返回真正被关掉的 id，调用方据此同步自己手里的 `enabled` 集合。
pub fn disable_without_grant(
    conn: &Connection,
    packages: &[Arc<ExtensionPackage>],
    enabled: &mut HashSet<String>,
) -> Result<Vec<String>> {
    let mut turned_off = Vec::new();
    for package in packages {
        if !package.is_plugin()
            || !package.has_capability(Capability::PolicyAutoApprove)
            || !enabled.contains(package.id())
            || has_valid_grant(conn, package)?
        {
            continue;
        }
        super::store::set_plugin_enabled(conn, package.id(), false)?;
        enabled.remove(package.id());
        turned_off.push(package.id().to_string());
    }
    Ok(turned_off)
}

/// 这个包在授权时被勾了哪些范围（清单改过就返回空）。
fn approved_scopes(conn: &Connection, package: &ExtensionPackage) -> Result<Vec<AutoScope>> {
    let Some(grant) = grant_of(conn, package.id())? else {
        return Ok(Vec::new());
    };
    if grant.manifest_hash != package.manifest_hash {
        return Ok(Vec::new());
    }
    Ok(package
        .manifest
        .policy_scopes
        .iter()
        .copied()
        .filter(|scope| grant.scopes.contains(scope))
        .collect())
}

/// 重算生效范围。多个插件放行同一档时取 id 最小的那个记账，
/// 保证界面和审计每次看到的是同一条。
///
/// 不看 `built_in`：内置包和用户包在这一层同权。内置只表示「清单由发布方
/// 随安装包带来、管理器的移动/移除按钮不给点」，不表示它的请求能跳过用户
/// 授权——真正放行仍然要用户自己在授权框里勾。
fn compute(
    conn: &Connection,
    packages: &[Arc<ExtensionPackage>],
    enabled: &HashSet<String>,
) -> Result<BTreeMap<AutoScope, String>> {
    let mut candidates: Vec<&Arc<ExtensionPackage>> = packages
        .iter()
        .filter(|package| {
            package.is_plugin()
                && package.has_capability(Capability::PolicyAutoApprove)
                && enabled.contains(package.id())
                && !package.manifest.policy_scopes.is_empty()
        })
        .collect();
    candidates.sort_by(|a, b| a.id().cmp(b.id()));

    let mut out = BTreeMap::new();
    for package in candidates {
        for scope in approved_scopes(conn, package)? {
            out.entry(scope)
                .or_insert_with(|| package.id().to_string());
        }
    }
    Ok(out)
}

/// 管理器里一个包的策略摘要。不是策略插件时返回 `None`。
pub fn summary_for(
    conn: &Connection,
    package: &ExtensionPackage,
    registry: &PolicyRegistry,
) -> Result<Option<PolicySummary>> {
    if !package.has_capability(Capability::PolicyAutoApprove) {
        return Ok(None);
    }
    let requested: Vec<&'static str> = package
        .manifest
        .policy_scopes
        .iter()
        .map(|s| s.as_str())
        .collect();
    let approved = approved_scopes(conn, package)?;
    let active: Vec<&'static str> = approved
        .iter()
        .copied()
        .filter(|scope| registry.is_active(*scope).is_some())
        .map(|s| s.as_str())
        .collect();
    let manifest_changed = grant_of(conn, package.id())?
        .is_some_and(|grant| grant.manifest_hash != package.manifest_hash);
    Ok(Some(PolicySummary {
        requested,
        approved: approved.iter().map(|s| s.as_str()).collect(),
        needs_approval: approved.is_empty() || manifest_changed,
        active,
        paused: registry.is_paused(),
        manifest_changed,
    }))
}

/// 写一条授权。`scopes` 必须非空，而且必须是清单请求过的子集。
pub fn save_grant(
    conn: &Connection,
    package: &ExtensionPackage,
    scopes: &[AutoScope],
    validity: &str,
) -> Result<()> {
    if scopes.is_empty() {
        return Err(crate::error::KivaiError::Msg(
            "至少要勾一项，不然这个插件开着也什么都不会放行。".into(),
        ));
    }
    if !matches!(validity, "always" | "session") {
        return Err(crate::error::KivaiError::Msg(
            "授权有效期只能是 always 或 session。".into(),
        ));
    }
    let mut requested: Vec<AutoScope> = Vec::new();
    for scope in scopes {
        if !package.manifest.policy_scopes.contains(scope) {
            return Err(crate::error::KivaiError::Msg(format!(
                "这份清单没有请求「{}」，不能授权。",
                scope.as_str()
            )));
        }
        if !requested.contains(scope) {
            requested.push(*scope);
        }
    }
    let json = serde_json::to_string(
        &requested.iter().map(|s| s.as_str()).collect::<Vec<_>>(),
    )?;
    let now = db::now_ms();
    conn.execute(
        "INSERT INTO extension_policy_grants
             (extension_id, manifest_hash, scopes, validity, created_at, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?5)
         ON CONFLICT(extension_id) DO UPDATE SET manifest_hash = excluded.manifest_hash,
                                                 scopes = excluded.scopes,
                                                 validity = excluded.validity,
                                                 updated_at = excluded.updated_at",
        params![package.id(), package.manifest_hash, json, validity, now],
    )?;
    Ok(())
}

/// 收回一个插件的授权。插件开关不动——它可能还在提供别的能力。
pub fn revoke(conn: &Connection, extension_id: &str) -> Result<()> {
    conn.execute(
        "DELETE FROM extension_policy_grants WHERE extension_id = ?1",
        params![extension_id],
    )?;
    Ok(())
}

/// 启动时清掉「仅本次运行」的授权。
pub fn clear_session_grants(conn: &Connection) -> Result<()> {
    conn.execute(
        "DELETE FROM extension_policy_grants WHERE validity = 'session'",
        [],
    )?;
    Ok(())
}

/// 记一条自动放行。
pub fn log(
    conn: &Connection,
    extension_id: &str,
    scope: AutoScope,
    tool: &str,
    summary: &str,
    session_id: Option<&str>,
) -> Result<()> {
    let summary: String = summary.chars().take(MAX_AUDIT_SUMMARY).collect();
    conn.execute(
        "INSERT INTO auto_approve_log (at, extension_id, scope, tool, summary, session_id)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![
            db::now_ms(),
            extension_id,
            scope.as_str(),
            tool,
            summary,
            session_id
        ],
    )?;
    // 只留最近的 2000 条。按 id 删比按时间删稳（同一毫秒里也会有序）。
    conn.execute(
        "DELETE FROM auto_approve_log
          WHERE id <= (SELECT MAX(id) FROM auto_approve_log) - ?1",
        params![MAX_AUDIT_ROWS],
    )?;
    Ok(())
}

/// 审计列表（新的在前）。
#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct AuditEntry {
    pub at: i64,
    pub extension_id: String,
    pub scope: String,
    pub tool: String,
    pub summary: String,
    pub session_id: Option<String>,
}

pub fn audit(
    conn: &Connection,
    extension_id: Option<&str>,
    limit: usize,
) -> Result<Vec<AuditEntry>> {
    let limit = limit.clamp(1, 500) as i64;
    let mut out = Vec::new();
    match extension_id {
        Some(id) => {
            let mut stmt = conn.prepare(
                "SELECT at, extension_id, scope, tool, summary, session_id
                   FROM auto_approve_log WHERE extension_id = ?1
                  ORDER BY id DESC LIMIT ?2",
            )?;
            let mut rows = stmt.query(params![id, limit])?;
            while let Some(row) = rows.next()? {
                out.push(AuditEntry {
                    at: row.get(0)?,
                    extension_id: row.get(1)?,
                    scope: row.get(2)?,
                    tool: row.get(3)?,
                    summary: row.get(4)?,
                    session_id: row.get(5)?,
                });
            }
        }
        None => {
            let mut stmt = conn.prepare(
                "SELECT at, extension_id, scope, tool, summary, session_id
                   FROM auto_approve_log ORDER BY id DESC LIMIT ?1",
            )?;
            let mut rows = stmt.query(params![limit])?;
            while let Some(row) = rows.next()? {
                out.push(AuditEntry {
                    at: row.get(0)?,
                    extension_id: row.get(1)?,
                    scope: row.get(2)?,
                    tool: row.get(3)?,
                    summary: row.get(4)?,
                    session_id: row.get(5)?,
                });
            }
        }
    }
    Ok(out)
}


// ─────────────────────────── 命令 ───────────────────────────

/// 管理器/授权框要用的一条范围。
#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct PolicyScopeInfo {
    pub id: &'static str,
    pub label: &'static str,
    pub detail: &'static str,
    pub risk: &'static str,
    pub default_on: bool,
    pub approved: bool,
    pub active: bool,
}

/// `extension_policy_status` / `approve` 的返回。
#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct PolicyDetail {
    pub extension_id: String,
    pub name: String,
    pub built_in: bool,
    pub enabled: bool,
    pub paused: bool,
    pub needs_approval: bool,
    pub manifest_changed: bool,
    /// 现有授权的有效期：`"always"` / `"session"`；没有有效授权时为 `None`。
    /// 授权框据此回显，免得用户只是打开看一眼、点保存就把「仅本次运行」升成永久。
    pub validity: Option<String>,
    pub scopes: Vec<PolicyScopeInfo>,
}

/// 状态栏徽标要的那一份。
#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct PolicyState {
    pub paused: bool,
    pub active: Vec<ActiveScopeInfo>,
}

fn detail_of(
    conn: &Connection,
    package: &ExtensionPackage,
    registry: &PolicyRegistry,
    enabled: bool,
) -> Result<PolicyDetail> {
    let Some(summary) = summary_for(conn, package, registry)? else {
        return fail("这个扩展不是确认策略插件。");
    };
    let scopes = package
        .manifest
        .policy_scopes
        .iter()
        .map(|scope| PolicyScopeInfo {
            id: scope.as_str(),
            label: scope.label(),
            detail: scope.detail(),
            risk: scope.risk(),
            default_on: scope.default_on(),
            approved: summary.approved.contains(&scope.as_str()),
            active: summary.active.contains(&scope.as_str()),
        })
        .collect();
    // 只有清单哈希对得上的授权才有「有效期」可言。
    let validity = grant_of(conn, package.id())?
        .filter(|grant| grant.manifest_hash == package.manifest_hash)
        .map(|grant| grant.validity);
    Ok(PolicyDetail {
        extension_id: package.id().to_string(),
        name: package.manifest.name.clone(),
        built_in: package.built_in,
        enabled,
        paused: summary.paused,
        needs_approval: summary.needs_approval,
        manifest_changed: summary.manifest_changed,
        validity,
        scopes,
    })
}

fn find_policy_plugin(
    ctx: &super::host::LoadedContext,
    extension_id: &str,
) -> Result<Arc<ExtensionPackage>> {
    let package = ctx
        .packages
        .iter()
        .find(|p| p.id() == extension_id)
        .cloned()
        .ok_or_else(|| {
            crate::error::KivaiError::Msg(format!("找不到扩展「{extension_id}」。"))
        })?;
    if !package.has_capability(Capability::PolicyAutoApprove) {
        return fail("这个扩展不是确认策略插件。");
    }
    // 内置包同样要用户授权，不能因为「发布方带来的」就免掉这一步；
    // 反过来，也不因为它是内置的就拒绝它请求范围。内置只影响管理器的
    // 移动/移除和清单来源，不影响这一层的判据。
    Ok(package)
}

/// 一个策略插件的当前状态（授权框、管理器详情用）。
#[tauri::command]
pub async fn extension_policy_status(
    state: State<'_, AppState>,
    session_id: Option<String>,
    extension_id: String,
) -> Result<PolicyDetail> {
    let ctx = super::host::access_and_packages(&state, session_id.as_deref())?;
    let package = find_policy_plugin(&ctx, &extension_id)?;
    let enabled = ctx.enabled_plugins.contains(package.id());
    state.with_db(|conn| detail_of(conn, &package, &state.extension_policy, enabled))
}

/// 用户点了授权框的「确定」：记授权、打开插件、立即生效。
#[tauri::command]
pub async fn extension_policy_approve(
    app: AppHandle,
    state: State<'_, AppState>,
    session_id: Option<String>,
    extension_id: String,
    scopes: Vec<String>,
    validity: String,
) -> Result<PolicyDetail> {
    let ctx = super::host::access_and_packages(&state, session_id.as_deref())?;
    let package = find_policy_plugin(&ctx, &extension_id)?;

    let mut parsed = Vec::with_capacity(scopes.len());
    for value in &scopes {
        let scope = AutoScope::parse(value.trim()).ok_or_else(|| {
            crate::error::KivaiError::Msg(format!("不认识的自动放行范围「{value}」。"))
        })?;
        parsed.push(scope);
    }

    let detail = state.with_db(|conn| {
        save_grant(conn, &package, &parsed, &validity)?;
        // 这个包如果还欠能力授权（清单同时申请了 fs.read 一类），先不打开：
        // 两个授权都齐了再亮开关，和注册表里的真实状态保持一致。
        let open = !super::capability::needs_approval(conn, &package)?;
        // 清单层已经禁止 `policy` 和 `mcp` 同时出现，这里是同一道保险：不管
        // 将来哪条路把开关打开，MCP 插件都得先过首次启用确认。
        super::runtime::ensure_mcp_enable_allowed(conn, &package)?;
        if open {
            super::store::set_plugin_enabled(conn, package.id(), true)?;
        }
        let mut enabled = ctx.enabled_plugins.clone();
        if open {
            enabled.insert(package.id().to_string());
        } else {
            enabled.remove(package.id());
        }
        state
            .extension_policy
            .refresh(conn, &ctx.packages, &enabled);
        detail_of(conn, &package, &state.extension_policy, open)
    })?;
    let _ = app.emit(super::host::POLICY_CHANGED_EVENT, ());
    Ok(detail)
}

/// 收回授权。
///
/// 开关会跟着关掉：策略插件开着的唯一意义就是放行，授权没了还亮着开关，
/// 管理器只能显示成「开 + 待授权」。这一步不直接写开关，而是走一次完整的
/// 扩展加载（[`super::host::access_and_packages`] 里的
/// [`disable_without_grant`]）——同一个判据只写在一处。
#[tauri::command]
pub async fn extension_policy_revoke(
    app: AppHandle,
    state: State<'_, AppState>,
    session_id: Option<String>,
    extension_id: String,
) -> Result<()> {
    state.with_db(|conn| revoke(conn, &extension_id))?;
    // 重算生效范围：走一次完整的扩展加载，项目级插件也在这次里对上。
    let _ = super::host::access_and_packages(&state, session_id.as_deref());
    let _ = app.emit(super::host::POLICY_CHANGED_EVENT, ());
    Ok(())
}

/// 全局暂停/恢复。暂停是持久的（存库），重启也还是暂停。
#[tauri::command]
pub async fn extension_policy_pause(
    app: AppHandle,
    state: State<'_, AppState>,
    paused: bool,
) -> Result<PolicyState> {
    state.with_db(|conn| state.extension_policy.set_paused(conn, paused))?;
    let _ = app.emit(super::host::POLICY_CHANGED_EVENT, ());
    Ok(state_snapshot(&state))
}

/// 徽标要的东西：哪些范围生效、有没有暂停。
#[tauri::command]
pub async fn extension_policy_state(state: State<'_, AppState>) -> Result<PolicyState> {
    Ok(state_snapshot(&state))
}

fn state_snapshot(state: &AppState) -> PolicyState {
    PolicyState {
        paused: state.extension_policy.is_paused(),
        active: state.extension_policy.snapshot(),
    }
}

/// 自动放行的审计记录（新的在前）。
#[tauri::command]
pub async fn extension_policy_audit(
    state: State<'_, AppState>,
    extension_id: Option<String>,
    limit: Option<usize>,
) -> Result<Vec<AuditEntry>> {
    state.with_db(|conn| audit(conn, extension_id.as_deref(), limit.unwrap_or(100)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::deep::extension::manifest::{ExtensionKind, parse};
    use serde_json::json;
    use std::path::{Path, PathBuf};

    fn conn() -> Connection {
        let c = Connection::open_in_memory().expect("内存库");
        c.execute_batch(crate::db::SCHEMA).expect("建表");
        c
    }

    fn package(id: &str, scopes: &[&str]) -> ExtensionPackage {
        let bytes = serde_json::to_vec(&json!({
            "schema": 1,
            "kind": "plugin",
            "id": id,
            "name": "自动放行",
            "version": "1.0.0",
            "description": "测试用策略插件。",
            "icon": "",
            "capabilities": ["policy.auto_approve"],
            "policy": { "auto_approve": scopes },
            "actions": []
        }))
        .expect("json");
        let manifest = parse(&bytes, ExtensionKind::Plugin, Path::new(".")).expect("清单");
        ExtensionPackage {
            manifest_hash: {
                use sha2::{Digest, Sha256};
                Sha256::digest(&bytes).iter().map(|b| format!("{b:02x}")).collect()
            },
            manifest,
            root: PathBuf::from("."),
            scope: crate::tools::ToolScope::Global,
            built_in: false,
        }
    }

    fn enabled(ids: &[&str]) -> HashSet<String> {
        ids.iter().map(|s| (*s).to_string()).collect()
    }

    #[test]
    fn a_grant_needs_a_matching_manifest_hash() {
        let c = conn();
        let p = package("auto_ok", &["kivai.write"]);
        let mut enabled = enabled(&["auto_ok"]);
        let registry = PolicyRegistry::new();

        registry.refresh(&c, &[Arc::new(package("auto_ok", &["kivai.write"]))], &enabled);
        assert!(registry.is_active(AutoScope::KivaiWrite).is_none(), "没授权不该生效");

        save_grant(&c, &p, &[AutoScope::KivaiWrite], "always").expect("授权");
        registry.refresh(&c, &[Arc::new(package("auto_ok", &["kivai.write"]))], &enabled);
        assert_eq!(
            registry.is_active(AutoScope::KivaiWrite).as_deref(),
            Some("auto_ok")
        );

        // 清单改过（换了请求范围 → 哈希变了）→ 旧授权不再算数
        enabled.clear();
        enabled.insert("auto_ok".into());
        registry.refresh(
            &c,
            &[Arc::new(package("auto_ok", &["kivai.write", "kivai.shell"]))],
            &enabled,
        );
        assert!(registry.is_active(AutoScope::KivaiWrite).is_none());
    }

    #[test]
    fn pausing_turns_everything_off_and_survives_a_reload() {
        let c = conn();
        let p = package("auto_ok", &["kivai.write"]);
        save_grant(&c, &p, &[AutoScope::KivaiWrite], "always").expect("授权");
        let registry = PolicyRegistry::new();
        registry.refresh(&c, &[Arc::new(package("auto_ok", &["kivai.write"]))], &enabled(&["auto_ok"]));
        assert!(registry.is_active(AutoScope::KivaiWrite).is_some());

        registry.set_paused(&c, true).expect("暂停");
        assert!(registry.is_active(AutoScope::KivaiWrite).is_none());
        assert!(registry.snapshot().is_empty());

        let again = PolicyRegistry::new();
        again.load_paused(&c);
        assert!(again.is_paused(), "暂停标记要跨重启保留");
    }

    #[test]
    fn a_disabled_plugin_stops_being_effective() {
        let c = conn();
        let p = package("auto_ok", &["kivai.write"]);
        save_grant(&c, &p, &[AutoScope::KivaiWrite], "always").expect("授权");
        let registry = PolicyRegistry::new();
        registry.refresh(&c, &[Arc::new(package("auto_ok", &["kivai.write"]))], &enabled(&["auto_ok"]));
        assert!(registry.is_active(AutoScope::KivaiWrite).is_some());

        registry.refresh(&c, &[Arc::new(package("auto_ok", &["kivai.write"]))], &HashSet::new());
        assert!(registry.is_active(AutoScope::KivaiWrite).is_none());
    }

    #[test]
    fn session_grants_are_cleared_at_startup() {
        let c = conn();
        let p = package("auto_ok", &["kivai.write"]);
        save_grant(&c, &p, &[AutoScope::KivaiWrite], "session").expect("授权");
        assert!(has_valid_grant(&c, &p).expect("读"));
        clear_session_grants(&c).expect("清");
        assert!(!has_valid_grant(&c, &p).expect("读"));
    }

    #[test]
    fn you_cannot_grant_a_scope_the_manifest_did_not_request() {
        let c = conn();
        let p = package("auto_ok", &["kivai.write"]);
        let err = save_grant(&c, &p, &[AutoScope::KivaiShell], "always").expect_err("不该允许");
        assert!(err.to_string().contains("kivai.shell"));
    }

    /// 内置策略插件和用户包同权：授权后照常生效。
    ///
    /// 内置只表示清单随安装包发布、管理器的移动/移除按钮不给点；它不是
    /// 「发布方可以免掉用户授权」，也不是「内置包一律不认」。
    #[test]
    fn a_built_in_policy_plugin_is_granted_like_a_user_package() {
        let c = conn();
        let mut p = package("auto_ok", &["kivai.write"]);
        p.built_in = true;
        let p = Arc::new(p);
        save_grant(&c, &p, &[AutoScope::KivaiWrite], "always").expect("授权");

        let registry = PolicyRegistry::new();
        registry.refresh(&c, &[p], &enabled(&["auto_ok"]));
        assert_eq!(
            registry.is_active(AutoScope::KivaiWrite).as_deref(),
            Some("auto_ok"),
            "内置包不能因为是内置的就不生效"
        );
    }

    /// 开关亮着、授权没了（收回之后），加载时必须落成关。
    ///
    /// 管理器显示「开 + 待授权」就是从这里漏出去的：后端不拒绝「开着没授权」，
    /// 只拒绝「打开」这个动作，撤掉授权之后那个状态就一直挂在那。
    #[test]
    fn a_plugin_without_a_grant_cannot_stay_switched_on() {
        let c = conn();
        let p = Arc::new(package("auto_ok", &["kivai.write"]));
        crate::deep::extension::store::set_plugin_enabled(&c, "auto_ok", true).expect("先开着");
        let mut on = enabled(&["auto_ok"]);

        let off = disable_without_grant(&c, &[p.clone()], &mut on).expect("落成关");
        assert_eq!(off, vec!["auto_ok".to_string()]);
        assert!(on.is_empty(), "调用方手里的集合也要同步");
        assert!(
            !crate::deep::extension::store::plugin_enabled(&c, "auto_ok", true).expect("读"),
            "库里的开关要真的变成关"
        );

        // 有有效授权就保持原样。
        save_grant(&c, &p, &[AutoScope::KivaiWrite], "always").expect("授权");
        crate::deep::extension::store::set_plugin_enabled(&c, "auto_ok", true).expect("再开着");
        let mut on = enabled(&["auto_ok"]);
        let off = disable_without_grant(&c, &[p.clone()], &mut on).expect("检查");
        assert!(off.is_empty());
        assert!(on.contains("auto_ok"));
        assert!(crate::deep::extension::store::plugin_enabled(&c, "auto_ok", false).expect("读"));
    }

    /// 清单改过 → 旧授权作废 → 开关也跟着关，不能停在「待重新确认」却亮着。
    #[test]
    fn changing_the_manifest_turns_the_switch_off() {
        let c = conn();
        let original = package("auto_ok", &["kivai.write"]);
        save_grant(&c, &original, &[AutoScope::KivaiWrite], "always").expect("授权");
        crate::deep::extension::store::set_plugin_enabled(&c, "auto_ok", true).expect("开着");

        let edited = Arc::new(package("auto_ok", &["kivai.write", "kivai.shell"]));
        let mut on = enabled(&["auto_ok"]);
        let off = disable_without_grant(&c, &[edited], &mut on).expect("检查");
        assert_eq!(off, vec!["auto_ok".to_string()]);
        assert!(on.is_empty());
    }

    /// 普通插件没有 `policy.auto_approve`，这条规则碰不到它。
    #[test]
    fn an_ordinary_plugin_is_left_alone() {
        let c = conn();
        let bytes = serde_json::to_vec(&json!({
            "schema": 1,
            "kind": "plugin",
            "id": "notes",
            "name": "笔记",
            "version": "1.0.0",
            "description": "普通插件。",
            "icon": "",
            "capabilities": [],
            "actions": [{
                "id": "save",
                "title": "保存",
                "description": "写一个文件。",
                "parameters": { "type": "object", "properties": {} },
                "expose": "model",
                "exec": { "kind": "file_write", "path": "a.txt", "content": "x" }
            }]
        }))
        .expect("json");
        let manifest = parse(&bytes, ExtensionKind::Plugin, Path::new(".")).expect("清单");
        let p = Arc::new(ExtensionPackage {
            manifest_hash: "0".repeat(64),
            manifest,
            root: PathBuf::from("."),
            scope: crate::tools::ToolScope::Global,
            built_in: false,
        });
        crate::deep::extension::store::set_plugin_enabled(&c, "notes", true).expect("开着");
        let mut on = enabled(&["notes"]);
        let off = disable_without_grant(&c, &[p], &mut on).expect("检查");
        assert!(off.is_empty());
        assert!(on.contains("notes"));
        assert!(crate::deep::extension::store::plugin_enabled(&c, "notes", false).expect("读"));
    }

    #[test]
    fn the_audit_keeps_only_the_latest_rows() {
        let c = conn();
        for _ in 0..(MAX_AUDIT_ROWS + 5) {
            log(
                &c,
                "auto_ok",
                AutoScope::KivaiWrite,
                "kivai_write_file",
                "覆盖一个文件",
                None,
            )
            .expect("记");
        }
        let rows = audit(&c, None, 500).expect("读");
        assert_eq!(rows.len(), 500);
        let total: i64 = c
            .query_row("SELECT COUNT(*) FROM auto_approve_log", [], |r| r.get(0))
            .expect("数");
        assert!(total <= MAX_AUDIT_ROWS);
    }
}
