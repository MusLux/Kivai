//! 第 3 层：模型能看到哪些扩展动作。
//!
//! `expose` 是作者声明（这个动作**能不能**给模型看）；这一层是用户自己的开关
//! （**给不给**）。两者都满足才进模型工具表。
//!
//! 它只影响模型：
//!
//! - 工具界面的 `kivai.action` 照常可用——那是用户自己点的，不是模型发起的；
//! - 能力授权、确认规则、路径边界都不受影响——关掉只是「模型看不见」，
//!   不是「扩展不能做」；
//! - 默认开。没有行 = 开，所以老包和新增动作的行为不变。
//!
//! 和 `capability` 不同，这张表**不绑定** `manifest_hash`：它记的是用户偏好，
//! 不是授权。清单改过后同一个动作 id 的开关继续有效；作者换一个 id 等于新增
//! 一个动作，按默认开处理。清单里已删掉的动作会留下死行，无副作用。

use crate::db;
use crate::error::{KivaiError, Result};
use crate::state::AppState;
use rusqlite::{Connection, params};
#[cfg(test)]
use rusqlite::OptionalExtension;
use std::collections::{HashMap, HashSet};
use tauri::{AppHandle, Emitter, State};

/// 动作可见性变化时发给界面的事件。管理器据此重读列表。
pub const ACTION_CHANGED_EVENT: &str = "extension-action-changed";

/// 用户关掉的动作，按扩展分组。运行期拼工具表时一次读完。
pub fn hidden_actions(conn: &Connection) -> Result<HashMap<String, HashSet<String>>> {
    let mut stmt = conn.prepare(
        "SELECT extension_id, action_id
           FROM extension_action_switches WHERE enabled = 0",
    )?;
    let rows = stmt.query_map([], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    })?;
    let mut out: HashMap<String, HashSet<String>> = HashMap::new();
    for row in rows {
        let (extension_id, action_id) = row?;
        out.entry(extension_id).or_default().insert(action_id);
    }
    Ok(out)
}

/// 这个动作现在给不给模型。没有行就是给（默认开）。
///
/// 运行期是整批读（[`hidden_actions`]），不逐个问；这里只给测试断言用。
#[cfg(test)]
pub fn model_enabled(
    conn: &Connection,
    extension_id: &str,
    action_id: &str,
) -> Result<bool> {
    let row: Option<i64> = conn
        .query_row(
            "SELECT enabled FROM extension_action_switches
              WHERE extension_id = ?1 AND action_id = ?2",
            params![extension_id, action_id],
            |row| row.get(0),
        )
        .optional()?;
    Ok(row.map(|v| v != 0).unwrap_or(true))
}

/// 写开关。调用方先确认动作存在且允许给模型（`expose` 不是 `ui`）。
pub fn set_model_enabled(
    conn: &Connection,
    extension_id: &str,
    action_id: &str,
    enabled: bool,
) -> Result<()> {
    conn.execute(
        "INSERT INTO extension_action_switches
             (extension_id, action_id, enabled, updated_at)
         VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT(extension_id, action_id) DO UPDATE SET enabled = excluded.enabled,
                                                           updated_at = excluded.updated_at",
        params![
            extension_id,
            action_id,
            if enabled { 1i64 } else { 0i64 },
            db::now_ms()
        ],
    )?;
    Ok(())
}

/// 管理器详情里的「给模型」开关。
///
/// 只接受真正能进模型工具表的动作：`expose: "ui"` 的动作没有这一层，
/// 传进来直接拒（界面不会画开关，这是兜底）。
#[tauri::command]
pub async fn extension_action_set_enabled(
    app: AppHandle,
    state: State<'_, AppState>,
    session_id: Option<String>,
    extension_id: String,
    action_id: String,
    enabled: bool,
) -> Result<()> {
    let ctx = super::host::access_and_packages(&state, session_id.as_deref())?;
    let package = ctx
        .packages
        .iter()
        .find(|package| package.id() == extension_id)
        .ok_or_else(|| {
            KivaiError::Msg(format!("找不到扩展「{extension_id}」。"))
        })?;
    let action = package
        .manifest
        .actions
        .iter()
        .find(|action| action.id == action_id)
        .ok_or_else(|| {
            KivaiError::Msg(format!(
                "扩展「{}」没有动作「{action_id}」。",
                package.manifest.name
            ))
        })?;
    if !action.expose.allows_model() {
        return Err(KivaiError::Msg(format!(
            "动作「{}」只给扩展界面用，没有「给模型」这个开关。",
            action.title
        )));
    }
    state.with_db(|conn| set_model_enabled(conn, &extension_id, &action_id, enabled))?;
    let _ = app.emit(ACTION_CHANGED_EVENT, ());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn conn() -> Connection {
        let conn = Connection::open_in_memory().expect("memory db");
        conn.execute_batch(
            "CREATE TABLE extension_action_switches (
                 extension_id TEXT NOT NULL,
                 action_id    TEXT NOT NULL,
                 enabled      INTEGER NOT NULL,
                 updated_at   INTEGER NOT NULL,
                 PRIMARY KEY (extension_id, action_id)
             );",
        )
        .expect("schema");
        conn
    }

    #[test]
    fn actions_default_to_visible_and_the_row_wins() {
        let c = conn();
        assert!(model_enabled(&c, "draw", "save").expect("default"));
        set_model_enabled(&c, "draw", "save", false).expect("set");
        assert!(!model_enabled(&c, "draw", "save").expect("row"));
        // 另一个动作、另一个包都不受影响。
        assert!(model_enabled(&c, "draw", "peek").expect("other action"));
        assert!(model_enabled(&c, "notes", "save").expect("other package"));
        set_model_enabled(&c, "draw", "save", true).expect("back");
        assert!(model_enabled(&c, "draw", "save").expect("row wins"));
    }

    #[test]
    fn hidden_actions_group_by_extension() {
        let c = conn();
        set_model_enabled(&c, "draw", "save", false).expect("set");
        set_model_enabled(&c, "draw", "export", false).expect("set");
        set_model_enabled(&c, "notes", "read", false).expect("set");
        set_model_enabled(&c, "notes", "write", true).expect("set");
        let hidden = hidden_actions(&c).expect("all");
        assert_eq!(hidden.len(), 2);
        assert_eq!(
            hidden["draw"],
            HashSet::from(["save".to_string(), "export".to_string()])
        );
        // 开着的动作不会被当成隐藏。
        assert_eq!(hidden["notes"], HashSet::from(["read".to_string()]));
    }
}
