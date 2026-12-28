//! 后台子 Agent 跑完之后的三件事：把摘要写回父会话、通知界面、自动接着聊。
//!
//! ## 为什么通知是一条消息，而不是一句工具结果
//!
//! 后台派活时主对话那一轮已经结束了——没有「工具结果」可以塞回去。所以结果
//! 落成父会话里的一条 `role = 'subagent'` 消息（[`crate::turn::SUBAGENT_ROLE`]）：
//! 界面上它是一条可折叠的事件行（[`crate::domain::NoticeMeta`] 给界面用），
//! 回放给模型时按 user + 「这是系统转交的资料」处理。
//! 用户和模型看到的都是同一份历史，不需要另开一条隐藏通道。
//!
//! 长结果的正文已经写成项目里的报告文件（[`crate::subagent_reports`]），
//! 这条消息里只有摘要和路径；模型需要细节时自己去读，不让全文每轮重发。
//!
//! ## 自动续聊
//!
//! 用户 2026-11-14 定的是「完成后自动接着聊」，并且**同一句话最多续 3 轮**。
//! 判据是 [`crate::db::subagent_notices_since_last_user`]：用户每说一句，账本
//! 清零；之后每回灌一条通知算一轮。到 3 就只回灌、不再自动开口——否则两个
//! 互相派活的子 Agent 能把一段对话变成无限循环，而用户根本插不进话。
//!
//! 续聊**不碰**用户那一轮的取消槽位（见 [`crate::state::AppState::begin_subagent_continue`]），
//! 也不弹确认框（没有人在等它）。用户一开口，这条续聊就被取消——开口的人优先。
//!
//! ## 界面怎么知道
//!
//! 后台这条路没有前端挂着的流，所以发三个事件：`subagent-finished`（结果已落库）、
//! `subagent-continued`（续聊开始/结束/跳过）和 `subagent-runs-changed`（后台运行
//! 表变了：刚派出去 / 刚结束，界面据此刷新「运行中」列表）。即使界面没开、或者
//! 用户正在别的会话里，落库和续聊也照常发生。

use crate::deep::gate::{self, Access};
use crate::domain::StreamEvent;
use crate::state::{AppState, SubagentContinueGuard};
use serde::Serialize;
use std::time::Duration;
use tauri::ipc::Channel;
use tauri::{Emitter, Manager};
use tokio_util::sync::CancellationToken;

/// 「同一句话最多续 3 轮」（用户 2026-11-14 定的）。
///
/// 判的是**这次通知之后还能不能开口**：第 1、2、3 条通知各续一轮，第 4 条起
/// 只回灌。计数由 [`crate::db::subagent_notices_since_last_user`] 给，用户每说
/// 一句就清零，重启后照样数得对。
pub const AUTO_CONTINUE_MAX: i64 = 3;

/// 等另一条续聊跑完最多等多久。等不到就放弃这一条——回灌的消息已经在历史里，
/// 下一条用户消息或下一次完成时模型照样能看到。
const SLOT_WAIT_STEPS: usize = 600;
const SLOT_WAIT_STEP: Duration = Duration::from_millis(500);

/// 一次后台运行的收尾材料。字段都是**已经归调用方所有**的字符串：
/// 后台任务跨 `.await`，不能借父轮的东西。
pub struct ChildNotice {
    pub parent_session: String,
    pub name: String,
    /// 已经拼好的通知正文（`tools::outcome_text` 的输出，可能是内联正文或摘要）。
    pub text: String,
    /// 给界面看的结构化摘要；正文仍原样给模型回放。
    pub notice: crate::domain::NoticeMeta,
    pub ok: bool,
    pub cancelled: bool,
    pub error: Option<String>,
    /// 派活那一轮联网是开的吗；续聊沿用这个结论。
    pub web_enabled: bool,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct FinishedEvent<'a> {
    session_id: &'a str,
    name: &'a str,
    ok: bool,
    cancelled: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<&'a str>,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct ContinuedEvent<'a> {
    session_id: &'a str,
    /// `continuing` / `done` / `failed` / `cancelled` / `skipped`
    status: &'a str,
    /// 跳过或失败的原因代号（给日志和界面提示用）。
    #[serde(skip_serializing_if = "Option::is_none")]
    reason: Option<&'a str>,
}

fn emit_continued(app: &tauri::AppHandle, session_id: &str, status: &str, reason: Option<&str>) {
    let _ = app.emit(
        "subagent-continued",
        ContinuedEvent {
            session_id,
            status,
            reason,
        },
    );
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct RunsChangedEvent<'a> {
    session_id: &'a str,
}

/// 这个父会话的后台运行表变了（刚开始、刚结束）。界面收到后重读
/// `list_subagent_runs`，刷新「运行中」那一块。
pub fn emit_runs_changed(app: &tauri::AppHandle, session_id: &str) {
    let _ = app.emit("subagent-runs-changed", RunsChangedEvent { session_id });
}

/// 通知落库的结果。中转要据此决定「标记投递完成」还是「释放认领重试」。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AppendOutcome {
    Appended,
    /// 父会话已经不在了：不是暂时性失败，重试也没用。
    NoSession,
    /// 会话还在但落库失败（例如数据库瞬时锁）：值得重试。
    Failed,
}

/// 后台任务跑完后的全部收尾工作。**不会返回错误**：这里已经没人在等它了，
/// 失败只影响「通不通知得到界面」，落库和续聊各自尽量继续。
pub async fn finish(app: tauri::AppHandle, notice: ChildNotice) {
    if matches!(append_notice(&app, &notice), AppendOutcome::Appended) {
        continue_notice(app, notice).await;
    }
}

/// ① 先把结果落成父会话里的一条通知，再通知界面。
///
/// 单独拆出来是给中转用的：它必须在「写进去了」之后立刻标记投递完成，
/// 而不是等自动续聊（可能几分钟）跑完。
pub(crate) fn append_notice(
    app: &tauri::AppHandle,
    notice: &ChildNotice,
) -> AppendOutcome {
    let appended = {
        let state = app.state::<AppState>();
        state.with_db(|conn| {
            // 父会话可能在这条运行交卷之前就被删了（删会话 / 删项目）。`messages`
            // 没有外键，直接插会留下一条谁都读不到的孤儿消息，所以先确认会话还在。
            if crate::db::get_session(conn, &notice.parent_session)?.is_none() {
                return Ok(false);
            }
            crate::db::append_notice_message(
                conn,
                &notice.parent_session,
                crate::turn::SUBAGENT_ROLE,
                &notice.text,
                &notice.notice,
            )?;
            crate::db::touch_session(conn, &notice.parent_session)?;
            Ok(true)
        })
    };
    match appended {
        Ok(true) => {
            emit_finished(app, notice, notice.ok, notice.error.as_deref());
            AppendOutcome::Appended
        }
        Ok(false) => {
            // 事件照发：界面那边可能还开着这条会话，值得看到「它回来时已经找不到了」。
            emit_finished(app, notice, false, Some("父会话已经删了，结果没地方放。"));
            AppendOutcome::NoSession
        }
        Err(e) => {
            let msg = e.to_string();
            emit_finished(app, notice, false, Some(&msg));
            AppendOutcome::Failed
        }
    }
}

fn emit_finished(
    app: &tauri::AppHandle,
    notice: &ChildNotice,
    ok: bool,
    error: Option<&str>,
) {
    let _ = app.emit(
        "subagent-finished",
        FinishedEvent {
            session_id: &notice.parent_session,
            name: &notice.name,
            ok,
            cancelled: notice.cancelled,
            error,
        },
    );
}

/// ② 自动续聊。被取消、或者已经到 3 轮上限，都只回灌不开口。
///
/// 后台运行能被取消只有一种来源：用户在界面上按了停止。他亲手停掉之后，
/// 不需要模型再替他说一句「好的，它停了」——那条通知就是全部。
pub(crate) async fn continue_notice(app: tauri::AppHandle, notice: ChildNotice) {
    if notice.cancelled {
        emit_continued(&app, &notice.parent_session, "skipped", Some("stopped"));
        return;
    }
    auto_continue(app, notice.parent_session, notice.web_enabled).await;
}

/// 占位、检查、跑一轮续聊。任何一步不满足都只发事件，不报错。
async fn auto_continue(app: tauri::AppHandle, session_id: String, web_enabled: bool) {
    {
        let state = app.state::<AppState>();
        if let Some(reason) = skip_reason(state.inner(), &session_id) {
            emit_continued(&app, &session_id, "skipped", Some(reason));
            return;
        }
    }

    // 同一个会话只许有一条续聊。已经有一条在跑就等它——它跑完后历史里会有
    // 这次的回灌，再开一轮才不会漏看；等太久就放弃（历史还在，不丢）。
    let mut slot: Option<(CancellationToken, SubagentContinueGuard)> = None;
    for _ in 0..SLOT_WAIT_STEPS {
        let state = app.state::<AppState>();
        if let Some(pair) = state.inner().begin_subagent_continue(&session_id) {
            slot = Some(pair);
            break;
        }
        tokio::time::sleep(SLOT_WAIT_STEP).await;
    }
    let Some((cancel, _guard)) = slot else {
        emit_continued(&app, &session_id, "skipped", Some("busy"));
        return;
    };

    // 等的时候状态可能变了（用户发了新消息、关掉了深度AI、删了项目）。
    {
        let state = app.state::<AppState>();
        if let Some(reason) = skip_reason(state.inner(), &session_id) {
            emit_continued(&app, &session_id, "skipped", Some(reason));
            return;
        }
    }

    emit_continued(&app, &session_id, "continuing", None);
    let token = cancel.clone();
    let on_event: Channel<StreamEvent> = Channel::new(|_body| Ok(()));
    let result =
        crate::deep::commands::continue_deep(&app, &session_id, web_enabled, cancel, on_event)
            .await;

    // 先看令牌：用户发消息/删会话时取消续聊，`continue_deep` 会以「已中断」
    // 报错回来。那不是失败——报成 failed 会在用户刚发出的那一轮上面弹一句
    // 莫名其妙的错误。
    if token.is_cancelled() {
        emit_continued(&app, &session_id, "cancelled", None);
    } else if let Err(e) = &result {
        let reason = e.to_string();
        emit_continued(&app, &session_id, "failed", Some(&reason));
    } else {
        emit_continued(&app, &session_id, "done", None);
    }
}

/// 这一轮该不该自动开口。返回 `None` = 可以；`Some(代号)` = 不续，并把这个
/// 代号告诉界面。
fn skip_reason(state: &AppState, session_id: &str) -> Option<&'static str> {
    let deep_on = state
        .with_db(|conn| Ok(crate::deep::enabled(conn)))
        .unwrap_or(false);
    if !deep_on {
        return Some("deep_off");
    }
    // 这条会话自己正有一轮在跑（用户发送或手动压缩）。续聊再进来会和它交错
    // 写同一段历史，也可能同时操作同一个工作目录；等它结束，结果已经在库里。
    // 拿到续聊槽位之后会再查一次，补上「检查和占槽之间用户刚好开口」的窗口。
    if state.turn_cancel(session_id).is_some() {
        return Some("user_turn");
    }
    // 归档项目 / 会话不见了都在这里：`gate::check` 读不到目录会报错，
    // 和「深度AI 关着」一样，续聊没有意义。
    match state.with_db(|conn| gate::check(conn, Some(session_id))) {
        Ok(Access::Off) => return Some("gate_off"),
        Ok(_) => {}
        Err(_) => return Some("gate_off"),
    }
    match state.with_db(|conn| crate::db::subagent_notices_since_last_user(conn, session_id)) {
        // 通知已经落库、计数也已经 +1：这一条是第 n 轮，n ≤ 3 才续。
        Ok(n) if n <= AUTO_CONTINUE_MAX => None,
        Ok(_) => Some("cap"),
        Err(_) => Some("gate_off"),
    }
}
