//! 规划模块的运行面：一份会话计划的内存快照 + 落库 + 前端命令。
//!
//! ## 为什么是「快照」而不是每轮查库
//!
//! agent 循环那一层（`crate::agent`）不碰数据库，这是它能在离线环境里测试的
//! 前提。所以这一轮开始时由命令层把计划读进内存，循环每轮请求都问
//! [`PlanRuntime::context_block`]。模型用 `kivai_plan` 改计划时，工具写库成功
//! 之后**同步更新这份快照**——下一轮注入看到的就是新状态，不需要重新查库。
//!
//! ## 为什么只给父会话
//!
//! 子 Agent 是「执行一步的人」，不是「拆任务的人」。计划工具在子 Agent 的
//! `ToolSet::restricted_to` 里被清掉，注入通道也不会递进去（见 `deep::commands`
//! 里构造 `AgentEnv` 那一段）。子 Agent 拿到的任务说明里已经写好了它要做什么。

use crate::deep::commands::require_enabled;
use crate::error::Result;
use crate::plan::{
    PlanAccess, PlanDocument, PlanSaveReceipt, PlanSummary, PlanView, StoredPlan,
};
use crate::state::{AppState, BackgroundRun};
use rusqlite::Connection;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use tauri::{Emitter, State};

/// 一个会话的执行计划。生命周期就是这一轮；下一轮会重新从库里读。
pub struct PlanRuntime {
    session_id: String,
    /// 保存那一刻的工作区快照。见 `plans.workspace_id` 的说明。
    workspace_id: Option<String>,
    db: Arc<Mutex<Connection>>,
    app: tauri::AppHandle,
    cache: RwLock<Option<StoredPlan>>,
    /// 后台子 Agent 的运行表。只读：收尾核对要知道现在是不是在等执行者。
    background: Arc<Mutex<HashMap<String, BackgroundRun>>>,
    /// 这一轮开始时，会话里最新一条用户消息的时间。
    ///
    /// 用来判断「计划停下来等回答之后，用户是不是又发了消息」。只比时间，
    /// 不判断那条消息是不是真的回答了问题——判断留给模型。
    latest_user_at: i64,
    /// 这一轮有没有碰过计划（写回计划、给计划步骤派活）。收尾核对只在
    /// 碰过计划或计划里确实有 in_progress 时才跑，避免旧计划每轮劫持收尾。
    touched: AtomicBool,
}

impl PlanRuntime {
    /// 从库里读一次当前计划。读不出来（没有行 / JSON 坏了）就是「还没有计划」，
    /// 不阻塞这一轮对话——下次工具写回时会整份覆盖。
    pub fn new(
        state: &AppState,
        app: tauri::AppHandle,
        session_id: String,
        workspace_id: Option<String>,
    ) -> Self {
        let cache = state
            .with_db(|conn| Ok(crate::plan::load(conn, &session_id)))
            .unwrap_or_else(|e| {
                eprintln!("[kivai] 读取会话 {session_id} 的计划失败，当作没有：{e}");
                None
            });
        // 用户消息在进入 `turn::prepare` 之前已经由发送入口落库，这里读到的是
        // 这一轮的最新一条。续聊入口不写用户消息，读到的还是上一条——条件自然
        // 不会成立。
        let latest_user_at = state
            .with_db(|conn| {
                let at = conn.query_row(
                    "SELECT COALESCE(MAX(created_at), 0) FROM messages
                     WHERE session_id = ?1 AND role = 'user'",
                    rusqlite::params![session_id],
                    |r| r.get(0),
                )?;
                Ok(at)
            })
            .unwrap_or_else(|e| {
                eprintln!("[kivai] 读取会话 {session_id} 最新用户消息时间失败：{e}");
                0
            });
        Self {
            session_id,
            workspace_id,
            db: state.db.clone(),
            app,
            cache: RwLock::new(cache),
            background: state.subagent_background.clone(),
            latest_user_at,
            touched: AtomicBool::new(false),
        }
    }

    fn read(&self) -> Option<StoredPlan> {
        self.cache
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }
}

impl PlanAccess for PlanRuntime {
    fn context_block(&self) -> Option<String> {
        // 已结束或已全部落定的计划不再每轮注入；历史留在库里和看板上。
        self.read()
            .filter(|s| s.ended_at == 0 && !s.document.finished())
            .map(|s| s.document.render_for_context())
    }

    fn document(&self) -> Option<PlanDocument> {
        self.read().map(|s| s.document)
    }

    fn save(&self, document: PlanDocument) -> std::result::Result<PlanSaveReceipt, String> {
        let stored = {
            let conn = self
                .db
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            crate::plan::save(
                &conn,
                &self.session_id,
                self.workspace_id.as_deref(),
                &document,
            )
            .map_err(|e| e.to_string())?
        };
        *self.cache.write().unwrap_or_else(|e| e.into_inner()) = Some(stored.clone());
        self.touched.store(true, Ordering::SeqCst);
        // 界面收到摘要后刷新状态条。发不出去不影响这一轮：计划本身已经落库了。
        let _ = self.app.emit("plan-changed", PlanSummary::of(&stored));
        Ok(PlanSaveReceipt::of(&stored))
    }

    fn end(&self, reason: Option<&str>) -> std::result::Result<PlanSaveReceipt, String> {
        let stored = {
            let conn = self
                .db
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            crate::plan::end(&conn, &self.session_id, reason).map_err(|e| e.to_string())?
        };
        *self.cache.write().unwrap_or_else(|e| e.into_inner()) = Some(stored.clone());
        self.touched.store(true, Ordering::SeqCst);
        let _ = self.app.emit("plan-changed", PlanSummary::of(&stored));
        Ok(PlanSaveReceipt::of(&stored))
    }

    fn mark_touched(&self) {
        self.touched.store(true, Ordering::SeqCst);
    }

    fn finish_check(&self) -> Option<crate::plan::FinishCheck> {
        let Some(stored) = self.read() else {
            return None;
        };
        if stored.ended_at != 0 || stored.document.finished() {
            return None;
        }
        let has_in_progress = stored
            .document
            .steps
            .iter()
            .any(|s| s.status == crate::plan::StepStatus::InProgress);
        if !self.touched.load(Ordering::SeqCst) && !has_in_progress {
            return None;
        }
        stored.document.finish_check()
    }

    fn has_running_executor(&self) -> bool {
        self.background
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .any(|run| run.info.parent_session_id == self.session_id)
    }

    fn user_message_after_block(&self) -> bool {
        self.read().is_some_and(|stored| {
            crate::plan::user_message_after_block(self.latest_user_at, &stored)
        })
    }
}

/// 工具写回成功后给模型的短回执。说清楚「现在的进度」和「下一轮会看到全文」，
/// 再重复一遍最容易犯的错（done_when 没达到就标 done）。
/// 公开给 `deep::tools::plan` 用。
pub(crate) fn render_receipt(r: &PlanSaveReceipt) -> String {
    let finished = r.done_steps + r.skipped_steps;
    let count = if r.skipped_steps > 0 {
        format!(
            "{finished}/{} 步已落定（完成 {}、跳过 {}）",
            r.total_steps, r.done_steps, r.skipped_steps
        )
    } else {
        format!("{finished}/{} 步完成", r.total_steps)
    };
    let mut s = String::new();
    if r.ended {
        s.push_str(&format!(
            "计划已结束（v{}）：{count}。旧计划不再注入，也不会再触发收尾核对；\
             要做新任务时直接调用 `kivai_plan` 写一份新的完整计划即可。",
            r.version
        ));
    } else if r.finished {
        s.push_str(&format!(
            "计划已更新（v{}）：{count}，全部落定。可以给用户最终回答了。",
            r.version
        ));
    } else if r.needs_input {
        s.push_str(&format!(
            "计划已更新（v{}）：{count}，当前停在「{}」等用户回答。\
             这一轮请把问题问清楚（可选项和已查证据界面会显示，正文不必逐条重复），\
             不要再继续做别的步骤。",
            r.version,
            r.current_step_title.as_deref().unwrap_or("未命名步骤")
        ));
    } else if let Some(i) = r.current_step_index {
        s.push_str(&format!(
            "计划已更新（v{}）：{count}，当前是第 {}/{} 步「{}」。\
             下一轮请求会带上最新计划。继续做这一步；它对应的 done_when 达到了再标 done，\
             并再次调用 `kivai_plan` 写回。",
            r.version,
            i + 1,
            r.total_steps,
            r.current_step_title.as_deref().unwrap_or("未命名步骤")
        ));
    } else {
        s.push_str(&format!("计划已更新（v{}）：{count}。", r.version));
    }
    s
}

// ─────────────────────────── 前端命令 ───────────────────────────

/// 一条会话当前的计划。没有计划时 `None`。
#[tauri::command]
pub async fn get_plan(
    state: State<'_, AppState>,
    session_id: String,
) -> Result<Option<PlanView>> {
    state.with_db(|conn| {
        if !crate::deep::enabled(conn) {
            return Ok(None);
        }
        Ok(crate::plan::load(conn, &session_id).map(|s| PlanView::of(&s)))
    })
}

/// 所有计划摘要，给任务看板和左栏会话提示用。深度AI 关着时返回空。
#[tauri::command]
pub async fn list_plan_summaries(state: State<'_, AppState>) -> Result<Vec<PlanSummary>> {
    state.with_db(|conn| {
        if !crate::deep::enabled(conn) {
            return Ok(Vec::new());
        }
        crate::plan::list_summaries(conn)
    })
}

/// 用户结束一份还没落定的计划（计划条/任务看板上的结束入口）。
/// 未完成步骤记为 skipped，文档保留；之后不再注入也不再收尾核对。
#[tauri::command]
pub async fn end_plan(
    app: tauri::AppHandle,
    state: State<'_, AppState>,
    session_id: String,
) -> Result<()> {
    let stored = state.with_db(|conn| {
        require_enabled(conn)?;
        crate::plan::end(conn, &session_id, None)
    })?;
    let _ = app.emit("plan-changed", PlanSummary::of(&stored));
    Ok(())
}

/// 用户把一条计划从任务看板清掉。**只隐藏这一版，不删计划**：浮层、会话
/// 历史和模型下一轮看到的计划都不变；模型下次写回计划时版本 +1，重新进看板。
#[tauri::command]
pub async fn hide_plan_from_board(
    app: tauri::AppHandle,
    state: State<'_, AppState>,
    session_id: String,
) -> Result<()> {
    let summary = state.with_db(|conn| {
        require_enabled(conn)?;
        if !crate::plan::hide_from_board(conn, &session_id)? {
            return Ok(None);
        }
        Ok(crate::plan::load(conn, &session_id).map(|s| PlanSummary::of(&s)))
    })?;
    if let Some(summary) = summary {
        let _ = app.emit("plan-changed", summary);
    }
    Ok(())
}

/// 把所有已完成计划从任务看板清掉，返回清了几条。
#[tauri::command]
pub async fn hide_finished_plans_from_board(state: State<'_, AppState>) -> Result<usize> {
    state.with_db(|conn| {
        require_enabled(conn)?;
        crate::plan::hide_finished_from_board(conn)
    })
}
