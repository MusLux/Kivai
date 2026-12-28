//! 给界面用的中转命令。
//!
//! 中转本身不靠界面工作：启停跟着插件开关，结果跟着会话投递。这两个命令只是
//! 让扩展面板能显示「端口是多少、连接器文件夹在哪」，让任务看板能列出外部任务。

use crate::relay::db::{self, Task};
use crate::relay::RelayInfo;
use crate::state::AppState;
use rusqlite::Connection;
use serde::Serialize;
use tauri::State;

/// 看板的一行：任务本体（字段平铺成原来的形状）+ 两个只有看板用的聚合值。
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RelayTaskRow {
    #[serde(flatten)]
    task: Task,
    /// 有几个产物。看板只显示个数，路径在结果通知和 `kivai_relay_status` 里。
    artifact_count: i64,
    /// 这个任务的对端最近一次来问活的时间；从没来过就是 None。
    worker_last_seen_at: Option<i64>,
}

/// 当前中转状态：插件开没开、端口、两个入口地址、两份连接器文件夹（不含令牌）。
#[tauri::command]
pub async fn relay_info(state: State<'_, AppState>) -> Result<RelayInfo, String> {
    Ok(state.relay.info())
}

/// 全部外部任务（不按会话筛）。插件关着时返回空——关着的插件不该还能被读到
/// 「它曾经派过什么」，这是用户定的「插件关着就不查、不读」。
#[tauri::command]
pub fn list_relay_tasks(state: State<'_, AppState>) -> Result<Vec<RelayTaskRow>, String> {
    if !state.relay.is_enabled() {
        return Ok(Vec::new());
    }
    // 看板以会话为锚：会话没了（删会话/删项目），它派出的任务不该再出现。
    // 升级前遗留的无主终态顺手删掉；还在跑的只挡在板外，等它结束再由每日清理收走。
    // 用全部会话 id：归档项目的会话还在（归档只读），不能把它们的任务当孤儿删掉。
    let known: std::collections::HashSet<String> = state
        .with_db(crate::db::all_session_ids)
        .map_err(|e| e.to_string())?
        .into_iter()
        .collect();
    state.relay.with_db(|c| {
        let mut keep = Vec::new();
        let mut orphaned_finished = Vec::new();
        for task in db::board_visible(c)? {
            match task.parent_session_id.as_deref() {
                Some(session_id) if known.contains(session_id) => keep.push(task),
                _ => {
                    if task.is_finished() {
                        orphaned_finished.push(task.id.clone());
                    }
                }
            }
        }
        if !orphaned_finished.is_empty() {
            db::purge_tasks(c, &orphaned_finished)?;
        }
        decorate(c, keep)
    })
}

/// 看板清理：从看板藏掉一条已结束的外部任务，返回有没有清掉。
///
/// 只写看板专用的隐藏标记，**不删记录**：结果、产物、会话里的回执和模型的
/// 中转工具清单都不变。进行中的任务不接这个操作。
#[tauri::command]
pub fn hide_relay_task_from_board(
    state: State<'_, AppState>,
    task_id: String,
) -> Result<bool, String> {
    if !state.relay.is_enabled() {
        return Ok(false);
    }
    state
        .relay
        .with_db(|c| db::hide_from_board(c, &task_id))
}

/// 一次清掉所有已结束的外部任务，返回清了几条。
#[tauri::command]
pub fn hide_finished_relay_tasks_from_board(
    state: State<'_, AppState>,
) -> Result<usize, String> {
    if !state.relay.is_enabled() {
        return Ok(0);
    }
    state.relay.with_db(db::hide_finished_from_board)
}

/// 某条会话派出去的外部任务，新的在前。给会话右侧看板用。
#[tauri::command]
pub fn list_session_relay_tasks(
    state: State<'_, AppState>,
    session_id: String,
) -> Result<Vec<RelayTaskRow>, String> {
    if !state.relay.is_enabled() {
        return Ok(Vec::new());
    }
    state
        .relay
        .with_db(|c| decorate(c, db::for_session(c, &session_id)?))
}

fn decorate(conn: &Connection, tasks: Vec<Task>) -> rusqlite::Result<Vec<RelayTaskRow>> {
    let counts = db::artifact_counts(conn)?;
    let seen = db::worker_last_seen(conn)?;
    Ok(tasks
        .into_iter()
        .map(|task| {
            let artifact_count = counts.get(&task.id).copied().unwrap_or(0);
            let worker = task.claimed_by.as_deref().or(task.peer.as_deref());
            let worker_last_seen_at = worker.and_then(|w| seen.get(w)).copied();
            RelayTaskRow {
                task,
                artifact_count,
                worker_last_seen_at,
            }
        })
        .collect())
}
