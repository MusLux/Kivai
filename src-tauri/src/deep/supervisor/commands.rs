//! 子 Agent 定义的前端命令，以及后台运行的查看/停止。
//!
//! 定义是全局的，不按当前项目过滤；它应用到哪些项目由 `subagent_projects`
//! 决定。读写和项目命令同一条规矩：**深度AI 关着时一条都不读**——列表命令
//! 返回空、写命令直接拒。新增关联项目时由 `defs` 里的 `project::ensure_active`
//! 拦住归档项目；已有的归档关联可以保留或取消。
//!
//! 后台运行的查看/停止**不看深度AI 开关**：开关可能在运行中被关掉，而那一条
//! 后台任务还在跑，用户仍然需要能看见它、把它停掉。
//!
//! 派活的 `spawn_subagent` 不在这里——它不是给前端点的，是模型在一轮深度对话
//! 里调用的工具。

use super::defs::{self, ToolCatalog};
use crate::deep::commands::require_enabled;
use crate::domain::{Subagent, SubagentDraft};
use crate::error::Result;
use crate::state::{AppState, BackgroundRunInfo};
use tauri::State;

#[tauri::command]
pub async fn list_subagents(state: State<'_, AppState>) -> Result<Vec<Subagent>> {
    state.with_db(|conn| {
        if !crate::deep::enabled(conn) {
            return Ok(Vec::new());
        }
        defs::list(conn)
    })
}

#[tauri::command]
pub async fn create_subagent(
    state: State<'_, AppState>,
    draft: SubagentDraft,
) -> Result<Subagent> {
    state.with_db(|conn| {
        require_enabled(conn)?;
        defs::create(conn, draft)
    })
}

#[tauri::command]
pub async fn update_subagent(
    state: State<'_, AppState>,
    id: String,
    draft: SubagentDraft,
) -> Result<Subagent> {
    state.with_db(|conn| {
        require_enabled(conn)?;
        defs::update(conn, &id, draft)
    })
}

#[tauri::command]
pub async fn delete_subagent(state: State<'_, AppState>, id: String) -> Result<()> {
    state.with_db(|conn| {
        require_enabled(conn)?;
        defs::delete(conn, &id)
    })
}

#[tauri::command]
pub async fn duplicate_subagent(state: State<'_, AppState>, id: String) -> Result<Subagent> {
    state.with_db(|conn| {
        require_enabled(conn)?;
        defs::duplicate(conn, &id)
    })
}

/// 只切换启用状态。内置行只读，停用/启用走这一条；普通行也能用。
#[tauri::command]
pub async fn set_subagent_enabled(
    state: State<'_, AppState>,
    id: String,
    enabled: bool,
) -> Result<Subagent> {
    state.with_db(|conn| {
        require_enabled(conn)?;
        defs::set_enabled(conn, &id, enabled)
    })
}

/// 只改应用项目列表。内置行内容只读，但项目关联可以改。
#[tauri::command]
pub async fn set_subagent_projects(
    state: State<'_, AppState>,
    id: String,
    project_ids: Vec<String>,
) -> Result<Subagent> {
    state.with_db(|conn| {
        require_enabled(conn)?;
        defs::set_projects(conn, &id, &project_ids)
    })
}

/// 项目侧弹窗的保存：这个项目应用哪些子 Agent（全量替换）。
#[tauri::command]
pub async fn set_project_subagents(
    state: State<'_, AppState>,
    project_id: String,
    subagent_ids: Vec<String>,
) -> Result<()> {
    state.with_db(|conn| {
        require_enabled(conn)?;
        defs::set_project_subagents(conn, &project_id, &subagent_ids)
    })
}

/// 工具分配界面的静态目录。不读库，也不包含扩展/MCP 动态工具。
#[tauri::command]
pub fn subagent_tool_catalog() -> ToolCatalog {
    defs::tool_catalog()
}

/// 这段对话派到后台、现在还在跑的子 Agent。按开始时间排。
#[tauri::command]
pub async fn list_subagent_runs(
    state: State<'_, AppState>,
    session_id: String,
) -> Result<Vec<BackgroundRunInfo>> {
    Ok(state.background_runs(&session_id))
}

/// 所有会话的后台运行。左栏状态点用：没在生成、但下面还有活在跑的会话
/// 也应该显示「运行中」。
#[tauri::command]
pub async fn list_all_subagent_runs(
    state: State<'_, AppState>,
) -> Result<Vec<BackgroundRunInfo>> {
    Ok(state.all_background_runs())
}

/// 停掉一条后台运行。返回「找到了没有」；没找到说明它刚好已经跑完。
#[tauri::command]
pub async fn cancel_subagent_run(state: State<'_, AppState>, run_id: String) -> Result<bool> {
    Ok(state.cancel_background_run(&run_id))
}

/// 停掉这段对话下的全部后台运行，返回停了几条。
#[tauri::command]
pub async fn cancel_subagent_runs(state: State<'_, AppState>, session_id: String) -> Result<usize> {
    Ok(state.cancel_background_runs(&session_id))
}

/// 单份报告文件的读取上限（字节）。写报告时正文最多 512K 字符，这里留足余量。
const REPORT_READ_MAX_BYTES: u64 = 2 * 1024 * 1024;

/// 读一条子 Agent 通知附带的完整报告（界面「查看报告」用）。
///
/// **不看深度AI 开关**：历史里的报告随时可以回看。路径必须先通过
/// [`crate::subagent_reports::checked_report_path`]——只认这条消息所属会话在
/// 自己工作目录下的报告目录。
///
/// `report_path` 只给老消息用（结构化字段是后加的，老消息的通知里没有
/// `notice_json`，界面从正文里解析出路径带过来）。不管路径从哪来，最后都落进
/// 同一个目录校验，越不过这条会话的报告目录。
#[tauri::command]
pub async fn read_subagent_report(
    state: State<'_, AppState>,
    message_id: String,
    report_path: Option<String>,
) -> Result<String> {
    use crate::error::KivaiError;
    use rusqlite::OptionalExtension;

    let fallback_path = report_path
        .map(|p| p.trim().to_string())
        .filter(|p| !p.is_empty());

    let (session_id, root, report_path) = state.with_db(|conn| {
        let row: Option<(String, Option<String>)> = conn
            .query_row(
                "SELECT session_id, notice_json FROM messages WHERE id = ?1",
                rusqlite::params![message_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let Some((session_id, notice_json)) = row else {
            return Err(KivaiError::Msg("这条消息已经不存在了。".into()));
        };
        let stored = notice_json
            .and_then(|s| serde_json::from_str::<crate::domain::NoticeMeta>(&s).ok())
            .and_then(|notice| notice.report_path)
            .filter(|p| !p.trim().is_empty());
        let Some(report_path) = stored.or(fallback_path) else {
            return Err(KivaiError::Msg("这条消息没有附带报告文件。".into()));
        };
        let root = crate::db::session_root_dir(conn, &session_id)?
            .filter(|r| !r.trim().is_empty())
            .ok_or_else(|| KivaiError::Msg("找不到这条会话的工作目录，报告读不了。".into()))?;
        Ok((session_id, root, report_path))
    })?;

    let path = crate::subagent_reports::checked_report_path(
        std::path::Path::new(&root),
        &session_id,
        &report_path,
    )
    .ok_or_else(|| KivaiError::Msg("报告文件已经不在了（可能被清理，或项目目录换过）。".into()))?;

    tokio::task::spawn_blocking(move || {
        let size = std::fs::metadata(&path)?.len();
        if size > REPORT_READ_MAX_BYTES {
            return Err(KivaiError::Msg("报告文件太大，界面里读不了。".into()));
        }
        std::fs::read_to_string(&path).map_err(KivaiError::from)
    })
    .await
    .map_err(|e| KivaiError::Msg(format!("读取报告失败：{e}")))?
}
